//! Restart contract for future releases: the previous version keeps `<exe>.update-old`
//! and launches the replacement with `--updated`. Once the window starts, write
//! `kleaner-update-started` on its own line to stdout and flush within 30 seconds.
//! The parent owns the backup until confirmation and restores it on failure.

use std::{
    fs::{self, File, Permissions},
    io::{BufRead, BufReader, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{LazyLock, mpsc},
    thread,
    time::Duration,
};

use super::{Endpoints, Progress, Release, fetch_verified};

const STARTED: &str = "kleaner-update-started";

// After a rename, /proc/self/exe may end in " (deleted)" even after rollback.
// Save the actual launch path before another window can update it.
static EXE: LazyLock<Result<PathBuf, String>> = LazyLock::new(|| {
    std::env::current_exe().map_err(|e| format!("KLeaner cannot find its own file: {e}"))
});

pub fn remember_exe() {
    LazyLock::force(&EXE);
}

pub(super) fn current_exe() -> Result<&'static Path, String> {
    EXE.as_deref().map_err(Clone::clone)
}

pub fn confirm_started() {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{STARTED}");
    let _ = out.flush();
}

const RANDOM_LEN: usize = 12;

fn clean_staging(dir: &Path, prefix: &std::ffi::OsStr) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(tail) = name.as_bytes().strip_prefix(prefix.as_bytes())
            && tail.len() == RANDOM_LEN
            && tail.iter().all(u8::is_ascii_alphanumeric)
            && entry.file_type()?.is_file()
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub(super) fn install(
    exe: &Path,
    endpoints: &Endpoints,
    release: &Release,
    progress: &dyn Fn(Progress),
) -> Result<(), String> {
    let dir = exe.parent().ok_or("KLeaner cannot find its folder.")?;
    let cannot_write = |e| {
        format!(
            "KLeaner cannot write to {} ({e}). Move KLeaner to a folder you can write to, or download the new version by hand.",
            dir.display()
        )
    };
    // flock the directory, whose inode survives both replacement and rollback.
    // The descriptor closes on exec and the kernel releases the lock on exit.
    let folder = File::open(dir).map_err(cannot_write)?;
    folder.try_lock().map_err(|e| {
        format!("KLeaner cannot lock the update folder. Another update may be running ({e}).")
    })?;
    let sync_folder = || folder.sync_all().map_err(cannot_write);
    let installed = exe
        .symlink_metadata()
        .map_err(|e| format!("KLeaner cannot read its permissions: {e}"))?;
    if !installed.is_file() {
        return Err("KLeaner cannot replace a non-regular file.".to_owned());
    }
    let mut old = exe.as_os_str().to_owned();
    old.push(".update-old");
    let old = Path::new(&old);
    if old.try_exists().map_err(cannot_write)? {
        // An update can only be requested after window startup. A stale window
        // cannot vouch for a different executable now occupying its launch path.
        let running = fs::metadata("/proc/self/exe")
            .map_err(|e| format!("KLeaner cannot identify its running file: {e}"))?;
        if (running.dev(), running.ino()) != (installed.dev(), installed.ino()) {
            return Err(
                "Restart KLeaner before updating so it can verify the installed version starts."
                    .to_owned(),
            );
        }
        sync_folder()?;
        fs::remove_file(old).map_err(cannot_write)?;
    }
    let mut prefix = exe.file_name().unwrap().to_owned();
    prefix.push(".update-new-");
    clean_staging(dir, &prefix).map_err(cannot_write)?;
    let mut staging = tempfile::Builder::new()
        .prefix(&prefix)
        .rand_bytes(RANDOM_LEN)
        .tempfile_in(dir)
        .map_err(cannot_write)?;
    fetch_verified(endpoints, release, staging.as_file_mut(), progress)?;
    progress(Progress::PreparingRestart);
    let mode = installed.permissions().mode();
    // Keep existing read and execute access without carrying over special or shared write bits.
    staging
        .as_file()
        .set_permissions(Permissions::from_mode(0o700 | (mode & 0o055)))
        .map_err(|e| format!("KLeaner cannot make the update executable: {e}"))?;

    staging.as_file().sync_all().map_err(cannot_write)?;

    // Close the writable descriptor before executing the verified file.
    let staging = staging.into_temp_path();

    // Make the backup durable before replacing the live name.
    fs::hard_link(exe, old)
        .map_err(|e| format!("KLeaner cannot keep a backup at {}: {e}", old.display()))?;
    sync_folder()?;
    progress(Progress::Updating);
    if let Err(e) = staging.persist(exe) {
        let _ = fs::remove_file(old);
        return Err(format!("KLeaner cannot replace {}: {e}", exe.display()));
    }
    if let Err(reason) = sync_folder().and_then(|()| restart(exe)) {
        fs::rename(old, exe).map_err(|e| {
            format!(
                "{reason}. KLeaner could not restore the previous version from {}: {e}",
                old.display()
            )
        })?;
        sync_folder()?;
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
