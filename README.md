# mcp-lazyhub

[English](README.en.md)

stdio の MCP サーバーを、呼ばれるまで起動せず、すべてのセッションで 1 本を共有する中継ツールです。macOS・Linux・Windows で動きます。

Claude Code などは、stdio の MCP サーバーをセッションごとに起動します。セッションを 30 個開くと同じサーバーが 30 個動き、使っていなくてもメモリを持ち続けます。

mcp-lazyhub を通すと、本体はサーバーごとに 1 本だけになり、呼ばれるまで起動せず、しばらく使われなければ止まります。セッション 40 本と hub 1 本の合計は、macOS で 60.5MB、Windows で 35.0MB でした。

## 使い方

```bash
npm install -g mcp-lazyhub
lazyhub init
```

`lazyhub init` は、入っている AI ツールの MCP サーバーを一覧にします。共有したいものを番号で選ぶと、次のことをまとめて行います。

- 選んだサーバーを lazyhub の設定（`servers.json`）に移す
- lazyhub をログイン時に起動するよう登録する
- 各ツールの登録を、lazyhub につなぐもの（`lazyhub connect 名前`）に置き換える

開いているセッションは、`/mcp` でつなぎ直すと切り替わります。`--dry-run` を付けると、何を変えるかを表示するだけで何も変えません。同じ名前のサーバーがすでに lazyhub にあって中身が少し違う（`npx` のパスが違うなど）ときは、`--use-existing` を付けると lazyhub にある方を使います。

| コマンド | すること |
|---|---|
| `lazyhub init` | MCP サーバーを lazyhub に移す。何度でも実行でき、移したものはそのまま |
| `lazyhub update` | `npm install -g mcp-lazyhub@latest` のあとに実行して、新しい版に入れ替える。つながっているセッションは自動でつなぎ直す |
| `lazyhub status` | hub の版と、サーバーごとの状態を表示する |
| `lazyhub uninstall` | 各ツールの登録を元に戻し、hub を止める |

## 対応しているツール

| ツール | 書き換え方 |
|---|---|
| Claude Code、Antigravity CLI、Gemini CLI、GitHub Copilot CLI、Pi、Mistral Vibe | ツール自身の `mcp add` / `mcp remove` |
| Cline | CLI があればその `mcp add` / `mcp remove`。拡張機能だけなら設定ファイル |
| Codex CLI、Kilo Code、OpenCode、Kimi Code CLI、Oh My Pi、VS Code（Copilot） | 設定ファイル |

対象はユーザー単位の stdio のサーバーだけです。HTTP のサーバーとプロジェクト単位の登録は、そのままにします。Codex は `CODEX_HOME`（なければ `~/.codex`）の `config.toml` を書き換えます。複数の Codex のフォルダを使い分けているときは、`CODEX_HOME=<フォルダ> lazyhub init --agent codex` をフォルダごとに実行します。

## 向いているサーバー、向いていないサーバー

本体 1 本を共有するので、本体が持つ状態もすべてのセッションで共有されます。`lazyhub init` は、向いていなさそうなものに「非推奨」と理由を付けて表示します。

- 向いている: API を呼ぶだけのもの、同じアカウントで使うもの、相手が 1 つしかないもの（手元の Blender など）
- 向いていない: ブラウザのタブや「現在のプロジェクト」など、セッションごとに分けたい状態を持つもの

ログイン（OAuth）が要るサーバーは、1 回ログインすれば全セッションで使えます。

## 設定

設定ファイルは、macOS・Linux では `~/.config/mcp-lazyhub/servers.json`、Windows では `%APPDATA%\mcp-lazyhub\servers.json` です。`lazyhub init` が書きますが、手で書くこともできます（例: [examples/servers.json](examples/servers.json)）。手で変えたときは `lazyhub update` か、hub の再起動で読み込み直します。

- `command`、`args`、`env`、`cwd`: 本体の起動方法
- `idleTimeout`: 使われなくなってから本体を止めるまでの秒数。既定は 600、`0` で止めない
- `capabilities`: 本体に申告するクライアントの機能。sampling を使うサーバーには `"sampling": {}` を足す

## 制限

- MCP の `2025-11-25` 以前の版（`initialize` で始まる方式）だけに対応します。
- 本体からの確認（elicitation・sampling・roots）は、呼び出し中のセッションが 1 つのときだけ届きます。複数のセッションが同時に呼び出しているときはエラーになります。
- コメント入りの設定ファイル（JSONC）は書き換えません。そのツールは `lazyhub init` の一覧から外れます。
- macOS・Linux の hub は、登録したときの `PATH` だけを引き継いで動きます（Windows ではログオン時の環境）。シェルで設定した環境変数や、今いるフォルダに頼るサーバーは、`servers.json` の `env` と `cwd` に書いてください。
- macOS では、外付けディスクや「書類」「デスクトップ」にある MCP サーバーを lazyhub が起動するとき、アクセスを許可するダイアログが出ます。許可するまでそのサーバーは使えず、1 分で時間切れになります。lazyhub を更新したあとも、もう一度出ることがあります。

<details>
<summary>仕組みと通知の届け先</summary>

```
Claude Code ─ lazyhub connect blender ─┐
Codex CLI   ─ lazyhub connect blender ─┼─ lazyhub serve ─ blender の本体（1 本）
Claude Code ─ lazyhub connect blender ─┘
```

- `initialize` と一覧（`tools/list` など）には、前回の結果を保存したもので答えます。本体はツールが初めて呼ばれたときに起動します。
- 返事・進み具合・タスクは、呼び出したセッションにだけ返します。タスクはほかのセッションからは見えません。
- `lazyhub connect` は、hub が再起動すると自動でつなぎ直します。そのときに返事を待っていた呼び出しには、エラーを返します。

| 通知 | 届け先 |
|---|---|
| `notifications/progress` | 呼び出したセッション |
| `notifications/message`（ログ） | 呼び出し中のセッションが 1 つならそこ。それ以外は全セッション |
| `notifications/resources/updated` | そのリソースを購読しているセッション |
| `notifications/elicitation/complete` | その確認を受けたセッション |
| `notifications/tasks/status` | そのタスクを作ったセッション |
| `notifications/*/list_changed` | 全セッション |

</details>

## ソースからビルドする

[Rust](https://www.rust-lang.org/tools/install) 1.80 以上でビルドできます。外部のクレートには依存しません。

```bash
cargo build --release
./target/release/lazyhub init
```

テストは次のとおりです。

```bash
cargo test --release
cargo build --release && python3 -m unittest discover -s tests
```

## ライセンス

[MIT](LICENSE)
