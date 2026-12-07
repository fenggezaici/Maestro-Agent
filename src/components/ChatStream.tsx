/// Dumb chat stream: renders conversation turns, tool-call blocks, reasoning
/// panes and plan cards. Everything arrives as props — no IPC, no stores.
import { memo, useDeferredValue, useEffect, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from 'react';
import { BrainCircuit, ChevronDown, ChevronRight, Clock3, Copy, GitBranchPlus, Pencil, ThumbsDown, ThumbsUp, WandSparkles, Wrench } from 'lucide-react';

import type { ApprovalDecision, CommandScope, ContextCompaction, PersistedPart, PersistedReasoning, PlanCard as Plan, RunView, SubagentView, ToolCallView } from '../api/types';
import { relativeTime, type ReasoningSegment, type TimelineItem } from '../lib/conversation';
import type { UiPreferences } from '../uiPreferences';
import CollapsibleBlock from './CollapsibleBlock';
import PlanCard from './PlanCard';
import ToolCallBlocks, { ToolCallRow } from './ToolCallBlocks';
import MarkdownMessage from './MarkdownMessage';
import { compactTokens } from './SessionStats';
import { projectExecutionTimeline } from '../lib/executionTimeline';

/// 运行中的流式 markdown：useDeferredValue 让陈旧帧的全量 remark 解析被
/// React 丢弃——解析率自适应到可用算力，流式高峰期 invoke 响应与
/// lazy `import()`（架构沙盘）不再被饿死。
const DeferredMarkdownMessage = memo(function DeferredMarkdownMessage({ content, light }: { content: string; light: boolean }) {
  const deferred = useDeferredValue(content);
  return <MarkdownMessage content={deferred} light={light} />;
});
import LocalAttachments, { type LocalAttachment } from './LocalAttachments';

/// Models without `reasoning_content` emit inline <think>…</think> blocks —
/// pull them into the reasoning pane instead of the answer body.
function extractReasoning(text: string): { reasoning: string; content: string } {
  const parts: string[] = [];
  const content = text.replace(/<think>([\s\S]*?)(?:<\/think>|$)/g, (_m, inner: string) => { parts.push(inner); return ''; });
  return { reasoning: parts.join('\n'), content };
}

/// Strip tool-call narration leaked into persisted output (pre-fix runs) or
/// emitted by non-function-calling models. Keeps the intentional
/// `> 工具调用预算已用尽` note.
function cleanRunOutput(text: string): string {
  return text.replace(/(^|\n)> (?:调用工具|工具调用（?)：?(?!预算已用尽)[^\n]*/g, '$1').trimStart();
}

/// Reasoning body: the `<p>` is its own scroll container (max-height 250px).
/// Follow new tokens while streaming, but stop fighting the user the moment
/// they scroll up — resuming once they are back at the bottom.
function ReasoningText({ text, streaming }: { text: string; streaming: boolean }) {
  const ref = useRef<HTMLParagraphElement>(null);
  const stick = useRef(true);
  useLayoutEffect(() => {
    const element = ref.current;
    if (element && streaming && stick.current) element.scrollTop = element.scrollHeight;
  }, [text, streaming]);
  return <p ref={ref} onScroll={(event) => {
    const element = event.currentTarget;
    stick.current = element.scrollHeight - element.scrollTop - element.clientHeight < 24;
  }}>{text}</p>;
}

/// One thinking burst in the timeline: expanded and auto-following while it is
/// live, collapsed to a single row (`思考 · 持续了 X 秒`) once it ends.
function ReasoningNode({ segment, display }: { segment: ReasoningSegment; display: UiPreferences['reasoningDisplay'] }) {
  const active = segment.endedAt === undefined;
  const seconds = active ? 0 : Math.max(1, Math.round((segment.endedAt! - segment.startedAt) / 1000));
  const [open, setOpen] = useState(active);
  const manual = useRef(false);
  useEffect(() => {
    // A finished burst collapses unless the user explicitly toggled it.
    if (manual.current) return;
    setOpen(active);
  }, [active]);
  if (display === 'hidden') return null;
  return <div className="execution-reasoning">
    <button type="button" className="execution-row reasoning-toggle" aria-expanded={open}
      onClick={() => { manual.current = true; setOpen((value) => !value); }}>
      <BrainCircuit size={12} /><span>{active ? '思考 · 进行中…' : `思考 · ${seconds} 秒`}</span>
      {open ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
    </button>
    {open && <div className="reasoning-content execution-reasoning-body"><ReasoningText text={segment.text} streaming={active} /></div>}
  </div>;
}

/// One turn's middle work: every reasoning burst and tool call. Collapsed to a
/// single "worked for X" row by default; expands on demand and auto-collapses
/// when the run reaches a terminal state (unless the user toggled it manually).
function ExecutionGroup({ timeline, running, children }: { timeline: TimelineItem[]; running: boolean; children: ReactNode }) {
  const [open, setOpen] = useState(running);
  const manual = useRef(false);
  useEffect(() => {
    if (manual.current) return;
    setOpen(running);
  }, [running]);
  const ms = timeline.reduce((total, item) => item.kind === 'reasoning' && item.segment.endedAt !== undefined
    ? total + Math.max(0, item.segment.endedAt - item.segment.startedAt)
    : total, 0);
  const seconds = Math.max(1, Math.round(ms / 1000));
  const tools = timeline.filter((item) => item.kind === 'tool').length;
  const label = ms > 0
    ? `${seconds >= 60 ? `思考 ${Math.floor(seconds / 60)} 分 ${seconds % 60} 秒` : `思考 ${seconds} 秒`} · ${tools} 个工具`
    : `已执行 ${tools} 个工具`;
  return <div className={`execution-group ${open ? 'open' : ''}`}>
    <button type="button" className="execution-summary" aria-expanded={open}
      onClick={() => { manual.current = true; setOpen((value) => !value); }}>
      <Clock3 size={12} /><span>{label}</span><ChevronRight size={12} className="execution-chevron" />
    </button>
    {open && <div className="execution-body">{children}</div>}
  </div>;
}

/// Copy / feedback / timestamp under the final answer. Votes are local UI state
/// only — there is no feedback backend yet.
function MessageActions({ run, onCopyError }: { run: RunView; onCopyError: (message: string) => void }) {
  const [vote, setVote] = useState<'up' | 'down' | null>(null);
  const time = run.createdAt
    ? new Date(run.createdAt * 1000).toLocaleString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' })
    : '';
  return <div className="message-actions">
    <button type="button" className="message-action" aria-label={`复制回复 ${run.id}`}
      onClick={async () => { try { await navigator.clipboard.writeText(run.output); } catch { onCopyError('Cannot access clipboard'); } }}><Copy size={12} /></button>
    <button type="button" className="message-action" aria-label={`点赞回复 ${run.id}`} aria-pressed={vote === 'up'}
      onClick={() => setVote((value) => value === 'up' ? null : 'up')}><ThumbsUp size={12} /></button>
    <button type="button" className="message-action" aria-label={`点踩回复 ${run.id}`} aria-pressed={vote === 'down'}
      onClick={() => setVote((value) => value === 'down' ? null : 'down')}><ThumbsDown size={12} /></button>
    {time && <span className="message-actions-time">{time}</span>}
  </div>;
}

const greeting = () => { const hour = new Date().getHours(); return hour < 6 ? '夜深了' : hour < 12 ? '早上好' : hour < 14 ? '中午好' : hour < 18 ? '下午好' : '晚上好'; };

const CARD_STATUS: Record<RunView['status'], string> = { running: '进行中', completed: '已完成', cancelled: '已停止', failed: '失败' };

/// Dark preview card for one turn: role badges, relative time, prompt and
/// answer snippets, plus the last tool call. Rendered next to the rail.
function TurnCard({ run, calls, preview }: { run: RunView; calls: ToolCallView[]; preview: boolean }) {
  const answer = cleanRunOutput(extractReasoning(run.output || '').content).trim();
  const lastTool = calls[calls.length - 1]?.tool;
  return <>
    <div className="turn-card-head">
      <span className="turn-role user">You</span>
      <span className="turn-arrow">→</span>
      <span className="turn-role agent">Maestro</span>
      <span className="turn-time">{preview ? '示例' : relativeTime(run.createdAt)}</span>
    </div>
    <p className="turn-summary">{run.prompt || '（无提问）'}</p>
    {answer && <p className="turn-answer">{answer}</p>}
    <div className="turn-card-foot">
      <span className={`turn-state ${run.status}`}>{CARD_STATUS[run.status]}</span>
      {lastTool && <span className="turn-tool"><Wrench size={10} />{lastTool}</span>}
    </div>
  </>;
}

/// Persisted parts map 1:1 to the live timeline, so replay uses the exact same
/// renderer (and therefore the exact same interleaving) as a live run.
function partsToTimeline(parts?: PersistedPart[]): TimelineItem[] | undefined {
  if (!parts?.length) return undefined;
  return parts.map((part) => part.kind === 'reasoning'
    ? { kind: 'reasoning', segment: { text: part.text ?? '', startedAt: part.startedAt, ...(part.endedAt == null ? {} : { endedAt: part.endedAt }) } }
    : part.kind === 'tool'
      ? { kind: 'tool', index: part.index ?? 0 }
      : { kind: 'content', text: part.text ?? '' });
}

const ChatStream = memo(function ChatStream({ historyRef, onScroll, runs, loadingSession, detailTools, detailReasoning, detailParts, liveTools, liveTimeline, plans, reasoningDisplay, theme, preview, messageAttachments, pending, onCopyError, onReviewPlan, onImplementPlan, onRevisePlan, onSelectFile, onEditPrompt, onForkRun, onJumpToTurn, onOpenFile, onResolveApproval, onOpenSubagent, subagentById, runFooter, compactions = [] }: {
  historyRef: RefObject<HTMLDivElement | null>;
  onScroll: () => void;
  runs: RunView[];
  loadingSession: boolean;
  detailTools: ToolCallView[] | undefined;
  detailReasoning?: Record<number, PersistedReasoning[]>;
  detailParts?: Record<number, PersistedPart[]>;
  liveTools?: Record<number, ToolCallView[]>;
  liveTimeline?: Record<number, TimelineItem[]>;
  plans: Plan[];
  reasoningDisplay: UiPreferences['reasoningDisplay'];
  theme: string;
  preview: boolean;
  messageAttachments: Record<number, LocalAttachment[]>;
  pending: boolean;
  onCopyError: (message: string) => void;
  onReviewPlan: (id: number) => void;
  onImplementPlan: (plan: Plan) => void;
  onRevisePlan: (plan: Plan, feedback: string) => boolean | Promise<boolean>;
  onSelectFile?: (path: string) => void;
  onEditPrompt?: (text: string) => void;
  onForkRun?: (run: RunView) => void;
  onJumpToTurn?: (runId: number) => void;
  onOpenFile?: (path: string) => void;
  onOpenSubagent?: (id: string) => void;
  subagentById?: (id: string) => SubagentView | undefined;
  onResolveApproval?: (runId: number, decision: ApprovalDecision, commandScope?: CommandScope, feedback?: string) => void;
  runFooter?: (run: RunView) => ReactNode;
  compactions?: ContextCompaction[];
}) {
  const railRef = useRef<HTMLElement>(null);
  const [activeRunId, setActiveRunId] = useState<number | null>(null);
  const [card, setCard] = useState<{ runId: number; top: number } | null>(null);
  const [flashRunId, setFlashRunId] = useState<number | null>(null);
  const flashTimer = useRef<number | undefined>(undefined);
  const turnKey = runs.map((run) => run.id).join(',');

  const showCard = (runId: number, element: HTMLElement) => {
    const shell = element.closest('.chat-history-shell');
    const shellRect = shell?.getBoundingClientRect();
    const rect = element.getBoundingClientRect();
    const top = shellRect
      ? Math.max(8, Math.min(rect.top - shellRect.top + rect.height / 2 - 36, shellRect.height - 130))
      : 0;
    setCard({ runId, top });
  };

  const flashTurn = (runId: number) => {
    setFlashRunId(runId);
    if (flashTimer.current) window.clearTimeout(flashTimer.current);
    flashTimer.current = window.setTimeout(() => setFlashRunId(null), 1200);
  };

  useEffect(() => () => { if (flashTimer.current) window.clearTimeout(flashTimer.current); }, []);

  // Current turn = the last one whose top has crossed the viewport top.
  useEffect(() => {
    const root = historyRef.current;
    if (!root || !turnKey) return;
    let frame = 0;
    const update = () => {
      const rootTop = root.getBoundingClientRect().top;
      const nodes = root.querySelectorAll<HTMLElement>('[data-turn-id]');
      let active: number | null = null;
      // 触底时最后一轮直接认领指示器：较短的最新轮其顶部不一定越过下方
      // +48px spy 阈值，否则刻度永远停在倒数第二个（scroll-spy bottom-snap）。
      const atBottom = root.scrollHeight - root.scrollTop - root.clientHeight < 48;
      if (atBottom && nodes.length) {
        active = Number(nodes[nodes.length - 1].dataset.turnId);
      } else {
        for (const node of nodes) {
          if (node.getBoundingClientRect().top <= rootTop + 48) active = Number(node.dataset.turnId);
          else break;
        }
        if (active === null && nodes.length) active = Number(nodes[0].dataset.turnId);
      }
      setActiveRunId((current) => (current === active ? current : active));
    };
    const handleScroll = () => {
      if (frame) return;
      frame = requestAnimationFrame(() => { frame = 0; update(); });
    };
    update();
    root.addEventListener('scroll', handleScroll, { passive: true });
    return () => {
      if (frame) cancelAnimationFrame(frame);
      root.removeEventListener('scroll', handleScroll);
    };
  }, [historyRef, turnKey]);

  // Keep the active tick visible when a long conversation scrolls.
  useEffect(() => {
    const rail = railRef.current;
    const active = rail?.querySelector<HTMLElement>('[aria-current="location"]');
    if (!rail || !active) return;
    const top = active.offsetTop;
    const bottom = top + active.offsetHeight;
    if (top < rail.scrollTop) rail.scrollTop = top;
    else if (bottom > rail.scrollTop + rail.clientHeight) rail.scrollTop = bottom - rail.clientHeight;
  }, [activeRunId]);

  return <div className={`chat-history-shell ${runs.length > 1 ? 'has-rail' : ''}`}>
    {runs.length > 1 && <>
      <nav ref={railRef} className="chat-turn-rail" aria-label="对话轮次导航">
        {runs.map((run, index) => <button key={run.id} type="button" className="chat-turn-tick"
          aria-current={activeRunId === run.id ? 'location' : undefined}
          aria-label={`跳转到第 ${index + 1} 轮：${run.prompt.replace(/\s+/g, ' ').slice(0, 80)}`}
          onMouseEnter={(event) => showCard(run.id, event.currentTarget)}
          onMouseLeave={() => setCard(null)}
          onFocus={(event) => showCard(run.id, event.currentTarget)}
          onBlur={() => setCard(null)}
          onClick={() => { flashTurn(run.id); onJumpToTurn?.(run.id); }}><span aria-hidden="true" /></button>)}
      </nav>
      {card && (() => {
        const run = runs.find((item) => item.id === card.runId);
        if (!run) return null;
        const calls = liveTools?.[run.id] ?? (detailTools ?? []).filter((call) => call.runId === run.id);
        return <div className="turn-hover-card" role="tooltip" style={{ top: card.top }}>
          <span className="turn-card-arrow" aria-hidden="true" />
          <TurnCard run={run} calls={calls} preview={preview} />
        </div>;
      })()}
    </>}
    <div ref={historyRef} className="chat-history" aria-label="对话消息" onScroll={onScroll}>
      <div className="chat-history-inner">
        {runs.length === 0 && <div className="conversation-welcome"><span className="welcome-icon"><WandSparkles size={27} strokeWidth={1.2} /></span><h3>{greeting()}，要不要先休息一下？</h3><p>或者告诉我你想构建什么，我会先规划，再提交可审查的变更。</p><div className="welcome-suggestions">重构模块<span>·</span>排查问题<span>·</span>审查代码</div></div>}
        {loadingSession && runs.length === 0 && <p className="loading-note">正在加载会话…</p>}
        {runs.map((run) => <section key={run.id} className={`conversation-turn ${flashRunId === run.id ? 'turn-flash' : ''}`} data-turn-id={run.id} aria-label={`对话轮次 ${run.id}`}>
          <div className="user-message-group">
            <article className="user-message"><div className="message-meta"><span className="user-avatar">Y</span><strong>You</strong><span>{preview ? '11:42 AM' : `#${run.id}`}</span></div><p>{run.prompt}</p><LocalAttachments items={messageAttachments[run.id] ?? []} sent /></article>
            <div className="user-message-actions">
              <button type="button" className="message-action" aria-label={`复制用户消息 ${run.id}`} onClick={async () => { try { await navigator.clipboard.writeText(run.prompt); } catch { onCopyError('Cannot access clipboard'); } }}><Copy size={12} /></button>
              {onEditPrompt && <button type="button" className="message-action" aria-label={`编辑用户消息 ${run.id}`} onClick={() => onEditPrompt(run.prompt)}><Pencil size={12} /></button>}
              {onForkRun && run.status !== 'running' && <button type="button" className="message-action" aria-label={`从此处分叉 ${run.id}`} title="从此处分叉" onClick={() => onForkRun(run)}><GitBranchPlus size={12} /></button>}
            </div>
          </div>
        {(() => {
          const { reasoning: inlineReasoning, content } = extractReasoning(run.output || '');
          const body = cleanRunOutput(content);
          const liveCalls = liveTools?.[run.id] ?? [];
          const calls = liveCalls.length ? liveCalls : (detailTools ?? []).filter((call) => call.runId === run.id);
          const timeline = liveTimeline?.[run.id] ?? partsToTimeline(detailParts?.[run.id]);
          // Historical runs have no persisted segmentation: fall back to the
          // audit tool list plus one inline-thinking block.
          return <>
            {timeline?.length
              ? (() => {
                const rows = projectExecutionTimeline(timeline, run.status);
                const timelineHasContent = timeline.some((item) => item.kind === 'content');
                const MD = run.status === 'running' ? DeferredMarkdownMessage : MarkdownMessage;
                return <>
                  {rows.map((row) => row.kind === 'content'
                    ? <div key={row.key} aria-label={`回复内容 ${run.id}`} aria-busy={run.status === 'running'} className="agent-copy"><MD content={row.text} light={theme === 'light'} /></div>
                    : row.kind === 'steering'
                      ? <article key={row.key} className="user-message steering-message" aria-label={`插话 ${run.id}`}><div className="message-meta"><span className="user-avatar">Y</span><strong>You</strong><span className="steering-badge">插话</span></div><p>{row.text}</p></article>
                      : <ExecutionGroup key={row.key} timeline={row.items} running={row.running}>
                          {row.items.map((item, itemIndex) => {
                            if (item.kind === 'reasoning') return <ReasoningNode key={`r${itemIndex}`} segment={item.segment} display={reasoningDisplay} />;
                            if (item.kind === 'content') {
                              const activeContent = row.running && itemIndex === row.items.length - 1;
                              return <div key={`c${itemIndex}`} aria-label={activeContent ? `回复内容 ${run.id}` : undefined} aria-busy={activeContent || undefined} className="agent-copy execution-content"><MD content={item.text} light={theme === 'light'} />{activeContent && <span aria-hidden="true" className="typing-cursor" />}</div>;
                            }
                            const call = item.kind === 'tool' ? (liveCalls[item.index] ?? calls[item.index]) : undefined;
                            return call ? <div key={`t${itemIndex}`} className="tool-events" role="list" aria-label="工具调用明细"><ToolCallRow call={call} onSelectFile={onSelectFile} onOpenFile={onOpenFile} onResolveApproval={onResolveApproval} onOpenSubagent={onOpenSubagent} subagent={call.subagentId ? subagentById?.(call.subagentId) : undefined} /></div> : null;
                          })}
                        </ExecutionGroup>)}
                  {!timelineHasContent && (body !== '' || run.status !== 'running') &&
                    <div aria-label={`回复内容 ${run.id}`} aria-busy={run.status === 'running'} className="agent-copy"><MD content={body || '无输出'} light={theme === 'light'} />{run.status === 'running' && <span aria-hidden="true" className="typing-cursor" />}</div>}
                </>;
              })()
              : <>
                {(calls.length > 0 || (detailReasoning?.[run.id]?.length ?? 0) > 0) && (() => {
                  // Historical runs have no persisted segmentation, but replay
                  // must still fold reasoning/tool rows like the live layout instead of
                  // dumping every call as a flat list.
                  const segments = detailReasoning?.[run.id] ?? [];
                  const items: TimelineItem[] = [
                    ...segments.map((segment) => ({
                      kind: 'reasoning' as const,
                      segment: { text: segment.text, startedAt: segment.startedAt, ...(segment.endedAt == null ? {} : { endedAt: segment.endedAt }) },
                    })),
                    ...calls.map((_, index) => ({ kind: 'tool' as const, index })),
                  ];
                  return <ExecutionGroup timeline={items} running={false}>
                    {segments.map((segment, index) => <ReasoningNode key={`r${index}`} segment={{ text: segment.text, startedAt: segment.startedAt, ...(segment.endedAt == null ? {} : { endedAt: segment.endedAt }) }} display={reasoningDisplay} />)}
                    {calls.map((call, index) => <div key={`t${index}`} className="tool-events" role="list" aria-label="工具调用明细">
                      <ToolCallRow call={call} onSelectFile={onSelectFile} onOpenFile={onOpenFile} onOpenSubagent={onOpenSubagent} subagent={call.subagentId ? subagentById?.(call.subagentId) : undefined} />
                    </div>)}
                  </ExecutionGroup>;
                })()}
                {inlineReasoning && reasoningDisplay !== 'hidden' &&
                  <CollapsibleBlock title="思考" icon={<BrainCircuit size={13} />} contentClass="reasoning-content"><ReasoningText text={inlineReasoning} streaming={false} /></CollapsibleBlock>}
              </>}
            {!timeline?.length && (body !== '' || run.status !== 'running') &&
              <div aria-label={`回复内容 ${run.id}`} aria-busy={run.status === 'running'} className="agent-copy">{(() => { const MD = run.status === 'running' ? DeferredMarkdownMessage : MarkdownMessage; return <MD content={body || '无输出'} light={theme === 'light'} />; })()}{run.status === 'running' && <span aria-hidden="true" className="typing-cursor" />}</div>}
            {body !== '' && <MessageActions run={run} onCopyError={onCopyError} />}
          </>;
        })()}
        <article aria-label={`Agent 回复 ${run.id}`} className="agent-message">
          {run.error && <p className="error-message">{run.error}</p>}
          {plans.filter((plan) => plan.runId === run.id).map((plan) => <PlanCard key={plan.id} plan={plan} preview={preview} canDecide={!preview && run.status === 'completed'} pending={pending} onReview={onReviewPlan} onImplement={(target) => { if (!preview) onImplementPlan(target); }} onRevise={(target, feedback) => preview ? false : onRevisePlan(target, feedback)} />)}
        </article>
        {runFooter?.(run)}
      </section>)}
      {compactions.map((item) => <div className={`context-compaction-row ${item.status}`} key={item.operationId}>
        <strong>上下文已压缩（{item.trigger === 'auto' ? '自动' : '手动'}）</strong>
        <span>{compactTokens(item.preTokens)} → {item.postTokens ? compactTokens(item.postTokens) : '…'}</span>
        {item.status === 'running' && <span className="context-compaction-status">进行中…</span>}
        {item.status === 'failed' && <span className="context-compaction-status">失败</span>}
        {item.status === 'interrupted' && <span className="context-compaction-status">已中断</span>}
        {item.summary && <details><summary>查看摘要</summary><pre>{item.summary}</pre></details>}
      </div>)}
      </div>
    </div>
  </div>;
});

export default ChatStream;
