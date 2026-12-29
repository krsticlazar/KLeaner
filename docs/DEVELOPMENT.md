# Developing KLeaner

Windows is the release platform. Linux can list sessions and preview plans. Linux previews show the provider path and run only `--version`. Execution and updates are still gated to Windows. Keep deletion disabled on Linux until the executor passes its safety review. Treat unreadable or uncertain session state as potentially open and block the operation.

## Build and test

Use current stable Rust with Cargo, rustfmt and Clippy. Run the commands from the repository root so Cargo picks up the Windows flags in `.cargo/config.toml`.

- On 64-bit Windows, use the `x86_64-pc-windows-msvc` toolchain with Visual Studio C++ Build Tools and the Windows SDK, including the resource compiler.
- On 64-bit Linux, use a C compiler, linker and archiver for bundled SQLite and zstd. Opening the window requires a Wayland or X11 desktop, the corresponding client libraries, xkbcommon and an OpenGL driver. The build and ordinary tests can run without a desktop.

```sh
cargo build --locked
cargo fmt --check
cargo clippy --all-targets --locked
cargo test --locked --no-fail-fast
```

The debug executable is `target/debug/kleaner.exe` on Windows and `target/debug/kleaner` on Linux. For an optimized build run `cargo build --release --locked` and look in `target/release`. A local Linux build may require the build host's glibc version.

All tests are expected to pass on both platforms.

## Check Windows from Linux

Preserve Windows behavior. After every shared change, check Windows types with the GNU target. Add the target once with `rustup target add x86_64-pc-windows-gnu`. Put the MinGW-w64 tools on PATH before running the check. Even without linking, the native build scripts invoke tools with the prefix `x86_64-w64-mingw32-` and the names `gcc`, `ar`, `ranlib` and `windres`.

```sh
cargo check --all-targets --locked --target x86_64-pc-windows-gnu
```

For Rust type checking alone, temporary stand-ins that create the requested output files can satisfy these scripts. Scope their PATH to this command and use a separate Cargo target directory to keep placeholder objects out of real builds. This check leaves native compilation, MSVC linking and Windows runtime behavior unverified. Run the native build and tests on Windows as well.

For Linux dependency changes compare the output of `cargo tree -e features --target x86_64-pc-windows-msvc` before and after in the same checkout.

## Test safely

For native checks use the [Windows test kit](testing/WINDOWS.md).

Use disposable homes and temporary directories for all tests. Never use real Claude or Codex data, including Claude's per-user temporary directory. For a Linux window check, build first, then run this in Bash from the repository root. Close each window before the next launch. The second launch needs XWayland on a Wayland desktop.

```bash
(
  set -eu
  base=$(mktemp -d)
  trap 'rm -rf -- "$base"' EXIT
  export HOME="$base/home" CLAUDE_CONFIG_DIR="$base/claude" CODEX_HOME="$base/codex"
  export CODEX_SQLITE_HOME="$CODEX_HOME" CLAUDE_CODE_TMPDIR="$base/claude-tmp"
  export TMPDIR="$base/tmp" TEMP="$base/tmp" TMP="$base/tmp"
  mkdir -p "$HOME" "$CLAUDE_CONFIG_DIR" "$CODEX_HOME" "$CLAUDE_CODE_TMPDIR" "$TMPDIR"
  env -u DISPLAY target/debug/kleaner
  env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET target/debug/kleaner
)
```

Check the title bar, text, search field, clipboard and scaling. Leave delete and archive actions unconfirmed.

### Linux provider runner

The runner needs procfs with per-thread child lists and kernel support for pidfds with `waitid`. Each command gets a separate KLeaner subreaper. It stops adopted children even after a normal exit and reports an unknown result if it cannot confirm the whole tree has ended.

With Codex 0.180.0, isolated Linux runs of `delete --force` and `archive` on mock sessions left no background server running, with or without `--no-daemon`. Keep `--no-daemon` and repeat this check when testing newer versions.

### Real provider tests

The ordinary suite uses fixtures. The ignored real-program tests in `tests/provider.rs` are Windows-only today. There is no Linux container runner yet. Running ignored tests on a Linux host will skip that coverage.

When porting these tests, use rootless Podman with `--network=none` and a private PID namespace. Run the local model stand-in inside the same container. Mount only the required provider programs read-only. Keep real homes, logins and keys outside. Give each run disposable provider and temporary directories and make the harness reject paths outside them. This keeps host sessions out of process detection and cleanup. Check open, idle, terminated and background sessions, and verify that failures and timeouts leave unrelated data intact. No step requires elevated privileges.
