use super::{Outcome, Output, Program, Provider, STOP_GRACE, capture, finish, version};
use std::{
    env,
    ffi::OsStr,
    fs, io,
    mem::offset_of,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    System::{Diagnostics::ToolHelp::*, JobObjects::*, Threading::*},
};

/// Where the providers run.
pub fn neutral_folder() -> PathBuf {
    // Not the temp folder: it is inside the home folder, which can itself be a project.
    env::var_os("SystemRoot").map_or_else(env::temp_dir, PathBuf::from)
}

/// Finds the provider's program on `PATH` and asks for its version, in the neutral `folder`.
pub fn find(provider: Provider, folder: &Path) -> io::Result<Program> {
    let search = env::var_os("PATH").unwrap_or_default();
    let path = resolve(provider, &search, &[&env::current_dir()?, folder])?;
    let version = version(provider, &path, folder);
    Ok(Program { path, version })
}

/// The first install on `PATH`, outside the `excluded` folders. Relative entries are ignored.
fn resolve(provider: Provider, search: &OsStr, excluded: &[&Path]) -> io::Result<PathBuf> {
    let excluded: Vec<_> = excluded
        .iter()
        .map(fs::canonicalize)
        .collect::<io::Result<_>>()?;
    let dirs = env::split_paths(search).filter(|dir| {
        dir.is_absolute() && fs::canonicalize(dir).is_ok_and(|dir| !excluded.contains(&dir))
    });
    for dir in dirs {
        // npm puts a `.cmd` on PATH, which needs a shell, so the program behind it is run instead.
        // shortcut: npm's x64 layouts only, extend it when another layout is in use.
        let (name, behind) = match provider {
            Provider::Claude => (
                "claude",
                r"node_modules\@anthropic-ai\claude-code\bin\claude.exe",
            ),
            Provider::Codex => (
                "codex",
                r"node_modules\@openai\codex\node_modules\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\bin\codex.exe",
            ),
        };
        let program = dir.join(format!("{name}.exe"));
        if program.is_file() {
            return Ok(program);
        }
        let shim = dir.join(format!("{name}.cmd"));
        if shim.is_file() {
            let native = dir.join(behind);
            // Do not fall through to a later install than the one the user's terminal runs.
            return if native.is_file() {
                Ok(native)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no {name}.exe behind {}", shim.display()),
                ))
            };
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "program not found on PATH",
    ))
}

/// Runs `program`, an absolute path to an `.exe`, in `folder`. At most `limit` bytes of each
/// output stream are kept.
pub fn run(
    program: &Path,
    args: &[impl AsRef<OsStr>],
    folder: &Path,
    timeout: Duration,
    limit: usize,
) -> Output {
    let (mut child, job) = match start(program, args, folder) {
        Ok(started) => started,
        Err(error) => {
            return Output {
                outcome: Outcome::NotStarted(error),
                stdout: Vec::new(),
                stderr: Vec::new(),
                truncated: false,
            };
        }
    };
    let stdout = capture(child.stdout.take(), limit);
    let stderr = capture(child.stderr.take(), limit);

    let millis = timeout.as_millis().min(u128::from(INFINITE - 1)) as u32;
    let exited = unsafe { WaitForSingleObject(child.as_raw_handle(), millis) } == WAIT_OBJECT_0;
    // Also after a normal exit, so that no helper process keeps working.
    let stopped = stop(&job);
    let status = (exited && stopped)
        .then(|| child.wait().ok()?.code())
        .flatten();

    let deadline = Instant::now() + STOP_GRACE;
    let (stdout, cut_out) = finish(stdout, deadline);
    let (stderr, cut_err) = finish(stderr, deadline);
    Output {
        outcome: status.map_or(Outcome::TimedOut, Outcome::Exited),
        stdout,
        stderr,
        truncated: cut_out || cut_err,
    }
}

/// Starts the program inside a job that kills its whole tree when it is closed.
fn start(
    program: &Path,
    args: &[impl AsRef<OsStr>],
    folder: &Path,
) -> io::Result<(Child, OwnedHandle)> {
    // A script would make Windows start a shell.
    let exe = program
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !program.is_absolute() || !folder.is_absolute() || !exe {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the program must be an .exe, and it and the folder absolute paths",
        ));
    }
    let job = job()?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(folder)
        // Else `claude purge` sends telemetry, and Claude Code can replace itself while it runs.
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Suspended, so that it cannot start a child before it is in the job.
        .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
        .spawn()?;
    let confined =
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            resume(child.id())
        };
    if let Err(error) = confined {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok((child, job))
}

fn job() -> io::Result<OwnedHandle> {
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let set = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    };
    if set == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// Resumes the only thread of a process that was created suspended.
fn resume(pid: u32) -> io::Result<()> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        if entry.th32OwnerProcessID == pid {
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                return Err(io::Error::last_os_error());
            }
            let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    Err(io::Error::other("the new process has no thread"))
}

/// Kills every process in the job. `false` if that could not be confirmed.
fn stop(job: &OwnedHandle) -> bool {
    // shortcut: misses a process that starts or ends right now, use a completion port if it matters.
    let processes = processes(job);
    if unsafe { TerminateJobObject(job.as_raw_handle(), 1) } == 0 {
        return false;
    }
    let deadline = Instant::now() + STOP_GRACE;
    loop {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let queried = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut accounting).cast(),
                size_of_val(&accounting) as u32,
                std::ptr::null_mut(),
            )
        };
        if queried != 0 && accounting.ActiveProcesses == 0 {
            // A process is no longer counted a little before it has closed its files.
            return processes.iter().all(|process| {
                let left = deadline.saturating_duration_since(Instant::now());
                let left = left.as_millis() as u32;
                unsafe { WaitForSingleObject(process.as_raw_handle(), left) == WAIT_OBJECT_0 }
            });
        }
        if queried == 0 || Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// The processes in the job that can be opened.
fn processes(job: &OwnedHandle) -> Vec<OwnedHandle> {
    // shortcut: about 1000 processes, the rest is killed but not waited for.
    let mut buffer = [0usize; 1024];
    unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicProcessIdList,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            std::ptr::null_mut(),
        )
    };
    let list = buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
    let count = unsafe { (*list).NumberOfProcessIdsInList } as usize;
    let first = offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
    let open = |&pid: &usize| {
        let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        let process = unsafe { OpenProcess(access, 0, pid as u32) };
        if process.is_null() {
            return None;
        }
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        // The PID can already belong to another program.
        let mut inside = 0;
        unsafe { IsProcessInJob(process.as_raw_handle(), job.as_raw_handle(), &mut inside) };
        (inside != 0).then_some(process)
    };
    buffer[first..]
        .iter()
        .take(count)
        .filter_map(open)
        .collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::run::{
        VERSION_TIMEOUT,
        tests::{FAKE, build},
    };

    #[test]
    fn stop_waits_for_open_handles() {
        let temp = tempfile::tempdir().unwrap();
        let fake = build(temp.path(), FAKE);
        let folder = temp.path().join("work");
        fs::create_dir(&folder).unwrap();
        // After `stop` a child has ended completely, so it holds no file open.
        let (mut hang, job) = start(&fake, &["hang"], &folder).unwrap();
        while !folder.join("started").exists() {
            assert!(hang.try_wait().unwrap().is_none(), "no child started");
            thread::sleep(Duration::from_millis(10));
        }
        let pid = fs::read_to_string(folder.join("started")).unwrap();
        let child = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid.parse().unwrap()) };
        assert!(!child.is_null());
        let child = unsafe { OwnedHandle::from_raw_handle(child) };
        assert!(stop(&job));
        let ended = unsafe { WaitForSingleObject(child.as_raw_handle(), 0) };
        assert_eq!(ended, WAIT_OBJECT_0);
        hang.wait().unwrap();
    }

    #[test]
    fn programs_come_only_from_other_folders_on_path() {
        let temp = tempfile::tempdir().unwrap();
        let [work, npm, bin] = ["work", "npm", "bin"].map(|name| {
            let folder = temp.path().join(name);
            fs::create_dir(&folder).unwrap();
            folder
        });
        for folder in [&work, &bin] {
            fs::write(folder.join("claude.exe"), "").unwrap();
            fs::write(folder.join("codex.exe"), "").unwrap();
        }
        fs::write(npm.join("codex.cmd"), "").unwrap();
        let find =
            |provider, dirs: &[&Path]| resolve(provider, &env::join_paths(dirs).unwrap(), &[&work]);
        // The tests run in the package folder, so `src` is a relative entry that exists.
        let unsafe_dirs = [Path::new("."), Path::new(""), Path::new("src"), &work];
        for provider in [Provider::Claude, Provider::Codex] {
            let error = find(provider, &unsafe_dirs).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
        }
        assert_eq!(
            find(Provider::Claude, &[&work, &npm, &bin]).unwrap(),
            bin.join("claude.exe")
        );
        // A shim without its program is not replaced by a later install.
        assert!(find(Provider::Codex, &[&npm, &bin]).is_err());
        let native = npm
            .join("node_modules/@openai/codex/node_modules/@openai/codex-win32-x64")
            .join("vendor/x86_64-pc-windows-msvc/bin");
        fs::create_dir_all(&native).unwrap();
        fs::write(native.join("codex.exe"), "").unwrap();
        assert_eq!(
            find(Provider::Codex, &[&npm, &bin]).unwrap(),
            native.join("codex.exe")
        );

        // The same rule for npm's `claude.cmd`.
        fs::write(npm.join("claude.cmd"), "").unwrap();
        let error = find(Provider::Claude, &[&npm, &bin]).unwrap_err();
        assert!(error.to_string().contains("claude.cmd"), "{error}");
        let native = npm.join("node_modules/@anthropic-ai/claude-code/bin");
        fs::create_dir_all(&native).unwrap();
        // npm's package holds a text file there until its install script has run.
        let placeholder = native.join("claude.exe");
        fs::write(&placeholder, "echo \"Error: not installed.\" >&2\nexit 1\n").unwrap();
        assert_eq!(find(Provider::Claude, &[&npm, &bin]).unwrap(), placeholder);
        let output = run(&placeholder, &["--version"], &work, VERSION_TIMEOUT, 100);
        assert!(
            matches!(output.outcome, Outcome::NotStarted(_)),
            "{output:?}"
        );
        assert_eq!(version(Provider::Claude, &placeholder, &work), None);
        // A `claude.exe` in the same folder comes before the shim.
        fs::write(npm.join("claude.exe"), "").unwrap();
        assert_eq!(
            find(Provider::Claude, &[&npm, &bin]).unwrap(),
            npm.join("claude.exe")
        );
    }
}
