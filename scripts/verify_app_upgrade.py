"""Check packaged upgrade from v0.1.6 (schema 2) to the Markdown Vault release on a disposable GitHub macOS runner only.

The baseline archive must first pass scripts/verify-update.mjs. This exercises
bundle replacement, non-destructive startup with a legacy memivy.db present,
lossless migration into the local Markdown Vault, restart, and 4-tool MCP serving.
"""
import argparse
import json
import os
from pathlib import Path, PurePosixPath
import plistlib
import shutil
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid

from verify_app_startup import WINDOW_PROBE, vault_initialized
from verify_mcp import Client, EXPECTED_TOOLS, vault_local_dir


def info(app):
    with (app / 'Contents/Info.plist').open('rb') as stream:
        value = plistlib.load(stream)
    if value['CFBundleIdentifier'] != 'com.memivy.app':
        raise RuntimeError('Expected the production application identity.')
    return value


def snapshot(database):
    with sqlite3.connect(database.as_uri() + '?mode=ro', uri=True) as connection:
        assert connection.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'
        assert not connection.execute('PRAGMA foreign_key_check').fetchall()
        tables = ('captures', 'capture_state', 'memories', 'memory_versions',
                  'version_captures', 'receipts', 'workspace_drafts')
        return {table: connection.execute(f'SELECT * FROM {table} ORDER BY 1').fetchall()
                for table in tables}


def probe_binary() -> Path:
    configured = os.environ.get('MEMIVY_TEST_PROBE')
    if configured:
        path = Path(configured).resolve()
        if path.is_file():
            return path
        raise RuntimeError(f'MEMIVY_TEST_PROBE does not exist: {path}')
    root = Path(__file__).resolve().parents[1]
    for candidate in (
        root / 'target/aarch64-apple-darwin/release/examples/memory_probe',
        root / 'target/debug/examples/memory_probe',
    ):
        if candidate.is_file():
            return candidate
    raise RuntimeError('Build memivy-core example memory_probe before running verify_app_upgrade.py.')


def run_probe(probe: Path, library: Path, *args: str) -> dict:
    res = subprocess.run([str(probe), str(library), *args], capture_output=True, text=True, check=True, timeout=60)
    return json.loads(res.stdout)


def check(app, previous_archive):
    if sys.platform != 'darwin' or os.environ.get('GITHUB_ACTIONS') != 'true':
        raise RuntimeError('Run packaged upgrade verification only on a disposable GitHub macOS runner.')
    if subprocess.run(['pgrep', '-x', 'memivy'], capture_output=True).returncode != 1:
        raise RuntimeError('Another application process may be running.')
    candidate = info(app)
    macos_dir = app / 'Contents/MacOS'
    if (macos_dir / 'memivy-embedding').exists():
        raise RuntimeError('Legacy memivy-embedding sidecar must not be packaged.')
    for required in ('memivy-mcp', 'memivy-speech'):
        if not (macos_dir / required).is_file():
            raise RuntimeError(f'Missing required sidecar: {required}')
    subprocess.run(['codesign', '--verify', '--deep', '--strict', str(app)], check=True)
    probe = probe_binary()

    with tempfile.TemporaryDirectory(prefix='memivy-package-upgrade-') as temporary:
        root = Path(temporary).resolve()
        baseline = root / 'baseline'
        baseline.mkdir()
        with tarfile.open(previous_archive, 'r:gz') as archive:
            for member in archive.getmembers():
                path = PurePosixPath(member.name)
                if path.is_absolute() or '..' in path.parts or not path.parts or path.parts[0] != 'Memivy.app':
                    raise RuntimeError('Unexpected baseline archive path.')
            archive.extractall(baseline, filter='data')
        old_app = baseline / 'Memivy.app'
        assert info(old_app)['CFBundleShortVersionString'] == '0.1.6'
        assert candidate['CFBundleShortVersionString'] != '0.1.6'
        subprocess.run(['codesign', '--verify', '--deep', '--strict', str(old_app)], check=True)
        installed = root / 'Applications/Memivy.app'
        installed.parent.mkdir()
        shutil.copytree(old_app, installed, symlinks=True)
        library = root / 'library'
        library.mkdir()
        desktop = {'login_initialized': True, 'visible': False, 'source_app': 'Upgrade QA'}
        updates = {'automatic': False}
        (library / 'desktop.json').write_text(json.dumps(desktop))
        (library / 'updates.json').write_text(json.dumps(updates))
        source = root / 'window.swift'
        source.write_text(WINDOW_PROBE)
        window_probe = root / 'window-probe'
        subprocess.run(['xcrun', 'swiftc', '-module-cache-path', str(root / 'swift-cache'),
                        str(source), '-o', str(window_probe)], check=True, timeout=120)
        environment = {key: value for key, value in os.environ.items() if not key.startswith('MEMIVY_')}
        environment['MEMIVY_DATA_DIR'] = str(library)

        def launch(check_ready, name):
            with (root / f'{name}.log').open('w') as log:
                process = subprocess.Popen([str(installed / 'Contents/MacOS/memivy')],
                                           env=environment, stdout=log, stderr=log)
                try:
                    deadline = time.monotonic() + 45
                    stable = None
                    while time.monotonic() < deadline:
                        if process.poll() is not None:
                            raise RuntimeError(f'{name} exited before startup completed: '
                                               + (root / f'{name}.log').read_text())
                        ready = check_ready()
                        visible = subprocess.run([str(window_probe), str(process.pid)], timeout=5).returncode == 0
                        if ready and visible:
                            stable = stable or time.monotonic()
                            if time.monotonic() - stable >= 5:
                                return
                        else:
                            stable = None
                        time.sleep(0.5)
                    raise RuntimeError(f'{name} did not show a stable window: '
                                       + (root / f'{name}.log').read_text())
                finally:
                    if process.poll() is None:
                        process.terminate()
                        try:
                            process.wait(timeout=10)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait(timeout=5)

        def legacy_schema_2_ready():
            database = library / 'memivy.db'
            if not database.exists():
                return False
            with sqlite3.connect(database.as_uri() + '?mode=ro', uri=True) as db:
                return db.execute('PRAGMA user_version').fetchone()[0] == 2

        # 1. Run v0.1.6 baseline and populate a capture + synthetic draft in schema 2.
        launch(legacy_schema_2_ready, 'baseline')
        old_client = Client(old_app / 'Contents/MacOS/memivy-mcp', library)
        original = 'Synthetic upgrade evidence\n原文及草稿必须保留。\n'
        try:
            old_client.tool('memory_capture', {'request_id': str(uuid.uuid4()), 'text': original,
                                               'source_app': 'Upgrade QA'})
        finally:
            old_client.close()
        draft = {'key': 'capture', 'request_id': str(uuid.uuid4()), 'title': '',
                 'body': 'Unsent synthetic draft\n未发送的草稿', 'expected_version': None, 'context': []}
        with sqlite3.connect(library / 'memivy.db') as db:
            db.execute('PRAGMA foreign_keys=ON')
            db.execute('INSERT INTO workspace_drafts(key,payload) VALUES(?,?)',
                       ('capture', json.dumps(draft, ensure_ascii=False)))
        before = snapshot(library / 'memivy.db')
        assert before['captures'][0][3] == original, 'Baseline capture must retain the exact input.'

        # 2. Replace bundle with candidate release; first launch must preserve memivy.db read-only
        #    and initialize the fresh Vault cleanly without silent mutation.
        shutil.rmtree(installed)
        shutil.copytree(app, installed, symlinks=True)
        subprocess.run(['codesign', '--verify', '--deep', '--strict', str(installed)], check=True)
        launch(lambda: vault_initialized(library), 'upgraded')
        assert snapshot(library / 'memivy.db') == before, 'First launch must not mutate legacy memivy.db.'
        assert json.loads((library / 'updates.json').read_text()) == updates
        current_desktop = json.loads((library / 'desktop.json').read_text())
        assert all(current_desktop[key] == value for key, value in desktop.items())

        detected = run_probe(probe, library, 'detect-legacy')
        assert detected['status'] == 'ready_to_migrate', detected
        assert detected['counts']['captures'] >= 1, detected

        # 3. Execute lossless migration into the Vault and verify original backup, raw note, and draft.
        migrated = run_probe(probe, library, 'migrate-legacy')
        assert migrated['migrated_raw'] >= 1, migrated
        backup_path = Path(migrated['backup_path'])
        assert backup_path.is_file(), f'Expected archived legacy backup at {backup_path}'
        assert not (library / 'memivy.db').exists(), 'Legacy memivy.db should be archived after migration.'
        assert snapshot(backup_path) == before, 'Archived legacy backup lost existing material.'
        raw_files = list((library / 'vault/raw').rglob('*.md'))
        assert any(original.strip() in p.read_text(encoding='utf-8') for p in raw_files), 'Migrated raw note missing.'
        state_db = vault_local_dir(library) / 'state.db'
        with sqlite3.connect(state_db.as_uri() + '?mode=ro', uri=True) as sdb:
            assert sdb.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'
            draft_row = sdb.execute("SELECT payload FROM workspace_drafts WHERE key='capture'").fetchone()
            assert draft_row and json.loads(draft_row[0])['body'] == draft['body'], 'Migrated draft missing.'

        # 4. Restart upgraded app and verify migrated Vault + packaged 4-tool MCP serving.
        launch(lambda: vault_initialized(library), 'restarted')
        after_detect = run_probe(probe, library, 'detect-legacy')
        assert after_detect['status'] == 'migrated', after_detect

        new_client = Client(installed / 'Contents/MacOS/memivy-mcp', library)
        try:
            tools = sorted(t['name'] for t in new_client.call('tools/list')['tools'])
            assert tools == EXPECTED_TOOLS, tools
            found = new_client.tool('wiki_search', {'queries': ['Synthetic upgrade evidence'], 'scope': 'all'})
            assert any('Synthetic upgrade evidence' in item.get('snippet', '') for item in found['items']), found
        finally:
            new_client.close()

        return {'status': 'passed', 'from': '0.1.6', 'to': candidate['CFBundleShortVersionString'],
                'migration': 'schema 2 memivy.db -> Markdown Vault',
                'checks': ['same-path bundle replacement', 'no memivy-embedding sidecar',
                           'non-destructive first launch preserving memivy.db', 'settings preserved',
                           'lossless legacy migration with archived backup', 'raw capture & draft migrated',
                           'restart stability', 'packaged 4-tool MCP serves migrated vault'],
                'limits': ['No interactive updater, Gatekeeper, microphone or physical input acceptance.']}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--app', type=Path, required=True)
    parser.add_argument('--previous-archive', type=Path, required=True)
    args = parser.parse_args()
    print(json.dumps(check(args.app.resolve(), args.previous_archive.resolve()), indent=2))
