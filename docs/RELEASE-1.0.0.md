# KLeaner 1.0.0 for Windows and Linux

## Changes since MASKL 0.3.0

- MASKL is now KLeaner. The Windows executable and the name shown in the app change with it.
- Linux gains a desktop app, a per-user installer and signed updates. You can review local sessions, preview changes, delete Codex and Claude Code sessions, archive and unarchive Codex sessions and purge Claude Code project data.
- Claude Code purge plans now name even an empty project memory folder. When memory contains files, check their names in the plan too.
- Both platforms use a new Ed25519 release key and one signed checksum list. **MASKL users must replace 0.x by hand.** The old updater cannot verify the new key.

Delete and Purge are permanent. [Back up first](https://github.com/krsticlazar/KLeaner/blob/v1.0.0/docs/GUIDE.md#backup-and-restore).

## Verify and install

Once v1.0.0 is published, download `SHA256SUMS.txt`, `SHA256SUMS.txt.minisig` and the files for your system from the [release page](https://github.com/krsticlazar/KLeaner/releases/tag/v1.0.0) into a new empty folder. Install minisign and run the commands there. Stop on any error or missing match.

### Windows x64

Download `kleaner-1.0.0-windows-x86_64.exe`. In PowerShell, verify the list signature, then match the executable's SHA-256 to its exact entry.

```powershell
$ErrorActionPreference = 'Stop'
minisign -Vm SHA256SUMS.txt -x SHA256SUMS.txt.minisig -P RWQ/bVJ5HI7oe6XkZR2U4UUv1tknoyayc5GSJPnbisxI0O+IyLmfXMFT
if ($LASTEXITCODE -ne 0) { throw 'Signature verification failed' }
$name = 'kleaner-1.0.0-windows-x86_64.exe'
$hash = (Get-FileHash -LiteralPath $name -Algorithm SHA256 -ErrorAction Stop).Hash.ToLowerInvariant()
if ((Get-Content SHA256SUMS.txt) -cnotcontains "$hash  $name") { throw 'Checksum mismatch' }
```

Close MASKL if running. Put only the verified executable in its own writable folder outside Downloads, start it and point any old shortcuts to it. There is no installer. SmartScreen may warn because the executable has no Windows code signing certificate.

### Linux x86-64

Use glibc 2.28 or newer, GNU coreutils, `getconf`, `curl`, `awk`, `grep` and `sed`. The desktop needs Wayland or X11 and OpenGL. Download `kleaner-1.0.0-linux-x86_64`, `kleaner.png` and `install.sh`.

```sh
minisign -Vm SHA256SUMS.txt -x SHA256SUMS.txt.minisig -P RWQ/bVJ5HI7oe6XkZR2U4UUv1tknoyayc5GSJPnbisxI0O+IyLmfXMFT &&
    sha256sum --check --ignore-missing SHA256SUMS.txt
```

Expect **OK for all three Linux files**. The Windows file can be absent. Only then run `sh install.sh`. It downloads the program and icon again and verifies them against the signed list with minisign installed. Start KLeaner from the applications menu or run `~/.local/bin/kleaner`. No sudo is needed.

## Testing limits

For Windows after the rename and platform split, only Rust type checking for the Windows GNU target has been done. The native MSVC build, tests and manual Windows checks are pending, including deletion, archiving, three purge cases (empty memory, memory files and a project without sessions) and isolated updates (successful restart, checksum rejection and rollback). Earlier MASKL tests do not verify this build.

Earlier Linux distribution checks covered installation, synthetic listings, blocked previews and removal in ten container images. Separate container tests used Codex 0.180.0 and Claude Code 2.1.358.

On 2026-12-29 the owner tested 1.0.0-rc.1 on Fedora 45 under Wayland and XWayland, including deleting throwaway sessions through the window. The checks passed except for the Claude Code purge issue with an empty memory folder. The owner has not repeated that check since the fix. Native X11 was not tested.

An update from a throwaway 1.0.0-rc.1 build to a throwaway 1.0.0 build passed using a local server in a container with a virtual display.
