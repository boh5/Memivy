import test from 'node:test';
import assert from 'node:assert/strict';
import { workspaceFixture } from './helpers/workspace.mjs';
for (const failure of [false, true]) test(`switching record removes stale receipt during ${failure ? 'failed' : 'pending'} loading`, async t => {
  const f = workspaceFixture(t);
  let finish;
  f.overrides.memory_receipts = async ({key}) => key.id === 'a' ? [{request_id:'receipt-a',memory_id:'a',capture_id:'capture-a',status:'applied',before_version:'v0',after_version:'v1',record_after_version:'v1'}] : new Promise((resolve,reject) => {finish = failure ? reject : resolve;});
  const props = {record:{kind:'memory',id:'a'},revision:0,onOpen(){},onRefresh(){}};
  const view = f.mount(f.load('src/workspace/MemoryReceipts.tsx').default, props);
  await f.settle();
  const undo = f.find(view,n=>n.type==='button' && f.text(n)==="Undo change");
  f.render(view, {...props,record:{kind:'memory',id:'b'}});
  await f.settle();
  assert(!f.text(view.tree).includes("Undo change"));
  undo.props.onClick(); await f.settle();
  assert.equal(f.calls.filter(c=>c.name==='library_action').length,0);
  finish(failure ? "Read failed" : []); await f.settle();
  assert(!f.text(view.tree).includes("Undo change"));
});

test('late undo completion cannot navigate to an unmounted record', async t => {
  const f=workspaceFixture(t), opened=[];
  let finish;
  f.overrides.memory_receipts=async()=>[{request_id:'receipt-a',memory_id:'a',status:'applied',record_after_version:null,logical_input_id:null}];
  f.overrides['library_action']=()=>new Promise(resolve=>finish=resolve);
  const view=f.mount(f.load('src/workspace/MemoryReceipts.tsx').default,{record:{kind:'memory',id:'a'},revision:0,onOpen:key=>opened.push(key),onRefresh(){}});
  await f.settle();
  f.find(view,n=>n.type==='button'&&f.text(n)===('Undo change')).props.onClick();await f.settle();
  f.unmount(view); finish({memory_id:'old-memory'});await f.settle();
  assert.deepEqual(opened,[]);
});

test('background revisions preserve an open immutable change comparison', async t => {
  const f=workspaceFixture(t);
  f.overrides.memory_receipts=async()=>[{request_id:'receipt-a',memory_id:'a',capture_id:'raw-a',status:'applied',before_version:null,after_version:'v1',record_after_version:'v1'}];
  f.overrides.memory_receipt_changes=async()=>([{receipt:{before_version:null},before:null,after:{id:'v1',body:"Confirmed version"}}]);
  const props={record:{kind:'memory',id:'a'},revision:0,onOpen(){},onRefresh(){}};
  const view=f.mount(f.load('src/workspace/MemoryReceipts.tsx').default,props);await f.settle();
  f.find(view,n=>n.type==='button'&&f.text(n)==="View changes").props.onClick();await f.settle();
  assert(f.find(view,n=>n.props?.title==="Memory changes"));
  f.overrides.memory_receipt_changes=async()=>([{receipt:{before_version:null},before:null,after:{id:'v1',body:"Other subsequent data"}}]);
  f.render(view,{...props,revision:1});await f.settle();
  assert(f.text(f.find(view,n=>n.props?.title==="Memory changes")).includes("Confirmed version"));
  assert(!f.text(view.tree).includes("Other subsequent data"));
});

test('background refresh preserves an in-flight undo', async t => {
  const f=workspaceFixture(t);let refreshed=0,finish;
  f.overrides.memory_receipts=async()=>[{request_id:'receipt-a',memory_id:'a',status:'applied',record_after_version:null,logical_input_id:null}];
  f.overrides['library_action']=()=>new Promise(resolve=>finish=resolve);
  const props={record:{kind:'memory',id:'a'},revision:0,onOpen(){},onRefresh(){refreshed++;}};
  const view=f.mount(f.load('src/workspace/MemoryReceipts.tsx').default,props);await f.settle();
  const label='Undo change';
  f.find(view,n=>n.type==='button'&&f.text(n)===label).props.onClick();await f.settle();
  f.render(view,{...props,revision:1});await f.settle();
  assert.equal(f.find(view,n=>n.type==='button'&&f.text(n)===label).props.disabled,true);
  finish({memory_id:'new-memory'});await f.settle();
  assert.equal(refreshed,1);
});

for (const grouped of [false,true]) test(`${grouped?'conversation':'standalone'} receipts use the matching undo endpoint and retain receipt comparisons`,async t=>{
  const f=workspaceFixture(t),opened=[];let refreshed=0;
  const receipt={request_id:'receipt-a',memory_id:'a',action:'edit',status:'applied',before_version:'v0',after_version:'v1',record_after_version:'v1',logical_input_id:grouped?'input-a':null};
  f.overrides.memory_receipts=async()=>[receipt];
  f.overrides.memory_receipt_changes=async()=>[{receipt,before:{id:'v0',body:'Before'},after:{id:'v1',body:'After'}}];
  f.overrides.discussion_undo=async()=>({receipt:{action:'undo'},conflicts:[]});
  f.overrides.library_action=async()=>({action:'undo'});
  const props={record:f.keyA,presentation:'summary',currentVersion:'v1',revision:0,onOpen(key){opened.push(key.id);},onRefresh(){refreshed++;}};
  const view=f.mount(f.load('src/workspace/MemoryReceipts.tsx').default,props);await f.settle();
  f.find(view,n=>n.type==='button'&&f.text(n)==='View changes').props.onClick();await f.settle();
  assert.deepEqual({...f.calls.find(c=>c.name==='memory_receipt_changes').args},{request:'receipt-a'});
  const label=grouped?'Undo this turn':'Undo change';
  const undo=f.find(view,n=>n.type==='button'&&f.text(n)===label);undo.props.onClick();undo.props.onClick();await f.settle();
  const writes=f.calls.filter(c=>c.name==='discussion_undo'||c.name==='library_action');
  assert.equal(writes.length,1);assert.equal(writes[0].name,grouped?'discussion_undo':'library_action');
  if(grouped){assert.equal(writes[0].args.inputId,'input-a');assert(writes[0].args.requestId);}
  else {assert.equal(writes[0].args.action.original_request,'receipt-a');assert(writes[0].args.action.request_id);}
  assert.equal(refreshed,1);assert.deepEqual(opened,['a']);
  f.render(view,{...props,revision:1});await f.settle();
  const comparison=f.find(view,n=>n.props?.title==='Memory changes');
  assert(f.text(comparison).includes('Before'));assert(f.text(comparison).includes('After'));
});

test('grouped undo conflicts remain actionable and retry reuses the request id without claiming success',async t=>{
  const f=workspaceFixture(t),opened=[];let refreshed=0,attempts=0;
  f.overrides.memory_receipts=async()=>[{request_id:'receipt-a',memory_id:'a',status:'applied',record_after_version:null,logical_input_id:'input-a'}];
  f.overrides.discussion_undo=async()=>++attempts===1?{receipt:null,conflicts:['memory-b']}:{receipt:{action:'undo'},conflicts:[]};
  const view=f.mount(f.load('src/workspace/MemoryReceipts.tsx').default,{record:f.keyA,onOpen(key){opened.push(key.id);},onRefresh(){refreshed++;}});await f.settle();
  f.find(view,n=>n.type==='button'&&f.text(n)==='Undo this turn').props.onClick();await f.settle();
  const Conflict=f.load('src/workspace/MemoryChanges.tsx').UndoConflicts;
  const conflictNode=f.find(view,n=>n.type===Conflict),conflict=f.mount(Conflict,conflictNode.props);await f.settle();
  assert(f.text(conflict.tree).includes('Nothing was undone:'));assert.equal(refreshed,0);assert.deepEqual(opened,[]);
  f.find(conflict,n=>n.type==='button'&&f.text(n)==='memory-b').props.onClick();await f.settle();assert.deepEqual(opened,['memory-b']);
  f.find(view,n=>n.type==='button'&&f.text(n)==='Undo this turn').props.onClick();await f.settle();
  const writes=f.calls.filter(c=>c.name==='discussion_undo');assert.equal(writes.length,2);assert.equal(writes[0].args.requestId,writes[1].args.requestId);
  assert.equal(refreshed,1);assert.deepEqual(opened,['memory-b','a']);assert.equal(f.find(view,n=>n.type===Conflict).props.result,null);
});

test('change comparisons render frontmatter metadata deltas and blob_pruned fallback cleanly', async t => {
  const f = workspaceFixture(t);
  const receipt = { request_id: 'meta-req', memory_id: 'a', action: 'edit', status: 'applied', before_version: 'v0', after_version: 'v1', record_after_version: 'v1', logical_input_id: 'in-1' };
  f.overrides.memory_receipts = async () => [receipt];
  f.overrides.memory_receipt_changes = async () => [
    {
      rel_path: 'wiki/project-notes.md',
      record_key: { kind: 'wiki', id: 'a' },
      title: 'Project Notes v2',
      op: 'update',
      before_meta: { title: 'Project Notes', collections: ['Work'], pinned: false, summary: 'Old summary' },
      after_meta: { title: 'Project Notes v2', collections: ['Work', 'Priority'], pinned: true, summary: 'New summary' },
      before_body: 'Old body',
      after_body: 'New body',
      blob_pruned: false,
    },
    {
      rel_path: 'wiki/archived-diff.md',
      record_key: { kind: 'wiki', id: 'b' },
      title: 'Archived Diff',
      op: 'update',
      before_body: null,
      after_body: null,
      blob_pruned: true,
    },
  ];
  const view = f.mount(f.load('src/workspace/MemoryReceipts.tsx').default, { record: f.keyA, onOpen() {}, onRefresh() {} });
  await f.settle();
  f.find(view, n => n.type === 'button' && f.text(n) === 'View changes').props.onClick();
  await f.settle();
  const modal = f.find(view, n => n.props?.title === 'Memory changes');
  const txt = f.text(modal);
  assert(txt.includes('Project Notes → Project Notes v2'));
  assert(txt.includes('Added to collections: Priority'));
  assert(txt.includes('Pinned'));
  assert(txt.includes('Summary updated'));
  assert(txt.includes('Old body') && txt.includes('New body'));
  assert(txt.includes('Earlier body comparison was automatically pruned'));
});

test('structured UndoConflict displays localized messages for all 6 conflict reasons', async t => {
  const f = workspaceFixture(t);
  const { UndoConflicts } = f.load('src/workspace/MemoryChanges.tsx');
  const reasons = [
    ['newer_edit', 'Has newer edits'],
    ['external_edit', 'Modified outside Memivy'],
    ['draft_active', 'Currently open with an unsaved draft'],
    ['deleted', 'Deleted or moved'],
    ['icloud_dataless', 'Not downloaded from iCloud yet'],
    ['blob_pruned', 'Earlier version snapshot was pruned'],
  ];
  const opened = [];
  const conflicts = reasons.map(([reason], i) => ({
    rel_path: `wiki/page-${i}.md`,
    record_key: { kind: 'wiki', id: `w-${i}` },
    title: `Page ${i}`,
    reason,
  }));
  const view = f.mount(UndoConflicts, { result: { receipt: null, conflicts }, onOpenRecord: key => opened.push(key) });
  await f.settle();
  const enText = f.text(view.tree);
  for (const [, expected] of reasons) assert(enText.includes(expected), `missing EN conflict reason: ${expected}`);
  f.find(view, n => n.type === 'button' && f.text(n) === 'Page 2').props.onClick();
  assert.deepEqual(opened, [{ kind: 'wiki', id: 'w-2' }]);
  await f.language('zh-CN');
  const zhText = f.text(view.tree);
  assert(zhText.includes('已有更新的编辑'));
  assert(zhText.includes('已在外部被修改'));
  assert(zhText.includes('有未保存的编辑草稿'));
  assert(zhText.includes('已被删除或移出'));
  assert(zhText.includes('尚未从 iCloud 下载到本机'));
  assert(zhText.includes('旧版快照已自动清理'));
});

for (const presentation of ['summary', 'history']) test(`${presentation} import receipts name the whole batch before undoing it`, async t => {
  const f = workspaceFixture(t);
  f.overrides.memory_receipts = async () => [{ request_id: 'import-batch', memory_id: 'a', action: 'import', status: 'applied', before_version: null, after_version: 'v1', record_after_version: 'v1', logical_input_id: null }];
  f.overrides.library_action = async () => ({ action: 'undo' });
  const view = f.mount(f.load('src/workspace/MemoryReceipts.tsx').default, { record: f.keyA, presentation, currentVersion: 'v1', onOpen() {}, onRefresh() {} });
  await f.settle();
  assert(f.text(view.tree).includes('Imported memories in this batch'));
  assert(!f.nodes(view.tree).some(node => node.type === 'button' && f.text(node) === 'Undo change'));
  await f.language('zh-CN');
  assert(f.text(view.tree).includes('本批次导入的记忆'));
  f.find(view, node => node.type === 'button' && f.text(node) === '撤销整批导入').props.onClick(); await f.settle();
  const undo = f.calls.find(call => call.name === 'library_action');
  assert.equal(undo.args.action.original_request, 'import-batch');
  assert.equal(f.calls.filter(call => call.name === 'discussion_undo').length, 0);
});

test('a later import member shows the batch receipt only while its imported version is current', async t => {
  const f = workspaceFixture(t);
  f.overrides.memory_receipts = async () => [{ request_id: 'import-batch', memory_id: 'a', action: 'import', status: 'applied', before_version: null, after_version: 'version-a', record_after_version: 'version-b', logical_input_id: null }];
  f.overrides.library_action = async () => ({ action: 'undo' });
  const props = { record: f.keyB, presentation: 'summary', currentVersion: 'version-b', onOpen() {}, onRefresh() {} };
  const view = f.mount(f.load('src/workspace/MemoryReceipts.tsx').default, props);
  await f.settle();
  assert(f.text(view.tree).includes('Imported memories in this batch'), 'A non-primary batch member must show its current import receipt');
  f.render(view, { ...props, currentVersion: 'version-b-edited' }); await f.settle();
  assert(!f.text(view.tree).includes('Imported memories in this batch'), 'An older import receipt must not appear beside a later edit');
  f.render(view, { ...props, excludedReceipt: 'import-batch' }); await f.settle();
  assert(!f.text(view.tree).includes('Imported memories in this batch'), 'A receipt already shown by the detail must not appear twice');
  f.render(view, props); await f.settle();
  f.find(view, node => node.type === 'button' && f.text(node) === 'Undo this import batch').props.onClick(); await f.settle();
  assert.equal(f.calls.find(call => call.name === 'library_action').args.action.original_request, 'import-batch');
  const readReceipts = f.overrides.memory_receipts;
  f.overrides.memory_receipts = async () => (await readReceipts()).map(receipt => ({ ...receipt, status: 'undone' }));
  f.render(view, { ...props, revision: 1 }); await f.settle();
  assert(!f.text(view.tree).includes('Imported memories in this batch'), 'An undone import receipt must not appear as a current change');
});
