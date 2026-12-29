# Windows test kit

**Never delete, purge, archive or unarchive the owner's sessions.** Use only disposable sessions in disposable provider folders and disposable projects. Never copy real profiles, settings or transcripts. Skip a check if isolation is uncertain.

## Paste into one Codex session

> Check `git status --short --branch`. From a clean main, run `git pull --ff-only origin main` and `git rev-parse HEAD`. Stop on local changes, divergence or the wrong branch. Read the updated docs/testing/WINDOWS.md. Run its isolated ordinary tests, release build, file properties and console checks. Run the ignored provider suite only if its separate safety conditions hold. Never stop other processes or change my real data. Report the full commit hash, Windows and tool versions, command results, counts, warnings, failures and skips with reasons. Redact private paths and logs. Give me the test directory, owner launch block and manual checklist. No commits, tags, publishing or updates.

## Ordinary checks

Use the [Windows build prerequisites](../DEVELOPMENT.md#build-and-test), Git for Windows and Windows PowerShell. Start a fresh `powershell.exe -NoProfile` in the repository root. Run both ordinary blocks in this shell. If the agent starts a new shell for each command, run both blocks together as one PowerShell script. Use a short, new ASCII path on writable local NTFS outside provider folders, without junctions or links. Change `C:\kl-test` if needed. Stop on errors. Check `$LASTEXITCODE` after each native command and stop if nonzero.

```powershell
$ErrorActionPreference = 'Stop'
$base = 'C:\kl-test'
New-Item -ItemType Directory -Path $base | Out-Null
'profile','codex','claude','tmp','tmp\claude','bin','project' | ForEach-Object {
    New-Item -ItemType Directory -Path "$base\$_" | Out-Null
}
if (!$env:CARGO_HOME) { $env:CARGO_HOME = "$env:USERPROFILE\.cargo" }
if (!$env:RUSTUP_HOME) { $env:RUSTUP_HOME = "$env:USERPROFILE\.rustup" }
Remove-Item Env:KLEANER_TEST_*,Env:KLEANER_UPDATE_* -ErrorAction SilentlyContinue
$env:HOME = $env:USERPROFILE = "$base\profile"
$env:CODEX_SQLITE_HOME = $env:CODEX_HOME = "$base\codex"
$env:CLAUDE_CONFIG_DIR = "$base\claude"
$env:CLAUDE_CODE_TMPDIR = $env:TEMP = $env:TMP = "$base\tmp"
$env:CARGO_TARGET_DIR = "$base\target"
cargo test --locked --no-fail-fast
cargo build --release --locked
$exe = "$base\target\release\kleaner.exe"
(Get-Item $exe).VersionInfo | Select-Object ProductName,FileDescription
```

Both properties should say **KLeaner**. The ordinary suite uses fixtures. Its path guard resolves inherited provider folders, hence the temporary profile even for tests. The socket test needs a short temp path.

Seed two synthetic transcripts like [tests/dump.rs](../../tests/dump.rs). Keep PATH empty of providers because even a preview can run `--version`. Use a pipeline so PowerShell waits for the GUI executable.

```powershell
& {
    $ErrorActionPreference = 'Stop'
    if ([string]::IsNullOrWhiteSpace($base) -or
        !(Test-Path -LiteralPath $base -PathType Container) -or
        $env:CODEX_HOME -ne "$base\codex" -or
        $env:CODEX_SQLITE_HOME -ne "$base\codex" -or
        $env:CLAUDE_CONFIG_DIR -ne "$base\claude" -or
        $env:CLAUDE_CODE_TMPDIR -ne "$base\tmp" -or
        $env:USERPROFILE -ne "$base\profile") {
        throw 'Missing or mismatched test environment. Stop and repeat setup in a fresh directory.'
    }
    $env:PATH = "$base\bin"
    $a = 'aaaaaaaa-0000-4000-8000-000000000001'
    $c = 'cccccccc-0000-4000-8000-000000000003'
    $d = "$base\codex\sessions\2026\12\13"
    $p = "$base\claude\projects\x"
    New-Item -ItemType Directory -Path $d,$p | Out-Null
    @{type='session_meta'; payload=@{id=$a; cwd="$base\project"}} |
        ConvertTo-Json -Compress | Set-Content "$d\rollout-2026-12-13T12-00-00-$a.jsonl" -Encoding ASCII
    @{type='user'; sessionId=$c; cwd="$base\project"; message='test'} |
        ConvertTo-Json -Compress | Set-Content "$p\$c.jsonl" -Encoding ASCII
    & $exe --dump | Out-Host
    & $exe --plan codex archive $a | Out-Host
    & $exe --plan claude delete $c | Out-Host
    & $exe --dump | Out-Host
}
```

Expect both IDs and only roots under `$base` in both inventories. Each plan should print “Nothing was archived or deleted”. Blocked plans are expected without provider programs. Neither CLI mode can execute an action. Keep the test directory for the owner and close the shell.

## Real providers (optional, Windows only)

Use a separate disposable Windows VM with no owner data, shared folders, logins, keys or unrelated provider processes. Skip on the agent's own desktop. Before going offline, prepare the clone at the same hash, run the ordinary build and run `cargo test --locked --test provider --no-run` to cache test dependencies. Allow loopback only. Use trusted native `codex.exe` and `claude.exe` on PATH, [tested versions](../GUIDE.md#tested-versions), Git for Windows with `Git\cmd` on PATH and `Git\bin\bash.exe` present, PowerShell, cmd and pseudo console support.

In a fresh shell in the VM keep its actual disposable USERPROFILE and normal PATH. Leave provider overrides and KLEANER_TEST_* unset. Use a fresh short temp directory **outside the profile**. It and all ancestors must be free of `.claude`, `.codex`, `CLAUDE.md`, `CLAUDE.local.md` and `AGENTS.md`. GUI tests also check SystemRoot and its ancestors.

```powershell
$env:TEMP = $env:TMP = (New-Item -ItemType Directory -Path C:\kl-tmp -ErrorAction Stop).FullName
cargo test --locked --test provider -- --ignored --test-threads=1
```

[The harness](../../tests/common/process.rs) clears child environments and supplies per-case homes, SQLite, AppData and temp folders. It uses a loopback model stand-in and proxy settings. Tests run real deletes, purges and archive operations. [Leak checks](../../tests/common/mod.rs) enumerate names under the parent profile's `.claude` and `.codex`. Environment overrides cannot isolate Windows credentials, processes or network access. The harness removes its fixtures after each case. Discard the VM after testing.

## Owner checklist

**Never launch the test exe from Explorer or directly from a new shell. It can list real sessions and enable permanent Delete and Purge actions.**

For the first two checks, open `powershell.exe -NoProfile`, set `$base` below to the exact test directory reported by the agent and paste the entire block together.

```powershell
& {
    $ErrorActionPreference = 'Stop'
    $base = 'C:\kl-test'
    if (!(Test-Path -LiteralPath $base -PathType Container)) {
        throw 'Test directory missing. Stop and check the path with the agent.'
    }
    $env:HOME = $env:USERPROFILE = "$base\profile"
    $env:CODEX_SQLITE_HOME = $env:CODEX_HOME = "$base\codex"
    $env:CLAUDE_CONFIG_DIR = "$base\claude"
    $env:CLAUDE_CODE_TMPDIR = $env:TEMP = $env:TMP = "$base\tmp"
    $env:PATH = "$base\bin"
    & "$base\target\release\kleaner.exe"
}
```

**Confirm that only the two synthetic sessions appear, one per tab under the test project. Otherwise close KLeaner immediately.** Close the test shell when finished.

- [ ] Check the KLeaner title and icon, Information guide and notices, browser links and Delete on server instructions. Avoid server actions. The GUI checks for updates online.
- [ ] Refresh both tabs. Inspect project grouping, sizes, session details, selection and text, project, status, size and age filters. Use synthetic rows for viewing only.
- [ ] For the remaining provider checks use the disposable VM with separate genuine test sessions created there against a local stand-in. Skip if unavailable. Build with `cargo build --release --locked` in the fresh VM shell. Use that shell for providers and `.\target\release\kleaner.exe` (default Cargo target directory). Check its `--dump` roots first. In **What will happen?** verify program path, version, files, commands and leftovers. Cancel and check nothing changed.
- [ ] Keep a test session open and refresh. A locked Codex session should block deletion. A Codex server or desktop app can block all Codex sessions. Any running Claude program blocks all Claude sessions. Never bypass a block.
- [ ] In a separate fixture link a session subfolder **below** the provider root to another disposable folder with a junction or symlink. [The root itself may be a link](../../src/store.rs), so keep it unlinked. Expect refusal or exclusion and an unchanged target.
- [ ] Archive and unarchive a standalone Codex session. Delete one closed session per provider. Review Details, refresh and check unrelated sessions and project files remain. Test Claude-only Purge separately on a throwaway project with no shared memory or worktrees. Check the extra confirmation.
- [ ] **Deferred until two published builds are available, before 1.0.0 (first candidate v1.0.0-rc.1)** — verify Update & restart between two published KLeaner builds and check the new version. Do not create a tag or release for this test.

### Where KLeaner looks

On Windows [Claude](../../src/claude.rs) and [Codex](../../src/codex.rs) use CLAUDE_CONFIG_DIR and CODEX_HOME, falling back to `USERPROFILE\.claude` and `USERPROFILE\.codex`. HOME alone has no effect. Claude appends `\claude` to CLAUDE_CODE_TMPDIR, then TEMP or TMP as fallbacks. Claude settings can make roots unknown. Codex `config.toml` can override CODEX_SQLITE_HOME with `sqlite_home` and add `log_dir`. The default database folder is CODEX_HOME. Stop on unexpected or unknown roots. [Provider commands](../../src/run/windows.rs) inherit the app environment. Process detection is machine-wide and cannot see all WSL, container or remote users of shared data.
