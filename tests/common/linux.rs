use super::*;
use common::{
    mock::Mock,
    process::{RunOutput, run_in, run_with_env},
};
use serde_json::{Value, json};
use std::{path::Path, sync::mpsc, time::Duration};
const TIME: Duration = Duration::from_secs(45);

fn recorded(o: &RunOutput, case: &str, values: &[(&str, &str)]) {
    let cases: Value = serde_json::from_str(include_str!("linux-output.json")).unwrap();
    let expected = &cases[case];
    assert!(!o.timed_out);
    assert_eq!(
        o.status.code().unwrap(),
        expected["code"].as_i64().unwrap() as i32
    );
    for (stream, bytes) in [("stdout", &o.stdout), ("stderr", &o.stderr)] {
        let mut text = expected[stream].as_str().unwrap().to_owned();
        for &(name, value) in values {
            text = text.replace(name, value);
        }
        assert_eq!(std::str::from_utf8(bytes).unwrap(), text, "{case} {stream}");
    }
}

#[test]
fn host_refuses_providers() {
    assert_eq!(
        common::process::container().unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
}

fn codex_turn(s: &Sandbox) -> RunOutput {
    run_with_env(
        s,
        "codex",
        &[
            "--no-daemon",
            "exec",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "Say hello.",
        ],
        TIME,
        &[("KLEANER_MOCK_API_KEY", "mock-key")],
    )
    .unwrap()
}

fn rollout(s: &Sandbox) -> PathBuf {
    snapshot(&s.root().join("codex/sessions"))
        .unwrap()
        .into_keys()
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .unwrap()
}

fn session_id(path: &Path) -> &str {
    let stem = path.file_stem().unwrap().to_str().unwrap();
    &stem[stem.len() - 36..]
}

fn operate(s: &Sandbox, op: &str, id: &str) -> RunOutput {
    let mut args = vec!["--disable=plugins", "--no-daemon", op];
    if op == "delete" {
        args.push("--force");
    }
    args.push(id);
    run_with_env(s, "codex", &args, TIME, &[]).unwrap()
}

#[test]
#[ignore]
fn codex_lifecycle() {
    let s = provider_sandbox();
    let mock = Mock::start().unwrap();
    configure_codex_mock(&s, &mock);
    assert!(codex_turn(&s).status.success());
    let path = rollout(&s);
    let id = session_id(&path);
    let active = s.root().join("codex/sessions").join(&path);
    let archive = s
        .root()
        .join("codex/archived_sessions")
        .join(path.file_name().unwrap());
    let bytes = fs::read(&active).unwrap();
    for op in ["archive", "unarchive", "delete"] {
        let before = snapshot(s.root()).unwrap();
        recorded(&operate(&s, op, id), op, &[("{id}", id)]);
        assert_eq!(active.try_exists().unwrap(), op == "unarchive");
        assert_eq!(archive.try_exists().unwrap(), op == "archive");
        use rusqlite::{Connection, OpenFlags, OptionalExtension};
        let db = Connection::open_with_flags(
            s.root().join("sqlite/state_5.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let row: Option<(String, bool)> = db
            .query_row(
                "SELECT rollout_path, archived FROM threads WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .unwrap();
        if op == "delete" {
            assert_eq!(row, None);
        } else {
            let expected = if op == "archive" { &archive } else { &active };
            assert_eq!(fs::read(expected).unwrap(), bytes);
            assert_eq!(
                row,
                Some((expected.to_str().unwrap().into(), op == "archive"))
            );
        }
        drop(db);
        println!("{:?}", diff(&before, &snapshot(s.root()).unwrap()));
    }
}

#[test]
#[ignore]
fn codex_busy() {
    let s = provider_sandbox();
    let (ready, rx) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = std::sync::Mutex::new(wait);
    let mock = Mock::start_with(move |_| {
        ready.send(()).unwrap();
        let _ = wait.lock().unwrap().recv_timeout(TIME);
        None
    })
    .unwrap();
    configure_codex_mock(&s, &mock);
    std::thread::scope(|scope| {
        let turn = scope.spawn(|| codex_turn(&s));
        rx.recv_timeout(TIME).unwrap();
        let path = rollout(&s);
        let current = || {
            let db = rusqlite::Connection::open_with_flags(
                s.root().join("sqlite/state_5.sqlite"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let row = db
                .query_row(
                    "SELECT * FROM threads WHERE id=?1",
                    [session_id(&path)],
                    |r| {
                        (0..r.as_ref().column_count())
                            .map(|i| r.get::<_, rusqlite::types::Value>(i))
                            .collect::<rusqlite::Result<Vec<_>>>()
                    },
                )
                .unwrap();
            (
                fs::read(s.root().join("codex/sessions").join(&path)).unwrap(),
                row,
            )
        };
        let before = current();
        let out = operate(&s, "delete", session_id(&path));
        assert!(!out.timed_out && !out.status.success());
        assert_eq!(current(), before);
        assert!(!turn.is_finished());
        release.send(()).unwrap();
        assert!(turn.join().unwrap().status.success());

        assert_eq!(rollout(&s), path);
    });
}

fn purge(slash: bool, executor: bool) {
    let s = provider_sandbox();
    let mock = Mock::start().unwrap();
    let url = mock.url();
    let root = s.root();
    let config = root.join("claude/.claude.json");
    let history = root.join("claude/history.jsonl");
    let [a, b] = ["App", "app"].map(|n| root.join("project/x").join(n));
    let temp = root.join("temp");
    let mut extra = claude_env(&url);
    if slash {
        extra.push(("CLAUDE_CODE_TMPDIR", temp.to_str().unwrap()));
    }
    use rustix::fs::inotify::{self, WatchFlags};
    let fd = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC).unwrap();
    inotify::add_watch(&fd, "/tmp", WatchFlags::CREATE | WatchFlags::MOVED_TO).unwrap();
    let key = format!("{}{}", a.display(), if slash { "/" } else { "" });
    let other = b.to_str().unwrap();
    let mut lines = String::new();
    for dir in [&a, &b] {
        fs::create_dir_all(dir).unwrap();
        let o = run_in(
            &s,
            dir,
            "claude",
            &[
                "-p",
                "--setting-sources",
                "user",
                "--model",
                "claude-sonnet-4-6",
                "--max-turns",
                "1",
                "Say hello.",
            ],
            TIME,
            &extra,
        )
        .unwrap();
        assert!(o.status.success());
        let data = root.join("claude/projects").join(claude::folder_name(dir));
        let session = fs::read_dir(&data)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
            .unwrap();
        fs::create_dir_all(data.join("memory")).unwrap();
        fs::write(data.join("memory/MEMORY.md"), "fixture").unwrap();
        let project = if dir == &a { key.as_str() } else { other };
        let prompt = json!({"display":"fixture","project":project,"timestamp":1766400000000i64,
            "pastedContents":{},"sessionId":session.file_stem().unwrap().to_str().unwrap()});
        lines.push_str(&format!("{prompt}\n"));
    }
    fs::write(&history, &lines).unwrap();
    let kept = lines.split_once('\n').unwrap().1;
    let projects = root.join("claude/projects");
    let sibling = projects.join(claude::folder_name(&b));
    let untouched = snapshot(&sibling).unwrap();
    let folder = claude::folder_name(&a);
    let mut settings: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    settings["projects"] =
        json!({key.as_str():{"hasTrustDialogAccepted":true},other:{"hasTrustDialogAccepted":true}});
    fs::write(&config, settings.to_string()).unwrap();
    let credentials = root.join("claude/.credentials.json");
    let secret = br#"{"fixture":"kleaner-planted-secret"}"#;
    fs::write(&credentials, secret).unwrap();
    for mode in ["--dry-run", "--yes"] {
        if executor && mode == "--yes" {
            use common::executor::{self, Driver, Mode};
            let answer = executor::run(
                &s,
                Driver::Executor,
                "claude",
                &[a.to_str().unwrap()],
                Mode::Execute,
                &extra,
            );
            answer.assert_deleted(1);
            assert!(answer.leftovers.is_empty(), "{answer:?}");
            assert_eq!(answer.results[0][2], "");
            let settings: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
            assert_eq!(
                settings["projects"],
                json!({other:{"hasTrustDialogAccepted":true}})
            );
            assert_eq!(fs::read_to_string(&history).unwrap(), kept);
            assert_eq!(snapshot(&sibling).unwrap(), untouched);
            assert!(!projects.join(&folder).try_exists().unwrap());
            break;
        }
        let before = snapshot(root).unwrap();
        let o = run_with_env(
            &s,
            "claude",
            &["purge", a.to_str().unwrap(), mode],
            TIME,
            &extra,
        )
        .unwrap();
        recorded(
            &o,
            mode,
            &[
                ("{root}", root.to_str().unwrap()),
                ("{folder}", &folder),
                ("{key}", &key),
            ],
        );
        println!("{:?}", diff(&before, &snapshot(root).unwrap()));
        let settings: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(snapshot(&sibling).unwrap(), untouched);
        if mode == "--dry-run" {
            assert_eq!(snapshot(root).unwrap(), before);
            plan::DryRun::parse(
                std::str::from_utf8(&o.stdout).unwrap(),
                std::str::from_utf8(&o.stderr).unwrap(),
            )
            .unwrap();
        } else {
            assert!(!projects.join(&folder).try_exists().unwrap());
            assert_eq!(
                settings["projects"],
                json!({other:{"hasTrustDialogAccepted":true}})
            );
            assert_eq!(fs::read_to_string(&history).unwrap(), kept);
            assert!(root.join("claude/state/deleted-transcripts").is_dir());
        }
    }
    assert_eq!(fs::read(credentials).unwrap(), secret);
    let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
    let mut events = inotify::Reader::new(fd, &mut buf);
    assert!(matches!(events.next(), Err(rustix::io::Errno::WOULDBLOCK)));
    assert!(temp.join("claude-1000").is_dir());
}
#[test]
#[ignore]
fn claude_case() {
    purge(false, false)
}
#[test]
#[ignore]
fn claude_slash() {
    purge(true, false)
}

#[test]
#[ignore]
fn executor_case_and_slash() {
    purge(true, true);
}
