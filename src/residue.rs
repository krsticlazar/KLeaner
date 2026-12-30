//! The exact effects reviewed for a session deletion or a separate orphan cleanup.

use crate::{
    claude,
    inventory::ProviderData,
    model::{Provider, Root, RootKind, ready_root},
    plan::{Exclusion, PlannedSession, SharedEffect, Version},
    shared::{self, Fingerprint, Jsonl, Record},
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
    if !tested(data.provider, version) {
        return (Vec::new(), vec![Exclusion::Unverified(disabled().into())]);
    }
    let mut edits = Vec::new();
    let mut exclusions = Vec::new();
    if !data.running.is_empty() || !data.notes.is_empty() || !data.blocked.is_empty() {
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
    let paths = paths(&data.roots, data.provider, members);
    let parents: std::collections::BTreeSet<_> =
        paths.iter().filter_map(|(path, _)| path.parent()).collect();
    for parent in parents {
        for file in interrupted(parent) {
            exclusions.push(Exclusion::InterruptedStage(file));
        }
    }
    for (path, format) in paths {
        match inspect(&path, format, members) {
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
        return Err("Claude history alone cannot prove a prior deletion or distinguish an incomplete restore".into());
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

pub(crate) struct PurgeReview {
    pub prompts: Vec<Fingerprint>,
    pub projects: Vec<(String, Fingerprint)>,
}

/// Independently inspect what the native path filter can touch. A dry-run count does not
/// establish ownership. Browsing/adding new provider formats requires a new fixture.
pub(crate) fn purge(roots: &[Root], project: &Path, ids: &[&str]) -> Result<PurgeReview, String> {
    let home = ready_root(roots, RootKind::ClaudeHome).ok_or("the Claude home cannot be read")?;
    let history = home.join("history.jsonl");
    let path = project
        .to_str()
        .ok_or("the project path cannot be matched exactly")?;
    #[cfg(windows)]
    let normalized = path.replace('\\', "/");
    #[cfg(windows)]
    let path = normalized.as_str();
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Err("a root directory cannot be purged".into());
    }
    let mut prompts = Vec::new();
    optional(store::inspect(home, &history, |file| {
        Jsonl::ClaudeHistory.scan(file, |id, cwd, line| {
            if cfg!(windows) && line.iter().any(|b| !b.is_ascii_whitespace()) {
                return Err(io::Error::other(
                    "the native Windows history filter needs a version-specific check",
                ));
            }
            if let Some(cwd) = cwd
                && (cwd == path || cwd.strip_prefix(path).is_some_and(|s| s.starts_with('/')))
            {
                if !id.as_deref().is_some_and(|id| ids.contains(&id)) {
                    return Err(io::Error::other(
                        "the native filter would remove a prompt without a selected owner",
                    ));
                }
                prompts.push(Sha256::digest(line).into());
            }
            Ok(())
        })
    }))
    .map_err(|e| format!("{}: {e}", history.display()))?;
    let config = claude::account_file(roots)?;
    let projects = optional(store::inspect(
        config.parent().ok_or("missing account directory")?,
        &config,
        |file| {
            let text = shared::config_bytes(file)?;
            let mut entries = Vec::new();
            for entry in shared::projects(&text)? {
                if entry.key == path || entry.key.strip_suffix('/') == Some(path) {
                    if !entry.can_purge() {
                        return Err(io::Error::other(
                            "the project's settings include protected or unrecognized fields",
                        ));
                    }
                    entries.push((entry.key, entry.fingerprint));
                }
            }
            Ok(entries)
        },
    ))
    .map_err(|e| format!("{}: {e}", config.display()))?;
    Ok(PurgeReview { prompts, projects })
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
    fn native_purge_does_not_accept_an_unowned_history_row_or_a_secret_project_entry() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let project = fixture.path("my app");
        let path = fixture.home("history.jsonl");
        let line = |id: &str| {
            serde_json::json!({
                "sessionId": id, "project": project, "display": "fixture", "timestamp": 1,
            })
            .to_string()
        };
        let [_, data] = fixture.collect();
        write(&path, &line(B));
        assert!(
            purge(&data.roots, &project, &[A])
                .err()
                .unwrap()
                .contains("selected owner")
        );
        assert_eq!(purge(&data.roots, &project, &[B]).unwrap().prompts.len(), 1);
        let config = serde_json::json!({
            "projects": { project.to_str().unwrap(): {"mcpServers": {"fixture": {"env": {"TOKEN": "secret-value"}}}}}
        });
        write(&fixture.home(".claude.json"), &config.to_string());
        let reason = purge(&data.roots, &project, &[B]).err().unwrap();
        assert!(reason.contains("protected or unrecognized"));
        assert!(!reason.contains("secret-value"));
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
