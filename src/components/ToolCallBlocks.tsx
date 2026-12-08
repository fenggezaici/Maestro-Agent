import { Bot, ChevronDown, ChevronRight, CircleHelp, Database, File, FileCode2, FileEdit, FileJson, FileText, Folder, ListTodo, Loader2, Puzzle, Search, ShieldCheck, SquareTerminal, Wrench, type LucideIcon } from 'lucide-react';
import * as DropdownMenu from '@radix-ui/react-dropdown-menu';
import { memo, useState } from 'react';
import type { ApprovalDecision, CommandScope, SubagentView, ToolCallView } from '../api/types';
import { parseApprovalPreview } from '../lib/conversation';
import MiniDiff, { countChanges } from './MiniDiff';
import ApprovalRulesDialog from './ApprovalRulesDialog';
import { parseUserQuestionPayload, questionAnswerText } from '../lib/userQuestion';

/// `write_result` payload emitted in the Finished detail for write tools —
/// carries the before/after contents for the mini diff.
interface WriteResult { kind: 'write_result'; path: string; before: string; after: string; added?: number; removed?: number }

function writeResultOf(detail: string): WriteResult | null {
  try {
    const value = JSON.parse(detail) as Partial<WriteResult>;
    return value.kind === 'write_result' && typeof value.before === 'string' && typeof value.after === 'string'
      ? (value as WriteResult)
      : null;
  } catch {
    return null;
  }
}

/// Per-tool presentation: lucide icon + Chinese action verb, ZCode-style.
const TOOL_META: Record<string, { icon: LucideIcon; verb: string }> = {
  write_file: { icon: FileEdit, verb: '写入' },
  apply_patch: { icon: FileEdit, verb: '修改' },
  read_file: { icon: FileText, verb: '读取' },
  list_dir: { icon: Folder, verb: '查阅' },
  run_command: { icon: SquareTerminal, verb: '执行' },
  glob_files: { icon: Search, verb: '查找文件' },
  grep_files: { icon: Search, verb: '搜索内容' },
  task_output: { icon: SquareTerminal, verb: '任务输出' },
  task_stop: { icon: SquareTerminal, verb: '终止任务' },
  load_skill: { icon: Puzzle, verb: '加载技能' },
  update_plan: { icon: ListTodo, verb: '更新计划' },
  spawn_subagent: { icon: Bot, verb: '子智能体' },
  ask_user: { icon: CircleHelp, verb: '提问' },
  read_session: { icon: Database, verb: '读取会话' },
  list_sessions: { icon: Database, verb: '列出会话' },
};

function meta(tool: string): { icon: LucideIcon; verb: string; short: string } {
  const known = TOOL_META[tool];
  if (known) return { ...known, short: tool };
  const short = tool.startsWith('mcp__') ? tool.slice(5).replace(/__/g, ' · ') : tool;
  return { icon: tool.startsWith('mcp__') ? Puzzle : Wrench, verb: '调用', short };
}

function FileTypeIcon({ name }: { name: string }) {
  const ext = name.split('.').pop()?.toLowerCase() ?? '';
  if (['ts','tsx','js','jsx','rs','py','cpp','cc','c','h','hpp','cs','go','java'].includes(ext)) return <FileCode2 size={12} />;
  if (['json','toml','yaml','yml'].includes(ext)) return <FileJson size={12} />;
  if (['md','txt','log','csv'].includes(ext)) return <FileText size={12} />;
  return <File size={12} />;
}

/// Row target: directory prefix gray, filename a separate clickable link.
function Target({ text, clickable, onOpen }: { text: string; clickable: boolean; onOpen: () => void }) {
  if (!text) return null;
  const slash = Math.max(text.lastIndexOf('/'), text.lastIndexOf('\\'));
  const dir = slash >= 0 ? text.slice(0, slash + 1) : '';
  const name = slash >= 0 ? text.slice(slash + 1) : text;
  return <span className="tool-call-target">{dir && <span className="tool-call-dir">{dir}</span>}
    <FileTypeIcon name={name} />
    {clickable
      ? <button type="button" className="tool-call-file-link" onClick={(event) => { event.stopPropagation(); onOpen(); }}>{name}</button>
      : <strong>{name}</strong>}
  </span>;
}

function targetOf(call: ToolCallView): string {
  if (call.target) return call.target;
  const segments = call.detail.split(' · ');
  return segments.length > 1 ? segments[segments.length - 1] : '';
}

/// What "始终允许" would actually store, so a wide rule is never implicit.
function rulePattern(call: ToolCallView, scope: CommandScope): string {
  const preview = parseApprovalPreview(call.detail);
  if (preview?.kind === 'command') {
    const command = preview.command.trim();
    if (scope === 'prefix') return `${command.split(/\s+/)[0] || command} *`;
    return command;
  }
  if (preview?.kind === 'write') return preview.path;
  const args = preview?.kind === 'args' ? preview.arguments : call.detail;
  return args.replace(/\s+/g, ' ').trim().slice(0, 120);
}

/// One collapsed tool-call row with icon + verb + target + status; expandable
/// detail panel for results/output/failures. Exported so the reasoning timeline
/// can interleave rows with thinking nodes in event order.
export const ToolCallRow = memo(function ToolCallRow({ call, onSelectFile, onOpenFile, onResolveApproval, onOpenSubagent, subagent }: { call: ToolCallView; onSelectFile?: (path: string) => void; onOpenFile?: (path: string) => void; onResolveApproval?: (runId: number, decision: ApprovalDecision, commandScope?: CommandScope, feedback?: string) => void; onOpenSubagent?: (id: string) => void; subagent?: SubagentView }) {
  const [expanded, setExpanded] = useState(false);
  const [rulesOpen, setRulesOpen] = useState(false);
  const [denyOpen, setDenyOpen] = useState(false);
  const [feedback, setFeedback] = useState('');
  const pending = Boolean(call.pending || call.awaitingApproval);
  // spawn 行徽章优先呈现子智能体本体真态（trace 按 subagentId 精确键控），
  // 而非工具调用批次态——用户关心的是子智能体跑到哪了。
  const subagentStatus = subagent && call.tool === 'spawn_subagent'
    ? { running: '执行中', completed: '完成', failed: '失败', cancelled: '已取消' }[subagent.status]
    : undefined;
  const status = subagentStatus ?? (call.awaitingApproval ? '待批准' : call.pending ? '执行中' : call.allowed ? '已执行' : call.blocked ? '已阻止' : '失败');
  // 颜色跟随最终显示语义——subagent 真态接管文字时颜色同步（完成不再 amber 脉冲）。
  const statusClass = status === '待批准' || status === '执行中' ? 'pending' : status === '失败' ? 'failed' : status === '已阻止' ? 'blocked' : 'ok';
  const { icon: Icon, verb, short } = meta(call.tool);
  const target = targetOf(call);
  const writeResult = call.allowed ? writeResultOf(call.detail) : null;
  const askPayload = call.tool === 'ask_user' ? parseUserQuestionPayload(call.detail) : null;
  // Kernel ships full-content added/removed — before/after in the payload are
  // 8KB-truncated for display, so recomputing them here would undercount.
  const delta = writeResult
    ? (writeResult.added != null && writeResult.removed != null
      ? { added: writeResult.added, removed: writeResult.removed }
      : countChanges(writeResult.before, writeResult.after))
    : null;
  const panel = call.allowed ? (writeResult ? writeResult.path : (call.detail || '读取成功')) : `失败：${call.detail || '未知原因'}`;
  const subagentId = call.subagentId;
  const spawn = call.tool === 'spawn_subagent' && Boolean(onOpenSubagent && subagentId);
  const openFile = () => {
    if ((call.tool === 'read_file' || call.tool === 'list_dir') && target) onOpenFile?.(target);
    const writePath = writeResult?.path ?? (call.tool === 'write_file' || call.tool === 'apply_patch' ? target : undefined);
    if (writePath) onSelectFile?.(writePath);
  };
  return <div className={`tool-call-row ${call.allowed ? 'allowed' : 'blocked'}${pending ? ' pending' : ''}`} role="listitem">
    <div role="button" tabIndex={0} className="tool-call-summary" aria-expanded={expanded}
      onClick={() => { if (spawn && subagentId) onOpenSubagent?.(subagentId); else setExpanded((value) => !value); }}
      onKeyDown={(event) => { if (event.target !== event.currentTarget) return; if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); if (spawn && subagentId) onOpenSubagent?.(subagentId); else setExpanded((value) => !value); } }}>
      {pending ? <Loader2 size={12} className="tool-call-spinner" /> : <Icon size={12} className={call.allowed ? 'tool-call-ok-icon' : 'tool-call-fail-icon'} />}
      <span className="tool-call-verb">{verb}</span>
      <span className="tool-call-target-link"><Target text={target || short} clickable={Boolean(target) && call.tool !== 'run_command'} onOpen={openFile} /></span>
      {subagent && call.tool !== 'spawn_subagent' && <span className="tool-call-subagent">子智能体 · {subagent.agent}</span>}
      {delta && <span className="tool-call-delta"><em className="add">+{delta.added}</em><em className="del">−{delta.removed}</em></span>}
      <button type="button" className="tool-call-expand tool-call-chevron" aria-label={expanded ? '收起工具明细' : '展开工具明细'}
        onClick={(event) => { event.stopPropagation(); setExpanded((value) => !value); }}>
        {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
      </button>
      <span className="tool-call-spacer" />
      {(!call.allowed || pending) && <span className={`tool-call-status ${statusClass}`}>{status}</span>}
    </div>
    {call.awaitingApproval && onResolveApproval && (() => {
      const preview = parseApprovalPreview(call.detail);
      return <div className="tool-approval-inline" role="alert">
        {preview?.kind === 'command' ? <pre className="tool-approval-command">{preview.command}</pre>
          : preview?.kind === 'write' ? <MiniDiff before={preview.old} after={preview.new} />
          : <pre className="tool-approval-args">{preview?.kind === 'args' ? preview.arguments : call.detail}</pre>}
        <div className="tool-approval-actions">
          <button type="button" className="button-ghost" aria-label="批准工具调用" onClick={() => onResolveApproval(call.runId, 'allow_once')}>允许一次</button>
          <DropdownMenu.Root>
            <DropdownMenu.Trigger asChild>
              <button type="button" className="button-ghost" aria-label="更多审批操作">更多<ChevronDown size={12} /></button>
            </DropdownMenu.Trigger>
            <DropdownMenu.Portal>
              <DropdownMenu.Content className="dropdown-content approval-menu" align="start" sideOffset={4}>
                <DropdownMenu.Item className="dropdown-item approval-menu-item" onSelect={() => onResolveApproval(call.runId, 'allow_batch')}>
                  <span className="approval-menu-title">本批全部允许</span>
                  <span className="approval-menu-hint">同一回合的后续调用不再询问</span>
                </DropdownMenu.Item>
                <DropdownMenu.Item className="dropdown-item approval-menu-item" onSelect={() => onResolveApproval(call.runId, 'allow_session')}>
                  <span className="approval-menu-title">本会话全部放行</span>
                  <span className="approval-menu-hint">会话内不再询问，可在授权规则撤销</span>
                </DropdownMenu.Item>
                <DropdownMenu.Separator className="dropdown-separator" />
                <DropdownMenu.Item className="dropdown-item approval-menu-item" onSelect={() => onResolveApproval(call.runId, 'allow_always', 'exact')}>
                  <span className="approval-menu-title">始终允许（仅此调用）</span>
                  <code className="approval-menu-pattern">{rulePattern(call, 'exact')}</code>
                </DropdownMenu.Item>
                {call.tool === 'run_command' && <DropdownMenu.Item className="dropdown-item approval-menu-item" onSelect={() => onResolveApproval(call.runId, 'allow_always', 'prefix')}>
                  <span className="approval-menu-title">始终允许（命令前缀）</span>
                  <code className="approval-menu-pattern">{rulePattern(call, 'prefix')}</code>
                </DropdownMenu.Item>}
                <DropdownMenu.Item className="dropdown-item" onSelect={() => setRulesOpen(true)}>
                  <ShieldCheck size={12} />授权规则…
                </DropdownMenu.Item>
                <DropdownMenu.Separator className="dropdown-separator" />
                <DropdownMenu.Item className="dropdown-item dropdown-item-danger" onSelect={() => onResolveApproval(call.runId, 'deny')}>直接拒绝</DropdownMenu.Item>
                <DropdownMenu.Item className="dropdown-item dropdown-item-danger" onSelect={() => onResolveApproval(call.runId, 'deny_batch')}>本批全部拒绝</DropdownMenu.Item>
                <DropdownMenu.Item className="dropdown-item dropdown-item-danger" onSelect={() => setDenyOpen((value) => !value)}>拒绝并反馈…</DropdownMenu.Item>
              </DropdownMenu.Content>
            </DropdownMenu.Portal>
          </DropdownMenu.Root>
        </div>
        <ApprovalRulesDialog runId={call.runId} open={rulesOpen} onOpenChange={setRulesOpen} />
        {denyOpen && <div className="tool-approval-feedback">
          <textarea aria-label="拒绝原因" value={feedback} placeholder="拒绝原因（可选），会回传给模型"
            onChange={(event) => setFeedback(event.target.value)} />
          <div className="tool-approval-feedback-actions">
            <button type="button" className="button-ghost" onClick={() => onResolveApproval(call.runId, 'deny')}>直接拒绝</button>
            <button type="button" className="button-approve" onClick={() => onResolveApproval(call.runId, 'deny', undefined, feedback.trim() || undefined)}>拒绝并反馈</button>
          </div>
        </div>}
      </div>;
    })()}
    {expanded && !call.awaitingApproval && (spawn
      ? <div className="tool-call-panel subagent-inline">
        <p><strong>{subagent?.agent ?? '子智能体'}</strong> · {subagent?.status ?? (pending ? 'running' : 'completed')} · {subagent?.toolCount ?? 0} 次工具</p>
        <pre className="tool-call-panel">{subagent?.summary || call.detail || '暂无摘要'}</pre>
        {subagentId && onOpenSubagent && <button type="button" className="button-ghost" onClick={() => onOpenSubagent(subagentId)}>在右侧查看完整过程</button>}
      </div>
      : call.tool === 'ask_user'
      ? <div className="tool-call-panel user-question-summary">
        {askPayload
          ? askPayload.questions.map((question) => <div key={question.id}>
            <strong>{question.question}</strong>
            <p>{questionAnswerText(question, askPayload.answers)}</p>
          </div>)
          : <pre className="tool-call-panel">{call.detail || (pending ? '等待回答…' : '已回答')}</pre>}
      </div>
      : writeResult
      ? <MiniDiff before={writeResult.before} after={writeResult.after} />
      : <pre className="tool-call-panel">{panel}</pre>)}
  </div>;
});

/// ZCode-style collapsed tool-call group: one row per call.
export const ToolCallBlocks = memo(function ToolCallBlocks({ calls, onSelectFile, onOpenFile, onOpenSubagent, subagentById }: { calls: ToolCallView[]; onSelectFile?: (path: string) => void; onOpenFile?: (path: string) => void; onOpenSubagent?: (id: string) => void; subagentById?: (id: string) => SubagentView | undefined }) {
  if (!calls.length) return null;
  return <div className="tool-events" role="list" aria-label="工具调用明细">
    {calls.map((call, index) => <ToolCallRow key={index} call={call} onSelectFile={onSelectFile} onOpenFile={onOpenFile} onOpenSubagent={onOpenSubagent} subagent={call.subagentId ? subagentById?.(call.subagentId) : undefined} />)}
  </div>;
});

export default ToolCallBlocks;
