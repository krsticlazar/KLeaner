//! A retry carries the reviewed effects and the observed outcomes in memory.
use super::*;

#[derive(Debug)]
#[allow(dead_code)] // TASK-031 displays both the results and the retry control.
pub(crate) struct BatchOutcome {
    pub results: Vec<ItemResult>,
    pub remaining: Option<RemainingBatch>,
}

#[derive(Debug)]
pub(crate) struct RemainingBatch {
    approved: Contents,
    statuses: Vec<Status>,
}

/// A batch result retains the original authority for a fresh, bounded retry review.
#[allow(dead_code)] // TASK-031 exposes the batch outcome and retry review.
pub(crate) fn execute_batch(plan: ConfirmedPlan, access: &Access, cache: Cache) -> BatchOutcome {
    let approved = (*plan).clone();
    let results = execute(plan, access, cache);
    let statuses: Vec<_> = results
        .iter()
        .take(approved.operations.len())
        .map(|result| result.status)
        .collect();
    let remaining = (approved.batch.is_some()
        && statuses.iter().any(|status| *status != Status::Deleted))
    .then_some(RemainingBatch { approved, statuses });
    BatchOutcome { results, remaining }
}

pub(super) fn finishes_reviewed(_method: &Method) -> bool {
    #[cfg(target_os = "linux")]
    return *_method == Method::FinishReviewed;
    #[cfg(windows)]
    false
}

#[allow(dead_code)] // TASK-031 opens this preview from the result view.
impl RemainingBatch {
    pub(crate) fn preview(&self, access: &Access) -> plan::Plan {
        let mut contents = self.approved.clone();
        let mut review = contents.batch.take().expect("reviewed batch");
        contents.operations.clear();
        contents.blocked.clear();
        contents.warnings.clear();
        for row in &mut review.projects {
            row.operations.clear();
        }
        let units = std::mem::take(&mut review.units);
        let program =
            (access.find)().map_err(|error| format!("the program was not found: {error}"));
        let data = inventory::collect_one(
            access.env,
            contents.provider,
            &mut Cache::default(),
            access.processes,
        );
        let lock = same_roots(&self.approved, &data).and_then(|()| batch_lock(&data));
        let preflight = (|| -> Result<&Program, String> {
            let program = program.as_ref().map_err(Clone::clone)?;
            let _lock = lock.as_ref().map_err(Clone::clone)?;
            if review.version != program.version
                || review
                    .program
                    .as_ref()
                    .is_some_and(|path| path != &program.path)
            {
                return Err("the reviewed Claude Code installation changed".into());
            }
            Ok(program)
        })();
        for ((old, mut unit), status) in self
            .approved
            .operations
            .iter()
            .zip(units)
            .zip(&self.statuses)
        {
            if *status == Status::Deleted {
                continue;
            }
            unit.prerequisites.retain(|prerequisite| !self.approved.operations.iter().zip(&self.statuses).any(|(op, status)| {
                *status == Status::Deleted && matches!(&op.subject, Subject::Project(path) if key(path) == key(prerequisite))
            }));
            let candidate = (|| {
                let program = preflight.as_ref().map_err(Clone::clone)?;
                if *status == Status::Unknown {
                    return Err(
                        "the previous result could not be verified; review this project again"
                            .into(),
                    );
                }
                if let Some(id) = review.project_expansion(&data, &unit.project) {
                    return Err(format!(
                        "session {id} was added to this project; review the expanded selection again"
                    ));
                }
                retry_operation(
                    &data,
                    program,
                    access,
                    old,
                    &mut unit,
                    *status,
                    &contents.operations,
                    &self.approved,
                )
            })();
            match candidate {
                Ok(operation) => {
                    if let Some(row) = review
                        .projects
                        .iter_mut()
                        .find(|row| row.path == unit.project)
                    {
                        row.operations.push(contents.operations.len());
                    }
                    contents.operations.push(operation);
                    review.units.push(unit);
                }
                Err(detail) => contents.blocked.push(plan::Blocked {
                    subject: old.subject.clone(),
                    reasons: vec![plan::BlockReason {
                        kind: plan::BlockKind::Scope,
                        detail,
                    }],
                }),
            }
        }
        contents.batch = Some(review);
        plan::Plan::from_batch(contents)
    }
}

#[allow(clippy::too_many_arguments)]
fn retry_operation(
    data: &ProviderData,
    program: &Program,
    access: &Access,
    old: &Operation,
    unit: &mut batch::Unit,
    status: Status,
    earlier: &[Operation],
    approved: &Contents,
) -> Result<Operation, String> {
    #[cfg(windows)]
    let _ = (earlier, approved);
    let partial = status == Status::Partial;
    let mut rest = old.clone();
    if partial {
        rest.files.retain(|file| !is_gone(&file.file.path));
        rest.folders.retain(|folder| !is_gone(&folder.path));
        if let Some(deferred) = &old.deferred_results {
            rest.deferred_results = deferred.remainder()?;
        }
        #[cfg(target_os = "linux")]
        rest.claude_cleanup.retain(|leaf| !leaf.absent());
    }

    if old.method == Method::DeleteFiles
        && (unit.folders_only || partial)
        && rest.files.is_empty()
        && !rest.folders.is_empty()
    {
        check_folder_remainder(data, &rest)?;
        unit.folders_only = true;
        return set_paths(unit, rest);
    }

    #[cfg(target_os = "linux")]
    if rest.files.is_empty()
        && rest.folders.is_empty()
        && !rest.sessions.is_empty()
        && (partial || old.method == Method::FinishReviewed)
        && unit
            .native
            .as_ref()
            .is_none_or(|_| batch::NativeScope::read(data, old).is_ok_and(|scope| scope.is_empty()))
    {
        rest.sessions
            .retain(|member| crate::model::is_session_id(&member.id));
        if rest
            .sessions
            .iter()
            .all(|member| cleanup::gone(approved, data, member, old))
        {
            rest.method = Method::FinishReviewed;
            rest.shared_changes = retry_shared(&rest)?;
            rest.memory = plan::MemoryEffect::Unchanged;
            if rest.deferred_results.is_none()
                && rest.claude_cleanup.is_empty()
                && rest.shared_changes.is_empty()
            {
                return Err("no reviewed cleanup remains that can be retried".into());
            }
            rest.reclaimed = rest
                .claude_cleanup
                .iter()
                .map(claude::cleanup::Leaf::size)
                .sum();
            unit.paths.clear();
            unit.native = None;
            return Ok(rest);
        }
    }

    if let Method::Purge {
        dry_run: old_preview,
        ..
    } = &old.method
    {
        let reviewed_scope = unit
            .native
            .as_ref()
            .ok_or("the native effects were not recorded")?;
        let scope = batch::NativeScope::read(data, old)?;
        if (&scope != reviewed_scope && (!partial || !scope.is_remainder_of(reviewed_scope)))
            || !known_project(data, &unit.project)
        {
            return Err("the remaining native effects need a fresh project review".into());
        }
        preview_closed((access.processes)(), &data.roots)?;
        let dry_run = dry_run_locked(program, data, &unit.project, access.folder, access.timeout)?;
        if &dry_run != old_preview && (!partial || !dry_run.is_remainder_of(old_preview)) {
            return Err("the native dry run changed beyond the reviewed remainder".into());
        }
        let current = inventory::collect_one(
            access.env,
            data.provider,
            &mut Cache::default(),
            access.processes,
        );
        same_roots(approved, &current)?;
        let fresh = batch::retry_purge(
            &current,
            program.version,
            &unit.project,
            dry_run,
            &unit.prerequisites,
        )?;
        if batch::NativeScope::read(&current, old)? != scope {
            return Err("the reviewed shared records changed during the retry preview".into());
        }
        let fresh_scope = batch::NativeScope::initial(&current, &fresh)?;
        if fresh_scope != scope && (!partial || !fresh_scope.is_remainder_of(&scope)) {
            return Err("the remaining native records exceed the reviewed scope".into());
        }
        unit.native = Some(fresh_scope);
        if !bounded(&rest, &fresh, partial) {
            return Err("the native purge is outside the reviewed remainder".into());
        }
        return set_paths(unit, fresh);
    }

    #[cfg(target_os = "linux")]
    if old.method == Method::RestrictedMemory {
        let fresh = claude::cleanup::restricted_memory(data, &unit.project, earlier)
            .ok_or("the remaining memory cannot be verified as exclusive")?;
        if !bounded(&rest, &fresh, partial) {
            return Err("the memory changed beyond the reviewed remainder".into());
        }
        return set_paths(unit, fresh);
    }

    let id = old
        .subject
        .primary_id()
        .ok_or("the reviewed session is missing")?;
    let ids = [id.to_owned()];
    let fresh = plan::plan(data, program.version, &Request::Delete(&ids), &check_paths);
    let Some(mut fresh) = fresh.operations.first().cloned() else {
        return Err(fresh
            .blocked
            .first()
            .map(|item| explain_blocks(&item.reasons))
            .unwrap_or_else(|| "the reviewed session cannot be found".into()));
    };
    keep_deferred_separate(&rest, &mut fresh);
    if !bounded(&rest, &fresh, partial) || fresh.method != old.method {
        return Err("the session changed beyond the reviewed remainder".into());
    }
    fresh.deferred_results = rest.deferred_results;
    #[cfg(target_os = "linux")]
    {
        fresh.claude_cleanup = rest.claude_cleanup;
    }
    set_paths(unit, fresh)
}

pub(super) fn check_folder_remainder(
    data: &ProviderData,
    operation: &Operation,
) -> Result<(), String> {
    for member in &operation.sessions {
        if data.has_other_owner(&member.id)
            || data
                .projects
                .iter()
                .flat_map(|p| &p.sessions)
                .any(|s| s.id == member.id)
        {
            return Err(format!(
                "{} has a surviving session or another owner",
                member.id
            ));
        }
    }
    check_paths(&[], &operation.folders)
}

fn known_project(data: &ProviderData, path: &Path) -> bool {
    data.projects
        .iter()
        .chain(&data.without_sessions)
        .any(|project| project.path.as_deref() == Some(path))
}

fn set_paths(unit: &mut batch::Unit, operation: Operation) -> Result<Operation, String> {
    let fresh = batch::unit(&unit.project, &operation).paths;
    if fresh
        .iter()
        .any(|(path, identity)| unit.paths.get(path) != Some(identity))
    {
        return Err("a reviewed file or folder was replaced".into());
    }
    unit.paths = fresh;
    Ok(operation)
}

fn bounded(old: &Operation, fresh: &Operation, partial: bool) -> bool {
    let same_member = |member: &plan::PlannedSession, other: &plan::PlannedSession| {
        member.id == other.id
            && member.role == other.role
            && member.project == other.project
            && (member.size == other.size || partial)
    };
    old.subject == fresh.subject
        && fresh.sessions.iter().all(|member| old.sessions.iter().any(|other| same_member(member, other)))
        && (partial || old.sessions.len() == fresh.sessions.len())
        && old.files == fresh.files
        && old.folders == fresh.folders
        && !batch::new_leaves(old, fresh)
        && fresh.shared_changes.iter().all(|effect| {
            old.shared_changes.contains(effect) || match effect {
                SharedEffect::Cleanup(edit) if partial => old.shared_changes.iter().any(|old| {
                    matches!(old, SharedEffect::Cleanup(old) if old.path == edit.path && old.format == edit.format
                        && batch::ordered_subset(&edit.records, &old.records))
                }),
                SharedEffect::ClaudePromptFilter { history, .. } if partial => old.shared_changes.iter().any(|old| {
                    matches!(old, SharedEffect::ClaudePromptFilter { history: old, .. } if old == history)
                }),
                _ => false,
            }
        })
}

pub(super) fn keep_deferred_separate(old: &Operation, fresh: &mut Operation) {
    if let Some(deferred) = &old.deferred_results {
        fresh.files.retain(|file| !deferred.files.contains(file));
        fresh
            .folders
            .retain(|folder| !deferred.folders.contains(folder));
        #[cfg(target_os = "linux")]
        fresh.claude_cleanup.retain(|leaf| {
            // The single-session replan can see an empty project after deleting
            // these results. They are still present during this batch phase.
            old.claude_cleanup.contains(leaf)
                || leaf.owner.is_some()
                || (leaf.path != deferred.storage && leaf.path != deferred.storage.join("memory"))
        });
    }
}

#[cfg(target_os = "linux")]
fn retry_shared(operation: &Operation) -> Result<Vec<SharedEffect>, String> {
    let mut effects = Vec::new();
    for effect in &operation.shared_changes {
        let SharedEffect::Cleanup(approved) = effect else {
            continue;
        };
        let mut current = approved.clone();
        current.records = residue::inspect(&approved.path, approved.format, &operation.sessions)
            .map_err(|_| {
                format!(
                    "{} could not be checked for remaining records",
                    approved.path.display()
                )
            })?;
        let mut reviewed = approved.records.iter();
        if !current
            .records
            .iter()
            .all(|record| reviewed.any(|old| old == record))
        {
            return Err(format!(
                "unreviewed records appeared in {}",
                approved.path.display()
            ));
        }
        if !current.records.is_empty() {
            effects.push(SharedEffect::Cleanup(current));
        }
    }
    Ok(effects)
}

#[cfg(target_os = "linux")]
impl Executor<'_> {
    pub(super) fn finish_reviewed(&mut self, operation: &Operation, data: &ProviderData) -> Done {
        if !residue::tested(
            data.provider,
            self.plan.batch.as_ref().and_then(|review| review.version),
        ) {
            return Done::untouched(Status::Skipped, residue::disabled());
        }
        if let Err(reason) = claude::cleanup::closed_inventory(data) {
            return Done::untouched(Status::Skipped, reason);
        }
        if let Err(reason) = cleanup::verify(self.plan, operation, data, &operation.sessions) {
            return Done::untouched(Status::Skipped, reason.to_string());
        }
        if retry_shared(operation).as_ref() != Ok(&operation.shared_changes) {
            return Done::drift("the reviewed remaining shared records changed");
        }
        let Ok(Some(lock)) = self.coordinate(data) else {
            return Done::untouched(
                Status::Skipped,
                "the storage cleanup lock could not be acquired",
            );
        };
        let members = residue::claude_members(data, &operation.sessions);
        let prepared = cleanup::Prepared::new(operation, &members);
        let mut done = Done::untouched(Status::Deleted, "");
        self.finish_claude(
            operation,
            operation,
            data,
            &mut done,
            Some(&lock),
            Some(prepared),
        );
        done
    }
}
