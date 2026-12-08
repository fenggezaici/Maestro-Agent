import { describe, expect, it } from 'vitest';

import { appendContent, appendReasoning, appendSteering, appendTool, applyToolEventIndexed, closeReasoning, initialSnapshot, kernelReducer, relativeTime } from './conversation';

it('formats relative time for the turn preview card', () => {
  const now = 1_700_000_000_000;
  expect(relativeTime(undefined, now)).toBe('刚刚');
  expect(relativeTime(now / 1000 - 30, now)).toBe('刚刚');
  expect(relativeTime(now / 1000 - 120, now)).toBe('2 分钟前');
  expect(relativeTime(now / 1000 - 7200, now)).toBe('2 小时前');
  expect(relativeTime(now / 1000 - 172800, now)).toBe('2 天前');
});

it('splits reasoning bursts around tool calls and seals each one', () => {
  let items = appendReasoning(undefined, 'a', 100);
  items = appendReasoning(items, 'b', 110);
  expect(items).toEqual([{ kind: 'reasoning', segment: { text: 'ab', startedAt: 100 } }]);

  items = appendTool(items, 0, 200);
  expect(items).toEqual([
    { kind: 'reasoning', segment: { text: 'ab', startedAt: 100, endedAt: 200 } },
    { kind: 'tool', index: 0 },
  ]);

  items = appendReasoning(items, 'c', 300);
  expect(items).toHaveLength(3);
  expect(items[2]).toEqual({ kind: 'reasoning', segment: { text: 'c', startedAt: 300 } });

  const sealed = closeReasoning(items, 450);
  expect(sealed?.[2]).toEqual({ kind: 'reasoning', segment: { text: 'c', startedAt: 300, endedAt: 450 } });
  expect(closeReasoning(sealed, 500)).toBe(sealed);
  expect(appendTool(sealed, 0, 600)).toEqual(sealed);
});

it('seals the active reasoning burst atomically before answer content', () => {
  const items = appendContent(appendReasoning(undefined, 'think', 100), 'answer', 250);
  expect(items).toEqual([
    { kind: 'reasoning', segment: { text: 'think', startedAt: 100, endedAt: 250 } },
    { kind: 'content', text: 'answer' },
  ]);
});

it('seals the active reasoning burst before steering splits the work segment', () => {
  const items = appendSteering(appendReasoning(undefined, 'think', 100), '继续', 200);
  expect(items).toEqual([
    { kind: 'reasoning', segment: { text: 'think', startedAt: 100, endedAt: 200 } },
    { kind: 'steering', text: '继续' },
  ]);
  expect(appendReasoning(items, 'next', 300).at(-1)).toEqual({ kind: 'reasoning', segment: { text: 'next', startedAt: 300 } });
});

it('returns the touched tool row index so the timeline keeps event order', () => {
  const started = applyToolEventIndexed({}, { sequence: 1, type: 'tool_call', runId: 1, tool: 'read_file', phase: 'started', detail: 'a.ts' });
  expect(started.index).toBe(0);
  expect(started.next[1]).toHaveLength(1);
  expect(started.next[1][0]).toMatchObject({ tool: 'read_file', pending: true, target: 'a.ts' });

  const finished = applyToolEventIndexed(started.next, { sequence: 2, type: 'tool_call', runId: 1, tool: 'read_file', phase: 'finished', detail: 'ok' });
  expect(finished.index).toBe(0);
  expect(finished.next[1]).toHaveLength(1);
  expect(finished.next[1][0]).toMatchObject({ detail: 'ok', pending: undefined, target: 'a.ts' });
});

it('advances the snapshot on task_plan_updated without touching run state', () => {
  const event = {
    sequence: 3,
    type: 'task_plan_updated' as const,
    runId: 7,
    sessionId: 2,
    steps: [{ id: '1', description: '分析项目', status: 'in_progress' as const }],
  };
  const next = kernelReducer({ ...initialSnapshot, ready: true, sequence: 2 }, { type: 'event', event });
  expect(next.sequence).toBe(3);
  expect(next.activeRun).toBeNull();
  expect(next.ready).toBe(true);
});

describe('subagent tool rows', () => {
  it('routes out-of-order parallel finishes to the correct row by subagentId', () => {
    // 逐完成发射后乱序到达：C 先完成、A 后完成——结果必须各归各行，
    // 不能贴到「同名第一个 pending」的错误行。
    let state: ReturnType<typeof applyToolEventIndexed>['next'] = {};
    for (const [id, sequence] of [['sa-1-a', 1], ['sa-1-b', 2], ['sa-1-c', 3]] as const) {
      state = applyToolEventIndexed(state, { sequence, type: 'tool_call', runId: 1, tool: 'spawn_subagent', phase: 'started', detail: `任务${id}`, subagentId: id }).next;
    }
    state = applyToolEventIndexed(state, { sequence: 4, type: 'tool_call', runId: 1, tool: 'spawn_subagent', phase: 'finished', detail: 'C的结论', subagentId: 'sa-1-c' }).next;
    state = applyToolEventIndexed(state, { sequence: 5, type: 'tool_call', runId: 1, tool: 'spawn_subagent', phase: 'finished', detail: 'A的结论', subagentId: 'sa-1-a' }).next;
    const rows = state[1];
    expect(rows[0].detail).toBe('A的结论');
    expect(rows[0].pending).toBeFalsy();
    expect(rows[1].pending).toBeTruthy();
    expect(rows[2].detail).toBe('C的结论');
    expect(rows[2].pending).toBeFalsy();
  });

  it('keeps subagentId across started and finished phases', () => {
    const started = applyToolEventIndexed({}, { sequence: 1, type: 'tool_call', runId: 1, tool: 'spawn_subagent', phase: 'started', detail: '调研', subagentId: 'sa-1-1' });
    const finished = applyToolEventIndexed(started.next, { sequence: 2, type: 'tool_call', runId: 1, tool: 'spawn_subagent', phase: 'finished', detail: 'done', subagentId: 'sa-1-1' });
    expect(finished.next[1][0].subagentId).toBe('sa-1-1');
  });
});

describe('pickSummaryRun', () => {
  const run = (id: number, sessionId: number) => ({ id, sessionId, status: 'completed', output: '', mode: 'code' }) as never;

  it('scopes activeRun/lastRun to the selected session', async () => {
    const { pickSummaryRun } = await import('./conversation');
    const foreign = run(7, 1);
    const mine = run(3, 2);
    // Another session's lastRun must not leak — fall back to this session's runs.
    expect(pickSummaryRun({ activeRun: null, lastRun: foreign, runs: [mine], sessionId: 2 })?.id).toBe(3);
    // Fresh session with no runs → null, no stale card.
    expect(pickSummaryRun({ activeRun: null, lastRun: foreign, runs: [], sessionId: 2 })).toBeNull();
    // Own session's activeRun wins.
    expect(pickSummaryRun({ activeRun: mine, lastRun: foreign, runs: [], sessionId: 2 })?.id).toBe(3);
  });
});

describe('reviewFiles scoped change states', () => {
  const detail = (added: number, removed: number, after = 'x', netAdded?: number, netRemoved?: number, path = 'a.py') =>
    JSON.stringify({ kind: 'write_result', path, before: '', after, added, removed, net_added: netAdded, net_removed: netRemoved });
  const call = (runId: number, detailStr: string) => ({
    runId, tool: 'write_file', detail: detailStr, allowed: true, pending: false, awaitingApproval: false,
  }) as never;

  it('overlays live writes only for runs in the selected session', async () => {
    const { reviewFiles } = await import('./conversation');
    const liveTools = {
      1: [call(1, detail(54, 0, 'v1', 54, 0, 'verify.py'))],
      2: [call(2, detail(14, 4, 'v2', 14, 4, 'rig.py'))],
    };
    const files = reviewFiles({ liveTools, pending: null, plans: [], liveOverlayRunIds: [2] });
    expect(files.map((file) => file.path)).toEqual(['rig.py']);
    expect(files[0].netAdded).toBe(14);
  });

  it('uses session database rows as applied facts after reload', async () => {
    const { reviewFiles } = await import('./conversation');
    const files = reviewFiles({
      liveTools: {}, pending: null, plans: [], liveOverlayRunIds: [],
      appliedChanges: [{ path: 'src/a.ts', before: 'old', after: 'new', added: 3, removed: 1 }],
    });
    expect(files).toEqual([expect.objectContaining({ path: 'src/a.ts', status: 'applied', before: 'old', after: 'new', netAdded: 3 })]);
  });

  it('never downgrades an applied path back to a proposal in a later turn', async () => {
    const { reviewFiles } = await import('./conversation');
    const files = reviewFiles({
      liveTools: {}, pending: null, liveOverlayRunIds: [],
      appliedChanges: [{ path: 'src/a.ts', before: 'old', after: 'new', added: 2, removed: 1 }],
      plans: [{ id: 9, status: 'approved', draft: { diffs: [{ path: 'src/a.ts', before: 'old', after: 'planned' }] } }],
    });
    expect(files).toHaveLength(1);
    expect(files[0]).toMatchObject({ path: 'src/a.ts', status: 'applied', after: 'new' });
  });

  it('keeps only the newest valid plan as proposal source and excludes invalidated plans', async () => {
    const { reviewFiles } = await import('./conversation');
    const files = reviewFiles({
      liveTools: {}, pending: null, liveOverlayRunIds: [], appliedChanges: [],
      plans: [
        { id: 8, status: 'invalidated', draft: { diffs: [{ path: 'old.ts', before: '', after: 'old' }] } },
        { id: 9, status: 'approved', draft: { diffs: [{ path: 'new.ts', before: '', after: 'new' }] } },
      ],
    });
    expect(files).toEqual([expect.objectContaining({ path: 'new.ts', status: 'proposal' })]);
  });

  it('lets a pending approval override the same applied path', async () => {
    const { reviewFiles } = await import('./conversation');
    const files = reviewFiles({
      liveTools: {}, liveOverlayRunIds: [], appliedChanges: [{ path: 'a.ts', before: 'old', after: 'applied' }],
      plans: [],
      pending: { runId: 3, tool: 'write_file', count: 1, preview: { kind: 'write', path: 'a.ts', old: 'applied', new: 'pending', exists: true } },
    });
    expect(files).toEqual([expect.objectContaining({ path: 'a.ts', status: 'pending', after: 'pending' })]);
  });

  it('merges proposal and applied rows across windows path separator variants', async () => {
    const { reviewFiles } = await import('./conversation');
    const files = reviewFiles({
      liveTools: {}, pending: null, liveOverlayRunIds: [],
      appliedChanges: [{ path: 'ui\\widgets\\task_tree.py', before: 'old', after: 'new', added: 2, removed: 1 }],
      plans: [{ id: 9, status: 'approved', draft: { diffs: [{ path: 'ui/widgets/task_tree.py', before: '', after: 'planned' }] } }],
    });
    expect(files).toHaveLength(1);
    expect(files[0]).toMatchObject({ status: 'applied', after: 'new' });
  });

  it('filters live rows from a reverted run', async () => {
    const { reviewFiles } = await import('./conversation');
    const files = reviewFiles({
      liveTools: { 1: [call(1, detail(2, 0, 'v1', 2, 0, 'a.ts'))] },
      pending: null, plans: [], liveOverlayRunIds: [1], revertedRunIds: [1], appliedChanges: [],
    });
    expect(files).toEqual([]);
  });
});

describe('foldSubagentTools review overlay', () => {
  const writeDetail = (path: string, after: string, netAdded = 1, netRemoved = 0) =>
    JSON.stringify({ kind: 'write_result', path, before: '', after, added: netAdded, removed: netRemoved, net_added: netAdded, net_removed: netRemoved });
  const childWrite = (runId: number, subagentId: string, path: string, after: string) => ({
    runId, tool: 'write_file', detail: writeDetail(path, after), allowed: true, subagentId,
  }) as never;
  const trace = (runId: number, tools: never[]) => ({ tools, runId }) as never;

  it('surfaces subagent writes as applied in the live overlay while the run is still going', async () => {
    const { reviewFiles, foldSubagentTools } = await import('./conversation');
    const subagents = { 'sa-1-1': trace(1, [childWrite(1, 'sa-1-1', 'core/review_config.py', 'v2')] as never[]) };
    const liveTools = foldSubagentTools({}, subagents);
    const files = reviewFiles({
      liveTools, pending: null, liveOverlayRunIds: [1], appliedChanges: [],
      plans: [{ id: 9, status: 'approved', draft: { diffs: [{ path: 'core/review_config.py', before: '', after: 'planned' }] } }],
    });
    expect(files).toHaveLength(1);
    expect(files[0]).toMatchObject({ path: 'core/review_config.py', status: 'applied', after: 'v2' });
  });

  it('keeps parent rows after child rows so same-file chains keep the earliest before', async () => {
    const { foldSubagentTools } = await import('./conversation');
    const parentWrite = { runId: 1, tool: 'write_file', detail: writeDetail('a.ts', 'parent'), allowed: true } as never;
    const merged = foldSubagentTools({ 1: [parentWrite] }, { 'sa-1': trace(1, [childWrite(1, 'sa-1', 'a.ts', 'child')] as never[]) });
    expect(merged?.[1].map((call: { detail: string }) => call.detail)).toEqual([
      writeDetail('a.ts', 'child'), writeDetail('a.ts', 'parent'),
    ]);
  });

  it('returns the input unchanged when no subagent tools exist', async () => {
    const { foldSubagentTools } = await import('./conversation');
    const liveTools = { 1: [] };
    expect(foldSubagentTools(liveTools, {})).toBe(liveTools);
    expect(foldSubagentTools(liveTools, undefined)).toBe(liveTools);
  });

  it('ignores child rows still in flight (pending rows carry no write result yet)', async () => {
    const { reviewFiles, foldSubagentTools } = await import('./conversation');
    const pendingChild = { runId: 1, tool: 'write_file', detail: 'a.ts', allowed: true, pending: true, subagentId: 'sa-1' } as never;
    const liveTools = foldSubagentTools({}, { 'sa-1': trace(1, [pendingChild] as never[]) });
    const files = reviewFiles({ liveTools, pending: null, plans: [], liveOverlayRunIds: [1], appliedChanges: [] });
    expect(files).toEqual([]);
  });
});

describe('subagent approval mirror pairing', () => {
  it('does not overwrite the spawn row when a child tool approval mirrors into the parent timeline', async () => {
    const { applyToolEventIndexed } = await import('./conversation');
    const spawnStarted = { type: 'tool_call' as const, sequence: 1, runId: 1, tool: 'spawn_subagent', phase: 'started' as const, detail: '研究', subagentId: 'sub-1' };
    const awaiting = { type: 'tool_call' as const, sequence: 2, runId: 1, tool: 'write_file', phase: 'awaiting_approval' as const, detail: '{"kind":"write","path":"a.txt","old":"","new":"x"}', subagentId: 'sub-1' };
    const afterSpawn = applyToolEventIndexed({}, spawnStarted).next;
    const afterMirror = applyToolEventIndexed(afterSpawn, awaiting).next;
    expect(afterMirror[1]).toHaveLength(2);
    expect(afterMirror[1][0]).toMatchObject({ tool: 'spawn_subagent', pending: true });
    expect(afterMirror[1][1]).toMatchObject({ tool: 'write_file', awaitingApproval: true });
    const finished = { ...awaiting, phase: 'finished' as const, detail: 'done' };
    const afterFinish = applyToolEventIndexed(afterMirror, finished).next;
    expect(afterFinish[1][0]).toMatchObject({ tool: 'spawn_subagent', pending: true });
    expect(afterFinish[1][1]).toMatchObject({ tool: 'write_file', detail: 'done', pending: undefined });
  });
});
