import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, expect, it, vi } from 'vitest';
import PreviewApp from './PreviewApp';
import type { ExplorerFile } from '../components/workbenchMock';
import { LLM_SETTINGS_KEY } from '../settings';

const ipc = vi.hoisted(() => ({ invoke: vi.fn(), listen: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: ipc.invoke, isTauri: () => false }));
vi.mock('@tauri-apps/api/event', () => ({ listen: ipc.listen }));
vi.mock('../components/CodeViewer', () => ({ default: ({ file }: { file: ExplorerFile }) => <section aria-label={`文件预览 ${file.path}`}>{file.content}</section> }));

beforeEach(() => localStorage.clear());

it('shows explicit preview data without making Rust calls or enabling backend mutations', () => {
  render(<PreviewApp />);
  fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
  expect(screen.getByText('前端预览')).toBeInTheDocument();
  expect(screen.getByText('示例数据 · 无 Rust IPC')).toBeInTheDocument();
  expect(screen.getByRole('button', { name: '发送' })).toBeDisabled();
  // 遗留计划审批卡挂在「Improve event dispatch」会话上（见 fixtures）。
  fireEvent.click(screen.getByRole('button', { name: /Improve event dispatch/ }));
  expect(screen.getByRole('button', { name: '实施计划' })).toBeDisabled();
  expect(screen.getByRole('button', { name: '修改计划' })).toBeDisabled();
  expect(screen.getByRole('button', { name: '在项目 Maestro-Agent 下新建会话' })).toBeEnabled();
  expect(screen.getByLabelText('由 Rust 强制执行')).toHaveTextContent('计划');
  expect(screen.getByRole('button', { name: 'src/bridge/BridgeSession.h' })).toHaveAttribute('aria-pressed', 'true');
  fireEvent.click(screen.getByRole('button', { name: 'tests/BridgeSession.test.cpp' }));
  expect(screen.getByLabelText('Diff tests/BridgeSession.test.cpp')).toHaveTextContent('stop_is_idempotent');
  expect(screen.getByRole('button', { name: /Improve event dispatch/ })).toHaveAttribute('aria-pressed', 'true');
  expect(ipc.invoke).not.toHaveBeenCalled();
  expect(ipc.listen).not.toHaveBeenCalled();
});

it('defaults the change list to the latest turn and can switch to session cumulative', () => {
  render(<PreviewApp />);
  fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
  expect(screen.getByRole('button', { name: 'src/bridge/BridgeSession.cpp' })).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'docs/earlier-turn.md' })).not.toBeInTheDocument();
  expect(screen.getByText('第 1 轮 · 已结束')).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: '会话累计' }));
  expect(screen.getByRole('button', { name: 'docs/earlier-turn.md' })).toBeInTheDocument();
  expect(screen.getByText('会话累计 · 净差异')).toBeInTheDocument();
});

it('keeps the per-turn change summary embedded and expandable in preview', () => {
  render(<PreviewApp />);
  const card = screen.getByRole('button', { name: /2 个文件已更改/ });
  expect(card).toHaveAttribute('aria-expanded', 'false');
  fireEvent.click(card);
  expect(screen.getByText('BridgeSession.cpp')).toBeInTheDocument();
  expect(screen.getByText('BridgeSession.test.cpp')).toBeInTheDocument();
});

it('reviews the per-turn snapshot without switching the selected change scope', () => {
  render(<PreviewApp />);
  fireEvent.click(screen.getByRole('button', { name: /2 个文件已更改/ }));
  fireEvent.click(screen.getAllByRole('button', { name: '审查' })[0]);
  expect(screen.getByLabelText('Diff src/bridge/BridgeSession.cpp')).toHaveTextContent('running_ = false');
  expect(screen.getByRole('button', { name: '最新一轮' })).toHaveAttribute('aria-pressed', 'true');
  expect(ipc.invoke).not.toHaveBeenCalled();
});

it('folds the completed execution process and keeps only the final answer outside', () => {
  render(<PreviewApp />);
  const summary = screen.getByRole('button', { name: /2 个工具/ });
  expect(summary).toHaveAttribute('aria-expanded', 'false');
  expect(screen.queryByText('已定位生命周期边界，接下来检查调用方并实施最小修改。')).not.toBeInTheDocument();
  const finalAnswer = screen.getByText(/建议保留公共 API/);
  expect(finalAnswer.closest('.execution-body')).toBeNull();
  fireEvent.click(summary);
  expect(screen.getByText('已定位生命周期边界，接下来检查调用方并实施最小修改。')).toBeInTheDocument();
  expect(screen.getByText(/建议保留公共 API/)).toBeInTheDocument();
});

it('renders a settled plan as a compact summary and expands the full text on demand', () => {
  render(<PreviewApp />);
  const card = screen.getByLabelText('计划审批 203');
  expect(within(card).getByText('已批准')).toBeInTheDocument();
  expect(within(card).getByText('已批准的静态计划示例：默认以紧凑摘要卡保留在时间线中。')).toBeInTheDocument();
  expect(within(card).getByText('收敛 BridgeSession 所有权边界。')).toBeInTheDocument();
  expect(within(card).queryByText('补齐并发生命周期回归测试。')).not.toBeInTheDocument();
  expect(within(card).getByText('3 步 · 1 个文件')).toBeInTheDocument();
  fireEvent.click(within(card).getByRole('button', { name: '查看全文' }));
  expect(within(card).getByText('补齐并发生命周期回归测试。')).toBeInTheDocument();
  expect(within(card).getByRole('button', { name: /审查 Diff/ })).toBeInTheDocument();
  expect(within(card).queryByRole('button', { name: '实施计划' })).not.toBeInTheDocument();
});

it('supports search, settings and navigation without pretending unsupported backend features work', () => {
  render(<PreviewApp />);
  fireEvent.change(screen.getByLabelText('搜索会话'), { target: { value: 'Refactor' } });
  expect(screen.getByRole('button', { name: /Refactor session lifecycle/ })).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: /Improve event dispatch/ })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: '设置' }));
  expect(screen.getByRole('dialog')).toHaveTextContent('常规');
  expect(screen.getByRole('button', { name: '外观' })).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: '关闭设置' }));
  fireEvent.click(screen.getByRole('button', { name: /自动任务/ }));
  expect(screen.getByTestId('automations-view')).toBeInTheDocument();
  expect(screen.getByText('晨间构建巡检')).toBeInTheDocument();
});

it('lists the current project sessions flat, switches projects from the switcher and creates a session inside it', async () => {
  render(<PreviewApp />);
  expect(screen.getByRole('button', { name: /Refactor session lifecycle/ })).toBeInTheDocument();
  expect(screen.getByRole('button', { name: /Improve event dispatch/ })).toBeInTheDocument();
  // Grouped-by-project tree: every expanded project's sessions are listed.
  expect(screen.getByRole('button', { name: /Review database migrations/ })).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: '项目 Agent Tools' }));
  fireEvent.click(screen.getByRole('button', { name: '在项目 Agent Tools 下新建会话' }));
  fireEvent.click(screen.getByRole('button', { name: '项目 Agent Tools' }));
  expect(screen.getByRole('button', { name: /新会话/ })).toHaveAttribute('aria-pressed', 'true');
  expect(screen.getByRole('button', { name: '发送' })).toBeDisabled();
  expect(ipc.invoke).not.toHaveBeenCalled();
  expect(ipc.listen).not.toHaveBeenCalled();
});

it('filters the current project session list by search query', () => {
  render(<PreviewApp />);
  fireEvent.change(screen.getByLabelText('搜索会话'), { target: { value: 'Refactor' } });
  expect(screen.getByRole('button', { name: /Refactor session lifecycle/ })).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: /Improve event dispatch/ })).not.toBeInTheDocument();
  fireEvent.change(screen.getByLabelText('搜索会话'), { target: { value: '' } });
  expect(screen.getByRole('button', { name: /Improve event dispatch/ })).toBeInTheDocument();
});

it('routes Activity to the middle dashboard, keeps Diff state, and restores chat without a modal', { timeout: 15000 }, async () => {
  render(<PreviewApp />);
  fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
  // Diff 列表来自「Improve event dispatch」会话的遗留计划卡。
  fireEvent.click(screen.getByRole('button', { name: /Improve event dispatch/ }));
  fireEvent.click(screen.getByRole('button', { name: 'tests/BridgeSession.test.cpp' }));
  const activity = screen.getByRole('button', { name: '活动' });
  expect(activity).toHaveTextContent('今日 120 行');
  fireEvent.click(activity);
  const dashboard = await screen.findByRole('region', { name: 'Activity Dashboard' }, { timeout: 8000 });
  expect(activity).toHaveAttribute('aria-current', 'page');
  expect(screen.queryByLabelText('发送消息')).not.toBeInTheDocument();
  expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  expect(within(dashboard).getByLabelText('累计修改行数（Mock）')).toHaveTextContent('12,450');
  expect(within(dashboard).getByLabelText('累计 Token 数（Mock）')).toHaveTextContent('120.0 万');
  expect(within(dashboard).getByLabelText('最长任务时长（Mock）')).toHaveTextContent('1 小时 29 分');
  expect(screen.getByRole('button', { name: 'tests/BridgeSession.test.cpp' })).toHaveAttribute('aria-pressed', 'true');
  const today = dashboard.querySelector('[data-heatmap-day="2027-05-08"]')!;
  fireEvent.focus(today);
  expect(await screen.findByRole('tooltip')).toHaveTextContent('修改 120 行代码');
  fireEvent.blur(today);
  fireEvent.click(screen.getByRole('button', { name: '返回对话' }));
  expect(screen.getByLabelText('发送消息')).toBeInTheDocument();
  expect(screen.queryByRole('region', { name: 'Activity Dashboard' })).not.toBeInTheDocument();
  expect(ipc.invoke).not.toHaveBeenCalled();
  expect(ipc.listen).not.toHaveBeenCalled();
});

it('returns to chat through Agents, a session, or new-session creation', { timeout: 15000 }, async () => {
  render(<PreviewApp />);
  async function openDashboard() {
    fireEvent.click(screen.getByRole('button', { name: '活动' }));
    await screen.findByRole('region', { name: 'Activity Dashboard' }, { timeout: 8000 });
  }
  await openDashboard();
  fireEvent.click(within(screen.getByLabelText('核心导航')).getByRole('button', { name: /会话/ }));
  expect(screen.getByLabelText('发送消息')).toBeInTheDocument();
  await openDashboard();
  fireEvent.click(screen.getByRole('button', { name: /Improve event dispatch/ }));
  expect(screen.getByLabelText('回复内容 1020')).toBeInTheDocument();
  await openDashboard();
  fireEvent.click(screen.getByRole('button', { name: '在项目 Maestro-Agent 下新建会话' }));
  await waitFor(() => expect(screen.getByRole('button', { name: /新会话/ })).toHaveAttribute('aria-pressed', 'true'));
  expect(screen.getByLabelText('发送消息')).toBeInTheDocument();
  expect(ipc.invoke).not.toHaveBeenCalled();
});

it('supports composer mock controls, two-column Settings and shortcut rebinding without reading live secrets', () => {
  const sentinel = JSON.stringify({ apiKey: 'private-sentinel', baseUrl: 'https://private.example/v1', model: 'private-model' });
  localStorage.setItem(LLM_SETTINGS_KEY, sentinel);
  localStorage.setItem('maestro.ui.v1.preview', JSON.stringify({ provider: 'openai', previewModel: 'deepseek-chat' }));
  localStorage.setItem('maestro.llm.models.openai', JSON.stringify([{ id: 'gpt-5.2', enabled: true }]));
  render(<PreviewApp />);
  expect(screen.getByLabelText('由 Rust 强制执行')).toHaveTextContent('计划');
  expect(screen.getByLabelText('选择模型')).toHaveTextContent('deepseek-chat');
  expect(screen.getByLabelText('会话统计')).toHaveTextContent(/轮.*步.*tok\/s/);
  expect(screen.getByLabelText('会话统计')).not.toHaveTextContent('上下文用量不可用');
  expect(screen.queryByRole('button', { name: '模型参数' })).not.toBeInTheDocument();
  fireEvent.click(screen.getByLabelText('选择模型'));
  fireEvent.click(screen.getByRole('button', { name: /gpt-5\.2/ }));
  expect(screen.getByLabelText('选择模型')).toHaveTextContent('中');
  expect(screen.getByRole('slider')).toHaveAttribute('aria-valuenow', '1');
  fireEvent.click(screen.getByRole('button', { name: '设置' }));
  fireEvent.click(screen.getByRole('button', { name: '模型' }));
  expect(screen.getByLabelText('API Key')).toHaveValue('');
  expect(screen.getByLabelText('API Key')).toBeDisabled();
  fireEvent.click(screen.getByRole('button', { name: 'Anthropic' }));
  expect(screen.getByLabelText('Base URL')).toHaveValue('https://api.anthropic.com/v1');
  fireEvent.click(screen.getByRole('button', { name: '快捷键' }));
  fireEvent.change(screen.getByLabelText('搜索快捷键'), { target: { value: '打开活动' } });
  fireEvent.click(screen.getByRole('button', { name: '重新绑定 打开活动' }));
  fireEvent.keyDown(screen.getByRole('dialog'), { key: 'b', code: 'KeyB', ctrlKey: true, shiftKey: true });
  expect(screen.getByRole('dialog')).toHaveTextContent('Ctrl+Shift+B');
  expect(localStorage.getItem(LLM_SETTINGS_KEY)).toBe(sentinel);
  expect(ipc.invoke).not.toHaveBeenCalled();
  expect(ipc.listen).not.toHaveBeenCalled();
});

it('switches Review/Explorer, folds folders and preserves virtual extension states', () => {
  render(<PreviewApp />);
  fireEvent.click(screen.getByRole('button', { name: '切换右侧面板' }));
  // 「变更」diff 入口来自「Improve event dispatch」会话的遗留计划卡。
  fireEvent.click(screen.getByRole('button', { name: /Improve event dispatch/ }));
  fireEvent.click(screen.getByRole('tab', { name: '文件' }));
  expect(screen.getByLabelText('文件浏览器')).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: /BridgeSession.cpp/ }));
  expect(screen.getByLabelText('文件预览 src/bridge/BridgeSession.cpp')).toHaveTextContent('void BridgeSession::stop');
  fireEvent.click(screen.getByRole('button', { name: '文件夹 bridge' }));
  expect(screen.getByRole('button', { name: '文件夹 bridge' })).toHaveAttribute('aria-expanded', 'false');
  fireEvent.click(screen.getByRole('tab', { name: '变更' }));
  fireEvent.click(screen.getByRole('button', { name: 'src/bridge/BridgeSession.h' }));
  expect(screen.getByLabelText('Diff src/bridge/BridgeSession.h')).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: /^扩展/ }));
  expect(screen.getByLabelText('扩展工作区')).toBeInTheDocument();
  fireEvent.mouseDown(screen.getByRole('tab', { name: 'MCP 服务' }));
  expect(screen.getByRole('switch', { name: '启用 filesystem' })).toHaveAttribute('data-state', 'checked');
  fireEvent.click(screen.getByRole('switch', { name: '启用 github' }));
  expect(screen.getByRole('switch', { name: '启用 github' })).toHaveAttribute('data-state', 'checked');
  fireEvent.mouseDown(screen.getByRole('tab', { name: '发现' }));
  expect(screen.getByRole('button', { name: '安装 FileSystem' })).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: '活动' }));
  fireEvent.click(screen.getByRole('button', { name: /^扩展/ }));
  fireEvent.mouseDown(screen.getByRole('tab', { name: 'MCP 服务' }));
  expect(screen.getByRole('switch', { name: '启用 github' })).toHaveAttribute('data-state', 'checked');
  expect(ipc.invoke).not.toHaveBeenCalled();
});


it('collapsed rail lists every navigation icon and keeps direct navigation working', async () => {
  render(<PreviewApp />);
  fireEvent.click(screen.getByRole('button', { name: '收起左侧面板' }));
  const rail = screen.getByLabelText('侧栏轨道');
  // 六个导航项 + 展开 + 设置全部可达。
  expect(within(rail).getByRole('button', { name: '展开左侧面板' })).toBeInTheDocument();
  expect(within(rail).getByRole('button', { name: '会话' })).toBeInTheDocument();
  expect(within(rail).getByRole('button', { name: '自动任务' })).toBeInTheDocument();
  expect(within(rail).getByRole('button', { name: '应用' })).toBeInTheDocument();
  expect(within(rail).getByRole('button', { name: '扩展' })).toBeInTheDocument();
  expect(within(rail).getByRole('button', { name: '架构沙盘' })).toBeInTheDocument();
  expect(within(rail).getByRole('button', { name: '活动' })).toBeInTheDocument();
  expect(within(rail).getByRole('button', { name: '设置' })).toBeInTheDocument();
});

it('rail navigation switches the main view without expanding the sidebar', async () => {
  render(<PreviewApp />);
  fireEvent.click(screen.getByRole('button', { name: '收起左侧面板' }));
  fireEvent.click(screen.getByRole('button', { name: '架构沙盘' }));
  // 主区切到沙盘，侧栏保持折叠（轨道仍在、会话列表未回来）。
  await waitFor(() => expect(screen.getByRole('heading', { name: '架构沙盘' })).toBeInTheDocument());
  expect(screen.getByLabelText('侧栏轨道')).toBeInTheDocument();
  expect(screen.queryByLabelText('会话列表')).not.toBeInTheDocument();
  expect(screen.getByRole('button', { name: '架构沙盘' })).toHaveAttribute('aria-current', 'page');
});

it('rail agents icon expands the sidebar while navigating to agents', () => {
  render(<PreviewApp />);
  fireEvent.click(screen.getByRole('button', { name: '收起左侧面板' }));
  fireEvent.click(screen.getByRole('button', { name: '自动任务' }));
  fireEvent.click(screen.getByRole('button', { name: '会话' }));
  // 会话列表在侧栏内——点击「会话」连带展开，且导航回 agents。
  expect(screen.getByLabelText('会话列表')).toBeInTheDocument();
  expect(screen.queryByLabelText('侧栏轨道')).not.toBeInTheDocument();
});
