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
    let temp = sandbox.root().join("temp");
    let override_tmp = extra.contains(&("CLAUDE_CODE_TMPDIR", temp.to_str().ok_or_else(refused)?));
    for &(key, value) in extra {
        match key {
            "CLAUDE_CODE_TMPDIR" if Path::new(value) == temp => (),
            "ANTHROPIC_API_KEY" | "KLEANER_MOCK_API_KEY" if value == "mock-key" => (),
            "ANTHROPIC_BASE_URL" if value.starts_with("http://127.0.0.1:") => (),
            "DISABLE_TELEMETRY"
            | "DISABLE_AUTOUPDATER"
            | "CLAUDE_CODE_DISABLE_AUTO_MEMORY"
            | "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"
            | "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL"
                if value == "1" => {}
            _ => return Err(refused()),
        }
    }
    container()?;
    let root = sandbox.guard().check(sandbox.root())?;
    if std::process::id() != 1
        || env::var("HOME").as_deref() != Ok("/home")
        || root.parent() != Some(Path::new("/tmp"))
        || !matches!(name, "claude" | "codex")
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
    // run inherits its environment. Re-enter the test binary with a clean one,
    // without mutating the environment of the mock server or concurrent tests.
    let result = tempfile::NamedTempFile::new_in(root.join("temp"))?;
    let program = Path::new("/bin").join(name);
    let mut command = Command::new("/provider");
    command.env_clear();
    if !override_tmp {
        command.env("TMPDIR", &temp);
    }
    let mut child = command
        .env("PATH", "/bin")
        .env("HOME", root.join("profile"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude"))
        .env("CODEX_HOME", root.join("codex"))
        .env("CODEX_SQLITE_HOME", root.join("sqlite"))
        .envs(extra.iter().copied())
        .current_dir(project)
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
    assert_eq!(root.parent(), Some(Path::new("/tmp")));
    assert_eq!(home, root.join("profile"));
    let (program, args, timeout, path): (PathBuf, Vec<String>, Duration, PathBuf) =
        serde_json::from_reader(io::stdin()).unwrap();
    assert!(matches!(
        program.to_str(),
        Some("/bin/claude" | "/bin/codex")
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
