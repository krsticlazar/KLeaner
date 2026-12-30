//! Reviewed Claude Purge edits and exact Codex capability markers.

use crate::{
    claude,
    inventory::ProviderData,
    model::{Provider, Root, RootKind, ready_root},
    plan::{Exclusion, PlannedSession, SharedEffect, Version},
    shared::{self, Record},
    store,
};
use sha2::{Digest, Sha256};
use std::{
    fmt, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    ClaudeHistory,
    ClaudeSettings,
    Marker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Edit {
    pub path: PathBuf,
    pub format: Format,
    pub records: Vec<Record>,
}

impl fmt::Display for Edit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let description = match self.format {
            Format::ClaudeHistory => "prompt history line(s)",
            Format::ClaudeSettings => "exact lastSessionId field(s)",
            Format::Marker => "empty capability marker(s)",
        };
        write!(
            f,
            "{} {description} in {}",
            self.records.len(),
            self.path.display()
        )
    }
}

pub(crate) fn tested(provider: Provider, version: Option<Version>) -> bool {
    cfg!(target_os = "linux")
        && version
            == Some(match provider {
                Provider::Claude => Version(2, 1, 358),
                Provider::Codex => Version(0, 180, 0),
            })
}

pub(crate) fn disabled() -> &'static str {
    if cfg!(windows) {
        "direct residue cleanup is disabled on Windows pending native ACL, sharing and interruption checks"
    } else {
        "direct residue cleanup has not been tested with this provider version"
    }
}

pub(crate) fn purge_paths(roots: &[Root]) -> Vec<(PathBuf, Format)> {
    let Some(home) = ready_root(roots, RootKind::ClaudeHome) else {
        return Vec::new();
    };
    let mut paths = vec![(home.join("history.jsonl"), Format::ClaudeHistory)];
    if let Ok(path) = claude::account_file(roots) {
        paths.push((path, Format::ClaudeSettings));
    }
    paths
}

pub(crate) fn matching(records: Vec<Record>, members: &[PlannedSession]) -> Vec<Record> {
    records
        .into_iter()
        .filter(|row| {
            row.id
                .as_deref()
                .is_some_and(|id| members.iter().any(|s| s.id == id))
        })
        .collect()
}

pub(crate) fn pointers(text: &str, members: &[PlannedSession]) -> io::Result<Vec<Record>> {
    let mut records = Vec::new();
    for project in shared::projects(text)? {
        if let Some(id) = project.last
            && let Some(member) = members.iter().find(|s| s.id == id)
        {
            let exact = member
                .project
                .as_deref()
                .filter(|p| p.is_absolute())
                .and_then(Path::to_str);
            if exact != Some(project.key.as_str()) {
                return Err(io::Error::other(
                    "the last-session pointer is under a different project spelling",
                ));
            }
            records.push(Record {
                id: Some(id),
                bytes: Sha256::digest(project.key.as_bytes()).into(),
            });
        }
    }
    Ok(records)
}

pub(crate) fn optional<T: Default>(value: io::Result<T>) -> io::Result<T> {
    match value {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        other => other,
    }
}

pub(crate) fn inspect(
    path: &Path,
    format: Format,
    members: &[PlannedSession],
) -> io::Result<Vec<Record>> {
    let parent = path.parent().ok_or_else(shared::invalid)?;
    match format {
        Format::ClaudeHistory => {
            optional(store::inspect(parent, path, |f| shared::history_records(f)))
                .map(|rows| matching(rows, members))
        }
        Format::ClaudeSettings => optional(store::inspect(parent, path, |f| {
            pointers(&shared::config_bytes(f)?, members)
        })),
        Format::Marker => {
            let id = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(shared::invalid)?;
            optional(store::inspect(parent, path, |f| {
                let metadata = f.metadata()?;
                if metadata.len() != 0 {
                    return Err(io::Error::other("the capability marker is not empty"));
                }
                let (_, identity) = store::checked_file(parent, path)?;
                let mut digest = Sha256::new();
                digest.update(identity.device.to_le_bytes());
                digest.update(identity.file.to_le_bytes());
                digest.update(identity.mount.to_le_bytes());
                Ok(vec![Record {
                    id: Some(id.into()),
                    bytes: digest.finalize().into(),
                }])
            }))
        }
    }
}

pub(crate) fn plan_purge(
    data: &ProviderData,
    version: Option<Version>,
    members: &[PlannedSession],
) -> (Vec<SharedEffect>, Vec<Exclusion>) {
    let paths = purge_paths(&data.roots);
    let parents: std::collections::BTreeSet<_> =
        paths.iter().filter_map(|(path, _)| path.parent()).collect();
    let mut exclusions: Vec<_> = parents
        .into_iter()
        .flat_map(interrupted)
        .map(Exclusion::InterruptedStage)
        .collect();
    if !tested(Provider::Claude, version) {
        exclusions.push(Exclusion::Unverified(disabled().into()));
        return (Vec::new(), exclusions);
    }
    if !data.running.is_empty() || !data.notes.is_empty() || !data.blocked.is_empty() {
        exclusions.push(Exclusion::Unverified(
            "shared cleanup needs a complete inventory with the provider closed".into(),
        ));
        return (Vec::new(), exclusions);
    }
    if let Err(reason) = claude::account_file(&data.roots) {
        exclusions.push(Exclusion::Unverified(reason.into()));
    }
    for session in members.iter().filter(|s| data.has_other_owner(&s.id)) {
        exclusions.push(Exclusion::Unverified(format!(
            "a job or crash record for {} still exists; its prompt history and last-session pointer can stay",
            session.id
        )));
    }
    review(paths, &claude_members(data, members), exclusions)
}

pub(crate) fn plan_markers(
    data: &ProviderData,
    version: Option<Version>,
    members: &[PlannedSession],
) -> (Vec<SharedEffect>, Vec<Exclusion>) {
    let Some(home) = ready_root(&data.roots, RootKind::CodexHome) else {
        return (Vec::new(), Vec::new());
    };
    let folder = home.join("tui-thread-reference-capabilities");
    let keep = |reason: String| (Vec::new(), vec![Exclusion::Unverified(reason)]);
    match store::checked_directory(home, &folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
        Err(error) => {
            return keep(format!(
                "{} is not a verified capability marker folder ({error})",
                folder.display()
            ));
        }
        Ok(_) => {}
    }
    if !tested(Provider::Codex, version) {
        return keep(
            "capability marker removal has not been verified for this platform or Codex version"
                .into(),
        );
    }
    if !data.running.is_empty()
        || data
            .notes
            .iter()
            .any(|note| *note != crate::codex::INDEX_UNREADABLE)
        || !data.blocked.is_empty()
        || data
            .unassigned
            .iter()
            .any(|entry| entry.reason == "a state database of an older Codex version")
    {
        return keep(
            "capability marker removal needs a complete inventory with Codex closed".into(),
        );
    }
    let paths = members
        .iter()
        .filter(|session| crate::model::is_session_id(&session.id))
        .map(|session| (folder.join(&session.id), Format::Marker));
    review(paths, members, Vec::new())
}

fn review(
    paths: impl IntoIterator<Item = (PathBuf, Format)>,
    members: &[PlannedSession],
    mut exclusions: Vec<Exclusion>,
) -> (Vec<SharedEffect>, Vec<Exclusion>) {
    let mut edits = Vec::new();
    for (path, format) in paths {
        let inspected = inspect(&path, format, members).and_then(|records| {
            #[cfg(target_os = "linux")]
            if !records.is_empty() {
                crate::execute::mutation::private_parent(&path)?;
                crate::execute::mutation::Snapshot::read(
                    path.parent().ok_or_else(shared::invalid)?,
                    &path,
                )?;
            }
            Ok(records)
        });
        match inspected {
            Ok(records) if !records.is_empty() => edits.push(SharedEffect::Cleanup(Edit {
                path,
                format,
                records,
            })),
            Ok(_) => {}
            Err(error) => exclusions.push(Exclusion::Unverified(format!(
                "{} could not be reviewed for cleanup ({error})",
                path.display()
            ))),
        }
    }
    (edits, exclusions)
}

pub(crate) fn claude_members(
    data: &ProviderData,
    members: &[PlannedSession],
) -> Vec<PlannedSession> {
    members
        .iter()
        .filter(|s| !data.has_other_owner(&s.id))
        .cloned()
        .collect()
}

/// The provider owns the native path filter and its preview count. Refuse a
/// positively identified cross-project effect, even when the row is an older format.
#[cfg(target_os = "linux")]
pub(crate) fn purge(
    data: &ProviderData,
    project: &Path,
    ids: &[&str],
) -> Result<Option<String>, String> {
    let home =
        ready_root(&data.roots, RootKind::ClaudeHome).ok_or("the Claude home cannot be read")?;
    let path = home.join("history.jsonl");
    let project = project
        .to_str()
        .ok_or("the project path cannot be matched exactly")?
        .trim_end_matches('/');
    let known_projects = data
        .projects
        .iter()
        .chain(&data.without_sessions)
        .filter_map(|p| p.path.as_deref())
        .filter_map(Path::to_str);
    let owned_subfolders: std::collections::HashSet<_> = known_projects
        .filter(|path| {
            path.strip_prefix(project)
                .is_some_and(|s| s.starts_with('/'))
        })
        .map(|path| path.trim_end_matches('/'))
        .collect();
    let survivors: std::collections::HashSet<_> = data
        .projects
        .iter()
        .flat_map(|p| &p.sessions)
        .flat_map(|s| std::iter::once(s.id.as_str()).chain(s.forked_from.as_deref()))
        .chain(data.other_owners.iter().map(String::as_str))
        .filter(|id| !ids.contains(id))
        .collect();
    let mut conflicting_sessions = std::collections::BTreeSet::new();
    let mut conflicting_projects = std::collections::BTreeSet::new();
    let mut unclear = false;
    let observed = optional(store::open(home, &path).and_then(|file| {
        store::inspect_records(std::io::BufReader::new(file), |line| {
            let Some(line) = line else {
                unclear = true;
                return;
            };
            if line.trim().is_empty() {
                return;
            }
            let Some(row) = line
                .trim_start()
                .starts_with('{')
                .then(|| serde_json::from_str::<HistoryOwner>(line).ok())
                .flatten()
            else {
                unclear = true;
                return;
            };
            let Some(cwd) = row.project else {
                unclear = true;
                return;
            };
            if cwd == project
                || cwd
                    .strip_prefix(project)
                    .is_some_and(|s| s.starts_with('/'))
            {
                let mut nested = false;
                for subfolder in owned_subfolders.iter().filter(|subfolder| {
                    cwd == **subfolder
                        || cwd
                            .strip_prefix(**subfolder)
                            .is_some_and(|s| s.starts_with('/'))
                }) {
                    conflicting_projects.insert(*subfolder);
                    nested = true;
                }
                if nested {
                    return;
                }
                let owned_elsewhere = row.session_id.as_deref().is_some_and(|id| {
                    !ids.contains(&id)
                        && (survivors.contains(id)
                            || data
                                .other_owners
                                .iter()
                                .any(|owner| !owner.is_empty() && id.starts_with(owner)))
                });
                if owned_elsewhere
                    && let Some(id) = row.session_id.filter(|id| crate::model::is_session_id(id))
                {
                    conflicting_sessions.insert(format!("surviving session {id}"));
                } else if owned_elsewhere {
                    conflicting_sessions
                        .insert("a surviving session with an unrecognized ID".into());
                }
            }
        })
    }));
    let mut reasons = Vec::new();
    if !conflicting_sessions.is_empty() {
        reasons.push(format!(
            "Claude Code would remove prompt history for {}. Delete or purge each named session first.",
            conflicting_sessions.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    for subfolder in conflicting_projects {
        reasons.push(format!(
            "Claude Code would remove prompt history for another project in subfolder {subfolder}. Purge it first."
        ));
    }
    if !reasons.is_empty() {
        return Err(reasons.join(" "));
    }
    Ok((unclear || observed.is_err()).then(|| {
        "Some history could not be checked independently. Claude Code applies its own path filter.".into()
    }))
}

#[cfg(target_os = "linux")]
#[derive(serde::Deserialize)]
struct HistoryOwner {
    project: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

/// Paths left by the very short publish window. The name alone is not proof of ownership.
pub(crate) fn interrupted(folder: &Path) -> impl Iterator<Item = PathBuf> {
    store::checked_entries(folder, folder)
        .ok()
        .into_iter()
        .flat_map(|(_, names)| names)
        .filter_map(move |name| {
            let value = name.to_str()?;
            (value == ".kleaner-rewrite" || value.starts_with(".kleaner-rewrite-"))
                .then(|| folder.join(name))
        })
}

/// Native Purge can remove reviewed rows before KLeaner checks what remains.
#[cfg(target_os = "linux")]
pub(crate) fn native_remainder(before: &[Record], after: &[Record]) -> bool {
    let mut after = after.iter().peekable();
    for row in before {
        if after.peek() == Some(&row) {
            after.next();
        }
    }
    after.next().is_none()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::plan::tests::{A, B, Fixture, write};

    #[test]
    fn native_purge_allows_project_orphans_and_protects_surviving_owners() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let project = fixture.path("my app");
        let path = fixture.home("history.jsonl");
        let line = |id: Option<&str>, cwd: &Path| {
            serde_json::json!({
                "sessionId": id, "project": cwd, "display": "fixture", "timestamp": 1,
            })
            .to_string()
        };
        let [_, data] = fixture.collect();
        write(
            &path,
            &format!(
                "{}\n{}",
                line(None, &project),
                line(Some(crate::plan::tests::C), &project)
            ),
        );
        assert!(purge(&data, &project, &[A]).unwrap().is_none());
        write(&path, &line(Some(B), &project));
        assert!(
            purge(&data, &project, &[A])
                .unwrap_err()
                .contains("surviving session")
        );
        let child = project.join("another-project");
        fixture.settings(&[child.to_str().unwrap()]);
        let [_, data] = fixture.collect();
        write(&path, &line(None, &child));
        assert!(
            purge(&data, &project, &[A])
                .unwrap_err()
                .contains("another project")
        );
    }
}
