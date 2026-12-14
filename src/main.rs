//! Share one lazily started stdio MCP server across every session.
//!
//!   lazyhub serve           run the hub
//!   lazyhub connect NAME    bridge stdio to the hub (use this as the MCP command)
//!   lazyhub status          show each server and its sessions
//!   lazyhub claude-config   print `claude mcp add` commands for the configured servers
//!
//! Uses only the Rust standard library.

mod agents;
mod connect;
mod init;
mod json;
mod service;
mod sys;
mod toml;

use json::{decode_str, encode_str, Obj};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{exit, Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const USAGE: &str = "Share one lazily started stdio MCP server across every session.

  lazyhub init            move MCP servers of your AI tools to the hub (--dry-run to preview)
  lazyhub uninstall       put the original MCP registrations back and stop the hub
  lazyhub setup           install this binary and start the hub at login
  lazyhub update          install this (newer) binary and restart the hub
  lazyhub status          show the hub version and each server
  lazyhub teardown        stop the hub and remove the login registration
  lazyhub serve           run the hub in the foreground
  lazyhub connect NAME    bridge stdio to the hub (use this as the MCP command)
  lazyhub claude-config   print `claude mcp add` commands for the configured servers
  lazyhub --version       print the version";

const HUB_INFO: &str = concat!(r#"{"name":"mcp-lazyhub","version":""#, env!("CARGO_PKG_VERSION"), r#""}"#);
const PROTOCOL_VERSION: &str = "2025-11-25";
const CLIENT_CAPABILITIES: &str = r#"{"elicitation":{"form":{},"url":{}},"roots":{"listChanged":false}}"#;
const DEFAULT_IDLE_TIMEOUT: &str = "600";
const START_TIMEOUT: Duration = Duration::from_secs(60);
const RETRY_AFTER: Duration = Duration::from_secs(10);
const THREAD_STACK: usize = 256 * 1024;
/// Longest JSON-RPC line accepted; longer lines are dropped so one peer cannot exhaust memory.
const LINE_LIMIT: usize = 64 * 1024 * 1024;
/// Longest idleTimeout honoured (ten years); larger values mean "practically never".
const MAX_IDLE_SECS: f64 = 315_360_000.0;

const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;
const SERVER_ERROR: i32 = -32000;

fn list_kind(method: &str) -> Option<&'static str> {
    match method {
        "tools/list" => Some("tools"),
        "prompts/list" => Some("prompts"),
        "resources/list" | "resources/templates/list" => Some("resources"),
        _ => None,
    }
}

fn list_changed_kind(method: &str) -> Option<&'static str> {
    match method {
        "notifications/tools/list_changed" => Some("tools"),
        "notifications/prompts/list_changed" => Some("prompts"),
        "notifications/resources/list_changed" => Some("resources"),
        _ => None,
    }
}

fn is_task_method(method: &str) -> bool {
    matches!(method, "tasks/get" | "tasks/result" | "tasks/cancel")
}

// ---- paths

struct Paths {
    config: PathBuf,
    state: PathBuf,
    sock: PathBuf,
    cache: PathBuf,
    logs: PathBuf,
    endpoints: PathBuf,
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).map(PathBuf::from)
}

fn home_dir() -> PathBuf {
    env_path(if sys::WINDOWS { "USERPROFILE" } else { "HOME" }).unwrap_or_else(|| PathBuf::from("."))
}

fn paths() -> &'static Paths {
    static P: std::sync::OnceLock<Paths> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let home = env_path(if sys::WINDOWS { "USERPROFILE" } else { "HOME" }).unwrap_or_else(|| PathBuf::from("."));
        let (config_default, state_default) = if sys::WINDOWS {
            (
                env_path("APPDATA").unwrap_or_else(|| home.clone()).join("mcp-lazyhub").join("servers.json"),
                env_path("LOCALAPPDATA").unwrap_or_else(|| home.clone()).join("mcp-lazyhub"),
            )
        } else {
            let xdg = env_path("XDG_CONFIG_HOME").filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| home.join(".config"));
            (xdg.join("mcp-lazyhub").join("servers.json"), home.join(".mcp-lazyhub"))
        };
        let state = env_path("LAZYHUB_STATE_DIR").unwrap_or(state_default);
        Paths {
            config: env_path("LAZYHUB_CONFIG").unwrap_or(config_default),
            sock: state.join("sock"),
            cache: state.join("cache"),
            logs: state.join("logs"),
            endpoints: state.join("endpoints.json"),
            state,
        }
    })
}

// ---- logging

fn log(line: &str) {
    static LOG: Mutex<Option<File>> = Mutex::new(None);
    let line = format!("{} {}", sys::local_time(), line);
    let mut guard = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if io::IsTerminal::is_terminal(&io::stderr()) {
        eprintln!("{line}");
    }
    if guard.is_none() {
        let _ = fs::create_dir_all(&paths().logs);
        *guard = OpenOptions::new().create(true).append(true).open(paths().logs.join("hub.log")).ok();
    }
    if let Some(f) = guard.as_mut() {
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    exit(1);
}

// ---- JSON-RPC helpers

static IDS: AtomicU64 = AtomicU64::new(0);

fn next_hub_id() -> String {
    encode_str(&format!("hub-{}", IDS.fetch_add(1, Ordering::Relaxed) + 1))
}

fn kind_of(m: &Obj) -> &'static str {
    match (m.has("method"), m.has("id")) {
        (true, true) => "request",
        (true, false) => "notification",
        (false, true) => "response",
        _ => "",
    }
}

fn error_msg(id: &str, code: i32, message: &str) -> Obj {
    Obj(vec![
        ("jsonrpc".into(), "\"2.0\"".into()),
        ("id".into(), id.into()),
        ("error".into(), format!(r#"{{"code":{code},"message":{}}}"#, encode_str(message))),
    ])
}

fn result_msg(id: &str, result: &str) -> Obj {
    Obj(vec![("jsonrpc".into(), "\"2.0\"".into()), ("id".into(), id.into()), ("result".into(), result.into())])
}

fn notification(method: &str, params: Option<String>) -> Obj {
    let mut o = Obj(vec![("jsonrpc".into(), "\"2.0\"".into()), ("method".into(), encode_str(method))]);
    if let Some(p) = params {
        o.0.push(("params".into(), p));
    }
    o
}

/// Read one line (with its newline) into `buf`. A line longer than LINE_LIMIT is consumed and
/// dropped: `buf` is left empty and `true` is returned with it. Ok((0, _)) means end of input.
fn read_line_capped<R: BufRead>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<(usize, bool)> {
    buf.clear();
    let mut total = 0;
    let mut too_long = false;
    loop {
        let avail = r.fill_buf()?;
        if avail.is_empty() {
            return Ok((total, too_long));
        }
        let (chunk, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(i) => (&avail[..=i], true),
            None => (avail, false),
        };
        let n = chunk.len();
        if !too_long && buf.len() + n <= LINE_LIMIT {
            buf.extend_from_slice(chunk);
        } else {
            too_long = true;
            buf.clear();
        }
        r.consume(n);
        total += n;
        if done {
            return Ok((total, too_long));
        }
    }
}

fn parse_line(line: &[u8]) -> Option<Obj> {
    let text = std::str::from_utf8(line).ok()?;
    let text = text.trim_end_matches(['\n', '\r']);
    Obj::parse(text)
}

// ---- connections (Unix socket or TCP)

/// One connection. Clones share the same socket (no duplicated file descriptor), so the
/// reading and the writing thread of a session cost one descriptor between them.
#[derive(Clone)]
enum Conn {
    Tcp(Arc<TcpStream>),
    #[cfg(unix)]
    Unix(Arc<std::os::unix::net::UnixStream>),
}

impl Conn {
    fn tcp(s: TcpStream) -> Conn {
        Conn::Tcp(Arc::new(s))
    }
    #[cfg(unix)]
    fn unix(s: std::os::unix::net::UnixStream) -> Conn {
        Conn::Unix(Arc::new(s))
    }
    fn try_clone(&self) -> io::Result<Conn> {
        Ok(self.clone())
    }
    fn set_read_timeout(&self, t: Option<Duration>) {
        let _ = match self {
            Conn::Tcp(s) => s.set_read_timeout(t),
            #[cfg(unix)]
            Conn::Unix(s) => s.set_read_timeout(t),
        };
    }
    fn shutdown(&self, how: Shutdown) {
        let _ = match self {
            Conn::Tcp(s) => s.shutdown(how),
            #[cfg(unix)]
            Conn::Unix(s) => s.shutdown(how),
        };
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Tcp(s) => (&**s).read(buf),
            #[cfg(unix)]
            Conn::Unix(s) => (&**s).read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Tcp(s) => (&**s).write(buf),
            #[cfg(unix)]
            Conn::Unix(s) => (&**s).write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Run a command to completion like `Command::output`, but give up after `limit`: a tool CLI
/// that waits for something (a prompt, the network) must not hang `lazyhub init` forever.
/// The command should have been prepared with `sys::detach`, so its whole tree can be killed.
fn output_within(cmd: &mut Command, limit: Duration) -> io::Result<std::process::Output> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let out_t = thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        v
    });
    let err_t = thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err.read_to_end(&mut v);
        v
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            sys::kill_tree(child.id());
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("no answer within {} s", limit.as_secs())));
        }
        thread::sleep(Duration::from_millis(50));
    };
    Ok(std::process::Output { status, stdout: out_t.join().unwrap_or_default(), stderr: err_t.join().unwrap_or_default() })
}

fn spawn<F: FnOnce() + Send + 'static>(f: F) {
    let _ = thread::Builder::new().stack_size(THREAD_STACK).spawn(f);
}

// ---- sessions

enum Out {
    Line(Vec<u8>),
    Close,
}

struct Session {
    tx: Mutex<Sender<Out>>,
    ready: AtomicBool,
    closed: AtomicBool,
}

type Sess = Arc<Session>;

impl Session {
    fn new(conn: Conn) -> Sess {
        let (tx, rx) = mpsc::channel::<Out>();
        let s = Arc::new(Session {
            tx: Mutex::new(tx),
            ready: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&s);
        spawn(move || {
            let mut conn = conn;
            let mut failed = false;
            while let Ok(out) = rx.recv() {
                match out {
                    Out::Line(b) if !failed => {
                        if conn.write_all(&b).is_err() {
                            failed = true;
                            if let Some(s) = weak.upgrade() {
                                s.closed.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                    Out::Line(_) => {}
                    Out::Close => break,
                }
            }
            conn.shutdown(Shutdown::Both);
        });
        s
    }

    fn send(&self, m: &Obj) {
        if !self.closed.load(Ordering::SeqCst) {
            let _ = self.tx.lock().unwrap().send(Out::Line(m.line()));
        }
    }

    fn close(&self) {
        let _ = self.tx.lock().unwrap().send(Out::Close);
    }
}

fn same(a: &Sess, b: &Sess) -> bool {
    Arc::ptr_eq(a, b)
}

// ---- backend process

struct Proc {
    pid: u32,
    stdin: Mutex<Option<Sender<Option<Vec<u8>>>>>,
    exited: AtomicBool,
    code: AtomicI32,
    done: (Mutex<bool>, Condvar),
}

impl Proc {
    fn write(&self, line: Vec<u8>) -> bool {
        match self.stdin.lock().unwrap().as_ref() {
            Some(tx) => tx.send(Some(line)).is_ok(),
            None => false,
        }
    }
    fn close_stdin(&self) {
        if let Some(tx) = self.stdin.lock().unwrap().take() {
            let _ = tx.send(None);
        }
    }
    fn wait(&self, timeout: Option<Duration>) -> bool {
        let (lock, cv) = &self.done;
        let mut done = lock.lock().unwrap();
        let deadline = timeout.map(|t| Instant::now() + t);
        while !*done {
            match deadline {
                None => done = cv.wait(done).unwrap(),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return false;
                    }
                    done = cv.wait_timeout(done, d - now).unwrap().0;
                }
            }
        }
        true
    }
}

struct Pending {
    session: Sess,
    id: String,
    method: String,
    /// a list request without a cursor: its reply is the first page and may be cached
    cacheable: bool,
}

#[derive(Clone, Default)]
struct Cache {
    fingerprint: String,
    initialize: Option<String>,
    lists: Vec<(String, String)>,
}

impl Cache {
    fn list(&self, method: &str) -> Option<&String> {
        self.lists.iter().find(|(m, _)| m == method).map(|(_, v)| v)
    }
    fn set_list(&mut self, method: &str, value: String) {
        self.lists.retain(|(m, _)| m != method);
        self.lists.push((method.to_string(), value));
    }
}

#[derive(Default)]
struct State {
    cache: Cache,
    sessions: Vec<Sess>,
    proc: Option<Arc<Proc>>,
    ready: bool,
    starts: u64,
    failure: Option<(Instant, String)>,
    last_used: Option<Instant>,
    idle_running: bool,
    pending: HashMap<String, Pending>,           // server id -> request
    waiters: HashMap<String, Sender<Obj>>,       // server id -> hub's own request
    reverse: HashMap<String, (Sess, String)>,    // hub id -> (session, server id)
    tokens: HashMap<String, (Sess, String)>,     // hub progress token -> (session, token)
    token_of: HashMap<String, String>,           // server id -> hub progress token
    elicitations: HashMap<String, Sess>,         // url elicitation id -> session
    subscriptions: Vec<(String, Vec<Sess>)>,     // resource uri -> sessions
    tasks: HashMap<String, Sess>,                // task id -> session
    live_tasks: HashMap<String, Option<String>>, // unfinished task id -> its hub progress token
}

impl State {
    fn running(&self) -> bool {
        self.proc.as_ref().is_some_and(|p| !p.exited.load(Ordering::SeqCst))
    }
    fn write(&self, name: &str, m: &Obj) -> Result<(), String> {
        match self.proc.as_ref() {
            Some(p) if !p.exited.load(Ordering::SeqCst) && p.write(m.line()) => Ok(()),
            _ => Err(format!("{name} is not running")),
        }
    }
    fn clear_tables(&mut self) {
        self.pending.clear();
        self.waiters.clear();
        self.reverse.clear();
        self.tokens.clear();
        self.token_of.clear();
        self.elicitations.clear();
        self.tasks.clear();
        self.live_tasks.clear();
    }
    /// Forget a task once it reaches a terminal status, releasing its progress token.
    fn task_status(&mut self, task_id: &str, status: Option<String>) {
        if matches!(status.as_deref(), Some("completed" | "failed" | "cancelled")) {
            if let Some(Some(tok)) = self.live_tasks.remove(task_id) {
                self.tokens.remove(&tok);
            }
        }
    }
    fn busy_sessions(&self) -> Vec<Sess> {
        let mut out: Vec<Sess> = Vec::new();
        for p in self.pending.values() {
            if !p.session.closed.load(Ordering::SeqCst) && !out.iter().any(|s| same(s, &p.session)) {
                out.push(p.session.clone());
            }
        }
        out
    }
    fn subscribers(&mut self, uri: &str) -> Option<&mut Vec<Sess>> {
        self.subscriptions.iter_mut().find(|(u, _)| u == uri).map(|(_, v)| v)
    }
}

struct Server {
    name: String,
    command: Vec<String>,
    env: Vec<(String, String)>,
    cwd: Option<String>,
    capabilities: String,
    idle_raw: String,
    idle: Duration,
    cache_path: PathBuf,
    state: Mutex<State>,
    start_lock: Mutex<()>,
}

fn fnv(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

impl Server {
    fn new(name: &str, spec: &Obj) -> Arc<Server> {
        let mut command = vec![spec.str("command").unwrap_or_default()];
        for a in spec.get("args").and_then(json::items).unwrap_or_default() {
            command.push(decode_str(&a).unwrap_or_default());
        }
        let env: Vec<(String, String)> = Obj::parse_or_empty(spec.get("env"))
            .0
            .into_iter()
            .map(|(k, v)| (k, decode_str(&v).unwrap_or_default()))
            .collect();
        let cwd = spec.str("cwd");
        let capabilities = spec.get("capabilities").unwrap_or(CLIENT_CAPABILITIES).to_string();
        let idle_raw = spec.get("idleTimeout").map(str::trim).unwrap_or(DEFAULT_IDLE_TIMEOUT).to_string();
        let idle_secs = idle_raw.parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(600.0);
        let idle = Duration::from_secs_f64(idle_secs.clamp(0.0, MAX_IDLE_SECS));
        let server = Server {
            name: name.to_string(),
            command,
            env,
            cwd,
            capabilities,
            idle_raw,
            idle,
            cache_path: paths().cache.join(format!("{name}.json")),
            state: Mutex::new(State::default()),
            start_lock: Mutex::new(()),
        };
        let cache = server.load_cache();
        server.lock().cache = cache;
        Arc::new(server)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fingerprint(&self) -> String {
        let cmd: Vec<String> = self.command.iter().map(|c| encode_str(c)).collect();
        let mut env = self.env.clone();
        env.sort();
        let env: Vec<String> = env.iter().map(|(k, v)| format!("{}:{}", encode_str(k), encode_str(v))).collect();
        let cwd = self.cwd.as_deref().map(encode_str).unwrap_or_else(|| "null".into());
        let raw = format!("[[{}],{{{}}},{},{}]", cmd.join(","), env.join(","), cwd, json::key(&self.capabilities));
        fnv(raw.as_bytes())
    }

    fn load_cache(&self) -> Cache {
        let fp = self.fingerprint();
        if let Ok(text) = fs::read_to_string(&self.cache_path) {
            if let Some(o) = Obj::parse(&text) {
                if o.str("fingerprint").as_deref() == Some(fp.as_str()) {
                    let initialize = o.get("initialize").filter(|v| v.trim() != "null").map(str::to_string);
                    let lists = Obj::parse_or_empty(o.get("lists")).0;
                    return Cache { fingerprint: fp, initialize, lists };
                }
            }
        }
        Cache { fingerprint: fp, initialize: None, lists: Vec::new() }
    }

    fn save_cache(&self, cache: &Cache) {
        let _ = fs::create_dir_all(&paths().cache);
        let o = Obj(vec![
            ("fingerprint".into(), encode_str(&cache.fingerprint)),
            ("initialize".into(), cache.initialize.clone().unwrap_or_else(|| "null".into())),
            ("lists".into(), Obj(cache.lists.clone()).raw()),
        ]);
        let tmp = self.cache_path.with_extension("json.tmp");
        if fs::write(&tmp, o.raw()).is_ok() {
            let _ = fs::rename(&tmp, &self.cache_path);
        }
    }

    fn log_path(&self) -> PathBuf {
        paths().logs.join(format!("{}.log", self.name))
    }

    // ---- lifecycle

    fn ensure_started(self: &Arc<Self>) -> Result<(), String> {
        let _start = self.start_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let st = self.lock();
            if st.running() && st.ready {
                return Ok(());
            }
            if let Some((at, msg)) = &st.failure {
                if at.elapsed() < RETRY_AFTER {
                    return Err(msg.clone());
                }
            }
        }
        let result = self.start();
        let mut st = self.lock();
        match result {
            Ok(()) => {
                st.failure = None;
                Ok(())
            }
            Err(e) => {
                let message = format!("{}: {} (see {})", self.name, e, self.log_path().display());
                st.failure = Some((Instant::now(), message.clone()));
                drop(st);
                log(&format!("[{}] failed to start: {}", self.name, e));
                Err(message)
            }
        }
    }

    fn start(self: &Arc<Self>) -> Result<(), String> {
        let _ = fs::create_dir_all(&paths().logs);
        let stderr = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .map_err(|e| e.to_string())?;
        let mut cmd = Command::new(resolve(&self.command[0], self.path_env().as_deref()));
        cmd.args(&self.command[1..])
            .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr));
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        sys::detach(&mut cmd);
        let mut child: Child = cmd.spawn().map_err(|e| e.to_string())?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel::<Option<Vec<u8>>>();
        let proc = Arc::new(Proc {
            pid: child.id(),
            stdin: Mutex::new(Some(tx)),
            exited: AtomicBool::new(false),
            code: AtomicI32::new(0),
            done: (Mutex::new(false), Condvar::new()),
        });
        spawn(move || {
            let mut stdin = stdin;
            let mut failed = false;
            while let Ok(Some(line)) = rx.recv() {
                if !failed && stdin.write_all(&line).and_then(|_| stdin.flush()).is_err() {
                    failed = true;
                }
            }
            drop(stdin);
        });
        {
            let mut st = self.lock();
            st.proc = Some(proc.clone());
            st.ready = false;
            st.starts += 1;
        }
        let me = self.clone();
        let reader_proc = proc.clone();
        spawn(move || me.read(reader_proc, child, stdout));
        log(&format!("[{}] started pid {}", self.name, proc.pid));

        let params = format!(
            r#"{{"protocolVersion":{},"capabilities":{},"clientInfo":{}}}"#,
            encode_str(PROTOCOL_VERSION),
            self.capabilities,
            HUB_INFO
        );
        let response = match self.ask("initialize", &params) {
            Err(e) => error_msg("null", 0, &e),
            Ok(rx) => match rx.recv_timeout(START_TIMEOUT) {
                Ok(m) => m,
                Err(_) => {
                    let mut msg = String::from("initialize timed out");
                    if cfg!(target_os = "macos") {
                        // a privacy prompt (files on a removable volume, Documents, Desktop...)
                        // holds the server until someone answers it
                        msg.push_str(
                            "; on macOS, check for a permission dialog (for example access to a \
                             removable volume or the Documents folder) and answer it",
                        );
                    }
                    Obj(vec![("error".into(), format!(r#"{{"message":{}}}"#, encode_str(&msg)))])
                }
            },
        };
        if let Some(err) = response.get("error") {
            self.stop_now("initialize failed");
            let reason = Obj::parse_or_empty(Some(err)).str("message").unwrap_or_default();
            return Err(if proc.exited.load(Ordering::SeqCst) {
                format!("{} (exit code {})", reason, proc.code.load(Ordering::SeqCst))
            } else {
                reason
            });
        }

        let mut st = self.lock();
        st.write(&self.name, &notification("notifications/initialized", None))?;
        let result = response.get("result").unwrap_or("null").to_string();
        let previous = st.cache.initialize.clone();
        let changed = previous.as_ref().is_some_and(|p| !json::equal(p, &result));
        if previous.is_none() || changed {
            st.cache = Cache { fingerprint: self.fingerprint(), initialize: Some(result), lists: Vec::new() };
            self.save_cache(&st.cache);
        }
        st.ready = true;
        self.touch(&mut st);
        let uris: Vec<String> = st.subscriptions.iter().map(|(u, _)| u.clone()).collect();
        if changed {
            for kind in ["tools", "prompts", "resources"] {
                self.broadcast(&st, &notification(&format!("notifications/{kind}/list_changed"), None));
            }
        }
        drop(st);
        for uri in uris {
            let _ = self.ask("resources/subscribe", &format!(r#"{{"uri":{uri}}}"#));
        }
        Ok(())
    }

    fn path_env(&self) -> Option<String> {
        self.env
            .iter()
            .rev()
            .find(|(k, _)| if sys::WINDOWS { k.eq_ignore_ascii_case("PATH") } else { k == "PATH" })
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var("PATH").ok())
    }

    /// Send a request from the hub itself; the reply arrives on the returned channel.
    fn ask(&self, method: &str, params: &str) -> Result<Receiver<Obj>, String> {
        let id = next_hub_id();
        let (tx, rx) = mpsc::channel();
        let mut st = self.lock();
        st.waiters.insert(json::key(&id), tx);
        let m = Obj(vec![
            ("jsonrpc".into(), "\"2.0\"".into()),
            ("id".into(), id.clone()),
            ("method".into(), encode_str(method)),
            ("params".into(), params.to_string()),
        ]);
        if let Err(e) = st.write(&self.name, &m) {
            st.waiters.remove(&json::key(&id));
            return Err(e);
        }
        Ok(rx)
    }

    /// Stop the backend. Holds start_lock until it has exited, so a request arriving meanwhile
    /// waits and then starts a fresh one instead of running a second copy beside it.
    fn stop(&self, reason: &str) {
        let _start = self.start_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_now(reason);
    }

    /// Stop without taking start_lock (for callers that already hold it).
    fn stop_now(&self, reason: &str) {
        let proc = {
            let mut st = self.lock();
            match st.proc.clone() {
                Some(p) if !p.exited.load(Ordering::SeqCst) => {
                    log(&format!("[{}] stopping: {}", self.name, reason));
                    st.ready = false;
                    p
                }
                _ => return,
            }
        };
        proc.close_stdin();
        if !proc.wait(Some(Duration::from_secs(5))) {
            sys::kill_tree(proc.pid);
            proc.wait(None);
        }
    }

    fn touch(self: &Arc<Self>, st: &mut State) {
        st.last_used = Some(Instant::now());
        if !self.idle.is_zero() && !st.idle_running {
            st.idle_running = true;
            let me = self.clone();
            spawn(move || me.sleep_when_idle());
        }
    }

    fn sleep_when_idle(self: Arc<Self>) {
        loop {
            let mut st = self.lock();
            if !st.running() {
                st.idle_running = false;
                return;
            }
            let last = st.last_used.unwrap_or_else(Instant::now);
            let deadline = last.checked_add(self.idle).unwrap_or(last + Duration::from_secs(3600));
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                drop(st);
                thread::sleep(remaining);
            } else if !st.pending.is_empty()
                || !st.reverse.is_empty()
                || !st.subscriptions.is_empty()
                || !st.live_tasks.is_empty()
            {
                st.last_used = Some(Instant::now());
            } else {
                drop(st);
                // decide again under start_lock: a request may have come in meanwhile
                let _start = self.start_lock.lock().unwrap_or_else(|e| e.into_inner());
                let st = self.lock();
                let used = st.last_used.is_some_and(|t| t != last);
                let busy = !st.pending.is_empty()
                    || !st.reverse.is_empty()
                    || !st.subscriptions.is_empty()
                    || !st.live_tasks.is_empty();
                drop(st);
                if !used && !busy {
                    self.stop_now(&format!("idle for {}s", self.idle_raw));
                }
            }
        }
    }

    fn read(self: Arc<Self>, proc: Arc<Proc>, mut child: Child, stdout: std::process::ChildStdout) {
        let mut reader = BufReader::with_capacity(64 * 1024, stdout);
        let mut line = Vec::new();
        loop {
            match read_line_capped(&mut reader, &mut line) {
                Ok((0, _)) => break,
                Ok((_, true)) => log(&format!("[{}] dropped a line longer than {LINE_LIMIT} bytes", self.name)),
                Ok(_) => {
                    if let Some(m) = parse_line(&line) {
                        self.from_server(m);
                    }
                }
                Err(e) => {
                    log(&format!("[{}] read failed: {}", self.name, e));
                    break;
                }
            }
        }
        let code = match child.wait() {
            Ok(status) => exit_code(status),
            Err(_) => -1,
        };
        proc.code.store(code, Ordering::SeqCst);
        proc.exited.store(true, Ordering::SeqCst);
        proc.close_stdin();
        {
            let (lock, cv) = &proc.done;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let mut st = self.lock();
        if st.proc.as_ref().is_some_and(|p| Arc::ptr_eq(p, &proc)) {
            st.ready = false;
            log(&format!("[{}] exited with {}", self.name, code));
            self.abandon(&mut st, "MCP server exited");
        }
    }

    fn abandon(&self, st: &mut State, reason: &str) {
        let err = Obj(vec![("error".into(), format!(r#"{{"message":{}}}"#, encode_str(reason)))]);
        for tx in st.waiters.values() {
            let _ = tx.send(err.clone());
        }
        for p in st.pending.values() {
            p.session.send(&error_msg(&p.id, SERVER_ERROR, &format!("{}: {}", self.name, reason)));
        }
        // requests the backend sent to a session (elicitation...) will never get an answer now
        for (hub_id, (session, _)) in st.reverse.iter() {
            let params = format!(r#"{{"requestId":{hub_id},"reason":{}}}"#, encode_str(reason));
            session.send(&notification("notifications/cancelled", Some(params)));
        }
        st.clear_tables();
    }

    // ---- messages from the server

    fn from_server(self: &Arc<Self>, m: Obj) {
        let mut st = self.lock();
        match kind_of(&m) {
            "response" => self.server_response(&mut st, m),
            "request" => self.server_request(&mut st, m),
            "notification" => self.server_notification(&mut st, m),
            _ => {}
        }
    }

    fn server_response(self: &Arc<Self>, st: &mut State, mut m: Obj) {
        let id = json::key(m.get("id").unwrap_or("null"));
        if let Some(tx) = st.waiters.remove(&id) {
            let _ = tx.send(m);
            return;
        }
        let Some(p) = st.pending.remove(&id) else { return };
        let token = st.token_of.remove(&id);
        let result = m.get("result").and_then(Obj::parse);
        let task = result.as_ref().map(|r| r.obj("task")).unwrap_or_default();
        let new_task = task.get("taskId").filter(|t| json::truthy(Some(t))).map(json::key);
        match (&new_task, token) {
            (Some(task_id), token) => {
                st.tasks.insert(task_id.clone(), p.session.clone());
                st.live_tasks.insert(task_id.clone(), token);
                st.task_status(task_id, task.str("status"));
            }
            (None, Some(tok)) => {
                st.tokens.remove(&tok);
            }
            (None, None) => {}
        }
        if matches!(p.method.as_str(), "tasks/get" | "tasks/cancel") {
            if let Some(r) = &result {
                if let Some(task_id) = r.get("taskId").map(json::key) {
                    st.task_status(&task_id, r.str("status"));
                }
            }
        }
        if let Some(result) = result {
            if p.method == "tasks/list" {
                let owned: Vec<String> = result
                    .get("tasks")
                    .and_then(json::items)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| {
                        let id = Obj::parse_or_empty(Some(t)).get("taskId").map(json::key).unwrap_or_default();
                        st.tasks.get(&id).is_some_and(|s| same(s, &p.session))
                    })
                    .collect();
                m = m.with("result", result.with("tasks", format!("[{}]", owned.join(","))).raw());
            }
            // only a complete list (asked without a cursor, answered without one) is cached
            if p.cacheable && !json::truthy(result.get("nextCursor")) {
                st.cache.set_list(&p.method, m.get("result").unwrap().to_string());
                self.save_cache(&st.cache);
            }
        }
        self.touch(st);
        p.session.send(&m.with("id", p.id.clone()));
    }

    fn server_request(&self, st: &mut State, m: Obj) {
        let id = m.get("id").unwrap_or("null").to_string();
        if m.str("method").as_deref() == Some("ping") {
            let _ = st.write(&self.name, &result_msg(&id, "{}"));
            return;
        }
        let Some(session) = self.session_to_ask(st) else {
            let _ = st.write(&self.name, &error_msg(&id, INTERNAL_ERROR, "mcp-lazyhub: no single session to ask"));
            return;
        };
        let hub_id = next_hub_id();
        st.reverse.insert(json::key(&hub_id), (session.clone(), id));
        let params = m.obj("params");
        if json::truthy(params.get("elicitationId")) {
            st.elicitations.insert(json::key(params.get("elicitationId").unwrap()), session.clone());
        }
        session.send(&m.with("id", hub_id));
    }

    fn session_to_ask(&self, st: &State) -> Option<Sess> {
        let busy = st.busy_sessions();
        if busy.len() == 1 {
            return busy.into_iter().next();
        }
        let open: Vec<&Sess> = st.sessions.iter().filter(|s| !s.closed.load(Ordering::SeqCst)).collect();
        if busy.is_empty() && open.len() == 1 {
            return Some(open[0].clone());
        }
        None
    }

    fn server_notification(&self, st: &mut State, m: Obj) {
        let method = m.str("method").unwrap_or_default();
        let params = m.obj("params");
        match method.as_str() {
            "notifications/progress" => {
                let k = params.get("progressToken").map(json::key).unwrap_or_default();
                if let Some((session, token)) = st.tokens.get(&k) {
                    session.send(&m.with("params", params.with("progressToken", token.clone()).raw()));
                }
                return;
            }
            "notifications/cancelled" => {
                let want = params.get("requestId").map(json::key);
                let hits: Vec<String> = st
                    .reverse
                    .iter()
                    .filter(|(_, (_, sid))| Some(json::key(sid)) == want)
                    .map(|(h, _)| h.clone())
                    .collect();
                for hub_id in hits {
                    if let Some((session, _)) = st.reverse.remove(&hub_id) {
                        session.send(&m.with("params", params.with("requestId", hub_id).raw()));
                    }
                }
                return;
            }
            "notifications/resources/updated" => {
                let uri = params.get("uri").map(json::key).unwrap_or_default();
                if let Some(subs) = st.subscribers(&uri) {
                    for s in subs.iter() {
                        s.send(&m);
                    }
                }
                return;
            }
            "notifications/tasks/status" => {
                let k = params.get("taskId").map(json::key).unwrap_or_default();
                if let Some(s) = st.tasks.get(&k) {
                    s.send(&m);
                }
                st.task_status(&k, params.str("status"));
                return;
            }
            "notifications/message" => {
                let busy = st.busy_sessions();
                if busy.len() == 1 {
                    busy[0].send(&m);
                    return;
                }
            }
            "notifications/elicitation/complete" => {
                let k = params.get("elicitationId").map(json::key).unwrap_or_default();
                if let Some(s) = st.elicitations.remove(&k) {
                    s.send(&m);
                }
                return;
            }
            _ => {}
        }
        if let Some(kind) = list_changed_kind(&method) {
            st.cache.lists.retain(|(lm, _)| list_kind(lm) != Some(kind));
            self.save_cache(&st.cache);
        }
        self.broadcast(st, &m);
    }

    fn broadcast(&self, st: &State, m: &Obj) {
        for s in &st.sessions {
            if s.ready.load(Ordering::SeqCst) {
                s.send(m);
            }
        }
    }

    // ---- messages from a session

    fn from_session(self: &Arc<Self>, session: &Sess, m: Obj) {
        match kind_of(&m) {
            "request" => self.session_request(session, m),
            "response" => {
                let mut st = self.lock();
                let k = json::key(m.get("id").unwrap_or("null"));
                if st.reverse.get(&k).is_some_and(|(owner, _)| same(owner, session)) {
                    let (_, server_id) = st.reverse.remove(&k).unwrap();
                    if st.running() {
                        let _ = st.write(&self.name, &m.with("id", server_id));
                    }
                }
            }
            "notification" => match m.str("method").as_deref() {
                Some("notifications/cancelled") => {
                    let mut st = self.lock();
                    let params = m.obj("params");
                    match params.get("requestId").filter(|r| r.trim() != "null") {
                        Some(req) => {
                            let req = req.to_string();
                            self.cancel(&mut st, session, Some(&req), Some(&params), None)
                        }
                        None => {} // a task cancellation or a malformed one: nothing to map
                    }
                }
                Some("notifications/progress") | Some("notifications/tasks/status") => {
                    let st = self.lock();
                    if st.running() {
                        let _ = st.write(&self.name, &m);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn session_request(self: &Arc<Self>, session: &Sess, m: Obj) {
        let method = m.str("method").unwrap_or_default();
        let req_id = m.get("id").unwrap_or("null").to_string();
        let params = m.obj("params");
        match method.as_str() {
            "server/discover" => {
                return session.send(&error_msg(&req_id, METHOD_NOT_FOUND, "Method not found: server/discover"))
            }
            "ping" | "logging/setLevel" => return session.send(&result_msg(&req_id, "{}")),
            "initialize" => return self.initialize(session, &req_id),
            _ => {}
        }
        {
            let mut st = self.lock();
            if is_task_method(&method) {
                let k = params.get("taskId").map(json::key).unwrap_or_default();
                if !st.tasks.get(&k).is_some_and(|s| same(s, session)) {
                    drop(st);
                    let shown = params.get("taskId").map(py_str).unwrap_or_else(|| "None".into());
                    return session.send(&error_msg(&req_id, INVALID_PARAMS, &format!("Task not found: {shown}")));
                }
            }
            if (method == "resources/subscribe" || method == "resources/unsubscribe")
                && self.subscription(&mut st, session, &m, &method)
            {
                return;
            }
            if method == "resources/unsubscribe" && !st.running() {
                // the backend is asleep and keeps no subscriptions; nothing to undo there
                drop(st);
                return session.send(&result_msg(&req_id, "{}"));
            }
            if list_kind(&method).is_some() && !json::truthy(params.get("cursor")) {
                if let Some(cached) = st.cache.list(&method).cloned() {
                    drop(st);
                    return session.send(&result_msg(&req_id, &cached));
                }
            }
        }

        let subscribing = method == "resources/subscribe";
        let sub_uri = params.get("uri").map(json::key).unwrap_or_else(|| "null".into());
        let undo_subscribe = |st: &mut State| {
            if subscribing {
                if let Some(subs) = st.subscribers(&sub_uri) {
                    subs.retain(|s| !same(s, session));
                }
                st.subscriptions.retain(|(_, subs)| !subs.is_empty());
            }
        };
        if let Err(e) = self.ensure_started() {
            undo_subscribe(&mut self.lock());
            return session.send(&error_msg(&req_id, SERVER_ERROR, &format!("mcp-lazyhub: {e}")));
        }
        let mut st = self.lock();
        if !(st.running() && st.ready) {
            undo_subscribe(&mut st);
            // the server stopped between ensure_started and here; report it instead of queueing
            drop(st);
            return session.send(&error_msg(&req_id, SERVER_ERROR, &format!("mcp-lazyhub: {} is not running", self.name)));
        }
        let server_id = next_hub_id();
        let sid = json::key(&server_id);
        let mut out = m.clone();
        let meta = params.obj("_meta");
        if let Some(tok) = meta.get("progressToken") {
            let hub_token = next_hub_id();
            st.tokens.insert(json::key(&hub_token), (session.clone(), tok.to_string()));
            st.token_of.insert(sid.clone(), json::key(&hub_token));
            out = out.with("params", params.with("_meta", meta.with("progressToken", hub_token).raw()).raw());
        }
        let cacheable = list_kind(&method).is_some() && !json::truthy(params.get("cursor"));
        st.pending.insert(sid.clone(), Pending { session: session.clone(), id: req_id.clone(), method, cacheable });
        self.touch(&mut st);
        if let Err(e) = st.write(&self.name, &out.with("id", server_id)) {
            undo_subscribe(&mut st);
            st.pending.remove(&sid);
            if let Some(tok) = st.token_of.remove(&sid) {
                st.tokens.remove(&tok);
            }
            drop(st);
            session.send(&error_msg(&req_id, SERVER_ERROR, &format!("mcp-lazyhub: {e}")));
        }
    }

    /// Handle (un)subscribe locally when another session already holds it. Returns true if handled.
    fn subscription(&self, st: &mut State, session: &Sess, m: &Obj, method: &str) -> bool {
        let uri = m.obj("params").get("uri").map(json::key).unwrap_or_else(|| "null".into());
        if st.subscribers(&uri).is_none() {
            st.subscriptions.push((uri.clone(), Vec::new()));
        }
        let subs = st.subscribers(&uri).unwrap();
        let already;
        if method == "resources/subscribe" {
            already = !subs.is_empty();
            if !subs.iter().any(|s| same(s, session)) {
                subs.push(session.clone());
            }
        } else {
            subs.retain(|s| !same(s, session));
            already = !subs.is_empty();
            if subs.is_empty() {
                st.subscriptions.retain(|(u, _)| u != &uri);
            }
        }
        if already {
            session.send(&result_msg(m.get("id").unwrap_or("null"), "{}"));
        }
        already
    }

    fn initialize(self: &Arc<Self>, session: &Sess, req_id: &str) {
        let cached = self.lock().cache.initialize.is_some();
        if !cached {
            if let Err(e) = self.ensure_started() {
                return session.send(&error_msg(req_id, SERVER_ERROR, &format!("mcp-lazyhub: {e}")));
            }
        }
        let st = self.lock();
        let init = st.cache.initialize.clone().unwrap_or_else(|| "null".into());
        session.send(&result_msg(req_id, &init));
        session.ready.store(true, Ordering::SeqCst);
    }

    fn cancel(&self, st: &mut State, session: &Sess, session_id: Option<&str>, params: Option<&Obj>, reason: Option<&str>) {
        let all = session_id.map_or(true, |s| s.trim() == "null");
        let want = session_id.map(json::key);
        let hits: Vec<String> = st
            .pending
            .iter()
            .filter(|(_, p)| same(&p.session, session) && (all || Some(json::key(&p.id)) == want))
            .map(|(k, _)| k.clone())
            .collect();
        for server_id in hits {
            st.pending.remove(&server_id);
            if let Some(tok) = st.token_of.remove(&server_id) {
                st.tokens.remove(&tok);
            }
            if st.running() {
                let mut note = params.cloned().unwrap_or_default().with("requestId", server_id.clone());
                if let Some(r) = reason {
                    note = note.with("reason", encode_str(r));
                }
                let _ = st.write(&self.name, &notification("notifications/cancelled", Some(note.raw())));
            }
        }
    }

    fn detach(&self, session: &Sess) {
        let mut st = self.lock();
        session.closed.store(true, Ordering::SeqCst);
        st.sessions.retain(|s| !same(s, session));
        self.cancel(&mut st, session, None, None, Some("session closed"));
        st.elicitations.retain(|_, s| !same(s, session));
        let gone: Vec<String> = st.tasks.iter().filter(|(_, s)| same(s, session)).map(|(k, _)| k.clone()).collect();
        for k in gone {
            st.tasks.remove(&k);
            if let Some(Some(tok)) = st.live_tasks.remove(&k) {
                st.tokens.remove(&tok);
            }
        }
        let mut emptied = Vec::new();
        for (uri, subs) in st.subscriptions.iter_mut() {
            subs.retain(|s| !same(s, session));
            if subs.is_empty() {
                emptied.push(uri.clone());
            }
        }
        st.subscriptions.retain(|(_, subs)| !subs.is_empty());
        let mut orphans = Vec::new();
        st.reverse.retain(|_, (s, server_id)| {
            if same(s, session) {
                orphans.push(server_id.clone());
                false
            } else {
                true
            }
        });
        if st.running() {
            for server_id in orphans {
                let _ = st.write(&self.name, &error_msg(&server_id, INTERNAL_ERROR, "session closed"));
            }
        }
        let running = st.running();
        drop(st);
        if running {
            for uri in emptied {
                let _ = self.ask("resources/unsubscribe", &format!(r#"{{"uri":{uri}}}"#));
            }
        }
    }

    fn status(&self) -> String {
        let st = self.lock();
        let running = st.running();
        let state = if !running {
            "sleeping"
        } else if st.ready {
            "running"
        } else {
            "starting"
        };
        let pid = if running { st.proc.as_ref().unwrap().pid.to_string() } else { "null".into() };
        format!(
            r#"{{"name":{},"state":"{}","running":{},"pid":{},"sessions":{},"inFlight":{},"starts":{}}}"#,
            encode_str(&self.name),
            state,
            running && st.ready,
            pid,
            st.sessions.len(),
            st.pending.len(),
            st.starts
        )
    }
}

/// Render a JSON value roughly the way Python's str() would inside an f-string.
fn py_str(raw: &str) -> String {
    match raw.trim() {
        "null" => "None".into(),
        "true" => "True".into(),
        "false" => "False".into(),
        t => decode_str(t).unwrap_or_else(|| t.to_string()),
    }
}

#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

#[cfg(windows)]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(-1)
}

// ---- command lookup (shutil.which)

fn resolve(command: &str, path: Option<&str>) -> String {
    which(command, path).unwrap_or_else(|| command.to_string())
}

fn which(command: &str, path: Option<&str>) -> Option<String> {
    let has_sep = command.contains('/') || (sys::WINDOWS && command.contains('\\'));
    let exts: Vec<String> = if sys::WINDOWS {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let list: Vec<String> = pathext.split(';').filter(|e| !e.is_empty()).map(|e| e.to_lowercase()).collect();
        if list.iter().any(|e| command.to_lowercase().ends_with(e)) {
            vec![String::new()]
        } else {
            list
        }
    } else {
        vec![String::new()]
    };
    let ok = |p: &Path| -> bool {
        let Ok(meta) = fs::metadata(p) else { return false };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        true
    };
    let try_base = |base: PathBuf| -> Option<String> {
        for ext in &exts {
            let p = PathBuf::from(format!("{}{}", base.display(), ext));
            if ok(&p) {
                return Some(p.display().to_string());
            }
        }
        None
    };
    if has_sep {
        return try_base(PathBuf::from(command));
    }
    let path = path.map(str::to_string)?;
    for dir in std::env::split_paths(&path) {
        let dir = if dir.as_os_str().is_empty() { PathBuf::from(".") } else { dir };
        if let Some(found) = try_base(dir.join(command)) {
            return Some(found);
        }
    }
    None
}

// ---- config

fn load_config() -> Vec<(String, Obj)> {
    let p = &paths().config;
    let bytes = match fs::read(p) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fail(&format!("config not found: {} (see examples/servers.json)", p.display()))
        }
        Err(e) => fail(&format!("{}: {}", p.display(), e)),
    };
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).to_string();
    if !json::valid(&text) {
        fail(&format!("{}: invalid JSON", p.display()));
    }
    let top = Obj::parse(&text).unwrap_or_default();
    let servers_raw = if json::truthy(top.get("servers")) { top.get("servers") } else { top.get("mcpServers") };
    let servers = servers_raw.and_then(Obj::parse).filter(|o| !o.0.is_empty());
    let Some(servers) = servers else {
        fail(&format!(r#"{}: expected {{"servers": {{"<name>": {{"command": ...}}}}}}"#, p.display()))
    };
    // a bad entry is reported and skipped, so one mistake does not take every server down
    let mut out = Vec::new();
    for (name, raw) in servers.0 {
        let stripped: String = name.chars().filter(|c| *c != '-' && *c != '_').collect();
        if name.starts_with('_') || stripped.is_empty() || !stripped.chars().all(char::is_alphanumeric) {
            let msg = format!("{}: skipped server '{}': use letters, digits, - and _ in names", p.display(), name);
            eprintln!("{msg}");
            log(&msg);
            continue;
        }
        let Some(spec) = Obj::parse(&raw).filter(|s| json::truthy(s.get("command"))) else {
            let msg = format!("{}: skipped server '{}': it has no command", p.display(), name);
            eprintln!("{msg}");
            log(&msg);
            continue;
        };
        out.push((name, spec));
    }
    if out.is_empty() {
        fail(&format!("{}: no usable server", p.display()));
    }
    out
}

// ---- endpoints

fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    if !sys::random_bytes(&mut buf) {
        fail("mcp-lazyhub: cannot read random bytes");
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

type Handler = Arc<dyn Fn(BufReader<Conn>, Conn) + Send + Sync>;

/// Listen for `name` and return the endpoint description written to endpoints.json.
fn listen_on(name: &str, handler: Handler, token: &str) -> io::Result<String> {
    #[cfg(unix)]
    if !sys::WINDOWS {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let path = paths().sock.join(format!("{name}.sock"));
        if fs::symlink_metadata(&path).is_ok() {
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        spawn(move || {
            for stream in listener.incoming().flatten() {
                let h = handler.clone();
                spawn(move || {
                    let conn = Conn::unix(stream);
                    h(BufReader::new(conn.clone()), conn);
                });
            }
        });
        return Ok(format!(r#"{{"unix":{}}}"#, encode_str(&path.display().to_string())));
    }
    let _ = name; // TCP endpoints are not named
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let token = token.to_string();
    spawn(move || {
        for stream in listener.incoming().flatten() {
            let h = handler.clone();
            let token = token.clone();
            spawn(move || {
                let conn = Conn::tcp(stream);
                conn.set_read_timeout(Some(Duration::from_secs(10)));
                let mut reader = BufReader::new(conn.clone());
                let mut line = String::new();
                let _ = reader.by_ref().take(4096).read_line(&mut line);
                conn.set_read_timeout(None);
                if ct_eq(line.trim().as_bytes(), token.as_bytes()) {
                    h(reader, conn);
                } else {
                    conn.shutdown(Shutdown::Both);
                }
            });
        }
    });
    Ok(format!(r#"{{"tcp":["127.0.0.1",{port}]}}"#))
}

fn write_private(path: &Path, data: &str) -> io::Result<()> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path = real.as_path();
    let tmp = path.with_extension("json.tmp");
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(data.as_bytes())?;
    drop(f);
    fs::rename(&tmp, path)
}

fn serve() {
    if hub_is_running() {
        fail(&format!("mcp-lazyhub is already running (state: {})", paths().state.display()));
    }
    let servers: Vec<Arc<Server>> = load_config().iter().map(|(n, s)| Server::new(n, s)).collect();
    for s in &servers {
        if which(&s.command[0], s.path_env().as_deref()).is_none() {
            log(&format!("[{}] warning: command not found: {}", s.name, s.command[0]));
        }
    }
    {
        let mut b = fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        let _ = b.create(&paths().sock);
    }
    let token = random_hex(32);
    sys::bind_children_to_hub();
    sys::install_stop_handler();
    let (old_limit, new_limit) = sys::raise_fd_limit();
    if new_limit > old_limit {
        log(&format!("open file limit raised from {old_limit} to {new_limit}"));
    }

    let mut server_eps = Vec::new();
    for s in &servers {
        let server = s.clone();
        let handler: Handler = Arc::new(move |mut reader: BufReader<Conn>, writer: Conn| {
            let session = Session::new(writer);
            server.lock().sessions.push(session.clone());
            let mut line = Vec::new();
            loop {
                match read_line_capped(&mut reader, &mut line) {
                    Ok((0, _)) | Err(_) => break,
                    Ok((_, true)) => log(&format!("[{}] dropped a line longer than {LINE_LIMIT} bytes from a session", server.name)),
                    Ok(_) => {
                        if let Some(m) = parse_line(&line) {
                            server.from_session(&session, m);
                        }
                    }
                }
            }
            server.detach(&session);
            session.close();
        });
        let ep = listen_on(&s.name, handler, &token)
            .unwrap_or_else(|e| fail(&format!("cannot listen for {}: {}", s.name, e)));
        server_eps.push((s.name.clone(), ep));
    }
    let all = servers.clone();
    // The control endpoint answers with the status. A client may first send one line:
    // "stop" asks the hub to shut down. Clients that send nothing get the status.
    let report: Handler = Arc::new(move |mut reader: BufReader<Conn>, mut writer: Conn| {
        reader.get_ref().set_read_timeout(Some(Duration::from_millis(300)));
        let mut line = String::new();
        let _ = reader.by_ref().take(64).read_line(&mut line);
        if line.trim() == "stop" {
            let _ = writer.write_all(b"{\"stopping\":true}\n");
            writer.shutdown(Shutdown::Both);
            sys::STOP.store(true, Ordering::SeqCst);
            return;
        }
        let st: Vec<String> = all.iter().map(|s| s.status()).collect();
        let _ = writer.write_all(
            format!("{{\"version\":{},\"servers\":[{}]}}\n", encode_str(service::VERSION), st.join(",")).as_bytes(),
        );
        writer.shutdown(Shutdown::Both);
    });
    let control = listen_on("_control", report, &token).unwrap_or_else(|e| fail(&format!("cannot listen: {e}")));
    let mut eps = Obj(vec![
        ("servers".into(), Obj(server_eps).raw()),
        ("control".into(), control),
    ]);
    if sys::WINDOWS {
        eps = eps.with("token", encode_str(&token));
    }
    if let Err(e) = write_private(&paths().endpoints, &eps.raw()) {
        fail(&format!("cannot write {}: {}", paths().endpoints.display(), e));
    }
    let names: Vec<&str> = servers.iter().map(|s| s.name.as_str()).collect();
    log(&format!("serving {}", names.join(", ")));

    while !sys::stopping() {
        thread::sleep(Duration::from_millis(200));
    }
    for s in &servers {
        s.stop("hub shutting down");
    }
    exit(0);
}

// ---- clients

fn read_endpoints() -> Option<Obj> {
    Obj::parse(&fs::read_to_string(&paths().endpoints).ok()?)
}

fn open_endpoint(ep: &Obj, token: Option<&str>) -> io::Result<Conn> {
    if let Some(path) = ep.str("unix") {
        #[cfg(unix)]
        return Ok(Conn::unix(std::os::unix::net::UnixStream::connect(path)?));
        #[cfg(not(unix))]
        {
            let _ = path;
            return Err(io::Error::new(io::ErrorKind::Unsupported, "unix sockets"));
        }
    }
    let tcp = ep.get("tcp").and_then(json::items).unwrap_or_default();
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad endpoint");
    let host = tcp.first().and_then(|h| decode_str(h)).ok_or_else(bad)?;
    let port: u16 = tcp.get(1).and_then(|p| p.trim().parse().ok()).ok_or_else(bad)?;
    let mut s = TcpStream::connect((host.as_str(), port))?;
    s.write_all(format!("{}\n", token.unwrap_or("")).as_bytes())?;
    Ok(Conn::tcp(s))
}

fn hub_is_running() -> bool {
    let Some(eps) = read_endpoints() else { return false };
    let control = eps.obj("control");
    !control.0.is_empty() && open_endpoint(&control, eps.str("token").as_deref()).is_ok()
}

fn status() -> i32 {
    let conn = read_endpoints().and_then(|eps| {
        let control = eps.obj("control");
        open_endpoint(&control, eps.str("token").as_deref()).ok()
    });
    let Some(mut conn) = conn else {
        eprintln!("mcp-lazyhub is not running");
        return 1;
    };
    let mut data = String::new();
    let _ = conn.read_to_string(&mut data);
    let reply = Obj::parse(data.trim()).unwrap_or_default();
    let servers = reply.get("servers").and_then(json::items).unwrap_or_default();
    println!("hub {} ({})", reply.str("version").unwrap_or_else(|| "unknown".into()), paths().state.display());
    println!("{:<16}{:<10}{:>8}{:>10}{:>11}{:>8}", "SERVER", "STATE", "PID", "SESSIONS", "IN-FLIGHT", "STARTS");
    for raw in servers {
        let s = Obj::parse_or_empty(Some(&raw));
        let pid = s.get("pid").map(str::trim).filter(|p| *p != "null").unwrap_or("-");
        println!(
            "{:<16}{:<10}{:>8}{:>10}{:>11}{:>8}",
            s.str("name").unwrap_or_default(),
            s.str("state").unwrap_or_default(),
            pid,
            s.get("sessions").unwrap_or("0"),
            s.get("inFlight").unwrap_or("0"),
            s.get("starts").unwrap_or("0")
        );
    }
    0
}

fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r#"'"'"'"#))
    }
}

/// Python's subprocess.list2cmdline.
fn list2cmdline(args: &[String]) -> String {
    let mut out = Vec::new();
    for arg in args {
        let mut r = String::new();
        let quote = arg.is_empty() || arg.contains(' ') || arg.contains('\t');
        if quote {
            r.push('"');
        }
        let mut bs = 0;
        for c in arg.chars() {
            match c {
                '\\' => bs += 1,
                '"' => {
                    r.push_str(&"\\".repeat(bs * 2));
                    r.push_str("\\\"");
                    bs = 0;
                }
                _ => {
                    r.push_str(&"\\".repeat(bs));
                    bs = 0;
                    r.push(c);
                }
            }
        }
        r.push_str(&"\\".repeat(bs));
        if quote {
            r.push_str(&"\\".repeat(bs));
            r.push('"');
        }
        out.push(r);
    }
    out.join(" ")
}

fn claude_config() {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "lazyhub".into());
    for (name, _) in load_config() {
        let args = vec![exe.clone(), "connect".into(), name.clone()];
        let joined = if sys::WINDOWS {
            list2cmdline(&args)
        } else {
            args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
        };
        println!("claude mcp add -s user {name} -- {joined}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // no command shows the help: the hub is started as `lazyhub serve` by the login service
    let command = args.first().map(String::as_str).unwrap_or("help");
    match (command, args.len()) {
        ("help", _) | ("--help", _) | ("-h", _) => println!("{USAGE}"),
        ("serve", _) => serve(),
        ("connect", 2) => connect::run(&args[1]),
        ("status", _) => exit(status()),
        ("claude-config", _) => claude_config(),
        ("init", _) => {
            if let Err(e) = init::parse_options(&args[1..]).and_then(init::init) {
                fail(&format!("lazyhub init: {e}"));
            }
        }
        ("uninstall", _) => {
            if let Err(e) = init::parse_options(&args[1..]).and_then(init::uninstall) {
                fail(&format!("lazyhub uninstall: {e}"));
            }
        }
        ("setup", 1) => match service::install_binary().and_then(|bin| service::register(&bin).map(|_| bin)) {
            Ok(bin) => println!("installed {} and registered it to start at login", bin.display()),
            Err(e) => fail(&format!("lazyhub setup: {e}")),
        },
        ("update", 1) => match service::update() {
            Ok(msg) => println!("{msg}"),
            Err(e) => fail(&format!("lazyhub update: {e}")),
        },
        ("teardown", 1) => match service::unregister() {
            Ok(()) => println!("stopped the hub and removed the login registration"),
            Err(e) => fail(&format!("lazyhub teardown: {e}")),
        },
        ("--version", _) | ("version", _) => println!("lazyhub {}", service::VERSION),
        _ => fail(USAGE),
    }
}
