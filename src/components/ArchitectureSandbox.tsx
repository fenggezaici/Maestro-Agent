/// 架构沙盘：可视化规则编排（Node Graph）。
/// Trigger → Requirement / Restriction / Extension(Skill·MCP·Plugin) → Action
/// 组成 DAG，序列化为 `.maestro/graph_rules.json` 由 Rust 在工具执行前权威拦截。
import { memo, useCallback, useEffect, useMemo, useRef, useState, type DragEvent, type PointerEvent as ReactPointerEvent } from 'react';
import {
  Background, BackgroundVariant, BaseEdge, Controls, Handle, MiniMap, Panel, Position,
  ReactFlow, ReactFlowProvider, SelectionMode, addEdge, applyEdgeChanges, applyNodeChanges,
  getBezierPath, useEdgesState, useNodesState, useReactFlow,
  type Connection, type Edge, type EdgeProps, type FinalConnectionState,
  type Node, type NodeChange, type NodeProps, type EdgeChange, type XYPosition,
} from '@xyflow/react';
import '@xyflow/react/dist/style.css';
import {
  ArrowLeft, BookOpenCheck, Bot, ChevronDown, CircleAlert, FileCode2, Flag,
  Layers, ListChecks, ListTree, Network, Pause, Play, Plus, Puzzle, Save, ShieldAlert, Sparkles, WandSparkles,
} from 'lucide-react';
import { architectureApi, type ArchitectureGraph, type ExtensionData, type ExtensionKind, type GateMode, type GateTiming, type GraphNodeData, type SatisfyScope, type TriggerAction } from '../api/architecture';
import { listAgentsApi, type AgentDefinition } from '../api/agents';
import type { ArchitectureTrace } from '../api/types';
import type { ExtensionsController } from '../hooks/useExtensions';
import {
  ACTION_LABELS, NODE_LABELS, SANDBOX_TEMPLATES, SQUAD_NODE_KINDS, createExtensionNode, createNode,
  deserializeGraph, edgeTone, isConnectionAllowed, isSquadConnectionAllowed, layoutSquadTree,
  nextSquadName, nodeSummary, remapIds, sampleGraph, squadSkeleton,
  serializeGraph, traceNodeStatus, effectiveAfterSet, validateDraft, autoActionMessage, type KnownExtensions, type NodeKind,
  type SandboxTemplate, type TraceStatus,
} from '../lib/architectureGraph';
import {
  buildLibraryItems, detailForExtension, filterLibrary, libraryTree, readRecentIds,
  recordRecentId, treeLeafCount, type LibraryItem, type LibrarySection, type LibraryTreeGroup, type PendingConnection,
} from '../lib/nodeLibrary';
import NodeLibrary, { ItemHint } from './NodeLibrary';
import { sandboxFixtureExtensions } from './workbenchMock';
import ConfirmDialog from './ConfirmDialog';
import { Choice } from './ui';

type SandboxNodeData = { nodeType: NodeKind; traceStatus?: TraceStatus } & Record<string, unknown>;
type SandboxNode = Node<SandboxNodeData, 'maestro'>;
type SandboxEdge = Edge;

const KNOWN_TOOLS = [
  'read_file', 'read_files', 'list_files', 'grep_files', 'repo_map', 'semantic_search',
  'write_file', 'apply_patch', 'run_command', 'update_plan', 'load_skill',
  'spawn_subagent', 'load_agent', 'web_search', 'web_fetch', 'use_skill', 'ask_user',
];

const KIND_ICON: Record<NodeKind, typeof Flag> = {
  trigger: Flag,
  requirement: BookOpenCheck,
  restriction: ShieldAlert,
  action: CircleAlert,
  extension: Puzzle,
  subagent: Bot,
  squad: Network,
};

const STATUS_LABEL: Record<TraceStatus, string> = {
  matched: '命中', passed: '已通过', optional: '可选', failed: '未通过', blocked: '已拦截',
  pending: '待验收', reminded: '已提醒',
};

// ---- 自定义节点 -----------------------------------------------------------------

// memo：displayNodes 的 data 经 WeakMap 保持引用稳定，拖动中只有被拖节点的
// position props 变化触发重渲染——未拖节点整棵跳过重绘。
const MaestroNode = memo(function MaestroNode({ data, selected }: NodeProps<SandboxNode>) {
  const kind = data.nodeType as NodeKind;
  const summary = nodeSummary({ id: '', type: kind, position: { x: 0, y: 0 }, data } as never);
  const status = data.traceStatus as TraceStatus | undefined;
  const ext = data.extension as ExtensionData | undefined;
  // 有效时机：注入的 effectiveAfter（含 pass 边继承）优先于节点自身字段。
  const rawAfter = kind === 'requirement'
    ? data.timing === 'after'
    : kind === 'extension' && ext?.timing === 'after';
  const isAfter = (data.effectiveAfter as boolean | undefined) ?? rawAfter;
  // raw 未设时机但有效 after → 徽标标注「继承」，让用户看清明细。
  const inherited = isAfter && !(kind === 'requirement' ? data.timing : ext?.timing);
  const insideSquad = Boolean(data.insideSquad);
  const title = kind === 'extension'
    ? `${ext?.kind === 'skill' ? '📜' : ext?.kind === 'mcp' ? '🧩' : '🔌'} ${ext?.name || ext?.target || NODE_LABELS.extension}`
    : kind === 'trigger' ? `⚡ ${NODE_LABELS.trigger}`
    : kind === 'requirement' ? (isAfter ? '📋 事后要求' : `📋 ${NODE_LABELS.requirement}`)
    : kind === 'restriction' ? `🚧 ${NODE_LABELS.restriction}`
    : kind === 'subagent'
      ? insideSquad ? `🤖 ${String(data.agent ?? '') || '成员'}${data.requirement === 'optional' ? ' · 可选' : ''}` : `🤖 ${String(data.agent ?? '') || NODE_LABELS.subagent}`
    : kind === 'squad' ? `🏰 ${String(data.squad ?? '') || NODE_LABELS.squad}` : `⛔ ${NODE_LABELS.action}`;
  const Icon = KIND_ICON[kind];
  const hasTarget = kind !== 'trigger';
  const squadMeta = data.squadMeta as { members: number } | undefined;
  const stageNumber = data.stage as number | undefined;
  const stageBadge = insideSquad && kind === 'subagent' && typeof stageNumber === 'number';
  const extDetail = detailForExtension(ext);
  const node = (
    <div className={`maestro-node kind-${kind} ${isAfter ? 'timing-after' : ''} ${selected ? 'selected' : ''} ${status ? `trace-${status}` : ''}`}>
      {hasTarget && <Handle id="in" type="target" position={Position.Left} className="maestro-handle in" />}
      <div className="maestro-node-head">
        <Icon size={13} className="maestro-node-icon" />
        <span className="maestro-node-title">{title}</span>
      </div>
      {/* 徽标独立成行：head 右侧是 pass/fail 出口标签的绝对定位区，避免重叠。 */}
      {(isAfter || status || stageBadge) && (
        <div className="maestro-node-badges">
          {isAfter && <span className="maestro-node-timing">{inherited ? '事后·继承' : '事后'}</span>}
          {stageBadge && <span className="maestro-node-timing">阶段 {stageNumber}{data.verdictGate ? ' · 门禁' : ''}</span>}
          {status && <span className={`maestro-node-status status-${status}`}>{STATUS_LABEL[status]}</span>}
        </div>
      )}
      <div className="maestro-node-body">{summary}</div>
      {kind === 'squad' && (
        <div className="maestro-node-squadmeta">
          {squadMeta ? `${squadMeta.members} 名成员 · 双击进入编排` : '双击进入编排'}
        </div>
      )}
      {kind === 'trigger' && <Handle id="out" type="source" position={Position.Right} className="maestro-handle out" />}
      {/* 军团内：成员只有 dispatch 派发出口；扩展只有 pass 装配出口。 */}
      {insideSquad && kind === 'subagent' && <>
        <Handle id="dispatch" type="source" position={Position.Right} className="maestro-handle dispatch" style={{ top: '62%' }} />
        <span className="maestro-handle-tag tag-dispatch" style={{ top: '54%' }}>派发</span>
      </>}
      {insideSquad && kind === 'extension' && <>
        <Handle id="pass" type="source" position={Position.Right} className="maestro-handle pass" style={{ top: '62%' }} />
        <span className="maestro-handle-tag tag-pass" style={{ top: '54%' }}>装配</span>
      </>}
      {!insideSquad && kind !== 'trigger' && kind !== 'action' && kind !== 'subagent' && kind !== 'squad' && <>
        <Handle id="pass" type="source" position={Position.Right} className="maestro-handle pass" style={{ top: '32%' }} />
        <span className="maestro-handle-tag tag-pass" style={{ top: '24%' }}>通过</span>
        {(kind !== 'extension' || ext?.requirement !== 'optional') && <>
          <Handle id="fail" type="source" position={Position.Right} className="maestro-handle fail" style={{ top: '76%' }} />
          <span className="maestro-handle-tag tag-fail" style={{ top: '68%' }}>未通过</span>
        </>}
      </>}
    </div>
  );
  // 扩展节点 hover 出详情卡；详情经 extensionHints 反查，不写入序列化数据。
  return kind === 'extension' ? <ItemHint title={title} detail={extDetail} side="top">{node}</ItemHint> : node;
});

// ---- 自定义边：贝塞尔 + 语义色 + 执行高亮动画 ---------------------------------------

const MaestroEdge = memo(function MaestroEdge({ id, sourceX, sourceY, targetX, targetY, sourcePosition, targetPosition, data, selected }: EdgeProps) {
  const [path] = getBezierPath({ sourceX, sourceY, targetX, targetY, sourcePosition, targetPosition });
  const tone = (data?.tone as 'fail' | 'warn' | 'default' | undefined) ?? 'default';
  const active = Boolean(data?.active);
  return <>
    <BaseEdge id={id} path={path} className={`maestro-edge edge-${tone} ${selected ? 'selected' : ''}`} />
    {active && <circle r="3.5" className={`maestro-edge-dot dot-${tone}`}><animateMotion dur="1.6s" path={path} repeatCount="indefinite" /></circle>}
  </>;
});

const nodeTypes = { maestro: MaestroNode };
const edgeTypes = { maestro: MaestroEdge };
const DND_MIME = 'application/maestro-node';
// ReactFlow 静态 props 提为模块常量——内联对象/数组每渲染新建会让 RF 内部
// store 反复 set（拖动帧尤其敏感）。
const PAN_ON_DRAG: number[] = [1, 2];
const DEFAULT_EDGE_OPTIONS = { type: 'maestro' } as const;
const PRO_OPTIONS = { hideAttribution: true } as const;

// ---- 物料区卡片（LibraryItem 驱动：指针拖拽 + 点击双通道） -------------------------
// 说明：不用 HTML5 DnD——`.workbench` 的 CSS zoom（fontScale）会让 Chromium/WebView2
// 的 dragstart 命中检测失效；改为 pointerdown/move/up 自实现拖拽，坐标系自洽。

interface CardDrag {
  x: number; y: number; pointerId: number; active: boolean;
}

// memo：物料树在 SandboxInner 每帧重渲染（含拖动帧）中是最大 DOM 块——
// entry/onPlace 引用稳定时跳过整卡（含 Radix Tooltip 三层）重渲染。
const PaletteCard = memo(function PaletteCard({ entry, compact, onPlace }: {
  entry: LibraryItem;
  compact?: boolean;
  onPlace: (entry: LibraryItem, client?: { x: number; y: number }) => void;
}) {
  const ext = entry.extension;
  const swatch = ext ? `ext-${ext.kind}` : entry.nodeKind;
  const drag = useRef<CardDrag | null>(null);
  const [ghost, setGhost] = useState<{ x: number; y: number } | null>(null);

  const onPointerDown = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== 0 || entry.disabled) return;
    drag.current = { x: event.clientX, y: event.clientY, pointerId: event.pointerId, active: false };
    event.currentTarget.setPointerCapture(event.pointerId);
  };
  const onPointerMove = (event: ReactPointerEvent<HTMLDivElement>) => {
    const state = drag.current;
    if (!state || event.pointerId !== state.pointerId) return;
    if (!state.active && Math.hypot(event.clientX - state.x, event.clientY - state.y) > 6) state.active = true;
    if (state.active) setGhost({ x: event.clientX, y: event.clientY });
  };
  const onPointerUp = (event: ReactPointerEvent<HTMLDivElement>) => {
    const state = drag.current;
    if (!state || event.pointerId !== state.pointerId) return;
    drag.current = null;
    setGhost(null);
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
    if (!state.active) {
      onPlace(entry);
      return;
    }
    // ghost 是 pointer-events:none，elementFromPoint 返回真实落点元素。
    const overPane = document.elementFromPoint(event.clientX, event.clientY)?.closest('.react-flow');
    if (overPane) onPlace(entry, { x: event.clientX, y: event.clientY });
  };

  // 拖拽/点击提示并入详情卡 usage；禁用原因在 meta 之外单独置灰显示。
  const hintDetail = entry.disabled
    ? { ...entry.detail, usage: entry.disabled }
    : entry.detail;
  return (
    <>
      <ItemHint title={entry.title} detail={hintDetail} open={ghost ? false : undefined}>
        <div className={`palette-card palette-${swatch} ${compact ? 'compact' : ''} ${entry.disabled ? 'disabled' : ''} ${ghost ? 'dragging' : ''}`}
          onPointerDown={onPointerDown} onPointerMove={onPointerMove} onPointerUp={onPointerUp}
          onPointerCancel={() => { drag.current = null; setGhost(null); }}>
          {entry.badge && <span className="palette-badge">{entry.badge}</span>}
          <span className="palette-card-title">{entry.title}</span>
          {!compact && entry.subtitle && <span className="palette-card-sub">{entry.subtitle}</span>}
          <span className="palette-card-add" aria-hidden>＋</span>
        </div>
      </ItemHint>
      {ghost && (
        <div className={`palette-drag-ghost palette-${swatch}`} style={{ left: ghost.x + 10, top: ghost.y - 14 }} aria-hidden>
          {entry.title}
        </div>
      )}
    </>
  );
});

/// 左侧分类树：顶层组恒展开；子文件夹叶子 >8 时默认折叠；子文件夹内用紧凑单行卡。
const PaletteTree = memo(function PaletteTree({ group, depth, onPlace }: {
  group: LibraryTreeGroup; depth: number; onPlace: (entry: LibraryItem, client?: { x: number; y: number }) => void;
}) {
  const count = treeLeafCount(group);
  if (count === 0) return null;
  return (
    <details className={`palette-tree depth-${depth}`} open={depth === 0 || count <= 8} data-cat={depth === 0 ? group.label : undefined}>
      <summary className="palette-heading">
        <span className="palette-heading-label">{group.label}</span><em className="palette-count">{count}</em>
      </summary>
      {group.children.map((child) => <PaletteTree key={child.label} group={child} depth={depth + 1} onPlace={onPlace} />)}
      {group.items.map((entry) => <PaletteCard key={entry.id} entry={entry} compact={depth > 0} onPlace={onPlace} />)}
    </details>
  );
});

/// 左侧物料栏整体：抽出 memo——拖动帧 props（query/tree/results/onPlace）全部
/// 引用稳定，~数百张 Tooltip 卡整块跳过重渲染（回归前每帧全量 diff 的卡顿源）。
const PaletteSidebar = memo(function PaletteSidebar({ query, onQuery, tree, results, onPlace }: {
  query: string;
  onQuery: (value: string) => void;
  tree: LibraryTreeGroup[];
  results: LibrarySection[] | null;
  onPlace: (entry: LibraryItem, client?: { x: number; y: number }) => void;
}) {
  return <aside className="sandbox-palette">
    <div className="palette-search">
      <input value={query} onChange={(event) => onQuery(event.target.value)}
        placeholder="筛选节点…" aria-label="筛选节点" />
      {query && <button type="button" onClick={() => onQuery('')} aria-label="清空筛选">×</button>}
    </div>
    {results ? (
      <div className="palette-section">
        {results.map((section) => (
          <div key={section.label}>
            <p className="palette-heading">{section.label}</p>
            {section.items.map((entry) => <PaletteCard key={entry.id} entry={entry} onPlace={onPlace} />)}
          </div>
        ))}
        {results.every((section) => section.items.length === 0) && (
          <p className="palette-empty">没有匹配的节点</p>
        )}
      </div>
    ) : (
      tree.map((group) => <PaletteTree key={group.label} group={group} depth={0} onPlace={onPlace} />)
    )}
    <p className="palette-tip">双击画布或按 Tab 打开节点库；把连线拖到空白处可搜索接入节点。</p>
  </aside>;
});

// ---- 属性面板 -----------------------------------------------------------------

function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return <label className="prop-field"><span className="prop-label">{label}</span>{children}</label>;
}

// memo 自定义比较：拖动已选中节点时每帧 node 引用变（position）但 data 不变，
// upstream 数组重建但元素 data 引用不变——按 id+data 比较可整面板跳过重渲染。
const sameUpstream = (a?: SandboxNode[], b?: SandboxNode[]) =>
  (a?.length ?? 0) === (b?.length ?? 0)
  && (a ?? []).every((node, i) => node.id === b![i].id && node.data === b![i].data);
const PropertyPanel = memo(function PropertyPanel({ node, known, effectiveAfter, upstream, insideSquad, onChange, onDelete }: {
  node: SandboxNode;
  known: KnownExtensions;
  /** 节点当前的有效时机是否为事后（含 pass 边继承，供提示行显示）。 */
  effectiveAfter: boolean;
  /** 全部入边来源节点（fail 优先；Action 预览 merge 派生文案用）。 */
  upstream?: SandboxNode[];
  /** 当前画布是否在军团子沙盘内（成员节点多出必选开关、提示文案换装配语境）。 */
  insideSquad?: boolean;
  onChange: (id: string, patch: Partial<SandboxNodeData>) => void;
  onDelete: (id: string) => void;
}) {
  const data = node.data;
  const set = (patch: Partial<SandboxNodeData>) => onChange(node.id, patch);
  const setExt = (patch: Partial<ExtensionData>) =>
    set({ extension: { ...(data.extension as ExtensionData), ...patch } });

  const ext = data.extension as ExtensionData | undefined;
  const stageNumber = data.stage as number | undefined;
  const mcpServer = ext?.kind === 'mcp' ? known.servers.find((item) => item.name === ext.target) : undefined;

  return (
    <div className="prop-panel">
      <header className="prop-head">
        <span className={`prop-kind kind-${data.nodeType}`}>{NODE_LABELS[data.nodeType as NodeKind]}</span>
        <span className="prop-id">{node.id}</span>
      </header>

      {data.nodeType === 'trigger' && <>
        <Field label="动作">
          <Choice label="触发动作" value={String(data.action ?? 'modify')} onChange={(v) => set({ action: v as TriggerAction })}
            options={(Object.keys(ACTION_LABELS) as TriggerAction[]).map((a) => ({ value: a, label: ACTION_LABELS[a] }))} />
        </Field>
        <Field label={data.action === 'prompt' ? '用户输入关键词' : data.action === 'network' ? '域名子串' : '目标路径 / 命令子串'}>
          <input className="prop-input" value={String(data.targetDir ?? '')}
            placeholder={data.action === 'prompt' ? '如：重构 / UI / 数据库；留空 = 任意输入' : data.action === 'network' ? '如：docs.rs；留空 = 任意网络访问' : 'src/ui、docs；command 填子串；留空 = 任意'}
            onChange={(e) => set({ targetDir: e.target.value })} />
        </Field>
        {data.action === 'prompt' && (
          <p className="prop-note">命中后该链对本轮 Run 的全部工具调用生效。</p>
        )}
      </>}

      {data.nodeType === 'requirement' && <>
        <Field label="要求工具">
          <input className="prop-input" list="maestro-tool-names" value={String(data.toolName ?? '')} placeholder="read_file / mcp__server__tool"
            onChange={(e) => set({ toolName: e.target.value || undefined })} />
        </Field>
        <Field label={data.toolName === 'spawn_subagent' ? '要求类型（agent/军团名）' : '要求路径（可选）'}>
          <input className="prop-input" value={String(data.targetFile ?? '')}
            placeholder={data.toolName === 'spawn_subagent' ? 'explore / research-team；留空 = 任意派发' : 'docs/architecture.md'}
            onChange={(e) => set({ targetFile: e.target.value || undefined })} />
        </Field>
        {data.toolName === 'spawn_subagent' && (
          <p className="prop-note">匹配 spawn_subagent 的 type 参数。提示：直接把触发器/条件连线到子智能体或军团节点，即可声明「必须先派发」。</p>
        )}
        <label className="prop-check">
          <input type="checkbox" checked={Boolean(data.updatePlan)}
            onChange={(e) => set({ updatePlan: e.target.checked || undefined })} />
          要求先调用 update_plan
        </label>
        <Field label="满足范围">
          <Choice label="满足范围" value={String(data.scope ?? 'session')} onChange={(v) => set({ scope: v as SatisfyScope })}
            options={[
              { value: 'session', label: '会话级（一次满足）' },
              { value: 'run', label: '每轮运行重新满足' },
              { value: 'each', label: '每次触发重新满足' },
            ]} />
        </Field>
        <Field label="时机">
          <Choice label="时机" value={String(data.timing ?? 'follow')} onChange={(v) => {
            if (v === 'follow') {
              set({ timing: undefined, mode: undefined });
              return;
            }
            const timing = v as GateTiming;
            set({ timing, ...(timing !== 'after' ? { mode: undefined } : {}) });
          }} options={[
            { value: 'follow', label: '跟随上游（默认）' },
            { value: 'before', label: '事前（固定）' },
            { value: 'after', label: '事后验收' },
          ]} />
        </Field>
        {!data.timing && effectiveAfter && (
          <p className="prop-note">当前继承上游「事后」语义：本节点也是验收义务。选「事前」可固定为事前。</p>
        )}
        {data.timing === 'after' && <>
          <Field label="挂起策略">
            <Choice label="挂起策略" value={String(data.mode ?? 'batch')} onChange={(v) => set({ mode: v as GateMode })}
              options={[
                { value: 'batch', label: '批量累积（可连改多次再统一验收）' },
                { value: 'strict', label: '严格逐改（改一次必须审一次）' },
              ]} />
          </Field>
          <p className="prop-note">触发调用执行后欠下验收：读/计划/提问放行，其余实质操作被拦，Run 结束未验收会被追问。</p>
        </>}
      </>}

      {data.nodeType === 'restriction' && <>
        <Field label="禁止规则">
          <input className="prop-input" value={String(data.denyRule ?? '')} placeholder="src/db、.env、rm -rf"
            onChange={(e) => set({ denyRule: e.target.value })} />
        </Field>
        <Field label="匹配范围">
          <Choice label="匹配范围" value={String(data.scope ?? 'session')} onChange={(v) => set({ scope: v as SatisfyScope })}
            options={[{ value: 'session', label: '路径 + 内容' }, { value: 'run', label: '仅路径' }]} />
        </Field>
      </>}

      {data.nodeType === 'action' && <>
        <Field label="结果">
          <Choice label="拦截结果" value={String(data.result ?? 'block')} onChange={(v) => set({ result: v as 'block' | 'warn' | 'remind' })}
            options={[
              { value: 'block', label: 'Block 拦截（红）' },
              { value: 'warn', label: 'Warn 警告拦截（黄）' },
              { value: 'remind', label: 'Remind 提醒（放行+附言）' },
            ]} />
          {data.result === 'remind' && (
            <p className="prop-note">提醒不会拦截：调用照常执行，本消息拼进工具结果喂给模型。适合做「时刻提醒」。</p>
          )}
        </Field>
        <Field label="拦截提示语（返回给模型）">
          <textarea className="prop-input prop-textarea" rows={3} value={String(data.message ?? '')}
            placeholder="不允许在 UI 层引入 DB 层，请重写。" onChange={(e) => set({ message: e.target.value })} />
        </Field>
        <p className="prop-note">
          {'占位符自动填触发关卡信息：{call} 完整调用（如「调用 load_skill ui-review」）、{target} 目标、{tool} 工具、{name} 名称。'}
        </p>
        {!String(data.message ?? '').trim() && upstream && upstream.length > 0 && (
          <p className="prop-note">
            留空将自动生成（按实际触发关卡；多路同时失败时逐条列出）：
            <br />
            {upstream.slice(0, 3).map((src, i) => (
              <span key={src.id}>{i + 1}. {autoActionMessage(src)}<br /></span>
            ))}
            {upstream.length > 3 && `等 ${upstream.length} 项`}
          </p>
        )}
        {!String(data.message ?? '').trim() && (!upstream || upstream.length === 0) && (
          <p className="prop-note">留空将自动生成：{autoActionMessage(undefined)}</p>
        )}
      </>}

      {data.nodeType === 'extension' && ext && <>
        <Field label="扩展类型">
          <Choice label="扩展类型" value={ext.kind} onChange={(v) => {
            const kind = v as ExtensionKind;
            const target = kind === 'skill' ? known.skills[0]?.name ?? ''
              : kind === 'mcp' ? known.servers[0]?.name ?? ''
              : known.plugins[0]?.name ?? '';
            set({ extension: { ...ext, kind, name: target, target, tool: undefined } });
          }} options={[{ value: 'skill', label: '📜 Skill' }, { value: 'mcp', label: '🧩 MCP' }, { value: 'plugin', label: '🔌 插件' }]} />
        </Field>
        <Field label={ext.kind === 'mcp' ? 'MCP 服务' : ext.kind === 'skill' ? '技能' : '插件'}>
          {ext.kind === 'skill' && <select className="prop-input" value={ext.target} onChange={(e) => setExt({ target: e.target.value, name: e.target.value })}>
            <option value="">（手动输入）</option>
            {known.skills.map((skill) => <option key={`${skill.source}:${skill.name}`} value={skill.name}>{skill.name}（{skill.source === 'project' ? '项目' : '全局'}）</option>)}
          </select>}
          {ext.kind === 'mcp' && <select className="prop-input" value={ext.target} onChange={(e) => setExt({ target: e.target.value, name: e.target.value, tool: undefined })}>
            <option value="">（手动输入）</option>
            {known.servers.map((server) => <option key={server.name} value={server.name}>{server.name}{server.running ? '' : '（未运行）'}</option>)}
          </select>}
          {ext.kind === 'plugin' && <select className="prop-input" value={ext.target} onChange={(e) => setExt({ target: e.target.value, name: e.target.value })}>
            <option value="">（手动输入）</option>
            {known.plugins.filter((p) => !p.error).map((plugin) => <option key={plugin.name} value={plugin.name}>{plugin.name}</option>)}
          </select>}
          <input className="prop-input" value={ext.target} placeholder="或手动输入名称"
            onChange={(e) => setExt({ target: e.target.value, name: e.target.value })} />
        </Field>
        {ext.kind === 'mcp' && mcpServer && mcpServer.tools.length > 0 && (
          <Field label="限定工具（可选）">
            <select className="prop-input" value={ext.tool ?? ''} onChange={(e) => setExt({ tool: e.target.value || undefined })}>
              <option value="">服务内任意工具</option>
              {mcpServer.tools.map((tool) => <option key={tool.name} value={tool.name}>{tool.name}</option>)}
            </select>
          </Field>
        )}
        <Field label="要求级别">
          <Choice label="要求级别" value={ext.requirement ?? 'required'} onChange={(v) => setExt({ requirement: v as 'required' | 'optional' })}
            options={[{ value: 'required', label: '必选（fail 可连线拦截）' }, { value: 'optional', label: '可选（建议注入）' }]} />
        </Field>
        <Field label="满足范围">
          <Choice label="扩展满足范围" value={ext.scope ?? 'session'} onChange={(v) => setExt({ scope: v as SatisfyScope })}
            options={[
              { value: 'session', label: '会话级' },
              { value: 'run', label: '每轮运行' },
              { value: 'each', label: '每次触发重新满足' },
            ]} />
        </Field>
        <Field label="时机">
          <Choice label="时机" value={ext.timing ?? 'follow'} onChange={(v) => {
            if (v === 'follow') {
              set({ extension: { ...ext, timing: undefined, mode: undefined } });
              return;
            }
            const timing = v as GateTiming;
            set({ extension: { ...ext, timing, ...(timing !== 'after' ? { mode: undefined } : {}) } });
          }} options={[
            { value: 'follow', label: '跟随上游（默认）' },
            { value: 'before', label: '事前（固定）' },
            { value: 'after', label: '事后验收' },
          ]} />
        </Field>
        {!ext.timing && effectiveAfter && (
          <p className="prop-note">当前继承上游「事后」语义：本节点也是验收义务。选「事前」可固定为事前。</p>
        )}
        {ext.timing === 'after' && <>
          <Field label="挂起策略">
            <Choice label="挂起策略" value={ext.mode ?? 'batch'} onChange={(v) => setExt({ mode: v as GateMode })}
              options={[
                { value: 'batch', label: '批量累积（可连改多次再统一验收）' },
                { value: 'strict', label: '严格逐改（改一次必须审一次）' },
              ]} />
          </Field>
          <p className="prop-note">触发调用执行后欠下验收：模型须实际调用本扩展完成审查/测试；读/计划/提问放行，其余实质操作被拦。</p>
        </>}
        <ExtensionUsage ext={ext} />
      </>}

      {data.nodeType === 'subagent' && <>
        <Field label="子智能体类型">
          <select className="prop-input" value={String(data.agent ?? '')} onChange={(e) => set({ agent: e.target.value || undefined })}>
            <option value="">（手动输入）</option>
            {(known.agents ?? []).map((agent) => (
              <option key={agent.name} value={agent.name}>
                {agent.name}（{agent.source === 'project' ? '项目' : agent.source === 'global' ? '全局' : '内置'}）
              </option>
            ))}
          </select>
          <input className="prop-input" value={String(data.agent ?? '')} placeholder="或手动输入类型名（如 explore）"
            onChange={(e) => set({ agent: e.target.value })} />
        </Field>
        {insideSquad && (
          <Field label="派发级别">
            <Choice label="派发级别" value={String(data.requirement ?? 'required')} onChange={(v) => set({ requirement: v as 'required' | 'optional' })}
              options={[
                { value: 'required', label: '必选（指挥收尾前必须完成/通过）' },
                { value: 'optional', label: '可选（指挥按需派发，不阻塞后续阶段）' },
              ]} />
          </Field>
        )}
        {insideSquad && <>
          <Field label="阶段（可选）">
            <input className="prop-input" type="number" min={1} max={99} step={1} value={stageNumber ?? ''}
              placeholder="留空 = 旧式无顺序派发"
              onChange={(event) => {
                const raw = event.target.value;
                if (!raw) {
                  set({ stage: undefined, verdictGate: undefined });
                  return;
                }
                const stage = Math.max(1, Math.min(99, Math.trunc(Number(raw))));
                set({ stage: Number.isFinite(stage) ? stage : undefined });
              }} />
          </Field>
          <label className="prop-check">
            <input type="checkbox" checked={Boolean(data.verdictGate)} disabled={stageNumber === undefined}
              onChange={(event) => set({ verdictGate: event.target.checked || undefined })} />
            验收门禁（最终 verdict 必须 PASS）
          </label>
        </>}
        <p className="prop-note">
          {insideSquad
            ? <>军团成员：用「派发」出口连向其他成员即成为指挥（至多一个）；扩展「装配」出口连入本成员 = 该成员的能力授权。配置阶段后系统强制低阶段完成/通过才解锁高阶段；重跑低阶段会使高阶段验收失效。{String(data.requirement ?? 'required') === 'required' ? '必选成员未完成/通过会被逐轮追问，耗尽标注「编排违例」。' : ''}</>
            : <>装配终点：扩展节点用「通过」出口连入 = spawn_subagent(type={String(data.agent ?? '') || '…'}) 时子循环获得这些能力；
              触发器/条件连入 = 派发义务，命中触发链时本 run 必须先真实派发该类型。</>}
        </p>
        {upstream && upstream.some((src) => src.data.nodeType === 'extension') && (
          <div className="prop-detail">
            <p className="prop-detail-title">已绑定扩展（{upstream.filter((src) => src.data.nodeType === 'extension').length}）</p>
            <dl className="prop-detail-meta">
              {upstream.filter((src) => src.data.nodeType === 'extension').map((src) => {
                const srcExt = src.data.extension as ExtensionData | undefined;
                return (
                  <div key={src.id} className="prop-detail-meta-row">
                    <dt>{srcExt?.kind === 'skill' ? 'Skill' : srcExt?.kind === 'mcp' ? 'MCP' : '插件'}</dt>
                    <dd title={srcExt?.tool ? `${srcExt.target}/${srcExt.tool}` : srcExt?.target}>
                      {srcExt?.name || srcExt?.target || src.id}{srcExt?.tool ? ` / ${srcExt.tool}` : ''} · {srcExt?.requirement === 'optional' ? '可选' : '必选'}
                    </dd>
                  </div>
                );
              })}
            </dl>
          </div>
        )}
        {!insideSquad && upstream && upstream.some((src) => src.data.nodeType !== 'extension') && (
          <div className="prop-detail">
            <p className="prop-detail-title">派发义务（{upstream.filter((src) => src.data.nodeType !== 'extension').length}）</p>
            <dl className="prop-detail-meta">
              {upstream.filter((src) => src.data.nodeType !== 'extension').map((src) => (
                <div key={src.id} className="prop-detail-meta-row">
                  <dt>{NODE_LABELS[src.data.nodeType] ?? src.data.nodeType}</dt>
                  <dd>{nodeSummary(src)}</dd>
                </div>
              ))}
            </dl>
            <Field label="未派发拦截提示语（可选）">
              <input className="prop-input" value={String(data.message ?? '')}
                placeholder={`先派生子智能体 ${String(data.agent ?? '') || '…'} 完成调研，再继续当前操作`}
                onChange={(e) => set({ message: e.target.value || undefined })} />
            </Field>
            <Field label="义务满足窗口">
              <Choice label="义务满足窗口" value={String(data.scope ?? 'run')} onChange={(v) => set({ scope: v as SatisfyScope })}
                options={[
                  { value: 'run', label: '每 run（每个新任务都需重新派发）' },
                  { value: 'session', label: '每会话（本会话派发一次即可）' },
                ]} />
            </Field>
            <label className="prop-check">
              <input type="checkbox" checked={Boolean(data.writeIsolation)}
                onChange={(event) => set({ writeIsolation: event.target.checked || undefined })} />
              严格委托（写入只能在内部循环发生）
            </label>
            <p className="prop-note">开启后：命中修改触发链时你的写调用一律被拦截，实现必须整体委派——由内部 coder 写码、reviewer/tester 验收真实产出；验收未通过须重派（封顶 2 次），耗尽须如实上报。关闭则退回「派过一次即放行」的调研语义。</p>
          </div>
        )}
      </>}

      {data.nodeType === 'squad' && <>
        <Field label="军团名（spawn_subagent 调用名）">
          <input className="prop-input" value={String(data.squad ?? '')} placeholder="team-1（字母/数字/-/_）"
            onChange={(e) => set({ squad: e.target.value })} />
        </Field>
        <p className="prop-note">
          双击本节点进入子沙盘编排：成员（子智能体）「派发」出口连成「指挥→成员」树，扩展「装配」出口给单个成员授权。
          有指挥 = 指挥嵌套派发成员；无指挥 = 全员并行。给成员配置阶段后形成系统强制的串行流水线（同阶段可并行）。本节点是装配终点：主图扩展「通过」连入 = 全员共享授权；
          触发器/条件连入 = 派发义务（如「提交计划前必须先派发本军团」）。
        </p>
        {upstream && upstream.some((src) => src.data.nodeType === 'extension') && (
          <div className="prop-detail">
            <p className="prop-detail-title">军团级授权（全员生效，{upstream.filter((src) => src.data.nodeType === 'extension').length}）</p>
            <dl className="prop-detail-meta">
              {upstream.filter((src) => src.data.nodeType === 'extension').map((src) => {
                const srcExt = src.data.extension as ExtensionData | undefined;
                return (
                  <div key={src.id} className="prop-detail-meta-row">
                    <dt>{srcExt?.kind === 'skill' ? 'Skill' : srcExt?.kind === 'mcp' ? 'MCP' : '插件'}</dt>
                    <dd title={srcExt?.tool ? `${srcExt.target}/${srcExt.tool}` : srcExt?.target}>
                      {srcExt?.name || srcExt?.target || src.id}{srcExt?.tool ? ` / ${srcExt.tool}` : ''} · {srcExt?.requirement === 'optional' ? '可选' : '必选'}
                    </dd>
                  </div>
                );
              })}
            </dl>
          </div>
        )}
        {upstream && upstream.some((src) => src.data.nodeType !== 'extension') && (
          <div className="prop-detail">
            <p className="prop-detail-title">派发义务（{upstream.filter((src) => src.data.nodeType !== 'extension').length}）</p>
            <dl className="prop-detail-meta">
              {upstream.filter((src) => src.data.nodeType !== 'extension').map((src) => (
                <div key={src.id} className="prop-detail-meta-row">
                  <dt>{NODE_LABELS[src.data.nodeType] ?? src.data.nodeType}</dt>
                  <dd>{nodeSummary(src)}</dd>
                </div>
              ))}
            </dl>
            <Field label="未派发拦截提示语（可选）">
              <input className="prop-input" value={String(data.message ?? '')}
                placeholder={`先派发军团 ${String(data.squad ?? '') || '…'} 完成调研，再继续当前操作`}
                onChange={(e) => set({ message: e.target.value || undefined })} />
            </Field>
            <Field label="义务满足窗口">
              <Choice label="义务满足窗口" value={String(data.scope ?? 'run')} onChange={(v) => set({ scope: v as SatisfyScope })}
                options={[
                  { value: 'run', label: '每 run（每个新任务都需重新派发）' },
                  { value: 'session', label: '每会话（本会话派发一次即可）' },
                ]} />
            </Field>
            <label className="prop-check">
              <input type="checkbox" checked={Boolean(data.writeIsolation)}
                onChange={(event) => set({ writeIsolation: event.target.checked || undefined })} />
              严格委托（写入只能在内部循环发生）
            </label>
            <p className="prop-note">开启后：命中修改触发链时你的写调用一律被拦截，实现必须整体委派——由内部 coder 写码、reviewer/tester 验收真实产出；验收未通过须重派（封顶 2 次），耗尽须如实上报。关闭则退回「派过一次即放行」的调研语义。</p>
          </div>
        )}
      </>}

      <button type="button" className="prop-delete" onClick={() => onDelete(node.id)}>删除节点</button>
    </div>
  );
}, (prev, next) =>
  prev.node.id === next.node.id && prev.node.data === next.node.data
  && prev.effectiveAfter === next.effectiveAfter && prev.insideSquad === next.insideSquad
  && prev.known === next.known && prev.onChange === next.onChange && prev.onDelete === next.onDelete
  && sameUpstream(prev.upstream, next.upstream));

/// 属性面板「用途」块：按当前 ext 反查扩展详情（与节点库同一份 detail），
/// 手动输入的 target 不在清单中时如实标注，不编造描述。
function ExtensionUsage({ ext }: { ext: ExtensionData }) {
  const detail = detailForExtension(ext);
  return (
    <div className="prop-detail">
      <p className="prop-detail-title">用途</p>
      {detail?.description && <p className="prop-detail-desc">{detail.description}</p>}
      {!detail && <p className="prop-detail-desc muted">「{ext.target || '未指定'}」不在当前扩展清单中（手动输入）。</p>}
      {detail?.meta && detail.meta.length > 0 && (
        <dl className="prop-detail-meta">
          {detail.meta.map(([label, value]) => (
            <div key={label} className="prop-detail-meta-row"><dt>{label}</dt><dd title={value}>{value}</dd></div>
          ))}
        </dl>
      )}
      <p className="prop-detail-usage">{detail?.usage ?? '必选：触发器命中后，模型须实际调用该扩展，否则关联工具调用被拦截。'}</p>
    </div>
  );
}

// ---- 主页面 ---------------------------------------------------------------------

interface SandboxProps {
  preview: boolean;
  extensions: ExtensionsController;
  trace: ArchitectureTrace | null;
}

function SandboxInner({ preview, extensions, trace }: SandboxProps) {
  const [nodes, setNodes] = useNodesState<SandboxNode>([]);
  const [edges, setEdges] = useEdgesState<SandboxEdge>([]);
  const [scope, setScope] = useState<'project' | 'global'>(extensions.hasWorkspace ? 'project' : 'global');
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [status, setStatus] = useState<{ kind: 'info' | 'ok' | 'error' | 'warn'; text: string } | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  const [issues, setIssues] = useState<{ errors: string[]; warnings: string[] } | null>(null);
  const [loaded, setLoaded] = useState<{ path: string | null; source: string; mergedWith?: string | null } | null>(null);
  const [dirty, setDirty] = useState(false);
  // 规则暂停运行态（kernel 全局短路求值；随 load 结果回填，重启自动恢复）。
  const [paused, setPaused] = useState(false);
  // 脏标下的作用域切换先经共享确认框暂存目标——替代原生 window.confirm。
  const [pendingScope, setPendingScope] = useState<'project' | 'global' | null>(null);
  const [showJson, setShowJson] = useState(false);
  const [templateOpen, setTemplateOpen] = useState(false);
  const [paletteQuery, setPaletteQuery] = useState('');
  const [library, setLibrary] = useState<{
    x: number; y: number; flow: XYPosition;
    pending?: PendingConnection; pendingLabel?: string;
  } | null>(null);
  const dirtyRef = useRef(false);
  const wrapRef = useRef<HTMLDivElement>(null);
  const pointerRef = useRef<{ x: number; y: number } | null>(null);
  const clickOffsetRef = useRef(0);
  const markDirty = useCallback(() => { dirtyRef.current = true; setDirty(true); }, []);
  const { screenToFlowPosition, fitView } = useReactFlow();

  // ---- 军团子沙盘（Houdini subnet）：squads 键 ↔ squad 节点 data.squad ----
  // openSquad 非空 = 当前画布切到该军团内部（只允许 子智能体/扩展 节点）。
  const [squads, setSquads] = useState<Record<string, { nodes: SandboxNode[]; edges: SandboxEdge[] }>>({});
  const [openSquad, setOpenSquad] = useState<string | null>(null);
  const inSquad = openSquad !== null;
  const canvasNodes: SandboxNode[] = inSquad ? squads[openSquad]?.nodes ?? [] : nodes;
  const canvasEdges: SandboxEdge[] = inSquad ? squads[openSquad]?.edges ?? [] : edges;

  // ---- 拖动性能：引用稳定层 -------------------------------------------------
  // onNodesChange 每帧重建 nodes（position 字段），但 data 引用与连接结构不变。
  // 回调经 ref 读最新值、结构派生按签名 memo——拖动帧不再每帧新建函数与全量重算。
  const canvasNodesRef = useRef(canvasNodes);
  canvasNodesRef.current = canvasNodes;
  const canvasEdgesRef = useRef(canvasEdges);
  canvasEdgesRef.current = canvasEdges;
  const squadsRef = useRef(squads);
  squadsRef.current = squads;
  // 结构签名：节点 id+data（不含 position）与边连接关系——签名不变即结构未变。
  const structuralSig = canvasNodes.map((node) => `${node.id}:${JSON.stringify(node.data)}`).join('|')
    + '#' + canvasEdges.map((edge) => `${edge.id}>${edge.source}${edge.sourceHandle ?? ''}->${edge.target}`).join('|');
  const updateCanvasNodes = useCallback((updater: (items: SandboxNode[]) => SandboxNode[]) => {
    if (openSquad !== null) {
      setSquads((map) => ({
        ...map,
        [openSquad]: { nodes: updater(map[openSquad]?.nodes ?? []), edges: map[openSquad]?.edges ?? [] },
      }));
    } else {
      setNodes(updater as never);
    }
  }, [openSquad, setNodes]);
  const updateCanvasEdges = useCallback((updater: (items: SandboxEdge[]) => SandboxEdge[]) => {
    if (openSquad !== null) {
      setSquads((map) => ({
        ...map,
        [openSquad]: { nodes: map[openSquad]?.nodes ?? [], edges: updater(map[openSquad]?.edges ?? []) },
      }));
    } else {
      setEdges(updater as never);
    }
  }, [openSquad, setEdges]);
  const enterSquad = useCallback((name: string) => {
    // 仅真实新建子沙盘条目才算编辑——双击浏览已有军团不得脏标。
    if (!squadsRef.current[name]) markDirty();
    setSquads((map) => (map[name] ? map : { ...map, [name]: { nodes: [], edges: [] } }));
    setOpenSquad(name);
    setSelectedId(null);
    setStatus({ kind: 'info', text: `已进入军团 ${name} 的子沙盘：成员用「派发」出口连成树，扩展「装配」出口连到成员` });
  }, [markDirty]);
  const exitSquad = useCallback(() => {
    setOpenSquad(null);
    setSelectedId(null);
  }, []);

  // 可装配子智能体清单：subagent 节点下拉与「未定义」告警共用；preview 走 fixture。
  const [agents, setAgents] = useState<AgentDefinition[]>([]);
  useEffect(() => {
    if (preview) return;
    let cancelled = false;
    listAgentsApi('all')
      .then((list) => { if (!cancelled) setAgents(list); })
      .catch(() => { /* 清单不可达时下拉留空，仍可手动输入 */ });
    return () => { cancelled = true; };
  }, [preview]);

  const known: KnownExtensions = useMemo(() => preview ? sandboxFixtureExtensions() : {
    skills: extensions.skills, servers: extensions.servers, plugins: extensions.plugins,
    agents,
  }, [preview, extensions.skills, extensions.servers, extensions.plugins, agents]);

  // 节点库数据源：左侧分类树与 Tab 浮层共用。
  const libraryItems = useMemo(() => buildLibraryItems(known), [known]);

  // 军团内物料只保留 子智能体/扩展（模板/触发器等主图节点不可入子沙盘）。
  const canvasLibraryItems = useMemo(() => (inSquad
    ? libraryItems.filter((entry) => SQUAD_NODE_KINDS.has(entry.nodeKind as NodeKind))
    : libraryItems), [libraryItems, inSquad]);
  const canvasSidebarTree = useMemo(() => libraryTree(canvasLibraryItems), [canvasLibraryItems]);
  const canvasSidebarResults = useMemo(
    () => (paletteQuery.trim() ? filterLibrary(canvasLibraryItems, paletteQuery, null, readRecentIds()) : null),
    [canvasLibraryItems, paletteQuery],
  );

  // 加载规则
  useEffect(() => {
    let cancelled = false;
    if (preview) {
      const sample = sampleGraph(known);
      setNodes(sample.nodes as SandboxNode[]);
      setEdges(sample.edges as SandboxEdge[]);
      setSquads({});
      setOpenSquad(null);
      setLoaded({ path: null, source: 'preview' });
      setDirty(false); dirtyRef.current = false;
      return;
    }
    setStatus({ kind: 'info', text: '加载规则…' });
    // 超时兜底：agent run 期间 IPC/DB 可能排队——loading 永不假死。
    const timeout = new Promise<never>((_, reject) =>
      setTimeout(() => reject(new Error('加载超时（运行中系统繁忙）')), 10_000));
    void Promise.race([architectureApi.load(scope), timeout])
      .then((result) => {
        if (cancelled) return;
        if (result.error) {
          setStatus({ kind: 'error', text: `规则文件损坏：${result.error}` });
        }
        if (result.graph) {
          const draft = deserializeGraph(result.graph);
          setNodes(draft.nodes as SandboxNode[]);
          setEdges(draft.edges as SandboxEdge[]);
          setSquads(draft.squads as Record<string, { nodes: SandboxNode[]; edges: SandboxEdge[] }>);
        } else {
          setNodes([]); setEdges([]);
          setSquads({});
        }
        setOpenSquad(null);
        setLoaded({ path: result.path, source: result.resolvedScope ?? scope, mergedWith: result.mergedWith });
        setPaused(result.paused);
        setDirty(false); dirtyRef.current = false;
        if (!result.error) setStatus(result.resolvedScope && result.resolvedScope !== scope
          ? { kind: 'info', text: `当前作用域无规则，已回退加载${result.resolvedScope === 'global' ? '全局' : '项目'}规则` }
          : null);
      })
      .catch((reason: unknown) => { if (!cancelled) setStatus({ kind: 'error', text: `加载失败：${reason instanceof Error ? reason.message : String(reason)}` }); });
    return () => { cancelled = true; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [scope, preview, reloadKey]);

  // Trace 高亮 + 有效时机注入（事后沿 pass 边继承，与 Rust effective_after_set 同款）。
  // 军团内画布不继承主图 trace/时机——装配节点不参与调用求值。
  const statusByNode = useMemo(() => (inSquad ? {} : traceNodeStatus(trace?.steps ?? [])), [trace, inSquad]);
  // 时机集合只依赖结构（节点 data/边连接）与 position 无关——按结构签名 memo。
  const afterByNode = useMemo(
    () => (inSquad ? new Set<string>() : effectiveAfterSet(canvasNodesRef.current as never, canvasEdgesRef.current as never)),
    // eslint-disable-next-line react-hooks/exhaustive-deps -- 由 structuralSig 门控，position 变化不重算
    [inSquad, structuralSig],
  );

  // 逐节点缓存：node 引用未变 + 注入值未变 → 复用包装对象，RF diff 与
  // memo(MaestroNode) 双双跳过；data 经 WeakMap 二级缓存——被拖节点 position
  // 变化但 data 引用稳定，注入值未变时 data 也复用（被拖节点组件也不重渲染）。
  const nodeWrapCache = useRef(new Map<string, { node: SandboxNode; inject: string; wrapped: SandboxNode }>());
  const dataWrapCache = useRef(new WeakMap<SandboxNode['data'], { inject: string; data: SandboxNode['data'] }>());
  const displayNodes = useMemo(() => {
    const next = new Map<string, { node: SandboxNode; inject: string; wrapped: SandboxNode }>();
    const wrapped = canvasNodes.map((node) => {
      const isSquad = node.data.nodeType === 'squad';
      // squad 节点副标显示成员数（squads 状态注入，不进序列化）。
      const members = isSquad
        ? (squads[String(node.data.squad ?? '')]?.nodes ?? []).filter((item) => item.data.nodeType === 'subagent').length
        : 0;
      const inject = `${statusByNode[node.id] ?? ''}|${afterByNode.has(node.id)}|${inSquad}|${isSquad ? members : ''}`;
      const cached = nodeWrapCache.current.get(node.id);
      if (cached && cached.node === node && cached.inject === inject) {
        next.set(node.id, cached);
        return cached.wrapped;
      }
      let cachedData = dataWrapCache.current.get(node.data);
      if (!cachedData || cachedData.inject !== inject) {
        cachedData = {
          inject,
          data: {
            ...node.data,
            traceStatus: statusByNode[node.id],
            effectiveAfter: afterByNode.has(node.id),
            insideSquad: inSquad || undefined,
            squadMeta: isSquad ? { members } : undefined,
          },
        };
        dataWrapCache.current.set(node.data, cachedData);
      }
      const entry = { node, inject, wrapped: { ...node, data: cachedData.data } };
      next.set(node.id, entry);
      return entry.wrapped;
    });
    nodeWrapCache.current = next;
    return wrapped;
  }, [canvasNodes, statusByNode, afterByNode, inSquad, squads]);

  // 边显示只依赖边表 + 节点结构（kind/result）+ trace——nodeById 按结构签名
  // memo：节点拖动中 canvasEdges 不变 → displayEdges 引用稳定，RF 跳过边 diff。
  const nodeById = useMemo(
    () => new Map(canvasNodesRef.current.map((node) => [node.id, node])),
    // eslint-disable-next-line react-hooks/exhaustive-deps -- 由 structuralSig 门控
    [structuralSig],
  );
  const toneNodes = useMemo(() => [...nodeById.values()], [nodeById]);
  const displayEdges = useMemo(() => canvasEdges.map((edge) => ({
    ...edge,
    data: {
      tone: edgeTone(edge as never, toneNodes as never),
      active: Boolean(statusByNode[edge.source]),
    },
  })), [canvasEdges, toneNodes, statusByNode]);

  const selected = canvasNodes.find((node) => node.id === selectedId) ?? null;
  // Action 预览自动派生文案：全部入边来源（fail 优先——merge 时逐条列出）。
  // 读 ref：回调引用稳定（拖动帧不新建），PropertyPanel memo 才能生效。
  const upstreamsOf = useCallback((nodeId: string): SandboxNode[] => {
    const incoming = canvasEdgesRef.current.filter((edge) => edge.target === nodeId);
    incoming.sort((a, b) => (a.sourceHandle === 'fail' ? 0 : 1) - (b.sourceHandle === 'fail' ? 0 : 1));
    return incoming
      .map((edge) => canvasNodesRef.current.find((node) => node.id === edge.source))
      .filter((node): node is SandboxNode => Boolean(node));
  }, []);

  const checkConnection = useCallback((candidate: {
    source: string; target: string; sourceHandle?: string | null; targetHandle?: string | null;
  }) => inSquad
    ? isSquadConnectionAllowed(canvasNodesRef.current as never, canvasEdgesRef.current as never, candidate)
    : isConnectionAllowed(canvasNodesRef.current as never, canvasEdgesRef.current as never, candidate), [inSquad]);

  const onConnect = useCallback((connection: Connection) => {
    const check = checkConnection({
      source: connection.source, target: connection.target,
      sourceHandle: connection.sourceHandle, targetHandle: connection.targetHandle,
    });
    if (!check.ok) {
      setStatus({ kind: 'warn', text: `不能连线：${check.reason}` });
      return;
    }
    markDirty();
    updateCanvasEdges((eds) => addEdge({ ...connection, type: 'maestro', targetHandle: 'in' }, eds));
  }, [checkConnection, updateCanvasEdges, markDirty]);

  const isValidConnection = useCallback((connection: Connection | Edge) =>
    checkConnection({
      source: connection.source ?? '', target: connection.target ?? '',
      sourceHandle: 'sourceHandle' in connection ? connection.sourceHandle : undefined,
      targetHandle: 'in',
    }).ok, [checkConnection]);

  // 模板/示例链整体平移到落点。
  const insertTemplateAt = useCallback((templateId: string, flow: XYPosition) => {
    const built: ReturnType<SandboxTemplate['build']> | undefined = templateId === 'sample'
      ? sampleGraph(known)
      : SANDBOX_TEMPLATES.find((item) => item.id === templateId)?.build(known);
    if (!built) return;
    const keyed = remapIds(built.nodes, built.edges);
    // 携带军团子图的模板：军团名防重名，squad 节点 data.squad 同步改写；
    // 子图节点/边有独立 id 空间，各自 remapIds。
    if (built.squads) {
      const taken = new Set(Object.keys(squadsRef.current));
      for (const [templateName, sub] of Object.entries(built.squads)) {
        const name = taken.has(templateName) ? nextSquadName(taken) : templateName;
        taken.add(name);
        const subKeyed = remapIds(sub.nodes, sub.edges);
        // squads 值用组件内 React Flow 节点类型——与 lib SandboxNode 同名
        // 不同型，沿用本文件既有的 as never 桥接惯例。
        setSquads((map) => ({ ...map, [name]: { nodes: subKeyed.nodes, edges: subKeyed.edges } as never }));
        for (const node of keyed.nodes) {
          if (node.data.nodeType === 'squad' && node.data.squad === templateName) {
            node.data = { ...node.data, squad: name };
          }
        }
      }
    }
    const minX = Math.min(...keyed.nodes.map((node) => node.position.x));
    const minY = Math.min(...keyed.nodes.map((node) => node.position.y));
    markDirty();
    setNodes((items) => [...items, ...keyed.nodes.map((node) => ({
      ...node, position: { x: node.position.x - minX + flow.x, y: node.position.y - minY + flow.y },
    })) as SandboxNode[]]);
    setEdges((items) => [...items, ...keyed.edges as SandboxEdge[]]);
    void fitView({ duration: 200 });
  }, [known, markDirty, setNodes, setEdges, fitView]);

  // 统一放置入口：节点库浮层、左侧树点击、DnD 落点、pendingConnection 自动连线。
  const placeItem = useCallback((entry: LibraryItem, flow: XYPosition, pending?: PendingConnection | null) => {
    if (entry.disabled) return;
    if (entry.nodeKind === 'template') {
      if (inSquad) {
        setStatus({ kind: 'warn', text: '军团子沙盘不支持预置模板' });
        return;
      }
      if (!entry.templateId) return;
      insertTemplateAt(entry.templateId, flow);
      recordRecentId(entry.id);
      return;
    }
    if (inSquad && !SQUAD_NODE_KINDS.has(entry.nodeKind as NodeKind)) {
      setStatus({ kind: 'warn', text: '军团内只允许 子智能体 / 扩展 节点' });
      return;
    }
    const node = entry.extension
      ? createExtensionNode(flow, entry.extension)
      : createNode(entry.nodeKind as NodeKind, flow, entry.seed as Partial<GraphNodeData> | undefined);
    // squad 节点：分配唯一军团名并预置 CTO 骨架（general 指挥 dispatch→explore
    // 必选成员）——双击进子沙盘开箱即见两层树，改 agent 类型/加兄弟成员即可；
    // 删掉 dispatch 边即退化为并行军团。
    if (node.data.nodeType === 'squad') {
      const name = nextSquadName(new Set(Object.keys(squadsRef.current)));
      node.data = { ...node.data, squad: name };
      setSquads((map) => ({ ...map, [name]: (map[name] ?? squadSkeleton()) as never }));
    }
    markDirty();
    updateCanvasNodes((items) => [...items, node as SandboxNode]);
    setSelectedId(node.id);
    recordRecentId(entry.id);
    if (pending) {
      // 新节点尚未入列，校验时手动并入，否则 target 查找必失败（"节点不存在"）。
      const merged = [...canvasNodesRef.current, node] as never[];
      const check = inSquad
        ? isSquadConnectionAllowed(merged, canvasEdgesRef.current as never, {
          source: pending.source, target: node.id, sourceHandle: pending.sourceHandle, targetHandle: 'in',
        })
        : isConnectionAllowed(merged, canvasEdgesRef.current as never, {
          source: pending.source, target: node.id, sourceHandle: pending.sourceHandle, targetHandle: 'in',
        });
      if (check.ok) {
        updateCanvasEdges((eds) => addEdge({
          source: pending.source, sourceHandle: pending.sourceHandle, target: node.id, targetHandle: 'in', type: 'maestro',
        }, eds));
      } else {
        setStatus({ kind: 'warn', text: `不能连线：${check.reason}` });
      }
    }
  }, [markDirty, updateCanvasNodes, updateCanvasEdges, insertTemplateAt, inSquad]);

  // 浮层打开：client 坐标 → 面板锚点（相对 wrap，夹取边界）+ flow 落点。
  const openLibraryAt = useCallback((clientX: number, clientY: number, pending?: PendingConnection | null) => {
    const wrap = wrapRef.current;
    if (!wrap) return;
    const rect = wrap.getBoundingClientRect();
    const x = Math.min(Math.max(0, clientX - rect.left), Math.max(0, rect.width - 352));
    const y = Math.min(Math.max(0, clientY - rect.top), Math.max(0, rect.height - 400));
    let pendingLabel: string | undefined;
    if (pending) {
      const source = canvasNodesRef.current.find((node) => node.id === pending.source);
      pendingLabel = `⚡ ${source ? nodeSummary(source as never) : pending.source} → 选择要连接的节点`;
    }
    setLibrary({ x, y, flow: screenToFlowPosition({ x: clientX, y: clientY }), pending: pending ?? undefined, pendingLabel });
  }, [screenToFlowPosition]);

  // 左侧树/工具栏：点击放视口中心（级联偏移）；指针拖拽带落点坐标放指定位置。
  const handlePlace = useCallback((entry: LibraryItem, client?: { x: number; y: number }) => {
    if (client) {
      placeItem(entry, screenToFlowPosition(client), null);
      return;
    }
    const rect = wrapRef.current?.getBoundingClientRect();
    const offset = (clickOffsetRef.current = (clickOffsetRef.current + 24) % 120);
    const center = rect
      ? { x: rect.left + rect.width / 2 + offset, y: rect.top + rect.height / 2 + offset }
      : { x: 0, y: 0 };
    placeItem(entry, screenToFlowPosition(center), null);
  }, [placeItem, screenToFlowPosition]);

  // 连线拖到空白松手（ComfyUI link-release）：唤起兼容目标过滤的节点库。
  const onConnectEnd = useCallback((event: MouseEvent | TouchEvent, state: FinalConnectionState) => {
    // 连线拖出在空白处松手（toNode 为空、未命中任何 Handle）：唤起节点库并自动连线。
    if (state.toNode != null || state.isValid != null || !state.fromNode) return;
    const point = 'changedTouches' in event ? event.changedTouches[0] : event;
    openLibraryAt(point.clientX, point.clientY, {
      source: state.fromNode.id,
      // 军团内成员缺省 dispatch 出口；扩展/主图按源类型默认。
      sourceHandle: state.fromHandle?.id ?? (inSquad ? 'dispatch' : 'out'),
    });
  }, [openLibraryAt, inSquad]);

  // Tab 唤起（Houdini）：仅当指针悬停在沙盘画布区且不在输入控件中。
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== 'Tab') return;
      const target = event.target as HTMLElement | null;
      if (target?.closest('input, textarea, select, [contenteditable="true"]')) return;
      const wrap = wrapRef.current;
      if (!wrap?.matches(':hover')) return;
      event.preventDefault();
      const rect = wrap.getBoundingClientRect();
      const point = pointerRef.current ?? { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
      openLibraryAt(point.x, point.y, null);
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [openLibraryAt]);

  const onDrop = useCallback((event: DragEvent) => {
    event.preventDefault();
    const flow = screenToFlowPosition({ x: event.clientX, y: event.clientY });
    const raw = event.dataTransfer.getData(DND_MIME) || event.dataTransfer.getData('text/plain');
    if (!raw) {
      setStatus({ kind: 'warn', text: '拖拽数据为空，请改用点击或 Tab 放置' });
      return;
    }
    let entry: LibraryItem | undefined;
    try {
      const payload = JSON.parse(raw) as {
        id?: string; kind?: NodeKind; extension?: ExtensionData; seed?: Partial<GraphNodeData>; templateId?: string;
      };
      if (payload.extension || payload.kind || payload.templateId) {
        entry = {
          id: payload.id ?? `dnd:${payload.kind ?? payload.templateId ?? 'ext'}`,
          title: '', keywords: '', category: [],
          nodeKind: payload.templateId ? 'template' : payload.extension ? 'extension' : payload.kind!,
          extension: payload.extension, seed: payload.seed, templateId: payload.templateId,
        };
      } else if (payload.id) {
        entry = canvasLibraryItems.find((item) => item.id === payload.id);
      }
    } catch {
      entry = canvasLibraryItems.find((item) => item.id === raw);
    }
    if (entry) placeItem(entry, flow, null);
    else setStatus({ kind: 'warn', text: '无法识别的拖拽内容，请改用点击或 Tab 放置' });
  }, [screenToFlowPosition, canvasLibraryItems, placeItem]);

  const patchNode = useCallback((id: string, patch: Partial<SandboxNodeData>) => {
    markDirty();
    const target = canvasNodesRef.current.find((node) => node.id === id);
    updateCanvasNodes((items) => items.map((node) => node.id === id ? { ...node, data: { ...node.data, ...patch } } : node));
    // squad 节点改名 → 同步迁移 squads 键（新名冲突/留空时保留旧键，校验兜底）。
    if (!inSquad && target?.data.nodeType === 'squad' && 'squad' in patch) {
      const prev = String(target.data.squad ?? '').trim();
      const next = String(patch.squad ?? '').trim();
      if (prev && next && prev !== next) {
        setSquads((map) => {
          if (!(prev in map) || next in map) return map;
          const { [prev]: draft, ...rest } = map;
          return { ...rest, [next]: draft };
        });
      }
    }
  }, [inSquad, updateCanvasNodes, markDirty]);

  const deleteNode = useCallback((id: string) => {
    markDirty();
    const target = canvasNodesRef.current.find((node) => node.id === id);
    updateCanvasNodes((items) => items.filter((node) => node.id !== id));
    updateCanvasEdges((items) => items.filter((edge) => edge.source !== id && edge.target !== id));
    // 删除 squad 节点连同其子图定义（避免悬空引用）。
    if (!inSquad && target?.data.nodeType === 'squad') {
      const name = String(target.data.squad ?? '').trim();
      if (name) {
        setSquads((map) => {
          const { [name]: _dropped, ...rest } = map;
          return rest;
        });
      }
    }
    setSelectedId(null);
  }, [inSquad, updateCanvasNodes, updateCanvasEdges, markDirty]);

  // 工具栏模板入口：复用 insertTemplateAt（携带 squads 子图 + 防重名），
  // 落点画布视口中心。
  const insertTemplate = (id: string) => {
    const rect = wrapRef.current?.getBoundingClientRect();
    const center = rect
      ? { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 }
      : { x: 0, y: 0 };
    insertTemplateAt(id, screenToFlowPosition(center));
    setTemplateOpen(false);
  };

  // 校验提示：主图 + 全部军团内部（含未打开的子沙盘）。只在点击时计算——
  // 此前的 useMemo 让 validateDraft 在每个拖动帧空跑。
  const runValidation = () => {
    const validation = validateDraft(nodes as never, edges as never, known, squads as never);
    setIssues(validation);
    setStatus(validation.errors.length
      ? { kind: 'error', text: `校验失败：${validation.errors.length} 个错误` }
      : validation.warnings.length
        ? { kind: 'warn', text: `校验通过，${validation.warnings.length} 条提示` }
        : { kind: 'ok', text: '校验通过' });
  };

  const save = async () => {
    const validation = validateDraft(nodes as never, edges as never, known, squads as never);
    if (validation.errors.length) {
      setIssues(validation);
      setStatus({ kind: 'error', text: '存在错误，无法保存' });
      return;
    }
    if (preview) {
      setStatus({ kind: 'warn', text: '预览模式不会写入 Rust 规则文件' });
      return;
    }
    const graph: ArchitectureGraph = serializeGraph(nodes as never, edges as never, squads as never);
    setStatus({ kind: 'info', text: '保存中…' });
    try {
      const result = await architectureApi.save(graph, scope);
      setLoaded((prev) => ({ path: result.removed ? null : result.path, source: result.scope, mergedWith: prev?.mergedWith }));
      setDirty(false); dirtyRef.current = false;
      setStatus({ kind: 'ok', text: result.removed ? `空画布已清空该作用域规则（回退生效）` : `已保存到 ${result.path}` });
    } catch (reason) {
      setStatus({ kind: 'error', text: `保存失败：${reason instanceof Error ? reason.message : String(reason)}` });
    }
  };

  // JSON 预览只在面板打开时序列化——此前每个拖动帧都跑一遍 stringify。
  const graphJson = useMemo(
    () => (showJson ? JSON.stringify(serializeGraph(nodes as never, edges as never, squads as never), null, 2) : ''),
    [showJson, nodes, edges, squads],
  );

  // RF 变更统一经画布适配层回写（主图 useNodesState / 军团 squads 映射）。
  const handleNodesChange = useCallback((changes: NodeChange<SandboxNode>[]) => {
    updateCanvasNodes((items) => applyNodeChanges(changes, items));
    // dimensions 是 RF 挂载/重测节点的自动派发——非用户编辑，不得脏标
    // （否则加载完成下一帧即脏，浏览切换作用域必弹保存提示）。
    if (changes.some((c) => c.type !== 'select' && c.type !== 'dimensions')) markDirty();
  }, [updateCanvasNodes, markDirty]);
  const handleEdgesChange = useCallback((changes: EdgeChange<SandboxEdge>[]) => {
    updateCanvasEdges((items) => applyEdgeChanges(changes, items));
    if (changes.some((c) => c.type !== 'select')) markDirty();
  }, [updateCanvasEdges, markDirty]);

  // 树状排列：军团内部按 dispatch 树分层（指挥置顶 / 成员中层 / 扩展底层）。
  const applyTreeLayout = useCallback(() => {
    markDirty();
    updateCanvasNodes((items) => layoutSquadTree(items as never, canvasEdgesRef.current as never) as never);
    void fitView({ duration: 200 });
  }, [markDirty, updateCanvasNodes, fitView]);

  // ReactFlow 事件回调全部 useCallback 稳定——内联函数每帧新建会让
  // RF useStoreUpdater 每帧写入内部 store（拖动手感的隐形开销）。
  const onDragOver = useCallback((event: DragEvent) => {
    event.preventDefault();
    event.dataTransfer.dropEffect = 'move';
  }, []);
  const onNodeDoubleClick = useCallback((_event: React.MouseEvent, node: Node) => {
    // Houdini subnet：双击 squad 节点下钻到子沙盘。
    const squadName = (node.data as Record<string, unknown>).squad;
    if (!inSquad && node.data.nodeType === 'squad' && squadName) {
      enterSquad(String(squadName));
    }
  }, [inSquad, enterSquad]);
  const onCanvasDoubleClick = useCallback((event: React.MouseEvent) => {
    if ((event.target as HTMLElement).classList.contains('react-flow__pane')) {
      openLibraryAt(event.clientX, event.clientY, null);
    }
  }, [openLibraryAt]);
  const onSelectionChange = useCallback((params: { nodes: Node[] }) => {
    setSelectedId(params.nodes[0]?.id ?? null);
  }, []);

  return (
    <div className="sandbox-root">
      {/* 左侧节点库：与 Tab 浮层同源的分类树；memo 化——拖动帧整块跳过重渲染 */}
      <PaletteSidebar query={paletteQuery} onQuery={setPaletteQuery}
        tree={canvasSidebarTree} results={canvasSidebarResults} onPlace={handlePlace} />

      {/* 中央画布 */}
      <div className="sandbox-canvas-wrap" ref={wrapRef}
        onPointerMove={(event) => { pointerRef.current = { x: event.clientX, y: event.clientY }; }}
        onPointerDown={(event) => {
          if (library && !(event.target as HTMLElement).closest('.node-library')) setLibrary(null);
        }}>
        <header className="sandbox-toolbar">
          <div className="toolbar-group">
            {inSquad ? (
              <>
                <button type="button" className="toolbar-btn" onClick={exitSquad} title="返回主沙盘">
                  <ArrowLeft size={13} /> 主沙盘
                </button>
                <span className="squad-crumb" title={`spawn_subagent(type=${openSquad})`}>🏰 {openSquad}</span>
              </>
            ) : (
              <>
                <Layers size={14} />
                <Choice label="规则作用域" value={scope} onChange={(v) => { if (dirtyRef.current) setPendingScope(v as 'project' | 'global'); else setScope(v as 'project' | 'global'); }}
                  options={[
                    { value: 'project', label: `项目规则${extensions.hasWorkspace || preview ? '' : '（需工作区）'}` },
                    { value: 'global', label: '全局规则' },
                  ]} />
                {!preview && (
                  <button type="button" className={`toolbar-btn ${paused ? 'toolbar-btn-warn' : ''}`}
                    title={paused ? '恢复规则求值（当前全部规则被旁路）' : '暂停全部规则求值——临时轻量任务不被重型规则拖住（运行态，重启自动恢复）'}
                    onClick={() => { const next = !paused; setPaused(next); void architectureApi.setPaused(next); }}>
                    {paused ? <Play size={13} /> : <Pause size={13} />} {paused ? '恢复规则' : '暂停规则'}
                  </button>
                )}
              </>
            )}
          </div>
          <div className="toolbar-group">
            <button type="button" className="toolbar-btn" title="打开节点库（Tab / 双击画布）"
              onClick={() => {
                const rect = wrapRef.current?.getBoundingClientRect();
                if (rect) openLibraryAt(rect.left + rect.width / 2, rect.top + rect.height / 2, null);
              }}>
              <Plus size={13} /> 节点 <kbd className="toolbar-kbd">Tab</kbd>
            </button>
            {inSquad && (
              <button type="button" className="toolbar-btn" onClick={applyTreeLayout} title="按 dispatch 派发树分层排列">
                <ListTree size={13} /> 树状排列
              </button>
            )}
            {!inSquad && (
            <div className="template-picker">
              <button type="button" className="toolbar-btn" onClick={() => setTemplateOpen((v) => !v)}>
                <WandSparkles size={13} /> 预置模板 <ChevronDown size={11} />
              </button>
              {templateOpen && (
                <div className="template-menu">
                  {SANDBOX_TEMPLATES.map((template) => (
                    <button key={template.id} type="button" onClick={() => insertTemplate(template.id)}>
                      <strong>{template.label}</strong><span>{template.description}</span>
                    </button>
                  ))}
                  <button type="button" onClick={() => {
                    const sample = sampleGraph({ skills: known.skills, servers: known.servers, plugins: known.plugins });
                    const keyed = remapIds(sample.nodes, sample.edges);
                    markDirty();
                    setNodes((items) => [...items, ...keyed.nodes as SandboxNode[]]);
                    setEdges((items) => [...items, ...keyed.edges as SandboxEdge[]]);
                    setTemplateOpen(false);
                  }}>
                    <strong>验收示例图</strong><span>Trigger → Skill + MCP → Restriction → Action</span>
                  </button>
                </div>
              )}
            </div>
            )}
            <button type="button" className="toolbar-btn" onClick={runValidation}><ListChecks size={13} /> 校验</button>
            <button type="button" className="toolbar-btn" onClick={() => setShowJson((v) => !v)}><FileCode2 size={13} /> JSON</button>
          </div>
          <div className="toolbar-group">
            {loaded && (() => {
              const meta = `${loaded.source === 'project' ? '项目' : loaded.source === 'global' ? '全局' : '示例'}${loaded.mergedWith ? ` · 与${loaded.mergedWith === 'project' ? '项目' : '全局'}规则合并生效` : ''}${dirty ? ' · 未保存' : ''}`;
              return <span className="toolbar-meta" title={meta}>{meta}</span>;
            })()}
            {paused && <span className="toolbar-meta" title="全部规则求值已旁路（运行态，重启自动恢复）">⏸ 规则已暂停</span>}
            <button type="button" className="toolbar-btn primary" onClick={() => void save()} disabled={preview}>
              <Save size={13} /> 保存沙盘
            </button>
          </div>
        </header>
        {status && <div className={`sandbox-status status-${status.kind}`} role="status">
          {status.text}
          {status.kind === 'error' && (
            <button type="button" className="sandbox-status-retry" onClick={() => setReloadKey((k) => k + 1)}>重试</button>
          )}
        </div>}
        {issues && (issues.errors.length > 0 || issues.warnings.length > 0) && (
          <div className="sandbox-issues">
            {issues.errors.map((text) => <p key={text} className="issue-error">✕ {text}</p>)}
            {issues.warnings.map((text) => <p key={text} className="issue-warn">⚠ {text}</p>)}
          </div>
        )}
        <ReactFlow
          nodes={displayNodes}
          edges={displayEdges}
          nodeTypes={nodeTypes}
          edgeTypes={edgeTypes}
          onNodesChange={handleNodesChange}
          onEdgesChange={handleEdgesChange}
          onConnect={onConnect}
          onConnectEnd={onConnectEnd}
          isValidConnection={isValidConnection}
          onDrop={onDrop}
          onDragOver={onDragOver}
          onNodeDoubleClick={onNodeDoubleClick}
          onDoubleClick={onCanvasDoubleClick}
          onSelectionChange={onSelectionChange}
          selectionOnDrag
          selectionMode={SelectionMode.Partial}
          panOnDrag={PAN_ON_DRAG}
          defaultEdgeOptions={DEFAULT_EDGE_OPTIONS}
          connectionRadius={32}
          fitView
          proOptions={PRO_OPTIONS}
          colorMode="dark"
          deleteKeyCode={['Backspace', 'Delete']}
        >
          <Background variant={BackgroundVariant.Dots} gap={22} size={1.4} color="rgba(148,163,184,0.22)" />
          <Controls showInteractive={false} />
          <MiniMap pannable zoomable className="sandbox-minimap" />
          {showJson && (
            <Panel position="bottom-left" className="sandbox-json-panel">
              <pre>{graphJson}</pre>
            </Panel>
          )}
          {trace && (
            <Panel position="top-center" className="sandbox-trace-banner">
              <span className={trace.blocked ? 'trace-blocked' : 'trace-live'}>
                {trace.blocked ? `⛔ ${trace.message ?? '调用被拦截'}` : `▶ 工具 ${trace.tool}（${trace.target || '任意目标'}）按规则放行`}
              </span>
            </Panel>
          )}
        </ReactFlow>
        {canvasNodes.length === 0 && !library && (
          <div className="sandbox-empty-hint" aria-hidden>
            {inSquad ? (
              <>
                <p>🏰 军团 {openSquad}：三步编排——① 拖入成员节点 ② 顶部成员的「派发」出口连成员 = 指挥 ③ 扩展「装配」出口连成员 = 授权</p>
                <p>新军团自带「general 指挥 → explore 成员」骨架；指挥至多一个；无指挥 = 一次性并行派发</p>
                <p>扩展连到指挥 = 仅指挥可用；主图扩展连军团节点 = 全员共享</p>
              </>
            ) : (
              <>
                <p>双击空白或按 <kbd>Tab</kbd> 打开节点库</p>
                <p>也可以点击左侧节点卡片直接放置</p>
              </>
            )}
          </div>
        )}
        {library && (
          <NodeLibrary
            anchor={{ x: library.x, y: library.y }}
            pending={library.pending}
            pendingLabel={library.pendingLabel}
            items={canvasLibraryItems}
            onPick={(entry, keepOpen) => {
              placeItem(entry, library.flow, library.pending);
              if (!keepOpen) setLibrary(null);
              else setLibrary((lib) => lib ? {
                ...lib,
                flow: { x: lib.flow.x + 28, y: lib.flow.y + 28 },
                pending: undefined, pendingLabel: undefined,
              } : lib);
            }}
            onClose={() => setLibrary(null)}
          />
        )}
      </div>

      {/* 右侧属性面板 */}
      <aside className="sandbox-props">
        {selected ? (
          <PropertyPanel node={selected} known={known} effectiveAfter={afterByNode.has(selected.id)} upstream={upstreamsOf(selected.id)} insideSquad={inSquad} onChange={patchNode} onDelete={deleteNode} />
        ) : (
          <div className="prop-empty">
            <Sparkles size={20} strokeWidth={1.5} />
            <p>从左侧拖入节点，或选择画布中的节点编辑属性。</p>
            <p className="prop-hint">连线规则：Trigger 从 ⚡ 出发；Requirement / Restriction / 必选扩展有「通过 / 未通过」两个出口；Action 是终点。</p>
          </div>
        )}
        <datalist id="maestro-tool-names">
          {KNOWN_TOOLS.map((tool) => <option key={tool} value={tool} />)}
          {known.servers.flatMap((server) => server.tools.map((tool) => `mcp__${server.name}__${tool.name}`)).map((tool) => <option key={tool} value={tool} />)}
        </datalist>
      </aside>
      <ConfirmDialog
        open={pendingScope !== null}
        onOpenChange={(open) => { if (!open) setPendingScope(null); }}
        title="切换规则作用域"
        description={`当前${scope === 'project' ? '项目' : '全局'}规则有未保存的修改，切换后将丢弃这些修改。仍要切换吗？`}
        confirmLabel="切换并丢弃"
        onConfirm={() => { if (pendingScope) setScope(pendingScope); }}
      />
    </div>
  );
}

export default function ArchitectureSandbox(props: SandboxProps) {
  return (
    <ReactFlowProvider>
      <SandboxInner {...props} />
    </ReactFlowProvider>
  );
}
