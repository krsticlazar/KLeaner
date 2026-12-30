//! Carries out a confirmed plan. Everything is checked again right before it changes, and what the
//! disk and the databases show afterwards decides the result, never an exit code.

#[path = "execute/batch.rs"]
pub(crate) mod batch_execution;
#[cfg(target_os = "linux")]
#[path = "execute/cleanup.rs"]
mod cleanup;
#[path = "execute/mutation.rs"]
pub(crate) mod mutation;
pub(crate) use batch_execution::execute_batch;

#[cfg(target_os = "linux")]
use crate::plan::PlannedSession;
use crate::{
    claude, codex,
    inventory::{self, Cache, ProviderData, key},
    model::{Provider, Root, RootKind, RootState, Session, Subject, ready_root},
    plan::{
        self, Acknowledgement, ConfirmedPlan, Contents, DryRun, Method, Operation, PlannedFile,
        PlannedFolder, Request, SAFE_PURGE, SharedEffect, batch, check_paths, explain_blocks,
        purge_path, unpacked,
    },
    proc::Processes,
    residue,
    run::{self, Outcome, Program},
    store::Env,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fmt, fs, io,
    path::{Path, PathBuf},
    slice,
    time::Duration,
};

#[cfg(target_os = "linux")]
#[path = "execute/linux.rs"]
mod linux;
#[cfg(target_os = "linux")]
use linux::{batch_lock, how_to_finish, preview_closed};
#[cfg(windows)]
#[path = "execute/windows.rs"]
mod windows;
#[cfg(windows)]
use windows::{batch_lock, how_to_finish, preview_closed};

/// Long, because a program that is stopped in the middle leaves an unknown state.
pub const TIMEOUT: Duration = Duration::from_secs(300);
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// How the executor reaches the outside world. There are no defaults.
pub struct Access<'a> {
    /// The programs inherit the environment of this process, so it must be the same one.
    pub env: Env<'a>,
    pub processes: &'a dyn Fn() -> Processes,
    /// Finds the provider's program and its version, see `run::find`.
    pub find: &'a dyn Fn() -> io::Result<Program>,
    /// An existing folder that belongs to no project, in which the programs run.
    pub folder: &'a Path,
    pub timeout: Duration,
    /// Called before each operation with the results so far, which the last check can still change.
    /// `false` stops the batch, and the rest is skipped.
    pub proceed: &'a dyn Fn(&[ItemResult]) -> bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Deleted,
    /// It moved to the archive. This frees no space.
    Archived,
    /// It moved back from the archive.
    Unarchived,
    /// Nothing was tried.
    Skipped,
    /// Some of it is gone.
    Partial,
    /// It was tried, and nothing is gone.
    Failed,
    Unsupported,
    /// It is not certain what happened.
    Unknown,
}

/// What happened to one operation of the plan, or to one blocked item.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemResult {
    pub subject: Subject,
    pub status: Status,
    /// Empty if there is nothing to explain.
    pub reason: String,
    /// Observed or unchecked effects that are outside the completed part of the operation.
    pub leftovers: Vec<EffectResult>,
    /// The measured length of its files before and after. `None` if it could not be measured, and
    /// for a blocked item. Space inside Codex's databases does not count: it is not given back.
    pub before: Option<u64>,
    pub after: Option<u64>,
}

/// The detailed result for data still present or whose state could not be verified.
/// The operation's status records removal, partial removal and moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectResult {
    Kept(String),
    Failed(String),
    Unverified(String),
}

impl fmt::Display for EffectResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kept(detail) | Self::Failed(detail) | Self::Unverified(detail) => {
                f.write_str(detail)
            }
        }
    }
}

impl ItemResult {
    pub fn reclaimed(&self) -> Option<u64> {
        Some(self.before?.saturating_sub(self.after?))
    }
}

/// The result of one operation, and whether something happened that the plan did not predict.
struct Done {
    status: Status,
    reason: String,
    leftovers: Vec<EffectResult>,
    surprise: bool,
}

impl Done {
    fn untouched(status: Status, reason: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason.into(),
            leftovers: Vec::new(),
            surprise: false,
        }
    }

    fn drift(reason: impl Into<String>) -> Self {
        Self {
            surprise: true,
            ..Self::untouched(Status::Skipped, reason)
        }
    }
}

/// Takes the plan, so that it can be executed only once. There is one result for each operation, in
/// the order of the plan, then one for each blocked item, so that a batch with blocked items never
/// looks like a full success. `cache` can come from an earlier inventory.
pub fn execute(plan: ConfirmedPlan, access: &Access, cache: Cache) -> Vec<ItemResult> {
    let mut executor = Executor {
        access,
        plan: &plan,
        cache,
        next: None,
        #[cfg(target_os = "linux")]
        batch_storage: None,
    };
    let mut results: Vec<ItemResult> = Vec::new();
    #[cfg(target_os = "linux")]
    let _lock = match crate::update::lock_job() {
        Ok(lock) => lock,
        Err(reason) => {
            results.extend(plan.operations.iter().map(|operation| ItemResult {
                subject: operation.subject.clone(),
                status: Status::Skipped,
                reason: reason.clone(),
                leftovers: vec![],
                before: None,
                after: None,
            }));
            return with_blocked(results, &plan);
        }
    };
    #[cfg(windows)]
    let mut batch_storage = None;
    let mut stopped: Option<String> = None;
    let mut drifted = false;
    for (at, operation) in plan.operations.iter().enumerate() {
        if stopped.is_none() && !(access.proceed)(&results) {
            stopped = Some("you stopped the batch before this item".into());
        }
        let before = space(operation);
        let unit = plan.batch.as_ref().map(|batch| &batch.units[at]);
        let same_batch = if at == 0 && stopped.is_none() && unit.is_some() {
            let current = executor.collect();
            same_roots(&plan, &current)
                .and_then(|()| batch_lock(&current))
                .map(|storage| {
                    #[cfg(target_os = "linux")]
                    {
                        executor.batch_storage = Some(storage.map(std::rc::Rc::new));
                    }
                    #[cfg(windows)]
                    {
                        batch_storage = storage;
                    }
                })
        } else {
            Ok(())
        };
        if let Err(reason) = same_batch {
            stopped = Some(reason);
        }
        let done = match &stopped {
            Some(reason) => Done::untouched(Status::Skipped, reason),
            None => {
                if let Some(unit) = unit {
                    executor.batch_operation(operation, unit, &results)
                } else {
                    executor.operation(operation, plan.operations.get(at + 1))
                }
            }
        };
        if done.surprise {
            drifted = true;
            stopped = Some(format!(
                "the batch stopped after {}: {}",
                operation.subject, done.reason
            ));
        }
        // Never label an unexpected loss elsewhere as a successful job.
        let status = match done.status {
            #[cfg(target_os = "linux")]
            Status::Deleted | Status::Archived | Status::Unarchived if done.surprise => {
                Status::Unknown
            }
            status => status,
        };
        results.push(ItemResult {
            subject: operation.subject.clone(),
            status,
            reason: done.reason,
            leftovers: done.leftovers,
            before,
            after: space(operation),
        });
    }

    if plan
        .operations
        .iter()
        .any(|op| op.deferred_results.is_some())
    {
        executor.finish_deferred_results(drifted, &mut results);
    }
    let data = executor.collect();
    #[cfg(windows)]
    drop(batch_storage);
    let listed: HashSet<&str> = data
        .projects
        .iter()
        .flat_map(|project| &project.sessions)
        .map(|session| session.id.as_str())
        .collect();
    let unseen = data.notes.iter().find(|note| !plan.notes.contains(note));
    // In another place, a session that is not listed proves nothing.
    let certain = unseen.is_none() && same_roots(&plan, &data).is_ok();
    for (at, (result, operation)) in results.iter_mut().zip(&plan.operations).enumerate() {
        if archives(&operation.method).is_some()
            && let Some(id) = operation.subject.primary_id()
        {
            // Its files have moved, so they are measured where they are now.
            let sessions = data.projects.iter().flat_map(|project| &project.sessions);
            let own = sessions.filter(|session| session.id == id);
            // None if it is not listed at all.
            result.after = own.map(Session::size).reduce(|a, b| a + b);
        }
        let mut sessions = operation.sessions.iter();
        // A project without sessions is known only from its settings entry.
        if let Subject::Project(path) = &operation.subject
            && matches!(operation.method, Method::Purge { .. })
            && operation.sessions.is_empty()
            && let Ok(entries) = &data.entries
        {
            let project = key(path);
            let there = entries.iter().any(|entry| key(Path::new(entry)) == project);
            if result.status == Status::Skipped && certain && !there {
                result.status = Status::Unknown;
                let reason = "its settings entry is gone, although KLeaner did not run a purge";
                add_reason(&mut result.reason, reason);
            } else if result.status == Status::Deleted && there {
                result.status = Status::Partial;
                let reason = "its settings entry is there again after the purge";
                add_reason(&mut result.reason, reason);
            }
        }
        if result.status == Status::Skipped
            && certain
            && !plan
                .batch
                .as_ref()
                .is_some_and(|batch| batch.units[at].folders_only)
            && !(cfg!(target_os = "linux") && batch_execution::finishes_reviewed(&operation.method))
            && let Some(gone) = sessions.find(|session| !listed.contains(session.id.as_str()))
        {
            result.status = Status::Unknown;
            let reason = format!(
                "the data of {} is gone, although KLeaner did not run anything for it",
                gone.id
            );
            add_reason(&mut result.reason, &reason);
        }
        if result.status != Status::Deleted {
            continue;
        }
        if let Some(back) = sessions.find(|session| listed.contains(session.id.as_str())) {
            result.status = Status::Partial;
            let reason = format!("{} is listed again after it was deleted", back.id);
            add_reason(&mut result.reason, &reason);
        } else if let Some(note) = unseen {
            result.status = Status::Unknown;
            let reason = format!("the last check is incomplete: {note}");
            add_reason(&mut result.reason, &reason);
        }
        if let Some(copies) = kept_copies(operation) {
            add_reason(&mut result.reason, &copies);
        }
    }
    with_blocked(results, &plan)
}

fn with_blocked(mut results: Vec<ItemResult>, plan: &Contents) -> Vec<ItemResult> {
    results.extend(plan.blocked.iter().map(|blocked| ItemResult {
        subject: blocked.subject.clone(),
        status: Status::Skipped,
        reason: explain_blocks(&blocked.reasons),
        leftovers: Vec::new(),
        before: None,
        after: None,
    }));
    results
}

/// Keeps what is already said.
fn add_reason(reason: &mut String, more: &str) {
    if !reason.is_empty() {
        reason.push_str("; ");
    }
    reason.push_str(more);
}

/// `claude purge PROJECT --dry-run`, for the preview and again right before the purge.
#[cfg(test)]
pub fn dry_run(
    program: &Program,
    data: &ProviderData,
    project: &Path,
    folder: &Path,
    timeout: Duration,
) -> Result<DryRun, String> {
    #[cfg(target_os = "linux")]
    let _storage = cleanup::coordinate(data)?;
    dry_run_locked(program, data, project, folder, timeout)
}

/// Makes all eligible provider previews under the same storage lock and plans from a fresh scan.
pub(crate) fn preview_batch(selection: &batch::Selection, access: &Access) -> plan::Plan {
    let mut cache = Cache::default();
    let mut collect =
        || inventory::collect_one(access.env, Provider::Claude, &mut cache, access.processes);
    let first = collect();
    let roots = first.roots.clone();
    let targets = first.targets.clone();
    let program = (access.find)().map_err(|error| format!("the program was not found: {error}"));
    let version = program.as_ref().ok().and_then(|program| program.version);
    let lock = batch_lock(&first);
    let mut dry_runs = batch::DryRuns::new();
    let mut data = first;
    for project in batch::preview_projects(&data, selection) {
        let result = (|| {
            let program = program.as_ref().map_err(Clone::clone)?;
            let _lock = lock.as_ref().map_err(Clone::clone)?;
            preview_closed((access.processes)(), &data.roots)?;
            if data.roots != roots || data.targets != targets {
                return Err("the Claude storage changed during the batch preview".into());
            }
            if let Some(reason) = data.blocked.first() {
                return Err(reason.clone());
            }
            if !batch::preview_projects(&data, selection).contains(&project) {
                return Err("the reviewed project changed before its dry run".into());
            }
            dry_run_locked(program, &data, &project, access.folder, access.timeout)
        })();
        dry_runs.insert(project, result);
        data = collect();
    }
    if data.roots != roots || data.targets != targets {
        dry_runs.values_mut().for_each(|run| {
            *run = Err("the Claude storage changed during the batch preview".into())
        });
    }
    let request = Request::PurgeBatch {
        selection,
        dry_runs: &dry_runs,
    };
    let mut reviewed = plan::plan(&data, version, &request, &check_paths);
    if let Ok(program) = program {
        reviewed.set_batch_program(program.path);
    }
    reviewed
}

fn dry_run_locked(
    program: &Program,
    data: &ProviderData,
    project: &Path,
    folder: &Path,
    timeout: Duration,
) -> Result<DryRun, String> {
    let known = data
        .projects
        .iter()
        .any(|p| p.path.as_deref().is_some_and(|p| key(p) == key(project)));
    if !known && let Err(reason) = &data.entries {
        return Err(format!("no dry run was made: {reason}"));
    }
    parse_dry_run(&run_dry_run(program, project, folder, timeout)?)
}

fn run_dry_run(
    program: &Program,
    project: &Path,
    folder: &Path,
    timeout: Duration,
) -> Result<run::Output, String> {
    // An older version may not know `--dry-run`, and anything but a path could be an option.
    if program.version.is_none_or(|version| version < SAFE_PURGE) {
        return Err(format!("a purge needs Claude Code {SAFE_PURGE} or newer"));
    }
    if !project.is_absolute() {
        return Err("the project path is not absolute".into());
    }
    let project = purge_path(project);
    let arguments: [&OsStr; 3] = ["purge".as_ref(), project.as_ref(), "--dry-run".as_ref()];
    Ok(run::run(
        &program.path,
        &arguments,
        folder,
        timeout,
        OUTPUT_LIMIT,
    ))
}

fn parse_dry_run(output: &run::Output) -> Result<DryRun, String> {
    if let Some((_, reason)) = problem(output) {
        return Err(format!("the dry run failed: {reason}"));
    }
    match (
        output.truncated,
        str::from_utf8(&output.stdout),
        str::from_utf8(&output.stderr),
    ) {
        (false, Ok(text), Ok(errors)) => DryRun::parse(text, errors),
        _ => Err("the output of the dry run cannot be read completely".into()),
    }
}

/// Whether the storage is where it was when the plan was made. A root can be a link, so its target
/// counts too.
fn same_roots(plan: &Contents, data: &ProviderData) -> Result<(), String> {
    let moved = || Err("the provider's data is in another place since the preview".to_owned());
    if plan.roots.len() != data.roots.len() {
        return moved();
    }
    let planned = plan.roots.iter().zip(&plan.targets);
    for ((old, old_target), (new, new_target)) in planned.zip(data.roots.iter().zip(&data.targets))
    {
        if old.kind != new.kind {
            return moved();
        }
        let (folder, was_there) = match (&old.state, &new.state) {
            (RootState::Ready(a), RootState::Ready(b)) if a == b => (b, true),
            // Codex creates a folder when it needs it.
            (RootState::Missing(a), RootState::Ready(b)) if a == b => (b, false),
            (a, b) if a == b => continue,
            _ => return moved(),
        };
        if new_target.is_none() || (was_there && old_target.is_none()) {
            let folder = folder.display();
            return Err(format!("the real place of {folder} cannot be found out"));
        }
        if was_there && old_target != new_target {
            return moved();
        }
    }
    Ok(())
}

/// What Claude Code can say after "No data", with a path of another project or without one.
const NOTES_AFTER_NO_DATA: [&str; 9] = [
    "Sessions stay for a folder with a similar name: ",
    "If that's this project's old path",
    THESE_STAY,
    "If no other project needs them",
    "Transcripts stay for sessions in ",
    "Git's worktree list can be wrong",
    "Check that each path belongs",
    "Memory stays in ",
    "It belongs to ",
];
const THESE_STAY: &str = "These stay, because they may belong to ";

/// Whether this is what the dry run of Claude Code 2.1.358 answers if it finds nothing of the
/// project, neither its own files nor entries in the shared ones. Then its notes about the data of
/// other projects, and `None` if it says anything else.
fn nothing_left(output: &run::Output, project: &Path, roots: &[Root]) -> Option<Vec<String>> {
    let home = ready_root(roots, RootKind::ClaudeHome)?;
    // On Windows Claude Code shows `\`, whatever it was given.
    let native = |text: &str| text.replace('/', std::path::MAIN_SEPARATOR_STR);
    let (shown, home) = (project.display(), home.display());
    let expected = format!("No Claude Code project data found for {shown} under {home}.");
    if !matches!(output.outcome, Outcome::Exited(1))
        || output.truncated
        || !output.stdout.is_empty()
    {
        return None;
    }
    let mut lines = str::from_utf8(&output.stderr).ok()?.lines();
    lines
        .next()
        .filter(|line| native(line) == native(&expected))?;
    let mut notes = Vec::new();
    let mut in_list = false;
    for line in lines {
        let note = line.trim();
        let path = Path::new(note);
        if !(in_list && path.is_absolute() && path.ends_with("memory")) {
            let known = NOTES_AFTER_NO_DATA.iter();
            let rest = known.filter_map(|known| note.strip_prefix(known)).next()?;
            let named = rest.split(", whose subfolders and worktrees").next()?;
            // Then something of the project itself is left.
            if key(Path::new(named.trim_end_matches(':'))) == key(project) {
                return None;
            }
            in_list = note.starts_with(THESE_STAY);
        }
        notes.push(note.replace(char::is_control, "\u{fffd}"));
    }
    Some(notes)
}

/// Why the program did not end well.
fn problem(output: &run::Output) -> Option<(Status, String)> {
    match &output.outcome {
        Outcome::Exited(0) => None,
        Outcome::Exited(code) => {
            let text = String::from_utf8_lossy(&output.stderr);
            let last = text.lines().rfind(|line| !line.trim().is_empty());
            let last = last.unwrap_or("no message").trim();
            let shown = last.replace(char::is_control, "\u{fffd}");
            Some((
                Status::Failed,
                format!("the program ended with code {code}: {shown}"),
            ))
        }
        Outcome::TimedOut => Some((
            Status::Unknown,
            #[cfg(windows)]
            "the program did not end in time and was stopped".into(),
            #[cfg(target_os = "linux")]
            "the program did not end in time or its exit could not be confirmed".into(),
        )),
        Outcome::NotStarted(error) => Some((
            Status::Failed,
            format!("the program could not be started: {error}"),
        )),
    }
}

struct Executor<'a> {
    access: &'a Access<'a>,
    plan: &'a Contents,
    cache: Cache,
    /// What the scan after one Codex deletion found of the operation that follows, and the databases
    /// at that time.
    next: Option<(codex::Stamps, Found)>,
    #[cfg(target_os = "linux")]
    batch_storage: Option<Option<std::rc::Rc<mutation::StorageLock>>>,
}

impl Executor<'_> {
    fn batch_operation(
        &mut self,
        operation: &Operation,
        unit: &batch::Unit,
        prior: &[ItemResult],
    ) -> Done {
        let review = self.plan.batch.as_ref().expect("batch review");
        let current = self.collect();
        if let Err(reason) = same_roots(self.plan, &current) {
            return Done::drift(reason);
        }
        let blocked = unit.prerequisites.iter().find(|path| {
            !prior.iter().any(|result| {
                let same = matches!(&result.subject, Subject::Project(project) if key(project) == key(path));
                let gone = result.status == Status::Deleted || (result.status == Status::Partial
                    && !current.projects.iter().any(|project| project.path.as_deref().is_some_and(|p| key(p) == key(path))));
                same && gone
            })
        });
        if let Some(path) = blocked {
            return Done::untouched(
                Status::Skipped,
                format!(
                    "the prerequisite purge of {} could not be verified complete",
                    path.display()
                ),
            );
        }
        if let Some(id) = review.expansion(&current) {
            return Done::drift(format!("session {id} was added to a reviewed project"));
        }
        let program = match self.find() {
            Ok(program) => program,
            Err(reason) => return Done::untouched(Status::Skipped, reason),
        };
        if review.version != program.version
            || review
                .program
                .as_ref()
                .is_some_and(|path| path != &program.path)
        {
            return Done::drift("the Claude Code program or version changed after review");
        }
        match (&operation.subject, &operation.method) {
            (Subject::Project(project), Method::Purge { command, .. }) => {
                self.purge(operation, project, command, Some(unit))
            }
            (Subject::SessionGroup { .. }, Method::DeleteFiles) if unit.folders_only => {
                if let Some(reason) = (self.access.processes)().claude_running() {
                    return Done::untouched(Status::Skipped, reason);
                }
                if !unit.same_paths(operation) {
                    return Done::drift("the reviewed empty folders changed");
                }
                if let Err(reason) = batch_execution::check_folder_remainder(&current, operation) {
                    return Done::drift(reason);
                }
                self.delete_files_checked(operation, current, operation.clone())
            }
            (Subject::SessionGroup { primary_id }, Method::DeleteFiles) => {
                let ids = [primary_id.clone()];
                let fresh = plan::plan(
                    &current,
                    program.version,
                    &Request::Delete(&ids),
                    &check_paths,
                );
                let Some(mut fresh) = fresh.operations.first().cloned() else {
                    let changed = batch::private_changed(operation);
                    let reason = fresh
                        .blocked
                        .first()
                        .map(|blocked| explain_blocks(&blocked.reasons))
                        .unwrap_or_else(|| "the reviewed session cannot be found".into());
                    return if changed {
                        Done::drift(reason)
                    } else {
                        Done::untouched(Status::Skipped, reason)
                    };
                };
                // Some cycle edges disappear after an approved consumer goes. The source's
                // reviewed deferred files remain a separate, guarded effect.
                batch_execution::keep_deferred_separate(operation, &mut fresh);
                if !is_rest(operation, &fresh, 0)
                    || !unit.same_paths(&fresh)
                    || batch::new_leaves(operation, &fresh)
                {
                    return Done::drift("the session's reviewed effects changed after the preview");
                }
                self.delete_files_checked(operation, current, fresh)
            }
            #[cfg(target_os = "linux")]
            (Subject::Project(path), Method::RestrictedMemory) => {
                self.claude_storage(operation, path)
            }
            #[cfg(target_os = "linux")]
            (_, Method::FinishReviewed) => self.finish_reviewed(operation, &current),
            _ => Done::untouched(
                Status::Unsupported,
                "this operation is unavailable in a project batch",
            ),
        }
    }

    #[cfg(target_os = "linux")]
    fn coordinate(
        &self,
        data: &ProviderData,
    ) -> Result<Option<std::rc::Rc<mutation::StorageLock>>, String> {
        match &self.batch_storage {
            Some(storage) => Ok(storage.clone()),
            None => cleanup::coordinate(data).map(|lock| lock.map(std::rc::Rc::new)),
        }
    }

    fn finish_deferred_results(&mut self, drifted: bool, results: &mut [ItemResult]) {
        #[cfg(target_os = "linux")]
        let locked = match &self.batch_storage {
            Some(lock) => lock.clone(),
            None => cleanup::lock(&self.collect()).ok().map(std::rc::Rc::new),
        };
        let data = self.collect();
        let usable = same_roots(self.plan, &data).is_ok()
            && data.running.is_empty()
            && data.blocked.is_empty()
            && !data
                .notes
                .iter()
                .any(|n| n.contains("project folder") || n.contains("projects folder"));
        #[cfg(target_os = "linux")]
        let usable = usable && locked.is_some();
        for (operation, result) in self.plan.operations.iter().zip(results) {
            let Some(deferred) = &operation.deferred_results else {
                continue;
            };
            if !matches!(result.status, Status::Deleted | Status::Partial) {
                continue;
            }
            let id = operation.subject.primary_id().expect("deferred session");
            let required =
                |found: &str| found == id || deferred.consumers.iter().any(|dep| dep == found);
            let still_used = data.projects.iter().flat_map(|p| &p.sessions).any(|s| {
                required(&s.id)
                    || required(s.id.split('/').next().unwrap_or_default())
                    || s.tool_result_sources.iter().any(|source| source == id)
                    || (s.tool_result_scan_incomplete
                        && s.files
                            .iter()
                            .any(|f| f.path.starts_with(&deferred.storage)))
            });
            let finished = if drifted {
                Err("the batch stopped on a change. The reviewed tool results stay for another review".into())
            } else if usable
                && !still_used
                && !data.has_other_owner(id)
                && !deferred
                    .consumers
                    .iter()
                    .any(|dep| data.has_other_owner(dep.split('/').next().unwrap_or_default()))
                && (self.access.processes)().claude_running().is_none()
            {
                deferred.check().and_then(|()| {
                    remove(&deferred.files, &deferred.folders, self.access.processes)
                })
            } else {
                Err("the selected source and its consumers could not all be verified gone".into())
            };
            if let Err(reason) = finished {
                result.status = Status::Partial;
                add_reason(&mut result.reason, &reason);
                result.leftovers.extend(
                    deferred
                        .files
                        .iter()
                        .map(|file| &file.file.path)
                        .chain(deferred.folders.iter().map(|folder| &folder.path))
                        .filter_map(|path| file_remaining(path)),
                );
            }
            result.after = space(operation);
        }
    }

    /// `next` is the operation that follows in the plan.
    fn operation(&mut self, operation: &Operation, next: Option<&Operation>) -> Done {
        match (&operation.subject, &operation.method) {
            (Subject::SessionGroup { .. }, Method::DeleteFiles) => self.delete_files(operation),
            (Subject::SessionGroup { primary_id }, Method::Run(commands)) => {
                let delete = |command: &Vec<String>| command.get(3).is_some_and(|c| c == "delete");
                if commands.iter().all(delete) {
                    self.delete_with_codex(operation, commands, next)
                } else if let (Some(archived), [command]) =
                    (archives(&operation.method), commands.as_slice())
                {
                    self.archive(operation, primary_id, command, archived)
                } else {
                    Done::untouched(
                        Status::Unsupported,
                        "only deleting and archiving are supported",
                    )
                }
            }
            #[cfg(target_os = "linux")]
            (Subject::StorageDirectory { path, .. }, Method::PruneStorage)
            | (Subject::Project(path), Method::RestrictedMemory) => {
                self.claude_storage(operation, path)
            }
            (Subject::Project(project), Method::Purge { command, .. }) => {
                self.purge(operation, project, command, None)
            }
            _ => Done::untouched(
                Status::Unsupported,
                "this subject has no supported operation",
            ),
        }
    }

    #[cfg(target_os = "linux")]
    fn claude_storage(&mut self, operation: &Operation, path: &Path) -> Done {
        use claude::cleanup::{closed_inventory, old_storage, restricted_memory};
        let checked = (|| -> Result<_, String> {
            if operation.method == Method::RestrictedMemory
                && !residue::tested(Provider::Claude, self.find()?.version)
            {
                return Err(residue::disabled().into());
            }
            let data = self.collect();
            same_roots(self.plan, &data)?;
            closed_inventory(&data)?;
            let lock = self
                .coordinate(&data)?
                .ok_or("the storage cleanup lock could not be acquired")?;
            let fresh = if operation.method == Method::PruneStorage {
                old_storage(&data, path)?
            } else {
                restricted_memory(&data, path, &[])
                    .ok_or("this project's memory can no longer be verified as exclusive")?
                    .claude_cleanup
            };
            if fresh != operation.claude_cleanup {
                return Err("the storage entries changed after the preview".into());
            }
            Ok(lock)
        })();
        let _lock = match checked {
            Ok(lock) => lock,
            Err(reason) => return Done::untouched(Status::Skipped, reason),
        };
        let mut removed = 0;
        let mut failure = None;
        for leaf in &operation.claude_cleanup {
            if let Err(e) = leaf.remove(self.access.processes) {
                failure = Some((Status::Failed, format!("{}: {e}", leaf.path.display())));
                break;
            }
            removed += 1;
        }
        let remaining = operation
            .claude_cleanup
            .iter()
            .filter_map(|leaf| file_remaining(&leaf.path))
            .collect();
        judge(
            removed,
            operation.claude_cleanup.len(),
            failure,
            remaining,
            Vec::new(),
        )
    }

    #[cfg(target_os = "linux")]
    fn verify_cleanup(&self, operation: &Operation, gone: &[PlannedSession]) -> io::Result<()> {
        let access = self.access;
        let data = inventory::collect_one(
            access.env,
            self.plan.provider,
            &mut if self.plan.provider == Provider::Claude {
                self.cache.clone()
            } else {
                Cache::default()
            },
            access.processes,
        );
        same_roots(self.plan, &data).map_err(io::Error::other)?;
        if let Some(reviewed) = operation
            .shared_changes
            .iter()
            .find_map(|effect| match effect {
                SharedEffect::Cleanup(edit) if edit.format == residue::Format::ClaudeSettings => {
                    Some(&edit.path)
                }
                _ => None,
            })
            && claude::account_file(&data.roots).ok().as_ref() != Some(reviewed)
        {
            return Err(io::Error::other(
                "the Claude account settings location changed",
            ));
        }
        cleanup::verify(self.plan, operation, &data, gone)
    }

    fn collect(&mut self) -> ProviderData {
        let access = self.access;
        inventory::collect_one(
            access.env,
            self.plan.provider,
            &mut self.cache,
            access.processes,
        )
    }

    fn find(&self) -> Result<Program, String> {
        (self.access.find)().map_err(|error| format!("the program was not found: {error}"))
    }

    /// Plans the same request again, on what is there now. So the planner's rules decide, not a copy
    /// of them.
    fn plan_again(
        &mut self,
        program: &Program,
        request: &Request,
    ) -> Result<(ProviderData, Operation), String> {
        let data = self.collect();
        same_roots(self.plan, &data)?;
        let fresh = plan::plan(&data, program.version, request, &check_paths);
        if let Some(blocked) = fresh.blocked.first() {
            return Err(explain_blocks(&blocked.reasons));
        }
        let mut needed = fresh.acknowledgements.iter();
        if let Some(new) = needed.find(|new| !self.plan.acknowledgements.contains(new)) {
            let what = match new {
                Acknowledgement::NewerVersion => "the program's version has changed",
                Acknowledgement::ProjectPurge => "it became the purge of a project",
            };
            return Err(format!("{what} since the preview"));
        }
        let mut warnings = fresh.warnings.iter();
        if let Some(new) = warnings.find(|warning| !self.plan.warnings.contains(warning)) {
            return Err(format!("this is new since the preview: {new}"));
        }
        let operation = fresh.operations.first().cloned();
        Ok((data, operation.ok_or("there is nothing to delete")?))
    }

    /// Checks a deletion again. `done` of its commands have already run.
    fn recheck(
        &mut self,
        program: &Program,
        planned: &Operation,
        done: usize,
    ) -> Result<(ProviderData, Operation), String> {
        let id = [planned
            .subject
            .primary_id()
            .ok_or("the plan names no session")?
            .to_owned()];
        let (data, fresh) = self.plan_again(program, &Request::Delete(&id))?;
        if is_rest(planned, &fresh, done) {
            Ok((data, fresh))
        } else {
            Err("it has changed since the preview".into())
        }
    }

    fn delete_with_codex(
        &mut self,
        operation: &Operation,
        commands: &[Vec<String>],
        next: Option<&Operation>,
    ) -> Done {
        // Only for this operation, also if it is skipped.
        let mut scanned = self.next.take();
        // The inventory and the rows before the first command.
        let mut before: Option<(ProviderData, Found)> = None;
        let mut failure = None;
        // The sessions that Codex says it deleted.
        let mut reported = Vec::new();
        #[cfg(target_os = "linux")]
        let mut storage = None;
        #[cfg(target_os = "linux")]
        let mut cleanup = None;
        #[cfg(target_os = "linux")]
        let mut attempted = HashSet::new();
        for (at, command) in commands.iter().enumerate() {
            let checked = self
                .find()
                .and_then(|program| Ok((self.recheck(&program, operation, at)?, program)));
            let (program, fresh, _unit) = match checked {
                Ok(((data, fresh), program)) => {
                    #[cfg(target_os = "linux")]
                    let unit = codex_command_members(&data, commands, command);
                    #[cfg(windows)]
                    let unit = ();
                    if let Some((before, _)) = &before {
                        // Removing an internal child's rollout also removes the only link to its
                        // parent. Replanning alone would miss a surviving database row.
                        let mut listed = data.projects.iter().flat_map(|p| &p.sessions);
                        if let Some(left) = listed.find(|s| reported.contains(&s.id.as_str())) {
                            let reason =
                                format!("{} is still listed after its delete command", left.id);
                            failure = Some((Status::Failed, reason));
                            break;
                        }
                        if !lost_in_codex(operation, before, &data.codex_state).is_empty() {
                            let reason = "it was stopped before its next command";
                            failure = Some((Status::Failed, reason.into()));
                            break;
                        }
                    } else {
                        // Without readable databases, the result could not be checked.
                        let same = |(stamps, _): &(codex::Stamps, _)| {
                            codex::stamps(&data.roots).as_ref() == Some(stamps)
                        };
                        let found = match scanned.take().filter(same) {
                            Some((_, found)) => Ok(found),
                            None => scan(&[operation], &data.roots).map(|mut all| all.remove(0)),
                        };
                        match found {
                            Ok(found) => {
                                #[cfg(target_os = "linux")]
                                {
                                    storage = match cleanup::coordinate(&data) {
                                        Ok(lock) => lock,
                                        Err(reason) => {
                                            return Done::untouched(Status::Skipped, reason);
                                        }
                                    };
                                    if residue::tested(Provider::Codex, program.version)
                                        && operation.shared_changes.iter().any(|effect| {
                                            matches!(effect, SharedEffect::Cleanup(edit)
                                                if edit.format == residue::Format::Marker)
                                        })
                                    {
                                        cleanup = Some(cleanup::Prepared::new(
                                            operation,
                                            &operation.sessions,
                                        ));
                                    }
                                }
                                before = Some((data, found));
                            }
                            Err(reason) => {
                                failure = Some((Status::Failed, reason));
                                break;
                            }
                        }
                    }
                    (program, fresh, unit)
                }
                Err(reason) => {
                    failure = Some((Status::Failed, reason));
                    break;
                }
            };
            let access = self.access;
            #[cfg(windows)]
            let _ = fresh;
            #[cfg(target_os = "linux")]
            if let Err(reason) = linux::codex_closed((access.processes)(), &fresh, &self.plan.roots)
            {
                if at == 0 {
                    return Done::untouched(Status::Skipped, reason);
                }
                failure = Some((Status::Failed, reason));
                break;
            }
            let output = run::run(
                &program.path,
                &command[1..],
                access.folder,
                access.timeout,
                OUTPUT_LIMIT,
            );
            #[cfg(target_os = "linux")]
            if matches!(output.outcome, Outcome::Exited(_)) {
                attempted.extend(_unit);
            }
            failure = problem(&output);
            if failure.is_some() {
                break;
            }
            reported.extend(command.last().map(String::as_str));
        }
        let Some((before, rows)) = before else {
            let reason = failure.map_or("there is nothing to run".into(), |(_, reason)| reason);
            return Done::untouched(Status::Skipped, reason);
        };
        #[cfg(target_os = "linux")]
        let mut marker_results = None;
        #[cfg(target_os = "linux")]
        if let (Some(cleanup), Some(lock)) = (cleanup, storage)
            && !matches!(failure, Some((Status::Unknown, _)))
        {
            self.cache = Cache::default();
            let after = self.collect();
            let gone: Vec<_> = operation
                .sessions
                .iter()
                .filter(|member| {
                    attempted.contains(&member.id)
                        && cleanup::gone(self.plan, &after, member, operation)
                })
                .cloned()
                .collect();
            if !gone.is_empty() && lost_in_codex(operation, &before, &after.codex_state).is_empty()
            {
                marker_results =
                    Some(
                        cleanup.finish(&lock, before.provider, operation, &gone, || {
                            self.verify_cleanup(operation, &gone)
                        }),
                    );
                self.next = None;
            }
        }
        #[cfg(target_os = "linux")]
        let unattempted_gone = {
            let snapshot = self.collect();
            operation.sessions.iter().find(|member| {
                !attempted.contains(&member.id)
                    && cleanup::gone(self.plan, &snapshot, member, operation)
            })
        };
        let after = self.scan_with_next(operation, next, &before.roots);
        let done = verify_codex(operation, &before, &rows, after, &reported, failure);
        #[cfg(target_os = "linux")]
        let mut done = done;
        #[cfg(target_os = "linux")]
        {
            let marker_results = marker_results.unwrap_or_else(|| {
                if done.status != Status::Deleted {
                    return Vec::new();
                }
                operation
                    .shared_changes
                    .iter()
                    .filter_map(|effect| match effect {
                        SharedEffect::Cleanup(edit)
                            if edit.format == residue::Format::Marker && !is_gone(&edit.path) =>
                        {
                            Some(EffectResult::Failed(format!(
                                "{} could not be reverified for removal",
                                edit.path.display()
                            )))
                        }
                        _ => None,
                    })
                    .collect()
            });
            if !marker_results.is_empty() && done.status == Status::Deleted {
                done.status = Status::Partial;
                add_reason(
                    &mut done.reason,
                    "some reviewed capability markers could not be removed",
                );
            }
            done.leftovers.extend(marker_results);
        }
        #[cfg(target_os = "linux")]
        if let Some(member) = unattempted_gone {
            done.surprise = true;
            done.status = Status::Unknown;
            add_reason(
                &mut done.reason,
                &format!(
                    "{} disappeared without a command authorized to delete it",
                    member.id
                ),
            );
        }
        // After anything but a clean deletion, the next one starts with a scan of its own.
        if done.status != Status::Deleted || done.surprise {
            self.next = None;
        }
        done
    }

    /// Scans for both operations at once, and keeps what it found of `next` if no database changed
    /// in the meantime.
    fn scan_with_next(
        &mut self,
        operation: &Operation,
        next: Option<&Operation>,
        roots: &[Root],
    ) -> Result<Found, String> {
        let stamps = codex::stamps(roots);
        let operations: Vec<_> = [operation].into_iter().chain(next).collect();
        let mut found = scan(&operations, roots)?;
        let of_next = found.drain(1..).next();
        if stamps == codex::stamps(roots) {
            self.next = stamps.zip(of_next);
        }
        Ok(found.remove(0))
    }

    /// Moves one session into the archive, or back if `archived` is false.
    fn archive(
        &mut self,
        operation: &Operation,
        id: &str,
        command: &[String],
        archived: bool,
    ) -> Done {
        let selected = [id.to_owned()];
        let request = if archived {
            Request::Archive(&selected)
        } else {
            Request::Unarchive(&selected)
        };
        let checked = self
            .find()
            .and_then(|program| Ok((self.plan_again(&program, &request)?, program)));
        let (before, program) = match checked {
            Ok(((data, fresh), program)) if is_rest(operation, &fresh, 0) => (data, program),
            Ok(_) => {
                return Done::untouched(Status::Skipped, "it has changed since the preview");
            }
            Err(reason) => return Done::untouched(Status::Skipped, reason),
        };
        #[cfg(target_os = "linux")]
        let _storage = match cleanup::coordinate(&before) {
            Ok(lock) => lock,
            Err(reason) => return Done::untouched(Status::Skipped, reason),
        };
        let access = self.access;
        #[cfg(target_os = "linux")]
        if let Err(reason) = linux::codex_closed((access.processes)(), operation, &before.roots) {
            return Done::untouched(Status::Skipped, reason);
        }
        let output = run::run(
            &program.path,
            &command[1..],
            access.folder,
            access.timeout,
            OUTPUT_LIMIT,
        );
        let after = self.collect();
        verify_archive(operation, id, &before, &after, archived, problem(&output))
    }

    fn delete_files(&mut self, operation: &Operation) -> Done {
        let checked = self
            .find()
            .and_then(|program| self.recheck(&program, operation, 0));
        let (before, fresh) = match checked {
            Ok(value) => value,
            Err(reason) => return Done::untouched(Status::Skipped, reason),
        };
        self.delete_files_checked(operation, before, fresh)
    }

    fn delete_files_checked(
        &mut self,
        operation: &Operation,
        before: ProviderData,
        fresh: Operation,
    ) -> Done {
        #[cfg(target_os = "linux")]
        let storage = match self.coordinate(&before) {
            Ok(lock) => lock,
            Err(reason) => return Done::untouched(Status::Skipped, reason),
        };
        #[cfg(windows)]
        let _ = fresh;
        let failure = remove(&operation.files, &operation.folders, self.access.processes)
            .err()
            .map(|reason| (Status::Failed, reason));
        let left = remaining(operation);
        let total = operation.files.len() + operation.folders.len();
        let gone = total - left.len();
        let done = checked_roots(
            operation,
            judge(gone, total, failure, left, lost(operation, &before)),
        );
        if done.surprise && self.plan.batch.is_some() {
            return done;
        }
        #[cfg(target_os = "linux")]
        let mut done = done;
        #[cfg(target_os = "linux")]
        self.finish_claude(
            operation,
            &fresh,
            &before,
            &mut done,
            storage.as_deref(),
            None,
        );
        done
    }

    #[cfg(target_os = "linux")]
    fn finish_claude(
        &mut self,
        operation: &Operation,
        fresh: &Operation,
        before: &ProviderData,
        done: &mut Done,
        storage: Option<&mutation::StorageLock>,
        prepared: Option<cleanup::Prepared>,
    ) {
        let original_status = done.status;
        let purge = matches!(operation.subject, Subject::Project(_));
        if (storage.is_none() || prepared.is_none()) && operation.claude_cleanup.is_empty() {
            if purge && done.status == Status::Deleted {
                add_purge_cleanup(done, remaining_purge_shared(before, operation, false));
            }
            return;
        }
        let after = self.collect();
        let changed_elsewhere = !lost(operation, before).is_empty();
        let gone: Vec<_> = operation
            .sessions
            .iter()
            .filter(|member| {
                !changed_elsewhere
                    && !before.has_other_owner(&member.id)
                    && crate::model::is_session_id(&member.id)
                    && cleanup::gone(self.plan, &after, member, operation)
            })
            .cloned()
            .collect();
        if let (Some(storage), Some(prepared)) = (storage, prepared)
            && !gone.is_empty()
        {
            let mut results = prepared.finish(storage, Provider::Claude, operation, &gone, || {
                self.verify_cleanup(operation, &gone)
            });
            results.extend(remaining_purge_shared(before, operation, true));
            add_purge_cleanup(done, results);
        } else if purge && done.status == Status::Deleted && !operation.sessions.is_empty() {
            add_purge_cleanup(done, remaining_purge_shared(before, operation, false));
        }
        let temp = ready_root(&before.roots, RootKind::ClaudeTemp);
        let temp_lock = temp
            .filter(|root| {
                operation
                    .claude_cleanup
                    .iter()
                    .any(|leaf| leaf.root == *root)
            })
            .and_then(|root| mutation::StorageLock::acquire(&[root]).ok());
        let mut left = Vec::new();
        for leaf in &operation.claude_cleanup {
            if leaf.absent() {
                continue;
            }
            let eligible = storage.is_some()
                && !changed_elsewhere
                && (Some(leaf.root.as_path()) != temp || temp_lock.is_some())
                && claude::cleanup::closed_inventory(&after).is_ok()
                && same_roots(self.plan, &after).is_ok()
                && leaf
                    .owner
                    .as_ref()
                    .map_or(original_status == Status::Deleted, |id| {
                        gone.iter().any(|s| s.id == *id)
                    });
            if !eligible || !fresh.claude_cleanup.contains(leaf) {
                left.push(EffectResult::Kept(format!(
                    "{} stays because cleanup could not be reverified",
                    leaf.path.display()
                )));
            } else if let Err(error) = leaf.remove(self.access.processes) {
                left.push(EffectResult::Failed(format!(
                    "{}: {error}",
                    leaf.path.display()
                )));
            }
        }
        if !left.is_empty() && done.status == Status::Deleted && !done.surprise {
            done.status = Status::Partial;
            add_reason(&mut done.reason, "some reviewed private cleanup remains");
        }
        done.leftovers.extend(left);
    }

    fn purge(
        &mut self,
        operation: &Operation,
        project: &Path,
        command: &[String],
        unit: Option<&batch::Unit>,
    ) -> Done {
        let skipped = |reason: String| Done::untouched(Status::Skipped, reason);
        let access = self.access;
        if command.get(2).map(Path::new) != Some(project) {
            return skipped("the plan names a different project".into());
        }
        // Even a dry run can replace the settings file. Check the shared
        // files before that happens and check again just before --yes.
        if let Err(reason) = preview_closed((access.processes)(), &self.plan.roots) {
            return skipped(reason);
        }
        let program = match self.find() {
            Ok(program) => program,
            Err(reason) => return skipped(reason),
        };
        if unit.is_some()
            && self.plan.batch.as_ref().is_some_and(|review| {
                review.version != program.version
                    || review
                        .program
                        .as_ref()
                        .is_some_and(|path| path != &program.path)
            })
        {
            return Done::drift("the Claude Code program or version changed after review");
        }
        // Refresh the inventory close to the dry run and purge.
        let data = self.collect();
        #[cfg(target_os = "linux")]
        let storage = match self.coordinate(&data) {
            Ok(lock) => lock,
            Err(reason) => return skipped(reason),
        };
        if let Some(unit) = unit {
            if !unit.same_paths(operation) || batch::private_changed(operation) {
                return Done::drift("the project's reviewed files changed after the preview");
            }
            if batch::NativeScope::initial(&data, operation).ok().as_ref() != unit.native.as_ref() {
                return Done::drift(
                    "the project's reviewed settings or prompt records changed after the preview",
                );
            }
        }
        let dry_run = dry_run_locked(&program, &data, project, access.folder, access.timeout);
        if unit.is_some() {
            match (&operation.method, &dry_run) {
                (Method::Purge { dry_run: old, .. }, Ok(new)) if old != new => {
                    return Done::drift("the project's native dry run changed after the preview");
                }
                (_, Err(reason)) => return skipped(reason.clone()),
                _ => {}
            }
        }
        let request = Request::Purge { project, dry_run };
        let (before, fresh) = match self.plan_again(&program, &request) {
            // Everything, also the notes of the dry run and the files of the memory.
            Ok((data, fresh))
                if is_rest(operation, &fresh, 0)
                    && fresh.memory == operation.memory
                    && same_purge_kept(operation, &fresh)
                    && project_settings(operation).eq(project_settings(&fresh))
                    && unit.is_none_or(|unit| {
                        unit.same_paths(&fresh)
                            && fresh.shared_changes == operation.shared_changes
                            && !batch::new_leaves(operation, &fresh)
                            && batch::NativeScope::initial(&data, &fresh).ok().as_ref()
                                == unit.native.as_ref()
                    }) =>
            {
                (data, fresh)
            }
            Ok((_, fresh)) if fresh.method != operation.method => {
                return skipped("the dry run has changed since the preview".into());
            }
            Ok(_) if unit.is_some() => {
                return Done::drift("the project's reviewed effects changed after the preview");
            }
            Ok(_) => return skipped("the project's data has changed since the preview".into()),
            Err(reason) if unit.is_some() => return Done::drift(reason),
            Err(reason) => return skipped(reason),
        };
        let native_survivors = if let Some(unit) = unit {
            match batch::NativeScope::observe(&before, operation) {
                Ok((scope, survivors)) if Some(&scope) == unit.native.as_ref() => Some(survivors),
                _ => return Done::drift("the project's shared records changed before purge"),
            }
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        if let Err(reason) = linux::purge_closed((access.processes)(), operation, &before.roots) {
            return skipped(reason);
        }
        #[cfg(windows)]
        // A purge also removes the data of an open session.
        if let Some(reason) = (access.processes)().claude_running() {
            return skipped(reason.into());
        }
        #[cfg(target_os = "linux")]
        let prepared = residue::tested(before.provider, program.version).then(|| {
            cleanup::Prepared::new(
                operation,
                &residue::claude_members(&before, &operation.sessions),
            )
        });
        let output = run::run(
            &program.path,
            &command[1..],
            access.folder,
            access.timeout,
            OUTPUT_LIMIT,
        );
        // A dry run makes a missing home again and then says that there is no data.
        if let Some(home) = ready_root(&before.roots, RootKind::ClaudeHome)
            && let Err(reason) = readable(home)
        {
            return unchecked_result(reason);
        }
        // Nor may a dry run make the settings again, which would then have no entry.
        if operation.sessions.is_empty()
            && let Err(reason) = claude::entries(&before.roots)
        {
            return unchecked_result(reason.into());
        }
        let left = remaining(operation);
        let total = operation.files.len() + operation.folders.len();
        let gone = total - left.len();

        let failure = problem(&output);
        let mut done = judge(gone, total, failure, left, lost(operation, &before));
        let native_status = done.status;

        if let Some(survivors) = native_survivors {
            match batch::NativeScope::observe(&before, operation) {
                Ok((scope, after)) if survivors.preserved(&after) => {
                    if !matches!(output.outcome, Outcome::NotStarted(_))
                        && native_status == Status::Failed
                        && unit
                            .and_then(|unit| unit.native.as_ref())
                            .is_some_and(|old| &scope != old)
                    {
                        done.status = Status::Partial;
                        add_reason(
                            &mut done.reason,
                            "some reviewed shared records were removed",
                        );
                    }
                }
                _ => {
                    done.status = Status::Unknown;
                    done.surprise = true;
                    add_reason(
                        &mut done.reason,
                        "the surviving project settings or prompt records could not be verified",
                    );
                }
            }
        }

        if unit.is_some() && done.surprise {
            return checked_roots(operation, done);
        }

        #[cfg(target_os = "linux")]
        self.finish_claude(
            operation,
            &fresh,
            &before,
            &mut done,
            storage.as_deref(),
            prepared,
        );
        #[cfg(windows)]
        let _ = fresh;
        #[cfg(windows)]
        if done.status == Status::Deleted && !operation.sessions.is_empty() {
            add_purge_cleanup(&mut done, remaining_purge_shared(&before, operation, false));
        }

        let again = |path| {
            if before.entries.is_ok() {
                claude::entries(&before.roots).map_err(str::to_owned)?;
            }
            #[cfg(target_os = "linux")]
            linux::shared_paths(&before.roots)
                .and_then(|shared| linux::closed((access.processes)(), &[], None, &shared))?;
            #[cfg(windows)]
            if let Some(reason) = (access.processes)().claude_running() {
                return Err(reason.into());
            }
            run_dry_run(&program, path, access.folder, access.timeout)
        };
        let started = !matches!(output.outcome, Outcome::NotStarted(_));
        if matches!(native_status, Status::Failed | Status::Partial) && started {
            // The purge can have removed only what the inventory does not list.
            let now = again(project).and_then(|output| parse_dry_run(&output));
            let same = matches!((&operation.method, &now),
                (Method::Purge { dry_run, .. }, Ok(now)) if dry_run == now);
            if done.status == Status::Failed && !same {
                done.status = Status::Partial;
                done.reason += "; some of the project's other data is gone or cannot be checked";
            }
            if done.status == Status::Partial
                && let Ok(now) = now
            {
                done.leftovers.extend(still_there(&now, project));
                if unit.is_none() {
                    add_reason(&mut done.reason, &how_to_finish(project));
                }
            }
        } else if native_status == Status::Deleted {
            // Claude Code can leave the entry and the prompts of another spelling of the path, and
            // its dry run then says that nothing is left.
            let mut spellings = vec![purge_path(project)];
            let sessions = operation.sessions.iter();
            let entries = before.entries.iter().flatten().map(Path::new);
            for other in sessions
                .filter_map(|s| s.project.as_deref())
                .chain(entries)
                .filter(|other| key(other) == key(project))
                .map(purge_path)
            {
                if !spellings.contains(&other) {
                    spellings.push(other);
                }
            }
            let (mut still, mut unchecked) = (Vec::new(), None);
            for path in &spellings {
                let output = again(path);
                let notes = output.as_ref().ok();
                if let Some(notes) = notes.and_then(|o| nothing_left(o, path, &before.roots)) {
                    for note in notes
                        .iter()
                        .map(|note| EffectResult::Unverified(format!("Claude Code says: {note}")))
                    {
                        if !done.leftovers.contains(&note) {
                            done.leftovers.push(note);
                        }
                    }
                    continue;
                }
                match output.and_then(|output| parse_dry_run(&output)) {
                    Ok(now) => still.extend(still_there(&now, path)),
                    Err(reason) => unchecked = Some(reason),
                }
            }
            match (&before.entries, claude::entries(&before.roots)) {
                // The plan said that they are unknown.
                (Err(_), _) => {}
                (Ok(_), Err(reason)) => unchecked = Some(reason.into()),
                (Ok(_), Ok(now)) => {
                    let own = now.iter().filter(|k| key(Path::new(k)) == key(project));
                    for entry in own {
                        if !still.iter().any(|line| line.to_string().contains(entry)) {
                            still.push(EffectResult::Failed(format!(
                                "projects[\"{entry}\"] is still in .claude.json"
                            )));
                        }
                    }
                }
            }
            if !still.is_empty() {
                done.status = Status::Partial;
                done.surprise = true;
                let reason = "not everything was removed from the shared files";
                add_reason(&mut done.reason, reason);
                if unit.is_none() {
                    add_reason(&mut done.reason, &how_to_finish(project));
                }
                done.leftovers.extend(still);
            }
            if let Some(reason) = unchecked {
                done.status = Status::Unknown;
                done.surprise = true;
                let reason = format!("the result cannot be checked: {reason}");
                add_reason(&mut done.reason, &reason);
                if let Some(copies) = kept_copies(operation) {
                    add_reason(&mut done.reason, &copies);
                }
                let unchecked = "the prompts and the settings entry were not checked";
                done.leftovers
                    .push(EffectResult::Unverified(unchecked.into()));
            }
        }
        if unit.is_some()
            && !done.surprise
            && let Ok(scope) = batch::NativeScope::read(&before, operation)
        {
            let (settings, prompts, incomplete) = scope.remaining();
            if native_status == Status::Deleted && (settings != 0 || prompts != 0 || incomplete) {
                done.status = if incomplete {
                    Status::Unknown
                } else {
                    Status::Partial
                };
                done.surprise = true;
                if incomplete {
                    let reason = "the project's prompt history could not be checked completely";
                    add_reason(&mut done.reason, reason);
                    done.leftovers.push(EffectResult::Unverified(reason.into()));
                }
                if settings != 0 || prompts != 0 {
                    let remaining = format!(
                        "{settings} reviewed settings entries and {prompts} reviewed prompt records remain"
                    );
                    add_reason(&mut done.reason, &remaining);
                    done.leftovers.push(EffectResult::Failed(remaining));
                }
            }
        }
        checked_roots(operation, done)
    }
}

#[cfg(target_os = "linux")]
fn codex_command_members(
    data: &ProviderData,
    commands: &[Vec<String>],
    command: &[String],
) -> Vec<String> {
    let Some(id) = command.last() else {
        return Vec::new();
    };
    let graph = plan::Graph::new(data);
    let mut queue = vec![id.as_str()];
    let mut seen = HashSet::new();
    while let Some(next) = queue.pop() {
        if seen.insert(next) {
            queue.extend(
                graph
                    .children_of(next)
                    .into_iter()
                    .filter(|(child, role)| {
                        *role == plan::Role::Subagent
                            && !commands
                                .iter()
                                .any(|c| c.last().is_some_and(|s| s == child))
                    })
                    .map(|(child, _)| child),
            );
        }
    }
    seen.into_iter().map(str::to_owned).collect()
}

fn add_purge_cleanup(done: &mut Done, leftovers: Vec<EffectResult>) {
    if !leftovers.is_empty() {
        if done.status == Status::Deleted
            && leftovers
                .iter()
                .any(|effect| matches!(effect, EffectResult::Failed(_)))
        {
            done.status = Status::Partial;
            add_reason(
                &mut done.reason,
                "some shared data remains or could not be verified",
            );
        }
        done.leftovers.extend(leftovers);
    }
}

fn remaining_purge_shared(
    data: &ProviderData,
    operation: &Operation,
    unplanned_only: bool,
) -> Vec<EffectResult> {
    residue::purge_paths(&data.roots)
        .into_iter()
        .filter_map(|(path, format)| {
            let planned = operation.shared_changes.iter().any(|effect| {
                matches!(effect,
                SharedEffect::Cleanup(edit) if edit.path == path && edit.format == format)
            });
            if unplanned_only && planned {
                return None;
            }
            match residue::inspect(&path, format, &operation.sessions) {
                Ok(rows) if rows.is_empty() => None,
                Ok(rows) => {
                    let detail = format!("{} record(s) remain in {}", rows.len(), path.display());
                    Some(if planned {
                        EffectResult::Failed(detail)
                    } else {
                        EffectResult::Kept(detail)
                    })
                }
                Err(error) => {
                    let detail = format!(
                        "{} could not be checked for remaining data ({error})",
                        path.display()
                    );
                    Some(if planned {
                        EffectResult::Failed(detail)
                    } else {
                        EffectResult::Unverified(detail)
                    })
                }
            }
        })
        .collect()
}

/// The settings entry and the prompts that a later dry run still lists.
fn still_there(now: &DryRun, path: &Path) -> Vec<EffectResult> {
    let line = |item| EffectResult::Failed(format!("{item} still has data of {}", path.display()));
    now.shared().map(line).collect()
}

/// Whether the operation archives (`true`) or unarchives (`false`) a session.
fn archives(method: &Method) -> Option<bool> {
    let Method::Run(commands) = method else {
        return None;
    };
    match commands.first()?.get(3)?.as_str() {
        "archive" => Some(true),
        "unarchive" => Some(false),
        _ => None,
    }
}

/// The length of what is there now, without following links. Something that is gone has none.
fn size(path: &Path) -> io::Result<u64> {
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        metadata => metadata?,
    };
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }
    fs::read_dir(path)?.map(|entry| size(&entry?.path())).sum()
}

fn space(operation: &Operation) -> Option<u64> {
    check_roots(operation).ok()?;
    let files = operation
        .files
        .iter()
        .chain(
            operation
                .deferred_results
                .iter()
                .flat_map(|effect| &effect.files),
        )
        .map(|planned| size(&planned.file.path));
    #[cfg(target_os = "linux")]
    let files = files.chain(
        operation
            .claude_cleanup
            .iter()
            .map(claude::cleanup::Leaf::current_size),
    );
    files.sum::<io::Result<u64>>().ok()
}

/// What carries the ID of a deleted session but is not proven to be only its own, such as a copy of
/// the transcript that Claude Code set aside.
fn kept_copies(operation: &Operation) -> Option<String> {
    let kept = operation.kept.iter().map(|kept| &kept.path);
    let copies: Vec<_> = kept
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let mut sessions = operation.sessions.iter();
            sessions.any(|session| name.starts_with(&session.id)) && !is_gone(path)
        })
        .map(|path| path.display().to_string())
        .collect();
    (!copies.is_empty()).then(|| {
        let copies = copies.join(", ");
        format!("kept, and can hold the whole conversation: {copies}")
    })
}

/// Whether `fresh` is what is left of the plan after the first `done` commands.
fn is_rest(planned: &Operation, fresh: &Operation, done: usize) -> bool {
    let same_method = match (&planned.method, &fresh.method) {
        (Method::Run(all), Method::Run(rest)) => all.get(done..) == Some(rest),
        (planned, fresh) => planned == fresh,
    };
    let complete = done > 0
        || (
            planned.sessions.len(),
            planned.files.len(),
            planned.folders.len(),
        ) == (fresh.sessions.len(), fresh.files.len(), fresh.folders.len());
    planned.subject == fresh.subject
        && same_method
        && complete
        && fresh.sessions.iter().all(|s| planned.sessions.contains(s))
        && fresh.files.iter().all(|file| planned.files.contains(file))
        && fresh.folders.iter().all(|f| planned.folders.contains(f))
}

fn project_settings(operation: &Operation) -> impl Iterator<Item = &SharedEffect> {
    operation
        .shared_changes
        .iter()
        .filter(|effect| matches!(effect, SharedEffect::ClaudeProjectSettings { .. }))
}

fn same_purge_kept(planned: &Operation, fresh: &Operation) -> bool {
    #[cfg(target_os = "linux")]
    {
        let legacy = |entry: &&crate::model::Kept| entry.reason != claude::TASK_OUTPUT_LINKS;
        planned
            .kept
            .iter()
            .filter(legacy)
            .eq(fresh.kept.iter().filter(legacy))
    }
    #[cfg(windows)]
    {
        planned.kept == fresh.kept
    }
}

/// Deletes the files one by one, then the empty folders, and stops at the first problem.
fn remove(
    files: &[PlannedFile],
    folders: &[PlannedFolder],
    processes: &dyn Fn() -> Processes,
) -> Result<(), String> {
    for (at, file) in files.iter().enumerate() {
        // The last file is the transcript. It stays if Claude Code was started in the meantime or
        // anything appeared in the session's folders.
        let last = at + 1 == files.len();
        #[cfg(target_os = "linux")]
        linux::closed(processes(), &files[at..], None, &[])?;
        #[cfg(windows)]
        if last && let Some(reason) = processes().claude_running() {
            return Err(reason.into());
        }
        check_paths(slice::from_ref(file), if last { folders } else { &[] })?;
        // Windows has no delete that also checks the file, so a very small gap remains here.
        let path = &file.file.path;
        fs::remove_file(path).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    for folder in folders {
        #[cfg(target_os = "linux")]
        linux::closed(processes(), &[], None, &[])?;
        check_paths(&[], slice::from_ref(folder))?;
        // Works only on an empty folder.
        fs::remove_dir(&folder.path)
            .map_err(|error| format!("{}: {error}", folder.path.display()))?;
    }
    Ok(())
}

/// A path below a root that is gone or cannot be read, such as a drive that was disconnected, is
/// not a deleted one.
fn check_roots(operation: &Operation) -> Result<(), String> {
    let files = operation.files.iter().map(|planned| &planned.root);
    let folders = operation.folders.iter().map(|planned| &planned.root);
    let roots: BTreeSet<_> = files.chain(folders).collect();
    roots.into_iter().try_for_each(|root| readable(root))
}

fn readable(root: &Path) -> Result<(), String> {
    fs::read_dir(root)
        .map(drop)
        .map_err(|error| format!("{} cannot be read: {error}", root.display()))
}

fn unchecked_result(reason: String) -> Done {
    Done {
        status: Status::Unknown,
        reason: format!("the result cannot be checked: {reason}"),
        leftovers: Vec::new(),
        surprise: true,
    }
}

/// Call it after everything else was checked.
fn checked_roots(operation: &Operation, done: Done) -> Done {
    match check_roots(operation) {
        Ok(()) => done,
        Err(reason) => unchecked_result(reason),
    }
}

/// Only a clear answer counts: a path that cannot be checked is still there.
fn is_gone(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn file_remaining(path: &Path) -> Option<EffectResult> {
    let detail = || format!("{} is still there", path.display());
    match fs::symlink_metadata(path) {
        Ok(_) => Some(EffectResult::Failed(detail())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(EffectResult::Unverified(format!(
            "{} cannot be checked",
            path.display()
        ))),
    }
}

/// The planned files and folders that still exist.
fn remaining(operation: &Operation) -> Vec<EffectResult> {
    let files = operation.files.iter().map(|planned| &planned.file.path);
    let folders = operation.folders.iter().map(|planned| &planned.path);
    files
        .chain(folders)
        .filter_map(|path| file_remaining(path))
        .collect()
}

/// What the plan did not name and is gone too.
fn lost(operation: &Operation, before: &ProviderData) -> Vec<String> {
    let own: HashSet<_> = operation.sessions.iter().map(|s| s.id.as_str()).collect();
    let sessions = before.projects.iter().flat_map(|project| &project.sessions);
    let others = sessions.filter(|session| !own.contains(session.id.as_str()));
    let files = others
        .flat_map(|session| &session.files)
        .map(|file| &file.path);
    let planned: HashSet<_> = operation.files.iter().map(|f| &f.file.path).collect();
    let memories = before.memories.iter().flat_map(|memory| &memory.files);
    let memories = memories
        .map(|file| &file.path)
        .filter(|path| !planned.contains(path));
    files
        .chain(memories)
        .chain(operation.kept.iter().map(|kept| &kept.path))
        .filter(|path| is_gone(path))
        .map(|path| format!("{} is gone too, which the plan did not say", path.display()))
        .collect()
}

/// The same, with the sessions that only Codex's database lists.
fn lost_in_codex(operation: &Operation, before: &ProviderData, now: &codex::State) -> Vec<String> {
    let own = operation.sessions.iter().map(|s| s.id.as_str());
    let expected: HashSet<_> = own
        .chain(now.threads.iter().map(|t| t.id.as_str()))
        .collect();
    let threads = before.codex_state.threads.iter().map(|t| t.id.as_str());
    let mut lost = lost(operation, before);
    lost.extend(
        threads
            .filter(|id| !expected.contains(id))
            .map(|id| format!("Codex's database no longer lists {id}, which is not in the plan")),
    );
    lost
}

/// `gone` of `total` parts are gone. `left` and `lost` are everything else that was found.
fn judge(
    gone: usize,
    total: usize,
    failure: Option<(Status, String)>,
    left: Vec<EffectResult>,
    lost: Vec<String>,
) -> Done {
    // Without files, only the program says that something failed.
    let complete = gone == total && left.is_empty() && (total > 0 || failure.is_none());
    let unknown = matches!(failure, Some((Status::Unknown, _)));
    let status = if unknown || (cfg!(target_os = "linux") && complete && failure.is_some()) {
        Status::Unknown
    } else if complete {
        Status::Deleted
    } else if gone == 0 {
        Status::Failed
    } else {
        Status::Partial
    };
    // A failure that left something behind is a normal result. Anything else is not.
    let surprise = unknown || !lost.is_empty() || complete == failure.is_some();
    let mut reasons: Vec<_> = failure.into_iter().map(|(_, reason)| reason).collect();
    if !complete && reasons.is_empty() {
        reasons.push("the deletion ended without an error, but something is still there".into());
    }
    if let Some(first) = lost.first() {
        let more = match lost.len() - 1 {
            0 => String::new(),
            more => format!(" (and {more} more)"),
        };
        reasons.push(format!("{first}{more}"));
    }
    Done {
        status,
        reason: reasons.join("; "),
        leftovers: left,
        surprise,
    }
}

/// Compares the session in both inventories. Both the files and the database must have moved it.
fn verify_archive(
    operation: &Operation,
    id: &str,
    before: &ProviderData,
    after: &ProviderData,
    archived: bool,
    failure: Option<(Status, String)>,
) -> Done {
    // Only this session in the list, in one place, with the planned files.
    let place = |data: &ProviderData| {
        let sessions = data.projects.iter().flat_map(|project| &project.sessions);
        let sessions: Vec<_> = sessions.filter(|session| session.id == id).collect();
        let threads: Vec<_> = data
            .codex_state
            .threads
            .iter()
            .filter(|t| t.id == id)
            .collect();
        let ([session], [thread]) = (sessions.as_slice(), threads.as_slice()) else {
            return None;
        };
        let folder = if session.archived {
            "archived_sessions"
        } else {
            "sessions"
        };
        let folder = ready_root(&data.roots, RootKind::CodexHome)?.join(folder);
        let together = session.files.iter().all(|f| f.path.starts_with(&folder));
        let named = |a: &Path, b: &Path| {
            Path::new(&unpacked(a)).file_name() == Path::new(&unpacked(b)).file_name()
        };
        let same = session.files.len() == operation.files.len()
            && session.files.iter().all(|file| {
                operation.files.iter().any(|planned| {
                    let planned = &planned.file;
                    // Codex can compress a file at any time. The size says nothing then.
                    let packed = planned.path.extension() != file.path.extension();
                    named(&planned.path, &file.path) && (packed || planned.size == file.size)
                })
            });
        let path = unpacked(&thread.rollout_path);
        let linked = session
            .files
            .iter()
            .any(|file| unpacked(&file.path) == path);
        (same && linked && together && session.archived == thread.archived)
            .then_some(session.archived)
    };
    let place = place(after);
    let (moved, stayed) = (place == Some(archived), place == Some(!archived));

    let listed = |data: &ProviderData| -> BTreeSet<(String, bool)> {
        let sessions = data.projects.iter().flat_map(|project| &project.sessions);
        let others = sessions.filter(|session| session.id != id);
        others.map(|s| (s.id.clone(), s.archived)).collect()
    };
    let now = listed(after);
    let mut reasons: Vec<_> = failure.iter().map(|(_, reason)| reason.clone()).collect();
    if !moved && !stayed {
        reasons.push("the session files and Codex's database do not show one clear place".into());
    } else if stayed && failure.is_none() {
        reasons.push("the program ended without an error, but the session did not move".into());
    }
    // An incomplete inventory proves nothing.
    let unseen = after.notes.iter().find(|note| !before.notes.contains(note));
    reasons.extend(unseen.map(|note| format!("the result cannot be checked: {note}")));
    let changed: Vec<_> = listed(before).difference(&now).cloned().collect();
    reasons.extend(
        changed.iter().map(|(other, _)| {
            format!("{other} is gone or has moved too, which the plan did not say")
        }),
    );

    let unknown = unseen.is_some() || matches!(failure, Some((Status::Unknown, _)));
    let status = match (unknown, moved, stayed) {
        (true, ..) => Status::Unknown,
        (_, true, _) if cfg!(target_os = "linux") && failure.is_some() => Status::Unknown,
        (_, true, _) if archived => Status::Archived,
        (_, true, _) => Status::Unarchived,
        (_, _, true) => Status::Failed,
        _ => Status::Partial,
    };
    // Only a clean move and a clean refusal were predicted.
    let predicted = moved && failure.is_none() || stayed && failure.is_some();
    Done {
        status,
        reason: reasons.join("; "),
        leftovers: Vec::new(),
        surprise: unknown || !changed.is_empty() || !predicted,
    }
}

/// Codex's databases and the versions that KLeaner was tested with. `true` if rows can stay.
const DATABASES: [(&str, u32, bool); 7] = [
    ("state", 5, false),
    ("thread_history", 1, false),
    ("goals", 1, false),
    ("queue", 1, false),
    ("turn_metadata", 1, true),
    ("memories", 1, true),
    // Codex can log the deletion itself, in one row.
    ("logs", 2, false),
];

/// Whether the rows of one session in one table can stay. A file that is not one of `DATABASES`,
/// such as the desktop app's, never decides whether the session is deleted.
fn can_stay(database: &Path, count: usize) -> bool {
    let Some((kind, version, tested, stays)) = known_database(database) else {
        return true;
    };
    // Codex does not clean the databases of its older versions.
    stays || version < tested || kind == "logs" && count == 1
}

/// Kind, version, tested version and whether rows can stay.
fn known_database(path: &Path) -> Option<(&str, u32, u32, bool)> {
    let (kind, version) = path.file_stem()?.to_str()?.rsplit_once('_')?;
    let (_, tested, stays) = DATABASES.iter().find(|(name, ..)| *name == kind)?;
    Some((kind, version.parse().ok()?, *tested, *stays))
}

/// What the databases still have of one operation.
struct Found {
    /// The ID and the description of rows that say the session is still there.
    unexpected: Vec<(String, String)>,
    leftovers: Vec<EffectResult>,
    /// By database, table and ID, only where Codex does not remove rows by itself.
    counts: HashMap<(PathBuf, String, String), usize>,
}

/// One result for each operation. Each file is read once.
fn scan(operations: &[&Operation], roots: &[Root]) -> Result<Vec<Found>, String> {
    let sessions = operations.iter().flat_map(|operation| &operation.sessions);
    let ids: Vec<_> = sessions.map(|session| session.id.as_str()).collect();
    let databases = codex::rows(roots, &ids)?;
    let found = operations.iter().map(|o| found(o, &databases));
    found.collect()
}

fn found(operation: &Operation, databases: &[codex::Database]) -> Result<Found, String> {
    let (mut unexpected, mut leftovers) = (Vec::new(), Vec::new());
    let mut counts = HashMap::new();
    for database in databases {
        let rows = match &database.rows {
            Ok(rows) => rows,
            Err(reason) if known_database(&database.path).is_none() => {
                leftovers.push(EffectResult::Unverified(reason.clone()));
                continue;
            }
            Err(reason) => return Err(reason.clone()),
        };
        let kind = known_database(&database.path).map(|(kind, ..)| kind);
        let steady = matches!(kind, Some("state" | "thread_history" | "goals" | "queue"));
        let own = |row: &&codex::Rows| operation.sessions.iter().any(|s| s.id == row.id);
        for codex::Rows { id, table, count } in rows.iter().filter(own) {
            let file = database.path.display();
            let line = format!("{count} row(s) of {id} in {file}, table {table}");
            if can_stay(&database.path, *count) {
                leftovers.push(EffectResult::Kept(line));
            } else {
                unexpected.push((id.clone(), line));
            }
            if steady {
                let place = (database.path.clone(), table.clone(), id.clone());
                counts.insert(place, *count);
            }
        }
    }
    Ok(Found {
        unexpected,
        leftovers,
        counts,
    })
}

fn verify_codex(
    operation: &Operation,
    before: &ProviderData,
    rows: &Found,
    after: Result<Found, String>,
    reported: &[&str],
    failure: Option<(Status, String)>,
) -> Done {
    let uncertain = |reason: String| {
        let failure = failure.iter().map(|(_, reason)| reason.clone());
        let reasons: Vec<_> = failure
            .chain([format!("the result cannot be checked: {reason}")])
            .collect();
        Done {
            status: Status::Unknown,
            reason: reasons.join("; "),
            leftovers: remaining(operation),
            surprise: true,
        }
    };
    let state = match codex::state(&before.roots) {
        Ok(state) => state,
        Err(reason) => return uncertain(reason),
    };
    let known: HashSet<_> = state.threads.iter().map(|t| t.id.as_str()).collect();

    let Found {
        unexpected,
        leftovers,
        counts,
    } = match after {
        Ok(found) => found,
        Err(reason) => return uncertain(reason),
    };
    let (mut gone, mut torn, mut denied) = (HashSet::new(), false, false);
    let mut left = Vec::new();
    for session in &operation.sessions {
        let id = session.id.as_str();
        let own = |path: &Path| {
            let name = path.file_name().and_then(OsStr::to_str);
            name.and_then(codex::thread_id) == Some(id)
        };
        let files = operation.files.iter().map(|planned| &planned.file.path);
        let files: Vec<_> = files.filter(|path| own(path)).collect();
        let present: Vec<_> = files
            .iter()
            .filter_map(|path| file_remaining(path))
            .collect();
        let rows: Vec<_> = unexpected.iter().filter(|(of, _)| of == id).collect();
        if present.is_empty() && rows.is_empty() {
            gone.insert(id);
        } else {
            // It was refused as a whole, or something of it is gone.
            torn |= present.len() < files.len() || !known.contains(id);
            denied |= reported.contains(&id);
        }
        left.extend(present);
        left.extend(
            rows.into_iter()
                .map(|(_, line)| EffectResult::Failed(line.clone())),
        );
    }

    let fewer = rows.counts.iter().any(|(place, count)| {
        let (path, _, id) = place;
        // A row of `state` can also name another session, and goes with that one.
        let shared = known_database(path).is_some_and(|(kind, ..)| kind == "state");
        !gone.contains(id.as_str())
            && (gone.is_empty() || !shared)
            && counts.get(place).is_none_or(|now| now < count)
    });
    torn |= fewer;

    let lost = lost_in_codex(operation, before, &state);
    let mut done = judge(gone.len(), operation.sessions.len(), failure, left, lost);
    if fewer {
        let reason = "some of its rows in Codex's databases are gone";
        add_reason(&mut done.reason, reason);
    }
    if torn && done.status == Status::Failed {
        done.status = Status::Partial;
    }
    done.surprise |= torn || denied;
    done.leftovers.extend(leftovers);
    if let Some(home) = ready_root(&before.roots, RootKind::CodexHome) {
        let index = home.join("session_index.jsonl");
        let index = index.display();
        match codex::names(home) {
            Ok(names) => {
                let ids = operation.sessions.iter().map(|s| &s.id);
                let listed = ids.filter(|id| names.contains_key(*id));
                done.leftovers.extend(
                    listed.map(|id| {
                        EffectResult::Kept(format!("{index} still has an entry for {id}"))
                    }),
                );
            }
            Err(error) => done.leftovers.push(EffectResult::Unverified(format!(
                "{index} cannot be read: {error}"
            ))),
        }
    }
    checked_roots(operation, done)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{
        model::Provider,
        plan::{
            Plan, Version,
            tests::{A, B, C, D, Fixture, ids, tested, write},
        },
        proc::tests::{claude_app, claude_terminal, none},
        run::tests::build,
        store::tests::junction,
    };
    use std::{
        cell::Cell,
        sync::OnceLock,
        time::{Instant, SystemTime},
    };

    /// Does what the file with the name of its last argument says, line by line. The file is in the
    /// folder in which the program runs.
    const FAKE: &str = r#"
use std::{env, fs, io::Write, process::exit, thread::sleep, time::Duration};

fn main() {
    let folder = env::current_dir().unwrap();
    let args: Vec<String> = env::args().skip(1).collect();
    let mut log = fs::File::options().append(true).create(true).open(folder.join("log")).unwrap();
    writeln!(log, "{}", args.join(" ")).unwrap();
    let script = folder.join(format!("{}.txt", args.last().unwrap()));
    for line in fs::read_to_string(script).unwrap().lines() {
        let parts: Vec<&str> = line.split('|').collect();
        match parts[0] {
            "show" => print!("{}", fs::read_to_string(parts[1]).unwrap()),
            "remove" => fs::remove_file(parts[1]).unwrap(),
            "remove folder" => fs::remove_dir_all(parts[1]).unwrap(),
            "rename" => fs::rename(parts[1], parts[2]).unwrap(),
            "copy" => drop(fs::copy(parts[1], parts[2]).unwrap()),
            "" => {}
            "sleep" => sleep(Duration::from_secs(60)),
            "complain" => {
                eprint!("{}", fs::read_to_string(parts[1]).unwrap());
                exit(1);
            }
            "fail" => {
                eprintln!("Error: refused\n");
                exit(1);
            }
            _ => exit(99),
        }
    }
}
"#;

    type OnFind = Box<dyn Fn(&Fixture, usize)>;

    pub struct Lab {
        pub fixture: Fixture,
        processes: Cell<fn() -> Processes>,
        /// Claude Code is started after this number of process lists.
        claude_after: usize,
        pub version: Cell<Version>,
        timeout: Duration,
        /// The user stops the batch when this number of operations has ended.
        stop_after: usize,
        /// Called each time that the program is looked up, with the number of earlier calls.
        on_find: OnFind,
        /// From the plan to its execution, as in the window.
        cache: Cell<Cache>,
    }

    impl Lab {
        fn new() -> Self {
            let fixture = Fixture::new();
            fs::create_dir(fixture.path("bin")).unwrap();
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::PermissionsExt;
                // Compile once, but give each fixture its own disposable executable.
                static PROGRAM: OnceLock<Vec<u8>> = OnceLock::new();
                let path = fixture.path("bin/claude.exe");
                let bytes = PROGRAM.get_or_init(|| {
                    let dir = tempfile::tempdir().unwrap();
                    fs::read(build(dir.path(), FAKE)).unwrap()
                });
                fs::write(&path, bytes).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self {
                fixture,
                processes: Cell::new(none),
                claude_after: usize::MAX,
                version: Cell::new(plan::TESTED_CLAUDE[1]),
                timeout: Duration::from_secs(30),
                stop_after: usize::MAX,
                on_find: Box::new(|_, _| {}),
                cache: Cell::default(),
            }
        }

        /// A batch on Codex sessions, each on its own.
        pub fn codex(sessions: &[&str]) -> Self {
            let lab = Self::new();
            lab.version.set(plan::TESTED_CODEX[1]);
            for id in sessions {
                lab.fixture.codex(id, false, "", "");
            }
            lab
        }

        pub fn script(&self, name: &str, lines: &[String]) {
            write(
                &self.fixture.path(&format!("bin/{name}.txt")),
                &(lines.join("\n") + "\n"),
            );
        }

        /// What Codex does for this session: `gone` lose their files, `rows` their rows. The
        /// databases of earlier calls must have been left as they are here.
        pub fn deletes(&self, id: &str, gone: &[&str], rows: &[&str]) {
            let mut lines: Vec<_> = gone
                .iter()
                .map(|id| format!("remove|{}", self.fixture.rollout(id).display()))
                .collect();
            let state = self.fixture.path("databases/state_5.sqlite");
            let after = self.fixture.path(&format!("bin/{id}.sqlite"));
            fs::copy(&state, &after).unwrap();
            let database = rusqlite::Connection::open(&after).unwrap();
            for id in rows {
                for sql in [
                    "DELETE FROM threads WHERE id = ?1",
                    "DELETE FROM thread_spawn_edges WHERE ?1 IN (parent_thread_id, child_thread_id)",
                ] {
                    database.execute(sql, [id]).unwrap();
                }
            }
            lines.push(format!("copy|{}|{}", after.display(), state.display()));
            self.script(id, &lines);
        }

        fn plan(&self, request: Request) -> Plan {
            let provider = match self.version.get().0 {
                0 => Provider::Codex,
                _ => Provider::Claude,
            };
            let mut cache = self.cache.take();
            let data = inventory::collect_one(&self.fixture.env(), provider, &mut cache, none);
            self.cache.set(cache);
            let plan = tested(&data, request);
            assert_eq!(plan.blocked, []);
            plan
        }

        pub fn program(&self) -> Program {
            Program {
                #[cfg(target_os = "linux")]
                path: self.fixture.path("bin/claude.exe"),
                #[cfg(windows)]
                path: {
                    // Windows scans every new executable. Share one across all labs.
                    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
                    PROGRAM
                        .get_or_init(|| {
                            let folder = std::env::current_exe().unwrap().with_file_name("fake");
                            fs::create_dir_all(&folder).unwrap();
                            build(&folder, FAKE)
                        })
                        .clone()
                },
                version: Some(self.version.get()),
            }
        }

        fn execute(&self, plan: &Plan) -> Vec<ItemResult> {
            let plan = plan
                .confirm(&[Acknowledgement::ProjectPurge, Acknowledgement::NewerVersion])
                .unwrap();
            let calls = Cell::new(0);
            let find = || {
                (self.on_find)(&self.fixture, calls.replace(calls.get() + 1));
                Ok(self.program())
            };
            let lists = Cell::new(0);
            let processes = || {
                if lists.replace(lists.get() + 1) < self.claude_after {
                    (self.processes.get())()
                } else {
                    claude_terminal()
                }
            };
            let access = Access {
                env: &self.fixture.env(),
                processes: &processes,
                find: &find,
                folder: &self.fixture.path("bin"),
                timeout: self.timeout,
                proceed: &|results| results.len() < self.stop_after,
            };
            execute(plan, &access, self.cache.take())
        }

        fn delete(&self, sessions: &[&str]) -> Vec<ItemResult> {
            self.execute(&self.plan(Request::Delete(&ids(sessions))))
        }

        /// The arguments of every start, without `--disable=plugins --no-daemon delete --force`.
        pub fn log(&self) -> Vec<String> {
            let log = fs::read_to_string(self.fixture.path("bin/log")).unwrap_or_default();
            let lines = log.lines().map(|line| {
                let id = line.strip_prefix("--disable=plugins --no-daemon delete --force ");
                id.unwrap_or(line).to_owned()
            });
            lines.collect()
        }

        fn dry_run(&self) -> Result<DryRun, String> {
            let project = self.fixture.path("my app");
            let folder = self.fixture.path("bin");
            let [_, data] = self.fixture.collect();
            dry_run(&self.program(), &data, &project, &folder, self.timeout)
        }

        fn purge(&self, dry_run: Result<DryRun, String>) -> Plan {
            let project = &self.fixture.path("my app");
            self.plan(Request::Purge { project, dry_run })
        }
    }

    fn statuses(results: &[ItemResult]) -> Vec<Status> {
        results.iter().map(|result| result.status).collect()
    }

    #[track_caller]
    fn assert_reason(result: &ItemResult, reason: &str) {
        assert!(result.reason.contains(reason), "{result:?}");
    }

    use Status::*;

    fn project_session(fixture: &Fixture, name: &str, id: &str) -> PathBuf {
        let project = fixture.path(name);
        fs::create_dir_all(&project).unwrap();
        let folder = claude::folder_name(&project);
        let path = fixture.home(&format!("projects/{folder}/{id}.jsonl"));
        write(
            &path,
            &format!(
                "{}\n",
                serde_json::json!({"type": "user", "sessionId": id, "cwd": project})
            ),
        );
        path
    }

    fn project_batch(lab: &Lab, selection: &batch::Selection, dry_runs: &batch::DryRuns) -> Plan {
        let [_, data] = lab.fixture.collect();
        tested(
            &data,
            Request::PurgeBatch {
                selection,
                dry_runs,
            },
        )
    }

    #[test]
    fn project_batch_expansion_is_explicit_and_includes_hidden_sessions() {
        let lab = Lab::new();
        let members: Vec<_> = (0..17)
            .map(|n| format!("00000000-0000-4000-8000-{n:012x}"))
            .collect();
        let mut selection = batch::Selection::default();
        for (at, id) in members.iter().enumerate() {
            let name = ["outer", "outer/child", "other"][at % 3];
            project_session(&lab.fixture, name, id);
            if at != 0 {
                selection.selected.push(id.clone());
            }
            if at != 1 {
                selection.visible.insert(id.clone());
            }
            selection.projects.insert(
                lab.fixture.path(name),
                batch::Choice::Verified(batch::Whole::Selected),
            );
        }
        let dry_runs = batch::DryRuns::new();
        let review = project_batch(&lab, &selection, &dry_runs);
        assert_eq!(review.operations.len(), 11);
        assert_eq!(review.blocked.len(), 1);
        let rows = &review.batch.as_ref().unwrap().projects;
        assert_eq!(rows[0].path, lab.fixture.path("outer/child"));
        assert_eq!(rows[0].hidden, [members[1].clone()]);
        let outer = rows
            .iter()
            .find(|row| row.path == lab.fixture.path("outer"))
            .unwrap();
        assert_eq!(outer.additional, [members[0].clone()]);
        selection.projects.insert(
            outer.path.clone(),
            batch::Choice::Verified(batch::Whole::IncludeAll(outer.total.clone())),
        );
        let review = project_batch(&lab, &selection, &dry_runs);
        assert_eq!(review.operations.len(), 17);
        assert!(review.blocked.is_empty());
        assert!(review.confirm(&[]).is_none());
        project_session(&lab.fixture, "outer", A);
        let stale = project_batch(&lab, &selection, &dry_runs);
        assert_eq!(stale.operations.len(), 11);
        assert_eq!(stale.blocked.len(), 1);
    }

    #[test]
    fn project_batch_cancellation_retries_only_the_remaining_project() {
        let lab = Lab::new();
        let parent = project_session(&lab.fixture, "work", A);
        let child = project_session(&lab.fixture, "work/child", B);
        let neighbor = project_session(&lab.fixture, "neighbor", C);
        let before = fs::read(&neighbor).unwrap();
        let selection = batch::Selection {
            selected: ids(&[A, B]),
            projects: ["work", "work/child"]
                .map(|name| {
                    (
                        lab.fixture.path(name),
                        batch::Choice::Verified(batch::Whole::Selected),
                    )
                })
                .into(),
            ..Default::default()
        };
        let review = project_batch(&lab, &selection, &batch::DryRuns::new());
        assert!(review.blocked.is_empty());
        let access = Access {
            env: &lab.fixture.env(),
            processes: &none,
            find: &|| Ok(lab.program()),
            folder: &lab.fixture.path("bin"),
            timeout: lab.timeout,
            proceed: &|results| results.is_empty(),
        };
        let run = execute_batch(
            review.confirm(&[Acknowledgement::ProjectPurge]).unwrap(),
            &access,
            Cache::default(),
        );
        assert_eq!(run.results[0].subject.primary_id(), Some(B));
        assert_eq!(
            statuses(&run.results),
            [Deleted, Skipped],
            "{:?}",
            run.results
        );
        assert!(!child.exists() && parent.exists());
        let access = Access {
            proceed: &|_| true,
            ..access
        };
        let retry = run.remaining.unwrap().preview(&access);
        assert!(retry.blocked.is_empty(), "{retry:?}");
        assert_eq!(retry.operations.len(), 1);
        let run = execute_batch(
            retry.confirm(&[Acknowledgement::ProjectPurge]).unwrap(),
            &access,
            Cache::default(),
        );
        assert_eq!(statuses(&run.results), [Deleted], "{:?}", run.results);
        assert!(run.remaining.is_none() && !parent.exists());
        assert_eq!(fs::read(neighbor).unwrap(), before);
    }

    #[test]
    fn project_batch_stops_on_new_members_before_touching_another_project() {
        let lab = Lab::new();
        let first = project_session(&lab.fixture, "a", A);
        let second = project_session(&lab.fixture, "b", B);
        let third = project_session(&lab.fixture, "c", C);
        let selection = batch::Selection {
            selected: ids(&[A, B, C]),
            projects: ["a", "b", "c"]
                .map(|name| {
                    (
                        lab.fixture.path(name),
                        batch::Choice::Verified(batch::Whole::Selected),
                    )
                })
                .into(),
            ..Default::default()
        };
        let review = project_batch(&lab, &selection, &batch::DryRuns::new());
        let access = Access {
            env: &lab.fixture.env(),
            processes: &none,
            find: &|| Ok(lab.program()),
            folder: &lab.fixture.path("bin"),
            timeout: lab.timeout,
            proceed: &|results| {
                if results.len() == 1 {
                    project_session(&lab.fixture, "b", D);
                }
                true
            },
        };
        let run = execute_batch(
            review.confirm(&[Acknowledgement::ProjectPurge]).unwrap(),
            &access,
            Cache::default(),
        );
        assert_eq!(
            statuses(&run.results),
            [Deleted, Skipped, Skipped],
            "{:?}",
            run.results
        );
        assert_reason(&run.results[1], "was added to a reviewed project");
        assert!(!first.exists() && second.exists() && third.exists());
    }

    #[test]
    fn overlapping_parent_and_child_prompt_filters_need_two_reviews() {
        let lab = Lab::new();
        let parent = lab.fixture.path("parent");
        let child = lab.fixture.path("parent/child");
        let parent_transcript = project_session(&lab.fixture, "parent", A);
        let child_transcript = project_session(&lab.fixture, "parent/child", B);
        let history = lab.fixture.home("history.jsonl");
        let row = |path: &Path, id| serde_json::json!({"display":"test","timestamp":1,"project":path,"sessionId":id});
        write(
            &history,
            &format!("{}\n{}\n", row(&parent, A), row(&child, B)),
        );
        let dry_run = |project: &Path, transcript: &Path, count| {
            DryRun::parse(
                &format!(
                    "Purge plan for {}:\n\n  dir:    {}\n           project transcripts (.jsonl)\n  filter: {}\n           {count} prompt(s)\n\nDry run: 2 item(s) would be deleted.\n",
                    purge_path(project).display(),
                    transcript.parent().unwrap().display(),
                    history.display(),
                ),
                "",
            )
        };
        let runs = batch::DryRuns::from([
            (parent.clone(), dry_run(&parent, &parent_transcript, 2)),
            (child.clone(), dry_run(&child, &child_transcript, 1)),
        ]);
        let review = project_batch(
            &lab,
            &batch::Selection {
                selected: ids(&[A, B]),
                ..Default::default()
            },
            &runs,
        );
        assert_eq!(review.operations.len(), 1, "{review:?}");
        assert_eq!(
            key(Path::new(&review.operations[0].subject.to_string())),
            key(&child)
        );
        assert!(
            review
                .blocked
                .iter()
                .any(|item| explain_blocks(&item.reasons).contains("second batch"))
        );
    }

    #[test]
    fn details_purge_lists_mcp_names_and_stops_on_a_new_field() {
        let lab = Lab::new();
        let transcript = project_session(&lab.fixture, "work", A);
        let project = lab.fixture.path("work");
        let settings = lab.fixture.home(".claude.json");
        let name = if cfg!(windows) {
            project.display().to_string().replace('\\', "/")
        } else {
            project.display().to_string()
        };
        let write_entry = |entry: &serde_json::Value| {
            write(
                &settings,
                &serde_json::json!({"projects":{name.clone():entry}}).to_string(),
            )
        };
        let mut entry = serde_json::json!({
            "hasTrustDialogAccepted": true,
            "allowedTools": ["SECRET-tool-argument"],
            "permissions": {"allow":["SECRET-permission-rule"]},
            "enabledMcpjsonServers": ["fixture-server"],
            "mcpServers": {"fixture-server": {"command":"SECRET-command","args":["SECRET-argument"],"headers":{"X-Key":"SECRET-header"}}},
            "lastCost": null, "lastGracefulShutdown": true, "lastModelUsage": {"fixture-model": {"inputTokens": 12}},
            "lastVersionBase": "2.1.358", "enableAllProjectMcpServers": true,
            "futureCount": 42, "futureFlag": true, "futureEmpty": null,
            "futureText": "SECRET-text", "futureObject": {"nested":"SECRET-object"}
        });
        write_entry(&entry);
        let dry = DryRun::parse(
            &format!(
                "Purge plan for {}:\n\n  dir:    {}\n           project transcripts (.jsonl)\n  config: projects[\"{}\"]\n           project entry\n\nDry run: 2 item(s) would be deleted.\n",
                purge_path(&project).display(),
                transcript.parent().unwrap().display(),
                name,
            ),
            "",
        );
        let selection = batch::Selection::details(project.clone(), ids(&[A]), HashSet::new());
        let review = project_batch(&lab, &selection, &batch::DryRuns::from([(project, dry)]));
        assert!(review.blocked.is_empty(), "{review:?}");
        let scope = format!("{review:?}");
        for detail in [
            "fixture-server",
            "allowedTools (1 saved entries)",
            "permissions (allow 1)",
            "enabledMcpjsonServers (1 saved entries)",
            "futureObject",
            "lastCost",
        ] {
            assert!(scope.contains(detail), "missing {detail}");
        }
        assert!(!scope.contains("SECRET"));
        entry["newApproval"] = serde_json::json!(["SECRET-added"]);
        write_entry(&entry);
        let access = Access {
            env: &lab.fixture.env(),
            processes: &none,
            find: &|| Ok(lab.program()),
            folder: &lab.fixture.path("bin"),
            timeout: lab.timeout,
            proceed: &|_| true,
        };
        let result = execute(
            review.confirm(&[Acknowledgement::ProjectPurge]).unwrap(),
            &access,
            Cache::default(),
        );
        assert_eq!(statuses(&result), [Skipped], "{result:?}");
        assert_reason(&result[0], "settings or prompt records changed");
        assert!(transcript.exists() && lab.log().is_empty());
    }

    #[test]
    fn project_batch_rechecks_native_prompt_rows_even_when_the_count_is_unchanged() {
        let lab = Lab::new();
        let path = project_session(&lab.fixture, "work", A);
        let neighbor = project_session(&lab.fixture, "other", B);
        let project = lab.fixture.path("work");
        let history = lab.fixture.home("history.jsonl");
        let prompt = |display: &str| {
            format!(
                "{}\n",
                serde_json::json!({
                    "display": display, "timestamp": 1, "sessionId": A, "project": project,
                })
            )
        };
        write(&history, &prompt("original"));
        let review_text = format!(
            "Purge plan for {}:\n\n  dir:    {}\n           project transcripts (.jsonl)\n  filter: {}\n           1 prompt(s)\n\nDry run: 2 item(s) would be deleted.\n",
            purge_path(&project).display(),
            path.parent().unwrap().display(),
            history.display()
        );
        let selection = batch::Selection::details(project.clone(), ids(&[A]), HashSet::new());
        let dry_runs = batch::DryRuns::from([(project.clone(), DryRun::parse(&review_text, ""))]);
        let review = project_batch(&lab, &selection, &dry_runs);
        assert!(review.blocked.is_empty(), "{review:?}");
        assert_eq!(
            review.batch.as_ref().unwrap().projects[0].prompt_count,
            Some(1)
        );
        write(&history, &prompt("replaced"));
        let access = Access {
            env: &lab.fixture.env(),
            processes: &none,
            find: &|| Ok(lab.program()),
            folder: &lab.fixture.path("bin"),
            timeout: lab.timeout,
            proceed: &|_| true,
        };
        let run = execute_batch(
            review.confirm(&[Acknowledgement::ProjectPurge]).unwrap(),
            &access,
            Cache::default(),
        );
        assert_eq!(statuses(&run.results), [Skipped]);
        assert_reason(&run.results[0], "prompt records changed");
        assert!(lab.log().is_empty() && path.exists() && neighbor.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn project_batch_an_open_file_leaves_other_projects_runnable() {
        let lab = Lab::new();
        let first = project_session(&lab.fixture, "a", A);
        let second = project_session(&lab.fixture, "b", B);
        let held = fs::File::open(&first).unwrap();
        let selection = batch::Selection {
            selected: ids(&[A, B]),
            projects: ["a", "b"]
                .map(|name| (lab.fixture.path(name), batch::Choice::DeleteSelected))
                .into(),
            ..Default::default()
        };
        let review = project_batch(&lab, &selection, &batch::DryRuns::new());
        let access = Access {
            env: &lab.fixture.env(),
            processes: &none,
            find: &|| Ok(lab.program()),
            folder: &lab.fixture.path("bin"),
            timeout: lab.timeout,
            proceed: &|_| true,
        };
        let run = execute_batch(review.confirm(&[]).unwrap(), &access, Cache::default());
        assert_eq!(
            statuses(&run.results),
            [Failed, Deleted],
            "{:?}",
            run.results
        );
        assert!(first.exists() && !second.exists());
        drop(held);
        let retry = run.remaining.unwrap().preview(&access);
        assert_eq!(retry.operations.len(), 1, "{retry:?}");
        let run = execute_batch(retry.confirm(&[]).unwrap(), &access, Cache::default());
        assert_eq!(statuses(&run.results), [Deleted]);
        assert!(!first.exists());
    }

    #[test]
    fn project_batch_failed_child_skips_its_native_parent_and_keeps_going() {
        let lab = Lab::new();
        let parent = project_session(&lab.fixture, "aa", A);
        let child = project_session(&lab.fixture, "aa/child", B);
        let other = project_session(&lab.fixture, "zz", C);
        let preview = |project: &Path, transcript: &Path| {
            format!(
                "Purge plan for {}:\n\n  dir:    {}\n           project transcripts (.jsonl)\n\nDry run: 1 item(s) would be deleted.\n",
                purge_path(project).display(),
                transcript.parent().unwrap().display()
            )
        };
        let parent_project = lab.fixture.path("aa");
        let child_project = lab.fixture.path("aa/child");
        let child_preview = preview(&child_project, &child);
        let dry_runs = batch::DryRuns::from([
            (
                parent_project,
                DryRun::parse(&preview(&lab.fixture.path("aa"), &parent), ""),
            ),
            (child_project, DryRun::parse(&child_preview, "")),
        ]);
        let selection = batch::Selection {
            selected: ids(&[A, B, C]),
            projects: [(lab.fixture.path("zz"), batch::Choice::DeleteSelected)].into(),
            ..Default::default()
        };
        let report = lab.fixture.path("bin/child-preview");
        write(&report, &child_preview);
        lab.script("--dry-run", &[format!("show|{}", report.display())]);
        lab.script("--yes", &["fail".into()]);
        let review = project_batch(&lab, &selection, &dry_runs);
        assert!(review.blocked.is_empty(), "{review:?}");
        assert_eq!(review.operations.len(), 3);
        let access = Access {
            env: &lab.fixture.env(),
            processes: &none,
            find: &|| Ok(lab.program()),
            folder: &lab.fixture.path("bin"),
            timeout: lab.timeout,
            proceed: &|_| true,
        };
        let run = execute_batch(
            review.confirm(&[Acknowledgement::ProjectPurge]).unwrap(),
            &access,
            Cache::default(),
        );
        assert_eq!(
            statuses(&run.results),
            [Failed, Skipped, Deleted],
            "{:?}",
            run.results
        );
        assert_reason(&run.results[1], "prerequisite purge");
        assert!(parent.exists() && child.exists() && !other.exists());
        assert_eq!(
            lab.log()
                .iter()
                .filter(|line| line.ends_with(" --yes"))
                .count(),
            1
        );
    }

    #[test]
    fn project_batch_keeps_cross_project_tool_results_until_the_consumer_is_gone() {
        for drift in [false, true] {
            let lab = Lab::new();
            let source = project_session(&lab.fixture, "source", A);
            let consumer = project_session(&lab.fixture, "consumer", B);
            let tool = source
                .parent()
                .unwrap()
                .join(A)
                .join("tool-results/file.txt");
            write(&tool, "reviewed synthetic result");
            write(
                &consumer,
                &format!(
                    "{}\n",
                    serde_json::json!({
                        "type": "user", "sessionId": B, "cwd": lab.fixture.path("consumer"), "message": tool,
                    })
                ),
            );
            let third = project_session(&lab.fixture, "z-other", C);
            let selection = batch::Selection {
                selected: ids(if drift { &[A, B, C] } else { &[A, B] }),
                projects: ["source", "consumer", "z-other"]
                    .map(|name| (lab.fixture.path(name), batch::Choice::DeleteSelected))
                    .into(),
                ..Default::default()
            };
            let review = project_batch(&lab, &selection, &batch::DryRuns::new());
            assert!(review.blocked.is_empty(), "{review:?}");
            assert!(review.operations[1].deferred_results.is_some());
            let access = Access {
                env: &lab.fixture.env(),
                processes: &none,
                find: &|| Ok(lab.program()),
                folder: &lab.fixture.path("bin"),
                timeout: lab.timeout,
                proceed: &|results| {
                    if results.len() == 1 {
                        assert!(tool.exists());
                    }
                    if results.len() == 2 && drift {
                        write(&third, "changed after review");
                    }
                    true
                },
            };
            let run = execute_batch(review.confirm(&[]).unwrap(), &access, Cache::default());
            if drift {
                assert_eq!(
                    statuses(&run.results),
                    [Deleted, Partial, Skipped],
                    "{:?}",
                    run.results
                );
                assert!(tool.exists());
            } else {
                assert_eq!(
                    statuses(&run.results),
                    [Deleted, Deleted],
                    "{:?}",
                    run.results
                );
                assert!(!tool.exists());
            }
            assert!(!source.exists() && !consumer.exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn project_batch_retries_empty_folders_after_the_transcript_was_removed() {
        let lab = Lab::new();
        let transcript = project_session(&lab.fixture, "work", A);
        let folder = transcript.parent().unwrap().join(A);
        fs::create_dir(&folder).unwrap();
        let selection = batch::Selection {
            selected: ids(&[A]),
            projects: [(lab.fixture.path("work"), batch::Choice::DeleteSelected)].into(),
            ..Default::default()
        };
        let review = project_batch(&lab, &selection, &batch::DryRuns::new());
        let processes = || {
            if transcript.exists() {
                none()
            } else {
                claude_terminal()
            }
        };
        let access = Access {
            env: &lab.fixture.env(),
            processes: &processes,
            find: &|| Ok(lab.program()),
            folder: &lab.fixture.path("bin"),
            timeout: lab.timeout,
            proceed: &|_| true,
        };
        let first = execute_batch(review.confirm(&[]).unwrap(), &access, Cache::default());
        assert_eq!(statuses(&first.results), [Partial], "{:?}", first.results);
        assert!(!transcript.exists() && folder.exists());
        let access = Access {
            processes: &none,
            ..access
        };
        let retry = first.remaining.unwrap().preview(&access);
        assert_eq!(retry.operations.len(), 1, "{retry:?}");
        assert!(retry.operations[0].files.is_empty());
        let run = execute_batch(retry.confirm(&[]).unwrap(), &access, Cache::default());
        assert_eq!(statuses(&run.results), [Deleted], "{:?}", run.results);
        assert!(!folder.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the disposable provider container's private process namespace"]
    fn project_batch_retries_shared_rows_after_the_transcript_is_gone() {
        let fixture = Fixture::new();
        let transcript = project_session(&fixture, "work", A);
        let neighbor = project_session(&fixture, "another", B);
        let history = fixture.home("history.jsonl");
        let prompt = |project: &str, id: &str| {
            format!(
                "{}\n",
                serde_json::json!({
                    "display": "synthetic prompt", "timestamp": 1, "sessionId": id, "project": fixture.path(project),
                })
            )
        };
        let survivor = prompt("another", B);
        write(&history, &(prompt("work", A) + &survivor));
        let selection = batch::Selection {
            selected: ids(&[A]),
            projects: [(fixture.path("work"), batch::Choice::DeleteSelected)].into(),
            ..Default::default()
        };
        let [_, data] = fixture.collect();
        let review = tested(
            &data,
            Request::PurgeBatch {
                selection: &selection,
                dry_runs: &batch::DryRuns::new(),
            },
        );
        let held = fs::File::open(&history).unwrap();
        let access = Access {
            env: &fixture.env(),
            processes: &none,
            find: &|| {
                Ok(Program {
                    path: fixture.path("unused-provider"),
                    version: Some(plan::TESTED_CLAUDE[1]),
                })
            },
            folder: &fixture.path("bin"),
            timeout: Duration::from_secs(5),
            proceed: &|_| true,
        };
        let run = execute_batch(review.confirm(&[]).unwrap(), &access, Cache::default());
        assert_eq!(statuses(&run.results), [Partial], "{:?}", run.results);
        assert!(!transcript.exists());
        drop(held);
        let retry = run.remaining.unwrap().preview(&access);
        assert_eq!(retry.operations.len(), 1, "{retry:?}");
        assert_eq!(retry.operations[0].method, Method::FinishReviewed);
        let run = execute_batch(retry.confirm(&[]).unwrap(), &access, Cache::default());
        assert_eq!(statuses(&run.results), [Deleted], "{:?}", run.results);
        assert_eq!(fs::read_to_string(history).unwrap(), survivor);
        assert!(neighbor.exists());
    }

    #[test]
    fn codex_sessions_are_deleted_and_known_leftovers_reported() {
        let lab = Lab::codex(&[A, C, D]);
        lab.fixture.codex(B, false, "subagent", A);
        for (name, rows) in [("turn_metadata_1", 3), ("logs_2", 1), ("logs_1", 2)] {
            let path = lab.fixture.path(&format!("databases/{name}.sqlite"));
            let database = rusqlite::Connection::open(path).unwrap();
            let sql = "CREATE TABLE t (body TEXT, \"odd \"\" name\" TEXT)";
            database.execute(sql, []).unwrap();
            for _ in 0..rows {
                let row = [&format!("{B} in a text"), B];
                database
                    .execute("INSERT INTO t VALUES (?1, ?2)", row)
                    .unwrap();
            }
        }
        lab.deletes(A, &[A, B], &[A, B]);
        lab.deletes(C, &[C], &[A, B, C]);
        let results = lab.delete(&[A, C]);
        assert_eq!(statuses(&results), [Deleted, Deleted], "{results:?}");
        assert_eq!(results[0].reason, "");
        assert_eq!(results[0].leftovers.len(), 3, "{results:?}");
        assert!(results[1].leftovers.is_empty());
        assert_eq!(lab.log(), [A, C]);
        assert!(lab.fixture.rollout(D).exists());
    }

    #[test]
    fn a_selected_fork_must_actually_disappear_before_its_source_can_run() {
        for fail in [false, true] {
            let lab = Lab::codex(&[A]);
            lab.fixture.codex(B, false, "fork", A);
            if fail {
                lab.script(B, &["fail".into()]);
            } else {
                lab.deletes(B, &[B], &[B]);
            }
            lab.deletes(A, &[A], &[A, B]);
            let results = lab.delete(&[A, B]);
            assert_eq!(results[0].subject, Subject::session(B));
            if fail {
                assert_eq!(statuses(&results), [Failed, Skipped], "{results:?}");
                assert_eq!(lab.log(), [B]);
                assert!(lab.fixture.rollout(A).exists());
            } else {
                assert_eq!(statuses(&results), [Deleted, Deleted], "{results:?}");
                assert_eq!(lab.log(), [B, A]);
            }
        }
    }

    #[test]
    fn a_refused_command_does_not_change_other_results() {
        let lab = Lab::codex(&[A, B]);
        lab.script(A, &["fail".into()]);
        lab.deletes(B, &[B], &[B]);
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Failed, Deleted], "{results:?}");
        assert_reason(&results[0], "code 1: Error: refused");
        assert!(lab.fixture.rollout(A).exists());
    }

    #[test]
    fn a_stop_ends_the_batch_after_the_current_session() {
        let mut lab = Lab::codex(&[A, B, C]);
        lab.stop_after = 1;
        lab.deletes(A, &[A], &[A]);
        let results = lab.delete(&[A, B, C]);
        assert_eq!(
            statuses(&results),
            [Deleted, Skipped, Skipped],
            "{results:?}"
        );
        assert_reason(&results[2], "you stopped the batch");
        assert_eq!(lab.log(), [A]);
    }

    // Each timeout leaves the process-wide launch guard armed. Run it in its
    // own process so unrelated unit tests do not inherit that state.
    #[cfg(target_os = "linux")]
    fn isolated_timeout(name: &str) -> bool {
        if std::env::var_os("KLEANER_TIMEOUT_TEST").is_some() {
            return true;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!("execute::tests::{name}"))
            .env("KLEANER_TIMEOUT_TEST", "1")
            .status()
            .unwrap();
        assert!(status.success());
        false
    }

    #[test]
    fn a_timeout_is_never_a_success() {
        #[cfg(target_os = "linux")]
        if !isolated_timeout("a_timeout_is_never_a_success") {
            return;
        }
        let mut lab = Lab::codex(&[A, B]);
        lab.timeout = Duration::from_secs(3);
        // Codex deletes everything and then hangs.
        lab.deletes(A, &[A], &[A]);
        let path = lab.fixture.path(&format!("bin/{A}.txt"));
        let script = fs::read_to_string(&path).unwrap();
        fs::write(&path, script + "sleep\n").unwrap();
        let start = Instant::now();
        let results = lab.delete(&[A, B]);
        assert!(start.elapsed() < Duration::from_secs(30));
        assert_eq!(statuses(&results), [Unknown, Skipped], "{results:?}");
        assert_reason(&results[1], A);
        assert_eq!(lab.log(), [A]);
    }

    #[test]
    fn a_surprise_stops_the_batch() {
        let lost = if cfg!(windows) { Deleted } else { Unknown };
        type Prepare = fn(&Lab);
        let cases: [(Status, &str, Prepare); 6] = [
            // Exit code 0, but nothing happened.
            (Failed, "without an error", |lab| lab.script(A, &[])),
            (Partial, "without an error", |lab| lab.deletes(A, &[A], &[])),
            (Partial, "without an error", |lab| lab.deletes(A, &[], &[A])),
            // Rows in a table that Codex is expected to clean.
            (Partial, "without an error", |lab| {
                let path = lab.fixture.path("databases/goals_1.sqlite");
                let database = rusqlite::Connection::open(path).unwrap();
                let sql = format!("CREATE TABLE g (thread TEXT); INSERT INTO g VALUES ('{A}')");
                database.execute_batch(&sql).unwrap();
                lab.deletes(A, &[A], &[A]);
            }),
            (lost, "is gone too", |lab| lab.deletes(A, &[A, C], &[A])),
            (lost, "no longer lists", |lab| lab.deletes(A, &[A], &[A, C])),
        ];
        for (status, reason, prepare) in cases {
            let lab = Lab::codex(&[A, B, C]);
            prepare(&lab);
            let results = lab.delete(&[A, B]);
            assert_eq!(statuses(&results), [status, Skipped], "{results:?}");
            assert_reason(&results[0], reason);
            assert_reason(&results[1], "the batch stopped");
            assert_eq!(lab.log(), [A]);
            assert!(lab.fixture.rollout(B).exists());
        }
    }

    #[test]
    fn a_failed_command_that_took_rows_is_partial() {
        for takes in [true, false] {
            let lab = Lab::codex(&[A, B]);
            let history = lab.fixture.path("databases/thread_history_1.sqlite");
            let database = rusqlite::Connection::open(&history).unwrap();
            let sql =
                format!("CREATE TABLE h (thread TEXT); INSERT INTO h VALUES ('{A}'), ('{A}')");
            database.execute_batch(&sql).unwrap();
            drop(database);
            let after = lab.fixture.path("bin/history.sqlite");
            fs::copy(&history, &after).unwrap();
            if takes {
                // One of two rows.
                let database = rusqlite::Connection::open(&after).unwrap();
                let sql = "DELETE FROM h WHERE rowid = 1";
                database.execute(sql, []).unwrap();
            }
            let copy = format!("copy|{}|{}", after.display(), history.display());
            lab.script(A, &[copy, "fail".into()]);
            lab.deletes(B, &[B], &[B]);
            let results = lab.delete(&[A, B]);
            if takes {
                assert_eq!(statuses(&results), [Partial, Skipped], "{results:?}");
                assert_reason(&results[0], "rows in Codex's databases are gone");
            } else {
                assert_eq!(statuses(&results), [Failed, Deleted], "{results:?}");
            }
        }
    }

    /// A, which Codex deletes, and B. One table that Codex cleans and one that it does not, each with
    /// a row of A and two of B.
    fn two_with_rows() -> Lab {
        let lab = Lab::codex(&[A, B]);
        for name in ["thread_history_1", "turn_metadata_0"] {
            let path = lab.fixture.path(&format!("databases/{name}.sqlite"));
            let sql = format!(
                "CREATE TABLE h (thread TEXT); INSERT INTO h VALUES ('{A}'), ('{B}'), ('{B}')"
            );
            change(&path, &sql);
        }
        lab.deletes(A, &[A], &[A]);
        let script = lab.fixture.path(&format!("bin/{A}.txt"));
        let text = fs::read_to_string(&script).unwrap();
        fs::write(&script, text + &takes_history(&lab, "rowid = 1") + "\n").unwrap();
        lab
    }

    fn change(database: &Path, sql: &str) {
        let database = rusqlite::Connection::open(database).unwrap();
        database.execute_batch(sql).unwrap();
    }

    /// The line of a script that removes these rows of the history.
    fn takes_history(lab: &Lab, rows: &str) -> String {
        let after = lab.fixture.path(&format!("bin/{rows}.sqlite"));
        let history = lab.fixture.path("databases/thread_history_1.sqlite");
        fs::copy(&history, &after).unwrap();
        change(&after, &format!("DELETE FROM h WHERE {rows}"));
        format!("copy|{}|{}", after.display(), history.display())
    }

    #[test]
    fn one_scan_for_two_sessions_keeps_their_rows_apart() {
        let lab = two_with_rows();
        // Refused, but one of its two rows is gone.
        lab.script(B, &[takes_history(&lab, "rowid IN (1, 2)"), "fail".into()]);
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Deleted, Partial], "{results:?}");
        assert_reason(&results[1], "rows in Codex's databases are gone");
        assert_eq!(results[0].leftovers.len(), 1, "{results:?}");
        assert!(
            results[0].leftovers[0]
                .to_string()
                .starts_with(&format!("1 row(s) of {A}"))
        );
        let mut lines = results[1].leftovers.iter();
        assert!(
            !lines.any(|line| line.to_string().contains(A)),
            "{results:?}"
        );
    }

    #[test]
    fn a_change_between_two_sessions_is_seen() {
        type Change = fn(&Fixture);
        fn state(fixture: &Fixture, sql: &str) {
            let sql = format!("{sql} WHERE id = '{B}'");
            change(&fixture.path("databases/state_5.sqlite"), &sql);
        }
        let changes: [(Status, &str, Change); 7] = [
            (Skipped, "changed since the preview", |fixture| {
                let text = fs::read_to_string(fixture.rollout(B)).unwrap() + "{}\n";
                write(&fixture.rollout(B), &text);
            }),
            (Skipped, "does not list it", |fixture| {
                state(fixture, "DELETE FROM threads");
            }),
            (Skipped, "disagree on whether", |fixture| {
                state(fixture, "UPDATE threads SET archived = 1");
            }),
            (Skipped, "changed since the preview", |fixture| {
                fixture.codex(C, false, "subagent", B);
            }),
            // The recheck does not read this database, only the scan does.
            (Skipped, "history_1.sqlite cannot be read", |fixture| {
                let path = fixture.path("databases/thread_history_1.sqlite");
                fs::write(path, "not a database, but long enough").unwrap();
            }),
            (Skipped, "-journal file", |fixture| {
                let path = fixture.path("databases/thread_history_1.sqlite-journal");
                fs::write(path, "x").unwrap();
            }),
            // Not `Partial`: the row was gone before the command.
            (Failed, "refused", |fixture| {
                let path = fixture.path("databases/thread_history_1.sqlite");
                change(&path, "DELETE FROM h WHERE rowid = 2");
            }),
        ];
        for (status, reason, change) in changes {
            let mut lab = two_with_rows();
            lab.script(B, &["fail".into()]);
            lab.on_find = Box::new(move |fixture, call| {
                if call == 1 {
                    change(fixture);
                }
            });
            let results = lab.delete(&[A, B]);
            assert_eq!(statuses(&results), [Deleted, status], "{results:?}");
            assert_reason(&results[1], reason);
            assert_eq!(lab.log().len(), 1 + usize::from(status == Failed));
        }
    }

    #[test]
    fn a_skipped_session_that_is_gone_is_not_just_skipped() {
        let lab = Lab::codex(&[A, B, C]);
        lab.deletes(A, &[A, B], &[A, B]);
        let results = lab.delete(&[A, B, C]);
        let first = if cfg!(windows) { Deleted } else { Unknown };
        assert_eq!(statuses(&results), [first, Unknown, Skipped]);
        assert_reason(&results[1], "the batch stopped");
        assert_reason(&results[1], &format!("the data of {B} is gone"));
        assert_eq!(lab.log(), [A]);
    }

    #[test]
    fn single_delete_keeps_shared_bytes_except_for_the_native_command() {
        let lab = claude();
        let history = lab.fixture.home("history.jsonl");
        let settings = lab.fixture.home(".claude.json");
        let project = lab.fixture.path("my app");
        write(
            &history,
            &format!(
                "{}\r\n",
                serde_json::json!({
                    "sessionId": A, "project": project, "display": "typed prompt", "timestamp": 1,
                })
            ),
        );
        write(&settings, &serde_json::json!({
            "projects": { project.to_str().unwrap(): {"lastSessionId": A, "allowedTools":["Read"]} },
        }).to_string());
        let shared = [history, settings];
        let before = shared.each_ref().map(|file| fs::read(file).unwrap());
        assert_eq!(statuses(&lab.delete(&[A])), [Deleted]);
        assert_eq!(
            shared.each_ref().map(|file| fs::read(file).unwrap()),
            before
        );

        for (native_updates_index, log_count, expected) in
            [(false, 1, Deleted), (true, 1, Deleted), (false, 2, Partial)]
        {
            let lab = Lab::codex(&[A, B]);
            let home = lab.fixture.path("codex č 東");
            let history = home.join("history.jsonl");
            let index = home.join("session_index.jsonl");
            write(
                &history,
                &format!(
                    "{}\r\n",
                    serde_json::json!({
                        "session_id": A, "text": "typed prompt", "ts": 1,
                    })
                ),
            );
            let index_row = |id| {
                format!(
                    "{}\r\n",
                    serde_json::json!({
                        "id": id, "thread_name": "fixture", "updated_at": "2026-01-01T00:00:00Z",
                    })
                )
            };
            let index_before = index_row(A) + &index_row(B);
            write(&index, &index_before);
            let turns = lab.fixture.path("databases/turn_metadata_1.sqlite");
            let logs = lab.fixture.path("databases/logs_2.sqlite");
            change(
                &turns,
                &format!("CREATE TABLE turns (rollout TEXT); INSERT INTO turns VALUES ('{A}')"),
            );
            change(&logs, "CREATE TABLE logs (thread_id TEXT)");
            for _ in 0..log_count {
                change(&logs, &format!("INSERT INTO logs VALUES ('{A}')"));
            }
            let memories = lab.fixture.path("databases/memories_1.sqlite");
            change(
                &memories,
                &format!(
                    "CREATE TABLE stage1_outputs (thread_id TEXT); INSERT INTO stage1_outputs VALUES ('{A}')"
                ),
            );
            let preserved = [history, turns, logs, memories];
            let before = preserved.each_ref().map(|file| fs::read(file).unwrap());

            lab.deletes(A, &[A], &[A]);
            let expected_index = if native_updates_index {
                let script = lab.fixture.path(&format!("bin/{A}.txt"));
                let native_index = lab.fixture.path("bin/native-index");
                let after = index_row(B);
                write(&native_index, &after);
                let text = fs::read_to_string(&script).unwrap();
                write(
                    &script,
                    &(text + &format!("copy|{}|{}\n", native_index.display(), index.display())),
                );
                after
            } else {
                index_before
            };
            let native_state = lab.fixture.path(&format!("bin/{A}.sqlite"));
            let state = lab.fixture.path("databases/state_5.sqlite");

            let results = lab.delete(&[A]);
            assert_eq!(statuses(&results), [expected], "{results:?}");
            assert_eq!(lab.log(), [A]);
            let row = |count, path: &Path, table| {
                format!("{count} row(s) of {A} in {}, table {table}", path.display())
            };
            let [_, turns, logs, memories] = &preserved;
            let mut reported = vec![
                EffectResult::Kept(row(1, turns, "turns")),
                EffectResult::Kept(row(1, memories, "stage1_outputs")),
                if log_count == 1 {
                    EffectResult::Kept(row(1, logs, "logs"))
                } else {
                    EffectResult::Failed(row(log_count, logs, "logs"))
                },
            ];
            if !native_updates_index {
                reported.push(EffectResult::Kept(format!(
                    "{} still has an entry for {A}",
                    index.display()
                )));
            }
            assert_eq!(results[0].leftovers.len(), reported.len(), "{results:?}");
            assert!(
                reported
                    .iter()
                    .all(|effect| results[0].leftovers.contains(effect)),
                "{results:?}"
            );
            assert_eq!(
                preserved.each_ref().map(|file| fs::read(file).unwrap()),
                before
            );
            assert_eq!(fs::read(&index).unwrap(), expected_index.as_bytes());
            assert_eq!(fs::read(state).unwrap(), fs::read(native_state).unwrap());
        }
    }

    #[test]
    fn an_index_that_becomes_unreadable_makes_the_result_unknown() {
        let lab = Lab::codex(&[A]);
        let index = lab.fixture.path("codex č 東/session_index.jsonl");
        let folder = lab.fixture.path("folder");
        fs::create_dir(&folder).unwrap();
        lab.deletes(A, &[A], &[A]);
        let script = lab.fixture.path(&format!("bin/{A}.txt"));
        let text = fs::read_to_string(&script).unwrap();
        write(
            &script,
            &format!("{text}rename|{}|{}\n", folder.display(), index.display()),
        );
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        assert_reason(&results[0], "the last check is incomplete");
        assert!(matches!(
            results[0].leftovers.as_slice(),
            [EffectResult::Unverified(reason)] if reason.contains("session_index.jsonl cannot be read")
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linked_and_group_writable_homes_allow_legacy_operations() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        for linked in [false, true] {
            let prepare = |lab: &Lab, home: PathBuf| {
                if linked {
                    let target = lab.fixture.path("physical storage");
                    fs::rename(&home, &target).unwrap();
                    symlink(target, home).unwrap();
                } else {
                    fs::set_permissions(home, fs::Permissions::from_mode(0o775)).unwrap();
                }
            };
            let lab = Lab::codex(&[A]);
            prepare(&lab, lab.fixture.path("codex č 東"));
            lab.deletes(A, &[A], &[A]);
            assert_eq!(statuses(&lab.delete(&[A])), [Deleted]);
            let lab = Lab::codex(&[A]);
            prepare(&lab, lab.fixture.path("codex č 東"));
            moves(&lab, A, true, true, true);
            assert_eq!(
                statuses(&lab.execute(&lab.plan(Request::Archive(&ids(&[A]))))),
                [Archived]
            );

            let lab = claude();
            prepare(&lab, lab.fixture.home(""));
            assert_eq!(statuses(&lab.delete(&[A])), [Deleted]);
            let lab = purge_lab();
            prepare(&lab, lab.fixture.home(""));
            nothing_after(&lab);
            assert_eq!(statuses(&lab.execute(&lab.purge(lab.dry_run()))), [Deleted]);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn optional_codex_storage_never_blocks_the_native_command() {
        use std::os::unix::fs::PermissionsExt;
        let lab = Lab::codex(&[A]);
        let index = lab.fixture.path("codex č 東/session_index.jsonl");
        let row =
            serde_json::json!({"id":A,"thread_name":"test","updated_at":"2026-12-30"}).to_string();
        write(&index, &row);
        fs::set_permissions(&index, fs::Permissions::from_mode(0o664)).unwrap();
        let database = lab.fixture.path("databases/turn_metadata_1.sqlite");
        change(&database, "CREATE TABLE extra (x TEXT)");
        lab.deletes(A, &[A], &[A]);
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert_eq!(lab.log(), [A]);
        assert_eq!(fs::read_to_string(&index).unwrap(), row);
    }

    #[test]
    fn storage_in_another_place_is_not_touched() {
        // The Claude home leads to another folder with the same files and times.
        let lab = claude();
        let home = lab.fixture.home("");
        let copies = ["first", "second"].map(|name| lab.fixture.path(name));
        fs::rename(&home, &copies[0]).unwrap();
        junction(&home, &copies[0]);
        let plan = lab.plan(Request::Delete(&ids(&[A, B])));
        #[cfg(windows)]
        fs::remove_dir(&home).unwrap();
        #[cfg(unix)]
        fs::remove_file(&home).unwrap();
        fs::rename(&copies[0], &copies[1]).unwrap();
        junction(&home, &copies[1]);
        let before = listing(&copies[1]);
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped, Skipped], "{results:?}");
        assert_reason(&results[0], "in another place");
        assert_eq!(listing(&copies[1]), before);

        // A target that cannot be found out is never the same.
        let [_, mut data] = lab.fixture.collect();
        let mut planned = Contents::clone(&tested(&data, Request::Delete(&ids(&[A]))));
        assert_eq!(same_roots(&planned, &data), Ok(()));
        planned.targets[0] = None;
        data.targets[0] = None;
        let folder = data.roots[0].ready().unwrap().display();
        let unknown = Err(format!("the real place of {folder} cannot be found out"));
        assert_eq!(same_roots(&planned, &data), unknown);

        // Codex gets another folder with an equal database, or one without the session.
        for equal in [true, false] {
            let lab = Lab::codex(&[A]);
            lab.deletes(A, &[A], &[A]);
            let plan = lab.plan(Request::Delete(&ids(&[A])));
            let other = lab.fixture.path("other");
            fs::create_dir(&other).unwrap();
            let source = if equal {
                lab.fixture.path("databases/state_5.sqlite")
            } else {
                fs::remove_file(lab.fixture.rollout(A)).unwrap();
                lab.fixture.path(&format!("bin/{A}.sqlite"))
            };
            fs::copy(source, other.join("state_5.sqlite")).unwrap();
            let config = format!("sqlite_home = '{}'\n", other.display());
            write(&lab.fixture.path("codex č 東/config.toml"), &config);
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [Skipped], "{results:?}");
            assert_reason(&results[0], "in another place");
            assert_eq!(lab.log(), [""; 0]);
        }
    }

    #[test]
    fn a_log_folder_can_appear_between_two_sessions() {
        let mut lab = Lab::codex(&[A, B]);
        let config = format!("log_dir = '{}'\n", lab.fixture.path("logs").display());
        write(&lab.fixture.path("codex č 東/config.toml"), &config);
        lab.deletes(A, &[A], &[A]);
        lab.deletes(B, &[B], &[A, B]);
        lab.on_find = Box::new(|fixture, call| {
            if call == 1 {
                fs::create_dir(fixture.path("logs")).unwrap();
            }
        });
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Deleted, Deleted], "{results:?}");
    }

    #[test]
    fn an_unreadable_database_makes_the_result_unknown() {
        let lab = Lab::codex(&[A, B]);
        let state = lab.fixture.path("databases/state_5.sqlite");
        let damaged = lab.fixture.path("bin/damaged");
        fs::write(&damaged, "not a database, but long enough").unwrap();
        let line = format!("copy|{}|{}", damaged.display(), state.display());
        lab.script(A, &[line]);
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Unknown, Skipped], "{results:?}");
        assert_reason(
            &results[0],
            "state_5.sqlite cannot be read: file is not a database",
        );
    }

    #[test]
    fn a_review_command_also_removes_its_spawned_subagent() {
        let lab = Lab::codex(&[A]);
        lab.version.set(Version(0, 180, 0));
        lab.fixture.codex(B, false, "review", A);
        lab.fixture.codex(C, false, "subagent", B);
        lab.deletes(B, &[B, C], &[B, C]);
        lab.deletes(A, &[A], &[A, B, C]);
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert_eq!(lab.log(), [B, A]);
    }

    #[test]
    fn internal_subagent_deletion_is_verified_with_the_whole_tree() {
        let setup = || {
            let lab = Lab::codex(&[A]);
            lab.version.set(Version(0, 180, 0));
            lab.fixture.codex(B, false, "subagent", A);
            lab.fixture.codex(C, false, "review", B);
            lab.deletes(C, &[C], &[C]);
            lab
        };
        let lab = setup();
        lab.deletes(A, &[A, B], &[A, B, C]);
        assert_eq!(statuses(&lab.delete(&[A])), [Deleted]);
        assert_eq!(lab.log(), [C, A]);

        let lab = setup();
        lab.script(A, &["fail".into()]);
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Partial]);
        assert!(lab.fixture.rollout(B).exists());
        assert!(!lab.fixture.rollout(C).exists());

        let lab = setup();
        lab.script(C, &["fail".into()]);
        assert_eq!(statuses(&lab.delete(&[A])), [Failed]);
        assert_eq!(lab.log(), [C]);

        // The command returned success but removed only the child's file.
        let lab = setup();
        lab.deletes(C, &[C], &[]);
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Partial]);
        assert!(
            results[0]
                .leftovers
                .iter()
                .any(|line| line.to_string().contains(C))
        );
        assert_eq!(lab.log(), [C]);
    }

    #[test]
    fn side_chats_go_first_and_a_failure_keeps_the_parent() {
        let lab = || {
            let lab = Lab::codex(&[A, C]);
            lab.fixture.codex(D, false, "side chat", A);
            lab
        };
        let good = lab();
        good.deletes(D, &[D], &[D]);
        good.deletes(A, &[A], &[A, D]);
        let results = good.delete(&[A]);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert_eq!(good.log(), [D, A]);

        let refused = lab();
        refused.script(D, &["fail".into()]);
        refused.deletes(C, &[C], &[C]);
        let results = refused.delete(&[A, C]);
        assert_eq!(statuses(&results), [Failed, Deleted], "{results:?}");
        assert_eq!(refused.log(), [D, C]);
        assert!(refused.fixture.rollout(A).exists());

        // Codex reports a success, but the side chat is still there.
        let silent = lab();
        silent.script(D, &[]);
        let results = silent.delete(&[A, C]);
        assert_eq!(statuses(&results), [Failed, Skipped], "{results:?}");
        assert_eq!(silent.log(), [D]);

        // Only the parent is refused. That is a clear state, so the batch goes on.
        let parent = lab();
        parent.deletes(D, &[D], &[D]);
        parent.script(A, &["fail".into()]);
        parent.deletes(C, &[C], &[C, D]);
        let results = parent.delete(&[A, C]);
        assert_eq!(statuses(&results), [Partial, Deleted], "{results:?}");

        // The side chat's command also takes an unrelated session.
        let damaged = lab();
        damaged.deletes(D, &[D, C], &[D, C]);
        damaged.deletes(A, &[A], &[A, C, D]);
        let results = damaged.delete(&[A]);
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_reason(&results[0], "is gone too");
        assert_eq!(damaged.log(), [D]);
        assert!(damaged.fixture.rollout(A).exists());

        // The parent changes while its side chat is deleted.
        let mut changed = lab();
        changed.deletes(D, &[D], &[D]);
        changed.on_find = Box::new(|fixture, call| {
            if call == 1 {
                write(&fixture.path("codex č 東/config.toml"), "sqlite_home = 5");
            }
        });
        let results = changed.delete(&[A]);
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_eq!(changed.log(), [D]);
    }

    #[test]
    fn a_codex_session_that_changed_after_the_preview_is_skipped() {
        type Change = fn(&Lab);
        let changes: [(&str, Change); 7] = [
            ("changed since the preview", |lab| {
                let path = lab.fixture.rollout(A);
                let text = fs::read_to_string(&path).unwrap() + "{}\n";
                fs::write(path, text).unwrap();
            }),
            ("changed since the preview", |lab| {
                let file = fs::File::options()
                    .write(true)
                    .open(lab.fixture.rollout(A))
                    .unwrap();
                file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
            }),
            ("changed since the preview", |lab| {
                lab.fixture.codex(C, false, "subagent", A);
            }),
            ("changed since the preview", |lab| {
                lab.fixture.codex(C, false, "side chat", A);
            }),
            ("is a fork", |lab| lab.fixture.codex(C, false, "fork", A)),
            ("older", |lab| lab.version.set(Version(0, 178, 0))),
            ("version has changed", |lab| {
                lab.version.set(Version(0, 181, 0))
            }),
        ];
        for (reason, change) in changes {
            let lab = Lab::codex(&[A]);
            let plan = lab.plan(Request::Delete(&ids(&[A])));
            change(&lab);
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [Skipped], "{reason}");
            assert_reason(&results[0], reason);
            assert_eq!(lab.log(), [""; 0]);
            assert!(lab.fixture.rollout(A).exists());
        }

        // Another process opens it.
        let lab = Lab::codex(&[A, B]);
        let plan = lab.plan(Request::Delete(&ids(&[A, B])));
        let lock = format!("codex č 東/thread-writer-locks/{A}.lock");
        let lock = lab.fixture.path(&lock);
        write(&lock, "");
        let held = fs::File::open(&lock).unwrap();
        held.try_lock().unwrap();
        lab.deletes(B, &[B], &[B]);
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped, Deleted], "{results:?}");
        assert_reason(
            &results[0],
            if cfg!(windows) {
                "it is open"
            } else {
                "not certain"
            },
        );
    }

    /// What Codex does to move this session: its file, its row, or both.
    fn moves(lab: &Lab, id: &str, archived: bool, file: bool, row: bool) {
        let active = lab.fixture.rollout(id);
        let folder = lab.fixture.path("codex č 東/archived_sessions");
        fs::create_dir_all(&folder).unwrap();
        let stored = folder.join(active.file_name().unwrap());
        let (from, to) = if archived {
            (active, stored)
        } else {
            (stored, active)
        };
        let state = lab.fixture.path("databases/state_5.sqlite");
        let after = lab.fixture.path(&format!("bin/{id}.sqlite"));
        fs::copy(&state, &after).unwrap();
        let database = rusqlite::Connection::open(&after).unwrap();
        let sql = "UPDATE threads SET archived = ?2, rollout_path = ?3 WHERE id = ?1";
        let values = (id, archived, to.to_str());
        database.execute(sql, values).unwrap();
        drop(database);
        let mut lines = Vec::new();
        if file {
            lines.push(format!("copy|{}|{}", from.display(), to.display()));
            lines.push(format!("remove|{}", from.display()));
        }
        if row {
            lines.push(format!("copy|{}|{}", after.display(), state.display()));
        }
        lab.script(id, &lines);
    }

    #[test]
    fn a_session_moves_to_the_archive_and_back() {
        let lab = Lab::codex(&[A, B]);
        let content = fs::read(lab.fixture.rollout(A)).unwrap();
        for (archived, status) in [(true, Archived), (false, Unarchived)] {
            moves(&lab, A, archived, true, true);
            let id = ids(&[A]);
            let plan = lab.plan(if archived {
                Request::Archive(&id)
            } else {
                Request::Unarchive(&id)
            });
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [status], "{results:?}");
            assert_eq!(results[0].reason, "");
            // Nothing is freed, and it stays in the list.
            assert_eq!(results[0].before, Some(content.len() as u64));
            assert_eq!(results[0].reclaimed(), Some(0));
            assert_eq!(lab.fixture.rollout(A).exists(), !archived);
        }
        assert_eq!(fs::read(lab.fixture.rollout(A)).unwrap(), content);
        assert_eq!(
            lab.log(),
            ["archive", "unarchive"]
                .map(|command| format!("--disable=plugins --no-daemon {command} {A}"))
        );
    }

    #[test]
    fn only_a_complete_move_is_archived() {
        type Prepare = fn(&Lab);
        let cases: [(Status, Status, &str, Prepare); 6] = [
            // A refusal is a normal result, so the batch goes on.
            (Failed, Archived, "refused", |lab| {
                lab.script(A, &["fail".into()])
            }),
            (Failed, Skipped, "did not move", |lab| lab.script(A, &[])),
            (Partial, Skipped, "one clear place", |lab| {
                moves(lab, A, true, true, false)
            }),
            (Partial, Skipped, "one clear place", |lab| {
                moves(lab, A, true, false, true)
            }),
            (
                if cfg!(windows) { Archived } else { Unknown },
                Skipped,
                "moved too",
                |lab| {
                    moves(lab, A, true, true, true);
                    let script = lab.fixture.path(&format!("bin/{A}.txt"));
                    let mut text = fs::read_to_string(&script).unwrap();
                    text += &format!("remove|{}\n", lab.fixture.rollout(C).display());
                    // The other session is gone from the database too.
                    let state = lab.fixture.path(&format!("bin/{A}.sqlite"));
                    let database = rusqlite::Connection::open(state).unwrap();
                    let sql = "DELETE FROM threads WHERE id = ?1";
                    database.execute(sql, [C]).unwrap();
                    fs::write(script, text).unwrap();
                },
            ),
            (Unknown, Skipped, "cannot be checked", |lab| {
                let damaged = lab.fixture.path("bin/damaged");
                fs::write(&damaged, "not a database, but long enough").unwrap();
                let state = lab.fixture.path("databases/state_5.sqlite");
                let line = format!("copy|{}|{}", damaged.display(), state.display());
                lab.script(A, &[line]);
            }),
        ];
        for (first, second, reason, prepare) in cases {
            let lab = Lab::codex(&[A, B, C]);
            moves(&lab, B, true, true, true);
            prepare(&lab);
            let results = lab.execute(&lab.plan(Request::Archive(&ids(&[A, B]))));
            assert_eq!(statuses(&results), [first, second], "{results:?}");
            assert_reason(&results[0], reason);
        }

        // One of two files moves back.
        let lab = Lab::codex(&[B]);
        lab.fixture.codex(A, true, "", "");
        let folder = lab.fixture.path("codex č 東/archived_sessions");
        let name = lab.fixture.rollout(A);
        let first = folder.join(name.file_name().unwrap());
        let second = format!("rollout-2026-12-13T12-00-00-{A}_{C}.jsonl");
        fs::copy(first, folder.join(second)).unwrap();
        moves(&lab, A, false, true, true);
        let results = lab.execute(&lab.plan(Request::Unarchive(&ids(&[A]))));
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_reason(&results[0], "one clear place");

        // It changed after the preview.
        let lab = Lab::codex(&[A]);
        let plan = lab.plan(Request::Archive(&ids(&[A])));
        let path = lab.fixture.rollout(A);
        let text = fs::read_to_string(&path).unwrap() + "{}\n";
        fs::write(path, text).unwrap();
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped], "{results:?}");
        assert_eq!(lab.log(), [""; 0]);
    }

    #[test]
    fn archive_timeout_is_unknown() {
        #[cfg(target_os = "linux")]
        if !isolated_timeout("archive_timeout_is_unknown") {
            return;
        }
        let mut lab = Lab::codex(&[A]);
        lab.timeout = Duration::from_secs(3);
        lab.script(A, &["sleep".into()]);
        let results = lab.execute(&lab.plan(Request::Archive(&ids(&[A]))));
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_nonzero_exit_after_removing_or_moving_everything_is_unknown() {
        for archive in [false, true] {
            let lab = Lab::codex(&[A, B]);
            if archive {
                moves(&lab, A, true, true, true);
            } else {
                lab.deletes(A, &[A], &[A]);
            }
            let script = lab.fixture.path(&format!("bin/{A}.txt"));
            let text = fs::read_to_string(&script).unwrap();
            fs::write(script, text + "fail\n").unwrap();
            let ids = ids(&[A, B]);
            let request = if archive {
                Request::Archive(&ids)
            } else {
                Request::Delete(&ids)
            };
            let results = lab.execute(&lab.plan(request));
            assert_eq!(statuses(&results), [Unknown, Skipped], "{results:?}");
            assert_eq!(lab.log().len(), 1);
            assert!(lab.log()[0].ends_with(A));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_files_block_even_after_a_closed_preview() {
        let lab = Lab::codex(&[A]);
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let _held = fs::File::open(lab.fixture.rollout(A)).unwrap();
        lab.deletes(A, &[A], &[A]);
        assert_eq!(statuses(&lab.execute(&plan)), [Skipped]);
        assert!(lab.log().is_empty());
        assert!(lab.fixture.rollout(A).exists());

        let lab = claude();
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let op = &plan.operations[0];
        let _held = fs::File::open(&op.files.last().unwrap().file.path).unwrap();
        let before = remaining(op);
        let result = lab.execute(&plan);
        assert_eq!(remaining(op), before);
        assert_reason(&result[0], "may be open");

        let lab = purge_lab();
        let plan = lab.purge(lab.dry_run());
        let _held = fs::File::open(lab.fixture.home("projects/p/memory/MEMORY.md")).unwrap();
        assert_eq!(statuses(&lab.execute(&plan)), [Skipped]);
        assert!(!lab.log().iter().any(|s| s.ends_with("--yes")));
    }

    #[test]
    fn a_kept_copy_is_said_next_to_deleted() {
        let lab = claude();
        let copy = lab
            .fixture
            .home(&format!("projects/p/{A}.jsonl.superseded.1"));
        write(&copy, "the whole conversation");
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Deleted, Deleted], "{results:?}");
        assert_reason(&results[0], "can hold the whole conversation");
        assert_reason(&results[0], copy.to_str().unwrap());
        // Not on the other one, and the shared memory is not a copy.
        assert_eq!(results[1].reason, "");
        assert!(copy.exists());
    }

    #[test]
    #[cfg(windows)]
    fn space_is_measured_and_blocked_items_are_reported() {
        use std::os::windows::fs::OpenOptionsExt;
        let lab = claude();
        let [_, data] = lab.fixture.collect();
        let plan = tested(&data, Request::Delete(&ids(&[A, B, C])));
        assert_eq!(plan.blocked.len(), 1);
        let transcript = plan.operations[0].files.last().unwrap().clone();
        let mut options = fs::File::options();
        let held = options.read(true).share_mode(1);
        let held = held.open(&transcript.file.path).unwrap();
        let results = lab.execute(&plan);
        assert_eq!(
            statuses(&results),
            [Partial, Deleted, Skipped],
            "{results:?}"
        );
        let planned = plan.operations[0].reclaimed;
        assert_eq!(results[0].before, Some(planned));
        assert_eq!(results[0].after, Some(transcript.file.size));
        assert_eq!(results[1].reclaimed(), Some(plan.operations[1].reclaimed));
        assert_eq!(results[2].subject, Subject::session(C));
        assert_eq!(results[2].reclaimed(), None);
        drop(held);

        let lab = purge_lab();
        let plan = lab.purge(lab.dry_run());
        let results = lab.execute(&plan);
        // With the memory.
        assert_eq!(results[0].reclaimed(), Some(plan.reclaimed()));
    }

    pub fn claude() -> Lab {
        let lab = Lab::new();
        lab.fixture.claude_project();
        lab
    }

    /// Every path below the fixture.
    fn listing(folder: &Path) -> BTreeSet<PathBuf> {
        let mut found = BTreeSet::new();
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                found.extend(listing(&path));
            }
            found.insert(path);
        }
        found
    }

    #[test]
    fn claude_sessions_lose_exactly_the_listed_files() {
        let lab = claude();
        let root = lab.fixture.path("");
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let operation = &plan.operations[0];
        let mut expected = listing(&root);
        for path in operation.files.iter().map(|f| &f.file.path) {
            assert!(expected.remove(path));
        }
        for folder in &operation.folders {
            assert!(expected.remove(&folder.path));
        }
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert_eq!(
            (results[0].reason.as_str(), results[0].leftovers.len()),
            ("", 0)
        );
        assert_eq!(listing(&root), expected);
        assert!(expected.contains(&lab.fixture.home(&format!("projects/p/{B}.jsonl"))));
        // Claude Code itself is never started for this.
        assert_eq!(lab.log(), [""; 0]);
    }

    #[test]
    fn a_claude_session_that_changed_after_the_preview_is_skipped() {
        type Change = fn(&Lab);
        let changes: [(&str, Change); 7] = [
            ("changed since the preview", |lab| {
                let path = lab.fixture.home(&format!("tasks/{A}/1.json"));
                write(&path, "123456");
            }),
            ("changed since the preview", |lab| {
                write(&lab.fixture.home(&format!("tasks/{A}/2.json")), "x");
            }),
            ("changed since the preview", |lab| {
                write(&lab.fixture.home(&format!("session-env/{A}/x.sh")), "x");
            }),
            ("changed since the preview", |lab| {
                fs::remove_file(lab.fixture.home(&format!("debug/{A}.txt"))).unwrap();
            }),
            ("is a link", |lab| {
                let outside = lab.fixture.path("outside");
                write(&outside.join("precious.txt"), "x");
                junction(&lab.fixture.home(&format!("tasks/{A}/link")), &outside);
            }),
            // An equal folder behind a junction.
            ("unexpected type", |lab| {
                let folder = lab.fixture.home(&format!("tasks/{A}"));
                fs::rename(&folder, lab.fixture.path("moved")).unwrap();
                junction(&folder, &lab.fixture.path("moved"));
            }),
            ("quit the app", |lab| lab.processes.set(claude_app)),
        ];
        for (reason, change) in changes {
            let lab = claude();
            let plan = lab.plan(Request::Delete(&ids(&[A, B])));
            change(&lab);
            let before = listing(&lab.fixture.path(""));
            let results = lab.execute(&plan);
            assert_eq!(results[0].status, Skipped, "{results:?}");
            assert_reason(&results[0], reason);
            let mut after = listing(&lab.fixture.path(""));
            if results[1].status == Deleted {
                after.insert(lab.fixture.home(&format!("projects/p/{B}.jsonl")));
            } else {
                // The running app blocks every session.
                assert_reason(&results[1], reason);
            }
            assert_eq!(after, before);
        }
    }

    #[test]
    #[cfg(windows)]
    fn a_locked_file_keeps_the_transcript() {
        use std::os::windows::fs::OpenOptionsExt;
        let lab = claude();
        let plan = lab.plan(Request::Delete(&ids(&[A, B])));
        let files = &plan.operations[0].files;
        let transcript = &files.last().unwrap().file.path;
        let lock = |path: &Path| {
            // Others may read it, but not delete it.
            let mut options = fs::File::options();
            options.read(true).share_mode(1).open(path).unwrap()
        };
        let locked = &files[files.len() - 2].file.path;
        let held = lock(locked);
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Partial, Deleted], "{results:?}");
        assert_reason(&results[0], locked.to_str().unwrap());
        assert!(results[0].leftovers.contains(&EffectResult::Failed(format!(
            "{} is still there",
            transcript.display()
        ))));
        assert!(transcript.exists());
        drop(held);
        // It is still listed, so it can be tried again.
        let held = lock(transcript);
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Failed], "{results:?}");
        drop(held);
        assert_eq!(statuses(&lab.delete(&[A])), [Deleted]);
    }

    #[test]
    fn a_file_that_appears_during_the_deletion_keeps_the_transcript() {
        let lab = claude();
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let operation = &plan.operations[0];
        let late = lab.fixture.home(&format!("tasks/{A}/late.json"));
        write(&late, "x");
        let error = remove(&operation.files, &operation.folders, &none).unwrap_err();
        assert!(error.contains("late.json is not in the plan"), "{error}");
        let transcript = &operation.files.last().unwrap().file.path;
        assert_eq!(remaining(operation).len(), 1 + operation.folders.len());
        assert!(transcript.exists() && late.exists());
    }

    #[test]
    fn a_transcript_that_grew_after_the_recheck_is_not_deleted() {
        let lab = claude();
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let operation = &plan.operations[0];
        let transcript = &operation.files.last().unwrap().file.path;
        let grown = fs::read_to_string(transcript).unwrap() + "more";
        write(transcript, &grown);
        let error = remove(&operation.files, &operation.folders, &none).unwrap_err();
        assert!(error.contains("has changed"), "{error}");
        assert_eq!(fs::read_to_string(transcript).unwrap(), grown);
    }

    #[test]
    fn claude_code_that_starts_late_keeps_the_transcript_and_the_project() {
        for (id, status) in [(A, Partial), (B, Failed)] {
            let mut lab = claude();
            lab.claude_after = if cfg!(target_os = "linux") && id == A {
                2
            } else {
                1
            };
            let results = lab.delete(&[id]);
            assert_eq!(statuses(&results), [status], "{results:?}");
            assert_reason(&results[0], "Claude Code is running");
            let transcript = lab.fixture.home(&format!("projects/p/{id}.jsonl"));
            assert!(transcript.exists());
        }

        let mut lab = purge_lab();
        lab.claude_after = 2;
        let plan = lab.purge(lab.dry_run());
        let before = listing(&lab.fixture.home(""));
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped], "{results:?}");
        assert_reason(&results[0], "Claude Code is running");
        assert_eq!(listing(&lab.fixture.home("")), before);
        assert!(!lab.log().iter().any(|line| line.ends_with("--yes")));
    }

    #[test]
    fn a_session_that_comes_back_is_not_deleted() {
        let mut lab = claude();
        lab.on_find = Box::new(|fixture, call| {
            // A client writes A again while B is next.
            if call == 1 {
                fixture.claude("my app", A);
            }
        });
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Partial, Deleted], "{results:?}");
        assert_reason(&results[0], "listed again");
    }

    /// `bare_project` with a program that purges its memory, prompts and entry.
    pub fn bare_lab() -> Lab {
        let lab = Lab::new();
        lab.fixture.bare_project();
        let all = "project transcripts (.jsonl) and memory/";
        let text = lab.fixture.bare_dry_run(Some(all), &[], "");
        write(&lab.fixture.path("bin/plan"), &text);
        let show = format!("show|{}", lab.fixture.path("bin/plan").display());
        lab.script("--dry-run", &[show]);
        write(&lab.fixture.path("bin/settings"), r#"{"projects": {}}"#);
        lab.script(
            "--yes",
            &[
                format!("remove folder|{}", lab.fixture.bare_folder().display()),
                new_settings(&lab),
            ],
        );
        nothing_after(&lab);
        lab
    }

    fn new_settings(lab: &Lab) -> String {
        let (new, old) = (
            lab.fixture.path("bin/settings"),
            lab.fixture.home(".claude.json"),
        );
        format!("copy|{}|{}", new.display(), old.display())
    }

    #[test]
    fn a_storage_subject_cannot_run_a_session_command() {
        let lab = claude();
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let mut operation = plan.operations[0].clone();
        operation.sessions.clear();
        let path = operation.files[0].file.path.clone();
        let access = Access {
            env: &|_| panic!("a reserved subject must not read inventory"),
            processes: &none,
            find: &|| panic!("a reserved subject must not run a provider"),
            folder: Path::new(""),
            timeout: Duration::ZERO,
            proceed: &|_| true,
        };
        let mut executor = Executor {
            access: &access,
            plan: &plan,
            cache: Cache::default(),
            next: None,
            #[cfg(target_os = "linux")]
            batch_storage: None,
        };
        operation.subject = Subject::StorageDirectory {
            root: lab.fixture.home("projects"),
            path: lab.fixture.home("projects/p"),
        };
        assert!(operation.subject.primary_id().is_none());
        let result = executor.operation(&operation, None);
        assert_eq!(result.status, Unsupported);
        assert!(path.exists());
    }

    #[test]
    fn a_project_without_sessions_is_purged_and_checked() {
        let edit = |lab: &Lab, change: &dyn Fn(String) -> String| {
            let script = lab.fixture.path("bin/--yes.txt");
            fs::write(&script, change(fs::read_to_string(&script).unwrap())).unwrap();
        };
        let lab = bare_lab();
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert_eq!(
            results[0].subject,
            Subject::Project(purge_path(&lab.fixture.path("my app")))
        );
        assert!(!lab.fixture.bare_folder().exists());

        // The program says that all went well, but the entry is still there.
        let lab = bare_lab();
        edit(&lab, &|text| text.replace(&(new_settings(&lab) + "\n"), ""));
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_reason(&results[0], "claude purge");

        // Or the settings are gone or damaged, and no dry run may make new ones.
        for settings in ["", "{"] {
            let lab = bare_lab();
            write(&lab.fixture.path("bin/settings"), settings);
            let results = lab.execute(&lab.purge(lab.dry_run()));
            assert_eq!(statuses(&results), [Unknown], "{results:?}");
            assert!(lab.log().last().unwrap().ends_with("--yes"));
        }

        // Nothing changed, with memory and without any file.
        for memory in [true, false] {
            let lab = bare_lab();
            if !memory {
                fs::remove_dir_all(lab.fixture.bare_folder()).unwrap();
                let text = lab.fixture.bare_dry_run(None, &[], "");
                fs::write(lab.fixture.path("bin/plan"), text).unwrap();
            }
            lab.script("--yes", &["fail".into()]);
            let results = lab.execute(&lab.purge(lab.dry_run()));
            assert_eq!(statuses(&results), [Failed], "{results:?}");
        }
    }

    #[test]
    fn a_project_without_sessions_needs_readable_settings() {
        let lab = bare_lab();
        let plan = lab.purge(lab.dry_run());
        let settings = lab.fixture.home(".claude.json");
        let saved = fs::read(&settings).unwrap();
        let started = lab.log().len();
        for (file, text) in [(".claude.json", "{"), (".config.json", "{}")] {
            write(&lab.fixture.home(file), text);
            assert!(
                lab.dry_run()
                    .unwrap_err()
                    .starts_with("no dry run was made")
            );
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [Skipped], "{results:?}");
            fs::write(&settings, &saved).unwrap();
        }
        fs::remove_file(lab.fixture.home(".config.json")).unwrap();
        // Another program removed the entry.
        fs::write(&settings, r#"{"projects": {}}"#).unwrap();
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        assert!(
            !lab.log()[started..]
                .iter()
                .any(|line| line.ends_with("--yes"))
        );
        assert!(lab.fixture.bare_folder().join("memory/MEMORY.md").exists());
    }

    /// `claude_project` with a program that purges it.
    pub fn purge_lab() -> Lab {
        let lab = claude();
        let project = lab.fixture.path("my app");
        let entry = project
            .to_str()
            .unwrap()
            .replace(std::path::MAIN_SEPARATOR, "/");
        lab.fixture.settings(&[&entry]);
        write(&lab.fixture.path("bin/settings"), r#"{"projects": {}}"#);
        let text = lab.fixture.dry_run(" and memory/", &[], "");
        write(&lab.fixture.path("bin/plan"), &text);
        let show = format!("show|{}", lab.fixture.path("bin/plan").display());
        lab.script("--dry-run", &[show]);
        let folder = |name: &str| format!("remove folder|{}", lab.fixture.home(name).display());
        let debug = lab.fixture.home(&format!("debug/{A}.txt"));
        lab.script(
            "--yes",
            &[
                folder("projects/p"),
                folder(&format!("tasks/{A}")),
                format!("remove|{}", debug.display()),
                new_settings(&lab),
                // Now the dry run has a form that KLeaner does not know.
                format!("remove|{}", lab.fixture.path("bin/plan").display()),
                format!(
                    "copy|{}|{}",
                    lab.fixture.path("bin/log").display(),
                    lab.fixture.path("bin/plan").display()
                ),
            ],
        );
        lab
    }

    #[test]
    fn a_purge_removes_the_empty_memory_folder_with_the_transcripts() {
        let lab = purge_lab();
        let memory = lab.fixture.home("projects/p/memory");
        fs::remove_file(memory.join("MEMORY.md")).unwrap();
        let text = lab.fixture.dry_run("", &[], "");
        fs::write(lab.fixture.path("bin/plan"), text).unwrap();
        nothing_after(&lab);
        let plan = lab.purge(lab.dry_run());
        let operation = &plan.operations[0];
        assert!(operation.folders.iter().any(|folder| folder.path == memory));
        assert!(!operation.kept.iter().any(|entry| entry.path == memory));
        assert!(operation.memory == plan::MemoryEffect::RemoveEmpty(memory.clone()));

        // Even if the dry run stays the same, a new file invalidates the preview.
        let file = memory.join("topic.md");
        write(&file, "new");
        assert_eq!(statuses(&lab.execute(&plan)), [Skipped]);
        assert!(!lab.log().iter().any(|line| line.ends_with("--yes")));
        fs::remove_file(file).unwrap();
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn claude_private_cleanup_unlinks_only_reviewed_leaves() {
        use std::os::unix::fs::symlink;
        for purge in [false, true] {
            let lab = purge_lab();
            nothing_after(&lab);
            let f = &lab.fixture;
            let temp = f.path(&format!(
                "tmp/{}/2fee/{A}",
                crate::claude::tests::temp_name()
            ));
            let task = temp.join("tasks/a1.output");
            fs::create_dir(task.parent().unwrap()).unwrap();
            symlink(
                f.home(&format!("projects/p/{A}/subagents/agent-a1.jsonl")),
                &task,
            )
            .unwrap();
            let log = f.home(&format!("debug/{A}.txt"));
            let latest = f.home("debug/latest");
            symlink(&log, &latest).unwrap();
            let kept = f.home(&format!("session-env/{B}/sessionstart-hook-0.sh"));
            write(&kept, "synthetic hook");
            let unrelated = f.path("control");
            write(&unrelated, "survivor");
            let untouched = temp.parent().unwrap().join("other");
            symlink(&unrelated, &untouched).unwrap();
            let plan = if purge {
                lab.purge(lab.dry_run())
            } else {
                lab.plan(Request::Delete(&ids(&[A])))
            };
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [Deleted], "{results:?}");
            for path in [&temp, &latest, &log, &f.home(&format!("session-env/{A}"))] {
                assert!(is_gone(path), "{path:?}");
            }
            assert_eq!(fs::read_link(untouched).unwrap(), unrelated);
            assert_eq!(fs::read_to_string(unrelated).unwrap(), "survivor");
            assert_eq!(fs::read_to_string(kept).unwrap(), "synthetic hook");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_changed_latest_link_keeps_the_link_and_allows_the_original_delete() {
        use std::os::unix::fs::symlink;
        let lab = claude();
        let f = &lab.fixture;
        let latest = f.home("debug/latest");
        symlink(f.home(&format!("debug/{A}.txt")), &latest).unwrap();
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let other = f.home(&format!("debug/{B}.txt"));
        write(&other, "surviving log");
        let replacement = f.home("debug/replacement");
        symlink(&other, &replacement).unwrap();
        fs::rename(replacement, &latest).unwrap();
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert!(!f.home(&format!("projects/p/{A}.jsonl")).exists());
        assert_eq!(fs::read_link(&latest).unwrap(), other);
        assert_eq!(fs::read_to_string(other).unwrap(), "surviving log");
        assert!(
            results[0]
                .leftovers
                .iter()
                .any(|left| left.to_string().contains("debug/latest stays"))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn old_empty_storage_is_selected_by_its_literal_path_and_rechecked() {
        let lab = claude();
        let f = &lab.fixture;
        let path = f.home("projects/-old-project");
        fs::create_dir_all(path.join("memory")).unwrap();
        let plan = lab.plan(Request::PruneStorage(std::slice::from_ref(&path)));
        let hidden = path.join("memory/.hidden");
        write(&hidden, "");
        assert_eq!(statuses(&lab.execute(&plan)), [Skipped]);
        assert!(hidden.exists());
        fs::remove_file(hidden).unwrap();
        assert_eq!(statuses(&lab.execute(&plan)), [Deleted]);
        assert!(!path.exists());
        assert!(lab.log().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn delete_prunes_only_after_the_last_session_and_empty_memory() {
        let lab = claude();
        let f = &lab.fixture;
        let folder = f.home("projects/p");
        fs::remove_file(folder.join("memory/MEMORY.md")).unwrap();
        assert_eq!(statuses(&lab.delete(&[A, B])), [Deleted, Deleted]);
        assert!(!folder.exists());
    }

    #[test]
    fn claude_fork_results_are_kept_until_the_referring_session_is_deleted() {
        for select_fork in [false, true] {
            let lab = claude();
            let f = &lab.fixture;
            let output = f.home(&format!("projects/p/{A}/tool-results/fixture.txt"));
            write(&output, "large synthetic result");
            let fork = f.home(&format!("projects/p/{B}.jsonl"));
            let row = serde_json::json!({
                "type": "user", "sessionId": B, "cwd": f.path("my app"),
                "message": {"content": format!("<persisted-output>{}</persisted-output>", output.display())}
            });
            write(&fork, &format!("{row}\n"));
            let targets: &[_] = if select_fork { &[A, B] } else { &[A] };
            let results = lab.delete(targets);
            assert!(results.iter().all(|r| r.status == Deleted), "{results:?}");
            assert!(!f.home(&format!("projects/p/{A}.jsonl")).exists());
            if select_fork {
                assert_eq!(results[0].subject, Subject::session(B));
                assert!(!output.exists());
            } else {
                assert_eq!(
                    fs::read_to_string(&output).unwrap(),
                    "large synthetic result"
                );
                assert_eq!(fs::read_to_string(&fork).unwrap(), format!("{row}\n"));
            }
        }
    }

    #[test]
    fn mutually_referring_claude_sessions_release_results_after_both_transcripts_go() {
        for stop in [false, true] {
            let mut lab = claude();
            if stop {
                lab.stop_after = 1;
            }
            let f = &lab.fixture;
            let output = |id| f.home(&format!("projects/p/{id}/tool-results/result.txt"));
            for (id, consumer) in [(A, B), (B, A)] {
                write(&output(id), "synthetic tool result");
                let row = serde_json::json!({
                    "type": "user", "sessionId": consumer, "cwd": f.path("my app"),
                    "message": output(id)
                });
                write(
                    &f.home(&format!("projects/p/{consumer}.jsonl")),
                    &format!("{row}\n"),
                );
            }
            let results = lab.delete(&[A, B]);
            if stop {
                assert_eq!(statuses(&results), [Partial, Skipped], "{results:?}");
                assert_eq!(
                    fs::read_to_string(output(A)).unwrap(),
                    "synthetic tool result"
                );
            } else {
                assert_eq!(statuses(&results), [Deleted, Deleted], "{results:?}");
                for id in [A, B] {
                    assert!(!f.home(&format!("projects/p/{id}")).exists());
                }
            }
        }
    }

    #[test]
    fn unrelated_claude_transcripts_and_settings_preserve_legacy_delete_and_purge() {
        let cases = [
            "missing cwd",
            "unfinished row",
            "oversized row",
            "invalid project settings",
            "invalid home settings",
            #[cfg(target_os = "linux")]
            "linked project settings",
            #[cfg(target_os = "linux")]
            "linked home settings",
        ];
        for case in cases {
            for purge in [false, true] {
                let lab = purge_lab();
                nothing_after(&lab);
                let f = &lab.fixture;
                let other = f.path("other");
                let control = f.home(&format!("projects/other/{C}.jsonl"));
                let row = serde_json::json!({"type": "user", "sessionId": C, "cwd": other});
                let data = match case {
                    "missing cwd" => format!("{{\"type\":\"user\",\"sessionId\":\"{C}\"}}\n"),
                    "unfinished row" => format!("{row}\n{{\"type\":"),
                    "oversized row" => format!("{row}\n{}", "x".repeat(8 * 1024 * 1024 + 1)),
                    _ => format!("{row}\n"),
                };
                write(&control, &data);
                match case {
                    "invalid project settings" => write(&other.join(".claude/settings.json"), "{"),
                    "invalid home settings" => write(&f.home("settings.json"), "{"),
                    #[cfg(target_os = "linux")]
                    "linked project settings" | "linked home settings" => {
                        let target = f.path("dotfiles/settings.json");
                        write(&target, "{}");
                        if case == "linked project settings" {
                            fs::create_dir_all(&other).unwrap();
                            std::os::unix::fs::symlink(
                                target.parent().unwrap(),
                                other.join(".claude"),
                            )
                            .unwrap();
                        } else {
                            std::os::unix::fs::symlink(&target, f.home("settings.json")).unwrap();
                        }
                    }
                    _ => (),
                }
                let output = f.home(&format!("projects/p/{A}/tool-results/result.txt"));
                let tasks = f.home(&format!("tasks/{A}/1.json"));
                write(&output, "synthetic tool result");
                let plan = if purge {
                    lab.purge(lab.dry_run())
                } else {
                    lab.plan(Request::Delete(&ids(&[A])))
                };
                if purge {
                    assert!(
                        matches!(plan.operations[0].method, Method::Purge { .. }),
                        "{case}"
                    );
                }
                let results = lab.execute(&plan);
                assert!(
                    matches!(results[0].status, Deleted | Partial),
                    "{case}: {results:?}"
                );
                assert!(!f.home(&format!("projects/p/{A}.jsonl")).exists(), "{case}");
                assert!(!output.exists() && !tasks.exists(), "{case}");
                if purge {
                    assert!(
                        lab.log().iter().any(|line| line.ends_with("--yes")),
                        "{case}"
                    );
                    assert!(!f.home("projects/p/memory").exists(), "{case}");
                }
                assert_eq!(fs::read_to_string(control).unwrap(), data);
            }
        }
    }

    #[test]
    fn a_reference_on_an_unfinished_line_and_a_known_override_are_protected() {
        for override_only in [false, true] {
            let lab = purge_lab();
            let f = &lab.fixture;
            let other = f.path("other");
            let control = f.home(&format!("projects/other/{C}.jsonl"));
            let row = serde_json::json!({"type": "user", "sessionId": C, "cwd": other});
            let output = f.home(&format!("projects/p/{A}/tool-results/result.txt"));
            let tasks = f.home(&format!("tasks/{A}/1.json"));
            let protected = if override_only {
                write(
                    &other.join(".claude/settings.json"),
                    &format!(r#"{{"env":{{"CLAUDE_CODE_TASK_LIST_ID":"{A}"}}}}"#),
                );
                write(&control, &format!("{row}\n"));
                &tasks
            } else {
                let path = serde_json::to_string(&output).unwrap();
                write(&control, &format!("{row}\n{{\"message\":{path}"));
                write(&output, "synthetic tool result");
                &output
            };
            let bytes = fs::read(&control).unwrap();
            let [_, data] = f.collect();
            let project = f.path("my app");
            let plan = tested(
                &data,
                Request::Purge {
                    project: &project,
                    dry_run: lab.dry_run(),
                },
            );
            assert!(
                plan.operations
                    .iter()
                    .all(|op| !matches!(op.method, Method::Purge { .. }))
            );
            let reason = explain_blocks(&plan.blocked[0].reasons);
            assert!(
                reason.contains(if override_only {
                    "task-list override"
                } else {
                    "can still use these tool results"
                }),
                "{reason}"
            );
            assert_eq!(statuses(&lab.delete(&[A])), [Deleted]);
            assert!(protected.is_file());
            assert_eq!(fs::read(control).unwrap(), bytes);
        }
    }

    #[test]
    fn native_purge_reviews_memory_with_a_worktree_or_known_subproject() {
        for worktree in [true, false] {
            let lab = purge_lab();
            nothing_after(&lab);
            let f = &lab.fixture;
            let project = f.path("my app");
            fs::create_dir(project.join(".git")).unwrap();
            if worktree {
                write(
                    &project.join(".git/worktrees/disconnected/gitdir"),
                    "synthetic stale worktree",
                );
            } else {
                let child = project.join("child");
                let spell = |path: &Path| {
                    let text = path.display().to_string();
                    if cfg!(windows) {
                        text.replace('\\', "/")
                    } else {
                        text
                    }
                };
                f.settings(&[&spell(&project), &spell(&child)]);
            }
            let [_, data] = f.collect();
            let plan = tested(
                &data,
                Request::Purge {
                    project: &project,
                    dry_run: lab.dry_run(),
                },
            );
            assert!(plan.blocked.is_empty(), "{plan:?}");
            assert!(
                plan.warnings
                    .iter()
                    .any(|warning| warning.contains("listed memory files"))
            );
            if worktree {
                let result = lab.execute(&plan);
                assert_eq!(statuses(&result), [Deleted], "{result:?}");
                assert!(!f.home("projects/p/memory/MEMORY.md").exists());
            }
        }
    }

    #[test]
    fn claude_rechecks_surviving_transcripts_even_with_unchanged_size_and_mtime() {
        let lab = claude();
        let f = &lab.fixture;
        let output = f.home(&format!("projects/p/{A}/tool-results/fixture.txt"));
        write(&output, "large synthetic result");
        let fork = f.home(&format!("projects/p/{B}.jsonl"));
        let row = serde_json::json!({
            "type": "user", "sessionId": B, "cwd": f.path("my app"), "message": output
        })
        .to_string();
        let old = row.replace(A, C);
        assert_eq!(row.len(), old.len());
        write(&fork, &format!("{old}\n"));
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let stamp = fs::metadata(&fork).unwrap().modified().unwrap();
        #[cfg(windows)]
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&fork, format!("{row}\n")).unwrap();
        fs::File::options()
            .write(true)
            .open(&fork)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert_eq!(fs::metadata(&fork).unwrap().modified().unwrap(), stamp);
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped], "{results:?}");
        assert_eq!(
            fs::read_to_string(output).unwrap(),
            "large synthetic result"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unverified_temp_file_does_not_block_native_purge() {
        let lab = purge_lab();
        nothing_after(&lab);
        let f = &lab.fixture;
        let temp = f.path(&format!(
            "tmp/{}/2fee/{A}/x.output",
            crate::claude::tests::temp_name()
        ));
        let control = f.path("hard-link-control");
        fs::hard_link(&temp, &control).unwrap();
        let plan = lab.purge(lab.dry_run());
        assert!(
            plan.operations[0]
                .exclusions
                .iter()
                .any(|e| e.to_string().contains("x.output stays"))
        );
        let results = lab.execute(&plan);
        assert!(
            matches!(results[0].status, Deleted | Partial),
            "{results:?}"
        );
        assert!(lab.log().iter().any(|line| line.ends_with("--yes")));
        assert_eq!(fs::read(&temp).unwrap(), fs::read(&control).unwrap());
        assert!(!f.home(&format!("projects/p/{A}.jsonl")).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parent_purge_waits_for_nested_project_purge_after_child_delete() {
        let lab = purge_lab();
        let f = &lab.fixture;
        let parent = f.path("my app");
        let child = parent.join("child");
        let transcript = project_session(f, "my app/child", C);
        let history = f.home("history.jsonl");
        let settings = f.home(".claude.json");
        f.settings(&[parent.to_str().unwrap(), child.to_str().unwrap()]);
        let child_prompt = format!(
            "{}\n",
            serde_json::json!({"project":child,"sessionId":C,"display":"fixture","timestamp":1})
        );
        write(&history, &child_prompt);

        let parent_review = |prompt_count| {
            let [_, data] = f.collect();
            let text = f
                .dry_run(" and memory/", &[], "")
                .replace("0 prompt(s)", &format!("{prompt_count} prompt(s)"));
            tested(
                &data,
                Request::Purge {
                    project: &parent,
                    dry_run: DryRun::parse(&text, ""),
                },
            )
        };
        let blocked = |plan: &Plan| {
            assert!(
                plan.operations
                    .iter()
                    .all(|op| !matches!(op.method, Method::Purge { .. })),
                "{plan:?}"
            );
            let reason = explain_blocks(&plan.blocked[0].reasons);
            assert!(
                reason.contains(child.to_str().unwrap()) && reason.contains("Purge it first"),
                "{reason}"
            );
            assert!(!reason.contains("Delete or purge"), "{reason}");
            reason
        };
        assert!(blocked(&parent_review(1)).contains("has sessions"));
        let original_settings = fs::read(&settings).unwrap();
        assert_eq!(statuses(&lab.delete(&[C])), [Deleted]);
        assert!(!transcript.exists());
        assert_eq!(fs::read_to_string(&history).unwrap(), child_prompt);
        assert_eq!(fs::read(&settings).unwrap(), original_settings);
        assert!(blocked(&parent_review(1)).contains("would remove prompt history"));

        let child_preview = format!(
            "Purge plan for {child}:\n\n  config: projects[\"{child}\"]\n           project entry\n  filter: {history}\n           1 prompt(s)\n\nDry run: 2 item(s) would be deleted.\n",
            child = child.display(),
            history = history.display(),
        );
        let preview_file = f.path("bin/child-preview");
        write(&preview_file, &child_preview);
        lab.script("--dry-run", &[format!("show|{}", preview_file.display())]);
        let mut purged_settings: serde_json::Value =
            serde_json::from_slice(&original_settings).unwrap();
        purged_settings["projects"]
            .as_object_mut()
            .unwrap()
            .remove(child.to_str().unwrap());
        write(&f.path("bin/settings"), &purged_settings.to_string());
        let after_reply = f.path("bin/child-purged");
        write(
            &after_reply,
            &format!(
                "No Claude Code project data found for {} under {}.\n",
                child.display(),
                f.home("").display()
            ),
        );
        lab.script("purged", &[format!("complain|{}", after_reply.display())]);
        lab.script(
            "--yes",
            &[
                new_settings(&lab),
                format!("remove|{}", history.display()),
                format!(
                    "copy|{}|{}",
                    f.path("bin/purged.txt").display(),
                    f.path("bin/--dry-run.txt").display()
                ),
            ],
        );
        let child_plan = lab.plan(Request::Purge {
            project: &child,
            dry_run: DryRun::parse(&child_preview, ""),
        });
        let results = lab.execute(&child_plan);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert!(!history.exists());
        let parent_plan = parent_review(0);
        assert!(parent_plan.blocked.is_empty(), "{parent_plan:?}");
        assert!(matches!(
            parent_plan.operations[0].method,
            Method::Purge { .. }
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn purge_fallback_preserves_surviving_subfolder_history_and_shared_tasks() {
        let lab = purge_lab();
        let f = &lab.fixture;
        let project = f.path("my app");
        let child = project.join("child");
        f.settings(&[project.to_str().unwrap(), child.to_str().unwrap()]);
        let config = f.home(".claude.json");
        let settings_before = fs::read(&config).unwrap();
        let tasks = f.home(&format!("tasks/{A}/1.json"));
        write(
            &f.home("settings.json"),
            &format!(r#"{{"env":{{"CLAUDE_CODE_TASK_LIST_ID":"{A}"}}}}"#),
        );
        let history = f.home("history.jsonl");
        let row = |path: &Path, id: &str| {
            format!(
                "{}\n",
                serde_json::json!({
                    "project": path, "sessionId": id, "timestamp": 1, "display": "fixture"
                })
            )
        };
        let survivor = row(&child, C);
        write(&history, &survivor);
        let [_, data] = f.collect();
        let plan = tested(
            &data,
            Request::Purge {
                project: &project,
                dry_run: lab.dry_run(),
            },
        );
        assert_eq!(
            plan.operations
                .iter()
                .filter(|o| o.method == Method::DeleteFiles)
                .count(),
            2
        );
        let reasons = explain_blocks(&plan.blocked[0].reasons);
        assert!(
            reasons.contains(child.to_str().unwrap()) && reasons.contains("Purge it first"),
            "{reasons}"
        );
        let results = lab.execute(&plan);
        assert_eq!(&statuses(&results)[..2], [Deleted, Deleted], "{results:?}");
        assert_eq!(fs::read(&config).unwrap(), settings_before);
        // The restricted action never applies Claude's broader history prefix filter.
        assert_eq!(fs::read_to_string(history).unwrap(), survivor);
        assert_eq!(fs::read_to_string(tasks).unwrap(), "12345");
        assert!(lab.log().iter().all(|line| line.ends_with("--dry-run")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restricted_purge_removes_only_reviewed_auto_memory() {
        let lab = bare_lab();
        let f = &lab.fixture;
        let folder = f.bare_folder();
        let private = folder.join("memory/MEMORY.md");
        let protected = folder.join("unknown.jsonl.bak");
        write(&protected, "synthetic backup");
        let project = f.path("my app");
        let [_, data] = f.collect();
        let plan = tested(
            &data,
            Request::Purge {
                project: &project,
                dry_run: lab.dry_run(),
            },
        );
        assert_eq!(plan.operations[0].method, Method::RestrictedMemory);
        let settings = fs::read(f.home(".claude.json")).unwrap();
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Deleted, Skipped], "{results:?}");
        assert!(!private.exists());
        assert!(folder.is_dir());
        assert_eq!(fs::read_to_string(protected).unwrap(), "synthetic backup");
        assert_eq!(fs::read(f.home(".claude.json")).unwrap(), settings);
        assert!(lab.log().iter().all(|line| line.ends_with("--dry-run")));
    }

    #[test]
    fn a_purge_repeats_its_dry_run() {
        let lab = purge_lab();
        let upload = lab.fixture.home(&format!("uploads/{A}/a.png"));
        write(&upload, "x");
        let plan = lab.purge(lab.dry_run());
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        assert_reason(&results[0], "the result cannot be checked: the dry run");
        assert_reason(&results[0], "can hold the whole conversation");
        let project = lab.fixture.path("my app").display().to_string();
        assert_eq!(
            results[0].subject,
            Subject::Project(PathBuf::from(&project))
        );
        assert_eq!(
            lab.log(),
            ["--dry-run", "--dry-run", "--yes", "--dry-run"]
                .map(|mode| format!("purge {project} {mode}"))
        );
        let unchecked = "the prompts and the settings entry were not checked";
        assert_eq!(
            results[0].leftovers,
            [EffectResult::Unverified(unchecked.into())]
        );
        // It is outside the native command and the Linux exact cleanup handles it separately.
        let temp = lab.fixture.path(&format!(
            "tmp/{}/2fee/{A}/x.output",
            crate::claude::tests::temp_name()
        ));
        assert_eq!(temp.exists(), cfg!(windows));
    }

    #[test]
    fn only_the_exact_reply_means_nothing_is_left() {
        let lab = purge_lab();
        let (project, home) = (lab.fixture.path("my app"), lab.fixture.home(""));
        let sentence = |project: &Path, home: &Path| {
            let (project, home) = (project.display(), home.display());
            format!("No Claude Code project data found for {project} under {home}.\n")
        };
        let good = sentence(&project, &home);
        nothing_after(&lab);
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert_eq!(results[0].reason, "");
        assert!(results[0].leftovers.is_empty());

        let [_, data] = lab.fixture.collect();
        let check = |code, stdout: &str, stderr: &str, truncated| {
            let output = run::Output {
                outcome: Outcome::Exited(code),
                stdout: stdout.into(),
                stderr: stderr.into(),
                truncated,
            };
            nothing_left(&output, &project, &data.roots).is_some()
        };
        assert!(check(1, "", &good, false));
        for (code, stdout, stderr, truncated) in [
            (0, "", good.clone(), false),
            (2, "", good.clone(), false),
            (1, "\n", good.clone(), false),
            (1, "", good.clone(), true),
            (1, "", String::new(), false),
            (1, "", format!("{good}Warning: x\n"), false),
            (1, "", format!("Warning: x\n{good}"), false),
            (1, "", sentence(&home, &home), false),
            (1, "", sentence(&project, &project), false),
        ] {
            assert!(!check(code, stdout, &stderr, truncated), "{code} {stderr}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn known_notes_about_other_projects_do_not_hide_that_nothing_is_left() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        use crate::{model::Origin, store};
        let roots = [store::root(
            RootKind::ClaudeHome,
            Origin::Environment,
            home.into(),
        )];
        let check = |project: &str, before: &str, notes: &str| {
            let home = home.display();
            let project = Path::new(project);
            let shown = project.display().to_string().replace('/', "\\");
            let output = run::Output {
                outcome: Outcome::Exited(1),
                stdout: Vec::new(),
                stderr: format!(
                    "{before}No Claude Code project data found for {shown} under {home}.\n{notes}"
                )
                .into(),
                truncated: false,
            };
            nothing_left(&output, project, &roots)
        };
        // Printed by Claude Code 2.1.358, with shorter folders.
        let similar = r"Sessions stay for a folder with a similar name: D:\t\project\my_app
  If that's this project's old path, run `claude purge <path>` for it too.
These stay, because they may belong to D:\t\project\my_app:
  D:\t\claude\projects\D--t-project-my-app\memory
  If no other project needs them, delete them by hand.
";
        let subfolder = r"Memory stays in D:\t\claude\projects\D--t-project-repo\memory
  It belongs to D:\t\project\repo, whose subfolders and worktrees share it.
";
        let repository = r"Transcripts stay for sessions in D:\t\project\side
Git's worktree list can be wrong or miss some worktrees, such as removed ones.
Check that each path belongs to this project, then run `claude purge <path>`.
";
        let parent = r"Memory stays in D:\t\claude\projects\D--t-project-parent-below\memory
  It belongs to D:\t\project\parent\below, whose subfolders and worktrees may share it.
";
        for (project, notes) in [
            (r"D:\t\project\my-app", similar),
            ("D:/t/project/my-app", similar),
            (r"D:\t\project\repo\sub", subfolder),
            (r"D:\t\project\repo", repository),
            // The note names a folder below it.
            (r"D:\t\project\parent", parent),
        ] {
            let found = check(project, "", notes).unwrap();
            assert_eq!(found.len(), notes.lines().count());
            assert_eq!(check(project, "Warning: x\n", notes), None);
            for more in [
                "Something new",
                "  dir:    D:\\x",
                "",
                "D:\\x\\memory",
                "  2 prompt(s) typed in this project",
            ] {
                assert_eq!(check(project, "", &format!("{notes}{more}\n")), None);
            }
        }
        // A listed path must be a memory folder.
        let other = similar.replace(r"my-app\memory", r"my-app\x.jsonl");
        assert_eq!(check(r"D:\t\project\my-app", "", &other), None);
        let relative = similar.replace(r"  D:\t\claude", "  claude");
        assert_eq!(check(r"D:\t\project\my-app", "", &relative), None);
        // A note about the purged project itself.
        for (project, notes) in [
            (r"D:\t\project\my_app", similar),
            (r"d:\t\project\repo", subfolder),
            (r"D:\t\project\side", repository),
            (r"D:\t\project\parent\below", parent),
        ] {
            assert_eq!(check(project, "", notes), None, "{project}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn a_purge_is_checked_for_every_spelling_of_the_project() {
        let lab = purge_lab();
        lab.fixture.claude("MY APP", C);
        let project = lab.fixture.path("my app");
        let home = lab.fixture.home("");
        let (shown, home) = (project.display(), home.display());
        let reply = lab.fixture.path("bin/reply");
        // The right answer for one spelling proves nothing for the other one.
        write(
            &reply,
            &format!("No Claude Code project data found for {shown} under {home}.\n"),
        );
        lab.script("purged", &[format!("complain|{}", reply.display())]);
        let script = lab.fixture.path("bin/--yes.txt");
        let copy = format!(
            "copy|{}|{}\n",
            lab.fixture.path("bin/purged.txt").display(),
            lab.fixture.path("bin/--dry-run.txt").display()
        );
        let text = fs::read_to_string(&script).unwrap();
        fs::write(&script, text + &copy).unwrap();
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        let other = lab.fixture.path("MY APP");
        let log = lab.log();
        assert_eq!(
            log[log.len() - 2..],
            [&project, &other].map(|path| format!("purge {} --dry-run", path.display()))
        );
        assert_eq!(log.iter().filter(|l| l.ends_with("--yes")).count(), 1);
    }

    #[test]
    fn a_changed_project_is_not_purged() {
        let rewrite = |lab: &Lab, text: &str| write(&lab.fixture.path("bin/plan"), text);
        type Change<'a> = (&'a str, &'a dyn Fn(&Lab));
        let changes: [Change; 10] = [
            // Only one more note.
            ("new since the preview", &|lab| {
                let text = lab.fixture.dry_run(" and memory/", &[], "Something new\n");
                rewrite(lab, &text);
            }),
            ("settings entry of D:/other", &|lab| {
                let item = "  config: projects[\"D:/other\"]";
                rewrite(lab, &lab.fixture.dry_run(" and memory/", &[item], ""));
            }),
            ("unknown form", &|lab| rewrite(lab, "")),
            ("dry run failed", &|lab| {
                lab.script("--dry-run", &["fail".into()])
            }),
            // The dry run does not show the size of the memory.
            ("data has changed", &|lab| {
                write(&lab.fixture.home("projects/p/memory/MEMORY.md"), "123456");
            }),
            // Another file of the same size.
            ("data has changed", &|lab| {
                let path = lab.fixture.home("projects/p/memory/MEMORY.md");
                write(&path, "54321");
                let file = fs::File::options().write(true).open(path).unwrap();
                file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
            }),
            ("data has changed", &|lab| lab.fixture.claude("my app", C)),
            ("2.1.352 can purge", &|lab| {
                lab.version.set(Version(2, 1, 352))
            }),
            ("quit the app", &|lab| lab.processes.set(claude_app)),
            #[cfg(windows)]
            ("not certain", &|lab| lab.processes.set(claude_terminal)),
            #[cfg(target_os = "linux")]
            ("Claude Code is running", &|lab| {
                lab.processes.set(claude_terminal)
            }),
        ];
        for (reason, change) in changes {
            let lab = purge_lab();
            let plan = lab.purge(lab.dry_run());
            change(&lab);
            let before = listing(&lab.fixture.home(""));
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [Skipped], "{reason}: {results:?}");
            assert_reason(&results[0], reason);
            assert_eq!(listing(&lab.fixture.home("")), before);
            assert!(!lab.log().iter().any(|line| line.ends_with("--yes")));
        }
    }

    #[test]
    fn a_purge_must_also_clean_the_shared_files() {
        let lab = purge_lab();
        let other = lab.fixture.home(&format!("projects/other/{C}.jsonl"));
        let row = serde_json::json!(
            {"type": "user", "sessionId": C, "cwd": lab.fixture.path("other")}
        );
        write(&other, &format!("{row}\n"));
        let plan = lab.purge(lab.dry_run());
        // The dry run keeps listing the settings entry and the prompts.
        let script = lab.fixture.path("bin/--yes.txt");
        let text = fs::read_to_string(&script).unwrap();
        let mut lines: Vec<_> = text.lines().take(3).map(str::to_owned).collect();
        lines.push(format!("remove|{}", other.display()));
        lab.script("--yes", &lines);
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_eq!(
            results[0]
                .leftovers
                .iter()
                .filter(|left| matches!(left, EffectResult::Failed(_)))
                .count(),
            2,
            "{results:?}"
        );
        assert!(
            results[0]
                .leftovers
                .iter()
                .any(|left| left.to_string().contains("history.jsonl"))
        );
        // Both problems are said.
        assert_reason(&results[0], &format!("{C}.jsonl is gone too"));
        assert_reason(&results[0], "removed from the shared files");
    }

    /// After `--yes`, the dry run says that nothing is left.
    fn nothing_after(lab: &Lab) {
        let (project, home) = (lab.fixture.path("my app"), lab.fixture.home(""));
        let (project, home) = (project.display(), home.display());
        let reply = lab.fixture.path("bin/reply");
        write(
            &reply,
            &format!("No Claude Code project data found for {project} under {home}.\n"),
        );
        lab.script("purged", &[format!("complain|{}", reply.display())]);
        let script = lab.fixture.path("bin/--yes.txt");
        let copy = format!(
            "copy|{}|{}\n",
            lab.fixture.path("bin/purged.txt").display(),
            lab.fixture.path("bin/--dry-run.txt").display()
        );
        let text = fs::read_to_string(&script).unwrap();
        fs::write(&script, text + &copy).unwrap();
    }

    #[test]
    fn a_purge_reads_the_settings_and_other_memories_again() {
        type Prepare = fn(&Lab);
        let cases: [(Status, &str, Prepare); 4] = [
            (Deleted, "", |_| {}),
            // The dry run says nothing about an entry that is still there.
            (Partial, "claude purge", |lab| {
                let script = lab.fixture.path("bin/--yes.txt");
                let text = fs::read_to_string(&script).unwrap();
                fs::write(&script, text.replace(&(new_settings(lab) + "\n"), "")).unwrap();
            }),
            (Unknown, ".claude.json is missing", |lab| {
                let settings = lab.fixture.home(".claude.json");
                let script = lab.fixture.path("bin/--yes.txt");
                let mut text = fs::read_to_string(&script).unwrap();
                text.push_str(&format!("remove|{}\n", settings.display()));
                fs::write(&script, text).unwrap();
            }),
            (
                if cfg!(windows) { Deleted } else { Unknown },
                "MEMORY.md is gone too",
                |lab| {
                    let other = lab.fixture.home("projects/other/memory/MEMORY.md");
                    write(&other, "x");
                    add(lab, &format!("remove|{}", other.display()));
                },
            ),
        ];
        fn add(lab: &Lab, line: &str) {
            let script = lab.fixture.path("bin/--yes.txt");
            let text = fs::read_to_string(&script).unwrap();
            fs::write(&script, format!("{line}\n{text}")).unwrap();
        }
        for (status, reason, prepare) in cases {
            let lab = purge_lab();
            nothing_after(&lab);
            prepare(&lab);
            let results = lab.execute(&lab.purge(lab.dry_run()));
            assert_eq!(statuses(&results), [status], "{results:?}");
            assert_reason(&results[0], reason);
        }
    }

    #[test]
    #[cfg(windows)]
    fn the_command_to_finish_a_purge_can_be_copied_safely() {
        let text = |path: &str| how_to_finish(Path::new(path));
        assert!(text(r"D:\my app").contains(r#"`claude purge "D:\my app"`"#));
        for path in [r"D:\$(calc)", r"D:\a`b", r"D:\%TEMP%", "D:\\a\u{201d}b"] {
            assert!(!text(path).contains(path));
        }
    }

    #[test]
    fn a_failed_purge_that_took_the_memory_is_partial() {
        let lab = purge_lab();
        let memory = lab.fixture.home("projects/p/memory");
        let remove = format!("remove folder|{}", memory.display());
        lab.script("--yes", &[remove, "fail".into()]);
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_reason(&results[0], "code 1: Error: refused");
        // It names what is still there and how to finish.
        assert_reason(&results[0], "remove the rest, run `claude purge ");
        let mut left = results[0].leftovers.iter();
        assert!(left.any(|line| line.to_string().contains("history.jsonl still has data of")));
    }

    #[test]
    fn a_missing_root_is_not_a_deletion() {
        let lab = Lab::codex(&[A, B]);
        lab.deletes(A, &[], &[A]);
        let script = lab.fixture.path(&format!("bin/{A}.txt"));
        let rename = |home: &Path| {
            let away = lab.fixture.path("away");
            format!("rename|{}|{}\n", home.display(), away.display())
        };
        let text = fs::read_to_string(&script).unwrap();
        fs::write(&script, text + &rename(&lab.fixture.path("codex č 東"))).unwrap();
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Unknown, Skipped], "{results:?}");
        assert_reason(&results[0], "cannot be checked");
        assert_eq!(results[0].reclaimed(), None);

        // The same after an archive.
        let lab = Lab::codex(&[A]);
        moves(&lab, A, true, true, true);
        let script = lab.fixture.path(&format!("bin/{A}.txt"));
        let (home, away) = (lab.fixture.path("codex č 東"), lab.fixture.path("away"));
        let text = fs::read_to_string(&script).unwrap();
        let rename = format!("rename|{}|{}\n", home.display(), away.display());
        fs::write(&script, text + &rename).unwrap();
        let results = lab.execute(&lab.plan(Request::Archive(&ids(&[A]))));
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        assert!(results[0].before.is_some());
        assert_eq!(results[0].reclaimed(), None);

        let lab = purge_lab();
        let plan = lab.purge(lab.dry_run());
        let (home, away) = (lab.fixture.home(""), lab.fixture.path("away"));
        lab.script(
            "--yes",
            &[format!("rename|{}|{}", home.display(), away.display())],
        );
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        // A dry run would make the home again.
        assert!(lab.log().last().unwrap().ends_with("--yes"));
        let [_, claude] = lab.fixture.collect();
        assert!(claude.notes[0].contains("home is missing"));
    }

    #[test]
    fn only_codex_databases_decide() {
        let lab = Lab::codex(&[A]);
        let path = lab.fixture.path("databases/.codex-global-state.sqlite");
        let database = rusqlite::Connection::open(path).unwrap();
        let sql = format!("CREATE TABLE t (a TEXT, b TEXT); INSERT INTO t VALUES ('{A}', '{A}')");
        database.execute_batch(&sql).unwrap();
        drop(database);
        write(
            &lab.fixture.path("databases/other_1.sqlite"),
            "not a database, but long enough",
        );
        lab.deletes(A, &[A], &[A]);
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        let leftovers = &results[0].leftovers;
        assert_eq!(leftovers.len(), 2, "{results:?}");
        assert!(
            leftovers
                .iter()
                .any(|line| line.to_string().starts_with("1 row(s) of"))
        );
        assert!(
            leftovers
                .iter()
                .any(|l| l.to_string().contains("other_1.sqlite cannot"))
        );

        // One that decides must be readable before the first command.
        let lab = Lab::codex(&[A]);
        write(
            &lab.fixture.path("databases/goals_1.sqlite"),
            "not a database, but long enough",
        );
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Skipped], "{results:?}");
        assert_reason(&results[0], "goals_1.sqlite cannot be read");
        assert_eq!(lab.log(), [""; 0]);
    }

    #[test]
    fn another_newer_version_must_be_accepted_again() {
        let lab = Lab::codex(&[A]);
        let [data, _] = lab.fixture.collect();
        let (seen, request) = (Version(0, 181, 0), Request::Delete(&ids(&[A])));
        let plan = plan::plan(&data, Some(seen), &request, &check_paths);
        lab.version.set(Version(0, 182, 0));
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped], "{results:?}");
        assert_reason(&results[0], "0.182.0 is newer");
        lab.version.set(seen);
        lab.deletes(A, &[A], &[A]);
        assert_eq!(statuses(&lab.execute(&plan)), [Deleted]);
    }

    #[test]
    fn a_purge_is_judged_by_what_is_left() {
        let lab = purge_lab();
        lab.script("--yes", &["fail".into()]);
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Failed], "{results:?}");

        let debug = lab.fixture.home(&format!("debug/{A}.txt"));
        lab.script("--yes", &[format!("remove|{}", debug.display())]);
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Partial], "{results:?}");

        // Everything but the memory, and a file of another project.
        let lab = purge_lab();
        let memory = lab.fixture.home("projects/p/memory/MEMORY.md");
        let script = lab.fixture.path("bin/--yes.txt");
        let (saved, text) = (lab.fixture.path("bin/saved"), fs::read_to_string(&script));
        fs::copy(&memory, &saved).unwrap();
        let other = lab.fixture.home(&format!("projects/other/{C}.jsonl"));
        let row = serde_json::json!(
            {"type": "user", "sessionId": C, "cwd": lab.fixture.path("other")}
        );
        write(&other, &format!("{row}\n"));
        let memory_folder = memory.parent().unwrap();
        let text = text.unwrap().replace(
            &format!("remove folder|{}", lab.fixture.home("projects/p").display()),
            &[A, B]
                .map(|id| lab.fixture.home(&format!("projects/p/{id}.jsonl")))
                .map(|path| format!("remove|{}", path.display()))
                .join("\n"),
        );
        let agents = lab.fixture.home(&format!("projects/p/{A}"));
        let more = format!(
            "remove folder|{}\nremove|{}\n",
            agents.display(),
            other.display()
        );
        fs::write(&script, text + &more).unwrap();
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        let left = [memory.clone(), memory_folder.to_path_buf()]
            .map(|path| EffectResult::Failed(format!("{} is still there", path.display())));
        assert_eq!(
            results[0]
                .leftovers
                .iter()
                .filter(|item| matches!(item, EffectResult::Failed(_)))
                .collect::<Vec<_>>(),
            left.iter().collect::<Vec<_>>()
        );
        assert_reason(&results[0], &format!("{C}.jsonl is gone too"));
    }
}
