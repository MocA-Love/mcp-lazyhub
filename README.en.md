# mcp-lazyhub

[日本語](README.md)

A relay that starts stdio MCP servers only when they are called and shares one instance across all sessions. It runs on macOS, Linux and Windows.

Claude Code and similar tools start a separate stdio MCP server for every session. With 30 sessions open, the same server runs 30 times and keeps its memory even when idle.

Through mcp-lazyhub, each server runs as a single process, starts when it is first called, and stops after a while without use. With 40 sessions and the hub, the total was 60.5MB on macOS and 35.0MB on Windows.

## Usage

```bash
npm install -g mcp-lazyhub
lazyhub init
```

`lazyhub init` lists the MCP servers of the AI tools on your machine. Pick the ones to share by number, and it:

- moves them into lazyhub's config (`servers.json`)
- registers lazyhub to start at login
- replaces each tool's registration with one that connects to lazyhub (`lazyhub connect NAME`)

Open sessions switch over after reconnecting with `/mcp`. Add `--dry-run` to see the changes without making them. When lazyhub already has a server of the same name with a slightly different definition (another `npx` path, for example), `--use-existing` uses the one lazyhub has.

| Command | What it does |
|---|---|
| `lazyhub init` | Move MCP servers to lazyhub. Safe to run again; servers already moved are left as they are |
| `lazyhub update` | Run after `npm install -g mcp-lazyhub@latest` to switch to the new version. Connected sessions reconnect by themselves |
| `lazyhub status` | Show the hub version and the state of each server |
| `lazyhub uninstall` | Put each tool's registrations back and stop the hub |

## Supported tools

| Tool | How the registration is changed |
|---|---|
| Claude Code, Antigravity CLI, Gemini CLI, GitHub Copilot CLI, Pi, Mistral Vibe | The tool's own `mcp add` / `mcp remove` |
| Cline | Its CLI's `mcp add` / `mcp remove` if installed, otherwise its config file |
| Codex CLI, Kilo Code, OpenCode, Kimi Code CLI, Oh My Pi, VS Code (Copilot) | Their config files |

Only user-level stdio servers are moved. HTTP servers and project-level registrations are left alone. For Codex, lazyhub edits `config.toml` in `CODEX_HOME` (or `~/.codex`). If you use several Codex folders, run `CODEX_HOME=<folder> lazyhub init --agent codex` for each.

## Good and bad fits

All sessions share one backend, so they also share its state. `lazyhub init` marks likely bad fits as "not recommended" and says why.

- Good fits: servers that only call APIs, servers used with one account, and servers that talk to a single target (such as a local Blender)
- Bad fits: servers with state that should differ per session, such as a browser tab or a "current project"

Servers that need a login (OAuth) can be used from every session after one login.

## Configuration

The config file is `~/.config/mcp-lazyhub/servers.json` on macOS and Linux and `%APPDATA%\mcp-lazyhub\servers.json` on Windows. `lazyhub init` writes it, and you can also edit it by hand (example: [examples/servers.json](examples/servers.json)). After editing, run `lazyhub update` or restart the hub so it reads the file again.

- `command`, `args`, `env`, `cwd`: how to start the backend
- `idleTimeout`: seconds without use before the backend is stopped. Default 600; `0` never stops it
- `capabilities`: client capabilities declared to the backend. Add `"sampling": {}` for servers that use sampling

## Limitations

- Only MCP versions up to `2025-11-25` (the handshake that starts with `initialize`) are supported.
- Requests from the backend (elicitation, sampling, roots) reach a session only while exactly one session has a call in progress. With several sessions calling at once, they fail.
- Config files with comments (JSONC) are not edited; that tool is left out of `lazyhub init`.
- On macOS and Linux the hub runs with only the `PATH` it had when it was registered (on Windows, the logon environment). Servers that rely on environment variables from your shell or on the current folder need `env` and `cwd` in `servers.json`.
- On macOS, when lazyhub starts an MCP server that lives on an external disk or in Documents or Desktop, macOS asks for permission. The server cannot be used until you allow it, and the start times out after one minute. The dialog may appear again after lazyhub is updated.

<details>
<summary>How it works and where notifications go</summary>

```
Claude Code ─ lazyhub connect blender ─┐
Codex CLI   ─ lazyhub connect blender ─┼─ lazyhub serve ─ blender backend (one process)
Claude Code ─ lazyhub connect blender ─┘
```

- `initialize` and list requests (`tools/list` and so on) are answered from saved results. The backend starts when a tool is first called.
- Replies, progress and tasks go only to the session that made the call. Other sessions cannot see a session's tasks.
- `lazyhub connect` reconnects by itself when the hub restarts. Calls that were waiting for a reply at that moment get an error.

| Notification | Sent to |
|---|---|
| `notifications/progress` | The calling session |
| `notifications/message` (logs) | The calling session if exactly one call is in progress, otherwise all sessions |
| `notifications/resources/updated` | Sessions subscribed to that resource |
| `notifications/elicitation/complete` | The session that received that elicitation |
| `notifications/tasks/status` | The session that created the task |
| `notifications/*/list_changed` | All sessions |

</details>

## Building from source

Build with [Rust](https://www.rust-lang.org/tools/install) 1.80 or later. There are no external crates.

```bash
cargo build --release
./target/release/lazyhub init
```

Tests:

```bash
cargo test --release
cargo build --release && python3 -m unittest discover -s tests
```

## License

[MIT](LICENSE)
