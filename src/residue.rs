//! The exact effects reviewed for a session deletion or a separate orphan cleanup.

use crate::{
    claude,
    inventory::ProviderData,
    model::{Provider, Root, RootKind, ready_root},
    plan::{Exclusion, PlannedSession, SharedEffect, Version},
    shared::{self, Jsonl, Record},
    store,
};
use sha2::{Digest, Sha256};
use std::{
    fmt, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Jsonl(Jsonl),
    ClaudeSettings,
    Marker,
    Turns,
    Logs,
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
            Format::Jsonl(Jsonl::CodexIndex) => "session index line(s), only if Codex leaves them",
            Format::Jsonl(_) => "prompt history line(s)",
            Format::ClaudeSettings => "exact lastSessionId field(s)",
            Format::Marker => "empty capability marker(s)",
            Format::Turns => "turn metadata and linked fact row(s), only if Codex leaves them",
            Format::Logs => "thread log row(s), only if Codex leaves them",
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

pub(crate) fn paths(
    roots: &[Root],
    provider: Provider,
    ids: &[PlannedSession],
) -> Vec<(PathBuf, Format)> {
    let kind = match provider {
        Provider::Claude => RootKind::ClaudeHome,
        Provider::Codex => RootKind::CodexHome,
    };
    let Some(home) = ready_root(roots, kind) else {
        return Vec::new();
    };
    let mut paths = vec![(
        home.join("history.jsonl"),
        Format::Jsonl(shared::history(provider)),
    )];
    match provider {
        Provider::Claude => {
            if let Ok(path) = claude::account_file(roots) {
                paths.push((path, Format::ClaudeSettings));
            }
        }
        Provider::Codex => {
            paths.push((
                home.join("session_index.jsonl"),
                Format::Jsonl(Jsonl::CodexIndex),
            ));
            for session in ids
                .iter()
                .filter(|session| crate::model::is_session_id(&session.id))
            {
                paths.push((
                    home.join("tui-thread-reference-capabilities")
                        .join(&session.id),
                    Format::Marker,
                ));
            }
            // The first SQLite root is sqlite_home. An explicit log_dir is the second root
            // and overrides only the logs location. A same-named file in the other root
            // can belong to a previous storage configuration.
            let mut databases = roots
                .iter()
                .filter(|root| root.kind == RootKind::CodexSqlite);
            let sqlite = databases.next();
            let logs = databases.next().or(sqlite);
            if let Some(folder) = sqlite.and_then(Root::ready) {
                paths.push((folder.join("turn_metadata_1.sqlite"), Format::Turns));
            }
            if let Some(folder) = logs.and_then(Root::ready) {
                paths.push((folder.join("logs_2.sqlite"), Format::Logs));
            }
        }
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
        Format::Jsonl(kind) => optional(store::inspect(parent, path, |f| kind.records(f)))
            .map(|rows| matching(rows, members)),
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
        Format::Turns | Format::Logs => crate::codex::cleanup::review(path, format, members),
    }
}

pub(crate) fn plan(
    data: &ProviderData,
    version: Option<Version>,
    members: &[PlannedSession],
) -> (Vec<SharedEffect>, Vec<Exclusion>) {
    let mut exclusions = Vec::new();
    let paths = paths(&data.roots, data.provider, members);
    let parents: std::collections::BTreeSet<_> =
        paths.iter().filter_map(|(path, _)| path.parent()).collect();
    for parent in parents {
        for file in interrupted(parent) {
            exclusions.push(Exclusion::InterruptedStage(file));
        }
    }
    if !tested(data.provider, version) {
        exclusions.push(Exclusion::Unverified(disabled().into()));
        return (Vec::new(), exclusions);
    }
    if data.provider == Provider::Codex
        && data
            .unassigned
            .iter()
            .any(|entry| entry.reason == "a state database of an older Codex version")
    {
        exclusions.push(Exclusion::Unverified(
            "An older Codex state database may still own these IDs. KLeaner leaves the shared records for this deletion.".into(),
        ));
        return (Vec::new(), exclusions);
    }
    let mut edits = Vec::new();
    if !data.running.is_empty()
        || data
            .notes
            .iter()
            .any(|note| *note != crate::codex::INDEX_UNREADABLE)
        || !data.blocked.is_empty()
    {
        exclusions.push(Exclusion::Unverified(
            "shared cleanup needs a complete inventory with the provider closed".into(),
        ));
        return (edits, exclusions);
    }
    if data.provider == Provider::Claude
        && let Err(reason) = claude::account_file(&data.roots)
    {
        exclusions.push(Exclusion::Unverified(reason.into()));
    }
    let eligible;
    let members = if data.provider == Provider::Claude {
        eligible = claude_members(data, members);
        for session in members.iter().filter(|s| data.has_other_owner(&s.id)) {
            exclusions.push(Exclusion::Unverified(format!(
                "a job or crash record for {} still exists; its prompt history and last-session pointer can stay",
                session.id
            )));
        }
        eligible.as_slice()
    } else {
        members
    };
    for (path, format) in paths {
        if format == Format::Marker {
            let home =
                ready_root(&data.roots, RootKind::CodexHome).expect("marker path has a Codex home");
            let parent = path.parent().expect("marker path has a parent");
            if let Err(error) = store::checked_directory(home, parent) {
                if error.kind() != io::ErrorKind::NotFound {
                    exclusions.push(Exclusion::Unverified(format!(
                        "{} is not in a verified capability marker folder ({error})",
                        path.display()
                    )));
                }
                continue;
            }
        }
        let inspected = inspect(&path, format, members).and_then(|records| {
            #[cfg(target_os = "linux")]
            if !records.is_empty() {
                crate::execute::mutation::private_parent(&path)?;
                if matches!(
                    format,
                    Format::Jsonl(_) | Format::ClaudeSettings | Format::Marker
                ) {
                    crate::execute::mutation::Snapshot::read(
                        path.parent().ok_or_else(shared::invalid)?,
                        &path,
                    )?;
                }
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

/// Delete only an explicitly selected orphan whose independent on-disk evidence agrees.
pub(crate) fn orphan(
    data: &ProviderData,
    version: Option<Version>,
    id: &str,
) -> Result<(Vec<SharedEffect>, Vec<Exclusion>), String> {
    use crate::model::ResidualLocation;
    if !tested(data.provider, version) {
        return Err(disabled().into());
    }
    if !crate::model::is_session_id(id) {
        return Err("the session ID has an unknown form".into());
    }
    let leftovers = data.leftovers();
    let records: Vec<_> = leftovers
        .records
        .iter()
        .filter(|r| r.evidence.session_id == id)
        .collect();
    if records.is_empty() {
        return Err("no orphan is proven for this ID in this provider home".into());
    }
    let history = records
        .iter()
        .find(|r| {
            r.protection.is_none()
                && matches!(&r.evidence.location, ResidualLocation::Jsonl(path)
            if path.ends_with("history.jsonl"))
        })
        .ok_or("there is no unambiguous history record for this orphan")?;
    if data.provider == Provider::Claude {
        return Err("Claude history alone cannot prove a prior deletion. A known Claude project path can be reviewed with Purge.".into());
    }
    if !records.iter().any(|r| {
        r.protection.is_none()
            && matches!(&r.evidence.location, ResidualLocation::File(path)
            if path.parent().is_some_and(|p| p.ends_with("tui-thread-reference-capabilities")))
    }) {
        return Err("this Codex orphan has no independent capability marker; it may be an incomplete restore".into());
    }
    let members = [PlannedSession {
        id: id.into(),
        project: None,
        role: crate::plan::Role::Session,
        size: 0,
    }];
    let (edits, exclusions) = plan(data, version, &members);
    if let Some(reason) = exclusions
        .iter()
        .find(|reason| !matches!(reason, Exclusion::InterruptedStage(_)))
    {
        return Err(reason.to_string());
    }
    if !edits.iter().any(|edit| {
        matches!(edit, SharedEffect::Cleanup(Edit { format: Format::Jsonl(_), path, .. })
        if matches!(&history.evidence.location, ResidualLocation::Jsonl(p) if p == path))
    }) || !edits.iter().any(|edit| {
        matches!(
            edit,
            SharedEffect::Cleanup(Edit {
                format: Format::Marker,
                ..
            })
        )
    }) {
        return Err("the corroborating history or capability marker could not be rechecked".into());
    }
    Ok((edits, exclusions))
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
    let mut conflicting = std::collections::BTreeSet::new();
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
                    conflicting.insert(format!("surviving session {id}"));
                } else if owned_elsewhere {
                    conflicting.insert("a surviving session with an unrecognized ID".into());
                }
                for subfolder in owned_subfolders.iter().filter(|subfolder| {
                    cwd == **subfolder
                        || cwd
                            .strip_prefix(**subfolder)
                            .is_some_and(|s| s.starts_with('/'))
                }) {
                    conflicting.insert(format!("another project in subfolder {subfolder}"));
                }
            }
        })
    }));
    if !conflicting.is_empty() {
        return Err(format!(
            "Claude Code would remove prompt history for {}. Delete or purge each named session or project first",
            conflicting.into_iter().collect::<Vec<_>>().join(", ")
        ));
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

/// The native index writer can remove selected rows. It cannot add any or remove other rows.
#[cfg(target_os = "linux")]
pub(crate) fn index_residue(
    before: &[Record],
    after: &[Record],
    gone: impl Fn(&str) -> bool,
) -> bool {
    let mut after = after.iter().peekable();
    for row in before {
        if after.peek() == Some(&row) {
            after.next();
        } else if !row.id.as_deref().is_some_and(&gone) {
            return false;
        }
    }
    after.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::plan::tests::B;
    use crate::plan::tests::{A, Fixture, tested, write};
    use std::fs;

    #[cfg(target_os = "linux")]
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

    #[test]
    fn a_custom_log_directory_authorizes_only_the_database_that_codex_uses() {
        let fixture = Fixture::new();
        let [mut data, _] = fixture.collect();
        let logs = fixture.path("custom-logs");
        fs::create_dir(&logs).unwrap();
        data.roots.push(store::root(
            RootKind::CodexSqlite,
            crate::model::Origin::ProviderSettings,
            logs.clone(),
        ));
        let paths = paths(&data.roots, Provider::Codex, &[]);
        assert!(paths.contains(&(logs.join("logs_2.sqlite"), Format::Logs)));
        assert!(paths.contains(&(
            fixture.path("databases/turn_metadata_1.sqlite"),
            Format::Turns
        )));
        assert!(!paths.contains(&(logs.join("turn_metadata_1.sqlite"), Format::Turns)));
        assert!(!paths.contains(&(fixture.path("databases/logs_2.sqlite"), Format::Logs)));
    }

    #[test]
    fn plan_exposes_only_reviewed_residue_and_versions() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let project = fixture.path("my app");
        let line = serde_json::json!({
            "sessionId": A, "project": project, "display": "fixture", "timestamp": 1,
        })
        .to_string();
        write(&fixture.home("history.jsonl"), &line);
        let [_, data] = fixture.collect();
        let ids = [A.into()];
        let preview = tested(&data, crate::plan::Request::Delete(&ids));
        assert_eq!(preview.operations.len(), 1);
        assert_eq!(
            preview.operations[0].shared_changes.len(),
            usize::from(cfg!(target_os = "linux"))
        );
        let untested = crate::plan::plan(
            &data,
            Some(Version(2, 1, 359)),
            &crate::plan::Request::Delete(&ids),
            &crate::plan::check_paths,
        );
        assert!(untested.operations[0].shared_changes.is_empty());
        assert_eq!(
            fs::read_to_string(fixture.home("history.jsonl")).unwrap(),
            line
        );
    }
}
