.gitignore で除外されたファイル（.env、ローカル設定、アセットなど）を、フォルダ構成を保ったまま Google Drive・Dropbox・NAS にバックアップする、Windows / macOS 向けのオフラインデスクトップアプリです。

[English](README.md) | 日本語

Web サイト: <https://elephancube.github.io/gitignored-backup/ja/>

# gitignored-backup

Git は `.gitignore` に一致するファイル（`.env`、ローカル設定、アセットデータなど）を管理しません。そのため PC の故障や買い替えで失いやすく、新しい PC で `git clone` しても手元に戻ってきません。gitignored-backup は、まさにそうした「Git で無視されているファイル（.gitignore の対象）」（以下「無視ファイル」）だけを見つけ、フォルダ構成を保ったまま、指定したフォルダ（Google Drive や Dropbox の同期フォルダ、NAS、外付けディスクなど）へコピーします。

アプリ自体はどのサーバーとも通信しません。クラウドへの転送は、Google Drive や Dropbox などの同期アプリに任せます。

> 名前は「gitignored なものの backup」という意味です。`.gitignore` ファイル自体をバックアップするアプリではありません。

## スクリーンショット

**ダッシュボード**: すべての設定の状態と、日ごとの変化。

![ダッシュボード](docs/images/dashboard.ja.png)

**バックアップ設定**: 設定ごとの対象・保存先・モード・スケジュール。

![バックアップ設定](docs/images/settings.ja.png)

**プレビュー**: 対象フォルダで見つかったリポジトリと、実行したときにバックアップする内容を、何も書き込まずに確認できます。

![プレビュー](docs/images/preview.ja.png)

**履歴**: 実行ごとの変更と、秘密情報らしいファイルの数。

![履歴](docs/images/history.ja.png)

**復元**: ファイルと戻す時点を選び、元のフォルダまたは別のフォルダに戻します。

![復元](docs/images/restore.ja.png)

画面の内容はダミーデータです。

## 主な機能

- **`.gitignore` を正しく解釈**: サブフォルダの `.gitignore`、否定パターン（`!`）、`.git/info/exclude`、グローバルの ignore ファイルに対応します。バックアップ設定は複数登録でき、対象・保存先・モード・スケジュールを個別に決められます。
- **1つのリポジトリでも、リポジトリをまとめたフォルダでも**: 対象フォルダには1つの Git リポジトリも、`~/dev`（`C:\dev`）のようなフォルダも指定できます。その中のリポジトリを、どの深さにあっても、ほかのリポジトリの中に入れ子になっていても見つけ、それぞれの規則で1つの設定にまとめてバックアップします。リポジトリの外にあるファイルはバックアップしません。
- **2つのバックアップモード**
  - *上書きのみ*（既定）: 新規・更新ファイルをコピーします。元で削除されたファイルは保存先に残します。
  - *同期*: 削除も反映しますが、本当には消しません。元から無くなったファイルは `deleted/<日時>/` に退避します。対象が見つからない・空の場合は何も削除せず、退避が全体の 30% を超えるときは実行を止めて確認します。
- **過去のバージョン**: 上書き前のファイルを `versions/` に残します（既定は5世代）。`.env` を誤って書き換えても戻せます。
- **スケジュールとファイル監視**: 手動・毎時・毎日・毎週・起動時のスケジュールで、システムトレイ（メニューバー）から実行します。「ログイン時に起動」にも対応します。ファイル監視を有効にすると、保存の数分後に自動でバックアップします。スリープ中に逃した実行は、復帰後に一度だけ実行します。
- **任意の暗号化**: [age](https://age-encryption.org) 形式で暗号化できます（秘密情報らしいファイルのみ、または全ファイル）。バックアップの実行にパスフレーズは不要なので、スケジュール実行もそのまま動きます。
- **復元**: 元のフォルダまたは別のフォルダへ、最新の状態、過去のバージョン、退避したファイルから復元できます。「`git clone` 後にまとめて復元」で、足りないファイルを一括で戻せます。復元先のファイルは削除せず、上書きするファイルは隣に残します。
- **安全のための仕組み**: 除外設定（プリセット、独自パターン、サイズ上限）、秘密情報の検出と暗号化の提案、空き容量チェック、長く成功していない設定への警告、保存先と PC の両方へのログ。
- **ダッシュボード**で全設定の状態を確認でき、設定のエクスポート / インポートもできます。
- **日本語と英語**の画面に対応します（初期値は OS の言語に合わせます）。

詳しい仕様は [docs/spec.ja.md](docs/spec.ja.md)（正本は英語版の [docs/spec.md](docs/spec.md)）を参照してください。

## インストール

[GitHub Releases](https://github.com/elephancube/gitignored-backup/releases) から、お使いの OS 用のインストーラーをダウンロードします。

- Windows: `.msi` または `-setup.exe`
- macOS: `.dmg`

各リリースには SHA-256 チェックサムが載っています。ダウンロードしたファイルは、`Get-FileHash <ファイル>`（Windows PowerShell）または `shasum -a 256 <ファイル>`（macOS）の出力と照合して確認できます。

更新は手動です。Releases から新しいバージョンをダウンロードしてください。アプリが自分で更新を確認することはありません。

### 署名なしビルドの開き方

v1.0 はコード署名・公証をしていません（v1.1 で対応予定）。そのため、初回起動時に OS が警告を表示します。これは想定どおりの動作です。

**macOS（Gatekeeper）**

1. アプリを `アプリケーション` に移動して一度開きます。macOS に開けないと表示されます。
2. **システム設定 > プライバシーとセキュリティ** を開き、「セキュリティ」の欄で gitignored-backup の **このまま開く**（Open Anyway）をクリックし、パスワードで確認します。（古い macOS では、アプリを右クリックして **開く** を選ぶ方法もあります。）
3. 上級者向け: ターミナルで隔離属性を外します。

   ```sh
   xattr -dr com.apple.quarantine /Applications/gitignored-backup.app
   ```

**Windows（SmartScreen）**

「Windows によって PC が保護されました」と表示されたら、**詳細情報** をクリックし、**実行** をクリックします。

## 通信しません

gitignored-backup は一切ネットワーク通信を行いません。テレメトリも、更新確認も、外部 API の呼び出しもありません。`.env` のようなファイルを扱うアプリなので、意図してそう作っています。言葉だけを信じていただく必要はありません。

**プロジェクトとして保証していること**

- アプリは HTTP クライアントを持ちません。[`deny.toml`](deny.toml) で `reqwest`、`hyper`、`ureq`、`isahc`、`curl`、`surf`、`attohttpc`、`h2`、WebSocket 系クレートを禁止し、CI で `cargo deny check` を実行しています。依存に加わるとビルドが失敗します。
- Tauri の `http`、`updater`、`shell`、`opener` プラグインは使いません。ウィンドウの権限（[`src-tauri/capabilities/default.json`](src-tauri/capabilities/default.json)）は、アプリ自身のイベントを受け取ることだけを許可しています。
- [`src-tauri/tauri.conf.json`](src-tauri/tauri.conf.json) の CSP（コンテンツセキュリティポリシー）は外部への接続を許可せず（`connect-src` はローカルの IPC のみ）、ウィンドウにはアプリ自身の画面しか表示できません。

**動作中のアプリで自分で確認する方法**

- Windows: 「セキュリティが強化された Windows Defender ファイアウォール」で、インストールしたプログラムの送信（アウトバウンド）をブロックする規則を追加しても、アプリが問題なく動くことを確認します。または、リソースモニター（`resmon`）の「ネットワーク」タブで、バックアップ実行中に `gitignored-backup.exe` が「ネットワーク アクティビティ」「TCP 接続」に現れないことを確認します。
- macOS: Little Snitch や LuLu で、アプリが接続を試みないことを確認します。またはターミナルで `nettop -p <pid>` と `lsof -i -a -p <pid>` を実行します（pid は `pgrep gitignored-backup` で調べます）。どちらもソケットが表示されないはずです。
- ソースから: `cargo deny check` を実行し、上記の CSP と権限の設定を読んで確認できます。

WebView（Windows は WebView2、macOS は WKWebView）は OS の一部で、アプリ自身の画面を表示するためだけに使います。

## 対応 OS

OS ベンダーがセキュリティ更新を提供しているバージョンのみを対象にします。

- Windows 11（Microsoft のサービス期間内のバージョン。Windows 10 は対象外）
- macOS（Apple がセキュリティ更新を提供している版。目安は最新とその前の2世代）

Intel Mac は、Intel に対応した macOS（現時点では macOS 26 と 15）が Apple のセキュリティ更新を受けている間だけ対象です。ユニバーサル版の dmg は Apple Silicon と Intel の両方の Mac で動作します。

ベンダーのサポートが終了したバージョンは、次のリリースで対象から外します。

**macOS の動作確認状況**: macOS 版はビルドされ、CI の自動テストも通っていますが、実機の Mac での動作確認はまだ十分ではありません。問題を見つけたら、[GitHub Issues](https://github.com/elephancube/gitignored-backup/issues) で報告してください。

## バックアップの保存先の構成

対象フォルダ名が `myapp` の場合、保存先は次のようになります。

```
保存先/
  └ myapp/
       ├ .env                       <- バックアップされたファイル（元と同じ構成）
       ├ config/local.json
       └ .gitignored-backup/        <- アプリが管理するフォルダ
            ├ backup.json           このバックアップの識別情報
            ├ manifest.json         バックアップ済みファイルの記録
            ├ lock                  実行中だけ存在するロック
            ├ versions/             上書き前の過去のバージョン
            ├ deleted/              同期モードで退避したファイル（実行ごとに1フォルダ）
            ├ logs/                 実行ログ（テキストと JSON Lines）
            └ identity.age, identity.age.bak, recipient.txt   （暗号化を使う場合のみ）
```

対象フォルダに複数のリポジトリがある場合は、それぞれがプロジェクトフォルダの下で同じ位置に置かれます（例：`myapp/web/.env`、`myapp/tools/cli/config/local.json`）。

バックアップされたファイルは普通のファイルなので、アプリがなくても開けます。

## `age` CLI での復号

暗号化したファイルには、名前の末尾に `.age` が付きます。アプリで復元できますが、標準の [`age`](https://github.com/FiloSottile/age) コマンドと、そのバックアップの `identity.age` でも復号できます。

```sh
age -d -i identity.age -o x.env x.env.age
```

`age` が `identity.age` のパスフレーズを尋ねます。

> **警告**: パスフレーズを失うか、`identity.age`・`identity.age.bak`・エクスポートしたすべての鍵のコピーを失うと、暗号化したファイルは誰にも（開発者にも）復元できません。パスフレーズは必ず書き留め、「鍵のエクスポート」で別の場所にも控えを保管してください。

## `backup-gitignored` との違い

[`backup-gitignored`](https://github.com/doomsower/backup-gitignored) は、無視ファイルを zip にまとめる小さな単発のコマンドラインツール（`npx` で実行）です。gitignored-backup は常駐する GUI アプリで、スケジュールやファイル変更をきっかけにバックアップし、安全な削除を備えた同期モード、過去のバージョン、任意の暗号化、復元を持ち、全プロジェクトの状態を1つのダッシュボードで確認できます。一度きりの zip で足りるなら、単発の CLI のほうが手軽です。

## ソースからビルド

必要なもの: [Rust](https://www.rust-lang.org/tools/install)（stable）、Node.js、[pnpm](https://pnpm.io)、お使いの OS 用の [Tauri の前提条件](https://tauri.app/start/prerequisites/)（Windows は WebView2、macOS は Xcode コマンドラインツール）。

```sh
pnpm install
pnpm tauri dev      # 開発用に起動
pnpm tauri build    # src-tauri/target/release/bundle/ にインストーラーを作成
```

プルリクエスト前に実行するチェックは [CONTRIBUTING.ja.md](CONTRIBUTING.ja.md) を参照してください。

## セキュリティ

脆弱性の報告方法は [SECURITY.ja.md](SECURITY.ja.md) を参照してください。

## ライセンス

[MIT](LICENSE)
