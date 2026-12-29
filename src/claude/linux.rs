use super::{Env, Origin, PathBuf, Root, RootKind, store};

fn temp_path(env: Env) -> (Origin, PathBuf) {
    let (origin, base) = match store::var(env, "CLAUDE_CODE_TMPDIR") {
        Some(path) => (Origin::Environment, path),
        None => (
            Origin::Default,
            store::var(env, "TMPDIR").unwrap_or_else(|| "/tmp".into()),
        ),
    };
    let uid = rustix::process::getuid().as_raw();
    (origin, base.join(format!("claude-{uid}")))
}

pub(super) fn temp_root(env: Env) -> Root {
    let (origin, path) = temp_path(env);
    checked_temp(origin, path, rustix::process::geteuid().as_raw())
}

fn checked_temp(origin: Origin, path: PathBuf, uid: u32) -> Root {
    use crate::model::RootState;
    use std::os::unix::fs::MetadataExt;
    let mut root = store::root(RootKind::ClaudeTemp, origin, path);
    if let RootState::Ready(path) = &root.state
        && !store::entry_metadata(path).is_ok_and(|m| m.is_dir() && m.uid() == uid)
    {
        root.state = RootState::Unreadable(path.clone());
    }
    root
}

#[test]
fn default_temp_path_is_computed_without_opening_it() {
    let uid = rustix::process::getuid().as_raw();
    let env = store::tests::env(&[]);
    assert_eq!(
        temp_path(&env),
        (Origin::Default, PathBuf::from(format!("/tmp/claude-{uid}")))
    );
}

// Claude 2.1.358 creates tasks/<agent>.output links to the session's own
// subagent transcripts. Keep the links and their enclosing folders. Never
// follow a link or accept an unrecognised target as part of this exception.
pub(super) fn keep_task_links(
    out: &mut super::Inventory,
    index: usize,
    entry: &super::Entry,
) -> bool {
    if !entry.is_dir() {
        return false;
    }
    let Ok(items) = super::list(&entry.path) else {
        return false;
    };
    let Some(tasks) = items.iter().find(|e| e.name == "tasks" && e.is_dir()) else {
        return false;
    };
    let Ok(outputs) = super::list(&tasks.path) else {
        return false;
    };
    let known = |link: &super::Entry| {
        let Some(agent) = link.name.strip_suffix(".output") else {
            return false;
        };
        let Ok(target) = std::fs::read_link(&link.path) else {
            return false;
        };
        let id = format!("{}/{agent}", entry.name);
        out.sessions.iter().any(|s| {
            s.id == id
                && s.files.iter().any(|f| {
                    f.path == target && target.ends_with(format!("subagents/agent-{agent}.jsonl"))
                })
        })
    };
    if outputs.is_empty() || !outputs.iter().all(known) {
        return false;
    }
    let session = &mut out.sessions[index];
    session
        .kept
        .push(tasks.kept("links to subagent transcripts stay in the temp folder"));
    for item in items.iter().filter(|e| e.name != "tasks") {
        super::add(session, item);
    }
    true
}

#[test]
fn temp_must_be_an_owned_directory() {
    use crate::model::RootState;
    let tmp = tempfile::tempdir().unwrap();
    let env = store::tests::env(&[("TMPDIR", tmp.path())]);
    let (origin, path) = temp_path(&env);
    std::os::unix::fs::symlink(tmp.path(), &path).unwrap();
    assert_eq!(temp_root(&env).state, RootState::Unreadable(path.clone()));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(temp_root(&env).state, RootState::Ready(path.clone()));
    let other = rustix::process::geteuid().as_raw() ^ 1;
    assert_eq!(
        checked_temp(origin, path.clone(), other).state,
        RootState::Unreadable(path)
    );
}
