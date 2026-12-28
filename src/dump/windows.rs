use std::io;

/// The release exe is not a console program: a redirect works, but a terminal must be attached.
pub fn connect_output() -> io::Result<()> {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType},
        System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE, SetStdHandle,
        },
    };
    // SAFETY: these calls take no pointers, and an invalid handle only makes them fail.
    unsafe {
        let given = GetStdHandle(STD_OUTPUT_HANDLE);
        let kind = GetFileType(given);
        if matches!(kind, FILE_TYPE_DISK | FILE_TYPE_PIPE) {
            return Ok(());
        }
        // Fails if there is a console already, which is fine.
        AttachConsole(ATTACH_PARENT_PROCESS);
        let output = if kind == FILE_TYPE_CHAR {
            given
        } else {
            let console = std::fs::File::options()
                .read(true)
                .write(true)
                .open("CONOUT$")?;
            console.into_raw_handle()
        };
        if SetStdHandle(STD_OUTPUT_HANDLE, output) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
