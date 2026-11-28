Back up files excluded by .gitignore (.env, local configs, assets) to Google Drive, Dropbox, or a NAS, keeping the folder structure. Offline desktop app for Windows and macOS.

English | [日本語](README.ja.md)

Website: <https://elephancube.github.io/gitignored-backup/>

# gitignored-backup

Git does not track files matched by `.gitignore`, such as `.env` files, local configs and asset data. They are easy to lose in a PC failure or a replacement, and they are not in the repository when you `git clone` on a new machine. gitignored-backup finds exactly those files (the "ignored files") and copies them, with their folder structure, to a folder you choose: a Google Drive or Dropbox sync folder, a NAS, or an external disk.

The app talks to no server. Getting the files to the cloud is left to your sync app (Google Drive, Dropbox, and so on).

> The name means "backup of gitignored things". It does not back up the `.gitignore` file itself.

## Screenshots

**Dashboard**: the state of every setting and the daily changes.

![Dashboard](docs/images/dashboard.en.png)

**Backup settings**: target, destination, mode and schedule of each setting.

![Backup settings](docs/images/settings.en.png)

**Preview**: the repositories found in the target folder and what a run would back up, before anything is written.

![Preview](docs/images/preview.en.png)

**History**: every run with its changes and the number of secret-looking files.

![History](docs/images/history.en.png)

**Restore**: pick files and restore points, back to the original folder or another one.

![Restore](docs/images/restore.en.png)

The screenshots show dummy data.

## Features

- **Reads `.gitignore` properly**: nested `.gitignore` files, negation (`!`), `.git/info/exclude` and the global ignore file. Several backup settings can be registered, each with its own target, destination, mode and schedule.
- **One repository or a whole folder of them**: the target folder can be a single Git repository or a folder such as `~/dev` (`C:\dev`). Every repository inside it is found, at any depth and also nested inside other repositories, and backed up with its own rules in that one setting. Files outside the repositories are not backed up.
- **Two backup modes**
  - *Overwrite only* (default): new and changed files are copied; files deleted at the source are kept.
  - *Sync*: also mirrors deletions, but never deletes for real. Files that disappeared at the source are moved aside to `deleted/<date>/`. Nothing is deleted when the target is missing or empty, and a run stops and asks for confirmation when more than 30% would be moved aside.
- **Versions**: the previous copy of an overwritten file is kept in `versions/` (5 generations by default), so a mistaken change to `.env` can be undone.
- **Schedules and file watching**: runs from the system tray / menu bar on manual, hourly, daily, weekly or at-launch schedules, with "launch at login". Optional file watching backs up a few minutes after a file is saved. A run missed during sleep is made up afterwards.
- **Optional encryption**: files can be encrypted in the [age](https://age-encryption.org) format (only secret-looking files, or all files). Backup runs never need the passphrase, so scheduled runs keep working.
- **Restore**: back to the original folder or another one, at the latest point or from a previous version or a moved-aside file. "Restore everything after `git clone`" brings back all missing files in one go. Nothing at the restore destination is deleted; an overwritten file is kept next to it.
- **Safeguards**: backup exclusions (presets, custom patterns, size limit), secret detection with a suggestion to turn on encryption, a free-space check, warnings for settings that have not succeeded for a while, and logs both on the destination and on the PC.
- **Dashboard** with the state of every setting, plus settings export / import.
- **English and Japanese** UI (follows the OS language by default).

The full specification is in [docs/spec.md](docs/spec.md) (Japanese: [docs/spec.ja.md](docs/spec.ja.md)).

## Install

Download the installer for your OS from [GitHub Releases](https://github.com/elephancube/gitignored-backup/releases):

- Windows: the `.msi` or the `-setup.exe` installer
- macOS: the `.dmg`

Each release lists SHA-256 checksums. To verify a download, compare the output of `Get-FileHash <file>` (Windows PowerShell) or `shasum -a 256 <file>` (macOS) with the checksums.

Updates are manual: download the new version from Releases. The app never checks for updates.

### Opening unsigned builds

v1.0 is not code-signed or notarized (planned for v1.1), so your OS warns you the first time you open it. This is expected.

**macOS (Gatekeeper)**

1. Move the app to `Applications` and open it once. macOS refuses to open it.
2. Open **System Settings > Privacy & Security**, scroll to the Security section, and click **Open Anyway** for gitignored-backup. Confirm with your password. (On older macOS versions you can instead right-click the app and choose **Open**.)
3. Advanced: remove the quarantine flag from a terminal.

   ```sh
   xattr -dr com.apple.quarantine /Applications/gitignored-backup.app
   ```

**Windows (SmartScreen)**

When "Windows protected your PC" appears, click **More info**, then **Run anyway**.

## No network access

gitignored-backup makes no network connections: no telemetry, no update checks, no calls to external APIs. This is by design, because the app handles files such as `.env`. You do not have to take our word for it.

**What the project enforces**

- The app has no HTTP client. [`deny.toml`](deny.toml) bans `reqwest`, `hyper`, `ureq`, `isahc`, `curl`, `surf`, `attohttpc`, `h2` and WebSocket crates, and `cargo deny check` runs in CI, so adding one fails the build.
- The Tauri `http`, `updater`, `shell` and `opener` plugins are not used. The window's capability ([`src-tauri/capabilities/default.json`](src-tauri/capabilities/default.json)) only allows listening to the app's own events.
- The content security policy in [`src-tauri/tauri.conf.json`](src-tauri/tauri.conf.json) allows no external connections (`connect-src` is limited to the local IPC), and the window can show only the app itself.

**Verify it yourself on a running app**

- Windows: in Windows Defender Firewall with Advanced Security, add an outbound block rule for the installed program and confirm that everything still works. Or open Resource Monitor (`resmon`), go to the Network tab, and check that `gitignored-backup.exe` has no entries under Network Activity and TCP Connections while you run a backup.
- macOS: use Little Snitch or LuLu and confirm that no connection is ever attempted by the app, or run `nettop -p <pid>` and `lsof -i -a -p <pid>` in a terminal (find the pid with `pgrep gitignored-backup`); both should show no sockets.
- From source: run `cargo deny check`, and read the CSP and the capabilities above.

The webview (WebView2 on Windows, WKWebView on macOS) is part of the OS and is used only to display the app's own pages.

## Supported OS

Only OS versions that still receive security updates from their vendor:

- Windows 11 (versions within Microsoft's servicing period; Windows 10 is not supported)
- macOS versions that receive security updates from Apple (roughly the latest and the previous two generations)

Intel Macs are supported only while an Intel-capable macOS version (currently macOS 26 and 15) still receives Apple security updates. The universal dmg runs on both Apple Silicon and Intel Macs.

A version whose vendor support has ended is dropped in the next release.

**macOS testing status:** the macOS build is built and its automated tests pass in CI, but it has had little testing on real Macs. If you run into a problem, please report it in [GitHub Issues](https://github.com/elephancube/gitignored-backup/issues).

## Where backups go

For a target folder named `myapp`, the destination looks like this:

```
destination/
  └ myapp/
       ├ .env                       <- backed-up files, same structure as the source
       ├ config/local.json
       └ .gitignored-backup/        <- managed by the app
            ├ backup.json           identity of this backup
            ├ manifest.json         what was backed up and how
            ├ lock                  present while a run is in progress
            ├ versions/             previous copies before overwriting
            ├ deleted/              files moved aside in Sync mode (one folder per run)
            ├ logs/                 run logs (text and JSON Lines)
            └ identity.age, identity.age.bak, recipient.txt   (only with encryption)
```

When the target folder holds several repositories, each keeps its place below the project folder (for example `myapp/web/.env` and `myapp/tools/cli/config/local.json`).

Backed-up files are ordinary files, so you can open them without the app.

## Restoring encrypted files with the `age` CLI

Encrypted files have `.age` appended to their names. The app can restore them, but you can also decrypt them with the standard [`age`](https://github.com/FiloSottile/age) tool and the backup's `identity.age`:

```sh
age -d -i identity.age -o x.env x.env.age
```

`age` asks for the passphrase of `identity.age`.

> **Warning:** if you lose the passphrase, or lose `identity.age`, `identity.age.bak` and every exported copy of the key, the encrypted files cannot be recovered by anyone, including us. Write the passphrase down, and use "Export the key" to keep a copy somewhere else.

## How it differs from `backup-gitignored`

[`backup-gitignored`](https://github.com/doomsower/backup-gitignored) is a small one-shot command-line tool (run with `npx`) that zips your ignored files. gitignored-backup is a resident GUI app: it stays in the tray, backs up on schedules or when files change, has a Sync mode with safe deletion, versions, optional encryption and restore, and shows the state of all your projects in one dashboard. If a one-off zip is all you need, a one-shot CLI is simpler.

## Building from source

Requirements: [Rust](https://www.rust-lang.org/tools/install) (stable), Node.js, [pnpm](https://pnpm.io), and the [Tauri prerequisites](https://tauri.app/start/prerequisites/) for your OS (WebView2 on Windows, Xcode command line tools on macOS).

```sh
pnpm install
pnpm tauri dev      # run in development
pnpm tauri build    # build the installers into src-tauri/target/release/bundle/
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the checks to run before a pull request.

## Security

To report a vulnerability, see [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE)
