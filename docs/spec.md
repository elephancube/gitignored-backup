# gitignored-backup Specification

English | [日本語](spec.ja.md)

2026-11-26 (updated 2026-11-28)

> This document (`docs/spec.md`) is the canonical specification. A Japanese translation is in [spec.ja.md](spec.ja.md); when they differ, this English version wins. Change the spec via pull request and update both files in the same PR.

## 1. Overview

gitignored-backup is a local app that backs up only the files and folders ignored by Git (matched by `.gitignore`), keeping the folder structure. Its purpose is to protect things that are not kept in Git but would hurt to lose: `.env` files, local configs, asset data, and the like.

**Terms**: files that Git ignores (matched by `.gitignore` and the other ignore sources) are the "ignored files"; they are what is backed up. Presets, custom patterns and the size limit that leave files out of the backup are the "backup exclusions" (ch. 7). "Excluded" is not used to mean "ignored by Git".

The name means "backup of gitignored things" (formerly gitignore-backup). To avoid being misread as a backup of the `.gitignore` file itself, the GitHub description and the top of the README say "Back up files excluded by .gitignore".

**Target users**

- Developers and creators who manage several projects in Git
- People who have lost `.env` files or settings to a PC failure or replacement

**Basic policy**

- Published as open source
- A local app that runs on Windows and Mac
- No network communication at all (no telemetry, no automatic update checks, no calls to external APIs)
- The destination is a folder the user provides, such as Google Drive, Dropbox, or a NAS. Transfer to the cloud is left to each service's sync app
- Every feature is configurable as an option (ON/OFF or a value) wherever possible. Defaults lean toward the safe side and work as-is without any configuration

## 2. Supported Environments and Technical Stack

The recommended approach is to build with Tauri (Rust) and leave gitignore interpretation to a proven library.

| Item | Details |
| --- | --- |
| Supported OS | Only versions still supported by the OS vendor (see below) |
| Framework | Tauri (small distribution size; outbound communication can be disabled by configuration) |
| Frontend | Svelte 5 + TypeScript (Vite) |
| gitignore interpretation | Rust `ignore` crate (the same one ripgrep uses) |
| Git itself | Not required. If installed, it can be used to cross-check results |
| Settings storage | Local JSON file (in the app's config folder) |
| License | MIT |

**Supported OS policy**

Only versions for which the OS vendor provides security updates are supported. A version whose support has ended is dropped in the next release.

| OS | Supported range | As of 2026-11-27 |
| --- | --- | --- |
| Windows | Windows 11 within Microsoft's servicing period | Home/Pro: 25H2, 26H1, 26H2. Windows 10 is out of scope because its support has ended |
| macOS | Versions for which Apple provides security updates (roughly the latest and the two before it) | macOS 27, 26, 15. Intel Macs: only users of macOS 26 and 15 (macOS 27 is Apple Silicon only) |

- Windows 11 ships with WebView2, so no runtime is bundled
- Intel Mac builds are provided only while an Intel-capable macOS is within its support period

**How "no communication" is guaranteed**

- No HTTP permission is granted in the Tauri configuration
- The app contains no code that accesses URLs. Updates are done manually from GitHub Releases
- The README states that the app does not communicate, and how to verify it

## 3. Core Features

When you pick a folder, the app finds every Git repository in it and every `.gitignore` of those repositories, and copies the ignored files and folders, with their structure, to the destination. The folder can be a single repository or a folder such as `~/dev` (`C:\dev`) that holds many.

**Processing flow**

1. Choose a backup setting (target folder, destination, etc.). Multiple settings can be registered, and each runs independently
2. Find every Git repository in the target folder: the folder itself when it is a repository, every repository below it at any depth, and repositories nested inside other repositories (11.2)
3. Scan each repository recursively and find all its `.gitignore` files
4. Extract the ignored files and folders of each repository, by that repository's own rules (each `.gitignore`, its `.git/info/exclude`, its configuration). Files outside every repository are not backed up
5. Remove anything covered by the backup exclusions (ch. 7)
6. Copy to the destination according to the backup mode (ch. 4). Paths are relative to the target folder, so each repository keeps its place in the folder structure
7. Write the log (ch. 6)

**gitignore interpretation rules**

- Nested `.gitignore` files (per-subfolder rules) are supported
- Negation patterns (`!`) are supported
- `.git/info/exclude` is included
- The global exclude file (`core.excludesFile`, or `~/.config/git/ignore` if unset) is also supported. The option "Exclude global-ignore targets from the backup" defaults to OFF (nothing is excluded; everything, including `.vscode/` and so on, is backed up) and can be switched per backup setting
- The `.git` folder itself is not a target
- Symbolic links are not followed

**Destination structure**

```
destination/
  └ project-name/
       ├ .env                        <- backed-up file (same structure as the source)
       ├ config/local.json
       └ .gitignored-backup/         <- app-managed (kept separate from user files)
            ├ backup.json            identity file (ch. 11)
            ├ manifest.json          manifest (ch. 11)
            ├ lock                   in-progress lock
            ├ versions/              previous versions before overwrite
            ├ deleted/               files moved aside in Sync mode
            └ logs/                  logs
```

- The "project name" is the target folder name. If there is a name collision, another name can be given
- The managed folder is consolidated into the single `.gitignored-backup/`. If the target folder has a folder of the same name directly under it, that folder is not backed up and a warning is shown
- Recommended destinations: Google Drive, Dropbox, NAS. Specify a local folder managed by the sync app

### Per-target settings

Multiple backup targets can be registered, and the destination, mode, schedule, and so on can be set separately for each. This bundle of settings is called a "backup setting".

| Setting | Details | Default |
| --- | --- | --- |
| Name | Display name in the list | Target folder name |
| Target folder | Folder to scan: a Git repository, or a folder containing one or more Git repositories (11.2) | - |
| Destination folder | Copy destination | - |
| Backup mode | Sync / Overwrite only | Overwrite only |
| Change detection | Modified time + size / hash | Modified time + size |
| Schedule | Manual, hourly, daily, weekly, etc. | Manual only |
| Exclusions | Preset ON/OFF, individual exclusion patterns | Presets ON |
| Enabled / disabled | Switch to pause temporarily | Enabled |

- Example: work projects can be "Synced" daily to a NAS, while personal ones are "Overwrite only" weekly to Google Drive
- Global settings (auto-start, notifications, log retention, etc.) live in the app-wide settings
- Both "Run all" and "Run this one only" are provided
- An existing setting can be duplicated to add a new target quickly
- When several settings share a destination, a check ensures their project-name folders do not overlap

## 4. Backup Modes

There are two modes: "Sync" and "Overwrite only". The default is "Overwrite only", which cannot lose files through a mistaken operation.

|  | Sync | Overwrite only |
| --- | --- | --- |
| New files | Copied | Copied |
| Updated files | Overwritten | Overwritten |
| Files deleted at the source | Moved aside to `deleted/` | Kept |
| Folders gone from the source | Moved aside to `deleted/` | Kept |
| Suited for | Keeping the destination exactly as the current state | Keeping deleted things just in case |

**Change detection**

- Standard: compare modified time and file size
- Option: compare by hash (reliable but slow). Use it when modified times drift in cloud-synced folders
- When the destination is newer: overwrite it (a setting can choose "warn and skip" instead)

**Safeguards in Sync mode**

- Files to be deleted are not really removed; they are moved to `deleted/YYYY-MM-DD_HHMMSS/` (one folder per run)
- Before running, a preview of "N added, N updated, N deleted" is shown (manual runs)
- When deletions exceed 30% of the total, the run stops and asks for confirmation (scheduled runs abort and notify). Details of the criteria are in ch. 11
- When the target folder is empty or not found, no deletion is performed at all (this includes the case where the number of ignored files becomes 0; ch. 11)

**Notes on Overwrite-only mode**

- Old copies of files that were removed from `.gitignore` stay in the destination
- The "Clean up files no longer in scope" button lets you review the list and then move them aside

## 5. Scheduled Runs

The app stays resident in the system tray / menu bar and runs on each backup setting's schedule. "Launch at login" is provided so it works without the user thinking about the app.

**Schedule options**

- Manual only
- Hourly
- Daily (time of day)
- Weekly (day of week and time)
- Once at app launch

**Behavior at run time**

| Situation | Behavior |
| --- | --- |
| The scheduled time passed during sleep, while the app was closed, or during a pause | Runs once (however many times were missed), 2 minutes after the PC wakes or the app starts, or right after the pause ends (11.11) |
| The destination cannot be reached (NAS disconnected, Drive not running, etc.) | Skipped, and recorded in the local log and notification |
| The previous run is still going | The next run is not started |
| Several settings fall on the same time | Run one at a time, in order (earliest scheduled time first, then list order) |
| Sync mode with too many deletions | Aborted with a notification (ch. 4) |

**Notifications**

- Results are shown as OS notifications (e.g. "Done: 12 updated", "Failed: destination not found")
- Notification granularity is selectable: all / failures only / none (default: failures only)

## 6. Log Files

What was processed, when, and how is recorded per backup setting. Logs are written both to the destination and locally so that failures to reach the destination are also kept.

**Locations**

| Location | Role |
| --- | --- |
| `destination/project-name/.gitignored-backup/logs/` | Lets you check, on the destination side, which PC saved when |
| The app's config folder | Full history including connection failures. Used by the history screen in the app |

**What is recorded**

- Run date and time (start and end), duration
- Backup setting name, mode, trigger (manual / scheduled), PC name
- Target folder, destination
- Per-file result: added, updated, moved aside (deleted), skipped, error, and size
- Totals: counts and total size

**Format**

A human-readable text log and machine-readable JSON Lines (one record per line) are written side by side.

```
2026-11-26 08:30:00  Start  setting=myapp  mode=Overwrite only  trigger=Scheduled
  PC=MYPC
  Source: C:/src/myapp
  Destination: D:/backup/myapp
  [Skipped] node_modules/  (excluded by pattern: node_modules/)
  [Added] .env  (1.2 KB)
  [Updated] config/local.json  (3.4 KB)
  [Error] data/big.db  writing the destination failed: access denied
2026-11-26 08:30:12  End  Partial failure  Added 1 Updated 1 Deleted 0 Errors 1  Total 4.6 KB  Time 12.0s
```

The text log is rendered from the same events as the JSON Lines file (which is the source of truth). Fixed words follow the language setting (default `Auto`: Japanese if the OS display language is Japanese, otherwise English; `en` / `ja` pin one; the app resolves `Auto` before the run); paths and error details are written as they are, with control characters escaped. Sizes are 1024-based (`1.2 KB`, `3.4 MB`).

**File layout and retention**

- One file per run (e.g. `2026-11-26_083000_PCNAME.log` and a `.jsonl` of the same name; format in ch. 11)
- Retention is configurable (default: 90 days). Older logs are deleted automatically
- Only files whose names match our exact pattern are ever deleted. The age comes from the timestamp in the file name. On the destination, a PC deletes only the logs it wrote itself (see 11.12)
- Writing the log never fails a run. The local log is always written; the destination copy is best effort, and if it cannot be written a warning is recorded in the local log

## 7. Exclusions and Safeguards

Large folders that can be regenerated are excluded by default, and files that look like secrets trigger a warning. Both can be changed per backup setting.

**Exclusion presets (default ON)**

| Category | Example patterns |
| --- | --- |
| JavaScript | `node_modules/`, `.next/`, `.nuxt/`, `dist/` |
| Python | `.venv/`, `venv/`, `__pycache__/`, `*.pyc` |
| Rust / Java | `target/`, `build/`, `.gradle/` |
| Other | `.DS_Store`, `Thumbs.db`, `*.log`, `.cache/` |

- Presets can be turned ON/OFF per category
- Individual exclusion patterns can be added, in the same syntax as gitignore
- A file size limit can be set (e.g. skip any file over 500 MB)

**Secret warnings**

- When `.env`, `*.pem`, `*.key`, `id_rsa`, and similar files are detected, they are listed before the first run
- If the destination is a cloud sync folder, the app states explicitly that "files will be stored in the cloud in plain text"
- The response is selectable: store as-is / exclude / store encrypted (the proposal in ch. 9)

**Other safeguards**

- Copies are written to a temporary file and then renamed (an interrupted run never leaves a broken file)
- A destination inside the target folder cannot be configured (prevents infinite copying)
- Windows' path length limit (260 characters) and Mac's case-insensitivity are handled
- Files that are locked because they are in use are skipped and recorded in the log

## 8. Screens

There are seven screens. On launch the dashboard opens, showing run results and the trend in file counts.

| Screen | Main contents |
| --- | --- |
| Dashboard (home) | Run results, number of backed-up files (total and daily change), settings needing attention. Details below |
| Settings list | Per setting: name, destination, mode, next run, last result. "Run all" and "Add" buttons |
| Edit setting | Target folder (a folder containing one or more Git repositories; no repository found yet is only a warning), destination, mode, schedule, exclusions |
| Scan results / preview | The repositories found in the target folder (path, ignored-file count, size, warnings). Tree of the files that will be targeted. Sizes, counts, secret warnings, counts of additions / updates / deletions, and the repositories whose deletions are held (11.6), with "Forget this repository" for one that is no longer found. A warning when the target folder lies inside a repository (11.2) |
| Running | Progress bar, file being processed, cancel button |
| History | List of results per run and log details. Filter by setting and result, and to runs with secret-looking files. A column shows the number of secret-looking files per run ("—" for logs written before the count was recorded). The log details can be narrowed to the secret-looking files, and their lines are marked even when not narrowed (paths only; contents are never shown) |
| App settings | Auto-start, notifications, log retention, display language |

- While resident, the tray / menu bar icon offers "Run now", "Pause", and "Open"
- The display languages are English and Japanese. As an open-source project, users abroad are expected

### Dashboard contents

It aggregates locally stored logs (JSON Lines) for display. No external communication is needed.

| Area | What is shown |
| --- | --- |
| Summary | Date/time and result of the last run, total number of backed-up files, total size, change from the previous day (e.g. 1,284 files (+12)) |
| Daily changes | Bar chart of daily counts of added / updated / moved-aside (deleted) files, and a line for the trend in total file count. The period switches between 7 / 30 / 90 days |
| Per-setting status | Per setting: last result, next scheduled run, file count and day-over-day change. Click to go to that setting's history |
| Attention | Failed runs, settings that have not succeeded for a long time, secret warnings, settings whose destination cannot be reached |
| Recent runs | Results of the latest 10 runs (date/time, setting name, added / updated / deleted, error count) |

- "Total" is the number of backup-target files in the destination. The contents of the managed `.gitignored-backup/` folder are not counted. It is aggregated from the manifest
- "Daily changes" are the counts summed across all runs of that day
- The displayable period is limited to the log retention period (default 90 days). To keep the trend beyond that, only the daily aggregates are stored separately
- The view can be switched between overall and per setting
- "Attention" rules:
  - Failed run: the latest run of the setting is Failed or Partial failure
  - Stopped by the deletion threshold: the latest run was stopped because deletions exceeded the threshold (11.6). A cancel by the user is not listed
  - Destination unreachable: the latest run was skipped because the destination could not be reached
  - No success for a long time: no success for more than the setting's threshold (default 7 days; Success and Partial failure count as success, 11.9). If there was never a success, it is counted from the first recorded run. Disabled settings and settings with the warning turned off are not checked
  - Secret warnings: given by the caller as a list

## 9. Additional Features and Decisions

Of the nine proposals, eight are implemented in the initial release (v1.0). Automatic detection of parent folders is part of the target folder itself (11.2). A CLI version is not implemented.

| Feature | Details | Priority | Decision |
| --- | --- | --- | --- |
| Restore | Restore from the destination to the original folder (or elsewhere), at the latest point or from a previous version or a moved-aside file. After a `git clone` on a new PC, the missing files can be restored in one go. Nothing at the restore destination is deleted; a file that is overwritten is kept next to it (11.14) | High | Implement |
| Keep previous versions before overwrite | Keep the file as it was before overwriting in `versions/` (e.g. the latest 5 generations). Lets you recover from an accidental change to `.env` | High | Implement |
| Encrypted storage | Encrypt files that look like secrets, or everything, with a password. Safe to use even with cloud storage | Medium | Implement |
| Warning for long-unrun settings | Reports a setting that has silently stopped, such as "no success for 7 days" | Medium | Implement |
| Settings export / import | Export the whole set of backup settings as JSON to reuse on another PC or within a team | Medium | Implement |
| Destination free-space check | Checks the free space before running and does not start if it is insufficient | Low | Implement |
| File change watching | Automatically backs up a few minutes after a target file is saved | Low | Implement |
| Automatic detection of parent folders | Specify e.g. `~/dev` and the Git repositories under it become targets automatically. Implemented as the target folder rule: any folder can be the target, and every repository inside it (also nested ones) is backed up in that one setting (11.2) | High | Implement |
| CLI version | Runnable from the command line. Can be built into the OS scheduler or scripts | Medium | No |

### Options and defaults

All implemented features can be switched ON/OFF or have their values changed in settings. "Per setting" means per backup setting; "App-wide" means in the app settings.

| Feature | What can be configured | Default | Scope |
| --- | --- | --- | --- |
| Restore | Handling when the same file exists at the restore destination (ask / overwrite / skip) | Ask | App-wide |
| Keep previous versions before overwrite | ON/OFF, number of generations to keep | ON, 5 generations | Per setting |
| Encrypted storage | OFF / only files that look like secrets / all | OFF (suggests turning ON when secrets are detected) | Per setting |
| Warning for long-unrun settings | ON/OFF, days until the warning | ON, 7 days | Per setting |
| Settings export / import | Whether to include the destination path in the export | Include | Chosen at the time of the operation |
| Destination free-space check | ON/OFF, minimum free space to leave | ON, 1 GB | App-wide |
| File change watching | ON/OFF, wait time from change to run | OFF, 5 minutes | Per setting |

The features in ch. 4-7 (change detection, deletion-confirmation threshold, exclusion presets, secret warnings, notifications, log retention, etc.) can be configured with the same approach. File change watching defaults to OFF because it raises PC load when there are many targets.

## 10. Release Plan

The initial release (v1.0) implements the core features and all eight features of ch. 9 chosen for implementation; distribution and signing are handled in v1.1.

| Version | Contents |
| --- | --- |
| v1.0 | All features of ch. 1-8, and the eight features chosen for implementation in ch. 9. Distribution only via GitHub Releases (unsigned) |
| v1.1 | Distribution via winget and Homebrew, notarization of the Mac build, code signing of the Windows build. Done if the effort and development cost are not large |

**Values decided for v1.0**

- Deletion ratio that requires confirmation in Sync mode: 30%
- License: MIT
- When the destination is newer: overwrite it
- Option to exclude `core.excludesFile` matches from the backup: OFF (back up everything)

**Notes for v1.1**

- The unsigned v1.0 shows a Gatekeeper warning on Mac and a SmartScreen warning on Windows at first launch. Document how to open it in the README
- Notarizing the Mac build requires enrolling in the Apple Developer Program (annual fee)
- Code signing the Windows build requires buying a certificate or using a cloud signing service (cost involved)
- If notarization and signing are built into the GitHub Actions build, they can be automated once set up

## 11. Implementation Decisions

Detailed rules for implementing ch. 1-10 (decided 2026-11-27). Every number can be changed in settings; the values written here are the defaults.

### 11.1 Basic app information

| Item | Decision |
| --- | --- |
| Bundle identifier | `io.github.elephancube.gitignored-backup` |
| Settings location | Tauri's app_config_dir (Windows: `%APPDATA%\io.github.elephancube.gitignored-backup\`, Mac: `~/Library/Application Support/io.github.elephancube.gitignored-backup/`) |
| Multiple instances | Not allowed (launching a second instance brings the already-running window to the front) |
| Default display language | Match OS (`auto`): Japanese if the OS display language is Japanese, otherwise English. English or Japanese can be pinned in settings |

### 11.2 gitignore interpretation

| Issue | Decision | Reason |
| --- | --- | --- |
| Target folder | Any folder. The Git repositories in it are found automatically (see "Repository discovery" below): the folder itself if it is a repository, every repository below it, and repositories nested inside other repositories. Saving a setting whose folder holds no repository gives a warning ("no Git repositories found yet"), not an error; a run with no repository fails (`no_repositories`) and deletes nothing | One setting can back up a whole `~/dev`. Each repository keeps its own `.git/info/exclude` and per-repository configuration |
| Nested repositories / submodules | The outer repository's scan does not enter them (as Git does); each one is scanned as a repository of its own, with its own rules. Its files belong only to it | Git itself does not look inside them from the outer repository |
| Files outside every repository | Not backed up | No repository ignores them |
| Paths | Manifest paths, the backup exclusion patterns and restore paths are relative to the target folder (a custom pattern starting with `/` is anchored at the target folder). A repository below the target keeps its place: `web/api/.env` | One tree per setting at the destination |
| Compatibility | A target that is itself a repository with no nested repository gives exactly the same paths and manifest entries as before; existing backups need no migration | - |
| A file tracked by Git that matches .gitignore (e.g. `git add -f`) | Included in the backup targets. `.git/index` is not read | Backing up extra does no harm (safe side). The implementation is also simpler |
| Ignored folders | All contents are targets. Using `!` inside an ignored folder does not take the file out of scope again | Same behavior as Git |
| How `core.excludesFile` is read | If Git is available, obtain it by running `git config --path --get core.excludesFile` in the target folder. Otherwise read `~/.gitconfig` and `$XDG_CONFIG_HOME/git/config` (using the `ignore` crate's capability). `includeIf` is honored only when Git is available | Git's configuration is split across files and complex, so leave it to Git when Git is available |
| Empty folders | Created empty only when the folder itself is an ignored folder | - |
| Symbolic links, Windows junctions | Not followed and not copied. Recorded in the log as "skipped (link)" | - |
| Backup exclusion preset "Other" | Stays ON by default | `core.excludesFile` defines which files count as ignored files, while presets remove unneeded junk from it; the roles differ. The scan results show the count of "items removed by presets" and let the user toggle them ON/OFF on the spot |
| Cross-check test | Confirm the result matches the union of `git ls-files --others --ignored --exclude-standard` and `git ls-files --cached --ignored --exclude-standard` | To match the decision above that tracked files are included in the targets |

**Repository discovery**

- The target folder itself is a repository when it has a `.git` folder or `.git` file (the 1.0 rule, kept for compatibility). Nothing outside it is searched then; the repositories inside it are the nested repositories its scan finds
- Otherwise the target folder is walked like the scanner walks: symbolic links and junctions are never followed, Windows paths are verbatim (11.8), `.git` folders are never entered, the reserved `.gitignored-backup` folder directly under the target is not entered, and folders matched by the backup exclusions (presets and custom patterns, e.g. `node_modules/`) are not searched, which keeps discovery fast
- A sub-folder is a repository when its `.git` is valid by Git's own check (`objects/`, `refs/` and a valid `HEAD`, in the folder or behind a gitfile: submodules and linked worktrees). An invalid `.git` is a warning, and the folder is searched like any other. Discovery does not search inside a repository it found
- Inside a repository, the nested repositories are those its scan finds (the scan does not enter excluded folders either; no second walk). Each is scanned in turn as a repository
- Each repository is reported with its path relative to the target folder (`""` for the target itself). The preview lists them with their ignored-file count, size and warnings
- A folder that cannot be listed during discovery is an "unreadable" skip: nothing backed up below it is deleted (11.6). A repository that cannot be scanned is reported with its error and its deletions are held
- Entry types come from the directory listing (no extra `stat` per file). Symbolic links, junctions and names that are not valid Unicode found while searching are listed as skips ("link", "invalid name"). Well-known system folders at the root of a volume (`System Volume Information`, `$Recycle.Bin`, `.Trashes`, `.Spotlight-V100`, `.fseventsd`) are not searched and not listed
- Nested repositories are not looked for inside the backup exclusions, also inside a repository: an excluded folder that is a repository is skipped as a whole (with the exclusion as the reason)
- Saving a setting only checks that at least one repository exists (discovery, without scanning the repositories). The check runs before the settings are locked and has a budget of 2 seconds or 200,000 entries; when it runs out, the warning "not checked yet" is shown instead (the setting can be saved; the preview and the runs find the repositories)
- A target folder that is not a repository but lies inside one (a sub-folder of a repository) gets a warning when saved and in the preview: only the repositories nested below it are backed up, not the files the enclosing repository ignores. Choosing the enclosing repository is suggested; the setting can still be saved

### 11.3 Destination identity file and use from multiple PCs

`destination/project-name/.gitignored-backup/backup.json`:

```
{ "format": 1, "backup_id": "UUID", "project_name": "myapp",
  "owner_host": "PC name", "owner_id": "per-PC UUID", "created_at": "ISO 8601" }
```

**Connection checks**

- The destination folder (one level above the project name) does not exist -> treated as "cannot connect" and skipped. The destination folder itself is not created
- For a setting that has run at least once, `backup.json` is missing or `backup_id` does not match -> abort with an error. This guards against a NAS that was disconnected leaving an empty folder, or the setting pointing somewhere else. It is recreated only when "Start as a new backup" is chosen on screen
- On the first run, the project-name folder already exists and its `backup_id` differs -> treated as a different backup with the same name, and another name (e.g. `myapp-2`) is proposed
- On the first run, the project-name folder has no `backup.json` but has other files (including the case where the managed folder contains only `lock` or `manifest.json`) -> not adopted; another name is proposed
- Read I/O errors (sharing violations, cloud "online-only" files, transient SMB errors, permissions, etc.) are skipped this time, like "cannot connect", and recorded as errors. It is considered "corrupted" only when the file could be read but the JSON or the format number is invalid (so that an I/O error never offers "Start as a new backup")
- Checking for the destination folder distinguishes "does not exist" (including when it is not a folder) from "cannot be read". "Does not exist" is treated as cannot connect; any other error is handled as the I/O error above

**Project name**

- Limited to names usable as a single folder name on both Windows and Mac. These cannot be used: empty, `.`, `..`; names containing `/ \ : * ? " < > |` or control characters; names ending in a dot or space (on Windows `p.` is the same as `p`); Windows reserved names (`CON` `PRN` `AUX` `NUL` `COM0`-`COM9` `LPT0`-`LPT9`, and the same with an extension such as `nul.txt`); the same name as the managed folder (case-insensitive); names over 255 characters
- Proposed alternative names are also limited to names that satisfy these conditions

**Use from multiple PCs**

- Only one PC can write to a given backup (`owner_id`)
- Other PCs can use it as "restore only". To write from one, choose "Take over on this PC" on screen, which rewrites `owner_id`. The takeover acquires the lock, redoes the connection checks, and rewrites only after confirming that `backup_id` matches
- Implementation note: every run checks the destination once, acquires the lock, checks again and acts only on the second result (11.20). "Take over on this PC" and "Start as a new backup" are separate operations, each confirmed by the user; a run never does either on its own. On the first run, `backup.json` is created only if the project folder still holds nothing, checked again after the user confirms and right before the file is written
- Even on the same PC, two runs never happen at the same time. The `lock` file holds the format number, host name, process ID (and its start time), the PC's `owner_id`, start time, and last-updated time, and is refreshed every 60 seconds
- Conditions for treating a lock as stale:
  - A lock from this PC (same `owner_id` and host name) whose process is not running, or whose process ID has been reused by another process (different start time) -> stale immediately (recovery from an abnormal exit). If the process state cannot be determined, decide by the next condition
  - A lock from another PC -> 10 minutes or more have passed since the last update by this PC's clock, or the last update is more than 10 minutes in the future (clock skew)
  - An unreadable lock (it may be mid-write) -> 10 minutes or more have passed since the file's modified time
- A stale lock is replaced only after acquiring a short-lived takeover exclusion file (`lock.takeover`) with `create_new`. The lock is renamed to a unique name (`lock.stale.<UUID>`), re-read, and deleted only if it is the same one judged stale. If it differs, it is put back and the procedure restarts from re-acquisition. After acquiring, it is read once more to confirm it is the app's own lock
- Refreshing and releasing the lock also acquire the exclusion file first and confirm the lock is the app's own (`lock_id`). Another lock is never overwritten or deleted

### 11.4 Manifest

`destination/project-name/.gitignored-backup/manifest.json`. It holds the following fields for each file.

| Field | Details |
| --- | --- |
| `path` | Relative path from the target folder. Separator is `/`; Unicode is normalized to NFC |
| `size`, `mtime_ns` | Size and modified time of the source file (UNIX time in nanoseconds) |
| `hash` | BLAKE3 of the source file (recorded when hash comparison was used and when encrypted). For encrypted files it is a keyed BLAKE3, `k1:<hex>`, never the plain hash (see 11.5) |
| `stored_name` | Name at the destination (`.age` is appended when encrypted) |
| `encrypted` | Whether it is encrypted |
| `first_backup`, `last_backup` | IDs of the first and the last run that backed it up |
| `dest_size`, `dest_mtime_ns` | Size and modified time of the destination file itself. The copier checks and records them right after writing (on rebuild, the destination's metadata). Used to decide "destination is newer" and "changed at the destination". Old manifests lack them, so they may be omitted |

- Top-level `repos` (next to `entries`): the repositories of the target folder (paths relative to it, `""` = the target itself) seen by the last run, plus repositories that vanished while their files are still recorded. Each entry belongs to the repository with the longest matching path prefix. A manifest without it (1.0, or rebuilt) means `[""]`, the target folder itself. The run sets it before copying, so it is saved with every save of the manifest; a "Clean up files no longer in scope" run leaves it unchanged
- Writes go to a temporary file and are then renamed. During a run it is also rewritten every 1,000 items or every 30 seconds (so that an interrupted run keeps what was done so far)
- "Destination is newer", "clean up files no longer in scope", "total count", and "change detection for encrypted files" are all decided from the manifest. The contents of destination files are not read (so that cloud "online-only" files are not downloaded)
- If the manifest is corrupted or missing, it is rebuilt from the metadata of the files at the destination. No deletion is performed in a run that rebuilt it
- Validation of `path` and `stored_name` (both when adding and when loading): the separator is `/`; no empty, `.`, or `..` components, no leading `/`, no drive name (`C:`), no `\`, no NUL. The first component must not be the managed folder's name (case-insensitive). `stored_name` is the actual name at the destination, so it is not NFC-normalized; when NFC-normalized it must equal `path` (`path` + `.age` when encrypted)
- `stored_name` must be unique (preventing, e.g., an unencrypted `x.age` and an encrypted `x` using the same name). A loaded manifest with two entries of the same `path` is considered corrupted
- When rebuilding, whether a file is encrypted is not guessed from the destination name. Every file is recorded with `path` = `stored_name` (NFC) and `encrypted` = false, and matching against the source files and settings is done by the planner. The managed folder, temporary files (`.gbtmp`), symbolic links, and OS-generated files (`.DS_Store`, `Thumbs.db`, `desktop.ini`) are not recorded. Unreadable folders, and two names that become the same path under NFC (the one found first is kept), become warnings and processing continues
- The fact that it was rebuilt is recorded in manifest.json as `"rebuilt": true`. Even if a run is interrupted, the next run is treated as a rebuilt run; the flag is cleared only when a run completes
- Matching in a rebuilt run (planner): `size` and `mtime_ns` in the record are the destination's, so a file is "unchanged" only when its size equals the source's and its modified time is within the tolerance; otherwise it is copied again (safe side). With encryption enabled, if the record has `x.age` for a source `x` and the source has no file named `x.age`, `x.age` is regarded as the encrypted copy of `x` (contents cannot be compared, so it is kept in `versions/` and then re-encrypted). If the source has `x.age`, it is treated as an unencrypted file. When overwriting a file from a rebuilt record, the old version is kept in `versions/` even if the keep-previous-versions setting is OFF (because it cannot be verified that the contents equal the source)

### 11.5 Change detection and copying

| Issue | Decision |
| --- | --- |
| Modified-time tolerance | 2 seconds (to accommodate FAT/exFAT precision and cloud or SMB drift). It is used only to compare "the destination file and its record (`dest_size`, `dest_mtime_ns`)" and to compare against rebuilt records. The source file and its record (`size`, `mtime_ns`) are compared by exact match (so that a same-size rewrite within 2 seconds is not missed) |
| Hash | BLAKE3 (fast and implemented purely in Rust) |
| What is preserved on copy | Modified time (always). On Mac, permission bits; on Windows, the read-only attribute. Extended attributes and ACLs are not preserved in v1.0 |
| Temporary files | Written in the same folder as `.<name>.<UUID>.gbtmp` and renamed at the end. The files in the managed folder (`backup.json`, `manifest.json`, `lock`) work the same way. Leftovers are deleted at startup and before a run (after acquiring the lock). On Windows, because sync apps and antivirus software open freshly created files, a rename that fails with a sharing violation or access denied (OS errors 5, 32, 33) is retried at intervals for up to 2 seconds in total |
| Processing order | Add / update -> move aside (delete). Even if the run is cancelled, it never ends up with only the deletions done |
| Free space | Before starting, confirm that free space stays at or above the minimum (1 GB) even after subtracting the total size of additions and updates |

**What the copier guarantees**

- Before each operation, it confirms that the destination state is the same as when the plan was made (did not exist / a file with the same size and modified time existed). If not, that file becomes an error and is not overwritten
- Every rename to a final name is done in a way that does not replace an existing file (Windows: `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`; Mac: `RENAME_EXCL` of `renamex_np`. On volumes where neither is available, a hard link; failing that, an empty placeholder is created with `create_new` to reserve the name, and the rename goes over that placeholder)
- When moving to a previous version or to the moved-aside area and the source is already gone, that move is skipped and recorded in the log (not an error)
- The `hash` of an encrypted file is a keyed BLAKE3 of the source (plaintext), stored as `k1:<hex>`. The 32-byte random key is per backup setting and kept only on this PC (`<app config folder>/keys/<setting id>.hashkey`, owner-only on Mac), created when encryption is set up or at the first encrypted write. A plain BLAKE3 of a short secret in the destination manifest could be guessed offline. Without the local key (another PC after taking over, a reinstall) the content of an encrypted file cannot be compared: when a hash check would be needed it is copied again, and the copier records no hash. A keyed hash is never compared with a plain one (a plain hash on an encrypted record from an older manifest counts as missing)
- After moving aside, empty parent folders are removed (the project-name folder and the managed folder are never removed)
- The write order is "write the temporary file -> check the destination again -> move the previous version -> rename". If the source cannot be read, nothing happens at the destination. For an update with keep-previous-versions OFF, the current copy is first moved (with a non-replacing rename) to `.<name>.<UUID>.aside.gbtmp` in the same folder, confirmed to be the same file as at planning time, the temporary file is renamed in without replacing, and finally the moved copy is deleted. If anything fails midway, the moved copy is restored to its original name (if it cannot be restored, it is kept as `.<name>.kept-<UUID>` and not deleted). In startup cleanup, an `.aside.gbtmp` file is restored if its original name is free, and deleted only if a file exists at the original name
- A temporary file is written, fsynced, then its modified time is set and it is fsynced again. If, after the rename, the destination's modified time differs from the source by more than 2 seconds, it is recorded in the log (not an error)
- If the source's size or modified time changes before or after the copy, the temporary file is deleted and it becomes an error (it will be copied in the next run). A locked or permission-denied source is skipped (counted as a partial failure); a source that has vanished (including one deleted mid-copy) is skipped (not an error)
- When the source of a move to the moved-aside area or `versions/` is already gone, the move is skipped and only the record is dropped (same as `ForgetRecord`). When pruning previous versions, the previous version just moved by that operation is never deleted (even if the clock went back and it got an old timestamp name)
- If a symbolic link or junction folder appears in the middle of a destination name, that operation becomes an error (never write or move outside the project-name folder)
- When removing empty folders after moving aside, the empty folders the plan keeps (empty ignored folders) are not removed
- A file is judged "absent" at the destination only while the project-name folder and the managed folder are still readable. When they cannot be read (NAS disconnected, cloud stopped, drive removed, Windows network errors 53, 64, 67, 1231, etc.), the run stops immediately as "failed" before dropping any records. The manifest is written only when the destination is readable and the lock is confirmed to be the app's own
- The lock is refreshed at the start of a run and then every 60 seconds by either the monotonic clock or the wall clock (because the monotonic clock does not advance during Mac sleep). During the cleanup scan, cancellation and the lock are also checked every 1,000 items
- Before writing the manifest (both the intermediate and the final save), the lock file is re-read to confirm it is the app's own. If the lock has gone (taken by another PC, etc.), the run stops immediately as "failed" and does not write the manifest (so as not to overwrite another run's manifest; files written this way are kept in `versions/` in the next run as "files not in the manifest" before being overwritten)
- Rare case: the previous-version folder `versions/a/` for a file `a` also holds the previous-version folders of the files under a folder `a/`, so a name such as `versions/a/<timestamp>` can collide. Moves do not replace, so the result is only an error or a name with a `-2` suffix; nothing is overwritten
- Name collisions: in `versions/` the `-2`, `-3` goes into the timestamp file name (the file name is the stamp, so it stays unambiguous). In `deleted/` the moved file's name is never changed: when the name is taken in the run folder, the file goes to a sibling run folder `deleted/<YYYY-MM-DD_HHMMSS>-2/<name at the destination>` (then `-3`, ...), so a restore can take every name under a run folder literally

**Additional notes on planner decisions**

- Destination is newer: when the destination file's metadata (contents are not read) differs from the record's `dest_size` and `dest_mtime_ns` (with tolerance; for old records lacking these two, compared with `size` and `mtime_ns`, and for encrypted files by modified time only), and its modified time is newer than the source's by more than the tolerance. If the destination's modified time cannot be read, it is a "cannot read" error (not treated as changed). With the "overwrite" setting, the pre-overwrite file is kept in `versions/` even if keep-previous-versions is OFF. A file that differs from the record but is not newer is also overwritten and likewise kept in `versions/`
- When a file not in the manifest exists at the destination under the same name, it is kept in `versions/` and then overwritten
- When changing the encryption setting changes the destination name (`x` <-> `x.age`), the copy under the old name is moved to `versions/` (not deleted)
- In hash comparison, when the record has no hash and the size and modified time are the same, the source's hash is added to the record without copying (regarded as equally reliable as the modified time + size check). If the size or modified time differs: when the hash is the same only the record is updated, and when it differs the file is copied
- Free space: for files to be encrypted, extra room is allowed for the growth that age adds. If the OS cannot report free space, the run continues without the check (because it writes to a temporary file and then renames, running out of space never leaves a broken file). Insufficient free space aborts the run regardless of trigger (this takes priority over the deletion confirmation)

### 11.6 Deletion criteria in Sync mode

- What counts as a "deletion": files deleted at the source, and files that still exist at the source but are no longer ignored (in Sync mode both are moved aside to `deleted/`)
- Denominator of the 30%: the number of files recorded in the manifest (the number of already-backed-up files for this setting)
- Stop condition: deletions exceed 30% and number 10 or more (10 is a lower bound that prevents stopping every time when the file count is small; it can be changed in settings)
- No deletion at all in these cases: the target folder is not found / is empty, no Git repository was found in it (the run also fails, `no_repositories`), the number of ignored files became 0, no `.gitignore` was found, or a run that rebuilt the manifest
- Per repository (target folders with several repositories, 11.2), in addition: the deletions of one repository are held (its records are kept and not counted as deletions) when the repository is in the manifest's `repos` but is not found now (removed, moved, renamed, its `.git` gone, not reachable) or cannot be scanned, when its scan found 0 ignored files, when it has no `.gitignore`, or when its scan had warnings. A record belongs to the repository with the longest matching path prefix (11.4). The other repositories' deletions go on, and the threshold (30% and 10 or more; the denominator is still every manifest entry) applies to them. The held repositories, their reasons and the number of records kept are listed in the plan, the preview and the review prompt
- A repository that vanished stays in the manifest's `repos` while it still owns records that no repository backs up now, so its backup is kept (and can be restored) until it comes back; a folder that becomes a repository of its own takes its records with it and holds them while it has no `.gitignore` or no ignored files
- A vanished repository whose folder still exists inside a repository scanned now without any hold, and that this scan walked as an ordinary folder (no exclusion, skip or unreadable entry covers it; e.g. its `.git` was removed and the code vendored into the outer repository), is not held: its records belong to the outer repository and follow its rules
- "Forget this repository" (preview, on a repository held because it is no longer found): after a confirmation, removes it from the manifest's `repos` under the lock (a manual operation, like "Take over on this PC"). Its backed-up files then follow the normal deletion rules: in Sync mode the next run moves them aside to `deleted/`, subject to the threshold. Nothing is moved by the action itself
- Planner notes:
  - "Empty" means nothing exists besides `.git`. If the folder cannot be listed, it is treated the same as "not found"
  - A run with no manifest (the first run) also performs no deletion
  - A run in which the scan produced warnings (a `.gitignore` could not be read, an invalid line, a gitdir that could not be resolved, etc.) also performs no deletion, because ignored files may be missing and files that still exist could be mistaken for "gone". A warning of one repository's scan holds only that repository; a warning that belongs to no repository (found while searching the target folder, e.g. an invalid `.git`) holds every deletion
  - Records of files and folders the scan could not read (for a folder, everything inside it) are not counted as deletions
  - Exactly 30% does not stop (it stops when it "exceeds"). The count lower bound is "or more"
  - A record whose destination copy is already gone is only dropped from the manifest without moving anything (it still counts toward the deletion count)
  - A new file takes over an old record (not counted as a deletion, and the old copy is moved to `versions/`) only when they can be said to be the same file: a name that differs only in case (on a case-insensitive destination), `x.age` in a rebuilt manifest versus an encrypted source `x`, and an encryption switch on the same path
  - In other cases where the destination name overlaps the backup of another file (e.g. an encrypted `p` (`p.age`) was deleted at the source and a different `p.age` was newly created), the one already backed up takes priority. In Sync mode the old one is treated as an ordinary deletion (subject to the 30% criterion and the no-deletion conditions), and the new one becomes a warning and is copied in a run after the old one has been moved aside. In Overwrite-only mode the new one becomes an error (the old copy is left untouched; "Clean up files no longer in scope" can tidy it up)
  - When an old backup file that no longer exists at the source sits where a folder for a new file needs to be (a `config` file became a `config/` folder), then in both modes the old file is moved to `versions/<relative path>/<timestamp><extension>` right before writing. Its contents are kept, so it does not count as a deletion and is not affected by the no-deletion conditions. Conversely, when an old backup folder (containing files) sits where a new file belongs, the folder is not moved as a whole and it becomes an error; however, if all the files inside are moved aside in this run, it becomes a warning and the copy happens in the next run
  - A record whose name at the destination is a folder becomes an error without being moved aside
  - "Clean up files no longer in scope" (Overwrite-only mode) also shows no list under the same conditions as above, and leaves out the records of held repositories

### 11.7 Layout of previous versions and moved-aside files

| Kind | Layout | Pruning |
| --- | --- | --- |
| Previous version | `versions/<relative path>/<YYYYMMDD-HHMMSS><extension>` (e.g. `versions/config/local.json/20261126-083000.json`). On a collision within the same second, append `-2` | Delete the oldest beyond 5 generations per file |
| Moved aside | `deleted/<YYYY-MM-DD_HHMMSS>/<relative path>` (a folder per run; on a collision within the same second, the sibling run folder `<YYYY-MM-DD_HHMMSS>-2`) | Indefinite by default. The retention days can be set. The dashboard shows the total size, and a "Clean up old moved-aside files" button is provided |

- The time is the start time of the run (the PC's local time). The previous-version folder uses the original relative path (NFC), and the extension is taken from the name at the destination (`.age` for encrypted files). A name that has only a leading dot, such as `.env`, is treated as having no extension
- A moved-aside file is placed under its name at the destination (with `.age` if encrypted), and that name is never changed. If the same name already exists in the run folder, the file goes to `deleted/<YYYY-MM-DD_HHMMSS>-2/` (then `-3`, ...) under the same name (never overwritten)
- Pruning previous versions deletes only the timestamp-named files directly under `versions/<relative path>/`. The number of generations to keep is 1 or more

### 11.8 File names and paths

- Windows long paths: use `\\?\` paths and specify longPathAware in the app manifest
- Names unusable on Windows (`<>:"|?*`, trailing dot or space, reserved names such as `CON` and `NUL`): warned about in the preview, and if the write fails it becomes a "name not usable at the destination" error
- Names that differ only in case: detected at the plan stage, and if the destination is case-insensitive the second one becomes an error (whether it is case-insensitive is determined by creating a test file in the managed folder)
- Mac NFD vs. Windows NFC: manifest paths are handled in NFC
- The warning for names unusable on Windows is shown regardless of the destination's OS (because a backup made on Mac may be restored on Windows or synced through the cloud)
- When names collide, the one kept is, in order of priority: one already backed up under that name -> an unencrypted one -> the earlier path. When destination names become the same, such as an encrypted `x` and an unencrypted `x.age`, the second one becomes an error under the same rule. Comparison on a case-insensitive destination is done on the NFC-normalized name uppercased character by character (a character whose uppercase is not a single character is left as-is), approximating NTFS's uppercase table (`σ` and `Σ` are the same; `ß` and `ẞ`, and `i` and `İ`, are different). Where it differs from NTFS it errs toward seeing more overlaps (safe side): a word-final `ς` is treated the same as `Σ`, and the Kelvin sign (U+212A) becomes `K` under NFC, so it is treated as the same name as `k`
- Names with the same shape as the app's temporary files (`.<name>.<UUID>.gbtmp`) become errors because cleanup would delete them

### 11.9 Run status and trigger

| Status | Condition | Notification (with the default "failures only") |
| --- | --- | --- |
| Success | 0 errors | No |
| Partial failure | 1 or more errors, but the rest was processed (locked files, etc.) | Yes |
| Failed | Could not run (destination identity mismatch, insufficient space, etc.) | Yes |
| Aborted | Stopped by the user, or stopped by the deletion criteria | Yes when stopped by the deletion criteria |
| Skipped | Cannot connect, the previous run is still going, disabled, paused | Yes when it cannot connect |

- The "no success for a long time" warning: "Success" and "Partial failure" count as success (so that a single locked file does not keep the warning on)
- Skipped runs are written as a short log only locally. The app logs `destination_unreachable`, `lock_busy` and `paused`; it does not log `previous_run_active` or `disabled`
- Implementation note: one more skip reason exists, `first_run_required` (a non-manual run before the first manual run, 11.10); it is not logged. Skips that are not logged are not counted in the daily aggregates either. Backup runs never need the encryption passphrase, so there is no skip for a missing passphrase; encryption that is on but not set up is a failure (`encryption_not_set_up`, 11.13, 11.20)
- Trigger: manual (`manual`) / schedule (`schedule`) / startup (`startup`) / change watching (`watch`). For anything other than manual, hitting the deletion criteria aborts and notifies
- On abort: the temporary file of the file in progress is deleted and processing stops. Work already done stays as it is, and the manifest is written

### 11.10 First run

- The first run of each setting must be manual (to review the preview and the secret warnings). Scheduling and change watching become active after the first run succeeds
- Implementation note: the `backup_id` is stored in the setting as soon as `backup.json` is created, before anything is copied, so that an interrupted or cancelled first run does not leave a backup the setting no longer recognizes (the next run would otherwise see a "name already used" folder). `first_run_done` is set only when a run completes with Success or Partial failure (11.20)
- The secret warning is shown on the first run and also whenever a new file that looks like a secret is found. For scheduled runs, it is handled with the configured response (as-is / exclude / encrypt) and shown in the dashboard's "Attention" area

### 11.11 Schedule

| Issue | Decision |
| --- | --- |
| Hourly | At a specified minute of every hour (default minute 0) |
| Defaults for daily / weekly | Daily 12:00, weekly Monday 12:00 |
| Time reference | The PC's local time. A time that does not exist because of daylight saving runs at the next valid time. For a repeated time, it runs only once |
| Resume from sleep | Waits 2 minutes after waking, then runs (to wait for the network or NAS to reconnect) |
| Pause | From the tray, choose "1 hour", "Rest of today", or "Until resumed". A setting that had a scheduled run during the pause runs once when resumed |
| Change watching | Watches the target folder with the `notify` crate and counts only changes to ignored files. Runs when 5 minutes have passed since the last change |
| Missed times | A scheduled time is a slot. When the first slot after the setting's last scheduled run has passed (sleep, app closed, pause), the setting is due and runs once; the run moves the last scheduled run to its end, so all other missed slots, and slots that fell inside the run, are dropped. A setting that has not been able to run is never "behind": the baseline is reset to now when the setting becomes able to run (enabled, review done, first manual run completed: no extra scheduled run right after it), when its schedule changes (also from Manual or at app launch to a timed one), and when the saved time lies in the future (the clock was wrong and corrected; logged as a warning). `scheduler.json` in the app config folder keeps the last scheduled run, the active flag and the schedule per setting, and the pause; a damaged file is reset with a warning (only the catch-up of missed times is lost; a pause that can still be read is kept), a file from a newer version is used but never overwritten |
| Wake and app start | All scheduled runs wait until 2 minutes after the PC woke or the app started. The OS layer reports wakes; as a safety net the scheduler also treats a gap of more than 2 minutes between its once-a-minute ticks as a wake. Watch-triggered runs wait the same way. "Once at app launch" runs once per app start, after that delay; if paused, after the pause. A run of a watched setting that was skipped because the destination is unreachable, the lock is busy, another run is active or the app is paused is tried again after the next quiet period |
| Pause scope | The pause is app-wide and is saved (`Until` an instant, or until resumed). "Rest of today" ends at the next local midnight. While paused nothing is started, including watch-triggered runs; their pending change is kept. An unknown kind of pause in the file counts as "until resumed" (the safe side) |
| Time zone | The scheduler gets the PC's UTC offset for any instant from a provider (OS time zone rules, not `time`'s local-offset, which is unusable in a multi-threaded process on macOS). Spring-forward: a nonexistent local time runs at the moment of the change; fall-back: a repeated local time counts as its first occurrence only, so it runs once (an hourly schedule skips the repeated hour's second pass) |
| Watch filter | A change counts when its path is an ignored file that the scan would back up (same `.gitignore`, `info/exclude`, global-ignore and exclusion rules). Each path is judged by the rules of the deepest repository that holds it, so a path inside a nested repository follows that repository's rules; a path outside every repository never counts. A `.git` that is created, removed or renamed anywhere below the target (and the `HEAD` written into a new `.git`), and a folder created, renamed or removed outside the repositories or holding one, count as a change, and the repositories are found again at the next poll (not on the OS event thread). A target folder without any repository can be watched, so a repository created later is noticed. The repository list is found by discovery only (no scan), at most once every 30 seconds per setting (requests in between are combined), outside the watcher's locks, and the new list is swapped in; only a real change of the set of repositories counts as a change. A `.git` that appears inside the backup exclusions (e.g. `node_modules/`), inside an ignored folder or in the reserved folder is not a reason to look again, nor is a `HEAD` written into a `.git` of a known repository or of a folder that is not a valid repository; a removed path of unknown kind outside the repositories counts only when it was a folder at the last discovery. A folder created or renamed inside a repository that is (or holds, within a quick bounded look) a valid repository not in the list makes the watcher look again (a repository moved in by one rename). While the last discovery found no repository, no watch-triggered run is started. Whether an event asks to look again is decided from the disk, not from the event alone: only when the list disagrees with it (a valid repository that is not listed, or a listed one that is gone). Late, repeated or coalesced events for repositories a rediscovery has already seen, and routine changes in the `.git` of a listed repository, therefore never ask again. `.git/`, the app's `*.gbtmp` temp files and `.gitignored-backup/` never count. A `.gitignore` counts (and reloads the rules) only where the scan reads it: not inside an ignored folder, a nested repository or the reserved folder; `.git/info/exclude` is also checked for changes on each poll (a linked worktree keeps it outside the watched folder). A folder that is created, renamed or removed counts (it may hold ignored files that no event names, and a moved-in folder can bring a `.gitignore`); a removed or renamed path of unknown kind counts only when its name has no extension, so an editor's save-by-rename does not trigger runs. Lost events (buffer overflow, rescan notice, watcher error) count as a change; the run rescans everything anyway. If the watcher dies (an OS error, or the watched folder itself was removed or renamed) the pending change is kept and the watcher is restarted at the next sync. Windows 8.3 short names in events are resolved to long names. Every relevant change moves the deadline, so a long build delays the run until it calms down. Runs use the `watch` trigger (11.9) |

### 11.12 Log and aggregate formats

- Local: `app_config_dir/logs/<setting ID>/YYYY-MM-DD_HHMMSS.jsonl` (and a text version)
- Destination: `.gitignored-backup/logs/YYYY-MM-DD_HHMMSS_<PC name>.jsonl` (and a text version)
- Log file names: local `YYYY-MM-DD_HHMMSS.{jsonl,log}`; destination `YYYY-MM-DD_HHMMSS_<PC name>.{jsonl,log}`. The time is the local start time. The PC name is sanitized for file names (letters, digits, `-` and `.` are kept; anything else, including `_`, becomes `_`; at most 64 characters; empty becomes `pc`). The final names are fixed when the run starts; if a name is already taken, the next second is used. The setting ID in the local folder name is sanitized the same way
- JSON Lines: every line has `"v":1` and `"type"`. Readers skip lines they cannot parse (a last line cut off by a crash, an unknown type, a newer `v`); a log without `run_end` is shown as an unfinished run
  - `run_start` (line 1): `run_id`, `setting_id`, `setting_name`, `mode` (`sync`/`overwrite`), `trigger` (`manual`/`schedule`/`startup`/`watch`), `host`, `target_folder`, `destination`, `started_at` (RFC 3339 with the local UTC offset), `app_version`
  - `file`: `op` is one of `add`, `update`, `refresh`, `create_dir`, `retire` (moved to `versions/` because it blocked a folder; not a deletion), `move_deleted`, `forget`, `skip`, `error`; `path`; `stored_name`; `size`; and when present `reason` (a short code such as `new`, `changed`, `custom_pattern`, `too_large`, `write`, `source_locked`), `detail` (for example the exclusion pattern), `error` (message, for `op=error`), `intended` (for `skip`/`error` of a planned action: the op that did not happen), `level` (plan items only: `skip`/`warn`/`error`), `encrypted`, `is_secret` (`true` for a scanned file that looks like a secret, whatever happened to it; omitted when false; files the scanner skipped and records no longer scanned are not matched), `notes`. A failed action, or a skip that counts as an error (locked or unreadable source), is `op=error`. Actions that were never attempted (`NotRun`) get no line and are only counted in `run_end`
  - `warning`: `code`, `detail`. A problem that did not stop the run. When the destination copy of the log cannot be written, the local log gets `dest_log_not_written`
  - `run_end` (last line): `status` (`success`/`partial_failure`/`failed`/`cancelled`/`skipped`), `counts` (`added`, `updated`, `refreshed`, `dirs_created`, `moved_to_versions`, `moved_to_deleted`, `forgotten`, `skipped`, `failed`, `not_run`, `plan_errors`, `errors`), `bytes_written`, `duration_ms`, `cancelled`, `ended_at`, `secret_files` (number of distinct paths of the `file` lines with `is_secret`; counted while the log is written, so the history list reads it from `run_end` without reading the whole log; missing in older logs, which the history shows as unknown), and when present `reason`/`detail` (skipped runs), `fatal` and `refused` (`{kind,message}`)
  - A run that never executed has only `run_start` and `run_end` with `status:"skipped"` and `reason` (`destination_unreachable`, `lock_busy`, `disabled`, `paused`, `previous_run_active`). It is written locally only, never to the destination
- The local log is written first and flushed every 50 lines. The destination copy is written to a temporary file in `.gitignored-backup/logs/` (only the `logs` folder is created; the management folder must already exist) and renamed when the run ends. If it fails at any point, it is dropped and a `warning` line is written to the local log
- Retention: `retention_days = 0` deletes nothing. Local logs older than the retention period are deleted by name pattern. On the destination, a PC deletes only files whose name after the timestamp is exactly `_<its own sanitized PC name>`, because the destination is shared, each PC has its own retention setting, and the files record which PC saved when. Leftover temporary files of those names are removed too
- Daily aggregates: `app_config_dir/stats/daily.jsonl` (one line per setting per local date; the date is that of the run's `started_at` in its own UTC offset). Not deleted even after the log retention period. Rewritten atomically after each run, merging runs of the same day. Fields: `v`, `setting_id`, `date`, `added`, `updated`, `retired` (moved to `versions/`), `deleted` (moved to `deleted/`), `errors`, `runs`, `last_status`, `last_reason` (skipped runs), `last_stop_reason` (`too_many_deletions` when the latest run was stopped by the deletion threshold), `last_run_at`, `last_success_at` (carried forward; used by the "no success" check), `total_files`, `total_bytes` (from the manifest after the last run of the day; omitted when unknown). The dashboard's "moved aside" is `retired + deleted`. Totals come from manifests passed in, never from scanning destinations. "Change from the previous day" compares the manifest totals now with the totals recorded up to the day before
- Settings file: `config.json` holds `schema_version`. When the format changes, write a migration, and leave `config.json.bak-<version>` before migrating
- Handling of the settings file (implementation notes): if `config.json` does not exist, create it with defaults and generate and save the per-PC `owner_id`. If it cannot be read (broken JSON, wrong types), rename it to `config.json.corrupt-<datetime>` and return an error (settings are never silently reset to defaults). If `schema_version` is newer than the app's, return an error without touching the file. The default for "Launch at login" is OFF (registration with the OS is done with the user's consent). The app does not silently start over: while `config.json` is missing and a `config.json.corrupt-*` exists, the app stays without settings (also after a restart) and shows a warning until the user chooses to start again; that keeps the per-PC `owner_id` and recovers the backup settings that can still be read from the newest corrupt file (disabled and marked "Needs review"), so this PC's own backups are not taken for another PC's.
When loading, if only a single value is invalid (an unknown enum value, a wrong type, etc.), only that value is reset to its default and a warning is returned (the original file is kept as `config.json.bak-sanitized-<datetime>` before saving). Only when it cannot be read as JSON or its structure cannot be understood is it set aside as `config.json.corrupt-<datetime>` above. A UTF-8 BOM is tolerated. If saving after loading (migration, filling in IDs) fails, the settings are still returned, with a warning. `save` returns an error instead of overwriting a file with a newer `schema_version`. After a load failure with `Corrupt` or `NewerSchema`, the caller must not save and overwrite with the initial settings. The ban on multiple instances (11.1) is enforced on the src-tauri side. Every schedule field may be omitted, and when omitted takes its default (hourly minute 0, daily 12:00, weekly Monday 12:00).

### 11.13 Encryption

| Issue | Decision |
| --- | --- |
| Format | age format (`age` crate). `.age` is appended to the destination file name. One age file per source file, streamed in 64 KiB chunks (memory use does not depend on the file size). No optional `age` features are enabled (in particular not `plugin`, which runs external programs) |
| Key scheme | Each backup (project-name folder) has one age X25519 identity, generated when encryption is first set up (a manual action). Files are encrypted to its public recipient (`age1…`) only. Encrypting therefore needs no passphrase and no per-file key derivation (about 0.05 ms per small file, against 0.4 s per file with per-file passphrase encryption), and scheduled runs encrypt even when the passphrase is set to "enter every time" |
| Identity files | In the managed folder: `identity.age` = the identity in `age-keygen` format (`# created`, `# public key`, `AGE-SECRET-KEY-1…`), encrypted with the passphrase (age scrypt, work factor 2^20, about 1.6 s per setup or unlock on a current desktop CPU; nothing above 2^20 is accepted when unlocking, and it is rejected before scrypt runs). `identity.age.bak` = a second copy, used when `identity.age` is missing or damaged. `recipient.txt` = the public recipient, for visibility. Setup writes all three as temporary files first and then renames them in that order, never replacing. If key files already exist (an interrupted setup, another PC), setup unlocks and adopts them with the given passphrase; if they do not unlock, setup stops with an error asking the user to enter the right passphrase or remove the files by hand (they are never overwritten). Every successful unlock repairs the folder: a missing or damaged copy, or a copy that differs from the one that unlocked (for example wrapped with another passphrase after an interrupted change), is replaced by the working copy, and a missing `recipient.txt` is recreated. Size limits for these planted-able files: identity files 64 KiB, `recipient.txt` 1 KiB, age headers 64 KiB and 1024 lines |
| Pinning | The recipient is pinned in the local backup setting (`encryption_recipient`). Before encrypting, `recipient.txt` must exist and equal the pin, and an identity file must exist; otherwise nothing is encrypted and the run reports an error (files are never encrypted to an unpinned key). When unlocking (restore, passphrase change, export), the decrypted identity must match `recipient.txt` and the pin |
| What needs the passphrase | Setting up encryption, changing the passphrase (both identity copies are re-encrypted, each atomically; an interrupted change leaves one copy with each passphrase: either still unlocks, and the first one used makes both copies the same again). Changing the passphrase does not revoke copies of the identity made earlier with the old passphrase (exports, old copies of the destination); rotating the key is not in v1.0, checking the passphrase, and restore. Backup runs do not |
| Passphrase rule | At least 12 characters. No other strength or breach check (the app does not communicate) |
| Passphrase storage | Optional, for convenience when restoring: stored per setting in the OS keychain (Windows Credential Manager, Mac Keychain) (keyring ecosystem: `keyring-core` with the Windows and macOS native store crates only). Service `io.github.elephancube.gitignored-backup`, account = the setting's local `id`; on Windows with local persistence (not roamed with the profile) (it exists before the first run, unlike `backup_id`, and is local to the PC like the keychain). "Enter every time" can also be chosen; the app then asks only for the operations above, never for unattended triggers (`schedule`, `startup`, `watch`) |
| Recovery export | "Export the key" asks for the passphrase, fully unlocks each copy (`identity.age`, then `.bak`), and copies the first one that matches the pin to a place the user chooses (never replacing a file). It is still protected by the passphrase. With it and the passphrase, the backup can be decrypted even if the managed folder is lost |
| Decrypting without the app | `age -d -i identity.age -o x.env x.env.age` (the age CLI asks for the passphrase) |
| Loss | Without the passphrase, or with `identity.age`, `identity.age.bak` and every exported copy all lost, the encrypted files cannot be recovered. A confirmation is shown when turning encryption ON, with guidance to note the passphrase down and to export the key |
| Export (settings) | The passphrase and the identity are not exported. The pinned recipient is public and is exported with the setting |

### 11.14 Restore

- Choose the project-name folder at the destination (identified by `backup.json`). Backups from other PCs can also be chosen
- Restore destination: the original target folder (default) or another folder
- Files to restore: chosen in a tree (default: all). The point in time defaults to the latest, and per file, previous versions in `versions/` and moved-aside files in `deleted/` can also be chosen
- When the same file exists at the restore destination: follows the app setting (default "ask"). Files at the restore destination are never deleted
- Encrypted files are restored by entering the passphrase. The modified time is also restored
- The passphrase unlocks the backup's identity once (`identity.age`, falling back to `identity.age.bak`; about 1.6 s; the key must match the pin when the setting has one). A wrong passphrase is reported before any file is restored. Each file is then decrypted with the identity without further key derivation
- An encrypted file is decrypted to a temporary file next to the restore target and renamed only after the whole file has been authenticated. A truncated or modified file, or one encrypted to another key, leaves nothing at the restore target (that file becomes an error). The temporary file is created owner-only on Mac until the recorded permissions are applied

**Implementation notes**

- The destination is only read. A restore takes no lock and writes nothing there: the identity unlock does not repair the managed folder, and a missing or corrupt manifest is replaced by a listing of the destination kept in memory only (not saved). If a fresh lock shows a backup in progress, the restore goes on and the report warns
- Stored copies are opened without following links (`O_NOFOLLOW`; Windows `FILE_FLAG_OPEN_REPARSE_POINT`), every folder on the way inside the project folder must be a real folder, and the opened file must be the one checked (same size and modified time); otherwise that file is an error
- Without a manifest, sizes and modified times are the stored files' own, and an `x.age` is taken as the encrypted copy of `x` only when it starts with an age header. A record whose stored file no longer matches its `dest_size` / `dest_mtime_ns` (2-second tolerance; e.g. after an interrupted run) is "stale": its size, time and hash are not used (the stored file's time is restored and the identical check gives "unknown")
- History in the tree: a previous version is identified by its file name (`YYYYMMDD-HHMMSS[-N]<extension>`, so `….json` and `….age` of the same second are distinct) and a moved-aside copy by `<run folder>/<file name>`, where the run folder is `YYYY-MM-DD_HHMMSS` or `YYYY-MM-DD_HHMMSS-N` (11.7). Names below a run folder are taken literally. A version whose extension is `.age` is encrypted (if the source itself ends in `.age`, the age header decides); a moved-aside `x.age` is the encrypted copy of `x` when it starts with an age header. Links are never followed and temporary files are ignored
- When encryption was only inferred (no manifest record: a listing, a moved-aside copy, or a version of a source ending in `.age`), the passphrase is never required up front. If no passphrase is given, or decryption finds no matching key (not this backup's encryption), the stored file is restored as it is under its literal name (`x.age`), with a note in the report
- The name written at the restore destination is the original on-disk spelling (the stored name without `.age`). Names are never trusted as text alone. These make that file an error and nothing is written: an invalid path under the manifest rules (11.4); a component that is `.git` or the managed folder or an alias of one (compared case-insensitively after removing HFS-ignorable code points U+200C-U+200F, U+202A-U+202E, U+206A-U+206F, U+FEFF, an NTFS stream suffix `:…` and trailing dots and spaces; also Git's short-name form `git~N`); a name shaped like a temporary file; on Windows, a name unusable on Windows (11.8); an existing parent that is a link, a junction or not a folder; a folder or link at the target; two selections that differ only in case or Unicode normalization (the second). In addition every existing parent folder (at planning and again while writing, also right after creating one) and an existing target file are resolved to their real path (`canonicalize`: 8.3 short names, case, junctions), which must stay below the real restore folder, contain no `.git` or managed-folder component, and not be inside the backup's project folder. A restore folder inside the backup's project folder is refused
- Identical check when a file exists at the target: unencrypted copies by size and BLAKE3 of both; encrypted ones by the keyed hash when this PC has the local key, otherwise as identical when the size equals the recorded one and the modified time is within 2 seconds (contents are not decrypted for the comparison). Encrypted previous versions and moved-aside copies, and stale records, are "unknown". Identical files are skipped
- A file that differs (or may differ): "ask" lists it as a conflict to decide per file or for all (one left undecided is not touched); "overwrite" first renames the local file to `<stem>.before-restore-<YYYYMMDD-HHMMSS><extension>` next to it (local time; `-2`, `-3` after the stamp on a collision; the extension stays last so that a rule such as `*.pem` still ignores `key.before-restore-….pem`; a name without an extension such as `.env` becomes `.env.before-restore-…`), then renames the restored file in; "skip" leaves it
- Files left in the work tree: after the restore, every kept-aside file (and any temporary file that could not be removed) is checked against the ignore rules of the repository that holds it (a scan of the restore folder, 11.2); one that Git does not ignore is reported (`KeptFileNotIgnored`), and the UI shows it prominently with "do not commit this". When the rules cannot be read (outside every repository), every such file is reported. Restore paths are relative to the target folder, and a `.git` component is refused at any depth, including inside a nested repository
- "Restore everything after `git clone`": every current file at its latest point into the original target folder; identical files are skipped and other existing files become conflicts. Moved-aside files are not included
- The plan is never trusted on its own: it must belong to the opened backup (`backup_id`, project folder), and each item is derived again from the opened backup (stored copy, target name, encryption, size and time of the stored copy) and refused when it differs; the stored copy's path must be a valid stored name, or exactly `.gitignored-backup/versions/…` / `.gitignored-backup/deleted/…` for history
- Writing: temporary file `.<name>.<UUID>.restore.gbtmp` next to the target, fsync, modified time (the manifest's source time for the current copy; the stored copy's for previous versions, moved-aside copies and stale records), the read-only attribute on Windows and the permission bits on Mac taken from the stored copy, then a rename that never replaces. On Mac the bits are limited by the umask, and a file that matches the secret patterns (11.16) or was encrypted gets at most `0600`. Missing parent folders are created one level at a time; those created for a file that then fails are removed again if empty. Right before the rename the target is checked again; if it changed since the plan, that file is an error and nothing is overwritten. A stored copy whose size or modified time differs from the plan is an error. Leftover temporary files of an earlier, interrupted restore (exactly the `.restore.gbtmp` pattern, regular files only) are removed from the folders a restore writes to
- The passphrase is needed only when a file whose encryption is known is actually to be written, and the identity is unlocked before any file is written; no passphrase, a wrong one, or a key that does not match the pin fails the restore with nothing written. A copy of the identity that unlocks to a key other than the pin / `recipient.txt` does not stop the other copy from being tried. An identity unlocked earlier can be reused (checked against the pin and `recipient.txt`)
- Status as in 11.9: success; partial failure (some files failed); failed (passphrase, key mismatch, destination unreachable, `backup_id` changed, plan not of this backup, restore folder missing); cancelled. When the destination becomes unreachable midway, the restore stops as failed and the remaining files are not attempted (files already restored stay). On cancel, the temporary file in progress is deleted

### 11.15 Settings export / import

- Format: `{"kind":"gitignored-backup-settings","schema_version":1,...}`
- Paths under the home folder are also exported in a form starting with `~/`, and on import they are applied to that PC's home folder
- In imported settings, those whose path does not exist are marked "Needs review" and disabled. If a name collides, "(2)" is appended
- `backup_id` is carried over. The first time it runs on the importing PC, "Take over on this PC" from 11.3 is confirmed
- Implementation notes: only backup settings are exported (not app settings, `owner_id`, or the settings' local IDs; the passphrase does not exist in settings in the first place). The `~/` form is written as `target_folder_home` / `dest_root_home` next to the absolute path, and on import the `~/` form takes priority. An export without destinations leaves the destination empty, so on import it is "Needs review" and disabled. Imported settings have `first_run_done` reset to false. Imported settings go through the same validation as when saving (value ranges, exclusion patterns, overlap of destination and target folder, duplicate destinations), and any error makes them "Needs review" and disabled. They are also "Needs review" and disabled in these cases: the path does not exist, the path contains `..` (such as `~/../..`), `backup_id` is the same as an existing setting on this PC (re-importing something exported from the same PC), or the file side has `needs_review: true`. Input is limited to 1 MiB and settings to 1000 entries. The existence check of a network path (UNC) is cut off after 2 seconds and treated as nonexistent.
The overlap between destination and target folder is judged by the actual entity, not the path spelling (Windows: volume and file ID; Mac: device and inode). Junctions, symbolic links, `subst` drives, 8.3 short names, and UNC paths to the PC itself such as `\\localhost\C$\...` are treated as the same location. The check is made not only for `destination` but also for `destination/project-name`, and between settings it is an error when project folders nest, when a target folder is inside another setting's project folder, or when a project folder is inside another setting's target folder. When one side cannot be resolved to an entity and the spelling types differ (UNC vs. drive letter), a "cannot determine whether they overlap" warning is shown. Drive-relative paths such as `C:folder` cannot be used. On Windows, trailing dots and spaces of path components are ignored; on Mac, Unicode is NFC-normalized and then compared case-insensitively. When duplicating a setting, `-2`, `-3` is appended to the project name so that the destination and project name do not overlap.

### 11.16 Secret detection and cloud detection

**Patterns regarded as secrets**: `.env`, `.env.*` (except `.env.example` `.env.sample` `.env.template`), `*.pem`, `*.key`, `*.p12`, `*.pfx`, `id_rsa`, `id_ecdsa`, `id_ed25519`, `*.keystore`, `*.jks`, `credentials.json`, `service-account*.json`, `.npmrc`, `.pypirc`, `.netrc`, `*.tfvars`, `*.tfstate`. More can be added in settings. The patterns are matched against the path relative to the target folder, like the backup exclusions.

**Locations regarded as cloud sync folders**:

| Service | Detection |
| --- | --- |
| Google Drive | Mac: `~/Library/CloudStorage/GoogleDrive-*`. Windows: a drive whose volume name is "Google Drive" |
| Dropbox | The path written in Dropbox's `info.json` (Windows: `%LOCALAPPDATA%\Dropbox\`, Mac: `~/.dropbox/`) |
| OneDrive | Windows: the environment variables `OneDrive` and `OneDriveCommercial`. Mac: `~/Library/CloudStorage/OneDrive-*` |
| iCloud Drive | Mac: `~/Library/Mobile Documents/`. Windows: `%USERPROFILE%\iCloudDrive` |
| Other | Everything under `~/Library/CloudStorage/` is regarded as cloud |

- Implementation note (`core::cloud`): the destination is resolved to its real path first; folders are compared component by component, case-insensitively. On Windows `%APPDATA%\Dropbox\info.json` and the `OneDriveConsumer` variable are also read. The home folder and the folders named by the variables and `info.json` are resolved the same way. As heuristics (a false match only shows a warning), the legacy default folders `~/Dropbox`, `~/OneDrive`, and Google Drive's mirror folders `~/My Drive` and `~/Google Drive` also count. A network path (UNC) is never resolved and its volume is never queried, so an unreachable server cannot block the check. The result is only a warning: the preview and the review prompt show it next to the secret warnings ("stored in the cloud in plain text" for secrets that are not encrypted); it never changes what a run does

### 11.17 UI and residency

- Closing the window does not quit the app; it stays in the tray (menu bar). Quit from the tray menu. On Windows, the user is told so only the first time the window is closed
- On Mac, the Dock icon is shown only while a window is open
- The design is calm and matches the OS's standard look, with light and dark following the OS setting. No dedicated mockups are made; it is decided while implementing
- Implementation note: a closed window is destroyed (less memory while resident) and created again by "Open". Started by "Launch at login", the app opens no window, only the tray icon. Runs are executed one at a time by a single worker in the app (manual jobs, then scheduled runs, then change-watching runs). A confirmation prompt answers "Cancel" when the window is closed, the app quits, the cancel button is pressed, or nobody answers for 30 minutes. Quitting cancels the current run and waits for it up to 15 seconds before exiting. The webview may show only the app itself (navigation elsewhere and new windows are refused). The UI layer never blocks the background threads: UI updates are posted to the main thread, and no internal lock is held while doing so. Wake detection by tick gaps (11.11) uses a separate ticker that keeps ticking during a run, so a long run is not taken for a sleep. The same skip notification (same setting, same reason) is shown at most once an hour, and so is the same failure of a run that was not started by hand (for example a target folder with no repository on every schedule); every run is still logged. Runtime warnings (for example, no OS keychain available for a passphrase that should be stored) are shown in the app. Closing the window also forgets restore sessions (an unlocked key) and previews

### 11.18 Performance targets

- Up to 100,000 files in the target folder (of which 10,000 are ignored files) are assumed
- Goals: scanning within 10 seconds on an SSD and memory within 300 MB
- Scanning is parallel (the `ignore` crate's parallel walker); copying is done one item at a time, in order

### 11.19 Verifying that the app does not communicate

- No HTTP, updater, or shell permissions are granted in the Tauri capabilities. There is also no operation that opens external URLs (links to the README are only displayed)
- CSP forbids connections to the outside
- `cargo deny` runs in CI and fails if an HTTP client (`reqwest`, `hyper`, `ureq`, etc.) enters the dependencies

### 11.20 Run sequence

How the orchestrator (`crates/core/src/runner`) runs one backup setting. Each step stops the run safely; the lock and the in-process run slot are released on every path, including crashes inside the run.

1. **Pre-checks** (the destination is not touched): disabled or "needs review" -> skipped `disabled`; another run in progress in the app -> skipped `previous_run_active` (runs are sequential, ch.5); paused and not manual -> skipped `paused`; not manual and the first run has not succeeded -> skipped `first_run_required`. A manual run is not affected by "Pause". Backups never need the passphrase
2. **Connection check** (11.3); the result decides as in the table below. On the first run, when nothing is at the project folder, the user confirms, the check is done again (it must still be "nothing there"), and `backup.json` is created; right before it is written, the project folder is checked once more and anything other than an empty management folder (files arriving through a sync client meanwhile, a `lock`, a `manifest.json`) is never adopted: the folders just created are removed if empty and the run fails with another name proposed. The `backup_id` is stored in the setting at once (11.10); if the app cannot store it, the run stops before copying (`setting_not_saved`; the identity stays)
3. **Lock**. Held by someone else or being taken over -> skipped `lock_busy`. Then the connection check is **redone under the lock**; anything other than "OK, same `backup_id`" stops the run as the table says (the result is flagged "destination changed"). Then the destination log is opened, leftover temporary files are removed, case sensitivity is probed and the free space is read
4. **Manifest**: loaded. Missing on a run after the first success, or unreadable as a manifest (broken JSON, unknown format, another `backup_id`, invalid entries) -> rebuilt from the destination (no deletion in that run, 11.4). A read I/O error -> failed. Missing before the first success -> none (first run). Then, when encryption is on (11.13), still under the lock: with no recipient pinned in the setting yet, a manual run asks the user to set encryption up (the answer carries the passphrase), sets up or adopts the backup's identity, and pins its recipient in the setting (if the app cannot store it, the run stops; nothing is encrypted to an unpinned key); a non-manual run fails `encryption_not_set_up` (notified). With a pin, `recipient.txt` and an identity file must be there and match it, otherwise the run fails `encryption_key_mismatch` (notified) and nothing is encrypted; a pinned setting is never set up again by a run. The local hash key (11.5) is loaded or created and used for the keyed hashes
5. **Scan and plan**. A manual run shows the plan and waits for confirmation when it is the first run, when deletions exceed the threshold, when new secret-looking files were found, or when a Sync run would move files to `deleted/`. Cancel -> cancelled; only the logs are written. Other triggers never ask: over the threshold the plan is aborted (11.6, 11.9). A source folder that cannot be scanned -> failed. A target folder with no Git repository -> failed (`no_repositories`, notified; nothing is copied or deleted). Repositories whose deletions are held are listed in the review prompt
6. **Copy** (the copier), with cancellation and progress; one log line per action is written as it happens
7. **After a completed run** (Success or Partial failure): a rebuilt manifest is marked trusted and saved, only while the lock is still ours (11.4); `first_run_done` is set after the first success
8. **Daily aggregates** (one writer at a time), **log retention** (local, and this PC's destination logs), **lock release**

| Connection check | Manual | Schedule / startup / watch |
| --- | --- | --- |
| Destination folder missing, cannot be read | Skipped `destination_unreachable` (local log, aggregates, notified) | Same |
| First run, nothing there | Confirm, create `backup.json`, run | Not reached (`first_run_required`) |
| First run, name used by another backup / other files there | Failed; another name is proposed | Not reached |
| OK | Run | Run |
| Owned by another PC | Failed (restore only; "Take over on this PC" is offered) | Failed |
| `backup.json` missing | Failed ("Start as a new backup" is offered, also in place) | Failed |
| `backup_id` mismatch, `backup.json` corrupted | Failed ("Start as a new backup" under another name is offered) | Failed |
| Project name not usable | Failed | Failed |

- A run that stops before the identity is confirmed under the lock writes its log locally only. After that the log also goes to the destination. Failed runs record the reason in `run_end` (`reason`, `detail`, and `fatal` with the same kind)
- "Take over on this PC": confirm, acquire the lock, redo the check (it must still be "owned by another PC" with the same `backup_id`), rewrite `owner_id` / `owner_host`. The setting is unchanged; an imported setting's first run is still manual
- "Start as a new backup": under a new project name, which must be free; or in place, only while `backup.json` is missing (the folder's files are kept; the next run keeps any file it overwrites in `versions/` and rebuilds the old manifest). The destination is checked again after the user confirms. It sets the new `backup_id` and resets `first_run_done`, so the next run is manual with a preview; the change is returned to the app, which stores it before that run. It is never done automatically
- "Clean up files no longer in scope" (Overwrite mode): runs steps 1-4 as a manual run, lists the candidates with the same no-deletion conditions as Sync mode (11.6), asks for confirmation, and moves the confirmed files to `deleted/` with the copier. It is refused without a log before the first successful backup and in Sync mode. With nothing to move it is logged but not counted. In the daily aggregates a cleanup adds its moved-aside files and the new totals, but never changes the last result, the run count or the last success (only backups count for "no success for a long time")
- "Run all" runs the enabled settings one after another in list order; a cancel stops the current run and starts no further one
- The cancel flag belongs to the app: the run reads it before each confirmation, after the scan and during the copy, and never resets it; the app resets it before starting a new run. A confirmation prompt must always be answered (closing the window or quitting answers "Cancel"); while it is open the lock is held but not refreshed, and if another PC takes it over as stale, the copy fails at its first lock check without writing
- Settings changes made by a run (`backup_id`, `first_run_done`, a new project name) are handed to the app as a patch of those fields, tagged with the destination and project name the run used. The app applies it to its current settings and saves. The run never writes `config.json` itself, so an edit made in the UI during the run is not lost, and a patch whose setting now points elsewhere is not applied
- Notification: with "failures only", Partial failure, Failed, stopped by the deletion threshold, and skipped because the destination cannot be reached (encryption not set up or not matching the pin are failures, so they are notified too). With "all", additionally everything else except silent outcomes (`disabled`, `previous_run_active`, `first_run_required`, refused cleanups) and the user's own cancel (including a cancelled encryption setup); "all" always includes everything "failures only" shows
