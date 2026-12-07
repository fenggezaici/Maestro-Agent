/// Shared IPC DTOs — the wire contract with the Rust backend.
/// camelCase on the wire; these types are the single source of truth.

export interface ChatMessage { role: 'user' | 'assistant'; content: string; images?: string[] }

export type Mode = 'plan' | 'code' | 'confirm' | 'auto';
export interface RunMetrics {
  runId: number; sessionId: number; provider: string; model: string;
  inputTokens: number | null; outputTokens: number | null;
  cacheHitTokens?: number | null; elapsedMs: number; firstTokenMs: number | null;
  cacheWriteTokens?: number | null; reasoningTokens?: number | null;
  attempts?: number; lastInputTokens?: number | null; lastOutputTokens?: number | null; lastElapsedMs?: number;
  lastFirstTokenMs?: number | null;
  /** DSH sessionStats 口径：记录了首 delta 的完成请求数（TTFT 平均的分母）。 */
  ttftSteps?: number;
  /** Σ decode 窗口（首 delta → 流结束），只计「首 token 与 output usage 同有」的请求。 */
  decodeMs?: number;
  /** 与 decodeMs 成对的 output tokens；tok/s = ΣdecodeTokens / ΣdecodeMs。 */
  decodeTokens?: number;
  /** Σ 工具墙钟（Started → 终态配对），不含 ask_user 等待与 spawn_subagent。 */
  toolMs?: number;
  /** 在途请求的 surface 文本估算 tokens（DSH surfaceTokens 口径，仅 live 快照携带，永不持久化）。 */
  liveSurfaceTokens?: number | null;
}
export type RunStatus = 'running' | 'completed' | 'cancelled' | 'failed';

export interface RunView {
  id: number;
  sessionId: number;
  prompt: string;
  mode: Mode | 'execute';
  status: RunStatus;
  output: string;
  error: string | null;
  /** Unix seconds; absent in older fixtures/mocks. */
  createdAt?: number;
  branchId?: number | null;
  parentRunId?: number | null;
}

export interface Snapshot {
  ready: boolean;
  mode: Mode;
  /** 并行 run 注册表快照（按 run_id 升序）——多 run 重构的事实源。 */
  activeRuns: RunView[];
  /** 兼容桥：activeRuns[0] ?? null；新代码一律用 activeRuns。 */
  activeRun: RunView | null;
  lastRun: RunView | null;
  sequence: number;
}

export interface SessionView {
  id: number;
  title: string;
  updatedAt: number;
  runCount: number;
  projectId: number;
  archived: boolean;
  activeBranchId?: number | null;
}

export interface SessionBranch {
  id: number;
  sessionId: number;
  name: string;
  parentBranchId: number | null;
  forkRunId: number | null;
  createdAt: number;
  archived: boolean;
  /** 切离后由 LLM 生成的路径摘要；未生成时缺省。 */
  summary?: string | null;
  /** 摘要覆盖到的最后一个该分支自有 run。 */
  summaryThroughRunId?: number | null;
}

export interface ProjectView {
  id: number;
  name: string;
  path: string | null;
  archived: boolean;
  createdAt: number;
}

export type PlanStatus = 'pending' | 'approved' | 'rejected' | 'invalidated';
export type PlanDecision = 'approve' | 'reject' | 'revise';
export interface PlanHandoff { kind: 'implement' | 'revise'; planId: number }
export interface ProposedDiff { path: string; before: string; after: string }
export interface PlanDraft { title: string; summary: string; steps: string[]; diffs: ProposedDiff[] }
export interface PlanCard {
  id: number;
  sessionId: number;
  runId: number;
  status: PlanStatus;
  draft: PlanDraft;
}
export interface ToolCallView { runId: number; tool: string; detail: string; allowed: boolean; blocked?: boolean; pending?: boolean; awaitingApproval?: boolean; target?: string; subagentId?: string }

export interface QuestionOption { label: string; description?: string | null }
export interface UserQuestion {
  id: string;
  header?: string | null;
  question: string;
  multiSelect?: boolean;
  options: QuestionOption[];
}
export interface QuestionAnswer { questionId: string; selected: string[]; custom?: string | null }

/// `allow_batch`/`deny_batch` 对同一模型回合的后续挂起调用一次性生效；
/// `allow_session` 本会话全部放行（内存态，可在授权规则面板撤销）。
export type ApprovalDecision =
  | 'allow_once'
  | 'allow_always'
  | 'deny'
  | 'allow_batch'
  | 'deny_batch'
  | 'allow_session';
export type CommandScope = 'prefix' | 'exact';

export type SubagentStatus = 'running' | 'completed' | 'failed' | 'cancelled';
export interface SubagentView {
  id: string;
  runId: number;
  sessionId: number;
  agent: string;
  description: string;
  prompt: string;
  model?: string | null;
  status: SubagentStatus;
  summary: string;
  error?: string | null;
  content: string;
  reasoning: string;
  toolCount: number;
  inputTokens?: number | null;
  outputTokens?: number | null;
  reasoningTokens?: number | null;
  firstTokenMs?: number | null;
  elapsedMs?: number | null;
  /** Σ 每次 LLM 调用的 decode 窗口（首 delta → 末 delta），仅计入上报 output usage 的调用。 */
  decodeMs?: number;
  /** 与 decodeMs 成对的 output tokens；tok/s = decodeTokens / decodeMs。 */
  decodeTokens?: number;
  lastInputTokens?: number | null;
  startedAt: number;
  finishedAt?: number | null;
  tools: ToolCallView[];
  /** Live-only interleaved reasoning/tool/content timeline. */
  timeline?: import('../lib/conversation').TimelineItem[];
}

/// Live task-tracker steps published by `update_plan`; per-session UI state.
export type PlanStepStatus = 'pending' | 'in_progress' | 'completed';
export interface PlanStep { id: string; description: string; status: PlanStepStatus }

/// Payload carried in an `awaiting_approval` tool_call detail: the kernel's
/// bounded preview of what would run. `write` diffs render in the code
/// panel; `command` renders as a terminal card; `args` is the generic fallback.
export type ApprovalPreview =
  | { kind: 'write'; path: string; exists: boolean; old: string; new: string }
  | { kind: 'command'; command: string }
  | { kind: 'args'; arguments: string };
/// Session-scoped "always allow" rule derived from an approval decision.
/// `prefix` rules exist only for `run_command`; both are shown so they can be
/// reviewed and revoked instead of silently widening.
export interface ApprovalRuleView { tool: string; pattern: string; prefix: boolean }
/// 权限规则 v2 文件层（全局/项目 permissions.json）：静态策略，最高优先级。
export interface PermissionRuleView { action: string; resource: string; effect: 'allow' | 'ask' | 'deny'; source: 'global' | 'project' }
export interface PermissionFileStatus { path: string; exists: boolean; ruleCount: number; error: string | null; skippedUntrusted: boolean }

/// Hook 生命周期配置（Claude Code 兼容）：事件 → hook 数组；编辑器按文件投影编辑。
export interface HookDef { matcher?: string; command: string; timeout?: number; disabled?: boolean }
export interface HooksFile { hooks: Record<string, HookDef[]> }
export interface HooksFileStatus { path: string; exists: boolean; hookCount: number; error: string | null; skippedUntrusted: boolean }
export interface HooksScopeView { status: HooksFileStatus; content: string }
export interface HooksConfigView { global: HooksScopeView; project: HooksScopeView | null; projectTrusted: boolean }
export interface HookRunReport { command: string; code: number; stdout: string; stderr: string; timedOut: boolean; durationMs: number; source: string }
export interface HookAuditView { id: number; runId: number; detail: string; createdAt: number }
export const HOOK_EVENTS = ['PreToolUse', 'PostToolUse', 'UserPromptSubmit', 'SessionStart', 'Stop'] as const;
export type HookEventName = (typeof HOOK_EVENTS)[number];

/// 自动任务：与 Rust domain/automation.rs 线格式一致（Schedule 内标签 kind/snake_case）。
export type Schedule =
  | { kind: 'once'; at: number }
  | { kind: 'interval'; minutes: number }
  | { kind: 'daily'; hour: number; minute: number }
  | { kind: 'weekdays'; hour: number; minute: number }
  | { kind: 'weekly'; weekday: number; hour: number; minute: number }
  | { kind: 'monthly'; day: number; hour: number; minute: number }
  | { kind: 'cron'; expr: string };
export type AutomationStatus = 'active' | 'paused' | 'completed' | 'failure';
export type AutomationRunStatus = 'running' | 'succeeded' | 'failed' | 'stopped' | 'skipped';
export interface AutomationModelConfig {
  provider: string; credentialProvider?: string | null; baseUrl: string; model: string;
  reasoningEffort?: string | null; visionCapable: boolean; memoryEnabled: boolean;
}
export interface Automation {
  id: number; title: string; prompt: string; projectId: number | null;
  schedule: Schedule; mode: Mode; model: AutomationModelConfig;
  endDate: number | null; maxRuns: number | null;
  status: AutomationStatus; consecutiveStartFailures: number;
  nextRunAt: number | null; runCount: number; lastRunAt: number | null;
  createdAt: number; updatedAt: number;
}
export interface AutomationRun {
  id: number; automationId: number; runId: number | null; sessionId: number | null;
  triggerKind: 'scheduled' | 'manual'; status: AutomationRunStatus;
  error: string | null; triggeredAt: number; finishedAt: number | null;
}
export interface AutomationInput {
  title: string; prompt: string; projectId: number | null; schedule: Schedule;
  mode: Mode; model: AutomationModelConfig; endDate: number | null; maxRuns: number | null;
}
export interface ContextCompaction {  operationId: string; sessionId: number; throughRunId: number; summary: string;
  trigger: 'auto' | 'manual'; status: 'running' | 'completed' | 'failed' | 'interrupted';
  preTokens: number; postTokens?: number | null; createdAt: number;
}
export interface RunMessage {
  runId: number; sessionId: number; seq: number; role: string; content: string;
  toolCalls?: unknown; toolCallId?: string | null; name?: string | null;
}
/// Persisted reasoning bursts per run id (replay after a restart).
export interface PersistedReasoning { text: string; startedAt: number; endedAt?: number | null }
/// Ordered timeline part persisted per run (ZCode-style message parts).
export interface PersistedPart { kind: 'reasoning' | 'tool' | 'content'; text?: string; index?: number; startedAt: number; endedAt?: number | null }
export interface SessionDetail { session: SessionView; runs: RunView[]; plans: PlanCard[]; metrics?: RunMetrics[]; tools?: ToolCallView[]; compactions?: ContextCompaction[]; runMessages?: RunMessage[]; reasoning?: Record<number, PersistedReasoning[]>; parts?: Record<number, PersistedPart[]>; runImages?: Record<number, string[]> }

/// Trust prompt payload — workspace carries project `.maestro/` assets that
/// stay inert until the user grants trust.
export interface WorkspaceTrustStatus { path: string; assets: string[] }

/// 架构沙盘执行轨迹中的单步：画布按 nodeId 高亮节点状态。
export interface ArchitectureTraceStep {
  nodeId: string;
  status: 'matched' | 'passed' | 'failed' | 'optional' | 'blocked' | 'pending' | 'reminded';
}

/// 最近一次命中 Trigger 的工具调用求值轨迹（`architecture_trace` 事件的载荷形状）。
export interface ArchitectureTrace {
  runId: number;
  sessionId: number;
  tool: string;
  target: string;
  blocked: boolean;
  message: string | null;
  steps: ArchitectureTraceStep[];
}

/// Single `kernel-event` channel contract. Streamed text arrives already
/// classified as `content` (answer) or `reasoning` (thinking); tool execution
/// is reported as structured `tool_call` lifecycle events.
export type KernelEvent = { sequence: number } & (
  | { type: 'architecture_trace'; runId: number; sessionId: number; tool: string; target: string; blocked: boolean; message?: string | null; steps: ArchitectureTraceStep[] }
  | { type: 'ready' }
  | { type: 'metrics'; metrics: RunMetrics }
  | { type: 'backend_error'; message: string }
  | { type: 'client_error'; message: string }
  | { type: 'mode_changed'; mode: Mode }
  | { type: 'status'; run: RunView }
  | { type: 'content'; runId: number; sessionId: number; token: string }
  | { type: 'plan_updated'; plan: PlanCard }
  | { type: 'task_plan_updated'; runId: number; sessionId: number; steps: PlanStep[] }
  | { type: 'sessions_changed' }
  | { type: 'branch_forked'; sessionId: number; branchId: number; branchName: string; forkRunId: number; reason: string }
  | { type: 'workspace_changed' }
  | { type: 'workspace_trust_required'; path: string; assets: string[] }
  | { type: 'workspace_trusted'; path: string }
  | { type: 'extensions_changed' }
  | { type: 'change_narrative_ready'; runId: number }
  | { type: 'connectors_changed' }
  | { type: 'connector_resource_updated'; connectorId: number; resourceType: string; resourceKey: string; syncedAt: number }
  | { type: 'tool_call'; runId: number; tool: string; phase: 'started' | 'awaiting_approval' | 'finished' | 'failed' | 'blocked'; detail: string; subagentId?: string }
  | { type: 'subagent_started'; runId: number; subagent: SubagentView }
  | { type: 'subagent_tool'; runId: number; subagentId: string; tool: string; phase: 'started' | 'awaiting_approval' | 'finished' | 'failed' | 'blocked'; detail: string }
  | { type: 'subagent_token'; runId: number; subagentId: string; kind: 'content' | 'reasoning'; token: string }
  | { type: 'subagent_finished'; runId: number; subagentId: string; status: SubagentStatus; summary: string; error: string | null; toolCount: number; inputTokens: number | null; outputTokens: number | null; reasoningTokens?: number | null; firstTokenMs?: number | null; elapsedMs?: number | null; decodeMs?: number; decodeTokens?: number; lastInputTokens?: number | null; finishedAt: number }
  | { type: 'user_question'; runId: number; requestId: string; questions: UserQuestion[] }
  | { type: 'context_compaction'; compaction: ContextCompaction }
  | { type: 'reasoning'; runId: number; token: string }
  | { type: 'steering'; runId: number; sessionId: number; text: string }
);
