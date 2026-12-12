//! Native build scripts need an archiver that understands the target's objects.
//! Darwin's ar/ranlib can report success while discarding ELF archive members.
use crate::{builder::find_executable, targets::TargetInfo};
use std::path::{Path, PathBuf};

pub(crate) fn shell_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(crate) fn llvm_tool(tool: &str, cwd: &Path) -> Option<PathBuf> {
    if let Some(path) = find_executable(tool) {
        return Some(path);
    }
    if let Some(root) = crate::workspace::active_toolchain(cwd) {
        let path = root
            .join("lib/rustlib")
            .join(crate::targets::current_host_triple())
            .join("bin")
            .join(tool);
        if path.is_file() {
            return Some(path);
        }
    }
    bundled_llvm_tool(tool)
}

fn bundled_llvm_tool(tool: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .and_then(|base| find_executable(&base.join("LLVM/bin").join(tool).to_string_lossy()))
    {
        return Some(path);
    }

    [
        "/opt/homebrew/opt/llvm/bin",
        "/usr/local/opt/llvm/bin",
        "/usr/local/swift/usr/bin",
    ]
    .into_iter()
    .find_map(|base| find_executable(&Path::new(base).join(tool).to_string_lossy()))
}

/// Apple's Clang recognizes more triples than its installed code generators
/// support. Probe object emission so a missing backend can use full LLVM.
pub(crate) fn clang_for_target(triple: &str) -> Option<PathBuf> {
    use std::process::{Command, Stdio};
    [find_executable("clang"), bundled_llvm_tool("clang")]
        .into_iter()
        .flatten()
        .find(|clang| {
            Command::new(clang)
                .arg(format!("--target={triple}"))
                .args(["-x", "c", "-c", "-o", "-", "-"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
}

/// Some build systems invoke the compiler itself to detect its ABI, without CFLAGS.
pub(crate) fn target_clang(tool: &Path, triple: &str) -> anyhow::Result<PathBuf> {
    #[cfg(unix)]
    {
        let compiler = shell_argument(&tool.to_string_lossy());
        let target = shell_argument(&format!("--target={triple}"));
        let script = format!("#!/bin/sh\nexec {compiler} {target} \"$@\"\n");
        let name = tool.file_name().unwrap_or(tool.as_os_str());
        unix_adapter(name, &script, tool)
    }
    #[cfg(not(unix))]
    {
        let _ = triple;
        Ok(tool.to_owned())
    }
}

#[cfg(unix)]
fn unix_adapter(name: &std::ffi::OsStr, script: &str, tool: &Path) -> anyhow::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let mut hash = std::collections::hash_map::DefaultHasher::new();
    script.hash(&mut hash);
    if let Ok(metadata) = tool.metadata() {
        metadata.len().hash(&mut hash);
        metadata.modified().ok().hash(&mut hash);
    }
    let dir = crate::config::cache_dir()
        .ok_or_else(|| anyhow::anyhow!("cannot locate hyprcross tool cache"))?
        .join("bin")
        .join(format!("{:016x}", hash.finish()));
    let path = dir.join(name);
    if !path.is_file() {
        std::fs::create_dir_all(&dir)?;
        let mut temporary = tempfile::NamedTempFile::new_in(&dir)?;
        temporary.write_all(script.as_bytes())?;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
        temporary.persist(&path)?;
    }
    Ok(path)
}

pub(crate) fn archiver(target: &TargetInfo, cwd: &Path) -> anyhow::Result<PathBuf> {
    if let Some(ar) = llvm_tool("llvm-ar", cwd) {
        return Ok(ar);
    }
    if let Some(ar) = target
        .tool_prefix()
        .and_then(|prefix| find_executable(&format!("{prefix}-ar")))
    {
        return Ok(ar);
    }
    if (target.is_host() || !cfg!(target_os = "macos"))
        && let Some(ar) = find_executable("ar")
    {
        return Ok(ar);
    }
    anyhow::bail!(
        "{} needs a target-compatible archiver; install Rust's llvm-tools component or configure AR_{} (the macOS ar/ranlib cannot archive ELF/COFF objects)",
        target.triple,
        target.triple.replace('-', "_")
    )
}

/// LLVM ar's `s` operation provides ranlib even when llvm-tools ships no separate
/// llvm-ranlib. Use an immutable, correctly quoted adapter for POSIX build tools.
pub(crate) fn ranlib(ar: &Path, cwd: &Path) -> anyhow::Result<Option<PathBuf>> {
    let sibling = ar.with_file_name(if cfg!(windows) {
        "llvm-ranlib.exe"
    } else {
        "llvm-ranlib"
    });
    if sibling.is_file() {
        return Ok(Some(sibling));
    }
    if let Some(path) = llvm_tool("llvm-ranlib", cwd) {
        return Ok(Some(path));
    }
    #[cfg(unix)]
    {
        let quoted = shell_argument(&ar.to_string_lossy());
        let script = format!("#!/bin/sh\nexec {quoted} s \"$@\"\n");
        unix_adapter("ranlib".as_ref(), &script, ar).map(Some)
    }
    #[cfg(not(unix))]
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[cfg(unix)]
    #[test]
    fn compiler_adapter_reports_the_target_without_cflags() {
        let target = "x86_64-w64-mingw32";
        let Some(clang) = clang_for_target(target) else {
            return;
        };
        let compiler = target_clang(&clang, target).unwrap();
        let output = Command::new(compiler).arg("-dumpmachine").output().unwrap();
        assert!(output.status.success());
        let machine = String::from_utf8_lossy(&output.stdout);
        assert!(
            machine.starts_with("x86_64-") && machine.contains("windows-gnu"),
            "{machine}"
        );
    }
    #[test]
    fn target_archive_preserves_elf_members_and_index() {
        let cwd = std::env::current_dir().unwrap();
        let Some(clang) = find_executable("clang") else {
            return;
        };
        let target = TargetInfo::parse("aarch64-unknown-linux-gnu");
        let ar = archiver(&target, &cwd).unwrap();
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("value.c");
        let object = root.path().join("value.o");
        let archive = root.path().join("values.a");
        std::fs::write(&source, "int cross_archive_value(void){return 42;}\n").unwrap();
        assert!(
            Command::new(clang)
                .args(["--target=aarch64-unknown-linux-gnu", "-c"])
                .arg(source)
                .arg("-o")
                .arg(&object)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new(&ar)
                .arg("crs")
                .arg(&archive)
                .arg(&object)
                .status()
                .unwrap()
                .success()
        );
        if let Some(ranlib) = ranlib(&ar, &cwd).unwrap() {
            assert!(
                Command::new(ranlib)
                    .arg(&archive)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let contents = std::fs::read(&archive).unwrap();
        assert!(
            contents.windows(4).any(|b| b == b"\x7fELF"),
            "archive discarded its ELF member"
        );
        assert!(
            contents.windows(19).any(|b| b == b"cross_archive_value"),
            "archive has no symbol index"
        );
    }
}
