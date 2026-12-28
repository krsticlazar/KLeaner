use std::path::Path;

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
