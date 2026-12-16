// SPDX-License-Identifier: GPL-3.0-or-later
//! Platform opener implementing the existing [`crate::shell::Opener`] trait.
//!
//! Linux keeps the detached `xdg-open` behavior. Windows calls `ShellExecuteW` with the `open`
//! verb and does not wait for the launched application. The GUI still calls only core helpers.

use std::path::Path;

use crate::shell::Opener;

#[derive(Clone, Debug, Default)]
pub struct SystemOpener;

impl SystemOpener {
    pub fn new() -> Self {
        Self
    }
}

impl Opener for SystemOpener {
    fn open(&self, path: &Path) -> Result<(), String> {
        #[cfg(windows)]
        {
            windows_open(path)
        }
        #[cfg(not(windows))]
        {
            crate::shell::CommandOpener::default().open(path)
        }
    }
}

#[cfg(windows)]
fn windows_open(path: &Path) -> Result<(), String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            window: *mut c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
    let operation = wide("open");
    let target: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: all pointers are valid NUL-terminated UTF-16 strings for the duration of the call.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    };
    if result <= 32 {
        return Err(format!(
            "ShellExecuteW could not open {}: code {result}",
            path.display()
        ));
    }
    Ok(())
}
