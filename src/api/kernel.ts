/// Kernel channel API: snapshot, run lifecycle, mode, and the single
/// `kernel-event` subscription. All `invoke`/`listen` calls for the kernel
/// live here — nothing else may touch Tauri IPC for these.
import { invoke } from '@tauri-apps/api/core';
import type { ApprovalDecision, ApprovalRuleView, Automation, AutomationInput, AutomationRun, CommandScope, HookAuditView, HookRunReport, HooksConfigView, PermissionFileStatus, PermissionRuleView, QuestionAnswer } from './types';
import { listen } from '@tauri-apps/api/event';
import { providerModel } from '../providerModels';
import { resolveCapability } from '../modelCatalog';
import { wireProvider } from '../customProviders';
import type { LlmSettings } from '../settings';
import { readUiPreferences } from '../uiPreferences';
import type { ChatMessage, KernelEvent, Mode, PlanHandoff, RunView, Snapshot } from './types';

export const kernelApi = {
  snapshot: () => invoke<Snapshot>('get_snapshot'),
  history: () => invoke<RunView[]>('list_runs'),
  setMode: (mode: Mode) => invoke<void>('set_mode', { mode }),
  start: (sessionId: number, messages: ChatMessage[], settings: LlmSettings, planHandoff?: PlanHandoff) => invoke<number>('stream_chat', {
    session_id: sessionId, messages, base_url: settings.baseUrl, model: settings.model,
    ...(planHandoff ? { plan_handoff: planHandoff } : {}),
    ...(settings.provider ? { provider: wireProvider(settings.provider) } : {}),
    ...(settings.provider ? { credential_provider: settings.provider } : {}),
    ...(settings.reasoning ? { reasoning_effort: settings.reasoning } : {}),
    ...(providerModel(settings.provider ?? 'openai', settings.model)?.output ? { max_output: providerModel(settings.provider ?? 'openai', settings.model)!.output } : {}),
    ...(providerModel(settings.provider ?? 'openai', settings.model)?.context ? { context_window: providerModel(settings.provider ?? 'openai', settings.model)!.context } : {}),
    // 视觉门控进后端：read_file 读图据此决定注入图像块还是降级元数据文本。
    vision_capable: resolveCapability(settings.model, settings.provider ?? 'openai').vision,
    // 设置页「工作区记忆」开关随 run 下发；kernelApi 只在 live 边界被调用，直接读 live 偏好。
    memory_enabled: readUiPreferences('live').memoryEnabled,
  }),
  cancel: (runId: number) => invoke<void>('cancel_agent', { runId }),
  steer: (runId: number, text: string) => invoke<void>('steer_run', { runId, text }),
  resolveApproval: (runId: number, decision: ApprovalDecision, commandScope?: CommandScope, feedback?: string) =>
    invoke<void>('resolve_tool_approval', { runId, decision, commandScope: commandScope ?? null, feedback: feedback ?? null }),
  listApprovalRules: (runId: number) => invoke<ApprovalRuleView[]>('list_approval_rules', { runId }),
  revokeApprovalRule: (runId: number, rule: ApprovalRuleView) =>
    invoke<boolean>('revoke_approval_rule', { runId, tool: rule.tool, pattern: rule.pattern, prefix: rule.prefix }),
  /// 权限规则 v2：分层文件规则（全局/项目）与装载状态——只读视图；编辑经
  /// read/writePermissionFile，后端校验失败不落盘。
  listPermissionRules: () => invoke<PermissionRuleView[]>('list_permission_rules'),
  permissionFileStatus: () => invoke<PermissionFileStatus[]>('permission_file_status'),
  readPermissionFile: (scope: 'global' | 'project') => invoke<string>('read_permission_file', { scope }),
  writePermissionFile: (scope: 'global' | 'project', content: string) => invoke<void>('write_permission_file', { scope, content }),
  /// Hook 生命周期：配置读写/合成试跑/触发审计。
  listHooks: () => invoke<HooksConfigView>('list_hooks'),
  saveHooks: (scope: 'global' | 'project', content: string) => invoke<void>('save_hooks', { scope, content }),
  testHook: (command: string, stdinJson: string, timeoutSecs?: number) =>
    invoke<HookRunReport>('test_hook', { command, stdinJson, timeoutSecs }),
  listHookAudit: () => invoke<HookAuditView[]>('list_hook_audit'),
  /// 自动任务：CRUD/暂停/手动触发/历史。
  listAutomations: () => invoke<Automation[]>('list_automations'),
  createAutomation: (input: AutomationInput) => invoke<Automation>('create_automation', { input }),
  updateAutomation: (id: number, input: AutomationInput) => invoke<Automation>('update_automation', { id, input }),
  deleteAutomation: (id: number) => invoke<void>('delete_automation', { id }),
  setAutomationPaused: (id: number, paused: boolean) => invoke<Automation>('set_automation_paused', { id, paused }),
  restartAutomation: (id: number) => invoke<Automation>('restart_automation', { id }),
  runAutomationNow: (id: number) => invoke<void>('run_automation_now', { id }),
  automationHistory: (id: number) => invoke<AutomationRun[]>('automation_history', { id }),
  deleteAutomationRunRecord: (recordId: number) => invoke<void>('delete_automation_run_record', { recordId }),
  abort: (runId: number) => invoke<void>('abort_chat', { runId }),
  answerQuestion: (runId: number, requestId: string, answers: QuestionAnswer[]) =>
    invoke<void>('answer_user_question', { runId, requestId, answers }),
  compactSession: (sessionId: number, settings: LlmSettings) => invoke<void>('compact_session', {
    session_id: sessionId, base_url: settings.baseUrl, model: settings.model,
    ...(settings.provider ? { provider: wireProvider(settings.provider) } : {}),
    ...(settings.provider ? { credential_provider: settings.provider } : {}),
  }),
  summarizeBranch: (sessionId: number, branchId: number, settings: LlmSettings) => invoke<void>('summarize_session_branch', {
    session_id: sessionId, branch_id: branchId, base_url: settings.baseUrl, model: settings.model,
    ...(settings.provider ? { provider: wireProvider(settings.provider) } : {}),
    ...(settings.provider ? { credential_provider: settings.provider } : {}),
  }),
  /// Untrusted `.maestro/` assets in the live workspace, if any — polled on
  /// mount because the `workspace_trust_required` event does not replay.
  workspaceTrustStatus: () => invoke<import('./types').WorkspaceTrustStatus | null>('workspace_trust_status'),
  trustWorkspace: (path: string) => invoke<void>('trust_workspace', { path }),
  listen: async (receive: (event: KernelEvent) => void) => {
    // Single channel: the backend emits normalized typed events (content,
    // reasoning, tool_call, status…) — no client-side reassembly.
    return listen<KernelEvent>('kernel-event', (event) => receive(event.payload));
  },
};
