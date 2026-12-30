use super::*;
use crate::{
    model::{Inventory, RunState},
    proc::linux::{OpenFiles, unchanged},
    store,
};

pub(super) fn how_to_finish(project: &Path) -> String {
    let quoted = project.display().to_string().replace('\'', "'\\''");
    format!(
        "KLeaner may no longer list the project. To remove the rest, run `claude purge '{quoted}'` in a terminal"
    )
}

// Take a new process list even if the last inventory was made moments ago.
// Bracket the descriptor scan with metadata reads so a replacement cannot
// inherit the old inode's closed state.
pub(super) fn closed(
    processes: Processes,
    files: &[PlannedFile],
    codex: Option<(&Path, &[plan::PlannedSession])>,
    shared: &[PathBuf],
) -> Result<(), String> {
    check_closed(OpenFiles::read, processes, files, codex, shared)
}

fn check_closed(
    scan: impl FnOnce() -> io::Result<OpenFiles>,
    processes: Processes,
    files: &[PlannedFile],
    codex: Option<(&Path, &[plan::PlannedSession])>,
    shared: &[PathBuf],
) -> Result<(), String> {
    let mut paths: Vec<_> = files
        .iter()
        .map(|f| (f.root.as_path(), f.file.path.as_path()))
        .collect();
    for path in shared {
        paths.push((path.parent().ok_or("missing parent")?, path));
    }
    let metadata = || {
        paths
            .iter()
            .map(|(root, path)| {
                store::file_metadata(root, path).map_err(|e| format!("{}: {e}", path.display()))
            })
            .collect::<Result<Vec<_>, _>>()
    };
    let before = metadata()?;
    let open = if let Some((home, sessions)) = codex {
        let mut inventory = Inventory {
            sessions: sessions
                .iter()
                .map(|s| Session::new(s.id.clone()))
                .collect(),
            ..Inventory::default()
        };
        let open = processes.check_writers(home, &mut inventory, scan)?;
        if inventory.sessions.iter().any(|s| s.state != RunState::Dead) {
            return Err("a Codex session may be open".into());
        }
        open
    } else {
        if let Some(reason) = processes.claude_running() {
            return Err(reason.into());
        }
        scan().map_err(|e| format!("cannot check open files: {e}"))?
    };
    for (((_, path), old), now) in paths.iter().zip(before).zip(metadata()?) {
        if !unchanged(&old, &now) || open.contains(&now) {
            return Err(format!("{} has changed or may be open", path.display()));
        }
    }
    check_paths(files, &[])
}

#[test]
fn shell_quotes() {
    assert!(
        how_to_finish(Path::new("/x/a'b $(pwd)")).contains(r#"claude purge '/x/a'\''b $(pwd)'"#)
    );
}

pub(super) fn codex_closed(
    processes: Processes,
    operation: &Operation,
    roots: &[Root],
) -> Result<(), String> {
    let home = ready_root(roots, RootKind::CodexHome).ok_or("cannot locate Codex home")?;
    closed(
        processes,
        &operation.files,
        Some((home, &operation.sessions)),
        &[],
    )
}

pub(super) fn shared_paths(roots: &[Root]) -> Result<Vec<PathBuf>, String> {
    let root = roots
        .iter()
        .find(|r| r.kind == RootKind::ClaudeHome)
        .ok_or("missing Claude home")?;
    let home = root.ready().ok_or("missing Claude home")?;
    let settings = if root.origin == crate::model::Origin::Default {
        home.parent().ok_or("missing profile")?
    } else {
        home
    };
    let mut shared = Vec::new();
    for path in [settings.join(".claude.json"), home.join("history.jsonl")] {
        match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            _ => shared.push(path),
        }
    }
    Ok(shared)
}

pub(super) fn purge_closed(
    processes: Processes,
    operation: &Operation,
    roots: &[Root],
) -> Result<(), String> {
    let shared = shared_paths(roots)?;
    closed(processes, &operation.files, None, &shared)?;
    check_paths(&operation.files, &operation.folders)
}

pub(super) fn preview_closed(processes: Processes, roots: &[Root]) -> Result<(), String> {
    closed(processes, &[], None, &shared_paths(roots)?)
}

pub(super) fn batch_lock(data: &ProviderData) -> Result<Option<mutation::StorageLock>, String> {
    cleanup::coordinate(data)
}

#[test]
fn scan_failure_or_replacement_blocks_the_item() {
    use crate::{model::OwnedFile, proc::tests::none};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file");
    fs::write(&path, b"x").unwrap();
    let modified = path.metadata().unwrap().modified().unwrap();
    let planned = PlannedFile {
        root: temp.path().into(),
        file: OwnedFile {
            path: path.clone(),
            size: 1,
            modified: Some(modified),
        },
    };
    let files = [planned];
    assert!(
        check_closed(
            || Err(io::ErrorKind::PermissionDenied.into()),
            none(),
            &files,
            None,
            &[]
        )
        .is_err()
    );
    let replace = || {
        let open = OpenFiles::read()?;
        let other = temp.path().join("other");
        fs::write(&other, b"x")?;
        fs::File::open(&other)?.set_modified(modified)?;
        fs::rename(other, &path)?;
        Ok(open)
    };
    assert!(
        check_closed(replace, none(), &files, None, &[])
            .unwrap_err()
            .contains("changed")
    );
}
