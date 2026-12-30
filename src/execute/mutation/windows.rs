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

#[cfg(test)]
#[test]
fn shared_cleanup_is_disabled_with_a_deny_share_handle_and_keeps_the_acl() {
    use crate::{
        model::Provider,
        plan::{
            Request, Version,
            tests::{A, Fixture, write},
        },
        residue,
    };
    use std::{
        fs,
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
        ptr,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, GetFileSecurityW,
        OWNER_SECURITY_INFORMATION,
    };

    fn descriptor(path: &Path) -> Vec<u8> {
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let info =
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut bytes = 0;
        // SAFETY: the path is terminated. The first call asks for the required buffer length.
        unsafe { GetFileSecurityW(wide.as_ptr(), info, ptr::null_mut(), 0, &mut bytes) };
        assert!(bytes > 0);
        let mut buffer = vec![0; bytes as usize];
        // SAFETY: the buffer and output length have the size supplied to GetFileSecurityW.
        let success = unsafe {
            GetFileSecurityW(
                wide.as_ptr(),
                info,
                buffer.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        };
        assert_ne!(success, 0, "{}", io::Error::last_os_error());
        buffer.truncate(bytes as usize);
        buffer
    }

    let fixture = Fixture::new();
    fixture.claude_project();
    let path = fixture.home("history.jsonl");
    let original = format!(r#"{{"sessionId":"{A}","display":"fixture","timestamp":1}}"#);
    write(&path, &original);
    let security = descriptor(&path);
    let locked = fs::File::options()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let [_, data] = fixture.collect();
    let ids = [A.to_owned()];
    let version = Some(Version(2, 1, 358));
    let delete = crate::plan::plan(
        &data,
        version,
        &Request::Delete(&ids),
        &crate::plan::check_paths,
    );
    assert!(delete.operations[0].shared_changes.is_empty());
    let orphan = crate::plan::plan(
        &data,
        version,
        &Request::CleanOrphans(&ids),
        &crate::plan::check_paths,
    );
    assert!(orphan.operations.is_empty() && !orphan.blocked.is_empty());
    assert!(!residue::tested(Provider::Codex, Some(Version(0, 180, 0))));
    drop(locked);
    assert_eq!(descriptor(&path), security);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert_eq!(residue::interrupted(path.parent().unwrap()).count(), 0);
}
