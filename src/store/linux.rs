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
