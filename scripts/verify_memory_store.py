"""Real process writers, acknowledged SIGKILL recovery and live Vault .zip backup.

Run after cargo build -p memivy-core --example memory_probe --offline.
Uses only a temporary, isolated directory and synthetic input.
"""
import concurrent.futures
import json
import os
from pathlib import Path
import select
import sqlite3
import subprocess
import tempfile
import threading
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
PROBE = Path(os.environ.get("MEMIVY_TEST_PROBE", ROOT / "target/debug/examples/memory_probe"))


def check(root):
    data = root / "data"

    # Exercise first-open races across independent processes before initialization.
    for round_number in range(8):
        fresh = root / f"fresh-{round_number}"
        barrier = threading.Barrier(4)

        def first_open(_):
            barrier.wait(timeout=10)
            for _ in range(20):
                result = subprocess.run(
                    [PROBE, fresh, "diagnostics"], capture_output=True,
                    text=True, timeout=10,
                )
                if result.returncode == 75:
                    time.sleep(0.01)
                    continue
                result.check_returncode()
                assert not result.stderr
                assert json.loads(result.stdout)["integrity"] == "ok"
                return
            raise AssertionError("fresh vault stayed busy")

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(first_open, range(4)))

    def call(command, *args):
        output = subprocess.run(
            [PROBE, data, command, *args], capture_output=True, text=True,
            check=True, timeout=15,
        )
        assert not output.stderr, "normal execution should not log content"
        return json.loads(output.stdout) if output.stdout.strip() else None

    diag0 = call("diagnostics")
    vault_id = diag0["vault_id"]
    vault_root = Path(diag0["vault_path"])
    local_dir = data / "vaults" / vault_id

    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
        results = list(pool.map(
            lambda n: call("capture", str(uuid.uuid4()), f"Original text from an independent process {n}"), range(24)
        ))
        assert len({r["raw_id"] for r in results}) == 24
        retry = str(uuid.uuid4())
        results = list(pool.map(lambda _: call("capture", retry, "Retry the same confirmed request"), range(8)))
        assert len({r["raw_id"] for r in results}) == 1

    # SIGKILL immediately after raw capture acknowledgement.
    raw_proc = subprocess.Popen(
        [PROBE, data, "hold", str(uuid.uuid4()), "Forced stop after saving raw"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        assert select.select([raw_proc.stdout], [], [], 10)[0], "no raw commit acknowledgement"
        raw_ack = json.loads(raw_proc.stdout.readline())
    finally:
        raw_proc.kill()
        raw_proc.wait(timeout=5)
    assert raw_proc.returncode == -9
    assert (vault_root / raw_ack["rel_path"]).is_file()
    assert "Forced stop after saving raw" in (vault_root / raw_ack["rel_path"]).read_text()

    # SIGKILL immediately after wiki page creation acknowledgement.
    wiki_proc = subprocess.Popen(
        [PROBE, data, "hold-wiki", "Durable SIGKILL Page", "Body survives immediate SIGKILL."],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        assert select.select([wiki_proc.stdout], [], [], 10)[0], "no wiki commit acknowledgement"
        wiki_ack = json.loads(wiki_proc.stdout.readline())
    finally:
        wiki_proc.kill()
        wiki_proc.wait(timeout=5)
    assert wiki_proc.returncode == -9
    assert (vault_root / wiki_ack["touched_paths"][0]).is_file()
    with sqlite3.connect(local_dir / "state.db") as db:
        assert db.execute("SELECT count(*) FROM ops WHERE op_id=?", (wiki_ack["op_id"],)).fetchone()[0] == 1

    # A live writer runs while backup exports a consistent portable .zip snapshot.
    backup = root / "live-backup.zip"
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        writes = pool.submit(lambda: [call("capture", str(uuid.uuid4()), f"Write during backup {n}") for n in range(20)])
        backup_info = call("backup", str(backup))
        writes.result(timeout=30)
    inspected = call("inspect-backup", str(backup))
    assert inspected["wiki_count"] == 1, inspected
    assert inspected["raw_count"] >= 26, inspected
    assert backup_info["wiki_count"] == 1, backup_info

    for db_name in ("state.db", "cache.db"):
        with sqlite3.connect(local_dir / db_name) as db:
            assert db.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
            assert not db.execute("PRAGMA foreign_key_check").fetchall()

    result = call("diagnostics")
    assert result["raw_count"] == 46, result
    assert result["wiki_count"] == 1, result
    return {"status": "passed", **result, "checks": [
        "8 fresh vaults opened by 4 concurrent processes each",
        "24 separate process writers", "8 process retries create one raw note",
        "acknowledged raw capture survives SIGKILL", "wiki page and 2PC receipt survive SIGKILL",
        "consistent online .zip backup during concurrent writes", "state.db and cache.db integrity",
    ]}


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="memivy-memory-store-") as temporary:
        print(json.dumps(check(Path(temporary)), ensure_ascii=False, indent=2))
