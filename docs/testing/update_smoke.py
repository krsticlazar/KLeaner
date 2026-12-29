"""Run from the repository root with Python 3.12+ and a NEW local scratch path."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from tempfile import TemporaryDirectory

WINDOWS = os.name == "nt"
EXE = "kleaner.exe" if WINDOWS else "kleaner"
ASSET = "kleaner-1.0.1-" + ("windows-x86_64.exe" if WINDOWS else "linux-x86_64")
REPO = "/krsticlazar/KLeaner"
LATEST = "/repos" + REPO + "/releases/latest"
DOWNLOAD = REPO + "/releases/download/v1.0.1/"
SUMS = "SHA256SUMS.txt"

# Inserted only into the private source copy, before normal GUI startup.
DRIVER = r'''
    assert!(cfg!(debug_assertions));
    assert!(std::env::var("KLEANER_UPDATE_SERVER").unwrap().starts_with("http://127.0.0.1:"));
    if !updated {
        assert_eq!(update::CURRENT, "1.0.0");
        let release = update::check().expect("no local release");
        let result = update::install(&release, &|step| println!("{step:?}"));
        println!("RESULT {}", result.err().unwrap_or_else(|| "confirmed".into()));
        return Ok(());
    }
    assert_eq!(update::CURRENT, "1.0.1");
    std::fs::write("child", update::CURRENT).unwrap();
    if std::env::var("SMOKE_CASE").unwrap() == "rollback" {
        std::process::exit(42);
    }
    // Linux cross-check only, without a display.
    #[cfg(target_os = "linux")]
    if updated {
        update::linux::confirm_started();
        return Ok(());
    }
'''
# Close only this test window, after the ordinary Windows confirmation.
CLOSE = '''
                let ctx = cc.egui_ctx.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                });
'''


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def replace(path, old, new):
    text = path.read_text(encoding="utf-8")
    require(text.count(old) == 1, f"Unexpected source in {path.name}")
    path.write_text(text.replace(old, new), encoding="utf-8")


def build(root, env):
    src = root / "source"
    src.mkdir()
    archive = root / "source.zip"
    subprocess.run(["git", "archive", "--format=zip", "-o", archive, "HEAD"], check=True)
    shutil.unpack_archive(archive, src)
    main = src / "src/main.rs"
    for anchor, extra in [
        ('let updated = std::env::args_os().skip(1).any(|arg| arg == "--updated");', DRIVER),
        ("update::windows::confirm_started();", CLOSE),
    ]:
        replace(main, anchor, anchor + extra)
    target = root / "target"
    for version in ("1.0.0", "1.0.1"):
        if version == "1.0.1":
            for filename in ("Cargo.toml", "Cargo.lock"):
                package = 'name = "kleaner"\nversion = "1.0.0"'
                replace(src / filename, package, package.replace("1.0.0", version))
        subprocess.run(["cargo", "build", "--locked", "--offline", "--bin", "kleaner",
                        "--target-dir", target], cwd=src, env=env, check=True)
        shutil.copy2(target / "debug" / EXE, root / version)
    require((root / "1.0.1").stat().st_size <= 64 << 20, "Asset exceeds updater cap")


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        data = self.server.files.get(self.path)
        if data is None:
            self.send_error(404)
            return
        self.server.seen.add(self.path)
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):
        pass


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def exercise(root, env, server, case):
    folder = root / case
    folder.mkdir()
    exe = folder / EXE
    shutil.copy2(root / "1.0.0", exe)
    new = root / "1.0.1"
    checksum = "0" * 64 if case == "checksum" else digest(new)
    (root / SUMS).write_bytes(f"{checksum}  {ASSET}\n".encode())
    signature = case + ".minisig"
    subprocess.run(["minisign", "-Sm", SUMS, "-s", "test.key", "-x", signature],
                   cwd=root, env=env, check=True)
    origin = env["KLEANER_UPDATE_SERVER"]
    files = {ASSET: new.read_bytes(), SUMS: (root / SUMS).read_bytes(),
             SUMS + ".minisig": (root / signature).read_bytes()}
    release = dict(tag_name="v1.0.1", html_url=origin + REPO + "/releases/tag/v1.0.1",
                   assets=[dict(name=name, size=len(data), browser_download_url=origin + DOWNLOAD + name)
                           for name, data in files.items()])
    server.files = {DOWNLOAD + name: data for name, data in files.items()}
    server.files[LATEST] = json.dumps(release).encode()
    server.seen = set()
    # No inherited proxy, provider, settings or user-specific paths in the app.
    app = {k: env[k] for k in ("HOME", "USERPROFILE", "TEMP", "TMP", "TMPDIR",
           "CODEX_HOME", "CODEX_SQLITE_HOME", "CLAUDE_CONFIG_DIR", "CLAUDE_CODE_TMPDIR",
           "APPDATA", "LOCALAPPDATA", "KLEANER_UPDATE_KEY", "KLEANER_UPDATE_SERVER")}
    if WINDOWS:
        app["SystemRoot"] = app["WINDIR"] = os.environ["SystemRoot"]
    app.update(PATH=str(root / "bin"), SMOKE_CASE=case)
    result = subprocess.run([exe], cwd=folder, env=app, stdout=subprocess.PIPE,
                            text=True, timeout=100, check=True)
    output = result.stdout
    require(server.seen == set(server.files), "Incomplete local download")
    if case == "checksum":
        require("RESULT The download does not match its signed checksum." in output
                and "Updating" not in output and not (folder / "child").exists(), output)
    else:
        require("Updating" in output and (folder / "child").read_text() == "1.0.1", output)
        if case == "rollback":
            error = ("did not start, so KLeaner kept version 1.0.0." if WINDOWS
                     else "did not confirm startup. KLeaner restored the previous version.")
            require(error in output, output)
        else:
            require("RESULT confirmed" in output, output)
            if WINDOWS:
                time.sleep(8)  # allow child cleanup and the scheduled window close
    require(digest(exe) == digest(new if case == "good" else root / "1.0.0"), "Wrong installed bytes")
    require(not list(folder.glob("*.update-*")), "Updater left staging or backup files")
    print("PASS", case, flush=True)


def main():
    require(len(sys.argv) == 2 and Path(sys.argv[1]).is_absolute(), "Supply a new absolute path")
    base = Path(sys.argv[1])
    base.mkdir()
    env = os.environ.copy()
    for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET"):
        require(key not in env, f"Unexpected {key}")
    for key, sub in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")]:
        env.setdefault(key, str(Path.home() / sub))
    with TemporaryDirectory(dir=base) as tmp:
        root = Path(tmp)
        for name in ("home", "tmp", "tmp/claude", "codex", "claude", "bin", "local", "roaming"):
            (root / name).mkdir()
        for key, sub in dict(HOME="home", USERPROFILE="home", TEMP="tmp", TMP="tmp",
                             TMPDIR="tmp", CODEX_HOME="codex", CODEX_SQLITE_HOME="codex",
                             CLAUDE_CONFIG_DIR="claude", CLAUDE_CODE_TMPDIR="tmp",
                             LOCALAPPDATA="local", APPDATA="roaming").items():
            env[key] = str(root / sub)
        env.update(CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_DEV_DEBUG_ASSERTIONS="true")
        build(root, env)
        # Older minisign only supports Ed25519. New releases require -E for it.
        help_text = subprocess.run(["minisign", "-h"], capture_output=True)
        ed = ["-E"] if b"-E " in help_text.stdout + help_text.stderr else []
        subprocess.run(["minisign", "-G", *ed, "-W", "-s", "test.key", "-p", "test.pub"],
                       cwd=root, env=env, check=True, stdout=subprocess.DEVNULL)
        env["KLEANER_UPDATE_KEY"] = (root / "test.pub").read_text().splitlines()[1]
        with HTTPServer(("127.0.0.1", 0), Handler) as server:
            env["KLEANER_UPDATE_SERVER"] = f"http://127.0.0.1:{server.server_port}"
            # Serve only the release metadata and three public assets.
            server.files = {}
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                for case in ("checksum", "rollback", "good"):
                    exercise(root, env, server, case)
            finally:
                server.shutdown()
                thread.join()


if __name__ == "__main__":
    main()
