use super::{Identity, refused};
use rustix::fs::{AtFlags, CWD, Mode, OFlags, StatxFlags, openat, statx};
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::{
    ffi::OsString,
    fs, io,
    os::unix::ffi::OsStringExt,
    path::{Component, Path, PathBuf},
};

/// Check mount points as text before looking at any part of a path from a session or settings.
/// Even canonicalizing the path could trigger an automount.
pub fn on_local_drive(path: &Path) -> bool {
    let Ok(mounts) = fs::read("/proc/self/mountinfo") else {
        return false;
    };
    if !local_mounts(path, &mounts) {
        return false;
    }

    // A link could redirect the rest of the lookup to a different mount.
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        match super::entry_metadata(&prefix) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        }
    }
    true
}

fn local_mounts(path: &Path, mounts: &[u8]) -> bool {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let mut root = false;
    for line in mounts
        .strip_suffix(b"\n")
        .unwrap_or(mounts)
        .split(|&b| b == b'\n')
    {
        let mut fields = line.split(|&b| b == b' ');
        let Some(point) = fields.nth(4).and_then(mount_point) else {
            return false;
        };
        // Mount options are followed by optional fields, then "-" and the filesystem type.
        if fields.next().is_none() || !fields.any(|field| field == b"-") {
            return false;
        }
        let Some(kind) = fields.next() else {
            return false;
        };
        if fields.nth(1).is_none() {
            return false;
        }
        root |= point == Path::new("/");
        // Check every ancestor, including an autofs mount hidden by another mount.
        if path.starts_with(&point)
            && !matches!(
                kind,
                b"ext2"
                    | b"ext3"
                    | b"ext4"
                    | b"xfs"
                    | b"btrfs"
                    | b"tmpfs"
                    | b"ramfs"
                    | b"f2fs"
                    | b"vfat"
                    | b"exfat"
                    | b"ntfs3"
                    | b"zfs"
                    | b"overlay"
            )
        {
            return false;
        }
    }
    root
}

/// mountinfo escapes whitespace and backslashes. Paths need not be UTF-8.
fn mount_point(mut raw: &[u8]) -> Option<PathBuf> {
    if !raw.starts_with(b"/") {
        return None;
    }
    let mut bytes = Vec::with_capacity(raw.len());
    while let Some((&first, rest)) = raw.split_first() {
        raw = rest;
        if first == b'\\' {
            bytes.push(match raw.get(..3)? {
                b"040" => b' ',
                b"011" => b'\t',
                b"012" => b'\n',
                b"134" => b'\\',
                _ => return None,
            });
            raw = &raw[3..];
        } else {
            bytes.push(first);
        }
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

pub(crate) fn physical(file: &File) -> io::Result<Identity> {
    let metadata = file.metadata()?;
    let stat = statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    if stat.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(refused("the mount identity is unknown"));
    }
    Ok(Identity {
        device: metadata.dev(),
        file: metadata.ino().into(),
        mount: stat.stx_mnt_id,
    })
}

pub fn checked_directory(root: &Path, path: &Path) -> io::Result<(File, Identity)> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| refused("outside the root"))?;
    if !on_local_drive(root) {
        return Err(refused("the storage root is not on a verified local path"));
    }
    let mounts = fs::read("/proc/self/mountinfo")?;
    if !local_mounts(path, &mounts) {
        return Err(refused("the storage path is not local"));
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut dir = File::from(openat(CWD, "/", flags, Mode::empty())?);
    for component in root.components().skip(1) {
        dir = File::from(openat(&dir, component.as_os_str(), flags, Mode::empty())?);
    }
    let mut identity = physical(&dir)?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(refused("unexpected storage path"));
        };
        dir = File::from(rustix::fs::openat2(
            &dir,
            name,
            flags,
            Mode::empty(),
            rustix::fs::ResolveFlags::NO_SYMLINKS | rustix::fs::ResolveFlags::NO_XDEV,
        )?);
        let next = physical(&dir)?;
        if (next.device, next.mount) != (identity.device, identity.mount) {
            return Err(refused("the path crosses a mount boundary inside storage"));
        }
        identity = next;
    }
    Ok((dir, identity))
}

pub fn checked_file(root: &Path, path: &Path) -> io::Result<(File, Identity)> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| refused("outside the root"))?;
    if super::is_secret(relative) {
        return Err(refused("credentials are never opened"));
    }
    let parent = path.parent().ok_or_else(|| refused("missing parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| refused("missing file name"))?;
    // Validate the leaf as text before looking at it, too.
    if !local_mounts(path, &fs::read("/proc/self/mountinfo")?) {
        return Err(refused("the storage path is not local"));
    }
    let (dir, identity) = checked_directory(root, parent)?;
    checked_file_at(&dir, identity, name)
}

pub(crate) fn checked_file_at(
    dir: &File,
    directory: Identity,
    name: &std::ffi::OsStr,
) -> io::Result<(File, Identity)> {
    use std::os::fd::AsRawFd;
    // Pin the leaf without opening its contents. A FIFO, device, link or mount cannot
    // turn into the file this call opens, even if another process replaces the name.
    let pinned = File::from(rustix::fs::openat2(
        dir,
        name,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        rustix::fs::ResolveFlags::BENEATH
            | rustix::fs::ResolveFlags::NO_SYMLINKS
            | rustix::fs::ResolveFlags::NO_XDEV,
    )?);
    let identity = physical(&pinned)?;
    let metadata = pinned.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(refused("the file is not regular or has another hard link"));
    }
    if (identity.device, identity.mount) != (directory.device, directory.mount) {
        return Err(refused("the file crosses a mount boundary inside storage"));
    }
    let file = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
    if file.metadata()?.nlink() != 1 {
        return Err(refused("the file was unlinked or has another hard link"));
    }
    Ok((file, identity))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_local_mounts_all_the_way_down() {
        let mounts = br"1 0 8:1 / / rw shared:1 - ext4 /dev/root rw
2 1 0:2 / /net rw - nfs4 server:/share rw
3 1 0:3 / /auto rw - autofs systemd-1 rw
4 3 8:2 / /auto/local rw - xfs /dev/sdb rw
5 1 0:5 / /some\040folder rw - cifs //server/folder rw
6 1 0:6 / /other\134name rw - fuse.sshfs sshfs rw
7 1 0:7 / /unknown rw - newfs none rw
8 1 0:8 / /tmp rw - tmpfs none rw
";
        for path in ["/", "/network", "/tmp/missing", "/home/user"] {
            assert!(local_mounts(Path::new(path), mounts), "{path}");
        }
        for path in [
            "relative",
            "/a/../net",
            "/net",
            "//net/./x",
            "/auto/local/x",
            "/some folder/x",
            r"/other\name",
            "/unknown/x",
        ] {
            assert!(!local_mounts(Path::new(path), mounts), "{path}");
        }
    }

    #[test]
    fn a_local_mount_can_be_a_root_but_cannot_be_crossed_inside_storage() {
        let root = Path::new("/");
        let (_, filesystem) = checked_directory(root, root).unwrap();
        for path in [Path::new("/tmp"), Path::new("/home")] {
            if let Ok((_, mounted)) = checked_directory(path, path)
                && mounted.mount != filesystem.mount
            {
                assert!(checked_directory(root, path).is_err());
            }
        }
    }

    #[test]
    fn missing_or_unreadable_mount_information_is_not_local() {
        for mounts in [
            "",
            "1 0 8:1 / /tmp rw - tmpfs none rw",
            "1 0 8:1 / / rw - ext4 /dev/root rw\nbad",
        ] {
            assert!(!local_mounts(Path::new("/tmp/x"), mounts.as_bytes()));
        }
    }
}
