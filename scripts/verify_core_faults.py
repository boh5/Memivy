"""Deterministic SIGKILL at harness checkpoints; only fresh synthetic directories.

Verifies interrupted assistant turn recovery and durable VaultStore reopen.
"""
import json
import os
from pathlib import Path
import select
import sqlite3
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PROBE = Path(os.environ.get('MEMIVY_TEST_PROBE', ROOT / 'target/debug/examples/memory_probe'))


def kill_at_checkpoint(data, command):
    process = subprocess.Popen([PROBE, data, command], stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True)
    try:
        assert select.select([process.stdout], [], [], 10)[0], 'missing checkpoint'
        checkpoint = process.stdout.readline().strip()
        assert checkpoint, 'process exited before checkpoint'
    finally:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=5)
    assert process.returncode == -9
    assert not process.stderr.read()
    return checkpoint


def call(data, command):
    result = subprocess.run([PROBE, data, command], capture_output=True, text=True,
                            check=True, timeout=10)
    assert not result.stderr
    return result.stdout


def main():
    with tempfile.TemporaryDirectory(prefix='memivy-core-faults-') as tmp:
        root = Path(tmp)
        data = root / 'turn'
        turn = kill_at_checkpoint(data, 'hold-turn')
        recovered = json.loads(call(data, 'recover-turn'))
        assert recovered['recovered'] == 1, recovered
        diag = json.loads(call(data, 'diagnostics'))
        assert diag['integrity'] == 'ok', diag
        assert diag['wiki_count'] == 0 and diag['raw_count'] == 0, diag
        state_db = data / 'vaults' / diag['vault_id'] / 'state.db'
        with sqlite3.connect(state_db) as db:
            assert db.execute(
                "SELECT status FROM messages WHERE turn_id=? AND role='assistant'",
                [turn],
            ).fetchone()[0] == 'interrupted'
            assert db.execute('SELECT count(*) FROM ops').fetchone()[0] == 0
            assert db.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'
        print('PASS: SIGKILL during pending assistant turn recovers interrupted cleanly; zero unintended vault writes.')


if __name__ == '__main__':
    main()
