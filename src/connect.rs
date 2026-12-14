//! `lazyhub connect NAME`: bridge a client's stdio to the hub, and survive hub restarts.
//!
//! The bridge relays whole lines. It remembers the client's `initialize` request and the
//! `notifications/initialized` that followed, so when the hub goes away (an update, a crash,
//! a reboot of the service) it can reconnect and replay the handshake without the client
//! noticing. Requests that were waiting for a reply when the connection dropped are answered
//! with an error, because the hub that received them is gone.

use crate::json::{self, encode_str, Obj};
use crate::{open_endpoint, read_endpoints, Conn};
use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::process::exit;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How long to keep trying to reach a hub that went away. Long enough for a service manager
/// to restart it (launchd and systemd wait 10 s, Task Scheduler 1 min).
const DEFAULT_RECONNECT: Duration = Duration::from_secs(120);
/// How long to wait for the hub when the bridge starts.
const DEFAULT_FIRST_CONNECT: Duration = Duration::from_secs(10);
const LOST: &str = "mcp-lazyhub: lost the connection to the hub; the request was not completed";

#[derive(Default)]
struct State {
    writer: Option<Conn>,
    initialize: Option<Obj>,
    initialized: Option<Vec<u8>>,
    pending: Vec<(String, String)>, // (key, raw id) of client requests waiting for a reply
    swallow: Vec<String>,           // keys of replies the client must not see (replayed initialize)
    closing: bool,                  // the client closed stdin
    replays: u64,
}

struct Shared {
    st: Mutex<State>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn seconds_from_env(key: &str, default: Duration) -> Duration {
    std::env::var(key).ok().and_then(|v| v.parse::<f64>().ok()).map(Duration::from_secs_f64).unwrap_or(default)
}

/// Why a connection attempt failed.
enum Miss {
    /// No hub answers (not running, restarting, or endpoints.json not written yet).
    Unreachable,
    /// A hub is running but does not serve this name.
    UnknownName,
}

fn try_open(name: &str) -> Result<Conn, Miss> {
    let eps = read_endpoints().ok_or(Miss::Unreachable)?;
    let token = eps.str("token");
    let ep = eps.obj("servers").obj(name);
    if ep.0.is_empty() {
        let control = eps.obj("control");
        let hub_up = !control.0.is_empty() && open_endpoint(&control, token.as_deref()).is_ok();
        return Err(if hub_up { Miss::UnknownName } else { Miss::Unreachable });
    }
    open_endpoint(&ep, token.as_deref()).map_err(|_| Miss::Unreachable)
}

/// Keep trying until `limit` has passed. Returns None when giving up or when the client left.
fn wait_for_hub(name: &str, shared: &Shared, limit: Duration) -> Option<Result<Conn, Miss>> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(100);
    loop {
        if shared.lock().closing {
            return None;
        }
        match try_open(name) {
            Ok(conn) => return Some(Ok(conn)),
            Err(Miss::UnknownName) if start.elapsed() >= Duration::from_secs(2) => {
                return Some(Err(Miss::UnknownName))
            }
            Err(_) if start.elapsed() >= limit => return Some(Err(Miss::Unreachable)),
            Err(_) => {}
        }
        thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

fn write_line(conn: &mut Conn, line: &[u8]) -> io::Result<()> {
    conn.write_all(line)?;
    if !line.ends_with(b"\n") {
        conn.write_all(b"\n")?;
    }
    Ok(())
}

pub fn run(name: &str) -> ! {
    let shared = Arc::new(Shared { st: Mutex::new(State::default()), cv: Condvar::new() });
    let first = match wait_for_hub(name, &shared, seconds_from_env("LAZYHUB_CONNECT_SECONDS", DEFAULT_FIRST_CONNECT)) {
        Some(Ok(conn)) => conn,
        Some(Err(Miss::UnknownName)) => crate::fail(&format!("mcp-lazyhub: the hub does not serve '{name}'")),
        _ => crate::fail(&format!("mcp-lazyhub: cannot reach '{name}'; is the hub running?")),
    };
    let mut reader = match first.try_clone() {
        Ok(r) => r,
        Err(_) => exit(1),
    };
    shared.lock().writer = Some(first);

    let up = shared.clone();
    crate::spawn(move || client_to_hub(&up));

    let limit = seconds_from_env("LAZYHUB_RECONNECT_SECONDS", DEFAULT_RECONNECT);
    loop {
        hub_to_client(&shared, reader);
        // the connection is gone
        let lost: Vec<String> = {
            let mut st = shared.lock();
            st.writer = None;
            if st.closing {
                exit(0);
            }
            st.swallow.clear();
            st.pending.drain(..).map(|(_, id)| id).collect()
        };
        let mut stdout = io::stdout().lock();
        for id in lost {
            let err = format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32000,"message":{}}}}}"#,
                encode_str(LOST)
            );
            if writeln!(stdout, "{err}").and_then(|_| stdout.flush()).is_err() {
                exit(0);
            }
        }
        drop(stdout);
        let conn = match wait_for_hub(name, &shared, limit) {
            Some(Ok(conn)) => conn,
            None => exit(0),
            Some(Err(_)) => exit(1),
        };
        reader = match conn.try_clone() {
            Ok(r) => r,
            Err(_) => exit(1),
        };
        let mut st = shared.lock();
        let mut conn = conn;
        let mut ok = true;
        if let Some(init) = st.initialize.clone() {
            st.replays += 1;
            let id = encode_str(&format!("lazyhub-reconnect-{}", st.replays));
            st.swallow.push(json::key(&id));
            ok = write_line(&mut conn, &init.with("id", id).line()).is_ok();
            if let (true, Some(note)) = (ok, st.initialized.clone()) {
                ok = write_line(&mut conn, &note).is_ok();
            }
        }
        if ok {
            st.writer = Some(conn);
            shared.cv.notify_all();
        }
        // if the replay failed, the read below ends at once and we try again
    }
}

/// Copy the hub's lines to stdout until the connection ends.
fn hub_to_client(shared: &Shared, conn: Conn) {
    let mut reader = BufReader::with_capacity(64 * 1024, conn);
    let mut line = Vec::new();
    loop {
        match crate::read_line_capped(&mut reader, &mut line) {
            Ok((0, _)) | Err(_) => return,
            Ok((_, true)) => continue, // too long; the hub would not send one
            Ok(_) => {}
        }
        let msg = std::str::from_utf8(&line).ok().and_then(|t| Obj::parse(t.trim_end()));
        if let Some(m) = &msg {
            if !m.has("method") {
                if let Some(id) = m.get("id") {
                    let k = json::key(id);
                    let mut st = shared.lock();
                    if let Some(i) = st.swallow.iter().position(|s| *s == k) {
                        st.swallow.remove(i);
                        continue;
                    }
                    st.pending.retain(|(p, _)| *p != k);
                }
            }
        }
        let mut stdout = io::stdout().lock();
        if stdout.write_all(&line).and_then(|_| stdout.flush()).is_err() {
            exit(0);
        }
    }
}

/// Copy the client's lines to the hub, waiting while the bridge reconnects.
fn client_to_hub(shared: &Shared) {
    let mut stdin = io::stdin().lock();
    let mut line = Vec::new();
    loop {
        match crate::read_line_capped(&mut stdin, &mut line) {
            Ok((0, _)) | Err(_) => break,
            Ok((_, true)) => continue, // the hub would drop it anyway
            Ok(_) => {}
        }
        let msg = std::str::from_utf8(&line).ok().and_then(|t| Obj::parse(t.trim_end()));
        let mut st = shared.lock();
        if let Some(m) = &msg {
            let method = m.str("method");
            match (method.as_deref(), m.get("id")) {
                (Some(method), Some(id)) => {
                    st.pending.push((json::key(id), id.to_string()));
                    if method == "initialize" {
                        st.initialize = Some(m.clone());
                    }
                }
                (Some("notifications/initialized"), None) => st.initialized = Some(line.clone()),
                _ => {}
            }
        }
        while st.writer.is_none() {
            st = shared.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        let mut writer = match st.writer.as_ref().map(Conn::try_clone) {
            Some(Ok(w)) => w,
            _ => continue,
        };
        drop(st);
        // a failed write means the connection is gone; the reader side notices and recovers
        let _ = write_line(&mut writer, &line);
    }
    let mut st = shared.lock();
    st.closing = true;
    if let Some(w) = st.writer.as_ref() {
        w.shutdown(Shutdown::Write);
    }
    shared.cv.notify_all();
}
