//! Shared pieces of the black-box tests: a hub running on a private state folder, and MCP
//! clients that talk to it. The fake MCP servers are the examples in this folder, which
//! `cargo test` builds next to the test binaries.
#![allow(dead_code)]

#[path = "../../src/json.rs"]
pub mod json;

use json::{encode_str, items, Obj};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How long any single reply may take before the test fails instead of hanging.
pub const WAIT: Duration = Duration::from_secs(10);

/// The lazyhub binary under test: `LAZYHUB_BIN`, or the one cargo built with these tests.
pub fn hub_bin() -> PathBuf {
    std::env::var_os("LAZYHUB_BIN").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_lazyhub")))
}

/// A fake MCP server from this folder (built by cargo as an example).
pub fn example(name: &str) -> PathBuf {
    // cargo puts examples in an `examples` folder next to the binaries it builds
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_lazyhub"));
    let dir = bin.parent().unwrap().join("examples");
    dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// A fresh folder for one test, removed when dropped.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> TempDir {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("lzt-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A hub serving one server named "fake", on its own state folder. Stopped when dropped.
pub struct Hub {
    pub dir: TempDir,
    child: Option<Child>,
    pub eps: Obj,
}

impl Hub {
    /// `server` is an example name; `idle` is written into servers.json as is.
    pub fn start(server: &str, args: &[&str], idle: &str) -> Hub {
        Hub::with_config(&format!(
            r#"{{"servers":{{"fake":{{"command":{},"args":[{}],"idleTimeout":{idle}}}}}}}"#,
            encode_str(&example(server).display().to_string()),
            args.iter().map(|a| encode_str(a)).collect::<Vec<_>>().join(",")
        ))
    }

    pub fn with_config(config: &str) -> Hub {
        let dir = TempDir::new();
        fs::write(dir.0.join("servers.json"), config).unwrap();
        let mut hub = Hub { dir, child: None, eps: Obj::default() };
        hub.spawn();
        hub
    }

    /// A command for the lazyhub binary, pointed at this hub's state folder.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(hub_bin());
        c.args(args)
            .env("LAZYHUB_CONFIG", self.dir.0.join("servers.json"))
            .env("LAZYHUB_STATE_DIR", &self.dir.0);
        c
    }

    /// Start the hub and wait until it has written its endpoints.
    pub fn spawn(&mut self) {
        let endpoints = self.dir.0.join("endpoints.json");
        let _ = fs::remove_file(&endpoints);
        self.child = Some(self.command(&["serve"]).stderr(Stdio::null()).spawn().unwrap());
        let mut eps = None;
        wait_for("endpoints.json", || {
            eps = fs::read_to_string(&endpoints).ok().and_then(|t| Obj::parse(&t));
            eps.is_some()
        });
        self.eps = eps.unwrap();
    }

    /// Ask the hub to shut down (as `lazyhub teardown` does) and wait for it to exit.
    pub fn stop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        if let Ok(mut conn) = self.open(&self.eps.obj("control")) {
            let _ = conn.write_all(b"stop\n");
            let _ = conn.read_to_string(&mut String::new());
        }
        let start = Instant::now();
        while child.try_wait().ok().flatten().is_none() {
            if start.elapsed() > WAIT {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the hub did not stop");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Kill the hub outright, as a crash would: it answers nothing on the way out.
    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// True while the hub process is running.
    pub fn alive(&mut self) -> bool {
        self.child.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_none())
    }

    pub fn open(&self, ep: &Obj) -> std::io::Result<Stream> {
        if let Some(path) = ep.str("unix") {
            #[cfg(unix)]
            return Ok(Stream::Unix(std::os::unix::net::UnixStream::connect(path)?));
            #[cfg(not(unix))]
            panic!("unix endpoint on this system: {path}");
        }
        let tcp = items(ep.get("tcp").unwrap()).unwrap();
        let port: u16 = tcp[1].trim().parse().unwrap();
        let mut s = TcpStream::connect(("127.0.0.1", port))?;
        s.write_all(format!("{}\n", self.eps.str("token").unwrap_or_default()).as_bytes())?;
        Ok(Stream::Tcp(s))
    }

    /// A client that has completed the MCP handshake with the "fake" server.
    pub fn connect(&self) -> Client {
        self.connect_to("fake", "test")
    }

    pub fn connect_to(&self, server: &str, name: &str) -> Client {
        let stream = self.open(&self.eps.obj("servers").obj(server)).unwrap();
        let client = Client::new(stream);
        let init = format!(
            r#"{{"protocolVersion":"2025-11-25","capabilities":{{}},"clientInfo":{{"name":{},"version":"0"}}}}"#,
            encode_str(name)
        );
        client.request("initialize", &init);
        client.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        client
    }

    /// The status of the "fake" server, from the control endpoint.
    pub fn status(&self) -> Obj {
        let mut conn = self.open(&self.eps.obj("control")).unwrap();
        conn.write_all(b"\n").unwrap();
        let mut text = String::new();
        conn.read_to_string(&mut text).unwrap();
        let servers = items(Obj::parse(&text).unwrap().get("servers").unwrap()).unwrap();
        Obj::parse(&servers[0]).unwrap()
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A connection to the hub: a unix socket, or TCP on Windows.
pub enum Stream {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    Tcp(TcpStream),
}

impl Stream {
    pub fn try_clone(&self) -> Stream {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => Stream::Unix(s.try_clone().unwrap()),
            Stream::Tcp(s) => Stream::Tcp(s.try_clone().unwrap()),
        }
    }
    fn shutdown(&self) {
        let _ = match self {
            #[cfg(unix)]
            Stream::Unix(s) => s.shutdown(Shutdown::Both),
            Stream::Tcp(s) => s.shutdown(Shutdown::Both),
        };
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
            Stream::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
            Stream::Tcp(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An MCP client. Replies go to the request that waits for them; everything else (notifications
/// and requests from the server) queues up in `messages`.
pub struct Client {
    writer: Mutex<Stream>,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<String, Sender<Obj>>>>,
    messages: Mutex<Receiver<Obj>>,
}

impl Client {
    pub fn new(stream: Stream) -> Client {
        let pending: Arc<Mutex<HashMap<String, Sender<Obj>>>> = Arc::default();
        let (tx, rx) = channel();
        let mut reader = BufReader::new(stream.try_clone());
        let routes = pending.clone();
        thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
                let msg = Obj::parse(&line).unwrap_or_else(|| panic!("not a JSON object: {line}"));
                line.clear();
                if !msg.has("method") {
                    let id = json::key(msg.get("id").unwrap_or("null"));
                    if let Some(waiter) = routes.lock().unwrap().remove(&id) {
                        let _ = waiter.send(msg);
                        continue;
                    }
                }
                let _ = tx.send(msg);
            }
        });
        Client { writer: Mutex::new(stream), next_id: AtomicU64::new(0), pending, messages: Mutex::new(rx) }
    }

    pub fn send(&self, line: &str) {
        let mut w = self.writer.lock().unwrap();
        w.write_all(line.as_bytes()).unwrap();
        w.write_all(b"\n").unwrap();
    }

    /// Send a request with a fresh id and wait for its reply.
    pub fn request(&self, method: &str, params: &str) -> Obj {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.request_with_id(&id.to_string(), method, params)
    }

    pub fn request_with_id(&self, id: &str, method: &str, params: &str) -> Obj {
        let reply = self.start_request(id, method, params);
        reply.recv_timeout(WAIT).unwrap_or_else(|_| panic!("no reply to {method}"))
    }

    /// Send a request and return the channel its reply will arrive on.
    pub fn start_request(&self, id: &str, method: &str, params: &str) -> Receiver<Obj> {
        let (tx, rx) = channel();
        self.pending.lock().unwrap().insert(json::key(id), tx);
        self.send(&format!(r#"{{"jsonrpc":"2.0","id":{id},"method":{},"params":{params}}}"#, encode_str(method)));
        rx
    }

    /// The next id `request` would use, taken now.
    pub fn take_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Call a tool: Ok(first text) or Err(the whole reply).
    pub fn call(&self, tool: &str, progress_token: Option<&str>) -> Result<String, Obj> {
        let meta = progress_token.map(|t| format!(r#","_meta":{{"progressToken":{}}}"#, encode_str(t))).unwrap_or_default();
        let reply = self.request("tools/call", &format!(r#"{{"name":{},"arguments":{{}}{meta}}}"#, encode_str(tool)));
        text_of(&reply).ok_or(reply)
    }

    /// The next notification or server request, waiting up to `WAIT`.
    pub fn next_message(&self) -> Obj {
        match self.messages.lock().unwrap().recv_timeout(WAIT) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => panic!("no message arrived"),
            Err(RecvTimeoutError::Disconnected) => panic!("the connection closed"),
        }
    }

    /// Everything queued so far.
    pub fn drain(&self) -> Vec<Obj> {
        self.messages.lock().unwrap().try_iter().collect()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.writer.lock().unwrap().shutdown();
    }
}

/// The text of the first content item of a tools/call result.
pub fn text_of(reply: &Obj) -> Option<String> {
    let content = reply.obj("result").get("content").and_then(items)?;
    Obj::parse(content.first()?)?.str("text")
}

/// Whether a process with this pid is still running.
pub fn process_alive(pid: u32) -> bool {
    if cfg!(windows) {
        let out = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}")]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
    } else {
        Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().unwrap().success()
    }
}

pub fn path_str(p: &Path) -> String {
    p.display().to_string()
}
