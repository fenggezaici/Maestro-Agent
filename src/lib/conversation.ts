/// Pure kernel-state helpers: snapshot reducer, event folding, conversation
/// assembly. No React, no IPC — unit-testable in isolation.
import type {
  ApprovalPreview, ChatMessage, KernelEvent, RunView, SessionDetail, Snapshot, ToolCallView,
} from '../api/types';

export const initialSnapshot: Snapshot = {
  ready: false, mode: 'plan', activeRuns: [], activeRun: null, lastRun: null, sequence: 0,
};

/// activeRuns 数组与 activeRun 兼容桥的一致维护：桥永远指向数组首元素。
function withRuns(state: Snapshot, activeRuns: RunView[]): Snapshot {
  return { ...state, activeRuns, activeRun: activeRuns[0] ?? null };
}

export type KernelAction =
  | { type: 'snapshot'; snapshot: Snapshot }
  | { type: 'event'; event: KernelEvent };

export function kernelReducer(state: Snapshot, action: KernelAction): Snapshot {
  if (action.type === 'snapshot') {
    // Listener-first initialization can receive events while the query is in flight.
    return action.snapshot.sequence < state.sequence
      ? { ...state, ready: action.snapshot.ready }
      : action.snapshot;
  }
  const event = action.event;
  if (event.type === 'client_error') return state;
  if (event.sequence <= state.sequence) return state;
  const next = { ...state, sequence: event.sequence };
  switch (event.type) {
    case 'ready': return { ...next, ready: true };
    case 'backend_error': return { ...next, ready: false };
    case 'mode_changed': return { ...next, mode: event.mode };
    case 'status':
      if (event.run.status === 'running') {
        // 并行注册表 upsert：同 id 覆盖（重启/状态刷新），否则按 id 序插入。
        const existing = state.activeRuns.findIndex((run) => run.id === event.run.id);
        const runs = existing >= 0
          ? state.activeRuns.map((run) => (run.id === event.run.id ? event.run : run))
          : [...state.activeRuns, event.run].sort((a, b) => a.id - b.id);
        return withRuns(next, runs);
      }
      return {
        ...withRuns(next, state.activeRuns.filter((run) => run.id !== event.run.id)),
        lastRun: event.run,
      };
    case 'content': {
      const target = state.activeRuns.find((run) => run.id === event.runId);
      if (!target || event.sessionId !== target.sessionId) return next;
      return withRuns(
        next,
        state.activeRuns.map((run) => (run.id === event.runId ? { ...run, output: run.output + event.token } : run)),
      );
    }
    case 'plan_updated':
    case 'task_plan_updated':
    case 'sessions_changed':
    case 'workspace_changed':
    case 'workspace_trust_required':
    case 'workspace_trusted':
    case 'extensions_changed':
    case 'change_narrative_ready':
    case 'connectors_changed':
    case 'connector_resource_updated':
    case 'tool_call': return next;
    case 'subagent_started':
    case 'subagent_tool':
    case 'subagent_token':
    case 'subagent_finished':
    case 'context_compaction':
    case 'user_question':
    case 'reasoning': return next;
    case 'steering': return next;
    case 'branch_forked': return next;
    case 'metrics': return next;
    case 'architecture_trace': return next;
  }
}

export function reconcileSnapshot(snapshot: Snapshot, buffered: readonly KernelEvent[]): Snapshot {
  return [...buffered].sort((left, right) => left.sequence - right.sequence)
    .reduce((state, event) => kernelReducer(state, { type: 'event', event }), snapshot);
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/// Relative time for the turn preview card (createdAt is unix seconds).
export function relativeTime(createdAt: number | undefined, now = Date.now()): string {
  if (!createdAt) return '刚刚';
  const seconds = Math.max(0, Math.floor(now / 1000) - createdAt);
  if (seconds < 60) return '刚刚';
  if (seconds < 3600) return `${Math.floor(seconds / 60)} 分钟前`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} 小时前`;
  return `${Math.floor(seconds / 86400)} 天前`;
}

/// Fold one `tool_call` lifecycle event into the per-run tool list: `started`
/// appends a pending row, later phases update it in place. Returns the touched
/// row index so the reasoning timeline can keep the same ordering.
export function applyToolEventIndexed(
  current: Record<number, ToolCallView[]>,
  event: Extract<KernelEvent, { type: 'tool_call' }>,
): { next: Record<number, ToolCallView[]>; index: number } {
  const list = [...(current[event.runId] ?? [])];
  // 逐完成发射后 finish 乱序到达：spawn 事件携带 subagentId 必须精确归行，
  // 否则先完成的子智能体结果会贴到「同名第一个 pending」的错误行上。
  const pendingIndex = event.subagentId
    ? list.findIndex((call) => call.subagentId === event.subagentId && call.tool === event.tool && call.pending)
    : list.findIndex((call) => call.tool === event.tool && call.pending);
  const prev = pendingIndex >= 0 ? list[pendingIndex] : undefined;
  const entry: ToolCallView = {
    runId: event.runId,
    tool: event.tool,
    detail: event.detail,
    allowed: event.phase !== 'blocked' && event.phase !== 'failed',
    pending: event.phase === 'started' || event.phase === 'awaiting_approval' || undefined,
    awaitingApproval: event.phase === 'awaiting_approval' || undefined,
    // `started` carries the extracted target; later phases keep it while
    // `detail` rotates to preview JSON, result text, or the failure reason.
    target: event.phase === 'started' ? event.detail : prev?.target,
    subagentId: event.subagentId ?? prev?.subagentId,
  };
  const index = event.phase === 'started' || pendingIndex < 0 ? list.length : pendingIndex;
  if (index === list.length) list.push(entry);
  else list[index] = entry;
  return { next: { ...current, [event.runId]: list }, index };
}

export function applyToolEvent(
  current: Record<number, ToolCallView[]>,
  event: Extract<KernelEvent, { type: 'tool_call' }>,
): Record<number, ToolCallView[]> {
  return applyToolEventIndexed(current, event).next;
}

/// One reasoning burst between tool calls / the final answer.
export interface ReasoningSegment { text: string; startedAt: number; endedAt?: number }

/// Ordered live timeline: reasoning bursts and tool rows exactly as they
/// happened. Tool items point at the row index in `liveTools`.
export type TimelineItem =
  | { kind: 'reasoning'; segment: ReasoningSegment }
  | { kind: 'tool'; index: number }
  | { kind: 'content'; text: string }
  | { kind: 'steering'; text: string };

export function appendContent(items: TimelineItem[] | undefined, token: string, now: number): TimelineItem[] {
  // 正文开始是 reasoning 的硬边界；必须原子封口，不能依赖调用方之后再补。
  const list = [...(closeReasoning(items, now) ?? [])];
  const last = list[list.length - 1];
  if (last?.kind === 'content') list[list.length - 1] = { kind: 'content', text: last.text + token };
  else list.push({ kind: 'content', text: token });
  return list;
}

/// 运行中插话入时间线：渲染为用户气泡（「插话」徽标）穿插在工具/正文之间。
export function appendSteering(items: TimelineItem[] | undefined, text: string, now: number): TimelineItem[] {
  // 插话切分工作段；前一段正在进行的 reasoning 到此处结束。
  return [...(closeReasoning(items, now) ?? []), { kind: 'steering', text }];
}

export function appendReasoning(items: TimelineItem[] | undefined, token: string, now: number): TimelineItem[] {
  const list = [...(items ?? [])];
  const last = list[list.length - 1];
  if (last?.kind === 'reasoning' && last.segment.endedAt === undefined) {
    list[list.length - 1] = { kind: 'reasoning', segment: { ...last.segment, text: last.segment.text + token } };
  } else {
    list.push({ kind: 'reasoning', segment: { text: token, startedAt: now } });
  }
  return list;
}

/// Seal the open reasoning burst; returns the same reference when nothing is open.
export function closeReasoning(items: TimelineItem[] | undefined, now: number): TimelineItem[] | undefined {
  const last = items?.[items.length - 1];
  if (!items || last?.kind !== 'reasoning' || last.segment.endedAt !== undefined) return items;
  const list = [...items];
  list[list.length - 1] = { kind: 'reasoning', segment: { ...last.segment, endedAt: now } };
  return list;
}

/// Seal the open reasoning burst and append the tool row once.
export function appendTool(items: TimelineItem[] | undefined, index: number, now: number): TimelineItem[] {
  const sealed = closeReasoning(items, now);
  const list = [...(sealed ?? [])];
  if (!list.some((item) => item.kind === 'tool' && item.index === index)) {
    list.push({ kind: 'tool', index });
  }
  return list;
}

/// Decode the kernel's approval-preview JSON carried in an `awaiting_approval`
/// detail. Anything malformed falls back to the generic args shape so the UI
/// still shows what was asked.
export function parseApprovalPreview(detail: string): ApprovalPreview | null {
  try {
    const value: unknown = JSON.parse(detail);
    if (!value || typeof value !== 'object') return null;
    const preview = value as Record<string, unknown>;
    if (preview.kind === 'write') {
      return {
        kind: 'write',
        path: typeof preview.path === 'string' ? preview.path : '',
        exists: preview.exists === true,
        old: typeof preview.old === 'string' ? preview.old : '',
        new: typeof preview.new === 'string' ? preview.new : '',
      };
    }
    if (preview.kind === 'command') {
      return { kind: 'command', command: typeof preview.command === 'string' ? preview.command : '' };
    }
    if (preview.kind === 'args') {
      return { kind: 'args', arguments: typeof preview.arguments === 'string' ? preview.arguments : detail };
    }
    return { kind: 'args', arguments: detail };
  } catch {
    return null;
  }
}

export interface PendingApprovalView {
  runId: number;
  tool: string;
  preview: ApprovalPreview | null;
  count: number;
}

/// One entry in the Review Hub file list — pending write, applied write, or
/// plan proposal, all reduced to a before/after diff of one path.
export interface ReviewFile {
  path: string;
  before: string;
  after: string;
  status: 'pending' | 'applied' | 'proposal';
  runId?: number;
  exists?: boolean;
  tool?: string;
  /// Full-content counts from the kernel (before/after may be truncated).
  added?: number;
  removed?: number;
  /// Cumulative net diff for the run (first before → latest after); matches the
  /// summary card's merged counts, present even when before/after are truncated.
  netAdded?: number;
  netRemoved?: number;
}

function writeResult(detail: string): { path: string; before: string; after: string; added?: number; removed?: number; netAdded?: number; netRemoved?: number } | null {
  try {
    const value = JSON.parse(detail) as { kind?: string; path?: string; before?: string; after?: string; added?: number; removed?: number; net_added?: number; net_removed?: number };
    return value.kind === 'write_result' && typeof value.before === 'string' && typeof value.after === 'string'
      ? { path: value.path ?? '', before: value.before, after: value.after, added: value.added, removed: value.removed, netAdded: value.net_added, netRemoved: value.net_removed }
      : null;
  } catch {
    return null;
  }
}

/// Fold subagent trace tool rows into the per-run overlay input. Child tool
/// events travel the `subagent_tool` channel and only mirror into `liveTools`
/// while suspended on approval, so a directly-executed child write never
/// reaches the review panel otherwise — the change list would sit on stale
/// plan proposals until the terminal DB refresh. Child rows go first: within
/// one run the parent's own writes usually follow up on what children wrote,
/// and the overlay chains same-file before/after in array order.
export function foldSubagentTools(
  liveTools: Record<number, ToolCallView[]> | undefined,
  subagents: Record<string, { tools?: ToolCallView[] }> | undefined,
): Record<number, ToolCallView[]> | undefined {
  const childRows: Record<number, ToolCallView[]> = {};
  for (const trace of Object.values(subagents ?? {})) {
    for (const call of trace.tools ?? []) {
      (childRows[call.runId] ??= []).push(call);
    }
  }
  const runIds = Object.keys(childRows);
  if (!runIds.length) return liveTools;
  const merged: Record<number, ToolCallView[]> = { ...liveTools };
  for (const key of runIds) {
    const runId = Number(key);
    merged[runId] = [...childRows[runId], ...(liveTools?.[runId] ?? [])];
  }
  return merged;
}

/// Flatten the diff-shaped things in the caller-selected change scope into one
/// ordered list. Precedence is explicit: pending write > applied write > latest
/// valid plan proposal. The caller decides whether applied rows mean the latest
/// turn or session-cumulative database facts; live tool events only overlay the
/// run ids supplied for that same scope while the terminal DB refresh is pending.
export function reviewFiles(input: {
  liveTools: Record<number, ToolCallView[]> | undefined;
  pending: PendingApprovalView | null;
  plans: { id: number; status?: string; draft: { diffs: { path: string; before: string; after: string }[] } }[];
  appliedChanges?: { path: string; before: string; after: string; added?: number; removed?: number }[];
  liveOverlayRunIds?: readonly number[];
  revertedRunIds?: readonly number[];
}): ReviewFile[] {
  const files: ReviewFile[] = [];
  const indexByPath = new Map<string, number>();
  // Merge key only: Windows model output mixes `ui\widgets\x` with
  // `ui/widgets/x` (and the occasional `./` prefix) across plan diffs and
  // write paths — the same file must never split into separate rows.
  const mergeKey = (path: string) => path.replace(/\\/g, '/').replace(/^\.\//, '');
  const upsert = (file: ReviewFile, overwrite: boolean) => {
    if (!file.path) return;
    const key = mergeKey(file.path);
    const existing = indexByPath.get(key);
    if (existing === undefined) {
      indexByPath.set(key, files.length);
      files.push(file);
    } else if (overwrite) {
      files[existing] = file;
    }
  };

  // Only the newest still-actionable plan is a proposal source. Rejected and
  // invalidated drafts are historical UI state, not pending work.
  const proposalPlan = input.plans
    .filter((plan) => plan.status === undefined || plan.status === 'pending' || plan.status === 'approved')
    .reduce<(typeof input.plans)[number] | null>((latest, plan) => latest === null || plan.id > latest.id ? plan : latest, null);
  for (const diff of proposalPlan?.draft.diffs ?? []) {
    upsert({ path: diff.path, before: diff.before, after: diff.after, status: 'proposal', tool: 'plan' }, false);
  }

  for (const row of input.appliedChanges ?? []) {
    upsert({
      path: row.path,
      before: row.before,
      after: row.after,
      status: 'applied',
      tool: 'write_file',
      added: row.added,
      removed: row.removed,
      netAdded: row.added,
      netRemoved: row.removed,
    }, true);
  }

  const sessionRuns = new Set(input.liveOverlayRunIds ?? []);
  const revertedRuns = new Set(input.revertedRunIds ?? []);
  for (const runId of sessionRuns) {
    if (revertedRuns.has(runId)) continue;
    for (const call of input.liveTools?.[runId] ?? []) {
      if (!call.allowed || call.pending || call.awaitingApproval) continue;
      const result = writeResult(call.detail);
      if (!result) continue;
      const existing = indexByPath.get(mergeKey(result.path));
      const previous = existing === undefined ? undefined : files[existing];
      upsert({
        path: result.path,
        before: previous?.status === 'applied' ? previous.before : result.before,
        after: result.after,
        status: 'applied',
        runId: call.runId,
        tool: call.tool,
        netAdded: result.netAdded,
        netRemoved: result.netRemoved,
      }, true);
    }
  }

  if (input.pending?.preview?.kind === 'write') {
    const preview = input.pending.preview;
    upsert({ path: preview.path, before: preview.old, after: preview.new, status: 'pending', runId: input.pending.runId, exists: preview.exists, tool: input.pending.tool }, true);
  }
  return files;
}

/// The one call currently suspended on a user decision, if any — the agent
/// loop is serial so at most one `awaitingApproval` row exists across runs.
export type AgentStatus = 'approval' | 'tool' | 'thinking' | 'working';

/// Devin-style bottom status pill: the first matching live state wins —
/// stopping > waiting for approval > tool executing > reasoning > working.
export function agentStatus(input: { running: boolean; liveCalls?: ToolCallView[]; reasoning?: string; hasApproval?: boolean }): AgentStatus | null {
  if (!input.running) return null;
  if (input.hasApproval) return 'approval';
  if (input.liveCalls?.some((call) => call.pending)) return 'tool';
  if (input.reasoning) return 'thinking';
  return 'working';
}

export function pendingApproval(liveTools: Record<number, ToolCallView[]> | undefined): PendingApprovalView | null {
  for (const calls of Object.values(liveTools ?? {})) {
    const call = calls.find((item) => item.awaitingApproval);
    if (call) return { runId: call.runId, tool: call.tool, preview: parseApprovalPreview(call.detail), count: calls.filter((item) => item.awaitingApproval).length };
  }
  return null;
}

export function conversationRuns(detail: SessionDetail | null, sessionId: number | null, snapshot: Snapshot): RunView[] {
  const runs = new Map((detail?.session.id === sessionId ? detail.runs : []).map((run) => [run.id, run]));
  // 并行语义：同会话的全部活动 run 都参与实时叠加，而非仅首个。
  for (const run of [snapshot.lastRun, ...snapshot.activeRuns]) {
    if (run?.sessionId === sessionId) runs.set(run.id, run);
  }
  return [...runs.values()].sort((left, right) => left.id - right.id);
}

/// The change-summary card must only reflect a run that belongs to the
/// selected session: snapshot.activeRun/lastRun are global (cross-session),
/// so they are valid candidates only when scoped to this session. A fresh
/// session or another project's session yields null — no card.
export function pickSummaryRun(input: {
  activeRun: RunView | null;
  lastRun: RunView | null;
  runs: RunView[];
  sessionId: number | null;
}): RunView | null {
  const { activeRun, lastRun, runs, sessionId } = input;
  const scoped = (run: RunView | null) => (run?.sessionId === sessionId ? run : null);
  return scoped(activeRun) ?? scoped(lastRun) ?? runs.at(-1) ?? null;
}

export function chatMessages(runs: RunView[], sessionId: number, prompt: string, images?: string[]): ChatMessage[] {
  let budget = 131072;
  const included: RunView[] = [];
  for (const run of runs.filter((run) => run.sessionId === sessionId && run.status === 'completed' && run.output).slice(-32).reverse()) {
    const size = new TextEncoder().encode(run.prompt + run.output).length;
    if (size > budget) break;
    budget -= size;
    included.push(run);
  }
  return [...included.reverse().flatMap((run): ChatMessage[] => [{ role: 'user', content: run.prompt }, { role: 'assistant', content: run.output }]), { role: 'user', content: prompt.trim(), ...(images?.length ? { images } : {}) }];
}
