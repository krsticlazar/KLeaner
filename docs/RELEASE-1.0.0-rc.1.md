# KLeaner 1.0.0-rc.1 — Linux pre-release

Since version 0.3.0, MASKL has been renamed to KLeaner. This first Linux release candidate lets you review local Codex and Claude Code sessions, preview deletions, delete sessions, purge Claude Code projects and archive Codex sessions. It also adds a per-user installer and signed updates on Linux.

**Linux only.** The Windows executable will follow after the owner completes the Windows checks. If you use MASKL on Windows, install KLeaner 1.0.0 manually when it becomes available. MASKL cannot verify the new signing key. The updater skips pre-releases.

## Install

Use x86-64 Linux with glibc 2.28 or newer, GNU coreutils, `getconf`, `curl`, `awk`, `grep` and `sed`. The window needs Wayland or X11 and OpenGL.

```sh
curl -fsSL https://github.com/krsticlazar/KLeaner/releases/download/v1.0.0-rc.1/install.sh | sh
```

Open KLeaner from your applications menu or run `~/.local/bin/kleaner`. No sudo is needed. The installer checks the program and icon against SHA-256 checksums. It verifies the checksum list’s signature only if `minisign` is installed. The command above runs the installer before those checks.

## Verify before running

Download `kleaner-1.0.0-rc.1-linux-x86_64`, `kleaner.png`, `install.sh`, `SHA256SUMS.txt` and `SHA256SUMS.txt.minisig` from this release into an empty directory. With `minisign` installed, run these commands there. Expect an OK for the executable, icon and installer.

```sh
minisign -Vm SHA256SUMS.txt -x SHA256SUMS.txt.minisig -P RWQ/bVJ5HI7oe6XkZR2U4UUv1tknoyayc5GSJPnbisxI0O+IyLmfXMFT &&
    sha256sum -c SHA256SUMS.txt &&
    sh install.sh
```

## Testing limits

Distribution tests used an earlier build in ten Linux container images. They covered installation, session listing, blocked action previews on synthetic sessions and removal. These tests did not open the window, use real session data, run provider commands or verify a live GitHub download.

Separate container tests ran Codex 0.180.0 and Claude Code 2.1.358. Linux updater tests used a script as the new version. No one has yet run an update between two real Linux builds.

On Fedora 45, desktop review was limited to captured frames of the Codex list on Wayland and XWayland. The title bar, clipboard and other screens remain unchecked. No one has yet deleted sessions through the KLeaner window on a real desktop. Back up your data before trying permanent deletion.
