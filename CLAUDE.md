# CLAUDE.md

gitignored-backup is an offline desktop app (Tauri 2 + Rust + Svelte 5) that backs up the files excluded by .gitignore.

## Spec

- `docs/spec.md` (English) is the canonical specification. `docs/spec.ja.md` is its Japanese translation; when they differ, the English version wins. Change the spec via pull request and update both files in the same PR.
- Implementation decisions are in chapter 11 of the spec. Check the relevant section before implementing.

## Language

- App UI, notifications and text logs match the OS language by default (`auto`: Japanese on a Japanese OS, otherwise English); English or Japanese can be pinned in settings.
- Public docs are English-first. Each has a Japanese counterpart named `*.ja.md` (e.g. `README.md` / `README.ja.md`, `docs/spec.md` / `docs/spec.ja.md`), kept in sync in the same PR.
- Code comments, commit messages and PR descriptions are in English.
- JSON keys and identifiers are in English.

## Layout

- `crates/core`: the main logic (library `gitignored_backup_core`). Must not depend on Tauri. Keep it pure Rust that can be tested in a temporary folder.
- `src-tauri`: the Tauri app. Holds only Tauri-specific code, such as windows and OS interaction.
- `src/`: the frontend (Svelte 5 + TypeScript + Vite, package management with pnpm).

## Principles

- No network communication at all. Do not add HTTP-related crates. Do not use the Tauri http, updater, shell or opener plugins. When adding a new dependency, check that it has no networking capability. This is enforced by `cargo deny`.
- The planner decides everything to be done, then the copier runs. The copier makes no decisions.
- Deletion safety in Sync mode is the top testing priority. When the source does not exist, is empty, or has zero excluded files, delete nothing.
- Write copies to a temporary file, then rename.
- Put destination metadata under `.gitignored-backup/`.
- Tests use only temporary folders and dummy data. Never use real secrets.

## Commands

- `pnpm install`: install dependencies
- `pnpm tauri dev`: run in development
- `pnpm check`: frontend type check
- `cargo test --workspace`: tests
- `cargo clippy --workspace --all-targets -- -D warnings`: lint
- `cargo fmt --all`: format
- `cargo deny check`: check dependency licenses, banned crates and vulnerabilities

## Supported OS

Only versions still supported by the OS vendor are targeted (Windows 11, macOS; details in chapter 2 of the spec).

## Never commit

`doc_local/`, `.env` and real user data must never be committed.
