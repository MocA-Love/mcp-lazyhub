//! The AI coding tools whose MCP registrations `lazyhub init` can move to the hub.
//!
//! Each tool says where its user-level stdio servers are and how to swap one for
//! `lazyhub connect NAME` and back. Tools with an official `mcp add/remove` command are
//! changed through that command; the rest have their config file edited.

use crate::json::{self, decode_str, encode_str, Obj};
use crate::{sys, which};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One MCP server registration.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    /// Exactly as the tool stores it; used to put it back.
    pub spec: Obj,
    /// The same server in one common shape: type ("stdio", "http", ...), command, args, env,
    /// cwd, url. Used to judge and to copy into servers.json.
    pub view: Obj,
}

/// Bring the tools' different shapes to one: Cline nests the server under "transport",
/// Copilot calls stdio "local", Vibe names the transport with a string.
fn normalize(spec: &Obj) -> Obj {
    let src = match spec.get("transport").and_then(Obj::parse) {
        Some(inner) => inner,
        None => spec.clone(),
    };
    let mut view = Obj::default();
    for key in ["command", "args", "env", "cwd", "env_vars"] {
        if let Some(v) = src.get(key).filter(|v| v.trim() != "null") {
            view.0.push((key.into(), v.to_string()));
        }
    }
    // Kilo and OpenCode: "command": ["cmd", "arg", ...] and "environment": {...}
    if let Some(parts) = src.get("command").and_then(json::items) {
        view.0.retain(|(k, _)| k != "command" && k != "args");
        if let Some(first) = parts.first() {
            view.0.push(("command".into(), first.clone()));
            view.0.push(("args".into(), format!("[{}]", parts[1..].join(","))));
        }
    }
    if let Some(env) = src.get("environment") {
        view.0.retain(|(k, _)| k != "env");
        view.0.push(("env".into(), env.to_string()));
    }
    let url = ["url", "serverUrl", "httpUrl"].iter().find_map(|k| src.get(k).map(str::to_string));
    if let Some(u) = &url {
        view.0.push(("url".into(), u.clone()));
    }
    // "enabled": false (Codex, Kilo, OpenCode, Kimi...) or "disabled": true (Cline, Antigravity...)
    let off = |o: &Obj| o.get("enabled").is_some_and(|v| v.trim() == "false") || o.get("disabled").is_some_and(|v| v.trim() == "true");
    if off(spec) || off(&src) {
        view.0.push(("disabled".into(), "true".into()));
    }
    let declared = src.str("type").or_else(|| spec.str("transport")).unwrap_or_default();
    let kind = match declared.as_str() {
        "" if url.is_some() => "http".to_string(),
        "" | "local" | "stdio" => "stdio".to_string(),
        "remote" => "http".to_string(),
        other => other.to_string(),
    };
    view.0.insert(0, ("type".into(), encode_str(&kind)));
    view
}

impl Entry {
    pub fn new(name: String, spec: Obj) -> Entry {
        let view = normalize(&spec);
        Entry { name, spec, view }
    }
    pub fn command(&self) -> String {
        self.view.str("command").unwrap_or_default()
    }
    pub fn args(&self) -> Vec<String> {
        self.view.get("args").and_then(json::items).unwrap_or_default().iter().filter_map(|a| decode_str(a)).collect()
    }
    /// The command line as one string, for display.
    pub fn display(&self) -> String {
        let mut parts = vec![self.command()];
        parts.extend(self.args());
        parts.join(" ")
    }
    /// The entry as a lazyhub `servers.json` server: command, args, env, cwd.
    pub fn hub_spec(&self) -> Obj {
        let mut out = Obj::default();
        for key in ["command", "args", "env", "cwd"] {
            if let Some(v) = self.view.get(key) {
                out.0.push((key.to_string(), v.to_string()));
            }
        }
        out
    }
}

pub trait Agent {
    /// Short id used in flags and the backup file.
    fn id(&self) -> &'static str;
    /// Name shown to people.
    fn label(&self) -> &'static str;
    /// Whether the tool is installed here.
    fn detected(&self) -> bool;
    /// The user-level MCP registrations.
    fn entries(&self) -> Result<Vec<Entry>, String>;
    /// Replace the registration `name` with `bin connect hub` (`hub` is the server's name in
    /// servers.json, which can differ when the tool's name has characters the hub refuses).
    fn point_to_hub(&self, name: &str, hub: &str, bin: &Path) -> Result<(), String>;
    /// Put the original registration back.
    fn restore(&self, original: &Entry) -> Result<(), String>;
    /// The registration that now stands where `original` was taken from.
    fn current(&self, original: &Entry) -> Result<Option<Entry>, String> {
        Ok(self.entries()?.into_iter().find(|e| e.name == original.name))
    }
}

pub fn all() -> Vec<Box<dyn Agent>> {
    vec![
        Box::new(ClaudeCode),
        Box::new(Codex),
        Box::new(Antigravity),
        Box::new(CliJson::gemini()),
        Box::new(CliJson::cline()),
        Box::new(CliJson::pi()),
        Box::new(Vibe),
        Box::new(CliJson::copilot()),
        Box::new(FileJson::kilo()),
        Box::new(FileJson::opencode()),
        Box::new(FileJson::kimi()),
        Box::new(FileJson::omp()),
        Box::new(FileJson::vscode()),
    ]
}

fn run_tool(program: &str, args: &[&str]) -> Result<String, String> {
    let path = which(program, std::env::var("PATH").ok().as_deref()).ok_or_else(|| format!("{program} not found"))?;
    let mut cmd = Command::new(&path);
    cmd.args(args);
    sys::detach(&mut cmd);
    let out = crate::output_within(&mut cmd, std::time::Duration::from_secs(60)).map_err(|e| format!("{program} {}: {e}", args.join(" ")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let msg = String::from_utf8_lossy(&out.stderr);
        let msg = if msg.trim().is_empty() { String::from_utf8_lossy(&out.stdout) } else { msg };
        Err(format!("{program} {}: {}", args.first().copied().unwrap_or(""), msg.trim()))
    }
}

/// The registration that points a tool at the hub.
/// Read a text file, dropping a UTF-8 byte order mark if there is one.
pub fn read_text(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

pub fn hub_spec_for_tool(hub: &str, bin: &Path) -> Obj {
    Obj(vec![
        ("type".into(), "\"stdio\"".into()),
        ("command".into(), encode_str(&bin.display().to_string())),
        ("args".into(), format!("[\"connect\",{}]", encode_str(hub))),
    ])
}

// ---- Claude Code

pub struct ClaudeCode;

impl ClaudeCode {
    fn config_file() -> PathBuf {
        match std::env::var_os("CLAUDE_CONFIG_DIR") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir).join(".claude.json"),
            _ => crate::home_dir().join(".claude.json"),
        }
    }
}

impl Agent for ClaudeCode {
    fn id(&self) -> &'static str {
        "claude"
    }
    fn label(&self) -> &'static str {
        "Claude Code"
    }
    fn detected(&self) -> bool {
        which("claude", std::env::var("PATH").ok().as_deref()).is_some()
    }
    fn entries(&self) -> Result<Vec<Entry>, String> {
        let path = Self::config_file();
        let text = match read_text(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let top = Obj::parse(&text).ok_or_else(|| format!("{}: not a JSON object", path.display()))?;
        Ok(top
            .obj("mcpServers")
            .0
            .into_iter()
            .filter_map(|(name, raw)| Obj::parse(&raw).map(|spec| Entry::new(name, spec)))
            .collect())
    }
    fn point_to_hub(&self, name: &str, hub: &str, bin: &Path) -> Result<(), String> {
        run_tool("claude", &["mcp", "remove", "-s", "user", name])?;
        let spec = hub_spec_for_tool(hub, bin);
        match run_tool("claude", &["mcp", "add-json", "-s", "user", name, &spec.raw()]) {
            Ok(_) => Ok(()),
            // same as restore: a name the CLI no longer accepts is written to the file directly
            Err(cli) => json_file_set(&Self::config_file(), "mcpServers", name, Some(&spec)).map_err(|file| format!("{cli}; {file}")),
        }
    }
    fn restore(&self, original: &Entry) -> Result<(), String> {
        let current = self.entries()?;
        if current.iter().any(|e| e.name == original.name) {
            let _ = run_tool("claude", &["mcp", "remove", "-s", "user", &original.name]);
        }
        match run_tool("claude", &["mcp", "add-json", "-s", "user", &original.name, &original.spec.raw()]) {
            Ok(_) => Ok(()),
            // the CLI refuses some names it once accepted (or that were written by hand); put
            // the entry back in the file directly so it is never lost
            Err(cli) => json_file_set(&Self::config_file(), "mcpServers", &original.name, Some(&original.spec))
                .map_err(|file| format!("{cli}; {file}")),
        }
    }
}

// ---- shared helpers for tools that keep MCP servers in a JSON file

/// The servers under `key` (e.g. "mcpServers") in a JSON file. A missing file has none.
pub fn json_file_entries(path: &Path, key: &str) -> Result<Vec<Entry>, String> {
    let text = match read_text(path) {
        Ok(t) if t.trim().is_empty() => return Ok(Vec::new()),
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let top = Obj::parse(&text).ok_or_else(|| format!("{}: not a JSON object", path.display()))?;
    Ok(top
        .obj(key)
        .0
        .into_iter()
        .filter_map(|(name, raw)| Obj::parse(&raw).map(|spec| Entry::new(name, spec)))
        .collect())
}

/// Replace a file's contents through a temporary file and a rename. A symlink is followed, so
/// a config kept in a dotfiles repository stays a link and the linked file is updated.
pub fn write_file_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(dir) = real.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = real.with_extension(format!("lazyhub-tmp-{}", std::process::id()));
    fs::write(&tmp, contents).map_err(|e| format!("{}: {e}", tmp.display()))?;
    if let Ok(meta) = fs::metadata(&real) {
        let _ = fs::set_permissions(&tmp, meta.permissions());
    }
    fs::rename(&tmp, &real).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{}: {e}", real.display())
    })
}

/// Set (Some) or remove (None) one server under `key`, keeping everything else in the file.
pub fn json_file_set(path: &Path, key: &str, name: &str, spec: Option<&Obj>) -> Result<(), String> {
    let text = read_text(path).unwrap_or_default();
    let top = if text.trim().is_empty() {
        Obj::default()
    } else {
        Obj::parse(&text).ok_or_else(|| format!("{}: not a JSON object", path.display()))?
    };
    let mut servers = top.obj(key);
    servers.0.retain(|(n, _)| n != name);
    if let Some(spec) = spec {
        servers.0.push((name.to_string(), spec.raw()));
    }
    let top = top.with(key, servers.raw());
    if path.exists() {
        let _ = fs::copy(path, path.with_extension("lazyhub-bak"));
    }
    write_file_atomic(path, crate::init::pretty(&top.raw()).as_bytes())
}

fn with_env_flags<'a>(flag: &'a str, entry: &'a Entry, out: &mut Vec<String>) {
    for (k, v) in entry.spec.obj("env").0 {
        out.push(flag.to_string());
        out.push(format!("{k}={}", decode_str(&v).unwrap_or(v)));
    }
}

// ---- Codex CLI ($CODEX_HOME/config.toml or ~/.codex/config.toml, edited directly)
//
// Not through `codex mcp`: a `codex` found on PATH may be a wrapper that switches CODEX_HOME
// (some editors do this per account), and the CLI does not say which file it changed. Editing
// the file named by CODEX_HOME keeps reading, switching and restoring on the same file. To
// move the servers of another Codex home, run `CODEX_HOME=<dir> lazyhub init --agent codex`.

pub struct Codex;

impl Codex {
    fn config_file() -> PathBuf {
        match std::env::var_os("CODEX_HOME") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("config.toml"),
            _ => crate::home_dir().join(".codex").join("config.toml"),
        }
    }

    fn file_of(entry: &Entry) -> PathBuf {
        entry.spec.str("_file").map(PathBuf::from).unwrap_or_else(Self::config_file)
    }
}

impl Agent for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }
    fn label(&self) -> &'static str {
        "Codex CLI"
    }
    fn detected(&self) -> bool {
        Self::config_file().exists() || which("codex", std::env::var("PATH").ok().as_deref()).is_some()
    }
    fn entries(&self) -> Result<Vec<Entry>, String> {
        let path = Self::config_file();
        let text = match read_text(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let tables = crate::toml::tables(&text, "mcp_servers").map_err(|e| format!("{}: {e}", path.display()))?;
        let mut entries = Vec::new();
        for (name, raw) in tables {
            let Some(mut spec) = Obj::parse(&raw) else { continue };
            // the exact text, to put back, and the file it came from
            if let Some(block) = crate::toml::table_text(&text, "mcp_servers", &name) {
                spec.0.push(("_toml".into(), encode_str(&block)));
            }
            spec.0.push(("_file".into(), encode_str(&path.display().to_string())));
            entries.push(Entry::new(name, spec));
        }
        Ok(entries)
    }
    fn current(&self, original: &Entry) -> Result<Option<Entry>, String> {
        // read the file the original came from, whatever CODEX_HOME says now
        let path = Self::file_of(original);
        let text = match read_text(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let tables = crate::toml::tables(&text, "mcp_servers").map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(tables
            .into_iter()
            .find(|(n, _)| *n == original.name)
            .and_then(|(n, raw)| Obj::parse(&raw).map(|spec| Entry::new(n, spec))))
    }
    fn point_to_hub(&self, name: &str, hub: &str, bin: &Path) -> Result<(), String> {
        let path = Self::config_file();
        let text = read_text(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let block = format!(
            "[mcp_servers.{}]\ncommand = {}\nargs = [\"connect\", {}]\n",
            crate::toml::key(name),
            crate::toml::json_to_toml(&encode_str(&bin.display().to_string())).unwrap_or_default(),
            crate::toml::json_to_toml(&encode_str(hub)).unwrap_or_default()
        );
        let _ = fs::copy(&path, path.with_extension("toml.lazyhub-bak"));
        write_file_atomic(&path, crate::toml::replace_table(&text, "mcp_servers", name, Some(&block)).as_bytes())
    }
    fn restore(&self, original: &Entry) -> Result<(), String> {
        let path = Self::file_of(original);
        let text = read_text(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let block = match original.spec.str("_toml") {
            Some(b) => b,
            None => {
                // no text was kept: write the essentials
                let args: Vec<String> = original.args().iter().filter_map(|a| crate::toml::json_to_toml(&encode_str(a))).collect();
                let mut b = format!(
                    "[mcp_servers.{}]\ncommand = {}\nargs = [{}]\n",
                    crate::toml::key(&original.name),
                    crate::toml::json_to_toml(&encode_str(&original.command())).unwrap_or_default(),
                    args.join(", ")
                );
                if let Some(env) = original.spec.get("env").and_then(crate::toml::json_to_toml) {
                    b.push_str(&format!("env = {env}\n"));
                }
                b
            }
        };
        write_file_atomic(&path, crate::toml::replace_table(&text, "mcp_servers", &original.name, Some(&block)).as_bytes())
    }
}

// ---- Antigravity CLI (~/.gemini/config/mcp_config.json, changed with `agy mcp`)

pub struct Antigravity;

impl Antigravity {
    fn config_file() -> PathBuf {
        crate::home_dir().join(".gemini").join("config").join("mcp_config.json")
    }
}

impl Agent for Antigravity {
    fn id(&self) -> &'static str {
        "agy"
    }
    fn label(&self) -> &'static str {
        "Antigravity CLI"
    }
    fn detected(&self) -> bool {
        which("agy", std::env::var("PATH").ok().as_deref()).is_some()
    }
    fn entries(&self) -> Result<Vec<Entry>, String> {
        json_file_entries(&Self::config_file(), "mcpServers")
    }
    fn point_to_hub(&self, name: &str, hub: &str, bin: &Path) -> Result<(), String> {
        let bin = bin.display().to_string();
        // `add` replaces an existing server of the same name
        run_tool("agy", &["mcp", "add", name, "--", &bin, "connect", hub]).map(|_| ())
    }
    fn restore(&self, original: &Entry) -> Result<(), String> {
        json_file_set(&Self::config_file(), "mcpServers", &original.name, Some(&original.spec))
    }
}

// ---- tools with an `mcp add/remove` command and a JSON config file

/// A tool whose user-level servers live under "mcpServers" in one JSON file. The hub entry is
/// written with the tool's own command; the original is put back by editing the file, so no
/// field is lost.
pub struct CliJson {
    id: &'static str,
    label: &'static str,
    program: &'static str,
    file: fn() -> PathBuf,
    add: fn(&str, &str, &str) -> Vec<String>,
    remove: fn(&str) -> Vec<String>,
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

impl CliJson {
    fn gemini() -> CliJson {
        CliJson {
            id: "gemini",
            label: "Gemini CLI",
            program: "gemini",
            file: || crate::home_dir().join(".gemini").join("settings.json"),
            add: |name, hub, bin| strings(&["mcp", "add", "-s", "user", name, bin, "connect", hub]),
            remove: |name| strings(&["mcp", "remove", "-s", "user", name]),
        }
    }
    fn cline() -> CliJson {
        CliJson {
            id: "cline",
            label: "Cline",
            program: "cline",
            // the CLI and the VS Code extension share this file (the extension moved its old
            // per-editor settings here)
            file: || {
                env_dir("CLINE_MCP_SETTINGS_PATH")
                    .or_else(|| env_dir("CLINE_DATA_DIR").map(|d| d.join("settings").join("cline_mcp_settings.json")))
                    .unwrap_or_else(|| {
                        env_dir("CLINE_DIR")
                            .unwrap_or_else(|| crate::home_dir().join(".cline"))
                            .join("data")
                            .join("settings")
                            .join("cline_mcp_settings.json")
                    })
            },
            add: |name, hub, bin| strings(&["mcp", "add", name, "--yes", "--", bin, "connect", hub]),
            remove: |name| strings(&["mcp", "remove", name]),
        }
    }
    fn pi() -> CliJson {
        CliJson {
            id: "pi",
            label: "Pi",
            program: "pi",
            file: || {
                env_dir("PI_CODING_AGENT_DIR")
                    .unwrap_or_else(|| crate::home_dir().join(".pi").join("agent"))
                    .join("mcp.json")
            },
            add: |name, hub, bin| strings(&["mcp", "add", name, "--", bin, "connect", hub]),
            remove: |name| strings(&["mcp", "remove", name]),
        }
    }
    fn copilot() -> CliJson {
        CliJson {
            id: "copilot",
            label: "GitHub Copilot CLI",
            program: "copilot",
            file: || env_dir("COPILOT_HOME").unwrap_or_else(|| crate::home_dir().join(".copilot")).join("mcp-config.json"),
            add: |name, hub, bin| strings(&["mcp", "add", name, "--", bin, "connect", hub]),
            remove: |name| strings(&["mcp", "remove", name]),
        }
    }
    fn has_cli(&self) -> bool {
        which(self.program, std::env::var("PATH").ok().as_deref()).is_some()
    }
    fn run(&self, args: Vec<String>) -> Result<(), String> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_tool(self.program, &refs).map(|_| ())
    }
}

impl Agent for CliJson {
    fn id(&self) -> &'static str {
        self.id
    }
    fn label(&self) -> &'static str {
        self.label
    }
    fn detected(&self) -> bool {
        self.has_cli() || (self.id == "cline" && (self.file)().exists())
    }
    fn entries(&self) -> Result<Vec<Entry>, String> {
        json_file_entries(&(self.file)(), "mcpServers")
    }
    fn point_to_hub(&self, name: &str, hub: &str, bin: &Path) -> Result<(), String> {
        if !self.has_cli() {
            // Cline's VS Code extension without the CLI: write the entry the way the CLI does
            let hub = Obj(vec![(
                "transport".into(),
                Obj(vec![
                    ("type".into(), "\"stdio\"".into()),
                    ("command".into(), encode_str(&bin.display().to_string())),
                    ("args".into(), format!("[\"connect\",{}]", encode_str(hub))),
                ])
                .raw(),
            )]);
            return json_file_set(&(self.file)(), "mcpServers", name, Some(&hub));
        }
        self.run((self.remove)(name))?;
        self.run((self.add)(name, hub, &bin.display().to_string()))
    }
    fn restore(&self, original: &Entry) -> Result<(), String> {
        json_file_set(&(self.file)(), "mcpServers", &original.name, Some(&original.spec))
    }
}

// ---- Mistral Vibe (~/.vibe/config.toml, `[[mcp_servers]]`, changed with `vibe mcp`)

pub struct Vibe;

impl Vibe {
    fn config_file() -> PathBuf {
        env_dir("VIBE_HOME").unwrap_or_else(|| crate::home_dir().join(".vibe")).join("config.toml")
    }
}

/// Fields `vibe mcp add` can set for a stdio server.
const VIBE_FIELDS: [&str; 7] = ["name", "transport", "command", "args", "env", "startup_timeout_sec", "tool_timeout_sec"];

impl Agent for Vibe {
    fn id(&self) -> &'static str {
        "vibe"
    }
    fn label(&self) -> &'static str {
        "Mistral Vibe"
    }
    fn detected(&self) -> bool {
        which("vibe", std::env::var("PATH").ok().as_deref()).is_some()
    }
    fn entries(&self) -> Result<Vec<Entry>, String> {
        let path = Self::config_file();
        let text = match read_text(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let tables = crate::toml::array_of_tables(&text, "mcp_servers").map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(tables
            .into_iter()
            .filter_map(|raw| Obj::parse(&raw))
            .filter_map(|spec| spec.str("name").map(|n| Entry::new(n, spec)))
            .collect())
    }
    fn point_to_hub(&self, name: &str, hub: &str, bin: &Path) -> Result<(), String> {
        run_tool("vibe", &["mcp", "remove", name])?;
        let bin = bin.display().to_string();
        let name_arg = format!("--arg={hub}");
        run_tool("vibe", &["mcp", "add", name, "--transport", "stdio", "--command", &bin, "--arg=connect", &name_arg]).map(|_| ())
    }
    fn restore(&self, original: &Entry) -> Result<(), String> {
        let lost: Vec<&str> =
            original.spec.0.iter().map(|(k, _)| k.as_str()).filter(|k| !VIBE_FIELDS.contains(k)).collect();
        if self.entries()?.iter().any(|e| e.name == original.name) {
            run_tool("vibe", &["mcp", "remove", &original.name])?;
        }
        let mut args: Vec<String> = strings(&["mcp", "add", &original.name, "--transport", "stdio", "--command"]);
        args.push(original.command());
        // "--arg=VALUE" so that values starting with "-" are not read as options
        args.extend(original.args().into_iter().map(|a| format!("--arg={a}")));
        with_env_flags("--env", original, &mut args);
        for key in ["startup_timeout_sec", "tool_timeout_sec"] {
            if let Some(v) = original.spec.get(key) {
                args.push(format!("--{}", key.replace('_', "-")));
                args.push(v.trim().to_string());
            }
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_tool("vibe", &refs)?;
        if lost.is_empty() {
            return Ok(());
        }
        // `vibe mcp add` has no flag for these; write them into the entry it just created
        let lines: Option<Vec<String>> = lost
            .iter()
            .map(|k| crate::toml::json_to_toml(original.spec.get(k)?).map(|v| format!("{k} = {v}")))
            .collect();
        let path = Self::config_file();
        let text = read_text(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        match lines.and_then(|l| crate::toml::insert_into_entry(&text, "mcp_servers", &original.name, &l)) {
            Some(new_text) => write_file_atomic(&path, new_text.as_bytes()),
            None => Err(format!("restored, but these fields could not be set again: {}", lost.join(", "))),
        }
    }
}

// ---- tools whose config file lazyhub edits directly

/// A tool without a usable `mcp add/remove` command: lazyhub edits its JSON file.
pub struct FileJson {
    id: &'static str,
    label: &'static str,
    program: Option<&'static str>,
    /// Candidate files; the first that exists is used, or the first one if none does.
    files: fn() -> Vec<PathBuf>,
    key: &'static str,
    hub: fn(&str, &str) -> Obj,
}

fn xdg_config() -> PathBuf {
    env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| crate::home_dir().join(".config"))
}

/// `{"command": bin, "args": ["connect", name]}`
fn plain_hub(name: &str, bin: &str) -> Obj {
    Obj(vec![
        ("command".into(), encode_str(bin)),
        ("args".into(), format!("[\"connect\",{}]", encode_str(name))),
    ])
}

/// Kilo and OpenCode: `{"type": "local", "command": [bin, "connect", name], "enabled": true}`
fn local_hub(name: &str, bin: &str) -> Obj {
    Obj(vec![
        ("type".into(), "\"local\"".into()),
        ("command".into(), format!("[{},\"connect\",{}]", encode_str(bin), encode_str(name))),
        ("enabled".into(), "true".into()),
    ])
}

impl FileJson {
    fn kilo() -> FileJson {
        FileJson {
            id: "kilo",
            label: "Kilo Code",
            program: Some("kilo"),
            files: || {
                let d = xdg_config().join("kilo");
                vec![d.join("kilo.json"), d.join("kilo.jsonc")]
            },
            key: "mcp",
            hub: local_hub,
        }
    }
    fn opencode() -> FileJson {
        FileJson {
            id: "opencode",
            label: "OpenCode",
            program: Some("opencode"),
            files: || {
                let d = xdg_config().join("opencode");
                vec![d.join("opencode.json"), d.join("opencode.jsonc")]
            },
            key: "mcp",
            hub: local_hub,
        }
    }
    fn kimi() -> FileJson {
        FileJson {
            id: "kimi",
            label: "Kimi Code CLI",
            program: Some("kimi"),
            files: || vec![env_dir("KIMI_CODE_HOME").unwrap_or_else(|| crate::home_dir().join(".kimi-code")).join("mcp.json")],
            key: "mcpServers",
            hub: plain_hub,
        }
    }
    fn omp() -> FileJson {
        FileJson {
            id: "omp",
            label: "Oh My Pi",
            program: Some("omp"),
            files: || vec![crate::home_dir().join(".omp").join("agent").join("mcp.json")],
            key: "mcpServers",
            hub: plain_hub,
        }
    }
    fn vscode() -> FileJson {
        FileJson {
            id: "vscode",
            label: "VS Code (Copilot)",
            program: None,
            files: || {
                let user = if cfg!(target_os = "macos") {
                    crate::home_dir().join("Library/Application Support/Code/User")
                } else if sys::WINDOWS {
                    env_dir("APPDATA").unwrap_or_else(crate::home_dir).join("Code").join("User")
                } else {
                    xdg_config().join("Code").join("User")
                };
                vec![user.join("mcp.json")]
            },
            key: "servers",
            hub: |name, bin| {
                let mut o = plain_hub(name, bin);
                o.0.insert(0, ("type".into(), "\"stdio\"".into()));
                o
            },
        }
    }
    fn file(&self) -> PathBuf {
        let files = (self.files)();
        files.iter().find(|f| f.exists()).cloned().unwrap_or_else(|| files[0].clone())
    }
}

impl Agent for FileJson {
    fn id(&self) -> &'static str {
        self.id
    }
    fn label(&self) -> &'static str {
        self.label
    }
    fn detected(&self) -> bool {
        let file = self.file();
        file.exists()
            || file.parent().is_some_and(|d| d.exists())
            || self.program.is_some_and(|p| which(p, std::env::var("PATH").ok().as_deref()).is_some())
    }
    fn entries(&self) -> Result<Vec<Entry>, String> {
        json_file_entries(&self.file(), self.key)
            .map_err(|e| format!("{e} (lazyhub only edits plain JSON; files with comments are left alone)"))
    }
    fn point_to_hub(&self, name: &str, hub: &str, bin: &Path) -> Result<(), String> {
        let entry = (self.hub)(hub, &bin.display().to_string());
        json_file_set(&self.file(), self.key, name, Some(&entry))
    }
    fn restore(&self, original: &Entry) -> Result<(), String> {
        json_file_set(&self.file(), self.key, &original.name, Some(&original.spec))
    }
}
