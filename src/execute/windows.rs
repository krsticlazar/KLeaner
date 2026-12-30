use super::{Processes, ProviderData, Root, RootKind, mutation};
use std::{io, path::Path};

pub(super) fn preview_closed(processes: Processes, _: &[Root]) -> Result<(), String> {
    processes
        .claude_running()
        .map_or(Ok(()), |reason| Err(reason.into()))
}

pub(super) fn batch_lock(data: &ProviderData) -> Result<Option<mutation::StorageLock>, String> {
    let home = data
        .roots
        .iter()
        .zip(&data.targets)
        .find_map(|(root, target)| {
            (root.kind == RootKind::ClaudeHome)
                .then_some(target.as_deref())
                .flatten()
        });
    let Some(home) = home else { return Ok(None) };
    match mutation::StorageLock::acquire(&[home]) {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(error.to_string()),
        Err(_) => Ok(None),
    }
}

/// Without its sessions and its settings entry, KLeaner does not list the project any more.
pub(super) fn how_to_finish(project: &Path) -> String {
    let project = project.display().to_string();
    // The user may copy it into a shell, which would read these inside quotes.
    // PowerShell takes the curly quotes for `"`.
    const SPECIAL: [char; 8] = ['"', '\u{201c}', '\u{201d}', '\u{201e}', '$', '`', '%', '!'];
    let command = if project.contains(SPECIAL) {
        "`claude purge` with its folder".into()
    } else {
        format!("`claude purge \"{project}\"`")
    };
    format!(
        "KLeaner may no longer list the project; to remove the rest, run {command} in a terminal"
    )
}
