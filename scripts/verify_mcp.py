"""MCP stdio and multi-process checks, exclusively in temporary data.

Build memivy-mcp and memivy-core's memory_probe first. An optional --binary
points at the actual bundled sidecar. No model or client credentials required.
"""
import argparse
import concurrent.futures
import fcntl
import json
import os
from pathlib import Path
import queue
import sqlite3
import subprocess
import tempfile
import threading
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
META = {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "memivy-synthetic-check", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {}}
EXPECTED_TOOLS = ["memory_capture", "wiki_index", "wiki_read", "wiki_search"]


class Client:
    def __init__(self, binary, data, latest=False, finish_handshake=True):
        self.latest, self.serial = latest, 0
        self.process = subprocess.Popen([str(binary)], env={**os.environ, "MEMIVY_DATA_DIR": str(data)},
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.lines = queue.Queue()

        def read():
            for line in self.process.stdout:
                self.lines.put(line)
            self.lines.put(None)

        threading.Thread(target=read, daemon=True).start()
        if latest:
            discovery = self.call("server/discover")
            assert discovery["supportedVersions"] == ["2025-11-25", "2026-07-28"], discovery
        else:
            info = self.call("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                            "clientInfo": {"name": "memivy-synthetic-check", "version": "1"}})
            assert info["serverInfo"]["name"] == "memivy"
            assert info["protocolVersion"] == "2025-11-25"
            if finish_handshake:
                self.process.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
                self.process.stdin.flush()

    def call(self, method, params=None, error=False):
        self.serial += 1
        params = dict(params or {})
        if self.latest:
            params["_meta"] = META
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.serial, "method": method, "params": params}) + '\n')
        self.process.stdin.flush()
        while True:
            line = self.lines.get(timeout=10)
            assert line, "MCP exited before response"
            reply = json.loads(line)
            if "id" not in reply:
                continue
            assert reply["id"] == self.serial, reply
            assert ("error" in reply) == error, reply
            return reply.get("error" if error else "result")

    def tool(self, name, args, failed=False):
        result = self.call("tools/call", {"name": name, "arguments": args})
        assert bool(result.get("isError")) == failed, result
        assert json.loads(result["content"][0]["text"]) == result["structuredContent"]
        return result["structuredContent"]

    def close(self, kill=False):
        if kill:
            self.process.kill()
        else:
            self.process.stdin.close()
        self.process.wait(timeout=8)
        if not kill:
            assert self.process.returncode == 0
        stderr = self.process.stderr.read()
        assert not stderr, stderr


def vault_local_dir(data: Path) -> Path:
    meta_path = data / "vault" / ".memivy" / "vault-meta.json"
    meta = json.loads(meta_path.read_text())
    return data / "vaults" / meta["vault_id"]


def check_update_shutdown(binary, data, connected, args, receipt):
    preference = (data / 'mcp.json').read_bytes()
    initializing = Client(binary, data, finish_handshake=False)
    sessions = (connected, initializing)
    in_flight = {**args, 'request_id': str(uuid.uuid4()),
                 'text': 'Capture in progress during update',
                 'title': 'In-flight capture',
                 'context': 'This capture started before the update.'}
    locks_dir = data / 'locks'
    local_dir = vault_local_dir(data)
    write_lock_path = local_dir / 'write.lock'
    write_lock_path.touch(exist_ok=True)
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as worker, \
                write_lock_path.open('r+b') as write_lock, \
                (locks_dir / 'mcp-admission.lock').open('r+b') as admission, \
                (locks_dir / 'mcp.lock').open('r+b') as requests, \
                (locks_dir / 'mcp-update.lock').open('r+b') as update:
            # Block the in-flight capture at the vault write lock after it acquires mcp.lock.
            fcntl.flock(write_lock, fcntl.LOCK_EX)
            reply = worker.submit(connected.tool, 'memory_capture', in_flight)
            deadline = time.monotonic() + 4
            while True:
                try:
                    fcntl.flock(requests, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    break
                fcntl.flock(requests, fcntl.LOCK_UN)
                assert time.monotonic() < deadline, "MCP capture did not enter the request gate"
                time.sleep(.01)
            # Close admission, release write lock, and drain the actual in-flight request before notifying sessions.
            fcntl.flock(admission, fcntl.LOCK_EX)
            fcntl.flock(write_lock, fcntl.LOCK_UN)
            fcntl.flock(requests, fcntl.LOCK_EX)
            fcntl.flock(update, fcntl.LOCK_EX)
            updated_receipt = reply.result(timeout=6)
            for client in sessions:
                assert client.process.wait(timeout=6) == 0
                assert not client.process.stdin.closed, "Update must close without client EOF"
                client.close()
            raced = subprocess.run([str(binary)], env={**os.environ, "MEMIVY_DATA_DIR": str(data)},
                                   input='', capture_output=True, text=True, timeout=4)
            assert raced.returncode == 1 and not raced.stdout
            assert raced.stderr.strip() == 'Memivy is currently updating', raced.stderr
    finally:
        for client in sessions:
            if client.process.poll() is None:
                client.close(kill=True)
    assert (data / 'mcp.json').read_bytes() == preference
    reconnected = Client(binary, data, latest=True)
    try:
        assert reconnected.tool('memory_capture', args)['raw_id'] == receipt['raw_id']
        assert reconnected.tool('memory_capture', in_flight)['raw_id'] == updated_receipt['raw_id']
    finally:
        reconnected.close()


def check(binary):
    probe = Path(os.environ.get('MEMIVY_TEST_PROBE', ROOT / 'target/debug/examples/memory_probe'))
    with tempfile.TemporaryDirectory(prefix="memivy-mcp-") as tmp:
        data = Path(tmp) / "library"
        data.mkdir(parents=True, exist_ok=True)
        client = Client(binary, data)

        def switch(enabled):
            temp = data / "mcp-test.tmp"
            temp.write_text(json.dumps({"enabled": enabled}))
            temp.chmod(0o600)
            temp.replace(data / "mcp.json")

        args = {
            "request_id": str(uuid.uuid4()),
            "text": "I set the field kit budget to 750.\nKeep this verbatim raw note.",
            "title": "Field kit budget",
            "context": "Synthetic budget decision context.",
            "source_app": "Synthetic Agent",
            "project": "Test project",
            "session_uri": "https://example.test/session",
        }
        tools = {tool["name"]: tool for tool in client.call("tools/list")["tools"]}
        assert sorted(tools) == EXPECTED_TOOLS, sorted(tools)
        for tool in tools.values():
            assert tool["annotations"]["openWorldHint"] is False, tool
        assert set(tools["memory_capture"]["inputSchema"]["required"]) == {"request_id", "title", "text", "source_app"}

        switch(False)
        for name, payload in [
            ("memory_capture", args),
            ("wiki_index", {}),
            ("wiki_search", {"queries": ["field kit budget"]}),
            ("wiki_read", {"raw_paths": ["raw/2026-01/missing.md"]}),
        ]:
            assert client.tool(name, payload, failed=True)["code"] == "mcp_disabled"
        switch(True)

        missing_title = {k: v for k, v in args.items() if k != "title"}
        missing_title["request_id"] = str(uuid.uuid4())
        assert client.call("tools/call", {"name": "memory_capture", "arguments": missing_title})["isError"]

        receipt = client.tool("memory_capture", args)
        assert receipt["action"] == "raw_captured", receipt
        assert receipt["compile_status"] == "pending", receipt
        assert receipt["searchable_now"] is True, receipt
        assert receipt["rel_path"].startswith("raw/"), receipt
        assert receipt["citation"] == f"memivy://raw/{receipt['raw_id']}", receipt
        assert (data / "vault" / receipt["rel_path"]).is_file()

        # Idempotent replay returns same raw_id; altered payload returns request_conflict.
        assert client.tool("memory_capture", args)["raw_id"] == receipt["raw_id"]
        for field in ("text", "title"):
            assert client.tool("memory_capture", {**args, field: "Conflicting retry"}, failed=True)["code"] == "request_conflict"

        # Closed-app blind spot check: wiki_index includes pending raw capture.
        idx = client.tool("wiki_index", {})
        assert idx["pending_raw_count"] >= 1, idx
        assert any(p["raw_id"] == receipt["raw_id"] for p in idx["recent_pending"]), idx

        # Pending raw is immediately searchable and readable via wiki_search & wiki_read.
        search = client.tool("wiki_search", {"queries": ["field kit budget"], "project": "Test project"})
        assert search["items"], search
        assert search["items"][0]["kind"] == "raw"
        assert search["items"][0]["rel_path"] == receipt["rel_path"]

        read_raw = client.tool("wiki_read", {"raw_paths": [receipt["rel_path"]]})
        assert len(read_raw["raws"]) == 1
        assert "budget to 750" in read_raw["raws"][0]["text"]

        # Create a compiled wiki page via memory_probe and confirm wiki_index/wiki_search/wiki_read serve it.
        created = subprocess.run(
            [str(probe), str(data), "create-wiki", "Compiled Wiki Spec",
             "Compiled synthesis with durable architecture details."],
            capture_output=True, text=True, check=True, timeout=12,
        )
        wiki_rel = json.loads(created.stdout)["touched_paths"][0]
        wiki_search = client.tool("wiki_search", {"queries": ["durable architecture"], "scope": "wiki"})
        assert wiki_search["items"] and wiki_search["items"][0]["rel_path"] == wiki_rel, wiki_search
        wiki_read = client.tool("wiki_read", {"rel_paths": [wiki_rel]})
        assert len(wiki_read["pages"]) == 1
        assert "durable architecture details" in wiki_read["pages"][0]["body"]

        # Large JSON-escaped text (> 1 MiB on wire) succeeds cleanly within the 2 MiB frame bound.
        escaped = {
            **args, "request_id": str(uuid.uuid4()), "title": "Escaped field limits",
            "text": "Original " + "\x0b" * (128 * 1024 - len("Original ")),
        }
        assert len(json.dumps(escaped).encode()) > 700 * 1024
        assert client.tool("memory_capture", escaped)["action"] == "raw_captured"

        # Unknown arguments / tools / out-of-bounds limits are rejected.
        assert client.call("tools/call", {"name": "wiki_search", "arguments": {"queries": ["budget"], "trash": True}})["isError"]
        client.call("tools/call", {"name": "memory_delete", "arguments": {}}, error=True)
        for payload in [{"queries": []}, {"queries": ["budget"], "limit": 25}, {"queries": ["budget"], "limit": 0}]:
            assert client.tool("wiki_search", payload, failed=True)["code"] == "invalid_input"

        # Acknowledged writes survive abrupt MCP process death.
        client.close(kill=True)
        client = Client(binary, data, latest=True)
        after_kill = client.tool("wiki_search", {"queries": ["field kit budget"]})
        assert any(item["rel_path"] == receipt["rel_path"] for item in after_kill["items"]), after_kill

        switch(False)
        assert client.tool("wiki_search", {"queries": ["field kit budget"]}, failed=True)["code"] == "mcp_disabled"
        switch(True)

        # 12 concurrent native + MCP writers with shared idempotent request_id.
        shared = {**args, "request_id": str(uuid.uuid4()),
                  "text": "Concurrent idempotent synthetic evidence",
                  "title": "Concurrent capture",
                  "context": "A single raw note survives concurrent retries."}

        def writer(n):
            if n % 3 == 0:
                p = subprocess.run(
                    [str(probe), str(data), 'capture', str(uuid.uuid4()), f'Concurrent original text from app {n}'],
                    capture_output=True, text=True, timeout=15,
                )
                assert p.returncode == 0, p.stderr
                return None
            c = Client(binary, data, latest=bool(n % 2))
            saved = c.tool('memory_capture', shared)
            c.close()
            return saved['raw_id']

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            ids = list(pool.map(writer, range(12)))
        assert len({i for i in ids if i}) == 1, ids

        local_dir = vault_local_dir(data)
        for db_name in ("state.db", "cache.db"):
            with sqlite3.connect(local_dir / db_name) as db:
                assert db.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'

        check_update_shutdown(binary, data, client, args, receipt)

        # Protocol metadata works while disabled, but no data is returned.
        switch(False)
        client = Client(binary, data, latest=True)
        assert sorted(t["name"] for t in client.call('tools/list')['tools']) == EXPECTED_TOOLS
        assert client.tool('memory_capture', args, failed=True)['code'] == 'mcp_disabled'
        client.close()

        # Oversized frames terminate without content appearing on stderr/stdout.
        p = subprocess.run([str(binary)], env={**os.environ, 'MEMIVY_DATA_DIR': str(data)},
                           input='x' * (2 * 1024 * 1024 + 2) + '\n', capture_output=True, text=True, timeout=10)
        assert 'xxxxx' not in p.stderr and not p.stdout
        assert 'Invalid or oversized MCP request frame' in p.stderr
        assert len(p.stderr) < 200
    return {
        "status": "passed",
        "protocols": ["2025-11-25", "2026-07-28"],
        "tools": EXPECTED_TOOLS,
        "checks": [
            "real stdio discovery/list/call across all 4 wiki tools",
            "explicit disable and live disable",
            "raw-only capture surfaced in wiki_index recent_pending and searchable immediately",
            "compiled wiki search and full wiki_read",
            "retry idempotency and request_conflict",
            "bounded arguments and tool surface",
            "12 concurrent native/MCP writers",
            "SIGKILL durability",
            "isolated data",
            "bounded input frames",
            "clean EOF",
            "update closes live and initializing stdio sessions while preserving settings and data",
            "state.db and cache.db SQLite integrity",
        ],
    }


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--binary', type=Path, default=ROOT / 'target/debug/memivy-mcp')
    print(json.dumps(check(parser.parse_args().binary.resolve()), ensure_ascii=False, indent=2))
