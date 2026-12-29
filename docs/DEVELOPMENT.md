# Developing KLeaner

The Windows and Linux interfaces support deletion, archiving and updates. Linux uses the application ID `kleaner` for `kleaner.desktop` and opens HTTPS links with `xdg-open`. Treat unreadable or uncertain session state as potentially open and block the operation.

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

Run the Linux installer tests with `sh tests/install-linux.sh`. On Debian and Ubuntu, also run `dash tests/install-linux.sh dash`.

## Prepare a release (step 4.6)

Run `packaging/linux/build.sh` from the release commit. Check the printed commit ID against the intended tag. The script builds from a Git archive and writes the Linux files to `dist/VERSION/`. Use the generated `install.sh`, which points to that version's tag.

For a Linux-only GitHub pre-release, use the generated `SHA256SUMS.txt` covering the Linux executable, `kleaner.png` and `install.sh`. Mark it as a pre-release so the latest stable download still points to a release with a Windows executable.

For a release on both platforms, regenerate **one** `SHA256SUMS.txt` on Linux with plain `sha256sum` over those three files and the Windows executable. Use the exact release filenames. Both updaters use this same signed list.

In either case, keep the default two spaces between each hash and filename and use LF line endings. The installer is stricter than the updaters and rejects `HASH *name` entries and Windows (CRLF) line endings.

Verify all entries against the final files. The owner signs the final list with the Ed25519 release key.

Before publishing, make a temporary copy of the generated `install.sh`. Change only `base` to the local release directory's `file://` URL and curl's `--proto` argument from `'=https'` to `'=file'`. Keep the release public key unchanged. Run the copy with a disposable `HOME` and `minisign` installed. Confirm that signature verification, checksum checks and installation all succeed.

Publish the original installer and other release files alongside `SHA256SUMS.txt` and `SHA256SUMS.txt.minisig`. After publishing, set a fresh disposable `HOME` in the shell and run the installation command from the release notes unchanged once.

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

The ordinary suite uses fixtures. For the 57 container cases on Linux run `tests/providers-linux.sh` from the repository root. To select a case, append its exact name, for example `linux::codex_busy`. The helper test `common::process::invoke` is internal. Running the real tests directly on the host fails the isolation check.

The script targets x86-64 Linux with glibc libraries under `/lib64` (tested on Fedora 45). It needs rootless Podman with CPU limits, Python 3, Bash, the Cargo dependencies cached locally and both native programs on PATH. It resolves the supported npm Codex launcher to its native binary. It builds offline and assembles a minimal temporary root filesystem from Bash and local libraries. No image pull or login is needed.

Each case runs alone as UID 1000 with private PIDs, no external network, fresh tmpfs mounts for `/home` and `/tmp`, and read-only mounts for the test binary and both providers. The container runs its own loopback mock. The test clears the provider environment and supplies disposable paths and dummy authentication for the mock. KLeaner's Linux runner executes every provider command, including both version checks, via `/proc/self/fd/N`.

### Linux observations for the executor

[Recorded output](../tests/common/linux-output.json) holds the exit codes and both streams including final newlines. The tests substitute the session ID, sandbox root, encoded project folder and exact settings key. Review output and file differences before extending the tested versions.

- Claude Code 2.1.358 listed three items and left the sandbox unchanged on dry run. With `--yes` it removed the transcript directory including memory, removed the settings entry and filtered the prompt history. It wrote markers under `state/deleted-transcripts`. Both commands warned on stderr about retained backups.
- Purging `x/App` preserved the settings, prompts, transcript and memory of `x/app`. A stored `x/App/` in settings and history also matched the argument `x/App`. The plan printed the trailing slash in the settings key.
- With either `TMPDIR` alone or `CLAUDE_CODE_TMPDIR` alone, the print turns left `cc-socks` and `claude-1000` under the selected folder. An inotify watch saw no new entries directly under `/tmp` during those turns or purges. This covers these commands only.
- Codex 0.180.0 with `--disable=plugins --no-daemon` moved the rollout unchanged between dated sessions and the flat archive. The threads row followed the path and archive flag. Delete removed the rollout and row. Other SQLite files including WAL and shared memory can change.
- While a turn waited on the mock, forced delete exited 1 with empty stdout and a generic failure on stderr. The turn completed after release and the rollout remained. The message alone cannot identify a busy session.
