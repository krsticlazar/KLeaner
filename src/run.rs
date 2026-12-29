//! Runs a provider's command line program: an argument list, never a shell, and nothing of its
//! process tree stays running.

use crate::{model::Provider, plan::Version};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
#[path = "run/linux.rs"]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{find, neutral_folder, run, supervisor_entry};

#[cfg(windows)]
#[path = "run/windows.rs"]
mod windows;
#[cfg(windows)]
pub use windows::{find, neutral_folder, run};

/// How long a killed tree and its output may take to end.
const STOP_GRACE: Duration = Duration::from_secs(5);
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum Outcome {
    Exited(i32),
    /// Also when the end of the program or of its tree could not be confirmed. Never a success.
    TimedOut,
    /// No code of the program ran.
    // Only the executor reports launch errors and stderr. Linux builds it only in tests.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    NotStarted(io::Error),
}

#[derive(Debug)]
pub struct Output {
    pub outcome: Outcome,
    pub stdout: Vec<u8>,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub stderr: Vec<u8>,
    /// `stdout` or `stderr` is incomplete.
    pub truncated: bool,
}

/// The program that is used, to show to the user: there can be several installs.
#[derive(Debug)]
pub struct Program {
    pub path: PathBuf,
    /// `None` if it could not be read.
    pub version: Option<Version>,
}

fn version(provider: Provider, program: &Path, folder: &Path) -> Option<Version> {
    let output = run(program, &["--version"], folder, VERSION_TIMEOUT, 4096);
    match output.outcome {
        Outcome::Exited(0) if !output.truncated => {
            Version::parse(provider, std::str::from_utf8(&output.stdout).ok()?)
        }
        _ => None,
    }
}

/// The kept bytes, and whether something is missing from them.
type Captured = Arc<Mutex<(Vec<u8>, bool)>>;

/// Reads to the end, so that the program never waits on a full pipe.
fn capture(pipe: Option<impl Read + Send + 'static>, limit: usize) -> (Captured, JoinHandle<()>) {
    let captured = Captured::default();
    let shared = Arc::clone(&captured);
    let reader = thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut buffer = [0; 8192];
        loop {
            let read = pipe.read(&mut buffer);
            let mut captured = shared.lock().unwrap();
            match read {
                Ok(0) => break,
                Ok(count) => {
                    let kept = count.min(limit - captured.0.len());
                    captured.0.extend_from_slice(&buffer[..kept]);
                    captured.1 |= kept < count;
                }
                Err(_) => {
                    captured.1 = true;
                    break;
                }
            }
        }
    });
    (captured, reader)
}

/// Does not wait forever: a process outside the job can hold the pipe open.
fn finish((captured, reader): (Captured, JoinHandle<()>), deadline: Instant) -> (Vec<u8>, bool) {
    while !reader.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let open = !reader.is_finished();
    let mut captured = captured.lock().unwrap();
    (std::mem::take(&mut captured.0), captured.1 || open)
}

#[cfg(test)]
#[path = "run/tests.rs"]
pub mod tests;
