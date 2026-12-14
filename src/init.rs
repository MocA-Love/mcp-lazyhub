//! `lazyhub init` and `lazyhub uninstall`.
//!
//! init: list each tool's user-level MCP servers, let the user pick the ones to share, move
//! them into servers.json, start the hub at login, and point the tool at `lazyhub connect`.
//! The original registrations are kept in <state>/init-backup.json so uninstall can put
//! them back.

use crate::agents::{self, Agent, Entry};
use crate::json::{self, Obj};
use crate::{paths, service, sys, write_private};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

fn t(ja: &str, en: &str) -> String {
    if sys::japanese() { ja.to_string() } else { en.to_string() }
}

#[derive(Default)]
pub struct Options {
    pub dry_run: bool,
    pub yes: bool,
    pub servers: Option<Vec<String>>,
    pub agents: Option<Vec<String>>,
    /// When servers.json already has a server of the same name, use it instead of stopping.
    pub use_existing: bool,
}

pub fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dry-run" => o.dry_run = true,
            "--yes" | "-y" => o.yes = true,
            "--use-existing" => o.use_existing = true,
            "--servers" => {
                let v = it.next().ok_or("--servers needs a comma-separated list")?;
                o.servers = Some(v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect());
            }
            "--agent" | "--agents" => {
                let v = it.next().ok_or("--agent needs a name")?;
                o.agents.get_or_insert_with(Vec::new).extend(v.split(',').map(|s| s.trim().to_string()));
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }
    Ok(o)
}

// ---- classification

enum Class {
    /// Can be moved to the hub.
    Candidate,
    /// Can be moved, but probably should not be.
    Discouraged(String),
    /// Already goes through the hub with `nc -U`; can be switched to `lazyhub connect`.
    OldBridge(String),
    /// Already uses `lazyhub connect`.
    Done,
    /// Cannot be moved.
    Unsupported(String),
}

/// File name without directory or extension, for "/" and "\\" paths alike.
fn stem(path: &str) -> &str {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    file.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(file)
}

fn hub_name_of_bridge(e: &Entry) -> Option<(bool, String)> {
    let cmd = e.command();
    let base = stem(&cmd).to_lowercase();
    let args = e.args();
    if base == "lazyhub" && args.first().map(String::as_str) == Some("connect") {
        return args.get(1).map(|n| (true, n.clone()));
    }
    if base == "nc" {
        if let Some(sock) = args.iter().find(|a| a.ends_with(".sock")) {
            let name = stem(sock).to_string();
            if Path::new(sock).starts_with(&paths().sock) || sock.contains("mcp-lazyhub") {
                return Some((false, name));
            }
        }
    }
    None
}

fn classify(e: &Entry) -> Class {
    if let Some((modern, name)) = hub_name_of_bridge(e) {
        return if modern { Class::Done } else { Class::OldBridge(name) };
    }
    let kind = e.view.str("type").unwrap_or_else(|| "stdio".into());
    if kind != "stdio" || e.view.has("url") {
        return Class::Unsupported(t(&format!("{kind} の MCP（stdio ではない）"), &format!("{kind} server, not stdio")));
    }
    if e.command().is_empty() {
        return Class::Unsupported(t("command がない", "no command"));
    }
    if e.view.get("disabled").is_some_and(|v| v.trim() == "true") {
        return Class::Unsupported(t(
            "無効にしてある（使うときは有効にしてから移す）",
            "disabled; enable it first if you want to move it",
        ));
    }
    let text = format!("{} {}", e.name, e.display()).to_lowercase();
    for word in ["playwright", "puppeteer", "chrome-devtools", "browser", "selenium"] {
        if text.contains(word) {
            return Class::Discouraged(t(
                "ブラウザの状態がセッション間で共有される",
                "the browser state would be shared by all sessions",
            ));
        }
    }
    if e.view.has("env_vars") {
        return Class::Discouraged(t(
            "env_vars で呼び出し元の環境変数を渡している（hub の環境変数が渡る）",
            "passes the caller's environment through env_vars; the hub's environment would be used",
        ));
    }
    let expands = |s: &str| s.contains("${") || s.contains("{env:") || s.contains("{file:");
    if e.view.get("env").is_some_and(expands) || e.args().iter().any(|a| expands(a)) || expands(&e.command()) {
        return Class::Discouraged(t(
            "${...} や {env:...} の展開を使っている（lazyhub は展開しない）",
            "uses ${...} or {env:...} expansion, which lazyhub does not do",
        ));
    }
    let relative = |a: &str| a == "." || a == ".." || a.starts_with("./") || a.starts_with("../");
    if e.args().iter().any(|a| relative(a)) || e.view.str("cwd").is_some_and(|c| !Path::new(&c).is_absolute()) {
        return Class::Discouraged(t(
            "相対パスを使っている（セッションごとに違う場所を指すつもりなら壊れる）",
            "uses a relative path, which breaks if it is meant to differ per session",
        ));
    }
    Class::Candidate
}

// ---- servers.json and the backup

struct Config {
    top: Obj,
    key: String,
    servers: Obj,
}

fn read_config() -> Result<Config, String> {
    let path = &paths().config;
    let text = match fs::read(path) {
        Ok(b) => String::from_utf8_lossy(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => "{}".into(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let top = Obj::parse(&text).ok_or_else(|| format!("{}: not a JSON object", path.display()))?;
    let key = if top.has("servers") || !top.has("mcpServers") { "servers" } else { "mcpServers" }.to_string();
    let servers = top.obj(&key);
    Ok(Config { top, key, servers })
}

fn write_config(c: &Config) -> Result<(), String> {
    let path = &paths().config;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if path.exists() {
        let _ = fs::copy(path, path.with_extension("json.bak"));
    }
    let top = c.top.with(&c.key, c.servers.raw());
    write_private(path, &pretty(&top.raw())).map_err(|e| format!("{}: {e}", path.display()))
}

fn backup_path() -> std::path::PathBuf {
    paths().state.join("init-backup.json")
}

fn read_backup() -> Obj {
    fs::read_to_string(backup_path()).ok().and_then(|t| Obj::parse(&t)).unwrap_or_default()
}

fn write_backup(b: &Obj) -> Result<(), String> {
    let _ = fs::create_dir_all(&paths().state);
    write_private(&backup_path(), &pretty(&b.raw())).map_err(|e| format!("{}: {e}", backup_path().display()))
}

/// Indent a compact JSON document for people to read.
pub fn pretty(raw: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '{' | '[' => {
                let close = if c == '{' { '}' } else { ']' };
                if chars.peek() == Some(&close) {
                    out.push(c);
                    out.push(chars.next().unwrap());
                } else {
                    depth += 1;
                    out.push(c);
                    out.push('\n');
                    out.push_str(&"  ".repeat(depth));
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                out.push('\n');
                out.push_str(&"  ".repeat(depth));
                out.push(c);
            }
            ',' => {
                out.push(c);
                out.push('\n');
                out.push_str(&"  ".repeat(depth));
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    out.push('\n');
    out
}

// ---- prompting

fn ask_line(prompt: &str) -> String {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

fn confirm(prompt: &str) -> bool {
    matches!(ask_line(&format!("{prompt} [y/N] ")).to_lowercase().as_str(), "y" | "yes")
}

struct Pick {
    agent: usize,
    entry: Entry,
    /// None: move the server into servers.json. Some(name): already served by the hub.
    served_as: Option<String>,
}

/// A name the hub and every tool accept: letters, digits, "-" and "_", not starting with "_".
fn hub_name(tool_name: &str) -> String {
    let mut out: String = tool_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    while out.starts_with('_') || out.starts_with('-') {
        out.remove(0);
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        out = "server".into();
    }
    out
}

fn selected_agents(o: &Options) -> Result<Vec<Box<dyn Agent>>, String> {
    let all = agents::all();
    if let Some(ids) = &o.agents {
        for id in ids {
            if !all.iter().any(|a| a.id() == id) {
                let known: Vec<&str> = all.iter().map(|a| a.id()).collect();
                return Err(format!("unknown agent '{id}' (known: {})", known.join(", ")));
            }
        }
        return Ok(all.into_iter().filter(|a| ids.iter().any(|i| i == a.id())).collect());
    }
    Ok(all.into_iter().filter(|a| a.detected()).collect())
}

pub fn init(o: Options) -> Result<(), String> {
    let agents = selected_agents(&o)?;
    if agents.is_empty() {
        return Err(t("対応するツールが見つかりませんでした", "no supported tool was found"));
    }
    let config = read_config()?;

    // list everything and number what can be picked
    let mut choices: Vec<Pick> = Vec::new();
    for (ai, agent) in agents.iter().enumerate() {
        println!("\n{} ({})", agent.label(), t("ユーザー単位の MCP", "user-level MCP servers"));
        let entries = match agent.entries() {
            Ok(e) => e,
            Err(e) => {
                println!("  {}: {e}", t("読めないため飛ばします", "skipped, cannot read"));
                continue;
            }
        };
        if entries.is_empty() {
            println!("  {}", t("（なし）", "(none)"));
        }
        for e in entries {
            let shown = e.display();
            match classify(&e) {
                Class::Candidate => {
                    choices.push(Pick { agent: ai, entry: e.clone(), served_as: None });
                    println!("  [{:>2}] {:<16} {}", choices.len(), e.name, shown);
                }
                Class::Discouraged(why) => {
                    choices.push(Pick { agent: ai, entry: e.clone(), served_as: None });
                    println!("  [{:>2}] {:<16} {}\n       {}: {why}", choices.len(), e.name, shown, t("非推奨", "not recommended"));
                }
                Class::OldBridge(name) => {
                    choices.push(Pick { agent: ai, entry: e.clone(), served_as: Some(name) });
                    println!(
                        "  [{:>2}] {:<16} {}",
                        choices.len(),
                        e.name,
                        t("nc で lazyhub に接続中 → lazyhub connect に切り替えると自動で再接続する", "uses nc; switch to `lazyhub connect` to reconnect automatically")
                    );
                }
                Class::Done => println!("   --  {:<16} {}", e.name, t("lazyhub 経由（変更なし）", "already uses lazyhub")),
                Class::Unsupported(why) => println!("   --  {:<16} {}: {why}", e.name, t("移せない", "cannot move")),
            }
        }
    }
    if choices.is_empty() {
        println!("\n{}", t("移せる MCP サーバーはありませんでした。", "There is nothing to move."));
        return Ok(());
    }

    // pick
    let picked: Vec<&Pick> = match &o.servers {
        Some(names) => {
            for n in names {
                if !choices.iter().any(|c| &c.entry.name == n) {
                    return Err(format!("{}: {n}", t("選べないサーバーです", "not a server that can be picked")));
                }
            }
            choices.iter().filter(|c| names.contains(&c.entry.name)).collect()
        }
        None => {
            if !io::stdin().is_terminal() {
                return Err(t("選ぶには端末から実行するか、--servers a,b で指定してください", "run this in a terminal to pick, or pass --servers a,b"));
            }
            let line = ask_line(&format!(
                "\n{}",
                t("lazyhub に移す番号をスペース区切りで入力（空なら中止）: ", "Numbers to move to lazyhub, separated by spaces (empty to cancel): ")
            ));
            let mut out = Vec::new();
            for tok in line.split(|c: char| c == ' ' || c == ',').filter(|s| !s.is_empty()) {
                match tok.parse::<usize>().ok().and_then(|i| i.checked_sub(1)).and_then(|i| choices.get(i)) {
                    Some(c) => out.push(c),
                    None => return Err(format!("{}: {tok}", t("番号が正しくありません", "not a valid number"))),
                }
            }
            out
        }
    };
    if picked.is_empty() {
        println!("{}", t("何も変更しませんでした。", "Nothing was changed."));
        return Ok(());
    }

    // check servers.json before changing anything
    let mut servers = config.servers.clone();
    let mut added: Vec<String> = Vec::new();
    let mut added_from: Vec<String> = Vec::new(); // which tool each added name came from
    let mut hub_names: Vec<String> = Vec::new(); // parallel to `picked`
    let mut reused: Vec<String> = Vec::new(); // servers.json entries used as they are
    for p in &picked {
        if let Some(served) = &p.served_as {
            hub_names.push(served.clone());
            continue;
        }
        let spec = p.entry.hub_spec();
        let from = agents[p.agent].label();
        let name = hub_name(&p.entry.name);
        hub_names.push(name.clone());
        match servers.get(&name) {
            Some(existing) if json::equal(existing, &spec.raw()) => {}
            Some(_) => {
                let other = added.iter().position(|n| *n == name).map(|i| added_from[i].clone());
                if other.is_none() && o.use_existing {
                    // keep the hub's definition and point this tool at it
                    reused.push(name.clone());
                    continue;
                }
                return Err(match other {
                    Some(other) => format!(
                        "{}'{}' {} {other} {} {from}{}",
                        t("", "the "),
                        p.entry.name,
                        t("は", "server differs between"),
                        t("と", "and"),
                        t(" で中身が違います。どちらかの名前を変えてから実行してください", "; rename one of them first")
                    ),
                    None => format!(
                        "{}'{}' {} {} {}",
                        t("", "the "),
                        p.entry.name,
                        t("は servers.json にある同じ名前のサーバーと中身が違います:", "server differs from the one with the same name in"),
                        paths().config.display(),
                        t(
                            "（lazyhub にある方を使うなら --use-existing を付けてください。別のものなら名前を変えてください）",
                            "(add --use-existing to use the one lazyhub already has, or rename one of them)"
                        )
                    ),
                });
            }
            None => {
                servers = servers.with(&name, spec.raw());
                added.push(name);
                added_from.push(from.to_string());
            }
        }
    }

    // plan
    let bin = service::bin_path();
    println!("\n{}", t("次のように変更します:", "This will:"));
    if !added.is_empty() {
        println!("  - {} {}: {}", paths().config.display(), t("に追加", "gets"), added.join(", "));
    }
    if !reused.is_empty() {
        println!("  - {}: {}", t("lazyhub にある定義をそのまま使う", "use the definition lazyhub already has"), reused.join(", "));
    }
    let registered = service::is_registered();
    println!(
        "  - {}",
        if registered {
            t(&format!("{} を入れ替え、ログイン時の起動を登録し直して hub を再起動（lazyhub connect のセッションは自動で再接続）", bin.display()), &format!("install {}, register it again and restart the hub (lazyhub connect sessions reconnect by themselves)", bin.display()))
        } else {
            t(&format!("{} に入れ、ログイン時に hub を起動するよう登録", bin.display()), &format!("install {} and start the hub at login", bin.display()))
        }
    );
    for (p, hub) in picked.iter().zip(&hub_names) {
        println!("  - {}: {} → {} connect {}", agents[p.agent].label(), p.entry.name, bin.display(), hub);
    }
    println!(
        "  - {}",
        t(
            "開いているセッションでは、/mcp からつなぎ直すと切り替わります",
            "open sessions switch over after reconnecting with /mcp"
        )
    );
    if o.dry_run {
        println!("\n{}", t("--dry-run のため、何も変更していません。", "--dry-run: nothing was changed."));
        return Ok(());
    }
    if !o.yes && !(io::stdin().is_terminal() && confirm(&t("\n実行しますか？", "\nProceed?"))) {
        println!("{}", t("中止しました。", "Cancelled."));
        return Ok(());
    }

    // 1. servers.json (keep the old text to put back if the hub does not come up)
    let old_config = fs::read(&paths().config).ok();
    if !added.is_empty() {
        write_config(&Config { servers, ..config })?;
    }
    // 2. the hub, so the new registrations work as soon as they are written
    // register even when already registered: an older setup may start a binary elsewhere
    let started = service::install_binary().and_then(|bin| service::register(&bin).map(|_| bin));
    let bin = match started {
        Ok(bin) => bin,
        Err(e) => {
            if !added.is_empty() {
                match &old_config {
                    Some(text) => {
                        let _ = write_private(&paths().config, &String::from_utf8_lossy(text));
                    }
                    None => {
                        let _ = fs::remove_file(&paths().config);
                    }
                }
                if registered {
                    let _ = service::restart();
                }
            }
            return Err(format!(
                "{e}. {}",
                t(
                    "servers.json は元に戻し、ツールの登録は変えていません",
                    "servers.json was put back and no tool was changed"
                )
            ));
        }
    };
    // 3. the tools, keeping the originals for uninstall
    let mut backup = read_backup();
    for (p, hub) in picked.iter().zip(&hub_names) {
        let agent = &agents[p.agent];
        let mut saved = backup.obj(agent.id());
        if !saved.has(&p.entry.name) {
            saved = saved.with(&p.entry.name, p.entry.spec.raw());
            backup = backup.with(agent.id(), saved.raw());
            write_backup(&backup)?;
        }
        if let Err(e) = agent.point_to_hub(&p.entry.name, hub, &bin) {
            return Err(match agent.restore(&p.entry) {
                Ok(()) => {
                    // the original is back, so it no longer needs restoring later
                    let saved = backup.obj(agent.id());
                    let kept = Obj(saved.0.into_iter().filter(|(n, _)| *n != p.entry.name).collect());
                    backup = backup.with(agent.id(), kept.raw());
                    let _ = write_backup(&backup);
                    format!("{}: {} ({e}). {}", agent.label(), p.entry.name, t("この登録は元に戻しました", "this registration was put back"))
                }
                Err(e2) => format!(
                    "{}: {} ({e}). {} ({e2}). {} {}",
                    agent.label(),
                    p.entry.name,
                    t("元に戻すこともできませんでした", "putting it back failed too"),
                    t("元の登録はここに残っています:", "the original registration is kept in"),
                    backup_path().display()
                ),
            });
        }
        println!("  {} {}: {}", t("切り替え済み", "switched"), agent.label(), p.entry.name);
    }
    println!("\n{}", t("完了しました。状態は `lazyhub status` で確かめられます。", "Done. Check with `lazyhub status`."));
    Ok(())
}

pub fn uninstall(o: Options) -> Result<(), String> {
    let backup = read_backup();
    let all = agents::all();
    let mut plan: Vec<(&Box<dyn Agent>, Entry)> = Vec::new();
    for (id, raw) in &backup.0 {
        let Some(agent) = all.iter().find(|a| a.id() == id) else { continue };
        for (name, spec) in Obj::parse(raw).unwrap_or_default().0 {
            // the backup file is indented for people; drop that whitespace so the entry can be
            // passed on a command line (Windows refuses line breaks in .cmd arguments)
            if let Some(spec) = Obj::parse(&json::compact(&spec)) {
                plan.push((agent, Entry::new(name, spec)));
            }
        }
    }
    println!("{}", t("次のように元に戻します:", "This will:"));
    for (agent, e) in &plan {
        let place = e.spec.str("_file").map(|f| format!(" ({f})")).unwrap_or_default();
        println!("  - {}: {}{place} → {}", agent.label(), e.name, e.display());
    }
    println!("  - {}", t("hub を止め、ログイン時の起動の登録を外す", "stop the hub and remove the login registration"));
    println!("  - {} {} / {}", t("設定とログは残します:", "the config and logs stay:"), paths().config.display(), paths().state.display());
    if o.dry_run {
        println!("\n{}", t("--dry-run のため、何も変更していません。", "--dry-run: nothing was changed."));
        return Ok(());
    }
    if !o.yes && !(io::stdin().is_terminal() && confirm(&t("\n実行しますか？", "\nProceed?"))) {
        println!("{}", t("中止しました。", "Cancelled."));
        return Ok(());
    }
    let mut failed: Vec<(String, String)> = Vec::new(); // (agent id, name)
    for (agent, e) in &plan {
        // leave alone what the user removed or changed after init
        let current = agent.current(e).ok().flatten();
        match current {
            None => {
                println!("  {} {}: {}", t("削除されていたので戻さない", "removed since init; left out"), agent.label(), e.name);
                continue;
            }
            Some(c) if hub_name_of_bridge(&c).is_none() => {
                println!("  {} {}: {}", t("変更されていたので戻さない", "changed since init; left as is"), agent.label(), e.name);
                continue;
            }
            Some(_) => {}
        }
        match agent.restore(e) {
            Ok(()) => println!("  {} {}: {}", t("元に戻した", "restored"), agent.label(), e.name),
            Err(err) => {
                println!("  {} {}: {} ({err})", t("戻せなかった", "could not restore"), agent.label(), e.name);
                failed.push((agent.id().to_string(), e.name.clone()));
            }
        }
    }
    if failed.is_empty() {
        service::unregister()?;
        let _ = fs::rename(backup_path(), backup_path().with_extension("json.restored"));
        println!("\n{}", t("元に戻しました。", "Done."));
        Ok(())
    } else {
        // keep only what is left to restore, and keep the hub running for those registrations
        let mut kept = Obj::default();
        for (id, raw) in &backup.0 {
            let left: Vec<(String, String)> = Obj::parse(raw)
                .unwrap_or_default()
                .0
                .into_iter()
                .filter(|(n, _)| failed.iter().any(|(fid, fname)| fid == id && fname == n))
                .collect();
            if !left.is_empty() {
                kept.0.push((id.clone(), Obj(left).raw()));
            }
        }
        let _ = write_backup(&kept);
        let names: Vec<String> = failed.iter().map(|(_, n)| n.clone()).collect();
        Err(format!(
            "{}: {}. {}",
            t("戻せなかった登録があります", "some registrations were not restored"),
            names.join(", "),
            t("それらが使えるよう hub は動かしたままにしました", "the hub keeps running so they still work")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(spec: &str) -> Entry {
        Entry::new("x".into(), Obj::parse(spec).unwrap())
    }

    fn kind(spec: &str) -> &'static str {
        match classify(&entry(spec)) {
            Class::Candidate => "candidate",
            Class::Discouraged(_) => "discouraged",
            Class::OldBridge(_) => "old-bridge",
            Class::Done => "done",
            Class::Unsupported(_) => "unsupported",
        }
    }

    #[test]
    fn classifies_registrations() {
        assert_eq!(kind(r#"{"command":"npx","args":["-y","@upstash/context7-mcp@4.9.7"]}"#), "candidate");
        assert_eq!(kind(r#"{"type":"local","command":"uvx","args":["mcp-for-blender==2.3.3"]}"#), "candidate");
        assert_eq!(kind(r#"{"transport":{"type":"stdio","command":"node","args":["/abs/server.js"]}}"#), "candidate");
        assert_eq!(kind(r#"{"command":"npx","args":["@playwright/mcp@0.0.40"]}"#), "discouraged");
        assert_eq!(kind(r#"{"command":"node","args":["./server.js"]}"#), "discouraged");
        assert_eq!(kind(r#"{"command":"node","args":["/s.js"],"cwd":"sub"}"#), "discouraged");
        assert_eq!(kind(r#"{"command":"node","args":["/s.js"],"env":{"T":"${TOKEN}"}}"#), "discouraged");
        assert_eq!(kind(r#"{"command":"node","args":["/s.js"],"env_vars":["TOKEN"]}"#), "discouraged");
        assert_eq!(kind(r#"{"type":"http","url":"https://e.com/mcp"}"#), "unsupported");
        assert_eq!(kind(r#"{"serverUrl":"https://e.com/mcp"}"#), "unsupported");
        assert_eq!(kind(r#"{"transport":"streamable-http","url":"https://e.com"}"#), "unsupported");
        assert_eq!(kind(r#"{"type":"stdio"}"#), "unsupported");
        assert_eq!(kind(r#"{"command":"/home/u/.mcp-lazyhub/bin/lazyhub","args":["connect","x"]}"#), "done");
        assert_eq!(kind(r#"{"command":"C:\\Users\\u\\AppData\\Local\\mcp-lazyhub\\bin\\lazyhub.exe","args":["connect","x"]}"#), "done");
        assert_eq!(kind(r#"{"command":"/usr/bin/nc","args":["-U","/home/u/.mcp-lazyhub/sock/x.sock"]}"#), "old-bridge");
    }

    #[test]
    fn pretty_output_parses_back() {
        let raw = r#"{"a":{"b":[1,{"c":"d,e:{"}],"e":{}},"f":[]}"#;
        let p = pretty(raw);
        assert!(json::valid(&p));
        assert!(json::equal(raw, &p));
    }
}
