use std::fs::Metadata;
use std::path::{Component, Path};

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
