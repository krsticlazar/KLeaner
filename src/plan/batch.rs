//! Scope for one Claude project review, built from the complete inventory.
use super::*;
use crate::{shared, store::Identity};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io, time::SystemTime};

pub(crate) type DryRuns = BTreeMap<PathBuf, Result<DryRun, String>>;

#[derive(Debug, Clone, Default)]
pub(crate) struct Selection {
    pub selected: Vec<String>,
    pub visible: HashSet<String>,
    /// Explicit project choices also support details and projects with no sessions.
    pub projects: BTreeMap<PathBuf, Choice>,
}

impl Selection {
    /// Project details carry the displayed project's exact members and no footer selection.
    pub(crate) fn details(
        project: PathBuf,
        members: Vec<String>,
        visible: HashSet<String>,
    ) -> Self {
        Self {
            selected: Vec::new(),
            visible,
            projects: BTreeMap::from([(project, Choice::Purge(Whole::IncludeAll(members)))]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Choice {
    Purge(Whole),
    Verified(Whole),
    DeleteSelected,
    Omit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Whole {
    Selected,
    /// Exactly the top-level IDs shown when the user chose to include the whole project.
    IncludeAll(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProjectReview {
    pub path: PathBuf,
    pub storage: Vec<PathBuf>,
    pub selected: Vec<String>,
    pub total: Vec<String>,
    pub hidden: Vec<String>,
    pub additional: Vec<String>,
    pub dependencies: Vec<String>,
    pub bytes: u64,
    pub latest: Option<SystemTime>,
    pub prompt_count: Option<usize>,
    pub operations: Vec<usize>,
    pub reasons: Vec<BlockReason>,
    pub native_blocks: Vec<BlockReason>,
    pub choice: Choice,
}

impl ProjectReview {
    pub(crate) fn whole(&self) -> bool {
        let (Choice::Purge(whole) | Choice::Verified(whole)) = &self.choice else {
            return false;
        };
        let included = match whole {
            Whole::Selected => &self.selected,
            Whole::IncludeAll(ids) => ids,
        };
        self.total.iter().eq({
            let mut included: Vec<_> = included.iter().collect();
            included.sort_unstable();
            included.dedup();
            included
        })
    }

    fn block(&mut self, kind: BlockKind, detail: impl Into<String>) {
        self.reasons.push(BlockReason {
            kind,
            detail: detail.into(),
        });
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Review {
    pub projects: Vec<ProjectReview>,
    pub version: Option<Version>,
    pub program: Option<PathBuf>,
    pub(crate) units: Vec<Unit>,
}

impl Review {
    pub(crate) fn expansion(&self, data: &ProviderData) -> Option<String> {
        let graph = Graph::new(data);
        self.projects
            .iter()
            .filter(|row| row.whole() && !row.operations.is_empty())
            .find_map(|row| row.expansion(data, &graph))
    }

    pub(crate) fn project_expansion(&self, data: &ProviderData, path: &Path) -> Option<String> {
        self.projects
            .iter()
            .find(|row| row.path == path && row.whole())?
            .expansion(data, &Graph::new(data))
    }
}

impl ProjectReview {
    fn expansion(&self, data: &ProviderData, graph: &Graph) -> Option<String> {
        let project = data
            .projects
            .iter()
            .find(|p| p.path.as_deref().is_some_and(|p| key(p) == key(&self.path)))?;
        project
            .sessions
            .iter()
            .find(|s| !graph.is_subagent(&s.id) && !self.total.contains(&s.id))
            .map(|s| s.id.clone())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Unit {
    pub project: PathBuf,
    pub prerequisites: Vec<PathBuf>,
    pub paths: BTreeMap<PathBuf, Identity>,
    pub native: Option<NativeScope>,
    /// The transcript was already removed. Only the reviewed empty-only removals remain.
    pub folders_only: bool,
}

pub(crate) fn below(parent: &Path, child: &Path) -> bool {
    let parent = key(parent) + std::path::MAIN_SEPARATOR_STR;
    key(child).starts_with(&parent)
}

fn projects(data: &ProviderData, selection: &Selection) -> Vec<ProjectReview> {
    let graph = Graph::new(data);
    let selected: HashSet<_> = selection.selected.iter().map(String::as_str).collect();
    let mut rows = Vec::new();
    for project in data.projects.iter().chain(&data.without_sessions) {
        let Some(path) = &project.path else { continue };
        let mut total: Vec<_> = project
            .sessions
            .iter()
            .filter(|s| !graph.is_subagent(&s.id))
            .map(|s| s.id.clone())
            .collect();
        total.sort_unstable();
        total.dedup();
        let explicit = selection.projects.get(path);
        let picked: Vec<_> = total
            .iter()
            .filter(|id| selected.contains(id.as_str()))
            .cloned()
            .collect();
        if explicit.is_none() && picked.is_empty() {
            continue;
        }
        let mut storage: BTreeSet<_> = project
            .sessions
            .iter()
            .filter_map(transcript)
            .map(|(_, folder)| folder.to_path_buf())
            .collect();
        if let Some(home) = ready_root(&data.roots, RootKind::ClaudeHome) {
            let folder = home.join("projects").join(folder_name(path));
            let found = data
                .memories
                .iter()
                .map(|m| &m.path)
                .chain(data.empty_storage.iter().map(|e| &e.path));
            if found
                .into_iter()
                .any(|p| p == &folder || p.parent() == Some(&folder))
            {
                storage.insert(folder);
            }
        }
        let choice = explicit.cloned().unwrap_or(Choice::Purge(Whole::Selected));
        let additional = total
            .iter()
            .filter(|id| !picked.contains(id))
            .cloned()
            .collect();
        let hidden = total
            .iter()
            .filter(|id| !selection.visible.contains(*id))
            .cloned()
            .collect();
        let dependencies = project
            .sessions
            .iter()
            .filter(|s| graph.is_subagent(&s.id))
            .map(|s| s.id.clone())
            .collect();
        let mut row = ProjectReview {
            path: path.clone(),
            storage: storage.into_iter().collect(),
            selected: picked,
            total,
            hidden,
            additional,
            dependencies,
            bytes: project.size(),
            latest: project
                .sessions
                .iter()
                .filter_map(Session::last_activity)
                .max(),
            prompt_count: None,
            operations: Vec::new(),
            reasons: Vec::new(),
            native_blocks: Vec::new(),
            choice,
        };
        if matches!(row.choice, Choice::Purge(_) | Choice::Verified(_)) && !row.whole() {
            row.block(
                BlockKind::Selection,
                "review and explicitly include every session in this project",
            );
        }
        rows.push(row);
    }
    // A descendant always precedes its ancestors, including a config-only project.
    rows.sort_by(|a, b| {
        b.path
            .components()
            .count()
            .cmp(&a.path.components().count())
            .then_with(|| a.path.cmp(&b.path))
    });
    rows
}

/// Only listed whole projects with explicit scope can be passed to the provider for a preview.
pub(crate) fn preview_projects(data: &ProviderData, selection: &Selection) -> Vec<PathBuf> {
    if data.provider != Provider::Claude {
        return Vec::new();
    }
    projects(data, selection)
        .into_iter()
        .filter(|row| {
            row.whole()
                && row.path.is_absolute()
                && row
                    .path
                    .to_str()
                    .is_some_and(|p| !p.contains(char::is_control))
        })
        .map(|row| row.path)
        .collect()
}

pub(crate) fn retry_purge(
    data: &ProviderData,
    version: Option<Version>,
    project: &Path,
    dry_run: DryRun,
    prerequisites: &[PathBuf],
) -> Result<Operation, String> {
    let request = Request::Purge {
        project,
        dry_run: Ok(dry_run),
    };
    let fresh = super::plan_with(data, version, &request, &check_paths, prerequisites, false);
    fresh
        .operations
        .iter()
        .find(|op| matches!(op.method, Method::Purge { .. }))
        .cloned()
        .ok_or_else(|| {
            fresh
                .blocked
                .first()
                .map(|item| explain_blocks(&item.reasons))
                .unwrap_or_else(|| "the native purge is unavailable".into())
        })
}

pub(super) fn plan(
    mut contents: Contents,
    data: &ProviderData,
    version: Option<Version>,
    selection: &Selection,
    dry_runs: &DryRuns,
    check_paths: PathCheck,
) -> Plan {
    let mut rows = projects(data, selection);
    if data.provider != Provider::Claude {
        contents.blocked.extend(rows.into_iter().map(|row| Blocked {
            subject: Subject::Project(row.path),
            reasons: vec![BlockReason {
                kind: BlockKind::Provider,
                detail: "Codex has no project purge".into(),
            }],
        }));
        return Plan(contents);
    }
    let graph = Graph::new(data);
    let mut native = BTreeMap::new();
    let mut nested_first = Vec::new();
    let mut direct_ids = Vec::new();
    let mut direct_owner = HashMap::new();
    #[cfg(target_os = "linux")]
    let mut memory = BTreeMap::new();
    for row in &mut rows {
        match row.choice {
            Choice::Omit => continue,
            Choice::DeleteSelected => (),
            _ if !row.reasons.is_empty() => continue,
            _ => {
                let dry_run = dry_runs
                    .get(&row.path)
                    .cloned()
                    .unwrap_or(Err("no dry run was made for this project".into()));
                let reviewed = super::plan_with(
                    data,
                    version,
                    &Request::Purge {
                        project: &row.path,
                        dry_run: dry_run.clone(),
                    },
                    check_paths,
                    &nested_first,
                    false,
                );
                row.native_blocks.extend(
                    reviewed
                        .blocked
                        .iter()
                        .filter(|blocked| matches!(blocked.subject, Subject::Project(_)))
                        .flat_map(|item| item.reasons.clone()),
                );
                if let Choice::Purge(_) = row.choice {
                    if let Some(operation) = reviewed
                        .operations
                        .iter()
                        .find(|operation| matches!(operation.method, Method::Purge { .. }))
                    {
                        let scope = NativeScope::initial(data, operation);
                        match scope {
                            Ok(scope)
                                if !native.values().any(|(other, earlier, _)| {
                                    native_overlap(operation, &scope, other, earlier)
                                }) =>
                            {
                                let prerequisites = nested_first
                                    .iter()
                                    .filter(|path| below(&row.path, path))
                                    .filter(|path| {
                                        data.projects
                                            .iter()
                                            .any(|p| p.path.as_deref() == Some(path.as_path()))
                                    })
                                    .cloned()
                                    .collect();
                                native.insert(
                                    row.path.clone(),
                                    (operation.clone(), scope, prerequisites),
                                );
                                nested_first.push(row.path.clone());
                                merge_review(&mut contents, &reviewed);
                            }
                            Ok(_) => {
                                let reason = if nested_first
                                    .iter()
                                    .any(|child| below(&row.path, child))
                                {
                                    "The native effects overlap a reviewed project. Purge the child first and review the parent in a second batch."
                                } else {
                                    "The native effects overlap another reviewed project. Review the verified items for this project."
                                };
                                row.block(BlockKind::Dependency, reason);
                            }
                            Err(reason) => {
                                row.block(BlockKind::Scope, reason);
                                if nested_first.iter().any(|child| below(&row.path, child)) {
                                    row.block(BlockKind::Dependency, "Purge the child first, then review the parent in a second batch if its prompt filter overlaps.");
                                }
                            }
                        }
                    } else {
                        row.reasons.extend(
                            reviewed
                                .blocked
                                .iter()
                                .flat_map(|item| item.reasons.clone()),
                        );
                    }
                    continue;
                }
                #[cfg(target_os = "linux")]
                if residue::tested(data.provider, version)
                    && let Some(effect) = crate::claude::cleanup::restricted_memory(
                        data,
                        &row.path,
                        &reviewed.operations,
                    )
                    && dry_run
                        .as_ref()
                        .is_ok_and(|preview| owns_memory_in_dry_run(&effect, preview))
                {
                    memory.insert(row.path.clone(), effect);
                }
            }
        }
        let ids = if row.whole() {
            &row.total
        } else {
            &row.selected
        };
        // Let consumers go first within their project. A dependency going the other way
        // across nested projects is retained until its consumer has been verified gone.
        let mut pending: HashSet<_> = ids.iter().map(String::as_str).collect();
        let mut queue = ids.clone();
        while !queue.is_empty() {
            let at = queue
                .iter()
                .position(|id| !graph.pending_fork(id, &pending))
                .unwrap_or(0);
            let id = queue.remove(at);
            pending.remove(id.as_str());
            direct_owner.insert(id.clone(), row.path.clone());
            direct_ids.push(id);
        }
    }

    let direct = super::plan_with(
        data,
        version,
        &Request::Delete(&direct_ids),
        check_paths,
        &[],
        true,
    );
    if !direct_ids.is_empty() {
        merge_review(&mut contents, &direct);
    }
    let mut units = Vec::new();
    for row in &mut rows {
        if let Some((operation, scope, prerequisites)) = native.remove(&row.path) {
            let mut unit = unit(&row.path, &operation);
            unit.native = Some(scope);
            unit.prerequisites = prerequisites;
            row.operations.push(contents.operations.len());
            units.push(unit);
            contents.operations.push(operation);
        }
        let own = |subject: &Subject| {
            subject.primary_id().and_then(|id| direct_owner.get(id)) == Some(&row.path)
        };
        for blocked in direct.blocked.iter().filter(|item| own(&item.subject)) {
            contents.blocked.push(blocked.clone());
        }
        for operation in direct.operations.iter().filter(|op| own(&op.subject)) {
            // Native previews name the whole directory, even when some transcripts
            // there are kept. A direct unit in that same tree must be reviewed separately.
            if contents
                .operations
                .iter()
                .zip(&units)
                .any(|(other, unit)| overlaps_direct(other, unit.native.as_ref(), operation))
                || native
                    .values()
                    .any(|(other, scope, _)| overlaps_direct(other, Some(scope), operation))
            {
                contents.blocked.push(Blocked {
                    subject: operation.subject.clone(),
                    reasons: vec![BlockReason {
                        kind: BlockKind::Dependency,
                        detail: "its storage overlaps a reviewed native purge".into(),
                    }],
                });
                continue;
            }
            row.operations.push(contents.operations.len());
            units.push(unit(&row.path, operation));
            contents.operations.push(operation.clone());
        }
        #[cfg(target_os = "linux")]
        if let Some(operation) = memory.remove(&row.path) {
            if !contents
                .operations
                .iter()
                .chain(native.values().map(|(op, _, _)| op))
                .any(|other| native_and_direct_overlap(other, &operation))
            {
                row.operations.push(contents.operations.len());
                units.push(unit(&row.path, &operation));
                contents.operations.push(operation);
            } else {
                row.block(
                    BlockKind::Dependency,
                    "the memory storage overlaps a reviewed native purge",
                );
            }
        }
        if !row.reasons.is_empty() {
            contents.blocked.push(Blocked {
                subject: Subject::Project(row.path.clone()),
                reasons: row.reasons.clone(),
            });
        }
        if !row.operations.is_empty() {
            row.prompt_count = row
                .operations
                .iter()
                .map(|&at| prompt_count(&contents.operations[at], &units[at]))
                .sum();
        }
    }
    for path in selection
        .projects
        .keys()
        .filter(|path| !rows.iter().any(|row| &row.path == *path))
    {
        contents.blocked.push(Blocked {
            subject: Subject::Project(path.clone()),
            reasons: vec![BlockReason {
                kind: BlockKind::Selection,
                detail: "the project is not in the list".into(),
            }],
        });
    }
    let mut unique = HashSet::new();
    for id in selection.selected.iter().filter(|id| unique.insert(*id)) {
        if !rows.iter().any(|row| row.total.contains(id)) {
            contents.blocked.push(Blocked {
                subject: Subject::session(id),
                reasons: vec![BlockReason {
                    kind: BlockKind::Selection,
                    detail: "this selection has no known project or goes with another session"
                        .into(),
                }],
            });
        }
    }
    if units.iter().any(|unit| {
        rows.iter()
            .any(|row| unit.project == row.path && row.whole())
    }) && !contents
        .acknowledgements
        .contains(&Acknowledgement::ProjectPurge)
    {
        contents
            .acknowledgements
            .push(Acknowledgement::ProjectPurge);
    }
    contents.batch = Some(Review {
        projects: rows,
        version,
        program: None,
        units,
    });
    Plan(contents)
}

fn prompt_count(operation: &Operation, unit: &Unit) -> Option<usize> {
    let mut native = BTreeMap::new();
    let mut count = 0;
    if let Some(scope) = &unit.native {
        if scope.incomplete_history {
            return None;
        }
        for row in &scope.history {
            *native.entry(row.bytes).or_insert(0) += 1;
        }
        count = scope.history.len();
    }
    for edit in operation
        .shared_changes
        .iter()
        .filter_map(|effect| match effect {
            SharedEffect::Cleanup(edit)
                if edit.format == residue::Format::Jsonl(shared::Jsonl::ClaudeHistory) =>
            {
                Some(edit)
            }
            _ => None,
        })
    {
        for row in &edit.records {
            if let Some(overlap) = native.get_mut(&row.bytes).filter(|overlap| **overlap > 0) {
                *overlap -= 1;
            } else {
                count += 1;
            }
        }
    }
    Some(count)
}

pub(crate) fn private_changed(operation: &Operation) -> bool {
    // A failed prerequisite can make a session unplannable while all its reviewed
    // files are still here. Changes to the reviewed files require a fresh review.
    let known: HashSet<_> = paths(operation).collect();
    operation
        .folders
        .iter()
        .any(|folder| match fs::read_dir(&folder.path) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .any(|entry| !known.contains(entry.path().as_path())),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        })
        || operation.files.iter().any(|planned| {
            match store::file_metadata(&planned.root, &planned.file.path) {
                Ok(file) => {
                    file.len() != planned.file.size || file.modified().ok() != planned.file.modified
                }
                Err(error) => error.kind() == io::ErrorKind::NotFound,
            }
        })
}

pub(crate) fn new_leaves(_old: &Operation, _fresh: &Operation) -> bool {
    #[cfg(target_os = "linux")]
    return _fresh
        .claude_cleanup
        .iter()
        .any(|leaf| !_old.claude_cleanup.contains(leaf));
    #[cfg(windows)]
    false
}

fn merge_review(contents: &mut Contents, reviewed: &Plan) {
    for warning in &reviewed.warnings {
        if !contents.warnings.contains(warning) {
            contents.warnings.push(warning.clone());
        }
    }
    for ack in &reviewed.acknowledgements {
        if !contents.acknowledgements.contains(ack) {
            contents.acknowledgements.push(*ack);
        }
    }
}

pub(crate) fn unit(project: &Path, operation: &Operation) -> Unit {
    let files = operation.files.iter().map(|file| {
        (
            &file.file.path,
            store::checked_file(&file.root, &file.file.path),
        )
    });
    let folders = operation
        .folders
        .iter()
        .map(|dir| (&dir.path, store::checked_directory(&dir.root, &dir.path)));
    let paths = files
        .chain(folders)
        .filter_map(|(path, entry)| entry.ok().map(|(_, identity)| (path.clone(), identity)))
        .collect();
    Unit {
        project: project.into(),
        prerequisites: Vec::new(),
        paths,
        native: None,
        folders_only: false,
    }
}

impl Unit {
    pub(crate) fn same_paths(&self, operation: &Operation) -> bool {
        self.paths == unit(&self.project, operation).paths
    }
}

fn paths(operation: &Operation) -> impl Iterator<Item = &Path> {
    let files = operation.files.iter().map(|f| f.file.path.as_path());
    let folders = operation.folders.iter().map(|f| f.path.as_path());
    let deferred = operation.deferred_results.iter().flat_map(|d| {
        d.files
            .iter()
            .map(|f| f.file.path.as_path())
            .chain(d.folders.iter().map(|f| f.path.as_path()))
    });
    let paths = files.chain(folders).chain(deferred);
    #[cfg(target_os = "linux")]
    let paths = paths.chain(
        operation
            .claude_cleanup
            .iter()
            .map(|leaf| leaf.path.as_path()),
    );
    paths
}

fn native_and_direct_overlap(native: &Operation, other: &Operation) -> bool {
    let Method::Purge { dry_run, .. } = &native.method else {
        return false;
    };
    dry_run.items.iter().any(|item| {
        let place = Path::new(&item.value);
        matches!(item.kind, ItemKind::Folder | ItemKind::File)
            && paths(other).any(|path| {
                key(place) == key(path) || (item.kind == ItemKind::Folder && below(place, path))
            })
    }) || paths(native).any(|path| paths(other).any(|other| key(path) == key(other)))
        || native
            .sessions
            .iter()
            .any(|s| other.sessions.iter().any(|t| s.id == t.id))
}

fn native_overlap(a: &Operation, first: &NativeScope, b: &Operation, second: &NativeScope) -> bool {
    native_and_direct_overlap(a, b)
        || native_and_direct_overlap(b, a)
        || first
            .settings
            .keys()
            .any(|key| second.settings.contains_key(key))
        || first.history.iter().any(|row| second.history.contains(row))
}

fn overlaps_direct(native: &Operation, scope: Option<&NativeScope>, direct: &Operation) -> bool {
    native_and_direct_overlap(native, direct) || scope.is_some_and(|scope| {
        direct.shared_changes.iter().any(|effect| {
            matches!(effect, SharedEffect::Cleanup(edit)
                if edit.format == residue::Format::Jsonl(shared::Jsonl::ClaudeHistory)
                    && edit.records.iter().any(|record| scope.history.iter().any(|row| row.bytes == record.bytes)))
        })
    })
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NativeScope {
    settings: BTreeMap<String, shared::Fingerprint>,
    history: Vec<Prompt>,
    pub(crate) incomplete_history: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Prompt {
    id: Option<String>,
    project: String,
    bytes: shared::Fingerprint,
}

#[derive(Default)]
pub(crate) struct NativeSurvivors {
    settings: BTreeMap<String, shared::Fingerprint>,
    history: Vec<shared::Fingerprint>,
}

impl NativeSurvivors {
    pub(crate) fn preserved(&self, after: &Self) -> bool {
        self.settings
            .iter()
            .all(|(key, hash)| after.settings.get(key) == Some(hash))
            && ordered_subset(&self.history, &after.history)
    }
}

pub(crate) fn ordered_subset<T: PartialEq>(subset: &[T], all: &[T]) -> bool {
    let mut rest = all.iter();
    subset.iter().all(|wanted| rest.any(|item| item == wanted))
}

impl NativeScope {
    pub(crate) fn initial(data: &ProviderData, operation: &Operation) -> Result<Self, String> {
        let scope = Self::read(data, operation)?;
        if operation
            .shared_changes
            .iter()
            .filter(|effect| matches!(effect, SharedEffect::ClaudeProjectSettings { .. }))
            .count()
            != scope.settings.len()
        {
            return Err("the project settings changed since the provider preview".into());
        }
        #[cfg(target_os = "linux")]
        let Subject::Project(path) = &operation.subject else {
            unreachable!()
        };
        let known = data.projects.iter().chain(&data.without_sessions);
        for project in known {
            #[cfg(target_os = "linux")]
            if let Some(child) = project.path.as_deref().filter(|child| below(path, child))
                && scope
                    .history
                    .iter()
                    .any(|row| row.project == key(child) || below(child, Path::new(&row.project)))
            {
                return Err(format!(
                    "the history filter includes prompts of {}",
                    child.display()
                ));
            }
            if project.sessions.iter().any(|session| {
                !operation
                    .sessions
                    .iter()
                    .any(|member| member.id == session.id)
                    && scope
                        .history
                        .iter()
                        .any(|row| row.id.as_deref() == Some(&session.id))
            }) {
                return Err("the history filter includes prompts of another session".into());
            }
        }
        Ok(scope)
    }

    pub(crate) fn read(data: &ProviderData, operation: &Operation) -> Result<Self, String> {
        Self::observe(data, operation).map(|(scope, _)| scope)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn is_empty(&self) -> bool {
        self.settings.is_empty() && self.history.is_empty() && !self.incomplete_history
    }

    pub(crate) fn remaining(&self) -> (usize, usize, bool) {
        (
            self.settings.len(),
            self.history.len(),
            self.incomplete_history,
        )
    }

    pub(crate) fn is_remainder_of(&self, approved: &Self) -> bool {
        self.settings
            .iter()
            .all(|(key, hash)| approved.settings.get(key) == Some(hash))
            && ordered_subset(&self.history, &approved.history)
            && !self.incomplete_history
            && !approved.incomplete_history
    }

    pub(crate) fn observe(
        data: &ProviderData,
        operation: &Operation,
    ) -> Result<(Self, NativeSurvivors), String> {
        let Subject::Project(project) = &operation.subject else {
            return Err("the native purge has no project".into());
        };
        let keys: HashSet<_> = operation
            .shared_changes
            .iter()
            .filter_map(|effect| {
                let SharedEffect::ClaudeProjectSettings { entry, .. } = effect else {
                    return None;
                };
                entry.strip_prefix("projects[\"")?.strip_suffix("\"]")
            })
            .map(|entry| key(Path::new(entry)))
            .collect();
        let mut survivors = NativeSurvivors::default();
        let mut settings = BTreeMap::new();
        let account = crate::claude::account_file(&data.roots).and_then(|path| {
            settings_entries(&path).map_err(|_| "the settings entry could not be checked")
        });
        if !keys.is_empty() || account.is_ok() {
            let entries = account?;
            for (key, raw) in entries {
                let value: serde_json::Value = serde_json::from_str(raw.get())
                    .map_err(|_| "a project settings entry could not be checked")?;
                let fingerprint = Sha256::digest(value.to_string()).into();
                if keys.contains(&super::key(Path::new(&key))) {
                    if settings.insert(key, fingerprint).is_some() {
                        return Err("the selected settings key is repeated".into());
                    }
                } else {
                    survivors.settings.insert(key, fingerprint);
                }
            }
        }
        let mut history = Vec::new();
        let mut incomplete_history = false;
        let history_filter = operation
            .shared_changes
            .iter()
            .find_map(|effect| match effect {
                SharedEffect::ClaudePromptFilter { history, .. } => Some(history),
                _ => None,
            });
        let history_path =
            ready_root(&data.roots, RootKind::ClaudeHome).map(|root| root.join("history.jsonl"));
        if let Some(path) = history_filter.or(history_path.as_ref()) {
            let root = path.parent().ok_or("the prompt history has no parent")?;
            let read = store::open(root, path).and_then(|file| {
                store::inspect_raw_records(io::BufReader::new(file), |line| {
                    #[derive(serde::Deserialize)]
                    struct Owner {
                        project: String,
                        #[serde(rename = "sessionId")]
                        id: Option<String>,
                    }
                    if let Some(line) = line {
                        let owner = std::str::from_utf8(line)
                            .ok()
                            .and_then(|text| serde_json::from_str::<Owner>(text).ok());
                        let bytes = Sha256::digest(line).into();
                        if let Some(owner) = owner {
                            let p = Path::new(&owner.project);
                            if history_filter.is_some()
                                && (key(p) == key(project) || below(project, p))
                            {
                                history.push(Prompt {
                                    id: owner.id,
                                    project: key(p),
                                    bytes,
                                });
                            } else {
                                survivors.history.push(bytes);
                            }
                        } else if !line.iter().all(u8::is_ascii_whitespace) {
                            // A bounded opaque line can still be verified as a survivor.
                            survivors.history.push(bytes);
                        }
                    } else {
                        incomplete_history = true;
                    }
                })
            });
            incomplete_history |= read.is_err_and(|e| e.kind() != io::ErrorKind::NotFound);
        }
        Ok((
            Self {
                settings,
                history,
                incomplete_history,
            },
            survivors,
        ))
    }
}

/// Describes an exact entry using field names, server names and permission counts.
pub(super) fn reviewed_settings(
    data: &ProviderData,
    target: &str,
) -> Result<(Vec<String>, shared::Fingerprint), String> {
    let file = crate::claude::account_file(&data.roots)?;
    let entries = settings_entries(&file).map_err(|_| "the settings entry could not be checked")?;
    let target = key(Path::new(target));
    let mut matched = entries
        .into_iter()
        .filter(|(name, _)| key(Path::new(name)) == target);
    let (_, raw) = matched
        .next()
        .ok_or("the project settings entry could not be found")?;
    if matched.next().is_some() {
        return Err("the selected settings key is repeated".into());
    }
    let value = shared::checked_object(raw.get())
        .map_err(|_| "the project settings entry has conflicting or invalid records")?;
    let details = value
        .as_object()
        .expect("checked object")
        .iter()
        .map(|(name, value)| {
            let name = display_name(name);
            match name.as_str() {
                "mcpServers" => value.as_object().map_or(name.clone(), |servers| {
                    let names: Vec<_> = servers.keys().map(|name| display_name(name)).collect();
                    if names.is_empty() {
                        name.clone()
                    } else {
                        format!("{name}: {}", names.join(", "))
                    }
                }),
                "enabledMcpjsonServers"
                | "disabledMcpjsonServers"
                | "approvedMcpServers"
                | "rejectedMcpServers" => value.as_array().map_or(name.clone(), |items| {
                    let servers: Vec<_> = items
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(display_name)
                        .collect();
                    if servers.is_empty() {
                        format!("{name} ({} saved entries)", items.len())
                    } else {
                        format!(
                            "{name} ({} saved entries): {}",
                            items.len(),
                            servers.join(", ")
                        )
                    }
                }),
                "allowedTools" | "mcpContextUris" => {
                    value.as_array().map_or(name.clone(), |items| {
                        format!("{name} ({} saved entries)", items.len())
                    })
                }
                "permissions" => {
                    let kinds: Vec<_> = ["allow", "deny", "ask"]
                        .into_iter()
                        .filter_map(|kind| {
                            Some(format!("{kind} {}", value.get(kind)?.as_array()?.len()))
                        })
                        .collect();
                    if kinds.is_empty() {
                        name
                    } else {
                        format!("{name} ({})", kinds.join(", "))
                    }
                }
                _ => name,
            }
        })
        .collect();
    Ok((details, Sha256::digest(value.to_string()).into()))
}

fn display_name(name: &str) -> String {
    if !name.is_empty()
        && name.len() <= 160
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        name.into()
    } else {
        "[nonstandard name]".into()
    }
}

type RawEntries = Vec<(String, Box<serde_json::value::RawValue>)>;

fn settings_entries(path: &Path) -> io::Result<RawEntries> {
    use serde::{
        Deserialize, Deserializer,
        de::{MapAccess, Visitor},
    };
    struct Projects;
    impl<'de> Visitor<'de> for Projects {
        type Value = RawEntries;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("project settings")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<RawEntries, M::Error> {
            let mut entries = Vec::new();
            while let Some(entry) = map.next_entry()? {
                entries.push(entry);
            }
            Ok(entries)
        }
    }
    fn entries<'de, D: Deserializer<'de>>(deserializer: D) -> Result<RawEntries, D::Error> {
        deserializer.deserialize_map(Projects)
    }
    #[derive(Deserialize)]
    struct Account {
        #[serde(default, deserialize_with = "entries")]
        projects: RawEntries,
    }
    let text = store::read_settings(path.parent().ok_or_else(shared::invalid)?, ".claude.json")?;
    match text {
        Some(text) => serde_json::from_str::<Account>(&text)
            .map(|file| file.projects)
            .map_err(|_| shared::invalid()),
        None => Ok(Vec::new()),
    }
}
