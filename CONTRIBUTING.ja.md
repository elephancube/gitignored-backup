# コントリビューションガイド

[English](CONTRIBUTING.md) | 日本語

gitignored-backup に関心をお寄せいただきありがとうございます。バグ報告、アイデア、プルリクエストを歓迎します。セキュリティ上の問題は、公開の Issue ではなく [SECURITY.ja.md](SECURITY.ja.md) の手順で報告してください。

## 開発環境

必要なもの: [Rust](https://www.rust-lang.org/tools/install)（stable）、Node.js、[pnpm](https://pnpm.io)、[cargo-deny](https://github.com/EmbarkStudios/cargo-deny)（`cargo install cargo-deny --locked`）、お使いの OS 用の [Tauri の前提条件](https://tauri.app/start/prerequisites/)。

```sh
pnpm install
pnpm tauri dev
```

## コマンド

| コマンド | 用途 |
| --- | --- |
| `pnpm install` | 依存関係のインストール |
| `pnpm tauri dev` | 開発用に起動 |
| `pnpm check` | フロントエンドの型チェック |
| `pnpm test` | フロントエンドのテスト |
| `pnpm build` | フロントエンドのビルド |
| `cargo test --workspace` | Rust のテスト |
| `cargo clippy --workspace --all-targets -- -D warnings` | Lint |
| `cargo fmt --all` | フォーマット |
| `cargo deny check` | 依存のライセンス、禁止クレート、脆弱性の検査 |
| `pnpm tauri build` | インストーラーのビルド |

## コードの構成

- `crates/core`: 主要なロジック（ライブラリ `gitignored_backup_core`）。Tauri に依存してはいけません。一時フォルダでテストできる純粋な Rust に保ちます。
- `src-tauri`: Tauri アプリ。ウィンドウや OS との連携など、Tauri 固有のコードだけを置きます。
- `src/`: フロントエンド（Svelte 5 + TypeScript + Vite）。
- `docs/`: 仕様書（正本は [spec.md](docs/spec.md)、日本語訳は [spec.ja.md](docs/spec.ja.md)）。

## プルリクエストのルール

- CI が通ること（フォーマット、clippy、Windows と macOS でのテスト、`cargo deny`、バージョンの一致チェック）。
- 動作を変える前に、仕様書の該当箇所（特に第11章）を確認してください。仕様を変えるときは、同じ PR で `docs/spec.md` と `docs/spec.ja.md` の**両方**を更新します。内容が食い違う場合は英語版が優先です。
- 公開ドキュメントは英語を先に書き、日本語版（`*.ja.md`）を同じ PR で同期します。コードのコメント、コミットメッセージ、PR の説明は英語です。
- **ネットワーク関連の依存を加えないこと。** HTTP 関連のクレートを追加せず、Tauri の http、updater、shell、opener プラグインも使いません。依存を追加するときは、通信機能を持たないことを確認してください。`cargo deny` が検査します。
- 安全に関わるコードにはテストを付けてください。特に、同期モードの削除の安全性（元が存在しない・空・無視ファイルが0件のときは何も削除しない）、パスの扱い、暗号化です。テストには一時フォルダとダミーデータだけを使い、本物の秘密情報は使いません。
- 設計の原則を守ってください。プランナーがすべてを決めてからコピーを実行し、コピー側は判断しません。コピーは一時ファイルに書いてから名前を変更します。保存先のメタデータは `.gitignored-backup/` の下に置きます。
- `.env`、実際のユーザーデータ、ローカル専用のドキュメントは絶対にコミットしないでください。
- リリースでは、`Cargo.toml`、`package.json`、`src-tauri/tauri.conf.json` のバージョンを一致させ、[CHANGELOG.md](CHANGELOG.md) と [CHANGELOG.ja.md](CHANGELOG.ja.md) に項目を追加します。

## ライセンス

コントリビューションは、[MIT ライセンス](LICENSE) のもとで提供されるものとします。
