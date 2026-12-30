use crate::{
    inventory::{
        key,
        leftovers::{Leftovers, read_optional},
    },
    model::{
        EmptyStorage, Inventory, Kept, Memory, Origin, OwnedFile, ResidualLocation, Root, RootKind,
        RootState, Session, SubagentLink, is_session_id, ready_root, record_time,
    },
    store::{self, Env},
};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    fs::{self, Metadata},
    io::{self, BufReader},
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
#[path = "claude/linux.rs"]
mod linux;
#[cfg(target_os = "linux")]
use linux::temp_root;
#[cfg(target_os = "linux")]
#[path = "claude/cleanup.rs"]
pub(crate) mod cleanup;

#[cfg(target_os = "linux")]
pub(crate) const TASK_OUTPUT_LINKS: &str = "links to subagent transcripts stay in the temp folder";
pub(crate) const TOOL_RESULTS_SHARED: &str = "another session can still use these tool results";

#[cfg(not(target_os = "linux"))]
#[path = "claude/windows.rs"]
mod windows;
#[cfg(not(target_os = "linux"))]
use windows::temp_root;

/// The Claude home first, then its temp folder.
// shortcut: managed settings are not read; read them if Claude Code users on managed PCs report
// sessions in a folder that is not listed.
pub fn roots(env: Env) -> Vec<Root> {
    let home = store::home_root(env, RootKind::ClaudeHome, "CLAUDE_CONFIG_DIR", ".claude");
    let settings = home.ready().and_then(settings);
    let temp = if mentions(&settings, &["CLAUDE_CODE_TMPDIR", "TEMP", "TMP"])
        || (cfg!(target_os = "linux") && mentions(&settings, &["TMPDIR"]))
    {
        store::unknown(
            RootKind::ClaudeTemp,
            Origin::ProviderSettings,
            "settings.json may set another temp folder or cannot be read",
        )
    } else {
        temp_root(env)
    };
    let mut roots = vec![home, temp];
    if settings.is_some() && mentions(&settings, &["CLAUDE_CONFIG_DIR"]) {
        roots.push(store::unknown(
            RootKind::ClaudeHome,
            Origin::ProviderSettings,
            "settings.json sets another Claude folder",
        ));
    }
    roots
}

/// The names in the `env` block of the settings, or `None` if they cannot be read.
fn settings(home: &Path) -> Option<Vec<String>> {
    let Some(text) = store::read_settings(home, "settings.json").ok()? else {
        return Some(Vec::new());
    };
    let settings: Map<String, Value> = serde_json::from_str(&text).ok()?;
    match settings.get("env") {
        None => Some(Vec::new()),
        Some(env) => Some(env.as_object()?.keys().cloned().collect()),
    }
}

/// Resolve the one account file without following alternate settings or guessing its location.
pub(crate) fn account_file(roots: &[Root]) -> Result<PathBuf, &'static str> {
    let mut homes = roots
        .iter()
        .filter(|root| root.kind == RootKind::ClaudeHome);
    let (Some(root), None) = (homes.next(), homes.next()) else {
        return Err("there may be a second Claude folder");
    };
    let home = root.ready().ok_or("the Claude home cannot be read")?;
    match fs::symlink_metadata(home.join(".config.json")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return Err("the Claude home has a .config.json, which KLeaner does not read"),
    }
    let folder = match root.origin {
        Origin::Default => home.parent().ok_or(".claude.json has no verified parent")?,
        _ => home,
    };
    Ok(folder.join(".claude.json"))
}

/// Only project names leave the account-file parser.
pub fn entries(roots: &[Root]) -> Result<Vec<String>, &'static str> {
    #[derive(Deserialize)]
    struct Settings {
        #[serde(default)]
        projects: HashMap<String, serde::de::IgnoredAny>,
    }
    let path = account_file(roots)?;
    let unreadable = ".claude.json is missing or cannot be read";
    let text = store::read_settings(path.parent().ok_or(unreadable)?, ".claude.json")
        .ok()
        .flatten()
        .ok_or(unreadable)?;
    let settings: Settings = text
        .trim_start()
        .starts_with('{')
        .then(|| serde_json::from_str(&text).ok())
        .flatten()
        .ok_or(unreadable)?;
    let mut keys: Vec<_> = settings.projects.into_keys().collect();
    keys.sort();
    Ok(keys)
}

pub(crate) fn residual_settings(
    roots: &[Root],
    out: &mut Leftovers,
    excluded: &impl Fn(&str) -> bool,
    protection: Option<&'static str>,
) {
    let path = match account_file(roots) {
        Ok(path) => path,
        Err(reason) => {
            if let Some(home) = ready_root(roots, RootKind::ClaudeHome) {
                out.unclear(home, None, reason);
            }
            return;
        }
    };
    let Some(pointers) = read_optional(
        path.parent().expect("account file has a parent"),
        &path,
        |file| {
            let text = crate::shared::config_bytes(file)?;
            Ok(crate::shared::projects(&text)?
                .into_iter()
                .filter_map(|p| Some((p.key, p.last?)))
                .collect::<Vec<_>>())
        },
        out,
    ) else {
        return;
    };
    for (project, id) in pointers {
        if !excluded(&id) {
            if Path::new(&project).is_absolute() {
                out.add(
                    id,
                    ResidualLocation::ClaudeSettings {
                        path: path.clone(),
                        project: project.into(),
                    },
                    1,
                    protection.or(Some("account settings require separate verification")),
                );
            } else {
                out.unclear(
                    &path,
                    Some(1),
                    "a last-session pointer has an unexpected key",
                );
            }
        }
    }
}

pub(crate) fn residual_files(
    home: &Path,
    out: &mut Leftovers,
    excluded: &impl Fn(&str) -> bool,
    protection: Option<&'static str>,
) {
    for kind in ["debug", "session-env", "file-history", "tasks"] {
        let folder = home.join(kind);
        let names = match store::checked_entries(home, &folder) {
            Ok((_, names)) => names,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                out.unclear(&folder, None, "the storage folder could not be verified");
                continue;
            }
        };
        for name in names {
            let Some(text) = name.to_str() else { continue };
            let id = if kind == "debug" {
                text.strip_suffix(".txt").unwrap_or_default()
            } else {
                text
            };
            if !is_session_id(id) || excluded(id) {
                continue;
            }
            let path = folder.join(&name);
            let (location, reason) = if kind == "debug" {
                if store::checked_file(home, &path).is_err() {
                    out.unclear(&path, Some(1), "the debug log could not be verified");
                    continue;
                }
                (ResidualLocation::File(path), protection)
            } else {
                let names = match store::checked_entries(home, &path) {
                    Ok((_, names)) => names,
                    Err(_) => {
                        out.unclear(
                            &path,
                            Some(1),
                            "the session directory could not be verified",
                        );
                        continue;
                    }
                };
                let reason = if kind == "session-env" && names.is_empty() {
                    protection
                } else {
                    Some("the stored contents or exclusive ownership are unverified")
                };
                (ResidualLocation::Directory(path), reason)
            };
            out.add(id.into(), location, 1, reason);
        }
    }
}

/// The `env` block of the settings can move folders. Its values are not used: a mention, or
/// settings that cannot be read, is enough to stop trusting the environment.
fn mentions(settings: &Option<Vec<String>>, names: &[&str]) -> bool {
    settings.as_ref().is_none_or(|keys| {
        keys.iter()
            .any(|key| names.iter().any(|name| key.eq_ignore_ascii_case(name)))
    })
}

const NOT_PROVEN: &str = "it is not proven that this belongs to the session alone";

/// Lists the sessions in the Claude home, their subagents and the files that they own. A file
/// counts as owned only where tests showed that Claude Code keeps data of exactly that session.
pub fn inventory(env: Env, roots: &[Root], transcripts: &mut TranscriptMemo) -> Inventory {
    let mut out = Inventory::default();
    let mut block_all = Vec::<String>::new();
    for root in roots
        .iter()
        .filter(|root| root.kind == RootKind::ClaudeHome)
    {
        if let RootState::Unknown(reason) = root.state {
            out.notes.push(reason);
            block_all.push(reason.into());
        }
    }
    let Some(home) = ready_root(roots, RootKind::ClaudeHome) else {
        const MISSING: &str = "the Claude home is missing or cannot be read";
        out.notes.push(MISSING);
        return out;
    };
    if store::var(env, "CLAUDE_CODE_DEBUG_LOGS_DIR").is_some()
        || mentions(&settings(home), &["CLAUDE_CODE_DEBUG_LOGS_DIR"])
    {
        out.notes
            .push("debug logs may be in another folder, which is not listed");
    }

    let mut reader = Reader { home, transcripts };
    let mut by_id = HashMap::new();
    let mut families = Vec::new();
    // Entries outside the proven places. They are kept.
    let mut rest = Vec::new();

    let projects = list_in(home, "projects").unwrap_or_else(|_| {
        out.notes.push("the projects folder cannot be read");
        Vec::new()
    });
    #[cfg(target_os = "linux")]
    {
        out.case_sensitive_projects = case_sensitive_projects(&projects);
    }
    // Such a folder can hold a second transcript of any session.
    const HIDDEN: &str = "a project folder cannot be read";
    for project in projects {
        if !project.is_dir() {
            if project.metadata.is_err() {
                out.notes.push(HIDDEN);
                block_all.push(HIDDEN.into());
            }
            rest.push(project);
            continue;
        }
        match list(&project.path) {
            Ok(entries) => {
                if entries.is_empty()
                    || matches!(entries.as_slice(), [child] if child.name == "memory")
                {
                    match empty_storage(home, &project.path) {
                        Ok(Some(empty)) => out.empty_storage.push(empty),
                        Ok(None) => {}
                        Err(_) => out
                            .unassigned
                            .push(project.unmeasured("empty storage could not be verified")),
                    }
                }
                scan_project(
                    &mut reader,
                    &project.name,
                    entries,
                    &mut out,
                    &mut by_id,
                    &mut families,
                    &mut rest,
                );
            }
            Err(_) => {
                out.notes.push(HIDDEN);
                block_all.push(HIDDEN.into());
                out.unassigned.push(project.unmeasured(HIDDEN));
            }
        }
    }

    protect_task_lists(env, home, &mut out.sessions);

    for kind in [
        "file-history",
        "tasks",
        "debug",
        "session-env",
        "uploads",
        "image-cache",
        "dev-mods",
    ] {
        let Ok(entries) = list_in(home, kind) else {
            block_all.push("a folder that can hold its files cannot be read".into());
            continue;
        };
        for entry in entries {
            let id = match kind {
                "file-history" | "tasks" | "session-env" => Some(entry.name.as_str()),
                "debug" => entry.name.strip_suffix(".txt"),
                _ => None,
            };
            let Some(&index) = id.and_then(|id| by_id.get(id)) else {
                rest.push(entry);
                continue;
            };
            let session = &mut out.sessions[index];
            if kind == "session-env" && !entry.is_empty_dir() {
                session
                    .kept
                    .push(entry.kept("only an empty folder is proven to be safe to remove here"));
            } else {
                own(session, &entry, kind != "debug");
            }
        }
    }

    scan_temp(roots, &mut out, &by_id, &mut rest);

    for entry in rest {
        let owner = entry.name.get(..36).and_then(|id| by_id.get(id));
        match owner {
            Some(&index) => out.sessions[index].kept.push(entry.kept(NOT_PROVEN)),
            None if entry.name == "memory" => {
                out.unassigned.push(entry.kept("project memory is shared"));
                out.memories.push(memory(entry));
            }
            None => out
                .unassigned
                .push(entry.kept("it belongs to no listed session")),
        }
    }

    match jobs(home) {
        Ok(jobs) => {
            out.other_owners.extend(
                jobs.iter().flat_map(|(name, ids)| {
                    std::iter::once(name.clone()).chain(ids.iter().cloned())
                }),
            );
            for session in &mut out.sessions {
                for (name, ids) in &jobs {
                    // The folder name is a short ID, which may be the start of the session ID.
                    if session.id.starts_with(name) || ids.contains(&session.id) {
                        let mut reason = format!(
                            "it has a background job record in jobs\\{name}, so Claude Code could \
                             start this session again"
                        );
                        // The user may copy it into a shell.
                        if name.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
                            reason += &format!(
                                ". To clear it, run `claude stop {name}`, then `claude rm {name}` \
                                 in a terminal. The conversation stays, but a worktree that Claude \
                                 Code made for this session can be removed, so check it for work \
                                 first"
                            );
                        }
                        block(session, &reason);
                    }
                }
            }
        }
        Err(reason) => block_all.push(reason),
    }
    for session in &mut out.sessions {
        session.check_file_times();
    }
    for reason in &block_all {
        for session in &mut out.sessions {
            block(session, reason);
        }
    }
    out.blocked = block_all;
    // A subagent has no life of its own, so what blocks its session blocks it too.
    for (parent, child) in families {
        for reason in out.sessions[parent].blocked.clone() {
            block(&mut out.sessions[child], reason);
        }
    }
    out
}

fn protect_task_lists(env: Env, home: &Path, sessions: &mut [Session]) {
    use std::collections::HashSet;
    const TASK_LIST: &str = "CLAUDE_CODE_TASK_LIST_ID";
    let mut shared = HashSet::new();
    if let Some(id) = env(TASK_LIST).and_then(|id| id.into_string().ok()) {
        shared.insert(id);
    }
    let mut inspect = |root: &Path, name: &str, guarded: bool| {
        let id = (|| -> Option<Option<String>> {
            let text = if guarded {
                match store::inspect(root, &root.join(name), |file| {
                    crate::shared::config_bytes(file)
                }) {
                    Ok(text) => Some(text),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(_) => return None,
                }
            } else {
                store::read_settings(root, name).ok()?
            };
            let Some(text) = text else {
                return Some(None);
            };
            let settings: Map<String, Value> = serde_json::from_str(&text).ok()?;
            match settings.get("env") {
                None => Some(None),
                Some(env) => match env.as_object()?.get(TASK_LIST) {
                    None => Some(None),
                    Some(value) => Some(Some(value.as_str()?.into())),
                },
            }
        })();
        if let Some(Some(id)) = id.as_ref() {
            shared.insert(id.clone());
        }
        id.is_some()
    };
    let global_checked = inspect(home, "settings.json", false);
    let mut checked = HashMap::new();
    for root in sessions.iter().filter_map(|s| s.cwd.as_deref()) {
        checked.entry(root.to_path_buf()).or_insert_with(|| {
            store::on_local_drive(root)
                && (inspect(root, ".claude/settings.json", true)
                    & inspect(root, ".claude/settings.local.json", true))
        });
    }
    for session in sessions.iter_mut() {
        session.task_list_shared = shared.contains(&session.id)
            || (cfg!(windows) && shared.iter().any(|id| id.eq_ignore_ascii_case(&session.id)));
        session.task_list_settings_unchecked =
            !global_checked || session.cwd.as_deref().and_then(|p| checked.get(p)) == Some(&false);
    }
}

pub(crate) fn empty_storage(home: &Path, path: &Path) -> io::Result<Option<EmptyStorage>> {
    let invalid = || io::Error::other("the project storage is not an isolated empty directory");
    let root = home.join("projects");
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(invalid)?;
    if path.parent() != Some(root.as_path())
        || name.is_empty()
        || !name.bytes().all(|b| b == b'-' || b.is_ascii_alphanumeric())
    {
        return Err(invalid());
    }
    let (_, root_identity) = store::checked_directory(home, &root)?;
    let (identity, names) = store::checked_entries(home, path)?;
    let memory_identity = match names.as_slice() {
        [] => None,
        [name] if name == "memory" => {
            let (memory, children) = store::checked_entries(home, &path.join(name))?;
            if !children.is_empty() {
                return Ok(None);
            }
            Some(memory)
        }
        _ => return Err(invalid()),
    };
    if store::checked_directory(home, &root)?.1 != root_identity
        || store::checked_entries(home, path)? != (identity, names)
    {
        return Err(invalid());
    }
    Ok(Some(EmptyStorage {
        root,
        path: path.into(),
        root_identity,
        identity,
        memory_identity,
    }))
}

/// Native purge names the storage we can inventory. Direct cleanup still requires
/// positive evidence of exclusive ownership of the memory.
pub(crate) fn exclusive_memory(
    data: &crate::inventory::ProviderData,
    path: &Path,
    native: bool,
) -> bool {
    use crate::plan::purge_path;
    let path = purge_path(path);
    let checkout = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => Some(path.as_path()),
        Err(error) if native && error.kind() == io::ErrorKind::NotFound => None,
        _ => return false,
    };
    // A missing checkout is an accepted risk. A redirect, inaccessible directory
    // or remote path still fails the locality check.
    let ancestor = path
        .ancestors()
        .find(|p| !fs::symlink_metadata(p).is_err_and(|e| e.kind() == io::ErrorKind::NotFound));
    if !store::on_local_drive(&path)
        || !ancestor.is_some_and(|p| store::checked_directory(p, p).is_ok())
    {
        return false;
    }
    let name = folder_name(&path);
    let entries = data.entries.as_ref().ok().map(Vec::as_slice).or_else(|| {
        let account = account_file(&data.roots).ok()?;
        fs::symlink_metadata(account)
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            .then_some(&[][..])
    });
    let Some(entries) = entries else { return false };
    let home = ready_root(&data.roots, RootKind::ClaudeHome);
    let default_memory = |root: &Path, file: &str| match store::read_settings(root, file) {
        Ok(None) => Some(true),
        Ok(Some(text)) => serde_json::from_str::<Map<String, Value>>(&text)
            .ok()
            .map(|settings| !settings.contains_key("autoMemoryDirectory")),
        Err(_) => None,
    };
    // Native Purge supplies the memory location in Claude's preview. The
    // direct fallback also needs to verify it from the global setting.
    let global_memory = home.and_then(|home| default_memory(home, "settings.json"));
    if global_memory == Some(false)
        || (!native && global_memory.is_none())
        || checkout.is_some_and(|checkout| {
            ![".claude/settings.json", ".claude/settings.local.json"]
                .iter()
                .all(|name| default_memory(checkout, name) == Some(true))
        })
    {
        return false;
    }
    let aliases = || {
        entries
            .iter()
            .map(Path::new)
            .chain(data.projects.iter().filter_map(|p| p.path.as_deref()))
            .filter(|other| key(other) != key(&path))
    };
    if aliases()
        .any(|other| same_folder_name(&name, &folder_name(other), data.case_sensitive_projects))
    {
        return false;
    }
    if native {
        return true;
    }
    for ancestor in path.ancestors() {
        let git = ancestor.join(".git");
        match fs::symlink_metadata(&git) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Ok(meta) if ancestor == path && meta.is_dir() => {
                let below = key(&path) + std::path::MAIN_SEPARATOR_STR;
                if aliases().any(|other| key(other).starts_with(&below)) {
                    return false;
                }
                match store::checked_entries(&git, &git.join("worktrees")) {
                    Ok((_, names)) => return names.is_empty(),
                    Err(e) => return e.kind() == io::ErrorKind::NotFound,
                }
            }
            _ => return false,
        }
    }
    true
}

/// A Linux directory can ignore case. Check an existing name without creating a probe file.
/// If the result is unclear, keep blocking purges that might remove shared memory.
#[cfg(target_os = "linux")]
fn case_sensitive_projects(projects: &[Entry]) -> bool {
    let Some(entry) = projects.iter().find(|entry| {
        entry.is_dir()
            && entry.name.is_ascii()
            && entry.name.bytes().any(|b| b.is_ascii_alphabetic())
    }) else {
        return false;
    };
    let mut other = entry.name.to_ascii_lowercase();
    if other == entry.name {
        other.make_ascii_uppercase();
    }
    if projects.iter().any(|p| p.name == other) {
        return true;
    }
    // The original must still exist when the alternate spelling is missing.
    store::entry_metadata(&entry.path.with_file_name(other))
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        && store::entry_metadata(&entry.path).is_ok_and(|m| m.is_dir())
}

/// Adds the sessions of one folder below `projects`. Similar project paths can share it.
fn scan_project(
    reader: &mut Reader,
    folder: &str,
    entries: Vec<Entry>,
    out: &mut Inventory,
    by_id: &mut HashMap<String, usize>,
    families: &mut Vec<(usize, usize)>,
    rest: &mut Vec<Entry>,
) {
    let (transcripts, others): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|entry| !entry.is_dir() && entry.transcript_id().is_some());
    let mut here = HashMap::new();
    for entry in transcripts {
        let id = entry.transcript_id().unwrap_or_default().to_owned();
        let metadata = entry.metadata.as_ref().ok();
        let transcript = reader.read(&entry.path, metadata, &id, None);
        let mut session = Session::new(id.clone());
        session.name = transcript.name;
        session.created = transcript.created;
        session.tool_result_scan_incomplete = transcript.tool_result_scan_incomplete;
        session.tool_result_sources = transcript.tool_result_sources;
        session.blocked = transcript.blocked;
        match project(&transcript.cwds, folder, out.case_sensitive_projects) {
            Ok(cwd) => session.cwd = Some(cwd),
            Err(reason) => block(&mut session, reason),
        }
        own(&mut session, &entry, false);
        let index = out.sessions.len();
        if let Some(&first) = by_id.get(&id) {
            const TWICE: &str = "two project folders have a transcript with this session ID";
            block(&mut session, TWICE);
            block(&mut out.sessions[first], TWICE);
        } else {
            by_id.insert(id.clone(), index);
        }
        here.insert(id, index);
        out.sessions.push(session);
    }

    for entry in others {
        let Some(&parent) = here.get(&entry.name) else {
            rest.push(entry);
            continue;
        };
        own(&mut out.sessions[parent], &entry, true);
        for child in take_subagents(reader, &mut out.sessions[parent], &entry.path) {
            if !child.blocked.is_empty() {
                block(
                    &mut out.sessions[parent],
                    "the transcript of one of its subagents is unclear",
                );
            }
            out.links.push(SubagentLink {
                parent_id: entry.name.clone(),
                child_id: child.id.clone(),
            });
            families.push((parent, out.sessions.len()));
            out.sessions.push(child);
        }
    }
}

/// Moves the subagents' files out of the session, so that each file is counted once.
fn take_subagents(reader: &mut Reader, session: &mut Session, folder: &Path) -> Vec<Session> {
    let folder = folder.join("subagents");
    let agent_id = |file: &OwnedFile| {
        let name = file.path.file_name()?.to_str()?;
        let id = name.strip_prefix("agent-")?.strip_suffix(".jsonl")?;
        (file.path.starts_with(&folder) && !id.is_empty()).then(|| id.to_owned())
    };
    let (transcripts, others): (Vec<_>, Vec<_>) = std::mem::take(&mut session.files)
        .into_iter()
        .partition(|file| agent_id(file).is_some());
    session.files = others;

    let mut children: Vec<_> = transcripts
        .into_iter()
        .map(|file| {
            let id = agent_id(&file).unwrap_or_default();
            let metadata = store::entry_metadata(&file.path).ok();
            let transcript = reader.read(&file.path, metadata.as_ref(), &session.id, Some(&id));
            let meta = file.path.with_extension("meta.json");
            // Two sessions can have a subagent with the same `agentId`.
            let id = format!("{}/{id}", session.id);
            let mut child = Session::new(id);
            child.name = transcript.name;
            // It is listed with its session, even if it worked in another folder.
            child.cwd = session.cwd.clone();
            child.created = transcript.created;
            child.tool_result_scan_incomplete = transcript.tool_result_scan_incomplete;
            child.tool_result_sources = transcript.tool_result_sources;
            child.blocked = transcript.blocked;
            child.files.push(file);
            if let Some(at) = session.files.iter().position(|file| file.path == meta) {
                let file = session.files.remove(at);
                child.name = child.name.or_else(|| reader.description(&file));
                child.files.push(file);
            }
            child
        })
        .collect();
    let ids: Vec<_> = children.iter().map(|child| child.id.clone()).collect();
    for child in &mut children {
        if ids.iter().filter(|id| **id == child.id).count() > 1 {
            block(child, "two subagents of its session have the same ID");
        }
    }
    children
}

fn description(home: &Path, meta: &Path) -> Option<String> {
    let name = meta.strip_prefix(home).ok()?.to_str()?;
    let text = store::read_settings(home, name).ok()??;
    let value: Value = serde_json::from_str(&text).ok()?;
    title(value["description"].as_str().map(str::to_owned))
}

/// The temp folder holds `<hash>/<session id>/`. What cannot be seen there is only reported.
fn scan_temp(
    roots: &[Root],
    out: &mut Inventory,
    by_id: &HashMap<String, usize>,
    rest: &mut Vec<Entry>,
) {
    let root = roots.iter().find(|root| root.kind == RootKind::ClaudeTemp);
    let hashes = match root.map(|root| &root.state) {
        Some(RootState::Ready(path)) => list(path).ok(),
        Some(RootState::Missing(_)) => {
            out.notes.push(
                "the checked temp folder does not exist; Claude Code may have used another one",
            );
            return;
        }
        _ => None,
    };
    let Some(hashes) = hashes else {
        out.notes
            .push("the temp folder is unknown or cannot be read, so files there are not listed");
        return;
    };
    for hash in hashes {
        if hash.name == "s" {
            out.unassigned
                .push(hash.kept("numbered scratch folders do not show which session made them"));
            continue;
        }
        if !hash.is_dir() {
            rest.push(hash);
            continue;
        }
        let Ok(entries) = list(&hash.path) else {
            out.notes.push("a folder in the temp folder cannot be read");
            rest.push(hash);
            continue;
        };
        for entry in entries {
            match by_id.get(&entry.name) {
                #[cfg(target_os = "linux")]
                Some(&index) if linux::keep_task_links(out, index, &entry) => (),
                Some(&index) => own(&mut out.sessions[index], &entry, true),
                None => rest.push(entry),
            }
        }
    }
}

/// Each background job's folder name and the IDs in its record. The record's format is not
/// documented, so one that does not clearly name a session fails for all of them.
fn jobs(home: &Path) -> Result<Vec<(String, Vec<String>)>, String> {
    let mut jobs = Vec::new();
    for job in list_in(home, "jobs").map_err(|_| "the jobs folder cannot be read".to_owned())? {
        // A job is a folder. A link is not skipped, and then fails to open.
        if job.is_file() {
            continue;
        }
        let unclear = || {
            format!(
                "a background job record in jobs/{} does not show which session it belongs to",
                job.name
            )
        };
        let record = store::read_settings(home, &format!("jobs/{}/state.json", job.name))
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .ok_or_else(unclear)?;
        if !record["sessionId"].as_str().is_some_and(is_session_id) {
            return Err(unclear());
        }
        let mut ids = Vec::new();
        session_ids(&record, &mut ids);
        jobs.push((job.name, ids));
    }
    Ok(jobs)
}

fn session_ids(value: &Value, ids: &mut Vec<String>) {
    match value {
        Value::String(text) if is_session_id(text) => ids.push(text.clone()),
        Value::Array(values) => values.iter().for_each(|value| session_ids(value, ids)),
        Value::Object(fields) => fields.values().for_each(|value| session_ids(value, ids)),
        _ => {}
    }
}

/// The only fields that are read from a transcript.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    #[serde(rename = "type")]
    _kind: String,
    session_id: Option<String>,
    agent_id: Option<String>,
    cwd: Option<String>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    timestamp: Option<String>,
}

#[derive(Clone, Default)]
pub struct Transcript {
    name: Option<String>,
    created: Option<String>,
    /// Every different working folder, in order.
    cwds: Vec<PathBuf>,
    blocked: Vec<String>,
    tool_result_sources: Vec<String>,
    tool_result_scan_incomplete: bool,
}

#[cfg(windows)]
use store::FileStamp as TranscriptStamp;

pub type TranscriptMemo = HashMap<PathBuf, (TranscriptStamp, Transcript)>;

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TranscriptStamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(target_os = "linux")]
impl TranscriptStamp {
    fn of(metadata: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

struct Reader<'a> {
    home: &'a Path,
    transcripts: &'a mut TranscriptMemo,
}

impl Reader<'_> {
    fn remember(
        &mut self,
        path: &Path,
        metadata: Option<&Metadata>,
        read: impl FnOnce() -> Transcript,
    ) -> Transcript {
        #[cfg(target_os = "linux")]
        let current = || {
            store::entry_metadata(path)
                .ok()
                .as_ref()
                .map(TranscriptStamp::of)
        };
        #[cfg(windows)]
        let current = || store::file_stamp(self.home, path).ok();
        #[cfg(target_os = "linux")]
        let stamp = metadata.map(TranscriptStamp::of);
        #[cfg(windows)]
        let stamp = metadata.and_then(|_| current());
        if let Some((known, value)) = self.transcripts.get(path)
            && Some(*known) == stamp
        {
            return value.clone();
        }
        let value = read();
        if let Some(stamp) = stamp
            && current() == Some(stamp)
        {
            self.transcripts.insert(path.into(), (stamp, value.clone()));
        } else {
            self.transcripts.remove(path);
        }
        value
    }

    fn read(
        &mut self,
        path: &Path,
        metadata: Option<&Metadata>,
        id: &str,
        agent: Option<&str>,
    ) -> Transcript {
        let home = self.home;
        self.remember(path, metadata, || Transcript::read(home, path, id, agent))
    }

    /// The name in the `.meta.json` of a subagent.
    fn description(&mut self, meta: &OwnedFile) -> Option<String> {
        let home = self.home;
        let metadata = store::entry_metadata(&meta.path).ok();
        self.remember(&meta.path, metadata.as_ref(), || Transcript {
            name: description(home, &meta.path),
            ..Transcript::default()
        })
        .name
    }
}

impl Transcript {
    fn read(home: &Path, path: &Path, id: &str, agent: Option<&str>) -> Self {
        let mut found = Self::default();
        let (mut named, mut foreign, mut unknown) = (false, false, false);
        let (mut custom_title, mut ai_title) = (None, None);
        let result = store::open(home, path).and_then(|file| {
            store::inspect_raw_records(BufReader::new(file), |line| {
                let Some(line) = line else {
                    unknown = true;
                    found.tool_result_scan_incomplete = true;
                    return;
                };
                // Both the provider's persisted-output message and a JSON-encoded copy
                // can contain the path. Preserve a result even if the mention is incidental.
                let text = String::from_utf8_lossy(line);
                for (prefix, tail) in text.match_indices("tool-results") {
                    let before = &text[..prefix];
                    if !before.ends_with(['/', '\\'])
                        || !text[prefix + tail.len()..].starts_with(['/', '\\'])
                    {
                        continue;
                    }
                    let Some(source) = before
                        .trim_end_matches(['/', '\\'])
                        .rsplit(['/', '\\'])
                        .filter(|part| !part.is_empty())
                        .take(5)
                        .find(|s| is_session_id(s))
                    else {
                        continue;
                    };
                    if source != id && !found.tool_result_sources.iter().any(|s| s == source) {
                        found.tool_result_sources.push(source.to_owned());
                    }
                }
                // Keep the strict transcript check, including a missing last newline.
                let row = line
                    .strip_suffix(b"\n")
                    .filter(|line| line.starts_with(b"{"))
                    .and_then(|line| std::str::from_utf8(line).ok())
                    .and_then(|line| serde_json::from_str::<Row>(line).ok());
                let Some(row) = row else {
                    unknown = true;
                    return;
                };
                if let Some(session) = row.session_id {
                    named = true;
                    foreign |= session != id;
                }
                foreign |= row
                    .agent_id
                    .is_some_and(|id| agent.is_some_and(|a| a != id));
                if let Some(cwd) = row.cwd.map(PathBuf::from)
                    && !found.cwds.iter().any(|known| key(known) == key(&cwd))
                {
                    found.cwds.push(cwd);
                }
                if found.created.is_none() {
                    found.created = row.timestamp.as_deref().and_then(record_time);
                }
                custom_title = title(row.custom_title).or(custom_title.take());
                ai_title = title(row.ai_title).or(ai_title.take());
            })
        });
        found.tool_result_scan_incomplete |= result.is_err();
        // `/rename` writes the custom title, which wins over the generated one.
        found.name = custom_title.or(ai_title);
        for (problem, reason) in [
            (result.is_err(), "its transcript cannot be read"),
            (unknown, "its transcript has a record in an unknown format"),
            (foreign, "its transcript also names another session"),
            (!named, "its transcript does not name a session"),
        ] {
            if problem {
                found.blocked.push(reason.into());
            }
        }
        found
    }
}

fn title(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
}

/// The project comes from the working folders in the transcript. The folder below `projects` only
/// helps to choose between several, because `my-app` and `my_app` share one.
fn project(cwds: &[PathBuf], folder: &str, case_sensitive: bool) -> Result<PathBuf, &'static str> {
    if cwds.is_empty() {
        return Err("its transcript does not name a project folder");
    }
    if cwds.iter().any(|cwd| !cwd.is_absolute()) {
        return Err("its transcript names a relative project folder");
    }
    // The session may have moved into a subfolder of its project.
    let mut matches: Vec<&Path> = Vec::new();
    for path in cwds.iter().flat_map(|cwd| cwd.ancestors()) {
        if same_folder_name(&folder_name(path), folder, case_sensitive)
            && !matches.iter().any(|known| key(known) == key(path))
        {
            matches.push(path);
        }
    }
    match (matches.as_slice(), cwds) {
        ([only], _) => Ok(only.to_path_buf()),
        ([], [only]) => Ok(only.clone()),
        _ => Err("its transcript names several project folders"),
    }
}

pub fn same_folder_name(a: &str, b: &str, case_sensitive: bool) -> bool {
    if case_sensitive {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

/// How Claude Code names a project's folder: everything but ASCII letters and digits becomes `-`.
pub fn folder_name(path: &Path) -> String {
    path.to_string_lossy()
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect()
}

fn block(session: &mut Session, reason: impl AsRef<str>) {
    let reason = reason.as_ref();
    if !session.blocked.iter().any(|known| known == reason) {
        session.blocked.push(reason.into());
    }
}

/// Adds an entry with everything in it. Anything unexpected blocks the session.
fn own(session: &mut Session, entry: &Entry, folder: bool) {
    if entry.is_dir() != folder {
        const TYPE: &str = "one of its files or folders has an unexpected type";
        block(session, TYPE);
        session.kept.push(entry.kept(TYPE));
        return;
    }
    add(session, entry);
}

/// The same walk and the same checks as for a session's own folder.
fn memory(entry: Entry) -> Memory {
    let mut found = Session::new(String::new());
    own(&mut found, &entry, true);
    found.check_file_times();
    Memory {
        path: entry.path,
        files: found.files,
        folders: found.folders,
        complete: found.blocked.is_empty(),
    }
}

fn add(session: &mut Session, entry: &Entry) {
    match &entry.metadata {
        Ok(metadata) if metadata.is_file() => session.files.push(OwnedFile {
            path: entry.path.clone(),
            size: metadata.len(),
            modified: metadata.modified().ok(),
        }),
        Ok(metadata) if metadata.is_dir() => {
            session.folders.push(entry.path.clone());
            match list(&entry.path) {
                Ok(entries) => entries.iter().for_each(|entry| add(session, entry)),
                Err(_) => block(session, "one of its folders cannot be read"),
            }
        }
        _ => block(session, "one of its files is a link or cannot be read"),
    }
}

struct Entry {
    path: PathBuf,
    /// Not exact if the name is not valid Unicode. Such a name matches nothing KLeaner looks for.
    name: String,
    /// An error for a link.
    metadata: io::Result<Metadata>,
}

impl Entry {
    fn is_dir(&self) -> bool {
        self.metadata.as_ref().is_ok_and(Metadata::is_dir)
    }

    fn is_file(&self) -> bool {
        self.metadata.as_ref().is_ok_and(Metadata::is_file)
    }

    fn is_empty_dir(&self) -> bool {
        self.is_dir() && list(&self.path).is_ok_and(|entries| entries.is_empty())
    }

    fn transcript_id(&self) -> Option<&str> {
        self.name
            .strip_suffix(".jsonl")
            .filter(|id| is_session_id(id))
    }

    fn size(&self) -> Option<u64> {
        let metadata = self.metadata.as_ref().ok()?;
        if metadata.is_dir() {
            list(&self.path).ok()?.iter().map(Entry::size).sum()
        } else {
            Some(metadata.len())
        }
    }

    fn unmeasured(&self, reason: &'static str) -> Kept {
        Kept {
            size: None,
            path: self.path.clone(),
            reason,
        }
    }

    fn kept(&self, reason: &'static str) -> Kept {
        Kept {
            size: self.size(),
            path: self.path.clone(),
            reason,
        }
    }
}

/// Lists a folder directly below the root. A missing one is empty, a link is an error.
fn list_in(root: &Path, name: &str) -> io::Result<Vec<Entry>> {
    let path = root.join(name);
    match store::entry_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
        Ok(_) => list(&path),
    }
}

/// The caller has checked that `folder` is not a link.
fn list(folder: &Path) -> io::Result<Vec<Entry>> {
    fs::read_dir(folder)?
        .map(|entry| {
            let entry = entry?;
            let path = entry.path();
            Ok(Entry {
                name: entry.file_name().to_string_lossy().into_owned(),
                metadata: store::entry_metadata(&path),
                path,
            })
        })
        .collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::store::tests::{env, listed, measured};

    pub const TEMP_VAR: &str = if cfg!(target_os = "linux") {
        "TMPDIR"
    } else {
        "TEMP"
    };

    pub fn temp_name() -> String {
        #[cfg(target_os = "linux")]
        return format!("claude-{}", rustix::process::getuid().as_raw());
        #[cfg(not(target_os = "linux"))]
        "claude".into()
    }

    fn found(kind: RootKind, origin: Origin, state: RootState) -> Root {
        Root {
            kind,
            origin,
            state,
        }
    }

    #[test]
    fn default_roots() {
        let temp = tempfile::tempdir().unwrap();
        let [home, tmp] = [".claude", &temp_name()].map(|name| temp.path().join(name));
        fs::create_dir(&home).unwrap();
        let env = env(&[
            ("USERPROFILE", temp.path()),
            ("HOME", temp.path()),
            (TEMP_VAR, temp.path()),
        ]);
        assert_eq!(
            roots(&env),
            [
                found(
                    RootKind::ClaudeHome,
                    Origin::Default,
                    RootState::Ready(home)
                ),
                found(
                    RootKind::ClaudeTemp,
                    Origin::Default,
                    RootState::Missing(tmp)
                ),
            ]
        );
    }

    #[test]
    fn custom_roots() {
        let temp = tempfile::tempdir().unwrap();
        let [home, base] = ["home", "tmp"].map(|name| temp.path().join(name));
        fs::create_dir(&home).unwrap();
        fs::create_dir_all(base.join(temp_name())).unwrap();
        fs::write(home.join("settings.json"), r#"{"env":{"OTHER":"x"}}"#).unwrap();
        let env = env(&[
            ("USERPROFILE", Path::new("unused")),
            ("CLAUDE_CONFIG_DIR", &home),
            ("CLAUDE_CODE_TMPDIR", &base),
            (TEMP_VAR, temp.path()),
        ]);
        assert_eq!(
            roots(&env),
            [
                found(
                    RootKind::ClaudeHome,
                    Origin::Environment,
                    RootState::Ready(home)
                ),
                found(
                    RootKind::ClaudeTemp,
                    Origin::Environment,
                    RootState::Ready(base.join(temp_name()))
                ),
            ]
        );
    }

    #[test]
    fn unknown_roots_are_reported_instead_of_guessed() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let unknown = |root: &Root| matches!(root.state, RootState::Unknown(_));
        let custom = env(&[("CLAUDE_CONFIG_DIR", &home), (TEMP_VAR, temp.path())]);

        let missing = roots(&custom);
        assert_eq!(missing[0].state, RootState::Missing(home.clone()));
        assert!(unknown(&missing[1]));

        fs::create_dir(&home).unwrap();
        assert!(!unknown(&roots(&custom)[1]));
        #[cfg(not(target_os = "linux"))]
        assert!(unknown(&roots(&env(&[("CLAUDE_CONFIG_DIR", &home)]))[1]));

        let settings = home.join("settings.json");
        fs::write(&settings, r#"{"env":{"CLAUDE_CODE_TMPDIR":"D:\\t"}}"#).unwrap();
        assert!(unknown(&roots(&custom)[1]));
        #[cfg(target_os = "linux")]
        {
            fs::write(&settings, r#"{"env":{"TMPDIR":"/other"}}"#).unwrap();
            assert!(unknown(&roots(&custom)[1]));
        }
        fs::write(&settings, b"\xff").unwrap();
        assert!(unknown(&roots(&custom)[1]));

        for unclear in [
            r#"{"env":{"\u0054EMP":"D:\\t"}}"#,
            r#"{"env":{"Temp":"D:\\t"}}"#,
            r#"{"env":["OTHER"]}"#,
            r#"["env"]"#,
            r#"{"env":{}"#,
        ] {
            fs::write(&settings, unclear).unwrap();
            assert!(unknown(&roots(&custom)[1]), "{unclear}");
        }

        fs::write(&settings, r#"{"env":{"CLAUDE_CONFIG_DIR":"D:\\c"}}"#).unwrap();
        let moved = roots(&custom);
        assert_eq!(moved.len(), 3);
        assert_eq!(moved[2].kind, RootKind::ClaudeHome);
        assert!(!unknown(&moved[0]) && !unknown(&moved[1]) && unknown(&moved[2]));

        assert!(roots(&env(&[])).iter().all(unknown));
    }

    const A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const C: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

    /// A disposable Claude home (`home`) and temp folder (`claude`).
    struct Fixture(tempfile::TempDir);

    impl Fixture {
        fn new() -> Self {
            let fixture = Self(tempfile::tempdir().unwrap());
            for folder in ["home/projects", &temp_name()] {
                fs::create_dir_all(fixture.path(folder)).unwrap();
            }
            fixture
        }

        fn path(&self, name: &str) -> PathBuf {
            name.split('/')
                .fold(self.0.path().to_path_buf(), |path, part| path.join(part))
        }

        fn write(&self, name: &str, text: &str) {
            let path = self.path(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        /// The project path below the fixture. It does not have to exist.
        fn project(&self, name: &str) -> PathBuf {
            self.path("work").join(name)
        }

        fn folder(&self, project: &str) -> String {
            format!("home/projects/{}", folder_name(&self.project(project)))
        }

        fn session(&self, project: &str, id: &str) {
            let row = row(id, &self.project(project));
            self.write(&format!("{}/{id}.jsonl", self.folder(project)), &row);
        }

        fn inventory(&self) -> Inventory {
            let env = env(&[
                ("CLAUDE_CONFIG_DIR", &self.path("home")),
                (TEMP_VAR, self.0.path()),
            ]);
            let inventory = inventory(&env, &roots(&env), &mut TranscriptMemo::new());
            let places = [
                &temp_name(),
                "home/projects",
                "home/file-history",
                "home/tasks",
                "home/debug",
                "home/session-env",
                "home/uploads",
                "home/image-cache",
                "home/dev-mods",
            ];
            // Every file is counted, and only once.
            assert_eq!(
                listed(&inventory),
                places
                    .iter()
                    .map(|name| measured(&self.path(name)))
                    .sum::<u64>()
            );
            inventory
        }
    }

    fn row(id: &str, cwd: &Path) -> String {
        let row = serde_json::json!({
            "type": "user", "sessionId": id, "cwd": cwd, "message": {"content": "SECRET-PROMPT"}
        });
        format!("{row}\n")
    }

    fn find<'a>(inventory: &'a Inventory, id: &str) -> &'a Session {
        inventory.sessions.iter().find(|s| s.id == id).unwrap()
    }

    fn sorted<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
        let mut paths: Vec<_> = paths.cloned().collect();
        paths.sort();
        paths
    }

    #[test]
    fn only_proven_places_are_owned_and_the_rest_is_kept() {
        let fixture = Fixture::new();
        let project = fixture.folder("demo");
        fixture.session("demo", A);
        fixture.session("demo", B);
        let owned = [
            format!("{project}/{A}/tool-results/t.txt"),
            format!("home/file-history/{A}/x@v1"),
            format!("home/tasks/{A}/1.json"),
            format!("home/debug/{A}.txt"),
            format!("{}/2fee/{A}/tasks/x.output", temp_name()),
        ];
        let kept = [
            format!("{project}/{A}.jsonl.superseded-1"),
            format!("{project}/{A}.orphaned-1-x.jsonl"),
            format!("home/uploads/{A}/a.png"),
            format!("home/image-cache/{A}/a.png"),
            format!("home/dev-mods/{A}/a.js"),
        ];
        let unassigned = [
            format!("{project}/memory/MEMORY.md"),
            format!("home/file-history/{C}/x@v1"),
            format!("{}/s/1/scratchpad/a.txt", temp_name()),
        ];
        for name in owned.iter().chain(&kept).chain(&unassigned) {
            fixture.write(name, "12345");
        }
        fs::create_dir_all(fixture.path(&format!("home/session-env/{A}"))).unwrap();
        fixture.write(&format!("home/session-env/{B}/hook.sh"), "12345");

        let inventory = fixture.inventory();
        assert_eq!(inventory.notes, [""; 0]);
        let a = find(&inventory, A);
        assert_eq!(a.blocked, [""; 0]);
        assert_eq!(a.cwd, Some(fixture.project("demo")));
        let mut expected: Vec<_> = owned.iter().map(|name| fixture.path(name)).collect();
        expected.push(fixture.path(&format!("{project}/{A}.jsonl")));
        assert_eq!(
            sorted(a.files.iter().map(|file| &file.path)),
            sorted(expected.iter())
        );
        assert!(a.size() > 25);

        let session_env = fixture.path(&format!("home/session-env/{A}"));
        assert!(a.folders.contains(&session_env));
        // Every folder comes after its parent, and none is shared.
        for (at, folder) in a.folders.iter().enumerate() {
            assert!(folder.components().any(|part| part.as_os_str() == A));
            assert!(!a.folders[..at].iter().any(|f| f.starts_with(folder)));
        }

        assert_eq!(a.kept.len(), kept.len());
        assert!(a.kept.iter().all(|kept| kept.size == Some(5)));
        let b = find(&inventory, B);
        assert!(b.folders.is_empty());
        assert_eq!(b.files.len(), 1);
        assert_eq!(b.kept.len(), 1);

        assert_eq!(inventory.unassigned.len(), unassigned.len());
        assert!(inventory.unassigned.iter().all(|u| u.size == Some(5)));
        assert!(!format!("{inventory:?}").contains("SECRET-PROMPT"));
    }

    #[test]
    fn similar_projects_stay_separate_in_one_shared_folder() {
        let fixture = Fixture::new();
        assert_eq!(fixture.folder("my-app"), fixture.folder("my_app"));
        fixture.session("my-app", A);
        fixture.session("my_app", B);
        // C worked in both, so neither is certain.
        let rows = row(C, &fixture.project("my-app")) + &row(C, &fixture.project("my_app"));
        fixture.write(&format!("{}/{C}.jsonl", fixture.folder("my-app")), &rows);

        let inventory = fixture.inventory();
        for (id, name) in [(A, "my-app"), (B, "my_app")] {
            assert_eq!(find(&inventory, id).cwd, Some(fixture.project(name)));
            assert!(find(&inventory, id).blocked.is_empty());
        }
        assert_eq!(find(&inventory, C).cwd, None);
        assert_eq!(find(&inventory, C).blocked.len(), 1);
    }

    #[test]
    fn project_is_chosen_from_the_transcript_only() {
        let temp = tempfile::tempdir().unwrap();
        let [app, sub, other] = ["app", "app/sub", "other"].map(|name| temp.path().join(name));
        let folder = folder_name(&app);
        let project = |cwds: &[&PathBuf], folder: &str| {
            let cwds: Vec<_> = cwds.iter().map(|cwd| cwd.to_path_buf()).collect();
            super::project(&cwds, folder, !cfg!(windows)).ok()
        };
        assert_eq!(project(&[&app, &sub, &other], &folder), Some(app.clone()));
        assert_eq!(project(&[&sub], &folder), Some(app));
        // Claude Code shortens the folder names of long paths.
        assert_eq!(project(&[&other], "shortened"), Some(other.clone()));
        assert_eq!(project(&[&sub, &other], "shortened"), None);
        assert_eq!(project(&[], &folder), None);
        assert_eq!(project(&[&"relative".into()], "relative"), None);
        assert_eq!(folder_name(Path::new("D:\\a č東.b")), "D--a----b");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_exact_case_identifies_a_project_on_case_sensitive_storage() {
        let cwds = [
            PathBuf::from("/work/App/sub"),
            PathBuf::from("/work/app/sub"),
        ];
        let folder = folder_name(Path::new("/work/App"));
        assert_eq!(
            project(&cwds, &folder, true).unwrap(),
            Path::new("/work/App")
        );
        assert!(project(&cwds, &folder, false).is_err());
    }

    #[test]
    fn unclear_transcripts_are_listed_but_blocked() {
        let fixture = Fixture::new();
        let cwd = fixture.project("demo");
        let good = row(A, &cwd);
        for text in [
            String::new(),
            "{\"type\":\"user\"}\n".into(),
            good.clone() + "not json\n",
            good.clone() + "{\"type\":\"user\",\"cwd\":5}\n",
            good.clone() + "[\"user\",null,null,null,null,null]\n",
            good.clone() + "{\"type\":\"user\"}",
            good.clone() + &row(B, &cwd),
            row(B, &cwd),
            row(A, Path::new("relative")),
        ] {
            fixture.write(&format!("{}/{A}.jsonl", fixture.folder("demo")), &text);
            let inventory = fixture.inventory();
            assert_eq!(inventory.sessions.len(), 1);
            assert!(!inventory.sessions[0].blocked.is_empty(), "{text}");
        }

        fixture.session("demo", A);
        assert!(fixture.inventory().sessions[0].blocked.is_empty());
        // The same ID in a second project makes the shared places ambiguous.
        fixture.session("other", A);
        fixture.write(&format!("home/tasks/{A}/1.json"), "{}");
        let inventory = fixture.inventory();
        assert!(inventory.sessions.iter().all(|s| !s.blocked.is_empty()));
        let files: usize = inventory.sessions.iter().map(|s| s.files.len()).sum();
        assert_eq!(files, 3);
    }

    #[test]
    fn transcript_cache_notices_same_size_same_mtime_edits() {
        let fixture = Fixture::new();
        let name = format!("{}/{A}.jsonl", fixture.folder("demo"));
        let path = fixture.path(&name);
        let initial = row(A, &fixture.project("demo"));
        fixture.write(&name, &initial);
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        let mut memo = TranscriptMemo::new();
        let mut reader = Reader {
            home: &fixture.path("home"),
            transcripts: &mut memo,
        };
        let meta = || fs::metadata(&path).unwrap();
        assert!(
            reader
                .read(&path, Some(&meta()), A, None)
                .blocked
                .is_empty()
        );
        reader.remember(&path, Some(&meta()), || {
            panic!("unchanged transcript was read again")
        });
        let changed = initial.replace(A, B);
        assert_eq!(initial.len(), changed.len());
        // Give the Windows file system a clock tick for the metadata change.
        #[cfg(windows)]
        std::thread::sleep(std::time::Duration::from_millis(20));
        fixture.write(&name, &changed);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert_eq!(meta().modified().unwrap(), stamp);
        assert!(
            !reader
                .read(&path, Some(&meta()), A, None)
                .blocked
                .is_empty()
        );
    }

    #[test]
    fn invalid_utf8_in_an_ignored_transcript_field_blocks_deletion() {
        let fixture = Fixture::new();
        fixture.session("demo", A);
        let path = fixture.project("demo");
        let mut bytes = row(A, &path).into_bytes();
        bytes.extend_from_slice(b"{\"type\":\"user\",\"ignored\":\"\xff\"}\n");
        fs::write(
            fixture.path(&format!("{}/{A}.jsonl", fixture.folder("demo"))),
            bytes,
        )
        .unwrap();
        assert_eq!(
            fixture.inventory().sessions[0].blocked,
            ["its transcript has a record in an unknown format"]
        );
    }

    #[test]
    fn subagents_have_their_own_files_and_a_link() {
        let fixture = Fixture::new();
        fixture.session("demo", A);
        let folder = format!("{}/{A}/subagents", fixture.folder("demo"));
        let sub = |session: &str, agent: &str| {
            format!("{{\"type\":\"user\",\"sessionId\":\"{session}\",\"agentId\":\"{agent}\"}}\n")
        };
        fixture.write(&format!("{folder}/agent-a1.jsonl"), &sub(A, "a1"));
        fixture.write(
            &format!("{folder}/agent-a1.meta.json"),
            r#"{"description":"Synthetic task","toolUseId":"x"}"#,
        );
        fixture.write(&format!("{folder}/nested/agent-a2.jsonl"), &sub(A, "a2"));

        let inventory = fixture.inventory();
        assert_eq!(inventory.sessions.len(), 3);
        assert_eq!(find(&inventory, A).files.len(), 1);
        assert_eq!(find(&inventory, A).folders.len(), 3);
        let child = find(&inventory, &format!("{A}/a1"));
        assert_eq!(child.name.as_deref(), Some("Synthetic task"));
        assert_eq!(child.cwd, Some(fixture.project("demo")));
        assert_eq!(child.files.len(), 2);
        assert!(inventory.sessions.iter().all(|s| s.blocked.is_empty()));
        for child in ["a1", "a2"] {
            assert!(inventory.links.contains(&SubagentLink {
                parent_id: A.into(),
                child_id: format!("{A}/{child}"),
            }));
        }

        fixture.write(&format!("{folder}/agent-a1.jsonl"), &sub(B, "a1"));
        let inventory = fixture.inventory();
        assert!(inventory.sessions.iter().all(|s| !s.blocked.is_empty()));
    }

    #[test]
    fn equal_agent_ids_are_told_apart_or_blocked() {
        let fixture = Fixture::new();
        let write = |session: &str, name: &str| {
            fixture.write(
                &format!("{}/{session}/subagents/{name}", fixture.folder("demo")),
                &format!("{{\"type\":\"user\",\"sessionId\":\"{session}\",\"agentId\":\"a1\"}}\n"),
            );
        };
        for id in [A, B] {
            fixture.session("demo", id);
            write(id, "agent-a1.jsonl");
        }
        let inventory = fixture.inventory();
        assert!(inventory.sessions.iter().all(|s| s.blocked.is_empty()));
        for id in [A, B] {
            let child = format!("{id}/a1");
            assert_eq!(find(&inventory, &child).files.len(), 1);
            let links = inventory.links.iter().filter(|l| l.child_id == child);
            let parents: Vec<_> = links.map(|link| link.parent_id.as_str()).collect();
            assert_eq!(parents, [id]);
        }

        write(A, "nested/agent-a1.jsonl");
        let inventory = fixture.inventory();
        assert_eq!(inventory.sessions.len(), 5);
        for session in &inventory.sessions {
            assert_eq!(session.blocked.is_empty(), session.id.starts_with(B));
        }
    }

    #[test]
    fn unknown_second_home_blocks_every_session() {
        let fixture = Fixture::new();
        fixture.session("demo", A);
        fixture.session("demo", B);
        fixture.write(
            "home/settings.json",
            r#"{"env":{"CLAUDE_CONFIG_DIR":"other"}}"#,
        );
        let inventory = fixture.inventory();
        let reason = "settings.json sets another Claude folder";
        assert!(inventory.notes.contains(&reason));
        assert_eq!(inventory.sessions.len(), 2);
        assert!(inventory.sessions.iter().all(|s| s.blocked == [reason]));
    }

    #[test]
    fn only_the_project_paths_are_read_from_the_settings_file() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".claude");
        fs::create_dir(&home).unwrap();
        let text = r#"{"token": "SECRET", "projects": {"D:/b": {"env": "SECRET"}, "d:/b": 1}}"#;
        fs::write(temp.path().join(".claude.json"), text).unwrap();
        let profile = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let default = || {
            entries(&roots(&env(&[
                (profile, temp.path()),
                (TEMP_VAR, temp.path()),
            ])))
        };
        let custom = || {
            entries(&roots(&env(&[
                ("CLAUDE_CONFIG_DIR", &home),
                (TEMP_VAR, temp.path()),
            ])))
        };
        assert_eq!(default().unwrap(), ["D:/b", "d:/b"]);
        // With the variable, the file is in the folder.
        assert!(custom().is_err());
        fs::write(home.join(".claude.json"), "{}").unwrap();
        assert_eq!(custom().unwrap(), [""; 0]);
        for bad in ["", "[]", "[{}]", r#"{"projects": ["#, r#"{"projects": 1}"#] {
            fs::write(home.join(".claude.json"), bad).unwrap();
            assert!(custom().unwrap_err().contains("cannot be read"), "{bad}");
        }
        fs::write(home.join(".config.json"), "{}").unwrap();
        assert!(default().unwrap_err().contains(".config.json"));
        fs::remove_file(home.join(".config.json")).unwrap();
        // Another folder may be in use.
        let settings = r#"{"env": {"CLAUDE_CONFIG_DIR": "x"}}"#;
        fs::write(home.join("settings.json"), settings).unwrap();
        assert!(default().is_err());
    }

    #[test]
    fn background_jobs_block_their_session() {
        let fixture = Fixture::new();
        fixture.session("demo", A);
        fixture.session("demo", B);
        let blocked = || {
            let inventory = fixture.inventory();
            [A, B].map(|id| !find(&inventory, id).blocked.is_empty())
        };
        fixture.write("home/jobs/note.txt", "x");
        assert_eq!(blocked(), [false, false]);
        let state = "home/jobs/12345678/state.json";
        fixture.write(state, &format!("{{\"sessionId\":\"{A}\"}}"));
        assert_eq!(blocked(), [true, false]);
        let reasons = find(&fixture.inventory(), A).blocked.clone();
        assert!(
            reasons[0].contains(r"jobs\12345678, so Claude Code could")
                && reasons[0].contains(
                    "run `claude stop 12345678`, then `claude rm 12345678` in a terminal"
                ),
            "{reasons:?}"
        );
        // No command from a name that a shell can read in another way.
        let odd = fixture.path("home/jobs/$(x)");
        fs::rename(fixture.path("home/jobs/12345678"), &odd).unwrap();
        let inventory = fixture.inventory();
        let mut reasons = inventory.sessions.iter().flat_map(|s| &s.blocked);
        assert!(!reasons.any(|reason| reason.contains("claude rm")));
        fs::rename(&odd, fixture.path("home/jobs/12345678")).unwrap();
        fixture.write(
            "home/jobs/bbbbbbbb/state.json",
            &format!("{{\"sessionId\":\"{C}\"}}"),
        );
        assert_eq!(blocked(), [true, true]);
        fs::remove_dir_all(fixture.path("home/jobs/bbbbbbbb")).unwrap();

        for unclear in ["{}", "not json", r#"{"sessionId":"short"}"#] {
            fixture.write(state, unclear);
            assert_eq!(blocked(), [true, true], "{unclear}");
            assert!(fixture.inventory().sessions.iter().all(|s| {
                s.blocked
                    .iter()
                    .any(|reason| reason.contains("jobs/12345678"))
            }));
        }
        fs::remove_file(fixture.path(state)).unwrap();
        assert_eq!(blocked(), [true, true]);
    }

    #[test]
    fn what_cannot_be_seen_is_reported() {
        let fixture = Fixture::new();
        fixture.session("demo", A);
        let home = fixture.path("home");
        let notes = |vars: &[(&str, &Path)]| {
            let env = env(vars);
            inventory(&env, &roots(&env), &mut TranscriptMemo::new()).notes
        };
        let base: (&str, &Path) = ("CLAUDE_CONFIG_DIR", &home);
        let temp: (&str, &Path) = (TEMP_VAR, fixture.0.path());
        assert_eq!(notes(&[base, temp]), [""; 0]);
        assert_eq!(notes(&[base, (TEMP_VAR, Path::new("relative"))]).len(), 1);
        assert_eq!(notes(&[base, (TEMP_VAR, &home)]).len(), 1);
        let logs = ("CLAUDE_CODE_DEBUG_LOGS_DIR", Path::new("x"));
        assert_eq!(notes(&[base, temp, logs]).len(), 1);
        fixture.write(
            "home/settings.json",
            r#"{"env":{"CLAUDE_CODE_DEBUG_LOGS_DIR":"x"}}"#,
        );
        assert_eq!(notes(&[base, temp]).len(), 1);
    }

    #[test]
    fn titles_come_from_the_transcript() {
        let fixture = Fixture::new();
        let rows = row(A, &fixture.project("demo"))
            + "{\"type\":\"custom-title\",\"customTitle\":\"Renamed\"}\n"
            + "{\"type\":\"ai-title\",\"aiTitle\":\"Generated\"}\n"
            + "{\"type\":\"custom-title\",\"customTitle\":\" \"}\n";
        fixture.write(&format!("{}/{A}.jsonl", fixture.folder("demo")), &rows);
        let inventory = fixture.inventory();
        assert_eq!(find(&inventory, A).name.as_deref(), Some("Renamed"));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn unreadable_project_folders_block_every_session() {
        use crate::store::tests::{junction, without_listing};
        let fixture = Fixture::new();
        fixture.session("demo", A);
        fixture.write("home/projects/note.txt", "x");
        assert!(fixture.inventory().sessions[0].blocked.is_empty());

        let hidden = fixture.path("home/projects/hidden");
        fs::create_dir(&hidden).unwrap();
        let env = env(&[
            ("CLAUDE_CONFIG_DIR", &fixture.path("home")),
            (TEMP_VAR, fixture.0.path()),
        ]);
        let denied = without_listing(&hidden, || {
            inventory(&env, &roots(&env), &mut TranscriptMemo::new())
        });
        assert_eq!(
            find(&denied, A).blocked,
            ["a project folder cannot be read"]
        );

        fs::remove_dir(&hidden).unwrap();
        fs::create_dir(fixture.path("outside")).unwrap();
        junction(&hidden, &fixture.path("outside"));
        let linked = fixture.inventory();
        assert_eq!(
            find(&linked, A).blocked,
            ["a project folder cannot be read"]
        );
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn links_and_unexpected_types_block_the_session() {
        use crate::store::tests::junction;
        let fixture = Fixture::new();
        fixture.session("demo", A);
        fixture.session("demo", B);
        fixture.write("outside/precious.txt", "x");
        fs::create_dir_all(fixture.path(&format!("home/file-history/{A}"))).unwrap();
        junction(
            &fixture.path(&format!("home/file-history/{A}/link")),
            &fixture.path("outside"),
        );
        fixture.write(&format!("home/tasks/{B}"), "a file, not a folder");
        let inventory = fixture.inventory();
        assert!(!find(&inventory, A).blocked.is_empty());
        assert!(!find(&inventory, B).blocked.is_empty());
        assert!(!format!("{inventory:?}").contains("precious"));

        // A whole shared folder behind a link could hide files of any session.
        let fixture = Fixture::new();
        fixture.session("demo", A);
        fs::create_dir_all(fixture.path("outside")).unwrap();
        junction(&fixture.path("home/tasks"), &fixture.path("outside"));
        assert_eq!(fixture.inventory().sessions[0].blocked.len(), 1);
    }
}
