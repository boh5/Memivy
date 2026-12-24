"""Whole-vault .zip backup and restore with a live stdio MCP process; synthetic temporary data only."""
import json
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import uuid
from verify_mcp import Client, ROOT, vault_local_dir


def check():
    binary = ROOT / 'target/debug/memivy-mcp'
    probe = ROOT / 'target/debug/examples/memory_probe'
    with tempfile.TemporaryDirectory(prefix='memivy-restore-process-') as tmp:
        root = Path(tmp) / 'library'
        root.mkdir(parents=True, exist_ok=True)

        def run(*args):
            result = subprocess.run([str(probe), str(root), *map(str, args)],
                                    capture_output=True, text=True, timeout=15)
            if result.returncode:
                raise RuntimeError(f'Probe {args[0]} failed ({result.returncode}): {result.stderr.strip()}')
            return result.stdout

        run('capture', str(uuid.uuid4()), 'Synthetic record at backup baseline')
        run('create-wiki', 'Backup Baseline Page', 'Verified content captured before backup.')
        (root / 'mcp.json').write_text('{"enabled":true}')
        snapshot = Path(tmp) / 'chosen.zip'
        backup_info = json.loads(run('backup', snapshot))
        assert backup_info['wiki_count'] == 1 and backup_info['raw_count'] == 1, backup_info
        inspected = json.loads(run('inspect-backup', snapshot))
        assert inspected['wiki_count'] == 1 and inspected['raw_count'] == 1, inspected

        # Connect a live stdio MCP process and write subsequent records after the snapshot.
        client = Client(binary, root)
        saved = []
        try:
            for i in range(5):
                rec = client.tool('memory_capture', {
                    'request_id': str(uuid.uuid4()),
                    'title': f'Post-backup capture {i}',
                    'text': f'Subsequent synthetic record {i} written after snapshot.',
                    'source_app': 'Restore QA',
                })
                saved.append(rec['raw_id'])

            before_restore = json.loads(run('diagnostics'))
            assert before_restore['raw_count'] == 1 + len(saved), before_restore

            # Restore the portable .zip snapshot while MCP stays connected.
            outcome = json.loads(run('restore', snapshot))
            assert outcome['restored'] is True, outcome
            previous_backup = Path(outcome['previous_backup'])
            assert previous_backup.is_file(), outcome
            prev_info = json.loads(run('inspect-backup', previous_backup))
            assert prev_info['raw_count'] == 1 + len(saved), prev_info
            assert prev_info['wiki_count'] == 1, prev_info

            after_restore = json.loads(run('diagnostics'))
            assert after_restore['wiki_count'] == 1 and after_restore['raw_count'] == 1, after_restore

            local_dir = vault_local_dir(root)
            for db_name in ('state.db', 'cache.db'):
                with sqlite3.connect(f'file:{local_dir / db_name}?mode=ro', uri=True) as db:
                    assert db.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'

            # The already-connected stdio MCP server sees the restored vault cleanly.
            baseline_hits = client.tool('wiki_search', {'queries': ['Backup Baseline Page'], 'scope': 'wiki'})
            assert baseline_hits['items'], baseline_hits
            post_hits = client.tool('wiki_search', {'queries': ['Subsequent synthetic record']})
            assert not post_hits['items'], post_hits
            client.close()
        finally:
            if client.process.poll() is None:
                client.close(kill=True)

        print(json.dumps({
            'live_mcp_writes_preserved_in_pre_restore_zip': len(saved),
            'restored_wiki_count': after_restore['wiki_count'],
            'restored_raw_count': after_restore['raw_count'],
            'existing_mcp_serves_restored_vault': True,
            'integrity': 'ok',
        }, ensure_ascii=False))


if __name__ == '__main__':
    check()
