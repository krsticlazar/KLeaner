use std::{
    fs::{self, Permissions},
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use super::{Endpoints, Progress, Release, fetch_verified};

const STARTED: &str = "kleaner-update-started";

pub fn confirm_started() {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{STARTED}");
    let _ = out.flush();
}

pub(super) fn install(
    exe: &Path,
    endpoints: &Endpoints,
    release: &Release,
    progress: &dyn Fn(Progress),
) -> Result<(), String> {
    let dir = exe.parent().ok_or("KLeaner cannot find its folder.")?;
    // A private, unique file avoids following links or removing a neighbour's file.
    let mut staging = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| format!("KLeaner cannot write to {} ({e}). Move KLeaner to a folder you can write to, or download the new version by hand.", dir.display()))?;
    fetch_verified(endpoints, release, staging.as_file_mut(), progress)?;
    progress(Progress::PreparingRestart);
    let mode = exe
        .metadata()
        .map_err(|e| format!("KLeaner cannot read its permissions: {e}"))?
        .permissions()
        .mode();
    // Keep existing read and execute access without carrying over special or shared write bits.
    staging
        .as_file()
        .set_permissions(Permissions::from_mode(0o700 | (mode & 0o055)))
        .map_err(|e| format!("KLeaner cannot make the update executable: {e}"))?;

    // Close the writable descriptor before executing the verified file.
    let staging = staging.into_temp_path();

    // The hard link reserves the backup name exclusively, even across concurrent updates.
    // The live name always exists, including during replacement and rollback.
    let mut old = exe.as_os_str().to_owned();
    old.push(".update-old");
    let old = Path::new(&old);
    fs::hard_link(exe, old)
        .map_err(|e| format!("KLeaner cannot keep a backup at {}: {e}", old.display()))?;
    progress(Progress::Updating);
    if let Err(e) = staging.persist(exe) {
        let _ = fs::remove_file(old);
        return Err(format!("KLeaner cannot replace {}: {e}", exe.display()));
    }
    if let Err(reason) = restart(exe) {
        fs::rename(old, exe).map_err(|e| {
            format!(
                "{reason}. KLeaner could not restore the previous version from {}: {e}",
                old.display()
            )
        })?;
        return Err(format!("{reason}. KLeaner restored the previous version."));
    }
    let _ = fs::remove_file(old);
    Ok(())
}

fn restart(exe: &Path) -> Result<(), String> {
    let mut child = Command::new(exe)
        .arg("--updated")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("The new version could not be started ({e})"))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        if BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .any(|line| line == STARTED)
        {
            let _ = sender.send(());
        }
    });
    if receiver.recv_timeout(Duration::from_secs(30)).is_ok() {
        return Ok(());
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("The new version did not confirm startup".to_owned())
}
