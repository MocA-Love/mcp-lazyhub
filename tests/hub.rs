//! The hub: sharing one server, idle stop, list cache, tasks.

mod support;

use std::collections::HashSet;
use std::thread;
use std::time::Duration;
use support::{process_alive, text_of, Hub};

fn sleep(seconds: f64) {
    thread::sleep(Duration::from_secs_f64(seconds));
}

// ---- sharing

#[test]
fn sessions_share_one_server() {
    let hub = Hub::start("fake_server", &[], "30");
    let clients: Vec<_> = (0..3).map(|_| hub.connect()).collect();
    let pids: HashSet<String> = thread::scope(|s| {
        let calls: Vec<_> = clients.iter().map(|c| s.spawn(|| c.call("pid", None).unwrap())).collect();
        calls.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(pids.len(), 1);
    assert_eq!(hub.status().get("starts"), Some("1"));
}

#[test]
fn routes_replies_and_progress_to_the_caller() {
    let hub = Hub::start("fake_server", &[], "30");
    let (a, b) = (hub.connect(), hub.connect());
    let results = thread::scope(|s| {
        let ra = s.spawn(|| a.call("slow", Some("t")).unwrap());
        let rb = s.spawn(|| b.call("slow", Some("t")).unwrap());
        [ra.join().unwrap(), rb.join().unwrap()]
    });
    assert_eq!(results, ["done", "done"]);
    for client in [&a, &b] {
        let tokens: Vec<_> = client.drain().iter().map(|m| m.obj("params").str("progressToken").unwrap()).collect();
        assert_eq!(tokens, ["t", "t", "t"]);
    }
}

#[test]
fn forwards_elicitation_to_the_calling_session() {
    let hub = Hub::start("fake_server", &[], "30");
    let (a, _b) = (hub.connect(), hub.connect());
    let reply = a.start_request(&a.take_id().to_string(), "tools/call", r#"{"name":"ask","arguments":{}}"#);
    let question = a.next_message();
    assert_eq!(question.str("method").as_deref(), Some("elicitation/create"));
    a.send(&format!(r#"{{"jsonrpc":"2.0","id":{},"result":{{"action":"accept"}}}}"#, question.get("id").unwrap()));
    let reply = reply.recv_timeout(support::WAIT).unwrap();
    assert_eq!(text_of(&reply).as_deref(), Some("accept"));
}

#[test]
fn restarts_after_the_server_exits() {
    let hub = Hub::start("fake_server", &[], "30");
    let client = hub.connect();
    let before = client.call("pid", None).unwrap();
    assert!(client.call("crash", None).unwrap_err().has("error"));
    assert_ne!(client.call("pid", None).unwrap(), before);
}

#[test]
fn many_concurrent_calls_are_not_mixed_up() {
    let hub = Hub::start("fake_server", &[], "30");
    let clients: Vec<_> = (0..10).map(|_| hub.connect()).collect();
    let results: Vec<String> = thread::scope(|s| {
        let mut calls = Vec::new();
        for (n, client) in clients.iter().enumerate() {
            for i in 0..10 {
                calls.push(s.spawn(move || client.call("slow", Some(&format!("c{n}-{i}"))).unwrap()));
            }
        }
        calls.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(results.iter().all(|r| r == "done"));
    for (n, client) in clients.iter().enumerate() {
        let tokens: Vec<_> = client.drain().iter().map(|m| m.obj("params").str("progressToken").unwrap()).collect();
        assert_eq!(tokens.len(), 30);
        assert!(tokens.iter().all(|t| t.starts_with(&format!("c{n}-"))), "{tokens:?}");
    }
}

// ---- idle stop

#[test]
fn stops_the_server_when_idle() {
    let hub = Hub::start("fake_server", &[], "1");
    hub.connect().call("pid", None).unwrap();
    sleep(1.5);
    assert_eq!(hub.status().get("running"), Some("false"));
}

#[test]
fn answers_from_cache_while_sleeping() {
    let hub = Hub::start("fake_server", &[], "1");
    hub.connect().request("tools/list", "{}");
    sleep(1.5);
    let tools = hub.connect().request("tools/list", "{}");
    let list = support::json::items(tools.obj("result").get("tools").unwrap()).unwrap();
    assert_eq!(list.len(), 4);
    let status = hub.status();
    assert_eq!((status.get("running"), status.get("starts")), (Some("false"), Some("1")));
}

// ---- list cache

#[test]
fn caches_only_complete_lists() {
    let hub = Hub::start("fake_server", &["--paged"], "30");
    let client = hub.connect();
    let first = client.request("tools/list", "{}");
    assert_eq!(first.obj("result").str("nextCursor").as_deref(), Some("p2"));
    let second = client.request("tools/list", r#"{"cursor":"p2"}"#);
    assert!(!second.obj("result").has("nextCursor"));
    let again = client.request("tools/list", "{}");
    let names: Vec<_> = support::json::items(again.obj("result").get("tools").unwrap())
        .unwrap()
        .iter()
        .map(|t| support::json::Obj::parse(t).unwrap().str("name").unwrap())
        .collect();
    assert_eq!(names, ["pid", "slow"]);
}

// ---- odd servers and settings

#[test]
fn survives_a_deeply_nested_initialize_result() {
    let mut hub = Hub::start("fake_server", &["--deep"], "30");
    let client = hub.connect();
    let first = client.call("pid", None).unwrap();
    assert!(client.call("crash", None).unwrap_err().has("error"));
    // the second start compares the new initialize result with the cached one
    assert_ne!(client.call("pid", None).unwrap(), first);
    assert!(hub.alive());
}

#[test]
fn starts_with_a_huge_idle_timeout() {
    let mut hub = Hub::start("fake_server", &[], "1e20");
    let pid = hub.connect().call("pid", None).unwrap();
    assert!(pid.chars().all(|c| c.is_ascii_digit()), "{pid}");
    assert!(hub.alive());
}

#[test]
fn waits_for_the_old_server_before_starting_a_new_one() {
    let hub = Hub::start("fake_server", &["--linger"], "1");
    let client = hub.connect();
    let old: u32 = client.call("pid", None).unwrap().parse().unwrap();
    sleep(1.3); // the idle stop is now waiting for the lingering server
    let new: u32 = client.call("pid", None).unwrap().parse().unwrap();
    assert_ne!(old, new);
    assert!(!process_alive(old), "the old server was still running when the new one answered");
}

// ---- tasks

#[test]
fn tasks_belong_to_the_session_that_created_them() {
    let hub = Hub::start("task_server", &[], "1");
    let (a, b) = (hub.connect(), hub.connect());
    let created = a.request("tools/call", r#"{"name":"work","arguments":{"seconds":0.3},"task":{}}"#);
    let task_id = created.obj("result").obj("task").str("taskId").unwrap();
    let params = format!(r#"{{"taskId":"{task_id}"}}"#);
    for method in ["tasks/get", "tasks/result", "tasks/cancel"] {
        let reply = b.request(method, &params);
        assert_eq!(reply.obj("error").str("message"), Some(format!("Task not found: {task_id}")), "{method}");
    }
    assert_eq!(b.request("tasks/list", "{}").obj("result").get("tasks"), Some("[]"));
    let status = a.next_message();
    assert!(support::json::equal(
        status.get("params").unwrap(),
        &format!(r#"{{"taskId":"{task_id}","status":"completed"}}"#)
    ));
    assert!(b.drain().is_empty());
    assert_eq!(a.request("tasks/get", &params).obj("result").str("status").as_deref(), Some("completed"));
}

#[test]
fn a_running_task_keeps_the_server_up() {
    let hub = Hub::start("task_server", &[], "1");
    let a = hub.connect();
    let created = a.request("tools/call", r#"{"name":"work","arguments":{"seconds":2.5},"task":{}}"#);
    let task_id = created.obj("result").obj("task").str("taskId").unwrap();
    let status = a.next_message(); // arrives after longer than idleTimeout
    assert!(support::json::equal(
        status.get("params").unwrap(),
        &format!(r#"{{"taskId":"{task_id}","status":"completed"}}"#)
    ));
    sleep(1.5);
    assert_eq!(hub.status().get("running"), Some("false"));
}
