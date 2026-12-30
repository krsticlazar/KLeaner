use crate::{
    model::Provider,
    proc::{
        Processes,
        linux::{OpenFiles, unchanged},
    },
    store::{self, Identity, checked_directory, checked_file_at},
};
use rustix::fs::{self as sys, AtFlags, FlockOperation};
use std::{
    collections::BTreeMap,
    fs::{File, Metadata},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

fn owned(metadata: &Metadata) -> bool {
    metadata.uid() == rustix::process::geteuid().as_raw()
}

struct Directory {
    path: PathBuf,
    file: File,
    identity: Identity,
}

impl Directory {
    fn check(&self) -> io::Result<()> {
        let (_, identity) = checked_directory(&self.path, &self.path)?;
        if self.identity != identity {
            return Err(refused("the storage directory changed"));
        }
        Ok(())
    }

    fn check_private(&self) -> io::Result<()> {
        self.check()?;
        if !private_directory(&self.file.metadata()?) {
            return Err(refused("the storage directory is not privately writable"));
        }
        Ok(())
    }
}

pub(crate) fn private_parent(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| refused("missing parent"))?;
    let (dir, _) = checked_directory(parent, parent)?;
    if !private_directory(&dir.metadata()?) {
        return Err(refused("the storage directory is not privately writable"));
    }
    Ok(())
}

fn private_directory(metadata: &Metadata) -> bool {
    owned(metadata) && metadata.mode() & 0o022 == 0
}

/// Lock the actual directories containing all affected resources, including shared DB/log
/// locations. No lock file can be unlinked, and independent installations use the same inode.
pub(crate) struct StorageLock(Vec<Directory>);

impl StorageLock {
    pub(crate) fn acquire(paths: &[&Path]) -> io::Result<Self> {
        let mut directories = BTreeMap::new();
        for &path in paths {
            let (file, identity) = checked_directory(path, path)?;
            directories
                .entry((identity.device, identity.file))
                .or_insert(Directory {
                    path: path.into(),
                    file,
                    identity,
                });
        }
        let mut lock = Self(Vec::with_capacity(directories.len()));
        for dir in directories.into_values() {
            sys::flock(&dir.file, FlockOperation::NonBlockingLockExclusive)?;
            lock.0.push(dir);
        }
        for dir in &lock.0 {
            dir.check()?;
        }
        Ok(lock)
    }

    fn directory(&self, path: &Path) -> io::Result<&Directory> {
        let parent = path.parent().ok_or_else(|| refused("missing parent"))?;
        let (directory, identity) = checked_directory(parent, parent)?;
        if !private_directory(&directory.metadata()?) {
            return Err(refused("the storage directory is not privately writable"));
        }
        self.0
            .iter()
            .find(|dir| dir.identity == identity)
            .ok_or_else(|| refused("the file's directory is not locked"))
    }
}

impl Drop for StorageLock {
    fn drop(&mut self) {
        for dir in self.0.iter().rev() {
            // flock belongs to the open file description. A child between fork and exec
            // can still hold it despite CLOEXEC, so unlock before dropping the descriptor.
            let _ = sys::flock(&dir.file, FlockOperation::Unlock);
        }
    }
}

fn check_marker(file: &File, metadata: &Metadata) -> io::Result<()> {
    let mode = metadata.mode() & 0o7777;
    let denied = || refused("the file's security metadata could not be verified");
    if !owned(metadata) || mode & 0o7133 != 0 || mode & 0o600 != 0o600 {
        return Err(denied());
    }
    let mut names = [0; 128];
    let count = sys::flistxattr(file, &mut names[..])?;
    match &names[..count] {
        b"" => {}
        b"security.selinux\0" => {
            let mut label = [0; 512];
            sys::fgetxattr(file, "security.selinux", &mut label[..])?;
        }
        _ => return Err(denied()),
    }
    sys::ioctl_getflags(file)?;
    Ok(())
}

/// Capture the empty marker's identity and timestamp for the guarded unlink.
pub(crate) struct MarkerSnapshot {
    directory: Identity,
    file: Identity,
    stamp: Metadata,
}

impl MarkerSnapshot {
    pub(crate) fn read(root: &Path, path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or_else(|| refused("missing parent"))?;
        let (_, directory) = checked_directory(root, parent)?;
        let (input, file) = store::checked_file(root, path)?;
        let stamp = input.metadata()?;
        if stamp.len() != 0 {
            return Err(refused("the capability marker is not empty"));
        }
        check_marker(&input, &stamp)?;
        let (_, after) = store::checked_file(root, path)?;
        if after != file || !unchanged(&stamp, &input.metadata()?) {
            return Err(refused("the source changed during review"));
        }
        Ok(Self {
            directory,
            file,
            stamp,
        })
    }
}

fn codex_closed() -> io::Result<()> {
    let processes = Processes::read();
    if !processes.readable()
        || !processes.running(Provider::Codex).is_empty()
        || processes.desktop_app(Provider::Codex).is_some()
    {
        return Err(refused("the provider may be open"));
    }
    Ok(())
}

fn closed_file(file: &File) -> io::Result<()> {
    codex_closed()?;
    if OpenFiles::read_for_write(file.as_raw_fd())?.contains(&file.metadata()?) {
        return Err(refused("the file may be open"));
    }
    Ok(())
}

/// No replacement or recursive removal: only the still-empty, exact same reviewed inode.
pub(crate) fn remove_marker(
    lock: &StorageLock,
    path: &Path,
    expected: &MarkerSnapshot,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let dir = lock.directory(path)?;
    let name = path
        .file_name()
        .ok_or_else(|| refused("missing file name"))?;
    let open = || checked_file_at(&dir.file, dir.identity, name);
    let (file, id) = open()?;
    check()?;
    closed_file(&file)?;
    dir.check_private()?;
    let (now, identity) = open()?;
    if expected.directory != dir.identity
        || expected.file != id
        || id != identity
        || !unchanged(&expected.stamp, &file.metadata()?)
        || !unchanged(&expected.stamp, &now.metadata()?)
        || expected.stamp.len() != 0
    {
        return Err(refused("the capability marker changed"));
    }
    sys::unlinkat(&dir.file, name, AtFlags::empty())?;
    dir.file.sync_all()?;
    if !open().is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
        return Err(refused("the capability marker did not stay removed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::{Read, Write},
        process::Command,
    };

    #[test]
    fn child() {
        let Some(path) = std::env::var_os("KLEANER_MUTATION_TEST") else {
            return;
        };
        let root = Path::new(&path);
        assert_eq!(
            StorageLock::acquire(&[root]).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn separate_processes_share_the_storage_lock() {
        let temp = tempfile::tempdir().unwrap();
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        let lock = StorageLock::acquire(&[temp.path(), &other, &temp.path().join(".")]).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "execute::mutation::linux::tests::child"])
            .env("KLEANER_MUTATION_TEST", temp.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(StorageLock::acquire(&[&other]).is_err());
        drop(lock);
        assert!(StorageLock::acquire(&[temp.path(), &other]).is_ok());
    }

    #[test]
    fn dropping_the_guard_unlocks_even_with_a_child_between_fork_and_exec() {
        use std::{
            os::unix::{net::UnixStream, process::CommandExt},
            process::Stdio,
            thread,
            time::Duration,
        };

        let temp = tempfile::tempdir().unwrap();
        let lock = StorageLock::acquire(&[temp.path()]).unwrap();
        let (mut parent, child) = UnixStream::pair().unwrap();
        let timeout = Some(Duration::from_secs(10));
        parent.set_read_timeout(timeout).unwrap();
        child.set_read_timeout(timeout).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--list",
                "--exact",
                "execute::mutation::linux::tests::child",
            ])
            .stdout(Stdio::null());

        let runner = thread::spawn(move || {
            let fd = child.as_raw_fd();
            // SAFETY: this hook uses async-signal-safe I/O on a live socket. It runs before
            // exec closes the directory descriptor inherited from the parent.
            unsafe {
                command.pre_exec(move || {
                    let mut byte = 1u8;
                    if libc::write(fd, (&raw const byte).cast(), 1) != 1
                        || libc::read(fd, (&raw mut byte).cast(), 1) != 1
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let status = command.status();
            drop(child);
            status
        });

        parent.read_exact(&mut [0]).unwrap();
        let while_held = StorageLock::acquire(&[temp.path()]);
        drop(lock);
        let after_drop = StorageLock::acquire(&[temp.path()]);
        parent.write_all(&[1]).unwrap();
        assert!(runner.join().unwrap().unwrap().success());
        assert_eq!(while_held.err().unwrap().kind(), io::ErrorKind::WouldBlock);
        assert!(after_drop.is_ok(), "the forked child prolonged the lock");
    }
}
