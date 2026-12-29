use super::{Outcome, Output, Program, Provider, STOP_GRACE, capture, finish, version};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::process::{
    self, Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, WaitOptions, pidfd_open,
    pidfd_send_signal, waitid,
};
use std::{
    env,
    ffi::{CString, OsStr, OsString, c_char},
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub fn neutral_folder() -> PathBuf {
    PathBuf::from("/")
}

pub fn find(provider: Provider, folder: &Path) -> io::Result<Program> {
    let search = env::var_os("PATH").unwrap_or_default();
    let home = env::var_os("HOME").map(PathBuf::from);
    // Absolute search paths remain valid even when launched from an install directory.
    let path = resolve(provider, search_dirs(&search, home.as_deref()), &[folder])?;
    let version = version(provider, &path, folder);
    Ok(Program { path, version })
}

fn search_dirs(search: &OsStr, home: Option<&Path>) -> impl Iterator<Item = PathBuf> {
    let extra = home
        .into_iter()
        .flat_map(|home| [home.join(".local/bin"), home.join("bin")])
        .chain([PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")]);
    env::split_paths(search).chain(extra)
}

fn resolve(
    provider: Provider,
    dirs: impl Iterator<Item = PathBuf>,
    excluded: &[&Path],
) -> io::Result<PathBuf> {
    let excluded = excluded
        .iter()
        .map(fs::canonicalize)
        .collect::<io::Result<Vec<_>>>()?;
    let name = match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
    };
    // Ignore unusable search directories only until we encounter an install.
    let skip = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::NotADirectory
                | io::ErrorKind::PermissionDenied
        )
    };
    for dir in dirs.filter(|dir| dir.is_absolute()) {
        let dir = match fs::canonicalize(dir) {
            Ok(dir) if excluded.contains(&dir) => continue,
            Ok(dir) => dir,
            Err(e) if skip(&e) => continue,
            Err(e) => return Err(e),
        };
        let program = dir.join(name);
        match program.symlink_metadata() {
            Err(e) if skip(&e) => continue,
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        // A broken shim or an unsupported first install must not select another install.
        let target = program.canonicalize()?;
        let path = if provider == Provider::Codex && target.ends_with("@openai/codex/bin/codex.js")
        {
            if !target.is_file() || target.metadata()?.permissions().mode() & 0o111 == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("invalid shim at {}", program.display()),
                ));
            }
            let package = target.parent().unwrap().parent().unwrap();
            let native = package.join(
                "node_modules/@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex",
            );
            native.canonicalize().map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("no native codex behind {}: {e}", program.display()),
                )
            })?
        } else {
            target
        };
        if excluded.iter().any(|dir| path.parent() == Some(dir)) {
            return Err(io::Error::other("program points into an excluded folder"));
        }
        native_program(&path)?;
        return Ok(path);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "program not found on PATH or in standard folders",
    ))
}

fn native_program(path: &Path) -> io::Result<fs::File> {
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no executable at {}", path.display()),
        ));
    }
    let mut file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    let mut magic = [0; 4];
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o111 == 0
        || file.read(&mut magic)? != 4
        || magic != *b"\x7fELF"
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected a native executable at {}", path.display()),
        ));
    }
    Ok(file)
}

// Subreaping is process-wide. Give each run a private copy of KLeaner so its only
// children are the provider and orphans from that tree, even during concurrent runs.
// A socket on stdin keeps the request separate from the app's command line.
const SUPERVISOR: &str = "kleaner-provider-supervisor";

#[derive(serde::Serialize, serde::Deserialize)]
struct Request {
    program: Vec<u8>,
    args: Vec<Vec<u8>>,
    timeout: Duration,
    limit: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Report {
    code: Option<i32>,
    stopped: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
}

impl Report {
    fn outcome(&self) -> Outcome {
        match (self.code, self.stopped) {
            (Some(code), true) => Outcome::Exited(code),
            _ => Outcome::TimedOut,
        }
    }
}

type Reply = Result<Report, String>;

// Serialize the check and the launch, including version probes and dry runs.
// A lost supervisor can have left a provider running after a job returned.
static UNCERTAIN: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

fn can_resume(uncertain: &mut bool, read: impl FnOnce() -> crate::proc::Processes) -> bool {
    if *uncertain {
        let list = read();
        *uncertain = !list.readable()
            || [Provider::Claude, Provider::Codex]
                .into_iter()
                .any(|p| !list.running(p).is_empty());
    }
    !*uncertain
}

pub fn run(
    program: &Path,
    args: &[impl AsRef<OsStr>],
    folder: &Path,
    timeout: Duration,
    limit: usize,
) -> Output {
    let mut uncertain = UNCERTAIN.lock().expect("provider guard");
    if !can_resume(&mut uncertain, crate::proc::Processes::read) {
        return Output {
            outcome: Outcome::NotStarted(io::Error::other(
                "a previous command ended in an unknown state. Close all provider programs first",
            )),
            stdout: vec![],
            stderr: vec![],
            truncated: false,
        };
    }
    launch_guarded(program, args, folder, timeout, limit, &mut uncertain)
}

#[cfg(test)]
pub(super) fn launch(
    program: &Path,
    args: &[impl AsRef<OsStr>],
    folder: &Path,
    timeout: Duration,
    limit: usize,
) -> Output {
    launch_guarded(program, args, folder, timeout, limit, &mut false)
}

fn launch_guarded(
    program: &Path,
    args: &[impl AsRef<OsStr>],
    folder: &Path,
    timeout: Duration,
    limit: usize,
    uncertain: &mut bool,
) -> Output {
    let start = || -> io::Result<_> {
        if !program.is_absolute() || !folder.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected absolute paths",
            ));
        }
        let (socket, peer) = UnixStream::pair()?;
        let mut command = Command::new("/proc/self/exe");
        command
            // A terminal interrupt must leave the supervisor alive to clean up.
            .process_group(0)
            .arg0(SUPERVISOR)
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("DISABLE_AUTOUPDATER", "1")
            .current_dir(folder)
            .stdin(OwnedFd::from(peer))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(test)]
        command.args(["--exact", "run::linux::supervisor_test_entry"]);
        Ok((socket, command.spawn()?))
    };
    let empty = |outcome| Output {
        outcome,
        stdout: vec![],
        stderr: vec![],
        truncated: false,
    };
    let (mut socket, mut supervisor) = match start() {
        Ok(pair) => pair,
        Err(e) => return empty(Outcome::NotStarted(e)),
    };
    let request = Request {
        program: program.as_os_str().as_bytes().to_vec(),
        args: args
            .iter()
            .map(|arg| arg.as_ref().as_bytes().to_vec())
            .collect(),
        timeout,
        limit,
    };
    let mut exchange = || -> io::Result<Reply> {
        socket.write_all(&serde_json::to_vec(&request)?)?;
        socket.shutdown(Shutdown::Write)?;
        let mut bytes = Vec::new();
        socket.read_to_end(&mut bytes)?;
        Ok(serde_json::from_slice(&bytes)?)
    };
    // Once the request might reach the supervisor, require a definite reply.
    *uncertain = true;
    let reply = exchange();
    drop(socket);
    if !supervisor.wait().is_ok_and(|status| status.success()) {
        return empty(Outcome::TimedOut);
    }
    match reply {
        Ok(Ok(report)) => {
            let outcome = report.outcome();
            // A stopped version probe cannot have changed session data.
            // A timed-out mutating command can, even after its tree exits.
            let version = args.len() == 1 && args[0].as_ref() == OsStr::new("--version");
            *uncertain = matches!(outcome, Outcome::TimedOut) && !(version && report.stopped);
            Output {
                outcome,
                stdout: report.stdout,
                stderr: report.stderr,
                truncated: report.truncated,
            }
        }
        Ok(Err(error)) => {
            *uncertain = false;
            empty(Outcome::NotStarted(io::Error::other(error)))
        }
        Err(_) => empty(Outcome::TimedOut),
    }
}

pub fn supervisor_entry() {
    if env::args_os().next().as_deref() != Some(OsStr::new(SUPERVISOR)) {
        return;
    }
    std::process::exit(i32::from(serve().is_err()));
}

#[cfg(test)]
#[test]
fn supervisor_test_entry() {
    supervisor_entry();
}

fn serve() -> io::Result<()> {
    // Only accept requests from another copy of this executable.
    let parent = process::getppid().ok_or(io::ErrorKind::PermissionDenied)?;
    let caller = fs::metadata(format!("/proc/{}/exe", parent.as_raw_nonzero()))?;
    let this = fs::metadata("/proc/self/exe")?;
    if (caller.dev(), caller.ino()) != (this.dev(), this.ino()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    socket.peer_addr()?;
    let mut bytes = Vec::new();
    socket.read_to_end(&mut bytes)?;
    let request = serde_json::from_slice(&bytes)?;
    let reply = supervise(request, &socket).map_err(|error| error.to_string());
    socket.write_all(&serde_json::to_vec(&reply)?)
}

// Linux __WALL also waits for clone children with nonstandard exit signals.
const ALL_CHILDREN: u32 = 0x4000_0000;
const POLL: Duration = Duration::from_millis(10);

// Shutdown::Write after the request gives EOF and POLLRDHUP. Only a full
// disconnect (POLLHUP) or an error should abort the run.
fn connected(socket: &UnixStream, duration: Duration) -> bool {
    let mut fds = [PollFd::new(socket, PollFlags::HUP)];
    let timeout = duration.try_into().unwrap();
    matches!(
        poll(&mut fds, Some(&timeout)),
        Ok(0) | Err(rustix::io::Errno::INTR)
    )
}

fn supervise(request: Request, socket: &UnixStream) -> io::Result<Report> {
    let program = PathBuf::from(OsString::from_vec(request.program));
    if !program.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let executable = native_program(&program)?;
    process::set_child_subreaper(Some(Pid::INIT))?;
    // Fail before starting on kernels without pidfds, P_PIDFD or the children list.
    let me = pidfd_open(process::getpid(), PidfdFlags::empty())?;
    if !matches!(
        waitid(
            WaitId::PidFd(me.as_fd()),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG
        ),
        Err(rustix::io::Errno::CHILD)
    ) {
        return Err(io::Error::other("cannot verify child process handles"));
    }
    fs::read_to_string("/proc/thread-self/children")?;
    if !connected(socket, Duration::ZERO) {
        return Err(io::ErrorKind::BrokenPipe.into());
    }
    let mut child = start(program, executable, request.args)?;
    let stdout = capture(child.stdout.take(), request.limit);
    let stderr = capture(child.stderr.take(), request.limit);
    let start = Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if start.elapsed() < request.timeout && connected(socket, POLL) => continue,
            _ => break None,
        }
    };
    let stopped = stop();
    let deadline = Instant::now() + STOP_GRACE;
    let (stdout, cut_out) = finish(stdout, deadline);
    let (stderr, cut_err) = finish(stderr, deadline);
    Ok(Report {
        code,
        stopped,
        stdout,
        stderr,
        truncated: cut_out || cut_err,
    })
}

// Pin the checked file and use execv directly. Command's execvp can retry a
// malformed executable through /bin/sh on ENOEXEC.
fn start(program: PathBuf, file: fs::File, args: Vec<Vec<u8>>) -> io::Result<std::process::Child> {
    unsafe extern "C" {
        fn execv(path: *const c_char, argv: *const *const c_char) -> i32;
    }
    let path = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    let strings = std::iter::once(program.as_os_str().as_bytes().to_vec())
        .chain(args)
        .map(CString::new)
        .collect::<Result<Vec<_>, _>>()?;
    let supervisor = process::getpid();
    let mut argv = vec![0usize; strings.len() + 1];
    let mut command = Command::new(program);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: only async-signal-safe calls after fork. The file stays open through
    // spawn. The closure owns the strings and preallocated, null-terminated argv.
    unsafe {
        command.pre_exec(move || {
            // PR_SET_PDEATHSIG covers only the direct child. Recheck the parent
            // in case the supervisor died between fork and prctl.
            process::set_parent_process_death_signal(Some(Signal::KILL))?;
            if process::getppid() != Some(supervisor) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            process::setsid()?;
            for (slot, arg) in argv.iter_mut().zip(&strings) {
                *slot = arg.as_ptr() as usize;
            }
            execv(path.as_ptr(), argv.as_ptr().cast());
            Err(io::Error::last_os_error())
        });
    }
    command.spawn()
}

// Kill direct children, reap them, then repeat for newly adopted descendants.
// Only ECHILD proves completion. An empty /proc snapshot can miss a concurrent exit.
fn stop() -> bool {
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        match process::wait(WaitOptions::NOHANG | WaitOptions::from_bits_retain(ALL_CHILDREN)) {
            Err(rustix::io::Errno::CHILD) => return true,
            Ok(Some(_)) | Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return false,
            Ok(None) => {}
        }
        // A subreaper can adopt orphans on a different thread from the spawning one.
        let Ok(tasks) = fs::read_dir("/proc/self/task") else {
            return false;
        };
        for task in tasks.flatten() {
            let Ok(children) = fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for pid in children
                .split_whitespace()
                .filter_map(|s| Pid::from_raw(s.parse().ok()?))
            {
                let Ok(fd) = pidfd_open(pid, PidfdFlags::empty()) else {
                    continue;
                };
                // Recheck parentage on the handle itself before signalling.
                let flags = WaitIdOptions::EXITED
                    | WaitIdOptions::NOHANG
                    | WaitIdOptions::NOWAIT
                    | WaitIdOptions::from_bits_retain(ALL_CHILDREN);
                if matches!(waitid(WaitId::PidFd(fd.as_fd()), flags), Ok(None)) {
                    let _ = pidfd_send_signal(fd, Signal::KILL);
                }
            }
        }
        thread::sleep(POLL);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn unknown_requires_a_fresh_clear_list() {
        use crate::proc::tests::{claude_terminal, none};
        let mut unknown = true;
        assert!(!can_resume(&mut unknown, claude_terminal));
        assert!(!can_resume(&mut unknown, claude_terminal));
        assert!(can_resume(&mut unknown, none));
        assert!(!unknown);
    }

    #[test]
    fn absolute_install_directory_can_be_the_current_directory() {
        if env::args().next().as_deref() == Some("lookup") {
            let bin = env::current_dir().unwrap();
            let program = find(Provider::Claude, &neutral_folder()).unwrap();
            assert_eq!(program.path, bin.join("claude"));
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::copy("/bin/true", bin.join("claude")).unwrap();
        let status = Command::new(env::current_exe().unwrap())
            .arg0("lookup")
            .args([
                "--exact",
                "run::linux::tests::absolute_install_directory_can_be_the_current_directory",
            ])
            .current_dir(&bin)
            .env("HOME", home.path())
            .env("PATH", &bin)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn programs_come_only_from_other_folders_on_path() {
        let temp = tempfile::tempdir().unwrap();
        let [work, npm, bin] = ["work", "npm", "bin"].map(|name| {
            let folder = temp.path().join(name);
            fs::create_dir(&folder).unwrap();
            folder
        });
        let alias = temp.path().join("alias");
        symlink(&work, &alias).unwrap();
        for folder in [&work, &bin] {
            for name in ["claude", "codex"] {
                fs::copy("/bin/true", folder.join(name)).unwrap();
            }
        }
        let find =
            |provider, dirs: &[&Path]| resolve(provider, dirs.iter().map(PathBuf::from), &[&work]);
        for provider in [Provider::Claude, Provider::Codex] {
            let unsafe_dirs = [
                Path::new("."),
                Path::new(""),
                Path::new("src"),
                &work,
                &alias,
            ];
            assert_eq!(
                find(provider, &unsafe_dirs).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
        assert_eq!(
            find(Provider::Claude, &[&work, &npm, &bin]).unwrap(),
            bin.join("claude")
        );
        let denied = temp.path().join("denied");
        fs::create_dir(&denied).unwrap();
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
        let result = find(Provider::Claude, &[&bin.join("codex"), &denied, &bin]);
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(result.unwrap(), bin.join("claude"));

        let local = temp.path().join(".local/bin");
        fs::create_dir_all(&local).unwrap();
        fs::copy("/bin/true", local.join("claude")).unwrap();
        let desktop = |path: &OsStr| {
            resolve(
                Provider::Claude,
                search_dirs(path, Some(temp.path())),
                &[&work],
            )
            .unwrap()
        };
        assert_eq!(desktop(OsStr::new("")), local.join("claude"));
        assert_eq!(desktop(bin.as_os_str()), bin.join("claude"));

        let package = npm.join("lib/node_modules/@openai/codex");
        fs::create_dir_all(package.join("bin")).unwrap();
        let shim = package.join("bin/codex.js");
        symlink(&shim, npm.join("codex")).unwrap();
        let codex = || find(Provider::Codex, &[&npm, &bin]);
        assert!(codex().is_err());
        fs::write(&shim, "#!/usr/bin/env node\n").unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(codex().is_err());
        let native = package.join(
            "node_modules/@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex",
        );
        fs::create_dir_all(native.parent().unwrap()).unwrap();
        fs::copy("/bin/true", &native).unwrap();
        assert_eq!(codex().unwrap(), native);

        // Claude's versioned executable is usually reached through a symlink.
        let claude = || find(Provider::Claude, &[&npm, &bin]);
        let target = npm.join("2.1.355");
        symlink(&target, npm.join("claude")).unwrap();
        fs::write(&target, "#!/bin/sh\ntouch planted-ran\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(claude().is_err());
        assert_eq!(version(Provider::Claude, &target, &work), None);
        assert!(!work.join("planted-ran").exists());
        fs::write(&target, b"\x7fELF\ntouch planted-ran\n").unwrap();
        let output = run(&target, &["--version"], &work, Duration::from_secs(5), 100);
        assert!(
            matches!(output.outcome, Outcome::NotStarted(_)),
            "{output:?}"
        );
        assert!(!work.join("planted-ran").exists());
        fs::copy("/bin/true", &target).unwrap();
        assert_eq!(claude().unwrap(), target);
        fs::remove_file(&target).unwrap();
        symlink(work.join("claude"), &target).unwrap();
        assert!(claude().is_err());
    }

    #[test]
    fn timed_out_version_probe_with_confirmed_cleanup_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let program = super::super::tests::build(
            dir.path(),
            "fn main() { std::thread::sleep(std::time::Duration::from_secs(30)); }",
        );
        for (arg, blocked) in [("--version", false), ("delete", true)] {
            let mut uncertain = false;
            let output = launch_guarded(
                &program,
                &[arg],
                dir.path(),
                Duration::ZERO,
                100,
                &mut uncertain,
            );
            assert!(matches!(output.outcome, Outcome::TimedOut));
            assert_eq!(uncertain, blocked);
        }
    }

    #[test]
    fn unconfirmed_stop_overrides_success() {
        let report = Report {
            code: Some(0),
            stopped: false,
            stdout: vec![],
            stderr: vec![],
            truncated: false,
        };
        assert!(matches!(report.outcome(), Outcome::TimedOut));
    }

    // Run these cases in a private subreaper so the test can wait for orphans
    // without adopting children from unrelated tests.
    #[test]
    fn provider_dies_with_caller_or_supervisor() {
        let mut test = Command::new("/proc/self/exe");
        test.args([
            "--exact",
            "run::linux::tests::provider_dies_with_caller_or_supervisor",
        ]);
        let launch = || {
            let dir = env::current_dir().unwrap();
            super::launch(
                &dir.join("claude.exe"),
                &[""; 0],
                &dir,
                Duration::from_secs(30),
                100,
            )
        };
        match env::args().next().as_deref() {
            Some("caller") => panic!("caller unexpectedly returned: {:?}", launch()),
            Some("monitor") => {}
            _ => {
                let temp = tempfile::tempdir().unwrap();
                crate::run::tests::build(
                    temp.path(),
                    r#"
                    fn main() {
                        unsafe extern "C" { fn getppid() -> i32; }
                        let ids = format!("{} {}", unsafe { getppid() }, std::process::id());
                        std::fs::write("starting", ids).unwrap();
                        std::fs::rename("starting", "ready").unwrap();
                        std::thread::sleep(std::time::Duration::from_secs(30));
                    }
                "#,
                );
                let result = test
                    .arg0("monitor")
                    .current_dir(temp.path())
                    .output()
                    .unwrap();
                assert!(result.status.success(), "{result:?}");
                assert!(temp.path().join("checked").exists());
                return;
            }
        }
        process::set_child_subreaper(Some(Pid::INIT)).unwrap();

        let mut caller = test.arg0("caller").spawn().unwrap();
        let (supervisor, _) = ready();
        kill_child(Pid::from_child(&caller));
        assert!(!caller.wait().unwrap().success());
        // The supervisor reaps the provider before it exits. If it left the
        // provider alive we would inherit it and the ECHILD assertion would fail.
        assert!(reap(supervisor).exited());
        assert!(matches!(
            process::wait(WaitOptions::NOHANG),
            Err(rustix::io::Errno::CHILD)
        ));

        let killer = thread::spawn(|| {
            let (supervisor, provider) = ready();
            kill_child(supervisor);
            provider
        });
        let output = launch();
        let provider = killer.join().unwrap();
        assert!(matches!(output.outcome, Outcome::TimedOut), "{output:?}");
        assert_eq!(
            reap(provider).terminating_signal(),
            Some(Signal::KILL.as_raw())
        );
        fs::write("checked", "").unwrap();
    }

    fn ready() -> (Pid, Pid) {
        let deadline = Instant::now() + STOP_GRACE;
        while !Path::new("ready").exists() {
            assert!(Instant::now() < deadline, "provider did not start");
            thread::sleep(POLL);
        }
        let ids = fs::read_to_string("ready").unwrap();
        fs::remove_file("ready").unwrap();
        let mut ids = ids
            .split_whitespace()
            .map(|s| Pid::from_raw(s.parse().unwrap()).unwrap());
        let supervisor = ids.next().unwrap();
        assert_eq!(process::getpgid(Some(supervisor)).unwrap(), supervisor);
        (supervisor, ids.next().unwrap())
    }

    fn kill_child(pid: Pid) {
        let fd = pidfd_open(pid, PidfdFlags::empty()).unwrap();
        let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        assert!(waitid(WaitId::PidFd(fd.as_fd()), flags).unwrap().is_none());
        pidfd_send_signal(fd, Signal::KILL).unwrap();
    }

    fn reap(pid: Pid) -> process::WaitStatus {
        let deadline = Instant::now() + STOP_GRACE;
        loop {
            if let Some((_, status)) = process::waitpid(Some(pid), WaitOptions::NOHANG).unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "process {pid} survived");
            thread::sleep(POLL);
        }
    }

    #[test]
    fn leaves_unrelated_children_alone() {
        let mut unrelated = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let folder = neutral_folder();
        assert_eq!(folder, Path::new("/"));
        let output = run(
            Path::new("/bin/pwd"),
            &[""; 0],
            &folder,
            Duration::from_secs(5),
            10,
        );
        assert!(unrelated.try_wait().unwrap().is_none());
        // wait closes stdin, letting this unrelated child exit normally.
        assert!(unrelated.wait().unwrap().success());
        assert!(matches!(output.outcome, Outcome::Exited(0)), "{output:?}");
        assert_eq!(output.stdout, b"/\n");
    }
}
