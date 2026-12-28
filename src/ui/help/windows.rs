/// Opens a web page in the user's browser. Windows gets the address itself, not a command line, and
/// anything but `https` is refused, so that this can never start a program.
pub fn open_in_browser(url: &str) -> bool {
    use std::ptr::null;
    use windows_sys::{
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        w,
    };
    if !url.starts_with("https://") {
        return false;
    }
    let wide: Vec<u16> = url.encode_utf16().chain([0]).collect();
    // SAFETY: both strings end with a zero and live until the call returns.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            w!("open"),
            wide.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    // Up to 32 is an error.
    result as isize > 32
}
