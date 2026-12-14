"""Black-box tests for the lazyhub binary.

  cargo build --release && python3 -m unittest discover -s tests

Set LAZYHUB_BIN to test another build.
"""
import asyncio
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
HUB = os.environ.get("LAZYHUB_BIN") or os.path.join(
    ROOT, "target", "release", "lazyhub.exe" if sys.platform == "win32" else "lazyhub")


class Client:
    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer
        self.next_id = 0
        self.replies = {}
        self.messages = asyncio.Queue()
        self.reading = asyncio.create_task(self._read())

    async def _read(self):
        while line := await self.reader.readline():
            msg = json.loads(line)
            future = self.replies.pop(msg.get("id"), None) if "method" not in msg else None
            if future:
                future.set_result(msg)
            else:
                self.messages.put_nowait(msg)

    async def send(self, msg):
        self.writer.write((json.dumps(msg) + "\n").encode())
        await self.writer.drain()

    async def request(self, method, params=None):
        self.next_id += 1
        future = self.replies[self.next_id] = asyncio.get_running_loop().create_future()
        await self.send({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params or {}})
        return await asyncio.wait_for(future, 10)

    async def call(self, tool, **meta):
        params = {"name": tool, "arguments": {}}
        if meta:
            params["_meta"] = meta
        response = await self.request("tools/call", params)
        return response["result"]["content"][0]["text"] if "result" in response else response

    def close(self):
        self.reading.cancel()
        self.writer.close()


class HubTestCase(unittest.IsolatedAsyncioTestCase):
    idle_timeout = 30
    server_script = "fake_server.py"
    server_args = ()

    async def asyncSetUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        config = os.path.join(self.tmp.name, "servers.json")
        with open(config, "w") as f:
            json.dump({"servers": {"fake": {
                "command": sys.executable, "args": ["-I", os.path.join(HERE, self.server_script), *self.server_args],
                "idleTimeout": self.idle_timeout}}}, f)
        self.env = {**os.environ, "LAZYHUB_CONFIG": config, "LAZYHUB_STATE_DIR": self.tmp.name}
        self.hub = subprocess.Popen([HUB, "serve"], env=self.env, stderr=subprocess.DEVNULL)
        self.clients = []
        endpoints = os.path.join(self.tmp.name, "endpoints.json")
        while not os.path.exists(endpoints):
            await asyncio.sleep(0.05)
        with open(endpoints) as f:
            self.endpoints = json.load(f)

    async def asyncTearDown(self):
        for client in self.clients:
            client.close()
        if self.hub.poll() is None:
            self.hub.terminate()
            self.hub.wait(10)
        self.tmp.cleanup()

    async def open(self, endpoint):
        if "unix" in endpoint:
            return await asyncio.open_unix_connection(endpoint["unix"], limit=2**24)
        reader, writer = await asyncio.open_connection(*endpoint["tcp"], limit=2**24)
        writer.write(f"{self.endpoints['token']}\n".encode())
        return reader, writer

    async def connect(self):
        reader, writer = await self.open(self.endpoints["servers"]["fake"])
        client = Client(reader, writer)
        self.clients.append(client)
        await client.request("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                            "clientInfo": {"name": "test", "version": "0"}})
        await client.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        return client

    async def status(self):
        reader, writer = await self.open(self.endpoints["control"])
        servers = json.loads(await reader.read())["servers"]
        writer.close()
        return servers[0]


class SharingTest(HubTestCase):
    async def test_sessions_share_one_server(self):
        clients = [await self.connect() for _ in range(3)]
        pids = await asyncio.gather(*(c.call("pid") for c in clients))
        self.assertEqual(len(set(pids)), 1)
        self.assertEqual((await self.status())["starts"], 1)

    async def test_routes_replies_and_progress_to_the_caller(self):
        a, b = await self.connect(), await self.connect()
        results = await asyncio.gather(a.call("slow", progressToken="t"), b.call("slow", progressToken="t"))
        self.assertEqual(results, ["done", "done"])
        for client in (a, b):
            progress = [client.messages.get_nowait() for _ in range(client.messages.qsize())]
            self.assertEqual([m["params"]["progressToken"] for m in progress], ["t", "t", "t"])

    async def test_forwards_elicitation_to_the_calling_session(self):
        a, _ = await self.connect(), await self.connect()
        call = asyncio.create_task(a.call("ask"))
        question = await asyncio.wait_for(a.messages.get(), 10)
        self.assertEqual(question["method"], "elicitation/create")
        await a.send({"jsonrpc": "2.0", "id": question["id"], "result": {"action": "accept"}})
        self.assertEqual(await call, "accept")

    async def test_restarts_after_the_server_exits(self):
        client = await self.connect()
        before = await client.call("pid")
        self.assertIn("error", await client.call("crash"))
        self.assertNotEqual(await client.call("pid"), before)

    async def test_many_concurrent_calls_are_not_mixed_up(self):
        clients = [await self.connect() for _ in range(10)]

        async def burst(n, client):
            calls = [client.call("slow", progressToken=f"c{n}-{i}") for i in range(10)]
            return await asyncio.gather(*calls)

        results = await asyncio.gather(*(burst(n, c) for n, c in enumerate(clients)))
        self.assertEqual({r for rs in results for r in rs}, {"done"})
        for n, client in enumerate(clients):
            tokens = [client.messages.get_nowait()["params"]["progressToken"] for _ in range(client.messages.qsize())]
            self.assertEqual(len(tokens), 30)
            self.assertTrue(all(t.startswith(f"c{n}-") for t in tokens))


class IdleTest(HubTestCase):
    idle_timeout = 1

    async def test_stops_the_server_when_idle(self):
        await (await self.connect()).call("pid")
        await asyncio.sleep(1.5)
        self.assertFalse((await self.status())["running"])

    async def test_answers_from_cache_while_sleeping(self):
        await (await self.connect()).request("tools/list")
        await asyncio.sleep(1.5)
        tools = await (await self.connect()).request("tools/list")
        self.assertEqual(len(tools["result"]["tools"]), 4)
        status = await self.status()
        self.assertEqual((status["running"], status["starts"]), (False, 1))


class PagedListTest(HubTestCase):
    server_args = ("--paged",)

    async def test_caches_only_complete_lists(self):
        client = await self.connect()
        first = await client.request("tools/list")
        self.assertEqual(first["result"]["nextCursor"], "p2")
        second = await client.request("tools/list", {"cursor": "p2"})
        self.assertNotIn("nextCursor", second["result"])
        again = await client.request("tools/list")
        self.assertEqual([t["name"] for t in again["result"]["tools"]], ["pid", "slow"])


class DeepInitializeTest(HubTestCase):
    server_args = ("--deep",)

    async def test_survives_a_deeply_nested_initialize_result(self):
        client = await self.connect()
        first = await client.call("pid")
        self.assertIn("error", await client.call("crash"))
        # the second start compares the new initialize result with the cached one
        self.assertNotEqual(await client.call("pid"), first)
        self.assertIsNone(self.hub.poll())


class HugeIdleTimeoutTest(HubTestCase):
    idle_timeout = 1e20

    async def test_starts_with_a_huge_idle_timeout(self):
        client = await self.connect()
        self.assertTrue((await client.call("pid")).isdigit())
        self.assertIsNone(self.hub.poll())


class StopRaceTest(HubTestCase):
    idle_timeout = 1
    server_args = ("--linger",)

    async def test_waits_for_the_old_server_before_starting_a_new_one(self):
        client = await self.connect()
        old = int(await client.call("pid"))
        await asyncio.sleep(1.3)  # the idle stop is now waiting for the lingering server
        new = int(await client.call("pid"))
        self.assertNotEqual(old, new)
        if sys.platform == "win32":  # os.kill(pid, 0) would send CTRL_C_EVENT there
            listed = subprocess.run(["tasklist", "/FI", f"PID eq {old}"], capture_output=True, text=True).stdout
            alive = str(old) in listed
        else:
            alive = True
            try:
                os.kill(old, 0)
            except OSError:
                alive = False
        self.assertFalse(alive, "the old server was still running when the new one answered")


class TaskTest(HubTestCase):
    idle_timeout = 1
    server_script = "task_server.py"

    async def test_tasks_belong_to_the_session_that_created_them(self):
        a, b = await self.connect(), await self.connect()
        created = await a.request("tools/call", {"name": "work", "arguments": {"seconds": 0.3}, "task": {}})
        task_id = created["result"]["task"]["taskId"]
        for method in ("tasks/get", "tasks/result", "tasks/cancel"):
            reply = await b.request(method, {"taskId": task_id})
            self.assertEqual(reply["error"]["message"], f"Task not found: {task_id}")
        self.assertEqual((await b.request("tasks/list"))["result"]["tasks"], [])
        status = await asyncio.wait_for(a.messages.get(), 5)
        self.assertEqual(status["params"], {"taskId": task_id, "status": "completed"})
        self.assertTrue(b.messages.empty())
        self.assertEqual((await a.request("tasks/get", {"taskId": task_id}))["result"]["status"], "completed")

    async def test_a_running_task_keeps_the_server_up(self):
        a = await self.connect()
        created = await a.request("tools/call", {"name": "work", "arguments": {"seconds": 2.5}, "task": {}})
        task_id = created["result"]["task"]["taskId"]
        status = await asyncio.wait_for(a.messages.get(), 5)  # longer than idleTimeout
        self.assertEqual(status["params"], {"taskId": task_id, "status": "completed"})
        await asyncio.sleep(1.5)
        self.assertFalse((await self.status())["running"])


class ConnectTest(HubTestCase):
    def bridge(self, **env):
        return subprocess.Popen([HUB, "connect", "fake"], env={**self.env, **env},
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def start_hub(self):
        self.hub = subprocess.Popen([HUB, "serve"], env=self.env, stderr=subprocess.DEVNULL)

    def stop_hub(self):
        self.hub.terminate()
        self.hub.wait(10)

    @staticmethod
    def exchange(p, msg):
        p.stdin.write((json.dumps(msg) + "\n").encode())
        p.stdin.flush()
        return json.loads(p.stdout.readline())

    def handshake(self, p):
        reply = self.exchange(p, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
        self.assertIn("result", reply)
        p.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        p.stdin.flush()

    def call(self, p, rid, tool):
        return self.exchange(p, {"jsonrpc": "2.0", "id": rid, "method": "tools/call",
                                 "params": {"name": tool, "arguments": {}}})

    async def test_bridges_stdio_to_the_hub(self):
        p = self.bridge()
        self.handshake(p)
        self.assertIn("result", self.call(p, 2, "pid"))
        p.kill()
        p.wait()

    async def test_reconnects_after_the_hub_restarts(self):
        p = self.bridge()
        self.handshake(p)
        self.assertIn("result", self.call(p, 2, "pid"))
        self.stop_hub()
        self.start_hub()
        # the client does not initialize again, and does not see the replayed handshake
        reply = self.call(p, 3, "pid")
        self.assertEqual(reply["id"], 3)
        self.assertIn("result", reply)
        p.kill()
        p.wait()

    async def test_answers_waiting_requests_when_the_hub_goes_away(self):
        p = self.bridge()
        self.handshake(p)
        p.stdin.write(b'{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"ask","arguments":{}}}\n')
        p.stdin.flush()
        question = json.loads(p.stdout.readline())
        self.assertEqual(question["method"], "elicitation/create")
        self.stop_hub()
        reply = json.loads(p.stdout.readline())
        self.assertEqual(reply["id"], 7)
        self.assertIn("lost the connection", reply["error"]["message"])
        p.kill()
        p.wait()

    async def test_gives_up_when_the_hub_does_not_come_back(self):
        p = self.bridge(LAZYHUB_RECONNECT_SECONDS="1")
        self.handshake(p)
        self.stop_hub()
        self.assertEqual(p.wait(10), 1)  # stdin is still open

    async def test_exits_when_the_client_closes_stdin(self):
        p = self.bridge()
        self.handshake(p)
        p.stdin.close()
        self.assertEqual(p.wait(5), 0)

    async def test_exits_when_the_client_leaves_during_a_reconnect(self):
        p = self.bridge()
        self.handshake(p)
        self.stop_hub()
        await asyncio.sleep(0.5)
        p.stdin.close()
        self.assertEqual(p.wait(5), 0)

    async def test_reports_an_unknown_server(self):
        r = subprocess.run([HUB, "connect", "missing"], env=self.env, stdin=subprocess.DEVNULL,
                           capture_output=True, text=True, timeout=20)
        self.assertEqual(r.returncode, 1)
        self.assertIn("does not serve 'missing'", r.stderr)

    async def test_reports_an_unreachable_hub(self):
        self.stop_hub()
        r = subprocess.run([HUB, "connect", "fake"], env={**self.env, "LAZYHUB_CONNECT_SECONDS": "0.5"},
                           stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=20)
        self.assertEqual(r.returncode, 1)
        self.assertIn("cannot reach 'fake'", r.stderr)


if __name__ == "__main__":
    unittest.main()
