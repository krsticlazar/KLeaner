//! Linux-only removals outside the legacy session and native purge paths.

use crate::{
    inventory::ProviderData,
    model::{Kept, Provider, RootKind, is_session_id, ready_root},
    plan::{self, Exclusion, Operation, PlannedSession, Version},
    residue, store,
};
use rustix::fs::{self as sys, AtFlags, Mode, OFlags, ResolveFlags};
use std::{
    fs::File,
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    File {
        size: u64,
        modified: std::time::SystemTime,
        changed: (i64, i64),
    },
    Link {
        target: PathBuf,
        changed: (i64, i64),
    },
    Directory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Leaf {
    pub(crate) path: PathBuf,
    pub(crate) owner: Option<String>,
    pub(crate) root: PathBuf,
    root_identity: store::Identity,
    parent: store::Identity,
    identity: store::Identity,
    witness: Option<(PathBuf, PathBuf, store::Identity)>,
    kind: Kind,
}

fn refused() -> io::Error {
    io::Error::other("the exact storage entry could not be verified")
}

fn private(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw()
        || (!meta.is_symlink() && meta.mode() & 0o022 != 0)
    {
        return Err(refused());
    }
    Ok(())
}

fn parent(root: &Path, path: &Path) -> io::Result<(File, store::Identity)> {
    // Each ancestor below the trusted root must be owned and non-writable by others.
    let path = path.parent().ok_or_else(refused)?;
    let pair = store::checked_directory(root, path)?;
    private(&pair.0)?;
    for dir in path
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(root))
    {
        private(&store::checked_directory(root, dir)?.0)?;
    }
    Ok(pair)
}

fn read(dir: &File, path: &Path) -> io::Result<(File, store::Identity, Kind)> {
    let name = path.file_name().ok_or_else(refused)?;
    let file = File::from(sys::openat2(
        dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?);
    private(&file)?;
    let identity = store::physical(&file)?;
    let meta = file.metadata()?;
    let changed = (meta.ctime(), meta.ctime_nsec());
    let kind = if meta.is_dir() {
        Kind::Directory
    } else if meta.nlink() != 1 {
        return Err(refused());
    } else if meta.is_symlink() {
        let target = sys::readlinkat(&file, "", Vec::new())?;
        let target = PathBuf::from(std::ffi::OsStr::from_bytes(target.to_bytes()));
        Kind::Link { target, changed }
    } else if meta.is_file() {
        Kind::File {
            size: meta.len(),
            modified: meta.modified()?,
            changed,
        }
    } else {
        return Err(refused());
    };
    Ok((file, identity, kind))
}

impl Leaf {
    fn capture(root: &Path, path: &Path) -> io::Result<Self> {
        plan::names(root, path).map_err(io::Error::other)?;
        let (_, root_identity) = store::checked_directory(root, root)?;
        let (dir, parent) = parent(root, path)?;
        let (_, identity, kind) = read(&dir, path)?;
        Ok(Self {
            path: path.into(),
            owner: None,
            root: root.into(),
            root_identity,
            parent,
            identity,
            witness: None,
            kind,
        })
    }

    fn for_session(mut self, owner: &str) -> Self {
        self.owner = Some(owner.into());
        self
    }

    pub(crate) fn size(&self) -> u64 {
        match self.kind {
            Kind::File { size, .. } => size,
            _ => 0,
        }
    }

    pub(crate) fn current_size(&self) -> io::Result<u64> {
        if !matches!(self.kind, Kind::File { .. }) {
            return Ok(0);
        }
        match store::checked_file(&self.root, &self.path) {
            Ok((file, identity)) if identity == self.identity => Ok(file.metadata()?.len()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
            _ => Err(refused()),
        }
    }

    pub(crate) fn absent(&self) -> bool {
        if !self.same_root() {
            return false;
        }
        match parent(&self.root, &self.path) {
            Ok((dir, identity)) if identity == self.parent => {
                read(&dir, &self.path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            }
            Err(e) => e.kind() == io::ErrorKind::NotFound,
            _ => false,
        }
    }

    fn same_root(&self) -> bool {
        store::checked_directory(&self.root, &self.root)
            .is_ok_and(|(_, identity)| identity == self.root_identity)
    }

    pub(crate) fn regular(file: &plan::PlannedFile) -> io::Result<Self> {
        let leaf = Self::capture(&file.root, &file.file.path)?;
        if !matches!(leaf.kind, Kind::File { size, modified, .. }
            if size == file.file.size && Some(modified) == file.file.modified)
        {
            return Err(refused());
        }
        Ok(leaf)
    }

    pub(crate) fn directory(root: &Path, path: &Path) -> io::Result<Self> {
        let leaf = Self::capture(root, path)?;
        if leaf.kind != Kind::Directory {
            return Err(refused());
        }
        Ok(leaf)
    }

    pub(crate) fn link(
        root: &Path,
        path: &Path,
        target_root: &Path,
        target: &Path,
    ) -> io::Result<Self> {
        let mut leaf = Self::capture(root, path)?;
        if !matches!(&leaf.kind, Kind::Link { target: actual, .. }
            if actual.as_os_str() == target.as_os_str() && target.is_absolute())
        {
            return Err(refused());
        }
        plan::names(target_root, target).map_err(io::Error::other)?;
        // The existing target is the ownership witness, never the object we unlink.
        leaf.witness = Some((
            target_root.into(),
            target.into(),
            store::checked_file(target_root, target)?.1,
        ));
        Ok(leaf)
    }

    pub(crate) fn remove(&self, processes: &dyn Fn() -> crate::proc::Processes) -> io::Result<()> {
        let open = || parent(&self.root, &self.path);
        let (dir, identity) = open()?;
        let current = || read(&dir, &self.path);
        if identity != self.parent || !self.same_root() {
            return Err(refused());
        }
        let (_, id, kind) = current()?;
        if id != self.identity || kind != self.kind {
            return Err(refused());
        }
        if let Some((root, target, _)) = &self.witness
            && !store::checked_file(root, target)
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            return Err(io::Error::other(
                "the reviewed link target still exists or cannot be checked",
            ));
        }
        if let Some(reason) = processes().claude_running() {
            return Err(io::Error::other(reason));
        }
        if matches!(kind, Kind::File { .. }) {
            let open = crate::proc::linux::OpenFiles::read()?;
            let (file, _, _) = current()?;
            if open.contains(&file.metadata()?) {
                return Err(io::Error::other("the file may be open"));
            }
        }
        if open()?.1 != identity
            || !matches!(current()?, (_, id, kind) if id == self.identity && kind == self.kind)
        {
            return Err(refused());
        }
        let flags = if self.kind == Kind::Directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        sys::unlinkat(&dir, self.path.file_name().ok_or_else(refused)?, flags)?;
        if open()?.1 != identity || !current().is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            return Err(refused());
        }
        Ok(())
    }
}

pub(crate) fn closed_inventory(data: &ProviderData) -> Result<(), String> {
    if data.provider != Provider::Claude {
        return Err("this is not Claude Code storage".into());
    }
    if let Some(reason) = data.blocked.first() {
        return Err(reason.clone());
    }
    if !data.running.is_empty()
        || data.notes.iter().any(|note| {
            note.contains("running programs")
                || note.contains("project folder")
                || note.contains("projects folder")
        })
    {
        return Err("Claude Code or the project storage cannot be checked completely".into());
    }
    Ok(())
}

/// A deleted source can leave its private folder name behind solely to hold
/// reviewed, shared tool results. A set-aside transcript is separate evidence.
pub(crate) fn only_retained_results(home: &Path, path: &Path, kept: &[Kept]) -> bool {
    let protected: Vec<_> = kept
        .iter()
        .filter(|item| item.reason == super::TOOL_RESULTS_SHARED && item.path.starts_with(path))
        .map(|item| item.path.as_path())
        .collect();
    fn matches(root: &Path, path: &Path, protected: &[&Path]) -> bool {
        store::checked_entries(root, path).is_ok_and(|(_, names)| {
            names.into_iter().all(|name| {
                let child = path.join(name);
                protected.contains(&child.as_path())
                    || (protected.iter().any(|p| p.starts_with(&child))
                        && matches(root, &child, protected))
            })
        })
    }
    !protected.is_empty() && matches(home, path, &protected)
}

pub(crate) fn old_storage(data: &ProviderData, path: &Path) -> Result<Vec<Leaf>, String> {
    closed_inventory(data)?;
    let home =
        ready_root(&data.roots, RootKind::ClaudeHome).ok_or("the Claude home cannot be read")?;
    let entry = data
        .empty_storage
        .iter()
        .find(|entry| entry.path == path)
        .ok_or("this storage directory is no longer listed as empty")?;
    let now = super::empty_storage(home, path)
        .map_err(|e| e.to_string())?
        .ok_or("this storage directory is no longer empty")?;
    if now.root_identity != entry.root_identity
        || now.identity != entry.identity
        || now.memory_identity != entry.memory_identity
    {
        return Err("the empty storage directory changed".into());
    }
    let take = |path: &Path| Leaf::directory(home, path).map_err(|e| e.to_string());
    let mut leaves = Vec::new();
    if let Some(id) = entry.memory_identity {
        let memory = take(&path.join("memory"))?;
        if memory.identity != id || memory.parent != entry.identity {
            return Err("the empty memory directory changed".into());
        }
        leaves.push(memory);
    }
    let leaf = take(path)?;
    if leaf.identity != entry.identity || leaf.parent != entry.root_identity {
        return Err("the empty storage directory changed".into());
    }
    leaves.push(leaf);
    Ok(leaves)
}

pub(crate) fn restricted_memory(
    data: &ProviderData,
    project: &Path,
    deletes: &[Operation],
) -> Option<Operation> {
    closed_inventory(data).ok()?;
    if !super::exclusive_memory(data, project, false) {
        return None;
    }
    let project = plan::purge_path(project);
    let home = ready_root(&data.roots, RootKind::ClaudeHome)?;
    let folder_name = super::folder_name(&project);
    if folder_name.len() > 200 {
        return None;
    }
    let folder = home.join("projects").join(folder_name);
    let mut all = data.projects.iter().flat_map(|p| &p.sessions);
    if all.any(|s| {
        (s.cwd
            .as_deref()
            .is_some_and(|cwd| crate::inventory::key(cwd) == crate::inventory::key(&project))
            || s.files.iter().any(|f| f.path.starts_with(&folder)))
            && !deletes
                .iter()
                .flat_map(|o| &o.sessions)
                .any(|planned| planned.id == s.id)
    }) {
        return None;
    }
    let path = folder.join("memory");
    let memory = data
        .memories
        .iter()
        .find(|m| m.path == path && m.complete)?;
    if memory
        .files
        .iter()
        .any(|f| f.path.extension().is_none_or(|extension| extension != "md"))
    {
        return None;
    }
    let files: Vec<_> = memory
        .files
        .iter()
        .map(|file| plan::PlannedFile {
            root: home.into(),
            file: file.clone(),
        })
        .collect();
    let folders: Vec<_> = memory
        .folders
        .iter()
        .rev()
        .map(|path| plan::PlannedFolder {
            root: home.into(),
            path: path.clone(),
        })
        .collect();
    plan::check_paths(&files, &folders).ok()?;
    let mut claude_cleanup = files
        .iter()
        .map(Leaf::regular)
        .chain(
            folders
                .iter()
                .map(|folder| Leaf::directory(home, &folder.path)),
        )
        .collect::<io::Result<Vec<_>>>()
        .ok()?;
    let (_, names) = store::checked_entries(home, &folder).ok()?;
    if names.iter().all(|name| {
        name == "memory" || {
            let path = folder.join(name);
            deletes.iter().any(|op| {
                op.files.iter().any(|f| f.file.path == path)
                    || op.folders.iter().any(|d| d.path == path)
            })
        }
    }) {
        claude_cleanup.push(Leaf::directory(home, &folder).ok()?);
    }
    Some(Operation {
        subject: crate::model::Subject::Project(project),
        sessions: Vec::new(),
        method: plan::Method::RestrictedMemory,
        files: Vec::new(),
        folders: Vec::new(),
        deferred_results: None,
        reclaimed: claude_cleanup.iter().map(Leaf::size).sum(),
        claude_cleanup,
        memory: if files.is_empty() {
            plan::MemoryEffect::RemoveEmpty(path)
        } else {
            plan::MemoryEffect::Remove(path)
        },
        shared_changes: Vec::new(),
        kept: Vec::new(),
        exclusions: Vec::new(),
    })
}

pub(crate) fn session_extras(
    data: &ProviderData,
    sessions: &[PlannedSession],
    kept: &mut Vec<Kept>,
    exclusions: &mut Vec<Exclusion>,
    version: Option<Version>,
) -> Vec<Leaf> {
    let Some(home) = ready_root(&data.roots, RootKind::ClaudeHome) else {
        return Vec::new();
    };
    let tested = residue::tested(Provider::Claude, version);
    let all = || data.projects.iter().flat_map(|p| &p.sessions);
    let members = || sessions.iter().filter(|s| is_session_id(&s.id));
    let mut extras = Vec::new();
    let latest = home.join("debug/latest");
    if let Ok(Leaf {
        kind: Kind::Link { target, .. },
        ..
    }) = Leaf::capture(home, &latest)
    {
        for session in members() {
            let log = home.join("debug").join(format!("{}.txt", session.id));
            if target == log
                && all().any(|s| s.id == session.id && s.files.iter().any(|f| f.path == log))
            {
                match (tested && !data.has_other_owner(&session.id))
                    .then(|| Leaf::link(home, &latest, home, &log))
                    .transpose()
                {
                    Ok(Some(link)) => extras.push(link.for_session(&session.id)),
                    _ => exclusions.push(Exclusion::Path(latest.clone())),
                }
            }
        }
    }
    if tested && let Some(temp) = ready_root(&data.roots, RootKind::ClaudeTemp) {
        kept.retain(|item| {
            if item.reason != super::TASK_OUTPUT_LINKS {
                return true;
            }
            let Some(session) = members().find(|s| {
                item.path
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|name| name == s.id.as_str())
            }) else {
                return true;
            };
            if data.has_other_owner(&session.id) {
                exclusions.push(Exclusion::Path(item.path.clone()));
                return true;
            }
            match task_outputs(home, temp, &item.path, &session.id, all()) {
                Ok(leaves) => {
                    extras.extend(leaves.into_iter().map(|leaf| leaf.for_session(&session.id)));
                    false
                }
                Err(_) => true,
            }
        });
    }
    extras
}

pub(crate) fn purge_extras(
    data: &ProviderData,
    sessions: &[PlannedSession],
    files: Vec<plan::PlannedFile>,
    folders: Vec<plan::PlannedFolder>,
    kept: &mut Vec<Kept>,
    exclusions: &mut Vec<Exclusion>,
    version: Option<Version>,
) -> Vec<Leaf> {
    let mut leaves = session_extras(data, sessions, kept, exclusions, version);
    let tested = residue::tested(Provider::Claude, version);
    let temp = ready_root(&data.roots, RootKind::ClaudeTemp);
    let home = ready_root(&data.roots, RootKind::ClaudeHome);
    let owner = |path: &Path, folder: bool| {
        if !tested {
            return None;
        }
        let id = if let Some(relative) = temp.and_then(|root| path.strip_prefix(root).ok()) {
            relative.iter().nth(1)?.to_str()?
        } else if folder {
            let relative = path.strip_prefix(home?.join("session-env")).ok()?;
            if relative.iter().count() != 1 {
                return None;
            }
            relative.to_str()?
        } else {
            return None;
        };
        sessions
            .iter()
            .any(|s| s.id == id && is_session_id(id) && !data.has_other_owner(id))
            .then(|| id.to_owned())
    };
    for file in files {
        if let Some(id) = owner(&file.file.path, false)
            && let Ok(leaf) = Leaf::regular(&file)
        {
            leaves.push(leaf.for_session(&id));
        } else {
            exclusions.push(Exclusion::Path(file.file.path));
        }
    }
    for folder in folders {
        if let Some(id) = owner(&folder.path, true)
            && let Ok(leaf) = Leaf::directory(&folder.root, &folder.path)
        {
            leaves.push(leaf.for_session(&id));
        } else {
            exclusions.push(Exclusion::Path(folder.path));
        }
    }
    leaves.retain(|leaf| {
        leaf.kind != Kind::Directory || !exclusions.iter().any(|entry| {
        matches!(entry, Exclusion::Path(path) if path != &leaf.path && path.starts_with(&leaf.path))
    })
    });
    // Rmdir cannot remove a changed directory's new contents. Attempt it after all respective
    // links and regular files, including when task-output and scratch share the session folder.
    leaves.sort_by_key(|leaf| {
        (
            leaf.kind == Kind::Directory,
            std::cmp::Reverse(leaf.path.components().count()),
        )
    });
    leaves.dedup();
    leaves
}

fn task_outputs<'a>(
    home: &Path,
    temp: &Path,
    path: &Path,
    id: &str,
    sessions: impl Iterator<Item = &'a crate::model::Session> + Clone,
) -> io::Result<Vec<Leaf>> {
    let task_dir = Leaf::directory(temp, path)?;
    let session_dir = Leaf::directory(temp, path.parent().ok_or_else(refused)?)?;
    let (_, names) = store::checked_entries(temp, path)?;
    if names.is_empty() {
        return Err(refused());
    }
    let mut leaves = Vec::new();
    for name in names {
        let agent = name
            .to_str()
            .and_then(|n| n.strip_suffix(".output"))
            .ok_or_else(refused)?;
        let child = format!("{id}/{agent}");
        let transcript = format!("agent-{agent}.jsonl");
        let target = sessions
            .clone()
            .filter(|s| s.id == child && s.blocked.is_empty())
            .flat_map(|s| &s.files)
            .find(|f| {
                f.path
                    .ends_with(Path::new(id).join("subagents").join(&transcript))
            })
            .ok_or_else(refused)?;
        let leaf = Leaf::link(temp, &path.join(name), home, &target.path)?;
        if leaf.parent != task_dir.identity {
            return Err(refused());
        }
        leaves.push(leaf);
    }
    leaves.sort_by(|a, b| a.path.cmp(&b.path));
    if task_dir.parent != session_dir.identity {
        return Err(refused());
    }
    leaves.extend([task_dir, session_dir]);
    Ok(leaves)
}

pub(crate) fn prune_after_delete(data: &ProviderData, operations: &mut [Operation]) {
    use std::collections::{BTreeSet, HashSet};
    let Some(home) = ready_root(&data.roots, RootKind::ClaudeHome) else {
        return;
    };
    let root = home.join("projects");
    let mut covered = HashSet::new();
    let mut done = HashSet::new();
    for operation in operations {
        let mut candidates = BTreeSet::new();
        for file in &operation.files {
            covered.insert(file.file.path.clone());
            if let Some(parent) = file.file.path.parent()
                && parent.parent() == Some(&root)
            {
                candidates.insert(parent);
            }
        }
        covered.extend(operation.folders.iter().map(|folder| folder.path.clone()));
        for path in candidates {
            let Ok((_, names)) = store::checked_entries(home, path) else {
                operation.exclusions.push(Exclusion::Unverified(format!(
                    "{} could not be checked for empty project storage and can stay",
                    path.display()
                )));
                continue;
            };
            let empty_memory = path.join("memory");
            let has_empty_memory = names.iter().any(|name| name == "memory")
                && store::checked_entries(home, &empty_memory)
                    .is_ok_and(|(_, names)| names.is_empty());
            if !names.iter().all(|name| {
                covered.contains(&path.join(name)) || (name == "memory" && has_empty_memory)
            }) || !done.insert(path.to_path_buf())
            {
                continue;
            }
            let prune = (|| {
                let project = Leaf::directory(home, path)?;
                if has_empty_memory {
                    let memory = Leaf::directory(home, &empty_memory)?;
                    if memory.parent != project.identity {
                        return Err(refused());
                    }
                    operation.claude_cleanup.push(memory);
                }
                operation.claude_cleanup.push(project);
                Ok(())
            })();
            if prune.is_err() {
                operation.exclusions.push(Exclusion::Path(path.into()));
            }
        }
    }
}
