//! Direct mode: the builder runs on the host, with the target's C compiler (when the host has
//! one) as its linker driver and an emulator as its runner.

use anyhow::Result;
use std::path::Path;
use std::process::Command;

use crate::builder::{Builder, BuilderKind, find_executable};
use crate::config::Config;
use crate::hyprlnk_driver;
use crate::native_tools::shell_argument;
use crate::qemu;
use crate::targets::TargetInfo;
use crate::ui;

fn command_env(cmd: &Command, key: &str) -> Option<std::ffi::OsString> {
    cmd.get_envs()
        .find(|(name, _)| *name == std::ffi::OsStr::new(key))
        .map(|(_, value)| value.map(ToOwned::to_owned))
        .unwrap_or_else(|| std::env::var_os(key))
}
fn native_defaults(
    cmd: &mut Command,
    triple: &str,
    tool: &str,
    flags: &str,
    program: &Path,
    clang_target: &str,
    defaults: &str,
) -> Result<()> {
    let normalized = triple.replace(['-', '.'], "_");
    let keys = [
        format!("{tool}_{triple}"),
        format!("{tool}_{normalized}"),
        format!("TARGET_{tool}"),
        tool.to_owned(),
    ];
    if keys.iter().any(|key| command_env(cmd, key).is_some()) {
        return Ok(());
    }
    let program = crate::native_tools::target_clang(program, clang_target)?;
    cmd.env(&keys[0], &program).env(&keys[1], &program);
    let flag_keys = [format!("{flags}_{triple}"), format!("{flags}_{normalized}")];
    let existing = flag_keys
        .iter()
        .find_map(|key| command_env(cmd, key))
        .unwrap_or_default();
    let combined = format!("{defaults} {}", existing.to_string_lossy());
    cmd.env(&flag_keys[0], &combined)
        .env(&flag_keys[1], &combined);
    if command_env(cmd, "CC_SHELL_ESCAPED_FLAGS").is_none() {
        cmd.env("CC_SHELL_ESCAPED_FLAGS", "1");
    }
    Ok(())
}

fn pkg_config_defaults(cmd: &mut Command, target: &TargetInfo, sdk: &Path) -> Result<()> {
    let normalized = target.triple.replace('-', "_");
    let configured = |key| {
        [
            format!("{key}_{}", target.triple),
            format!("{key}_{normalized}"),
            format!("TARGET_{key}"),
        ]
        .iter()
        .any(|key| command_env(cmd, key).is_some())
    };
    // A caller-supplied executable or sysroot can own the complete search configuration.
    if ["PKG_CONFIG", "PKG_CONFIG_SYSROOT_DIR"]
        .into_iter()
        .any(|key| configured(key) || command_env(cmd, key).is_some())
    {
        return Ok(());
    }

    // An unqualified PKG_CONFIG_PATH commonly points at host libraries. Override it
    // only for this target, so host build dependencies keep their normal search path.
    let search_path = !configured("PKG_CONFIG_PATH");
    let library_path = !configured("PKG_CONFIG_LIBDIR");
    cmd.env(format!("PKG_CONFIG_SYSROOT_DIR_{normalized}"), sdk);
    if search_path {
        cmd.env(format!("PKG_CONFIG_PATH_{normalized}"), "");
    }
    if library_path {
        let multiarch_dir = target.tool_prefix().map(|prefix| {
            let prefix = if prefix == "i686-linux-gnu" {
                "i386-linux-gnu"
            } else {
                &prefix
            };
            sdk.join("usr/lib").join(prefix).join("pkgconfig")
        });
        let directories = ["usr/lib", "usr/lib64", "usr/share", "lib", "lib64", "share"];
        let paths = multiarch_dir
            .into_iter()
            .chain(std::iter::once(
                sdk.join("lib").join(&target.triple).join("pkgconfig"),
            ))
            .chain(directories.map(|dir| sdk.join(dir).join("pkgconfig")));
        cmd.env(
            format!("PKG_CONFIG_LIBDIR_{normalized}"),
            std::env::join_paths(paths)?,
        );
    }
    Ok(())
}

fn native_sdk_flags(target: &TargetInfo, sdk: &Path) -> String {
    use crate::targets::TargetOs;

    let sdk_arg = shell_argument(&sdk.to_string_lossy());
    let mut flags = if target.os == TargetOs::MacOS {
        format!("-isysroot {sdk_arg}")
    } else {
        format!("--sysroot={sdk_arg}")
    };

    if target.os == TargetOs::Windows {
        // Clang's Windows drivers do not infer a flattened SDK's include paths.
        for sub in [
            "usr/include",
            "include",
            "crt/include",
            "sdk/include/ucrt",
            "sdk/include/shared",
            "sdk/include/um",
        ] {
            let include = sdk.join(sub);
            if include.is_dir() {
                flags.push_str(&format!(
                    " -isystem {}",
                    shell_argument(&include.to_string_lossy())
                ));
            }
        }
    }
    flags
}

/// A flattened SDK does not have a GCC installation for Clang to discover.
fn native_sdk_cxx_flags(target: &TargetInfo, sdk: &Path) -> String {
    use crate::targets::{TargetEnv, TargetOs};

    let root = sdk.join("usr/include/c++");
    let includes = if target.os == TargetOs::MacOS && root.join("v1/vector").is_file() {
        vec![root.join("v1")]
    } else if target.env == TargetEnv::Musl
        && let Some(prefix) = target.tool_prefix()
        && let Some(version) = std::fs::read_dir(&root)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.join(&prefix).join("bits/c++config.h").is_file())
            .max_by_key(|path| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .split('.')
                    .filter_map(|part| part.parse::<u32>().ok())
                    .collect::<Vec<_>>()
            })
    {
        vec![
            version.clone(),
            version.join(&prefix),
            version.join("backward"),
        ]
    } else {
        return String::new();
    };

    let mut flags = String::from(" -nostdinc++");
    for path in includes {
        flags.push_str(" -isystem ");
        flags.push_str(&shell_argument(&path.to_string_lossy()));
    }
    flags
}

fn native_library_search(flags: &mut Vec<String>, path: &Path) {
    if path.is_dir() {
        flags.push("-L".into());
        flags.push(format!("native={}", path.display()));
    }
}

/// A static musl Rust build uses the self-contained libc paired with its
/// startup objects. SDK libraries must come after it in the native search.
fn musl_self_contained_dir(
    cwd: &Path,
    target: &TargetInfo,
    flags: &str,
) -> Option<std::path::PathBuf> {
    if flags.split('\x1f').any(|flag| {
        let option = flag.trim_start_matches("-C").trim_start();
        option == "link-self-contained=no"
            || option
                .strip_prefix("target-feature=")
                .is_some_and(|features| features.split(',').any(|f| f == "-crt-static"))
    }) {
        return None;
    }
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .current_dir(cwd)
        .args(["--print", "target-libdir", "--target", &target.triple])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let directory =
        Path::new(std::str::from_utf8(&output.stdout).ok()?.trim()).join("self-contained");
    directory.join("libc.a").is_file().then_some(directory)
}

fn encoded_flags(existing: Option<&str>, plain: Option<&str>, additional: &[String]) -> String {
    let mut flags: Vec<String> = if let Some(encoded) = existing {
        encoded
            .split('\x1f')
            .filter(|flag| !flag.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        plain
            .unwrap_or("")
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    };
    for flag in additional {
        if let Some(value) = flag.strip_prefix("-C ") {
            flags.push("-C".into());
            flags.push(value.to_owned());
        } else {
            flags.push(flag.clone());
        }
    }
    flags.join("\x1f")
}

pub struct DirectEngine<'a> {
    pub target: &'a TargetInfo,
    pub config: &'a Config,
    pub builder: &'a Builder,
    pub use_hyprlnk: bool,
}

/// `aarch64-unknown-linux-gnu` → `AARCH64_UNKNOWN_LINUX_GNU`, as in `CARGO_TARGET_<…>_LINKER`.
pub fn target_env_key(triple: &str) -> String {
    triple.replace(['-', '.'], "_").to_uppercase()
}

/// The target's C compiler on this machine: `CC_<triple>` or `CARGO_TARGET_<…>_LINKER` if set,
/// else the first of its usual names on PATH.
pub fn host_c_compiler(target: &TargetInfo) -> Option<String> {
    let key = target_env_key(&target.triple);
    for var in [
        format!("CARGO_TARGET_{key}_LINKER"),
        format!("CC_{}", target.triple.replace(['-', '.'], "_")),
        format!("CC_{}", target.triple),
    ] {
        if let Ok(v) = std::env::var(&var)
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    target
        .c_compiler_candidates()
        .into_iter()
        .find(|name| find_executable(name).is_some())
}

impl<'a> DirectEngine<'a> {
    pub fn new(
        target: &'a TargetInfo,
        config: &'a Config,
        builder: &'a Builder,
        use_hyprlnk: bool,
    ) -> Self {
        Self {
            target,
            config,
            builder,
            use_hyprlnk,
        }
    }

    pub fn command(&self, subcommand: &str, extra_args: &[String]) -> Result<Command> {
        let cwd = std::env::current_dir()?;
        if subcommand != "clean" {
            crate::workspace::ensure_rustup_target(&cwd, &self.target.triple)?;
        }

        let triple = &self.target.triple;
        let key = target_env_key(triple);
        let linker_var = format!("CARGO_TARGET_{key}_LINKER");
        let hyprlnk = self.use_hyprlnk && hyprlnk_driver::supports_target(triple);

        let mut cmd = Command::new(&self.builder.path);
        cmd.args(self.builder.args(subcommand, triple, self.use_hyprlnk));
        cmd.args(extra_args);
        let tc = self.config.get_target(triple);
        for (key, value) in self
            .config
            .build
            .env
            .iter()
            .chain(tc.into_iter().flat_map(|t| t.env.iter()))
        {
            cmd.env(key, value);
        }

        // Without a linker named for it, rustc links a cross target with the host's `cc`, which
        // can't. Name the target's C compiler: Igel makes it hyprlnk's driver, Cargo runs it.
        let driver = (!self.target.is_host())
            .then(|| host_c_compiler(self.target))
            .flatten();
        let clang_target = match triple.as_str() {
            "x86_64-pc-windows-gnu" => "x86_64-w64-mingw32",
            "i686-pc-windows-gnu" => "i686-w64-mingw32",
            "x86_64-pc-windows-gnullvm" => "x86_64-w64-windows-gnu",
            "aarch64-pc-windows-gnullvm" => "aarch64-w64-windows-gnu",
            "x86_64-unknown-freebsd" => "x86_64-unknown-freebsd14.0",
            "x86_64-unknown-none" => "x86_64-unknown-none-elf",
            "riscv32imc-unknown-none-elf" => "riscv32-unknown-none-elf",
            "riscv64gc-unknown-linux-musl" => "riscv64-unknown-linux-musl",
            "riscv64gc-unknown-linux-gnu" => "riscv64-unknown-linux-gnu",
            "powerpc64le-unknown-linux-musl" => "powerpc64le-unknown-linux-musl",
            "armv7-unknown-linux-musleabihf" => "armv7-linux-musleabihf",
            "arm-unknown-linux-musleabihf" => "arm-linux-musleabihf",
            _ => triple.as_str(),
        };

        let explicit_linker = command_env(&cmd, &linker_var);
        let target_clang = (subcommand != "clean")
            .then(|| crate::native_tools::clang_for_target(clang_target))
            .flatten();
        let fallback_clang = (!self.target.is_host()
            && !hyprlnk
            && driver.is_none()
            && explicit_linker.is_none()
            && self.target.env != crate::targets::TargetEnv::Msvc
            && self.target.os != crate::targets::TargetOs::None
            && self.target.os != crate::targets::TargetOs::Wasi)
            .then_some(target_clang.as_ref())
            .flatten();

        if explicit_linker.is_none() {
            if let Some(cc) = &driver {
                cmd.env(&linker_var, cc);
            } else if let Some(clang) = &fallback_clang {
                cmd.env(&linker_var, clang);
            }
        }

        // Ensure the target SDK is available for linking
        let maybe_sdk = if subcommand != "clean" {
            crate::sdk::ensure_sdk(self.target)?
        } else {
            None
        };

        let sdk_flags = maybe_sdk
            .as_ref()
            .map(|sdk| native_sdk_flags(self.target, sdk));
        if let Some(sdk) = &maybe_sdk {
            if self.target.os == crate::targets::TargetOs::MacOS {
                cmd.env("SDKROOT", sdk);
            }
            cmd.env("HYPRCROSS_SDK_PATH", sdk);
            let sdk_key = format!("HYPRCROSS_SDK_PATH_{key}");
            cmd.env(sdk_key, sdk);
            if !self.target.is_host() {
                pkg_config_defaults(&mut cmd, self.target, sdk)?;
                if let Some(flags) = &sdk_flags {
                    let key = "BINDGEN_EXTRA_CLANG_ARGS";
                    let normalized = triple.replace('-', "_");
                    let target_key = format!("{key}_{normalized}");
                    if [key, &format!("{key}_{triple}"), &target_key]
                        .iter()
                        .all(|key| command_env(&cmd, key).is_none())
                    {
                        cmd.env(target_key, flags);
                    }
                }
            }
        }

        if let Some(clang) = &target_clang
            && (maybe_sdk.is_some() || !self.target.is_host())
        {
            let mut cflags = format!("--target={clang_target}");
            match triple.as_str() {
                "riscv32imc-unknown-none-elf" => cflags.push_str(" -march=rv32imc -mabi=ilp32"),
                "x86_64-unknown-none" => cflags.push_str(
                    " -ffreestanding -mno-red-zone -mno-mmx -mno-sse -msoft-float -mcmodel=kernel",
                ),
                _ => {}
            }
            if let Some(flags) = &sdk_flags {
                cflags.push(' ');
                cflags.push_str(flags);
            }

            native_defaults(
                &mut cmd,
                triple,
                "CC",
                "CFLAGS",
                clang,
                clang_target,
                &cflags,
            )?;
            if let Some(clang_cpp) =
                find_executable(&clang.with_file_name("clang++").to_string_lossy())
            {
                let mut cxxflags = cflags.clone();
                if let Some(sdk) = &maybe_sdk {
                    cxxflags.push_str(&native_sdk_cxx_flags(self.target, sdk));
                }
                native_defaults(
                    &mut cmd,
                    triple,
                    "CXX",
                    "CXXFLAGS",
                    &clang_cpp,
                    clang_target,
                    &cxxflags,
                )?;
            }
        }

        if subcommand != "clean" && (maybe_sdk.is_some() || !self.target.is_host()) {
            let triple_underscore = triple.replace(['-', '.'], "_");
            let ar_keys = [
                format!("AR_{triple}"),
                format!("AR_{triple_underscore}"),
                "TARGET_AR".into(),
                "AR".into(),
            ];
            if !ar_keys.iter().any(|key| command_env(&cmd, key).is_some())
                && let Ok(ar) = crate::native_tools::archiver(self.target, &cwd)
            {
                cmd.env(&ar_keys[0], &ar).env(&ar_keys[1], &ar);
                let ranlib_keys = [
                    format!("RANLIB_{triple}"),
                    format!("RANLIB_{triple_underscore}"),
                    "TARGET_RANLIB".into(),
                    "RANLIB".into(),
                ];
                if !ranlib_keys
                    .iter()
                    .any(|key| command_env(&cmd, key).is_some())
                    && let Some(ranlib) = crate::native_tools::ranlib(&ar, &cwd)?
                {
                    cmd.env(&ranlib_keys[0], &ranlib)
                        .env(&ranlib_keys[1], &ranlib)
                        .env("RANLIB", &ranlib);
                }
            }
        }

        if hyprlnk && explicit_linker.is_none() && self.builder.kind == BuilderKind::Cargo {
            match hyprlnk_driver::linker_for_cargo() {
                Some(linker) => {
                    cmd.env(&linker_var, linker);
                }
                None => {
                    if let Some(exe) = hyprlnk_driver::current_exe() {
                        cmd.env(&linker_var, exe);
                        cmd.env(hyprlnk_driver::LINKER_ENV, "1");
                    }
                }
            }
        }
        if let Some(cc) = driver.as_ref().filter(|c| c.as_str() != "cc") {
            cmd.env(hyprlnk_driver::CC_ENV, cc);
        } else if let Some(clang) = &fallback_clang {
            cmd.env(hyprlnk_driver::CC_ENV, clang);
        }

        let mut rustc_flags = Vec::new();
        let existing = command_env(&cmd, "CARGO_ENCODED_RUSTFLAGS");
        let plain = command_env(&cmd, "RUSTFLAGS")
            .or_else(|| command_env(&cmd, &format!("CARGO_TARGET_{key}_RUSTFLAGS")));
        let existing = existing.as_ref().and_then(|v| v.to_str());
        let plain = plain.as_ref().and_then(|v| v.to_str());
        if subcommand != "clean"
            && !self.target.is_host()
            && self.target.os == crate::targets::TargetOs::Windows
            && self.target.env == crate::targets::TargetEnv::Gnu
            && !encoded_flags(existing, plain, &[])
                .split('\x1f')
                .any(|flag| flag.trim_start_matches("-C").starts_with("dlltool="))
            && self
                .target
                .tool_prefix()
                .is_some_and(|prefix| find_executable(&format!("{prefix}-dlltool")).is_none())
            && let Some(dlltool) = crate::native_tools::llvm_tool("llvm-dlltool", &cwd)
        {
            rustc_flags.push(format!("-C dlltool={}", dlltool.display()));
        }
        if hyprlnk
            && explicit_linker.is_none()
            && self.builder.kind == BuilderKind::Cargo
            && let Some(flavor) =
                sdk_linker_flavor(self.target, maybe_sdk.is_some(), driver.is_some())
        {
            rustc_flags.push(format!("-C linker-flavor={flavor}"));
        }
        if let Some(sdk) = &maybe_sdk {
            if hyprlnk && let Some(loader) = self.target.dynamic_linker() {
                // hyprlnk's default is architecture-specific, but not libc/float-ABI-specific.
                rustc_flags.push(format!("-C link-arg=--dynamic-linker={loader}"));
            }
            if self.target.os == crate::targets::TargetOs::MacOS {
                // rustc invokes either a Darwin linker directly or a compiler driver.
                // SDKROOT also covers an explicitly configured Apple toolchain.
                if hyprlnk && explicit_linker.is_none() {
                    rustc_flags.push("-C link-arg=-syslibroot".into());
                    rustc_flags.push(format!("-C link-arg={}", sdk.display()));
                } else if fallback_clang.is_some() {
                    rustc_flags.push("-C link-arg=-isysroot".into());
                    rustc_flags.push(format!("-C link-arg={}", sdk.display()));
                }
                native_library_search(&mut rustc_flags, &sdk.join("usr/lib"));
            } else if self.target.env == crate::targets::TargetEnv::Msvc {
                let arch_candidates = match self.target.arch {
                    crate::targets::TargetArch::X86_64 => &["x86_64", "x64"][..],
                    crate::targets::TargetArch::Aarch64 => &["aarch64", "arm64"][..],
                    crate::targets::TargetArch::X86 => &["x86", "i386"][..],
                    _ => &["x86_64", "x64"][..],
                };

                let mut lib_dirs = Vec::new();
                for &arch in arch_candidates {
                    // xwin splat layout
                    let p1 = sdk.join("crt").join("lib").join(arch);
                    let p2 = sdk.join("sdk").join("lib").join("um").join(arch);
                    let p3 = sdk.join("sdk").join("lib").join("ucrt").join(arch);
                    // flat / stub layout
                    let p4 = sdk.join("lib").join(arch);
                    let p5 = sdk.join("um").join(arch);
                    let p6 = sdk.join("ucrt").join(arch);

                    for p in [p1, p2, p3, p4, p5, p6] {
                        if p.is_dir() && !lib_dirs.contains(&p) {
                            lib_dirs.push(p);
                        }
                    }
                }

                for dir in &lib_dirs {
                    rustc_flags.push(format!("-C link-arg=/LIBPATH:{}", dir.display()));
                }

                if !lib_dirs.is_empty() {
                    let joined = std::env::join_paths(&lib_dirs)
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    cmd.env("LIB", joined);
                }
            } else if self.target.os == crate::targets::TargetOs::Linux
                || self.target.os == crate::targets::TargetOs::Android
                || self.target.os == crate::targets::TargetOs::FreeBsd
            {
                rustc_flags.push(format!("-C link-arg=--sysroot={}", sdk.display()));
                let usr_lib = sdk.join("usr").join("lib");
                if self.target.env == crate::targets::TargetEnv::Musl
                    && let Some(rust_lib) = musl_self_contained_dir(
                        &cwd,
                        self.target,
                        &encoded_flags(existing, plain, &[]),
                    )
                {
                    native_library_search(&mut rustc_flags, &rust_lib);
                }
                native_library_search(&mut rustc_flags, &usr_lib);
                native_library_search(&mut rustc_flags, &sdk.join("lib"));
                if self.target.os == crate::targets::TargetOs::Android {
                    let api21 = usr_lib.join("21");
                    native_library_search(&mut rustc_flags, &api21);
                }
            } else if self.target.os == crate::targets::TargetOs::Windows {
                let usr_lib = sdk.join("usr").join("lib");
                if self.target.env == crate::targets::TargetEnv::Musl
                    && let Some(rust_lib) = musl_self_contained_dir(
                        &cwd,
                        self.target,
                        &encoded_flags(existing, plain, &[]),
                    )
                {
                    native_library_search(&mut rustc_flags, &rust_lib);
                }
                native_library_search(&mut rustc_flags, &usr_lib);
            } else if matches!(
                self.target.os,
                crate::targets::TargetOs::None | crate::targets::TargetOs::Wasi
            ) {
                // These targets use rustc's self-contained linker. Make optional SDK
                // libraries discoverable without replacing rustc's own sysroot.
                let lib = sdk.join("lib");
                let mut target_lib = lib.join(triple);
                if triple == "wasm32-wasip1" && !target_lib.is_dir() {
                    target_lib = lib.join("wasm32-wasi");
                }
                for dir in [target_lib, lib, sdk.join("usr/lib")] {
                    native_library_search(&mut rustc_flags, &dir);
                }
            }
        }

        if fallback_clang.is_some() {
            rustc_flags.push(format!("-C link-arg=--target={clang_target}"));
            rustc_flags.push("-C link-arg=-Wno-unused-command-line-argument".to_string());
            if self.target.lld_supported() {
                rustc_flags.push("-C link-arg=-fuse-ld=lld".to_string());
            } else if let Some(ld) = self
                .target
                .tool_prefix()
                .and_then(|prefix| find_executable(&format!("{prefix}-ld")))
            {
                rustc_flags.push(format!("-C link-arg=--ld-path={}", ld.display()));
                if let Some(sdk) = &maybe_sdk {
                    rustc_flags.push(format!(
                        "-C link-arg=-Wl,-rpath-link,{}",
                        sdk.join("usr/lib").display()
                    ));
                }
            } else {
                anyhow::bail!(
                    "{triple} requires GNU binutils: install {}-ld (or configure a target C compiler with CARGO_TARGET_{key}_LINKER)",
                    self.target.tool_prefix().unwrap_or_default()
                );
            }
        }
        if !rustc_flags.is_empty() {
            cmd.env(
                "CARGO_ENCODED_RUSTFLAGS",
                encoded_flags(existing, plain, &rustc_flags),
            );
        }

        if matches!(subcommand, "test" | "run" | "bench") {
            let runner_var = format!("CARGO_TARGET_{key}_RUNNER");
            let tc = self.config.get_target(triple);
            let explicit_sysroot = tc.and_then(|t| t.sysroot.as_deref());
            let sysroot_path = explicit_sysroot.or(maybe_sdk.as_deref());
            if std::env::var_os(&runner_var).is_none()
                && let Some(runner) = qemu::host_runner_command(
                    self.target,
                    tc.and_then(|t| t.runner.as_deref()),
                    sysroot_path,
                )
            {
                ui::trace(format!("{runner_var}={runner}"));
                cmd.env(runner_var, runner);
            }
        }

        Ok(cmd)
    }

    pub fn execute(&self, subcommand: &str, extra_args: &[String]) -> Result<i32> {
        let mut cmd = self.command(subcommand, extra_args)?;
        ui::trace(format!("{cmd:?}"));
        Ok(cmd.status()?.code().unwrap_or(1))
    }
}

/// An SDK supplies the startup files itself. Without a target C compiler, invoking the
/// host's cc would select host startup objects before hyprlnk sees the target inputs.
fn sdk_linker_flavor(target: &TargetInfo, has_sdk: bool, has_driver: bool) -> Option<&'static str> {
    if has_sdk && !has_driver && target.os == crate::targets::TargetOs::Linux {
        Some("ld.lld")
    } else {
        hyprlnk_driver::rustc_linker_flavor(&target.triple)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkg_config_uses_target_sdk_without_leaking_host_paths() {
        let target = TargetInfo::parse("aarch64-unknown-linux-gnu");
        let sdk = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("unused");
        cmd.env_remove("PKG_CONFIG");
        cmd.env_remove("PKG_CONFIG_SYSROOT_DIR");
        cmd.env("PKG_CONFIG_PATH", "host-path");
        cmd.env("PKG_CONFIG_LIBDIR", "host-libdir");

        pkg_config_defaults(&mut cmd, &target, sdk.path()).unwrap();

        let child_env: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        let value = |key| child_env[std::ffi::OsStr::new(key)].unwrap();
        assert_eq!(value("PKG_CONFIG_PATH"), "host-path");
        assert_eq!(value("PKG_CONFIG_LIBDIR"), "host-libdir");
        assert_eq!(value("PKG_CONFIG_PATH_aarch64_unknown_linux_gnu"), "");
        assert_eq!(
            value("PKG_CONFIG_SYSROOT_DIR_aarch64_unknown_linux_gnu"),
            sdk.path()
        );
        let paths = std::env::split_paths(value("PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu"));
        assert!(
            paths
                .into_iter()
                .any(|path| path == sdk.path().join("usr/lib/aarch64-linux-gnu/pkgconfig"))
        );
    }

    #[test]
    fn pkg_config_respects_a_configured_target_tool() {
        let target = TargetInfo::parse("aarch64-unknown-linux-gnu");
        let mut cmd = Command::new("unused");
        cmd.env("TARGET_PKG_CONFIG", "custom-pkg-config");
        pkg_config_defaults(&mut cmd, &target, Path::new("sdk")).unwrap();
        assert_eq!(cmd.get_envs().count(), 1);
    }

    #[test]
    fn encoded_flags_preserve_existing_tokens_and_sdk_spaces() {
        let encoded = encoded_flags(
            Some("--cfg\x1ffeature=\"hello there\""),
            Some("ignored"),
            &["-C link-arg=--sysroot=/SDK path".into()],
        );
        assert_eq!(
            encoded.split('\x1f').collect::<Vec<_>>(),
            [
                "--cfg",
                "feature=\"hello there\"",
                "-C",
                "link-arg=--sysroot=/SDK path"
            ]
        );
    }
    #[test]
    fn explicit_native_tool_and_flags_are_preserved() {
        let mut cmd = Command::new("unused");
        cmd.env("CC_aarch64_unknown_linux_gnu", "custom-gcc");
        cmd.env("CFLAGS_aarch64_unknown_linux_gnu", "--sysroot=/custom");
        native_defaults(
            &mut cmd,
            "aarch64-unknown-linux-gnu",
            "CC",
            "CFLAGS",
            Path::new("clang"),
            "aarch64-unknown-linux-gnu",
            "--target=other",
        )
        .unwrap();
        assert_eq!(
            command_env(&cmd, "CC_aarch64_unknown_linux_gnu").unwrap(),
            "custom-gcc"
        );
        assert_eq!(
            command_env(&cmd, "CFLAGS_aarch64_unknown_linux_gnu").unwrap(),
            "--sysroot=/custom"
        );
        assert_eq!(shell_argument("SDK's path"), "'SDK'\\''s path'");
    }

    #[test]
    fn cross_sdk_links_without_the_host_c_runtime() {
        let target = TargetInfo::parse("aarch64-unknown-linux-gnu");
        assert_eq!(sdk_linker_flavor(&target, true, false), Some("ld.lld"));
        assert_eq!(
            sdk_linker_flavor(&target, true, true),
            hyprlnk_driver::rustc_linker_flavor(&target.triple)
        );
        assert_eq!(
            sdk_linker_flavor(&target, false, false),
            hyprlnk_driver::rustc_linker_flavor(&target.triple)
        );
        let apple = TargetInfo::parse("aarch64-apple-darwin");
        assert_eq!(sdk_linker_flavor(&apple, true, false), Some("ld64.lld"));
        let windows = TargetInfo::parse("aarch64-pc-windows-msvc");
        assert_eq!(sdk_linker_flavor(&windows, true, false), None);
    }

    #[test]
    fn env_keys() {
        assert_eq!(
            target_env_key("aarch64-unknown-linux-gnu"),
            "AARCH64_UNKNOWN_LINUX_GNU"
        );
        assert_eq!(
            target_env_key("thumbv8m.main-none-eabi"),
            "THUMBV8M_MAIN_NONE_EABI"
        );
    }

    #[test]
    fn igel_gets_no_linker_flags_from_hyprcross() {
        let target = TargetInfo::parse(crate::targets::current_host_triple());
        let builder = Builder {
            kind: BuilderKind::Igel,
            path: "igl".into(),
        };
        let config = Config::default();
        let engine = DirectEngine::new(&target, &config, &builder, true);
        let cmd = engine.command("build", &[]).unwrap();
        let envs: Vec<_> = cmd
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(
            !envs
                .iter()
                .any(|k| k == "RUSTFLAGS" || k.ends_with("_RUSTFLAGS") || k.ends_with("_LINKER")),
            "Igel links with its own hyprlnk and keeps its cache: {envs:?}"
        );
    }
}
