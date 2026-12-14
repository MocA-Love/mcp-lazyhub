//! A minimal stdio MCP server for the tests. Tools: pid, slow (three progress notifications),
//! ask (an elicitation request back to the caller), crash.
//!
//!   --paged   tools/list comes in two pages
//!   --deep    the initialize result is nested 3000 levels deep
//!   --linger  keep running for 3 seconds after stdin closes
#![allow(dead_code)]

#[path = "../../src/json.rs"]
mod json;

use json::{decode_str, encode_str, Obj};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

static OUT: Mutex<()> = Mutex::new(());

fn send(msg: &str) {
    let _guard = OUT.lock().unwrap();
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(msg.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn reply(id: &str, text: &str) {
    send(&format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"content":[{{"type":"text","text":{}}}]}}}}"#, encode_str(text)));
}

/// Waiting `ask` calls, by the id of the request they sent.
fn answers() -> &'static Mutex<HashMap<String, Sender<String>>> {
    static A: OnceLock<Mutex<HashMap<String, Sender<String>>>> = OnceLock::new();
    A.get_or_init(Mutex::default)
}

/// A request id as text: strings without their quotes.
fn id_text(raw: &str) -> String {
    decode_str(raw).unwrap_or_else(|| raw.trim().to_string())
}

fn call(id: String, params: Obj) {
    match params.str("name").as_deref() {
        Some("pid") => reply(&id, &std::process::id().to_string()),
        Some("slow") => {
            let token = params.obj("_meta").get("progressToken").unwrap_or("null").to_string();
            for step in 1..=3 {
                thread::sleep(Duration::from_millis(100));
                send(&format!(
                    r#"{{"jsonrpc":"2.0","method":"notifications/progress","params":{{"progressToken":{token},"progress":{step},"total":3}}}}"#
                ));
            }
            reply(&id, "done");
        }
        Some("ask") => {
            let key = format!("ask-{}", id_text(&id));
            let (tx, rx) = channel();
            answers().lock().unwrap().insert(key.clone(), tx);
            send(&format!(
                r#"{{"jsonrpc":"2.0","id":{},"method":"elicitation/create","params":{{"mode":"form","message":"ok?","requestedSchema":{{"type":"object"}}}}}}"#,
                encode_str(&key)
            ));
            let action = rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default();
            reply(&id, &action);
        }
        Some("crash") => std::process::exit(1),
        _ => {}
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    let tools: Vec<String> = ["pid", "slow", "ask", "crash"]
        .iter()
        .map(|n| format!(r#"{{"name":"{n}","inputSchema":{{"type":"object"}}}}"#))
        .collect();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Some(msg) = Obj::parse(&line) else { continue };
        let id = msg.get("id").unwrap_or("null").to_string();
        let Some(method) = msg.str("method") else {
            // the answer to an elicitation
            if let Some(waiter) = answers().lock().unwrap().remove(&id_text(&id)) {
                let _ = waiter.send(msg.obj("result").str("action").unwrap_or_default());
            }
            continue;
        };
        match method.as_str() {
            "initialize" => {
                let mut caps = String::from(r#"{"tools":{}"#);
                if flag("--deep") {
                    caps.push_str(r#","experimental":"#);
                    caps.push_str(&r#"{"d":"#.repeat(3000));
                    caps.push_str("{}");
                    caps.push_str(&"}".repeat(3000));
                }
                caps.push('}');
                send(&format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":"2025-06-18","capabilities":{caps},"serverInfo":{{"name":"fake","version":"1"}}}}}}"#
                ));
            }
            "tools/list" => {
                let page = if !flag("--paged") {
                    format!(r#"{{"tools":[{}]}}"#, tools.join(","))
                } else if msg.obj("params").str("cursor").as_deref() == Some("p2") {
                    format!(r#"{{"tools":[{}]}}"#, tools[2..].join(","))
                } else {
                    format!(r#"{{"tools":[{}],"nextCursor":"p2"}}"#, tools[..2].join(","))
                };
                send(&format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{page}}}"#));
            }
            "tools/call" => {
                let params = msg.obj("params");
                thread::spawn(move || call(id, params));
            }
            _ => {}
        }
    }
    if flag("--linger") {
        thread::sleep(Duration::from_secs(3));
    }
    std::process::exit(0);
}
