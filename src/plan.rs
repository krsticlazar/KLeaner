//! Decides exactly what an action would do from a fresh inventory and read-only storage checks.
//! Planning never changes a file or starts a program.

#[path = "plan/batch.rs"]
pub(crate) mod batch;

use crate::{
    claude::{folder_name, same_folder_name},
    codex,
    inventory::{ProviderData, key},
    model::{
        Kept, OwnedFile, Project, Provider, Root, RootKind, RunState, Session, SubagentLink,
        Subject, is_session_id, ready_root,
    },
    proc::{RunningKind, running_texts},
    residue, store,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt, fs,
    ops::Deref,
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

/// The oldest and the newest version that KLeaner was tested with.
#[cfg(windows)]
pub const TESTED_CLAUDE: [Version; 2] = [Version(2, 1, 355), Version(2, 1, 358)];
#[cfg(windows)]
pub const TESTED_CODEX: [Version; 2] = [Version(0, 179, 0), Version(0, 180, 0)];
#[cfg(target_os = "linux")]
pub const TESTED_CLAUDE: [Version; 2] = [Version(2, 1, 358); 2];
#[cfg(target_os = "linux")]
pub const TESTED_CODEX: [Version; 2] = [Version(0, 180, 0); 2];
/// Older versions could purge the data of a project with a similar path.
pub const SAFE_PURGE: Version = Version(2, 1, 353);

impl Version {
    /// Reads the output of `--version`. Anything else, such as a preview version, is unknown.
    pub fn parse(provider: Provider, output: &str) -> Option<Self> {
        let output = output.trim();
        let number = match provider {
            Provider::Claude => output.strip_suffix(" (Claude Code)")?,
            Provider::Codex => output.strip_prefix("codex-cli ")?,
        };
        let mut parts = number.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        });
        let version = Self(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The selected sessions, by ID, or the selected project.
pub enum Request<'a> {
    Delete(&'a [String]),
    /// Explicit IDs in this provider home, without a surviving session.
    CleanOrphans(&'a [String]),
    /// Explicit selection of a physical storage directory discovered empty.
    #[cfg(target_os = "linux")]
    PruneStorage(&'a [PathBuf]),
    /// Every session of the project. Its memory stays.
    DeleteProject(&'a Path),
    /// `claude purge`, with the result of a dry run for the same project.
    Purge {
        project: &'a Path,
        dry_run: Result<DryRun, String>,
    },
    PurgeBatch {
        selection: &'a batch::Selection,
        dry_runs: &'a batch::DryRuns,
    },
    Archive(&'a [String]),
    Unarchive(&'a [String]),
}

/// What the user must accept in addition to the plan itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acknowledgement {
    /// The provider's program is newer than every version that KLeaner was tested with.
    NewerVersion,
    /// A purge removes more than sessions: memory, prompts and the project's settings.
    ProjectPurge,
}

/// Read-only: its contents can be seen, but not changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan(Contents);

#[derive(Debug, Clone, PartialEq)]
pub struct Contents {
    pub provider: Provider,
    /// The storage that the plan was made for, and where each root really is. See `ProviderData`.
    pub roots: Vec<Root>,
    pub targets: Vec<Option<PathBuf>>,
    pub operations: Vec<Operation>,
    /// Every selected item that no operation covers.
    pub blocked: Vec<Blocked>,
    pub warnings: Vec<String>,
    /// What the inventory could not see.
    pub notes: Vec<&'static str>,
    pub acknowledgements: Vec<Acknowledgement>,
    pub batch: Option<batch::Review>,
}

impl Deref for Plan {
    type Target = Contents;
    fn deref(&self) -> &Contents {
        &self.0
    }
}

impl Contents {
    /// An estimate: file lengths, not space on disk.
    pub fn reclaimed(&self) -> u64 {
        if self.batch.is_some() {
            return self
                .operations
                .iter()
                .map(|op| {
                    let files = total(&op.files)
                        + op.deferred_results
                            .as_ref()
                            .map_or(0, |deferred| total(&deferred.files));
                    #[cfg(target_os = "linux")]
                    return files
                        + op.claude_cleanup
                            .iter()
                            .map(crate::claude::cleanup::Leaf::size)
                            .sum::<u64>();
                    #[cfg(windows)]
                    files
                })
                .sum();
        }
        self.operations.iter().map(|o| o.reclaimed).sum()
    }
}

impl Plan {
    pub(crate) fn from_batch(contents: Contents) -> Self {
        debug_assert!(contents.batch.is_some());
        Self(contents)
    }

    pub(crate) fn set_batch_program(&mut self, program: PathBuf) {
        if let Some(batch) = &mut self.0.batch {
            batch.program = Some(program);
        }
    }

    /// The user's answer. `None` if the plan is empty or something was not accepted.
    #[cfg(test)]
    pub fn confirm(&self, accepted: &[Acknowledgement]) -> Option<ConfirmedPlan> {
        self.confirm_batch(accepted, false)
    }

    /// The size acknowledgement covers the complete batch, including descendants.
    pub(crate) fn confirm_batch(
        &self,
        accepted: &[Acknowledgement],
        large: bool,
    ) -> Option<ConfirmedPlan> {
        let complete = self.acknowledgements.iter().all(|a| accepted.contains(a));
        (complete && !self.operations.is_empty() && (large || !self.large_batch()))
            .then(|| ConfirmedPlan(self.clone()))
    }

    pub(crate) fn large_batch(&self) -> bool {
        self.batch.is_some()
            && (self.reclaimed() >= 1 << 30
                || self
                    .operations
                    .iter()
                    .flat_map(|op| &op.sessions)
                    .map(|s| &s.id)
                    .collect::<HashSet<_>>()
                    .len()
                    >= 20)
    }
}

/// The only kind of plan that may be executed. It cannot be made or changed in another way.
#[derive(Debug)]
pub struct ConfirmedPlan(Plan);

impl Deref for ConfirmedPlan {
    type Target = Contents;
    fn deref(&self) -> &Contents {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Blocked {
    pub subject: Subject,
    pub reasons: Vec<BlockReason>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockReason {
    pub kind: BlockKind,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Provider,
    #[cfg(target_os = "linux")]
    Storage,
    Selection,
    Scope,
    Dependency,
}

pub fn explain_blocks(reasons: &[BlockReason]) -> String {
    reasons
        .iter()
        .map(|reason| reason.detail.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

/// One unit of work, with its full approved scope and the data known or expected to stay.
#[derive(Debug, Clone, PartialEq)]
pub struct Operation {
    pub subject: Subject,
    /// Members in graph order. A project can have no sessions.
    pub sessions: Vec<PlannedSession>,
    pub method: Method,
    /// In the order of deletion, the main transcript last. A purge has its own order, and its memory
    /// files are here too.
    pub files: Vec<PlannedFile>,
    /// Each before its parent. A folder may go only once it is empty.
    pub folders: Vec<PlannedFolder>,
    pub(crate) deferred_results: Option<DeferredResults>,
    /// Additional, guarded Linux removals, independently rechecked after the session goes.
    #[cfg(target_os = "linux")]
    pub(crate) claude_cleanup: Vec<crate::claude::cleanup::Leaf>,
    /// An estimate, 0 if nothing is deleted.
    pub reclaimed: u64,
    pub memory: MemoryEffect,
    /// Changes to files that are shared with other sessions.
    pub shared_changes: Vec<SharedEffect>,
    /// Data next to the sessions that is not deleted.
    pub kept: Vec<Kept>,
    /// Data outside the operation's deletion scope, and places we cannot verify.
    pub exclusions: Vec<Exclusion>,
}

/// Legacy session paths held until all selected consumers of their tool results are gone.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeferredResults {
    pub consumers: Vec<String>,
    pub storage: PathBuf,
    pub files: Vec<PlannedFile>,
    pub folders: Vec<PlannedFolder>,
    identities: Vec<store::Identity>,
}

impl DeferredResults {
    fn identities(&self) -> std::io::Result<Vec<store::Identity>> {
        self.files
            .iter()
            .map(|file| store::checked_file(&file.root, &file.file.path))
            .chain(
                self.folders
                    .iter()
                    .map(|folder| store::checked_directory(&folder.root, &folder.path)),
            )
            .map(|entry| entry.map(|(_, identity)| identity))
            .collect()
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        check_paths(&self.files, &self.folders)?;
        if self.identities().ok().as_ref() != Some(&self.identities) {
            return Err("the retained files or folders changed after review".into());
        }
        Ok(())
    }

    pub(crate) fn includes_folder(&self, path: &Path) -> bool {
        self.folders.iter().any(|folder| folder.path == path)
    }

    pub(crate) fn remainder(&self) -> Result<Option<Self>, String> {
        let mut rest = self.clone();
        rest.files.clear();
        rest.folders.clear();
        rest.identities.clear();
        let entries = self
            .files
            .iter()
            .map(|f| (&f.root, &f.file.path, false))
            .chain(self.folders.iter().map(|f| (&f.root, &f.path, true)));
        for ((root, path, dir), approved) in entries.zip(&self.identities) {
            let current = if dir {
                store::checked_directory(root, path)
            } else {
                store::checked_file(root, path)
            };
            match current {
                Ok((_, identity)) if &identity == approved => {
                    rest.identities.push(identity);
                    if dir {
                        rest.folders.push(PlannedFolder {
                            root: root.clone(),
                            path: path.clone(),
                        });
                    } else {
                        rest.files
                            .extend(self.files.iter().filter(|f| f.file.path == *path).cloned());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                _ => return Err("the retained tool results changed after review".into()),
            }
        }
        if rest.identities.is_empty() {
            Ok(None)
        } else {
            rest.check()?;
            Ok(Some(rest))
        }
    }
}

pub(crate) const PURGE_MEMORY_WARNING: &str = "Claude Code may use the listed memory files in \
    worktrees or subfolders. If the project folder is missing, KLeaner cannot check who uses them.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryEffect {
    Kept,
    Shared,
    Remove(PathBuf),
    RemoveEmpty(PathBuf),
    ProviderManaged,
    Unchanged,
}

impl fmt::Display for MemoryEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kept => f.write_str("Project memory stays."),
            Self::Shared => f.write_str(
                "Shared project memory stays. Repository subfolders and worktrees may use it.",
            ),
            Self::Remove(path) => write!(
                f,
                "The reviewed operation will remove the listed memory files in {}.",
                path.display()
            ),
            Self::RemoveEmpty(path) => write!(
                f,
                "The reviewed operation will remove the empty memory folder {}.",
                path.display()
            ),
            Self::ProviderManaged => {
                f.write_str("Codex may keep memories that it made from this session.")
            }
            Self::Unchanged => f.write_str("Memory does not change."),
        }
    }
}

/// Expected native effects on shared storage, separate from planned files and folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedEffect {
    CodexUnusedLocks,
    Cleanup(residue::Edit),
    ClaudeProjectSettings {
        entry: String,
        details: Vec<String>,
        fingerprint: crate::shared::Fingerprint,
    },
    ClaudePromptFilter {
        history: PathBuf,
        reported_count: String,
    },
}

impl fmt::Display for SharedEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cleanup(edit) => edit.fmt(f),
            Self::CodexUnusedLocks => f.write_str(
                "Codex may also remove unused lock files of other sessions in thread-writer-locks",
            ),
            Self::ClaudeProjectSettings { details, .. } => {
                if details.is_empty() {
                    f.write_str("Claude Code removes the empty project settings entry.")
                } else {
                    write!(
                        f,
                        "Claude Code removes these project settings: {}.",
                        details.join(", ")
                    )
                }
            }
            Self::ClaudePromptFilter {
                history,
                reported_count,
                ..
            } => write!(
                f,
                "Claude Code reports {reported_count} prompt(s) for its path filter in {}, including prompts from this folder and its subfolders. Entries under other spellings can stay",
                history.display()
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Exclusion {
    OutsideScope(String),
    Shared(String),
    ProviderManaged(String),
    Unverified(String),
    /// An inventoried path outside the native command's scope.
    Path(PathBuf),
    InterruptedStage(PathBuf),
}

impl fmt::Display for Exclusion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutsideScope(text)
            | Self::Shared(text)
            | Self::ProviderManaged(text)
            | Self::Unverified(text) => f.write_str(text),
            Self::Path(path) => write!(f, "{} stays", path.display()),
            Self::InterruptedStage(path) => write!(
                f,
                "{} may be a staged copy from an interrupted edit. This is private data and may contain prompts or a copy of .claude.json. It does not block new edits. Verify its origin before removing it.",
                path.display()
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Method {
    /// KLeaner deletes exactly `files`, then the empty `folders`.
    DeleteFiles,
    /// Only the independently reviewed shared records of an explicitly selected orphan.
    CleanOrphan,
    #[cfg(target_os = "linux")]
    PruneStorage,
    #[cfg(target_os = "linux")]
    RestrictedMemory,
    #[cfg(target_os = "linux")]
    FinishReviewed,
    /// The provider's program does the work, and `files` are what it is expected to change. Each
    /// command is an argument list that starts with the program's name. The first failure ends the
    /// operation, so a session is kept if one of its side chats could not be deleted.
    Run(Vec<Vec<String>>),
    /// A dry run right before the command must give the same result.
    Purge {
        command: Vec<String>,
        dry_run: DryRun,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedSession {
    pub id: String,
    pub role: Role,
    /// `None` if it is unknown.
    pub project: Option<PathBuf>,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role {
    Session,
    Subagent,
    /// An extra session, deleted before the one it is attached to.
    SideChat,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedFile {
    pub root: PathBuf,
    pub file: OwnedFile,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedFolder {
    pub root: PathBuf,
    pub path: PathBuf,
}

/// The names below the root, if each is an ordinary name and none can be the user's own file.
pub(crate) fn names<'a>(root: &Path, path: &'a Path) -> Result<Vec<&'a str>, String> {
    let names = ordinary_names(root, path)?;
    let own = names.iter().any(|name| {
        let lower = name.to_lowercase();
        matches!(
            lower.as_str(),
            "claude.md" | "claude.local.md" | "agents.md" | ".env"
        ) || lower.starts_with(".env.")
            || lower.ends_with(".pem")
            || store::is_secret(Path::new(name))
    });
    if own {
        return Err(format!(
            "{} can be your own file; move it somewhere else first",
            path.display()
        ));
    }
    Ok(names)
}

fn ordinary_names<'a>(root: &Path, path: &'a Path) -> Result<Vec<&'a str>, String> {
    let refused = || {
        format!(
            "{} is outside its folder or has an unexpected name",
            path.display()
        )
    };
    let relative = path.strip_prefix(root).map_err(|_| refused())?;
    relative
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str().filter(|name| {
                // Windows reads some of these as another path. `.git` would be somebody's work.
                !name.contains(|c: char| c.is_control() || r#"\/:*?"<>|"#.contains(c))
                    && !name.ends_with(['.', ' '])
                    && !name.eq_ignore_ascii_case(".git")
            }),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .filter(|names| !names.is_empty())
        .ok_or_else(refused)
}

/// Compares the disk with the plan: every file is unchanged, nothing is a link or junction, and
/// the folders hold nothing else. The executor calls it again right before it acts, with what is
/// left of the operation.
// shortcut: a file is known by its path, length and time, so another file with all three the same
// is not noticed; compare Windows file IDs if a provider or a restore tool is found to do that.
pub fn check_paths(files: &[PlannedFile], folders: &[PlannedFolder]) -> Result<(), String> {
    let mut known: HashSet<&Path> = HashSet::new();
    known.extend(files.iter().map(|planned| planned.file.path.as_path()));
    known.extend(folders.iter().map(|planned| planned.path.as_path()));

    for PlannedFile { root, file } in files {
        names(root, &file.path)?;
        let shown = file.path.display();
        let metadata =
            store::file_metadata(root, &file.path).map_err(|error| format!("{shown}: {error}"))?;
        if metadata.len() != file.size || metadata.modified().ok() != file.modified {
            return Err(format!("{shown} has changed"));
        }
    }
    for PlannedFolder { root, path } in folders {
        names(root, path)?;
        let error = |error| format!("{}: {error}", path.display());
        if !store::metadata_below(root, path).map_err(error)?.is_dir() {
            return Err(format!("{} is not a folder", path.display()));
        }
        for entry in fs::read_dir(path).map_err(error)? {
            let entry = entry.map_err(error)?.path();
            if !known.contains(entry.as_path()) {
                return Err(format!("{} is not in the plan", entry.display()));
            }
        }
    }
    Ok(())
}

/// The path checks applied to the private files and directories of the operation.
pub type PathCheck<'a> = &'a dyn Fn(&[PlannedFile], &[PlannedFolder]) -> Result<(), String>;

/// The same for a session file and its compressed form. Codex keeps the first name for both.
pub fn unpacked(path: &Path) -> String {
    let key = key(path);
    key.strip_suffix(".zst").map(str::to_owned).unwrap_or(key)
}

/// How the sessions of one inventory depend on each other.
pub struct Graph<'a> {
    provider: Provider,
    sessions: HashMap<&'a str, Vec<&'a Session>>,
    threads: HashMap<&'a str, Vec<&'a codex::Thread>>,
    children: HashMap<&'a str, Vec<(&'a str, Role)>>,
    parents: HashMap<&'a str, Vec<(&'a str, Role)>>,
    /// Review and guardian sessions without an incoming database edge.
    internal: HashSet<&'a str>,
    forks: HashMap<&'a str, Vec<&'a str>>,
    /// Where the session files and Codex's database disagree, for both sessions of a relation.
    differences: HashMap<&'a str, Vec<String>>,
    /// Why a session may be open, never empty.
    uncertain: Vec<String>,
}

pub struct Member<'a> {
    pub session: &'a Session,
    internal: bool,
    pub role: Role,
}

impl<'a> Graph<'a> {
    pub fn new(data: &'a ProviderData) -> Self {
        let mut graph = Self {
            provider: data.provider,
            sessions: HashMap::new(),
            threads: HashMap::new(),
            children: HashMap::new(),
            parents: HashMap::new(),
            internal: HashSet::new(),
            forks: HashMap::new(),
            differences: HashMap::new(),
            uncertain: uncertain(data),
        };
        let subagent = |link: &'a SubagentLink| (&*link.parent_id, &*link.child_id, Role::Subagent);
        let mut in_files: BTreeSet<_> = data.links.iter().map(subagent).collect();
        let mut in_state: BTreeSet<_> = data.codex_state.links.iter().map(subagent).collect();
        let side_chats: HashSet<&str> = data.side_chats.iter().map(String::as_str).collect();
        for session in data.projects.iter().flat_map(|project| &project.sessions) {
            let id = session.id.as_str();
            if session.codex_internal {
                graph.internal.insert(id);
            }
            graph.sessions.entry(id).or_default().push(session);
            if let Some(source) = session.forked_from.as_deref() {
                if side_chats.contains(id) {
                    in_files.insert((source, id, Role::SideChat));
                } else {
                    graph.forks.entry(source).or_default().push(id);
                }
            }
            if data.provider == Provider::Claude {
                for source in &session.tool_result_sources {
                    graph.forks.entry(source).or_default().push(id);
                }
            }
        }
        for thread in &data.codex_state.threads {
            graph.threads.entry(&thread.id).or_default().push(thread);
            if let Some(parent) = &thread.attached_to {
                in_state.insert((parent, &thread.id, Role::SideChat));
            }
        }
        for &(_, child, _) in &in_state {
            graph.internal.remove(child);
        }
        for &(parent, child, role) in in_files.union(&in_state) {
            let internal = role == Role::Subagent && graph.internal.contains(child);
            // A surviving internal session becomes selectable only if both sources lost its parent.
            if internal
                && !graph.sessions.contains_key(parent)
                && !graph.threads.contains_key(parent)
            {
                continue;
            }
            graph
                .children
                .entry(parent)
                .or_default()
                .push((child, role));
            graph.parents.entry(child).or_default().push((parent, role));
            let edge = (parent, child, role);
            if data.provider == Provider::Codex
                && !internal
                && !(in_files.contains(&edge) && in_state.contains(&edge))
            {
                let kind = match role {
                    Role::SideChat => "side chat",
                    _ => "subagent",
                };
                let (yes, no) = if in_files.contains(&edge) {
                    ("the session files", "Codex's database")
                } else {
                    ("Codex's database", "the session files")
                };
                let reason = format!("{child} is a {kind} of {parent} in {yes}, but not in {no}");
                for id in [parent, child] {
                    let reasons = graph.differences.entry(id).or_default();
                    reasons.push(reason.clone());
                }
            }
        }
        graph
    }

    /// The one rule for what may be archived or deleted, for the planner and the executor: the
    /// session with all its subagents and side chats, or every reason against it.
    pub fn check(&self, id: &'a str) -> Result<Vec<Member<'a>>, Vec<String>> {
        self.check_after(id, &HashSet::new())
    }

    fn check_after(
        &self,
        id: &'a str,
        planned_first: &HashSet<&str>,
    ) -> Result<Vec<Member<'a>>, Vec<String>> {
        let mut reasons = Vec::new();
        if self.is_subagent(id) {
            reasons.push("it is a subagent, which cannot be handled without its session".into());
        }
        let mut members = Vec::new();
        let mut queue = vec![(id, Role::Session)];
        let mut at = 0;
        while let Some(&(member, role)) = queue.get(at) {
            at += 1;
            let mut add = |reason: String| {
                // The session itself has the same reason, such as a running program.
                if role != Role::Session && reasons.contains(&reason) {
                    return;
                }
                let reason = if role == Role::Session {
                    reason
                } else {
                    format!("{member}: {reason}")
                };
                if !reasons.contains(&reason) {
                    reasons.push(reason);
                }
            };
            for &(child, role) in self.children.get(member).into_iter().flatten() {
                if queue.iter().any(|(known, _)| *known == child) {
                    add(format!("its relation to {child} is unclear"));
                } else {
                    queue.push((child, role));
                }
            }
            for reason in self.differences.get(member).into_iter().flatten() {
                add(reason.clone());
            }
            for &fork in self
                .forks
                .get(member)
                .into_iter()
                .flatten()
                .filter(|_| self.provider == Provider::Codex)
            {
                // Codex deletes its own subagents too, also one that started with its history.
                let mut children = self.children.get(member).into_iter().flatten();
                if !planned_first.contains(fork)
                    && !children.any(|child| *child == (fork, Role::Subagent))
                {
                    add(format!("{fork} is a fork that uses its history"));
                }
            }
            let session = match self.sessions.get(member).map(Vec::as_slice) {
                Some([session]) => *session,
                Some(_) => {
                    add("it is listed more than once".into());
                    continue;
                }
                None => {
                    add("it is not in the list of sessions".into());
                    continue;
                }
            };
            for reason in &session.blocked {
                add(reason.clone());
            }
            match session.state {
                RunState::Dead => {}
                RunState::Alive => add("it is open; close it first".into()),
                RunState::Unknown => {
                    for reason in &self.uncertain {
                        add(reason.clone());
                    }
                }
            }
            if self.provider == Provider::Codex {
                match self.threads.get(member).map(Vec::as_slice) {
                    Some([thread]) => {
                        if thread.archived != session.archived {
                            add("the session files and Codex's database disagree on whether it is archived".into());
                        }
                        let expected = unpacked(&thread.rollout_path);
                        let mut files = session.files.iter();
                        if !session.files.is_empty()
                            && !files.any(|file| unpacked(&file.path) == expected)
                        {
                            add("Codex's database names another session file".into());
                        }
                    }
                    Some(_) => add("Codex's databases list it more than once".into()),
                    None => add("Codex's database does not list it".into()),
                }
                // Without a file, only a session on its own is proven to be deleted.
                if session.files.is_empty() && queue.len() > 1 {
                    add("its session file is missing".into());
                }
            }
            if role != Role::Subagent && !is_session_id(member) {
                add("its ID has an unknown form".into());
            }
            members.push(Member {
                session,
                role,
                internal: self.internal.contains(member),
            });
        }
        for &(member, _) in &queue[1..] {
            for (parent, _) in self.parents.get(member).into_iter().flatten() {
                let reason = format!("{member}: its relation to {parent} is unclear");
                if !queue.iter().any(|(known, _)| known == parent) && !reasons.contains(&reason) {
                    reasons.push(reason);
                }
            }
        }
        if reasons.is_empty() {
            Ok(members)
        } else {
            Err(reasons)
        }
    }

    fn pending_fork(&self, id: &'a str, pending: &HashSet<&str>) -> bool {
        let mut todo = vec![id];
        let mut seen = HashSet::new();
        while let Some(member) = todo.pop() {
            if !seen.insert(member) {
                continue;
            }
            let children = self.children_of(member);
            let forks = self.forks.get(member).into_iter().flatten();
            if forks
                .filter(|&&fork| !children.contains(&(fork, Role::Subagent)))
                .any(|&fork| {
                    let owner = self.covered_by(fork, pending).unwrap_or(fork);
                    owner != id && pending.contains(owner)
                })
            {
                return true;
            }
            todo.extend(children.into_iter().map(|(child, _)| child));
        }
        false
    }

    /// The subagents and side chats directly below this session.
    pub fn children_of(&self, id: &str) -> Vec<(&'a str, Role)> {
        self.children.get(id).cloned().unwrap_or_default()
    }

    pub fn is_subagent(&self, id: &str) -> bool {
        let mut parents = self.parents.get(id).into_iter().flatten();
        parents.any(|(_, role)| *role == Role::Subagent)
    }

    pub(crate) fn subagent_parent(&self, id: &str) -> Option<&'a str> {
        let mut parents = self
            .parents
            .get(id)?
            .iter()
            .filter(|(_, role)| *role == Role::Subagent);
        let &(parent, _) = parents.next()?;
        parents.next().is_none().then_some(parent)
    }

    /// Every session that this one goes with, at any distance.
    fn ancestors(&self, id: &str) -> Vec<&'a str> {
        let mut found: Vec<&str> = Vec::new();
        let mut at = 0;
        let mut next = Some(id);
        while let Some(id) = next {
            for (parent, _) in self.parents.get(id).into_iter().flatten() {
                if !found.contains(parent) {
                    found.push(parent);
                }
            }
            next = found.get(at).copied();
            at += 1;
        }
        found
    }

    /// The selected session whose operation also covers this one.
    fn covered_by(&self, id: &str, selected: &HashSet<&str>) -> Option<&'a str> {
        let ancestors = self.ancestors(id);
        // In a loop, no session is the first one.
        if ancestors.contains(&id) {
            return None;
        }
        ancestors.into_iter().find(|&ancestor| {
            selected.contains(ancestor)
                && !self.is_subagent(ancestor)
                && !self.ancestors(ancestor).contains(&ancestor)
                && self.covered_by(ancestor, selected).is_none()
        })
    }
}

/// What can have a session open whose state is unknown.
fn uncertain(data: &ProviderData) -> Vec<String> {
    const UNCERTAIN: &str = "it is not certain that it is closed";
    // Codex in a terminal shows which sessions it has open, unless it is the only cause.
    let shows = |kind| data.provider == Provider::Codex && kind == RunningKind::Terminal;
    let causes = data.running.iter().filter(|r| !shows(r.kind));
    let mut causes: Vec<_> = causes.cloned().collect();
    if causes.is_empty() {
        causes.clone_from(&data.running);
    }
    if causes.is_empty() {
        return vec![format!("{UNCERTAIN}; close every window of its program")];
    }
    let texts = running_texts(data.provider, &causes).into_iter();
    texts.map(|text| format!("{UNCERTAIN}: {text}")).collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Delete,
    Archive,
    Unarchive,
}

/// `version` is that of the provider's program, or `None` if it is missing or unclear.
pub fn plan(
    data: &ProviderData,
    version: Option<Version>,
    request: &Request,
    check_paths: PathCheck,
) -> Plan {
    plan_with(data, version, request, check_paths, &[], false)
}

fn plan_with(
    data: &ProviderData,
    version: Option<Version>,
    request: &Request,
    check_paths: PathCheck,
    nested_first: &[PathBuf],
    ordered_delete: bool,
) -> Plan {
    let mut plan = Contents {
        provider: data.provider,
        roots: data.roots.clone(),
        targets: data.targets.clone(),
        operations: Vec::new(),
        blocked: Vec::new(),
        warnings: Vec::new(),
        notes: data.notes.clone(),
        acknowledgements: Vec::new(),
        batch: None,
    };
    let mut obstacle = None;
    match check_version(
        data.provider,
        version,
        matches!(request, Request::Purge { .. } | Request::PurgeBatch { .. }),
    ) {
        Ok(None) => {}
        Ok(Some(warning)) => {
            plan.warnings.push(warning);
            plan.acknowledgements.push(Acknowledgement::NewerVersion);
        }
        Err(reason) => obstacle = Some((BlockKind::Provider, reason)),
    }
    #[cfg(target_os = "linux")]
    if data.roots.iter().any(|root| {
        root.kind == RootKind::ClaudeTemp
            && matches!(root.state, crate::model::RootState::Unreadable(_))
    }) {
        obstacle = Some((
            BlockKind::Storage,
            "Claude Code's temp folder cannot be verified".into(),
        ));
    }
    let graph = Graph::new(data);
    let find = |path: &Path| {
        let mut projects = data.projects.iter();
        projects.find(|project| project.path.as_deref().is_some_and(|p| key(p) == key(path)))
    };
    let mut block = |subject, kind, reasons: Vec<String>| {
        let reasons = reasons
            .into_iter()
            .map(|detail| BlockReason { kind, detail })
            .collect();
        plan.blocked.push(Blocked { subject, reasons });
    };
    const NO_PROJECT: &str = "the project is not in the list";

    let (action, selected): (_, Vec<&str>) = match request {
        Request::PurgeBatch {
            selection,
            dry_runs,
        } => {
            return batch::plan(plan, data, version, selection, dry_runs, check_paths);
        }
        Request::Delete(ids) => (Action::Delete, ids.iter().map(String::as_str).collect()),
        #[cfg(target_os = "linux")]
        Request::PruneStorage(paths) => {
            let mut seen = HashSet::new();
            for path in paths.iter().filter(|path| seen.insert(*path)) {
                match crate::claude::cleanup::old_storage(data, path) {
                    Ok(claude_cleanup) => plan.operations.push(Operation {
                        subject: data
                            .empty_storage
                            .iter()
                            .find(|entry| entry.path == **path)
                            .expect("reviewed storage entry")
                            .subject(),
                        sessions: Vec::new(),
                        method: Method::PruneStorage,
                        files: Vec::new(),
                        folders: Vec::new(),
                        deferred_results: None,
                        claude_cleanup,
                        reclaimed: 0,
                        memory: MemoryEffect::Unchanged,
                        shared_changes: Vec::new(),
                        kept: Vec::new(),
                        exclusions: Vec::new(),
                    }),
                    Err(reason) => block(
                        Subject::StorageDirectory {
                            root: path.parent().unwrap_or(path).into(),
                            path: path.to_path_buf(),
                        },
                        BlockKind::Storage,
                        vec![reason],
                    ),
                }
            }
            return Plan(plan);
        }
        Request::CleanOrphans(ids) => {
            let mut seen = HashSet::new();
            for id in ids.iter().filter(|id| seen.insert(id.as_str())) {
                let subject = Subject::Orphan(id.clone());
                let review = match &obstacle {
                    Some((kind, reason)) => Err((*kind, reason.clone())),
                    None => residue::orphan(data, version, id)
                        .map_err(|reason| (BlockKind::Scope, reason)),
                };
                match review {
                    Ok((shared_changes, mut exclusions)) => {
                        exclusions.push(Exclusion::Unverified(
                            "no restorable session was found in the inspected storage; only the corroborated records shown here are in scope".into(),
                        ));
                        plan.operations.push(Operation {
                            subject,
                            sessions: Vec::new(),
                            method: Method::CleanOrphan,
                            files: Vec::new(),
                            folders: Vec::new(),
                            deferred_results: None,
                            #[cfg(target_os = "linux")]
                            claude_cleanup: Vec::new(),
                            reclaimed: 0,
                            memory: MemoryEffect::Unchanged,
                            shared_changes,
                            kept: Vec::new(),
                            exclusions,
                        });
                    }
                    Err((kind, reason)) => block(subject, kind, vec![reason]),
                }
            }
            return Plan(plan);
        }
        Request::Archive(ids) => (Action::Archive, ids.iter().map(String::as_str).collect()),
        Request::Unarchive(ids) => (Action::Unarchive, ids.iter().map(String::as_str).collect()),
        Request::DeleteProject(path) => match find(path) {
            Some(project) => (
                Action::Delete,
                project.sessions.iter().map(|s| s.id.as_str()).collect(),
            ),
            None => {
                block(
                    Subject::Project(path.to_path_buf()),
                    BlockKind::Selection,
                    vec![NO_PROJECT.into()],
                );
                return Plan(plan);
            }
        },
        Request::Purge { project, dry_run } => {
            let mut others = data.without_sessions.iter();
            let found = find(project).or_else(|| {
                others.find(|p| p.path.as_deref().is_some_and(|p| key(p) == key(project)))
            });
            let result = match (obstacle, found, dry_run) {
                (Some((kind, reason)), ..) => Err((kind, PurgeFailure::blocked(vec![reason]))),
                (None, None, _) => Err((
                    BlockKind::Selection,
                    PurgeFailure::blocked(vec![NO_PROJECT.into()]),
                )),
                (None, _, Err(reason)) => Err((
                    BlockKind::Scope,
                    PurgeFailure::blocked(vec![reason.clone()]),
                )),
                (None, Some(found), Ok(dry_run)) => purge(
                    data,
                    &graph,
                    project,
                    found,
                    dry_run,
                    check_paths,
                    version,
                    nested_first,
                )
                .map_err(|reasons| (BlockKind::Scope, reasons)),
            };
            match result {
                Ok((operation, warnings)) => {
                    plan.warnings.push(operation.memory.to_string());
                    if let Method::Purge { dry_run, .. } = &operation.method {
                        let notes = dry_run.notes.iter();
                        plan.warnings
                            .extend(notes.map(|note| format!("Claude Code says: {note}")));
                    }
                    plan.acknowledgements.push(Acknowledgement::ProjectPurge);
                    plan.warnings.extend(warnings);
                    plan.operations.push(operation);
                }
                Err((kind, failure)) => {
                    block(
                        Subject::Project(project.to_path_buf()),
                        kind,
                        failure.reasons,
                    );
                    #[cfg(target_os = "linux")]
                    if failure.too_broad
                        && residue::tested(data.provider, version)
                        && crate::claude::cleanup::closed_inventory(data).is_ok()
                    {
                        let direct = self::plan(
                            data,
                            version,
                            &Request::DeleteProject(project),
                            check_paths,
                        );
                        plan.operations.extend(direct.operations.iter().cloned());
                        plan.blocked.extend(
                            direct
                                .blocked
                                .iter()
                                .filter(|b| b.subject.primary_id().is_some())
                                .cloned(),
                        );
                        if let Some(operation) = crate::claude::cleanup::restricted_memory(
                            data,
                            project,
                            &plan.operations,
                        ) && dry_run
                            .as_ref()
                            .is_ok_and(|preview| owns_memory_in_dry_run(&operation, preview))
                        {
                            plan.operations.push(operation);
                        }
                        if !plan.operations.is_empty() {
                            plan.acknowledgements.push(Acknowledgement::ProjectPurge);
                            plan.warnings.push("Native purge is blocked. This plan removes only the listed data. The project settings entry and any prompts without a verified session ID stay.".into());
                        }
                    }
                }
            }
            return Plan(plan);
        }
    };
    if data.provider == Provider::Claude && action != Action::Delete {
        obstacle = Some((
            BlockKind::Provider,
            "Claude Code has no command to archive a session".into(),
        ));
    }

    let mut set = HashSet::new();
    let mut selected: Vec<_> = selected.into_iter().filter(|id| set.insert(*id)).collect();
    if action == Action::Delete && !ordered_delete {
        let (mut queue, covered): (Vec<_>, Vec<_>) = selected
            .into_iter()
            .partition(|id| graph.covered_by(id, &set).is_none());
        selected = Vec::new();
        let mut pending: HashSet<_> = queue.iter().copied().collect();
        while !queue.is_empty() {
            let at = queue
                .iter()
                .position(|id| !graph.pending_fork(id, &pending))
                .unwrap_or(0);
            let id = queue.remove(at);
            pending.remove(id);
            selected.push(id);
        }
        selected.extend(covered);
    }
    let mut planned_first = HashSet::new();
    let mut failed = HashSet::new();
    let mut covered = Vec::new();
    for id in selected {
        if let Some((kind, reason)) = &obstacle {
            block(Subject::session(id), *kind, vec![reason.clone()]);
            continue;
        }
        if let Some(owner) = graph.covered_by(id, &set) {
            covered.push((id, owner));
            continue;
        }
        // The ID in the inventory, not the one that was passed in.
        let known = graph.sessions.get_key_value(id).map(|(known, _)| *known);
        let result = known
            .ok_or_else(|| {
                (
                    BlockKind::Selection,
                    vec!["it is not in the list of sessions".into()],
                )
            })
            .and_then(|known| {
                graph
                    .check_after(known, &planned_first)
                    .map_err(|reasons| (BlockKind::Scope, reasons))
            })
            .and_then(|members| {
                if action == Action::Delete
                    && version != Some(Version(0, 180, 0))
                    && members.iter().any(|m| m.internal)
                {
                    return Err((
                        BlockKind::Provider,
                        vec![
                            "deleting internal subagents was tested only with Codex 0.180.0".into(),
                        ],
                    ));
                }
                let no_consumer_removed = HashSet::new();
                let removed = if ordered_delete && data.provider == Provider::Claude {
                    &no_consumer_removed
                } else {
                    &planned_first
                };
                session_operation(data, action, &members, check_paths, version, removed)
                    .map_err(|e| (BlockKind::Scope, vec![e]))
            });
        match result {
            Ok(operation) => {
                if action == Action::Delete {
                    planned_first.extend(operation.sessions.iter().filter_map(|member| {
                        graph
                            .sessions
                            .get_key_value(member.id.as_str())
                            .map(|(&id, _)| id)
                    }));
                }
                let project = |s: &PlannedSession| s.project.as_deref().map(key);
                if let Some((main, dependents)) = operation.sessions.split_first() {
                    for other in dependents
                        .iter()
                        .filter(|other| project(other) != project(main))
                    {
                        let shown = other.project.as_deref().map(Path::display);
                        plan.warnings.push(format!(
                            "{} goes with {}, but belongs to another project: {}",
                            other.id,
                            main.id,
                            shown.map_or("unknown".into(), |path| path.to_string())
                        ));
                    }
                }
                plan.operations.push(operation);
            }
            Err((kind, reasons)) => {
                failed.insert(id);
                block(Subject::session(id), kind, reasons);
            }
        }
    }
    for (id, owner) in covered {
        if failed.contains(owner) {
            block(
                Subject::session(id),
                BlockKind::Dependency,
                vec![format!("it goes with {owner}, which is blocked")],
            );
        }
    }
    if data.provider == Provider::Claude && action == Action::Delete {
        defer_selected_tool_results(data, &graph, &mut plan.operations);
    }
    #[cfg(target_os = "linux")]
    if data.provider == Provider::Claude
        && action == Action::Delete
        && residue::tested(data.provider, version)
    {
        crate::claude::cleanup::prune_after_delete(data, &mut plan.operations);
    }
    Plan(plan)
}

/// `Some` is a warning: the version is newer than the newest tested one.
fn check_version(
    provider: Provider,
    version: Option<Version>,
    purge: bool,
) -> Result<Option<String>, String> {
    let (name, [oldest, newest]) = match provider {
        Provider::Claude => ("Claude Code", TESTED_CLAUDE),
        Provider::Codex => ("Codex", TESTED_CODEX),
    };
    if purge && provider != Provider::Claude {
        return Err("Codex has no command to purge a project; delete its sessions instead".into());
    }
    let Some(version) = version else {
        return Err(format!("{name} was not found or its version is unknown"));
    };
    if purge && version < SAFE_PURGE {
        return Err(format!(
            "{name} {version} can purge the data of a project with a similar path; update it first"
        ));
    }
    if version < oldest {
        return Err(format!(
            "{name} {version} is older than {oldest}, the oldest version that KLeaner was tested with"
        ));
    }
    Ok((version > newest).then(|| {
        format!(
            "{name} {version} is newer than {newest}, the newest version that KLeaner was tested with"
        )
    }))
}

/// Whether tests showed that the provider keeps data of exactly this session in this place.
fn is_proven(kind: RootKind, names: &[&str], id: &str, folder: bool) -> bool {
    let inside = |rest: &[&str]| folder || !rest.is_empty();
    match (kind, names) {
        (RootKind::ClaudeHome, ["projects", _, name]) => {
            if folder {
                *name == id
            } else {
                name.strip_suffix(".jsonl") == Some(id)
            }
        }
        (RootKind::ClaudeHome, ["projects", _, name, _, ..]) => *name == id,
        (RootKind::ClaudeHome, ["file-history" | "tasks", name, rest @ ..]) => {
            *name == id && inside(rest)
        }
        (RootKind::ClaudeHome, ["debug", name]) => !folder && name.strip_suffix(".txt") == Some(id),
        // Proven only as an empty folder.
        (RootKind::ClaudeHome, ["session-env", name]) => folder && *name == id,
        (RootKind::ClaudeTemp, [_, name, rest @ ..]) => *name == id && inside(rest),
        (RootKind::CodexHome, ["sessions" | "archived_sessions", .., name]) => {
            !folder && codex::thread_id(name) == Some(id)
        }
        _ => false,
    }
}

/// The root that the path is proven to belong to. `check_paths` refuses the user's own files.
fn locate(data: &ProviderData, path: &Path, id: &str, folder: bool) -> Result<PathBuf, String> {
    let mut roots = data.roots.iter().filter_map(|r| Some((r.kind, r.ready()?)));
    roots
        .find(|(kind, root)| {
            ordinary_names(root, path).is_ok_and(|names| is_proven(*kind, &names, id, folder))
        })
        .map(|(_, root)| root.to_path_buf())
        .ok_or_else(|| {
            format!(
                "{} is not in a known place for this session",
                path.display()
            )
        })
}

/// The files and folders of the members. A Claude subagent keeps its files in its session's folder.
fn owned(
    data: &ProviderData,
    members: &[Member],
) -> Result<(Vec<PlannedFile>, Vec<PlannedFolder>), String> {
    let (mut files, mut folders) = (Vec::new(), Vec::new());
    for member in members {
        let session = member.session;
        let id = match data.provider {
            Provider::Claude => session.id.split('/').next().unwrap_or_default(),
            Provider::Codex => &session.id,
        };
        for file in &session.files {
            files.push(PlannedFile {
                root: locate(data, &file.path, id, false)?,
                file: file.clone(),
            });
        }
        for path in &session.folders {
            folders.push(PlannedFolder {
                root: locate(data, path, id, true)?,
                path: path.clone(),
            });
        }
    }
    folders.reverse();
    Ok((files, folders))
}

fn protected_claude(
    data: &ProviderData,
    members: &[Member],
    already_planned: &HashSet<&str>,
) -> Vec<Kept> {
    let selected: HashSet<_> = members.iter().map(|m| m.session.id.as_str()).collect();
    let outside = |session: &&Session| {
        !selected.contains(session.id.as_str()) && !already_planned.contains(session.id.as_str())
    };
    let survivors = || {
        data.projects
            .iter()
            .flat_map(|p| &p.sessions)
            .filter(outside)
    };
    let home = ready_root(&data.roots, RootKind::ClaudeHome);
    let mut kept = Vec::new();
    for member in members.iter().filter(|m| m.role == Role::Session) {
        let s = member.session;
        if let Some((_, folder)) = transcript(s)
            && survivors().any(|other| {
                other.tool_result_sources.contains(&s.id)
                    || (other.tool_result_scan_incomplete
                        && other.files.iter().any(|f| f.path.starts_with(folder)))
            })
        {
            let owned = folder.join(&s.id);
            for entry in s.folders.iter().filter(|p| {
                p.starts_with(&owned) && p.file_name().is_some_and(|n| n == "tool-results")
            }) {
                kept.push(Kept {
                    path: entry.clone(),
                    size: None,
                    reason: crate::claude::TOOL_RESULTS_SHARED,
                });
            }
        }
        if s.task_list_shared
            && let Some(home) = home
        {
            let tasks = home.join("tasks").join(&s.id);
            if s.folders.contains(&tasks) {
                kept.push(Kept {
                    path: tasks,
                    size: None,
                    reason: "a task-list override can share this list with another session",
                });
            }
        }
    }
    kept
}

fn defer_selected_tool_results(data: &ProviderData, graph: &Graph, operations: &mut [Operation]) {
    let selected: HashSet<_> = operations
        .iter()
        .flat_map(|op| &op.sessions)
        .map(|member| member.id.clone())
        .collect();
    let sessions = || data.projects.iter().flat_map(|p| &p.sessions);
    for operation in operations {
        let Some(id) = operation.subject.primary_id() else {
            continue;
        };
        let Some([source]) = graph.sessions.get(id).map(Vec::as_slice) else {
            continue;
        };
        let Some((_, folder)) = transcript(source) else {
            continue;
        };
        let protected: Vec<_> = operation
            .kept
            .iter()
            .filter(|entry| entry.reason == crate::claude::TOOL_RESULTS_SHARED)
            .map(|entry| entry.path.as_path())
            .collect();
        if protected.is_empty() {
            continue;
        }
        let consumers: Vec<_> = sessions()
            .filter(|s| s.tool_result_sources.iter().any(|source| source == id))
            .collect();
        if consumers.is_empty()
            || consumers.iter().any(|s| !selected.contains(&s.id))
            || sessions().any(|s| {
                !selected.contains(&s.id)
                    && s.tool_result_scan_incomplete
                    && s.files.iter().any(|file| file.path.starts_with(folder))
            })
        {
            continue;
        }
        let Ok(members) = graph.check(id) else {
            continue;
        };
        let Ok((files, folders)) = owned(data, &members) else {
            continue;
        };
        let mut deferred = DeferredResults {
            consumers: consumers
                .iter()
                .map(|s| s.id.split('/').next().unwrap_or_default().to_owned())
                .collect(),
            storage: folder.to_path_buf(),
            files: files
                .into_iter()
                .filter(|f| protected.iter().any(|path| f.file.path.starts_with(path)))
                .collect(),
            folders: folders
                .into_iter()
                .filter(|f| {
                    protected
                        .iter()
                        .any(|path| f.path.starts_with(path) || path.starts_with(&f.path))
                })
                .collect(),
            identities: Vec::new(),
        };
        let mut all_files = operation.files.clone();
        all_files.extend(deferred.files.iter().cloned());
        let mut all_folders = operation.folders.clone();
        all_folders.extend(deferred.folders.iter().cloned());
        if check_paths(&all_files, &all_folders).is_ok()
            && let Ok(identities) = deferred.identities()
        {
            deferred.identities = identities;
            operation.deferred_results = Some(deferred);
        }
    }
}

fn exclude_protected(
    kept: &[Kept],
    files: &mut Vec<PlannedFile>,
    folders: &mut Vec<PlannedFolder>,
) {
    let under = |path: &Path| kept.iter().any(|k| path.starts_with(&k.path));
    files.retain(|file| !under(&file.file.path));
    folders.retain(|folder| {
        !under(&folder.path) && !kept.iter().any(|k| k.path.starts_with(&folder.path))
    });
}

fn planned(members: &[Member]) -> Vec<PlannedSession> {
    let session = |member: &Member| PlannedSession {
        id: member.session.id.clone(),
        role: member.role,
        project: member.session.cwd.clone(),
        size: member.session.size(),
    };
    members.iter().map(session).collect()
}

fn total(files: &[PlannedFile]) -> u64 {
    files.iter().map(|planned| planned.file.size).sum()
}

/// The folder below `projects` that holds the session's transcript.
fn transcript(session: &Session) -> Option<(&Path, &Path)> {
    let name = format!("{}.jsonl", session.id);
    let mut files = session.files.iter().map(|file| file.path.as_path());
    let path = files.find(|path| {
        path.file_name().is_some_and(|n| n.to_str() == Some(&name))
            && path
                .parent()
                .and_then(Path::parent)
                .is_some_and(|folder| folder.ends_with("projects"))
    })?;
    Some((path, path.parent()?))
}

fn session_operation(
    data: &ProviderData,
    action: Action,
    members: &[Member],
    check_paths: PathCheck,
    version: Option<Version>,
    already_planned: &HashSet<&str>,
) -> Result<Operation, String> {
    let first = members.first().ok_or("there is no selected session")?;
    let main = first.session;
    let (mut files, mut folders) = owned(data, members)?;
    let mut kept: Vec<_> = members
        .iter()
        .flat_map(|member| member.session.kept.iter().cloned())
        .collect();
    let (method, memory, mut exclusions);
    let mut shared_changes = Vec::new();
    match data.provider {
        Provider::Claude => {
            let (path, folder) = transcript(main).ok_or("its transcript was not found")?;
            // Until the transcript is gone, a failed session stays visible and can be retried.
            files.sort_by_key(|planned| planned.file.path == path);
            let protected = protected_claude(data, members, already_planned);
            exclude_protected(&protected, &mut files, &mut folders);
            kept.extend(protected);
            let beside = data.unassigned.iter();
            kept.extend(beside.filter(|k| k.path.starts_with(folder)).cloned());
            method = Method::DeleteFiles;
            memory = MemoryEffect::Kept;
            exclusions = claude_leftovers(data, &main.id);
            if main.task_list_settings_unchecked {
                exclusions.push(Exclusion::Unverified(
                    "Some settings could not be checked for task-list overrides".into(),
                ));
            }
        }
        Provider::Codex => {
            match action {
                Action::Archive if main.archived => return Err("it is already archived".into()),
                Action::Unarchive if !main.archived => return Err("it is not archived".into()),
                Action::Archive | Action::Unarchive if members.len() > 1 => {
                    return Err(
                        "archiving was not tested for a session with subagents or side chats"
                            .into(),
                    );
                }
                Action::Archive | Action::Unarchive if first.internal => {
                    return Err("archiving was not tested for an internal subagent".into());
                }
                Action::Archive | Action::Unarchive if main.files.is_empty() => {
                    return Err("its session file is missing".into());
                }
                _ => {}
            }
            let command = |member: &Member| {
                let arguments: &[&str] = match action {
                    Action::Delete => &[
                        "codex",
                        "--disable=plugins",
                        "--no-daemon",
                        "delete",
                        "--force",
                    ],
                    Action::Archive => &["codex", "--disable=plugins", "--no-daemon", "archive"],
                    Action::Unarchive => {
                        &["codex", "--disable=plugins", "--no-daemon", "unarchive"]
                    }
                };
                let mut command: Vec<_> = arguments.iter().map(|a| a.to_string()).collect();
                command.push(member.session.id.clone());
                command
            };
            // Only spawned subagents go automatically. Reverse breadth-first order also puts
            // internal children of spawned subagents before the command that removes their parent.
            let own_command = members
                .iter()
                .rev()
                .filter(|m| m.role != Role::Subagent || m.internal);
            method = Method::Run(own_command.map(command).collect());
            if action == Action::Delete {
                memory = MemoryEffect::ProviderManaged;
                exclusions = codex_leftovers(data);
                shared_changes.push(SharedEffect::CodexUnusedLocks);
            } else {
                memory = MemoryEffect::Unchanged;
                exclusions = Vec::new();
            }
        }
    }
    check_paths(&files, &folders)?;
    let sessions = planned(members);
    #[cfg(target_os = "linux")]
    let claude_cleanup = if data.provider == Provider::Claude {
        crate::claude::cleanup::session_extras(data, &sessions, &mut kept, &mut exclusions, version)
    } else {
        Vec::new()
    };
    if action == Action::Delete {
        let (edits, kept) = residue::plan(data, version, &sessions);
        shared_changes.extend(edits);
        exclusions.extend(kept);
    }
    Ok(Operation {
        subject: Subject::session(&main.id),
        sessions,
        method,
        reclaimed: if action == Action::Delete {
            total(&files)
        } else {
            0
        },
        files,
        folders,
        deferred_results: None,
        #[cfg(target_os = "linux")]
        claude_cleanup,
        memory,
        shared_changes,
        kept,
        exclusions,
    })
}

/// Places that Claude Code's documentation names for session data; no test showed what stays there.
const CLAUDE_OTHER_PLACES: &str = "usage reports and their data (usage-data), remote control logs \
     (child-logs) and feedback archives (feedback-bundles) can stay";

fn claude_leftovers(data: &ProviderData, id: &str) -> Vec<Exclusion> {
    use Exclusion::{OutsideScope, ProviderManaged, Shared, Unverified};
    let mut exclusions = vec![
        ProviderManaged(format!(
            "the session ID {id} can stay in debug/latest and plugins/store, \
             and after a crash in sessions until Claude Code starts again"
        )),
        Shared(
            "pasted text, plans, shell snapshots and numbered scratch folders are shared and stay"
                .into(),
        ),
        Shared(
            "a fork keeps its own copy of the conversation. KLeaner keeps tool results that another session can still use".into(),
        ),
        Unverified(CLAUDE_OTHER_PLACES.into()),
        ProviderManaged(
            "the Claude desktop app can still list the session, but cannot open it".into(),
        ),
        OutsideScope("project files that the session changed stay as they are".into()),
    ];
    if ready_root(&data.roots, RootKind::ClaudeTemp).is_none() {
        exclusions.push(Unverified(
            "files in Claude Code's temp folder stay if it used another one".into(),
        ));
    }
    exclusions
}

fn codex_leftovers(data: &ProviderData) -> Vec<Exclusion> {
    use Exclusion::{OutsideScope, ProviderManaged, Unverified};
    let mut exclusions = Vec::new();
    let databases = data
        .roots
        .iter()
        .filter(|r| r.kind == RootKind::CodexSqlite);
    for folder in databases.filter_map(|root| root.ready()) {
        exclusions.push(Unverified(format!(
            "deleted text can stay readable in the .sqlite and .sqlite-wal files in {}",
            folder.display()
        )));
    }
    exclusions.push(ProviderManaged(
        "the desktop app can still list the session, but cannot open it".into(),
    ));
    exclusions.push(OutsideScope(
        "project files that the session changed stay as they are".into(),
    ));
    exclusions
}

/// What `claude purge <path> --dry-run` printed.
#[derive(Debug, Clone, PartialEq)]
pub struct DryRun {
    project: PathBuf,
    items: Vec<Item>,
    /// Projects that share the transcript folder. Their sessions stay.
    similar: Vec<PathBuf>,
    /// Lines below the items whose content the plan does not show in another way.
    notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Item {
    kind: ItemKind,
    value: String,
    description: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ItemKind {
    Folder,
    File,
    Config,
    Filter,
}

impl Item {
    /// Exactly two spaces, a known kind and a value.
    fn parse(line: &str) -> Option<Self> {
        let (kind, value) = line.strip_prefix("  ")?.split_once(':')?;
        let kind = match kind {
            "dir" => ItemKind::Folder,
            "file" => ItemKind::File,
            "config" => ItemKind::Config,
            "filter" => ItemKind::Filter,
            _ => return None,
        };
        Some(Self {
            kind,
            value: value.trim().into(),
            description: String::new(),
        })
    }
}

impl DryRun {
    pub(crate) fn is_remainder_of(&self, approved: &Self) -> bool {
        self.project == approved.project
            && self.similar == approved.similar
            && self.notes == approved.notes
            && self.items.iter().all(|item| {
                approved.items.iter().any(|old| {
                    old.kind == item.kind
                        && old.value == item.value
                        && (old.kind == ItemKind::Filter
                            || old.description == item.description
                            || (old.kind == ItemKind::Folder
                                && old.description == "project transcripts (.jsonl) and memory/"
                                && item.description == "project transcripts (.jsonl)"))
                })
            })
    }

    /// The settings entry and the prompts, which are parts of files that stay.
    pub fn shared(&self) -> impl Iterator<Item = &str> {
        let shared = |item: &&Item| matches!(item.kind, ItemKind::Config | ItemKind::Filter);
        self.items
            .iter()
            .filter(shared)
            .map(|item| item.value.as_str())
    }

    /// Reads the standard output and the standard error. An item that is not understood makes the
    /// whole plan unknown, and a note is kept for the user.
    pub fn parse(output: &str, errors: &str) -> Result<Self, String> {
        const UNKNOWN: &str = "the dry run of the purge has an unknown form";
        let mut lines = output.lines().skip_while(|line| line.is_empty());
        let project = lines
            .next()
            .and_then(|line| line.strip_prefix("Purge plan for ")?.strip_suffix(':'))
            .ok_or(UNKNOWN)?;
        let mut items: Vec<Item> = Vec::new();
        let mut lines = lines.skip_while(|line| line.is_empty());
        for line in lines.by_ref().take_while(|line| !line.is_empty()) {
            if let Some(description) = line.strip_prefix("   ") {
                // At most one description follows each item.
                let item = items.last_mut().filter(|item| item.description.is_empty());
                item.ok_or(UNKNOWN)?.description = description.trim().into();
            } else {
                items.push(
                    Item::parse(line)
                        .ok_or_else(|| format!("the dry run has an unknown item: {line}"))?,
                );
            }
        }
        let mut similar = Vec::new();
        let mut notes = Vec::new();
        let mut count = None;
        for line in lines {
            if count.is_some() || Item::parse(line).is_some() {
                return Err(UNKNOWN.into());
            }
            if let Some(path) =
                line.strip_prefix("Sessions stay for a folder with a similar name: ")
            {
                similar.push(path.into());
            }
            if let Some(rest) = line.strip_prefix("Dry run: ") {
                let number = rest.strip_suffix(" item(s) would be deleted.");
                count = Some(
                    number
                        .and_then(|n| n.parse::<usize>().ok())
                        .ok_or(UNKNOWN)?,
                );
            } else {
                notes.extend(unexplained(line));
            }
        }
        for line in errors.lines() {
            if Item::parse(line).is_some() {
                return Err(UNKNOWN.into());
            }
            notes.extend(unexplained(line));
        }
        if items.is_empty() || count != Some(items.len()) {
            return Err(UNKNOWN.into());
        }
        Ok(Self {
            project: project.into(),
            items,
            similar,
            notes,
        })
    }
}

/// A line that says more than the plan itself does. Better one too many than one too few.
fn unexplained(line: &str) -> Option<String> {
    const EXPLAINED: [&str; 8] = [
        "Purging deletes data only on this computer",
        "Sessions stay for a folder with a similar name: ",
        "If that's this project's old path, run `claude purge <path>`",
        "These stay, because they may belong to ",
        "If no other project needs them, delete them by hand.",
        "Git's worktree list can be wrong or miss some worktrees",
        "Check that each path belongs to this project, then run `claude purge <path>`",
        "backups/ may still contain this project entry in old .claude.json snapshots",
    ];
    let line = line.trim();
    // A path on its own is listed as kept. Only the memory folder is known to the plan.
    let memory = Path::new(line).is_absolute() && Path::new(line).ends_with("memory");
    let explained = line.is_empty() || memory || EXPLAINED.iter().any(|e| line.starts_with(e));
    (!explained).then(|| line.replace(char::is_control, "\u{fffd}"))
}

/// How a project is named to `claude purge`. On Windows, for `d:`, its dry run lists one data
/// folder twice and always uses `\`. A purge with `D:` also takes what is recorded with `d:`.
pub fn purge_path(path: &Path) -> PathBuf {
    if !cfg!(windows) {
        return path.into();
    }
    let Some(text) = path.to_str() else {
        return path.into();
    };
    let mut text = text.replace('/', "\\");
    if text.as_bytes().get(1) == Some(&b':') {
        text[..1].make_ascii_uppercase();
    }
    text.into()
}

struct PurgeFailure {
    reasons: Vec<String>,
    #[cfg(target_os = "linux")]
    too_broad: bool,
}

#[cfg(target_os = "linux")]
fn owns_memory_in_dry_run(operation: &Operation, preview: &DryRun) -> bool {
    let (MemoryEffect::Remove(path) | MemoryEffect::RemoveEmpty(path)) = &operation.memory else {
        return false;
    };
    preview.similar.is_empty()
        && !preview
            .notes
            .iter()
            .any(|note| note.starts_with("Transcripts stay"))
        && preview.items.iter().any(|item| {
            item.kind == ItemKind::Folder
                && item.description == "project transcripts (.jsonl) and memory/"
                && Some(Path::new(&item.value)) == path.parent()
        })
}

impl PurgeFailure {
    fn blocked(reasons: Vec<String>) -> Self {
        Self {
            reasons,
            #[cfg(target_os = "linux")]
            too_broad: false,
        }
    }

    fn broad(reasons: Vec<String>) -> Self {
        Self {
            reasons,
            #[cfg(target_os = "linux")]
            too_broad: true,
        }
    }
}

/// The scope comes from the dry run. The inventory is only used to check and describe it.
#[allow(clippy::too_many_arguments)]
fn purge(
    data: &ProviderData,
    graph: &Graph,
    path: &Path,
    project: &Project,
    dry_run: &DryRun,
    check_paths: PathCheck,
    version: Option<Version>,
    nested_first: &[PathBuf],
) -> Result<(Operation, Vec<String>), PurgeFailure> {
    let mut members = Vec::new();
    // Each reason once, with the sessions that have it.
    let mut found: Vec<(String, Vec<&str>)> = Vec::new();
    for session in &project.sessions {
        // Subagents are checked with their session.
        if graph.is_subagent(&session.id) {
            continue;
        }
        let Some((&id, _)) = graph.sessions.get_key_value(session.id.as_str()) else {
            continue;
        };
        match graph.check(id) {
            Ok(session) => members.extend(session),
            Err(reasons) => {
                for reason in reasons {
                    match found.iter_mut().find(|(known, _)| *known == reason) {
                        Some((_, ids)) => ids.push(id),
                        None => found.push((reason, vec![id])),
                    }
                }
            }
        }
    }
    let grouped = found.into_iter().map(|(reason, ids)| match ids.as_slice() {
        [id] => format!("{id}: {reason}"),
        ids => format!("{} sessions: {reason} ({})", ids.len(), ids.join(", ")),
    });
    let mut reasons: Vec<_> = grouped.collect();
    if reasons.is_empty() {
        reasons.extend(data.blocked.iter().cloned());
        reasons.dedup();
    }
    let one = |reason: String| PurgeFailure::blocked(vec![reason]);
    if !reasons.is_empty() {
        return Err(PurgeFailure::blocked(reasons));
    }
    // Its data would go too.
    let inside = key(path) + std::path::MAIN_SEPARATOR_STR;
    let below = |other: &Path| key(other).starts_with(&inside);
    let projects = data.projects.iter().filter_map(|p| p.path.as_deref());
    reasons.extend(
        projects
            .clone()
            .filter(|p| below(p) && !nested_first.iter().any(|earlier| key(earlier) == key(p)))
            .map(|p| {
                format!(
                    "{} is below this folder and has sessions. Delete or purge it first",
                    p.display()
                )
            }),
    );
    if !reasons.is_empty() {
        return Err(PurgeFailure::broad(reasons));
    }
    let argument = purge_path(path);
    let argument = argument
        .to_str()
        .filter(|path| Path::new(path).is_absolute() && !path.contains(char::is_control))
        .ok_or_else(|| one("the project path cannot be passed to Claude Code".into()))?;
    if key(&dry_run.project) != key(path) {
        return Err(one("the dry run is for another project".into()));
    }
    let home = ready_root(&data.roots, RootKind::ClaudeHome)
        .ok_or_else(|| one("the Claude home cannot be read".into()))?;
    let (mut files, mut folders) = owned(data, &members).map_err(one)?;
    let protected = protected_claude(data, &members, &HashSet::new());
    reasons.extend(
        protected
            .iter()
            .map(|k| format!("{} stays because {}", k.path.display(), k.reason)),
    );
    let is = |a: &Path, b: &Path| key(a) == key(b);
    let entries = data.entries.iter().flatten().map(Path::new);
    let two_spellings = |a: &str, b: &str| {
        format!(
            "Claude Code lists this project under two spellings of its path ({a} and {b}), which \
             KLeaner does not purge"
        )
    };
    // Without sessions, only its name shows which data folder is the project's.
    let bare = project.sessions.is_empty();
    let name = folder_name(path);
    let folder = home.join("projects").join(&name);
    let mut beside = data.unassigned.iter().filter_map(|kept| kept.path.parent());
    // As it is written on the disk.
    let folder = beside.find(|p| is(p, &folder)).unwrap_or(&folder);
    if bare {
        // Claude Code shortens a longer name and adds a code.
        if name.len() > 200 {
            let reason = "its path is too long for KLeaner to find its data folder";
            return Err(one(reason.into()));
        }
        let mut spellings = data.entries.iter().flatten();
        let mut spellings = spellings
            .by_ref()
            .filter(|entry| is(Path::new(entry), path));
        if let (Some(first), Some(second)) = (spellings.next(), spellings.next()) {
            return Err(one(two_spellings(first, second)));
        }
    }
    // The listed places, and the transcript folders among them with "memory goes" or "stays".
    let mut listed: Vec<&Path> = Vec::new();
    let mut transcripts: Vec<(&Path, bool)> = Vec::new();
    let mut shared_changes = Vec::new();
    let mut too_broad = !protected.is_empty();
    #[cfg(target_os = "linux")]
    if dry_run
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::Config)
        .count()
        > 1
    {
        reasons.push("the dry run has an unexpected item: multiple project entries".into());
    }
    for item in &dry_run.items {
        let value = Path::new(&item.value);
        let expected = match item.kind {
            ItemKind::Folder => {
                let own = members
                    .iter()
                    .filter_map(|member| Some(transcript(member.session)?.1))
                    .find(|folder| is(folder, value))
                    .or((bare && is(folder, value)).then_some(folder));
                match (own, item.description.as_str()) {
                    (Some(folder), "project transcripts (.jsonl) and memory/") => {
                        transcripts.push((folder, true));
                        true
                    }
                    (Some(folder), "project transcripts (.jsonl)") => {
                        transcripts.push((folder, false));
                        true
                    }
                    (Some(_), description) => {
                        if description.ends_with("; any memory kept elsewhere stays") {
                            too_broad = true;
                            reasons.push(
                                "a folder below this one has memory of its own; purge that one first"
                                    .into(),
                            );
                        }
                        false
                    }
                    (None, _) => folders.iter().any(|folder| is(&folder.path, value)),
                }
            }
            ItemKind::File => files.iter().any(|planned| is(&planned.file.path, value)),
            ItemKind::Config => {
                let name = item.value.strip_prefix("projects[\"");
                let name = name.and_then(|name| name.strip_suffix("\"]"));
                if let Some(other) = name.filter(|name| {
                    #[cfg(target_os = "linux")]
                    {
                        let target = key(path);
                        *name != target && name.strip_suffix('/') != Some(target.as_str())
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        !is(Path::new(name), path)
                    }
                }) {
                    too_broad = true;
                    // The main repository's, if this is a subfolder or a worktree of it.
                    reasons.push(format!(
                        "the purge would also remove the settings entry of {other}"
                    ));
                    continue;
                }
                match name.map(|name| batch::reviewed_settings(data, name)) {
                    Some(Ok((details, fingerprint))) => {
                        shared_changes.push(SharedEffect::ClaudeProjectSettings {
                            entry: item.value.clone(),
                            details,
                            fingerprint,
                        });
                        true
                    }
                    Some(Err(reason)) => {
                        too_broad = true;
                        reasons.push(reason);
                        false
                    }
                    None => false,
                }
            }
            ItemKind::Filter => {
                let count = item.description.split_once(" prompt(s)");
                let count = count.map_or("all", |(count, _)| count);
                shared_changes.push(SharedEffect::ClaudePromptFilter {
                    history: value.into(),
                    reported_count: count.into(),
                });
                is(value, &home.join("history.jsonl"))
            }
        };
        let twice = listed.iter().any(|known| is(known, value));
        let other = dry_run.items.iter().find(|other| {
            item.kind == ItemKind::Config
                && other.kind == ItemKind::Config
                && other.value != item.value
                && is(Path::new(&other.value), value)
        });
        if let (true, true, Some(other)) = (expected, twice, other) {
            let path = |item: &Item| {
                let name = item.value.strip_prefix("projects[\"");
                let name = name.and_then(|name| name.strip_suffix("\"]"));
                name.unwrap_or(&item.value).to_owned()
            };
            reasons.push(two_spellings(&path(other), &path(item)));
        } else if !expected || twice {
            too_broad |= !expected
                && matches!(
                    item.kind,
                    ItemKind::Folder | ItemKind::File | ItemKind::Filter
                );
            reasons.push(format!(
                "the dry run has an unexpected item: {}",
                item.value
            ));
        }
        listed.push(value);
    }

    let mut kept: Vec<Kept> = Vec::new();
    for member in &members {
        let session = member.session;
        kept.extend(session.kept.iter().cloned());
        if member.role == Role::Session
            && !transcript(session)
                .is_some_and(|(_, folder)| transcripts.iter().any(|(known, _)| *known == folder))
        {
            reasons.push(format!(
                "the dry run does not list the session {}",
                session.id
            ));
        }
    }
    if bare && !dry_run.items.iter().any(|i| i.kind == ItemKind::Config) {
        reasons.push("the dry run does not list the project's settings entry".into());
    }
    let mut memory_goes = false;
    let mut empty_memory = None;
    // Claude Code says nothing if the other project has no sessions.
    let similar_project = projects.clone().chain(entries.clone()).find(|other| {
        !is(other, path)
            && same_folder_name(&folder_name(other), &name, data.case_sensitive_projects)
    });

    let mut others: BTreeSet<String> = BTreeSet::new();
    // The dry run does not list a folder of which nothing goes.
    let stays = (bare && transcripts.is_empty()).then_some((folder, false));
    for (folder, goes) in transcripts.iter().copied().chain(stays) {
        let mut has_memory = false;
        memory_goes |= goes;
        let mut shared = false;
        for other in data.projects.iter().filter(|p| !std::ptr::eq(*p, project)) {
            for session in &other.sessions {
                if transcript(session).is_some_and(|(_, known)| is(known, folder)) {
                    shared = true;
                    others.insert(other.path.as_deref().map(key).unwrap_or_default());
                }
            }
        }
        if shared && goes {
            reasons.push("the dry run removes memory that another project shares".into());
        } else if goes && let Some(other) = similar_project {
            reasons.push(format!(
                "the dry run removes memory that {} shares, because its name is similar",
                other.display()
            ));
        }
        let removes_folder = stays.is_none() && !shared && similar_project.is_none();
        let listed_sessions = data.projects.iter().flat_map(|project| &project.sessions);
        let unproven = listed_sessions.flat_map(|session| &session.kept);
        for entry in unproven.chain(&data.unassigned) {
            if entry.path == folder.join("memory") {
                let memory = data.memories.iter().find(|m| m.path == entry.path);
                // Claude Code omits an empty memory/ from the description but removes it
                // with an unshared transcript folder. No memory files go in this case.
                if !goes
                    && removes_folder
                    && let Some(memory) = memory
                    && memory.complete
                    && memory.files.is_empty()
                    && memory.folders.len() == 1
                {
                    empty_memory = Some(&entry.path);
                    folders.push(PlannedFolder {
                        root: home.into(),
                        path: entry.path.clone(),
                    });
                    continue;
                }
                has_memory = true;
                if !goes {
                    kept.push(entry.clone());
                    continue;
                }
                match memory {
                    Some(memory) if memory.complete => {
                        files.extend(memory.files.iter().map(|file| PlannedFile {
                            root: home.into(),
                            file: file.clone(),
                        }));
                        folders.extend(memory.folders.iter().rev().map(|path| PlannedFolder {
                            root: home.into(),
                            path: path.clone(),
                        }));
                    }
                    _ => reasons.push(format!(
                        "{} is a link or has something in it that cannot be checked",
                        entry.path.display()
                    )),
                }
            } else if entry.path.starts_with(folder) && stays.is_none() {
                too_broad = true;
                reasons.push(format!(
                    "{} is in the project's folder, and it is not known what a purge does with it",
                    entry.path.display()
                ));
            }
        }
        // What is really there. `check_paths` proves that there is nothing else.
        if bare && stays.is_none() {
            if has_memory != goes {
                reasons.push(format!(
                    "the dry run and the disk disagree on whether {} has memory",
                    folder.display()
                ));
            }
            folders.push(PlannedFolder {
                root: home.into(),
                path: folder.into(),
            });
        }
    }
    if bare && memory_goes {
        const STAY: &str = "Transcripts stay for sessions in ";
        if let Some(note) = dry_run.notes.iter().find(|note| note.starts_with(STAY)) {
            reasons.push(format!(
                "a Git worktree with sessions can use the memory that would go. Claude Code says: \
                 {note}"
            ));
        }
        if project.folder_missing.is_none() {
            reasons.push(
                #[cfg(target_os = "linux")]
                "KLeaner could not check the project path for Git worktrees that use this memory. \
                 The path may contain a link or use an unrecognized or remote file system".into(),
                #[cfg(not(target_os = "linux"))]
                "its drive is not ready or not on this computer, so nobody can check whether a Git \
                 worktree uses the memory that would go"
                    .into(),
            );
        }
    }
    let similar: BTreeSet<_> = dry_run.similar.iter().map(|path| key(path)).collect();
    if similar != others {
        reasons.push(
            "the dry run and the inventory disagree on which projects share the folder".into(),
        );
    }
    if memory_goes && !crate::claude::exclusive_memory(data, path, true) {
        too_broad = true;
        reasons.push(format!(
            "KLeaner cannot verify that the memory for {} is exclusive; that memory stays",
            path.display()
        ));
    }
    #[cfg(target_os = "linux")]
    let history_warning = {
        let ids: Vec<_> = members
            .iter()
            .map(|member| member.session.id.as_str())
            .collect();
        match residue::purge(data, Path::new(argument), &ids) {
            Ok(warning) => warning,
            Err(reason) => {
                too_broad = true;
                reasons.push(reason);
                if nested_first.iter().any(|child| below(child)) {
                    reasons.push("Purge the child first, then review the parent in a second batch. Its prompt filter also covers the child's history.".into());
                }
                None
            }
        }
    };
    if !reasons.is_empty() {
        return Err(if too_broad {
            PurgeFailure::broad(reasons)
        } else {
            PurgeFailure::blocked(reasons)
        });
    }
    check_paths(&files, &folders).map_err(one)?;

    // The rest was not mentioned, such as the temp folder.
    let covered = |path: &Path| {
        let below = |place: &&Path| {
            key(path) == key(place) || {
                let place = key(place) + std::path::MAIN_SEPARATOR_STR;
                key(path).starts_with(&place)
            }
        };
        listed.iter().any(below)
    };
    let (files, remaining): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|planned| covered(&planned.file.path));
    let (purged_folders, remaining_folders): (Vec<_>, Vec<_>) = folders
        .into_iter()
        .partition(|folder| covered(&folder.path));
    let mut exclusions = Vec::new();
    use Exclusion::{OutsideScope, ProviderManaged, Shared, Unverified};
    exclusions.extend([
        ProviderManaged(format!(
            "{} can still name the project",
            home.join("backups").display()
        )),
        ProviderManaged(format!(
            "Claude Code adds two empty files per session to {}",
            home.join("state").join("deleted-transcripts").display()
        )),
        ProviderManaged("debug logs of other sessions and plugins/store can still name the project or a session".into()),
        ProviderManaged("the Claude desktop app can still list the sessions, but cannot open them".into()),
        OutsideScope("the project's own files stay as they are".into()),
        Shared("pasted text, plans and shell snapshots can stay".into()),
        Unverified(CLAUDE_OTHER_PLACES.into()),
        Unverified("files saved from a connector (connector-downloads) can stay".into()),
    ]);
    if ready_root(&data.roots, RootKind::ClaudeTemp).is_none() {
        exclusions.push(Unverified("files in Claude Code's temp folder stay".into()));
    }
    let memory = match transcripts.iter().find(|(_, goes)| *goes) {
        Some((folder, _)) => MemoryEffect::Remove(folder.join("memory")),
        None if let Some(path) = empty_memory => MemoryEffect::RemoveEmpty(path.clone()),
        None => MemoryEffect::Shared,
    };
    let mut warnings = Vec::new();
    if memory_goes && !crate::claude::exclusive_memory(data, path, false) {
        warnings.push(PURGE_MEMORY_WARNING.into());
    }
    if members
        .iter()
        .any(|member| member.session.task_list_settings_unchecked)
    {
        exclusions.push(Unverified(
            "Some settings could not be checked for task-list overrides".into(),
        ));
    }
    if let Err(reason) = data.entries {
        warnings.push(format!(
            "KLeaner could not check completely which projects are below this folder or share its \
             memory: {reason}"
        ));
    }
    if dry_run.items.iter().any(|i| i.kind == ItemKind::Filter) {
        let mut seen = HashSet::new();
        let known = entries.filter(|p| below(p) && seen.insert(key(p)));
        warnings.extend(known.map(|p| {
            format!(
                "{} is below this folder, so the prompts typed there are removed too",
                p.display()
            )
        }));
    }
    #[cfg(target_os = "linux")]
    exclusions.extend(history_warning.map(Exclusion::Unverified));
    let sessions = planned(&members);
    #[cfg(target_os = "linux")]
    let claude_cleanup = crate::claude::cleanup::purge_extras(
        data,
        &sessions,
        remaining,
        remaining_folders,
        &mut kept,
        &mut exclusions,
        version,
    );
    #[cfg(windows)]
    exclusions.extend(
        remaining
            .into_iter()
            .map(|file| Exclusion::Path(file.file.path))
            .chain(
                remaining_folders
                    .into_iter()
                    .map(|folder| Exclusion::Path(folder.path)),
            ),
    );
    let (edits, unverified) = residue::plan(data, version, &sessions);
    shared_changes.extend(edits);
    exclusions.extend(unverified);
    let reclaimed = total(&files);
    #[cfg(target_os = "linux")]
    let reclaimed = reclaimed
        + claude_cleanup
            .iter()
            .map(crate::claude::cleanup::Leaf::size)
            .sum::<u64>();
    let operation = Operation {
        subject: Subject::Project(PathBuf::from(argument)),
        sessions,
        method: Method::Purge {
            command: ["claude", "purge", argument, "--yes"]
                .map(String::from)
                .into(),
            dry_run: dry_run.clone(),
        },
        reclaimed,
        files,
        folders: purged_folders,
        deferred_results: None,
        #[cfg(target_os = "linux")]
        claude_cleanup,
        memory,
        shared_changes,
        kept,
        exclusions,
    };
    Ok((operation, warnings))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{
        claude::tests::{TEMP_VAR, temp_name},
        inventory::collect,
        proc::tests::{claude_in_node, none, with_a_secret},
        store::tests::env,
    };

    pub const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    pub const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
    pub const C: &str = "cccccccc-0000-4000-8000-000000000003";
    pub const D: &str = "dddddddd-0000-4000-8000-000000000004";
    const E: &str = "eeeeeeee-0000-4000-8000-000000000005";

    pub fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn settings_path(path: &str) -> String {
        if cfg!(windows) {
            path.replace('\\', "/")
        } else {
            path.to_owned()
        }
    }

    /// Both providers in one disposable folder. Every root is a custom one.
    pub struct Fixture(tempfile::TempDir);

    impl Fixture {
        pub fn new() -> Self {
            let fixture = Self(tempfile::tempdir().unwrap());
            for folder in [
                "codex č 東",
                "databases",
                "home č 東/projects",
                &format!("tmp/{}", temp_name()),
            ] {
                fs::create_dir_all(fixture.path(folder)).unwrap();
            }
            fixture
                .database()
                .execute_batch(
                    "CREATE TABLE threads (id TEXT, rollout_path TEXT, cwd TEXT, archived INTEGER,
                        attached_thread_parent_id TEXT);
                     CREATE TABLE thread_spawn_edges (parent_thread_id TEXT, child_thread_id TEXT);",
                )
                .unwrap();
            fixture
        }

        pub fn path(&self, name: &str) -> PathBuf {
            let mut parts = name.split('/').filter(|part| !part.is_empty());
            parts
                .by_ref()
                .fold(self.0.path().to_path_buf(), |path, part| path.join(part))
        }

        pub fn home(&self, name: &str) -> PathBuf {
            self.path(&format!("home č 東/{name}"))
        }

        fn database(&self) -> rusqlite::Connection {
            rusqlite::Connection::open(self.path("databases/state_5.sqlite")).unwrap()
        }

        pub fn env(&self) -> impl Fn(&str) -> Option<std::ffi::OsString> + use<> {
            env(&[
                ("CODEX_HOME", &self.path("codex č 東")),
                ("CODEX_SQLITE_HOME", &self.path("databases")),
                ("CLAUDE_CONFIG_DIR", &self.home("")),
                (TEMP_VAR, &self.path("tmp")),
            ])
        }

        pub fn collect(&self) -> [ProviderData; 2] {
            collect(&self.env(), none)
        }

        /// A session in the files and in the database. `relation` is empty, or what it is `of`
        /// another session.
        pub fn codex(&self, id: &str, archived: bool, relation: &str, of: &str) {
            let folder = if archived {
                "archived_sessions"
            } else {
                "sessions/2026/12/13"
            };
            let name = format!("codex č 東/{folder}/rollout-2026-12-13T12-00-00-{id}.jsonl");
            // The project folder does not exist.
            let cwd = self.path("gone");
            let mut payload = serde_json::json!({"id": id, "cwd": cwd});
            match relation {
                "review" | "guardian" | "compact" | "thread_spawn" => {
                    payload["parent_thread_id"] = of.into();
                    let kind = match relation {
                        "guardian" => serde_json::json!({"other":"guardian"}),
                        "thread_spawn" => {
                            serde_json::json!({"thread_spawn":{"parent_thread_id":of}})
                        }
                        _ => relation.into(),
                    };
                    payload["source"] = serde_json::json!({"subagent":kind});
                }
                "subagent" => payload["parent_thread_id"] = of.into(),
                "side chat" | "fork" => payload["forked_from_id"] = of.into(),
                "forked subagent" => {
                    payload["parent_thread_id"] = of.into();
                    payload["forked_from_id"] = of.into();
                }
                _ => {}
            }
            let attached = (relation == "side chat").then_some(of);
            payload["attached_thread"] = attached.is_some().into();
            let row = serde_json::json!({"type": "session_meta", "payload": payload});
            write(&self.path(&name), &format!("{row}\n"));
            let database = self.database();
            database
                .execute(
                    "INSERT INTO threads VALUES (?1, ?2, ?3, ?4, ?5)",
                    (
                        id,
                        self.path(&name).to_str(),
                        cwd.to_str(),
                        archived,
                        attached,
                    ),
                )
                .unwrap();
            if relation.ends_with("subagent") {
                database
                    .execute("INSERT INTO thread_spawn_edges VALUES (?1, ?2)", [of, id])
                    .unwrap();
            }
        }

        /// The file of a session that is not archived.
        pub fn rollout(&self, id: &str) -> PathBuf {
            let name = format!("rollout-2026-12-13T12-00-00-{id}.jsonl");
            self.path("codex č 東/sessions/2026/12/13").join(name)
        }

        pub fn claude(&self, project: &str, id: &str) {
            let row = serde_json::json!(
                {"type": "user", "sessionId": id, "cwd": self.path(project)}
            );
            let path = self.home(&format!("projects/p/{id}.jsonl"));
            write(&path, &format!("{row}\n"));
        }

        /// The account file and every project entry contain a synthetic secret.
        pub fn settings(&self, projects: &[&str]) {
            let entry = serde_json::json!({"mcpServers": {"x": {"env": {"TOKEN": "SECRET"}}}});
            let entries = projects
                .iter()
                .map(|path| (path.to_string(), entry.clone()));
            let entries: serde_json::Map<_, _> = entries.collect();
            let settings = serde_json::json!({"userID": "SECRET", "projects": entries});
            write(&self.home(".claude.json"), &settings.to_string());
        }

        /// A with a subagent and data in every place, and B in the same project.
        pub fn claude_project(&self) {
            let project = self.path("my app");
            fs::create_dir_all(&project).unwrap();
            self.settings(&[&settings_path(project.to_str().unwrap())]);
            self.claude("my app", A);
            self.claude("my app", B);
            let agent = serde_json::json!({"type": "user", "sessionId": A, "agentId": "a1"});
            write(
                &self.home(&format!("projects/p/{A}/subagents/agent-a1.jsonl")),
                &format!("{agent}\n"),
            );
            write(&self.home(&format!("tasks/{A}/1.json")), "12345");
            write(&self.home(&format!("debug/{A}.txt")), "12345");
            write(
                &self.path(&format!("tmp/{}/2fee/{A}/x.output", temp_name())),
                "12345",
            );
            write(&self.home("projects/p/memory/MEMORY.md"), "12345");
            fs::create_dir_all(self.home(&format!("session-env/{A}"))).unwrap();
        }

        /// "my app" with a settings entry and memory, but without sessions.
        pub fn bare_project(&self) {
            let project = self.path("my app");
            fs::create_dir_all(&project).unwrap();
            self.settings(&[&settings_path(project.to_str().unwrap())]);
            write(&self.bare_folder().join("memory/MEMORY.md"), "12345");
        }

        /// The data folder of `bare_project`.
        pub fn bare_folder(&self) -> PathBuf {
            self.home("projects")
                .join(folder_name(&self.path("my app")))
        }

        /// What Claude Code prints for `bare_project`. Without a description, no folder goes.
        pub fn bare_dry_run(&self, folder: Option<&str>, items: &[&str], notes: &str) -> String {
            let project = self.path("my app").display().to_string();
            let folder = folder.map(|description| {
                format!(
                    "  dir:    {}\n           {description}",
                    self.bare_folder().display()
                )
            });
            let entry = format!(
                "  config: projects[\"{}\"]\n           project entry",
                settings_path(&project)
            );
            let prompts = self.home("history.jsonl");
            let prompts = format!("  filter: {}\n           0 prompt(s)", prompts.display());
            let items = items.iter().map(|item| item.to_string());
            let all: Vec<_> = folder
                .into_iter()
                .chain([entry, prompts])
                .chain(items)
                .collect();
            format!(
                "\nPurge plan for {project}:\n\n{}\n\n\nPurging deletes data only on this computer.\n{notes}Dry run: {} item(s) would be deleted.\n",
                all.join("\n"),
                all.len()
            )
        }

        /// What Claude Code prints for `claude_project`, with other items and notes added.
        pub fn dry_run(&self, memory: &str, items: &[&str], notes: &str) -> String {
            let project = self.path("my app").display().to_string();
            let shown = |name: &str| self.home(name).display().to_string();
            let mut all = vec![
                format!(
                    "  dir:    {}\n           tasks",
                    shown(&format!("tasks/{A}"))
                ),
                format!(
                    "  file:    {}\n           log",
                    shown(&format!("debug/{A}.txt"))
                ),
                format!(
                    "  dir:    {}\n           project transcripts (.jsonl){memory}",
                    shown("projects/p")
                ),
                format!(
                    "  config: projects[\"{}\"]\n           project entry",
                    settings_path(&project)
                ),
                format!(
                    "  filter: {}\n           0 prompt(s)",
                    shown("history.jsonl")
                ),
            ];
            all.extend(items.iter().map(|item| item.to_string()));
            format!(
                "\nPurge plan for {project}:\n\n{}\n\n\nPurging deletes data only on this computer.\n{notes}Dry run: {} item(s) would be deleted.\n",
                all.join("\n"),
                all.len()
            )
        }
    }

    pub fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    /// A plan with the tested version and the real check of the disk.
    pub fn tested(data: &ProviderData, request: Request) -> Plan {
        let version = match data.provider {
            Provider::Claude => TESTED_CLAUDE,
            Provider::Codex => TESTED_CODEX,
        };
        plan(data, Some(version[1]), &request, &check_paths)
    }

    fn commands(plan: &Plan) -> Vec<Vec<String>> {
        let methods = plan.operations.iter().map(|operation| &operation.method);
        methods
            .flat_map(|method| match method {
                Method::Run(commands) => commands.clone(),
                Method::Purge { command, .. } => vec![command.clone()],
                Method::DeleteFiles | Method::CleanOrphan => Vec::new(),
                #[cfg(target_os = "linux")]
                Method::PruneStorage | Method::RestrictedMemory | Method::FinishReviewed => {
                    Vec::new()
                }
            })
            .collect()
    }

    /// The IDs in the order of their commands.
    fn targets(plan: &Plan) -> Vec<String> {
        let commands = commands(plan).into_iter();
        commands.map(|mut command| command.pop().unwrap()).collect()
    }

    #[track_caller]
    fn assert_blocked(plan: &Plan, item: &str, reason: &str) {
        let blocked = plan
            .blocked
            .iter()
            .find(|blocked| blocked.subject.to_string() == item);
        let reasons = &blocked.expect("a blocked item").reasons;
        assert!(
            reasons.iter().any(|r| r.detail.contains(reason)),
            "{reason:?} is not in {reasons:?}"
        );
    }

    fn change(data: &mut ProviderData, id: &str, change: impl Fn(&mut Session)) {
        let sessions = data.projects.iter_mut().flat_map(|p| &mut p.sessions);
        sessions.filter(|session| session.id == id).for_each(change);
    }

    #[test]
    fn versions() {
        use Provider::{Claude, Codex};
        let parse = Version::parse;
        assert_eq!(
            parse(Claude, "2.1.355 (Claude Code)\r\n"),
            Some(Version(2, 1, 355))
        );
        assert_eq!(
            parse(Codex, "codex-cli 0.179.0\n"),
            Some(Version(0, 179, 0))
        );
        for unknown in [
            "",
            "0.179.0",
            "codex-cli 0.180.0-alpha.1",
            "codex-cli 1.2",
            "codex-cli 1.2.3.4",
            "codex-cli +1.2.3",
        ] {
            assert_eq!(parse(Codex, unknown), None, "{unknown}");
        }

        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.claude("my app", A);
        let selected = ids(&[A]);
        let [codex, claude] = &fixture.collect();
        for (data, old, tested_versions, new) in [
            (
                codex,
                if cfg!(windows) {
                    Version(0, 178, 9)
                } else {
                    Version(0, 179, 0)
                },
                TESTED_CODEX,
                Version(0, 180, 1),
            ),
            (
                claude,
                if cfg!(windows) {
                    Version(2, 1, 354)
                } else {
                    Version(2, 1, 357)
                },
                TESTED_CLAUDE,
                Version(2, 1, 359),
            ),
        ] {
            let with = |version| plan(data, version, &Request::Delete(&selected), &check_paths);
            assert_blocked(&with(None), A, "unknown");
            assert_blocked(&with(Some(old)), A, "older");
            let newer = with(Some(new));
            assert_eq!(newer.warnings.len(), 1);
            // It needs an extra acknowledgement, and an empty plan cannot be confirmed at all.
            assert!(newer.confirm(&[]).is_none());
            let confirmed = newer.confirm(&[Acknowledgement::NewerVersion]).unwrap();
            assert_eq!(confirmed.operations.len(), 1);
            for version in tested_versions {
                let plan = with(Some(version));
                assert_eq!(plan.warnings, [""; 0], "{version}");
                assert!(plan.confirm(&[]).is_some(), "{version}");
            }
            assert!(tested(data, Request::Delete(&[])).confirm(&[]).is_none());
        }
    }

    #[test]
    fn codex_commands_for_one_and_many_sessions() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, true, "", "");
        // An independent session in the same folder.
        fixture.codex(C, false, "", "");
        let [data, _] = fixture.collect();
        assert_eq!(data.projects[0].folder_missing, Some(true));

        let both = ids(&[A, B, A]);
        let plan = tested(&data, Request::Delete(&both));
        let delete = |id| {
            ids(&[
                "codex",
                "--disable=plugins",
                "--no-daemon",
                "delete",
                "--force",
                id,
            ])
        };
        assert_eq!(commands(&plan), [delete(A), delete(B)]);
        assert_eq!(plan.blocked, []);
        let sessions = data.projects[0].sessions.iter().filter(|s| s.id != C);
        assert_eq!(plan.reclaimed(), sessions.map(Session::size).sum::<u64>());
        assert!(plan.operations[0].shared_changes[0] == SharedEffect::CodexUnusedLocks);
        let leftovers = plan.operations[0]
            .exclusions
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for expected in ["-wal", "desktop"] {
            assert!(leftovers.contains(expected), "{expected}");
        }

        let plan = tested(&data, Request::Archive(&both));
        assert_eq!(
            commands(&plan),
            [ids(&[
                "codex",
                "--disable=plugins",
                "--no-daemon",
                "archive",
                A
            ])]
        );
        assert_eq!(plan.reclaimed(), 0);
        assert_blocked(&plan, B, "already archived");
        let plan = tested(&data, Request::Unarchive(&both));
        assert_eq!(
            commands(&plan),
            [ids(&[
                "codex",
                "--disable=plugins",
                "--no-daemon",
                "unarchive",
                B
            ])]
        );
        assert_blocked(&plan, A, "not archived");

        let gone = fixture.path("gone");
        let plan = tested(&data, Request::DeleteProject(&gone));
        assert_eq!(plan.operations.len(), 3);
        let other = fixture.path("other");
        let plan = tested(&data, Request::DeleteProject(&other));
        assert_blocked(&plan, other.to_str().unwrap(), "not in the list");
        // A name is never passed on, nor an ID that is not listed.
        for unknown in ["a name", D, "--all"] {
            let plan = tested(&data, Request::Delete(&ids(&[unknown])));
            assert_blocked(&plan, unknown, "not in the list");
        }
        let request = Request::Purge {
            project: &gone,
            dry_run: Err("x".into()),
        };
        assert_blocked(
            &tested(&data, request),
            gone.to_str().unwrap(),
            "no command to purge",
        );
    }

    #[test]
    fn related_codex_sessions_are_one_operation() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, false, "subagent", A);
        fixture.codex(C, false, "subagent", B);
        fixture.codex(D, false, "side chat", B);
        fixture.codex(E, false, "side chat", D);
        let [data, _] = fixture.collect();
        for selected in [&[A][..], &[C, E, A, B, D]] {
            let plan = tested(&data, Request::Delete(&ids(selected)));
            assert_eq!(plan.blocked, []);
            assert_eq!(plan.operations.len(), 1);
            assert_eq!(targets(&plan), [E, D, A]);
            let sessions = &plan.operations[0].sessions;
            for role in [Role::SideChat, Role::Subagent] {
                assert_eq!(sessions.iter().filter(|s| s.role == role).count(), 2);
            }
            assert_eq!(plan.operations[0].files.len(), 5);
        }
        // A side chat can go on its own, a subagent cannot.
        let plan = tested(&data, Request::Delete(&ids(&[B, C, D])));
        assert_eq!(targets(&plan), [E, D]);
        assert_blocked(&plan, B, "subagent");
        assert_blocked(&plan, C, "subagent");
    }

    #[test]
    fn only_unselected_forks_block_their_source() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, false, "fork", A);
        let [data, _] = fixture.collect();
        let plan = tested(&data, Request::Delete(&ids(&[A, B])));
        assert_eq!(targets(&plan), [B, A]);
        assert!(plan.blocked.is_empty());
        let plan = tested(&data, Request::Delete(&ids(&[A])));
        assert_blocked(&plan, A, B);
    }

    #[test]
    fn every_copy_must_identify_an_internal_subagent_to_allow_a_missing_edge() {
        // Rollouts are read in filename order. Put the second copy on either side of noon.
        for (hour, spawned) in [(11, true), (13, true), (13, false)] {
            let fixture = Fixture::new();
            fixture.codex(A, false, "", "");
            fixture.codex(B, false, "review", A);
            let first = fixture.rollout(B);
            let second =
                first.with_file_name(format!("rollout-2026-12-13T{hour}-00-00-{B}_{E}.jsonl"));
            let mut row: serde_json::Value =
                serde_json::from_slice(&fs::read(first).unwrap()).unwrap();
            if spawned {
                row["payload"]["source"]["subagent"] =
                    serde_json::json!({"thread_spawn":{"parent_thread_id":A}});
            }
            write(&second, &format!("{row}\n"));
            let [data, _] = fixture.collect();
            let plan = tested(&data, Request::Delete(&ids(&[A])));
            if spawned {
                assert_blocked(&plan, A, "but not in Codex's database");
                assert!(plan.operations.is_empty());
            } else {
                assert_eq!(targets(&plan), [B, A]);
                assert_eq!(plan.operations[0].files.len(), 3);
            }
        }
    }

    #[test]
    fn internal_subagents_have_commands_before_their_spawned_ancestors_disappear() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, false, "subagent", A);
        fixture.codex(C, false, "review", B);
        fixture.codex(D, false, "guardian", A);
        let [data, _] = fixture.collect();
        let plan = tested(&data, Request::Delete(&ids(&[A])));
        assert_eq!(plan.blocked, []);
        assert_eq!(targets(&plan), [C, D, A]);
        let sessions = &plan.operations[0].sessions;
        assert_eq!(sessions.len(), 4);
        assert!(sessions[1..].iter().all(|s| s.role == Role::Subagent));
        assert_blocked(&tested(&data, Request::Delete(&ids(&[C]))), C, "subagent");
        assert_blocked(&tested(&data, Request::Archive(&ids(&[A]))), A, "subagents");
    }

    #[test]
    fn five_internal_pairs_are_planned_with_an_independent_neighbour() {
        for (kind, archived, alongside) in [
            ("review", false, ""),
            ("guardian", false, ""),
            ("review", true, ""),
            ("review", false, "subagent"),
            ("guardian", false, "side chat"),
        ] {
            let fixture = Fixture::new();
            fixture.codex(A, false, "", "");
            fixture.codex(D, false, "", "");
            if !alongside.is_empty() {
                fixture.codex(C, false, alongside, A);
            }
            let parent = if alongside == "subagent" { C } else { A };
            fixture.codex(B, archived, kind, parent);
            let [data, _] = fixture.collect();

            let plan = tested(&data, Request::Delete(&ids(&[A, D])));
            assert!(plan.blocked.is_empty());
            let [owner, neighbour] = plan.operations.as_slice() else {
                panic!("expected independent operations for {A} and {D}");
            };
            assert_eq!(owner.subject, Subject::session(A));
            assert_eq!(neighbour.subject, Subject::session(D));
            let expected = if alongside == "side chat" {
                vec![C, B, A, D]
            } else {
                vec![B, A, D]
            };
            assert_eq!(targets(&plan), expected);
            assert_eq!(neighbour.sessions.len(), 1);
            assert_eq!(neighbour.files[0].file.path, fixture.rollout(D));
            assert_blocked(&tested(&data, Request::Delete(&ids(&[B]))), B, "subagent");

            let older = super::plan(
                &data,
                Some(Version(0, 179, 0)),
                &Request::Delete(&ids(&[A])),
                &check_paths,
            );
            assert!(older.operations.is_empty());
        }
    }

    #[test]
    fn only_known_internal_subagents_can_stand_alone_after_parent_loss() {
        for kind in ["review", "guardian", "compact", "thread_spawn"] {
            let fixture = Fixture::new();
            fixture.codex(B, false, kind, A);
            let [data, _] = fixture.collect();
            let plan = tested(&data, Request::Delete(&ids(&[B])));
            if matches!(kind, "review" | "guardian") {
                assert_eq!(targets(&plan), [B]);
                assert!(!Graph::new(&data).is_subagent(B));
                assert_blocked(&tested(&data, Request::Archive(&ids(&[B]))), B, "subagent");
            } else {
                assert_blocked(&plan, B, "database");
            }
        }
    }

    #[test]
    fn internal_subagents_still_require_closed_sessions_and_consistent_parents() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, false, "guardian", A);
        let [mut data, _] = fixture.collect();
        let selected = ids(&[A]);
        let request = Request::Delete(&selected);
        let newer = plan(&data, Some(Version(0, 181, 0)), &request, &check_paths);
        assert_blocked(&newer, A, "0.180.0");
        change(&mut data, B, |s| s.state = RunState::Alive);
        assert_blocked(&tested(&data, request), A, "open");
        let [mut data, _] = fixture.collect();
        data.codex_state.links.push(SubagentLink {
            parent_id: C.into(),
            child_id: B.into(),
        });
        assert_blocked(&tested(&data, Request::Delete(&selected)), A, "database");

        // Either the parent's row or its rollout alone still prevents independent deletion.
        for file_only in [true, false] {
            let [mut data, _] = fixture.collect();
            if file_only {
                data.codex_state.threads.retain(|t| t.id != A);
            } else {
                change(&mut data, A, |s| s.files.clear());
            }
            assert_blocked(&tested(&data, Request::Delete(&ids(&[B]))), B, "subagent");
        }
    }

    #[test]
    fn a_forked_subagent_goes_with_its_parent() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, false, "forked subagent", A);
        let delete = |id| {
            let [data, _] = fixture.collect();
            tested(&data, Request::Delete(&ids(&[id])))
        };
        let plan = delete(A);
        assert_eq!(plan.blocked, []);
        assert_eq!(targets(&plan), [A]);
        assert_eq!(plan.operations[0].sessions.len(), 2);
        assert_blocked(&delete(B), B, "subagent");

        // A fork of the subagent, and one of the parent by a subagent of another session.
        fixture.codex(C, false, "fork", B);
        assert_blocked(&delete(A), A, &format!("{B}: {C} is a fork"));
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(D, false, "", "");
        fixture.codex(B, false, "forked subagent", A);
        let [mut data, _] = fixture.collect();
        for links in [&mut data.links, &mut data.codex_state.links] {
            links[0].parent_id = D.into();
        }
        let plan = tested(&data, Request::Delete(&ids(&[A])));
        assert_blocked(&plan, A, &format!("{B} is a fork"));
    }

    #[test]
    fn both_codex_sources_must_agree() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, false, "subagent", A);
        fixture.codex(C, false, "side chat", A);
        fixture.codex(D, false, "", "");
        fn thread<'a>(data: &'a mut ProviderData, id: &str) -> &'a mut codex::Thread {
            let mut threads = data.codex_state.threads.iter_mut();
            threads.find(|thread| thread.id == id).unwrap()
        }
        type Change = fn(&mut ProviderData);
        let changes: [(&str, Change); 12] = [
            (B, |data| data.codex_state.links.clear()),
            (B, |data| data.links.clear()),
            (C, |data| data.side_chats.clear()),
            (C, |data| thread(data, C).attached_to = None),
            (C, |data| thread(data, C).attached_to = Some(D.into())),
            ("is archived", |data| thread(data, B).archived = true),
            ("does not list", |data| {
                data.codex_state.threads.retain(|t| t.id != B)
            }),
            ("more than once", |data| {
                let copy = thread(data, A).clone();
                data.codex_state.threads.push(copy);
            }),
            (B, |data| data.projects[0].sessions.retain(|s| s.id != B)),
            ("file is missing", |data| {
                change(data, B, |s| s.files.clear())
            }),
            ("damaged", |data| {
                change(data, C, |s| s.blocked.push("damaged".into()))
            }),
            // A loop.
            ("unclear", |data| {
                let link = SubagentLink {
                    parent_id: B.into(),
                    child_id: A.into(),
                };
                data.links.push(link.clone());
                data.codex_state.links.push(link);
            }),
        ];
        let [data, _] = fixture.collect();
        assert_eq!(tested(&data, Request::Delete(&ids(&[A, B]))).blocked, []);
        for (reason, change) in changes {
            let [mut data, _] = fixture.collect();
            change(&mut data);
            let plan = tested(&data, Request::Delete(&ids(&[A])));
            assert!(plan.operations.is_empty(), "{reason}");
            assert_blocked(&plan, A, reason);
        }
        // Nothing that was selected disappears from the plan.
        let [mut data, _] = fixture.collect();
        data.codex_state.links.clear();
        let plan = tested(&data, Request::Delete(&ids(&[C, A, B, D])));
        assert_eq!((plan.operations.len(), plan.blocked.len()), (1, 3));
        assert_blocked(&plan, C, "goes with");
        // C is a side chat of A and also a subagent of D, in both sources.
        let [mut data, _] = fixture.collect();
        let link = SubagentLink {
            parent_id: D.into(),
            child_id: C.into(),
        };
        data.links.push(link.clone());
        data.codex_state.links.push(link);
        let plan = tested(&data, Request::Delete(&ids(&[A, D])));
        assert!(plan.operations.is_empty());
        for (id, other) in [(A, D), (D, A)] {
            assert_blocked(&plan, id, &format!("{C}: its relation to {other}"));
        }
        // Archiving was tested only for a session on its own.
        let [data, _] = fixture.collect();
        let plan = tested(&data, Request::Archive(&ids(&[A, D])));
        assert_eq!(targets(&plan), [D]);
        assert_blocked(&plan, A, "not tested");
    }

    #[test]
    fn open_or_unclear_sessions_are_blocked_with_their_relatives() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, false, "subagent", A);
        fixture.codex(C, false, "", "");
        for (state, reason) in [
            (RunState::Alive, "it is open"),
            (RunState::Unknown, "not certain"),
        ] {
            for id in [A, B] {
                let [mut data, _] = fixture.collect();
                change(&mut data, id, |session| session.state = state);
                let plan = tested(&data, Request::Delete(&ids(&[A, C])));
                assert_eq!(targets(&plan), [C]);
                assert_blocked(&plan, A, reason);
            }
        }
    }

    #[test]
    fn a_codex_session_without_its_file_can_go_and_a_damaged_one_cannot() {
        let fixture = Fixture::new();
        for id in [A, B] {
            fixture.codex(id, false, "", "");
        }
        fs::remove_file(fixture.rollout(A)).unwrap();
        fs::write(fixture.rollout(B), "not json\n").unwrap();
        let [data, _] = fixture.collect();
        let plan = tested(&data, Request::Delete(&ids(&[A, B])));
        assert_eq!(targets(&plan), [A]);
        assert_eq!(plan.reclaimed(), 0);
        assert_blocked(&plan, B, "cannot be read");
        let plan = tested(&data, Request::Archive(&ids(&[A])));
        assert_blocked(&plan, A, "file is missing");
        let [mut data, _] = fixture.collect();
        change(&mut data, A, |session| session.archived = true);
        data.codex_state
            .threads
            .iter_mut()
            .for_each(|t| t.archived = true);
        let plan = tested(&data, Request::Unarchive(&ids(&[A])));
        assert_blocked(&plan, A, "file is missing");

        // With a subagent or a side chat, even deleting is not proven.
        for relation in ["subagent", "side chat"] {
            let fixture = Fixture::new();
            fixture.codex(A, false, "", "");
            fixture.codex(B, false, relation, A);
            fs::remove_file(fixture.rollout(A)).unwrap();
            let [data, _] = fixture.collect();
            let plan = tested(&data, Request::Delete(&ids(&[A])));
            assert_blocked(&plan, A, "file is missing");
        }
    }

    #[test]
    fn the_database_must_name_one_of_the_session_files() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        let file = fixture.rollout(A);
        let blocked = |rollout_path: PathBuf| {
            let [mut data, _] = fixture.collect();
            data.codex_state.threads[0].rollout_path = rollout_path;
            let plan = tested(&data, Request::Delete(&ids(&[A])));
            if !plan.blocked.is_empty() {
                assert_blocked(&plan, A, "another session file");
            }
            !plan.blocked.is_empty()
        };
        assert!(!blocked(file.clone()));
        assert!(blocked(fixture.path("other.jsonl")));
        assert!(blocked(file.file_name().unwrap().into()));
        #[cfg(windows)]
        assert!(!blocked(format!(r"\\?\{}", file.display()).into()));

        // Codex keeps the first name after it compresses the file.
        let row = fs::read(&file).unwrap();
        let mut packed = file.clone().into_os_string();
        packed.push(".zst");
        fs::write(packed, zstd::encode_all(&row[..], 1).unwrap()).unwrap();
        fs::remove_file(&file).unwrap();
        assert!(!blocked(file));
    }

    #[test]
    fn a_relative_in_another_project_is_shown() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, false, "subagent", A);
        let [mut data, _] = fixture.collect();
        let selected = ids(&[A]);
        assert!(
            tested(&data, Request::Delete(&selected))
                .warnings
                .is_empty()
        );
        let other = fixture.path("other");
        change(&mut data, B, |session| session.cwd = Some(other.clone()));
        let plan = tested(&data, Request::Delete(&selected));
        assert_eq!(plan.operations[0].sessions[1].project, Some(other.clone()));
        assert_eq!(plan.warnings.len(), 1);
        assert!(
            plan.warnings[0].contains(B) && plan.warnings[0].ends_with(other.to_str().unwrap())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unreadable_temp_folder_blocks_claude_deletion() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let [_, mut data] = fixture.collect();
        let temp = data
            .roots
            .iter_mut()
            .find(|r| r.kind == RootKind::ClaudeTemp)
            .unwrap();
        temp.state = crate::model::RootState::Unreadable(fixture.path("temp"));
        let plan = tested(&data, Request::Delete(&ids(&[A])));
        assert!(plan.operations.is_empty());
        assert!(
            plan.blocked[0]
                .reasons
                .iter()
                .any(|s| s.detail.contains("temp folder"))
        );
    }

    #[test]
    fn claude_sessions_are_an_exact_list_of_files() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let copy = format!("projects/p/{A}.jsonl.superseded-1");
        for unproven in [&copy, &format!("uploads/{A}/a.png")] {
            write(&fixture.home(unproven), "12345");
        }
        let [_, data] = fixture.collect();
        let child = format!("{A}/a1");
        let plan = tested(&data, Request::Delete(&ids(&[&child, A])));
        assert_eq!(plan.blocked, []);
        assert_eq!(plan.operations.len(), 1);
        let operation = &plan.operations[0];
        assert_eq!(operation.method, Method::DeleteFiles);
        assert_eq!(operation.sessions.len(), 2);

        let mut files: Vec<_> = operation
            .files
            .iter()
            .map(|f| f.file.path.clone())
            .collect();
        assert_eq!(
            files.pop(),
            Some(fixture.home(&format!("projects/p/{A}.jsonl")))
        );
        files.sort();
        let mut expected = [
            fixture.home(&format!("projects/p/{A}/subagents/agent-a1.jsonl")),
            fixture.home(&format!("tasks/{A}/1.json")),
            fixture.home(&format!("debug/{A}.txt")),
            fixture.path(&format!("tmp/{}/2fee/{A}/x.output", temp_name())),
        ];
        expected.sort();
        assert_eq!(files, expected);
        assert_eq!(operation.folders.len(), 5);
        for (at, folder) in operation.folders.iter().enumerate() {
            let later = &operation.folders[at + 1..];
            assert!(!later.iter().any(|f| f.path.starts_with(&folder.path)));
        }
        for kept in [copy.as_str(), &format!("uploads/{A}"), "projects/p/memory"] {
            let path = fixture.home(kept);
            assert!(operation.kept.iter().any(|k| k.path == path), "{kept}");
        }
        for stays in [
            "keeps its own copy",
            "plans",
            "usage-data",
            "child-logs",
            "feedback-bundles",
        ] {
            assert!(
                operation
                    .exclusions
                    .iter()
                    .any(|l| l.to_string().contains(stays)),
                "{stays}"
            );
        }

        // The whole project: the same rule for each session, and the memory stays.
        let project = fixture.path("my app");
        let plan = tested(&data, Request::DeleteProject(&project));
        assert_eq!((plan.operations.len(), plan.blocked.len()), (2, 0));
        let memory = fixture.home("projects/p/memory");
        let mut files = plan.operations.iter().flat_map(|o| &o.files);
        assert!(!files.any(|f| f.file.path.starts_with(&memory)));

        let plan = tested(&data, Request::Delete(&ids(&[&child])));
        assert_blocked(&plan, &child, "subagent");
        let plan = tested(&data, Request::Archive(&ids(&[A])));
        assert_blocked(&plan, A, "no command");
        write(
            &fixture.home(&format!("projects/p/{B}.jsonl")),
            "not json\n",
        );
        let [_, data] = fixture.collect();
        let plan = tested(&data, Request::Delete(&ids(&[A, B])));
        assert_eq!(plan.operations.len(), 1);
        assert_blocked(&plan, B, "unknown format");
    }

    #[test]
    fn files_in_unproven_places_block_the_session() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let [_, mut data] = fixture.collect();
        let selected = ids(&[A]);
        for place in [
            format!("home č 東/uploads/{A}/a.png"),
            format!("home č 東/projects/p/{B}.jsonl"),
            format!("home č 東/session-env/{A}/hook.sh"),
            format!("home č 東/tasks/{A}/../{B}/1.json"),
            format!("home č 東/tasks/{A}/.git/HEAD"),
            format!("home č 東/tasks/{A}/x:stream"),
            format!("home č 東/tasks/{A}/x "),
            format!("tasks/{A}/1.json"),
            "home č 東/settings.json".into(),
        ] {
            let file = OwnedFile {
                path: fixture.path(&place),
                size: 1,
                modified: None,
            };
            change(&mut data, A, |session| session.files.push(file.clone()));
            // The path alone is enough, without the check of the disk.
            let request = Request::Delete(&selected);
            let plan = plan(&data, Some(TESTED_CLAUDE[1]), &request, &|_, _| Ok(()));
            assert_blocked(&plan, A, "not in a known place");
            change(&mut data, A, |session| drop(session.files.pop()));
        }
        assert_eq!(tested(&data, Request::Delete(&selected)).blocked, []);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn changes_after_planning_are_found() {
        use crate::store::tests::junction;
        type Change = fn(&Fixture);
        let changes: [(&str, Change); 6] = [
            // The folder becomes a junction to an equal one.
            ("links are not followed", |fixture| {
                let folder = fixture.home(&format!("tasks/{A}"));
                fs::rename(&folder, fixture.path("moved")).unwrap();
                junction(&folder, &fixture.path("moved"));
            }),
            ("links are not followed", |fixture| {
                fs::rename(fixture.home("tasks"), fixture.path("moved")).unwrap();
                junction(&fixture.home("tasks"), &fixture.path("moved"));
            }),
            ("not in the plan", |fixture| {
                fs::create_dir(fixture.path("outside")).unwrap();
                let link = fixture.home(&format!("tasks/{A}/link"));
                junction(&link, &fixture.path("outside"));
            }),
            ("not in the plan", |fixture| {
                write(&fixture.home(&format!("session-env/{A}/hook.sh")), "");
            }),
            ("has changed", |fixture| {
                write(&fixture.home(&format!("tasks/{A}/1.json")), "123456");
            }),
            ("1.json", |fixture| {
                fs::remove_file(fixture.home(&format!("tasks/{A}/1.json"))).unwrap();
            }),
        ];
        for (reason, change) in changes {
            let fixture = Fixture::new();
            fixture.claude_project();
            let [_, data] = fixture.collect();
            let plan = tested(&data, Request::Delete(&ids(&[A])));
            let operation = &plan.operations[0];
            check_paths(&operation.files, &operation.folders).unwrap();
            change(&fixture);
            let error = check_paths(&operation.files, &operation.folders).unwrap_err();
            assert!(error.contains(reason), "{error}");
            // A plan from the old inventory is refused too.
            assert_blocked(&tested(&data, Request::Delete(&ids(&[A]))), A, reason);
        }
    }

    #[test]
    fn a_blocked_plan_says_that_node_may_be_claude_code() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let [_, data] = collect(&fixture.env(), claude_in_node);
        let plan = tested(&data, Request::Delete(&ids(&[A])));
        assert!(plan.operations.is_empty());
        assert_blocked(&plan, A, "Node.js or Bun");
        let [_, data] = fixture.collect();
        assert_eq!(tested(&data, Request::Delete(&ids(&[A]))).blocked, []);
    }

    #[test]
    fn a_blocked_plan_names_the_cause_once_and_no_command_line() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.codex(B, false, "subagent", A);
        fixture.claude_project();
        let [codex, claude] = &collect(&fixture.env(), with_a_secret);
        let plan = tested(codex, Request::Delete(&ids(&[A])));
        assert!(plan.operations.is_empty());
        assert_blocked(
            &plan,
            A,
            "not certain that it is closed: a Codex background server is running (process 106)",
        );
        let shown = format!("{:?}", plan.blocked);
        // The terminal shows which session it has open, and the subagent has no reason of its own.
        assert!(
            !shown.contains("(process 107)") && !shown.contains(B),
            "{shown}"
        );

        let plan = tested(claude, Request::Delete(&ids(&[A, B])));
        assert!(plan.operations.is_empty());
        assert_eq!(plan.blocked[0].reasons, plan.blocked[1].reasons);
        let project = &fixture.path("my app");
        let dry_run = DryRun::parse(&fixture.dry_run(" and memory/", &[], ""), "");
        let purge = tested(claude, Request::Purge { project, dry_run });
        assert!(purge.operations.is_empty());
        let reasons = &purge.blocked[0].reasons;
        assert_eq!(reasons.len(), plan.blocked[0].reasons.len());
        assert!(
            reasons.iter().all(|r| r.detail.starts_with("2 sessions: ")),
            "{reasons:?}"
        );
        assert!(reasons[0].detail.contains(A) && reasons[0].detail.contains(B));
        for plan in [plan, purge] {
            assert!(!format!("{plan:?}").contains("SECRET"));
        }
    }

    #[test]
    fn purge_follows_its_dry_run() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let project = fixture.path("my app");
        let path = project.to_str().unwrap();
        let [_, data] = fixture.collect();
        let purge = |data: &ProviderData, version, text: &str| {
            let request = Request::Purge {
                project: &project,
                dry_run: DryRun::parse(text, ""),
            };
            plan(data, Some(version), &request, &check_paths)
        };
        let good = fixture.dry_run(" and memory/", &[], "");
        let plan = purge(&data, TESTED_CLAUDE[1], &good);
        assert_eq!(plan.blocked, []);
        assert_eq!(commands(&plan), [ids(&["claude", "purge", path, "--yes"])]);
        let operation = &plan.operations[0];
        assert_eq!(operation.sessions.len(), 3);
        // With the memory.
        assert_eq!(operation.files.len(), 6);
        assert_eq!(operation.shared_changes.len(), 2);
        assert!(matches!(operation.memory, MemoryEffect::Remove(_)));
        let files: u64 = operation.files.iter().map(|f| f.file.size).sum();
        #[cfg(target_os = "linux")]
        let files = files
            + operation
                .claude_cleanup
                .iter()
                .map(crate::claude::cleanup::Leaf::size)
                .sum::<u64>();
        assert_eq!(plan.reclaimed(), files);
        // The dry run does not mention these.
        for stays in [
            "deleted-transcripts",
            "two empty files per session",
            "pasted text, plans and shell snapshots can stay",
            "usage-data",
            "child-logs",
            "feedback-bundles",
            "connector-downloads",
        ] {
            assert!(
                operation
                    .exclusions
                    .iter()
                    .any(|l| l.to_string().contains(stays)),
                "{stays}"
            );
        }
        #[cfg(target_os = "linux")]
        for suffix in ["x.output", A] {
            assert!(
                operation
                    .claude_cleanup
                    .iter()
                    .any(|leaf| leaf.path.ends_with(suffix))
            );
        }
        #[cfg(windows)]
        for suffix in ["x.output", "session-env"] {
            assert!(
                operation
                    .exclusions
                    .iter()
                    .any(|item| item.to_string().contains(suffix))
            );
        }
        assert!(plan.confirm(&[]).is_none());
        assert!(plan.confirm(&[Acknowledgement::ProjectPurge]).is_some());
        assert_blocked(
            &purge(&data, Version(2, 1, 352), &good),
            path,
            "similar path",
        );

        let shown = |name: &str| fixture.home(name).display().to_string();
        let blocked = |text: &str, reason: &str| {
            let plan = purge(&data, TESTED_CLAUDE[1], text);
            assert!(
                plan.operations
                    .iter()
                    .all(|o| !matches!(o.method, Method::Purge { .. })),
                "{reason}"
            );
            assert_blocked(&plan, path, reason);
        };
        for item in [
            "  config: mcpServers".into(),
            format!("  dir:    {}", shown(&format!("tasks/{C}"))),
            format!("  dir:    {}", shown("projects/other")),
            format!("  dir:    {}", shown("projects")),
            format!("  file:    {}", shown("settings.json")),
            format!("  filter: {}", shown("other.jsonl")),
            format!("  dir:    {}", shown(&format!("tasks/{A}"))),
        ] {
            let text = fixture.dry_run(" and memory/", &[&item], "");
            blocked(&text, "unexpected item");
        }
        // The main repository of a worktree.
        let item = "  config: projects[\"D:/other\"]";
        let text = fixture.dry_run(" and memory/", &[item], "");
        blocked(&text, "also remove the settings entry of D:/other");
        let elsewhere = " and memory/; any memory kept elsewhere stays";
        blocked(&fixture.dry_run(elsewhere, &[], ""), "purge that one first");
        // The same project with another drive letter. A third entry of the same spelling is not
        // that.
        let config = |path: &str| format!("  config: projects[\"{path}\"]");
        let known = settings_path(path);
        #[cfg(windows)]
        {
            let spelled = known.replacen(|c: char| c.is_ascii_alphabetic(), "?", 1);
            let drive = known.chars().next().unwrap();
            let drive = if drive.is_ascii_uppercase() {
                drive.to_ascii_lowercase()
            } else {
                drive.to_ascii_uppercase()
            };
            let spelled = spelled.replacen('?', &drive.to_string(), 1);
            let text = fixture.dry_run(" and memory/", &[&config(&spelled)], "");
            let both = format!("two spellings of its path ({known} and {spelled})");
            blocked(&text, &both);
        }
        #[cfg(not(windows))]
        {
            #[cfg(target_os = "linux")]
            for suffix in ["/", "//", "/."] {
                let text = good.replace(&config(&known), &config(&format!("{known}{suffix}")));
                let result = purge(&data, TESTED_CLAUDE[1], &text);
                assert_eq!(result.blocked.is_empty(), suffix == "/", "{result:?}");
            }
            let other = known.replace("my app", "My app");
            let text = fixture.dry_run(" and memory/", &[&config(&other)], "");
            blocked(&text, &format!("also remove the settings entry of {other}"));
        }
        let text = fixture.dry_run(" and memory/", &[&config(&known)], "");
        blocked(&text, "unexpected item");
        blocked(&fixture.dry_run("", &["  link:   x"], ""), "unknown item");
        blocked(&fixture.dry_run(" and more", &[], ""), "unexpected item");
        blocked(&good.replace("my app:", "my-app:"), "another project");
        blocked(&good.replace("Dry run: 5", "Dry run: 6"), "unknown form");
        blocked(&format!("Warning\n{good}"), "unknown form");
        blocked("", "unknown form");
        let similar = "Sessions stay for a folder with a similar name: D:\\my-app\n";
        blocked(&fixture.dry_run("", &[], similar), "disagree");
        let transcripts = format!(
            "  dir:    {}\n           project transcripts (.jsonl) and memory/\n",
            shown("projects/p")
        );
        let without = good.replace(&transcripts, "");
        blocked(
            &without.replace("Dry run: 5", "Dry run: 4"),
            "does not list the session",
        );

        // Any session that is not proven to be closed, also a subagent.
        for id in [A.to_string(), B.into(), format!("{A}/a1")] {
            let [_, mut data] = fixture.collect();
            change(&mut data, &id, |session| session.state = RunState::Unknown);
            assert_blocked(&purge(&data, TESTED_CLAUDE[1], &good), path, "not certain");
        }
        // Something in the project's folder that KLeaner cannot explain.
        write(&fixture.home("projects/p/notes.txt"), "x");
        let [_, data] = fixture.collect();
        assert_blocked(&purge(&data, TESTED_CLAUDE[1], &good), path, "not known");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn settings_and_session_paths_are_checked_before_reporting_missing_folders() {
        let fixture = Fixture::new();
        let link = fixture.path("link");
        std::os::unix::fs::symlink(fixture.path("gone"), &link).unwrap();
        fixture.claude("link/session", A);
        let missing = fixture.path("gone");
        let redirected = link.join("other");
        fixture.settings(&[
            missing.to_str().unwrap(),
            redirected.to_str().unwrap(),
            "/proc/kleaner-missing",
        ]);
        let [_, data] = fixture.collect();
        assert_eq!(data.projects[0].folder_missing, None);
        assert_eq!(data.without_sessions.len(), 3);
        for project in data.without_sessions {
            let expected = (project.path.as_ref() == Some(&missing)).then_some(true);
            assert_eq!(project.folder_missing, expected);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_project_paths_keep_case_and_literal_backslashes() {
        let fixture = Fixture::new();
        let paths = ["App", "app", r"app\sub", "app/sub"].map(|name| fixture.path(name));
        let entries = paths.each_ref().map(|path| path.to_str().unwrap());
        fixture.settings(&[
            entries[0], entries[1], entries[2], entries[3], "relative", "D:/app",
        ]);
        let [_, data] = fixture.collect();
        assert_eq!(data.without_sessions.len(), paths.len());
        for path in paths {
            assert_eq!(purge_path(&path).as_os_str(), path.as_os_str());
            assert!(
                data.without_sessions
                    .iter()
                    .any(|p| p.path.as_ref() == Some(&path))
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn purge_distinguishes_case_but_blocks_possible_shared_memory() {
        let fixture = Fixture::new();
        fixture.bare_project();
        let project = fixture.path("my app");
        let item = project.to_str().unwrap();
        let shown = |name: &str| fixture.path(name).display().to_string();
        let purge = |data: &ProviderData| {
            let dry_run = DryRun::parse(&fixture.bare_dry_run(Some(ALL), &[], ""), "");
            tested(
                data,
                Request::Purge {
                    project: &project,
                    dry_run,
                },
            )
        };
        fixture.settings(&[
            item,
            &shown("My app"),
            &shown(r"my app\sub"),
            &shown("My app/sub"),
        ]);
        let [_, mut data] = fixture.collect();
        let alternate = fixture
            .bare_folder()
            .with_file_name(folder_name(&fixture.path("My app")));
        assert_eq!(data.case_sensitive_projects, !alternate.exists());
        data.case_sensitive_projects = true;
        let plan = purge(&data);
        assert_eq!(plan.blocked, []);
        assert_eq!(plan.warnings.len(), 1);
        data.case_sensitive_projects = false;
        blocked_by(&purge(&data), item, "My app shares");

        // Claude encodes spaces, hyphens and literal backslashes alike.
        for other in ["my-app", r"my\app"] {
            fixture.settings(&[item, &shown(other)]);
            let [_, data] = fixture.collect();
            blocked_by(&purge(&data), item, &format!("{other} shares"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn purge_paths_have_one_form() {
        for (path, expected) in [
            ("d:/x/My app", r"D:\x\My app"),
            (r"D:\x", r"D:\x"),
            (r"\\server\x", r"\\server\x"),
        ] {
            // Not as paths, because `d:` and `D:` are equal then.
            assert_eq!(purge_path(Path::new(path)).as_os_str(), expected);
        }
    }

    #[test]
    fn other_projects_can_block_a_purge_or_are_named_in_its_plan() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let project = fixture.path("my app");
        let item = project.to_str().unwrap();
        let shown = |name: &str| fixture.path(name).display().to_string();
        let purge = |data: &ProviderData, memory: &str| {
            let dry_run = DryRun::parse(&fixture.dry_run(memory, &[], ""), "");
            let project = &project;
            tested(data, Request::Purge { project, dry_run })
        };
        let gone = " and memory/";
        let [_, mut data] = fixture.collect();
        let plan = purge(&data, gone);
        assert_eq!(plan.acknowledgements, [Acknowledgement::ProjectPurge]);
        assert_eq!(plan.warnings.len(), 1);
        let operation = &plan.operations[0];
        let memory = fixture.home("projects/p/memory");
        assert_eq!(operation.memory, MemoryEffect::Remove(memory));
        let prompts = operation.shared_changes[1].to_string();
        assert!(prompts.contains("0 prompt(s)"));

        // What blocks every session blocks the project once.
        data.blocked = vec!["reason".into(), "reason".into()];
        assert_eq!(purge(&data, gone).blocked[0].reasons[0].detail, "reason");
        let [_, data] = collect(&fixture.env(), claude_in_node);
        assert!(!data.blocked.is_empty());

        // A similar name matters only if the memory goes, a longer one never.
        let similar = if cfg!(windows) { "MY-APP" } else { "my_app" };
        fixture.settings(&[
            &settings_path(item),
            &shown(similar),
            &shown("my app 2"),
            &shown("my"),
        ]);
        let [_, data] = fixture.collect();
        assert_blocked(&purge(&data, gone), item, &format!("{similar} shares"));
        assert_eq!(purge(&data, "").blocked, []);
        assert_eq!(purge(&data, "").warnings.len(), 1);

        // A project below it, once for both spellings, and then with a session.
        let below = shown("my app/sub");
        let second = if cfg!(windows) {
            settings_path(&below)
        } else {
            format!("{below}/")
        };
        fixture.settings(&[&settings_path(item), &below, &second]);
        let [_, data] = fixture.collect();
        fs::create_dir_all(project.join(".git/worktrees/fixture")).unwrap();
        let plan = purge(&data, gone);
        assert_eq!(plan.operations.len(), 1, "{plan:?}");
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.ends_with("the prompts typed there are removed too"))
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("listed memory files"))
        );
        fixture.claude("my app/sub", C);
        let [_, data] = fixture.collect();
        let reason = format!("{below} is below this folder and has sessions");
        assert_blocked(&purge(&data, ""), item, &reason);
    }

    #[cfg(windows)]
    #[test]
    fn a_purge_says_what_it_cannot_check() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let project = &fixture.path("my app");
        let purge = |data: &ProviderData, memory: &str| {
            let dry_run = DryRun::parse(&fixture.dry_run(memory, &[], ""), "");
            tested(data, Request::Purge { project, dry_run })
        };
        write(&fixture.home(".claude.json"), "{\"projects\": SECRET");
        let [_, data] = fixture.collect();
        let plan = purge(&data, "");
        assert!(plan.operations.is_empty());
        assert!(
            explain_blocks(&plan.blocked[0].reasons)
                .contains("settings entry could not be checked")
        );
        assert!(!format!("{plan:?}").contains("SECRET"));

        fixture.settings(&[&settings_path(project.to_str().unwrap())]);
        fs::remove_dir(project).unwrap();
        let [_, data] = fixture.collect();
        let plan = purge(&data, " and memory/");
        assert_eq!(plan.operations.len(), 1, "{plan:?}");
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.contains("listed memory files"))
        );
    }

    const ALL: &str = "project transcripts (.jsonl) and memory/";
    const TRANSCRIPTS: &str = "project transcripts (.jsonl)";

    #[test]
    fn a_bare_project_can_purge_history_without_a_surviving_owner() {
        let fixture = Fixture::new();
        fixture.bare_project();
        let project = fixture.path("my app");
        write(
            &fixture.home("history.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"project":project,"display":"no ID","timestamp":1}),
                serde_json::json!({"project":project,"display":"old ID","timestamp":1,"sessionId":C}),
            ),
        );
        let [_, data] = fixture.collect();
        let output = fixture
            .bare_dry_run(Some(ALL), &[], "")
            .replace("0 prompt(s)", "2 prompt(s)");
        let plan = tested(
            &data,
            Request::Purge {
                project: &project,
                dry_run: DryRun::parse(&output, ""),
            },
        );
        assert!(plan.blocked.is_empty(), "{:?}", plan.blocked);
        assert!(
            plan.operations[0]
                .shared_changes
                .iter()
                .any(|effect| effect.to_string().contains("2 prompt(s)"))
        );
        assert!(!format!("{plan:?}").contains("SECRET"));
    }

    #[test]
    fn a_project_without_sessions_can_be_purged() {
        let fixture = Fixture::new();
        fixture.bare_project();
        let project = &fixture.path("my app");
        let item = project.to_str().unwrap();
        let purge = |data: &ProviderData, folder: Option<&str>, items: &[&str], notes: &str| {
            let dry_run = DryRun::parse(&fixture.bare_dry_run(folder, items, notes), "");
            tested(data, Request::Purge { project, dry_run })
        };
        let [_, data] = fixture.collect();
        assert!(data.projects.is_empty());
        let [found] = data.without_sessions.as_slice() else {
            panic!("one project");
        };
        // On Windows the entry has `/` and the resulting path has `\`.
        assert_eq!(
            found.path.as_deref().unwrap().as_os_str(),
            project.as_os_str()
        );
        assert_eq!(found.folder_missing, Some(false));

        let plan = purge(&data, Some(ALL), &[], "");
        assert_eq!(plan.blocked, []);
        assert_eq!(plan.acknowledgements, [Acknowledgement::ProjectPurge]);
        let operation = &plan.operations[0];
        let folder = fixture.bare_folder();
        let files: Vec<_> = operation
            .files
            .iter()
            .map(|f| f.file.path.clone())
            .collect();
        assert_eq!(files, [folder.join("memory").join("MEMORY.md")]);
        let folders: Vec<_> = operation.folders.iter().map(|f| f.path.clone()).collect();
        assert_eq!(folders, [folder.join("memory"), folder.clone()]);
        assert!(operation.sessions.is_empty());
        assert!(!format!("{data:?}{plan:?}", data = data.entries).contains("SECRET"));

        // Its sessions cannot be deleted, because there are none.
        assert!(
            tested(&data, Request::DeleteProject(project))
                .operations
                .is_empty()
        );

        // What the dry run says must agree with the disk.
        blocked_by(
            &purge(&data, Some(TRANSCRIPTS), &[], ""),
            item,
            "disagree on whether",
        );
        let elsewhere = format!("{ALL}; any memory kept elsewhere stays");
        blocked_by(
            &purge(&data, Some(&elsewhere), &[], ""),
            item,
            "purge that one first",
        );
        let twice = format!("  dir:    {}\n           {ALL}", folder.display());
        blocked_by(
            &purge(&data, Some(ALL), &[&twice], ""),
            item,
            "unexpected item",
        );
        for (kind, place) in [("dir", "projects/other"), ("file", "debug/x.txt")] {
            let more = format!(
                "  {kind}:    {}\n           x",
                fixture.home(place).display()
            );
            let fallback = purge(&data, Some(ALL), &[&more], "");
            assert_blocked(&fallback, item, "unexpected item");
            assert!(
                fallback
                    .operations
                    .iter()
                    .all(|o| !matches!(o.method, Method::Purge { .. }))
            );
        }
        let main = "  config: projects[\"D:/other\"]\n           project entry";
        let fallback = purge(&data, Some(ALL), &[main], "");
        assert_blocked(&fallback, item, "settings entry of D:/other");
        assert!(
            fallback
                .operations
                .iter()
                .all(|o| !matches!(o.method, Method::Purge { .. }))
        );

        // A worktree with sessions uses the memory. Without a folder that goes, this is only a note.
        let note = "Transcripts stay for sessions in D:\\side.\n";
        blocked_by(
            &purge(&data, Some(ALL), &[], note),
            item,
            "Transcripts stay for sessions in",
        );
        let plan = purge(&data, None, &[], note);
        assert_eq!(plan.blocked, []);
        assert!(plan.operations[0].files.is_empty());
        assert!(matches!(
            plan.operations[0].memory,
            MemoryEffect::Shared | MemoryEffect::Kept
        ));

        // Something else is in the folder.
        let extra = folder.join("extra.txt");
        write(&extra, "x");
        let [_, data] = fixture.collect();
        let fallback = purge(&data, Some(ALL), &[], "");
        assert_blocked(&fallback, item, "not known what a purge does with it");
        #[cfg(target_os = "linux")]
        assert_eq!(fallback.operations[0].method, Method::RestrictedMemory);
        #[cfg(windows)]
        assert!(fallback.operations.is_empty());
        fs::remove_file(extra).unwrap();

        fs::remove_file(folder.join("memory/MEMORY.md")).unwrap();
        let [_, data] = fixture.collect();
        let plan = purge(&data, Some(TRANSCRIPTS), &[], "");
        assert_eq!(plan.blocked, []);
        assert_eq!(plan.operations[0].folders[0].path, folder.join("memory"));
        let plan = purge(&data, None, &[], "");
        assert!(plan.operations[0].folders.is_empty());
        assert!(
            plan.operations[0]
                .kept
                .iter()
                .any(|k| k.path == folder.join("memory"))
        );

        // KLeaner deleted the sessions, and the empty folder stayed.
        fs::remove_dir_all(folder.join("memory")).unwrap();
        let [_, data] = fixture.collect();
        blocked_by(
            &purge(&data, Some(ALL), &[], ""),
            item,
            "disagree on whether",
        );
        let plan = purge(&data, Some(TRANSCRIPTS), &[], "");
        assert_eq!(plan.blocked, []);
        assert_eq!(plan.operations[0].folders.len(), 1);
    }

    #[track_caller]
    fn blocked_by(plan: &Plan, item: &str, reason: &str) {
        assert!(plan.operations.is_empty());
        assert_blocked(plan, item, reason);
    }

    #[test]
    fn what_else_uses_the_memory_blocks_a_project_without_sessions() {
        let fixture = Fixture::new();
        fixture.bare_project();
        let project = &fixture.path("my app");
        let item = project.to_str().unwrap();
        let purge = |data: &ProviderData, folder: Option<&str>, notes: &str| {
            let dry_run = DryRun::parse(&fixture.bare_dry_run(folder, &[], notes), "");
            tested(data, Request::Purge { project, dry_run })
        };
        // The folder is gone, or nobody can say so.
        fs::remove_dir(project).unwrap();
        let [_, mut data] = fixture.collect();
        let plan = purge(&data, Some(ALL), "");
        assert_eq!(plan.operations.len(), 1, "{plan:?}");
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.contains("listed memory files"))
        );
        data.without_sessions[0].folder_missing = None;
        blocked_by(
            &purge(&data, Some(ALL), ""),
            item,
            if cfg!(windows) {
                "its drive is not ready"
            } else {
                "could not check the project path"
            },
        );
        assert_eq!(purge(&data, None, "").operations.len(), 1);
        fs::create_dir(project).unwrap();

        // Two spellings of the path.
        let shown = |name: &str| fixture.path(name).display().to_string();
        let second = if cfg!(windows) {
            item.replace('\\', "/")
        } else {
            format!("{item}/")
        };
        fixture.settings(&[item, &second]);
        let [_, data] = fixture.collect();
        assert_eq!(data.without_sessions.len(), 1);
        blocked_by(&purge(&data, None, ""), item, "under two spellings");

        // A similar name, only in the settings.
        fixture.settings(&[item, &shown("my_app")]);
        let [_, data] = fixture.collect();
        blocked_by(&purge(&data, Some(ALL), ""), item, "my_app shares");
        assert_eq!(purge(&data, None, "").operations.len(), 1);

        // And with a session in the same data folder, which only the note names.
        let row = serde_json::json!({"type": "user", "sessionId": C, "cwd": shown("my_app")});
        let transcript = fixture.bare_folder().join(format!("{C}.jsonl"));
        write(&transcript, &format!("{row}\n"));
        let [_, data] = fixture.collect();
        let note = format!(
            "Sessions stay for a folder with a similar name: {}\n",
            shown("my_app")
        );
        assert_eq!(purge(&data, None, &note).operations.len(), 1);
        blocked_by(&purge(&data, None, ""), item, "disagree on which projects");
        blocked_by(
            &purge(&data, Some(ALL), &note),
            item,
            "another project shares",
        );
        fs::remove_file(transcript).unwrap();

        // A project with sessions below it, even if no memory goes.
        fixture.claude("my app/sub", C);
        let [_, data] = fixture.collect();
        blocked_by(
            &purge(&data, None, ""),
            item,
            "is below this folder and has sessions",
        );
    }

    #[cfg(windows)]
    #[test]
    fn long_and_remote_projects_without_sessions() {
        let fixture = Fixture::new();
        let long = format!(r"D:\{}", "a".repeat(200));
        fixture.settings(&[&long, r"\\server\share\x", "relative", "/x", "d:/kleaner-x"]);
        let [_, data] = fixture.collect();
        let paths = data
            .without_sessions
            .iter()
            .map(|p| p.path.as_deref().unwrap());
        let paths: Vec<_> = paths.map(|path| path.to_str().unwrap()).collect();
        assert_eq!(paths, [long.as_str(), r"D:\kleaner-x"]);
        let text = fixture.bare_dry_run(None, &[], "");
        let shown = fixture.path("my app").display().to_string();
        let project = Path::new(&long);
        let dry_run = DryRun::parse(&text.replace(&shown, &long), "");
        let plan = tested(&data, Request::Purge { project, dry_run });
        blocked_by(&plan, &long, "too long for KLeaner to find its data folder");
    }

    #[test]
    fn a_purge_plan_has_the_files_of_the_memory() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let memory = fixture.home("projects/p/memory");
        write(&memory.join("topics/a.md"), "x");
        let project = fixture.path("my app");
        let purge = || {
            let [_, data] = fixture.collect();
            let dry_run = DryRun::parse(&fixture.dry_run(" and memory/", &[], ""), "");
            let project = &project;
            tested(&data, Request::Purge { project, dry_run })
        };
        let before = purge();
        let operation = &before.operations[0];
        for name in ["MEMORY.md", "topics/a.md"] {
            let path = fixture.home(&format!("projects/p/memory/{name}"));
            assert!(operation.files.iter().any(|f| f.file.path == path));
        }
        let folders = operation.folders.iter().map(|f| &f.path);
        let folders: Vec<_> = folders.filter(|path| path.starts_with(&memory)).collect();
        assert_eq!(folders, [&memory.join("topics"), &memory]);

        // Another file of the same size.
        let file = memory.join("MEMORY.md");
        write(&file, "54321");
        let changed = fs::File::options().write(true).open(&file).unwrap();
        let time = std::time::SystemTime::UNIX_EPOCH;
        changed.set_modified(time).unwrap();
        drop(changed);
        assert!(check_paths(&operation.files, &operation.folders).is_err());
        assert_ne!(purge().operations, before.operations);

        #[cfg(any(windows, target_os = "linux"))]
        {
            use crate::store::tests::junction;
            let item = project.to_str().unwrap();
            fs::create_dir(fixture.path("outside")).unwrap();
            junction(&memory.join("link"), &fixture.path("outside"));
            assert_blocked(&purge(), item, "is a link or has");
            crate::store::tests::remove_junction(&memory.join("link"));
            assert_eq!(purge().blocked, []);
            // The memory folder itself.
            fs::rename(&memory, fixture.path("moved")).unwrap();
            junction(&memory, &fixture.path("moved"));
            assert_blocked(&purge(), item, "is a link or has");
        }
    }

    #[test]
    fn the_users_own_files_block_a_deletion_and_a_purge() {
        const OWN: &str = "can be your own file; move it somewhere else first";
        for name in [
            "CLAUDE.md",
            "claude.LOCAL.md",
            "Agents.md",
            ".env",
            ".ENV.local",
            "server.PEM",
            "auth.json",
            ".credentials.json",
            "a.key",
            "secrets/a.txt",
        ] {
            for place in [
                format!("home č 東/tasks/{A}"),
                format!("tmp/{}/2fee/{A}", temp_name()),
            ] {
                let fixture = Fixture::new();
                fixture.claude_project();
                write(&fixture.path(&format!("{place}/{name}")), "x");
                let [_, data] = fixture.collect();
                let plan = tested(&data, Request::Delete(&ids(&[A, B])));
                assert_eq!(plan.operations.len(), 1, "{name}");
                assert_blocked(&plan, A, OWN);
                let project = &fixture.path("my app");
                let dry_run = DryRun::parse(&fixture.dry_run(" and memory/", &[], ""), "");
                let plan = tested(&data, Request::Purge { project, dry_run });
                assert!(plan.operations.is_empty(), "{name}");
                assert_blocked(&plan, project.to_str().unwrap(), OWN);
            }
        }
        // Similar names are ordinary.
        let fixture = Fixture::new();
        fixture.claude_project();
        for name in ["my-CLAUDE.md", ".environment", "pem", "keys.txt"] {
            write(&fixture.home(&format!("tasks/{A}/{name}")), "x");
        }
        let [_, data] = fixture.collect();
        assert_eq!(tested(&data, Request::Delete(&ids(&[A]))).blocked, []);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_plan_knows_where_its_roots_really_are() {
        use crate::store::tests::junction;
        let fixture = Fixture::new();
        fixture.claude_project();
        let home = fixture.home("");
        let copies = ["first", "second"].map(|name| fixture.path(name));
        let plan = || {
            let [_, data] = fixture.collect();
            tested(&data, Request::Delete(&ids(&[A])))
        };
        fs::rename(&home, &copies[0]).unwrap();
        junction(&home, &copies[0]);
        let before = plan();
        // The same files, with the same times, in another folder.
        crate::store::tests::remove_junction(&home);
        fs::rename(&copies[0], &copies[1]).unwrap();
        junction(&home, &copies[1]);
        let after = plan();
        assert_eq!(before.operations.len(), 1);
        assert_eq!(after.operations, before.operations);
        assert_eq!(after.roots, before.roots);
        assert_ne!(after.targets, before.targets);
        assert_eq!(
            after.targets[0],
            Some(fs::canonicalize(&copies[1]).unwrap())
        );
        crate::store::tests::remove_junction(&home);
        assert_eq!(plan().targets[0], None);
    }

    #[test]
    fn shared_empty_memory_stays_even_if_only_settings_identify_the_other_project() {
        let fixture = Fixture::new();
        fixture.claude_project();
        let memory = fixture.home("projects/p/memory");
        fs::remove_file(memory.join("MEMORY.md")).unwrap();
        let project = &fixture.path("my app");
        let exact = settings_path(project.to_str().unwrap());
        fixture.settings(&[
            &exact,
            &settings_path(fixture.path("my-app").to_str().unwrap()),
        ]);
        for sessions in [false, true] {
            let mut note = String::new();
            if sessions {
                fixture.settings(&[&exact]);
                fixture.claude("other", C);
                note = format!(
                    "Sessions stay for a folder with a similar name: {}\n",
                    fixture.path("other").display()
                );
            }
            let [_, data] = fixture.collect();
            let dry_run = DryRun::parse(&fixture.dry_run("", &[], &note), "");
            let plan = tested(&data, Request::Purge { project, dry_run });
            assert_eq!(plan.blocked, []);
            let operation = &plan.operations[0];
            assert!(operation.kept.iter().any(|entry| entry.path == memory));
            assert!(!operation.folders.iter().any(|folder| folder.path == memory));
        }
    }

    #[test]
    fn a_shared_folder_keeps_the_other_project_and_the_memory() {
        let fixture = Fixture::new();
        fixture.claude_project();
        fixture.claude("my-app", C);
        let [_, data] = fixture.collect();
        let project = fixture.path("my app");
        let purge = |text: &str| {
            let dry_run = DryRun::parse(
                text,
                "backups/ may still contain this project entry in old .claude.json snapshots (x)\n\
                 Memory stays in D:\\main\\memory\n",
            );
            let project = &project;
            tested(&data, Request::Purge { project, dry_run })
        };
        let memory = fixture.home("projects/p/memory");
        let note = format!(
            "Sessions stay for a folder with a similar name: {0}\n  If that's this project's old path, run `claude purge <path>` for it too.\nThese stay, because they may belong to {0}:\n  {1}\n  If no other project needs them, delete them by hand.\nSomething new\n",
            fixture.path("my-app").display(),
            memory.display()
        );
        let plan = purge(&fixture.dry_run("", &[], &note));
        assert_eq!(plan.blocked, []);
        let operation = &plan.operations[0];
        assert!(operation.sessions.iter().all(|session| session.id != C));
        let other = fixture.home(&format!("projects/p/{C}.jsonl"));
        assert!(operation.files.iter().all(|f| f.file.path != other));
        assert!(operation.memory.to_string().contains("memory stays"));
        // Only what the plan does not say itself, from both outputs.
        assert_eq!(
            plan.warnings[1..],
            [
                "Claude Code says: Something new",
                "Claude Code says: Memory stays in D:\\main\\memory"
            ]
        );
        assert!(operation.kept.iter().any(|kept| kept.path == memory));

        let item = project.to_str().unwrap();
        assert_blocked(&purge(&fixture.dry_run("", &[], "")), item, "disagree");
        let text = fixture.dry_run(" and memory/", &[], &note);
        assert_blocked(&purge(&text), item, "shares");
    }
}
