use super::{Inventory, LOCKS, LiveRecord, Process, Processes, Provider, RunState, store};
use std::{collections::HashSet, fs, io, os::unix::fs::MetadataExt, path::Path};

impl Process {
    // comm is limited to 15 bytes and can be changed by the program. Check all three
    // independently, including the target of a replaced executable.
    fn matches(&self, test: impl Fn(&str) -> bool) -> bool {
        test(&self.name)
            || self
                .exe
                .iter()
                .map(|p| p.to_string_lossy())
                .chain(self.args.first().map(|s| s.as_str().into()))
                .any(|path| {
                    let path = path.strip_suffix(" (deleted)").unwrap_or(&path);
                    test(
                        &path
                            .rsplit('/')
                            .next()
                            .unwrap_or_default()
                            .to_ascii_lowercase(),
                    )
                })
    }

    fn script(&self, product: &str) -> bool {
        self.matches(|name| matches!(name, "node" | "nodejs" | "bun"))
            && (self.args.is_empty()
                || self
                    .args
                    .iter()
                    .any(|a| a.to_ascii_lowercase().contains(product)))
    }

    pub(super) fn is_claude(&self) -> bool {
        self.matches(|name| name.starts_with("claude"))
            || self.exe.iter().any(|path| {
                path.parent()
                    .is_some_and(|p| p.ends_with("claude/versions"))
            })
            || self
                .args
                .first()
                .is_some_and(|arg| arg.contains("/claude/versions/"))
            || self.script("claude")
    }

    pub(super) fn is_codex(&self) -> bool {
        self.matches(|name| name.starts_with("codex")) || self.script("codex")
    }

    pub(super) fn is_desktop_app(&self, provider: Provider) -> bool {
        match provider {
            Provider::Claude => self.matches(|n| n.starts_with("claude-desktop")),
            Provider::Codex => {
                self.matches(|n| n.starts_with("chatgpt") || n.starts_with("codex-desktop"))
            }
        }
    }

    // Never return comm, which may itself have been copied from a prompt.
    pub(super) fn display_name(&self, provider: Provider) -> String {
        match self.name.as_str() {
            "node" | "nodejs" | "bun" => self.name.clone(),
            _ => match provider {
                Provider::Claude => "claude".into(),
                Provider::Codex => "codex".into(),
            },
        }
    }
}

impl LiveRecord {
    pub(super) fn is_of(&self, process: &Process) -> bool {
        // startedAt alone cannot distinguish PIDs reused across boots.
        self.pid == process.pid
            && process.start != 0
            && self.proc_start.as_ref().and_then(|s| s.parse().ok()) == Some(process.start)
    }
}

const PF_EXITING: u64 = 0x0000_0004;
const PF_KTHREAD: u64 = 0x0020_0000;

#[derive(PartialEq, Eq)]
struct Stat {
    state: u8,
    parent: u32,
    flags: u64,
    threads: u64,
    start: u64,
}

impl Stat {
    fn dead(&self) -> bool {
        matches!(self.state, b'Z' | b'X')
    }
}

// Field 2 can contain spaces, ')' and non-UTF8 bytes. Field 22 is procStart.
fn read_stat(dir: &Path) -> io::Result<Stat> {
    let bytes = fs::read(dir.join("stat"))?;
    let end = bytes
        .iter()
        .rposition(|&b| b == b')')
        .ok_or(io::ErrorKind::InvalidData)?;
    let fields: Vec<_> = std::str::from_utf8(&bytes[end + 1..])
        .map_err(|_| io::ErrorKind::InvalidData)?
        .split_ascii_whitespace()
        .collect();
    let number = |field: usize| {
        fields
            .get(field - 3)
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or(io::ErrorKind::InvalidData)
    };
    let state = match fields.first().map(|s| s.as_bytes()) {
        Some(&[state]) => state,
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    Ok(Stat {
        state,
        parent: u32::try_from(number(4)?).map_err(|_| io::ErrorKind::InvalidData)?,
        flags: number(9)?,
        threads: number(20)?,
        start: number(22)?,
    })
}

fn stat(dir: &Path) -> io::Result<Option<(u32, u64)>> {
    process_stat(dir, |_| Ok(()))
}

fn process_stat(
    dir: &Path,
    mut exiting: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<Option<(u32, u64)>> {
    let leader = read_stat(dir)?;
    if leader.dead() {
        if leader.threads != 1 {
            // A zombie leader's fd directory cannot tell us what its other
            // threads still have open. PF_EXITING means a thread cannot return
            // to userspace, but Linux sets it before dropping the fd table.
            let task = dir.join("task");
            let threads = thread_names(&task)?;
            let name = dir.file_name().ok_or(io::ErrorKind::InvalidData)?;
            if threads.len() as u64 != leader.threads || !threads.contains(name) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            for thread in threads.iter().filter(|thread| *thread != name) {
                let path = task.join(thread);
                let status = read_stat(&path)?;
                if !status.dead() {
                    if status.flags & PF_EXITING == 0 {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    exiting(&path)?;
                }
                let after = read_stat(&path)?;
                if after.start != status.start || (!after.dead() && after.flags & PF_EXITING == 0) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            if read_stat(dir)? != leader || thread_names(&task)? != threads {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        return Ok(None);
    }
    if leader.flags & PF_KTHREAD != 0 {
        return Ok(None);
    }
    Ok(Some((leader.parent, leader.start)))
}

fn thread_names(task: &Path) -> io::Result<HashSet<std::ffi::OsString>> {
    fs::read_dir(task)?
        .map(|entry| {
            let name = entry?.file_name();
            if name.to_str().and_then(|s| s.parse::<u32>().ok()).is_none() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(name)
        })
        .collect()
}

fn identity(dir: &Path, pid: u32, start: u64) -> io::Result<Process> {
    let name = String::from_utf8_lossy(&fs::read(dir.join("comm"))?)
        .trim_end()
        .to_ascii_lowercase();
    // Even our own service manager may deny access to exe. Keep both other
    // sources of identity, and treat unidentified script runtimes conservatively.
    let exe = fs::read_link(dir.join("exe")).ok();
    let cmd = fs::read(dir.join("cmdline"))?;
    if cmd.is_empty() || cmd[0] == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut words = cmd
        .split(|&b| b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned());
    let args = words.next().into_iter().collect();
    let mut process = Process {
        pid,
        name,
        exe,
        args,
        start,
    };
    if process.is_claude()
        || process.is_codex()
        || process.matches(|n| matches!(n, "node" | "nodejs" | "bun"))
    {
        process.args.extend(words);
    }
    Ok(process)
}

fn candidate(dir: &Path, pid: u32) -> io::Result<Option<(u32, Process)>> {
    retry(dir, || {
        let Some((parent, start)) = stat(dir)? else {
            return Ok(None);
        };
        let process = identity(dir, pid, start)?;
        Ok(
            (process.is_claude() || process.is_codex() || process.is_desktop_app(Provider::Codex))
                .then_some((parent, process)),
        )
    })
}

fn retry<T>(
    dir: &Path,
    mut inspect: impl FnMut() -> io::Result<Option<T>>,
) -> io::Result<Option<T>> {
    // During exit cmdline can already be empty while the leader still
    // looks live. Retry this PID, keeping the rest of the observations.
    // A persistent error must invalidate the scan, never drop the PID.
    let mut delays = [1, 2, 4, 8, 16].into_iter();
    loop {
        match inspect() {
            Err(_) if !dir.try_exists()? => return Ok(None),
            Err(error) => {
                let Some(ms) = delays.next() else {
                    return Err(error);
                };
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            result => return result,
        }
    }
}

fn scan(root: &Path) -> io::Result<Vec<Process>> {
    let mut found = Vec::new();
    let mut native_parents = HashSet::new();
    let mut saw_self = false;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse() else {
            continue;
        };
        saw_self |= pid == std::process::id();
        if let Some((parent, process)) = candidate(&entry.path(), pid)? {
            if process.exe.as_ref().is_some_and(|p| p.ends_with("codex")) {
                native_parents.insert(parent);
            }
            found.push(process);
        }
    }
    // npm waits for the native child. Without that direct child the script
    // itself remains a possible writer.
    found.retain(|p| {
        !(matches!(p.name.as_str(), "node" | "nodejs")
            && native_parents.contains(&p.pid)
            && p.exe.is_some()
            && p.args
                .get(1)
                .is_some_and(|s| Path::new(s).ends_with("@openai/codex/bin/codex.js")))
    });
    saw_self
        .then_some(found)
        .ok_or(io::ErrorKind::InvalidData.into())
}

/// One fresh scan for a batch of files. Repeat immediately before deletion.
/// mmap-only holders with no remaining descriptor are invisible here.
/// Failure means none of the files can be assumed closed.
pub(crate) struct OpenFiles(HashSet<(u64, u64)>);

impl OpenFiles {
    pub(crate) fn read() -> io::Result<Self> {
        Self::scan(Path::new("/proc"))
    }

    pub(crate) fn read_for_write(own_fd: i32) -> io::Result<Self> {
        Self::scan_with(Path::new("/proc"), Some(own_fd))
    }

    pub(crate) fn contains(&self, file: &fs::Metadata) -> bool {
        self.0.contains(&(file.dev(), file.ino()))
    }

    fn scan(root: &Path) -> io::Result<Self> {
        Self::scan_with(root, None)
    }

    fn scan_with(root: &Path, own_fd: Option<i32>) -> io::Result<Self> {
        let mut files = Self(HashSet::new());
        let mut saw_self = false;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let Ok(pid) = entry.file_name().to_string_lossy().parse() else {
                continue;
            };
            let dir = entry.path();
            saw_self |= pid == std::process::id();
            retry(&dir, || {
                if fs::metadata(&dir)?.uid() != rustix::process::geteuid().as_raw() {
                    return Ok(None);
                }
                let Some((_, start)) =
                    process_stat(&dir, |thread| files.descriptors(thread, None))?
                else {
                    return Ok(None);
                };
                let skip = own_fd.filter(|_| pid == std::process::id());
                if let Err(error) = files.descriptors(&dir, skip) {
                    if own_fd.is_some() {
                        return Err(error);
                    }
                    // systemd --user and (sd-pam) can hide their descriptors.
                    // Require readable comm and argv[0] and rule out providers
                    // and script runtimes before accepting that exception.
                    let p = identity(&dir, pid, start)?;
                    if p.name.is_empty()
                        || p.is_claude()
                        || p.is_codex()
                        || p.is_desktop_app(Provider::Codex)
                        || p.matches(|n| matches!(n, "node" | "nodejs" | "bun"))
                    {
                        return Err(error);
                    }
                }
                if stat(&dir)?.map(|(_, ticks)| ticks) != Some(start) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(Some(()))
            })?;
        }
        saw_self
            .then_some(files)
            .ok_or(io::ErrorKind::InvalidData.into())
    }

    fn descriptors(&mut self, dir: &Path, skip: Option<i32>) -> io::Result<()> {
        let mut result = Ok(());
        for entry in fs::read_dir(dir.join("fd"))? {
            let entry = entry?;
            if skip.is_some_and(|fd| entry.file_name() == fd.to_string().as_str()) {
                continue;
            }
            let path = entry.path();
            // Follow the proc link with stat, never open its target. A descriptor
            // can close between readdir and stat. Keep all other observations.
            use rustix::fs::{AtFlags, CWD, StatxFlags, makedev, statx};
            match statx(CWD, &path, AtFlags::STATX_DONT_SYNC, StatxFlags::INO)
                .map_err(io::Error::from)
            {
                Ok(m) if m.stx_mask & StatxFlags::INO.bits() == 0 => {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(m) => {
                    self.0
                        .insert((makedev(m.stx_dev_major, m.stx_dev_minor), m.stx_ino));
                }
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        && fs::symlink_metadata(&path)
                            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
                Err(e) => result = Err(e),
            }
        }
        result
    }
}

impl Processes {
    pub fn read() -> Self {
        Self(scan(Path::new("/proc")).ok())
    }

    pub fn set_codex_states(&self, home: Option<&Path>, inventory: &mut Inventory) {
        self.codex_states(Path::new("/proc"), home, inventory, OpenFiles::read);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn check_writers(
        &self,
        home: &Path,
        inventory: &mut Inventory,
        scan: impl FnOnce() -> io::Result<OpenFiles>,
    ) -> Result<OpenFiles, String> {
        self.codex_states(Path::new("/proc"), Some(home), inventory, scan)
            .ok_or_else(|| "cannot confirm that Codex sessions and files are closed".into())
    }

    fn codex_states(
        &self,
        root: &Path,
        home: Option<&Path>,
        inventory: &mut Inventory,
        scan: impl FnOnce() -> io::Result<OpenFiles>,
    ) -> Option<OpenFiles> {
        let Some(home) = home else {
            for session in &mut inventory.sessions {
                session.state = RunState::Unknown;
            }
            return None;
        };
        let mut held = HashSet::new();
        let mut trusted = self.readable()
            && self.desktop_app(Provider::Codex).is_none()
            && fs::metadata(home).is_ok_and(|m| m.is_dir());
        for process in self.0.iter().flatten().filter(|p| p.is_codex()) {
            let dir = root.join(process.pid.to_string());
            let locks = writer_locks(&dir, process, home);
            // A server, an unexplained program or an older CLI without writer locks
            // may have additional sessions open.
            trusted &= process.name == "codex"
                && process.exe.as_ref().is_some_and(|p| p.ends_with("codex"))
                && process
                    .args
                    .first()
                    .is_some_and(|arg| Path::new(arg).ends_with("codex"))
                && !process
                    .args
                    .iter()
                    .any(|a| a.contains("-server") || a == "daemon")
                && locks.as_ref().is_ok_and(|l| !l.is_empty());
            if let Ok(locks) = locks {
                held.extend(locks);
            }
        }
        let mut pending = Vec::new();
        for session in &mut inventory.sessions {
            session.state = RunState::Unknown;
            let file = home.join(LOCKS).join(format!("{}.lock", session.id));
            match store::file_metadata(home, &file) {
                Ok(m) if held.contains(&(m.dev(), m.ino())) => session.state = RunState::Alive,
                Ok(m) if trusted => pending.push((session, file, Some(m))),
                Err(e) if trusted && e.kind() == io::ErrorKind::NotFound => {
                    pending.push((session, file, None))
                }
                _ => {}
            }
        }
        if !pending.is_empty()
            && let Ok(open) = scan()
        {
            for (session, file, metadata) in pending {
                let closed = match (metadata, store::file_metadata(home, &file)) {
                    (Some(old), Ok(now)) => unchanged(&old, &now) && !open.contains(&now),
                    (None, Err(e)) => e.kind() == io::ErrorKind::NotFound,
                    _ => false,
                };
                if closed {
                    session.state = RunState::Dead;
                }
            }
            return Some(open);
        }
        None
    }
}

pub(crate) fn unchanged(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    let stamp = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    stamp(a) == stamp(b)
}

fn writer_info(info: &str, pid: u32, inode: u64) -> bool {
    info.lines().any(|line| {
        let mut fields = line.split_ascii_whitespace();
        fields.next() == Some("lock:")
            && fields.nth(1) == Some("FLOCK")
            && fields.next() == Some("ADVISORY")
            && fields.next() == Some("WRITE")
            && fields.next().and_then(|s| s.parse().ok()) == Some(pid)
            && fields
                .next()
                .and_then(|s| s.rsplit(':').next()?.parse().ok())
                == Some(inode)
            && fields.next() == Some("0")
            && fields.next() == Some("EOF")
    })
}

// Compare stat on both ends. The device printed in lock records can differ on btrfs.
// Never open the descriptor or try to acquire the writer lock.
fn writer_locks(dir: &Path, process: &Process, home: &Path) -> io::Result<HashSet<(u64, u64)>> {
    let mut held = HashSet::new();
    for entry in fs::read_dir(dir.join("fd"))? {
        let entry = entry?;
        let target = fs::read_link(entry.path())?;
        if !target.parent().is_some_and(|p| p.ends_with(LOCKS)) {
            continue;
        }
        // The directory-wide coordination lock is not a session writer.
        if target.ends_with(".coordination.lock") {
            continue;
        }
        if target.extension().is_none_or(|e| e != "lock") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let m = fs::metadata(entry.path())?;
        let path = home
            .join(LOCKS)
            .join(target.file_name().ok_or(io::ErrorKind::InvalidData)?);
        let local = store::file_metadata(home, &path)?;
        if (m.dev(), m.ino()) != (local.dev(), local.ino()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let info = fs::read_to_string(dir.join("fdinfo").join(entry.file_name()))?;
        if !writer_info(&info, process.pid, m.ino())
            || !m.is_file()
            || fs::read_link(entry.path())? != target
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        held.insert((m.dev(), m.ino()));
    }
    if stat(dir)?.map(|(_, start)| start) != Some(process.start) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Session;
    use std::os::unix::fs::symlink;

    fn fixture(root: &Path, name: &str, exe: &str, arg: &str) -> Processes {
        let dir = root.join(std::process::id().to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("comm"), name).unwrap();
        fs::write(dir.join("cmdline"), format!("{arg}\0private\0")).unwrap();
        fs::write(
            dir.join("stat"),
            "1 (a ) b) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 900",
        )
        .unwrap();
        symlink(exe, dir.join("exe")).unwrap();
        Processes(Some(scan(root).unwrap()))
    }

    #[test]
    fn read_real_proc_entries_for_this_test_process_only() {
        let tmp = tempfile::tempdir().unwrap();
        symlink(
            "/proc/self",
            tmp.path().join(std::process::id().to_string()),
        )
        .unwrap();
        assert!(scan(tmp.path()).is_ok());
    }

    #[test]
    fn provider_identity_survives_truncation_and_updates() {
        for (name, exe, arg, provider) in [
            (
                "2.1.358",
                "/x/claude/versions/2.1.358 (deleted)",
                "/x/v",
                Provider::Claude,
            ),
            (
                "5",
                "/x/claude/versions/2.1.358",
                "/proc/self/fd/5",
                Provider::Claude,
            ),
            ("5", "/x/codex", "/proc/self/fd/5", Provider::Codex),
            ("renamed", "/x/other", "/bin/claude", Provider::Claude),
            ("claude-private!", "/x/other", "other", Provider::Claude),
            ("renamed", "/x/codex (deleted)", "other", Provider::Codex),
            ("codex-private!!", "/x/other", "other", Provider::Codex),
            ("node", "/bin/node", "/x/codex.js", Provider::Codex),
            ("ChatGPT-private", "/x/other", "other", Provider::Codex),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let p = fixture(tmp.path(), name, exe, arg);
            let running = p.running(provider);
            assert_eq!(running.len(), 1);
            assert!(!format!("{running:?}").contains("private"));
            assert_eq!(p.0.unwrap()[0].start, 900);
        }
    }

    #[test]
    fn desktop_apps_block_their_provider() {
        for (app, expected) in [
            ("claude-desktop", [true, false]),
            ("codex-desktop", [false, true]),
            ("chatgpt-helper", [false, true]),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let p = fixture(tmp.path(), app, "/bin/other", "other");
            assert_eq!(
                [Provider::Claude, Provider::Codex]
                    .map(|provider| p.desktop_app(provider).is_some()),
                expected
            );
        }
    }

    #[test]
    fn incomplete_scan_is_not_an_empty_process_list() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(scan(root).is_err());
        fixture(root, "other", "/bin/other", "other");
        let dir = root.join(std::process::id().to_string());
        fs::remove_file(dir.join("exe")).unwrap();
        assert!(scan(root).unwrap().is_empty());
        fs::write(dir.join("cmdline"), "").unwrap();
        assert!(scan(root).is_err());
        fs::write(
            dir.join("stat"),
            "1 (gone) Z 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 2 21 900",
        )
        .unwrap();
        assert!(scan(root).is_err());
        fs::write(
            dir.join("stat"),
            "1 (gone) Z 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 1 21 900",
        )
        .unwrap();
        assert!(scan(root).unwrap().is_empty());
        fs::write(dir.join("stat"), "1 (bad) S").unwrap();
        assert!(scan(root).is_err());
    }

    #[test]
    fn a_zombie_leader_requires_checks_on_its_exiting_threads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proc");
        let pid = std::process::id();
        fixture(&root, "other", "/bin/other", "other");
        let dir = root.join(pid.to_string());
        let task = dir.join("task");
        fs::create_dir_all(task.join(pid.to_string())).unwrap();
        let thread = task.join((pid + 1).to_string());
        let fds = thread.join("fd");
        fs::create_dir_all(&fds).unwrap();
        fs::write(dir.join("cmdline"), "").unwrap();
        fs::write(
            dir.join("stat"),
            "1 (exit) Z 4 5 6 7 8 4227084 10 11 12 13 14 15 16 17 18 19 2 21 900",
        )
        .unwrap();
        let status = |flags| {
            fs::write(
                thread.join("stat"),
                format!("2 (exit) R 4 5 6 7 8 {flags} 10 11 12 13 14 15 16 17 18 19 2 21 901"),
            )
            .unwrap();
        };
        status(4195404);
        let file = tmp.path().join("held");
        fs::write(&file, b"held open by the worker").unwrap();
        let meta = fs::metadata(&file).unwrap();
        symlink(file, fds.join("3")).unwrap();

        assert!(scan(&root).unwrap().is_empty());
        assert!(OpenFiles::scan(&root).unwrap().contains(&meta));
        assert!(
            OpenFiles::scan_with(&root, Some(3))
                .unwrap()
                .contains(&meta)
        );
        fs::remove_file(fds.join("3")).unwrap();
        assert!(!OpenFiles::scan(&root).unwrap().contains(&meta));

        fs::remove_dir(&fds).unwrap();
        assert!(OpenFiles::scan(&root).is_err());
        fs::create_dir(&fds).unwrap();
        status(4195404 & !PF_EXITING);
        assert!(scan(&root).is_err());
        assert!(OpenFiles::scan(&root).is_err());
        fs::remove_dir_all(&thread).unwrap();
        assert!(OpenFiles::scan(&root).is_err());
    }

    #[test]
    fn unreadable_executable_keeps_provider_and_runtime_candidates() {
        for (name, arg, expected) in [
            ("systemd", "/usr/lib/systemd/systemd", [false, false]),
            ("claude", "other", [true, false]),
            ("other", "/bin/codex", [false, true]),
            ("node", "other", [false, false]),
            ("other", "/bin/bun", [false, false]),
            ("node", "node\0/lib/claude/cli.js", [true, false]),
            ("bun", "bun\0/lib/@openai/codex/bin/codex.js", [false, true]),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            fixture(root, name, "/bin/other", arg);
            fs::remove_file(root.join(std::process::id().to_string()).join("exe")).unwrap();
            let processes = Processes(Some(scan(root).unwrap()));
            assert_eq!(
                [Provider::Claude, Provider::Codex].map(|p| !processes.running(p).is_empty()),
                expected
            );
        }
    }

    #[test]
    fn only_a_vanished_process_can_be_ignored_on_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("42");
        fs::create_dir(&dir).unwrap();
        assert!(candidate(&dir, 42).is_err());
        fs::remove_dir(&dir).unwrap();
        assert!(candidate(&dir, 42).unwrap().is_none());
    }

    #[test]
    fn npm_wrapper_needs_its_own_native_child() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pid = std::process::id();
        fixture(root, "node", "/bin/node", "node");
        let parent = root.join(pid.to_string());
        fs::write(
            parent.join("cmdline"),
            b"node\0/lib/@openai/codex/bin/codex.js\0",
        )
        .unwrap();
        assert_eq!(scan(root).unwrap().len(), 1);
        let child = root.join((pid + 1).to_string());
        fs::create_dir(&child).unwrap();
        fs::write(child.join("comm"), "codex").unwrap();
        fs::write(child.join("cmdline"), b"codex\0").unwrap();
        symlink("/vendor/bin/codex", child.join("exe")).unwrap();
        for (ppid, count) in [(0, 2), (pid, 1)] {
            fs::write(
                child.join("stat"),
                format!("1 (codex) S {ppid} 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 905"),
            )
            .unwrap();
            let found = scan(root).unwrap();
            assert_eq!(found.len(), count);
            assert!(found.iter().any(|p| p.pid == pid + 1));
        }
    }

    #[test]
    fn real_flock_is_visible_even_after_an_empty_snapshot() {
        use std::os::fd::AsRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir(home.join(LOCKS)).unwrap();
        let processes = Processes(Some(vec![]));
        let file = fs::File::create(home.join(LOCKS).join("a.lock")).unwrap();
        let inode = file.metadata().unwrap().ino();
        file.try_lock().unwrap();
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).unwrap();
        assert!(writer_info(&info, std::process::id(), inode));
        let mut inventory = Inventory {
            sessions: vec![Session::new("a".into())],
            ..Inventory::default()
        };
        processes.set_codex_states(Some(home), &mut inventory);
        assert_eq!(inventory.sessions[0].state, RunState::Unknown);
        let open = OpenFiles::read().expect("the production scan must work on the host");
        assert!(open.contains(&file.metadata().unwrap()));
        file.unlock().unwrap();
        processes.set_codex_states(Some(home), &mut inventory);
        assert_eq!(inventory.sessions[0].state, RunState::Unknown);
        drop(file);
        assert!(
            !OpenFiles::read()
                .unwrap()
                .contains(&fs::metadata(home.join(LOCKS).join("a.lock")).unwrap())
        );
        processes.set_codex_states(Some(home), &mut inventory);
        assert_eq!(inventory.sessions[0].state, RunState::Dead);
        processes
            .check_writers(home, &mut inventory, || {
                let open = OpenFiles::read()?;
                fs::write(home.join(LOCKS).join("a.lock"), b"changed")?;
                Ok(open)
            })
            .unwrap();
        assert_eq!(inventory.sessions[0].state, RunState::Unknown);
    }

    #[test]
    fn unreadable_descriptors_require_a_harmless_identity() {
        for (name, arg, safe) in [
            ("systemd", "/usr/lib/systemd/systemd", true),
            ("(sd-pam)", "(sd-pam)", true),
            ("codex", "other", false),
            ("other", "/bin/claude", false),
            ("other", "/bin/chatgpt", false),
            ("other", "/bin/node", false),
            ("bun", "other", false),
            ("", "other", false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            fixture(root, name, "/bin/other", arg);
            assert_eq!(OpenFiles::scan(root).is_ok(), safe);
            if safe {
                fs::remove_file(root.join(std::process::id().to_string()).join("cmdline")).unwrap();
                assert!(OpenFiles::scan(root).is_err());
            }
        }
    }

    #[test]
    fn unrecognised_child_keeps_a_descriptor_through_churn() {
        use std::process::{Command, Stdio};
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir(home.join(LOCKS)).unwrap();
        let path = home.join(LOCKS).join("a.lock");
        let file = fs::File::create(&path).unwrap();
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(file)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let processes = Processes(Some(vec![]));
        let mut inventory = Inventory {
            sessions: vec![Session::new("a".into())],
            ..Inventory::default()
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..500 {
                    drop(fs::File::open(home).unwrap());
                }
            });
            processes.set_codex_states(Some(home), &mut inventory);
        });
        assert_eq!(inventory.sessions[0].state, RunState::Unknown);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        processes.set_codex_states(Some(home), &mut inventory);
        assert_eq!(inventory.sessions[0].state, RunState::Dead);
    }

    #[test]
    fn only_a_verified_writer_proves_a_session_is_open() {
        use RunState::{Alive, Dead, Unknown};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let locks = home.join(LOCKS);
        fs::create_dir_all(&locks).unwrap();
        let path = locks.join("a.lock");
        fs::write(&path, "").unwrap();
        let p = fixture(&root, "codex", "/bin/codex", "codex");
        let dir = root.join(std::process::id().to_string());
        let read = |p: &Processes| {
            let mut inv = Inventory {
                sessions: ["a", "b"].map(|s| Session::new(s.into())).into(),
                ..Inventory::default()
            };
            p.codex_states(&root, Some(&home), &mut inv, || OpenFiles::scan(&root));
            inv.sessions.iter().map(|s| s.state).collect::<Vec<_>>()
        };
        assert_eq!(read(&Processes(None)), [Unknown; 2]);
        assert_eq!(read(&p), [Unknown; 2]);
        fs::create_dir(dir.join("fd")).unwrap();
        fs::create_dir(dir.join("fdinfo")).unwrap();
        symlink(&path, dir.join("fd/3")).unwrap();
        assert_eq!(read(&p), [Unknown; 2]);
        let info = dir.join("fdinfo/3");
        for text in ["", "pos: 0", "lock: 1: POSIX ADVISORY WRITE"] {
            fs::write(&info, text).unwrap();
            assert_eq!(read(&p), [Unknown; 2]);
        }
        let line = format!(
            "lock:\t1: FLOCK ADVISORY WRITE {} 00:11:{} 0 EOF\n",
            std::process::id(),
            fs::metadata(&path).unwrap().ino()
        );
        fs::write(&info, line.replace("0 EOF", "0 1")).unwrap();
        assert_eq!(read(&p), [Unknown; 2]);
        fs::write(&info, line).unwrap();
        let empty = Processes(Some(vec![]));
        assert_eq!(read(&empty), [Unknown, Dead]);
        assert_eq!(read(&p), [Alive, Dead]);
        let mut unknown = scan(&root).unwrap();
        unknown[0].name = "codex-helper".into();
        assert_eq!(read(&Processes(Some(unknown))), [Alive, Unknown]);
        let mut server = scan(&root).unwrap();
        server[0].args.push("app-server".into());
        assert_eq!(read(&Processes(Some(server))), [Alive, Unknown]);
        fs::write(
            dir.join("stat"),
            "1 (reused) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 901",
        )
        .unwrap();
        assert_eq!(read(&p), [Unknown; 2]);
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(read(&p), [Unknown; 2]);
        assert_eq!(read(&empty), [Unknown; 2]);
        fixture(&root, "other", "/bin/other", "other");
        fs::create_dir(root.join(std::process::id().to_string()).join("fd")).unwrap();
        assert_eq!(read(&empty), [Dead; 2]);
        fs::remove_file(&path).unwrap();
        assert_eq!(read(&empty), [Dead; 2]);
        fs::create_dir(locks.join("b.lock")).unwrap();
        assert_eq!(read(&Processes(Some(vec![]))), [Dead, Unknown]);
    }
}
