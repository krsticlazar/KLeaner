//! Joins what the providers' adapters found into one list of projects.

use crate::{
    claude, codex,
    model::{
        EmptyStorage, Inventory, Kept, Memory, Project, Provider, Root, RootKind, Session,
        SubagentLink, ready_root,
    },
    plan::purge_path,
    proc::{self, LiveRecord, Processes, Running},
    store::{self, Env, Memo},
};
use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::{Component, Path, PathBuf, Prefix},
};

pub struct ProviderData {
    pub provider: Provider,
    pub roots: Vec<Root>,
    /// Where each of `roots` really is, because a root may be a link. `None` if it is not ready or
    /// that cannot be found out.
    pub targets: Vec<Option<PathBuf>>,
    pub projects: Vec<Project>,
    pub links: Vec<SubagentLink>,
    /// Codex sessions that must be deleted before the session in their `forked_from`.
    pub side_chats: Vec<String>,
    /// What Codex's database says, to compare with the session files. Empty for Claude Code.
    pub codex_state: codex::State,
    pub unassigned: Vec<Kept>,
    pub memories: Vec<Memory>,
    pub empty_storage: Vec<EmptyStorage>,
    pub other_owners: Vec<String>,
    pub case_sensitive_projects: bool,
    pub notes: Vec<&'static str>,
    /// Programs of the provider, which can have sessions open.
    pub running: Vec<Running>,
    /// Why no project may be purged, whatever its sessions say.
    pub blocked: Vec<String>,
    /// See `claude::entries`. Not in `notes`, because a deletion does not need them.
    pub entries: Result<Vec<String>, &'static str>,
    /// The projects of `entries` that are not in `projects`, so these have no sessions.
    pub without_sessions: Vec<Project>,
}

impl ProviderData {
    pub(crate) fn has_other_owner(&self, id: &str) -> bool {
        self.other_owners
            .iter()
            .any(|owner| !owner.is_empty() && id.starts_with(owner))
    }
}

/// The content of session files that do not change between two inventories. Reading them, above all
/// whole Claude Code transcripts, is most of the work.
#[derive(Clone, Default)]
pub struct Cache {
    codex: Memo<codex::Header>,
    claude: claude::TranscriptMemo,
}

/// `processes` is called after the live records are read, see `Processes::set_claude_states`.
pub fn collect(env: Env, processes: impl FnOnce() -> Processes) -> [ProviderData; 2] {
    let mut cache = Cache::default();
    let found = [Provider::Codex, Provider::Claude].map(|p| Found::read(env, p, &mut cache));
    let processes = processes();
    found.map(|found| found.finish(&processes))
}

/// The same for one provider, without reading unchanged session files again.
pub fn collect_one(
    env: Env,
    provider: Provider,
    cache: &mut Cache,
    processes: impl FnOnce() -> Processes,
) -> ProviderData {
    let found = Found::read(env, provider, cache);
    found.finish(&processes())
}

/// An inventory without the running state.
struct Found {
    provider: Provider,
    roots: Vec<Root>,
    inventory: Inventory,
    side_chats: Vec<String>,
    state: codex::State,
    records: Vec<LiveRecord>,
    entries: Result<Vec<String>, &'static str>,
}

impl Found {
    fn read(env: Env, provider: Provider, cache: &mut Cache) -> Self {
        match provider {
            Provider::Codex => {
                let roots = codex::roots(env);
                let found = codex::inventory(&roots, &mut cache.codex);
                Self {
                    provider,
                    roots,
                    inventory: found.inventory,
                    side_chats: found.side_chats,
                    state: found.state,
                    records: Vec::new(),
                    entries: Ok(Vec::new()),
                }
            }
            Provider::Claude => {
                let roots = claude::roots(env);
                let inventory = claude::inventory(env, &roots, &mut cache.claude);
                let records = ready_root(&roots, RootKind::ClaudeHome).map(proc::live_records);
                Self {
                    provider,
                    entries: claude::entries(&roots),
                    roots,
                    inventory,
                    side_chats: Vec::new(),
                    state: codex::State::default(),
                    records: records.unwrap_or_default(),
                }
            }
        }
    }

    fn finish(self, processes: &Processes) -> ProviderData {
        let Self {
            provider,
            roots,
            mut inventory,
            side_chats,
            state,
            records,
            entries,
        } = self;
        match provider {
            Provider::Codex => {
                processes.set_codex_states(ready_root(&roots, RootKind::CodexHome), &mut inventory);
            }
            Provider::Claude => {
                processes.set_claude_states(&records, &mut inventory);
                let running = processes.claude_running().map(str::to_owned);
                inventory.blocked.extend(running);
            }
        }
        let node = match provider {
            Provider::Claude => processes.node_may_be_claude(),
            Provider::Codex => None,
        };
        if let Some(reason) = processes.desktop_app(provider).or(node) {
            for session in &mut inventory.sessions {
                session.blocked.push(reason.into());
            }
        }
        if !processes.readable() {
            inventory
                .notes
                .push("the list of running programs cannot be read");
        }
        let target = |root: &Root| fs::canonicalize(root.ready()?).ok();
        inventory
            .other_owners
            .extend(records.iter().map(|r| r.session_id.clone()));
        let projects = group(inventory.sessions);
        let storage_name = |name: &str| {
            if inventory.case_sensitive_projects {
                name.to_owned()
            } else {
                name.to_ascii_lowercase()
            }
        };
        let active_storage_names: HashSet<_> = projects
            .iter()
            .filter(|_| !inventory.empty_storage.is_empty())
            .flat_map(|p| &p.sessions)
            .filter_map(|session| session.cwd.as_deref().filter(|path| path.is_absolute()))
            .map(|path| storage_name(&claude::folder_name(path)))
            .collect();
        let (protected, mut empty_storage): (Vec<_>, Vec<_>) =
            inventory.empty_storage.into_iter().partition(|entry| {
                entry
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_none_or(|name| active_storage_names.contains(&storage_name(name)))
            });
        inventory
            .unassigned
            .extend(protected.into_iter().map(|entry| Kept {
                size: Some(0),
                path: entry.path,
                reason: "a listed project can share this storage name",
            }));
        empty_storage.sort_by(|a, b| a.path.cmp(&b.path));
        ProviderData {
            provider,
            without_sessions: without_sessions(entries.as_deref().unwrap_or_default(), &projects),
            targets: roots.iter().map(target).collect(),
            roots,
            projects,
            links: inventory.links,
            side_chats,
            codex_state: state,
            unassigned: inventory.unassigned,
            memories: inventory.memories,
            empty_storage,
            other_owners: inventory.other_owners,
            case_sensitive_projects: inventory.case_sensitive_projects,
            notes: inventory.notes,
            running: processes.running(provider),
            blocked: inventory.blocked,
            entries,
        }
    }
}

/// One project for each folder, and the sessions with an unknown project last.
fn group(sessions: Vec<Session>) -> Vec<Project> {
    let mut projects = BTreeMap::new();
    for session in sessions {
        let path = session.cwd.clone().filter(|path| path.is_absolute());
        let key = path.as_deref().map(key);
        projects
            .entry((key.is_none(), key))
            .or_insert_with(|| Project {
                folder_missing: path.as_deref().map_or(Some(false), folder_missing),
                path,
                sessions: Vec::new(),
            })
            .sessions
            .push(session);
    }
    projects.into_values().collect()
}

/// A missing path only proves that the folder is gone if its root is available.
fn folder_missing(path: &Path) -> Option<bool> {
    (store::on_local_drive(path) && path.ancestors().last().is_some_and(Path::is_dir))
        .then(|| fs::metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound))
}

/// One project for all spellings of an absolute entry. Windows requires a drive letter.
fn without_sessions(entries: &[String], projects: &[Project]) -> Vec<Project> {
    let known = |id: &str| {
        projects
            .iter()
            .any(|p| p.path.as_deref().map(key).as_deref() == Some(id))
    };
    let mut found = BTreeMap::new();
    for entry in entries {
        let path = purge_path(Path::new(entry));
        let supported = !cfg!(windows)
            || matches!(path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)));
        let id = key(&path);
        if path.is_absolute() && supported && !known(&id) {
            found.entry(id).or_insert_with(|| Project {
                folder_missing: folder_missing(&path),
                path: Some(path),
                sessions: Vec::new(),
            });
        }
    }
    found.into_values().collect()
}

/// The same for every spelling of one path.
pub fn key(path: &Path) -> String {
    let path = path.to_string_lossy();
    if !cfg!(windows) {
        return path.trim_end_matches('/').to_owned();
    }
    let path = path.replace('/', "\\").to_lowercase();
    let path = match path.strip_prefix(r"\\?\unc\") {
        Some(share) => format!(r"\\{share}"),
        None => path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned(),
    };
    path.trim_end_matches('\\').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        proc::tests::{claude_app, none},
        store::tests::env,
    };

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "reads a 384 MiB synthetic profile to measure inventory cache cost"]
    fn claude_inventory_cache_measurement() {
        use std::{io::Write, time::Instant};
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("claude");
        let project = scratch.path().join("checkout");
        let storage = home.join("projects").join(claude::folder_name(&project));
        fs::create_dir_all(&storage).unwrap();
        let lookup = env(&[("CLAUDE_CONFIG_DIR", &home), ("TMPDIR", scratch.path())]);
        let payload = "x".repeat(32768);
        for i in 0..24 {
            let id = format!("00000000-0000-4000-8000-{i:012x}");
            let mut file = std::io::BufWriter::new(
                fs::File::create(storage.join(format!("{id}.jsonl"))).unwrap(),
            );
            let row =
                serde_json::json!({"type":"user","sessionId":id,"cwd":project,"ignored":payload});
            for _ in 0..512 {
                writeln!(file, "{row}").unwrap();
            }
        }
        let bytes: u64 = fs::read_dir(&storage)
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum();
        let scan = |cache: &mut Cache| {
            let started = Instant::now();
            let data = collect_one(&lookup, Provider::Claude, cache, none);
            assert_eq!(data.projects[0].sessions.len(), 24);
            started.elapsed()
        };
        // Warm the filesystem before comparing parse time with metadata-only inventory.
        scan(&mut Cache::default());
        let mut cache = Cache::default();
        let cold = (0..3).map(|_| scan(&mut Cache::default())).min().unwrap();
        scan(&mut cache);
        let warm = (0..3).map(|_| scan(&mut cache)).min().unwrap();
        println!("{bytes} bytes, cold scan {cold:?}, cached scan {warm:?} (best of three)");
    }

    #[cfg(windows)]
    #[test]
    fn sessions_are_grouped_by_project() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let day = home.join("sessions/2026/12/13");
        let archive = home.join("archived_sessions");
        for folder in [&day, &archive, &temp.path().join("my-app")] {
            fs::create_dir_all(folder).unwrap();
        }
        let app = temp.path().join("my-app").to_string_lossy().into_owned();
        let gone = temp.path().join("my_app").to_string_lossy().into_owned();
        let mut total = 0;
        for (number, folder, cwd) in [
            (1, &day, app.clone()),
            (2, &archive, app.to_uppercase().replace('\\', "/") + "/"),
            (3, &day, format!(r"\\?\{app}")),
            (4, &day, gone),
            (5, &day, "relative".into()),
        ] {
            let id = format!("aaaaaaaa-0000-4000-8000-00000000000{number}");
            let row = serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":cwd}});
            let text = format!("{row}\n");
            total += text.len() as u64;
            let name = format!("rollout-2026-12-13T12-00-00-{id}.jsonl");
            fs::write(folder.join(name), text).unwrap();
        }
        let env = env(&[("CODEX_HOME", &home), ("CLAUDE_CONFIG_DIR", &home)]);
        let [codex, claude] = collect(&env, none);
        assert!(claude.projects.is_empty());
        let projects: Vec<_> = codex
            .projects
            .iter()
            .map(|p| (p.path.is_some(), p.folder_missing, p.sessions.len()))
            .collect();
        assert_eq!(
            projects,
            [
                (true, Some(false), 3),
                (true, Some(true), 1),
                (false, Some(false), 1)
            ]
        );
        let archived = codex.projects[0].sessions.iter().filter(|s| s.archived);
        assert_eq!(archived.count(), 1);
        assert_eq!(codex.projects.iter().map(Project::size).sum::<u64>(), total);
    }

    #[cfg(windows)]
    #[test]
    fn an_unavailable_or_network_folder_is_not_checked() {
        let root = ('D'..='Z')
            .map(|letter| std::path::PathBuf::from(format!("{letter}:\\")))
            .find(|root| !root.exists())
            .expect("an unused drive letter");
        for path in [
            root.join("project"),
            r"\\192.0.2.1\share\project".into(),
            r"\\?\UNC\192.0.2.1\share\project".into(),
        ] {
            let mut session = Session::new("session".into());
            session.cwd = Some(path);
            assert_eq!(group(vec![session])[0].folder_missing, None);
        }
    }

    #[test]
    fn a_running_desktop_app_blocks_only_its_own_provider() {
        let temp = tempfile::tempdir().unwrap();
        let id = "aaaaaaaa-0000-4000-8000-000000000001";
        for (name, row) in [
            (
                format!("sessions/2026/12/13/rollout-2026-12-13T12-00-00-{id}.jsonl"),
                serde_json::json!({"type": "session_meta", "payload": {"id": id}}),
            ),
            (
                format!("projects/x/{id}.jsonl"),
                serde_json::json!({"type": "user", "sessionId": id, "cwd": temp.path()}),
            ),
        ] {
            let path = temp.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("{row}\n")).unwrap();
        }
        let env = env(&[
            ("CODEX_HOME", temp.path()),
            ("CLAUDE_CONFIG_DIR", temp.path()),
            ("TMPDIR", temp.path()),
        ]);
        let blocked = |processes: fn() -> Processes| {
            collect(&env, processes).map(|data| {
                let reasons = &data.projects[0].sessions[0].blocked;
                reasons.iter().any(|reason| reason.contains("quit the app"))
            })
        };
        assert_eq!(blocked(none), [false, false]);
        assert_eq!(blocked(claude_app), [false, true]);
    }
}

#[cfg(test)]
mod empty_storage_tests {
    use crate::{
        claude,
        plan::tests::{A, B, Fixture},
        store,
    };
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
}
