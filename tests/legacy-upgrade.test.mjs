import test from 'node:test';
import assert from 'node:assert/strict';
import { workspaceFixture } from './helpers/workspace.mjs';

const readyVaultInfo = {
  path: '/Users/bo/Memivy',
  wiki_count: 0,
  raw_count: 0,
  pending_count: 0,
  last_lint_at: null,
  synced_folder_kind: 'none',
  tcc_protected: false,
  legacy_db_status: 'ready_to_migrate',
  legacy_counts: { memories: 24, captures: 41 },
  obsolete_embedding_cache_bytes: 640_000_000,
};

test('App automatically opens LegacyUpgradeModal on first launch when legacy DB is ready to migrate', async t => {
  const f = workspaceFixture(t, { native: true });
  const App = f.load('src/workspace/App.tsx').default;
  const LegacyUpgradeModal = f.load('src/workspace/LegacyUpgradeModal.tsx').default;
  f.overrides.vault_info = async () => readyVaultInfo;
  const app = f.mount(App);
  await f.settle();
  const modalNode = f.find(app, n => n.type === LegacyUpgradeModal);
  assert.equal(modalNode.props.info.legacy_counts.memories, 24);

  // Skipping dismisses the modal cleanly
  modalNode.props.onSkip();
  await f.settle();
  assert(!f.nodes(app.tree).some(n => n.type === LegacyUpgradeModal));
});

test('App does not open LegacyUpgradeModal when legacy_db_status is none', async t => {
  const f = workspaceFixture(t, { native: true });
  const App = f.load('src/workspace/App.tsx').default;
  const LegacyUpgradeModal = f.load('src/workspace/LegacyUpgradeModal.tsx').default;
  const app = f.mount(App);
  await f.settle();
  assert(!f.nodes(app.tree).some(n => n.type === LegacyUpgradeModal));
});

test('LegacyUpgradeModal defaults cache cleanup unchecked and passes opt-in toggle to migration', async t => {
  const f = workspaceFixture(t, { native: true });
  const LegacyUpgradeModal = f.load('src/workspace/LegacyUpgradeModal.tsx').default;
  f.overrides.vault_migrate_legacy = async args => ({
    migrated_wiki: 24,
    migrated_raw: 41,
    migrated_collections: 3,
    backup_path: '/Users/bo/Library/Application Support/com.memivy.app/backups/legacy-v0.1.db',
    freed_embedding_bytes: args.cleanObsoleteEmbeddingCache ? 640_000_000 : 0,
  });
  let completed = 0;
  const view = f.mount(LegacyUpgradeModal, {
    info: readyVaultInfo,
    onCompleted: () => completed++,
    onSkip() {},
  });
  await f.settle();

  assert(f.text(view.tree).includes('24 memories · 41 originals'));
  const checkbox = f.find(view, n => n.type === 'input' && n.props.type === 'checkbox');
  assert.equal(checkbox.props.checked, false);
  checkbox.props.onChange({ target: { checked: true } });
  await f.settle();
  assert.equal(f.find(view, n => n.type === 'input' && n.props.type === 'checkbox').props.checked, true);

  f.find(view, n => n.type === 'button' && f.text(n) === 'Upgrade & import').props.onClick();
  await f.settle();
  assert.deepEqual(structuredClone(f.calls.find(c => c.name === 'vault_migrate_legacy').args), {
    targetPath: null,
    cleanObsoleteEmbeddingCache: true,
  });
  assert(f.text(view.tree).includes('Imported 24 memories and 41 originals'));
  assert(f.text(view.tree).includes('640 MB'));

  f.find(view, n => n.type === 'button' && f.text(n) === 'Open my memories').props.onClick();
  assert.equal(completed, 1);
});
