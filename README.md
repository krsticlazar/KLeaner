# KLeaner

A free, open-source desktop app for Windows and Linux that lists and permanently deletes local OpenAI Codex and Claude Code sessions. It can also archive Codex sessions.

[![Rust](https://img.shields.io/badge/Built_with-Rust-000000?logo=rust)](https://www.rust-lang.org/)
[![Windows](https://img.shields.io/badge/Platform-Windows-0078D4)](https://www.microsoft.com/windows/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Latest Release](https://img.shields.io/github/v/release/krsticlazar/KLeaner)](https://github.com/krsticlazar/KLeaner/releases/latest)
[![LinkedIn](https://img.shields.io/badge/LinkedIn-krsticlazar-0A66C2)](https://www.linkedin.com/in/krsticlazar)

![Illustration of KLeaner: select sessions, confirm the deletion, see the result](docs/images/hero.png)

## Download for Windows

MASKL 0.3.0 uses the old signing key. Replace 0.x copies by hand when KLeaner 1.0.0 is available. They cannot verify releases signed with the new Ed25519 key (minisign key ID `7BE88E1C79526D3F`).

For Windows releases starting with 1.0.0, verify `SHA256SUMS.txt.minisig` against `SHA256SUMS.txt` with the public key `RWQ/bVJ5HI7oe6XkZR2U4UUv1tknoyayc5GSJPnbisxI0O+IyLmfXMFT`.

**[Download the latest release for Windows](https://github.com/krsticlazar/KLeaner/releases/latest)** (64-bit)

1. Use the release page to download the `.exe` and verify it as described in the release notes.
2. Put it in a folder of its own, not in Downloads. Windows can load some system libraries from the folder of a program, so a harmful DLL file next to KLeaner would run with it.
3. Start it. There is no installer.

Windows SmartScreen can show a warning, because KLeaner has no code signing certificate. The release notes explain how to compare the checksum first.

## Linux

For Linux releases and pre-releases, use the tagged installer in the release notes on the [Releases page](https://github.com/krsticlazar/KLeaner/releases). You can also [build from source](docs/DEVELOPMENT.md#build-and-test) on x86-64 Linux. A local build may need the same glibc version as the build machine.

On 2026-12-29 the owner tested 1.0.0-rc.1 on Fedora 45 under Wayland and XWayland, including deleting throwaway sessions through the window. The checks passed except for the Claude Code purge issue with an empty memory folder. The owner has not repeated that check since the fix. Native X11 was not tested.

- Codex stores sessions in `~/.codex/sessions` and `~/.codex/archived_sessions`. Claude Code uses `~/.claude/projects`, `~/.claude.json` and `/tmp/claude-UID`, where UID is your numeric user ID. Use the same environment overrides as your provider.
- Use native executables on an absolute PATH. KLeaner also checks `~/.local/bin`, `~/bin`, `/usr/local/bin` and `/usr/bin`. It recognizes the standard x64 npm launcher for Codex.
- Session changes require access to process information in `/proc`. A restricted mount with `hidepid` can block all changes. Close providers that might be using the same files outside the visible process list.
- Linux provider tests used Codex 0.180.0 and Claude Code 2.1.358 in rootless Podman. Earlier Windows 11 tests with MASKL covered versions from Codex 0.179.0 to 0.180.0 and Claude Code 2.1.355 to 2.1.358. See the [test history and limits](docs/GUIDE.md#tested-versions).

### Installing on Linux

The command below will work **only after a normal release includes Linux files**. It requires x86-64 Linux with glibc 2.28 or newer, GNU coreutils, `getconf`, `curl`, `awk`, `grep` and `sed`.

```sh
curl -fsSL https://github.com/krsticlazar/KLeaner/releases/latest/download/install.sh | sh
```

The installer checks SHA-256 for the program and icon. Checksums from the same download site can detect damage but cannot establish who published the files. If `minisign` is installed, the installer also requires a valid signature on the checksum list. The command above runs the installer itself before those checks.

It installs `~/.local/bin/kleaner`, `~/.local/share/applications/kleaner.desktop` and `~/.local/share/icons/hicolor/256x256/apps/kleaner.png`. The Linux updater replaces the executable at its current path, so the installed name stays `kleaner` across versions. No sudo or shell configuration changes are needed. To remove these files and leftover updater files while keeping session data, download the same release's installer and run `sh install.sh --uninstall`.

For a manual install, download `kleaner-VERSION-linux-x86_64`, `SHA256SUMS.txt` and `SHA256SUMS.txt.minisig` from the same release into an empty folder. In that folder, replace `VERSION` with the release number without the leading `v`. Run the commands in order and stop if any check fails.

```sh
minisign -Vm SHA256SUMS.txt -x SHA256SUMS.txt.minisig -P RWQ/bVJ5HI7oe6XkZR2U4UUv1tknoyayc5GSJPnbisxI0O+IyLmfXMFT &&
    sha256sum --check --ignore-missing SHA256SUMS.txt &&
    install -Dm755 kleaner-VERSION-linux-x86_64 "$HOME/.local/bin/kleaner"
```

This installs just the executable. Remove it by hand to uninstall. To switch to the installer, move the manually installed `~/.local/bin/kleaner` to a backup location first. The installer refuses to overwrite an unmanaged copy.

## How it works

The pictures show made-up data.

### 1. Choose what to delete

- Select the **Codex** or **Claude Code** tab.
- Browse sessions grouped by project, with their sizes.
- Filter by text, project, status, size or age. The status **Folder is missing** finds sessions of project folders that are gone, moved or renamed.
- Tick single sessions or whole projects and press **Delete**.

![Sessions of a project selected in KLeaner](docs/images/step-1-choose.png)

### 2. Review and confirm

Nothing is deleted before you confirm it. Open **What will happen?** to see the sessions, files, commands and known leftovers.

![Confirmation of a deletion, with the button "What will happen?"](docs/images/step-2-confirm.png)

### 3. See the result

KLeaner checks each item before and after it deletes it. The result shows how many sessions were deleted and the measured space freed. **Details** has the outcome of each item. A partial result is not shown as success.

![Result of a deletion, with the measured space freed](docs/images/step-3-result.png)

## Available actions

| Action | Codex | Claude Code | What it does |
|---|:---:|:---:|---|
| **Delete** | Yes | Yes | Permanently deletes the selected sessions and their subagents. |
| **Purge** | No | Yes | Permanently deletes all sessions of the chosen projects and more of their Claude Code data. |
| **Archive** | Yes | No | Hides a session without deleting it. |
| **Unarchive** | Yes | No | Moves an archived session back to the active ones. |

### Delete

- Keeps Claude Code project memory.
- For Codex, runs Codex's own delete command. KLeaner does not edit Codex's databases or history files. On Linux with a tested Codex version it can also remove the deleted session's empty marker file.
- For Claude Code, which has no documented command to delete one local session, removes the session's files itself.

### Purge

Only for Claude Code. You can review several projects at once, and each one is purged separately with Claude Code's own `claude purge` command after its own confirmation. Besides all sessions of a project, it removes:

- Project memory. Subfolders and worktrees of a Git repository use the same memory and lose it too. Memory in a storage folder shared by different project names stays protected, and the plan says so.
- The prompts typed in the project folder and in every folder below it. These can be prompts of other projects.
- The project's entry in `.claude.json`: trust, history, MCP servers and saved approvals. The confirmation names what goes, never the values.

### Archive and Unarchive

Only for Codex. Neither action frees disk space. KLeaner does not archive a session that has subagents or side chats.

## Safety

> [!WARNING]
> Delete and Purge are permanent. KLeaner makes no backup and has no undo. Copy what you want to keep first, as [Backup and restore](docs/GUIDE.md#backup-and-restore) describes.

### Open sessions

KLeaner blocks sessions that are or may be open:

- **Claude Code:** any running Claude program blocks all Claude Code sessions. Close them all first.
- **Codex:** an open session is blocked. The ChatGPT or Codex desktop app, or a Codex background server, blocks all Codex sessions while it runs.

KLeaner does not see programs that run in WSL, in a container or on another computer. Do not delete while they use the same data.

### What KLeaner does not delete

- Your project folders, source code, repositories and worktrees.
- `CLAUDE.md`, `AGENTS.md`, settings, credentials, plugins and skills. The one exception is the project's own entry in `.claude.json`, which Purge removes.
- Your backups.

### What can stay on the disk

Some traces stay after every deletion. For example, after Delete the prompts that you typed are still in `history.jsonl`, for both programs. The guide lists the known traces for [Codex](docs/GUIDE.md#what-stays) and [Claude Code](docs/GUIDE.md#what-stays-after-deleting-a-session).

KLeaner does not overwrite the disk, so special tools may still recover deleted files.

## Server copies

KLeaner deletes only data on your computer and sends no deletion request to OpenAI or Anthropic. If the server copies should go too, delete them yourself, before you delete in KLeaner. The guide has [all steps and what is not confirmed](docs/GUIDE.md#delete-on-server).

### OpenAI Codex

- Open [archived chats in ChatGPT](https://chatgpt.com/settings/archived-chats) and delete the chat there, if it is listed. The page may not list Codex chats from your computer.
- If it is not listed, archive the chat in the ChatGPT desktop app, then delete it there in Settings, under Archived chats.

### Claude Code

- Open [Claude privacy settings](https://claude.ai/settings/data-privacy-controls) and find **Delete sessions stored by Anthropic**.
- Use it only if the server copies of all your Claude Code sessions should go. You cannot pick single ones, and it can also remove Remote Control sessions.
- Check [claude.ai/code](https://claude.ai/code) for cloud and Remote Control sessions that remain, and delete them there.

## Privacy

- KLeaner reads your sessions on your computer. It has no account, telemetry or upload.
- KLeaner itself goes online only for updates: it asks GitHub for a newer release at each start, and downloads one only when you press **Update & restart**.
- For some steps KLeaner starts your installed `codex` and `claude` programs. What these programs send is up to them.

## Technical details

KLeaner is written in [Rust](https://www.rust-lang.org/) with [egui](https://github.com/emilk/egui). See [Development](docs/DEVELOPMENT.md) for build and test instructions.

The [guide](docs/GUIDE.md) has the commands, storage locations, blocked cases, [tested versions](docs/GUIDE.md#tested-versions) and [limits](docs/GUIDE.md#limits). The app shows the same text under Information.

## License

KLeaner is released under the [MIT License](LICENSE). [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) has the licenses of the code and fonts by others.

## Disclaimer

KLeaner is an independent project. It is not affiliated with, endorsed by or sponsored by OpenAI or Anthropic.
