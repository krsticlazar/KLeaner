//! Read-only evidence. An exact owner key alone does not prove prior deletion.

use super::{ProviderData, key};
use crate::{
    claude, codex,
    model::{
        Provider, ResidualLocation, RootKind, RootState, RunState, VerifiedResidual, is_session_id,
        ready_root,
    },
    store,
};
use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, MapAccess, Visitor},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::{self, BufReader},
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(crate) struct Leftovers {
    pub records: Vec<Record>,
    pub project_history: BTreeMap<PathBuf, usize>,
    pub unclear: Vec<Unclear>,
}

pub(crate) struct Record {
    pub evidence: VerifiedResidual,
    pub protection: Option<&'static str>,
}

pub(crate) struct Unclear {
    pub path: PathBuf,
    pub count: Option<usize>,
    pub reason: &'static str,
}

impl Leftovers {
    pub(super) fn read(data: &ProviderData) -> Self {
        let mut out = Self::default();
        let kind = match data.provider {
            Provider::Claude => RootKind::ClaudeHome,
            Provider::Codex => RootKind::CodexHome,
        };
        let Some(home) = ready_root(&data.roots, kind) else {
            return out;
        };
        if store::checked_directory(home, home).is_err() {
            out.unclear(
                home,
                None,
                "the physical provider home could not be verified",
            );
            return out;
        }
        let mut owners = BTreeSet::new();
        let mut incomplete = !data.notes.is_empty()
            || !data.blocked.is_empty()
            || !data.running.is_empty()
            || data.roots.iter().any(|root| {
                root.kind != RootKind::ClaudeTemp
                    && matches!(root.state, RootState::Unknown(_) | RootState::Unreadable(_))
            });
        for session in data.projects.iter().flat_map(|p| &p.sessions) {
            owners.insert(session.id.split('/').next().unwrap_or_default());
            owners.extend(session.forked_from.as_deref());
            incomplete |= session.state != RunState::Dead || !session.blocked.is_empty();
        }
        for link in data.links.iter().chain(&data.codex_state.links) {
            owners.extend([link.parent_id.as_str(), link.child_id.as_str()]);
        }
        owners.extend(data.other_owners.iter().map(String::as_str));
        let kept = data.unassigned.iter().chain(
            data.projects
                .iter()
                .flat_map(|p| &p.sessions)
                .flat_map(|s| &s.kept),
        );
        for kept in kept {
            let path = &kept.path;
            if data.provider == Provider::Claude && path.starts_with(home.join("projects")) {
                // A set-aside transcript can be a restoration source. Never read its contents here.
                if let Some(id) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.get(..36))
                    .filter(|id| is_session_id(id))
                {
                    owners.insert(id);
                }
                incomplete |= path.extension().is_some_and(|ext| ext == "jsonl");
            }
            if data.provider == Provider::Codex
                && (path.starts_with(home.join("sessions"))
                    || path.starts_with(home.join("archived_sessions"))
                    || kept.reason == "a state database of an older Codex version")
            {
                incomplete = true;
            }
        }
        let protection = incomplete.then_some("session ownership could not be checked completely");
        // Claude background jobs also use short prefixes.
        let prefixes: Vec<_> = data
            .other_owners
            .iter()
            .map(String::as_str)
            .filter(|name| !name.is_empty() && name.len() < 36)
            .collect();
        let excluded =
            |id: &str| owners.contains(id) || prefixes.iter().any(|&prefix| id.starts_with(prefix));

        match data.provider {
            Provider::Claude => {
                out.history(home, "history.jsonl", "sessionId", &excluded, protection);
                let active: BTreeSet<_> = data
                    .projects
                    .iter()
                    .filter_map(|p| p.path.as_deref().map(key))
                    .collect();
                out.project_history
                    .retain(|path, _| !active.contains(&key(path)));
                claude::residual_settings(&data.roots, &mut out, &excluded, protection);
                claude::residual_files(home, &mut out, &excluded, protection);
            }
            Provider::Codex => {
                out.history(home, "history.jsonl", "session_id", &excluded, protection);
                out.history(home, "session_index.jsonl", "id", &excluded, protection);
                codex::residual_markers(home, &mut out, &excluded, protection);
                codex::residual_databases(&data.roots, &mut out, &excluded);
            }
        }
        out
    }

    pub(crate) fn add(
        &mut self,
        session_id: String,
        location: ResidualLocation,
        count: usize,
        protection: Option<&'static str>,
    ) {
        if let Some(count) = NonZeroUsize::new(count) {
            self.records.push(Record {
                evidence: VerifiedResidual {
                    session_id,
                    location,
                    count,
                },
                protection,
            });
        }
    }

    pub(crate) fn unclear(&mut self, path: &Path, count: Option<usize>, reason: &'static str) {
        self.unclear.push(Unclear {
            path: path.into(),
            count,
            reason,
        });
    }

    fn history(
        &mut self,
        home: &Path,
        name: &str,
        owner_key: &str,
        excluded: &impl Fn(&str) -> bool,
        protection: Option<&'static str>,
    ) {
        let path = home.join(name);
        let Some((counts, projects, unclear)) = read_optional(
            home,
            &path,
            |file| {
                let (mut counts, mut projects, mut unclear) = (BTreeMap::new(), BTreeMap::new(), 0);
                store::inspect_records(BufReader::new(file), |line| {
                    if line.is_some_and(|line| line.trim().is_empty()) {
                        return;
                    }
                    let Some(row) =
                        line.and_then(|line| serde_json::from_str::<HistoryRow>(line).ok())
                    else {
                        unclear += 1;
                        return;
                    };
                    match row.owner {
                        Some((key, Some(id))) if key == owner_key && is_session_id(&id) => {
                            if !excluded(&id) {
                                *counts.entry(id).or_insert(0) += 1;
                            }
                        }
                        None if owner_key == "sessionId" => {
                            if let Some(path) =
                                row.project.filter(|path| Path::new(path).is_absolute())
                            {
                                *projects.entry(PathBuf::from(path)).or_insert(0) += 1;
                            } else {
                                unclear += 1;
                            }
                        }
                        _ => unclear += 1,
                    }
                })?;
                Ok((counts, projects, unclear))
            },
            self,
        ) else {
            return;
        };
        let protection = protection
            .or((unclear > 0).then_some("other records in the file have unclear ownership"));
        for (id, count) in counts {
            self.add(id, ResidualLocation::Jsonl(path.clone()), count, protection);
        }
        self.project_history.extend(projects);
        if unclear != 0 {
            self.unclear(
                &path,
                Some(unclear),
                "records with unknown or conflicting keys",
            );
        }
    }
}

pub(crate) fn read_optional<T>(
    root: &Path,
    path: &Path,
    read: impl FnOnce(&mut std::fs::File) -> io::Result<T>,
    out: &mut Leftovers,
) -> Option<T> {
    match store::inspect(root, path, read) {
        Ok(data) => Some(data),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => {
            out.unclear(
                path,
                None,
                "the file's format or physical location could not be verified",
            );
            None
        }
    }
}

#[derive(Default)]
struct HistoryRow {
    owner: Option<(String, Option<String>)>,
    project: Option<String>,
}

impl<'de> Deserialize<'de> for HistoryRow {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Row;
        impl<'de> Visitor<'de> for Row {
            type Value = HistoryRow;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object with unique record keys")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut fields: M) -> Result<Self::Value, M::Error> {
                let mut row = HistoryRow::default();
                let mut seen = BTreeSet::new();
                while let Some(key) = fields.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom("duplicate record key"));
                    }
                    match key.as_str() {
                        "sessionId" | "session_id" | "id" => {
                            if row.owner.is_some() {
                                return Err(de::Error::custom("conflicting owner keys"));
                            }
                            row.owner = Some((key, fields.next_value()?));
                        }
                        "project" => row.project = fields.next_value()?,
                        _ => {
                            fields.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(row)
            }
        }
        de.deserialize_map(Row)
    }
}

/// Read projects by exact key and refuse duplicate keys before reporting a last-session reference.
pub(crate) fn deserialize_projects<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    de: D,
) -> Result<BTreeMap<String, T>, D::Error> {
    struct Projects<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Projects<T> {
        type Value = BTreeMap<String, T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a projects object with unique keys")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut fields: M) -> Result<Self::Value, M::Error> {
            let mut projects = BTreeMap::new();
            while let Some(key) = fields.next_key::<String>()? {
                if projects.contains_key(&key) {
                    return Err(de::Error::custom("duplicate project key"));
                }
                projects.insert(key, fields.next_value()?);
            }
            Ok(projects)
        }
    }
    de.deserialize_map(Projects(std::marker::PhantomData))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::tests::{A, B, C, D, Fixture};
    use serde_json::json;
    use std::fs;

    #[test]
    fn physical_empty_storage_survives_missing_settings_and_name_collisions() {
        let fixture = Fixture::new();
        let bare = fixture.home("projects/-unknown-real-path");
        let memory = fixture.home("projects/-unknown-with-memory/memory");
        let active = fixture.path("my-app");
        let shared_name = claude::folder_name(&active);
        let shared = fixture.home("projects").join(&shared_name);
        assert_eq!(shared_name, claude::folder_name(&fixture.path("my_app")));
        let dotfile = fixture.home("projects/-hidden/.keep");
        let populated = fixture.home("projects/-populated/memory/content");
        for directory in [
            &bare,
            &memory,
            &shared,
            dotfile.parent().unwrap(),
            populated.parent().unwrap(),
        ] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::write(&dotfile, []).unwrap();
        fs::write(&populated, b"private memory").unwrap();
        fs::create_dir_all(fixture.home("projects/.protected")).unwrap();
        fixture.claude("my-app", A);
        fixture.claude("my_app", B);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::symlink;
            symlink(&bare, fixture.home("projects/-link")).unwrap();
            let parent = fixture.home("projects/-linked-memory");
            fs::create_dir(&parent).unwrap();
            symlink(&memory, parent.join("memory")).unwrap();
        }
        let [_, found] = fixture.collect();
        assert!(found.entries.is_err());
        assert!(found.without_sessions.is_empty());
        assert_eq!(found.empty_storage.len(), 2);
        for empty in &found.empty_storage {
            assert_eq!(empty.root, fixture.home("projects"));
            assert_eq!(
                store::checked_directory(&empty.root, &empty.path)
                    .unwrap()
                    .1,
                empty.identity
            );
            assert_eq!(
                store::checked_directory(&empty.root, &empty.root)
                    .unwrap()
                    .1,
                empty.root_identity
            );
        }
        assert_eq!(found.empty_storage[0].path, bare);
        assert!(found.empty_storage[0].memory_identity.is_none());
        assert_eq!(found.empty_storage[1].path, memory.parent().unwrap());
        assert!(found.empty_storage[1].memory_identity.is_some());
        assert!(found.unassigned.iter().any(|item| item.path == shared));
        assert!(dotfile.exists() && populated.exists() && bare.is_dir() && memory.is_dir());
    }

    #[test]
    fn claude_only_reports_exact_keys_and_preserves_unknown_records() {
        let fixture = Fixture::new();
        fixture.claude("my app", A);
        let set_aside = fixture.home(&format!("projects/p/{B}.jsonl.superseded-example"));
        fs::write(set_aside, b"do not open").unwrap();
        let old = fixture.path("old-missing");
        let history = [
            json!({"sessionId":A,"display":"SECRET"}).to_string(),
            json!({"sessionId":B,"display":"SECRET"}).to_string(),
            json!({"sessionId":C,"display":"SECRET","project":old}).to_string(),
            json!({"display":"SECRET","project":old,"nested":{"sessionId":D}}).to_string(),
            format!(r#"{{"sessionId":"{D}","sessionId":"{C}"}}"#),
            format!(r#"{{"sessionId":"{D}","session_id":"{C}"}}"#),
            json!({"sessionId":C,"display":"SECRET"}).to_string(),
        ]
        .join("\r\n");
        let history_path = fixture.home("history.jsonl");
        fs::write(&history_path, &history).unwrap();
        let config = json!({"oauth": "SECRET", "projects": {
            old.to_str().unwrap(): {"lastSessionId":C,"mcpServers":{"SECRET":"SECRET"}}
        }})
        .to_string();
        let settings_path = fixture.home(".claude.json");
        fs::write(&settings_path, &config).unwrap();
        let session_env = fixture.home(&format!("session-env/{C}"));
        fs::create_dir_all(&session_env).unwrap();
        fs::write(session_env.join("hook.sh"), b"SECRET").unwrap();
        let [_, found] = fixture.collect();
        let residuals = found.leftovers();
        assert_eq!(residuals.project_history, [(old.clone(), 1)].into());
        assert_eq!(residuals.records.len(), 3);
        assert!(
            residuals
                .records
                .iter()
                .all(|r| r.evidence.session_id == C && r.protection.is_some())
        );
        assert!(residuals.records.iter().any(|r| r.evidence.location
            == ResidualLocation::Jsonl(history_path.clone())
            && r.evidence.count.get() == 2));
        assert!(residuals.records.iter().any(|r| r.evidence.location
            == ResidualLocation::ClaudeSettings {
                path: settings_path.clone(),
                project: old.clone(),
            }));
        assert_eq!(residuals.unclear[0].count, Some(2));
        assert_eq!(fs::read_to_string(history_path).unwrap(), history);
        assert_eq!(fs::read_to_string(settings_path).unwrap(), config);
    }

    #[test]
    fn codex_groups_only_exact_columns_in_configured_roots() {
        let fixture = Fixture::new();
        fixture.codex(A, true, "", "");
        fixture.codex(B, false, "fork", D);
        let home = fixture.path("codex č 東");
        fs::create_dir(fixture.path("logs")).unwrap();
        let logs = fixture.path("logs");
        fs::write(
            home.join("config.toml"),
            format!("log_dir = {}\n", json!(logs)),
        )
        .unwrap();
        fs::write(home.join("history.jsonl"), format!(
            "{{\"session_id\":\"{A}\"}}\n{{\"session_id\":\"{C}\",\"text\":\"SECRET\"}}\n{{\"session_id\":\"{D}\"}}\n"
        )).unwrap();
        fs::write(home.join("session_index.jsonl"), format!(
            "{{\"id\":\"{A}\",\"thread_name\":\"{C}\"}}\n{{\"id\":\"{C}\",\"thread_name\":\"SECRET\"}}"
        )).unwrap();
        let marker = home.join("tui-thread-reference-capabilities").join(C);
        fs::create_dir(marker.parent().unwrap()).unwrap();
        fs::write(&marker, []).unwrap();
        for (path, schema) in [
            (
                fixture.path("databases/turn_metadata_1.sqlite"),
                format!(
                    "CREATE TABLE turns (id INTEGER PRIMARY KEY, rollout TEXT, turn_id TEXT);\n
                 CREATE TABLE facts (turn INTEGER, data TEXT);\n
                 INSERT INTO turns VALUES (1,'{C}','SECRET'),(2,'{A}','{C}');
                 INSERT INTO facts VALUES (1,'SECRET'),(2,'{C}'),(3,'{C}');"
                ),
            ),
            (
                logs.join("logs_2.sqlite"),
                format!(
                    "CREATE TABLE logs (thread_id TEXT, body TEXT);
                 INSERT INTO logs VALUES ('{C}','SECRET'),('{A}','{C}'),(NULL,'{C}');"
                ),
            ),
        ] {
            rusqlite::Connection::open(path)
                .unwrap()
                .execute_batch(&schema)
                .unwrap();
        }
        let [codex, _] = fixture.collect();
        let residuals = codex.leftovers();
        assert!(
            residuals.records.iter().all(|r| r.evidence.session_id == C),
            "{:?}",
            residuals
                .records
                .iter()
                .map(|r| &r.evidence)
                .collect::<Vec<_>>()
        );
        assert_eq!(residuals.records.len(), 6);
        assert!(
            residuals
                .records
                .iter()
                .all(|r| r.evidence.count.get() == 1)
        );
        assert!(residuals.records.iter().any(|r| matches!(&r.evidence.location,
            ResidualLocation::Sqlite { database, table } if *database == logs.join("logs_2.sqlite") && table == "logs")));
        let before = fs::read(logs.join("logs_2.sqlite")).unwrap();
        fs::write(logs.join("logs_2.sqlite-wal"), b"not safe to open").unwrap();
        let new = codex.leftovers();
        assert!(
            new.unclear
                .iter()
                .any(|item| item.path == logs.join("logs_2.sqlite"))
        );
        assert!(!new.records.iter().any(|r| matches!(&r.evidence.location,
            ResidualLocation::Sqlite { table, .. } if table == "logs")));
        assert_eq!(fs::read(logs.join("logs_2.sqlite")).unwrap(), before);
        assert!(!logs.join("logs_2.sqlite-shm").exists());
    }
}
