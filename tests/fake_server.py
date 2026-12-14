"""A minimal stdio MCP server used by the tests."""
import json
import os
import sys
import threading
import time

lock = threading.Lock()
answers = {}


def send(msg):
    with lock:
        sys.stdout.write(json.dumps(msg) + "\n")
        sys.stdout.flush()


def reply(req_id, text):
    send({"jsonrpc": "2.0", "id": req_id, "result": {"content": [{"type": "text", "text": text}]}})


def call(req_id, params):
    name = params["name"]
    if name == "pid":
        reply(req_id, str(os.getpid()))
    elif name == "slow":
        token = params.get("_meta", {}).get("progressToken")
        for step in range(1, 4):
            time.sleep(0.1)
            send({"jsonrpc": "2.0", "method": "notifications/progress",
                  "params": {"progressToken": token, "progress": step, "total": 3}})
        reply(req_id, "done")
    elif name == "ask":
        answered = threading.Event()
        answers[str(req_id)] = answered
        send({"jsonrpc": "2.0", "id": f"ask-{req_id}", "method": "elicitation/create",
              "params": {"mode": "form", "message": "ok?", "requestedSchema": {"type": "object"}}})
        answered.wait(5)
        reply(req_id, answers.pop(str(req_id)).value)
    elif name == "crash":
        os._exit(1)


for line in sys.stdin:
    msg = json.loads(line)
    if "method" not in msg:
        event = answers[msg["id"].removeprefix("ask-")]
        event.value = msg["result"]["action"]
        event.set()
    elif msg["method"] == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fake", "version": "1"}}
        if "--deep" in sys.argv:
            deep = {}
            for _ in range(3000):
                deep = {"d": deep}
            result["capabilities"]["experimental"] = deep
        send({"jsonrpc": "2.0", "id": msg["id"], "result": result})
    elif msg["method"] == "tools/list":
        tools = [{"name": n, "inputSchema": {"type": "object"}} for n in ("pid", "slow", "ask", "crash")]
        if "--paged" in sys.argv:
            cursor = (msg.get("params") or {}).get("cursor")
            page = {"tools": tools[2:]} if cursor == "p2" else {"tools": tools[:2], "nextCursor": "p2"}
            send({"jsonrpc": "2.0", "id": msg["id"], "result": page})
        else:
            send({"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": tools}})
    elif msg["method"] == "tools/call":
        threading.Thread(target=call, args=(msg["id"], msg["params"]), daemon=True).start()

if "--linger" in sys.argv:
    time.sleep(3)  # keep running for a while after stdin closes
