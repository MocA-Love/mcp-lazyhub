//! A stdio MCP server that runs tools/call as a task when the request asks for one (params.task).
#![allow(dead_code)]

#[path = "../../src/json.rs"]
mod json;

use json::{encode_str, Obj};
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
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

type Tasks = Arc<Mutex<Vec<(String, String)>>>;

fn task_json(id: &str, status: &str) -> String {
    format!(r#"{{"taskId":{},"status":{}}}"#, encode_str(id), encode_str(status))
}

fn set_status(tasks: &Tasks, id: &str, status: &str) {
    if let Some(t) = tasks.lock().unwrap().iter_mut().find(|t| t.0 == id) {
        t.1 = status.to_string();
    }
}

fn status_of(tasks: &Tasks, id: &str) -> String {
    tasks.lock().unwrap().iter().find(|t| t.0 == id).map(|t| t.1.clone()).unwrap_or_default()
}

fn main() {
    let tasks: Tasks = Arc::default();
    let mut counter = 0;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Some(msg) = Obj::parse(&line) else { continue };
        let id = msg.get("id").map(str::to_string);
        let rid = id.clone().unwrap_or_else(|| "null".into());
        let params = msg.obj("params");
        let task_id = params.str("taskId").unwrap_or_default();
        let ok = |result: String| send(&format!(r#"{{"jsonrpc":"2.0","id":{rid},"result":{result}}}"#));
        match msg.str("method").as_deref() {
            Some("initialize") => ok(r#"{"protocolVersion":"2025-11-25","serverInfo":{"name":"tasks","version":"1"},"capabilities":{"tools":{},"tasks":{"list":{},"cancel":{},"requests":{"tools":{"call":{}}}}}}"#.into()),
            Some("tools/list") => ok(r#"{"tools":[{"name":"work","inputSchema":{"type":"object"}}]}"#.into()),
            Some("tools/call") if params.has("task") => {
                counter += 1;
                let tid = format!("task-{counter}");
                tasks.lock().unwrap().push((tid.clone(), "working".into()));
                ok(format!(r#"{{"task":{}}}"#, task_json(&tid, "working")));
                let seconds: f64 = params.obj("arguments").get("seconds").and_then(|s| s.trim().parse().ok()).unwrap_or(0.3);
                let tasks = tasks.clone();
                thread::spawn(move || {
                    thread::sleep(Duration::from_secs_f64(seconds));
                    set_status(&tasks, &tid, "completed");
                    send(&format!(r#"{{"jsonrpc":"2.0","method":"notifications/tasks/status","params":{}}}"#, task_json(&tid, "completed")));
                });
            }
            Some("tasks/get") => ok(task_json(&task_id, &status_of(&tasks, &task_id))),
            Some("tasks/result") => ok(format!(r#"{{"content":[{{"type":"text","text":{}}}]}}"#, encode_str(&format!("done {task_id}")))),
            Some("tasks/list") => {
                let all: Vec<String> = tasks.lock().unwrap().iter().map(|t| task_json(&t.0, &t.1)).collect();
                ok(format!(r#"{{"tasks":[{}]}}"#, all.join(",")));
            }
            Some("tasks/cancel") => {
                set_status(&tasks, &task_id, "cancelled");
                ok(task_json(&task_id, "cancelled"));
            }
            Some(other) if id.is_some() => send(&format!(
                r#"{{"jsonrpc":"2.0","id":{rid},"error":{{"code":-32601,"message":{}}}}}"#,
                encode_str(&format!("no {other}"))
            )),
            _ => {}
        }
    }
    std::process::exit(0);
}
