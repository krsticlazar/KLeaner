use crate::store::checked_directory;
use std::{fs::File, io, path::Path};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE},
    System::Threading::CreateMutexW,
};

/// The existence of a named mutex identifies an active lock across installations and
/// Windows sessions. Replacement still requires native ACL, sharing and crash verification.
pub(crate) struct StorageLock {
    _held: Vec<(File, Mutex)>,
}

impl StorageLock {
    pub(crate) fn acquire(paths: &[&Path]) -> io::Result<Self> {
        let mut directories = paths
            .iter()
            .map(|&path| checked_directory(path, path).map(|(file, id)| (id, path, file)))
            .collect::<io::Result<Vec<_>>>()?;
        directories.sort_by_key(|(id, _, _)| *id);
        directories.dedup_by_key(|(id, _, _)| *id);
        let mut held = Vec::with_capacity(directories.len());
        for (id, path, directory) in directories {
            let lock = Mutex::acquire(&format!(
                "Global\\KLeaner-storage-{:x}-{:x}",
                id.device, id.file
            ))?;
            if checked_directory(path, path)?.1 != id {
                return Err(io::Error::other("the storage directory changed"));
            }
            held.push((directory, lock));
        }
        Ok(Self { _held: held })
    }
}

struct Mutex(HANDLE);

impl Mutex {
    fn acquire(name: &str) -> io::Result<Self> {
        let name: Vec<_> = name.encode_utf16().chain([0]).collect();
        // SAFETY: the name is zero-terminated and the default security descriptor is requested.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let guard = Self(handle);
        // SAFETY: reads the status of CreateMutexW on this thread.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another KLeaner window holds the storage lock",
            ));
        }
        Ok(guard)
    }
}

impl Drop for Mutex {
    fn drop(&mut self) {
        // SAFETY: the guard owns the live handle and closes it once.
        unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
#[test]
fn a_second_window_cannot_acquire_the_same_directory() {
    let temp = tempfile::tempdir().unwrap();
    let lock = StorageLock::acquire(&[temp.path()]).unwrap();
    assert_eq!(
        StorageLock::acquire(&[temp.path()]).err().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(lock);
    assert!(StorageLock::acquire(&[temp.path()]).is_ok());
}
