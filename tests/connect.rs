//! `lazyhub connect`: the stdio bridge that tools run as their MCP server.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::{Duration, Instant};
use support::json::Obj;
use support::{Hub, WAIT};

/// A running `lazyhub connect fake`, driven through its stdin and stdout.
struct Bridge {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Bridge {
    fn start(hub: &Hub, env: &[(&str, &str)]) -> Bridge {
        let mut cmd = hub.command(&["connect", "fake"]);
        cmd.envs(env.iter().copied()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Bridge { child, stdin, lines }
    }

    fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn read(&self) -> Obj {
        let line = self.lines.recv_timeout(WAIT).expect("no output from the bridge");
        Obj::parse(&line).unwrap()
    }

    fn exchange(&mut self, line: &str) -> Obj {
        self.send(line);
        self.read()
    }

    fn handshake(&mut self) {
        let reply = self.exchange(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
        assert!(reply.has("result"));
        self.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    }

    fn call(&mut self, id: u32, tool: &str) -> Obj {
        self.exchange(&format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{{}}}}}}"#))
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// The exit code, waiting up to `seconds`.
    fn wait(&mut self, seconds: u64) -> i32 {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(start.elapsed() < Duration::from_secs(seconds), "the bridge did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hub() -> Hub {
    Hub::start("fake_server", &[], "30")
}

#[test]
fn bridges_stdio_to_the_hub() {
    let hub = hub();
    let mut p = Bridge::start(&hub, &[]);
    p.handshake();
    assert!(p.call(2, "pid").has("result"));
}

#[test]
fn reconnects_after_the_hub_restarts() {
    let mut hub = hub();
    let mut p = Bridge::start(&hub, &[]);
    p.handshake();
    assert!(p.call(2, "pid").has("result"));
    hub.stop();
    hub.spawn();
    // the client does not initialize again, and does not see the replayed handshake
    let reply = p.call(3, "pid");
    assert_eq!(reply.get("id"), Some("3"));
    assert!(reply.has("result"));
}

#[test]
fn answers_waiting_requests_when_the_hub_goes_away() {
    let mut hub = hub();
    let mut p = Bridge::start(&hub, &[]);
    p.handshake();
    p.send(r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"ask","arguments":{}}}"#);
    assert_eq!(p.read().str("method").as_deref(), Some("elicitation/create"));
    // killed, so only the bridge can answer the waiting call (a hub that shuts down normally
    // answers it itself)
    hub.kill();
    let reply = p.read();
    assert_eq!(reply.get("id"), Some("7"));
    let message = reply.obj("error").str("message").unwrap_or_default();
    assert!(message.contains("lost the connection"), "{}", reply.raw());
}

#[test]
fn gives_up_when_the_hub_does_not_come_back() {
    let mut hub = hub();
    let mut p = Bridge::start(&hub, &[("LAZYHUB_RECONNECT_SECONDS", "1")]);
    p.handshake();
    hub.stop();
    assert_eq!(p.wait(10), 1); // stdin is still open
}

#[test]
fn exits_when_the_client_closes_stdin() {
    let hub = hub();
    let mut p = Bridge::start(&hub, &[]);
    p.handshake();
    p.close_stdin();
    assert_eq!(p.wait(5), 0);
}

#[test]
fn exits_when_the_client_leaves_during_a_reconnect() {
    let mut hub = hub();
    let mut p = Bridge::start(&hub, &[]);
    p.handshake();
    hub.stop();
    thread::sleep(Duration::from_millis(500));
    p.close_stdin();
    assert_eq!(p.wait(5), 0);
}

fn run(cmd: &mut Command) -> (i32, String) {
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn reports_an_unknown_server() {
    let hub = hub();
    let (code, stderr) = run(&mut hub.command(&["connect", "missing"]));
    assert_eq!(code, 1);
    assert!(stderr.contains("does not serve 'missing'"), "{stderr}");
}

#[test]
fn reports_an_unreachable_hub() {
    let mut hub = hub();
    hub.stop();
    let (code, stderr) = run(hub.command(&["connect", "fake"]).env("LAZYHUB_CONNECT_SECONDS", "0.5"));
    assert_eq!(code, 1);
    assert!(stderr.contains("cannot reach 'fake'"), "{stderr}");
}
