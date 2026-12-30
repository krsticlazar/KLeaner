//! Private Codex capability markers and read-only Claude history checks.

use crate::{
    inventory::ProviderData,
    model::{Provider, RootKind, ready_root},
    plan::{Exclusion, PlannedSession, SharedEffect, Version},
    shared, store,
};
use std::{io, path::Path};

pub(crate) fn tested(provider: Provider, version: Option<Version>) -> bool {
    cfg!(target_os = "linux")
        && version
            == Some(match provider {
                Provider::Claude => Version(2, 1, 358),
                Provider::Codex => Version(0, 180, 0),
            })
}

fn optional<T: Default>(value: io::Result<T>) -> io::Result<T> {
    match value {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        other => other,
    }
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
    let mut effects = Vec::new();
    let mut exclusions = Vec::new();
    for session in members
        .iter()
        .filter(|session| crate::model::is_session_id(&session.id))
    {
        let path = folder.join(&session.id);
        let inspected = inspect_marker(&path).and_then(|identity| {
            #[cfg(target_os = "linux")]
            if identity.is_some() {
                crate::execute::mutation::private_parent(&path)?;
                crate::execute::mutation::MarkerSnapshot::read(&folder, &path)?;
            }
            Ok(identity)
        });
        match inspected {
            Ok(Some(identity)) => effects.push(SharedEffect::CodexMarker { path, identity }),
            Ok(None) => {}
            Err(error) => exclusions.push(Exclusion::Unverified(format!(
                "{} could not be reviewed for cleanup ({error})",
                path.display()
            ))),
        }
    }
    (effects, exclusions)
}

pub(crate) fn inspect_marker(path: &Path) -> io::Result<Option<store::Identity>> {
    let parent = path.parent().ok_or_else(shared::invalid)?;
    optional(store::inspect(parent, path, |f| {
        if f.metadata()?.len() != 0 {
            return Err(io::Error::other("the capability marker is not empty"));
        }
        let (_, identity) = store::checked_file(parent, path)?;
        Ok(Some(identity))
    }))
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
