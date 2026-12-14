//! Drive the hub with the official MCP test server and check what each session saw.
//!
//!   npm install --prefix /tmp/se @modelcontextprotocol/server-everything@2.4.0
//!   LAZYHUB_EVERYTHING=/tmp/se/node_modules/@modelcontextprotocol/server-everything/dist/index.js \
//!     cargo test --release --test everything -- --ignored
//!
//! Each session's messages are compared with tests/everything_scenario.expected, line by line
//! and as JSON (key order and spacing do not matter). The two sessions run concurrently, so
//! lines are compared per session, not across sessions. Hub-generated ids (hub-N) and
//! timestamps are normalised. Set LAZYHUB_EVERYTHING_WRITE=1 to record a new expectation.
//!
//! The expectation was recorded with server-everything 2.4.0.

mod support;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use support::json::{self, encode_str, items, Obj};
use support::{Hub, Stream};

const TIMEOUT: Duration = Duration::from_secs(20);

type Out = Arc<Mutex<Vec<String>>>;

/// Replace `prefix` followed by digits with `prefix` + `with`.
fn replace_digits(text: &str, prefix: &str, with: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(prefix) {
        let after = &rest[i + prefix.len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        out.push_str(&rest[..i + prefix.len()]);
        if digits > 0 {
            out.push_str(with);
        }
        rest = &after[digits..];
    }
    out.push_str(rest);
    out
}

/// Replace every match of a shape like "####-##-##T##:##:##" (# = digit) with `with`. `tail`
/// may take more characters after the match (fractions, AM/PM).
fn replace_shape(text: &str, shape: &str, with: &str, tail: impl Fn(&str) -> Option<usize>) -> String {
    let fits = |s: &str| {
        s.len() >= shape.len()
            && s.bytes().zip(shape.bytes()).all(|(c, p)| if p == b'#' { c.is_ascii_digit() } else { c == p })
    };
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text.is_char_boundary(i) && fits(&text[i..]) {
            if let Some(extra) = tail(&text[i + shape.len()..]) {
                out.push_str(with);
                i += shape.len() + extra;
                continue;
            }
        }
        let c = text[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// The test server stamps some payloads with the time; the hub numbers its own ids.
fn normalise(text: &str) -> String {
    let t = replace_digits(text, "hub-", "N");
    // 2026-01-02T03:04:05(.678)?Z
    let t = replace_shape(&t, "####-##-##T##:##:##", "<time>", |rest| {
        let frac = match rest.strip_prefix('.') {
            Some(r) => 1 + r.bytes().take_while(u8::is_ascii_digit).count(),
            None => 0,
        };
        rest[frac..].starts_with('Z').then_some(frac + 1)
    });
    // created at 1:02:03 PM / created at 11:02:03 AM
    let mut out = t.clone();
    for hour in ["##", "#"] {
        out = replace_shape(&out, &format!("created at {hour}:##:## "), "created at <time>", |rest| {
            (rest.starts_with("AM") || rest.starts_with("PM")).then_some(2)
        });
    }
    out
}

struct Waiting {
    method: String,
    record: bool,
    reply: Sender<Obj>,
}

/// One MCP session. It answers requests from the server like a client would, and notes every
/// message it sees in `out`.
struct Session {
    name: String,
    writer: Arc<Mutex<Stream>>,
    next_id: AtomicU64,
    waiting: Arc<Mutex<HashMap<String, Waiting>>>,
}

fn note(out: &Out, name: &str, kind: &str, msg: &str) {
    out.lock().unwrap().push(format!("{name} {kind} {}", normalise(&json::compact(msg))));
}

fn send_line(writer: &Mutex<Stream>, line: &str) {
    let mut w = writer.lock().unwrap();
    w.write_all(line.as_bytes()).unwrap();
    w.write_all(b"\n").unwrap();
}

/// What this session answers to a request from the server.
fn answer(name: &str, method: &str, params: &Obj) -> String {
    match method {
        "roots/list" => format!(r#"{{"roots":[{{"uri":{},"name":{}}}]}}"#, encode_str(&format!("file:///{name}")), encode_str(name)),
        "sampling/createMessage" => format!(
            r#"{{"role":"assistant","content":{{"type":"text","text":{}}},"model":"test","stopReason":"endTurn"}}"#,
            encode_str(&format!("sampled by {name}"))
        ),
        "elicitation/create" if params.str("mode").as_deref() == Some("url") => r#"{"action":"accept"}"#.into(),
        "elicitation/create" => {
            let props = params.obj("requestedSchema").obj("properties");
            let mut content = Vec::new();
            for (key, schema) in &props.0 {
                let schema = Obj::parse(schema).unwrap_or_default();
                let consts = |list: Option<&str>| -> Vec<String> {
                    items(list.unwrap_or("[]")).unwrap_or_default().iter().map(|o| Obj::parse(o).unwrap_or_default().get("const").unwrap_or("null").to_string()).collect()
                };
                let value = if schema.has("enum") || schema.has("oneOf") {
                    let options = match schema.get("enum") {
                        Some(e) => items(e).unwrap_or_default(),
                        None => consts(schema.get("oneOf")),
                    };
                    options[0].clone()
                } else {
                    match schema.str("type").as_deref() {
                        Some("boolean") => "true".into(),
                        Some("number") | Some("integer") => schema.get("minimum").unwrap_or("1").to_string(),
                        Some("array") => {
                            let item = schema.obj("items");
                            let options = match item.get("enum") {
                                Some(e) => items(e).unwrap_or_default(),
                                None => consts(item.get("anyOf")),
                            };
                            format!("[{}]", options.first().cloned().unwrap_or_default())
                        }
                        _ if schema.str("format").as_deref() == Some("email") => encode_str("x@example.com"),
                        _ => encode_str("text"),
                    }
                };
                content.push(format!("{}:{value}", encode_str(key)));
            }
            format!(r#"{{"action":"accept","content":{{{}}}}}"#, content.join(","))
        }
        _ => "{}".into(),
    }
}

impl Session {
    fn open(hub: &Hub, name: &str, out: &Out) -> Session {
        let stream = hub.open(&hub.eps.obj("servers").obj("everything")).unwrap();
        let mut reader = BufReader::new(stream.try_clone());
        let s = Session {
            name: name.into(),
            writer: Arc::new(Mutex::new(stream)),
            next_id: AtomicU64::new(0),
            waiting: Arc::default(),
        };
        let (name, out, writer, waiting) = (s.name.clone(), out.clone(), s.writer.clone(), s.waiting.clone());
        thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
                let msg = Obj::parse(&line).expect("a JSON object");
                line.clear();
                let method = msg.str("method");
                match (method, msg.get("id")) {
                    (Some(method), Some(id)) => {
                        let params = msg.get("params").unwrap_or("null");
                        note(&out, &name, "<-request", &format!(r#"{{"method":{},"params":{params}}}"#, encode_str(&method)));
                        let result = answer(&name, &method, &Obj::parse_or_empty(Some(params)));
                        send_line(&writer, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#));
                    }
                    (Some(method), None) if method == "notifications/message" => {
                        let level = msg.obj("params").get("level").unwrap_or("null").to_string();
                        note(&out, &name, "<-log", &format!(r#"{{"level":{level}}}"#));
                    }
                    (Some(_), None) => note(&out, &name, "<-note", &msg.raw()),
                    (None, id) => {
                        let id = json::key(id.unwrap_or("null"));
                        match waiting.lock().unwrap().remove(&id) {
                            Some(w) => {
                                if w.record {
                                    note(&out, &name, &format!("{} ->", w.method), &msg.raw());
                                }
                                let _ = w.reply.send(msg);
                            }
                            None => note(&out, &name, "<-orphan", &msg.raw()),
                        }
                    }
                }
            }
        });
        let init = format!(
            r#"{{"protocolVersion":"2025-11-25","capabilities":{{}},"clientInfo":{{"name":{},"version":"0"}}}}"#,
            encode_str(&s.name)
        );
        s.request("initialize", &init, s.name == "A");
        s.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        s
    }

    fn send(&self, line: &str) {
        send_line(&self.writer, line);
    }

    fn take_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Send a request and return where its reply will arrive.
    fn start(&self, id: u64, method: &str, params: &str, record: bool) -> Receiver<Obj> {
        let (tx, rx) = channel();
        self.waiting.lock().unwrap().insert(id.to_string(), Waiting { method: method.into(), record, reply: tx });
        self.send(&format!(r#"{{"jsonrpc":"2.0","id":{id},"method":{},"params":{params}}}"#, encode_str(method)));
        rx
    }

    fn request(&self, method: &str, params: &str, record: bool) -> Obj {
        let rx = self.start(self.take_id(), method, params, record);
        rx.recv_timeout(TIMEOUT).unwrap_or_else(|_| panic!("{} got no reply to {method}", self.name))
    }

    fn call(&self, tool: &str, args: &str) -> Obj {
        self.request("tools/call", &format!(r#"{{"name":{},"arguments":{args}}}"#, encode_str(tool)), true)
    }

    fn call_with_progress(&self, tool: &str, args: &str, token: &str) -> Obj {
        let params = format!(r#"{{"name":{},"arguments":{args},"_meta":{{"progressToken":{}}}}}"#, encode_str(tool), encode_str(token));
        self.request("tools/call", &params, true)
    }
}

fn sleep(seconds: f64) {
    thread::sleep(Duration::from_secs_f64(seconds));
}

fn run_scenario(server: &str) -> Vec<String> {
    let config = format!(
        r#"{{"servers":{{"everything":{{"command":"node","args":[{}],"idleTimeout":60,"capabilities":{{"elicitation":{{"form":{{}},"url":{{}}}},"roots":{{"listChanged":false}},"sampling":{{}}}}}}}}}}"#,
        encode_str(server)
    );
    let hub = Hub::with_config(&config);
    let out: Out = Arc::default();
    let mark = |s: &str| out.lock().unwrap().push(s.to_string());

    let a = Session::open(&hub, "A", &out);
    sleep(1.0); // let start-up requests (roots/list) and notifications settle
    mark("--- lists");
    for m in ["tools/list", "prompts/list", "resources/list", "resources/templates/list"] {
        a.request(m, "{}", true);
    }
    let b = Session::open(&hub, "B", &out);

    mark("--- plain tool calls");
    a.call("echo", &format!(r#"{{"message":{}}}"#, encode_str("こんにちは <&> \u{2028} 😀")));
    a.call("get-sum", r#"{"a":2,"b":3.5}"#);
    a.call("get-tiny-image", "{}");
    a.call("get-structured-content", r#"{"location":"New York"}"#);
    a.call("get-annotated-message", r#"{"messageType":"error","includeImage":true}"#);
    a.call("get-resource-links", r#"{"count":3}"#);
    a.call("get-resource-reference", r#"{"resourceType":"Text","resourceId":2}"#);
    a.call("no-such-tool", "{}");
    b.request("prompts/get", r#"{"name":"args-prompt","arguments":{"city":"Tokyo","state":"JP"}}"#, true);
    b.request(
        "completion/complete",
        r#"{"ref":{"type":"ref/prompt","name":"completable-prompt"},"argument":{"name":"department","value":"E"}}"#,
        true,
    );
    b.request("resources/read", r#"{"uri":"demo://resource/static/document/architecture.md"}"#, true);

    mark("--- 2,000,000 characters");
    let big = "あ".repeat(2_000_000);
    let reply = a.request("tools/call", &format!(r#"{{"name":"echo","arguments":{{"message":{}}}}}"#, encode_str(&big)), false);
    match support::text_of(&reply) {
        Some(text) => mark(&format!(
            "A big echo intact={} length={}",
            if text.ends_with(&big) { "True" } else { "False" },
            text.chars().count()
        )),
        None => note(&out, "A", "big echo ->", &reply.raw()),
    }

    mark("--- progress to the right caller, same token in both sessions");
    thread::scope(|s| {
        let args = r#"{"duration":1,"steps":3}"#;
        let ra = s.spawn(|| a.call_with_progress("trigger-long-running-operation", args, "p"));
        let rb = s.spawn(|| b.call_with_progress("trigger-long-running-operation", args, "p"));
        ra.join().unwrap();
        rb.join().unwrap();
    });

    mark("--- cancel one call, the other session continues");
    let cancelled = a.take_id();
    let _never = a.start(cancelled, "tools/call", r#"{"name":"trigger-long-running-operation","arguments":{"duration":3,"steps":3}}"#, false);
    thread::scope(|s| {
        let other = s.spawn(|| b.call("trigger-long-running-operation", r#"{"duration":1,"steps":2}"#));
        sleep(0.3);
        a.send(&format!(r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{cancelled},"reason":"test"}}}}"#));
        other.join().unwrap();
    });
    sleep(3.0);
    let got = !a.waiting.lock().unwrap().contains_key(&cancelled.to_string());
    mark(&format!("A cancelled call got a reply={}", if got { "True" } else { "False" }));
    a.call("echo", r#"{"message":"after cancel"}"#);

    mark("--- subscriptions");
    let uri = r#"{"uri":"demo://resource/dynamic/text/1"}"#;
    a.request("resources/subscribe", uri, true);
    b.request("resources/subscribe", uri, true);
    a.call("trigger-resource-update", uri);
    sleep(0.5);
    a.request("resources/unsubscribe", uri, true);
    a.call("trigger-resource-update", uri);
    sleep(0.5);
    b.request("resources/unsubscribe", uri, true);

    mark("--- logs go to the only busy session");
    a.call("trigger-log-messages", "{}");
    sleep(0.5);

    mark("--- list_changed reaches every session");
    b.call("trigger-list-changed", r#"{"list":"tools"}"#);
    sleep(0.5);
    a.request("tools/list", "{}", false);

    mark("--- requests from the server go to the caller");
    a.call("get-roots-list", "{}");
    b.call("trigger-sampling-request", r#"{"prompt":"hi","maxTokens":10}"#);
    a.call("trigger-elicitation-request", "{}");
    b.call("trigger-multi-step-elicitation", "{}");
    a.call("trigger-url-elicitation", r#"{"url":"https://example.com/x","message":"go","elicitationId":"e-1"}"#);
    sleep(0.5);

    mark("--- logging/setLevel and ping are answered by the hub");
    a.request("logging/setLevel", r#"{"level":"debug"}"#, true);
    a.request("ping", "{}", true);
    mark("--- server/discover is refused");
    a.request("server/discover", "{}", true);

    let lines = out.lock().unwrap().clone();
    lines
}

/// The first 300 characters, for messages.
fn clip(s: &str) -> &str {
    s.char_indices().nth(300).map_or(s, |(i, _)| &s[..i])
}

/// Two lines match if their text before the JSON is the same and the JSON is equal.
fn same(expected: &str, actual: &str) -> bool {
    let split = |l: &str| match l.find(|c| c == '{' || c == '[') {
        Some(i) => (l[..i].to_string(), Some(l[i..].to_string())),
        None => (l.to_string(), None),
    };
    match (split(expected), split(actual)) {
        ((p1, Some(j1)), (p2, Some(j2))) => p1 == p2 && json::equal(&normalise(&j1), &normalise(&j2)),
        ((p1, None), (p2, None)) => p1 == p2,
        _ => false,
    }
}

#[test]
#[ignore = "needs Node and server-everything; set LAZYHUB_EVERYTHING (see the top of this file)"]
fn everything_scenario() {
    let server = std::env::var("LAZYHUB_EVERYTHING").expect("set LAZYHUB_EVERYTHING to server-everything's dist/index.js");
    let expected_file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/everything_scenario.expected");
    let out = run_scenario(&server);
    if std::env::var_os("LAZYHUB_EVERYTHING_WRITE").is_some() {
        std::fs::write(&expected_file, out.join("\n") + "\n").unwrap();
        println!("wrote {} ({} lines)", expected_file.display(), out.len());
        return;
    }
    let text = std::fs::read_to_string(&expected_file).unwrap();
    let expected: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
    let mut failed = Vec::new();
    for who in ["A", "B"] {
        let pick = |l: &str| l.starts_with(&format!("{who} ")) || l.starts_with("---");
        let want: Vec<&str> = expected.iter().copied().filter(|l| pick(l)).collect();
        let got: Vec<&str> = out.iter().map(String::as_str).filter(|l| pick(l)).collect();
        let mismatch = (0..want.len().max(got.len())).find(|&i| match (want.get(i), got.get(i)) {
            (Some(w), Some(g)) => !same(w, g),
            _ => true,
        });
        match mismatch {
            None => println!("session {who}: {} messages as expected", got.iter().filter(|l| !l.starts_with("---")).count()),
            Some(i) => failed.push(format!(
                "session {who} differs at its line {}:\n  expected: {}\n  actual:   {}",
                i + 1,
                want.get(i).map(|l| clip(l)).unwrap_or("(nothing)"),
                got.get(i).map(|l| clip(l)).unwrap_or("(nothing)")
            )),
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn normalise_matches_the_recorded_forms() {
    assert_eq!(normalise(r#"{"id":"hub-12","x":"hub-"}"#), r#"{"id":"hub-N","x":"hub-"}"#);
    assert_eq!(normalise("at 2026-12-14T20:05:34.537Z and 2026-12-14T20:05:34Z"), "at <time> and <time>");
    assert_eq!(normalise("created at 1:02:03 PM, created at 11:02:03 AM"), "created at <time>, created at <time>");
    assert!(same(r#"A x -> {"b": 1, "a": [1, 2.5]}"#, r#"A x -> {"a":[1,2.5],"b":1}"#));
    assert!(!same(r#"A x -> {"a": 1}"#, r#"B x -> {"a": 1}"#));
}
