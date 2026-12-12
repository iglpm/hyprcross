unsafe extern "C" {
    fn native_answer() -> i32;
}

#[cfg(target_os = "macos")]
#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecRandomCopyBytes(random: *const u8, count: usize, bytes: *mut u8) -> i32;
}

fn main() {
    assert_eq!(unsafe { native_answer() }, 9);
    #[cfg(target_os = "macos")]
    {
        let mut byte = 0;
        assert_eq!(
            unsafe { SecRandomCopyBytes(std::ptr::null(), 1, &mut byte) },
            0
        );
    }
}
