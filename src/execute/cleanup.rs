use super::{EffectResult, Operation, ProviderData, SharedEffect, same_roots};
use crate::{
    execute::mutation::{self, MarkerSnapshot, StorageLock},
    model::{Provider, RootKind, RunState, ready_root},
    plan::PlannedSession,
    residue, shared, store,
};
use std::{
    io,
    path::{Path, PathBuf},
};

pub(super) fn lock(data: &ProviderData) -> io::Result<StorageLock> {
    let mut dirs: Vec<_> = data
        .roots
        .iter()
        .zip(&data.targets)
        .filter(|(root, _)| root.kind != RootKind::ClaudeTemp)
        .filter_map(|(_, target)| target.as_deref())
        .collect();
    let account = crate::claude::account_file(&data.roots).ok();
    let markers = ready_root(&data.roots, RootKind::CodexHome).and_then(|home| {
        let dir = home.join("tui-thread-reference-capabilities");
        store::checked_directory(home, &dir).ok().map(|_| dir)
    });
    // Coordinate native Claude Purge and private marker removal with other KLeaner jobs.
    // An unverifiable ancillary location must not stop unrelated native operations.
    for dir in [
        account.as_deref().and_then(Path::parent),
        markers.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if store::checked_directory(dir, dir).is_ok() {
            dirs.push(dir);
        }
    }
    StorageLock::acquire(&dirs)
}

/// A legacy storage path can lack our coordination primitives. Active contention
/// from another KLeaner job is different because it can have a live guarded write.
pub(super) fn coordinate(data: &ProviderData) -> Result<Option<StorageLock>, String> {
    match lock(data) {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            Err("another KLeaner operation is using this storage".into())
        }
        Err(_) => Ok(None),
    }
}

struct PreparedMarker {
    path: PathBuf,
    identity: store::Identity,
    before: io::Result<MarkerSnapshot>,
}

pub(super) struct PreparedMarkers(Vec<PreparedMarker>);

impl PreparedMarkers {
    pub(super) fn new(operation: &Operation) -> Self {
        let markers = operation
            .shared_changes
            .iter()
            .filter_map(|effect| {
                let SharedEffect::CodexMarker { path, identity } = effect else {
                    return None;
                };
                Some(PreparedMarker {
                    path: path.clone(),
                    identity: *identity,
                    before: reviewed_marker(path, *identity),
                })
            })
            .collect();
        Self(markers)
    }

    pub(super) fn finish(
        self,
        lock: &StorageLock,
        gone: &[PlannedSession],
        verify: impl Fn() -> io::Result<()>,
    ) -> Vec<EffectResult> {
        let mut results = Vec::new();
        for marker in self.0 {
            let id = marker.path.file_name().and_then(|name| name.to_str());
            if !gone.iter().any(|session| id == Some(session.id.as_str())) {
                continue;
            }
            let result = marker.before.and_then(|before| {
                reviewed_marker(&marker.path, marker.identity)?;
                verify()?;
                mutation::remove_marker(lock, &marker.path, &before, &verify)
            });
            if let Err(error) = result {
                results.push(EffectResult::Failed(format!(
                    "{}: {error}",
                    marker.path.display()
                )));
            }
        }
        results
    }
}

fn reviewed_marker(path: &Path, identity: store::Identity) -> io::Result<MarkerSnapshot> {
    let parent = path.parent().ok_or_else(shared::invalid)?;
    let snapshot = MarkerSnapshot::read(parent, path)?;
    if residue::inspect_marker(path)? != Some(identity) {
        return Err(io::Error::other(
            "the capability marker changed after review",
        ));
    }
    Ok(snapshot)
}

pub(super) fn gone(
    plan: &super::Contents,
    data: &ProviderData,
    member: &PlannedSession,
    operation: &Operation,
) -> bool {
    let id = member.id.as_str();
    let has_id = |s: &crate::model::Session| {
        s.id == id || s.id.split_once('/').is_some_and(|(parent, _)| parent == id)
    };
    let depends = |s: &crate::model::Session| s.forked_from.as_deref() == Some(id);
    let sessions = data.projects.iter().flat_map(|p| &p.sessions);
    let known = data.has_other_owner(id);
    let restore_source = data
        .unassigned
        .iter()
        .chain(
            data.projects
                .iter()
                .flat_map(|project| project.sessions.iter().flat_map(|s| &s.kept)),
        )
        .any(|entry| {
            let Some(name) = entry.path.file_name().and_then(std::ffi::OsStr::to_str) else {
                return false;
            };
            if data.provider == Provider::Codex {
                entry.reason == "a state database of an older Codex version"
                    || crate::codex::thread_id(name) == Some(id)
            } else {
                entry.path.components().any(|c| c.as_os_str() == "projects")
                    && name.starts_with(id)
                    && !(name == id
                        && ready_root(&data.roots, RootKind::ClaudeHome).is_some_and(|home| {
                            crate::claude::cleanup::only_retained_results(
                                home,
                                &entry.path,
                                &operation.kept,
                            )
                        }))
            }
        });
    let linked = data
        .links
        .iter()
        .chain(&data.codex_state.links)
        .any(|edge| edge.child_id == id || edge.parent_id == id);
    let session_files_remain = operation.files.iter().any(|f| {
        let path = &f.file.path;
        let own = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| {
                if data.provider == Provider::Codex {
                    crate::codex::thread_id(name) == Some(id)
                } else {
                    name.strip_suffix(".jsonl") == Some(id)
                }
            });
        own && !super::is_gone(path)
    });
    same_roots(plan, data).is_ok()
        && data
            .notes
            .iter()
            .all(|note| *note == crate::codex::INDEX_UNREADABLE)
        && data.blocked.is_empty()
        && data.running.is_empty()
        && !known
        && !restore_source
        && !linked
        && !session_files_remain
        && !sessions.into_iter().any(|s| has_id(s) || depends(s))
        && !data
            .codex_state
            .threads
            .iter()
            .any(|t| t.id == id || t.attached_to.as_deref() == Some(id))
}

pub(super) fn verify(
    plan: &super::Contents,
    operation: &Operation,
    data: &ProviderData,
    targets: &[PlannedSession],
) -> io::Result<()> {
    if !targets
        .iter()
        .all(|member| gone(plan, data, member, operation))
    {
        return Err(io::Error::other(
            "the deleted session could not be reverified",
        ));
    }
    if data.provider == Provider::Codex {
        let home = ready_root(&data.roots, RootKind::CodexHome).ok_or_else(shared::invalid)?;
        let mut inv = crate::model::Inventory {
            sessions: targets
                .iter()
                .map(|s| crate::model::Session::new(s.id.clone()))
                .collect(),
            ..Default::default()
        };
        crate::proc::Processes::read()
            .check_writers(home, &mut inv, crate::proc::linux::OpenFiles::read)
            .map_err(io::Error::other)?;
        if inv.sessions.iter().any(|s| s.state != RunState::Dead) {
            return Err(io::Error::other("a Codex thread writer may still be open"));
        }
    }
    Ok(())
}
