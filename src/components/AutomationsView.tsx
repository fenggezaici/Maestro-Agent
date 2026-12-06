import { useCallback, useEffect, useMemo, useState } from 'react';
import { CalendarClock, Clock3, History, Loader2, Pencil, Play, Plus, Power, RotateCcw, Trash2, Zap } from 'lucide-react';
import { kernelApi } from '../api/kernel';
import type { Automation, AutomationInput, AutomationRun, AutomationStatus, Mode, Schedule } from '../api/types';

export interface AutomationProject {
  id: string | number;
  name: string;
  path?: string | null;
  archived?: boolean;
}

const MODE_LABELS: Record<Mode, string> = { plan: 'Plan', code: 'Code', confirm: 'Confirm', auto: 'Auto' };
const STATUS_LABELS: Record<AutomationStatus, string> = { active: '活跃', paused: '已暂停', completed: '已完成', failure: '失败' };
const STATUS_TONES: Record<AutomationStatus, string> = { active: 'ok', paused: 'muted', completed: 'muted', failure: 'err' };
const WEEKDAY_LABELS = ['周一', '周二', '周三', '周四', '周五', '周六', '周日'];

/// 四个静态模板：新项目即装即用的常见节奏。
const TEMPLATES: Array<{ title: string; prompt: string; schedule: Schedule }> = [
  { title: '晨间构建巡检', prompt: '拉取最新代码，运行完整测试套件与构建，汇总失败项与修复建议。', schedule: { kind: 'weekdays', hour: 9, minute: 0 } },
  { title: '依赖过期周报', prompt: '检查依赖过期与已知漏洞，输出升级建议清单，不做任何修改。', schedule: { kind: 'weekly', weekday: 0, hour: 10, minute: 0 } },
  { title: '每时代码巡检', prompt: '审查最近一个小时的提交diff，指出明显问题（泄露密钥、调试残留、风格违规）。', schedule: { kind: 'interval', minutes: 60 } },
  { title: '月末文档同步', prompt: '对照代码现状检查 README 与文档的过时表述，列出需要更新的段落。', schedule: { kind: 'monthly', day: 28, hour: 17, minute: 0 } },
];

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

function fmtTime(epoch: number | null): string {
  if (!epoch) return '—';
  const d = new Date(epoch * 1000);
  return `${d.getMonth() + 1}/${d.getDate()} ${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

export function describeSchedule(schedule: Schedule): string {
  switch (schedule.kind) {
    case 'once':
      return `一次性 · ${fmtTime(schedule.at)}`;
    case 'interval':
      return schedule.minutes >= 60 && schedule.minutes % 60 === 0
        ? `每 ${schedule.minutes / 60} 小时`
        : `每 ${schedule.minutes} 分钟`;
    case 'daily':
      return `每天 ${pad2(schedule.hour)}:${pad2(schedule.minute)}`;
    case 'weekdays':
      return `每工作日 ${pad2(schedule.hour)}:${pad2(schedule.minute)}`;
    case 'weekly':
      return `每${WEEKDAY_LABELS[schedule.weekday] ?? '?'} ${pad2(schedule.hour)}:${pad2(schedule.minute)}`;
    case 'monthly':
      return `每月 ${schedule.day} 日 ${pad2(schedule.hour)}:${pad2(schedule.minute)}`;
    case 'cron':
      return `cron: ${schedule.expr}`;
  }
}

const PREVIEW_AUTOMATIONS: Automation[] = [
  {
    id: 1, title: '晨间构建巡检', prompt: '拉取最新代码并运行测试…', projectId: 1,
    schedule: { kind: 'weekdays', hour: 9, minute: 0 }, mode: 'auto',
    model: { provider: 'deepseek', baseUrl: 'https://api.deepseek.com', model: 'deepseek-chat', visionCapable: false, memoryEnabled: true },
    endDate: null, maxRuns: null, status: 'active', consecutiveStartFailures: 0,
    nextRunAt: Math.floor(Date.now() / 1000) + 3600 * 5, runCount: 12, lastRunAt: Math.floor(Date.now() / 1000) - 3600 * 20,
    createdAt: Math.floor(Date.now() / 1000) - 86400 * 7, updatedAt: Math.floor(Date.now() / 1000) - 86400 * 7,
  },
  {
    id: 2, title: '依赖过期周报', prompt: '检查依赖过期…', projectId: 1,
    schedule: { kind: 'weekly', weekday: 0, hour: 10, minute: 0 }, mode: 'code',
    model: { provider: 'openai', baseUrl: 'https://api.openai.com/v1', model: 'gpt-5', visionCapable: true, memoryEnabled: true },
    endDate: null, maxRuns: 8, status: 'paused', consecutiveStartFailures: 0,
    nextRunAt: null, runCount: 3, lastRunAt: Math.floor(Date.now() / 1000) - 86400 * 3,
    createdAt: Math.floor(Date.now() / 1000) - 86400 * 30, updatedAt: Math.floor(Date.now() / 1000) - 86400 * 3,
  },
];

interface EditorState {
  id: number | null;
  title: string;
  prompt: string;
  projectId: number | null;
  kind: Schedule['kind'];
  onceAt: string;
  intervalMinutes: number;
  hour: number;
  minute: number;
  weekday: number;
  monthDay: number;
  cronExpr: string;
  mode: Mode;
  provider: string;
  baseUrl: string;
  model: string;
  endDate: string;
  maxRuns: string;
}

const PROVIDER_DEFAULTS: Record<string, string> = {
  openai: 'https://api.openai.com/v1',
  deepseek: 'https://api.deepseek.com',
  anthropic: 'https://api.anthropic.com',
  ollama: 'http://localhost:11434/v1',
  custom: '',
};

function blankEditor(projectId: number | null): EditorState {
  return {
    id: null, title: '', prompt: '', projectId,
    kind: 'daily', onceAt: '', intervalMinutes: 60, hour: 9, minute: 0, weekday: 0, monthDay: 1, cronExpr: '',
    mode: 'auto', provider: 'deepseek', baseUrl: PROVIDER_DEFAULTS.deepseek, model: '',
    endDate: '', maxRuns: '',
  };
}

function editorFromAutomation(a: Automation): EditorState {
  const s = a.schedule;
  const state = blankEditor(a.projectId);
  state.id = a.id;
  state.title = a.title;
  state.prompt = a.prompt;
  state.kind = s.kind;
  if (s.kind === 'once') state.onceAt = new Date(s.at * 1000).toISOString().slice(0, 16);
  if (s.kind === 'interval') state.intervalMinutes = s.minutes;
  if ('hour' in s) { state.hour = s.hour; state.minute = s.minute; }
  if (s.kind === 'weekly') state.weekday = s.weekday;
  if (s.kind === 'monthly') state.monthDay = s.day;
  if (s.kind === 'cron') state.cronExpr = s.expr;
  state.mode = a.mode;
  state.provider = a.model.provider;
  state.baseUrl = a.model.baseUrl;
  state.model = a.model.model;
  state.endDate = a.endDate ? new Date(a.endDate * 1000).toISOString().slice(0, 10) : '';
  state.maxRuns = a.maxRuns ? String(a.maxRuns) : '';
  return state;
}

function buildSchedule(e: EditorState): Schedule | string {
  switch (e.kind) {
    case 'once': {
      const at = Date.parse(e.onceAt);
      if (!Number.isFinite(at)) return '请选择触发时间';
      return { kind: 'once', at: Math.floor(at / 1000) };
    }
    case 'interval':
      if (!e.intervalMinutes || e.intervalMinutes < 1 || e.intervalMinutes > 43200) return '间隔须在 1-43200 分钟';
      return { kind: 'interval', minutes: e.intervalMinutes };
    case 'daily':
      return { kind: 'daily', hour: e.hour, minute: e.minute };
    case 'weekdays':
      return { kind: 'weekdays', hour: e.hour, minute: e.minute };
    case 'weekly':
      return { kind: 'weekly', weekday: e.weekday, hour: e.hour, minute: e.minute };
    case 'monthly':
      if (e.monthDay < 1 || e.monthDay > 31) return '日期须在 1-31';
      return { kind: 'monthly', day: e.monthDay, hour: e.hour, minute: e.minute };
    case 'cron': {
      const expr = e.cronExpr.trim();
      const fields = expr.split(/\s+/).length;
      if (!expr || fields < 5 || fields > 7) return 'cron 表达式须为 5-7 个字段（分 时 日 月 周）';
      return { kind: 'cron', expr };
    }
  }
}

/// 未来触发预览（结构化规则本地推算；cron 由后端 croner 解析，此处仅提示）。
export function previewNextFires(schedule: Schedule, count = 3): string[] {
  if (schedule.kind === 'cron') return [];
  const out: string[] = [];
  const cursor = new Date();
  cursor.setSeconds(0, 0);
  const step = (d: Date): Date => {
    const n = new Date(d);
    switch (schedule.kind) {
      case 'once':
        return new Date(schedule.at * 1000);
      case 'interval':
        return new Date(d.getTime() + schedule.minutes * 60000);
      case 'daily':
      case 'weekdays':
      case 'weekly':
      case 'monthly':
        n.setDate(n.getDate() + 1);
        n.setHours(schedule.hour, schedule.minute, 0, 0);
        return n;
      default:
        return n;
    }
  };
  const matches = (d: Date): boolean => {
    switch (schedule.kind) {
      case 'daily': return true;
      case 'weekdays': { const wd = (d.getDay() + 6) % 7; return wd < 5; }
      case 'weekly': { const wd = (d.getDay() + 6) % 7; return wd === schedule.weekday; }
      case 'monthly': return d.getDate() === Math.min(schedule.day, new Date(d.getFullYear(), d.getMonth() + 1, 0).getDate());
      default: return true;
    }
  };
  let d = new Date(cursor);
  let guard = 0;
  while (out.length < count && guard < 500) {
    guard++;
    if (schedule.kind === 'once') {
      const at = new Date(schedule.at * 1000);
      if (at.getTime() > Date.now()) out.push(fmtTime(schedule.at));
      break;
    }
    if (schedule.kind === 'interval') {
      d = new Date(d.getTime() + schedule.minutes * 60000);
      out.push(fmtTime(Math.floor(d.getTime() / 1000)));
      continue;
    }
    d = step(d);
    if (matches(d)) out.push(`${d.getMonth() + 1}/${d.getDate()} ${pad2(d.getHours())}:${pad2(d.getMinutes())}`);
  }
  return out;
}

/// 自动任务主视图：卡片列表 + 创建/编辑抽屉 + 详情历史。
/// preview 下渲染静态样例，不触碰 IPC。
export default function AutomationsView({ preview = false, projects }: { preview?: boolean; projects: AutomationProject[] }) {
  const [automations, setAutomations] = useState<Automation[]>(preview ? PREVIEW_AUTOMATIONS : []);
  const [loading, setLoading] = useState(!preview);
  const [error, setError] = useState<string | null>(null);
  const [editor, setEditor] = useState<EditorState | null>(null);
  const [detailId, setDetailId] = useState<number | null>(null);
  const [history, setHistory] = useState<AutomationRun[]>([]);
  const [busy, setBusy] = useState<number | null>(null);
  const [showTemplates, setShowTemplates] = useState(false);
  const [filter, setFilter] = useState<'all' | AutomationStatus>('all');

  const refresh = useCallback(async () => {
    if (preview) return;
    try {
      const list = await kernelApi.listAutomations();
      setAutomations(list);
      setError(null);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      setLoading(false);
    }
  }, [preview]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const openHistory = useCallback(async (id: number) => {
    setDetailId(id);
    if (preview) {
      setHistory([]);
      return;
    }
    try {
      setHistory(await kernelApi.automationHistory(id));
    } catch {
      setHistory([]);
    }
  }, [preview]);

  const act = useCallback(async (id: number, fn: () => Promise<unknown>) => {
    setBusy(id);
    try {
      await fn();
      await refresh();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      setBusy(null);
    }
  }, [refresh]);

  const saveEditor = useCallback(async () => {
    if (!editor) return;
    const schedule = buildSchedule(editor);
    if (typeof schedule === 'string') {
      setError(schedule);
      return;
    }
    const input: AutomationInput = {
      title: editor.title.trim(),
      prompt: editor.prompt.trim(),
      projectId: editor.projectId,
      schedule,
      mode: editor.mode,
      model: {
        provider: editor.provider,
        credentialProvider: null,
        baseUrl: editor.baseUrl.trim(),
        model: editor.model.trim(),
        visionCapable: false,
        memoryEnabled: true,
      },
      endDate: editor.endDate ? Math.floor(new Date(editor.endDate + 'T23:59:59').getTime() / 1000) : null,
      maxRuns: editor.maxRuns ? Number(editor.maxRuns) : null,
    };
    try {
      if (editor.id) {
        await kernelApi.updateAutomation(editor.id, input);
      } else {
        await kernelApi.createAutomation(input);
      }
      setEditor(null);
      setError(null);
      await refresh();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    }
  }, [editor, refresh]);

  const visible = useMemo(
    () => (filter === 'all' ? automations : automations.filter((a) => a.status === filter)),
    [automations, filter],
  );
  const detail = detailId ? automations.find((a) => a.id === detailId) ?? null : null;
  const editorSchedule = editor ? buildSchedule(editor) : null;
  const previewFires = editorSchedule && typeof editorSchedule !== 'string' ? previewNextFires(editorSchedule) : [];

  if (detail) {
    return (
      <div className="automation-page" data-testid="automations-detail">
        <button type="button" className="back-to-chat" onClick={() => setDetailId(null)}>← 返回列表</button>
        <div className="automation-detail-head">
          <h3>{detail.title}</h3>
          <span className={`automation-status tone-${STATUS_TONES[detail.status]}`}>{STATUS_LABELS[detail.status]}</span>
        </div>
        <p className="automation-detail-meta">
          {describeSchedule(detail.schedule)} · {MODE_LABELS[detail.mode]} · 已运行 {detail.runCount} 次 · 下次 {fmtTime(detail.nextRunAt)}
        </p>
        <p className="automation-detail-prompt">{detail.prompt}</p>
        <h4 className="automation-section-title"><History size={14} /> 运行历史</h4>
        {history.length === 0 ? <p className="automation-empty">暂无运行记录</p> : (
          <ul className="automation-history">
            {history.map((h) => (
              <li key={h.id} className={`automation-history-row tone-${h.status === 'succeeded' ? 'ok' : h.status === 'failed' ? 'err' : 'muted'}`}>
                <span className="automation-history-status">{h.status === 'running' ? '运行中' : h.status === 'succeeded' ? '成功' : h.status === 'failed' ? '失败' : h.status === 'skipped' ? '已跳过' : '已停止'}</span>
                <span>{fmtTime(h.triggeredAt)}</span>
                <span className="automation-history-kind">{h.triggerKind === 'manual' ? '手动' : '调度'}</span>
                {h.error ? <span className="automation-history-error" title={h.error}>{h.error}</span> : null}
                {!preview && h.status !== 'running' ? (
                  <button type="button" className="icon-button" aria-label="删除记录" onClick={() => void act(detail.id, async () => {
                    await kernelApi.deleteAutomationRunRecord(h.id);
                    await openHistory(detail.id);
                  })}><Trash2 size={13} /></button>
                ) : null}
              </li>
            ))}
          </ul>
        )}
      </div>
    );
  }

  return (
    <div className="automation-page" data-testid="automations-view">
      <div className="automation-head">
        <div>
          <h3>Your agents, on autopilot.</h3>
          <p>定时执行重复性任务，让专注留给更重要的工作。窗口关闭期间不触发，错过的窗口记为跳过。</p>
        </div>
        <div className="automation-head-actions">
          <button type="button" className="button-ghost" onClick={() => setShowTemplates((v) => !v)}>模板</button>
          {!preview && (
            <button type="button" className="button-primary" onClick={() => setEditor(blankEditor(projects[0] ? Number(projects[0].id) : null))}>
              <Plus size={14} /> 新建任务
            </button>
          )}
        </div>
      </div>
      {showTemplates ? (
        <div className="automation-templates">
          {TEMPLATES.map((t) => (
            <button key={t.title} type="button" className="automation-template" onClick={() => {
              const e = blankEditor(projects[0] ? Number(projects[0].id) : null);
              e.title = t.title;
              e.prompt = t.prompt;
              Object.assign(e, editorScheduleFields(t.schedule));
              setEditor(e);
              setShowTemplates(false);
            }}>
              <strong>{t.title}</strong>
              <span>{describeSchedule(t.schedule)}</span>
            </button>
          ))}
        </div>
      ) : null}
      <div className="automation-filter">
        {(['all', 'active', 'paused', 'failure', 'completed'] as const).map((f) => (
          <button key={f} type="button" className={`automation-filter-chip${filter === f ? ' active' : ''}`} onClick={() => setFilter(f)}>
            {f === 'all' ? '全部' : STATUS_LABELS[f]}
          </button>
        ))}
      </div>
      {error ? <p className="automation-error" role="alert">{error}</p> : null}
      {loading ? <p className="automation-empty"><Loader2 size={15} className="spin" /> 加载中…</p> : null}
      {!loading && visible.length === 0 ? (
        <div className="automation-placeholder">
          <Clock3 size={19} />
          <div><strong>暂无自动任务</strong><p>点击「新建任务」或从模板开始。</p></div>
        </div>
      ) : null}
      <ul className="automation-list">
        {visible.map((a) => (
          <li key={a.id} className="automation-card">
            <button type="button" className="automation-card-main" onClick={() => void openHistory(a.id)}>
              <div className="automation-card-title">
                <Zap size={14} />
                <strong>{a.title}</strong>
                <span className={`automation-status tone-${STATUS_TONES[a.status]}`}>{STATUS_LABELS[a.status]}</span>
              </div>
              <div className="automation-card-meta">
                <span><CalendarClock size={12} /> {describeSchedule(a.schedule)}</span>
                <span>{MODE_LABELS[a.mode]}</span>
                <span>下次 {fmtTime(a.nextRunAt)}</span>
                <span>已运行 {a.runCount}</span>
              </div>
            </button>
            <div className="automation-card-actions">
              {busy === a.id ? <Loader2 size={14} className="spin" /> : null}
              {a.status === 'failure' ? (
                <button type="button" className="icon-button" aria-label="重启任务" disabled={preview} onClick={() => void act(a.id, () => kernelApi.restartAutomation(a.id))}><RotateCcw size={14} /></button>
              ) : null}
              {a.status === 'active' || a.status === 'paused' ? (
                <button type="button" className="icon-button" aria-label={a.status === 'active' ? '暂停' : '恢复'} disabled={preview}
                  onClick={() => void act(a.id, () => kernelApi.setAutomationPaused(a.id, a.status === 'active'))}>
                  <Power size={14} />
                </button>
              ) : null}
              <button type="button" className="icon-button" aria-label="立即运行" disabled={preview || a.status === 'completed'}
                onClick={() => void act(a.id, () => kernelApi.runAutomationNow(a.id))}><Play size={14} /></button>
              <button type="button" className="icon-button" aria-label="编辑" disabled={preview}
                onClick={() => setEditor(editorFromAutomation(a))}><Pencil size={14} /></button>
              <button type="button" className="icon-button" aria-label="删除任务" disabled={preview}
                onClick={() => void act(a.id, () => kernelApi.deleteAutomation(a.id))}><Trash2 size={14} /></button>
            </div>
          </li>
        ))}
      </ul>
      {editor ? (
        <div className="automation-editor-overlay" role="dialog" aria-label="自动任务编辑器">
          <div className="automation-editor">
            <h4>{editor.id ? '编辑任务' : '新建任务'}</h4>
            <label>标题
              <input value={editor.title} maxLength={120} onChange={(e) => setEditor({ ...editor, title: e.target.value })} placeholder="晨间构建巡检" />
            </label>
            <label>指令（每次运行时作为任务提示）
              <textarea value={editor.prompt} rows={4} maxLength={8192} onChange={(e) => setEditor({ ...editor, prompt: e.target.value })} placeholder="拉取最新代码，运行测试套件…" />
            </label>
            <label>项目
              <select value={editor.projectId ?? ''} disabled={!!editor.id} onChange={(e) => setEditor({ ...editor, projectId: e.target.value ? Number(e.target.value) : null })}>
                <option value="">选择项目…</option>
                {projects.filter((p) => !p.archived && p.path).map((p) => (
                  <option key={p.id} value={p.id}>{p.name}</option>
                ))}
              </select>
            </label>
            <div className="automation-editor-row">
              <label>频率
                <select value={editor.kind} onChange={(e) => setEditor({ ...editor, kind: e.target.value as Schedule['kind'] })}>
                  <option value="once">一次性</option>
                  <option value="interval">间隔</option>
                  <option value="daily">每天</option>
                  <option value="weekdays">每工作日</option>
                  <option value="weekly">每周</option>
                  <option value="monthly">每月</option>
                  <option value="cron">cron 表达式</option>
                </select>
              </label>
              {editor.kind === 'once' ? (
                <label>时间<input type="datetime-local" value={editor.onceAt} onChange={(e) => setEditor({ ...editor, onceAt: e.target.value })} /></label>
              ) : null}
              {editor.kind === 'interval' ? (
                <label>每（分钟）<input type="number" min={1} max={43200} value={editor.intervalMinutes} onChange={(e) => setEditor({ ...editor, intervalMinutes: Number(e.target.value) })} /></label>
              ) : null}
              {editor.kind === 'weekly' ? (
                <label>星期
                  <select value={editor.weekday} onChange={(e) => setEditor({ ...editor, weekday: Number(e.target.value) })}>
                    {WEEKDAY_LABELS.map((w, i) => <option key={w} value={i}>{w}</option>)}
                  </select>
                </label>
              ) : null}
              {editor.kind === 'monthly' ? (
                <label>日期<input type="number" min={1} max={31} value={editor.monthDay} onChange={(e) => setEditor({ ...editor, monthDay: Number(e.target.value) })} /></label>
              ) : null}
              {editor.kind !== 'once' && editor.kind !== 'interval' && editor.kind !== 'cron' ? (
                <label>时刻
                  <input type="time" value={`${pad2(editor.hour)}:${pad2(editor.minute)}`} onChange={(e) => {
                    const [h, m] = e.target.value.split(':').map(Number);
                    setEditor({ ...editor, hour: h || 0, minute: m || 0 });
                  }} />
                </label>
              ) : null}
              {editor.kind === 'cron' ? (
                <label>表达式<input value={editor.cronExpr} placeholder="0 9 * * 1-5" onChange={(e) => setEditor({ ...editor, cronExpr: e.target.value })} /></label>
              ) : null}
            </div>
            {typeof editorSchedule === 'string' ? <p className="automation-error">{editorSchedule}</p> : null}
            {previewFires.length > 0 ? (
              <p className="automation-next-preview">未来触发：{previewFires.join(' · ')}</p>
            ) : null}
            {editor.kind === 'cron' && typeof editorSchedule !== 'string' ? (
              <p className="automation-next-preview">cron 表达式将由后端 croner 解析校验。</p>
            ) : null}
            <div className="automation-editor-row">
              <label>运行模式
                <select value={editor.mode} onChange={(e) => setEditor({ ...editor, mode: e.target.value as Mode })}>
                  {(Object.keys(MODE_LABELS) as Mode[]).map((m) => <option key={m} value={m}>{MODE_LABELS[m]}</option>)}
                </select>
              </label>
              <label>供应商
                <select value={editor.provider} onChange={(e) => {
                  const provider = e.target.value;
                  setEditor({ ...editor, provider, baseUrl: PROVIDER_DEFAULTS[provider] ?? editor.baseUrl });
                }}>
                  <option value="deepseek">DeepSeek</option>
                  <option value="openai">OpenAI</option>
                  <option value="anthropic">Anthropic</option>
                  <option value="ollama">Ollama</option>
                  <option value="custom">自定义</option>
                </select>
              </label>
            </div>
            <div className="automation-editor-row">
              <label>Base URL<input value={editor.baseUrl} onChange={(e) => setEditor({ ...editor, baseUrl: e.target.value })} /></label>
              <label>模型<input value={editor.model} placeholder="deepseek-chat" onChange={(e) => setEditor({ ...editor, model: e.target.value })} /></label>
            </div>
            <div className="automation-editor-row">
              <label>结束日期（可选）<input type="date" value={editor.endDate} onChange={(e) => setEditor({ ...editor, endDate: e.target.value })} /></label>
              <label>运行次数上限（可选）<input type="number" min={1} max={10000} value={editor.maxRuns} placeholder="不限" onChange={(e) => setEditor({ ...editor, maxRuns: e.target.value })} /></label>
            </div>
            <p className="automation-editor-hint">模式为 Auto/Code 时任务可无人值守完成；Confirm/Plan 下的审批会停留在会话中等待处理。每次运行即一次真实模型调用，请注意频率与 token 消耗。</p>
            <div className="automation-editor-actions">
              <button type="button" className="button-ghost" onClick={() => setEditor(null)}>取消</button>
              <button type="button" className="button-primary" disabled={preview || !editor.title.trim() || !editor.prompt.trim() || !editor.projectId || typeof editorSchedule === 'string'} onClick={() => void saveEditor()}>
                {editor.id ? '保存' : '创建'}
              </button>
            </div>
          </div>
        </div>
      ) : null}
    </div>
  );
}

function editorScheduleFields(schedule: Schedule): Partial<EditorState> {
  const out: Partial<EditorState> = { kind: schedule.kind };
  if (schedule.kind === 'once') out.onceAt = new Date(schedule.at * 1000).toISOString().slice(0, 16);
  if (schedule.kind === 'interval') out.intervalMinutes = schedule.minutes;
  if ('hour' in schedule) { out.hour = schedule.hour; out.minute = schedule.minute; }
  if (schedule.kind === 'weekly') out.weekday = schedule.weekday;
  if (schedule.kind === 'monthly') out.monthDay = schedule.day;
  if (schedule.kind === 'cron') out.cronExpr = schedule.expr;
  return out;
}
