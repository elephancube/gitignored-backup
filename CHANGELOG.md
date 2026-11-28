# Changelog

English | [日本語](CHANGELOG.ja.md)

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.0.1] - 2026-11-28

### Changed

- New app icon: a folder with a download arrow on a blue tile, matching the website.

## [1.0.0] - 2026-11-28

First release. v1.0 is distributed through GitHub Releases only and is not code-signed or notarized.

### Added

- Backup of the files ignored by Git, keeping the folder structure: nested `.gitignore` files, negation patterns, `.git/info/exclude` and the global ignore file.
- Multiple backup settings, each with its own target folder, destination, mode, schedule and exclusions.
- The target folder can be a single repository or any folder holding repositories (for example `~/dev`): every Git repository inside it, also nested ones, is found and backed up with its own rules in one setting. In Sync mode the files of a repository that vanished, has no `.gitignore` or no ignored files, or had scan warnings are kept; a target with no repository fails the run and deletes nothing. A repository that is no longer found can be forgotten from the preview so that its backed-up files follow the normal rules again.
- For a target that is a repository holding nested repositories (submodules, clones inside it), the ignored files of the nested repositories are now backed up too, each with its own rules; before, nested repositories were skipped.
- Two backup modes: Overwrite only (default) and Sync. Sync never deletes for real: files gone from the source are moved aside to `deleted/`, nothing is moved when the target is missing or empty, and a run that would move aside more than 30% asks for confirmation.
- Previous versions of overwritten files kept in `versions/` (5 generations by default).
- Change detection by modified time and size, or by hash.
- Backup exclusions: presets, custom patterns and a size limit; secret detection with a suggestion to turn on encryption.
- Schedules (manual, hourly, daily, weekly, at launch), launch at login, optional file watching, and catch-up of runs missed during sleep.
- Optional encryption of files in the age format, with an exportable key, a passphrase that can be kept in the OS keychain, and decryption with the age CLI.
- Restore to the original or another folder, from the latest state, a previous version or a moved-aside file, including restoring everything after `git clone`.
- Dashboard, tray / menu bar residency, notifications, a destination free-space check, and warnings for settings that have not succeeded for a while.
- Text and JSON Lines logs on the destination and on the PC, with retention.
- Settings export / import.
- English and Japanese UI (matches the OS language by default).
- No network access: no HTTP client, no updater, a restrictive content security policy and capabilities, and `cargo deny` in CI.
- Windows 11 and macOS builds (unsigned) published as GitHub Releases.

### Known limitations

- The macOS build is built and its automated tests pass in CI, but it has had little testing on real Macs. Please report issues via GitHub Issues.
