import test from 'node:test';
import assert from 'node:assert/strict';
import { workspaceFixture } from './helpers/workspace.mjs';

test('external file modification triggers 3-way conflict modal with keep, disk, and manual merge paths', async t => {
  const f = workspaceFixture(t);
  const Detail = f.load('src/workspace/MemoryDetail.tsx').default;
  const detail = {
    key: f.keyA,
    state: 'active',
    title: 'Disk title',
    body: 'Disk edited body',
    rel_path: 'wiki/note-a.md',
    content_sha256: 'sha-disk-new',
    external_modified: true,
    current: { id: 'sha-disk-new', capture_ids: [], created_at: 1, actor: 'external' },
    sources: [],
    history: [],
  };
  f.overrides.library_detail = () => detail;
  f.overrides.library_edit = () => ({ request_id: 'saved-req' });
  const draftKey = 'memory:a';
  f.db.set(draftKey, {
    key: draftKey,
    request_id: 'draft-1',
    title: 'My title',
    body: 'My unsaved draft body',
    expected_version: 'sha-old',
  });

  const view = f.mount(Detail, { record: f.keyA, query: '', initialReceipt: null, onChanged() {}, onBack() {}, onDiscuss() {}, onOpenDiscussion() {} });
  await f.settle();
  f.find(view, n => n.props.className === 'detail-edit-action').props.onClick();
  await f.settle();
  const editorNode = f.find(view, n => n.type.name === 'Editor');
  const editor = f.mount(editorNode.type, editorNode.props);
  await f.settle();

  assert(f.text(editor.tree).includes('This file was modified outside Memivy'));
  f.find(editor, n => n.type === 'button' && f.text(n) === 'Compare & resolve').props.onClick();
  await f.settle();
  const modal = f.find(editor, n => n.props?.className === 'edit-conflict-dialog');
  assert(f.text(modal).includes('Latest file on disk (external edit)'));
  assert(f.nodes(modal).some(n => n.type === 'button' && f.text(n) === 'Keep my version & overwrite'));
  assert(f.nodes(modal).some(n => n.type === 'button' && f.text(n) === 'Use disk version'));
  assert(f.nodes(modal).some(n => n.type === 'button' && f.text(n) === 'Back to merge manually'));

  // Test "Keep my version & overwrite" submits with current disk sha256
  f.nodes(modal).find(n => n.type === 'button' && f.text(n) === 'Keep my version & overwrite').props.onClick();
  await f.settle();
  const editCall = f.calls.find(c => c.name === 'library_edit');
  assert.equal(editCall.args.draft.expected_version, 'sha-disk-new');
  assert.equal(editCall.args.draft.body, 'My unsaved draft body');
});

test('external conflict "Use disk version" discards the local draft and closes editor', async t => {
  const f = workspaceFixture(t);
  const Detail = f.load('src/workspace/MemoryDetail.tsx').default;
  f.overrides.library_detail = () => ({
    key: f.keyA,
    state: 'active',
    title: 'Disk title',
    body: 'Disk edited body',
    rel_path: 'wiki/note-a.md',
    content_sha256: 'sha-disk-new',
    external_modified: true,
    current: { id: 'sha-disk-new', capture_ids: [], created_at: 1, actor: 'external' },
    sources: [],
    history: [],
  });
  f.db.set('memory:a', { key: 'memory:a', request_id: 'draft-2', title: 'Draft', body: 'Draft body', expected_version: 'sha-old' });
  const view = f.mount(Detail, { record: f.keyA, query: '', initialReceipt: null, onChanged() {}, onBack() {}, onDiscuss() {}, onOpenDiscussion() {} });
  await f.settle();
  f.find(view, n => n.props.className === 'detail-edit-action').props.onClick();
  await f.settle();
  const editorNode = f.find(view, n => n.type.name === 'Editor');
  const editor = f.mount(editorNode.type, editorNode.props);
  await f.settle();
  f.find(editor, n => n.type === 'button' && f.text(n) === 'Compare & resolve').props.onClick();
  await f.settle();
  f.find(editor, n => n.type === 'button' && f.text(n) === 'Use disk version').props.onClick();
  await f.settle();
  assert.equal(f.db.has('memory:a'), false);
  assert.equal(f.calls.filter(c => c.name === 'library_edit').length, 0);
});

test('iCloud dataless page shows calm notice, disables editing, and Read again re-fetches', async t => {
  const f = workspaceFixture(t, { native: true });
  const Detail = f.load('src/workspace/MemoryDetail.tsx').default;
  let evicted = true;
  f.overrides.library_detail = () => ({
    key: f.keyA,
    state: 'active',
    title: 'Synced note',
    body: evicted ? '' : 'Downloaded body content',
    rel_path: 'wiki/synced-note.md',
    evicted_in_icloud: evicted,
    current: { id: 'v1', capture_ids: [], created_at: 1, actor: 'user' },
    sources: [],
    history: [],
  });
  f.overrides.vault_reveal = async () => {};
  const view = f.mount(Detail, { record: f.keyA, query: '', initialReceipt: null, onChanged() {}, onBack() {}, onDiscuss() {}, onOpenDiscussion() {} });
  await f.settle();
  assert(f.nodes(view.tree).some(n => n.props?.title === 'Stored in iCloud'));
  assert.equal(f.find(view, n => n.props['aria-label'] === 'Edit body').props.disabled, true);

  // Reveal in Finder uses rel_path and Export Markdown is gone
  assert(!f.nodes(view.tree).some(n => n.type === 'button' && f.text(n) === 'Export Markdown'));
  f.find(view, n => n.type === 'button' && f.text(n) === 'Reveal in Finder').props.onClick();
  await f.settle();
  assert.deepEqual(structuredClone(f.calls.find(c => c.name === 'vault_reveal').args), { relPath: 'wiki/synced-note.md' });

  // Read again after file materializes
  evicted = false;
  f.find(view, n => n.type === 'button' && f.text(n) === 'Read again').props.onClick();
  await f.settle();
  assert(!f.nodes(view.tree).some(n => n.props?.title === 'Stored in iCloud'));
  assert.equal(f.find(view, n => n.props['aria-label'] === 'Edit body').props.disabled, false);
});

test('background external edit banner offers one-click refresh', async t => {
  const f = workspaceFixture(t);
  const Detail = f.load('src/workspace/MemoryDetail.tsx').default;
  let external = false;
  f.overrides.library_detail = () => ({
    key: f.keyA,
    state: 'active',
    title: 'Note',
    body: external ? 'External body' : 'Initial body',
    content_sha256: external ? 'sha-2' : 'sha-1',
    external_modified: external,
    current: { id: external ? 'sha-2' : 'sha-1', capture_ids: [], created_at: 1, actor: external ? 'external' : 'user' },
    sources: [],
    history: [],
  });
  const props = { record: f.keyA, revision: 0, query: '', onChanged() {}, onDiscuss() {}, onBack() {} };
  const view = f.mount(Detail, props);
  await f.settle();
  external = true;
  f.render(view, { ...props, revision: 1 });
  await f.settle();
  const banner = f.find(view, n => n.type === 'button' && f.text(n) === 'Updated outside Memivy · Refresh');
  banner.props.onClick();
  await f.settle();
  assert(f.nodes(view.tree).some(n => n.type === 'Markdown' && n.props.text === 'External body'));
});

test('relative wiki link resolves canonical page key via library_detail, receipt matches content_sha256, and missingOnDisk saves with expected_version null', async t => {
  const f = workspaceFixture(t);
  const Detail = f.load('src/workspace/MemoryDetail.tsx').default;
  const changedKeys = [];
  let deleted = false;
  f.overrides.library_detail = async ({ key }) => {
    if (key.rel_path === 'wiki/target-note.md') {
      return {
        key: { kind: 'memory', id: 'pg_canonical_target', rel_path: 'wiki/target-note.md' },
        state: 'active',
        title: 'Target Note',
        body: 'Target body',
        rel_path: 'wiki/target-note.md',
        content_sha256: 'sha-target',
        current: { id: 'v-target', capture_ids: [], created_at: 1, actor: 'user' },
        sources: [],
        history: [],
      };
    }
    if (deleted) throw { code: 'unavailable' };
    return {
      key: f.keyA,
      state: 'active',
      title: 'Origin Note',
      body: 'See [Target](./target-note.md)',
      rel_path: 'wiki/origin.md',
      content_sha256: 'sha-origin-head',
      current: { id: 'v-legacy-id', capture_ids: [], created_at: 1, actor: 'user' },
      sources: [],
      history: [],
    };
  };
  f.overrides.library_edit = async () => ({ request_id: 'recreate-req', status: 'applied', after_version: 'sha-new' });

  const initialReceipt = {
    request_id: 'init-req',
    status: 'applied',
    after_version: 'sha-origin-head',
    before_version: null,
    memory_id: f.keyA.id,
    capture_id: null,
    action: 'edit',
  };
  const props = {
    record: f.keyA,
    revision: 0,
    query: '',
    initialReceipt,
    onChanged: key => { if (key) changedKeys.push(structuredClone(key)); },
    onDiscuss() {},
    onBack() {},
  };
  const view = f.mount(Detail, props);
  await f.settle();

  // Receipt banner matches content_sha256 (headToken) even when current.id differs
  assert(f.text(view.tree).includes('Current content saved as a new version'));

  // Clicking relative wiki link resolves canonical page id (never passes rel_path as id)
  const md = f.find(view, n => n.type === 'Markdown');
  await md.props.onNavigateLink({ kind: 'wiki', relPath: 'wiki/target-note.md' });
  await f.settle();
  assert.deepEqual(changedKeys, [{ kind: 'memory', id: 'pg_canonical_target', rel_path: 'wiki/target-note.md' }]);

  // File deleted on disk while editing -> "Save again as file" sends expected_version: null
  f.find(view, n => n.props.className === 'detail-edit-action').props.onClick();
  await f.settle();
  deleted = true;
  f.render(view, { ...props, revision: 1 });
  await f.settle();
  const editorNode = f.find(view, n => n.type.name === 'Editor');
  assert.equal(editorNode.props.missingOnDisk, true);
  const editor = f.mount(editorNode.type, editorNode.props);
  await f.settle();
  f.find(editor, n => n.type === 'button' && f.text(n) === 'Save again as file').props.onClick();
  await f.settle();
  assert.equal(f.calls.find(c => c.name === 'library_edit').args.draft.expected_version, null);
});
