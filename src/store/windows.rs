use super::{Identity, refused};
use std::{
    fs::{File, Metadata, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path},
};
use windows_sys::Win32::{
    Foundation::GENERIC_READ,
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ID_INFO, FILE_READ_ATTRIBUTES, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    },
};

pub(super) fn redirects(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // Junctions and other reparse points can redirect an otherwise normal path.
    metadata.file_attributes() & 0x400 != 0
}

/// Whether a path from session data may be looked at. Anything that is not surely on a drive of this
/// computer may not: only looking would make Windows contact a server that the data names.
pub fn on_local_drive(path: &Path) -> bool {
    use std::path::Prefix;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    // Works on the text only.
    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let root = [letter.into(), b':'.into(), b'\\'.into(), 0];
    // SAFETY: the string ends with a zero and lives until the call returns.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    // Removable, fixed, CD and RAM disk. Not unknown, no such drive or network.
    matches!(kind, 2 | 3 | 5 | 6)
}

fn inspect(path: &Path, directory: bool) -> io::Result<(File, Identity)> {
    let mut options = OpenOptions::new();
    options
        .access_mode(if directory {
            FILE_READ_ATTRIBUTES
        } else {
            GENERIC_READ
        })
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    let file = options.open(path)?;
    let metadata = super::unlinked(file.metadata()?)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the live file handle and the output struct are valid for the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if (directory && !metadata.is_dir())
        || (!directory && (!metadata.is_file() || info.nNumberOfLinks != 1))
    {
        return Err(refused(
            "the file type, identity or link count is unexpected",
        ));
    }
    // ReFS can use 128-bit file IDs. Failing to obtain the full ID is an unverified path.
    let mut id = FILE_ID_INFO::default();
    // SAFETY: the ID struct is writable and its size matches the given info class.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((
        file,
        Identity {
            device: id.VolumeSerialNumber,
            file: u128::from_le_bytes(id.FileId.Identifier),
            mount: id.VolumeSerialNumber,
        },
    ))
}

pub fn checked_directory(root: &Path, path: &Path) -> io::Result<(File, Identity)> {
    path.strip_prefix(root)
        .map_err(|_| refused("outside the root"))?;
    if !path.is_absolute() || !on_local_drive(path) {
        return Err(refused("the storage path is not on a verified local drive"));
    }
    let mut prefix = std::path::PathBuf::new();
    let mut drive = None;
    for component in path.components() {
        prefix.push(component);
        match component {
            Component::Prefix(_) => {}
            Component::RootDir => drive = Some(inspect(&prefix, true)?.1.device),
            Component::Normal(name)
                if name
                    .to_str()
                    .is_some_and(|name| !name.contains(':') && !name.ends_with(['.', ' '])) =>
            {
                let (_, identity) = inspect(&prefix, true)?;
                if drive != Some(identity.device) {
                    return Err(refused("the storage path crosses a volume boundary"));
                }
            }
            _ => return Err(refused("unexpected storage path")),
        }
    }
    inspect(path, true)
}

pub fn checked_file(root: &Path, path: &Path) -> io::Result<(File, Identity)> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| refused("outside the root"))?;
    if super::is_secret(relative)
        || path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| name.contains(':') || name.ends_with(['.', ' ']))
    {
        return Err(refused("unexpected storage file"));
    }
    let parent = path.parent().ok_or_else(|| refused("missing parent"))?;
    let (_, dir) = checked_directory(root, parent)?;
    let before = super::entry_metadata(path)?;
    if !before.is_file() {
        return Err(refused("not a regular file"));
    }
    let checked = inspect(path, false)?;
    if checked.1.device != dir.device || checked_directory(root, parent)?.1 != dir {
        return Err(refused("the file or its parent crossed a volume boundary"));
    }
    Ok(checked)
}
