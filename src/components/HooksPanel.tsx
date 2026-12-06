import { useEffect, useMemo, useState } from 'react';
import { FlaskConical, Loader2, Play, Plus, ShieldAlert, Trash2, Zap } from 'lucide-react';
import { kernelApi } from '../api/kernel';
import { HOOK_EVENTS, type HookAuditView, type HookDef, type HookEventName, type HookRunReport, type HooksConfigView, type HooksFile } from '../api/types';

const EVENT_LABELS: Record<HookEventName, string> = {
  PreToolUse: '工具执行前',
  PostToolUse: '工具执行后',
  UserPromptSubmit: '提示提交时',
  SessionStart: '会话开始时',
  Stop: '收尾时',
};
const EVENT_HINTS: Record<HookEventName, string> = {
  PreToolUse: '可阻断工具执行（exit 2 或 decision:block）；stderr 回灌模型',
  PostToolUse: '自动化副作用（如 prettier）；stderr 回灌模型',
  UserPromptSubmit: 'stdout 直接注入提示上下文；可阻断该次提交',
  SessionStart: 'stdout 直接注入会话首轮上下文（每会话一次）',
  Stop: '可阻止 run 收尾强制续跑（封顶 3 次）',
};
const MATCHER_EVENTS: HookEventName[] = ['PreToolUse', 'PostToolUse'];

const EMPTY_FILE: HooksFile = { hooks: {} };

function parseContent(content: string): { file: HooksFile; error: string | null } {
  if (!content.trim()) return { file: structuredClone(EMPTY_FILE), error: null };
  try {
    const parsed = JSON.parse(content) as HooksFile;
    return { file: { hooks: parsed.hooks ?? {} }, error: null };
  } catch (reason) {
    return { file: structuredClone(EMPTY_FILE), error: reason instanceof Error ? reason.message : String(reason) };
  }
}

function sampleInput(event: HookEventName): string {
  return JSON.stringify({
    event,
    session_id: 1,
    run_id: 7,
    tool: event.startsWith('PreTool') || event.startsWith('PostTool') ? 'write_file' : undefined,
    tool_input: event.startsWith('PreTool') || event.startsWith('PostTool') ? '{"path":"src/a.ts","content":"..."}' : undefined,
    output: event === 'PostToolUse' ? '写入成功' : undefined,
    prompt: event === 'UserPromptSubmit' ? '示例任务' : undefined,
    workspace: 'E:\\\\project',
    mode: 'code',
  }, null, 2);
}

/// Hook 生命周期可视化编辑器：全局/项目两作用域 × 五事件的结构化编辑，
/// 合成输入试跑与触发审计抽屉。文件是唯一事实源——编辑器是其投影，
/// 保存=整文件覆盖写（后端二次校验，坏 JSON 不落盘）。
function HooksPanelInner() {
  const [config, setConfig] = useState<HooksConfigView | null>(null);
  const [scope, setScope] = useState<'global' | 'project'>('global');
  const [event, setEvent] = useState<HookEventName>('PostToolUse');
  const [draft, setDraft] = useState<HooksFile>(structuredClone(EMPTY_FILE));
  const [parseError, setParseError] = useState<string | null>(null);
  const [dirty, setDirty] = useState(false);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [testing, setTesting] = useState<number | null>(null);
  const [testInput, setTestInput] = useState<Record<number, string>>({});
  const [testResult, setTestResult] = useState<Record<number, HookRunReport>>({});
  const [auditOpen, setAuditOpen] = useState(false);
  const [audit, setAudit] = useState<HookAuditView[]>([]);

  const load = () => {
    setLoading(true);
    kernelApi.listHooks()
      .then((view) => {
        setConfig(view);
        return view;
      })
      .catch((reason: unknown) => setError(reason instanceof Error ? reason.message : String(reason)))
      .finally(() => setLoading(false));
  };
  useEffect(load, []);

  // 作用域切换时装载该文件内容（未保存的修改丢弃——dirty 时有确认）。
  useEffect(() => {
    if (!config) return;
    const scopeView = scope === 'global' ? config.global : config.project;
    const { file, error: parseErr } = parseContent(scopeView?.content ?? '');
    setDraft(file);
    setParseError(parseErr);
    setDirty(false);
    setTestResult({});
    setTesting(null);
  }, [scope, config]);

  const hooks = useMemo(() => draft.hooks[event] ?? [], [draft, event]);
  const scopeView = scope === 'global' ? config?.global : config?.project;
  const untrusted = scope === 'project' && Boolean(scopeView?.status.skippedUntrusted);

  const mutate = (next: HooksFile) => {
    setDraft(next);
    setDirty(true);
    setNotice(null);
  };
  const updateHook = (index: number, patch: Partial<HookDef>) => {
    const list = [...(draft.hooks[event] ?? [])];
    list[index] = { ...list[index], ...patch };
    mutate({ hooks: { ...draft.hooks, [event]: list } });
  };
  const removeHook = (index: number) => {
    const list = (draft.hooks[event] ?? []).filter((_, i) => i !== index);
    mutate({ hooks: { ...draft.hooks, [event]: list } });
  };
  const addHook = () => {
    const list = [...(draft.hooks[event] ?? []), { command: '', matcher: MATCHER_EVENTS.includes(event) ? '' : undefined } as HookDef];
    mutate({ hooks: { ...draft.hooks, [event]: list } });
  };

  const save = () => {
    setSaving(true);
    setError(null);
    kernelApi.saveHooks(scope, JSON.stringify(draft, null, 2))
      .then(() => {
        setNotice('已保存并即时生效（下一次工具调用起）');
        setDirty(false);
        load();
      })
      .catch((reason: unknown) => setError(reason instanceof Error ? reason.message : String(reason)))
      .finally(() => setSaving(false));
  };

  const runTest = (index: number) => {
    const hook = hooks[index];
    if (!hook) return;
    setTesting(index);
    const input = testInput[index] ?? sampleInput(event);
    kernelApi.testHook(hook.command, input, hook.timeout)
      .then((report) => setTestResult((current) => ({ ...current, [index]: report })))
      .catch((reason: unknown) => setError(reason instanceof Error ? reason.message : String(reason)))
      .finally(() => setTesting(null));
  };

  const toggleAudit = () => {
    if (!auditOpen) {
      kernelApi.listHookAudit()
        .then(setAudit)
        .catch(() => setAudit([]));
    }
    setAuditOpen(!auditOpen);
  };

  if (loading) return <p className="hooks-loading"><Loader2 size={14} className="spin" />正在读取 hooks 配置…</p>;

  return <div className="hooks-panel">
    <div className="hooks-header">
      <div className="hooks-scope-tabs" role="tablist" aria-label="配置作用域">
        <button type="button" role="tab" aria-selected={scope === 'global'} className="hooks-scope-tab" onClick={() => setScope('global')}>全局</button>
        <button type="button" role="tab" aria-selected={scope === 'project'} className="hooks-scope-tab" onClick={() => setScope('project')}>项目</button>
      </div>
      {scopeView && <code className="hooks-path">{scopeView.status.path}</code>}
    </div>
    {untrusted && <p className="hooks-untrusted"><ShieldAlert size={13} />项目级 hooks 是可执行脚本：当前工作区未信任，文件不会生效也无法编辑保存。请先在会话中信任该工作区。</p>}
    {parseError && <p role="alert" className="settings-form-error">文件解析失败：{parseError}——修复前结构化编辑基于空配置，保存将覆盖。</p>}
    <div className="hooks-event-tabs" role="tablist" aria-label="生命周期事件">
      {HOOK_EVENTS.map((name) => <button key={name} type="button" role="tab" aria-selected={event === name}
        className="hooks-event-tab" onClick={() => setEvent(name)}>
        {name}<span className="hooks-event-count">{draft.hooks[name]?.length ?? 0}</span>
      </button>)}
    </div>
    <p className="hooks-event-hint"><strong>{EVENT_LABELS[event]}</strong>：{EVENT_HINTS[event]}</p>

    <div className="hooks-list">
      {hooks.length === 0 && <p className="hooks-empty">此事件还没有 hook。添加后将在{EVENT_LABELS[event]}自动执行。</p>}
      {hooks.map((hook, index) => <div className="hook-card" key={index}>
        <div className="hook-card-head">
          {MATCHER_EVENTS.includes(event) && <label className="hook-field">
            <span>matcher（正则，空=全部工具）</span>
            <input value={hook.matcher ?? ''} placeholder="write_file|apply_patch"
              onChange={(e) => updateHook(index, { matcher: e.target.value || undefined })} />
          </label>}
          <label className="hook-field hook-timeout">
            <span>超时（秒）</span>
            <input type="number" min={1} max={120} value={hook.timeout ?? 30}
              onChange={(e) => updateHook(index, { timeout: Number(e.target.value) || undefined })} />
          </label>
          <label className="hook-disabled-toggle">
            <input type="checkbox" checked={hook.disabled ?? false}
              onChange={(e) => updateHook(index, { disabled: e.target.checked || undefined })} />
            停用
          </label>
          <button type="button" className="button-ghost hook-delete" aria-label={`删除 hook ${index + 1}`} onClick={() => removeHook(index)}><Trash2 size={13} /></button>
        </div>
        <textarea className="hook-command" aria-label={`hook ${index + 1} 命令`} rows={2} spellCheck={false}
          placeholder={event === 'PostToolUse' ? 'prettier --write --ignore-unknown "%MAESTRO_FILE%"' : 'echo hook context'}
          value={hook.command} onChange={(e) => updateHook(index, { command: e.target.value })} />
        <div className="hook-test-row">
          <button type="button" className="button-ghost" disabled={!hook.command.trim() || testing === index} onClick={() => runTest(index)}>
            {testing === index ? <Loader2 size={12} className="spin" /> : <Play size={12} />}测试运行
          </button>
          <details className="hook-test-input-details">
            <summary>编辑测试输入</summary>
            <textarea rows={6} spellCheck={false} value={testInput[index] ?? sampleInput(event)}
              onChange={(e) => setTestInput((current) => ({ ...current, [index]: e.target.value }))} />
          </details>
        </div>
        {testResult[index] && <div className="hook-test-result" data-testid={`hook-test-result-${index}`}>
          <div className="hook-test-meta">
            exit {testResult[index].code} · {testResult[index].durationMs}ms
            {testResult[index].timedOut ? ' · 已超时终止' : ''}
            {testResult[index].code === 2 ? ' · 【阻断】stderr 将回灌模型' : ''}
          </div>
          {testResult[index].stdout && <pre className="hook-test-stream">stdout: {testResult[index].stdout.slice(0, 800)}</pre>}
          {testResult[index].stderr && <pre className="hook-test-stream hook-test-stderr">stderr: {testResult[index].stderr.slice(0, 800)}</pre>}
        </div>}
      </div>)}
    </div>

    <div className="hooks-actions">
      <button type="button" className="button-ghost" onClick={addHook}><Plus size={13} />添加 hook</button>
      <span className="hooks-actions-spacer" />
      <button type="button" className="button-primary" disabled={!dirty || saving || untrusted} onClick={save}>
        {saving ? <Loader2 size={12} className="spin" /> : <Zap size={12} />}保存{scope === 'global' ? '全局' : '项目'} hooks
      </button>
    </div>
    {notice && <p className="hooks-notice">{notice}</p>}
    {error && <p role="alert" className="settings-form-error">{error}</p>}

    <div className="hooks-audit">
      <button type="button" className="button-ghost hooks-audit-toggle" onClick={toggleAudit}>
        <FlaskConical size={13} />{auditOpen ? '收起触发审计' : '最近触发审计'}
      </button>
      {auditOpen && <div className="hooks-audit-list">
        {audit.length === 0 ? <p>还没有 hook 触发记录。</p> : audit.slice(0, 50).map((entry) => <div className="hooks-audit-row" key={entry.id}>
          <code>run {entry.runId}</code>
          <span>{entry.detail}</span>
          <em>{new Date(entry.createdAt * 1000).toLocaleString()}</em>
        </div>)}
      </div>}
    </div>
  </div>;
}

// preview 模式不调用 IPC：渲染静态说明而非真实编辑器（项目边界规则）。
export default function HooksPanel({ preview = false }: { preview?: boolean }) {
  if (preview) {
    return <div className="hooks-panel"><p className="hooks-empty">预览模式：hook 生命周期编辑器需要桌面端 IPC，此处仅占位。</p></div>;
  }
  return <HooksPanelInner />;
}
