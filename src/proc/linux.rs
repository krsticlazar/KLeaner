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

// Field 2 can contain spaces, ')' and non-UTF8 bytes. Field 22 is procStart.
fn stat(dir: &Path) -> io::Result<Option<(u32, u64)>> {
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
    if matches!(fields.first(), Some(&"Z" | &"X")) {
        // A dead leader can still have live threads holding session files.
        return if number(20)? == 1 {
            Ok(None)
        } else {
            Err(io::ErrorKind::InvalidData.into())
        };
    }
    if number(9)? & 0x0020_0000 != 0 {
        // PF_KTHREAD
        return Ok(None);
    }
    let parent = u32::try_from(number(4)?).map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(Some((parent, number(22)?)))
}

fn inspect(dir: &Path, pid: u32) -> io::Result<Option<(u32, Process)>> {
    let Some((parent, start)) = stat(dir)? else {
        return Ok(None);
    };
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
    Ok(
        (process.is_claude() || process.is_codex() || process.is_desktop_app(Provider::Codex))
            .then_some((parent, process)),
    )
}

fn candidate(dir: &Path, pid: u32) -> io::Result<Option<(u32, Process)>> {
    // During exit cmdline can already be empty while the leader still
    // looks live. Retry this PID, keeping the rest of the observations.
    // A persistent error must invalidate the scan, never drop the PID.
    let mut delays = [1, 2, 4, 8, 16].into_iter();
    loop {
        match inspect(dir, pid) {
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

fn flock_inodes(root: &Path) -> io::Result<HashSet<u64>> {
    let mut inodes = HashSet::new();
    for line in fs::read_to_string(root.join("locks"))?.lines() {
        let mut fields = line.split_ascii_whitespace();
        let invalid = io::ErrorKind::InvalidData;
        fields
            .next()
            .and_then(|id| id.strip_suffix(':')?.parse::<u64>().ok())
            .ok_or(invalid)?;
        let mut kind = fields.next().ok_or(invalid)?;
        if kind == "->" {
            kind = fields.next().ok_or(invalid)?;
        }
        if kind == "FLOCK" {
            // btrfs may report a different device here. The fd check
            // independently compares the actual device and inode.
            let inode = fields
                .nth(3)
                .and_then(|s| s.rsplit_once(':')?.1.parse().ok())
                .ok_or(invalid)?;
            inodes.insert(inode);
        }
    }
    Ok(inodes)
}

impl Processes {
    pub fn read() -> Self {
        Self(scan(Path::new("/proc")).ok())
    }

    pub fn set_codex_states(&self, home: Option<&Path>, inventory: &mut Inventory) {
        self.codex_states(Path::new("/proc"), home, inventory);
    }

    fn codex_states(&self, root: &Path, home: Option<&Path>, inventory: &mut Inventory) {
        let Some(home) = home else {
            for session in &mut inventory.sessions {
                session.state = RunState::Unknown;
            }
            return;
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
        // /proc/locks resumes by position across chunks. Removing an earlier
        // row can hide a continuously held lock, even across repeated reads.
        // Use it only to corroborate a writer. An existing lock file without
        // matching evidence stays unknown, including stale files.
        let flocks = flock_inodes(root);
        for session in &mut inventory.sessions {
            session.state = RunState::Unknown;
            let Ok(inodes) = &flocks else { continue };
            let file = home.join(LOCKS).join(format!("{}.lock", session.id));
            match store::file_metadata(home, &file) {
                Ok(m) if inodes.contains(&m.ino()) && held.contains(&(m.dev(), m.ino())) => {
                    session.state = RunState::Alive
                }
                Err(e) if trusted && e.kind() == io::ErrorKind::NotFound => {
                    session.state = RunState::Dead
                }
                _ => {}
            }
        }
    }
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
            "1 (gone) Z 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 2",
        )
        .unwrap();
        assert!(scan(root).is_err());
        fs::write(
            dir.join("stat"),
            "1 (gone) Z 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 1",
        )
        .unwrap();
        assert!(scan(root).unwrap().is_empty());
        fs::write(dir.join("stat"), "1 (bad) S").unwrap();
        assert!(scan(root).is_err());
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
        // Exercise the real parser, but never rely on a negative read.
        // Every individual inventory must block, including under churn.
        let mut inventory = Inventory {
            sessions: vec![Session::new("a".into())],
            ..Inventory::default()
        };
        let mut observed = false;
        for _ in 0..32 {
            observed |= flock_inodes(Path::new("/proc")).unwrap().contains(&inode);
            processes.set_codex_states(Some(home), &mut inventory);
            assert_eq!(inventory.sessions[0].state, RunState::Unknown);
            if observed {
                break;
            }
        }
        assert!(observed);

        // Force a missed entry while the real file is still locked.
        let root = home.join("proc");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("locks"), "").unwrap();
        processes.codex_states(&root, Some(home), &mut inventory);
        assert_eq!(inventory.sessions[0].state, RunState::Unknown);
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
            p.codex_states(&root, Some(&home), &mut inv);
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
        assert_eq!(read(&p), [Unknown; 2]);
        let empty = Processes(Some(vec![]));
        assert_eq!(read(&empty), [Unknown; 2]);
        fs::write(root.join("locks"), "1: FLOCK").unwrap();
        assert_eq!(read(&empty), [Unknown; 2]);
        fs::write(
            root.join("locks"),
            format!(
                "1: FLOCK ADVISORY READ 55 ff:ff:{} 0 EOF",
                fs::metadata(&path).unwrap().ino()
            ),
        )
        .unwrap();
        assert_eq!(read(&empty), [Unknown, Dead]);
        fs::write(root.join("locks"), "").unwrap();
        assert_eq!(read(&p), [Unknown, Dead]);
        assert_eq!(read(&empty), [Unknown, Dead]);
        fs::write(
            root.join("locks"),
            format!(
                "1: FLOCK ADVISORY WRITE {} ff:ff:{} 0 EOF",
                std::process::id(),
                fs::metadata(&path).unwrap().ino()
            ),
        )
        .unwrap();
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
        assert_eq!(read(&empty), [Unknown, Dead]);
        fs::remove_file(&path).unwrap();
        assert_eq!(read(&empty), [Dead; 2]);
        fs::create_dir(locks.join("b.lock")).unwrap();
        assert_eq!(read(&Processes(Some(vec![]))), [Dead, Unknown]);
    }
}
