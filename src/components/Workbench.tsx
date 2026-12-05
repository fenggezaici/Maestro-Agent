import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import * as DropdownMenu from '@radix-ui/react-dropdown-menu';
import * as Popover from '@radix-ui/react-popover';
import * as Tooltip from '@radix-ui/react-tooltip';
import { Archive, ArchiveRestore, ArrowDown, ArrowUp, ArrowUpRight, Bot, BrainCircuit, ChartNoAxesColumnIncreasing, Check, ChevronDown, Clock3, Code2, Copy, FolderGit2, GitBranch, GitBranchPlus, LayoutGrid, HelpCircle, ListChecks, ListTodo, Monitor, Moon, PanelLeftClose, PanelLeftOpen, PanelRightClose, PanelRightOpen, Paperclip, Plus, Puzzle, Settings2, ShieldAlert, ShieldCheck, Sparkles, Square, Sun, WandSparkles, Zap } from 'lucide-react';
import type { Mode, PlanCard as Plan, PlanDecision, PlanStep, ProjectView, RunView, SessionBranch, SessionDetail, SessionView, Snapshot, RunMetrics } from '../api/types';
import CollapsibleBlock from './CollapsibleBlock';
import MaestroLogo from './MaestroLogo';
import TaskPlanPanel from './TaskPlanPanel';
import { preloadViewer } from '../viewer/loader';
import PlanCard from './PlanCard';
import ToolCallBlocks from './ToolCallBlocks';
import type { ActiveFile, ChangeScope, ListTab } from './RightPanel';
import { Choice, IconButton } from './ui';
import WorkbenchLayout from './WorkbenchLayout';
import ProjectSessions from './ProjectSessions';
import BranchSwitcher from './BranchSwitcher';
import { createEmptyDashboard, createMockDashboard, type DashboardData } from './activityMock';
import { activitySnapshotApi } from '../api/activity';
import { previewRevertRunChangesApi, revertRunChangesApi, runChangeNarrativeApi, runChangesApi, sessionChangesApi, sessionRunChangeSummariesApi, type RevertPreview, type RunChangeNarrative, type RunChangeSummary, type RunFileChange } from '../api/changes';
import ChangeSummaryCard from './ChangeSummaryCard';
import RevertChangesDialog from './RevertChangesDialog';
import { lineDiff } from '../lib/lineDiff';
import type { WorkbenchProject } from './workspace';
import SettingsPanel from './SettingsPanel';
import { NewProjectDialog, DeleteProjectDialog } from './NewProjectDialog';
import ErrorToast from './ErrorToast';
import ComposerControls from './ComposerControls';
import RightPanel from './RightPanel';
import type { ExplorerViewState } from './ExplorerPanel';
import ExtensionsView from './ExtensionsView';
import AppsView, { type AppsFocus } from './AppsView';
import AppsLauncher from './AppsLauncher';
import { fixtureConnector } from './appsFixture';
import { useConnectors } from '../hooks/useConnectors';
import useExtensions, { type ExtensionsController } from '../hooks/useExtensions';
import useSlashSources from '../hooks/useSlashSources';
import { extensionsApi } from '../api/extensions';
import { subagentsApi } from '../api/subagents';
import UserQuestionDialog from './UserQuestionDialog';
import { expandCommand, type SlashAction } from '../slashCommands';
import { formatShortcut, labels, readUiPreferences, saveUiPreferences, shortcutChord, type ShortcutAction, type UiPreferences, type UiView } from '../uiPreferences';
import { useWorkspaceLifecycle } from '../hooks/useWorkspace';
import { canonicalWorkspacePath, useWorkspaceStore } from '../stores/useWorkspaceStore';
import { useStickyScroll } from '../hooks/useStickyScroll';
import { I18nProvider } from '../i18n';
import CommandCenter, { type PaletteCommand } from './CommandCenter';
import { OPEN_WORKSPACE_FILE_EVENT } from './MarkdownMessage';
import { flattenFileTree } from '../commandCenter';
import { readPinnedSessions, savePinnedSessions } from '../sessionGroups';
import { mockExplorerFiles, mockSessionChanges, mockTurnChangeSummaries, mockTurnChanges } from './workbenchMock';
import { pickDirectory } from '../api/dialog';
import { agentStatus, pendingApproval, reviewFiles, type TimelineItem } from '../lib/conversation';
import { buildPlanImplementationPrompt, buildPlanRevisionPrompt } from '../lib/planActions';
import { useAppearance } from '../useAppearance';
import LocalAttachments, { type LocalAttachment } from './LocalAttachments';
import SessionStats from './SessionStats';
import ChatStream from './ChatStream';
import Composer, { type ComposerHandle } from './Composer';
import { resolveCapability } from '../modelCatalog';
import type { ProviderId } from '../modelCapabilities';

const ActivityDashboard = lazy(() => import('./ActivityDashboard'));
const ArchitectureSandbox = lazy(() => import('./ArchitectureSandbox'));
const EMPTY_PLAN: PlanStep[] = [];

/// sessionStorage 中的面板恢复快照：vite dev reload 后右栏保持原状。
type RestoredPanel = { reviewOpen?: boolean; listTab?: ListTab; activeFile?: ActiveFile | null };
function readRestoredPanel(key: string): RestoredPanel | null {
  try {
    const value = JSON.parse(sessionStorage.getItem(key) ?? 'null');
    return value && typeof value === 'object' ? value as RestoredPanel : null;
  } catch { return null; }
}
const MODE_LABEL: Record<Mode, string> = { plan: 'Plan 模式', code: 'Code 模式', confirm: 'Confirm 模式', auto: 'Auto 模式' };

export interface WorkbenchController {
  state: Snapshot; sessions: SessionView[]; projects?: ProjectView[]; selectedSessionId: number | null;
  liveTools?: Record<number, import('../api/types').ToolCallView[]>;
  subagents?: Record<string, import('../api/types').SubagentView>;
  liveTimeline?: Record<number, TimelineItem[]>;
  stoppingRunIds?: number[];
  /** Task-tracker steps for the selected session (per-session in the store). */
  currentPlan?: PlanStep[];
  /** Presentation override for the preview build; live derives it from the run. */
  planRunning?: boolean;
  /** Latest applied write path for live diff following. */
  lastChangedPath?: string | null;
  /** Bumped on workspace_changed; refreshes live change summaries. */
  workspaceTick?: number;
  /** Per-run change-narrative invalidation ticks (change_narrative_ready). */
  narrativeTicks?: Record<number, number>;
  detail: SessionDetail | null; branches?: SessionBranch[]; runs: RunView[]; loadingSession: boolean; pending: boolean; error: string | null;
  metrics?: Record<number, RunMetrics>;
  selectSession: (id: number | null) => void;
  selectProject?: (id: number | null) => void;
  createSession: (projectId?: number) => unknown;
  createProject?: (name: string, path?: string) => Promise<{ project?: ProjectView; error?: string }>;
  setProjectArchived?: (projectId: number, archived: boolean) => unknown;
  deleteProject?: (projectId: number) => Promise<{ error?: string } | undefined>;
  updateProjectPath?: (projectId: number, path: string) => Promise<{ error?: string }>;
  renameProject?: (projectId: number, name: string) => Promise<{ error?: string }>;
  setSessionArchived?: (sessionId: number, archived: boolean) => unknown;
  renameSession?: (sessionId: number, title: string) => unknown;
  deleteSession?: (sessionId: number) => unknown;
  forkFromRun?: (sessionId: number, runId: number) => Promise<SessionBranch | undefined>;
  switchBranch?: (sessionId: number, branchId: number) => Promise<SessionView | undefined>;
  start: (prompt: string, images?: string[]) => Promise<number | undefined>;
  cancel: (id: number) => unknown;
  pendingQuestion?: { runId: number; requestId: string; questions: import('../api/types').UserQuestion[] } | null;
  compactions?: import('../api/types').ContextCompaction[];
  compactSession?: (sessionId: number) => Promise<void>;
  answerQuestion?: (runId: number, requestId: string, answers: import('../api/types').QuestionAnswer[]) => Promise<void>;
  steer?: (runId: number, text: string) => Promise<void>;
  queueStart?: (prompt: string, images?: string[]) => void;
  resolveApproval?: (runId: number, decision: import('../api/types').ApprovalDecision, commandScope?: import('../api/types').CommandScope, feedback?: string) => unknown;
  setMode: (mode: Mode) => unknown;
  decidePlan: (plan: Plan, decision: PlanDecision) => unknown;
  /** 架构沙盘：最近一次工具调用的规则求值 Trace。 */
  architectureTrace?: import('../api/types').ArchitectureTrace | null;
  /** Untrusted `.maestro/` assets awaiting a trust decision. */
  trustPrompt?: import('../api/types').WorkspaceTrustStatus | null;
  /** Agent 自主分叉执行完成后的用户提示；sessionId 匹配当前会话时展示。 */
  branchNotice?: { sessionId: number; branchId: number; branchName: string; forkRunId: number; reason: string } | null;
  dismissBranchNotice?: () => void;
  trustWorkspace?: (path: string) => Promise<void>;
  refreshTrustStatus?: () => Promise<void>;
  dismissTrustPrompt?: () => void;
}

function mergeRunChanges(changes: RunFileChange[]): RunFileChange[] {
  const order: string[] = [];
  const merged = new Map<string, RunFileChange>();
  for (const change of changes) {
    const existing = merged.get(change.path);
    if (existing) {
      existing.after = change.after;
      existing.createdAt = Math.max(existing.createdAt, change.createdAt);
      // Same net-diff semantics as the backend merge — never sum per-write churn.
      const lines = lineDiff(existing.before, existing.after);
      existing.added = lines.filter((line) => line.kind === 'added').length;
      existing.removed = lines.filter((line) => line.kind === 'removed').length;
    } else {
      order.push(change.path);
      merged.set(change.path, { ...change });
    }
  }
  return order.map((path) => merged.get(path)!);
}

export default function Workbench({ controller: c, source = 'live', projects: suppliedProjects, onCreateProjectSession, sessionActions, extensions: suppliedExtensions }: {
  controller: WorkbenchController; source?: 'live' | 'preview'; projects?: WorkbenchProject[];
  extensions?: ExtensionsController;
  onCreateProjectSession?: (projectId: string) => void;
  sessionActions?: {
    rename?: (sessionId: number, title: string) => void;
    archive?: (sessionId: number, archived: boolean) => void;
    archiveProject?: (projectId: string, archived: boolean) => void;
    deleteProject?: (projectId: string) => void;
    deleteSession?: (sessionId: number) => void;
    createProject?: (name: string, path?: string) => Promise<string | null>;
    renameProject?: (projectId: string, name: string) => void;
    setProjectPath?: (projectId: string, path: string) => void;
  };
}) {
  const preview = source === 'preview';
  const [preferences, setPreferences] = useState(() => readUiPreferences(source));
  const updatePreferences = useCallback((value: UiPreferences) => { setPreferences(value); saveUiPreferences(source, value); }, [source]);
  const text = labels(preferences.language);
  const theme = useAppearance(preferences);
  const [capability, setCapability] = useState<{ model: string; provider: ProviderId | (string & {}); context: number | null }>({ model: '', provider: 'openai', context: null });
  const updateCapability = useCallback((model: string, provider: ProviderId | (string & {}), context: number | null) => setCapability({ model, provider, context }), []);
  const [attachments, setAttachments] = useState<LocalAttachment[]>([]);
  // 并行新任务开关：会话有活动 run 时，开启后提交不再插话而是并行启动新 run。
  const [parallelStart, setParallelStart] = useState(false);
  const [messageAttachments, setMessageAttachments] = useState<Record<number, LocalAttachment[]>>({});
  const attachmentUrls = useRef(new Set<string>());
  const fileInput = useRef<HTMLInputElement>(null);
  useEffect(() => () => { for (const url of attachmentUrls.current) URL.revokeObjectURL(url); attachmentUrls.current.clear(); }, []);
  // 会话重载后恢复已持久化的历史图片：内存态（本次提交写入）优先，
  // 只为缺少图片记录的 run 从 SessionDetail.runImages 重建可见附件。
  useEffect(() => {
    const persisted = c.detail?.runImages;
    if (!persisted) return;
    setMessageAttachments((current) => {
      const merged = { ...current };
      for (const [key, images] of Object.entries(persisted)) {
        const runId = Number(key);
        if (!images.length || merged[runId]?.some((item) => item.type === 'image' && item.dataUrl)) continue;
        const restored: LocalAttachment[] = images.map((dataUrl, index) => ({
          id: `persisted-${runId}-${index}`, name: '图片', type: 'image', url: dataUrl, dataUrl,
        }));
        merged[runId] = [...(merged[runId] ?? []), ...restored];
      }
      return merged;
    });
  }, [c.detail?.runImages]);
  const composerRef = useRef<ComposerHandle>(null);
  // 视图状态按会话存活（sessionStorage）：dev 下 agent 写 src/ 会触发 vite
  // 整页 reload，持久化让 Workbench remount 后回到点击前视图，而不是落回
  // startupView（曾表现为「点文件后主面板跳到活动页」）。冷启动仍读 startupView。
  const navStorageKey = `maestro.ui.nav.${source}`;
  const [navigation, setNavigation] = useState<UiView>(() => {
    try {
      const saved = sessionStorage.getItem(navStorageKey);
      if (saved && (['agents', 'activity', 'automations', 'apps', 'extensions', 'sandbox'] as UiView[]).includes(saved as UiView)) {
        return saved as UiView;
      }
    } catch { /* Storage unavailable. */ }
    return preferences.startupView;
  });
  const panelStorageKey = `maestro.ui.panel.${source}`;
  const restoredPanel = useMemo(() => readRestoredPanel(panelStorageKey),
    // eslint-disable-next-line react-hooks/exhaustive-deps -- read once on mount
    []);
  const [selectedPlanId, setSelectedPlanId] = useState<number | null>(null);
  const [reviewOpen, setReviewOpen] = useState(() => restoredPanel?.reviewOpen === true);
  // 侧栏显隐是 chrome 级布局偏好（区别于 review 的会话级 sessionStorage）——localStorage 跨重启保留。
  const [sidebarOpen, setSidebarOpen] = useState(() => {
    try { return localStorage.getItem('maestro.sidebar.open.v1') !== '0'; } catch { return true; }
  });
  useEffect(() => {
    try { localStorage.setItem('maestro.sidebar.open.v1', sidebarOpen ? '1' : '0'); } catch { /* UI only. */ }
  }, [sidebarOpen]);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsVersion, setSettingsVersion] = useState(0);
  // 扩展面板「编辑 / 新建子智能体」深链目标：{name:null} 表示新建草稿。
  const [agentFocus, setAgentFocus] = useState<{ name: string | null; tick: number } | null>(null);
  const [newProjectOpen, setNewProjectOpen] = useState(false);
  const [deleteTarget, setDeleteTarget] = useState<WorkbenchProject | null>(null);
  const [activeSubagentId, setActiveSubagentId] = useState<string | null>(null);
  const [listTab, setListTab] = useState<ListTab>(() => restoredPanel?.listTab && ['explorer', 'changes', 'tasks', 'subagents', 'browser', 'git'].includes(restoredPanel.listTab) ? restoredPanel.listTab : 'changes');
  const [openTabs, setOpenTabs] = useState<ListTab[]>(['explorer', 'changes']);
  const tasksDismissed = useRef(false);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [pinnedIds, setPinnedIds] = useState<number[]>(() => readPinnedSessions(source));
  useWorkspaceLifecycle(!preview && ((reviewOpen && listTab === 'explorer' && openTabs.includes('explorer')) || paletteOpen));
  const workspaceTree = useWorkspaceStore((state) => state.tree);
  const workspaceLoading = useWorkspaceStore((state) => state.loading);
  const [explorerView, setExplorerView] = useState<ExplorerViewState>({ selected: null, closedFolders: [] });
  const liveExtensions = useExtensions(!preview && (navigation === 'extensions' || navigation === 'sandbox'));
  const extensions = suppliedExtensions ?? liveExtensions;
  const [appsOpen, setAppsOpen] = useState(false);
  const [appFocus, setAppFocus] = useState<AppsFocus | null>(null);
  // 应用连接：导航弹层与 Apps 视图共享同一数据源；懒激活——只在弹层打开或
  // 处于 Apps 视图时拉取，preview 不发 IPC，挂载期也不抢占内核订阅顺序。
  const connectors = useConnectors(!preview && (appsOpen || navigation === 'apps'));
  const focusApp = useCallback((id: number | null, tab: 'boards' | 'settings', setup: 'new' | 'edit' | null = null) => {
    setAppFocus({ id, tab, setup, tick: Date.now() });
    setNavigation('apps');
    setAppsOpen(false);
  }, []);
  const [toastError, setToastError] = useState<string | null>(null);
  const dismissToast = useCallback(() => setToastError(null), []);
  const [activeFile, setActiveFile] = useState<ActiveFile | null>(() => restoredPanel?.activeFile ?? null);
  const [turnSummaries, setTurnSummaries] = useState<Record<number, RunChangeSummary>>(() => preview ? mockTurnChangeSummaries : {});
  const [turnChanges, setTurnChanges] = useState<Record<number, RunFileChange[]>>(() => preview ? mockTurnChanges : {});
  const [turnChangesLoading, setTurnChangesLoading] = useState<Record<number, boolean>>({});
  const [turnChangesError, setTurnChangesError] = useState<Record<number, string | null>>({});
  const [turnNarratives, setTurnNarratives] = useState<Record<number, RunChangeNarrative>>({});
  const narrativeTicks = c.narrativeTicks ?? {};
  const narrativeSeen = useRef<Record<number, number>>({});
  const [sessionChanges, setSessionChanges] = useState<RunFileChange[]>(() => preview ? mockSessionChanges : []);
  const [changeScope, setChangeScopeState] = useState<ChangeScope>(() => {
    try { return localStorage.getItem('maestro.ui.changeScope') === 'session' ? 'session' : 'latest'; } catch { return 'latest'; }
  });
  const setChangeScope = useCallback((scope: ChangeScope) => {
    setChangeScopeState(scope);
    try { localStorage.setItem('maestro.ui.changeScope', scope); } catch { /* quota */ }
  }, []);
  const [revertRunId, setRevertRunId] = useState<number | null>(null);
  const [revertOpen, setRevertOpen] = useState(false);
  const [revertPreview, setRevertPreview] = useState<RevertPreview | null>(null);
  const [revertLoading, setRevertLoading] = useState(false);
  const [reverting, setReverting] = useState(false);
  const [revertError, setRevertError] = useState<string | null>(null);
  const autoFollowChanges = useRef(true);
  const changeLedgerRevision = useRef(0);
  const togglePin = useCallback((sessionId: number, pinned: boolean) => {
    setPinnedIds((current) => {
      const next = pinned ? [...current, sessionId] : current.filter((id) => id !== sessionId);
      savePinnedSessions(source, next);
      return next;
    });
  }, [source]);
  const paletteFiles = useMemo(() => preview
    ? mockExplorerFiles.map((file) => ({ path: file.path, name: file.path.split('/').pop() ?? file.path }))
    : flattenFileTree(workspaceTree), [preview, workspaceTree]);
  const history = useRef<HTMLDivElement>(null);
  const [atBottom, setAtBottom] = useState(true);
  const scroll = useStickyScroll(history, {
    onNearBottom: (near) => setAtBottom((current) => (current === near ? current : near)),
  });
  const [pinnedProjects, setPinnedProjects] = useState<string[]>(() => { try { return JSON.parse(localStorage.getItem('maestro.ui.pinnedProjects') ?? '[]'); } catch { return []; } });
  useEffect(() => { try { localStorage.setItem('maestro.ui.pinnedProjects', JSON.stringify(pinnedProjects)); } catch { /* quota */ } }, [pinnedProjects]);
  const lastSession = useRef(c.selectedSessionId);
  const plans = useMemo(() => c.detail?.plans ?? [], [c.detail?.plans]);
  const planSteps = c.currentPlan ?? EMPTY_PLAN;
  const planCompleted = planSteps.filter((step) => step.status === 'completed').length;
  const lastChangedPath = c.lastChangedPath ?? null;
  const stoppingActiveRun = (c.stoppingRunIds?.length ?? 0) > 0;
  const planRunning = !stoppingActiveRun && (c.planRunning ?? (c.state.activeRun?.status === 'running' && c.state.activeRun.sessionId === c.selectedSessionId));
  const approval = useMemo(() => pendingApproval(c.liveTools), [c.liveTools]);
  const sessionRuns = useMemo(() => c.runs.filter((run) => run.sessionId === c.selectedSessionId).sort((a, b) => a.id - b.id), [c.runs, c.selectedSessionId]);
  const sessionRunIds = useMemo(() => sessionRuns.map((run) => run.id), [sessionRuns]);
  const focusedRun = useMemo(() => {
    const active = c.state.activeRun?.status === 'running' && c.state.activeRun.sessionId === c.selectedSessionId ? c.state.activeRun : null;
    if (active) return active;
    return sessionRuns.reduce<RunView | null>((latest, run) => {
      if (run.status === 'running') return latest;
      return latest == null || run.id > latest.id ? run : latest;
    }, null);
  }, [c.state.activeRun, c.selectedSessionId, sessionRuns]);
  const focusedTurnIndex = focusedRun ? sessionRuns.findIndex((run) => run.id === focusedRun.id) : -1;
  const revertedRunIds = useMemo(() => Object.entries(turnSummaries).filter(([, summary]) => summary.state === 'reverted').map(([runId]) => Number(runId)), [turnSummaries]);
  const focusedReverted = focusedRun != null && turnSummaries[focusedRun.id]?.state === 'reverted';
  const latestAppliedChanges = useMemo(() => focusedRun == null || focusedReverted ? [] : turnChanges[focusedRun.id] ?? [], [focusedRun, focusedReverted, turnChanges]);
  const appliedChanges = useMemo(() => changeScope === 'latest' ? latestAppliedChanges : sessionChanges, [changeScope, latestAppliedChanges, sessionChanges]);
  const liveOverlayRunIds = useMemo(() => changeScope === 'latest' ? (focusedRun ? [focusedRun.id] : []) : sessionRunIds, [changeScope, focusedRun, sessionRunIds]);
  const panelReviewFiles = useMemo(() => reviewFiles({
    liveTools: c.liveTools,
    pending: approval,
    plans,
    appliedChanges,
    liveOverlayRunIds,
    revertedRunIds,
  }), [c.liveTools, approval, plans, appliedChanges, liveOverlayRunIds, revertedRunIds]);
  const changeScopeLabel = changeScope === 'session'
    ? '会话累计 · 净差异'
    : focusedRun && focusedTurnIndex >= 0
      ? `第 ${focusedTurnIndex + 1} 轮 · ${focusedRun.status === 'running' ? '运行中' : '已结束'}`
      : '最新一轮';
  const status = agentStatus({ running: !stoppingActiveRun && (c.state.activeRun?.status === 'running' || (c.runs ?? []).some((run) => run.status === 'running')), liveCalls: c.selectedSessionId != null ? c.liveTools?.[c.selectedSessionId] : undefined, reasoning: Object.values(c.liveTimeline ?? {}).some((items) => items.some((item) => item.kind === 'reasoning' && item.segment.endedAt === undefined)) ? 'x' : '', hasApproval: Boolean(approval) });
  // 架构规则红色拦截反馈：仅展示与当前会话当前运行相关的最近一次 Trace。
  const architectureWarning = useMemo(() => {
    const trace = c.architectureTrace;
    if (!trace?.blocked || trace.sessionId !== c.selectedSessionId) return null;
    const runId = c.state.activeRun?.id ?? c.state.lastRun?.id ?? null;
    if (runId !== null && trace.runId !== runId) return null;
    return trace.message ?? '工具调用被架构规则拦截。';
  }, [c.architectureTrace, c.selectedSessionId, c.state.activeRun?.id, c.state.lastRun?.id]);
  // Surface suspended tool calls in the Review pane the moment they appear —
  // the diff/command preview is what the user actually approves.
  useEffect(() => {
    if (approval) {
      setListTab('changes');
      // Pre-select the pending file without opening the panel — the panel
      // only slides in on explicit user intent (change/stat clicks).
      if (approval.preview?.kind === 'write') setActiveFile({ kind: 'change', path: approval.preview.path });
    }
  }, [approval]);
  // The Tasks list is only meaningful while the selected session has a plan.
  useEffect(() => {
    if (planSteps.length === 0 || tasksDismissed.current) return;
    if (openTabs.length === 0) setListTab('tasks');
    setOpenTabs((current) => current.includes('tasks') ? current : [...current, 'tasks']);
  }, [planSteps.length, openTabs.length]);
  const session = c.sessions.find((item) => item.id === c.selectedSessionId);
  const projects: WorkbenchProject[] = suppliedProjects ?? (c.projects ?? []).filter((project) => !project.archived).map((project) => ({
    id: String(project.id), name: project.name, path: project.path,
    sessions: c.sessions.filter((item) => item.projectId === project.id && !item.archived),
    archivedSessions: c.sessions.filter((item) => item.projectId === project.id && item.archived),
  }));
  const archivedProjects = (suppliedProjects ?? []).filter((project) => project.archived).map((project) => ({ key: project.id, numeric: null as number | null, name: project.name }))
    .concat(suppliedProjects ? [] : (c.projects ?? []).filter((project) => project.archived).map((project) => ({ key: String(project.id), numeric: project.id, name: project.name })));
  const currentProject = projects.find((project) => project.sessions.some((item) => item.id === c.selectedSessionId)) ?? projects[0] ?? { id: 'local', name: 'Maestro-Agent', sessions: [] };
  const [liveDashboard, setLiveDashboard] = useState<DashboardData | null>(null);
  const [activityError, setActivityError] = useState<string | null>(null);
  // Activity 默认全局口径（与 ZCode 用量统计一致：跨所有项目）；
  // 此前静默跟随当前会话所属项目，其他项目的改动在该视图下不可见。
  const [activityScope, setActivityScope] = useState<'all' | number>('all');
  const activityScopes = useMemo(() => [
    // 'all' 的显示名在 ActivityDashboard 内按语言取 t.actScopeAll（此组件在 I18nProvider 外层）。
    { id: 'all' as const, name: '' },
    ...projects.filter((project) => Number.isFinite(Number(project.id))).map((project) => ({ id: Number(project.id), name: project.name })),
  ], [projects]);
  useEffect(() => {
    if (preview || navigation !== 'activity') return;
    let cancelled = false;
    setActivityError(null);
    setLiveDashboard(null);
    void activitySnapshotApi(activityScope === 'all' ? undefined : activityScope)
      .then((snapshot) => { if (!cancelled) setLiveDashboard(snapshot); })
      .catch((reason) => { if (!cancelled) setActivityError(reason instanceof Error ? reason.message : String(reason)); });
    return () => { cancelled = true; };
  }, [preview, navigation, activityScope]);

  const refreshChangeLedger = useCallback(async (sessionId: number, revision: number) => {
    const [summaries, rows] = await Promise.all([
      sessionRunChangeSummariesApi(sessionId),
      sessionChangesApi(sessionId),
    ]);
    if (revision !== changeLedgerRevision.current) return;
    setTurnSummaries(Object.fromEntries(summaries.map((entry) => [entry.runId, { files: entry.files, additions: entry.additions, deletions: entry.deletions, state: entry.state }])));
    setSessionChanges(rows);
    // 终态刷新是权威事实：清理明细缓存，展开时按 run 重新取，撤销后不会留旧 diff。
    setTurnChanges({});
    setTurnChangesError({});
  }, []);

  const terminalLedgerKey = `${c.state.lastRun?.id ?? 0}:${c.state.lastRun?.status ?? ''}`;
  useEffect(() => {
    if (preview) return;
    const revision = ++changeLedgerRevision.current;
    if (c.selectedSessionId == null) { setTurnSummaries({}); setSessionChanges([]); setTurnChanges({}); return; }
    let cancelled = false;
    const sessionId = c.selectedSessionId;
    void refreshChangeLedger(sessionId, revision).catch(() => {
      if (!cancelled) setToastError('读取会话变更记录失败');
    });
    return () => { cancelled = true; };
  }, [preview, c.selectedSessionId, terminalLedgerKey, refreshChangeLedger]);

  const loadRunChanges = useCallback((runId: number) => {
    if (turnChanges[runId] || turnChangesLoading[runId]) return;
    setTurnChangesLoading((current) => ({ ...current, [runId]: true }));
    setTurnChangesError((current) => ({ ...current, [runId]: null }));
    void runChangesApi(runId)
      .then((rows) => setTurnChanges((current) => ({ ...current, [runId]: mergeRunChanges(rows) })))
      .catch(() => setTurnChangesError((current) => ({ ...current, [runId]: '读取变更明细失败' })))
      .finally(() => setTurnChangesLoading((current) => ({ ...current, [runId]: false })));
  }, [turnChanges, turnChangesLoading]);

  const loadNarrative = useCallback((runId: number) => {
    void runChangeNarrativeApi(runId)
      .then((row) => { if (row) setTurnNarratives((current) => ({ ...current, [runId]: row })); })
      .catch(() => { /* 说明缺失不阻塞卡片——静默 */ });
  }, []);

  // change_narrative_ready 事件经 store tick 转发：状态翻转即定点重拉。
  useEffect(() => {
    if (preview) return;
    for (const [key, tick] of Object.entries(narrativeTicks)) {
      const runId = Number(key);
      if (narrativeSeen.current[runId] === tick) continue;
      narrativeSeen.current[runId] = tick;
      loadNarrative(runId);
    }
  }, [narrativeTicks, preview, loadNarrative]);

  useEffect(() => {
    if (preview || changeScope !== 'latest' || !focusedRun || focusedRun.status === 'running') return;
    loadRunChanges(focusedRun.id);
  }, [preview, changeScope, focusedRun?.id, focusedRun?.status, loadRunChanges]);
  const activeRunChangeId = activeFile?.kind === 'run-change' ? activeFile.runId : null;
  useEffect(() => {
    if (!preview && activeRunChangeId != null) loadRunChanges(activeRunChangeId);
  }, [preview, activeRunChangeId, loadRunChanges]);


  const previewRevert = useCallback((runId: number) => {
    setRevertRunId(runId);
    setRevertOpen(true); setRevertLoading(true); setRevertError(null); setRevertPreview(null);
    void previewRevertRunChangesApi(runId)
      .then(setRevertPreview)
      .catch((reason) => setRevertError(reason instanceof Error ? reason.message : String(reason)))
      .finally(() => setRevertLoading(false));
  }, []);

  const applyRevert = () => {
    if (revertRunId == null || c.selectedSessionId == null) return;
    const runId = revertRunId;
    const sessionId = c.selectedSessionId;
    setReverting(true); setRevertError(null);
    void revertRunChangesApi(runId, sessionId)
      .then((result) => {
        if (result.conflicts.length) setToastError(`以下文件未撤销：${result.conflicts.join('、')}`);
        setRevertOpen(false); setRevertPreview(null); setRevertRunId(null);
        void useWorkspaceStore.getState().refresh();
        void refreshChangeLedger(sessionId, ++changeLedgerRevision.current).catch(() => {});
      })
      .catch((reason) => setRevertError(reason instanceof Error ? reason.message : String(reason)))
      .finally(() => setReverting(false));
  };

  const dashboardData = useMemo(() => preview ? createMockDashboard(currentProject) : liveDashboard ?? createEmptyDashboard(), [preview, currentProject, liveDashboard]);
  const running = !stoppingActiveRun && c.state.activeRun?.status === 'running';
  const blocked = preview || !c.state.ready || c.pending;
  // Stable array identity: a fresh Object.values() per render would defeat
  // memo(RightPanel) on every kernel event, not just on subagent updates.
  const sessionSubagents = useMemo(() => Object.values(c.subagents ?? {}), [c.subagents])
    .filter((trace) => trace.sessionId === c.selectedSessionId)
    .sort((a, b) => a.startedAt - b.startedAt);
  const subagentById = useCallback((id: string) => c.subagents?.[id], [c.subagents]);
  const openSubagent = useCallback((id: string) => {
    setActiveSubagentId(id);
    setOpenTabs((current) => current.includes('subagents') ? current : [...current, 'subagents']);
    setListTab('subagents');
    setReviewOpen(true);
  }, []);
  const cancelSubagent = useCallback((id: string) => {
    const trace = c.subagents?.[id];
    if (trace) void subagentsApi.cancel(trace.runId, id);
  }, [c.subagents]);
  const slashSources = useSlashSources(!preview && c.state.ready, `${currentProject.id}:${c.workspaceTick ?? 0}`);
  const slashActions: SlashAction[] = [
    { id: 'plan', description: '切换到 Plan 模式（只读分析，白名单命令逐项批准）', disabled: running || c.state.mode === 'plan', run: () => void c.setMode('plan') },
    { id: 'code', description: '切换到 Code 模式（写入直接执行）', disabled: running || c.state.mode === 'code', run: () => void c.setMode('code') },
    { id: 'confirm', description: '切换到 Confirm 模式（每个工具都需确认）', disabled: running || c.state.mode === 'confirm', run: () => void c.setMode('confirm') },
    { id: 'auto', description: '切换到 Auto 模式（已开放工具直接执行）', disabled: running || c.state.mode === 'auto', run: () => void c.setMode('auto') },
    { id: 'new', description: '在当前项目新建会话', disabled: projects.length === 0 || c.pending, run: () => { const numeric = Number(currentProject.id); if (Number.isFinite(numeric)) void c.createSession(numeric); } },
    { id: 'stop', description: '停止当前生成', disabled: !running || !c.state.activeRun, run: () => { if (c.state.activeRun) c.cancel(c.state.activeRun.id); } },
    { id: 'compact', description: '压缩当前会话上下文', disabled: running || c.selectedSessionId === null || !c.compactSession, run: () => { if (c.selectedSessionId && c.compactSession) void c.compactSession(c.selectedSessionId); } },
    { id: 'review', description: '切换右侧审查面板', run: () => setReviewOpen((value) => !value) },
    { id: 'sidebar', description: '切换左侧会话面板', run: () => setSidebarOpen((value) => !value) },
    { id: 'extensions', description: '打开扩展（Skills / MCP）', run: () => setNavigation('extensions') },
    { id: 'activity', description: '打开活动面板', run: () => setNavigation('activity') },
    { id: 'settings', description: '打开设置', run: () => setSettingsOpen(true) },
    { id: 'clear', description: '清空输入框', run: () => composerRef.current?.clear() },
  ];
  const runSlashCommand = (name: string, args: string) => {
    if (preview) { setToastError('预览模式不支持自定义命令'); return; }
    void extensionsApi.readCommand(name)
      .then((body) => composerRef.current?.setText(expandCommand(body, args)))
      .catch((reason) => setToastError(reason instanceof Error ? reason.message : String(reason)));
  };

  const addTab = useCallback((tab: ListTab) => {
    setOpenTabs((current) => current.includes(tab) ? current : [...current, tab]);
    setListTab(tab);
  }, []);
  const openTasks = () => {
    tasksDismissed.current = false;
    addTab('tasks');
    setReviewOpen(true);
  };
  const closeTab = useCallback((tab: ListTab) => {
    const index = openTabs.indexOf(tab);
    const next = openTabs.filter((item) => item !== tab);
    setOpenTabs(next);
    if (listTab === tab) {
      const neighbor = next[index] ?? next[index - 1];
      if (neighbor) setListTab(neighbor);
    }
    if (tab === 'tasks') tasksDismissed.current = true;
  }, [openTabs, listTab]);

  useEffect(() => {
    try { sessionStorage.setItem(navStorageKey, navigation); } catch { /* Storage unavailable. */ }
  }, [navigation, navStorageKey]);
  useEffect(() => {
    try { sessionStorage.setItem(panelStorageKey, JSON.stringify({ reviewOpen, listTab, activeFile })); } catch { /* Storage unavailable. */ }
  }, [reviewOpen, listTab, activeFile, panelStorageKey]);
  // Remount 只恢复了 activeFile 的指针；文件内容随模块状态丢失。等工作区
  // root 就绪后补一次 selectFile —— 这是 reload 后「首点加载不出来」的另一半。
  const restoredFilePending = useRef<string | null>(
    restoredPanel?.activeFile?.kind === 'workspace' ? restoredPanel.activeFile.path : null,
  );
  useEffect(() => {
    const pending = restoredFilePending.current;
    if (!pending || preview || !reviewOpen || listTab !== 'explorer'
      || activeFile?.kind !== 'workspace' || activeFile.path !== pending
      || !useWorkspaceStore.getState().info?.path) return;
    restoredFilePending.current = null;
    const store = useWorkspaceStore.getState();
    if (store.selectedPath !== pending) void store.selectFile(pending, currentProject.path || undefined);
  }, [preview, reviewOpen, listTab, activeFile, currentProject.path]);
  useEffect(() => { if (c.error) setToastError(c.error); }, [c.error]);
  // The `workspace_trust_required` event does not replay — poll once per
  // mount/project so a reload still surfaces the prompt.
  useEffect(() => {
    if (!preview && c.state.ready && c.refreshTrustStatus) void c.refreshTrustStatus().catch(() => {});
  }, [preview, c.state.ready, currentProject.id]);
  useEffect(() => { autoFollowChanges.current = true; }, [c.state.activeRun?.id]);
  const changeViewKey = `${c.selectedSessionId ?? 0}:${changeScope}:${focusedRun?.id ?? 0}`;
  const previousChangeViewKey = useRef(changeViewKey);
  useEffect(() => {
    if (previousChangeViewKey.current === changeViewKey) return;
    previousChangeViewKey.current = changeViewKey;
    setActiveFile((current) => current?.kind === 'change' ? null : current);
  }, [changeViewKey]);
  useEffect(() => {
    if (!reviewOpen || listTab !== 'changes' || !autoFollowChanges.current || !lastChangedPath) return;
    if (!panelReviewFiles.some((file) => file.path === lastChangedPath)) return;
    setActiveFile({ kind: 'change', path: lastChangedPath });
  }, [lastChangedPath, reviewOpen, listTab, panelReviewFiles]);
  useEffect(() => {
    // Warm the viewer chunk as soon as the first frame settles so the first
    // file click does not pay the import. requestIdleCallback keeps it off the
    // startup critical path; the timer is the fallback for busy/headless envs.
    const ric = (window as Partial<Window>).requestIdleCallback;
    const id = ric ? ric(() => preloadViewer()) : window.setTimeout(preloadViewer, 400);
    return () => { if (ric) window.cancelIdleCallback(id); else window.clearTimeout(id); };
  }, []);

  const paletteCommands = useMemo<PaletteCommand[]>(() => {
    const themeIcon = preferences.theme === 'light' ? <Sun size={14} /> : preferences.theme === 'system' ? <Monitor size={14} /> : <Moon size={14} />;
    const cycleTheme = () => updatePreferences({ ...preferences, theme: preferences.theme === 'dark' ? 'light' : preferences.theme === 'light' ? 'system' : 'dark' });
    const newSession = () => {
      setNavigation('agents');
      if (preview) { onCreateProjectSession?.(currentProject.id); return; }
      const numeric = Number(currentProject.id);
      if (Number.isFinite(numeric)) void c.createSession(numeric);
    };
    return [
      { id: 'new-session', label: '新建会话', icon: <Plus size={14} />, disabled: projects.length === 0 || (preview ? !onCreateProjectSession : !c.state.ready || c.pending), run: newSession },
      { id: 'new-project', label: '新建项目…', icon: <FolderGit2 size={14} />, run: () => setNewProjectOpen(true) },
      { id: 'agents', label: 'Go to Agents', icon: <Bot size={14} />, run: () => setNavigation('agents') },
      { id: 'activity', label: 'Go to Activity', hint: formatShortcut(preferences.shortcuts.activity), icon: <ChartNoAxesColumnIncreasing size={14} />, run: () => setNavigation('activity') },
      { id: 'apps', label: 'Go to Apps', icon: <LayoutGrid size={14} />, run: () => setNavigation('apps') },
      { id: 'extensions', label: 'Go to Extensions', hint: formatShortcut(preferences.shortcuts.extensions), icon: <Puzzle size={14} />, run: () => setNavigation('extensions') },
      { id: 'sandbox', label: 'Go to Architecture Sandbox', icon: <GitBranchPlus size={14} />, run: () => setNavigation('sandbox') },
      { id: 'automations', label: 'Go to Automations', icon: <Zap size={14} />, run: () => setNavigation('automations') },
      { id: 'review', label: 'Toggle Review Panel', hint: formatShortcut(preferences.shortcuts.review), icon: <PanelRightOpen size={14} />, run: () => setReviewOpen((value) => !value) },
      { id: 'sidebar', label: 'Toggle Sidebar', hint: formatShortcut(preferences.shortcuts.sidebar), icon: <PanelLeftOpen size={14} />, run: () => setSidebarOpen((value) => !value) },
      { id: 'settings', label: 'Open Settings', hint: formatShortcut(preferences.shortcuts.settings), icon: <Settings2 size={14} />, run: () => setSettingsOpen(true) },
      { id: 'theme', label: `Theme: ${preferences.theme} (cycle)`, icon: themeIcon, run: cycleTheme },
      { id: 'mode-plan', label: 'Switch to Plan mode', icon: <ListChecks size={14} />, disabled: c.state.mode === 'plan', run: () => void c.setMode('plan') },
      { id: 'mode-code', label: 'Switch to Code mode', icon: <Code2 size={14} />, disabled: c.state.mode === 'code', run: () => void c.setMode('code') },
      { id: 'mode-confirm', label: 'Switch to Confirm mode', icon: <ShieldCheck size={14} />, disabled: c.state.mode === 'confirm', run: () => void c.setMode('confirm') },
      { id: 'mode-auto', label: 'Switch to Auto mode', icon: <Zap size={14} />, disabled: c.state.mode === 'auto', run: () => void c.setMode('auto') },
    ];
  }, [preferences, updatePreferences, preview, onCreateProjectSession, currentProject.id, projects.length, c]);

  useEffect(() => {
    if (!preview && currentProject.path) void useWorkspaceStore.getState().selectWorkspace(currentProject.path);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- workspace object identity changes every render; only the project context matters.
  }, [preview, currentProject.id, currentProject.path]);

  useEffect(() => {
    if (lastSession.current !== c.selectedSessionId) {
      setActiveSubagentId(null);
      lastSession.current = c.selectedSessionId;
      scroll.reset();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- reset only when the conversation changes.
  }, [c.selectedSessionId]);

  useEffect(() => {
    if (navigation === 'agents') scroll.reset();
    // eslint-disable-next-line react-hooks/exhaustive-deps -- returning to the chat should follow new output.
  }, [navigation]);

  async function submit(event: FormEvent<HTMLFormElement>, value: string): Promise<boolean> {
    event.preventDefault();
    const bytes = new TextEncoder().encode(value.trim()).length;
    if (blocked || bytes === 0 || bytes > 8192) return false;
    scroll.reset();
    const submitted = value;
    const sentAttachments = attachments;
    const images = sentAttachments.map((item) => item.dataUrl).filter((url): url is string => Boolean(url));
    const texts = sentAttachments.filter((item) => item.text).map((item) => `

\`\`\`${item.name}
${item.text}\`\`\``).join('');
    // >3MiB 的图片没有 dataUrl 不会随消息发送——之前静默丢失且卡片误标已发送。
    const unsentImages = sentAttachments.filter((item) => item.type === 'image' && !item.dataUrl).length;
    if (unsentImages) setToastError(`${unsentImages} 张图片无法解码或压缩后仍超 3 MiB，仅作本地预览不会发送`);
    if (images.length && !preview) {
      const vision = resolveCapability(capability.model, capability.provider).vision;
      if (!vision) { setToastError('当前模型不支持视觉输入，请先移除图片附件'); return false; }
    }
    // 运行中插话：run 活动且非停止中——即时注入下一轮上下文纠偏，
    // 不打断已完成的工具进度（ZCode/Claude Code steering 对应物）。
    // 并行语义：steer 目标是本会话最新的活动 run；用户打开「并行新任务」
    // 开关时跳过插话直接落到底部 start，与现有 run 并行执行。
    const sessionActiveRun = !parallelStart
      ? [...(c.state.activeRuns ?? [])].filter((run) => run.sessionId === c.selectedSessionId && run.status === 'running').at(-1) ?? null
      : null;
    if (running && sessionActiveRun) {
      if (images.length) { setToastError('插话仅支持文本，请先移除图片附件'); return false; }
      void c.steer?.(sessionActiveRun.id, submitted + texts);
      setAttachments([]);
      return true;
    }
    const runId = await c.start(submitted + texts, images.length ? images : undefined);
    // The composer clears only when the run was accepted; a failed start keeps
    // the draft so the user can retry.
    if (runId === undefined) return false;
    setMessageAttachments((current) => ({ ...current, [runId]: sentAttachments }));
    setAttachments([]);
    return true;
  }

const reviewPlan = useCallback((id: number) => { setSelectedPlanId(id); setListTab('changes'); setReviewOpen(true); }, []);
  const selectReviewFile = useCallback((path: string) => { autoFollowChanges.current = false; setListTab('changes'); setReviewOpen(true); setActiveFile({ kind: 'change', path }); }, []);
  const openWorkspaceFile = useCallback((rawPath: string) => {
    const normalized = rawPath.replaceAll(String.fromCharCode(92), '/');
    const path = canonicalWorkspacePath(normalized, currentProject.path) ?? normalized;
    if (!path) return;
    setReviewOpen(true);
    setListTab('explorer');
    setActiveFile({ kind: 'workspace', path });
    if (!preview) void useWorkspaceStore.getState().selectFile(path, currentProject.path || undefined);
  }, [preview, currentProject.path]);

  // Stable identities for the chat subtree: without these, memo(ChatStream)
  // never matches and every keystroke re-renders the whole history.
  const scrollApi = useRef(scroll);
  scrollApi.current = scroll;
  const compactions = useMemo(() => c.compactions ?? [], [c.compactions]);
  const implementPlan = useCallback((plan: Plan) => {
    if (preview) return;
    void (async () => {
      const decided = await c.decidePlan?.(plan, 'approve');
      // decidePlan 的失败已写入全局错误条；只有审批真正落库后才允许自动开工。
      if (!decided) return;
      await c.start(buildPlanImplementationPrompt(plan));
    })();
  }, [c.decidePlan, c.start, preview]);
  const revisePlan = useCallback((plan: Plan, feedback: string) => {
    if (preview) return;
    void (async () => {
      // 修订必须是只读规划运行；用户可能在计划生成后手动切走过模式。
      if (c.state.mode !== 'plan') await c.setMode?.('plan');
      await c.start(buildPlanRevisionPrompt(plan, feedback));
    })();
  }, [c.start, c.setMode, c.state.mode, preview]);
  const handleEditPrompt = useCallback((text: string) => { composerRef.current?.setText(text); }, []);
  const handleJumpToTurn = useCallback((runId: number) => {
    const root = history.current;
    const turn = root?.querySelector<HTMLElement>(`[data-turn-id="${runId}"]`);
    if (!root || !turn) return;
    const top = root.scrollTop + turn.getBoundingClientRect().top - root.getBoundingClientRect().top - 12;
    scrollApi.current.scrollToTop(top);
  }, []);
  const handleResolveApproval = useCallback((runId: number, decision: Parameters<NonNullable<typeof c.resolveApproval>>[1], commandScope?: Parameters<NonNullable<typeof c.resolveApproval>>[2], feedback?: string) => {
    void c.resolveApproval?.(runId, decision, commandScope, feedback);
  }, [c.resolveApproval]);
  const handleForkRun = useCallback((run: RunView) => {
    if (preview || !c.forkFromRun || c.selectedSessionId == null) return;
    void c.forkFromRun(c.selectedSessionId, run.id);
  }, [c.forkFromRun, c.selectedSessionId, preview]);

  const renderRunFooter = useCallback((run: RunView) => {
    const summary = turnSummaries[run.id];
    if (!summary || summary.files === 0 || run.status === 'running' || run.sessionId !== c.selectedSessionId) return null;
    return <ChangeSummaryCard summary={summary} changes={turnChanges[run.id] ?? []}
      narrative={turnNarratives[run.id] ?? null} light={theme === 'light'}
      loading={turnChangesLoading[run.id] === true} error={turnChangesError[run.id] ?? null} running={running}
      onExpand={() => { if (!preview) { loadRunChanges(run.id); loadNarrative(run.id); } }}
      onReview={(path) => {
        if (!preview) loadRunChanges(run.id);
        setListTab('changes'); setReviewOpen(true);
        setActiveFile({ kind: 'run-change', path, runId: run.id });
      }}
      onOpen={openWorkspaceFile}
      onRevert={() => { if (!preview) previewRevert(run.id); }} />;
  }, [turnSummaries, turnChanges, turnNarratives, turnChangesLoading, turnChangesError, running, preview, theme, loadRunChanges, loadNarrative, openWorkspaceFile, previewRevert, c.selectedSessionId]);

  useEffect(() => {
    const open = (event: Event) => {
      const path = (event as CustomEvent<string>).detail;
      if (typeof path === 'string') openWorkspaceFile(path);
    };
    window.addEventListener(OPEN_WORKSPACE_FILE_EVENT, open);
    return () => window.removeEventListener(OPEN_WORKSPACE_FILE_EVENT, open);
  }, [openWorkspaceFile]);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing || settingsOpen || paletteOpen) return;
      const chord = shortcutChord(event);
      const action = (Object.keys(preferences.shortcuts) as ShortcutAction[]).find((id) => preferences.shortcuts[id] === chord);
      if (!action) return;
      // The command palette is a global gesture (works from any input); other
      // shortcuts stay suspended while typing to avoid background navigation.
      if (action !== 'search' && event.target instanceof Element && event.target.closest('input,textarea,[contenteditable="true"],.viewer-container')) return;
      event.preventDefault();
      if (action === 'settings') setSettingsOpen(true);
      if (action === 'activity') setNavigation('activity');
      if (action === 'extensions') setNavigation('extensions');
      if (action === 'review') setReviewOpen((value) => !value);
      if (action === 'sidebar') setSidebarOpen((value) => !value);
      if (action === 'search') setPaletteOpen(true);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [preferences.shortcuts, settingsOpen, paletteOpen]);

  return <I18nProvider language={preferences.language}><Tooltip.Provider delayDuration={250}>
    <div className={`workbench ${preview ? 'is-preview' : ''} ${!reviewOpen ? 'review-hidden' : ''}`} style={{ zoom: `${Number(preferences.fontScale) / 100}` }}>
      <WorkbenchLayout source={source} sidebarCollapsed={!sidebarOpen} sidebar={sidebarOpen ?
      <aside aria-label="会话列表" className="sessions-pane">
        <div className="brand"><MaestroLogo size={24} /><h1>Maestro-Agent</h1><span className="brand-version">beta</span><IconButton label="收起左侧面板" onClick={() => setSidebarOpen(false)}><PanelLeftClose size={15} /></IconButton></div>
        {archivedProjects.length > 0 && <div className="archived-projects" aria-label="已归档项目">
          <p className="session-group-label">已归档项目</p>
          {archivedProjects.map((project) => <button key={project.key} type="button" className="archived-project-row" disabled={!c.setProjectArchived && !sessionActions?.archiveProject}
            onClick={() => { if (preview) sessionActions?.archiveProject?.(project.key, false); else if (project.numeric !== null) void c.setProjectArchived?.(project.numeric, false); }}>
            <Archive size={12} /><span className="archived-project-name">{project.name}</span><ArchiveRestore size={11} /></button>)}
        </div>}
        <nav className="primary-navigation" aria-label="核心导航">
          <button className="navigation-item" aria-current={navigation === 'agents' ? 'page' : undefined} onClick={() => setNavigation('agents')}><Bot size={17} strokeWidth={1.5} /><span>{text.agents}</span><span className="navigation-count">{c.sessions.length}</span></button>
          <button className="navigation-item" aria-current={navigation === 'automations' ? 'page' : undefined} onClick={() => setNavigation('automations')}><Zap size={17} strokeWidth={1.5} /><span>{text.automations}</span><span className="soon-label">待接入</span></button>
          <Popover.Root open={appsOpen} onOpenChange={setAppsOpen}>
            {/* 虚拟锚点定位：锚点在行的水平中点，弹层左上角随 side=bottom/align=start
                落在行中部——横向右移压在侧栏右半区，与侧栏宽度解耦，无需 JS 测量。 */}
            <div className="apps-nav-wrap">
              <Popover.Trigger asChild>
                <button className="navigation-item" aria-current={navigation === 'apps' ? 'page' : undefined}><LayoutGrid size={17} strokeWidth={1.5} /><span>{text.apps}</span>{preview && <span className="soon-label">示例</span>}</button>
              </Popover.Trigger>
              <Popover.Anchor className="apps-popover-anchor" aria-hidden />
            </div>
            <Popover.Portal>
              <Popover.Content className="apps-launcher-popover" side="bottom" align="start" sideOffset={4} collisionPadding={8}>
                <AppsLauncher
                  connectors={preview ? [fixtureConnector] : connectors.connectors}
                  loading={!preview && connectors.loading}
                  onSelect={(id) => focusApp(id, 'boards')}
                  onManage={(id) => focusApp(id, 'settings')}
                  onConnect={() => focusApp(null, 'settings', 'new')}
                />
              </Popover.Content>
            </Popover.Portal>
          </Popover.Root>
          <button className="navigation-item" aria-current={navigation === 'extensions' ? 'page' : undefined} onClick={() => setNavigation('extensions')}><Puzzle size={17} strokeWidth={1.5} /><span>{text.extensions}</span>{preview && <span className="soon-label">模拟</span>}</button>
          <button className="navigation-item" aria-current={navigation === 'sandbox' ? 'page' : undefined} onClick={() => setNavigation('sandbox')}><GitBranchPlus size={17} strokeWidth={1.5} /><span>{text.sandbox}</span></button>
        </nav>
        <button type="button" className="navigation-item activity-navigation" aria-label="活动" aria-current={navigation === 'activity' ? 'page' : undefined} onClick={() => setNavigation('activity')}>
          <ChartNoAxesColumnIncreasing size={16} strokeWidth={1.5} /><span>活动</span><span className="activity-navigation-summary">今日 {dashboardData.todayLines} 行</span>
        </button>
        <ProjectSessions projects={projects} currentProjectId={currentProject.id} source={source} selectedSessionId={c.selectedSessionId} activeSessionId={c.state.activeRun?.sessionId}
          pinnedIds={pinnedIds} onTogglePin={togglePin}
          canCreate={preview ? !!onCreateProjectSession : c.state.ready && !c.pending}
          onSelect={(id) => { setNavigation('agents'); c.selectSession(id); }}
          onSelectProject={(projectId) => { const numeric = Number(projectId); if (Number.isFinite(numeric)) { setNavigation('agents'); c.selectProject?.(numeric); } }}
          onNewProject={() => setNewProjectOpen(true)}
          onBrowse={preview ? undefined : pickDirectory}
          onEditSave={async (project, name, path) => {
            const numeric = Number(project.id);
            if (preview) {
              if (name !== project.name) sessionActions?.renameProject?.(project.id, name);
              if (path && path !== (project.path ?? null)) sessionActions?.setProjectPath?.(project.id, path);
              return null;
            }
            if (name !== project.name) {
              if (!c.renameProject) return '后端不支持项目改名';
              const result = await c.renameProject(numeric, name);
              if (result?.error) return result.error;
            }
            if (path !== (project.path ?? null)) {
              if (!path) return '项目目录不能为空';
              if (!c.updateProjectPath) return '后端不支持修改项目目录';
              const result = await c.updateProjectPath(numeric, path);
              if (result?.error) return result.error;
            }
            return null;
          }}
          onTogglePinProject={(projectId) => setPinnedProjects((value) => value.includes(projectId) ? value.filter((item) => item !== projectId) : [...value, projectId])}
          pinnedProjectIds={pinnedProjects}
          onManageProject={() => setSettingsOpen(true)}
          onCreate={(projectId) => { setNavigation('agents'); const numeric = Number(projectId); if (preview) onCreateProjectSession?.(projectId); else void c.createSession(Number.isFinite(numeric) ? numeric : undefined); }}
          onRenameSession={preview ? sessionActions?.rename : c.renameSession ? (id, title) => void c.renameSession!(id, title) : undefined}
          onArchiveSession={preview ? sessionActions?.archive : c.setSessionArchived ? (id, archived) => void c.setSessionArchived!(id, archived) : undefined}
          onDeleteSession={preview ? sessionActions?.deleteSession : c.deleteSession ? (id) => void c.deleteSession!(id) : undefined}
          onArchiveProject={preview ? sessionActions?.archiveProject : c.setProjectArchived ? (id, archived) => void c.setProjectArchived!(Number(id), archived) : undefined}
          onDeleteProject={(preview ? Boolean(sessionActions?.deleteProject) : Boolean(c.deleteProject)) ? (id) => setDeleteTarget(projects.find((project) => project.id === id) ?? null) : undefined} />
        <div className="sidebar-bottom">
          <div className="connection-status"><span className={`status-dot ${c.state.ready && !preview ? 'connected' : ''}`} /><span role="status">{preview ? '前端预览' : c.state.ready ? 'Rust 内核已就绪' : '正在连接 Rust 内核…'}</span><span className="local-tag">{preview ? '模拟' : '本地'}</span></div>
          <span className="build-stamp" title={__BUILD_TIME__}>构建 {new Date(__BUILD_TIME__).toLocaleString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' })}</span>
          <button type="button" className="navigation-item sidebar-settings-button" onClick={() => setSettingsOpen(true)}><Settings2 size={16} strokeWidth={1.5} /><span>{text.settings}</span></button>
        </div>
      </aside> : <aside aria-label="侧栏轨道" className="sessions-pane is-rail">
        <IconButton label="展开左侧面板" onClick={() => setSidebarOpen(true)}><PanelLeftOpen size={16} /></IconButton>
        <nav className="rail-navigation" aria-label="核心导航">
          {/* 会话列表在侧栏内——「会话」点击连带展开；其余仅切换主区视图，保持折叠。 */}
          <IconButton label={text.agents} aria-current={navigation === 'agents' ? 'page' : undefined} onClick={() => { setNavigation('agents'); setSidebarOpen(true); }}><Bot size={17} strokeWidth={1.5} /></IconButton>
          <IconButton label={text.automations} aria-current={navigation === 'automations' ? 'page' : undefined} onClick={() => setNavigation('automations')}><Zap size={17} strokeWidth={1.5} /></IconButton>
          <Popover.Root open={appsOpen} onOpenChange={setAppsOpen}>
            <div className="apps-nav-wrap">
              <Tooltip.Root>
                <Tooltip.Trigger asChild>
                  <Popover.Trigger asChild>
                    <button type="button" className="icon-button" aria-label={text.apps} aria-current={navigation === 'apps' ? 'page' : undefined}><LayoutGrid size={17} strokeWidth={1.5} /></button>
                  </Popover.Trigger>
                </Tooltip.Trigger>
                <Tooltip.Portal><Tooltip.Content className="tooltip-content" sideOffset={8}>{text.apps}<Tooltip.Arrow className="fill-[#333]" /></Tooltip.Content></Tooltip.Portal>
              </Tooltip.Root>
              <Popover.Anchor className="apps-popover-anchor" aria-hidden />
            </div>
            <Popover.Portal>
              <Popover.Content className="apps-launcher-popover" side="right" align="start" sideOffset={6} collisionPadding={8}>
                <AppsLauncher
                  connectors={preview ? [fixtureConnector] : connectors.connectors}
                  loading={!preview && connectors.loading}
                  onSelect={(id) => focusApp(id, 'boards')}
                  onManage={(id) => focusApp(id, 'settings')}
                  onConnect={() => focusApp(null, 'settings', 'new')}
                />
              </Popover.Content>
            </Popover.Portal>
          </Popover.Root>
          <IconButton label={text.extensions} aria-current={navigation === 'extensions' ? 'page' : undefined} onClick={() => setNavigation('extensions')}><Puzzle size={17} strokeWidth={1.5} /></IconButton>
          <IconButton label={text.sandbox} aria-current={navigation === 'sandbox' ? 'page' : undefined} onClick={() => setNavigation('sandbox')}><GitBranchPlus size={17} strokeWidth={1.5} /></IconButton>
          <IconButton label="活动" aria-current={navigation === 'activity' ? 'page' : undefined} onClick={() => setNavigation('activity')}><ChartNoAxesColumnIncreasing size={16} strokeWidth={1.5} /></IconButton>
        </nav>
        <IconButton label={text.settings} className="rail-settings" onClick={() => setSettingsOpen(true)}><Settings2 size={16} strokeWidth={1.5} /></IconButton>
      </aside>} conversation={
      <main aria-label={navigation === 'activity' ? 'Activity 工作区' : navigation === 'apps' ? '应用连接工作区' : 'Agent 对话'} className={`conversation-pane${c.pendingQuestion ? ' has-question' : ''}`}>
        <header className="conversation-header">
          <div className="conversation-title">{navigation !== 'agents' && <button type="button" className="back-to-chat" onClick={() => setNavigation('agents')}>← {text.backToChat}</button>}<span className="eyebrow">{navigation === 'agents' ? text.agentSession : text.workspace}</span><h2>{navigation === 'agents' ? session?.title ?? text.newAgent : navigation === 'activity' ? text.workspaceOverview : navigation === 'apps' ? text.apps : navigation === 'extensions' ? text.extensions : navigation === 'sandbox' ? text.sandbox : text.automations}</h2></div>
          <div className="header-actions"><IconButton label="切换右侧面板" onClick={() => setReviewOpen(!reviewOpen)}>{reviewOpen ? <PanelRightClose size={16} /> : <PanelRightOpen size={16} />}</IconButton>
            <IconButton label="打开设置" onClick={() => setSettingsOpen(true)}><Settings2 size={17} /></IconButton></div>
        </header>
        {navigation === 'activity'
          ? <div className="session-context-strip"><span><ChartNoAxesColumnIncreasing size={12} />{preview ? 'Mock analytics' : '本地真实聚合'}</span><span>{dashboardData.start} — {dashboardData.end}</span></div>
          : <div className="session-context-strip"><BranchSwitcher branches={c.branches ?? []} activeBranchId={c.detail?.session.activeBranchId} disabled={running || c.pending} canSwitch={!preview && Boolean(c.switchBranch)} onSwitch={(branchId) => { if (c.selectedSessionId != null && c.switchBranch) void c.switchBranch(c.selectedSessionId, branchId); }} /><span><ShieldCheck size={12} />{MODE_LABEL[c.state.mode]}</span>{planSteps.length > 0 && <button type="button" className="task-progress-chip" onClick={openTasks}><ListTodo size={12} />任务 {planCompleted}/{planSteps.length}</button>}{preview && <span className="preview-tag">示例数据 · 无 Rust IPC</span>}</div>}
        {navigation === 'agents' && c.branchNotice && c.branchNotice.sessionId === c.selectedSessionId && (
          <div className="branch-fork-notice" role="status">
            <GitBranchPlus size={13} />
            <span className="branch-fork-notice-text">已自动分叉到「{c.branchNotice.branchName}」——当前路径从第 {c.branchNotice.forkRunId} 轮继续，原分支完整保留。如需返回，可在上方分支选择器切回。</span>
            <button type="button" className="branch-fork-notice-dismiss" onClick={() => c.dismissBranchNotice?.()}>知道了</button>
          </div>
        )}
        {c.error && <div className="error-message">{c.error}</div>}
        {navigation === 'agents' && planSteps.length > 0 && <TaskPlanPanel steps={planSteps} running={planRunning} variant="card" />}
        {navigation === 'activity' ? <Suspense fallback={<div role="status" className="dashboard-loading">Loading dashboard…</div>}>
          <ActivityDashboard data={dashboardData} projectName={activityScopes.find((scope) => scope.id === activityScope)?.name ?? '全部项目'} scopes={activityScopes} scope={activityScope} onScopeChange={setActivityScope} onBack={() => setNavigation('agents')} loading={!preview && !liveDashboard && !activityError} error={activityError} />
        </Suspense> : navigation === 'apps' ? <AppsView preview={preview} controller={preview ? undefined : connectors} focus={appFocus} />
          : navigation === 'extensions' ? <ExtensionsView controller={extensions} onConfigureAgent={(name) => { setAgentFocus({ name, tick: Date.now() }); setSettingsOpen(true); }} />
          : navigation === 'sandbox' ? <Suspense fallback={<div role="status" className="dashboard-loading">Loading sandbox…</div>}><ArchitectureSandbox preview={preview} extensions={extensions} trace={c.architectureTrace ?? null} /></Suspense> : navigation === 'automations' ? <div className="automation-page"><span className="welcome-icon"><Zap size={27} strokeWidth={1.25} /></span><h3>Your agents, on autopilot.</h3><p>定时执行重复性任务，让专注留给更重要的工作。</p><div className="automation-placeholder"><Clock3 size={19} /><div><strong>Scheduled agents</strong><p>自动任务尚未接入后端，本次重构仅展示入口。</p></div><span className="soon-label">Coming soon</span></div><button className="button-ghost" onClick={() => setNavigation('agents')}>返回 Agents<ArrowUpRight size={14} /></button></div>
          : <>
            <ChatStream historyRef={history} runs={c.runs} loadingSession={c.loadingSession}
              detailTools={c.detail?.tools} detailReasoning={c.detail?.reasoning} detailParts={c.detail?.parts} liveTools={c.liveTools} liveTimeline={c.liveTimeline}
              plans={plans} reasoningDisplay={preferences.reasoningDisplay} theme={theme} preview={preview}
              messageAttachments={messageAttachments} pending={c.pending}
              onCopyError={setToastError} onReviewPlan={reviewPlan} onImplementPlan={implementPlan} onRevisePlan={revisePlan}
              onSelectFile={selectReviewFile}
              onOpenFile={openWorkspaceFile}
              onOpenSubagent={openSubagent} subagentById={subagentById}
              onEditPrompt={handleEditPrompt}
              onForkRun={preview || running || !c.forkFromRun ? undefined : handleForkRun}
              onJumpToTurn={handleJumpToTurn}
              onResolveApproval={preview || !c.resolveApproval ? undefined : handleResolveApproval}
              compactions={compactions}
              runFooter={renderRunFooter}
              onScroll={scroll.onScroll} />
            {!preview && c.trustPrompt && (
              <TrustBanner prompt={c.trustPrompt} pending={c.pending}
                onTrust={(path) => { void c.trustWorkspace?.(path).catch((reason: unknown) => setToastError(reason instanceof Error ? reason.message : String(reason))); }}
                onDismiss={() => c.dismissTrustPrompt?.()} />
            )}
            <div className={`composer-stack${c.pendingQuestion ? ' has-question' : ''}`}>
            {c.pendingQuestion && <div className="user-question-dock">
              <UserQuestionDialog request={c.pendingQuestion} pending={Boolean(c.pending)}
                onSubmit={(answers) => { const request = c.pendingQuestion; if (request && c.answerQuestion) void c.answerQuestion(request.runId, request.requestId, answers); }} />
            </div>}
            {running && <div className="parallel-start-row">
              <label className="parallel-start-toggle">
                <input type="checkbox" checked={parallelStart} onChange={(event) => setParallelStart(event.target.checked)} />
                并行新任务（不与当前运行插话）
              </label>
            </div>}
            <Composer atBottom={atBottom} onScrollBottom={scroll.stickToBottom}
              ref={composerRef} onSubmit={submit} attachments={attachments} onAttachmentsChange={setAttachments}
              blocked={blocked}
              architectureWarning={architectureWarning}
              preview={preview} mode={c.state.mode} onSetMode={(mode) => void c.setMode(mode)}
              status={status} currentProject={currentProject} projects={projects}
              onSelectProject={(id) => c.selectProject?.(id)}
              onSetProjectPath={c.updateProjectPath ? (id, dir) => c.updateProjectPath!(id, dir) : undefined}
              onBrowse={preview ? undefined : pickDirectory}
              onNewProject={() => setNewProjectOpen(true)}
              preferences={preferences} onPreferences={updatePreferences} settingsVersion={settingsVersion}
              onError={setToastError} onCapability={updateCapability}
              running={running} pending={c.pending}
              onCancel={() => { const run = c.state.activeRun; if (run) void c.cancel(run.id); }}
              runs={c.runs} metrics={c.metrics} context={capability.context} compactions={compactions} modelLabel={capability.model} sessionId={c.selectedSessionId}
              slash={{ actions: slashActions, skills: slashSources.skills, commands: slashSources.commands, onRefresh: slashSources.refresh, onRunCommand: runSlashCommand }} />
            </div>
          </>}
      </main>
      } review={reviewOpen ? <RightPanel listTab={listTab} onListTabChange={setListTab} openTabs={openTabs} onAddTab={addTab} onCloseTab={closeTab} activeFile={activeFile} onActiveFile={setActiveFile} reviewFiles={panelReviewFiles} changeScope={changeScope} onChangeScope={setChangeScope} changeScopeLabel={changeScopeLabel} runChangesByRun={turnChanges} plans={plans} planSteps={planSteps} planRunning={planRunning} explorerView={explorerView} onExplorerViewChange={setExplorerView} scope={`${currentProject.id}:${c.selectedSessionId}`} fontSize={preferences.editorFontSize} fontFamily={preferences.editorFont} preview={preview} subagents={sessionSubagents} activeSubagentId={activeSubagentId} onActiveSubagent={setActiveSubagentId} onCancelSubagent={cancelSubagent} reasoningDisplay={preferences.reasoningDisplay} light={theme === 'light'} onOpenWorkspaceFile={openWorkspaceFile} browserStorageKey={`maestro.browser-url.${currentProject.id}`} /> : null} />
    </div>
    <SettingsPanel open={settingsOpen} onOpenChange={setSettingsOpen} preview={preview} preferences={preferences} onPreferences={updatePreferences} onModelsChanged={() => setSettingsVersion((value) => value + 1)} agentFocus={agentFocus} />
    <CommandCenter open={paletteOpen} onOpenChange={setPaletteOpen} source={source} projects={projects} commands={paletteCommands}
      files={paletteFiles} filesLoading={!preview && paletteOpen && workspaceLoading}
      onSelectSession={(id) => { setNavigation('agents'); c.selectSession(id); }}
      onSelectFile={(path) => {
        setReviewOpen(true); setListTab('explorer'); setActiveFile({ kind: 'workspace', path });
        if (preview) {
          const file = mockExplorerFiles.find((item) => item.path === path);
          if (file) setExplorerView((view) => ({ ...view, selected: `${currentProject.id}:${c.selectedSessionId}:mock:${file.id}` }));
        } else openWorkspaceFile(path);
      }} />
    <NewProjectDialog open={newProjectOpen} onOpenChange={setNewProjectOpen} disabled={!preview && (!c.state.ready || c.pending)}
      onBrowse={preview ? undefined : pickDirectory}
      onCreate={async (name, path) => {
        if (preview) return sessionActions?.createProject ? sessionActions.createProject(name, path) : null;
        if (!c.createProject) return '后端不支持创建项目';
        const result = await c.createProject(name, path);
        return result.error ?? null;
      }} />
    <DeleteProjectDialog project={deleteTarget} onOpenChange={(open) => { if (!open) setDeleteTarget(null); }}
      onConfirm={async (projectId) => {
        if (preview) { sessionActions?.deleteProject?.(projectId); return null; }
        if (!c.deleteProject) return '后端不支持删除项目';
        const result = await c.deleteProject(Number(projectId));
        return result?.error ?? null;
      }} />
    <ErrorToast message={toastError} onDismiss={dismissToast} />
      <RevertChangesDialog open={revertOpen} onOpenChange={setRevertOpen} preview={revertPreview}
        loading={revertLoading} applying={reverting} error={revertError} onApply={applyRevert} />
  </Tooltip.Provider></I18nProvider>;
}

/// Folder-trust prompt (ZCode analog): the workspace ships project `.maestro/`
/// agents/skills/commands that stay inert until the user explicitly trusts
/// the directory — a cloned repo must not auto-inject prompts.
function TrustBanner({ prompt, pending, onTrust, onDismiss }: {
  prompt: import('../api/types').WorkspaceTrustStatus;
  pending: boolean;
  onTrust: (path: string) => void;
  onDismiss: () => void;
}) {
  const kinds = prompt.assets.map((kind) => kind === 'agents' ? '子智能体' : kind === 'skills' ? '技能' : '命令').join('、');
  return (
    <div className="trust-banner" role="alert">
      <ShieldAlert size={16} strokeWidth={1.75} />
      <span className="trust-banner-text">
        此目录包含项目级 <strong>.maestro/</strong> 扩展（{kinds}），信任前不会注入到对话。仅信任你了解的项目。
        <span className="trust-path">{prompt.path}</span>
      </span>
      <button type="button" className="trust-dismiss" onClick={onDismiss}>暂不</button>
      <button type="button" className="trust-allow" disabled={pending} onClick={() => onTrust(prompt.path)}>信任并启用</button>
    </div>
  );
}

