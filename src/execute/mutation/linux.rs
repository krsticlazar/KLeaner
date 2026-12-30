use crate::{
    model::Provider,
    proc::{
        Processes,
        linux::{OpenFiles, unchanged},
    },
    store::{self, Identity, checked_directory, checked_file_at, physical},
};
use rustix::fs::{self as sys, AtFlags, CWD, FlockOperation, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, Metadata, Permissions},
    io::{self, Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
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

#[derive(PartialEq, Eq)]
struct Security {
    owner: u32,
    group: u32,
    mode: u32,
    flags: u32,
    label: Option<Vec<u8>>,
}

fn security(file: &File) -> io::Result<Security> {
    let metadata = file.metadata()?;
    let mode = metadata.mode() & 0o7777;
    // Refuse special modes, shared writers, read-only files and extended attributes
    // that cannot be preserved. A default SELinux label is safe only if it matches exactly.
    let denied = || refused("the file's security metadata cannot be preserved safely");
    if !owned(&metadata) || mode & 0o7133 != 0 || mode & 0o600 != 0o600 {
        return Err(denied());
    }
    let mut names = [0; 128];
    let count = sys::flistxattr(file, &mut names[..])?;
    let label = match &names[..count] {
        b"" => None,
        b"security.selinux\0" => {
            let mut label = [0; 512];
            let count = sys::fgetxattr(file, "security.selinux", &mut label[..])?;
            Some(label[..count].to_vec())
        }
        _ => return Err(denied()),
    };
    Ok(Security {
        owner: metadata.uid(),
        group: metadata.gid(),
        mode,
        label,
        flags: sys::ioctl_getflags(file)?.bits(),
    })
}

fn digest(file: &mut File) -> io::Result<[u8; 32]> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    file.rewind()?;
    Ok(hash.finalize().into())
}

const STAGE: &str = ".kleaner-rewrite";

/// The bytes and identity seen at review. Reopen under the storage lock at execution.
pub(crate) struct Snapshot {
    directory: Identity,
    file: Identity,
    stamp: Metadata,
    security: Security,
    bytes: [u8; 32],
}

impl Snapshot {
    pub(crate) fn read(root: &Path, path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or_else(|| refused("missing parent"))?;
        let (_, directory) = checked_directory(root, parent)?;
        let (mut input, file) = store::checked_file(root, path)?;
        let stamp = input.metadata()?;
        let security = security(&input)?;
        let bytes = digest(&mut input)?;
        let (_, after) = store::checked_file(root, path)?;
        if after != file || !unchanged(&stamp, &input.metadata()?) {
            return Err(refused("the source changed during review"));
        }
        Ok(Self {
            directory,
            file,
            stamp,
            security,
            bytes,
        })
    }
}

#[derive(Debug)]
pub(crate) enum ReplaceError {
    /// The helper did not replace the original.
    Before(io::Error),
    /// Rename succeeded. The caller must report the actual state and refresh the inventory.
    After(io::Error),
}

impl From<io::Error> for ReplaceError {
    fn from(error: io::Error) -> Self {
        Self::Before(error)
    }
}

pub(crate) fn replace(
    lock: &StorageLock,
    provider: Provider,
    path: &Path,
    expected: &Snapshot,
    write: impl FnOnce(&mut dyn Read, &mut dyn Write) -> io::Result<()>,
    verify: impl Fn(&mut dyn Read) -> io::Result<()>,
    provider_locks: impl Fn() -> io::Result<()>,
) -> Result<(), ReplaceError> {
    let closed = |file: &File| {
        provider_locks()?;
        closed_file(provider, file)
    };
    replace_with(
        lock,
        path,
        expected,
        write,
        verify,
        closed,
        &Steps::default(),
    )
}

pub(crate) fn provider_closed(provider: Provider) -> io::Result<()> {
    let processes = Processes::read();
    if !processes.readable()
        || !processes.running(provider).is_empty()
        || processes.desktop_app(provider).is_some()
        || (provider == Provider::Claude && processes.claude_running().is_some())
    {
        return Err(refused("the provider may be open"));
    }
    Ok(())
}

pub(crate) fn closed_file(provider: Provider, file: &File) -> io::Result<()> {
    provider_closed(provider)?;
    if OpenFiles::read_for_write(file.as_raw_fd())?.contains(&file.metadata()?) {
        return Err(refused("the file may be open"));
    }
    Ok(())
}

/// No replacement or recursive removal: only the still-empty, exact same reviewed inode.
pub(crate) fn remove_marker(
    lock: &StorageLock,
    path: &Path,
    expected: &Snapshot,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let dir = lock.directory(path)?;
    let name = path
        .file_name()
        .ok_or_else(|| refused("missing file name"))?;
    let open = || checked_file_at(&dir.file, dir.identity, name);
    let (file, id) = open()?;
    check()?;
    closed_file(Provider::Codex, &file)?;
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

pub(crate) fn database_file(lock: &StorageLock, path: &Path) -> io::Result<(File, Identity)> {
    let dir = lock.directory(path)?;
    dir.check_private()?;
    let name = path
        .file_name()
        .ok_or_else(|| refused("missing database name"))?;
    let (file, identity) = checked_file_at(&dir.file, dir.identity, name)?;
    security(&file)?;
    closed_file(Provider::Codex, &file)?;
    Ok((file, identity))
}

/// During SQLite's transaction never open and close an extra descriptor on the database:
/// on Unix this can release the process's SQLite locks.
pub(crate) fn database_unchanged(
    lock: &StorageLock,
    path: &Path,
    identity: Identity,
) -> io::Result<()> {
    let dir = lock.directory(path)?;
    dir.check_private()?;
    let leaf = store::entry_metadata(path)?;
    if !leaf.is_file()
        || !owned(&leaf)
        || leaf.nlink() != 1
        || u128::from(leaf.ino()) != identity.file
        || leaf.dev() != identity.device
    {
        return Err(refused("the database was replaced"));
    }
    provider_closed(Provider::Codex)
}

type Check = fn(&File) -> io::Result<()>;
type Rename = fn(&File, &std::ffi::OsStr, &std::ffi::OsStr) -> io::Result<()>;

struct Steps {
    stage_sync: Check,
    rename: Rename,
    directory_sync: Check,
}

impl Default for Steps {
    fn default() -> Self {
        Self {
            stage_sync: File::sync_all,
            rename: |dir, stage, name| Ok(sys::renameat(dir, stage, dir, name)?),
            directory_sync: File::sync_all,
        }
    }
}

fn replace_with(
    lock: &StorageLock,
    path: &Path,
    expected: &Snapshot,
    write: impl FnOnce(&mut dyn Read, &mut dyn Write) -> io::Result<()>,
    verify: impl Fn(&mut dyn Read) -> io::Result<()>,
    closed: impl Fn(&File) -> io::Result<()>,
    steps: &Steps,
) -> Result<(), ReplaceError> {
    let dir = lock.directory(path)?;
    let name = path
        .file_name()
        .ok_or_else(|| refused("missing file name"))?;
    if dir.identity != expected.directory
        || name.to_str().is_some_and(|name| name.starts_with(STAGE))
        || store::is_secret(Path::new(name))
    {
        return Err(refused("the source is outside the reviewed storage").into());
    }
    let open = || checked_file_at(&dir.file, dir.identity, name);
    let (mut input, identity) = open()?;
    let check_location = |file: &File| {
        dir.check_private()?;
        if open()?.1 != identity
            || identity != expected.file
            || !unchanged(&expected.stamp, &file.metadata()?)
        {
            return Err(refused("the source changed since review"));
        }
        Ok(())
    };
    let check_contents = |file: &mut File| {
        if security(file)? != expected.security || digest(file)? != expected.bytes {
            return Err(refused("the source contents changed since review"));
        }
        Ok(())
    };
    closed(&input)?;
    check_location(&input)?;
    check_contents(&mut input)?;
    check_location(&input)?;

    // The stage has no name during the potentially long write, verify and sync. A crash
    // there closes it automatically. The exclusive link is needed only for the rename.
    let flags = OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC;
    let mut stage = File::from(
        sys::openat(&dir.file, ".", flags, Mode::RUSR | Mode::WUSR).map_err(io::Error::from)?,
    );
    write(&mut input, &mut stage)?;
    stage.flush()?;
    stage.rewind()?;
    verify(&mut stage)?;
    let bytes = digest(&mut stage)?;
    let Security { group, mode, .. } = expected.security;
    if stage.metadata()?.gid() != group {
        sys::fchown(&stage, None, Some(rustix::process::Gid::from_raw(group)))
            .map_err(io::Error::from)?;
    }
    stage.set_permissions(Permissions::from_mode(mode))?;
    if security(&stage)? != expected.security {
        return Err(refused("the stage does not preserve the source's security metadata").into());
    }
    (steps.stage_sync)(&stage)?;
    check_contents(&mut input)?;
    closed(&input)?;
    check_location(&input)?;
    let stage_identity = physical(&stage)?;
    // Publish under a unique inode-specific name. A crash after linkat can leave this
    // name, but a later edit need not guess who made it or replace that entry.
    let published = format!("{STAGE}-{}-{}", std::process::id(), stage_identity.file);
    let published = std::ffi::OsStr::new(&published);
    sys::linkat(
        CWD,
        format!("/proc/self/fd/{}", stage.as_raw_fd()),
        &dir.file,
        published,
        AtFlags::SYMLINK_FOLLOW,
    )
    .map_err(io::Error::from)?;
    let rename = || {
        check_location(&input)?;
        if checked_file_at(&dir.file, dir.identity, published)?.1 != stage_identity {
            return Err(refused("the staged file was replaced"));
        }
        (steps.rename)(&dir.file, published, name)
    };
    if let Err(error) = rename() {
        if checked_file_at(&dir.file, dir.identity, published)
            .is_ok_and(|(_, id)| id == stage_identity)
        {
            sys::unlinkat(&dir.file, published, AtFlags::empty()).map_err(io::Error::from)?;
        }
        return Err(error.into());
    }
    let sync = (steps.directory_sync)(&dir.file);
    let verify_installed = || {
        dir.check_private()?;
        let (mut installed, id) = open()?;
        let installed_stamp = installed.metadata()?;
        if id != stage_identity
            || security(&installed)? != expected.security
            || digest(&mut installed)? != bytes
        {
            return Err(refused(
                "the installed file differs from the verified stage",
            ));
        }
        verify(&mut installed)?;
        dir.check_private()?;
        let (now, id) = open()?;
        if id != stage_identity || !unchanged(&installed_stamp, &now.metadata()?) {
            return Err(refused("the installed file changed during verification"));
        }
        Ok(())
    };
    verify_installed().and(sync).map_err(ReplaceError::After)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, process::Command};

    fn fixture() -> (tempfile::TempDir, PathBuf, Snapshot) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history");
        fs::write(&path, b"keep\r\nremove\nlast").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        let snapshot = Snapshot::read(temp.path(), &path).unwrap();
        (temp, path, snapshot)
    }

    fn write(input: &mut dyn Read, output: &mut dyn Write) -> io::Result<()> {
        let mut source = Vec::new();
        input.read_to_end(&mut source)?;
        assert_eq!(source, b"keep\r\nremove\nlast");
        output.write_all(b"keep\r\nlast")
    }

    fn verify(input: &mut dyn Read) -> io::Result<()> {
        let mut found = Vec::new();
        input.read_to_end(&mut found)?;
        (found == b"keep\r\nlast")
            .then_some(())
            .ok_or_else(|| io::Error::other("survivors differ"))
    }

    fn edit(path: &Path, snapshot: &Snapshot, steps: &Steps) -> Result<(), ReplaceError> {
        let lock = StorageLock::acquire(&[path.parent().unwrap()]).unwrap();
        replace_with(&lock, path, snapshot, write, verify, |_| Ok(()), steps)
    }

    #[test]
    fn child() {
        let Some(path) = std::env::var_os("KLEANER_MUTATION_TEST") else {
            return;
        };
        let path = Path::new(&path);
        let root = path.parent().unwrap();
        let lock = StorageLock::acquire(&[root]);
        if std::env::var_os("KLEANER_MUTATION_INTERRUPT").is_none() {
            assert_eq!(lock.err().unwrap().kind(), io::ErrorKind::WouldBlock);
            return;
        }
        let old = Snapshot::read(root, path).unwrap();
        let steps = if std::env::var_os("KLEANER_MUTATION_INTERRUPT").as_deref()
            == Some("published".as_ref())
        {
            Steps {
                // A process exit here leaves the exclusive publish name behind.
                rename: |_, _, _| std::process::exit(43),
                ..Steps::default()
            }
        } else {
            Steps {
                stage_sync: |file| {
                    file.sync_all()?;
                    std::process::exit(42);
                },
                ..Steps::default()
            }
        };
        replace_with(
            &lock.unwrap(),
            path,
            &old,
            write,
            verify,
            |_| Ok(()),
            &steps,
        )
        .unwrap();
        panic!("the stage was not interrupted");
    }

    fn child_process(path: &Path) -> Command {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "execute::mutation::linux::tests::child"])
            .env("KLEANER_MUTATION_TEST", path);
        child
    }

    #[test]
    fn separate_windows_share_the_storage_lock_and_interruption_discards_the_stage() {
        let (temp, path, before) = fixture();
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        let lock = StorageLock::acquire(&[temp.path(), &other, &temp.path().join(".")]).unwrap();
        assert!(child_process(&path).status().unwrap().success());
        assert!(StorageLock::acquire(&[&other]).is_err());
        drop(lock);
        assert_eq!(
            child_process(&path)
                .env("KLEANER_MUTATION_INTERRUPT", "1")
                .status()
                .unwrap()
                .code(),
            Some(42)
        );
        assert_eq!(fs::read(&path).unwrap(), b"keep\r\nremove\nlast");
        assert!(!temp.path().join(STAGE).exists());
        edit(&path, &before, &Steps::default()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"keep\r\nlast");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
        assert_eq!(temp.path().read_dir().unwrap().count(), 2);
    }

    #[test]
    fn an_interrupted_publication_does_not_block_the_next_edit() {
        let (temp, path, before) = fixture();
        assert_eq!(
            child_process(&path)
                .env("KLEANER_MUTATION_INTERRUPT", "published")
                .status()
                .unwrap()
                .code(),
            Some(43)
        );
        let staged: Vec<_> = crate::residue::interrupted(temp.path()).collect();
        assert_eq!(staged.len(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"keep\r\nremove\nlast");
        edit(&path, &before, &Steps::default()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"keep\r\nlast");
        assert_eq!(
            crate::residue::interrupted(temp.path()).collect::<Vec<_>>(),
            staged
        );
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

    #[test]
    fn changes_and_links_refuse_replacement() {
        let (temp, path, before) = fixture();
        let other = temp.path().join("other");
        fs::hard_link(&path, &other).unwrap();
        assert!(Snapshot::read(temp.path(), &path).is_err());
        fs::remove_file(&other).unwrap();
        fs::rename(&path, &other).unwrap();
        symlink(&other, &path).unwrap();
        assert!(Snapshot::read(temp.path(), &path).is_err());
        assert!(Snapshot::read(&path, &other).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"keep\r\nremove\nlast").unwrap();
        File::open(&path)
            .unwrap()
            .set_modified(before.stamp.modified().unwrap())
            .unwrap();
        assert!(matches!(
            edit(&path, &before, &Steps::default()),
            Err(ReplaceError::Before(_))
        ));
        let snapshot = Snapshot::read(temp.path(), &path).unwrap();
        let lock = StorageLock::acquire(&[temp.path()]).unwrap();
        let change = |input: &mut dyn Read, output: &mut dyn Write| {
            write(input, output)?;
            fs::write(&path, b"neighbour appended")
        };
        assert!(matches!(
            replace_with(
                &lock,
                &path,
                &snapshot,
                change,
                verify,
                |_| Ok(()),
                &Steps::default()
            ),
            Err(ReplaceError::Before(_))
        ));
        assert_eq!(fs::read(path).unwrap(), b"neighbour appended");
    }

    #[test]
    fn a_replaced_parent_refuses_publication() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("storage");
        let moved = temp.path().join("old-storage");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("history");
        fs::write(&path, b"keep\r\nremove\nlast").unwrap();
        let snapshot = Snapshot::read(&folder, &path).unwrap();
        let lock = StorageLock::acquire(&[&folder]).unwrap();
        let move_directory = |input: &mut dyn Read, output: &mut dyn Write| {
            write(input, output)?;
            fs::rename(&folder, &moved)?;
            fs::create_dir(&folder)?;
            fs::write(&path, b"unrelated file")
        };
        let result = replace_with(
            &lock,
            &path,
            &snapshot,
            move_directory,
            verify,
            |_| Ok(()),
            &Steps::default(),
        );
        assert!(matches!(result, Err(ReplaceError::Before(_))));
        assert_eq!(
            fs::read(moved.join("history")).unwrap(),
            b"keep\r\nremove\nlast"
        );
        assert_eq!(fs::read(path).unwrap(), b"unrelated file");
        assert!(!moved.join(STAGE).exists());
    }

    #[test]
    fn refuses_unsafe_permissions_and_extended_attributes() {
        let (temp, path, _) = fixture();
        fs::set_permissions(temp.path(), Permissions::from_mode(0o770)).unwrap();
        assert!(StorageLock::acquire(&[temp.path()]).is_ok());
        assert!(private_parent(&path).is_err());
        fs::set_permissions(temp.path(), Permissions::from_mode(0o700)).unwrap();
        for mode in [0o400, 0o660, 0o4640] {
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            assert!(Snapshot::read(temp.path(), &path).is_err());
        }
        fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        let source = File::open(&path).unwrap();
        sys::fsetxattr(
            &source,
            "user.kleaner-test",
            b"metadata",
            sys::XattrFlags::empty(),
        )
        .unwrap();
        assert!(Snapshot::read(temp.path(), &path).is_err());
        assert_eq!(fs::read(path).unwrap(), b"keep\r\nremove\nlast");
    }

    #[test]
    fn failures_before_rename_preserve_source_and_report_later_failures() {
        let (temp, path, before) = fixture();
        let fail = |_: &File| Err(io::Error::other("injected failure"));
        for steps in [
            Steps {
                stage_sync: |_| Err(io::Error::other("flush failed")),
                ..Steps::default()
            },
            Steps {
                rename: |_, _, _| Err(io::Error::other("rename failed")),
                ..Steps::default()
            },
        ] {
            assert!(matches!(
                edit(&path, &before, &steps),
                Err(ReplaceError::Before(_))
            ));
            assert_eq!(fs::read(&path).unwrap(), b"keep\r\nremove\nlast");
            assert!(!temp.path().join(STAGE).exists());
        }
        fs::write(temp.path().join(STAGE), b"foreign").unwrap();
        let steps = Steps {
            directory_sync: fail,
            ..Steps::default()
        };
        assert!(matches!(
            edit(&path, &before, &steps),
            Err(ReplaceError::After(_))
        ));
        assert_eq!(fs::read(path).unwrap(), b"keep\r\nlast");
        assert_eq!(fs::read(temp.path().join(STAGE)).unwrap(), b"foreign");
    }
}
