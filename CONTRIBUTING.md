# Contributing

English | [日本語](CONTRIBUTING.ja.md)

Thank you for your interest in gitignored-backup. Bug reports, ideas and pull requests are welcome. For a security problem, please follow [SECURITY.md](SECURITY.md) instead of opening a public issue.

## Development setup

Requirements: [Rust](https://www.rust-lang.org/tools/install) (stable), Node.js, [pnpm](https://pnpm.io), [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) (`cargo install cargo-deny --locked`), and the [Tauri prerequisites](https://tauri.app/start/prerequisites/) for your OS.

```sh
pnpm install
pnpm tauri dev
```

## Commands

| Command | Purpose |
| --- | --- |
| `pnpm install` | Install dependencies |
| `pnpm tauri dev` | Run in development |
| `pnpm check` | Frontend type check |
| `pnpm test` | Frontend tests |
| `pnpm build` | Build the frontend |
| `cargo test --workspace` | Rust tests |
| `cargo clippy --workspace --all-targets -- -D warnings` | Lint |
| `cargo fmt --all` | Format |
| `cargo deny check` | Dependency licenses, banned crates and vulnerabilities |
| `pnpm tauri build` | Build the installers |

## Code layout

- `crates/core`: the main logic (library `gitignored_backup_core`). It must not depend on Tauri. Keep it pure Rust that can be tested in a temporary folder.
- `src-tauri`: the Tauri app. Only Tauri-specific code, such as windows and OS interaction.
- `src/`: the frontend (Svelte 5 + TypeScript + Vite).
- `docs/`: the specification ([spec.md](docs/spec.md) is canonical; [spec.ja.md](docs/spec.ja.md) is its translation).

## Pull request rules

- CI must pass (formatting, clippy, tests on Windows and macOS, `cargo deny`, the version check).
- Check the relevant section of the spec (especially chapter 11) before changing behavior. If you change the spec, update **both** `docs/spec.md` and `docs/spec.ja.md` in the same PR. The English version wins when they differ.
- Public docs are English-first, each with a Japanese counterpart named `*.ja.md`, kept in sync in the same PR. Code comments, commit messages and PR descriptions are in English.
- **No network dependencies.** Do not add HTTP-related crates, and do not use the Tauri http, updater, shell or opener plugins. When adding a dependency, check that it has no networking capability. `cargo deny` enforces this.
- Add tests for safety-critical code, in particular deletion safety in Sync mode (nothing is deleted when the source is missing, empty, or has zero ignored files), path handling, and encryption. Tests use only temporary folders and dummy data; never use real secrets.
- Keep the design principles: the planner decides everything, then the copier runs and decides nothing; write copies to a temporary file and then rename; keep destination metadata under `.gitignored-backup/`.
- Never commit `.env` files, real user data, or local-only documents.
- Releases keep the versions in `Cargo.toml`, `package.json` and `src-tauri/tauri.conf.json` identical, and add an entry to [CHANGELOG.md](CHANGELOG.md) and [CHANGELOG.ja.md](CHANGELOG.ja.md).

## License

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
