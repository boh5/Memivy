import test from 'node:test';
import assert from 'node:assert/strict';
import { workspaceFixture } from './helpers/workspace.mjs';

test('VaultSettings displays folder stats, warnings, reveal-in-Finder, and Move vs Switch picker', async t => {
  const f = workspaceFixture(t, { native: true });
  let currentInfo = {
    path: '/Users/bo/Documents/Memivy',
    wiki_count: 12,
    raw_count: 19,
    pending_count: 3,
    last_lint_at: null,
    synced_folder_kind: 'icloud',
    tcc_protected: true,
    legacy_db_status: 'none',
    legacy_counts: null,
    obsolete_embedding_cache_bytes: 0,
  };
  f.overrides.vault_info = async () => currentInfo;
  f.overrides.vault_reveal = async () => {};
  f.overrides.vault_pick_folder = async ({ mode }) => {
    currentInfo = {
      ...currentInfo,
      path: mode === 'move' ? '/Users/bo/Memivy' : '/Users/bo/OtherVault',
      tcc_protected: false,
      synced_folder_kind: 'none',
    };
    return currentInfo;
  };
  let changed = 0;
  const busyEvents = [];
  const view = f.mount(f.load('src/workspace/VaultSettings.tsx').default, {
    disabled: false,
    onBusyChange: v => busyEvents.push(v),
    onChanged: () => changed++,
  });
  await f.settle();
  const text = f.text(view.tree);
  assert(text.includes('/Users/bo/Documents/Memivy'));
  assert(text.includes('12 memories · 19 originals · 3 unorganized'));
  assert(text.includes('macOS restricts apps from accessing Documents, Desktop, Downloads, and iCloud Drive'));
  assert(text.includes('Cloud sync folder detected'));

  f.find(view, n => n.type === 'button' && f.text(n).includes('Reveal in Finder')).props.onClick();
  await f.settle();
  assert.deepEqual(structuredClone(f.calls.find(c => c.name === 'vault_reveal').args), { relPath: null });

  f.find(view, n => n.type === 'button' && f.text(n) === 'Change location…').props.onClick();
  await f.settle();
  const modal = f.find(view, n => n.props?.title === 'Change memory folder location');
  assert(f.text(modal).includes('Move current memories to a new folder'));
  assert(f.text(modal).includes('Open an existing folder or start a blank one'));

  f.nodes(modal).find(n => n.type === 'button' && f.text(n) === 'Move folder…').props.onClick();
  await f.settle();
  assert.deepEqual(structuredClone(f.calls.find(c => c.name === 'vault_pick_folder').args), { mode: 'move' });
  assert.equal(changed, 1);
  assert(f.text(view.tree).includes('Folder location updated: /Users/bo/Memivy'));
  assert(!f.text(view.tree).includes('Cloud sync folder detected'));
  assert(busyEvents.includes(true) && busyEvents.at(-1) === false);

  f.find(view, n => n.type === 'button' && f.text(n) === 'Change location…').props.onClick();
  await f.settle();
  f.find(view, n => n.type === 'button' && f.text(n) === 'Choose folder…').props.onClick();
  await f.settle();
  assert.equal(f.calls.filter(c => c.name === 'vault_pick_folder').at(-1).args.mode, 'switch');
  assert.equal(changed, 2);
});

test('VaultSettings offers conditional legacy library import with cache cleanup option', async t => {
  const f = workspaceFixture(t, { native: true });
  let migrated = false;
  f.overrides.vault_info = async () => ({
    path: '/Users/bo/Memivy',
    wiki_count: migrated ? 8 : 0,
    raw_count: migrated ? 14 : 0,
    pending_count: 0,
    last_lint_at: null,
    synced_folder_kind: 'none',
    tcc_protected: false,
    legacy_db_status: migrated ? 'migrated' : 'ready_to_migrate',
    legacy_counts: migrated ? null : { memories: 8, captures: 14 },
    obsolete_embedding_cache_bytes: migrated ? 0 : 640_000_000,
  });
  f.overrides.vault_migrate_legacy = async args => {
    migrated = true;
    return {
      migrated_wiki: 8,
      migrated_raw: 14,
      migrated_collections: 2,
      backup_path: '/tmp/legacy-backup.db',
      freed_embedding_bytes: args.cleanObsoleteEmbeddingCache ? 640_000_000 : 0,
    };
  };
  const view = f.mount(f.load('src/workspace/VaultSettings.tsx').default, {
    disabled: false,
    onBusyChange() {},
    onChanged() {},
  });
  await f.settle();
  assert(f.text(view.tree).includes('Previous Memivy library found'));
  assert(f.text(view.tree).includes('640'));
  const checkbox = f.find(view, n => n.type === 'input' && n.props.type === 'checkbox');
  assert.equal(checkbox.props.checked, false);
  checkbox.props.onChange({ target: { checked: true } });
  await f.settle();
  f.find(view, n => n.type === 'button' && f.text(n) === 'Import from previous library').props.onClick();
  await f.settle();
  const call = f.calls.find(c => c.name === 'vault_migrate_legacy');
  assert.deepEqual(structuredClone(call.args), { targetPath: null, cleanObsoleteEmbeddingCache: true });
  assert(f.text(view.tree).includes('Imported 8 memories and 14 originals'));
  assert(!f.text(view.tree).includes('Previous Memivy library found'));
});

test('Settings and ModelOverview contain zero embedding UI and toggle autoCompile directly', async t => {
  const f = workspaceFixture(t, { native: true, timers: { setTimeout, clearTimeout, setInterval: () => 1, clearInterval() {} } });
  const llm = { source: 'service', provider: 'openai_compatible', base_url: 'http://localhost:1234/v1', has_key: true, model: 'gpt-5', dimensions: null, disable_reasoning: false, max_output_tokens: null, output_token_parameter: 'max_tokens' };
  const models = { revision: 'r1', llm, voice: { source: 'local', provider: 'openai_compatible', base_url: '', has_key: false, model: '', dimensions: null, disable_reasoning: false, max_output_tokens: null, output_token_parameter: 'max_tokens' }, auto_compile: true };
  f.overrides.models_load = async () => models;
  f.overrides.voice_status = async () => ({ enabled: true, local_available: true, local_size_bytes: 1_020_000_000 });
  let appliedArgs = null;
  f.overrides.models_apply = async args => {
    appliedArgs = args;
    return { ...models, revision: 'r2', auto_compile: args.autoCompile };
  };

  const settings = f.mount(f.load('src/workspace/Settings.tsx').default, { initialPage: 'ai', onClose() {}, onChanged() {}, onRestore() {} });
  await f.settle();
  const Overview = f.load('src/workspace/ModelOverview.tsx').default;
  const overviewNode = f.find(settings, n => n.type === Overview);
  const overview = f.mount(Overview, overviewNode.props);
  await f.settle();

  const overviewText = f.text(overview.tree);
  assert(overviewText.includes('AI assistant'));
  assert(overviewText.includes('Voice input'));
  assert(overviewText.includes('Auto-organize new notes'));
  assert(!overviewText.toLowerCase().includes('embedding'));
  assert(!overviewText.toLowerCase().includes('semantic'));

  const toggle = f.find(overview, n => n.type === 'input' && n.props['aria-label'] === 'Auto-organize new notes');
  assert.equal(toggle.props.checked, true);
  toggle.props.onChange({ target: { checked: false } });
  await f.settle();
  assert.equal(appliedArgs.autoCompile, false);
  assert.equal(appliedArgs.kind, 'llm');
  assert.equal(f.calls.filter(c => c.name === 'embedding_status').length, 0);

  const Storage = f.load('src/workspace/ModelStorage.tsx').default;
  const storage = f.mount(Storage, { models, voice: { enabled: true, local_available: true, local_size_bytes: 1_020_000_000 }, onRefresh: async () => {}, onBusy() {} });
  await f.settle();
  assert(f.text(storage.tree).includes('Qwen3-ASR'));
  assert(!f.text(storage.tree).toLowerCase().includes('bge'));
  assert(!f.text(storage.tree).toLowerCase().includes('embedding'));
});

test('VaultSettings clears earlier reveal error before opening picker and triggers onVaultSwitched on switch (not move)', async t => {
  const f = workspaceFixture(t, { native: true });
  let info = {
    path: '/Users/bo/Memivy',
    wiki_count: 2,
    raw_count: 3,
    pending_count: 0,
    last_lint_at: null,
    synced_folder_kind: 'none',
    tcc_protected: false,
    legacy_db_status: 'none',
    legacy_counts: null,
    obsolete_embedding_cache_bytes: 0,
  };
  f.overrides.vault_info = async () => info;
  f.overrides.vault_reveal = async () => { throw 'Finder reveal failed'; };
  f.overrides.vault_pick_folder = async ({ mode }) => {
    info = { ...info, path: mode === 'move' ? '/Users/bo/Moved' : '/Users/bo/Switched' };
    return info;
  };
  let switched = 0;
  const view = f.mount(f.load('src/workspace/VaultSettings.tsx').default, {
    disabled: false,
    onBusyChange() {},
    onChanged() {},
    onVaultSwitched: () => switched++,
  });
  await f.settle();
  f.find(view, n => n.type === 'button' && f.text(n).includes('Reveal in Finder')).props.onClick();
  await f.settle();
  assert(f.nodes(view.tree).some(n => n.props?.text === 'Finder reveal failed'));

  // Opening picker clears the previous reveal error so it cannot bleed into the modal
  f.find(view, n => n.type === 'button' && f.text(n) === 'Change location…').props.onClick();
  await f.settle();
  assert(!f.nodes(view.tree).some(n => n.props?.text === 'Finder reveal failed'));

  f.find(view, n => n.type === 'button' && f.text(n) === 'Move folder…').props.onClick();
  await f.settle();
  assert.equal(switched, 0, 'move keeps the same vault identity');

  f.find(view, n => n.type === 'button' && f.text(n) === 'Change location…').props.onClick();
  await f.settle();
  f.find(view, n => n.type === 'button' && f.text(n) === 'Choose folder…').props.onClick();
  await f.settle();
  assert.equal(switched, 1, 'switch notifies workspace to clear stale selections');
});

test('ModelCapability reconciles autoCompile when models revision updates externally', async t => {
  const f = workspaceFixture(t, { native: true });
  const llm = { source: 'service', provider: 'openai_compatible', base_url: 'http://localhost:1234/v1', has_key: true, model: 'gpt-5', dimensions: null, disable_reasoning: false, max_output_tokens: null, output_token_parameter: 'max_tokens' };
  const props = {
    kind: 'llm',
    models: { revision: 'r1', llm, voice: null, auto_compile: true },
    draft: llm,
    voice: null,
    onBusy() {},
    onModels() {},
    onSaved() {},
    onRefresh: async () => {},
    onDesktop() {},
    setDraft() {},
  };
  const view = f.mount(f.load('src/workspace/ModelCapability.tsx').default, props);
  await f.settle();
  assert.equal(f.find(view, n => n.type === 'input' && n.props['aria-label'] === 'Auto-organize new notes').props.checked, true);

  f.render(view, { ...props, models: { revision: 'r2', llm, voice: null, auto_compile: false } });
  await f.settle();
  assert.equal(f.find(view, n => n.type === 'input' && n.props['aria-label'] === 'Auto-organize new notes').props.checked, false);
});
