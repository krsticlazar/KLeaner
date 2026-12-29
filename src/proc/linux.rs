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
fn stat(dir: &Path) -> io::Result<Option<u64>> {
    let bytes = fs::read(dir.join("stat"))?;
    let end = bytes
        .iter()
        .rposition(|&b| b == b')')
        .ok_or(io::ErrorKind::InvalidData)?;
    let mut fields = std::str::from_utf8(&bytes[end + 1..])
        .map_err(|_| io::ErrorKind::InvalidData)?
        .split_ascii_whitespace();
    if matches!(fields.next(), Some("Z" | "X")) {
        return Ok(None);
    }
    let flags: u64 = fields
        .nth(5)
        .and_then(|s| s.parse().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    if flags & 0x0020_0000 != 0 {
        // PF_KTHREAD
        return Ok(None);
    }
    let ticks = fields
        .nth(12)
        .and_then(|s| s.parse().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok(Some(ticks))
}

fn scan(root: &Path) -> io::Result<Vec<Process>> {
    let mut found = Vec::new();
    let mut saw_self = false;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse() else {
            continue;
        };
        saw_self |= pid == std::process::id();
        let dir = entry.path();
        let Some(start) = stat(&dir)? else { continue };
        let name = String::from_utf8_lossy(&fs::read(dir.join("comm"))?)
            .trim_end()
            .to_ascii_lowercase();
        let ours = entry.metadata()?.uid() == rustix::process::geteuid().as_raw();
        let exe = fs::read_link(dir.join("exe"));
        let cmd = fs::read(dir.join("cmdline"));
        // Another user's exe is normally inaccessible. Still count visible provider names.
        let cmd = cmd.unwrap_or_default();
        if ours && (exe.is_err() || cmd.is_empty() || cmd[0] == 0) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut words = cmd
            .split(|&b| b == 0)
            .map(|a| String::from_utf8_lossy(a).into_owned());
        let args = words.next().filter(|a| !a.is_empty()).into_iter().collect();
        let mut process = Process {
            pid,
            name,
            exe: exe.ok(),
            args,
            start,
        };
        // Only interpret later arguments for providers and script runtimes.
        if process.is_claude()
            || process.is_codex()
            || process.matches(|n| matches!(n, "node" | "nodejs" | "bun"))
        {
            process.args.extend(words);
        }
        if process.is_claude() || process.is_codex() || process.is_desktop_app(Provider::Codex) {
            found.push(process);
        }
    }
    saw_self
        .then_some(found)
        .ok_or(io::ErrorKind::InvalidData.into())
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
        for session in &mut inventory.sessions {
            session.state = RunState::Unknown;
            let file = home.join(LOCKS).join(format!("{}.lock", session.id));
            match store::file_metadata(home, &file) {
                Ok(m) if held.contains(&(m.dev(), m.ino())) => session.state = RunState::Alive,
                Ok(_) if trusted => session.state = RunState::Dead,
                Err(e) if trusted && e.kind() == io::ErrorKind::NotFound => {
                    session.state = RunState::Dead
                }
                _ => {}
            }
        }
    }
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
        let locked = info.lines().any(|line| {
            let mut fields = line.split_ascii_whitespace();
            fields.next() == Some("lock:")
                && fields.nth(1) == Some("FLOCK")
                && fields.next() == Some("ADVISORY")
                && fields.next() == Some("WRITE")
                && fields.next().and_then(|s| s.parse().ok()) == Some(process.pid)
                && fields
                    .next()
                    .and_then(|s| s.rsplit(':').next()?.parse().ok())
                    == Some(m.ino())
                && fields.next() == Some("0")
                && fields.next() == Some("EOF")
        });
        if !locked || !m.is_file() || fs::read_link(entry.path())? != target {
            return Err(io::ErrorKind::InvalidData.into());
        }
        held.insert((m.dev(), m.ino()));
    }
    if stat(dir)? != Some(process.start) {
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
        assert!(scan(root).is_err());
        fs::write(dir.join("stat"), "1 (gone) Z").unwrap();
        assert!(scan(root).unwrap().is_empty());
        fs::write(dir.join("stat"), "1 (bad) S").unwrap();
        assert!(scan(root).is_err());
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
        assert_eq!(read(&Processes(Some(vec![]))), [Dead; 2]);
        fs::create_dir(locks.join("b.lock")).unwrap();
        assert_eq!(read(&Processes(Some(vec![]))), [Dead, Unknown]);
    }
}
