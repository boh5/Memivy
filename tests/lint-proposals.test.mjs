import test from 'node:test';
import assert from 'node:assert/strict';
import { workspaceFixture } from './helpers/workspace.mjs';

const sampleFindings = [
  {
    id: 'find-stale',
    kind: 'stale',
    title: 'Refresh outdated date in Project Plan',
    explanation: 'A newer capture confirms the launch date shifted to Q3.',
    evidence_raw_ids: ['raw-2026-12-24-01'],
    resolution_mode: 'proposed_ops',
    destructive: false,
    preview_changes: [
      {
        rel_path: 'wiki/project-plan.md',
        record_key: { kind: 'wiki', id: 'pg_plan' },
        title: 'Project Plan',
        op: 'update',
        before_meta: { title: 'Project Plan', collections: ['Work'], pinned: false, summary: 'Q2' },
        after_meta: { title: 'Project Plan', collections: ['Work', 'Roadmap'], pinned: false, summary: 'Q3' },
        before_body: 'Launch in Q2.',
        after_body: 'Launch in Q3.',
      },
    ],
    status: 'staged',
  },
  {
    id: 'find-merge',
    kind: 'duplicate',
    title: 'Merge Coffee Preferences & Espresso Notes',
    explanation: 'Both pages describe the same pour-over and espresso setup.',
    evidence_raw_ids: ['raw-2026-12-20-02'],
    resolution_mode: 'proposed_ops',
    destructive: true,
    preview_changes: [],
    status: 'staged',
  },
  {
    id: 'find-contradiction',
    kind: 'contradiction',
    title: 'Conflicting hotel preference for Tokyo trips',
    explanation: 'One note says Shibuya and another says Ginza; please confirm.',
    evidence_raw_ids: ['raw-2026-12-10-03'],
    resolution_mode: 'ask_user',
    destructive: false,
    preview_changes: [],
    status: 'staged',
  },
];

test('LintProposalCard pre-checks safe fixes, leaves merges unchecked, shows diffs/evidence, and calls lint_apply', async t => {
  const f = workspaceFixture(t);
  const { LintProposalCard } = f.load('src/workspace/Discussion.tsx');
  const sourcesOpened = [];
  let refreshed = 0, nextBatches = 0;
  f.overrides.lint_apply = async args => ({ receipt: { request_id: args.requestId }, conflicts: [] });

  const view = f.mount(LintProposalCard, {
    topicId: 'topic-lint',
    turnId: 'turn-1',
    findings: sampleFindings,
    hasMore: true,
    onSource: s => sourcesOpened.push(s),
    onOpenRecord() {},
    onRefresh: () => refreshed++,
    onNextBatch: () => nextBatches++,
  });
  await f.settle();

  const checkboxes = f.nodes(view.tree).filter(n => n.type === 'input' && n.props.type === 'checkbox');
  assert.equal(checkboxes.length, 2, 'ask_user finding must not render an auto-apply checkbox');
  assert.equal(checkboxes[0].props.checked, true, 'safe fix should be pre-checked');
  assert.equal(checkboxes[1].props.checked, false, 'duplicate/merge must be unchecked by default');
  assert(f.text(view.tree).includes('Merge suggestions are unchecked by default'));
  assert(f.text(view.tree).includes('Needs your decision'));
  assert(f.find(view, n => n.type === 'button' && f.text(n) === 'Apply selected (1)'));

  // Expand diff preview
  f.find(view, n => n.type === 'button' && f.text(n) === 'View changes').props.onClick();
  await f.settle();
  assert(f.text(view.tree).includes('Added to collections: Roadmap'));
  assert(f.nodes(view.tree).some(n => n.type === 'Markdown' && n.props.text === 'Launch in Q3.'));

  // Click raw evidence citation
  f.find(view, n => n.type === 'button' && f.text(n) === 'Evidence 1').props.onClick();
  assert.deepEqual(structuredClone(sourcesOpened), [{ kind: 'raw', id: 'raw-2026-12-24-01' }]);

  // Also check merge proposal, then apply both
  checkboxes[1].props.onChange();
  await f.settle();
  f.find(view, n => n.type === 'button' && f.text(n) === 'Apply selected (2)').props.onClick();
  await f.settle();
  const applyCall = f.calls.find(c => c.name === 'lint_apply');
  assert.equal(applyCall.args.topicId, 'topic-lint');
  assert.equal(applyCall.args.turnId, 'turn-1');
  assert.deepEqual(structuredClone(applyCall.args.findingIds), ['find-stale', 'find-merge']);
  assert.equal(refreshed, 1);
  assert(f.text(view.tree).includes('Selected suggestions applied'));

  // Next batch trigger
  f.find(view, n => n.type === 'button' && f.text(n) === 'Check next batch').props.onClick();
  assert.equal(nextBatches, 1);
});

test('LintProposalCard surfaces UndoConflict reasons when lint_apply returns conflicts', async t => {
  const f = workspaceFixture(t);
  const { LintProposalCard } = f.load('src/workspace/Discussion.tsx');
  const { UndoConflicts } = f.load('src/workspace/MemoryChanges.tsx');
  f.overrides.lint_apply = async () => ({
    receipt: null,
    conflicts: [
      { rel_path: 'wiki/project-plan.md', record_key: { kind: 'wiki', id: 'pg_plan' }, title: 'Project Plan', reason: 'external_edit' },
    ],
  });
  const view = f.mount(LintProposalCard, {
    topicId: 'topic-lint',
    turnId: 'turn-1',
    findings: sampleFindings,
    onSource() {},
    onOpenRecord() {},
    onRefresh() {},
  });
  await f.settle();
  f.find(view, n => n.type === 'button' && f.text(n) === 'Apply selected (1)').props.onClick();
  await f.settle();
  const conflictNode = f.find(view, n => n.type === UndoConflicts);
  const rendered = f.mount(UndoConflicts, conflictNode.props);
  await f.settle();
  assert(f.text(rendered.tree).includes('Project Plan'));
  assert(f.text(rendered.tree).includes('Modified outside Memivy'));
  assert(!f.text(view.tree).includes('Selected suggestions applied'));
});

test('Discussion renders LintProposalCard inline on assistant message with staged lint_findings and App checkup starts lint_start', async t => {
  const f = workspaceFixture(t);
  const Discussion = f.load('src/workspace/Discussion.tsx').default;
  const { LintProposalCard } = f.load('src/workspace/Discussion.tsx');
  f.messages(() => [
    {
      id: 'msg-lint',
      turn_id: 'turn-lint',
      role: 'assistant',
      status: 'complete',
      text: 'I reviewed your library and found 3 items.',
      citations: [],
      lint_findings: sampleFindings,
      lint_has_more: true,
      created_at: 1,
    },
  ]);
  const disc = f.mount(Discussion, {
    topic: f.topic,
    configured: true,
    onSettings() {},
    onRefresh() {},
    onOpenRecord() {},
  });
  await f.settle();
  const card = f.find(disc, n => n.type === LintProposalCard);
  assert.equal(card.props.turnId, 'turn-lint');
  assert.equal(card.props.findings.length, 3);
  assert.equal(card.props.hasMore, true);

  // App.tsx Library checkup calls lint_start
  const App = f.load('src/workspace/App.tsx').default;
  const List = f.load('src/workspace/MemoryList.tsx').default;
  f.overrides.lint_start = async () => ({ id: 'lint-topic-1', title: 'Library checkup', updated_at: 2, status: 'idle', has_failure: false });
  const app = f.mount(App);
  await f.settle();
  f.find(app, n => n.type === List).props.onCheckup();
  await f.settle();
  assert.equal(f.calls.filter(c => c.name === 'lint_start').length, 1);
  assert.equal(f.find(app, n => n.type === Discussion).props.topic.id, 'lint-topic-1');
});

test('LintProposalCard stays visible after receipts arrive, gates apply during processing, and checks newly streamed safe findings without clobbering user toggles', async t => {
  const f = workspaceFixture(t);
  const Discussion = f.load('src/workspace/Discussion.tsx').default;
  const { LintProposalCard } = f.load('src/workspace/Discussion.tsx');

  // Even when receipts exist (e.g. safe fixes applied), Discussion keeps rendering LintProposalCard for ask_user + hasMore
  f.messages(() => [
    {
      id: 'msg-lint-applied',
      turn_id: 'turn-applied',
      role: 'assistant',
      status: 'complete',
      text: 'Applied safe fixes; one contradiction still needs your decision.',
      citations: [],
      receipts: [{ request_id: 'r1', status: 'applied', memory_id: 'pg_plan', action: 'lint_apply', capture_id: null, before_version: 'a', after_version: 'b' }],
      lint_findings: [
        { ...sampleFindings[0], status: 'applied' },
        sampleFindings[2],
      ],
      lint_has_more: true,
      created_at: 2,
    },
  ]);
  const disc = f.mount(Discussion, { topic: f.topic, configured: true, onSettings() {}, onRefresh() {}, onOpenRecord() {} });
  await f.settle();
  const cardNode = f.find(disc, n => n.type === LintProposalCard);
  assert.equal(cardNode.props.processing, false);
  assert.equal(cardNode.props.hasMore, true);

  // Processing disables checkboxes and Apply button; streaming a new safe finding checks it without overwriting user uncheck
  const initialProps = {
    topicId: 'topic-stream',
    turnId: 'turn-stream',
    findings: [sampleFindings[0]],
    hasMore: false,
    processing: true,
    onSource() {},
    onOpenRecord() {},
    onRefresh() {},
  };
  const card = f.mount(LintProposalCard, initialProps);
  await f.settle();
  assert.equal(f.find(card, n => n.type === 'button' && f.text(n) === 'Apply selected (1)').props.disabled, true);
  assert.equal(f.find(card, n => n.type === 'input' && n.props.type === 'checkbox').props.disabled, true);

  // Finish processing, user unchecks first safe finding, then a second safe finding streams in
  f.render(card, { ...initialProps, processing: false });
  await f.settle();
  f.find(card, n => n.type === 'input' && n.props.type === 'checkbox').props.onChange();
  await f.settle();
  assert.equal(f.find(card, n => n.type === 'button' && f.text(n) === 'Apply selected (0)').props.disabled, true);

  const secondSafe = {
    ...sampleFindings[0],
    id: 'find-stale-2',
    title: 'Second streamed safe fix',
  };
  f.render(card, { ...initialProps, processing: false, findings: [sampleFindings[0], secondSafe, sampleFindings[1]] });
  await f.settle();
  const boxes = f.nodes(card.tree).filter(n => n.type === 'input' && n.props.type === 'checkbox');
  assert.equal(boxes.length, 3);
  assert.equal(boxes[0].props.checked, false, 'earlier user uncheck must be preserved');
  assert.equal(boxes[1].props.checked, true, 'newly arrived safe finding must auto-check');
  assert.equal(boxes[2].props.checked, false, 'newly arrived duplicate merge must stay unchecked');
});
