use super::{LOCKS, LiveRecord, Process, Processes, Provider, store};
use std::{
    io::{self, Read},
    path::Path,
};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

impl Process {
    /// Older versions of Claude Code run in Node.js. If in doubt, the answer is yes.
    pub(super) fn is_claude(&self) -> bool {
        self.name.starts_with("claude")
            || matches!(self.name.as_str(), "node" | "bun")
                && (self.args.is_empty()
                    || self
                        .args
                        .iter()
                        .any(|a| a.to_lowercase().contains("claude")))
    }

    /// Not the desktop app's helpers, such as a sandbox service that runs all the time.
    pub(super) fn is_codex(&self) -> bool {
        self.name == "codex"
            || self.name.starts_with("codex-x86_64")
            || self.name.starts_with("codex-aarch64")
    }

    /// `app-server` and similar. A server can hold sessions of other windows.
    pub(super) fn is_server(&self) -> bool {
        self.args.is_empty() || self.args.iter().any(|arg| arg.contains("-server"))
    }

    /// The command line programs have the same names, so the folder decides.
    pub(super) fn is_desktop_app(&self, provider: Provider) -> bool {
        let exe = self.exe.as_ref().map(|exe| exe.to_string_lossy());
        let exe = exe.unwrap_or_default().to_lowercase().replace('/', "\\");
        match provider {
            Provider::Claude => {
                self.name == "claude"
                    && (exe.contains("\\windowsapps\\claude_")
                        || exe.contains("\\anthropicclaude\\"))
            }
            // The app also starts `app\resources\codex.exe`, which can outlive it.
            Provider::Codex => {
                self.name == "chatgpt"
                    || self.name == "codex"
                        && exe.contains("\\windowsapps\\openai.")
                        && exe.ends_with("\\app\\codex.exe")
            }
        }
    }
}

impl Processes {
    pub fn read() -> Self {
        let Ok(mut system) = System::new() else {
            return Self(None);
        };
        let basic = ProcessRefreshKind::nothing().without_tasks();
        if system.refresh_processes_specifics(ProcessesToUpdate::All, true, basic) == 0 {
            return Self(None);
        }
        let name = |process: &sysinfo::Process| {
            let name = process.name().to_string_lossy().to_lowercase();
            name.strip_suffix(".exe").unwrap_or(&name).to_owned()
        };
        let candidates: Vec<_> = system
            .processes()
            .values()
            .filter(|process| {
                let name = name(process);
                ["claude", "codex", "chatgpt"]
                    .iter()
                    .any(|p| name.starts_with(p))
                    || matches!(name.as_str(), "node" | "bun")
            })
            .map(sysinfo::Process::pid)
            .collect();
        // Command lines are read only for these processes.
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&candidates),
            false,
            basic
                .with_cmd(UpdateKind::Always)
                .with_exe(UpdateKind::Always),
        );
        let processes = candidates.iter().filter_map(|&pid| system.process(pid));
        Self(Some(
            processes
                .map(|process| Process {
                    pid: process.pid().as_u32(),
                    name: name(process),
                    exe: process.exe().map(Path::to_path_buf),
                    args: process
                        .cmd()
                        .iter()
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect(),
                    start: process.start_time(),
                })
                .collect(),
        ))
    }
}

/// Whether a Codex process holds the session's writer lock, or `None` if that is unclear. Taking
/// the lock to find out could make Codex fail, but Windows also refuses to read a locked file.
pub(super) fn is_locked(home: &Path, id: &str) -> Option<bool> {
    const ERROR_LOCK_VIOLATION: i32 = 33;
    let path = home.join(LOCKS).join(format!("{id}.lock"));
    match store::open(home, &path).and_then(|mut file| file.read(&mut [0])) {
        Ok(_) => cfg!(windows).then_some(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(false),
        Err(error) if cfg!(windows) && error.raw_os_error() == Some(ERROR_LOCK_VIOLATION) => {
            Some(true)
        }
        Err(_) => None,
    }
}

impl LiveRecord {
    /// After a crash the record stays, and Windows can give its process ID to another program.
    pub(super) fn is_of(&self, process: &Process) -> bool {
        if self.pid != process.pid || process.start == 0 {
            return false;
        }
        let file_time = self.proc_start.as_ref().and_then(|time| time.parse().ok());
        let start = file_time.and_then(|time: u64| {
            const UNIX_EPOCH: u64 = 116_444_736_000_000_000;
            Some(time.checked_sub(UNIX_EPOCH)? / 10_000_000)
        });
        match (start, self.started_at) {
            (Some(start), _) => start.abs_diff(process.start) <= 2,
            // The process that wrote the record is older than the record.
            (None, Some(written)) => process.start <= written / 1000 + 2,
            (None, None) => false,
        }
    }
}
