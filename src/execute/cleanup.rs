use super::{EffectResult, Operation, ProviderData, SharedEffect, same_roots};
use crate::{
    execute::mutation::{self, ReplaceError, Snapshot, StorageLock},
    model::{Provider, RootKind, RunState, ready_root},
    plan::PlannedSession,
    residue::{self, Format},
    shared::{self, Record},
    store,
};
use std::{
    io,
    path::{Path, PathBuf},
};

pub(super) fn lock(data: &ProviderData) -> io::Result<StorageLock> {
    let mut dirs: Vec<_> = data
        .roots
        .iter()
        .filter(|root| root.kind != RootKind::ClaudeTemp)
        .filter_map(|root| root.ready())
        .collect();
    let account = crate::claude::account_file(&data.roots).ok();
    let markers = if let Some(home) = ready_root(&data.roots, RootKind::CodexHome) {
        let dir = home.join("tui-thread-reference-capabilities");
        match store::checked_directory(home, &dir) {
            Ok(_) => Some(dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    for dir in [
        account.as_deref().and_then(Path::parent),
        markers.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        match dir.symlink_metadata() {
            Ok(_) => dirs.push(dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    StorageLock::acquire(&dirs)
}

struct Source {
    path: PathBuf,
    format: Format,
    reviewed: Vec<Record>,
    before: io::Result<Before>,
}

#[derive(Default)]
struct Before {
    rows: Vec<Record>,
    snapshot: Option<Snapshot>,
}

pub(super) struct Prepared(Vec<Source>);

impl Prepared {
    pub(super) fn new(
        operation: &Operation,
        data: &ProviderData,
        members: &[PlannedSession],
    ) -> Self {
        let paths = residue::paths(&data.roots, data.provider, members);
        let mut sources: Vec<_> = paths
            .into_iter()
            .map(|(path, format)| {
                let mut edits = operation.shared_changes.iter();
                let reviewed = edits
                    .find_map(|effect| match effect {
                        SharedEffect::Cleanup(edit)
                            if edit.path == path && edit.format == format =>
                        {
                            Some(edit.records.clone())
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                let before = Before::read(&path, format, members).and_then(|before| {
                    let selected = residue::matching(before.rows.clone(), members);
                    if selected != reviewed {
                        return Err(io::Error::other(
                            "the exact records changed after the preview",
                        ));
                    }
                    Ok(before)
                });
                Source {
                    path,
                    format,
                    reviewed,
                    before,
                }
            })
            .collect();
        // Preserve the corroborating marker as long as an earlier orphan repair can be retried.
        sources.sort_by_key(|source| match source.format {
            Format::Turns | Format::Logs => 0,
            Format::Jsonl(shared::Jsonl::CodexIndex) => 1,
            Format::Jsonl(_) | Format::ClaudeSettings => 2,
            Format::Marker => 3,
        });
        Self(sources)
    }

    pub(super) fn preflight_codex(
        &self,
        attempted: &std::collections::HashSet<String>,
    ) -> io::Result<()> {
        for source in &self.0 {
            let check = || {
                let format = source.format;
                if !matches!(
                    format,
                    Format::Turns | Format::Logs | Format::Jsonl(shared::Jsonl::CodexIndex)
                ) {
                    return Ok(());
                }
                let before = source
                    .before
                    .as_ref()
                    .map_err(|e| io::Error::other(e.to_string()))?;
                if let Format::Jsonl(kind) = format {
                    let parent = source.path.parent().ok_or_else(shared::invalid)?;
                    let rows = residue::optional(store::inspect(parent, &source.path, |f| {
                        kind.records(f)
                    }))?;
                    if !residue::index_residue(&before.rows, &rows, |id| attempted.contains(id)) {
                        return Err(io::Error::other(
                            "the session index changed outside the completed commands",
                        ));
                    }
                }
                Ok(())
            };
            if let Err(error) = check() {
                return Err(io::Error::other(format!(
                    "{} could not be preflighted ({error})",
                    source.path.display()
                )));
            }
        }
        Ok(())
    }

    pub(super) fn finish(
        self,
        lock: &StorageLock,
        provider: Provider,
        operation: &Operation,
        gone: &[PlannedSession],
        verify: impl Fn() -> io::Result<()>,
    ) -> Vec<EffectResult> {
        let orphan = matches!(operation.method, super::Method::CleanOrphan);
        let native_purge = matches!(operation.method, super::Method::Purge { .. });
        let native_codex = matches!(operation.method, super::Method::Run(_));
        let mut results = Vec::new();
        for source in self.0 {
            let reviewed = residue::matching(source.reviewed.clone(), gone);
            if orphan && reviewed.is_empty() {
                continue;
            }
            if orphan
                && !results.is_empty()
                && matches!(source.format, Format::Marker | Format::Jsonl(_))
            {
                results.push(EffectResult::Kept(format!(
                    "{} stays as evidence for retry",
                    source.path.display()
                )));
                continue;
            }
            let path = source.path.clone();
            if let Err(error) =
                source.finish(lock, provider, gone, native_purge, native_codex, &verify)
            {
                results.push(EffectResult::Unverified(format!(
                    "{}: {error}",
                    path.display()
                )));
            }
        }
        results
    }
}

impl Before {
    fn read(path: &Path, format: Format, members: &[PlannedSession]) -> io::Result<Self> {
        let parent = path.parent().ok_or_else(shared::invalid)?;
        let snapshot = match format {
            Format::Jsonl(_) | Format::ClaudeSettings | Format::Marker => {
                match Snapshot::read(parent, path) {
                    Ok(snapshot) => Some(snapshot),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
                    Err(e) => return Err(e),
                }
            }
            Format::Turns | Format::Logs => None,
        };
        let rows = match format {
            Format::Jsonl(kind) => store::inspect(parent, path, |file| kind.records(file)),
            _ => residue::inspect(path, format, members),
        }?;
        Ok(Self { rows, snapshot })
    }
}

impl Source {
    fn finish(
        self,
        lock: &StorageLock,
        provider: Provider,
        members: &[PlannedSession],
        native_purge: bool,
        native_codex: bool,
        verify: &impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        let Self {
            path,
            format,
            reviewed,
            before,
        } = self;
        let before = before?;
        let current = Before::read(&path, format, members)?;
        let gone = |id: &str| members.iter().any(|s| s.id == id);
        let is_target = |row: &Record| row.id.as_deref().is_some_and(gone);
        let targets = residue::matching(current.rows.clone(), members);
        let expected = residue::matching(reviewed, members);

        let survivor_order_matters = native_codex
            && matches!(format, Format::Jsonl(shared::Jsonl::CodexIndex))
            || native_purge && matches!(format, Format::Jsonl(_));
        if survivor_order_matters && !residue::index_residue(&before.rows, &current.rows, gone) {
            return Err(io::Error::other(
                "the native command may have changed unreviewed lines; repair was refused",
            ));
        }
        let native = native_purge
            || native_codex
                && matches!(
                    format,
                    Format::Turns | Format::Logs | Format::Jsonl(shared::Jsonl::CodexIndex)
                );
        let matches = if native {
            residue::index_residue(&expected, &targets, |_| true)
        } else {
            expected == targets
        };
        if !matches {
            return Err(io::Error::other(
                "the exact records changed after review; review the remaining data again",
            ));
        }
        if targets.is_empty() {
            return Ok(());
        }
        verify()?;
        let snapshot = if native {
            current.snapshot
        } else {
            before.snapshot
        };
        let source = || snapshot.as_ref().ok_or_else(shared::invalid);
        let check = |error| match error {
            ReplaceError::Before(e) => e,
            ReplaceError::After(e) => io::Error::other(format!(
                "replacement was installed but could not be verified ({e}); inspect the remaining data before retrying"
            )),
        };
        match format {
            Format::Jsonl(kind) => {
                let survivors: Vec<_> = current
                    .rows
                    .into_iter()
                    .filter(|row| !is_target(row))
                    .collect();
                mutation::replace(
                    lock,
                    provider,
                    &path,
                    source()?,
                    |input, output| kind.remove(input, output, gone),
                    |input| {
                        if kind.records(input)? != survivors {
                            return Err(io::Error::other(
                                "surviving lines differ from the inspected bytes",
                            ));
                        }
                        Ok(())
                    },
                    verify,
                )
                .map_err(check)
            }
            Format::ClaudeSettings => {
                let parent = path.parent().ok_or_else(shared::invalid)?;
                let staged = store::inspect(parent, &path, |input| {
                    let text = shared::config_bytes(input)?;
                    let own = |key: &str, id: &str| {
                        members.iter().any(|s| {
                            s.id == id && s.project.as_deref().and_then(Path::to_str) == Some(key)
                        })
                    };
                    let (staged, count) = shared::without_pointers(&text, own)?;
                    if count != targets.len() || residue::pointers(&text, members)? != targets {
                        return Err(shared::invalid());
                    }
                    Ok(staged)
                })?;
                mutation::replace(
                    lock,
                    provider,
                    &path,
                    source()?,
                    |input, output| {
                        // Compare the staged bytes below. Guarded replacement also authenticates
                        // the input inode and bytes read before native deletion.
                        let text = shared::config_bytes(input)?;
                        let (actual, count) = shared::without_pointers(&text, |key, id| {
                            members.iter().any(|s| {
                                s.id == id
                                    && s.project.as_deref().and_then(Path::to_str) == Some(key)
                            })
                        })?;
                        if count != targets.len() || actual != staged {
                            return Err(shared::invalid());
                        }
                        output.write_all(staged.as_bytes())
                    },
                    |input| {
                        if shared::config_bytes(input)? != staged {
                            return Err(shared::invalid());
                        }
                        Ok(())
                    },
                    verify,
                )
                .map_err(check)
            }
            Format::Marker => mutation::remove_marker(lock, &path, source()?, verify),
            Format::Turns | Format::Logs => {
                crate::codex::cleanup::delete(lock, &path, format, members, &targets, verify)
            }
        }
    }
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
    let known = data
        .other_owners
        .iter()
        .any(|owner| owner == id || (!owner.is_empty() && id.starts_with(owner)));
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
                entry.path.components().any(|c| c.as_os_str() == "projects") && name.starts_with(id)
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
        && data.notes.is_empty()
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
