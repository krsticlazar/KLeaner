# Windows test kit

**Agent scope ends after the isolated console and updater checks. Never delete, purge, archive or unarchive any real session, including throwaways.** Use only disposable sessions in disposable provider folders and disposable projects. The agent must never copy real profiles, settings or transcripts. Skip a check if isolation is uncertain.

## Paste into one Codex session

Replace `COMMIT` with the full hash intended for the tag.

> Check `git status --short --branch`. From a clean main, run `git pull --ff-only origin main` and `git rev-parse HEAD`. Stop on local changes, divergence, the wrong branch or a HEAD different from `COMMIT`. Read the updated docs/testing/WINDOWS.md. Run its isolated ordinary tests, release build, file properties, console checks and isolated updater script. Never use `2>&1` in Windows PowerShell 5.1. Skip all ignored real-provider tests and all owner steps. Never stop other processes or change my real data. Report the full commit hash, executable SHA-256, Windows and tool versions, command results, counts, warnings, failures and skips with reasons. Redact private paths and logs. Give me the test directory, owner launch block and manual checklist. No commits, tags, publishing or updates outside the isolated script.

## Isolated checks for the agent

Use the [Windows build prerequisites](../DEVELOPMENT.md#build-and-test), Git for Windows and Windows PowerShell. Start a fresh `powershell.exe -NoProfile` in the repository root. Run both ordinary blocks in this shell. If the agent starts a new shell for each command, run both blocks together as one PowerShell script. Use a short, new ASCII path on writable local NTFS outside provider folders, without junctions or links. Change `C:\kl-test` if needed. In Windows PowerShell 5.1 keep stderr separate. Do not use `2>&1`. Stop on errors. Check `$LASTEXITCODE` after each native command and stop if nonzero.

```powershell
$ErrorActionPreference = 'Stop'
python.exe -c "import sys; assert sys.version_info >= (3,12)"
if ($LASTEXITCODE -ne 0) { throw 'Python 3.12 or later is required' }
minisign -v
if ($LASTEXITCODE -ne 0) { throw 'Cannot run minisign' }
$base = 'C:\kl-test'
if ((Test-Path Env:RUSTFLAGS) -or (Test-Path Env:CARGO_ENCODED_RUSTFLAGS)) {
    throw 'Rust flag overrides can disable static CRT and DLL protection. Stop.'
}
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
rustc -vV
if ($LASTEXITCODE -ne 0 -or (rustc --print host-tuple) -ne 'x86_64-pc-windows-msvc' -or $env:CARGO_BUILD_TARGET) {
    throw 'Use native x64 MSVC without a Cargo target override'
}
cargo test --locked --no-fail-fast
if ($LASTEXITCODE -ne 0) { throw 'Tests failed' }
cargo build --release --locked
if ($LASTEXITCODE -ne 0) { throw 'Build failed' }
$exe = "$base\target\release\kleaner.exe"
(Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
$info = (Get-Item $exe).VersionInfo
$info | Select-Object ProductName,FileDescription,FileVersion,ProductVersion
if ($info.ProductName -cne 'KLeaner' -or $info.FileDescription -cne 'KLeaner' -or
    $info.FileVersion -ne '1.0.0' -or $info.ProductVersion -ne '1.0.0') {
    throw 'Unexpected executable properties'
}
```

Both names must say **KLeaner** and both versions **1.0.0**. The ordinary suite uses fixtures. Its path guard resolves inherited provider folders, hence the temporary profile even for tests. The socket test needs a short temp path.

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
    if ($LASTEXITCODE -ne 0) { throw 'Console check failed' }
    & $exe --plan codex archive $a | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Console check failed' }
    & $exe --plan claude delete $c | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Console check failed' }
    & $exe --dump | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Console check failed' }
}
```

Expect both IDs and only roots under `$base` in both inventories. Each plan should print “Nothing was archived or deleted”. Expect the requested ID and a block with no provider program available. Purge previews are GUI-only. Neither CLI mode can execute an action. Keep the test directory for the owner and close the shell.

Skip the ignored tests in `tests/provider.rs` on this desktop. They run real provider actions and [check for leaks](../../tests/common/mod.rs) by enumerating names in the parent profile's provider folders.

### Isolated updater checks for the agent

The owner must provide Python 3.12+ (`python.exe`) and minisign (`minisign.exe` with Ed25519 support) on PATH before testing. Portable copies are fine. The agent installs nothing. Run the updater block **outside the Codex sandbox on the visible Windows desktop** with OpenGL and the Cargo cache from the successful ordinary build. Set a long command timeout (for example, 60 minutes) for the two builds. For each repeat use a new folder name in the Python command, such as `$base\update2`. No external server or Python packages are needed.

Close the console-test shell. From the same repository root in **fresh** Windows PowerShell 5.1 (`powershell.exe -NoProfile`), set the actual test base. Keep other KLeaner windows unchanged. Do not close them, even on failure. Compare their process IDs, start times, paths and window handles before and after, including any renamed copies known to the owner. Keep these details private. If a renamed copy is running, add its process name without `.exe` to the list below. Stop if you cannot identify or inspect them.

```powershell
$ErrorActionPreference = 'Stop'
$base = 'C:\kl-test'
if (!(Test-Path "$base\target\release\kleaner.exe" -PathType Leaf)) { throw 'Wrong test base' }
$names = @('kleaner*','maskl*')
function Get-KLeanerSnapshot {
    Get-Process | Where-Object {
        $procName = $_.ProcessName
        @($names | Where-Object { $procName -like $_ }).Count -gt 0
    } | Sort-Object Id | ForEach-Object {
        if (!$_.Path -or !$_.StartTime) { throw 'Cannot verify existing process' }
        "$($_.Id)|$($_.StartTime.Ticks)|$($_.Path)|$($_.MainWindowHandle)"
    }
}
$before = @(Get-KLeanerSnapshot)
try {
    python.exe -I .\docs\testing\update_smoke.py "$base\update"
    if ($LASTEXITCODE -ne 0) { throw 'Updater test failed' }
} finally {
    $after = @(Get-KLeanerSnapshot)
    if (($before -join "`n") -cne ($after -join "`n")) { throw 'KLeaner processes changed' }
    "Unchanged external process count: $($before.Count)"
}
```

Require **PASS checksum**, **PASS rollback**, **PASS good**, exit 0 and an unchanged snapshot. Report all four outcomes. The script waits up to 40 seconds for the new executable to unlock. If the window is still running 20 seconds after the close request, it writes `close-failed` and exits, which fails the test. A leftover temporary directory reported after cleanup can wait until the next Windows start. These Windows runs are pending. A Linux run checks the shared download logic and Linux replacement with a headless confirmation. It cannot verify the Windows GUI, process handling or rollback.

[The script](update_smoke.py) extracts HEAD into a fresh temporary directory, uses private provider homes and a separate build target, and serves mock GitHub metadata and assets on loopback. Only debug builds honor [KLEANER_UPDATE_SERVER and KLEANER_UPDATE_KEY](../../src/update/mod.rs). A disposable Ed25519 key signs each test list. The server never serves that key. No real signing key, release binary, checkout file or commit is changed.

Only the extracted copy changes. The script sets the second package version to 1.0.1 in both Cargo files. In `src/main.rs` it drives the real `update::check` and `update::install` instead of clicking the old window’s buttons, records the child version, simulates early exit for rollback and schedules the successful child window to close. The updater itself is unchanged.

- **Checksum** signs an incorrect hash for the actual new executable. Expect the signed-checksum error before replacement, no child and unchanged 1.0.0 bytes.
- **Rollback** starts the valid 1.0.1 executable with `--updated` but exits before confirmation. Require the rollback message and restored 1.0.0 bytes.
- **Good** starts the 1.0.1 window through the normal Windows startup path. The parent must receive the real `maskl-update-started` confirmation and the installed hash must match 1.0.1. All cases require no staging or backup files left behind.

## Owner checklist

**Start only after every required agent check passes.** Keep main at `COMMIT` until tagging. Record Windows results only in the GitHub release text, without editing the tested commit.

### View synthetic data

**For these isolated checks never launch the exe from Explorer or directly from a new shell. It can list real sessions and enable permanent Delete and Purge actions.**

For the synthetic checks, open `powershell.exe -NoProfile`, set `$base` below to the exact test directory reported by the agent and paste the entire block together.

```powershell
& {
    $ErrorActionPreference = 'Stop'
    $base = 'C:\kl-test'
    if (!(Test-Path -LiteralPath $base -PathType Container)) {
        throw 'Test directory missing. Stop and check the path with the agent.'
    }
    Remove-Item Env:KLEANER_TEST_*,Env:KLEANER_UPDATE_* -ErrorAction SilentlyContinue
    $env:HOME = $env:USERPROFILE = "$base\profile"
    $env:CODEX_SQLITE_HOME = $env:CODEX_HOME = "$base\codex"
    $env:CLAUDE_CONFIG_DIR = "$base\claude"
    $env:CLAUDE_CODE_TMPDIR = $env:TEMP = $env:TMP = "$base\tmp"
    $env:PATH = "$base\bin"
    & "$base\target\release\kleaner.exe"
}
```

**Confirm that only the two synthetic sessions appear, one per tab under the test project. Otherwise close KLeaner immediately.** Close the test shell when finished.

- [ ] Check the KLeaner title and icon, **Information** guide and **Third-party notices**, browser links and Delete on server instructions. Avoid server actions. The GUI checks for updates online.
- [ ] Refresh both tabs. Inspect project grouping, sizes, session details, selection and text, project, status, size and age filters. Use synthetic rows for viewing only.
- [ ] Check readability, layout and controls at both 100% and 200% Windows display scale. Restore the original scale. Close the window normally and verify it exits.

### Real CLI checks for the owner only

**Do these by hand. Never delegate them to the agent.** Close the synthetic window and shell first.

1. **Back up before testing.** Close KLeaner, both CLIs and all agents. In normal PowerShell, run `& 'C:\kl-test\target\release\kleaner.exe' --dump | Out-Host` with the actual build path. Read the `root` lines to locate the actual data. This read-only inventory prints private paths. **Never paste it to the agent.**

   With nothing using the data, copy the complete `%USERPROFILE%\.codex` and `%USERPROFILE%\.claude` folders and `%USERPROFILE%\.claude.json` (if present) into a new private, unsynced local folder such as `%LOCALAPPDATA%\KLeaner-backup-20261229`. Include any custom homes and separate database or log folders [listed below](#where-kleaner-looks). Record original paths. Compare file counts and total **Size** in Explorer Properties for each source and copy. Stop on uncertain paths, copy errors or mismatches. This backup excludes the Claude temp root (usually `%TEMP%\claude`), where KLeaner also removes the session's temporary folder. **The backup contains login credentials and conversations. Keep it private and delete it once testing and any recovery are complete.**
2. Compare `codex --version` and `claude --version` with the [tested ranges](../GUIDE.md#tested-versions). KLeaner asks you to accept newer versions and blocks older or unknown ones. In a normal terminal with your usual CLI settings, create four fresh, empty sibling folders outside any repository, for example `C:\KL-Codex-71`, `C:\KL-Claude-82`, `C:\KL-Empty-93` and `C:\KL-Files-94`. Choose new suffixes if previously used. Keep them free of links, shared memory, worktrees and nested projects. Start the first two CLIs in separate terminals and save the last two for step 3. In each folder start the indicated CLI and send just the matching prompt. Wait for the reply. Use a fresh session each time.

   | Folder | CLI | Prompt |
   | --- | --- | --- |
   | `KL-Codex-71` | `codex --no-daemon --sandbox read-only` | Reply only KL-CODEX-71 |
   | `KL-Claude-82` | `claude` | Reply only KL-CLAUDE-82 |
   | `KL-Empty-93` | `claude` | Reply only KL-EMPTY-93 |
   | `KL-Files-94` | `claude` | Reply only KL-FILES-94 |

3. **Check blocking while the first two sessions are open.** From another normal PowerShell window run `& 'C:\kl-test\target\release\kleaner.exe'` using the agent's actual build path. This time real sessions will appear. Refresh, **Deselect all** and verify the full project path and ID before trying **Delete** on each test row separately. Expect a block for the open Codex session and for Claude. Never confirm this check. Close both CLIs, create and close each of the last two Claude sessions. **Any running Claude program, including an agent, blocks all Claude deletions and purges.** A Codex background server can block all Codex sessions. Refresh and respect any remaining block.
4. **Prepare memory with all providers closed.** In each Claude test row's details, match **Project path** and **ID** to the one `<ID>.jsonl` under the Claude home’s `projects\<encoded-project>`. Never guess the encoded name. Beside that transcript create `memory` if absent. Stop on links, other sessions, existing memory contents or any doubt about ownership. Check hidden files too. Leave `KL-Empty-93`'s memory folder completely empty. In `KL-Files-94` create `memory\MEMORY.md` and `memory\test.md` containing harmless test text. In `KL-Claude-82` create `memory\MEMORY.md` as a marker for Delete. Refresh.
5. **Before every action**, use **Deselect all** before filtering, then match the full project path and session in Details. Select only the row or project specified below. Open **What will happen?** and check the native path and version under **Program**, sessions, files, commands and leftovers. A supported npm launcher resolves to its underlying executable. **Cancel if anything unexpected is selected or listed.** Cancel the first unblocked preview and verify the session remains. On a throwaway result, use **Copy results**, paste into Notepad and compare with the result. Close without saving or sharing private data. After each confirmed action check **Details**, refresh and verify unrelated sessions remain unchanged. Stop on any unexpected result.
   - [ ] On **Codex**, select only the standalone session in `KL-Codex-71` and **Archive**. Find that same session under **Archived**, select it alone and **Unarchive**. Clear the filter, select it alone again and **Delete**.
   - [ ] On **Claude Code**, select only the session in `KL-Claude-82` and **Delete**. The transcript should disappear and the memory marker should stay.
   - [ ] Clear filters and select the entire **KL-Empty-93** project alone. Choose **Purge project data and memory**. The GUI runs `claude purge PROJECT-FOLDER --dry-run`. In **What will happen?** expect the one test session, a **Folder** line for the empty `memory` directory under **Commands, files and folders**, the scope of prompt removal including subfolders, the project settings entry and the `--yes` command. The general **Memory** description alone does not count. Stop if memory is shared, the plan omits the folder or any unexpected data appears. Read the extra acknowledgement before confirming.
   - [ ] Repeat separately for **KL-Files-94**. Check both **File** paths for the memory files in the plan before confirming.

   - [ ] After both purges, clear selection and filters. Choose **No sessions left** under status on **Claude Code**. Open only **KL-Claude-82** by its full project path. These rows have no checkbox. In its details choose **Purge project data and memory**. Require the `memory\MEMORY.md` marker under **What will happen?**, no sessions and only this project's data. Confirm, expect **Deleted**, refresh and verify the marker and project row disappear.

   For **each** purge, require a clean **Deleted** in **Details**, never **Result unknown**, **Only partly done** or a warning. Verify that no transcript or memory folder remains, the working directory stays and unrelated data is unchanged. The Delete marker must survive until the third purge. Stop and report any discrepancy before continuing.

**Recovery.** Close KLeaner, both CLIs and all agents. Try [Bring back one session](../GUIDE.md#bring-back-one-session) first. A full rollback is a last resort **because it loses everything newer in the restored locations**. Move the current folders and file aside privately, including separate database folders and all SQLite sidecars. Copy the backup to the original paths without merging. Verify your sessions before deleting private copies. Recovery after Purge is untested.

### Hand over the tested executable

After all current checks pass, close the app and follow [Build once on Windows](../DEVELOPMENT.md#build-once-on-windows) to copy the same executable to Data and compare hashes. Save a redacted `WINDOWS_RESULTS.txt` beside the executable on Data with the full commit, filename, SHA-256, tool and provider versions, counts, results for each check, skips with reasons, warnings and errors. Keep dumps, backups, paths and conversations private.

### Cleanup and later update

1. After saving the report and all open work, run `shutdown /s /t 0`. Fast Startup can leave NTFS hibernated.
2. Continue on Linux. The agents review the report and check the transferred executable against the recorded hash before accepting the results. Keep the backup and test folders until acceptance and any recovery are complete.
3. At the next Windows start after acceptance and recovery, the owner checks each exact path and removes the private backup (contains credentials), the four disposable KL- folders and the test base, including leftover updater folders and test keys. Keep the hand-over files on Data.

- [ ] Install 1.0.0 by hand because 0.x copies use the old signing key. **Only after a later stable release is available**, use **Update & restart** from 1.0.0 and verify the new version. [Pre-releases are never offered](../../src/update/mod.rs). Do not create a tag or release for this check.

### Where KLeaner looks

On Windows [Claude](../../src/claude.rs) and [Codex](../../src/codex.rs) use CLAUDE_CONFIG_DIR and CODEX_HOME, falling back to `USERPROFILE\.claude` and `USERPROFILE\.codex`. HOME alone has no effect. Claude appends `\claude` to CLAUDE_CODE_TMPDIR, then TEMP or TMP as fallbacks. Claude settings can make roots unknown. Codex `config.toml` can override CODEX_SQLITE_HOME with `sqlite_home` and add `log_dir`. The default database folder is CODEX_HOME. Stop on unexpected or unknown roots. [Provider commands](../../src/run/windows.rs) inherit the app environment. Process detection is machine-wide and cannot see all WSL, container or remote users of shared data.
