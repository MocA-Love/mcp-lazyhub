"""A stdio MCP server that runs tools/call as tasks when asked (params.task)."""
import json
import sys
import threading
import time

lock = threading.Lock()
tasks = {}
counter = [0]


def send(msg):
    with lock:
        sys.stdout.write(json.dumps(msg) + "\n")
        sys.stdout.flush()


def run(task_id, seconds):
    time.sleep(seconds)
    tasks[task_id]["status"] = "completed"
    send({"jsonrpc": "2.0", "method": "notifications/tasks/status",
          "params": {"taskId": task_id, "status": "completed"}})


for line in sys.stdin:
    msg = json.loads(line)
    method, rid, params = msg.get("method"), msg.get("id"), msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {
            "protocolVersion": "2025-11-25", "serverInfo": {"name": "tasks", "version": "1"},
            "capabilities": {"tools": {}, "tasks": {"list": {}, "cancel": {}, "requests": {"tools": {"call": {}}}}}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": rid, "result": {"tools": [{"name": "work", "inputSchema": {"type": "object"}}]}})
    elif method == "tools/call" and "task" in params:
        counter[0] += 1
        task_id = f"task-{counter[0]}"
        tasks[task_id] = {"taskId": task_id, "status": "working"}
        send({"jsonrpc": "2.0", "id": rid, "result": {"task": dict(tasks[task_id])}})
        threading.Thread(target=run, args=(task_id, params["arguments"].get("seconds", 0.3)), daemon=True).start()
    elif method == "tasks/get":
        send({"jsonrpc": "2.0", "id": rid, "result": dict(tasks[params["taskId"]])})
    elif method == "tasks/result":
        send({"jsonrpc": "2.0", "id": rid, "result": {"content": [{"type": "text", "text": f"done {params['taskId']}"}]}})
    elif method == "tasks/list":
        send({"jsonrpc": "2.0", "id": rid, "result": {"tasks": [dict(t) for t in tasks.values()]}})
    elif method == "tasks/cancel":
        tasks[params["taskId"]]["status"] = "cancelled"
        send({"jsonrpc": "2.0", "id": rid, "result": dict(tasks[params["taskId"]])})
    elif rid is not None:
        send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"no {method}"}})
