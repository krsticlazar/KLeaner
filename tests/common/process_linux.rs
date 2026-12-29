use super::{FOLDERS, Sandbox, refused};
use crate::run::{self, Outcome};
use std::{
    env, fs, io,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::Duration,
};

pub struct RunOutput {
    pub program: PathBuf,
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub pid: Option<u32>,
}

pub fn container() -> io::Result<()> {
    let mounts = fs::read_to_string("/proc/mounts")?;
    if !Path::new("/run/.containerenv").exists()
        || rustix::process::getuid().is_root()
        || env::current_exe()? != Path::new("/provider")
        || ["/tmp", "/home"].iter().any(|dir| {
            !mounts
                .lines()
                .any(|line| line.starts_with(&format!("tmpfs {dir} tmpfs ")))
        })
        || ["/provider", "/bin/claude", "/bin/codex"]
            .iter()
            .any(|path| {
                !mounts.lines().any(|line| {
                    let mut fields = line.split_whitespace();
                    fields.nth(1) == Some(path)
                        && fields.nth(1).is_some_and(|flags| flags.starts_with("ro,"))
                })
            })
    {
        return Err(refused());
    }
    Ok(())
}

pub fn run(
    sandbox: &Sandbox,
    name: &str,
    args: &[&str],
    timeout: Duration,
) -> io::Result<RunOutput> {
    run_with_env(sandbox, name, args, timeout, &[])
}

pub fn run_with_env(
    sandbox: &Sandbox,
    name: &str,
    args: &[&str],
    timeout: Duration,
    extra: &[(&str, &str)],
) -> io::Result<RunOutput> {
    run_in(
        sandbox,
        &sandbox.root().join("project"),
        name,
        args,
        timeout,
        extra,
    )
}

pub fn run_in(
    sandbox: &Sandbox,
    project: &Path,
    name: &str,
    args: &[&str],
    timeout: Duration,
    extra: &[(&str, &str)],
) -> io::Result<RunOutput> {
    if name == "kleaner-executor" {
        return run_watched(sandbox, project, name, args, timeout, extra, |_| {});
    }
    let mut command = prepare(sandbox, project, name, extra, "/provider")?;
    let root = sandbox.root();
    // run inherits its environment. Re-enter the test binary with a clean one,
    // without mutating the environment of the mock server or concurrent tests.
    let result = tempfile::NamedTempFile::new_in(root.join("temp"))?;
    let program = Path::new("/bin").join(name);
    let mut child = command
        .args([
            "--test-threads=1",
            "--ignored",
            "--exact",
            "common::process::invoke",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    serde_json::to_writer(
        child.stdin.take().unwrap(),
        &(&program, args, timeout, result.path()),
    )?;
    if !child.wait()?.success() {
        return Err(io::Error::other("provider runner failed"));
    }
    let (code, stdout, stderr): (Option<i32>, _, _) = serde_json::from_reader(result.as_file())?;
    Ok(RunOutput {
        pid: None,
        program,
        status: ExitStatus::from_raw(code.unwrap_or(1) << 8),
        stdout,
        stderr,
        timed_out: code.is_none(),
    })
}

#[test]
#[ignore]
fn invoke() {
    container().unwrap();
    assert_eq!(
        rustix::process::getppid().unwrap().as_raw_nonzero().get(),
        1
    );
    let home = PathBuf::from(env::var_os("HOME").unwrap());
    let root = home.parent().unwrap();
    check_child(root).unwrap();
    assert_eq!(home, root.join("profile"));
    let (program, args, timeout, path): (PathBuf, Vec<String>, Duration, PathBuf) =
        serde_json::from_reader(io::stdin()).unwrap();
    assert!(matches!(
        program.to_str(),
        Some("/bin/claude" | "/bin/codex" | "/bin/git")
    ));
    assert_eq!(path.parent(), Some(root.join("temp").as_path()));
    let output = run::run(
        &program,
        &args,
        &env::current_dir().unwrap(),
        timeout,
        1024 * 1024,
    );
    assert!(!output.truncated);
    let code = match output.outcome {
        Outcome::Exited(n) => Some(n),
        Outcome::TimedOut => None,
        Outcome::NotStarted(e) => panic!("{e}"),
    };
    serde_json::to_writer(
        fs::File::create(path).unwrap(),
        &(code, output.stdout, output.stderr),
    )
    .unwrap();
}

fn variables(sandbox: &Sandbox, extra: &[(&str, &str)]) -> io::Result<()> {
    let temp = sandbox.root().join("temp");

    for &(key, value) in extra {
        match key {
            "CLAUDE_CONFIG_DIR"
                if value.is_empty() || Path::new(value) == sandbox.root().join("claude") => {}
            "CLAUDE_CODE_TMPDIR" if Path::new(value) == temp => (),
            "ANTHROPIC_API_KEY" | "KLEANER_MOCK_API_KEY" if value == "mock-key" => (),
            "ANTHROPIC_BASE_URL"
                if value
                    .strip_prefix("http://127.0.0.1:")
                    .is_some_and(|port| port.parse::<u16>().is_ok()) => {}
            "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING"
            | "DISABLE_TELEMETRY"
            | "DISABLE_AUTOUPDATER"
            | "CLAUDE_CODE_DISABLE_AUTO_MEMORY"
            | "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"
            | "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL"
                if value == "1" => {}
            _ => return Err(refused()),
        }
    }
    Ok(())
}

#[test]
fn harness_variables_are_restricted() {
    let s = Sandbox::new().unwrap();
    for key in [
        "HOME",
        "TMPDIR",
        "CODEX_HOME",
        "CODEX_SQLITE_HOME",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_TMPDIR",
        "PATH",
        "LD_PRELOAD",
        super::executor::REQUEST,
        "ANTHROPIC_BASE_URL",
    ] {
        assert!(variables(&s, &[(key, "/outside")]).is_err(), "{key}");
    }
    assert!(
        variables(
            &s,
            &[("ANTHROPIC_BASE_URL", "http://127.0.0.1:123@outside")]
        )
        .is_err()
    );
    assert!(variables(&s, &crate::claude_env("http://127.0.0.1:1")).is_ok());
}

fn prepare(
    sandbox: &Sandbox,
    project: &Path,
    name: &str,
    extra: &[(&str, &str)],
    program: &str,
) -> io::Result<Command> {
    variables(sandbox, extra)?;
    container()?;
    let root = sandbox.guard().check(sandbox.root())?;
    if std::process::id() != 1
        || env::var("HOME").as_deref() != Ok("/home")
        || root.parent() != Some(Path::new("/tmp"))
        || !matches!(name, "claude" | "codex" | "git" | "kleaner-executor")
    {
        return Err(refused());
    }
    for path in FOLDERS
        .iter()
        .map(|p| root.join(p))
        .chain([project.to_owned()])
    {
        if sandbox.guard().check(&path)? != path
            || !path.is_dir()
            || !path.starts_with(&root)
            || path == root
        {
            return Err(refused());
        }
    }

    let mut command = Command::new(program);
    command
        .env_clear()
        .current_dir(project)
        .env("PATH", "/bin")
        .env("HOME", root.join("profile"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude"))
        .env("CODEX_HOME", root.join("codex"))
        .env("CODEX_SQLITE_HOME", root.join("sqlite"))
        .env("SHELL", "/bin/bash")
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8");
    if !extra.iter().any(|(key, _)| *key == "CLAUDE_CODE_TMPDIR") {
        command.env("TMPDIR", root.join("temp"));
    }
    for &(key, value) in extra {
        if value.is_empty() {
            command.env_remove(key);
        } else {
            command.env(key, value);
        }
    }
    if name == "kleaner-executor" {
        command.env(
            super::executor::REQUEST,
            root.join(super::executor::REQUEST_FILE),
        );
    }
    Ok(command)
}

pub fn check_child(root: &Path) -> io::Result<()> {
    if root.parent() != Some(Path::new("/tmp"))
        || root.canonicalize()? != root
        || rustix::process::getppid().map(|p| p.as_raw_nonzero().get()) != Some(1)
    {
        return Err(refused());
    }
    for (key, dir) in [
        ("HOME", "profile"),
        ("CLAUDE_CONFIG_DIR", "claude"),
        ("CODEX_HOME", "codex"),
        ("CODEX_SQLITE_HOME", "sqlite"),
        ("TMPDIR", "temp"),
        ("CLAUDE_CODE_TMPDIR", "temp"),
    ] {
        if env::var_os(key).is_none()
            && (key == "CLAUDE_CONFIG_DIR"
                || key == "CLAUDE_CODE_TMPDIR"
                || key == "TMPDIR" && env::var_os("CLAUDE_CODE_TMPDIR").is_some())
        {
            continue;
        }
        let path = root.join(dir);
        if env::var_os(key).as_deref() != Some(path.as_os_str()) || path.canonicalize()? != path {
            return Err(refused());
        }
    }
    Ok(())
}

use std::{
    io::{Read, Seek, Write},
    os::{fd::FromRawFd, unix::process::CommandExt},
    thread,
    time::Instant,
};

fn wait(
    child: &mut std::process::Child,
    timeout: Duration,
    mut tick: impl FnMut() -> io::Result<()>,
) -> io::Result<(ExitStatus, bool)> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, false));
        }
        if start.elapsed() >= timeout {
            child.kill()?;
            return Ok((child.wait()?, true));
        }
        tick()?;
        thread::sleep(Duration::from_millis(50));
    }
}

pub fn run_watched(
    sandbox: &Sandbox,
    project: &Path,
    name: &str,
    args: &[&str],
    timeout: Duration,
    extra: &[(&str, &str)],
    watch: impl FnOnce(u32),
) -> io::Result<RunOutput> {
    let program = if name == "kleaner-executor" {
        "/provider".into()
    } else {
        format!("/bin/{name}")
    };
    let mut command = prepare(sandbox, project, name, extra, &program)?;
    let file = || tempfile::tempfile_in(sandbox.root().join("temp"));
    let (out, err) = (file()?, file()?);
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(err.try_clone()?)
        .spawn()?;
    watch(child.id());
    let (status, timed_out) = wait(&mut child, timeout, || Ok(()))?;
    let read = |mut file: fs::File| -> io::Result<Vec<u8>> {
        file.rewind()?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        Ok(buf)
    };
    Ok(RunOutput {
        pid: Some(child.id()),
        program: program.into(),
        status,
        timed_out,
        stdout: read(out)?,
        stderr: read(err)?,
    })
}

pub fn run_terminal(
    sandbox: &Sandbox,
    project: &Path,
    name: &str,
    args: &[&str],
    timeout: Duration,
    extra: &[(&str, &str)],
    mut drive: impl FnMut(&str) -> Option<String>,
) -> io::Result<RunOutput> {
    let program = format!("/bin/{name}");
    let mut command = prepare(sandbox, project, name, extra, &program)?;
    let (mut master, mut slave) = (-1, -1);
    let size = libc::winsize {
        ws_row: 50,
        ws_col: 200,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: valid output slots. On success each fresh fd is owned once.
    let (mut terminal, slave) = unsafe {
        if libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &size,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave))
    };
    rustix::io::fcntl_setfd(&terminal, rustix::io::FdFlags::CLOEXEC)?;
    rustix::io::fcntl_setfd(&slave, rustix::io::FdFlags::CLOEXEC)?;
    rustix::fs::fcntl_setfl(&terminal, rustix::fs::OFlags::NONBLOCK)?;
    command
        .args(args)
        .stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    // SAFETY: only session and terminal setup in the forked child.
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()?;
            if libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    drop(command);
    let mut output = Vec::new();
    let (status, timed_out) = wait(&mut child, timeout, || {
        let mut buf = [0; 8192];
        loop {
            match terminal.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => output.extend_from_slice(&buf[..n]),
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.raw_os_error() == Some(libc::EIO) =>
                {
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        let mut screen = visible(&output);
        screen.retain(|c| !c.is_whitespace());
        if let Some(keys) = drive(&screen) {
            terminal.write_all(keys.as_bytes())?;
        }
        Ok(())
    })?;
    Ok(RunOutput {
        pid: Some(child.id()),
        program: program.into(),
        status,
        timed_out,
        stdout: visible(&output).into_bytes(),
        stderr: Vec::new(),
    })
}
fn visible(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let mut chars = text.chars();
    let mut plain = String::new();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            plain.push(if c.is_control() && c != '\n' { ' ' } else { c });
            continue;
        }
        match chars.next() {
            Some('[') => {
                if chars
                    .find(|c| ('@'..='~').contains(c))
                    .is_some_and(|end| end != 'm')
                {
                    plain.push(' ');
                }
            }
            // Strings, such as window titles, end with BEL or ESC \.
            Some(']' | 'P' | 'X' | '^' | '_') => {
                if chars.find(|c| ['\x07', '\x1b'].contains(c)) == Some('\x1b') {
                    chars.next();
                }
            }
            Some(' '..='/') => {
                chars.next();
            }
            _ => {}
        }
    }
    plain
}
