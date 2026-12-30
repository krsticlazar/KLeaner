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

## Prepare a release

Replace `COMMIT` below with the full hash to tag. Use clean checkouts of that same commit on both systems. Keep main at `COMMIT` until tagging. Record Windows results only in the GitHub release text. Stop on any mismatch or failed check.

### Build once on Windows

Follow the [Windows kit](testing/WINDOWS.md) with native x64 MSVC. Stop if `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` is set. Either can override the static CRT and DLL protection flags from `.cargo/config.toml`. Check `git rev-parse HEAD` against `COMMIT`. From the repository root, the kit runs `cargo build --release --locked` with `CARGO_TARGET_DIR` set to `$base\target`. The result is `$base\target\release\kleaner.exe` (normally `target\release\kleaner.exe`). Keep the SHA-256 recorded at build time.

Only after the entire agent suite (including isolated debug updates) passes may the owner start manual checks. After those pass, close KLeaner. Replace `BUILD_SHA256` with the hash from the kit. In fresh PowerShell use the kit's actual test path and the drive letter of the shared **Data** disk (example `D:`). Adjust the example hand-over folder on both systems to match the agreed location on Data. Copy the tested bytes under the exact [updater filename](../src/update/mod.rs). Do not rebuild.

```powershell
$ErrorActionPreference = 'Stop'
$exe = 'C:\kl-test\target\release\kleaner.exe'
$folder = 'D:\KLeaner-COMMIT'
$name = 'kleaner-1.0.0-windows-x86_64.exe'
$hash = (Get-FileHash $exe -Algorithm SHA256).Hash
if ($hash -ne 'BUILD_SHA256') { throw 'Replace BUILD_SHA256 with the recorded hash and check the build' }
New-Item -ItemType Directory -Path $folder | Out-Null
Copy-Item -LiteralPath $exe -Destination "$folder\$name"
if ((Get-FileHash "$folder\$name" -Algorithm SHA256).Hash -ne $hash) { throw 'Copy mismatch' }
$hash.ToLowerInvariant()
```

Keep the hash separately for Linux. Save work and run `shutdown /s /t 0` before mounting Data on Linux. Fast Startup can leave NTFS hibernated.

### Assemble on Linux

From the repository root on x86-64 Linux with rootless Podman, substitute the actual Data mount path and replace `BUILD_SHA256` with the lowercase Windows hash. The script builds from a Git archive of HEAD. Check its printed commit and the three initial OKs before proceeding. Use the generated installer pointing to the version tag.

```sh
(
    set -eu
    test "$(git rev-parse HEAD)" = COMMIT
    test -z "$(git status --porcelain)"
    packaging/linux/build.sh
    cd dist/1.0.0
    sha256sum --check --strict SHA256SUMS.txt
    win=kleaner-1.0.0-windows-x86_64.exe
    cp "/mnt/Data/KLeaner-COMMIT/$win" .
    printf '%s  %s\n' BUILD_SHA256 "$win" | sha256sum --check --strict -
    sha256sum kleaner-1.0.0-linux-x86_64 kleaner.png install.sh "$win" > SHA256SUMS.txt
    sha256sum --check --strict SHA256SUMS.txt
)
```

Require four OKs. Both updaters use this one list. Keep one entry per exact basename, 64 hex digits, two spaces and LF. The updaters also accept a space and `*` and reject conflicting hashes for the same name. The [installer](../packaging/linux/install.sh) needs exactly one Linux executable and one icon entry and cannot use the star form or CRLF for those entries.

### Sign and verify

In `dist/1.0.0` only the owner signs the checked list. Keep the private key on Linux. Stop on any failure and leave the signed bytes unchanged.

```sh
minisign -Sm SHA256SUMS.txt -s ~/.minisign/kleaner-ed.key -x SHA256SUMS.txt.minisig
```

Then verify the signature and all four files in the same directory.

```sh
minisign -Vm SHA256SUMS.txt -x SHA256SUMS.txt.minisig -P RWQ/bVJ5HI7oe6XkZR2U4UUv1tknoyayc5GSJPnbisxI0O+IyLmfXMFT &&
    sha256sum --check --strict SHA256SUMS.txt
```

Before publishing, make a temporary copy of the generated `install.sh`. Change only `base` to the local release directory's `file://` URL and curl's `--proto` argument from `'=https'` to `'=file'`. Keep the release public key unchanged. Run the copy with a disposable `HOME` and `minisign` installed. Confirm that signature verification, checksum checks and installation all succeed.

For the approved stable release, use tag `v1.0.0` on the tested commit. Publish the four listed files alongside `SHA256SUMS.txt` and `SHA256SUMS.txt.minisig`. After publishing, set a fresh disposable `HOME` in the shell and run the installation command from the release notes unchanged once.

## Check Windows from Linux

Preserve Windows behavior. After every shared change, check Windows types with the GNU target. Add the target once with `rustup target add x86_64-pc-windows-gnu`. Put the MinGW-w64 tools on PATH before running the check. Even without linking, the native build scripts invoke tools with the prefix `x86_64-w64-mingw32-` and the names `gcc`, `ar`, `ranlib` and `windres`.

```sh
cargo check --all-targets --locked --target x86_64-pc-windows-gnu
```

For Rust type checking alone, temporary stand-ins that create the requested output files can satisfy these scripts. Scope their PATH to this command and use a separate Cargo target directory to keep placeholder objects out of real builds. This check leaves native compilation, MSVC linking and Windows runtime behavior unverified. Run the native build and tests on Windows as well.

For Linux dependency changes compare the output of `cargo tree -e features --target x86_64-pc-windows-msvc` before and after in the same checkout.

## Test safely

For native checks use the [Windows test kit](testing/WINDOWS.md).

Use disposable homes and temporary directories for all tests. Never use real Claude or Codex data, including Claude's per-user temporary directory.

### Fedora GNOME hand test

From this checkout run `tests/hand-test-linux.sh`. It builds the branch binary offline and uses rootless Podman, private PIDs and an isolated network namespace. It requires the existing Fedora x86-64 libraries with Mesa software rendering, Bash, Python 3, cached Cargo dependencies and native Codex 0.180.0 and Claude Code 2.1.358 on PATH. It makes no image pull or host package changes. The root filesystem and provider executables are read-only. HOME and temporary storage are fresh tmpfs mounts. The script does not mount any real provider home, account file or project. The only desktop resource forwarded is the selected Wayland socket. No host GPU device, X11 socket or session bus is forwarded.

Close the window or press Ctrl+C in the launching terminal to stop. Run `tests/hand-test-linux.sh --reset` to recreate the fixture. Each invocation starts fresh and closing it discards changes. Use `tests/hand-test-linux.sh --headless` to exercise fixture inventory and plans with no display connection. The local mock only listens inside the container.

Forwarding a Wayland socket gives the container a real client connection to your compositor. A client can display windows and may access clipboard data while focused, or invoke other compositor-advertised interfaces. A read-only socket mount still allows protocol messages. The container runs with SELinux labeling disabled so it can reach the socket. Run only the trusted branch and pinned binaries. Use headless mode when no window is needed.

Check project details, hidden and partial selection, coupled subagents, blocked and verified effects, empty folders, consent, stops and results. After deleting a synthetic session, check that its typed prompt can still be found in the fixture history. After purging Claude-Alpha, check that the fixture prompt under Claude-Settings-only and its last-session reference stay outside the native Purge scope. Claude settings can stay and Codex may update its index and databases through its native command. Try Tab, Space, Enter, Escape, scrolling and the smallest window.

### Deletion review and verification

The UI passes exact selected IDs, visible IDs and explicit project choices to the batch planner. The planner compares native previews with ownership and survivor evidence, orders nested projects and selected consumers before their dependencies, and avoids overlapping native and direct effects. The final confirmation covers the reviewed scope. A retry carries the previous reviewed scope and result in memory, checks current storage and cannot expand the earlier authority.

Single Delete removes reviewed private session files. Codex also runs its native exact-ID command, which owns all changes to its shared stores. Typed prompts and other shared records can stay after Delete. The ordinary suite checks shared files byte for byte against the expected native effects. On pinned Linux, private cleanup includes verified Codex capability markers and Claude task-output and debug links. Empty-folder operations use observed physical directories and empty-only removals.

Claude Code controls all Purge changes to prompt history and account settings. KLeaner checks the native remainder through follow-up previews, exact project settings keys and the batch’s reviewed scope. Root identity, file identity, links, mount boundaries, open processes, shared ownership and scope changes can block effects. The batch reports remaining or unverified effects. Windows supports scoped native Purge, bounded batch retry and empty-folder inspection. Additional private cleanup, empty-folder pruning and restricted memory removal are Linux-only pending native checks.

### Linux provider runner

The runner needs procfs with per-thread child lists and kernel support for pidfds with `waitid`. Each command gets a separate KLeaner subreaper. It stops adopted children even after a normal exit and reports an unknown result if it cannot confirm the whole tree has ended.

With Codex 0.180.0, isolated Linux runs of `delete --force` and `archive` on mock sessions left no background server running, with or without `--no-daemon`. Keep `--no-daemon` and repeat this check when testing newer versions.

### Real provider tests

The ordinary suite uses fixtures. For the isolated provider cases on Linux run `tests/providers-linux.sh` from the repository root. To select a case, append its exact name, for example `linux::codex_busy`. The helper test `common::process::invoke` is internal. `kit::seed_and_check` is run by the hand-test script. Running the real tests directly on the host fails the isolation check.

The script targets x86-64 Linux with glibc libraries under `/lib64` (tested on Fedora 45). It needs rootless Podman with CPU limits, Python 3, Bash, the Cargo dependencies cached locally and both native programs on PATH. It resolves the supported npm Codex launcher to its native binary. It builds offline and assembles a minimal temporary root filesystem from Bash and local libraries. No image pull or login is needed.

Each case runs alone as UID 1000 with private PIDs, no external network, fresh tmpfs mounts for `/home` and `/tmp`, and read-only mounts for the test binary and both providers. The container runs its own loopback mock. The test clears the provider environment and supplies disposable paths and dummy authentication for the mock. KLeaner's Linux runner executes every provider command, including both version checks, via `/proc/self/fd/N`.

### Linux observations for the executor

[Recorded output](../tests/common/linux-output.json) holds the exit codes and both streams including final newlines. The tests substitute the session ID, sandbox root, encoded project folder and exact settings key. Review output and file differences before extending the tested versions.

- Claude Code 2.1.358 listed three items and left the sandbox unchanged on dry run. With `--yes` it removed the transcript directory including memory, removed the settings entry and filtered the prompt history. It wrote markers under `state/deleted-transcripts`. Both commands warned on stderr about retained backups.
- Purging `x/App` preserved the settings, prompts, transcript and memory of `x/app`. A stored `x/App/` in settings and history also matched the argument `x/App`. The plan printed the trailing slash in the settings key.
- With either `TMPDIR` alone or `CLAUDE_CODE_TMPDIR` alone, the print turns left `cc-socks` and `claude-1000` under the selected folder. An inotify watch saw no new entries directly under `/tmp` during those turns or purges. This covers these commands only.
- Codex 0.180.0 with `--disable=plugins --no-daemon` moved the rollout unchanged between dated sessions and the flat archive. The threads row followed the path and archive flag. Delete removed the rollout and row. Other SQLite files including WAL and shared memory can change.
- While a turn waited on the mock, forced delete exited 1 with empty stdout and a generic failure on stderr. The turn completed after release and the rollout remained. The message alone cannot identify a busy session.
