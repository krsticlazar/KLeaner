//! Runs `codex delete`, `archive` and `unarchive` on disposable sessions and reports what changes.

use super::{
    Entry, Sandbox, Snapshot,
    claude_delete::{inside, is_session_id, mentions, print_diff, print_list},
    diff,
    executor::{self, Answer, Driver, Mode},
    mock, process, snapshot,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs,
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

type Row =
    unsafe extern "system" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;

// From the SQLite that KLeaner's modules bring into this program. Windows' own would clash with it.
unsafe extern "system" {
    fn sqlite3_open_v2(
        name: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        row: Option<Row>,
        out: *mut c_void,
        error: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
    fn sqlite3_close(db: *mut c_void) -> c_int;
}

struct Db(*mut c_void);

impl Drop for Db {
    fn drop(&mut self) {
        unsafe { sqlite3_close(self.0) };
    }
}

impl Db {
    const READ_ONLY: c_int = 1;

    fn open(path: &Path, flags: c_int) -> Self {
        let name = CString::new(path.to_str().unwrap()).unwrap();
        let mut db = Self(std::ptr::null_mut());
        let code = unsafe { sqlite3_open_v2(name.as_ptr(), &mut db.0, flags, std::ptr::null()) };
        assert_eq!(code, 0, "cannot open {}", path.display());
        db
    }

    /// Returns the first column of every row.
    fn query(&self, sql: &str) -> Result<Vec<String>, String> {
        unsafe extern "system" fn row(
            out: *mut c_void,
            _: c_int,
            values: *mut *mut c_char,
            _: *mut *mut c_char,
        ) -> c_int {
            // `out` is the vector below; SQLite passes at least one column.
            unsafe {
                let value = *values;
                let text = if value.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(value).to_string_lossy().into_owned()
                };
                (*out.cast::<Vec<String>>()).push(text);
            }
            0
        }
        let sql = CString::new(sql).unwrap();
        let mut rows = Vec::<String>::new();
        let code = unsafe {
            sqlite3_exec(
                self.0,
                sql.as_ptr(),
                Some(row),
                (&raw mut rows).cast(),
                std::ptr::null_mut(),
            )
        };
        if code == 0 {
            Ok(rows)
        } else {
            let message = unsafe { CStr::from_ptr(sqlite3_errmsg(self.0)) };
            Err(message.to_string_lossy().into_owned())
        }
    }
}

/// `<database>: <table>` to the full text of its matching rows.
type Rows = BTreeMap<String, Vec<String>>;

/// For each group of needles, the rows with a needle in any column. Reads a copy of the database
/// and its WAL, because even a read-only connection may write next to the original.
fn rows(database: &Path, label: &str, groups: &[[&str; 2]]) -> Vec<Rows> {
    let folder = tempfile::tempdir().unwrap();
    let copy = folder.path().join("copy.sqlite");
    fs::copy(database, &copy).unwrap();
    let mut wal = database.as_os_str().to_owned();
    wal.push("-wal");
    if Path::new(&wal).exists() {
        fs::copy(&wal, folder.path().join("copy.sqlite-wal")).unwrap();
    }
    let db = Db::open(&copy, Db::READ_ONLY);
    let tables = db
        .query("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap();
    let mut found = vec![Rows::new(); groups.len()];
    for table in tables {
        let columns = db.query(&format!("SELECT name FROM pragma_table_info('{table}')"));
        for (group, found) in groups.iter().zip(&mut found) {
            let read = columns.clone().and_then(|columns| {
                let text: Vec<_> = columns.iter().map(|c| format!(r#"quote("{c}")"#)).collect();
                let hits: Vec<_> = columns
                    .iter()
                    .flat_map(|c| {
                        group.map(|needle| {
                            format!(r#"instr(CAST("{c}" AS BLOB), CAST('{needle}' AS BLOB)) > 0"#)
                        })
                    })
                    .collect();
                db.query(&format!(
                    r#"SELECT {} FROM "{table}" WHERE {} ORDER BY 1"#,
                    text.join(" || ',' || "),
                    hits.join(" OR ")
                ))
            });
            let key = format!("{label}: {table}");
            let rows = read.unwrap_or_else(|error| panic!("unreadable table {key}: {error}"));
            if !rows.is_empty() {
                found.insert(key, rows);
            }
        }
    }
    found
}

#[test]
fn rows_include_the_wal() {
    const READ_WRITE_CREATE: c_int = 2 | 4;
    let sandbox = Sandbox::new().unwrap();
    let path = sandbox.root().join("sqlite/fixture.sqlite");
    let writer = Db::open(&path, READ_WRITE_CREATE);
    writer
        .query(
            "PRAGMA journal_mode = WAL; CREATE TABLE t (id TEXT, body BLOB, n INTEGER);
             INSERT INTO t VALUES ('one', NULL, 1), ('two', CAST('has one' AS BLOB), 2),
             ('three', NULL, 3);",
        )
        .unwrap();
    // The writer still locks its shared-memory file, so `snapshot` cannot read this folder.
    let wal = sandbox.root().join("sqlite/fixture.sqlite-wal");
    let content = || (fs::read(&path).unwrap(), fs::read(&wal).unwrap());
    let before = content();
    assert!(!before.1.is_empty());
    let found = rows(
        &path,
        "db",
        &[["one", "absent"], ["three", "two"], ["x", "y"]],
    );
    assert_eq!(found[0]["db: t"].len(), 2);
    assert_eq!(
        found[1]["db: t"],
        ["'three',NULL,3", "'two',X'686173206F6E65',2"]
    );
    assert!(found[2].is_empty());
    assert!(content() == before);
}

struct Session {
    label: String,
    id: String,
    /// Occurs in the session's first prompt and nowhere else.
    marker: String,
    folder: PathBuf,
}

/// Rollout files of session `id`, active or archived, plain or compressed.
fn rollouts<'a>(files: &'a Snapshot, id: &str) -> BTreeMap<&'a PathBuf, &'a Entry> {
    files
        .iter()
        .filter(|(path, _)| {
            let name = path.file_name().unwrap().to_string_lossy();
            path.starts_with("codex") && name.starts_with("rollout-") && name.contains(id)
        })
        .collect()
}

/// Whether `row` is the `threads` row of session `id`, not one that only mentions it. A fork's row
/// matches its source too. `id` is the first column; if that changes, `assert_gone` fails.
fn is_thread_row(table: &str, row: &str, id: &str) -> bool {
    table.ends_with(": threads") && row.starts_with(&format!("'{id}',"))
}

#[test]
fn thread_row_belongs_to_its_first_column() {
    let fork = "'fork','source'";
    assert!(is_thread_row("db: threads", fork, "fork"));
    assert!(!is_thread_row("db: threads", fork, "source"));
    assert!(!is_thread_row("db: thread_items", fork, "fork"));
}

/// The only tables that may keep rows of a deleted session. Codex cleans them in the background
/// and sometimes exits first.
const LEFTOVERS: [&str; 2] = [
    "turn_metadata_1.sqlite: turns",
    "turn_metadata_1.sqlite: facts",
];

/// Whether `command` on the sessions `ids` may have `kind` (added, changed, removed) `path`.
fn expected(command: &str, kind: &str, path: &Path, ids: &[&str]) -> bool {
    let name = path.file_name().unwrap().to_string_lossy();
    // SQLite's own files. The rows are compared separately.
    if path.starts_with("sqlite") || path.starts_with("custom-sqlite") {
        return name.ends_with(".sqlite-shm")
            || name.ends_with(".sqlite-wal")
            || name.ends_with(".sqlite") && kind == "changed";
    }
    // Codex's log about its Windows sandbox. One file per day.
    if path.starts_with("codex/.sandbox") {
        return name.starts_with("sandbox.") && name.ends_with(".log") && kind != "removed";
    }
    // Helper scripts of one Codex process. A later process removes them if it could not.
    if path.starts_with("codex/tmp/arg0-windows")
        || cfg!(target_os = "linux") && path.starts_with("codex/tmp/arg0-linux")
    {
        return true;
    }
    // Stale locks. Codex also removes those of other sessions that no process has open.
    if path.starts_with("codex/thread-writer-locks") {
        return kind == "removed" && name.strip_suffix(".lock").is_some_and(is_session_id);
    }
    // The names of all sessions. `check` and `assert_gone` compare its lines.
    if path == Path::new("codex/session_index.jsonl") {
        return command == "delete" && kind == "changed";
    }
    let rollout = (path.starts_with("codex/sessions")
        || path.starts_with("codex/archived_sessions"))
        && name.starts_with("rollout-")
        && ids.iter().any(|id| name.contains(id));
    match command {
        "delete" => rollout && kind == "removed",
        // The turn that caused the refusal ends in the meantime.
        "refused delete" => rollout && kind == "changed",
        // The file moves. The first archive also creates the folder.
        _ => {
            rollout && kind != "changed"
                || path == Path::new("codex/archived_sessions") && kind == "added"
        }
    }
}

#[test]
fn only_known_changes_are_expected() {
    let id = "00000000-0000-4000-8000-00000000000a";
    let other = "00000000-0000-4000-8000-00000000000b";
    let rollout = format!("codex/sessions/2026/01/01/rollout-time-{id}.jsonl");
    let archived = format!("codex/archived_sessions/rollout-time-{id}.jsonl");
    let foreign = rollout.replace(id, other);
    let lock = format!("codex/thread-writer-locks/{other}.lock");
    for (command, kind, path, allowed) in [
        ("delete", "removed", rollout.as_str(), true),
        ("delete", "changed", &rollout, false),
        ("delete", "removed", &foreign, false),
        ("refused delete", "changed", &rollout, true),
        ("refused delete", "removed", &rollout, false),
        ("archive", "added", &archived, true),
        ("archive", "added", "codex/archived_sessions", true),
        ("delete", "removed", "codex/archived_sessions", false),
        ("delete", "removed", &lock, true),
        ("delete", "added", &lock, false),
        ("delete", "removed", "codex/thread-writer-locks", false),
        ("delete", "removed", "sqlite/state_5.sqlite-wal", true),
        ("delete", "changed", "sqlite/state_5.sqlite", true),
        ("delete", "removed", "sqlite/state_5.sqlite", false),
        ("delete", "changed", "codex/.sandbox/sandbox.x.log", true),
        ("delete", "changed", "codex/config.toml", false),
        ("delete", "changed", "codex/history.jsonl", false),
        ("delete", "changed", "codex/session_index.jsonl", true),
        ("delete", "removed", "codex/session_index.jsonl", false),
        ("archive", "changed", "codex/session_index.jsonl", false),
        ("delete", "added", "project/one/file", false),
        ("delete", "removed", "temp/file", false),
    ] {
        assert_eq!(
            expected(command, kind, Path::new(path), &[id]),
            allowed,
            "{command}: {kind} {path}"
        );
    }
}

struct State {
    files: Snapshot,
    /// In the order of `Lab::sessions`.
    rows: Vec<Rows>,
    /// Lines of `codex/session_index.jsonl`, which only interactive sessions get.
    index: Vec<String>,
}

impl State {
    fn index_of(&self, id: &str) -> Vec<&String> {
        self.index.iter().filter(|line| line.contains(id)).collect()
    }
}

struct Lab {
    sandbox: Sandbox,
    mock: mock::Mock,
    bodies: Arc<Mutex<Vec<String>>>,
    sessions: Vec<Session>,
    driver: Driver,
}

impl Lab {
    /// `top` goes first in config.toml.
    fn new(
        top: impl Fn(&Sandbox) -> String,
        reply: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self::within(Sandbox::new().unwrap(), top, reply)
    }

    fn within(
        sandbox: Sandbox,
        top: impl Fn(&Sandbox) -> String,
        reply: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        crate::version("codex");
        for folder in ["one", "two"] {
            fs::create_dir(sandbox.root().join("project").join(folder)).unwrap();
        }
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&bodies);
        let mock = mock::Mock::start_with(move |body| {
            log.lock().unwrap().push(body.to_owned());
            reply(body)
        })
        .unwrap();
        crate::configure_codex_mock(&sandbox, &mock);
        let config = sandbox.root().join("codex/config.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(&config, top(&sandbox) + &text).unwrap();
        Self {
            sandbox,
            mock,
            bodies,
            sessions: Vec::new(),
            driver: Driver::Executor,
        }
    }

    /// Sessions A and B in one folder, C in another.
    fn trio(top: impl Fn(&Sandbox) -> String) -> Self {
        let mut lab = Self::new(top, |_| None);
        lab.create("A", "one", &[]);
        lab.create("B", "one", &[]);
        lab.create("C", "two", &[]);
        lab.isolated();
        lab
    }

    fn codex(&self, folder: &Path, args: &[&str]) -> process::RunOutput {
        println!("\ncommand: codex {args:?}\nin: {}", folder.display());
        let output = process::run_in(
            &self.sandbox,
            folder,
            "codex",
            args,
            Duration::from_secs(90),
            &[("KLEANER_MOCK_API_KEY", "mock-key")],
        )
        .unwrap();
        println!(
            "exit: {} (timeout: {})\nstdout:\n{}\nstderr:\n{}",
            output.status,
            output.timed_out,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.timed_out);
        output
    }

    fn exec(&self, folder: &Path, args: &[&str]) -> process::RunOutput {
        let mut all = vec!["exec", "--skip-git-repo-check", "--sandbox", "read-only"];
        all.extend(args);
        self.codex(folder, &all)
    }

    fn create(&mut self, label: &str, folder: &str, args: &[&str]) -> Vec<(String, PathBuf)> {
        self.record(label, folder, |lab, folder, prompt| {
            let mut all = args.to_vec();
            all.push(prompt);
            assert_answered(&lab.exec(folder, &all));
        })
    }

    /// Records the thread that got the prompt given to `run`. Returns every new thread.
    fn record(
        &mut self,
        label: &str,
        folder: &str,
        run: impl FnOnce(&Self, &Path, &str),
    ) -> Vec<(String, PathBuf)> {
        let folder = self.sandbox.root().join("project").join(folder);
        let marker = format!("marker-{label}-{:016x}", RandomState::new().hash_one(label));
        let prompt = format!("Session {marker}");
        let before = snapshot(self.sandbox.root()).unwrap();
        run(self, &folder, &prompt);
        let after = snapshot(self.sandbox.root()).unwrap();
        print_diff(&format!("session {label}"), &before, &after);
        let added: Vec<_> = diff(&before, &after)
            .added
            .into_iter()
            .filter(|path| {
                path.starts_with("codex/sessions") && path.extension().is_some_and(|e| e == "jsonl")
            })
            .map(|path| {
                let stem = path.file_stem().unwrap().to_str().unwrap();
                let id = stem[stem.len() - 36..].to_owned();
                assert!(is_session_id(&id), "unexpected rollout {path:?}");
                (id, path)
            })
            .collect();
        let own: Vec<_> = added
            .iter()
            .filter(|(_, path)| {
                // A side chat may start with a copy of its parent.
                let text = self.read(path);
                let header: serde_json::Value =
                    serde_json::from_str(text.lines().next().unwrap()).unwrap();
                let source = &header["payload"]["forked_from_id"];
                let new_fork = added.iter().any(|(id, _)| source == id.as_str());
                text.contains(&prompt) && !text.contains(SIDE_PROMPT) && !new_fork
            })
            .collect();
        let [(id, _)] = own.as_slice() else {
            panic!("expected one new rollout with the prompt, found {own:?}");
        };
        self.add(label, id.clone(), marker, folder);
        added
    }

    /// Types `lines` into one interactive session, waiting for the answer to each, then `/exit`.
    fn terminal(&self, folder: &Path, lines: &[&str]) {
        self.terminal_before_exit(folder, lines, || {});
    }

    fn terminal_before_exit(&self, folder: &Path, lines: &[&str], before_exit: impl FnOnce()) {
        let mut before_exit = Some(before_exit);
        let args = ["--no-daemon", "--sandbox", "read-only"];
        println!(
            "\ninteractive: codex {args:?}\nin: {}\ntyped: {lines:?}",
            folder.display()
        );
        // Each line takes three steps: type it, press Enter, wait.
        let (mut step, mut mark, mut since, mut retries) = (0, 0, Instant::now(), 0);
        let output = process::run_terminal(
            &self.sandbox,
            folder,
            "codex",
            &args,
            Duration::from_secs(150),
            &[("KLEANER_MOCK_API_KEY", "mock-key")],
            |screen| {
                let waited = |seconds| since.elapsed() >= Duration::from_secs(seconds);
                let line = lines.get(step / 3).copied();
                let keys = match (step % 3, line) {
                    _ if step / 3 > lines.len() => None,
                    // A key, not a prompt: only wait for its effect.
                    (1 | 2, Some(LEAVE_SIDE)) => waited(2).then_some(""),
                    (0, _) => (waited(1) && screen.contains("AskCodextodoanything"))
                        .then_some(line.unwrap_or("/exit")),
                    // Enter is sent alone, once the text shows, so that it is not taken for a paste.
                    (1, _) => {
                        let typed = line.unwrap_or("/exit").replace(' ', "");
                        let shown = screen.get(mark..).is_some_and(|new| new.contains(&typed));
                        (waited(1) && shown || waited(3)).then_some("\r")
                    }
                    // Goes on without an answer too, so that the session always ends by itself.
                    (_, Some(line)) => {
                        let sent = self.sent(line.trim_start_matches("/side "));
                        // Enter can be lost, and the next line must not join this one.
                        if !sent && waited(5 * (retries + 1)) && !waited(30) {
                            retries += 1;
                            return Some("\r".to_owned());
                        }
                        (waited(8) && sent || waited(30)).then_some("")
                    }
                    // The first Enter may only have picked the command from the menu.
                    (_, None) => waited(5).then_some("\r"),
                }?;
                if step == lines.len() * 3 {
                    before_exit.take().unwrap()();
                }
                (step, mark, since, retries) = (step + 1, screen.len(), Instant::now(), 0);
                Some(keys.to_owned())
            },
        )
        .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let shown = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let skip = shown.chars().count().saturating_sub(6000);
        println!(
            "exit: {} (timeout: {}, step: {step})\nend of the terminal output:\n{}",
            output.status,
            output.timed_out,
            shown.chars().skip(skip).collect::<String>()
        );
        assert!(!output.timed_out, "stopped in step {step}");
        assert!(output.status.success());
    }

    fn add(&mut self, label: &str, id: String, marker: String, folder: PathBuf) {
        println!("\nsession {label}: {id}");
        self.sessions.push(Session {
            label: label.to_owned(),
            id,
            marker,
            folder,
        });
    }

    fn read(&self, path: &Path) -> String {
        String::from_utf8_lossy(&fs::read(self.sandbox.root().join(path)).unwrap()).into_owned()
    }

    /// Nothing may have reached the real home, including sessions that are gone.
    fn isolated(&self) {
        let ids: Vec<_> = self.sessions.iter().map(|s| s.id.as_str()).collect();
        let files = snapshot(self.sandbox.root()).unwrap();
        crate::assert_isolated(&self.sandbox, &files, &ids);
    }

    fn state(&self) -> State {
        let files = snapshot(self.sandbox.root()).unwrap();
        let groups: Vec<_> = self
            .sessions
            .iter()
            .map(|s| [s.id.as_str(), s.marker.as_str()])
            .collect();
        let mut all = vec![Rows::new(); groups.len()];
        for path in files.keys() {
            if path.extension().is_some_and(|e| e == "sqlite") {
                let found = rows(
                    &self.sandbox.root().join(path),
                    &path.to_string_lossy(),
                    &groups,
                );
                for (all, found) in all.iter_mut().zip(found) {
                    all.extend(found);
                }
            }
        }
        let index = Path::new("codex/session_index.jsonl");
        let index = if files.contains_key(index) {
            self.read(index).lines().map(str::to_owned).collect()
        } else {
            Vec::new()
        };
        State {
            files,
            rows: all,
            index,
        }
    }

    /// Runs `command` on one session of this sandbox, always by UUID.
    fn act(&self, command: &str, session: usize) -> process::RunOutput {
        let session = &self.sessions[session];
        assert!(is_session_id(&session.id));
        // `--no-daemon` is a root option: the subcommands reject it after their name.
        let mut args = vec!["--no-daemon", command];
        if command == "delete" {
            args.push("--force");
        }
        args.push(&session.id);
        self.codex(&session.folder, &args)
    }

    /// Runs `command` on `affected[0]`, reports the changes and requires every session outside
    /// `affected` to be untouched.
    fn step(&self, command: &str, affected: &[usize]) -> (process::RunOutput, State, State) {
        let before = self.state();
        let output = self.act(command, affected[0]);
        let after = self.state();
        self.report(command, affected, &before, &after);
        (output, before, after)
    }

    fn report(&self, command: &str, affected: &[usize], before: &State, after: &State) {
        self.show(command, affected, before, after);
        self.check(command, affected, before, after, false);
    }

    fn show(&self, command: &str, affected: &[usize], before: &State, after: &State) {
        let title = format!("{command} {}", self.sessions[affected[0]].label);
        print_diff(&title, &before.files, &after.files);
        println!("\n== {title}: rows (session | table | before | after)");
        for (n, session) in self.sessions.iter().enumerate() {
            let tables: BTreeSet<_> = before.rows[n].keys().chain(after.rows[n].keys()).collect();
            for table in tables {
                let count = |state: &State| state.rows[n].get(table).map_or(0, Vec::len);
                println!(
                    "  {} | {table} | {} | {}",
                    session.label,
                    count(before),
                    count(after)
                );
            }
        }
        let root = self.sandbox.root();
        for &n in affected {
            let session = &self.sessions[n];
            for (what, needle) in [("ID", &session.id), ("marker", &session.marker)] {
                print_list(
                    &format!("{title}: files with the {what} of {}", session.label),
                    mentions(root, &after.files, needle),
                );
            }
        }
        for (when, state) in [("before", before), ("after", after)] {
            print_list(
                &format!("{title}: session_index.jsonl {when}"),
                &state.index,
            );
        }
        self.show_history(&title, affected);
    }

    /// Prints each `history.jsonl` line with an ID or marker. The prompts are the test's own.
    fn show_history(&self, title: &str, affected: &[usize]) {
        let Ok(text) = fs::read_to_string(self.sandbox.root().join("codex/history.jsonl")) else {
            return println!("\ncodex/history.jsonl: not produced");
        };
        println!("\ncodex/history.jsonl: {} line(s)", text.lines().count());
        for &n in affected {
            let Session {
                label, id, marker, ..
            } = &self.sessions[n];
            print_list(
                &format!("{title}: history.jsonl lines of {label} (has ID, has marker, line)"),
                text.lines()
                    .map(|line| {
                        (
                            line.contains(id.as_str()),
                            line.contains(marker.as_str()),
                            line,
                        )
                    })
                    .filter(|(id, marker, _)| *id || *marker),
            );
        }
    }

    /// Fails on every change that is not known to belong to `command`.
    fn check(
        &self,
        command: &str,
        affected: &[usize],
        before: &State,
        after: &State,
        cleanup: bool,
    ) {
        let ids: Vec<_> = affected
            .iter()
            .map(|&n| self.sessions[n].id.as_str())
            .collect();
        let changes = diff(&before.files, &after.files);
        let unexpected: Vec<_> = [
            ("added", changes.added),
            ("changed", changes.changed),
            ("removed", changes.removed),
        ]
        .into_iter()
        .flat_map(|(kind, paths)| paths.into_iter().map(move |path| (kind, path)))
        .filter(|(kind, path)| {
            let shared_cleanup = cleanup
                && (*kind == "changed" && path == Path::new("codex/history.jsonl")
                    || *kind == "removed"
                        && path
                            .strip_prefix("codex/tui-thread-reference-capabilities")
                            .ok()
                            .and_then(Path::to_str)
                            .is_some_and(|name| ids.contains(&name)));
            !shared_cleanup && !expected(command, kind, path, &ids)
        })
        .collect();
        assert!(unexpected.is_empty(), "{command}: {unexpected:?}");
        let others = |state: &State| {
            let mut lines = state.index.clone();
            lines.retain(|line| !ids.iter().any(|id| line.contains(id)));
            lines
        };
        assert_eq!(others(before), others(after), "session_index.jsonl");
        for n in 0..self.sessions.len() {
            if !affected.contains(&n) {
                self.assert_untouched(n, affected, before, after);
            }
        }
    }

    /// Ignores only the `threads` rows that belong to `affected`.
    fn assert_untouched(&self, n: usize, affected: &[usize], before: &State, after: &State) {
        let Session { label, id, .. } = &self.sessions[n];
        assert_eq!(
            rollouts(&before.files, id),
            rollouts(&after.files, id),
            "rollout of {label}"
        );
        assert_eq!(before.index_of(id), after.index_of(id), "name of {label}");
        for table in before.rows[n].keys() {
            let kept = |state: &State| {
                let mut rows = state.rows[n].get(table).cloned().unwrap_or_default();
                rows.retain(|row| {
                    !affected.iter().any(|&a| {
                        let id = &self.sessions[a].id;
                        // A side chat's log lines can name its parent too, and go with the chat.
                        is_thread_row(table, row, id)
                            || table.ends_with(": logs") && row.contains(id)
                    })
                });
                rows
            };
            let (rows, now) = (kept(before), kept(after));
            if table.ends_with(": logs") {
                // The command may log about other sessions, but may not remove their lines.
                assert!(rows.iter().all(|row| now.contains(row)), "{label}: {table}");
            } else {
                assert!(rows == now, "rows of {label} changed in {table}");
            }
        }
    }

    fn assert_gone(&self, n: usize, before: &State, after: &State) {
        let Session { label, id, .. } = &self.sessions[n];
        assert!(rollouts(&after.files, id).is_empty(), "rollout of {label}");
        assert!(after.index_of(id).is_empty(), "name of {label}");
        let mut tables = before.rows[n].iter();
        assert!(
            tables.any(|(table, rows)| rows.iter().any(|row| is_thread_row(table, row, id))),
            "{label} had no row, so this proves nothing"
        );
        let mut left = after.rows[n].keys().cloned().collect::<Vec<_>>();
        left.retain(|table| !LEFTOVERS.iter().any(|known| table.ends_with(known)));
        assert!(left.is_empty(), "{label} still has rows in {left:?}");
    }

    /// If the delete that led to `after` left rows, records whether a second delete or a later run
    /// removes them.
    fn follow_leftovers(&self, affected: &[usize], after: &State) {
        if affected.iter().all(|&n| after.rows[n].is_empty()) {
            return println!("\nleftover rows: none, so no second delete");
        }
        let (output, _, _) = self.step("delete", affected);
        println!("\nleftover rows: second delete: {}", output.status);
        let folder = &self.sessions[affected[0]].folder;
        assert_answered(&self.exec(folder, &["Later run."]));
        let state = self.state();
        for &n in affected {
            print_list(
                &format!(
                    "leftover rows of {} after a later run (table, rows)",
                    self.sessions[n].label
                ),
                state.rows[n]
                    .iter()
                    .map(|(table, rows)| (table, rows.len())),
            );
        }
    }

    /// Deletes `affected[0]` and requires all of `affected` to be gone.
    fn delete(&self, affected: &[usize]) {
        let (output, before, after) = self.step("delete", affected);
        assert!(output.status.success());
        for &n in affected {
            self.assert_gone(n, &before, &after);
        }
        self.follow_leftovers(affected, &after);
    }

    /// Lets KLeaner plan the deletion of these sessions and, depending on `mode`, carry it out.
    fn executor(&self, mode: Mode, sessions: &[usize]) -> Answer {
        let ids: Vec<_> = sessions
            .iter()
            .map(|&n| self.sessions[n].id.as_str())
            .collect();
        executor::run(&self.sandbox, self.driver, "codex", &ids, mode, &[])
    }

    /// Selects `sessions` in KLeaner and requires exactly `affected` to be gone.
    fn execute(&self, sessions: &[usize], affected: &[usize]) {
        let before = self.state();
        let path = self.sandbox.root().join("codex/history.jsonl");
        let history = fs::read(&path).ok();
        let answer = self.executor(Mode::Execute, sessions);
        let after = self.state();
        self.show("delete", affected, &before, &after);
        self.check(
            "delete",
            affected,
            &before,
            &after,
            cfg!(target_os = "linux"),
        );
        if cfg!(target_os = "linux") {
            let expected = history.map(|bytes| {
                bytes
                    .split_inclusive(|&b| b == b'\n')
                    .filter(|line| {
                        !serde_json::from_slice::<serde_json::Value>(line).is_ok_and(|row| {
                            affected
                                .iter()
                                .any(|&n| row["session_id"] == self.sessions[n].id)
                        })
                    })
                    .flatten()
                    .copied()
                    .collect::<Vec<_>>()
            });
            assert_eq!(fs::read(path).ok(), expected, "history survivor bytes");
        }
        answer.assert_deleted(sessions.len());
        for &n in affected {
            self.assert_gone(n, &before, &after);
        }
    }

    fn resume(&self, n: usize, prompt: &str) -> process::RunOutput {
        let session = &self.sessions[n];
        self.bodies.lock().unwrap().clear();
        self.exec(&session.folder, &["resume", &session.id, prompt])
    }

    fn sent(&self, marker: &str) -> bool {
        let bodies = self.bodies.lock().unwrap();
        bodies.iter().any(|body| body.contains(marker))
    }

    fn assert_resumes(&self, n: usize) {
        assert_answered(&self.resume(n, "Continue."));
        assert!(
            self.sent(&self.sessions[n].marker),
            "the earlier conversation was not loaded"
        );
    }

    /// The last step of every case.
    fn finish(&self) {
        println!("\nmock requests: {:?}", self.mock.requests());
        self.isolated();
    }
}

fn assert_answered(output: &process::RunOutput) {
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Hello from mock."));
}

/// Starts the prompt of every side chat and occurs nowhere else.
const SIDE_PROMPT: &str = "Side marker-";

/// F12, set as the key back to the main conversation, because a side chat refuses `/exit`. The
/// default, Ctrl+/, depends on the keyboard layout.
const LEAVE_SIDE: &str = "\x1b[24~";

/// Answers the interactive folder question in advance, in the sandbox only.
fn trust(sandbox: &Sandbox) -> String {
    let folders = ["one", "two"].map(|name| {
        let folder = sandbox.root().join("project").join(name);
        format!("'{}' = {{ trust_level = \"trusted\" }}", folder.display())
    });
    format!("projects = {{ {} }}\n", folders.join(", "))
}

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;

#[test]
#[ignore]
fn codex_single_session_delete() {
    let lab = Lab::trio(|_| String::new());
    // The plan's spelling. It must fail without touching A.
    let before = lab.state();
    let session = &lab.sessions[A];
    let output = lab.codex(
        &session.folder,
        &["delete", "--force", "--no-daemon", &session.id],
    );
    assert!(!output.status.success(), "the subcommand took --no-daemon");
    lab.assert_untouched(A, &[], &before, &lab.state());

    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    let before = lab.state();
    let output = lab.resume(A, "Continue.");
    print_diff("resume A", &before.files, &lab.state().files);
    println!("resume of deleted A: {}", output.status);
    assert!(!lab.sent(&session.marker), "deleted conversation was sent");
    lab.finish();
}

#[test]
#[ignore]
fn codex_archive_unarchive_delete() {
    let lab = Lab::trio(|_| String::new());
    let id = &lab.sessions[A].id;
    let assert_in = |state: &State, folder: &str| {
        let files = rollouts(&state.files, id);
        assert!(!files.is_empty() && files.keys().all(|path| path.starts_with(folder)));
    };
    let (output, before, archived) = lab.step("archive", &[A]);
    assert!(output.status.success());
    assert_in(&archived, "codex/archived_sessions");
    let (output, _, active) = lab.step("unarchive", &[A]);
    assert!(output.status.success());
    assert_in(&active, "codex/sessions");
    let content = |state: &State| {
        let files = rollouts(&state.files, id);
        files.values().map(|e| format!("{e:?}")).collect::<Vec<_>>()
    };
    assert_eq!(content(&before), content(&active));
    lab.assert_resumes(A);

    let (output, _, archived) = lab.step("archive", &[A]);
    assert!(output.status.success());
    assert_in(&archived, "codex/archived_sessions");
    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_missing_rollout() {
    let lab = Lab::trio(|_| String::new());
    let files = snapshot(lab.sandbox.root()).unwrap();
    let paths = rollouts(&files, &lab.sessions[A].id);
    assert!(!paths.is_empty());
    for path in paths.keys() {
        let (full, metadata) = inside(&lab.sandbox, path).unwrap();
        assert!(metadata.is_file());
        fs::remove_file(full).unwrap();
    }
    let (output, before, after) = lab.step("delete", &[A]);
    println!("delete with a missing rollout: {}", output.status);
    if output.status.success() {
        lab.assert_gone(A, &before, &after);
        lab.follow_leftovers(&[A], &after);
    }
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_custom_sqlite_home() {
    let lab = Lab::trio(|sandbox| {
        let folder = sandbox.root().join("custom-sqlite");
        fs::create_dir(&folder).unwrap();
        format!("sqlite_home = '{}'\n", folder.display())
    });
    let files = snapshot(lab.sandbox.root()).unwrap();
    let databases: Vec<_> = files
        .keys()
        .filter(|path| path.extension().is_some_and(|e| e == "sqlite"))
        .collect();
    print_list("databases", &databases);
    assert!(!databases.is_empty());
    // The setting wins over the harness's CODEX_SQLITE_HOME.
    assert!(databases.iter().all(|p| p.starts_with("custom-sqlite")));
    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    lab.finish();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "pinned Codex in the disposable provider container"]
fn codex_custom_log_location_matches_the_cleanup_scope() {
    let mut lab = Lab::new(
        |sandbox| {
            let logs = sandbox.root().join("custom-logs");
            fs::create_dir(&logs).unwrap();
            format!("log_dir = '{}'\n", logs.display())
        },
        |_| None,
    );
    crate::pinned_provider_version(&lab.sandbox, "codex", "codex-cli 0.180.0");
    lab.create("target", "one", &[]);
    let root = lab.sandbox.root();
    let files = snapshot(root).unwrap();
    assert!(files.contains_key(Path::new("sqlite/turn_metadata_1.sqlite")));
    let locations: Vec<_> = files
        .keys()
        .filter(|path| path.ends_with("logs_2.sqlite"))
        .collect();
    assert_eq!(locations, [&PathBuf::from("custom-logs/logs_2.sqlite")]);
    let id = "aaaaaaaa-0000-4000-8000-000000000001";
    let history = serde_json::json!({"session_id":id,"ts":1,"text":"old prompt"});
    fs::write(root.join("codex/history.jsonl"), format!("{history}\n")).unwrap();
    let markers = root.join("codex/tui-thread-reference-capabilities");
    fs::create_dir_all(&markers).unwrap();
    fs::write(markers.join(id), "").unwrap();
    let database = root.join("custom-logs/logs_2.sqlite");
    let duplicate = root.join("sqlite/logs_2.sqlite");
    let open = || {
        rusqlite::Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap()
    };
    let db = open();
    seed_log_for_repair(&db, id, 1);
    db.execute(
        "INSERT INTO logs(ts, ts_nanos, level, target, thread_id, feedback_log_body)
         VALUES(1, 0, 'INFO', 'body-only control', ?1, ?2)",
        [&lab.sessions[A].id, id],
    )
    .unwrap();
    let neighbour = db.last_insert_rowid();
    db.execute("VACUUM INTO ?1", [duplicate.to_str().unwrap()])
        .unwrap();
    drop(db);
    let other_home = fs::read(&duplicate).unwrap();
    let transcript = lab.state().files;
    executor::run(
        &lab.sandbox,
        Driver::Executor,
        "codex",
        &[id],
        Mode::CleanOrphans,
        &[],
    )
    .assert_deleted(1);
    assert_eq!(fs::read(&duplicate).unwrap(), other_home);
    assert_eq!(
        rollouts(&lab.state().files, &lab.sessions[A].id),
        rollouts(&transcript, &lab.sessions[A].id)
    );
    let count = open()
        .query_row("SELECT count(*) FROM logs WHERE thread_id=?1", [id], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    let other: (String, String) = open()
        .query_row(
            "SELECT thread_id, feedback_log_body FROM logs WHERE id=?1",
            [neighbour],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(other, (lab.sessions[A].id.clone(), id.into()));
    lab.finish();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "pinned Codex in a disposable provider container"]
fn codex_executor_keeps_native_delete_with_optional_storage_errors() {
    for malformed_index in [true, false] {
        let mut lab = Lab::new(trust, |_| None);
        lab.create("target", "one", &[]);
        lab.create("survivor", "one", &[]);
        let root = lab.sandbox.root();
        let index = root.join("codex/session_index.jsonl");
        let survivor = &lab.sessions[B].id;
        let line =
            serde_json::json!({"id":survivor,"thread_name":"survivor","updated_at":"2026-12-30"})
                .to_string();
        let extra = root.join("sqlite/turn_metadata_1.sqlite");
        if malformed_index {
            fs::write(&index, format!("{line}\nnot valid json\n")).unwrap();
        } else {
            let db = rusqlite::Connection::open(&extra).unwrap();
            db.execute_batch("CREATE TABLE fixture_extra(value TEXT); INSERT INTO fixture_extra VALUES('survives')").unwrap();
        }
        let before = lab.state();
        let answer = lab.executor(Mode::Execute, &[A]);
        answer.assert_deleted(1);
        let after = lab.state();
        lab.assert_gone(A, &before, &after);
        lab.assert_untouched(B, &[A], &before, &after);
        if malformed_index {
            assert!(
                fs::read_to_string(&index)
                    .unwrap()
                    .lines()
                    .any(|row| row == line)
            );
        } else {
            let count: i64 = rusqlite::Connection::open(&extra)
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM fixture_extra WHERE value='survives'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
            assert!(
                answer
                    .leftovers
                    .iter()
                    .any(|left| left.contains("unverified Codex database schema"))
            );
        }
        lab.finish();
    }
}

/// C's project folder is gone. KLeaner deletes C; D, from the same folder, stays.
#[test]
#[ignore]
fn codex_executor_deletes_a_session_without_its_folder() {
    let mut lab = Lab::trio(|_| String::new());
    lab.create("D", "two", &[]);
    lab.isolated();
    let folder = lab.sessions[C].folder.clone();
    let gone = lab.sandbox.guard().check(&folder).unwrap();
    fs::remove_dir_all(gone).unwrap();
    lab.execute(&[C], &[C]);
    assert!(!folder.exists(), "the project folder came back");
    lab.assert_resumes(A);
    lab.assert_resumes(B);
    // Only to resume D: Codex starts in that folder.
    fs::create_dir(&folder).unwrap();
    lab.assert_resumes(3);
    lab.finish();
}

/// The Codex home and the project folder have spaces and Unicode in their paths.
#[test]
#[ignore]
fn codex_executor_handles_spaces_and_unicode() {
    let sandbox = Sandbox::named(" š č 東 ").unwrap();
    let mut lab = Lab::within(sandbox, |_| String::new(), |_| None);
    let name = "my project š č 東";
    fs::create_dir(lab.sandbox.root().join("project").join(name)).unwrap();
    lab.create("A", name, &[]);
    lab.create("B", name, &[]);
    lab.isolated();
    let home = lab.sandbox.root().join("codex");
    for path in [&home, &lab.sessions[A].folder] {
        let path = path.to_str().unwrap();
        assert!(path.contains(" š č 東 "), "{path}");
    }
    let id = &lab.sessions[A].id;
    let content = |state: &State| {
        let files = rollouts(&state.files, id);
        files.values().map(|e| format!("{e:?}")).collect::<Vec<_>>()
    };
    let mut before = lab.state();
    for (mode, status, folder) in [
        (Mode::Archive, "Archived", "codex/archived_sessions"),
        (Mode::Unarchive, "Unarchived", "codex/sessions"),
    ] {
        let answer = lab.executor(mode, &[A]);
        let after = lab.state();
        lab.report("archive", &[A], &before, &after);
        answer.assert_all(status, 1);
        let files = rollouts(&after.files, id);
        assert!(!files.is_empty() && files.keys().all(|path| path.starts_with(folder)));
        assert_eq!(content(&before), content(&after));
        before = after;
    }
    lab.assert_resumes(A);
    lab.execute(&[A], &[A]);
    lab.assert_resumes(B);
    lab.finish();
}

/// Makes the session delegate to a child, and that child to a grandchild. Asks for no other tool.
fn delegate(body: &str) -> Option<String> {
    const NAMESPACE: &str = "multi_agent_v1";
    if !body.contains(r#""spawn_agent""#) {
        return None;
    }
    let (role, next) = [("Session", "Child"), ("Child", "Grandchild")]
        .into_iter()
        .find(|(role, _)| body.contains(&format!("{role} marker-")))?;
    let start = body.find(&format!("{role} marker-"))? + role.len() + 1;
    let marker = body.get(start..start + "marker-P-0123456789abcdef".len())?;
    let (spawn, wait) = (format!("call_spawn_{role}"), format!("call_wait_{role}"));
    if !body.contains(&spawn) {
        let input = format!(r#"{{"message":"{next} {marker}"}}"#);
        return Some(mock::function_call(
            &spawn,
            NAMESPACE,
            "spawn_agent",
            &input,
        ));
    }
    if body.contains(&wait) {
        return None;
    }
    // The spawn result is JSON inside a JSON string.
    let (_, rest) = body.split_once(r#"agent_id\":\""#)?;
    let id = rest.get(..36).filter(|id| is_session_id(id))?;
    let input = format!(r#"{{"targets":["{id}"],"timeout_ms":60000}}"#);
    Some(mock::function_call(&wait, NAMESPACE, "wait_agent", &input))
}

#[test]
fn delegate_spawns_then_waits() {
    let marker = "marker-P-0123456789abcdef";
    let id = "00000000-0000-4000-8000-00000000000a";
    let tools = r#""name":"spawn_agent""#;
    let session = format!("{tools} Session {marker}");
    assert!(delegate(&format!("Session {marker}")).is_none());
    assert!(delegate(&format!("{tools} Grandchild {marker}")).is_none());
    assert!(
        delegate(&session)
            .unwrap()
            .contains(&format!("Child {marker}"))
    );
    let spawned = format!(r#"{session} call_spawn_Session Child {marker} {{\"agent_id\":\"{id}\""#);
    let wait = delegate(&spawned).unwrap();
    assert!(wait.contains("wait_agent") && wait.contains(id));
    assert!(delegate(&format!("{spawned} call_wait_Session")).is_none());
}

/// P with a child and a grandchild (0 to 2), then B (3), which has relatives of its own.
fn nested() -> Lab {
    let mut lab = Lab::new(|_| "agents.max_depth = 2\n".to_owned(), delegate);
    let threads = lab.create("P", "one", &[]);
    let Session { marker, folder, .. } = &lab.sessions[0];
    let (marker, folder) = (marker.clone(), folder.clone());
    for role in ["Child", "Grandchild"] {
        let marker = format!("{role} {marker}");
        // A parent's rollout quotes the prompt it sent, and the parent is already known.
        let own: Vec<_> = threads
            .iter()
            .filter(|(id, path)| {
                lab.sessions.iter().all(|s| s.id != *id) && lab.read(path).contains(&marker)
            })
            .collect();
        let [(id, _)] = own.as_slice() else {
            panic!("not produced: {role}, rollouts {threads:?}");
        };
        let id = id.clone();
        lab.add(role, id, marker, folder.clone());
    }
    // Not a relative of P. It delegates too, so its own children must also survive.
    let others = lab.create("B", "one", &[]);
    let known: Vec<_> = lab.sessions.iter().map(|s| s.id.clone()).collect();
    for (id, _) in others.into_iter().filter(|(id, _)| !known.contains(id)) {
        lab.add("agent of B", id.clone(), id, folder.clone());
    }
    lab.isolated();
    let edges = lab.state().rows[0]
        .iter()
        .filter(|(table, _)| table.ends_with(": thread_spawn_edges"))
        .flat_map(|(_, rows)| rows.clone())
        .collect::<Vec<_>>();
    print_list("spawn edges of P", edges);
    lab
}

#[test]
#[ignore]
fn codex_executor_deletes_one_and_many() {
    deletes_one_and_many(Driver::Executor);
}

#[test]
#[ignore]
#[cfg(windows)]
fn codex_gui_deletes_one_and_many() {
    deletes_one_and_many(Driver::Window);
}

fn deletes_one_and_many(driver: Driver) {
    let mut lab = Lab::trio(|_| String::new());
    lab.driver = driver;
    lab.create("D", "two", &[]);
    lab.execute(&[A], &[A]);
    lab.execute(&[B, 3], &[B, 3]);
    lab.assert_resumes(C);
    lab.finish();
}

#[test]
#[ignore]
fn codex_executor_deletes_nested_subagents() {
    let lab = nested();
    lab.execute(&[0], &[0, 1, 2]);
    lab.assert_resumes(3);
    lab.finish();
}

/// The preview is blocked if the path in Codex's database does not match the session file.
#[test]
#[ignore]
fn codex_executor_deletes_an_archived_session() {
    let lab = Lab::trio(|_| String::new());
    for command in ["archive", "unarchive", "archive"] {
        let (output, _, _) = lab.step(command, &[A]);
        assert!(output.status.success());
        let answer = lab.executor(Mode::Preview, &[A]);
        assert!(answer.blocked.is_empty(), "after {command}: {answer:?}");
    }
    lab.execute(&[A], &[A]);
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    lab.finish();
}

/// A is closed in the preview and open when its turn comes.
#[test]
#[ignore]
fn codex_executor_skips_a_locked_session() {
    delete_with_another_locked_session(false);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn codex_executor_deletes_when_another_session_is_open_before_preview() {
    delete_with_another_locked_session(true);
}

fn delete_with_another_locked_session(open_before_preview: bool) {
    let held = Arc::new(AtomicBool::new(false));
    let holding = Arc::clone(&held);
    let mut lab = Lab::new(
        |_| String::new(),
        move |body| {
            if body.contains("Hold the session.") && !holding.swap(true, Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(40));
            }
            None
        },
    );
    lab.create("A", "one", &[]);
    lab.create("B", "one", &[]);
    lab.isolated();
    let before = lab.state();
    let answer = thread::scope(|scope| {
        let pause = || thread::sleep(Duration::from_millis(50));
        let start_preview = || scope.spawn(|| lab.executor(Mode::Wait, &[A, B]));
        let await_preview = |executor: &std::thread::ScopedJoinHandle<'_, Answer>| {
            while !executor.is_finished() && !executor::is_planned(&lab.sandbox) {
                pause();
            }
            assert!(
                executor::is_planned(&lab.sandbox),
                "the executor made no plan"
            );
        };
        let mut executor = (!open_before_preview).then(start_preview);
        if let Some(executor) = &executor {
            await_preview(executor);
        }
        #[cfg(windows)]
        let run = scope.spawn(|| lab.resume(A, "Hold the session."));
        // Start by the installed name as a user would. The pinned runner's
        // /proc/self/fd/N exec path gives comm a number, an unknown writer.
        #[cfg(target_os = "linux")]
        let run = scope.spawn(|| {
            let session = &lab.sessions[A];
            process::run_watched(
                &lab.sandbox,
                &session.folder,
                "codex",
                &[
                    "--no-daemon",
                    "exec",
                    "--skip-git-repo-check",
                    "--sandbox",
                    "read-only",
                    "resume",
                    &session.id,
                    "Hold the session.",
                ],
                Duration::from_secs(90),
                &[("KLEANER_MOCK_API_KEY", "mock-key")],
                |_| {},
            )
            .unwrap()
        });
        while !held.load(Ordering::Relaxed) {
            assert!(!run.is_finished(), "the session never reached the mock");
            pause();
        }
        let executor = executor.take().unwrap_or_else(start_preview);
        await_preview(&executor);
        executor::go(&lab.sandbox);
        assert_answered(&run.join().unwrap());
        executor.join().unwrap()
    });
    let after = lab.state();
    lab.show("delete", &[B], &before, &after);
    assert_eq!(answer.results.len(), 2, "{answer:?}");
    let status = |n: usize| {
        answer
            .results
            .iter()
            .find(|[subject, _, _]| *subject == lab.sessions[n].id)
            .unwrap()
    };
    assert_eq!(status(A)[1], "Skipped", "{answer:?}");
    assert!(status(A)[2].contains("it is open"), "{answer:?}");
    assert_eq!(status(B)[1], "Deleted", "{answer:?}");
    assert!(!rollouts(&after.files, &lab.sessions[A].id).is_empty());
    lab.assert_gone(B, &before, &after);
    lab.assert_resumes(A);
    // Closed again, it can go.
    lab.execute(&[A], &[A]);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_nested_subagents() {
    let lab = nested();
    lab.delete(&[0, 1, 2]);
    lab.assert_resumes(3);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_forked_subagent() {
    const CHILD_PROMPT: &str = "Forked child proof.";
    let spawned = AtomicBool::new(false);
    let mut lab = Lab::new(
        |_| "agents.max_depth = 1\n".to_owned(),
        move |body| {
            if !body.contains(r#""spawn_agent""#) || !body.contains("Session marker-P-") {
                return None;
            }
            if !spawned.swap(true, Ordering::Relaxed) {
                return Some(mock::function_call(
                    "call_spawn_fork",
                    "multi_agent_v1",
                    "spawn_agent",
                    &format!(r#"{{"message":"{CHILD_PROMPT}","fork_context":true}}"#),
                ));
            }
            if body.contains("call_wait_fork") {
                return None;
            }
            let (_, rest) = body.split_once(r#"agent_id\":\""#)?;
            let id = rest.get(..36).filter(|id| is_session_id(id))?;
            Some(mock::function_call(
                "call_wait_fork",
                "multi_agent_v1",
                "wait_agent",
                &format!(r#"{{"targets":["{id}"],"timeout_ms":60000}}"#),
            ))
        },
    );
    let threads = lab.create("P", "one", &[]);
    let parent = &lab.sessions[0];
    let children: Vec<_> = threads.iter().filter(|(id, _)| *id != parent.id).collect();
    let [(id, path)] = children.as_slice() else {
        panic!("expected one forked child, found {threads:?}");
    };
    let text = lab.read(path);
    let header: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let payload = &header["payload"];
    assert_eq!(header["type"], "session_meta");
    assert_eq!(payload["id"], id.as_str());
    assert_eq!(payload["forked_from_id"], parent.id.as_str());
    let nested = &payload["source"]["subagent"]["thread_spawn"]["parent_thread_id"];
    let direct = &payload["parent_thread_id"];
    assert!(nested == parent.id.as_str() || direct == parent.id.as_str());
    for link in [nested, direct] {
        assert!(link.is_null() || link == parent.id.as_str());
    }
    println!("forked child {id}: parent and fork source {}", parent.id);
    lab.add(
        "forked child",
        id.clone(),
        CHILD_PROMPT.into(),
        parent.folder.clone(),
    );
    lab.create("B", "two", &[]);
    lab.isolated();
    let before = lab.state();
    let output = lab.act("delete", 0);
    let after = lab.state();
    if output.status.success() {
        lab.report("delete", &[0, 1], &before, &after);
        lab.assert_gone(0, &before, &after);
        lab.assert_gone(1, &before, &after);
        lab.follow_leftovers(&[0, 1], &after);
    } else {
        lab.report("refused delete", &[0, 1], &before, &after);
        lab.assert_untouched(0, &[], &before, &after);
        lab.assert_untouched(1, &[], &before, &after);
        println!("trying child first, then parent");
        lab.delete(&[1]);
        lab.delete(&[0]);
    }
    lab.assert_resumes(2);
    lab.finish();
}

#[test]
#[ignore]
fn codex_dump_open_writer_lock() {
    let mut lab = Lab::new(trust, |_| None);
    #[cfg(target_os = "linux")]
    let dump = |lab: &Lab, _: &Path, id: &str| {
        let mut inventory = crate::model::Inventory {
            sessions: vec![crate::model::Session::new(id.into())],
            ..Default::default()
        };
        crate::proc::Processes::read()
            .set_codex_states(Some(&lab.sandbox.root().join("codex")), &mut inventory);
        format!("{:?}", inventory.sessions[0].state).to_lowercase()
    };
    #[cfg(windows)]
    let dump = |lab: &Lab, folder: &Path, id: &str| {
        let output = process::run_in(
            &lab.sandbox,
            folder,
            "kleaner",
            &["--dump"],
            Duration::from_secs(30),
            &[],
        )
        .unwrap();
        assert!(!output.timed_out && output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let prefix = format!("session {id}: ");
        let lines: Vec<_> = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix(&prefix))
            .collect();
        let [line] = lines.as_slice() else {
            panic!("expected one dump line for sandbox session {id}");
        };
        let state = line.split(',').next().unwrap();
        println!("sandbox session {id}: {state}");
        state.to_owned()
    };
    let mut open_id = None;
    lab.record("A", "one", |lab, folder, prompt| {
        lab.terminal_before_exit(folder, &[prompt], || {
            assert!(lab.sent(prompt));
            let locks = Path::new("codex/thread-writer-locks");
            let (locks, _) = inside(&lab.sandbox, locks).unwrap();
            let ids: Vec<_> = fs::read_dir(locks)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter_map(|name| name.strip_suffix(".lock").map(str::to_owned))
                .filter(|id| is_session_id(id))
                .collect();
            let [id] = ids.as_slice() else {
                panic!("expected one sandbox writer lock, found {ids:?}");
            };
            assert_eq!(dump(lab, folder, id), "alive");
            open_id = Some(id.clone());
        });
    });
    let session = &lab.sessions[0];
    assert_eq!(open_id.as_deref(), Some(session.id.as_str()));
    let closed = dump(&lab, &session.folder, &session.id);
    assert!(matches!(closed.as_str(), "dead" | "unknown"));
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_fork() {
    let mut lab = Lab::new(|_| String::new(), |_| None);
    lab.create("A", "one", &[]);
    let id = lab.sessions[A].id.clone();
    lab.create("F", "one", &["fork", &id]);
    lab.isolated();
    let (output, before, after) = lab.step("delete", &[A]);
    println!("delete of a forked session: {}", output.status);
    if output.status.success() {
        lab.assert_gone(A, &before, &after);
    } else {
        lab.assert_untouched(A, &[], &before, &after);
    }
    lab.assert_resumes(1);
    assert!(
        lab.sent(&lab.sessions[A].marker),
        "the fork lost its history"
    );
    if !output.status.success() {
        lab.delete(&[1]);
        lab.assert_resumes(A);
        lab.delete(&[A]);
    }
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_of_running_session() {
    let held = Arc::new(AtomicBool::new(false));
    let holding = Arc::clone(&held);
    let mut lab = Lab::new(
        |_| String::new(),
        move |body| {
            if body.contains("Hold the session.") {
                holding.store(true, Ordering::Relaxed);
                thread::sleep(Duration::from_secs(25));
            }
            None
        },
    );
    lab.create("A", "one", &[]);
    lab.create("B", "one", &[]);
    lab.isolated();
    let before = lab.state();
    thread::scope(|scope| {
        let run = scope.spawn(|| lab.resume(A, "Hold the session."));
        while !held.load(Ordering::Relaxed) {
            assert!(!run.is_finished(), "the session never reached the mock");
            thread::sleep(Duration::from_millis(50));
        }
        let output = lab.act("delete", A);
        assert!(!output.status.success(), "deleted a running session");
        assert_answered(&run.join().unwrap());
    });
    lab.report("refused delete", &[A], &before, &lab.state());
    lab.assert_resumes(A);
    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_of_compressed_session() {
    // The delay gives Codex's background compression time to finish.
    let mut lab = Lab::new(
        |_| String::new(),
        |_| {
            thread::sleep(Duration::from_secs(3));
            None
        },
    );
    lab.create("A", "one", &[]);
    let files = snapshot(lab.sandbox.root()).unwrap();
    let paths = rollouts(&files, &lab.sessions[A].id);
    let [path] = paths.keys().collect::<Vec<_>>()[..] else {
        panic!("expected one rollout, found {paths:?}");
    };
    // Codex compresses rollouts that are a week old. Only the timestamp is changed here.
    let (full, metadata) = inside(&lab.sandbox, path).unwrap();
    assert!(metadata.is_file());
    fs::OpenOptions::new()
        .write(true)
        .open(&full)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60))
        .unwrap();
    lab.create("B", "one", &["--enable", "local_thread_store_compression"]);
    assert!(
        !full.exists() && full.with_extension("jsonl.zst").exists(),
        "not produced: Codex did not compress the rollout"
    );
    lab.isolated();
    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.finish();
}

/// A and B have the same attached image. Each delete takes only its own session's copy, and the
/// user's image file stays.
#[test]
#[ignore]
fn codex_executor_deletes_sessions_with_an_image() {
    let mut lab = Lab::new(|_| String::new(), |_| None);
    let image = lab.sandbox.root().join("project/one/image.png");
    fs::write(&image, include_bytes!("../../assets/icon.png")).unwrap();
    let args = ["--image", image.to_str().unwrap(), "--"];
    lab.create("A", "one", &args);
    lab.create("B", "one", &args);
    lab.isolated();

    const URL: &str = "data:image/png;base64,";
    assert!(lab.sent(URL), "the image did not reach the model");
    let state = lab.state();
    let mut rollout = rollouts(&state.files, &lab.sessions[A].id).into_keys();
    let text = lab.read(rollout.next().unwrap());
    let start = text.find(URL).expect("the rollout has no image") + URL.len();
    let data = text[start..].split('"').next().unwrap();
    println!("image in the rollout: {} characters", data.len());
    let part = &data[data.len() / 2..][..60];
    // Copies of the image, as text or as the same file.
    let own = Path::new("project/one/image.png");
    let copies = |title: &str, state: &State, owners: &[usize]| {
        let mut found = mentions(lab.sandbox.root(), &state.files, part);
        let same = state
            .files
            .iter()
            .filter(|(path, entry)| *path != own && **entry == state.files[own]);
        found.extend(same.map(|(path, _)| (path.clone(), "same file")));
        print_list(title, &found);
        assert_eq!(found.len(), owners.len());
        for &n in owners {
            let id = &lab.sessions[n].id;
            assert!(found.iter().any(|(path, _)| {
                path.starts_with("codex/sessions") && path.to_string_lossy().contains(id.as_str())
            }));
        }
    };
    copies("copies of the image before the deletes", &state, &[A, B]);
    lab.execute(&[A], &[A]);
    let state = lab.state();
    copies("copies of the image after the delete of A", &state, &[B]);
    lab.assert_resumes(B);
    assert!(lab.sent(part), "B lost its image");
    lab.execute(&[B], &[B]);
    copies("copies of the image after both deletes", &lab.state(), &[]);
    lab.finish();
}

#[test]
#[ignore]
fn codex_interactive_session_delete() {
    let mut lab = Lab::new(trust, |_| None);
    for label in ["A", "B"] {
        lab.record(label, "one", |lab, folder, prompt| {
            lab.terminal(folder, &[prompt]);
        });
    }
    lab.isolated();
    lab.show_history("before the delete", &[A, B]);
    let before = lab.state();
    for session in &lab.sessions {
        assert_eq!(before.index_of(&session.id).len(), 1, "{}", session.label);
    }
    let output = lab.act("delete", A);
    let after = lab.state();
    lab.show("delete", &[A], &before, &after);
    // Interactive leftovers are new ground, so record everything before a check can fail.
    lab.assert_resumes(B);
    assert!(output.status.success());
    lab.check("delete", &[A], &before, &after, false);
    lab.assert_gone(A, &before, &after);
    lab.follow_leftovers(&[A], &after);
    lab.finish();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "pinned Codex in the disposable provider container"]
fn codex_executor_cleans_interactive_history_and_marker() {
    let mut lab = Lab::new(trust, |_| None);
    crate::pinned_provider_version(&lab.sandbox, "codex", "codex-cli 0.180.0");
    for label in ["target", "survivor"] {
        lab.record(label, "one", |lab, folder, prompt| {
            lab.terminal(folder, &[prompt])
        });
    }
    let root = lab.sandbox.root().join("codex");
    let target = &lab.sessions[A].id;
    let other = &lab.sessions[B].id;
    let remaining = |name: &str, key: &str| {
        let input = fs::read(root.join(name)).unwrap();
        let mut bytes = Vec::new();
        let mut matched = 0;
        for line in input.split_inclusive(|&b| b == b'\n') {
            let row: serde_json::Value = serde_json::from_slice(line).unwrap();
            if row[key] == target.as_str() {
                matched += 1;
            } else {
                bytes.extend_from_slice(line);
            }
        }
        assert!(matched > 0 && !bytes.is_empty());
        bytes
    };
    let history = remaining("history.jsonl", "session_id");
    let index = remaining("session_index.jsonl", "id");
    let markers = root.join("tui-thread-reference-capabilities");
    assert!(markers.join(target).exists() && markers.join(other).exists());
    lab.executor(Mode::Execute, &[A]).assert_deleted(1);
    assert_eq!(fs::read(root.join("history.jsonl")).unwrap(), history);
    assert_eq!(fs::read(root.join("session_index.jsonl")).unwrap(), index);
    assert!(!markers.join(target).exists());
    assert_eq!(fs::read(markers.join(other)).unwrap(), b"");
    lab.assert_resumes(B);
    lab.finish();
}

/// Interactive sessions have a name in `session_index.jsonl`, which must stay.
#[test]
#[ignore]
fn codex_executor_archives_an_interactive_session() {
    archives_an_interactive_session(Driver::Executor);
}

#[test]
#[ignore]
#[cfg(windows)]
fn codex_gui_archives_an_interactive_session() {
    archives_an_interactive_session(Driver::Window);
}

fn archives_an_interactive_session(driver: Driver) {
    let mut lab = Lab::new(trust, |_| None);
    lab.driver = driver;
    for label in ["A", "B"] {
        lab.record(label, "one", |lab, folder, prompt| {
            lab.terminal(folder, &[prompt]);
        });
    }
    lab.isolated();
    let id = &lab.sessions[A].id;
    // Seed credentials after interactive startup. A synthetic auth file
    // changes Codex's startup and can prevent it from naming the sessions.
    #[cfg(target_os = "linux")]
    fs::write(
        lab.sandbox.root().join("codex/auth.json"),
        br#"{"fixture":"kleaner-planted-secret"}"#,
    )
    .unwrap();
    let start = lab.state();
    assert_eq!(start.index_of(id).len(), 1, "not an interactive session");
    let content = |state: &State| {
        let files = rollouts(&state.files, id);
        files.values().map(|e| format!("{e:?}")).collect::<Vec<_>>()
    };
    let mut before = start;
    for (mode, status, folder) in [
        (Mode::Archive, "Archived", "codex/archived_sessions"),
        (Mode::Unarchive, "Unarchived", "codex/sessions"),
        (Mode::Archive, "Archived", "codex/archived_sessions"),
    ] {
        let answer = lab.executor(mode, &[A]);
        let after = lab.state();
        lab.report("archive", &[A], &before, &after);
        answer.assert_all(status, 1);
        let files = rollouts(&after.files, id);
        assert!(!files.is_empty() && files.keys().all(|path| path.starts_with(folder)));
        assert_eq!(content(&before), content(&after));
        assert_eq!(before.index_of(id), after.index_of(id));
        before = after;
        if mode == Mode::Unarchive {
            lab.assert_resumes(A);
            before = lab.state();
        }
    }
    lab.assert_resumes(B);
    lab.execute(&[A], &[A]);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_side_chat() {
    let mut lab = Lab::new(
        |sandbox| {
            let key = "tui.keymap.global.toggle_side_conversation = \"f12\"\n";
            trust(sandbox) + key
        },
        |_| None,
    );
    let marker = format!("marker-side-{:016x}", RandomState::new().hash_one("side"));
    let command = format!("/side Side {marker}");
    assert!(command.contains(SIDE_PROMPT));
    let threads = lab.record("A", "one", |lab, folder, prompt| {
        lab.terminal(folder, &[prompt, &command, LEAVE_SIDE]);
    });
    let Session { id, folder, .. } = &lab.sessions[A];
    let side: Vec<_> = threads.iter().filter(|(other, _)| other != id).collect();
    let [(side, _)] = side.as_slice() else {
        panic!("not produced: a saved side chat, rollouts {threads:?}");
    };
    let folder = folder.clone();
    lab.add("side chat", side.clone(), marker, folder);
    lab.isolated();
    let (output, before, after) = lab.step("delete", &[A]);
    println!("delete of a session with a side chat: {}", output.status);
    if output.status.success() {
        lab.assert_gone(A, &before, &after);
        lab.follow_leftovers(&[A], &after);
    } else {
        lab.assert_untouched(A, &[], &before, &after);
        lab.execute(&[A], &[A, 1]);
    }
    lab.finish();
}

/// Records whether `--no-daemon` keeps a delete away from a server that has the session open.
#[test]
#[ignore]
fn codex_delete_while_a_server_runs() {
    // Codex does not discover a server when either side is elevated.
    #[cfg(windows)]
    const ELEVATED: &str = "([Security.Principal.WindowsPrincipal]\
        [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(544)";
    let mut lab = Lab::new(|_| String::new(), |_| None);
    lab.create("A", "one", &[]);
    lab.create("B", "one", &[]);
    lab.isolated();
    #[cfg(windows)]
    let elevated = process::run(
        &lab.sandbox,
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ELEVATED],
        Duration::from_secs(30),
    )
    .unwrap();
    #[cfg(target_os = "linux")]
    let elevated = String::from("False");
    #[cfg(windows)]
    let elevated = String::from_utf8_lossy(&elevated.stdout).trim().to_owned();
    println!("\nelevated terminal: {elevated}");
    let before = lab.state();
    lab.bodies.lock().unwrap().clear();
    let Session {
        id, marker, folder, ..
    } = &lab.sessions[A];
    let control = lab.sandbox.root().join("codex/app-server-control");
    let socket = control.join("app-server-control.sock");
    // The harness returns from each command only when it can read the whole sandbox, so after the
    // server's end. That is why the steps are spaced by time and run in threads.
    let (server, own, shared, explicit) = thread::scope(|scope| {
        let pause = |seconds| thread::sleep(Duration::from_secs(seconds));
        let server = scope.spawn(|| {
            process::run_in(
                &lab.sandbox,
                folder,
                "codex",
                &["app-server", "--listen", "unix://"],
                Duration::from_secs(55),
                &[("KLEANER_MOCK_API_KEY", "mock-key")],
            )
            .unwrap()
        });
        while fs::symlink_metadata(&socket).is_err() {
            assert!(!server.is_finished(), "not produced: a running server");
            thread::sleep(Duration::from_millis(50));
        }
        let load = scope.spawn(|| {
            let args = ["exec", "--remote", "unix://", "resume", id, "Continue."];
            lab.codex(folder, &args)
        });
        while !lab.sent(marker) {
            assert!(!load.is_finished(), "the server never resumed A");
            thread::sleep(Duration::from_millis(50));
        }
        pause(5);
        #[cfg(target_os = "linux")]
        {
            let answer = lab.executor(Mode::Execute, &[B]);
            assert!(
                !answer.blocked.is_empty() && answer.results.is_empty(),
                "{answer:?}"
            );
        }
        let own = scope.spawn(|| lab.act("delete", A));
        pause(10);
        // The control: without the flag, Codex uses the server in this sandbox's CODEX_HOME.
        let shared = scope.spawn(|| lab.codex(folder, &["delete", "--force", id]));
        pause(10);
        // Shows whether the server itself can delete A, if the control did not reach it.
        let explicit = scope.spawn(|| {
            let args = ["delete", "--remote", "unix://", "--force", id];
            lab.codex(folder, &args)
        });
        assert_answered(&load.join().unwrap());
        (
            server.join().unwrap(),
            own.join().unwrap(),
            shared.join().unwrap(),
            explicit.join().unwrap(),
        )
    });
    println!(
        "\nserver: {} (still running at its timeout: {})\n{}",
        server.status,
        server.timed_out,
        String::from_utf8_lossy(&server.stderr)
    );
    assert!(server.timed_out, "the server ended early");
    let [own, shared, explicit] = [own, shared, explicit].map(|output| output.status.success());
    println!(
        "with --no-daemon: success {own}\nwithout it: success {shared}\n\
         through --remote: success {explicit}"
    );
    println!(
        "--no-daemon stays away from the server: {}",
        match (own, shared, elevated.as_str()) {
            (false, true, _) => "proven",
            (_, _, "True") => "unproven, needs a terminal that is not elevated",
            _ => "unproven",
        }
    );
    // The server writes files of its own, so only the sessions are checked.
    let mut after = lab.state();
    lab.show("delete", &[A], &before, &after);
    lab.assert_untouched(B, &[A], &before, &after);
    if own || shared || explicit {
        // The server can log about A after its delete removed the earlier lines. Shown, not hidden.
        after.rows[A].retain(|table, rows| {
            let logs = table.ends_with(": logs");
            if logs {
                print_list(&format!("leftover rows of A in {table}"), rows);
            }
            !logs
        });
        lab.assert_gone(A, &before, &after);
    }
    lab.assert_resumes(B);
    lab.finish();
}

/// Codex writes both the rollouts and the database rows. No fabricated relationships.
fn internal_session(guardian: bool) -> Lab {
    let first = AtomicBool::new(true);
    let mut lab = Lab::new(
        |_| String::new(),
        move |_| {
            // Trigger automatic review once. The mock's plain text response to the guardian
            // is not an approval, but Codex still persists the guardian session.
            if guardian && first.swap(false, Ordering::Relaxed) {
                Some(mock::function_call(
                    "call_probe",
                    "",
                    "exec_command",
                    r#"{"cmd":"echo probe","sandbox_permissions":"require_escalated","justification":"Print a test marker?"}"#,
                ))
            } else {
                None
            }
        },
    );
    let folder = lab.sandbox.root().join("project/one");
    let (args, kind) = if guardian {
        (
            vec![
                "-c",
                "approval_policy=\"on-request\"",
                "--approvals-reviewer",
                "auto_review",
                "Print a marker",
            ],
            serde_json::json!({"other":"guardian"}),
        )
    } else {
        (
            vec!["review", "Review this synthetic folder"],
            serde_json::json!("review"),
        )
    };
    assert_answered(&lab.exec(&folder, &args));
    let files = snapshot(lab.sandbox.root()).unwrap();
    let mut headers = Vec::new();
    for path in files
        .keys()
        .filter(|p| p.starts_with("codex/sessions") && p.extension().is_some_and(|e| e == "jsonl"))
    {
        let text = lab.read(path);
        let row: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        headers.push(row["payload"].clone());
    }
    assert_eq!(headers.len(), 2);
    let parent = headers.iter().find(|h| h["source"] == "exec").unwrap();
    let child = headers
        .iter()
        .find(|h| h["source"]["subagent"] == kind)
        .unwrap();
    assert_eq!(child["parent_thread_id"], parent["id"]);
    for header in [parent, child] {
        let id = header["id"].as_str().unwrap().to_owned();
        lab.add(
            &header["source"].to_string(),
            id.clone(),
            id,
            folder.clone(),
        );
    }
    assert!(
        !lab.state().rows[B]
            .keys()
            .any(|table| table.ends_with(": thread_spawn_edges"))
    );
    lab
}

#[test]
#[ignore]
fn codex_executor_deletes_internal_subagents() {
    for guardian in [false, true] {
        let lab = internal_session(guardian);
        lab.execute(&[A], &[A, B]);
        assert!(lab.state().rows.iter().all(Rows::is_empty));
        lab.finish();

        // Codex alone removes shared guardian feedback but leaves the child. Its history
        // can still mention the parent, so check all references after both deletes.
        let lab = internal_session(guardian);
        let (output, before, middle) = lab.step("delete", &[A, B]);
        assert!(output.status.success());
        for n in [A, B] {
            let id = &lab.sessions[n].id;
            assert_eq!(rollouts(&middle.files, id).is_empty(), n == A);
            let listed = middle.rows[n]
                .iter()
                .any(|(table, rows)| rows.iter().any(|row| is_thread_row(table, row, id)));
            assert_eq!(listed, n == B);
        }
        lab.executor(Mode::Execute, &[B]).assert_deleted(1);
        let after = lab.state();
        lab.report("delete", &[A, B], &before, &after);
        lab.assert_gone(A, &before, &after);
        lab.assert_gone(B, &before, &after);
        assert!(after.rows.iter().all(Rows::is_empty));
        lab.finish();
    }
}

/// E1–E4. The CLI can succeed with turn data left, or fail after deleting some components.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "pinned Codex in the disposable provider container"]
fn codex_delete_metadata_and_writer_locks() {
    use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
    use serde_json::{Value, json};

    let mut lab = Lab::new(trust, |_| None);
    crate::pinned_provider_version(&lab.sandbox, "codex", "codex-cli 0.180.0");
    lab.create("healthy exec", "one", &[]);
    lab.record("healthy TUI", "one", |lab, folder, prompt| {
        lab.terminal(folder, &[prompt]);
    });
    for label in ["turns busy", "logs busy", "memory busy", "control"] {
        lab.create(label, "two", &[]);
    }
    let root = lab.sandbox.root();
    let db = |name: &str| {
        Connection::open_with_flags(
            root.join("sqlite").join(format!("{name}.sqlite")),
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap()
    };
    let ids: Vec<_> = lab
        .sessions
        .iter()
        .map(|session| session.id.as_str())
        .collect();
    let [healthy, tui, busy_turns, busy_logs, busy_memory, other]: [&str; 6] =
        ids.try_into().unwrap();
    let history = root.join("codex/history.jsonl");
    let raw = fs::read_to_string(&history).unwrap();
    let tui_row = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|row| row["session_id"] == tui)
        .unwrap();
    assert!(tui_row["ts"].is_number());
    assert_eq!(
        tui_row["text"],
        format!("Session {}", lab.sessions[1].marker)
    );
    let cap = root
        .join("codex/tui-thread-reference-capabilities")
        .join(tui);
    let marker = fs::symlink_metadata(&cap).unwrap();
    assert!(marker.is_file() && marker.len() == 0);
    let index = root.join("codex/session_index.jsonl");
    let raw = fs::read_to_string(&index).unwrap();
    let tui_row = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|row| row["id"] == tui)
        .unwrap();
    assert!(tui_row["thread_name"].is_string() && tui_row["updated_at"].is_string());
    let control = json!({"id":other, "thread_name":format!("{healthy} {tui}"), "updated_at":"2026-01-01T00:00:00Z"});
    let exec_row =
        json!({"id":healthy, "thread_name":"disposable exec", "updated_at":"2026-01-01T00:00:00Z"});
    let index_line = format!("{control}\n");
    fs::write(&index, format!("{raw}{exec_row}\n{index_line}")).unwrap();
    let raw = fs::read_to_string(&history).unwrap();
    let mixed = json!({"session_id":other, "ts":2, "text":tui});
    fs::write(&history, format!("{raw}{mixed}\n")).unwrap();
    let history_before = fs::read(&history).unwrap();

    let meta = db("turn_metadata_1");
    meta.pragma_update(None, "foreign_keys", true).unwrap();
    let logs = db("logs_2");
    let memory = db("memories_1");
    let turns = |db: &Connection, id: &str| {
        let mut query = db
            .prepare("SELECT id,turn_id,position FROM turns WHERE rollout=?1 ORDER BY id")
            .unwrap();
        query
            .query_map([id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let facts = |db: &Connection, keys: &[(i64, String, i64)]| {
        let mut query = db.prepare(
            "SELECT ordinal,fact_index,item_id,payload FROM facts WHERE turn=?1 ORDER BY ordinal,fact_index",
        ).unwrap();
        keys.iter()
            .map(|(key, _, _)| {
                query
                    .query_map([key], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<Vec<u8>>>(3)?,
                        ))
                    })
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            })
            .collect::<Vec<_>>()
    };
    let log_rows = |row: i64| {
        db("logs_2")
            .query_row(
                "SELECT thread_id,feedback_log_body FROM logs WHERE id=?1",
                [row],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .unwrap()
    };
    let memory_row = |id: &str| {
        db("memories_1")
            .query_row(
                "SELECT raw_memory,selected_for_phase2 FROM stage1_outputs WHERE thread_id=?1",
                [id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()
            .unwrap()
    };
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let seed_log = |id, body: &str| {
        logs.execute(
            "INSERT INTO logs(ts,ts_nanos,level,target,thread_id,feedback_log_body) VALUES(?1,0,'INFO','fixture',?2,?3)",
            params![now, id, body],
        ).unwrap();
        logs.last_insert_rowid()
    };
    let null_log = seed_log(None, healthy);
    let protected_log = seed_log(Some(other), healthy);
    let log_survivors = [null_log, protected_log].map(log_rows);
    let mut seeds = Vec::new();
    for id in [healthy, tui, busy_turns, busy_logs, busy_memory, other] {
        let real = turns(&meta, id);
        assert_eq!(real.len(), 1, "the mock command must record one real turn");
        assert!(real[0].2 >= 0);
        meta.execute(
            "INSERT INTO turns(rollout,turn_id,position) VALUES(?1,?2,-1)",
            params![id, format!("fixture-private-{id}")],
        )
        .unwrap();
        let keys = turns(&meta, id);
        for (key, _, _) in &keys {
            meta.execute(
                "INSERT INTO facts(turn,ordinal,fact_index,item_id,payload) VALUES(?1,-20,0,'fixture',X'00FF')",
                [key],
            ).unwrap();
        }
        let log = seed_log(Some(id), healthy);
        memory.execute(
            "INSERT INTO stage1_outputs(thread_id,source_updated_at,raw_memory,rollout_summary,generated_at,selected_for_phase2)
             VALUES(?1,?2,'disposable stage one','fixture',?2,1)", params![id, now],
        ).unwrap();
        seeds.push((keys.clone(), facts(&meta, &keys), log));
    }
    memory.execute(
        "INSERT INTO jobs(kind,job_key,status,retry_remaining) VALUES('fixture',?1,'pending',1)",
        [healthy],
    ).unwrap();
    let integrity = |db: &Connection| {
        db.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .unwrap()
    };
    assert_eq!(
        integrity(&meta),
        "ok",
        "fixture seeds must preserve the provider schema"
    );
    // Close all fixture connections before the native command. Only the database
    // under a contention probe gets a writer held across that invocation.
    drop((meta, logs, memory));
    let number = |name: &str, sql: &str, id: &str| {
        db(name)
            .query_row(sql, [id], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let thread_count = |id| number("state_5", "SELECT count(*) FROM threads WHERE id=?1", id);
    let projection = |id| {
        number(
            "thread_history_1",
            "SELECT count(*) FROM thread_turns WHERE thread_id=?1",
            id,
        )
    };
    let count_before = projection(other);
    assert!(count_before > 0);
    let files = snapshot(root).unwrap();
    let delete = |n| {
        let Session { id, folder, .. } = &lab.sessions[n];
        lab.codex(
            folder,
            &["--disable=plugins", "--no-daemon", "delete", "--force", id],
        )
    };

    for (n, lock) in [
        None,
        None,
        Some("turn_metadata_1"),
        Some("logs_2"),
        Some("memories_1"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = lab.sessions[n].id.as_str();
        let (keys, original_facts, log) = &seeds[n];
        assert_eq!(thread_count(id), 1);
        assert!(projection(id) > 0);
        let writer = lock.map(|name| {
            let writer = db(name);
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            writer
        });
        let success = !matches!(lock, Some("logs_2" | "memories_1"));
        assert_eq!(delete(n).status.code(), Some(i32::from(!success)));
        drop(writer);
        let after = snapshot(root).unwrap();
        assert!(rollouts(&after, id).is_empty());
        assert_eq!(thread_count(id), i64::from(!success));
        assert_eq!(projection(id), 0);
        let mut meta = db("turn_metadata_1");
        assert_eq!(integrity(&meta), "ok", "{}", lab.sessions[n].label);
        if id == busy_turns {
            assert_eq!(turns(&meta, id), *keys);
            assert_eq!(facts(&meta, keys), *original_facts);
            drop(meta);
            assert_eq!(delete(n).status.code(), Some(1));
            meta = db("turn_metadata_1");
            assert_eq!(turns(&meta, id), *keys);
            assert_eq!(facts(&meta, keys), *original_facts);
            assert_eq!(integrity(&meta), "ok");
            meta.pragma_update(None, "foreign_keys", true).unwrap();
            // Probe exact rollout matching on the disposable DB, then roll back.
            let tx = meta.transaction().unwrap();
            assert_eq!(
                tx.execute("DELETE FROM turns WHERE rollout=?1", [id])
                    .unwrap(),
                2
            );
            assert!(facts(&tx, keys).iter().all(Vec::is_empty));
            assert_eq!(turns(&tx, other), seeds[5].0);
            assert_eq!(facts(&tx, &seeds[5].0), seeds[5].1);
            assert!(
                tx.prepare("PRAGMA foreign_key_check")
                    .unwrap()
                    .exists([])
                    .is_ok_and(|v| !v)
            );
            tx.rollback().unwrap();
            assert_eq!(turns(&meta, id), *keys);
        } else {
            assert!(turns(&meta, id).is_empty(), "{}", lab.sessions[n].label);
            assert!(facts(&meta, keys).iter().all(Vec::is_empty));
        }
        assert_eq!(log_rows(*log).is_some(), id == busy_logs);
        assert_eq!(
            memory_row(id).is_some(),
            id == busy_logs || id == busy_memory
        );
        assert_eq!([null_log, protected_log].map(log_rows), log_survivors);
        assert_eq!(rollouts(&files, other), rollouts(&after, other));
        assert_eq!(thread_count(other), 1);
        assert_eq!(projection(other), count_before);
        assert_eq!(
            (turns(&meta, other), facts(&meta, &seeds[5].0)),
            (seeds[5].0.clone(), seeds[5].1.clone())
        );
        assert_eq!(
            memory_row(other),
            Some(("disposable stage one".into(), true))
        );
        drop(meta);
        if !success {
            assert!(
                delete(n).status.success(),
                "exact-ID retry should remove the retained thread"
            );
            assert_eq!(thread_count(id), 0);
            assert!(log_rows(*log).is_none() && memory_row(id).is_none());
        }
    }
    let index_after = fs::read_to_string(index).unwrap();
    assert_eq!(
        index_after, index_line,
        "the neighbour's name contains deleted IDs"
    );
    assert_eq!(fs::read(history).unwrap(), history_before);
    assert_eq!(fs::read(&cap).unwrap(), b"");
    assert_eq!(
        number(
            "memories_1",
            "SELECT count(*) FROM jobs WHERE kind='fixture' AND job_key=?1",
            healthy
        ),
        1
    );
    assert_eq!(
        number(
            "memories_1",
            "SELECT count(*) FROM jobs WHERE kind='memory_consolidate_global' AND job_key=?1 AND status='pending'",
            "global"
        ),
        1
    );
    lab.assert_resumes(5);
    let meta = db("turn_metadata_1");
    assert_eq!(turns(&meta, busy_turns), seeds[2].0);
    assert_eq!(facts(&meta, &seeds[2].0), seeds[2].1);
    drop(meta);

    // Old SQL residue alone is insufficient. Corroborate the deleted ID using its own
    // history and marker, with an unrelated history/index line that mentions its ID.
    let run_orphan = || {
        executor::run(
            &lab.sandbox,
            Driver::Executor,
            "codex",
            &[busy_turns],
            Mode::CleanOrphans,
            &[],
        )
    };
    let weak = run_orphan();
    assert!(
        weak.results.is_empty() && !weak.blocked.is_empty(),
        "{weak:?}"
    );
    let history = root.join("codex/history.jsonl");
    let last = format!(
        "  {} ",
        json!({"session_id":other,"ts":3,"text":busy_turns})
    );
    let gone = json!({"session_id":busy_turns,"ts":2,"text":"disposable turn"});
    fs::write(&history, format!("{gone}\r\n{last}")).unwrap();
    let capability = cap.parent().unwrap().join(busy_turns);
    fs::write(&capability, "").unwrap();
    let logs = db("logs_2");
    let log = seed_log_for_repair(&logs, busy_turns, now);
    drop(logs);

    use crate::{
        codex::cleanup,
        execute::mutation::StorageLock,
        plan::{PlannedSession, Role},
        residue::Format,
    };
    use std::{cell::Cell, io};
    let path = root.join("sqlite/turn_metadata_1.sqlite");
    let member = [PlannedSession {
        id: busy_turns.into(),
        role: Role::Session,
        project: None,
        size: 0,
    }];
    let expected = cleanup::review(&path, Format::Turns, &member).unwrap();
    assert_eq!(
        expected.len(),
        seeds[2].0.len() + seeds[2].1.iter().map(Vec::len).sum::<usize>()
    );
    let storage = StorageLock::acquire(&[path.parent().unwrap()]).unwrap();
    let calls = Cell::new(0);
    let interrupted = || {
        let at = calls.get();
        calls.set(at + 1);
        if at == 0 {
            Ok(())
        } else {
            Err(io::Error::other("injected before commit"))
        }
    };
    assert!(
        cleanup::delete(
            &storage,
            &path,
            Format::Turns,
            &member,
            &expected,
            &interrupted
        )
        .is_err()
    );
    assert_eq!(calls.get(), 2, "the mutation reached the rollback boundary");
    assert_eq!(
        cleanup::review(&path, Format::Turns, &member).unwrap(),
        expected
    );
    let malformed = db("turn_metadata_1");
    malformed
        .execute_batch("CREATE TRIGGER fixture_guard AFTER DELETE ON turns BEGIN SELECT 1; END")
        .unwrap();
    assert!(cleanup::review(&path, Format::Turns, &member).is_err());
    assert_eq!(turns(&malformed, busy_turns), seeds[2].0);
    malformed
        .execute_batch("DROP TRIGGER fixture_guard")
        .unwrap();
    drop(malformed);
    let held = db("turn_metadata_1");
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(
        cleanup::delete(&storage, &path, Format::Turns, &member, &expected, &|| Ok(
            ()
        ))
        .is_err()
    );
    drop(held);
    drop(storage);

    let before = db("turn_metadata_1");
    let other_before = turns(&before, other);
    let other_facts = facts(&before, &other_before);
    let other_logs = [null_log, protected_log, seeds[5].2].map(log_rows);
    drop(before);
    let index_path = root.join("codex/session_index.jsonl");
    let index_before = fs::read(&index_path).unwrap();
    let index_residue =
        json!({"id":busy_turns,"thread_name":"orphan","updated_at":"2026-01-01T00:00:00Z"});
    fs::write(
        &index_path,
        [
            &format!("{index_residue}\r\n").into_bytes()[..],
            &index_before,
        ]
        .concat(),
    )
    .unwrap();
    run_orphan().assert_deleted(1);
    assert_eq!(fs::read(history).unwrap(), last.as_bytes());
    assert_eq!(
        fs::read(root.join("codex/session_index.jsonl")).unwrap(),
        index_before
    );
    assert!(!capability.exists());
    assert!(cap.exists());
    let after = db("turn_metadata_1");
    assert!(turns(&after, busy_turns).is_empty());
    assert!(facts(&after, &seeds[2].0).iter().all(Vec::is_empty));
    assert_eq!(turns(&after, other), other_before);
    assert_eq!(facts(&after, &other_before), other_facts);
    assert_eq!(
        [null_log, protected_log, seeds[5].2].map(log_rows),
        other_logs
    );
    assert!(log_rows(log).is_none());
    drop(after);
    assert!(!run_orphan().blocked.is_empty());
    lab.finish();
}

#[cfg(target_os = "linux")]
fn seed_log_for_repair(db: &rusqlite::Connection, id: &str, now: i64) -> i64 {
    db.execute(
        "INSERT INTO logs(ts, ts_nanos, level, target, thread_id, feedback_log_body)
         VALUES(?1, 0, 'INFO', 'repair fixture', ?2, 'disposable log')",
        rusqlite::params![now, id],
    )
    .unwrap();
    db.last_insert_rowid()
}
