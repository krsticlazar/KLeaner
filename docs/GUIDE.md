# KLeaner

KLeaner is a desktop app for Windows and Linux that lists the session data that Codex and Claude Code keep on your computer. It archives Codex sessions and permanently deletes the sessions of both that you select and confirm.

Download KLeaner only from the [Releases page of this repository](https://github.com/krsticlazar/KLeaner/releases).

## What KLeaner deletes

- Transcripts of the sessions that you select, with their subagents.
- Other local data that tests showed to belong to exactly those sessions, such as task lists, file history and debug logs.
- A Claude Code project purge can also remove verified memory, typed prompts and the project's settings entry.

KLeaner does not delete:

- Your project folders, code, repositories and worktrees, or anything that a session changed in them.
- `CLAUDE.md`, `AGENTS.md`, settings, credentials, plugins and skills. An eligible Claude purge can remove an allowlisted project entry in `.claude.json`. Protected settings, including nonempty MCP or tool permissions, stay.
- Copies on the servers of OpenAI or Anthropic. Deleting local data is not proof that a server copy is gone. See "Delete on server".
- Your backups.

Some traces stay after every deletion. The sections "Codex" and "Claude Code" list the known ones. A deletion cannot be undone, KLeaner makes no backup, and it does not overwrite the disk, so special tools may still recover deleted files. Copy what you want to keep to another folder first, as "Backup and restore" describes.

## Actions

Every action shows a plan. Open "What will happen?" for the execution order, exact files, shared records and protected data. KLeaner starts archiving or deleting only after confirmation. Claude Code itself may write settings or backups during its native preview.

Afterwards open "Details" for the verified result of each operation, its project or sessions, measured file lengths, and anything kept, remaining or unverified. Measured file lengths do not include space left inside SQLite. A partly deleted or unverified operation can require another review even when the provider command exited successfully. "Retry remaining" on a batch result opens a fresh preview limited to previously approved work that could still be verified. If the approved scope changed, start a new review. "Check again" refreshes a blocked plan. "Stop after this item" waits for the current operation and its checks, then skips work that has yet to start.

To find sessions, filter the list by text, project, status, size and age. "Folder is missing" in the status filter finds the sessions of project folders that are gone, and a moved or renamed folder counts too. The age counts from the newest activity of a session and everything that is deleted with it. An unchecked folder and an unknown date never match.

"No sessions left" in the status filter lists the Claude Code projects that still have a settings entry in `.claude.json` but no session on this computer, with the size of their memory. Open a project’s details or pick it explicitly in the Purge review. KLeaner found no sessions that ran in these folders. Worktrees are listed separately.

On the Claude Code tab, "Purge project data…" opens a review of every known project represented in the selection. With no selected sessions it opens a project picker. A project whose selectable sessions are all selected is proposed as a whole. A partial project needs "Include all N sessions" before the whole project enters the plan. The review shows hidden and additional sessions, dependencies, full project paths, discovered storage paths, size, latest activity and prompt counts when known. The original checkout can be missing. "Leave project out" removes it from this batch. "Delete selected instead" opens a session deletion plan. Purge from project details uses that project alone.

If a native purge is too broad, "Review verified items" shows the operations that can be scoped safely. It can include ordinary session deletions. On tested Linux it can also include exclusive memory with verified files. Open the review details for each method and any protected settings, history or files. Use "Continue to confirmation", read the plan and accept the scope. KLeaner asks for another acknowledgement at 20 sessions and subagents or 1 GiB. The final button says "Delete verified items" if the batch includes direct cleanup or ordinary Delete.

"Leftover data" lists physical storage folders, records by exact old session ID, and unassigned or protected locations. It has its own selections. On Linux, Claude entries with 0 files have a "Remove empty folder" action after selection. A sole verified empty memory child can be removed too. The location is literal and the original checkout is unknown. Only those reviewed empty directories are removed. On Linux with Codex 0.180.0, select an eligible old ID and choose "Review orphan cleanup". An exact history ID plus a separately verified empty capability marker can corroborate prior deletion. KLeaner rechecks that ownership is clear across the inspected storage and reviews any eligible associated rows or records. A history line alone, including Claude history, stays. Windows lists these candidates for inspection.

Use Tab to move between controls and Enter or Space to activate them. Space ticks a focused checkbox. Use the page and arrow keys to scroll the list or the review. Clear filters to reveal selected sessions that a filter hides.

While a program runs that can have sessions open, a line above the list says so. The "?" button beside it names the program with its process ID, but never with its command line, which can hold a prompt. Close it and press "Check again". A plan that is blocked as a whole has the same button.

| Action | Codex | Claude Code |
| --- | --- | --- |
| Delete | Yes, with subagents. Works for archived sessions too, and archiving first is not needed. | Yes, with subagents. Project memory stays. |
| Delete all sessions, in the details of a project | Yes. The same as selecting every session of the project. | Yes. The same as selecting every session of the project. Project memory stays. |
| Purge project data… | No project purge. Delete can include archived sessions. | Review one or more whole projects and their eligible private memory, prompts and settings. Choose verified items if native purge exceeds the safe scope. |
| Leftover data | Review eligible orphan records on pinned Linux. | Remove verified empty storage folders on Linux. Old Claude records are listed for inspection. |
| Delete on server, behind the "?" button at the top | Shows the steps and opens the provider's page. You delete there yourself, before you delete in KLeaner. | Shows the steps and opens the provider's page. You delete there yourself, before you delete in KLeaner. |
| Archive and Unarchive | Yes. Archiving only hides a session. It moves the session to Codex's archive, deletes nothing and frees no space. Unarchive moves it back. | No. KLeaner found no command that archives a local session. |

## Codex

KLeaner starts with Codex's exact-ID commands. On Linux with Codex 0.180.0 it can also clean verified records that remain after Delete.

- Delete: `codex --disable=plugins --no-daemon delete --force SESSION-ID`
- Archive: `codex --disable=plugins --no-daemon archive SESSION-ID`
- Unarchive: `codex --disable=plugins --no-daemon unarchive SESSION-ID`

### Where the data is

- Sessions: `sessions` and `archived_sessions` in the Codex folder. The default is `%USERPROFILE%\.codex` on Windows and `~/.codex` on Linux. `CODEX_HOME` overrides it.
- Databases: the `.sqlite` files in the same folder, or in the one that `sqlite_home`, `log_dir` or `CODEX_SQLITE_HOME` names.

### What a delete removes

- The session's transcript, a `.jsonl` or `.jsonl.zst` file. In the test with an image attached by `codex exec --image`, the only copy found was in the transcript and went with it. The image file itself stayed.
- Its rows in Codex's databases, with the exceptions below.
- Its lines in `session_index.jsonl`. On pinned Linux, KLeaner can repair exact residual index rows, remove exact prompt history lines from `history.jsonl`, and remove verified empty `tui-thread-reference-capabilities` markers.
- On pinned Linux, reviewed residual `turn_metadata_1.turns` with the exact rollout ID and their cascading facts, and `logs_2.logs` rows with the exact thread ID. Direct cleanup follows verified native deletion and requires the tested schema and storage. If a thread still survives, the remedy is a fresh exact-ID operation after resolving the block.

Codex can also remove unused lock files of other sessions.

### Subagents and side chats

Codex deletes spawned subagents, including nested ones, with their session. In Codex 0.180.0, KLeaner lists internal review and guardian sessions as subagents and deletes each separately before its parent. If the parent is gone from both the session files and the database, the internal session appears as a session you can select and delete on its own. With any other Codex version, KLeaner blocks deletion of review and guardian sessions and any session that includes them.

A side chat is a session of its own, so KLeaner lists it in the plan and deletes it first. Another session in the same project folder is not touched. KLeaner does not archive a session that has subagents or side chats, because that was not tested.

### Project memory

Codex may keep memories that it made from a session. Whether it removes them was not proven.

### What stays

- On Windows and versions outside the pinned Linux version, direct history, index, marker and database repair stay disabled. Codex still performs its native deletion. In earlier tests, `turn_metadata_1.sqlite` rows remained in 5 of 41 cases. A row about the deletion can stay in the log database.
- A locked, unexpected, redirected, linked, unsupported or unverifiable shared store can keep records even on pinned Linux. An exact ID in a different column or in another session’s text provides no authority to remove that record.
- Provider-managed memory, consolidation jobs, global state, settings, auth stores, plugins, unknown databases, backups and data outside the verified operation stay. Deleted text can remain in SQLite pages or in WAL files.

### What is blocked

- A session that is open, and all sessions while the ChatGPT or Codex desktop app or a Codex background server runs. Close the program that started the server, such as an editor, and use "Check again".
- A surviving independent fork blocks deletion of the source whose history it uses. Select the fork explicitly too to review deleting it first, or keep the source. A failed or changed dependency can stop subsequent operations.
- Conflicting rollout and database records, ambiguous ownership or archive state, unverified roots and unsupported dependency shapes block the affected operation. Review and guardian children require Codex 0.180.0, verified parent evidence and agreement with database relationships. Unknown internal types, conflicting links, cycles and open or unverified descendants can block the parent.
- Direct repair keeps data when the inventory, identity, exact row predicate, schema, foreign keys, sidecars or concurrency checks fail. It never rewrites Codex state tables, projected history, goals, queues or memory directly.

### Official documentation

- [Codex commands](https://learn.chatgpt.com/docs/developer-commands?surface=cli)
- [Codex environment variables](https://learn.chatgpt.com/docs/config-file/environment-variables)

## Claude Code

Claude Code has no documented command that deletes one local session. `claude rm` only removes a background session from a list and keeps the transcript, so KLeaner never uses it. For single sessions KLeaner removes the reviewed files one by one, then removes their empty folders. For a native purge it uses Claude Code's own commands.

- Preview: `claude purge PROJECT-FOLDER --dry-run`
- Purge: `claude purge PROJECT-FOLDER --yes`

### Where the data is

The Claude folder defaults to `%USERPROFILE%\.claude` on Windows and `~/.claude` on Linux. `CLAUDE_CONFIG_DIR` overrides it. The paths below use Windows separators. On Linux use `/` in place of `\`.

- Windows uses `%TEMP%\claude` for temporary files.
- Linux uses `/tmp/claude-UID`, where UID is your numeric user ID. If `TMPDIR` is set, it replaces `/tmp`.
- On either system, `CLAUDE_CODE_TMPDIR` takes precedence as the parent of the temporary folder. Start KLeaner with the same settings as Claude Code.

### What deleting a session removes

- `projects\PROJECT\SESSION-ID.jsonl`, the transcript.
- `projects\PROJECT\SESSION-ID`, with subagents and private tool results. Results that a surviving session can still use stay. If both sessions are selected, KLeaner processes the one using the results first.
- `file-history\SESSION-ID` and private `tasks\SESSION-ID` lists. A task-list override can make a list shared, and KLeaner keeps that list.
- `debug\SESSION-ID.txt`.
- On Linux with Claude Code 2.1.358, exact prompt history lines and the matching `lastSessionId` field in a verified project setting when present. Other fields, counters and entries stay.
- `session-env\SESSION-ID`, if it is empty.
- `HASH\SESSION-ID` in Claude Code's temporary folder, if KLeaner can safely remove its contents.
- On Linux with Claude Code 2.1.358, the verified `tasks/AGENT.output` symbolic links in that temporary folder and a verified `debug/latest` link after their session-owned targets are gone. KLeaner checks the literal targets and removes only the links. It also prunes a project storage folder after its last files are removed if it contains only empty storage, including an empty `memory` folder.

### What a purge removes

- The transcripts, task lists, file history and debug logs of every session of the project.
- The project's memory when KLeaner can verify exclusive ownership. A missing or unchecked checkout can hide a Git worktree that still uses it.
- Reviewed project prompts from `history.jsonl`. Claude Code's native filter includes subfolders. The batch review on both platforms blocks filters that would take identifiable surviving-session or known subfolder-project prompts. A subfolder with no independently known project can still be in the provider's filter. On Linux the legacy native preflight also checks the path filter before offering it.
- The reviewed allowlisted project entry in `.claude.json`, such as trust or usage fields. Nonempty MCP configuration, tool permissions and unrecognized or ambiguous fields veto native purge of that entry.
- After the native command on tested Linux, KLeaner also removes reviewed private temp files and empty `session-env` folders for sessions it verifies are gone. The same rules for task-output and `debug/latest` links apply.

The review shows any shared transcript storage or memory and the scope that could be verified. Ambiguous or overlapping removal is blocked.

On tested Linux, the verified-items plan can delete the project's sessions individually and remove reviewed auto-memory files when their ownership is verified. The project settings entry stays, as do prompts without a verified session ID. Shared task lists, referenced tool results and unverified memory also stay. Read the native purge block and the listed effects before confirming the restricted plan.

The verified link cleanup, additional temp and empty session-env cleanup after Purge, restricted memory cleanup, direct history and settings edits, orphan cleanup and new project-directory pruning are disabled on Windows pending native checks. A Windows batch can still review independent eligible session deletes and eligible native purges. Windows Delete still removes private temp files and empty session-env folders covered by its existing deletion plan.

The preview starts Claude Code, which can write a backup of its settings or change them. KLeaner itself changes nothing before you confirm.

### Subagents

Subagents are deleted with their session. They cannot be deleted alone.

### Project memory

Deleting sessions keeps project memory files. After deleting all sessions of a project, you can find it under "No sessions left" if `.claude.json` has an entry for it. The review shows the planned memory effect and the result shows unresolved effects.

### What stays after deleting a session

- Prompts and a last-session pointer can stay when KLeaner cannot verify the exact shared-file edit. On Windows these direct edits are disabled pending native checks.
- The session ID can stay in `plugins\store` and in an unverified `debug\latest` link. A crash record in `sessions` can also keep additional cleanup from proceeding until Claude Code clears the record.
- A fork keeps its copy of the conversation and any retained tool results. Unverified task-output links and the folders they occupy stay.
- Pasted text, plans, shell snapshots and numbered scratch folders. KLeaner cannot tell which session made them.
- Files with the session's ID in `uploads`, `image-cache` and `dev-mods`, and transcripts that Claude Code set aside, because no test proved whose they are.
- A `session-env\SESSION-ID` folder that is not empty.
- Usage reports and their data in `usage-data`, remote control logs in `child-logs` and feedback archives in `feedback-bundles` can stay. No test checked these places.

### What stays after a purge

- Unverified temp data and every nonempty `session-env\SESSION-ID` folder. On Windows, native Purge can also leave the session's verified temp files and empty session-env folders.
- The session IDs in `plugins\store`.
- Shell snapshots, pasted text and plans can stay.
- Usage reports and their data in `usage-data`, remote control logs in `child-logs` and feedback archives in `feedback-bundles` can stay. No test checked these places.
- Files saved from a connector, in `connector-downloads`, can stay.
- Files with the session's ID in `uploads`, `image-cache` and `dev-mods`.
- Old copies of `.claude.json` in `backups`, which can name the project.
- Two empty files per session, which Claude Code adds to `state\deleted-transcripts`.
- Debug logs of other sessions, which can name the project.
- Prompts under another spelling of the path, such as other capital letters, can stay if no session and no settings entry uses that spelling. KLeaner does not check this.
- If `history.jsonl` or `.claude.json` is in use, a part can stay. Review the result and resolve the access problem before checking the bounded remainder.

### What is blocked

- Every session and every purge while any Claude program runs, also in another project. KLeaner cannot be certain which sessions it has open.
- A session with a background job record in `jobs`. Claude Code could start this session again. The reason names the folder of the record. After `claude stop ID`, `claude rm ID` removes the record and keeps the conversation, but it also removes a worktree that Claude Code made for the session if that has no uncommitted changes. Unpushed commits were not tested.
- Native Purge needs a known, verified project path. A missing checkout alone can be eligible. A Claude transcript with no recorded project folder remains blocked for Delete as well. Review the session details and restore any missing evidence from a trusted backup before checking again.
- A purge of a Git worktree or of a subfolder of a repository, if it would also remove the main repository's settings entry.
- A purge of a folder if a project below it has sessions or its own memory. Delete or purge that one first.
- A batch native purge is blocked if its reviewed history filter reaches another known project or a surviving session, if native and direct effects overlap, or if the reviewed settings and history cannot be verified. A changed selection, new session, changed root or CLI, changed preview, unexpected loss or failed prerequisite can stop the batch for another review.
- A purge that would remove memory which another known project shares. Claude Code uses one folder for names that differ only in special characters, such as `my-app` and `my_app`.
- On both platforms, native Purge is blocked if it would remove nonempty memory and KLeaner cannot verify exclusive ownership. This includes a missing or unchecked checkout, any entry in the repository's `.git/worktrees`, and a known project inside the repository. A missing checkout prevents checking for linked worktrees. Even a stale worktree entry can indicate another checkout, and repository subprojects can use the same memory. A checkout inside or linked to another Git repository, an encoded storage-name collision, or project settings that prevent verifying its memory location can also block memory removal.
- For a blocked native purge, tested Linux can still delete independently verified sessions while keeping protected memory, project settings and prompts without a verified session ID. A missing checkout with only unverified memory and no sessions has no action through that fallback. Windows retains the protected project data. Eligible ordinary session deletion is still available through the verified-items review.
- Native Purge is blocked if it would remove a task list named by a known override or tool results a surviving session references. Delete keeps those files and can still remove the session. An unreadable settings file generates a warning about task-list overrides. A transcript that could not be read completely can protect tool results in its own storage folder. A readable malformed line can still establish a reference, including across projects. When selected sessions reference each other's tool results, the reviewed results are removed after the selected consumers are verified gone. On Linux this deferred removal requires the cleanup lock. If KLeaner cannot acquire it, the tool results stay and the result says the deletion was partly done.
- A purge if Claude lists unexpected or missing effects, the storage has unrecognized, set-aside, linked or extra contents, or discarded settings would contain live MCP, tool permissions or opaque fields. A provider preview is checked against actual storage and surviving records.
- Exact Linux cleanup keeps redirected or nonlocal roots, unsafe paths or links, hard-linked or in-use files, changed identities or data, malformed or conflicting records, ambiguous owners and unchecked storage. Unexpected content blocks empty-folder removal. KLeaner never follows a task or debug link during its removal.
- A purge of a project that `.claude.json` lists under two spellings of its path, such as `d:/` and `D:/`.

### Official documentation

- [Claude Code's local files and claude purge](https://code.claude.com/docs/en/claude-directory)
- [Claude Code commands](https://code.claude.com/docs/en/cli-reference)
- [Background sessions and claude rm](https://code.claude.com/docs/en/agent-view)

## Backup and restore

KLeaner makes no backup. To be able to bring a session back, copy these files to another folder before you delete. Close every Claude and Codex program first, both for the copy and for the restore. The copy holds the full text of your conversations, so keep it private. The copy still holds everything that you delete in KLeaner, so delete it too when you no longer need it.

| Program | Copy |
| --- | --- |
| Claude Code | `projects`, `file-history`, `tasks` and `history.jsonl` from the Claude folder, plus the effective `.claude.json` for settings. Keep it private because it can contain credentials. |
| Codex | `sessions`, `archived_sessions`, `session_index.jsonl`, `history.jsonl`, `tui-thread-reference-capabilities` and all databases with their sidecars from the effective Codex locations |

Use the effective Codex database and log settings, including `CODEX_SQLITE_HOME`, `sqlite_home` and `log_dir`. These copies preserve records and prompts independently of KLeaner. Restoring them can also bring deleted data back.

### Bring back one session

This is the safer way, because it leaves everything newer as it is. Copy only the files with the session's ID in their name, each to the place it came from:

- Claude Code: `projects\PROJECT\SESSION-ID.jsonl`, and the folders `projects\PROJECT\SESSION-ID`, `file-history\SESSION-ID` and `tasks\SESSION-ID`, if they exist.
- Codex: only the session's `.jsonl` file below `sessions`. Do not copy the databases. The session's entry in `session_index.jsonl`, which holds its name, does not come back. KLeaner blocks the session until you resume it once.

Then resume it in its project folder with `claude --resume SESSION-ID` or `codex resume SESSION-ID`.

### Bring back everything

This replaces newer data with the state of the copy:

- What you added to a copied session after the copy is lost.
- A session that you started after the copy stays and can be resumed. For Claude Code, its prompts are lost from `history.jsonl`. For Codex, its name is lost, and KLeaner blocks it until you resume it once.

For Codex, first move every current file with `.sqlite` in its name out of the Codex folder, also those that end in `-wal` and `-shm`. Only then copy the files back. Copying over the current databases can damage them: this happened in a test, because newer `-wal` files stayed next to the older databases.

### What was tested

Tested on 2026-12-24 with Codex 0.180.0 and Claude Code 2.1.358, disposable sessions and a local stand-in for the model: copy, delete one session in KLeaner, copy back, resume. Both ways brought the conversation back. Not tested: a restore after a purge, of a deleted archived Codex session, of a Codex session with subagents, on another computer, or with the desktop apps.

## Delete on server

Do this first, before you delete in KLeaner. You delete on the provider's page yourself: KLeaner sends nothing to OpenAI or Anthropic and cannot see what they store.

### OpenAI: Codex chats

[Open archived chats on chatgpt.com](https://chatgpt.com/settings/archived-chats)

- [ ] Delete the chat on that page, if it is listed. Delete only that chat, the page can also list other ChatGPT chats. The page may not list Codex chats from this computer.
- [ ] If it is not listed, open the ChatGPT desktop app on the computer that holds the chat and archive the chat there. Then open Settings, Archived chats and select Delete next to it. If you do not have the app or the chat is not there, OpenAI's article names no other way, and KLeaner can delete only the local data.
- [ ] Quit the app fully and press Refresh in KLeaner. Delete what is still listed.

In the app, archiving stops a running chat and removes its scheduled task. Delete also takes attached side chats. Delete all can take every archived local chat on that computer. After a delete in KLeaner you may no longer find the chat in the app.

OpenAI says that a chat deleted in the app is scheduled for permanent deletion from its systems within 30 days, with exceptions. It does not say this about the Codex command line, which is what KLeaner uses.

Not confirmed: the steps in the app are from OpenAI's help article, read on 2026-12-23, and were not tried with a real chat. The article does not name the web page. Nothing shows that archiving in KLeaner makes a chat appear there.

- [OpenAI: archive and delete Codex chats](https://help.openai.com/en/articles/20001333-archiving-and-deleting-codex-chats-in-the-chatgpt-app)

### Anthropic: Claude Code sessions

[Open privacy settings on claude.ai](https://claude.ai/settings/data-privacy-controls)

- [ ] Sign in with the account that you use in Claude Code and find "Delete sessions stored by Anthropic". If it is not there, search the settings for it.
- [ ] Press Delete only if the server copies of all your Claude Code sessions should go. It can also remove your Remote Control sessions from claude.ai/code.
- [ ] Check claude.ai/code for Remote Control and cloud sessions that remain. Delete those there, one by one.
- [ ] Come back to KLeaner and delete the local data.

On 2026-12-22 the page said:

> Permanently delete Anthropic's server-side copies of your Claude Code sessions. Sessions stored locally on your computer aren't affected. Cloud sessions are managed separately.

Anthropic's data usage page, checked on 2026-12-23, names one Delete for the sessions that you ran on your computer with your claude.ai account, and no way to pick single ones.

If you delete nothing, Anthropic keeps the copies of Free, Pro, Max and Ultra accounts for 30 days, or 5 years when model improvement is on. Transcripts sent with /feedback are kept for 5 years. There are exceptions.

Not confirmed: what you see after pressing Delete, and which accounts have this option. The button was not pressed.

- [Anthropic: Claude Code data and retention](https://code.claude.com/docs/en/data-usage)
- [Anthropic: how long data is stored](https://privacy.claude.com/en/articles/10023548-how-long-do-you-store-my-data)
- [Anthropic: delete cloud sessions](https://code.claude.com/docs/en/claude-code-on-the-web#delete-sessions)

## Tested versions

Windows 11

| Program | Oldest tested | Newest tested |
| --- | --- | --- |
| Codex | 0.179.0 | 0.180.0 |
| Claude Code | 2.1.355 | 2.1.358 |

These earlier tests ran before the rename and platform split on Windows 11 with the real programs, disposable sessions and a local stand-in for the model. The last full run was on 2026-12-24, with Codex 0.180.0 and Claude Code 2.1.358. Codex 0.179.0 passed the full run of 2026-12-23. Claude Code 2.1.355 passed the earlier tests of deletion and purge, not the last full run.

On 2026-12-29 the owner tested 1.0.0-rc.1 on Fedora 45 under Wayland and XWayland, including deleting throwaway sessions through the window. The checks passed except for the Claude Code purge issue with an empty memory folder. The owner has not repeated that check since the fix. Native X11 was not tested. An update from a throwaway 1.0.0-rc.1 build to a throwaway 1.0.0 build passed using a local server in a container with a virtual display.

Linux provider tests on 2026-12-29 used disposable sessions in rootless Podman with a local model stand-in.

| Program | Oldest tested | Newest tested |
| --- | --- | --- |
| Codex | 0.180.0 | 0.180.0 |
| Claude Code | 2.1.358 | 2.1.358 |

- Eligible native and existing session actions on a newer version require an acknowledgement. Additional direct record and guarded leaf cleanup require the pinned Linux versions. Codex internal child deletion requires 0.180.0 on both platforms.
- An older or unknown version is blocked.
- The [changelog of Claude Code](https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md) says that before 2.1.353 a purge could delete data of a project with a similar name.

## Limits

- The desktop apps may still list a session that was deleted. KLeaner does not edit their private lists. No test ran with the desktop apps.
- Chinese, Japanese and Korean text shows as boxes. KLeaner's fonts do not have these characters.
- On Windows, KLeaner needs `claude.exe` or `codex.exe` on PATH. It also finds both when installed with npm on x64. The npm install of Claude Code was checked only with test files, not with a real install. Other layouts behind `claude.cmd` or `codex.cmd` are blocked, also when another install is later on PATH.
- Any running Claude program blocks all Claude Code sessions. Close every window, and quit the desktop app fully.
- On Linux, KLeaner looks for native `claude` and `codex` executables in absolute PATH entries, then in `~/.local/bin`, `~/bin`, `/usr/local/bin` and `/usr/bin`. It can follow the standard x64 npm Codex launcher to the native program. A broken or unsupported first install can block a later one.
- Linux needs access to `/proc` to check for open sessions. If `hidepid` on that mount prevents the process check, all session changes stay blocked.
- On Linux, process names can miss Electron apps started as `electron app.asar` and versioned Node.js executables such as `node22`. Close these programs before changing sessions.
- A Node.js or Bun program blocks them too if it may be Claude Code: it has "claude" in its arguments, or they cannot be read. Close that program.
- Session prompts can stay in `history.jsonl` after an individual deletion if the exact edit is unavailable or cannot be verified.
- A folder that has only memory or only prompts, without an entry in `.claude.json`, is not listed. If that file cannot be read, or if `.config.json` is in the Claude folder, KLeaner lists no project without sessions and says why. Projects on network paths are not listed there either.
- KLeaner knows a project with a similar name, which can share the memory, only from its sessions or its settings entry.
- A project without sessions cannot be purged if its path is too long for KLeaner to find its data folder, about 200 characters.
- `--disable=plugins`, which keeps Codex from going online for plugins, was checked only with Codex 0.179.0 and 0.180.0.
- On Linux KLeaner coordinates supported writes with a lock on the provider storage. It rechecks the action and its scope just before mutation. Provider processes are independent of that lock. Keep other KLeaner windows and providers idle while changing sessions.
- Programs that run in WSL, in a container or on another computer are not seen. Do not delete while they use the same folder.
- Sizes are estimates before a deletion. Large batches can take minutes, because each item is checked before and after. The time left is a guess from the items that are done.
- Windows can show a SmartScreen warning when you start KLeaner. It [warns about downloaded programs that are not well known](https://learn.microsoft.com/en-us/windows/security/operating-system-security/virus-and-threat-protection/microsoft-defender-smartscreen/), and KLeaner has no code signing certificate.
- Put KLeaner in a folder of its own, not in Downloads. Windows can load some system libraries from the folder of a program, so a harmful DLL file next to KLeaner would run with it.

## Privacy and network use

- The update check is the only network use that KLeaner starts itself. The section "Updates" says what it sends. KLeaner has no account, telemetry or upload, and lists, archives and deletes sessions offline.
- A link in this guide, also one shown as a button, opens in your browser, and only when you click it.
- To list sessions, KLeaner reads their files on this computer. It shows names, paths, dates and sizes, not conversations. It does not check project folders on network drives, because that would contact the server. A session name can be the text of your first prompt.
- `.claude.json` also has account data and can have secrets. KLeaner inspects the project keys and structural evidence needed for safe edits. It does not show account values, credentials or stored tool settings.
- It keeps no log and no copy of deleted data. Results are gone when you close it, unless you copy them with "Copy results". The copy uses session IDs and reviewed paths. Session names can be derived from prompts, so they are omitted from copied results.
- It starts your installed `codex` and `claude` programs for the commands above and for their version. It turns off Codex's plugins and asks Claude Code to skip nonessential traffic and updates. What these programs send is up to them.

## Updates

KLeaner was called MASKL through version 0.3.0. Replace 0.x copies by hand when 1.0.0 is available. They cannot verify releases signed with the new Ed25519 key (minisign key ID `7BE88E1C79526D3F`). See the [Releases page](https://github.com/krsticlazar/KLeaner/releases) for Windows downloads and Linux installation instructions.

KLeaner asks GitHub once at each start whether there is a newer stable release. It skips pre-releases. There is no setting to turn this off. Without a connection, or if anything goes wrong, KLeaner says nothing and works as usual. It does not ask again until the next start.

- On Linux, update checks and downloads use bundled TLS root certificates. Certificates added to the system, such as a company proxy's certificate, are ignored. This can prevent updates through that proxy.
- The check is one request to `api.github.com`. It sends the name and version of KLeaner, such as `kleaner/1.0.0`. As with every connection, GitHub sees your IP address. Nothing about you, your sessions or your projects is sent.
- If there is a newer release, "Update available" appears at the top. Nothing is downloaded until you press "Update & restart".
- An update downloads three files from the release on `github.com`, which sends the download on to GitHub's file servers: the program, a list of checksums and its signature.
- KLeaner installs the program only if the signature is from the key of KLeaner's maker and the checksum is right. The public key is part of KLeaner.
- On Windows, KLeaner closes other windows of the same executable before replacing it. An update and an archive, deletion or purge cannot run at the same time for that executable.
- On Linux, only the window that starts the update restarts. Other windows keep running the old version. Reopen them to use the new version. An update needs exclusive access to the installation folder. It cannot run while any KLeaner window launched from that folder archives, deletes or purges. Those actions can share the lock with each other.
- If the new version does not start, KLeaner tries to restore the previous version.
- KLeaner must be in a folder that you can write to. Otherwise download the new version by hand.
- If the computer stops at the wrong moment of an update, the program can be missing or not start. The previous version is then next to it, with `.update-old` at the end of its name. Remove that ending.

## Command line

These print text. No command line option can delete. `--dump` changes nothing. `--plan` also runs `codex --version` or `claude --version`, and these programs may write files of their own. Codex can write helper files in its folder under `tmp\arg0-windows` on Windows and `tmp/arg0-linux` on Linux.

- `kleaner --dump` lists the sessions without their names.
- `kleaner --plan claude delete SESSION-ID` shows what a deletion would do. Run `kleaner --plan` to see the other forms.

## Build and license

Build with Rust using `cargo build --release`. The executable is `target/release/kleaner.exe` on Windows and `target/release/kleaner` on Linux.

KLeaner is licensed under the MIT License. `THIRD-PARTY-NOTICES.txt` has the licenses of the code and fonts by others in the program. In KLeaner they are in Information, under "Third-party notices".
