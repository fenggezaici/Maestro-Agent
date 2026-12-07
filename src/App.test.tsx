import { StrictMode } from 'react';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import App from './App';
import type { ChatMessage, KernelEvent, PlanCard, RunView, SessionBranch, SessionDetail, SessionView, Snapshot } from './api/types';
import { LLM_SETTINGS_KEY, setCredentialStatus } from './settings';

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), listen: vi.fn(), stop: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke, isTauri: () => false }));
vi.mock('@tauri-apps/api/event', () => ({ listen: mocks.listen }));
vi.mock('./components/CodeViewer', () => ({ default: ({ file }: { file: { path: string; content: string } }) => <section aria-label={`文件预览 ${file.path}`}>{file.content}</section> }));

let snapshot: Snapshot;
let history: RunView[];
let sessions: SessionView[];
let branches: SessionBranch[];
let plans: PlanCard[];
let streamChatError: string | null;
let receive: (event: { payload: KernelEvent }) => void;
let channels: Map<string, (event: { payload: unknown }) => void>;

beforeEach(() => {
  localStorage.clear();
  localStorage.setItem(LLM_SETTINGS_KEY, JSON.stringify({ apiKey: 'test-key', baseUrl: 'http://localhost:1234/v1', model: 'test-model', vision_capable: false }));
  // The live app resolves keys from the OS-protected store; the cache stands in for it here.
  setCredentialStatus(['openai', 'deepseek', 'anthropic']);
  channels = new Map();
  snapshot = { ready: true, mode: 'plan', activeRuns: [], activeRun: null, lastRun: null, sequence: 1 };
  history = [];
  sessions = [{ id: 1, title: '测试会话', updatedAt: 1, runCount: 0, projectId: 1, archived: false, activeBranchId: 90 }];
  branches = [{ id: 90, sessionId: 1, name: 'main', parentBranchId: null, forkRunId: null, createdAt: 1, archived: false }];
  plans = [];
  mocks.listen.mockImplementation(async (name, callback) => {
    if (name === 'kernel-event') receive = callback;
    channels.set(name, callback);
    return mocks.stop;
  });
  mocks.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
    switch (command) {
      case 'get_snapshot': return structuredClone(snapshot);
      case 'activity_snapshot': {
        const days = Array.from({ length: 364 }, (_, index) => ({ date: `2026-01-${String((index % 28) + 1).padStart(2, '0')}`, shortDate: '01-01', lines: 0, tokens: 0, plans: 0, level: 0 }));
        return { source: 'live', start: days[0].date, end: days.at(-1)!.date, totalLines: 0, approvedPlans: 0, totalTokens: 0, peakTokens: 0, longestRunMs: 0, cost: null, todayLines: 0, days, trend: days.slice(-30), models: [], modelTrend: [] };
      }
      case 'session_run_change_summaries': {
        return history
          .filter((run) => run.sessionId === args!.session_id && run.status !== 'running')
          .map((run) => ({ runId: run.id, files: 2, additions: 3, deletions: 1, state: 'applied' }));
      }
      case 'session_changes': return [
        { path: 'src/old.ts', added: 4, removed: 1, before: 'older before', after: 'older after', createdAt: 1 },
        { path: 'src/a.ts', added: 2, removed: 1, before: 'old', after: 'new', createdAt: 1 },
        { path: 'README.md', added: 1, removed: 0, before: '', after: 'docs', createdAt: 1 },
      ];
      case 'preview_revert_run_changes': return { safeFiles: ['src/a.ts'], unsafeFiles: [], ignoredFiles: [] };
      case 'revert_run_changes': return { reverted: ['src/a.ts'], conflicts: [] };
      case 'run_changes': return args!.run_id === 10 ? [
        { path: 'src/old.ts', added: 4, removed: 1, before: 'older before', after: 'older after', createdAt: 1 },
      ] : [
        { path: 'src/a.ts', added: 2, removed: 1, before: 'old', after: 'new', createdAt: 1 },
        { path: 'README.md', added: 1, removed: 0, before: '', after: 'docs', createdAt: 1 },
      ];
      case 'get_workspace_info': return { name: 'Actual Project', path: 'E:/actual-project' };
      case 'scan_skills': return [];
      case 'list_connectors': return [];
      case 'scan_commands': return [];
      case 'read_command': return '命令正文';
      case 'list_agents': return [
        { name: 'explore', description: '只读代码调研：并行查找文件、证据路径与风险', category: '研究', mode: 'subagent', model: null, prompt: '', tools: ['read_file', 'list_dir', 'load_skill'], steps: 8, hidden: false, color: '#8B5CF6', source: 'builtin' },
        { name: 'general', description: '只读分析总结：整理多来源信息并给出结论', category: '研究', mode: 'subagent', model: null, prompt: '', tools: ['read_file', 'list_dir', 'load_skill'], steps: 8, hidden: false, color: '#22D3EE', source: 'builtin' },
      ];
      case 'select_workspace': return { name: 'Selected Project', path: args!.workspacePath };
      case 'read_directory_tree': return [
        { name: 'empty', path: 'empty', is_dir: true, children: [] },
        { name: 'src', path: 'src', is_dir: true, children: [{ name: 'unique.rs', path: 'src/unique.rs', is_dir: false, children: [] }] },
      ];
      case 'read_workspace_text': return 'actual source from Rust';
      case 'list_runs': return structuredClone(history);
      case 'list_sessions': return structuredClone(sessions);
      case 'list_projects': return [{ id: 1, name: 'Maestro-Agent', path: null, archived: false, createdAt: 1 }];
      case 'get_session': return structuredClone({
        session: sessions.find((session) => session.id === args!.sessionId),
        runs: history.filter((run) => run.sessionId === args!.sessionId),
        plans: plans.filter((plan) => plan.sessionId === args!.sessionId),
      });
      case 'list_session_branches': return structuredClone(branches.filter((branch) => branch.sessionId === args!.session_id));
      case 'fork_session_from_run': {
        const branch: SessionBranch = { id: 91, sessionId: Number(args!.session_id), name: `分支 ${args!.run_id}`, parentBranchId: 90, forkRunId: Number(args!.run_id), createdAt: 2, archived: false };
        branches = [...branches, branch];
        return structuredClone(branch);
      }
      case 'switch_session_branch': {
        sessions = sessions.map((session) => session.id === args!.session_id ? { ...session, activeBranchId: Number(args!.branch_id) } : session);
        return structuredClone(sessions.find((session) => session.id === args!.session_id));
      }
      case 'create_session': {
        const session = { id: sessions.length + 1, title: '新会话', updatedAt: 2, runCount: 0, projectId: Number(args?.projectId) || 1, archived: false, activeBranchId: 90 };
        sessions = [session, ...sessions];
        branches = [...branches, { id: 90 + session.id, sessionId: session.id, name: 'main', parentBranchId: null, forkRunId: null, createdAt: 1, archived: false }];
        return session;
      }
      case 'decide_plan': {
        const plan = plans.find((item) => item.id === args!.planId && item.sessionId === args!.sessionId)!;
        if (plan.status !== 'pending') throw new Error('Plan already decided');
        plan.status = args!.decision === 'approve' ? 'approved' : args!.decision === 'revise' ? 'invalidated' : 'rejected';
        snapshot = { ...snapshot, mode: args!.decision === 'approve' ? 'code' : snapshot.mode, sequence: snapshot.sequence + 1 };
        receive({ payload: { type: 'plan_updated', plan: structuredClone(plan), sequence: snapshot.sequence } });
        return structuredClone(plan);
      }
      case 'set_mode': {
        snapshot = { ...snapshot, mode: args!.mode as Snapshot['mode'], sequence: snapshot.sequence + 1 };
        receive({ payload: { type: 'mode_changed', mode: snapshot.mode, sequence: snapshot.sequence } });
        return;
      }
      case 'stream_chat': {
        if (streamChatError) {
          const error = streamChatError;
          streamChatError = null;
          throw new Error(error);
        }
        const messages = args!.messages as ChatMessage[];
        const run: RunView = { id: 7, sessionId: Number(args!.session_id), prompt: messages.at(-1)!.content, mode: snapshot.mode, status: 'running', output: '', error: null };
        history = [...history, run];
        snapshot = { ...snapshot, activeRuns: [run], activeRun: run, sequence: snapshot.sequence + 1 };
        receive({ payload: { type: 'status', run, sequence: snapshot.sequence } });
        return 7;
      }
      case 'workspace_trust_status': return null;
      case 'cancel_agent':
      case 'trust_workspace':
      case 'steer_run':
      case 'abort_chat': return;
      default: throw new Error(`Unexpected command ${command}`);
    }
  });
});

async function ready() {
  await screen.findByText('Rust 内核已就绪');
  await screen.findByRole('button', { name: /测试会话/ });
}

describe('desktop IPC interface', () => {
  it('renders the product and subscribes before querying the snapshot', async () => {
    render(<App />);
    await ready();
    fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
    expect(screen.getByRole('heading', { name: 'Maestro-Agent' })).toBeInTheDocument();
    expect(document.querySelector('[data-maestro-logo="true"]')).not.toBeNull();
    expect(screen.getByLabelText('会话列表')).toBeInTheDocument();
    expect(screen.getByLabelText('Agent 对话')).toBeInTheDocument();
    expect(screen.getByLabelText('右侧工作区')).toBeInTheDocument();
    expect(screen.queryByText('架构边界')).not.toBeInTheDocument();
    expect(screen.getByLabelText('由 Rust 强制执行')).toHaveTextContent('计划');
    expect(mocks.listen.mock.invocationCallOrder[0]).toBeLessThan(mocks.invoke.mock.invocationCallOrder[0]);
  });

  it('starts via invoke, renders tokens once, and cancels the matching run', async () => {
    render(<App />);
    await ready();
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'a request' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('stream_chat', { session_id: 1, messages: [{ role: 'user', content: 'a request' }], base_url: 'http://localhost:1234/v1', model: 'test-model', vision_capable: false, memory_enabled: true }));
    await waitFor(() => expect(screen.getByRole('button', { name: '停止生成' })).toBeEnabled());
    expect(screen.getByLabelText('发送消息')).not.toBeDisabled();
    // 运行中发送 → 插话（steering）：不再拦截，直接注入下一轮上下文。
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'queued draft' } });
    fireEvent.keyDown(screen.getByLabelText('发送消息'), { key: 'Enter' });
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('steer_run', { runId: 7, text: 'queued draft' }));
    act(() => {
      receive({ payload: { type: 'steering', runId: 7, sessionId: 1, text: 'queued draft', sequence: 3 } });
    });
    expect(await screen.findByLabelText('插话 7')).toHaveTextContent('queued draft');
    act(() => {
      receive({ payload: { type: 'content', runId: 7, sessionId: 1, token: '演示 token', sequence: 4 } });
      receive({ payload: { type: 'content', runId: 7, sessionId: 1, token: '演示 token', sequence: 4 } });
    });
    expect(screen.getByLabelText('回复内容 7')).toHaveTextContent(/^演示 token$/);
    expect(screen.getByLabelText('由 Rust 强制执行')).toBeDisabled();
    fireEvent.click(screen.getByRole('button', { name: '停止生成' }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('abort_chat', { runId: 7 }));
    const stopped = { ...history.find((run) => run.id === 7)!, status: 'cancelled' as const };
    history = history.map((run) => run.id === 7 ? stopped : run);
    snapshot = { ...snapshot, activeRuns: [], activeRun: null, lastRun: stopped, sequence: 5 };
    act(() => receive({ payload: { type: 'status', run: stopped, sequence: 5 } }));
    expect(document.querySelector('.agent-status-pill')).toBeNull();
    expect(screen.queryByRole('button', { name: '停止生成' })).not.toBeInTheDocument();
    expect(await screen.findByRole('button', { name: /2 个文件已更改/ })).toBeInTheDocument();
  });


  it('shows a collapsed change summary after a terminal run and loads details on expand', async () => {
    render(<App />);
    await ready();
    const run: RunView = { id: 11, sessionId: 1, prompt: 'change files', mode: 'code', status: 'completed', output: 'done', error: null };
    history = [run];
    act(() => receive({ payload: { type: 'status', run, sequence: 2 } }));
    const toggle = await screen.findByRole('button', { name: /2 个文件已更改/ });
    expect(screen.queryByText('src/a.ts')).not.toBeInTheDocument();
    fireEvent.click(toggle);
    expect(await screen.findByText('a.ts')).toBeInTheDocument();
    expect(mocks.invoke).toHaveBeenCalledWith('run_changes', { run_id: 11 });
  });


  it('keeps per-turn change cards visible when a new run starts', async () => {
    const first: RunView = { id: 10, sessionId: 1, prompt: 'first', mode: 'code', status: 'completed', output: 'first done', error: null };
    const second: RunView = { id: 11, sessionId: 1, prompt: 'second', mode: 'code', status: 'completed', output: 'second done', error: null };
    history = [first, second];
    render(<App />);
    await ready();
    expect((await screen.findAllByRole('button', { name: /2 个文件已更改/ })).length).toBe(2);

    const running: RunView = { id: 12, sessionId: 1, prompt: 'third', mode: 'code', status: 'running', output: '', error: null };
    history = [...history, running];
    act(() => receive({ payload: { type: 'status', run: running, sequence: 2 } }));
    expect(document.querySelector('[data-turn-id="12"]')).not.toBeNull();
    expect(screen.getAllByRole('button', { name: /2 个文件已更改/ })).toHaveLength(2);
  });


  it('binds each revert action to the owning run', async () => {
    const first: RunView = { id: 10, sessionId: 1, prompt: 'first', mode: 'code', status: 'completed', output: 'first done', error: null };
    const second: RunView = { id: 11, sessionId: 1, prompt: 'second', mode: 'code', status: 'completed', output: 'second done', error: null };
    history = [first, second];
    render(<App />);
    await ready();
    await screen.findAllByRole('button', { name: /2 个文件已更改/ });
    fireEvent.click(screen.getAllByRole('button', { name: '撤销' })[1]);
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('preview_revert_run_changes', { run_id: 11 }));
  });

  it('shows only the latest turn by default and switches to session-cumulative changes explicitly', async () => {
    const first: RunView = { id: 10, sessionId: 1, prompt: 'first', mode: 'code', status: 'completed', output: 'first done', error: null };
    const second: RunView = { id: 11, sessionId: 1, prompt: 'second', mode: 'code', status: 'completed', output: 'second done', error: null };
    history = [first, second];
    render(<App />);
    await ready();
    fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('run_changes', { run_id: 11 }));
    expect(await screen.findByRole('button', { name: 'src/a.ts' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'src/old.ts' })).not.toBeInTheDocument();
    expect(screen.getByText('第 2 轮 · 已结束')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: '会话累计' }));
    expect(await screen.findByRole('button', { name: 'src/old.ts' })).toBeInTheDocument();
    expect(screen.getByText('会话累计 · 净差异')).toBeInTheDocument();
    expect(localStorage.getItem('maestro.ui.changeScope')).toBe('session');
  });

  it('does not fall back to old changes when a fresh run starts', async () => {
    const first: RunView = { id: 10, sessionId: 1, prompt: 'first', mode: 'code', status: 'completed', output: 'first done', error: null };
    const second: RunView = { id: 11, sessionId: 1, prompt: 'second', mode: 'code', status: 'completed', output: 'second done', error: null };
    history = [first, second];
    render(<App />);
    await ready();
    fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
    expect(await screen.findByRole('button', { name: 'src/a.ts' })).toBeInTheDocument();
    const running: RunView = { id: 12, sessionId: 1, prompt: 'third', mode: 'code', status: 'running', output: '', error: null };
    history = [...history, running];
    act(() => receive({ payload: { type: 'status', run: running, sequence: 2 } }));
    expect(await screen.findByText(/最新一轮暂无文件变更/)).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'src/a.ts' })).not.toBeInTheDocument();
    expect(screen.getByText('第 3 轮 · 运行中')).toBeInTheDocument();
  });

  it('reviews a historical turn snapshot independently of the current change scope', async () => {
    const first: RunView = { id: 10, sessionId: 1, prompt: 'first', mode: 'code', status: 'completed', output: 'first done', error: null };
    const second: RunView = { id: 11, sessionId: 1, prompt: 'second', mode: 'code', status: 'completed', output: 'second done', error: null };
    history = [first, second];
    render(<App />);
    await ready();
    const cards = await screen.findAllByRole('button', { name: /个文件已更改/ });
    fireEvent.click(cards[0]);
    fireEvent.click((await screen.findAllByRole('button', { name: '审查' }))[0]);
    expect(await screen.findByLabelText('Diff src/old.ts')).toHaveTextContent('older after');
  });

  it('starts a follow-up immediately in parallel while the previous run is stopping', async () => {
    render(<App />);
    await ready();
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'first run' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));
    await waitFor(() => expect(screen.getByRole('button', { name: '停止生成' })).toBeEnabled());
    fireEvent.click(screen.getByRole('button', { name: '停止生成' }));
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'parallel follow-up' } });
    fireEvent.keyDown(screen.getByLabelText('发送消息'), { key: 'Enter' });
    // 并行语义：不再排队等待旧 run 终结——新 run 立即并行启动。
    await waitFor(() => expect(mocks.invoke.mock.calls.filter(([command]) => command === 'stream_chat')).toHaveLength(2));
    const payload = mocks.invoke.mock.calls.filter(([command]) => command === 'stream_chat')[1][1];
    expect((payload.messages as ChatMessage[]).at(-1)?.content).toBe('parallel follow-up');
  });

  it('uses Ctrl+Enter as a one-shot parallel start while a run is active', async () => {
    render(<App />);
    await ready();
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'first run' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));
    await waitFor(() => expect(screen.getByRole('button', { name: '停止生成' })).toBeEnabled());
    expect(screen.queryByText(/并行新任务/)).not.toBeInTheDocument();

    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'parallel with modifier' } });
    fireEvent.keyDown(screen.getByLabelText('发送消息'), { key: 'Enter', ctrlKey: true });
    await waitFor(() => expect(mocks.invoke.mock.calls.filter(([command]) => command === 'stream_chat')).toHaveLength(2));
    expect(mocks.invoke).not.toHaveBeenCalledWith('steer_run', { runId: 7, text: 'parallel with modifier' });

    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'parallel with ctrl click' } });
    fireEvent.click(screen.getByRole('button', { name: '插话发送' }), { ctrlKey: true });
    await waitFor(() => expect(mocks.invoke.mock.calls.filter(([command]) => command === 'stream_chat')).toHaveLength(3));
    expect(mocks.invoke).not.toHaveBeenCalledWith('steer_run', { runId: 7, text: 'parallel with ctrl click' });
  });

  it('scopes running composer controls to the selected session', async () => {
    const foreign: RunView = { id: 20, sessionId: 2, prompt: 'other session', mode: 'code', status: 'running', output: '', error: null };
    snapshot = { ...snapshot, activeRuns: [foreign], activeRun: foreign };
    render(<App />);
    await ready();

    expect(screen.queryByRole('button', { name: '停止生成' })).not.toBeInTheDocument();
    expect(screen.queryByText(/并行新任务/)).not.toBeInTheDocument();
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'local session message' } });
    fireEvent.keyDown(screen.getByLabelText('发送消息'), { key: 'Enter' });
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('stream_chat', expect.objectContaining({ session_id: 1 })));
    expect(mocks.invoke.mock.calls.some(([command]) => command === 'steer_run')).toBe(false);
  });

  it('places the trust banner inside the composer width and clears it after trust is granted', async () => {
    render(<App />);
    await ready();
    act(() => receive({ payload: { type: 'workspace_trust_required', path: 'E:/actual-project', assets: ['skills'], sequence: 2 } }));

    const bannerText = await screen.findByText(/此目录包含项目级/);
    const banner = bannerText.closest('.trust-banner');
    expect(banner).not.toBeNull();
    expect(banner?.closest('.composer-inner')).not.toBeNull();

    fireEvent.click(screen.getByRole('button', { name: '信任并启用' }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('trust_workspace', { path: 'E:/actual-project' }));
    act(() => receive({ payload: { type: 'workspace_trusted', path: 'E:/actual-project', sequence: 3 } }));
    await waitFor(() => expect(screen.queryByText(/此目录包含项目级/)).not.toBeInTheDocument());
  });

  it('refreshes persisted history after a terminal event', async () => {
    render(<App />);
    await ready();
    const run: RunView = { id: 10, sessionId: 1, prompt: 'saved request', mode: 'plan', status: 'completed', output: 'persisted output', error: null };
    history = [run];
    act(() => receive({ payload: { type: 'status', run, sequence: 2 } }));
    await screen.findByText('saved request');
    expect(screen.getByLabelText('回复内容 10')).toHaveTextContent('persisted output');
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('get_session', { sessionId: 1 }));
  });

  it('only changes mode through a Rust command', async () => {
    render(<App />);
    await ready();
    fireEvent.keyDown(screen.getByLabelText('由 Rust 强制执行'), { key: 'ArrowDown' });
    fireEvent.click(await screen.findByRole('option', { name: /自动/ }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('set_mode', { mode: 'auto' }));
    expect(screen.getByLabelText('由 Rust 强制执行')).toHaveTextContent('自动');
  });

  it('shows a clear error rather than faking a backend in a plain browser', async () => {
    mocks.listen.mockRejectedValueOnce(new Error('IPC unavailable'));
    render(<App />);
    expect(await screen.findByRole('alert')).toHaveTextContent('npm run tauri dev');
    expect(screen.getByRole('button', { name: '发送' })).toBeDisabled();
  });

  it('buffers tokens arriving before the initial snapshot reply on reload', async () => {
    let resolveSnapshot!: (value: Snapshot) => void;
    const pendingSnapshot = new Promise<Snapshot>((resolve) => { resolveSnapshot = resolve; });
    mocks.invoke.mockImplementationOnce(() => pendingSnapshot);
    render(<App />);
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('get_snapshot'));
    act(() => receive({ payload: { type: 'content', runId: 7, sessionId: 1, token: ' + new', sequence: 6 } }));
    await act(async () => resolveSnapshot({
      ...snapshot, mode: 'code', sequence: 5,
      activeRuns: [{ id: 7, sessionId: 1, prompt: 'reload', mode: 'execute', status: 'running', output: 'baseline', error: null }], activeRun: { id: 7, sessionId: 1, prompt: 'reload', mode: 'execute', status: 'running', output: 'baseline', error: null },
    }));
    await ready();
    expect(screen.getByLabelText('回复内容 7')).toHaveTextContent('baseline + new');
    expect(screen.getByLabelText('由 Rust 强制执行')).toHaveTextContent('代码');
  });

  it('cleans up both StrictMode listener registrations', async () => {
    const view = render(<StrictMode><App /></StrictMode>);
    await ready();
    expect(mocks.listen.mock.calls.filter(([name]) => name === 'kernel-event')).toHaveLength(2);
    view.unmount();
    expect(mocks.stop.mock.calls.length).toBe(mocks.listen.mock.calls.length);
  });

  it('creates and selects a durable session', async () => {
    render(<App />);
    await ready();
    fireEvent.click(screen.getByRole('button', { name: /新建会话/ }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('create_session', { projectId: 1 }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('get_session', { sessionId: 2 }));
    expect(screen.getByRole('button', { name: /新会话.*0 轮对话/ })).toHaveAttribute('aria-pressed', 'true');
  });

  it('implements a pending plan by approving it, entering Code mode, and starting a visible run', async () => {
    const run: RunView = { id: 3, sessionId: 1, prompt: 'request', mode: 'plan', status: 'completed', output: 'answer', error: null };
    history = [run];
    plans = [{ id: 9, sessionId: 1, runId: 3, status: 'pending', draft: {
      title: '实现计划', summary: 'proposed only', steps: ['review', 'test', 'verify'],
      diffs: [{ path: 'docs/plan.md', before: 'old line\n', after: 'new line\n' }],
    } }];
    render(<App />);
    await ready();
    fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
    expect(screen.getByLabelText('Diff docs/plan.md')).toHaveTextContent('new line');
    fireEvent.click(await screen.findByRole('button', { name: '实施计划' }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('decide_plan', { sessionId: 1, planId: 9, decision: 'approve' }));
    await waitFor(() => expect(mocks.invoke.mock.calls.some(([command]) => command === 'stream_chat')).toBe(true));
    const stream = mocks.invoke.mock.calls.find(([command]) => command === 'stream_chat')!;
    const messages = (stream[1] as { messages: ChatMessage[] }).messages;
    expect(messages.at(-1)!.content).toBe('实施计划：实现计划');
    expect(messages.at(-1)!.content).not.toContain('# 实现计划');
    expect(messages.at(-1)!.content).not.toContain('old line');
    expect(stream[1]).toMatchObject({ plan_handoff: { kind: 'implement', planId: 9 } });
    expect(screen.getByLabelText('由 Rust 强制执行')).toHaveTextContent('代码');
    expect(screen.queryByRole('button', { name: '实施计划' })).not.toBeInTheDocument();
    const settledCard = screen.getByLabelText('计划审批 9');
    await within(settledCard).findByRole('button', { name: '查看全文' });
    expect(within(settledCard).queryByText('verify')).not.toBeInTheDocument();
  });

  it('keeps revision in Plan mode and starts a replacement-plan run from user feedback', async () => {
    const run: RunView = { id: 3, sessionId: 1, prompt: 'request', mode: 'plan', status: 'running', output: 'partial', error: null };
    history = [run];
    snapshot = { ...snapshot, mode: 'code', activeRuns: [], activeRun: run };
    plans = [{ id: 9, sessionId: 1, runId: 3, status: 'pending', draft: { title: '实现计划', summary: 'proposal', steps: ['review', 'implement', 'verify'], diffs: [] } }];
    render(<App />);
    await ready();
    expect(await screen.findByRole('button', { name: '实施计划' })).toBeDisabled();
    expect(screen.getByRole('button', { name: '修改计划' })).toBeDisabled();
    history = [{ ...run, status: 'completed' }];
    snapshot = { ...snapshot, mode: 'code', activeRuns: [], activeRun: null, lastRun: history[0], sequence: 2 };
    act(() => receive({ payload: { type: 'status', run: history[0], sequence: 2 } }));
    await waitFor(() => expect(screen.getByRole('button', { name: '修改计划' })).toBeEnabled());
    fireEvent.click(screen.getByRole('button', { name: '修改计划' }));
    fireEvent.change(screen.getByLabelText('告诉 Agent 需要怎样修改计划'), { target: { value: '先补测试再实施' } });
    fireEvent.click(screen.getByRole('button', { name: '提交修改' }));
    await waitFor(() => expect(mocks.invoke.mock.calls.some(([command]) => command === 'stream_chat')).toBe(true));
    const stream = mocks.invoke.mock.calls.find(([command]) => command === 'stream_chat')!;
    const messages = (stream[1] as { messages: ChatMessage[] }).messages;
    expect(messages.at(-1)!.content).toBe('修改计划：先补测试再实施');
    expect(messages.at(-1)!.content).not.toContain('请根据用户反馈修订以下实施计划');
    expect(messages.at(-1)!.content).not.toContain('exit_plan_mode');
    expect(messages.at(-1)!.content).not.toContain('implement');
    expect(stream[1]).toMatchObject({ plan_handoff: { kind: 'revise', planId: 9 } });
    expect(mocks.invoke).toHaveBeenCalledWith('decide_plan', { sessionId: 1, planId: 9, decision: 'revise' });
    expect(mocks.invoke).toHaveBeenCalledWith('set_mode', { mode: 'plan' });
    const setModeOrder = mocks.invoke.mock.calls.findIndex(([command]) => command === 'set_mode');
    const decideOrder = mocks.invoke.mock.calls.findIndex(([command]) => command === 'decide_plan');
    const streamOrder = mocks.invoke.mock.calls.findIndex(([command]) => command === 'stream_chat');
    expect(setModeOrder).toBeGreaterThanOrEqual(0);
    expect(decideOrder).toBeGreaterThan(setModeOrder);
    expect(streamOrder).toBeGreaterThan(decideOrder);
    expect(screen.getByLabelText('由 Rust 强制执行')).toHaveTextContent('计划');
    const invalidatedCard = await screen.findByLabelText('计划审批 9');
    await within(invalidatedCard).findByRole('button', { name: '查看全文' });
    expect(within(invalidatedCard).queryByText('verify')).not.toBeInTheDocument();

    const replacement = { id: 10, sessionId: 1, runId: 7, status: 'pending' as const, draft: { title: '修订后的实现计划', summary: 'revised', steps: ['write regression test', 'implement fix'], diffs: [] } };
    plans = [{ ...plans[0], status: 'invalidated' }, replacement];
    act(() => receive({ payload: { type: 'plan_updated', plan: structuredClone(replacement), sequence: 10 } }));
    const oldCard = await screen.findByLabelText('计划审批 9');
    await within(oldCard).findByRole('button', { name: '查看全文' });
    expect(within(oldCard).queryByText('verify')).not.toBeInTheDocument();
    const newCard = await screen.findByLabelText('计划审批 10');
    expect(within(newCard).getByText('write regression test')).toBeInTheDocument();
    expect(within(newCard).getByText('implement fix')).toBeInTheDocument();
    expect(within(newCard).getByRole('button', { name: '实施计划' })).toBeDisabled();
  });

  it('restores revision feedback to the composer when the revision run fails to start', async () => {
    const run: RunView = { id: 3, sessionId: 1, prompt: 'request', mode: 'plan', status: 'completed', output: 'done', error: null };
    history = [run];
    plans = [{ id: 9, sessionId: 1, runId: 3, status: 'pending', draft: { title: '实现计划', summary: 'proposal', steps: ['review'], diffs: [] } }];
    render(<App />);
    await ready();
    fireEvent.click(screen.getByRole('button', { name: '修改计划' }));
    fireEvent.change(screen.getByLabelText('告诉 Agent 需要怎样修改计划'), { target: { value: '先补测试再实施' } });
    streamChatError = 'provider offline';
    fireEvent.click(screen.getByRole('button', { name: '提交修改' }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('decide_plan', { sessionId: 1, planId: 9, decision: 'revise' }));
    await waitFor(() => expect(screen.getByLabelText('发送消息')).toHaveValue('先补测试再实施'));
    expect(screen.getByLabelText('计划审批 9')).toHaveTextContent('已失效');
  });

  it('folds a pending plan into a compact summary after the user stops its run', async () => {
    const run: RunView = { id: 3, sessionId: 1, prompt: 'request', mode: 'plan', status: 'running', output: 'partial', error: null };
    history = [run];
    snapshot = { ...snapshot, mode: 'plan', activeRuns: [run], activeRun: run };
    plans = [{ id: 9, sessionId: 1, runId: 3, status: 'pending', draft: { title: '实现计划', summary: 'proposal', steps: ['review', 'implement', 'verify'], diffs: [] } }];
    render(<App />);
    await ready();
    expect(await screen.findByText('verify')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '停止生成' }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('abort_chat', { runId: 3 }));
    history = [{ ...run, status: 'cancelled' }];
    snapshot = { ...snapshot, activeRuns: [], activeRun: null, lastRun: history[0], sequence: 2 };
    plans = [{ ...plans[0], status: 'invalidated' }];
    act(() => receive({ payload: { type: 'status', run: history[0], sequence: 2 } }));
    const card = await screen.findByLabelText('计划审批 9');
    await within(card).findByRole('button', { name: '查看全文' });
    expect(within(card).queryByText('verify')).not.toBeInTheDocument();
    expect(within(card).getByText('已失效')).toBeInTheDocument();
  });

  it('ignores an old session reply after switching sessions', async () => {
    const other = { id: 2, title: '会话二', updatedAt: 2, runCount: 1, projectId: 1, archived: false };
    sessions.push(other);
    const otherRun: RunView = { id: 20, sessionId: 2, prompt: 'second', mode: 'plan', status: 'completed', output: 'other session reply', error: null };
    history = [otherRun];
    let resolveOld!: (detail: SessionDetail) => void;
    const oldReply = new Promise<SessionDetail>((resolve) => { resolveOld = resolve; });
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command: string, args?: Record<string, unknown>) => {
      if (command === 'get_session' && args!.sessionId === 1) return oldReply;
      return original(command, args);
    });
    render(<App />);
    await ready();
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('get_session', { sessionId: 1 }));
    fireEvent.click(screen.getByRole('button', { name: /会话二/ }));
    await screen.findByLabelText('回复内容 20');
    await act(async () => resolveOld({ session: sessions[0], runs: [], plans: [] }));
    expect(screen.getByLabelText('回复内容 20')).toHaveTextContent('other session reply');
    expect(screen.getByRole('button', { name: /会话二/ })).toHaveAttribute('aria-pressed', 'true');
  });

  it('does not let a delayed new-session reply replace a newer user selection', async () => {
    sessions.push({ id: 2, title: '会话二', updatedAt: 2, runCount: 0, projectId: 1, archived: false });
    let resolveNew!: (session: SessionView) => void;
    const creation = new Promise<SessionView>((resolve) => { resolveNew = resolve; });
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command: string, args?: Record<string, unknown>) => command === 'create_session' ? creation : original(command, args));
    render(<App />);
    await ready();
    fireEvent.click(screen.getByRole('button', { name: /新建会话/ }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('create_session', { projectId: 1 }));
    fireEvent.click(screen.getByRole('button', { name: /会话二/ }));
    const created = { id: 3, title: '新会话', updatedAt: 3, runCount: 0, projectId: 1, archived: false };
    sessions.push(created);
    await act(async () => resolveNew(created));
    await screen.findByRole('button', { name: /新会话.*0 轮对话/ });
    expect(screen.getByRole('button', { name: /会话二/ })).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByRole('button', { name: /新会话.*0 轮对话/ })).toHaveAttribute('aria-pressed', 'false');
  });

  it('loads the live activity snapshot without losing the composer draft', async () => {
    render(<App />);
    await ready();
    await waitFor(() => expect(screen.getByLabelText('发送消息')).toBeInTheDocument());
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'keep this draft' } });
    const callCount = mocks.invoke.mock.calls.length;
    fireEvent.click(screen.getByRole('button', { name: '活动' }));
    await screen.findByRole('region', { name: 'Activity Dashboard' }, { timeout: 8000 });
    expect(screen.getByLabelText('累计修改行数')).toHaveTextContent('0');
    expect(screen.getByText('Rust 内核已就绪')).toBeInTheDocument();
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(mocks.invoke.mock.calls.length).toBe(callCount + 1);
    expect(mocks.invoke).toHaveBeenCalledWith('activity_snapshot', expect.objectContaining({ project_id: null }));
    fireEvent.click(screen.getByRole('button', { name: '返回对话' }));
    expect(screen.getByLabelText('发送消息')).toHaveValue('keep this draft');
  });

  it('keeps receiving stream events while dashboard is displayed', async () => {
    render(<App />);
    await ready();
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'stream in background' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));
    await waitFor(() => expect(screen.getByRole('button', { name: '停止生成' })).toBeEnabled());
    const listeners = mocks.listen.mock.calls.length;
    fireEvent.click(screen.getByRole('button', { name: '活动' }));
    await screen.findByRole('region', { name: 'Activity Dashboard' }, { timeout: 8000 });
    act(() => receive({ payload: { type: 'content', runId: 7, sessionId: 1, token: 'arrived while dashboard was open', sequence: 3 } }));
    fireEvent.click(screen.getByRole('button', { name: '返回对话' }));
    expect(screen.getByLabelText('回复内容 7')).toHaveTextContent('arrived while dashboard was open');
    expect(mocks.listen.mock.calls.length).toBe(listeners);
  });

  it('persists real Settings with a masked key and uses Ctrl+Enter to invoke stream_chat', async () => {
    render(<App />);
    await ready();
    localStorage.setItem('maestro.llm.models.openai', JSON.stringify([{ id: 'configured-model', enabled: true }]));
    fireEvent.click(screen.getByRole('button', { name: '设置' }));
    const nav = screen.getByRole('navigation', { name: '设置分类' });
    expect(within(nav).getAllByRole('button').map((button) => button.textContent)).toEqual(['常规', '外观', '模型', '子智能体', '记忆', '钩子', '快捷键']);
    fireEvent.click(screen.getByRole('button', { name: '外观' }));
    expect(screen.queryByText('Temperature')).not.toBeInTheDocument();
    expect(screen.getByText(/默认 100%/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '模型' }));
    expect(screen.getByLabelText('API Key')).toHaveAttribute('type', 'password');
    fireEvent.change(screen.getByLabelText('API Key'), { target: { value: 'new-test-key' } });
    fireEvent.change(screen.getByLabelText('Base URL'), { target: { value: 'https://example.test/v1' } });
    fireEvent.click(screen.getByRole('button', { name: '设为当前模型 configured-model' }));
    fireEvent.click(screen.getByRole('button', { name: '保存设置' }));
    const saved = JSON.parse(localStorage.getItem(LLM_SETTINGS_KEY)!);
    expect(saved).toMatchObject({ model: 'configured-model', baseUrl: 'https://example.test/v1' });
    expect(JSON.stringify(saved)).not.toContain('new-test-key');
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'configured request' } });
    fireEvent.keyDown(screen.getByLabelText('发送消息'), { key: 'Enter', ctrlKey: true });
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('stream_chat', expect.objectContaining({ base_url: 'https://example.test/v1', model: 'configured-model' })));
    expect(mocks.invoke.mock.calls.find(([command]) => command === 'stream_chat')![1]).not.toHaveProperty('api_key');
    expect(screen.getByLabelText('发送消息')).toHaveValue('');
  });

  it('switches mode from the slash palette without sending a message', async () => {
    render(<App />);
    await ready();
    const input = screen.getByLabelText('发送消息');
    fireEvent.change(input, { target: { value: '/code' } });
    expect(screen.getByRole('listbox', { name: '斜杠命令' })).toBeInTheDocument();
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('set_mode', { mode: 'code' }));
    expect(screen.queryByRole('listbox', { name: '斜杠命令' })).not.toBeInTheDocument();
    expect(input).toHaveValue('');
    expect(mocks.invoke).not.toHaveBeenCalledWith('stream_chat', expect.anything());
  });

  it('appends chat-token once and handles chat-error as one terminal Toast', async () => {
    render(<App />);
    await ready();
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'stream request' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));
    await waitFor(() => expect(screen.getByRole('button', { name: '停止生成' })).toBeEnabled());
    act(() => {
      receive({ payload: { type: 'content', runId: 7, sessionId: 1, token: 'Hello ', sequence: 3 } });
      receive({ payload: { type: 'content', runId: 7, sessionId: 1, token: 'world', sequence: 4 } });
      receive({ payload: { type: 'content', runId: 7, sessionId: 1, token: 'world', sequence: 4 } });
    });
    expect(screen.getByLabelText('回复内容 7')).toHaveTextContent('Hello world');
    const failed: RunView = { ...history[0], status: 'failed', output: 'Hello world', error: 'provider failed' };
    history = [failed];
    snapshot = { ...snapshot, activeRuns: [], activeRun: null, lastRun: failed, sequence: 5 };
    act(() => {
      receive({ payload: { type: 'status', sequence: 5, run: failed } });
    });
    expect(await screen.findByRole('alert')).toHaveTextContent('provider failed');
    expect(screen.getAllByRole('alert')).toHaveLength(1);
    expect(screen.queryByRole('button', { name: '停止生成' })).not.toBeInTheDocument();
    expect(screen.getByText('Rust 内核已就绪')).toBeInTheDocument();
  });

  it('keeps early tokens and chat-end before invoke resolves without duplicate final output', async () => {
    let accept!: (id: number) => void;
    const accepted = new Promise<number>((resolve) => { accept = resolve; });
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command: string, args?: Record<string, unknown>) => {
      if (command === 'stream_chat') {
        void original(command, args);
        receive({ payload: { type: 'content', runId: 7, sessionId: 1, token: 'early response', sequence: 3 } });
        return accepted;
      }
      return original(command, args);
    });
    render(<App />);
    await ready();
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'early request' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));
    expect(await screen.findByLabelText('回复内容 7')).toHaveTextContent('early response');
    const completed: RunView = { ...history[0], status: 'completed', output: 'early response' };
    history = [completed];
    snapshot = { ...snapshot, activeRuns: [], activeRun: null, lastRun: completed, sequence: 4 };
    act(() => receive({ payload: { type: 'status', sequence: 4, run: completed } }));
    await act(async () => accept(7));
    expect(screen.getByLabelText('回复内容 7')).toHaveTextContent(/^early response$/);
    expect(screen.getByLabelText('回复内容 7')).toHaveAttribute('aria-busy', 'false');
    expect(screen.queryByRole('button', { name: '停止生成' })).not.toBeInTheDocument();
  });

  it('requires saved settings before requesting a model and restores input on validation failure', async () => {
    localStorage.removeItem(LLM_SETTINGS_KEY);
    setCredentialStatus([]);
    render(<App />);
    await ready();
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'keep invalid request' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('API Key');
    expect(screen.getByLabelText('发送消息')).toHaveValue('keep invalid request');
    expect(mocks.invoke.mock.calls.some(([command]) => command === 'stream_chat')).toBe(false);
  });

  it('persists model thinking strength while keeping unsupported parameters out of IPC', async () => {
    localStorage.setItem('maestro.llm.models.openai', JSON.stringify([{ id: 'gpt-5.2', enabled: true }]));
    render(<App />);
    await ready();
    fireEvent.click(screen.getByLabelText('选择模型'));
    fireEvent.click(screen.getByRole('button', { name: /gpt-5\.2/ }));
    expect(JSON.parse(localStorage.getItem(LLM_SETTINGS_KEY)!)).toMatchObject({ baseUrl: 'http://localhost:1234/v1', model: 'gpt-5.2' });
    fireEvent.keyDown(screen.getByRole('slider'), { key: 'ArrowRight' });
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'model selection request' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));
    await waitFor(() => expect(mocks.invoke.mock.calls.some(([command]) => command === 'stream_chat')).toBe(true));
    const payload = mocks.invoke.mock.calls.find(([command]) => command === 'stream_chat')![1];
    expect(payload).toMatchObject({ model: 'gpt-5.2', reasoning_effort: 'high' });
    expect(payload).not.toHaveProperty('temperature');
    expect(payload).not.toHaveProperty('context_window');
  });

  it('loads the actual directory tree and file text only when live Explorer is opened', async () => {
    render(<App />);
    await ready();
    expect(mocks.invoke.mock.calls.some(([name]) => name === 'read_directory_tree')).toBe(false);
    fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
    const footer = document.querySelector('.sidebar-bottom')!;
    expect(footer.contains(screen.getByRole('button', { name: '设置' }))).toBe(true);
    fireEvent.click(screen.getByRole('tab', { name: '文件' }));
    const file = await screen.findByRole('button', { name: '文件 src/unique.rs' });
    expect(mocks.invoke).toHaveBeenCalledWith('read_directory_tree', { workspacePath: 'E:/actual-project' });
    expect(screen.queryByRole('button', { name: /BridgeSession.cpp/ })).not.toBeInTheDocument();
    expect(screen.getByText('空文件夹')).toBeInTheDocument();
    fireEvent.click(file);
    expect(await screen.findByLabelText('文件预览 src/unique.rs')).toHaveTextContent('actual source from Rust');
    expect(mocks.invoke).toHaveBeenCalledWith('read_workspace_text', { workspacePath: 'E:/actual-project', path: 'src/unique.rs' });
    fireEvent.click(screen.getByRole('tab', { name: '变更' }));
    fireEvent.click(screen.getByRole('tab', { name: '文件' }));
    expect(screen.getByLabelText('文件预览 src/unique.rs')).toHaveTextContent('actual source from Rust');
  });

  it('unmounts collapsed folder children instead of hiding them in the DOM', async () => {
    // Regression: `hidden` used to keep every descendant mounted, so a huge
    // workspace tree was reconciled on every streamed token — starving the
    // main thread (file reads looked stuck, output crawled).
    render(<App />);
    await ready();
    fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
    fireEvent.click(screen.getByRole('tab', { name: '文件' }));
    const file = await screen.findByRole('button', { name: '文件 src/unique.rs' });
    fireEvent.click(screen.getByRole('button', { name: '文件夹 src' }));
    expect(file).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '文件夹 src' }));
    expect(await screen.findByRole('button', { name: '文件 src/unique.rs' })).toBeInTheDocument();
  });

  it('keeps sent attachments as local bubble placeholders without uploading them', async () => {
    localStorage.setItem(LLM_SETTINGS_KEY, JSON.stringify({ apiKey: 'test-key', baseUrl: 'http://localhost:1234/v1', model: 'gpt-5' }));
    Object.defineProperty(URL, 'createObjectURL', { configurable: true, value: vi.fn(() => 'blob:attachment-local') });
    Object.defineProperty(URL, 'revokeObjectURL', { configurable: true, value: vi.fn() });
    render(<App />);
    await ready();
    fireEvent.change(screen.getByLabelText('选择本地媒体附件'), { target: { files: [new File(['local-image'], 'attachment.png', { type: 'image/png' })] } });
    await new Promise((resolve) => setTimeout(resolve, 50));
    fireEvent.change(screen.getByLabelText('发送消息'), { target: { value: 'text request with local placeholder' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));
    await waitFor(() => expect(screen.getByRole('button', { name: '停止生成' })).toBeEnabled());
    const image = await screen.findByRole('img', { name: 'attachment.png' });
    expect(image.closest('.user-message')).not.toBeNull();
    expect(image.closest('.user-message')?.querySelector('.sent-attachments')).not.toBeNull();
    const payload = mocks.invoke.mock.calls.find(([command]) => command === 'stream_chat')![1];
    expect(JSON.stringify(payload)).not.toContain('attachment.png');
    expect(JSON.stringify(payload)).not.toContain('blob:');
    expect((payload.messages as ChatMessage[]).at(-1)?.images?.[0]).toMatch(/^data:image\/png;base64,/);
  });

  it('renders and updates the task tracker from task_plan_updated', async () => {
    render(<App />);
    await ready();
    act(() => receive({ payload: {
      type: 'task_plan_updated', runId: 7, sessionId: 1, sequence: 2,
      steps: [
        { id: '1', description: '分析项目', status: 'completed' },
        { id: '2', description: '重构核心文件', status: 'in_progress' },
      ],
    } }));
    fireEvent.click(await screen.findByRole('button', { name: /任务 1\/2/ }));
    expect((await screen.findAllByText('任务计划')).length).toBeGreaterThan(0);
    expect(screen.getAllByText('重构核心文件').length).toBeGreaterThan(0);

    act(() => receive({ payload: {
      type: 'task_plan_updated', runId: 7, sessionId: 1, sequence: 3,
      steps: [
        { id: '1', description: '分析项目', status: 'completed' },
        { id: '2', description: '重构核心文件', status: 'completed' },
      ],
    } }));
    await waitFor(() => expect(document.querySelector('.task-plan-panel')).toBeNull());
    expect(screen.queryByText('全部完成')).not.toBeInTheDocument();
  });

  it('switches right-panel views with tabs and shows Tasks only when a plan exists', async () => {
    render(<App />);
    await ready();
    fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
    expect(screen.getByRole('tab', { name: '文件' })).toBeInTheDocument();
    expect(screen.getByRole('tab', { name: '变更' })).toBeInTheDocument();
    expect(screen.queryByRole('tab', { name: '任务' })).not.toBeInTheDocument();

    act(() => receive({ payload: {
      type: 'task_plan_updated', runId: 7, sessionId: 1, sequence: 2,
      steps: [{ id: '1', description: '分析项目', status: 'in_progress' }],
    } }));
    fireEvent.click(await screen.findByRole('tab', { name: '任务' }));
    expect(screen.getByText('左侧列出当前会话的步骤与进度。')).toBeInTheDocument();
  });

  it('renders sessions as single-line rows with metadata in the title', async () => {
    render(<App />);
    await ready();
    const button = screen.getByRole('button', { name: /测试会话.*0 轮对话/ });
    expect(button).toHaveAttribute('title', expect.stringContaining('#1'));
    expect(within(button).queryByText(/轮对话/)).toBeNull();
  });

  it('confirms session deletion with a dialog instead of window.confirm', async () => {
    render(<App />);
    await ready();
    fireEvent.keyDown(screen.getByRole('button', { name: '会话 1 操作' }), { key: 'Enter' });
    fireEvent.click(await screen.findByRole('menuitem', { name: /删除/ }));
    const dialog = await screen.findByRole('dialog');
    expect(dialog).toHaveTextContent('删除会话');
    fireEvent.click(within(dialog).getByRole('button', { name: '取消' }));
    expect(mocks.invoke).not.toHaveBeenCalledWith('delete_session', expect.anything());
  });

  it('forks from a terminal user turn and immediately shows the newly active branch', async () => {
    history = [{ id: 11, sessionId: 1, prompt: '探索方案 A', mode: 'code', status: 'completed', output: '方案 A 完成', error: null }];
    render(<App />);
    await ready();
    fireEvent.click(await screen.findByRole('button', { name: '从此处分叉 11' }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('fork_session_from_run', { session_id: 1, run_id: 11, name: null }));
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('switch_session_branch', { session_id: 1, branch_id: 91 }));
    const calls = mocks.invoke.mock.calls.map(([command]) => command);
    expect(calls.indexOf('fork_session_from_run')).toBeLessThan(calls.indexOf('switch_session_branch'));
    expect(await screen.findByText('分支 11')).toBeInTheDocument();
  });
});
