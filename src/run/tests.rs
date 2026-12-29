#[cfg(target_os = "linux")]
use super::linux::launch as run;
use super::*;
use std::{fs, process::Command};

pub(super) const FAKE: &str = r#"
use std::{env, fs, io::{Read, Write}, process::Command, thread::sleep, time::Duration};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let child = || {
        Command::new(env::current_exe().unwrap()).arg("child").spawn().unwrap();
        while fs::metadata("started").is_err() {
            sleep(Duration::from_millis(10));
        }
    };
    match args.first().map_or("", String::as_str) {
        "--version" => println!("2.1.355 (Claude Code)"),
        "echo" => {
            assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
            print!("{}", args[1..].join("|"));
            eprint!("{}", env::current_dir().unwrap().display());
        }
        "variables" => print!("{:?}", args[1..].iter().map(env::var).collect::<Vec<_>>()),
        "fail" => std::process::exit(3),
        "huge" => {
            for _ in 0..1000 {
                std::io::stdout().write_all(&[b'x'; 4096]).unwrap();
                std::io::stderr().write_all(&[b'y'; 4096]).unwrap();
            }
        }
        "hang" => {
            child();
            sleep(Duration::from_secs(60));
        }
        "leave" => child(),
        #[cfg(target_os = "linux")]
        "detach" => {
            unsafe extern "C" { fn fork() -> i32; fn setsid() -> i32; }
            match unsafe { fork() } {
                -1 => panic!(),
                0 => {
                    assert!(unsafe { setsid() } > 0);
                    match unsafe { fork() } {
                        -1 => panic!(),
                        0 => {
                            fs::write("started", std::process::id().to_string()).unwrap();
                            sleep(Duration::from_secs(3));
                            fs::write("survived", "").unwrap();
                        }
                        _ => return,
                    }
                }
                _ => while !std::path::Path::new("started").exists() {
                    sleep(Duration::from_millis(10));
                }
            }
        }
        "child" => {
            // Windows needs a while to end a process with this much memory.
            #[cfg(windows)]
            let _memory = std::hint::black_box(vec![1u8; 200 << 20]);
            // Renamed, so that nobody reads the file before the PID is in it.
            fs::write("starting", std::process::id().to_string()).unwrap();
            fs::rename("starting", "started").unwrap();
            sleep(Duration::from_secs(3));
            fs::write("survived", "").unwrap();
        }
        _ => fs::write("planted-ran", "").unwrap(),
    }
}
"#;

/// Compiles a small program and names it `claude.exe`.
pub fn build(folder: &Path, code: &str) -> PathBuf {
    let source = folder.join("fake.rs");
    let program = folder.join("claude.exe");
    fs::write(&source, code).unwrap();
    let status = Command::new(option_env!("RUSTC").unwrap_or("rustc"))
        .args(["--edition", "2024", "-o"])
        .args([&program, &source])
        .status()
        .unwrap();
    assert!(status.success());
    program
}

#[test]
fn runs_report_how_the_program_ended() {
    let temp = tempfile::tempdir().unwrap();
    let fake = build(temp.path(), FAKE);
    let folder = temp.path().join("work");
    fs::create_dir(&folder).unwrap();
    let go =
        |args: &[&str], seconds| run(&fake, args, &folder, Duration::from_secs(seconds), 10_000);

    let output = go(&["echo", "a b", "\"&calc\\"], 20);
    assert!(matches!(output.outcome, Outcome::Exited(0)), "{output:?}");
    assert_eq!(output.stdout, b"a b|\"&calc\\");
    assert_eq!(Path::new(&*String::from_utf8_lossy(&output.stderr)), folder);
    assert!(!output.truncated);

    let offline = [
        "variables",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
        "DISABLE_AUTOUPDATER",
    ];
    assert_eq!(go(&offline, 20).stdout, br#"[Ok("1"), Ok("1")]"#);

    assert!(matches!(go(&["fail"], 20).outcome, Outcome::Exited(3)));

    let output = go(&["huge"], 20);
    assert!(matches!(output.outcome, Outcome::Exited(0)), "{output:?}");
    assert_eq!(output.stdout, [b'x'; 10_000]);
    assert_eq!(output.stderr, [b'y'; 10_000]);
    assert!(output.truncated);

    // A hang and a normal exit that leaves a child behind: the child dies in both.
    for (mode, seconds) in [
        ("hang", 2),
        ("leave", 20),
        #[cfg(target_os = "linux")]
        ("detach", 20),
    ] {
        let start = Instant::now();
        let outcome = go(&[mode], seconds).outcome;
        match mode {
            "hang" => assert!(matches!(outcome, Outcome::TimedOut), "{outcome:?}"),
            _ => assert!(matches!(outcome, Outcome::Exited(0)), "{outcome:?}"),
        }
        assert!(start.elapsed() < Duration::from_secs(15));
        #[cfg(target_os = "linux")]
        {
            let pid = fs::read_to_string(folder.join("started")).unwrap();
            assert!(
                !Path::new("/proc").join(pid).try_exists().unwrap(),
                "{mode}"
            );
        }
        #[cfg(windows)]
        thread::sleep(Duration::from_secs(4));
        assert!(folder.join("started").exists(), "{mode}");
        assert!(!folder.join("survived").exists(), "{mode}");
        fs::remove_file(folder.join("started")).unwrap();
    }

    assert_eq!(
        version(Provider::Claude, &fake, &folder),
        Some(Version(2, 1, 355))
    );
    assert_eq!(version(Provider::Codex, &fake, &folder), None);

    // A relative path, a script or a missing program must never start.
    fs::copy(&fake, folder.join("claude.exe")).unwrap();
    fs::write(folder.join("x.cmd"), "@echo > planted-ran").unwrap();
    for program in [
        PathBuf::from("claude.exe"),
        folder.join("x.cmd"),
        folder.join("missing.exe"),
    ] {
        let output = run(&program, &[""; 0], &folder, Duration::from_secs(20), 100);
        assert!(
            matches!(output.outcome, Outcome::NotStarted(_)),
            "{program:?}"
        );
    }
    assert!(!folder.join("planted-ran").exists());
}
