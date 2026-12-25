import test from 'node:test';
import assert from 'node:assert/strict';
import { workspaceFixture } from './helpers/workspace.mjs';

const makeItems = () => [
  {
    id: 'raw-pending',
    rel_path: 'raw/2026-12/raw-pending.md',
    title: 'Pending voice thought',
    text: 'I want to standardize on local Markdown folders.',
    snippet: 'I want to standardize on local Markdown folders.',
    origin: { kind: 'voice', app: 'Memivy', authorship: 'user' },
    created_at: 1788667200000,
    status: 'pending',
    compiled_pages: [],
  },
  {
    id: 'raw-compiled',
    rel_path: 'raw/2026-12/raw-compiled.md',
    title: 'Compiled decision',
    text: 'Keep the clean white and yellow workspace.',
    snippet: 'Keep the clean white and yellow workspace.',
    origin: { kind: 'mcp', app: 'Claude', authorship: 'agent' },
    created_at: 1788667100000,
    status: 'compiled',
    compiled_pages: [{ id: 'pg_1', rel_path: 'wiki/workspace-style.md', title: 'Workspace Style' }],
  },
  {
    id: 'raw-failed',
    rel_path: 'raw/2026-12/raw-failed.md',
    title: 'Offline capture',
    text: 'Captured on a flight with no model.',
    snippet: 'Captured on a flight with no model.',
    origin: { kind: 'user', app: 'Memivy', authorship: 'user' },
    created_at: 1788667000000,
    status: 'compile_failed',
    compiled_pages: [],
    error_code: 'model_network',
  },
  {
    id: 'raw-undone',
    rel_path: 'raw/2026-12/raw-undone.md',
    title: 'Undone note',
    text: 'User undid compilation so it stays undone until manual action.',
    snippet: 'User undid compilation so it stays undone until manual action.',
    origin: { kind: 'user', app: 'Memivy', authorship: 'user' },
    created_at: 1788666900000,
    status: 'undone',
    compiled_pages: [],
  },
];

test('RawInbox renders derived statuses, compiles pending items, skips, and never auto-recompiles undone items', async t => {
  const f = workspaceFixture(t, { native: true });
  const items = makeItems();
  f.overrides.raw_list = async ({ filter }) => ({
    items: filter === 'all' ? items : items.filter(i => i.status === filter),
    next_offset: null,
    pending_count: 1,
  });
  f.overrides.raw_compile = async ({ rawIds }) => ({
    compiled_count: rawIds ? rawIds.length : 1,
    failed_count: 0,
    topic: null,
  });
  f.overrides.raw_skip = async () => {};
  const openedMemories = [];
  const view = f.mount(f.load('src/workspace/RawInbox.tsx').default, {
    configured: true,
    onOpenMemory: key => openedMemories.push(key),
    onOpenTopic() {},
    onSettings() {},
    onChanged() {},
  });
  await f.settle();

  assert(f.text(view.tree).includes('Organize all (1)'));
  assert(f.nodes(view.tree).some(n => n.props?.text === 'Pending voice thought'));
  assert(f.text(view.tree).includes('Undone'));
  assert.equal(f.calls.filter(c => c.name === 'raw_compile').length, 0);

  // Batch compile all pending
  f.find(view, n => n.type === 'button' && f.text(n).includes('Organize all (1)')).props.onClick();
  await f.settle();
  assert.deepEqual(structuredClone(f.calls.find(c => c.name === 'raw_compile').args), { rawIds: null });

  // Select undone item: shows "Organize again", no auto compile
  f.find(view, n => n.props['data-raw-id'] === 'raw-undone').props.onClick();
  await f.settle();
  assert(f.find(view, n => n.type === 'button' && f.text(n).includes('Organize again')));
  assert.equal(f.calls.filter(c => c.name === 'raw_compile').length, 1);
  f.find(view, n => n.type === 'button' && f.text(n).includes('Organize again')).props.onClick();
  await f.settle();
  assert.deepEqual(structuredClone(f.calls.filter(c => c.name === 'raw_compile').at(-1).args), { rawIds: ['raw-undone'] });

  // Select failed item: shows retry + skip
  f.find(view, n => n.props['data-raw-id'] === 'raw-failed').props.onClick();
  await f.settle();
  assert(f.find(view, n => n.type === 'button' && f.text(n).includes('Retry organizing')));
  f.find(view, n => n.type === 'button' && f.text(n) === 'Skip organizing').props.onClick();
  await f.settle();
  assert.deepEqual(structuredClone(f.calls.find(c => c.name === 'raw_skip').args), { rawId: 'raw-failed', skip: true });

  // Select compiled item: opens compiled memory page
  f.find(view, n => n.props['data-raw-id'] === 'raw-compiled').props.onClick();
  await f.settle();
  f.find(view, n => n.type === 'button' && f.text(n).includes('Workspace Style')).props.onClick();
  assert.deepEqual(structuredClone(openedMemories), [{ kind: 'memory', id: 'pg_1', rel_path: 'wiki/workspace-style.md' }]);
});

test('trashing a compiled original warns about referencing pages and 8s undo toast expires caches & notifies safely even after unmount', async t => {
  const notices = [];
  const expired = [];
  const f = workspaceFixture(t, {
    native: true,
    modules: {
      './Toast': { notify: (...args) => notices.push(args) },
      './resources': {
        useResourceVersion: () => 0,
        expireQueries: async names => { expired.push(...names); },
      },
    },
  });
  const items = makeItems();
  f.overrides.raw_list = async () => ({ items, next_offset: null, pending_count: 1 });
  f.overrides.raw_trash = async () => ({ revision: 42 });
  f.overrides.library_action = async () => ({});
  let changed = 0;
  const view = f.mount(f.load('src/workspace/RawInbox.tsx').default, {
    configured: true,
    onOpenMemory() {},
    onOpenTopic() {},
    onSettings() {},
    onChanged: () => changed++,
  });
  await f.settle();
  f.find(view, n => n.props['data-raw-id'] === 'raw-compiled').props.onClick();
  await f.settle();
  f.find(view, n => n.type === 'button' && f.text(n) === 'Move to trash').props.onClick();
  await f.settle();
  const dialog = f.find(view, n => n.props?.title === 'Move this original to trash?');
  assert(f.text(dialog).includes('Workspace Style'));
  assert(f.text(dialog).includes('unavailable'));
  f.nodes(dialog).find(n => n.type === 'button' && f.text(n) === 'Move to trash').props.onClick();
  await f.settle();
  assert.deepEqual(structuredClone(f.calls.find(c => c.name === 'raw_trash').args), { rawId: 'raw-compiled', confirmed: true });
  assert.equal(notices[0][0].key, 'originals.trashedNotice');
  assert.equal(notices[0][3], 8000);
  const changedBeforeUnmount = changed;

  // Unmount RawInbox before clicking Undo toast (simulating user navigated away)
  expired.length = 0;
  f.unmount(view);
  notices[0][2]();
  await f.settle();
  const restore = f.calls.find(c => c.name === 'library_action').args.action;
  assert.equal(restore.action, 'restore');
  assert.equal(restore.key.kind, 'raw');
  assert.equal(restore.key.id, 'raw-compiled');
  assert.equal(restore.revision, 42);
  assert.deepEqual(expired, ['raw_list', 'vault_info', 'library_query']);
  assert.equal(notices.at(-1)[0].key, 'originals.restoredNotice');
  assert.equal(changed, changedBeforeUnmount, 'unmounted RawInbox must not invoke local onChanged');

  // If restore fails after unmount, error surfaces via global Toast notify
  f.overrides.library_action = async () => { throw { code: 'busy' }; };
  notices[0][2]();
  await f.settle();
  assert.equal(notices.at(-1)[0].key, 'originals.undoTrashFailed');
});

test('Sidebar badge, MemoryList inline pending strip, and Trash Empty action behave cleanly', async t => {
  const f = workspaceFixture(t);
  const Sidebar = f.load('src/workspace/WorkspaceSidebar.tsx').default;
  const sidebarProps = {
    page: 'library',
    topic: null,
    topics: [],
    selected: null,
    pins: [],
    collections: [],
    collectionId: null,
    pendingCount: 0,
    onLibrary() {},
    onOriginals() {},
    onActivity() {},
    onCollection() {},
    onTrash() {},
    onTopic() {},
    onDesktop() {},
    onSettings() {},
    onPin() {},
    onNewCollection() {},
  };
  const sidebar = f.mount(Sidebar, sidebarProps);
  await f.settle();
  assert(f.text(sidebar.tree).includes('Originals'));
  assert(!f.nodes(sidebar.tree).some(n => n.props?.className === 'sidebar-pending-badge'));
  f.render(sidebar, { ...sidebarProps, pendingCount: 4 });
  await f.settle();
  assert.equal(f.find(sidebar, n => n.props?.className === 'sidebar-pending-badge').props.children, 4);

  const List = f.load('src/workspace/MemoryList.tsx').default;
  let viewedOriginals = 0, compiledAll = 0, checkedUp = 0;
  const list = f.mount(List, {
    trash: false,
    active: true,
    selected: null,
    pendingCount: 3,
    onSelect() {},
    onCapture() {},
    onRefresh() {},
    onViewPending: () => viewedOriginals++,
    onCompilePending: () => compiledAll++,
    onCheckup: () => checkedUp++,
  });
  await f.settle();
  assert(f.text(list.tree).includes('3 unorganized originals'));
  f.find(list, n => n.type === 'button' && f.text(n) === 'View').props.onClick();
  f.find(list, n => n.type === 'button' && f.text(n) === 'Organize now').props.onClick();
  f.find(list, n => n.props?.className === 'list-checkup-button').props.onClick();
  assert.equal(viewedOriginals, 1);
  assert.equal(compiledAll, 1);
  assert.equal(checkedUp, 1);

  // Trash view supports mixed memory/raw badges and Empty trash confirmation
  f.overrides.library_query = async () => ({
    items: [
      { key: { kind: 'memory', id: 'm1' }, title: 'Old note', snippet: 'body', updated_at: 1, origin: null, record_kind: 'wiki' },
      { key: { kind: 'raw', id: 'r1' }, title: 'Old capture', snippet: 'raw', updated_at: 1, origin: null, record_kind: 'raw' },
    ],
    next_offset: null,
  });
  f.overrides.library_action = async () => ({});
  const trashList = f.mount(List, {
    trash: true,
    active: true,
    selected: null,
    pendingCount: 3,
    onSelect() {},
    onCapture() {},
    onRefresh() {},
  });
  await f.settle();
  assert(!f.text(trashList.tree).includes('3 unorganized originals'));
  f.find(trashList, n => n.type === 'button' && f.text(n) === 'Empty trash').props.onClick();
  await f.settle();
  const confirm = f.find(trashList, n => n.props?.title === 'Empty trash?');
  f.nodes(confirm).find(n => n.type === 'button' && f.text(n) === 'Empty trash').props.onClick();
  await f.settle();
  assert.deepEqual(structuredClone(f.calls.find(c => c.name === 'library_action').args), { action: { action: 'empty_trash' } });
});

test('Compiling inside RawInbox immediately refreshes App vaultInfo and clears the sidebar pending badge', async t => {
  const f = workspaceFixture(t, { native: true });
  let pending = 1;
  f.overrides.workspace_settings = async () => ({ configured: true });
  f.overrides.vault_info = async () => ({
    path: '/Users/bo/Memivy',
    wiki_count: pending ? 2 : 3,
    raw_count: 3,
    pending_count: pending,
    last_lint_at: null,
    synced_folder_kind: 'none',
    tcc_protected: false,
    legacy_db_status: 'none',
    legacy_counts: null,
    obsolete_embedding_cache_bytes: 0,
  });
  f.overrides.raw_list = async () => ({
    items: pending ? [makeItems()[0]] : [],
    next_offset: null,
    pending_count: pending,
  });
  f.overrides.raw_compile = async () => {
    pending = 0;
    return { topic: null, receipt: { request_id: 'r-comp', status: 'applied' }, compiled_count: 1, remaining_pending: 0 };
  };

  const App = f.load('src/workspace/App.tsx').default;
  const WorkspaceSidebar = f.load('src/workspace/WorkspaceSidebar.tsx').default;
  const RawInbox = f.load('src/workspace/RawInbox.tsx').default;
  const app = f.mount(App);
  await f.settle();
  assert.equal(f.find(app, n => n.type === WorkspaceSidebar).props.pendingCount, 1);

  f.find(app, n => n.type === WorkspaceSidebar).props.onOriginals();
  await f.settle();
  const inboxProps = f.find(app, n => n.type === RawInbox).props;
  const inbox = f.mount(RawInbox, inboxProps);
  await f.settle();
  f.find(inbox, n => n.props['data-raw-id'] === 'raw-pending').props.onClick();
  await f.settle();
  f.find(inbox, n => n.type === 'button' && f.text(n) === 'Organize into memory').props.onClick();
  await f.settle();

  assert.equal(f.find(app, n => n.type === WorkspaceSidebar).props.pendingCount, 0);
});
