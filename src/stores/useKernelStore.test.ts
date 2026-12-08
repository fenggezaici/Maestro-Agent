import { beforeEach, expect, it, vi } from 'vitest';

const sessionApiMocks = vi.hoisted(() => ({
  session: vi.fn(async () => ({ session: { id: 1, title: 't', updatedAt: 1, runCount: 0, projectId: 1, archived: false, activeBranchId: 10 }, runs: [], plans: [] })),
  branches: vi.fn(async () => [{ id: 10, sessionId: 1, name: 'main', parentBranchId: null, forkRunId: null, createdAt: 1, archived: false }]),
  forkFromRun: vi.fn(),
  switchBranch: vi.fn(),
}));

vi.mock('../api/sessions', () => ({
  sessionsApi: sessionApiMocks,
}));

vi.mock('../api/kernel', () => ({
  kernelApi: {
    snapshot: vi.fn(async () => ({ ready: true, mode: 'code', activeRun: null, lastRun: null, sequence: 1 })),
  },
}));

import type { PlanStep } from '../api/types';
import { useKernelStore } from './useKernelStore';

const step = (id: string, description: string, status: PlanStep['status']): PlanStep => ({ id, description, status });

beforeEach(() => {
  useKernelStore.getState().disconnect();
});

it('keeps task plans per session and projects the selected session plan', () => {
  const store = useKernelStore.getState();
  useKernelStore.setState({ selectedSessionId: 1 });
  store.applySideEffects({
    sequence: 2,
    type: 'task_plan_updated',
    runId: 7,
    sessionId: 1,
    steps: [step('1', '分析项目', 'in_progress')],
  });
  expect(useKernelStore.getState().currentPlan.map((item) => item.description)).toEqual(['分析项目']);

  store.applySideEffects({
    sequence: 3,
    type: 'task_plan_updated',
    runId: 8,
    sessionId: 2,
    steps: [step('1', '读取文件', 'completed'), step('2', '重构', 'in_progress')],
  });
  // A plan for another session must not replace the visible projection.
  expect(useKernelStore.getState().currentPlan).toHaveLength(1);
  expect(useKernelStore.getState().taskPlans[2]).toHaveLength(2);

  store.selectSession(2);
  expect(useKernelStore.getState().currentPlan).toHaveLength(2);
  store.selectSession(1);
  expect(useKernelStore.getState().currentPlan).toHaveLength(1);
});


it('does not auto-complete unfinished steps when the run completes', () => {
  const store = useKernelStore.getState();
  useKernelStore.setState({ selectedSessionId: 1 });
  store.applySideEffects({
    sequence: 2,
    type: 'task_plan_updated',
    runId: 7,
    sessionId: 1,
    steps: [step('1', '分析项目', 'completed'), step('2', '验证', 'in_progress')],
  });
  store.applySideEffects({
    sequence: 3,
    type: 'status',
    run: { id: 7, sessionId: 1, mode: 'code', status: 'completed', prompt: '', output: '', error: null },
  } as never);
  expect(useKernelStore.getState().currentPlan.map((item) => item.status)).toEqual(['completed', 'in_progress']);
});

it('clears the previous run plan when a new run starts in the same session', () => {
  const store = useKernelStore.getState();
  useKernelStore.setState({ selectedSessionId: 1 });
  store.applySideEffects({
    sequence: 2,
    type: 'task_plan_updated',
    runId: 7,
    sessionId: 1,
    steps: [step('1', '旧任务', 'completed')],
  });
  expect(useKernelStore.getState().currentPlan).toHaveLength(1);
  store.applySideEffects({
    sequence: 3,
    type: 'status',
    run: { id: 8, sessionId: 1, mode: 'code', status: 'running', prompt: '', output: '', error: null },
  } as never);
  expect(useKernelStore.getState().currentPlan).toEqual([]);
  expect(useKernelStore.getState().taskPlans[1]).toBeUndefined();
});


it('seals live reasoning when content starts in production dispatch order', () => {
  const store = useKernelStore.getState();
  store.applySideEffects({ type: 'reasoning', runId: 7, token: 'think', sequence: 1 } as never);
  const content = { type: 'content', runId: 7, sessionId: 1, token: 'answer', sequence: 2 } as never;
  store.dispatch({ type: 'event', event: content });
  store.applySideEffects(content);
  const items = useKernelStore.getState().liveTimeline[7];
  expect(items?.[0]).toMatchObject({ kind: 'reasoning', segment: { text: 'think', endedAt: expect.any(Number) } });
  expect(items?.[1]).toMatchObject({ kind: 'content', text: 'answer' });
});

it('bumps extensionsTick on extensions_changed', () => {
  const before = useKernelStore.getState().extensionsTick;
  useKernelStore.getState().applySideEffects({ type: 'extensions_changed', sequence: 99 } as never);
  expect(useKernelStore.getState().extensionsTick).toBe(before + 1);
});

it('marks a subagent cancelled when the finish event says so', () => {
  const trace = { id: 'sa-1', runId: 1, sessionId: 1, agent: 'explore', description: 'd', prompt: 'p',
    status: 'running', summary: '', error: null, content: '', reasoning: '', toolCount: 0,
    startedAt: 1, finishedAt: null, tools: [], timeline: [] } as never;
  useKernelStore.setState({ subagents: { 'sa-1': trace } });
  useKernelStore.getState().applySideEffects({
    type: 'subagent_finished', runId: 1, subagentId: 'sa-1', status: 'cancelled',
    summary: '', error: null, toolCount: 0, inputTokens: null, outputTokens: null, finishedAt: 2,
  } as never);
  expect((useKernelStore.getState().subagents['sa-1'] as { status: string }).status).toBe('cancelled');
});


it('mirrors a subagent approval into the parent timeline and clears it on finish', () => {
  const trace = { id: 'sa-approval', runId: 7, sessionId: 1, agent: 'builder', description: 'd', prompt: 'p',
    status: 'running', summary: '', error: null, content: '', reasoning: '', toolCount: 0,
    startedAt: 1, finishedAt: null, tools: [], timeline: [] } as never;
  useKernelStore.setState({ subagents: { 'sa-approval': trace }, liveTools: {} });
  const detail = JSON.stringify({ kind: 'write', path: 'demo.txt', content: 'x' });
  useKernelStore.getState().applySideEffects({
    type: 'subagent_tool', runId: 7, subagentId: 'sa-approval', tool: 'write_file',
    phase: 'awaiting_approval', detail,
  } as never);
  expect(useKernelStore.getState().liveTools[7]).toHaveLength(1);
  expect(useKernelStore.getState().liveTools[7][0]).toMatchObject({
    tool: 'write_file', subagentId: 'sa-approval', awaitingApproval: true, detail,
  });

  useKernelStore.getState().applySideEffects({
    type: 'subagent_tool', runId: 7, subagentId: 'sa-approval', tool: 'write_file',
    phase: 'finished', detail,
  } as never);
  expect(useKernelStore.getState().liveTools[7][0]).toMatchObject({
    allowed: true, subagentId: 'sa-approval',
  });
  expect(useKernelStore.getState().liveTools[7][0].awaitingApproval).toBeUndefined();

  useKernelStore.getState().applySideEffects({
    type: 'subagent_tool', runId: 7, subagentId: 'sa-approval', tool: 'write_file',
    phase: 'started', detail: 'demo.txt',
  } as never);
  expect(useKernelStore.getState().liveTools[7]).toHaveLength(1);
});

it('loads session branches together with the selected session detail', async () => {
  const store = useKernelStore.getState();
  store.setConnected(true);
  store.selectSession(1);
  await store.refreshDetail(1);
  expect(sessionApiMocks.branches).toHaveBeenCalledWith(1);
  expect(useKernelStore.getState().branches.map((branch) => branch.name)).toEqual(['main']);
});

it('forks from a run, immediately switches to the new branch, and refreshes detail', async () => {
  const branch = { id: 11, sessionId: 1, name: '分支 7', parentBranchId: 10, forkRunId: 7, createdAt: 2, archived: false };
  sessionApiMocks.forkFromRun.mockResolvedValue(branch);
  sessionApiMocks.switchBranch.mockResolvedValue({ id: 1, title: 't', updatedAt: 2, runCount: 0, projectId: 1, archived: false, activeBranchId: 11 });
  const store = useKernelStore.getState();
  store.setConnected(true);
  store.selectSession(1);
  const result = await store.forkFromRun(1, 7);
  expect(result).toEqual(branch);
  expect(sessionApiMocks.forkFromRun).toHaveBeenCalledWith(1, 7);
  expect(sessionApiMocks.switchBranch).toHaveBeenCalledWith(1, 11);
  expect(sessionApiMocks.session).toHaveBeenCalledWith(1);
});

it('switches branches through the backend and refreshes the visible lineage', async () => {
  sessionApiMocks.switchBranch.mockResolvedValue({ id: 1, title: 't', updatedAt: 2, runCount: 0, projectId: 1, archived: false, activeBranchId: 10 });
  const store = useKernelStore.getState();
  store.setConnected(true);
  store.selectSession(1);
  sessionApiMocks.session.mockClear();
  await store.switchBranch(1, 10);
  expect(sessionApiMocks.switchBranch).toHaveBeenCalledWith(1, 10);
  expect(sessionApiMocks.session).toHaveBeenCalledWith(1);
});

it('sets a dismissible branch notice when the agent-driven fork completes', () => {
  const store = useKernelStore.getState();
  store.applySideEffects({
    sequence: 9,
    type: 'branch_forked',
    sessionId: 1,
    branchId: 12,
    branchName: '重构方案对比… · #7',
    forkRunId: 7,
    reason: '并行探索替代方案',
  });
  const notice = useKernelStore.getState().branchNotice;
  expect(notice).toMatchObject({ sessionId: 1, branchId: 12, branchName: '重构方案对比… · #7', forkRunId: 7 });
  useKernelStore.getState().dismissBranchNotice();
  expect(useKernelStore.getState().branchNotice).toBeNull();
});
