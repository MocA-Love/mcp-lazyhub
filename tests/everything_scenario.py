"""Drive the hub with the official MCP test server and check what each session saw.

  npm install --prefix /tmp/se @modelcontextprotocol/server-everything@2.4.0
  python3 tests/everything_scenario.py [--write] HUB -- node /tmp/se/node_modules/@modelcontextprotocol/server-everything/dist/index.js stdio

Each session's messages are compared with tests/everything_scenario.expected. The two sessions run
concurrently, so lines are compared per session, not across sessions. --write records a new
expectation. Hub-generated ids (hub-N) and timestamps are normalised.

The expectation was recorded with server-everything 2.4.0 and matched the original Python
implementation of the hub line for line.
"""
import asyncio
import json
import os
import re
import subprocess
import sys
import tempfile

WRITE = "--write" in sys.argv
if WRITE:
    sys.argv.remove("--write")
EXPECTED = os.path.join(os.path.dirname(os.path.abspath(__file__)), "everything_scenario.expected")
split = sys.argv.index("--")
HUB = sys.argv[1:split]
EVERYTHING = sys.argv[split + 1:]
TIMEOUT = 20


def norm(msg):
    text = json.dumps(msg, ensure_ascii=False, sort_keys=True)
    text = re.sub(r"hub-\d+", "hub-N", text)
    # the test server stamps some payloads with the time
    text = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z", "<time>", text)
    text = re.sub(r"created at \d{1,2}:\d\d:\d\d [AP]M", "created at <time>", text)
    return text


class Session:
    def __init__(self, name, reader, writer, out):
        self.name, self.reader, self.writer, self.out = name, reader, writer, out
        self.next_id = 0
        self.replies = {}
        self.task = asyncio.create_task(self._read())

    def note(self, kind, msg):
        self.out.append(f"{self.name} {kind} {norm(msg)}")

    async def _read(self):
        while line := await self.reader.readline():
            msg = json.loads(line)
            if "method" in msg and "id" in msg:
                self.note("<-request", {"method": msg["method"], "params": msg.get("params")})
                await self.send({"jsonrpc": "2.0", "id": msg["id"], "result": self.answer(msg)})
            elif "method" in msg:
                if msg["method"] == "notifications/message":
                    self.note("<-log", {"level": msg["params"].get("level")})
                else:
                    self.note("<-note", msg)
            else:
                fut = self.replies.pop(msg.get("id"), None)
                if fut:
                    fut.set_result(msg)
                else:
                    self.note("<-orphan", msg)

    def answer(self, msg):
        method, params = msg["method"], msg.get("params") or {}
        if method == "roots/list":
            return {"roots": [{"uri": f"file:///{self.name}", "name": self.name}]}
        if method == "sampling/createMessage":
            return {"role": "assistant", "content": {"type": "text", "text": f"sampled by {self.name}"},
                    "model": "test", "stopReason": "endTurn"}
        if method == "elicitation/create":
            if params.get("mode") == "url":
                return {"action": "accept"}
            props = (params.get("requestedSchema") or {}).get("properties") or {}
            content = {}
            for key, schema in props.items():
                t = schema.get("type")
                if "enum" in schema or "oneOf" in schema:
                    options = schema.get("enum") or [o.get("const") for o in schema["oneOf"]]
                    content[key] = options[0]
                elif t == "boolean":
                    content[key] = True
                elif t in ("number", "integer"):
                    content[key] = schema.get("minimum", 1)
                elif t == "array":
                    items = schema.get("items") or {}
                    options = items.get("enum") or [o.get("const") for o in items.get("anyOf", [])]
                    content[key] = options[:1]
                else:
                    content[key] = "x@example.com" if schema.get("format") == "email" else "text"
            return {"action": "accept", "content": content}
        return {}

    async def send(self, msg):
        self.writer.write((json.dumps(msg, ensure_ascii=False) + "\n").encode())
        await self.writer.drain()

    async def request(self, method, params=None, record=True, rid=None):
        self.next_id += 1
        rid = rid if rid is not None else self.next_id
        fut = self.replies[rid] = asyncio.get_running_loop().create_future()
        await self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params or {}})
        reply = await asyncio.wait_for(fut, TIMEOUT)
        if record:
            self.note(f"{method} ->", reply)
        return reply

    async def call(self, name, record=True, **kw):
        meta = kw.pop("_meta", None)
        params = {"name": name, "arguments": kw}
        if meta:
            params["_meta"] = meta
        return await self.request("tools/call", params, record)


async def main():
    tmp = tempfile.mkdtemp()
    config = os.path.join(tmp, "servers.json")
    with open(config, "w") as f:
        json.dump({"servers": {"everything": {
            "command": EVERYTHING[0], "args": EVERYTHING[1:], "idleTimeout": 60,
            "capabilities": {"elicitation": {"form": {}, "url": {}}, "roots": {"listChanged": False}, "sampling": {}}}}}, f)
    env = {**os.environ, "LAZYHUB_CONFIG": config, "LAZYHUB_STATE_DIR": tmp}
    hub = subprocess.Popen(HUB + ["serve"], env=env, stderr=subprocess.DEVNULL)
    endpoints = os.path.join(tmp, "endpoints.json")
    while not os.path.exists(endpoints):
        await asyncio.sleep(0.05)
    with open(endpoints) as f:
        eps = json.load(f)
    out = []

    async def open_session(name):
        ep = eps["servers"]["everything"]
        if "unix" in ep:
            r, w = await asyncio.open_unix_connection(ep["unix"], limit=2**25)
        else:
            r, w = await asyncio.open_connection(*ep["tcp"], limit=2**25)
            w.write(f"{eps['token']}\n".encode())
        s = Session(name, r, w, out)
        await s.request("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                       "clientInfo": {"name": name, "version": "0"}}, record=(name == "A"))
        await s.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        return s

    try:
        a = await open_session("A")
        await asyncio.sleep(1)  # let start-up requests (roots/list) and notifications settle
        out.append("--- lists")
        for m in ("tools/list", "prompts/list", "resources/list", "resources/templates/list"):
            await a.request(m)
        b = await open_session("B")

        out.append("--- plain tool calls")
        await a.call("echo", message="こんにちは <&> \u2028 😀")
        await a.call("get-sum", a=2, b=3.5)
        await a.call("get-tiny-image")
        await a.call("get-structured-content", location="New York")
        await a.call("get-annotated-message", messageType="error", includeImage=True)
        await a.call("get-resource-links", count=3)
        await a.call("get-resource-reference", resourceType="Text", resourceId=2)
        await a.call("no-such-tool")
        await b.request("prompts/get", {"name": "args-prompt", "arguments": {"city": "Tokyo", "state": "JP"}})
        await b.request("completion/complete", {"ref": {"type": "ref/prompt", "name": "completable-prompt"},
                                                "argument": {"name": "department", "value": "E"}})
        await b.request("resources/read", {"uri": "demo://resource/static/document/architecture.md"})

        out.append("--- 2,000,000 characters")
        big = "あ" * 2_000_000
        # the test server caps echo input; fall back to a size it accepts if it refuses
        reply = await a.call("echo", record=False, message=big)
        if "result" in reply:
            text = reply["result"]["content"][0]["text"]
            out.append(f"A big echo intact={text.endswith(big)} length={len(text)}")
        else:
            a.note("big echo ->", reply)

        out.append("--- progress to the right caller, same token in both sessions")
        r1, r2 = await asyncio.gather(
            a.call("trigger-long-running-operation", duration=1, steps=3, _meta={"progressToken": "p"}),
            b.call("trigger-long-running-operation", duration=1, steps=3, _meta={"progressToken": "p"}))

        out.append("--- cancel one call, the other session continues")
        a.next_id += 1
        cancelled_id = a.next_id
        a.replies[cancelled_id] = asyncio.get_running_loop().create_future()
        await a.send({"jsonrpc": "2.0", "id": cancelled_id, "method": "tools/call",
                      "params": {"name": "trigger-long-running-operation", "arguments": {"duration": 3, "steps": 3}}})
        other = asyncio.create_task(b.call("trigger-long-running-operation", duration=1, steps=2))
        await asyncio.sleep(0.3)
        await a.send({"jsonrpc": "2.0", "method": "notifications/cancelled",
                      "params": {"requestId": cancelled_id, "reason": "test"}})
        await other
        await asyncio.sleep(3)
        out.append(f"A cancelled call got a reply={cancelled_id not in a.replies}")
        await a.call("echo", message="after cancel")

        out.append("--- subscriptions")
        uri = "demo://resource/dynamic/text/1"
        await a.request("resources/subscribe", {"uri": uri})
        await b.request("resources/subscribe", {"uri": uri})
        await a.call("trigger-resource-update", uri=uri)
        await asyncio.sleep(0.5)
        await a.request("resources/unsubscribe", {"uri": uri})
        await a.call("trigger-resource-update", uri=uri)
        await asyncio.sleep(0.5)
        await b.request("resources/unsubscribe", {"uri": uri})

        out.append("--- logs go to the only busy session")
        await a.call("trigger-log-messages")
        await asyncio.sleep(0.5)

        out.append("--- list_changed reaches every session")
        await b.call("trigger-list-changed", list="tools")
        await asyncio.sleep(0.5)
        await a.request("tools/list", record=False)

        out.append("--- requests from the server go to the caller")
        await a.call("get-roots-list")
        await b.call("trigger-sampling-request", prompt="hi", maxTokens=10)
        await a.call("trigger-elicitation-request")
        await b.call("trigger-multi-step-elicitation")
        await a.call("trigger-url-elicitation", url="https://example.com/x", message="go",
                     elicitationId="e-1")
        await asyncio.sleep(0.5)

        out.append("--- logging/setLevel and ping are answered by the hub")
        await a.request("logging/setLevel", {"level": "debug"})
        await a.request("ping")
        out.append("--- server/discover is refused")
        await a.request("server/discover")
    finally:
        hub.terminate()
        hub.wait(10)
    if WRITE:
        with open(EXPECTED, "w", encoding="utf-8") as f:
            f.write("\n".join(out) + "\n")
        print(f"wrote {EXPECTED} ({len(out)} lines)")
        return
    with open(EXPECTED, encoding="utf-8") as f:
        expected = f.read().rstrip("\n").split("\n")
    failed = False
    for who in ("A", "B"):
        def pick(lines):
            return [l for l in lines if l.startswith(f"{who} ") or l.startswith("---")]
        if pick(out) != pick(expected):
            failed = True
            import difflib
            print(f"session {who} differs:")
            print("\n".join(difflib.unified_diff(pick(expected), pick(out), "expected", "actual", lineterm="")))
        else:
            print(f"session {who}: {len([l for l in out if l.startswith(who + ' ')])} messages as expected")
    sys.exit(1 if failed else 0)


asyncio.run(main())
