import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

import AppsView from './AppsView';
import { fixtureJiraSnapshot, fixtureResources, fixtureConnector } from './appsFixture';
import type { ConnectorsController } from '../hooks/useConnectors';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

const makeController = (overrides: Partial<ConnectorsController> = {}): ConnectorsController => ({
  connectors: [fixtureConnector],
  loading: false,
  error: null,
  pending: null,
  refresh: vi.fn(async () => {}),
  connectorResourcesTick: 0,
  saveConnector: vi.fn(async () => null),
  deleteConnector: vi.fn(async () => null),
  setEnabled: vi.fn(async () => null),
  syncNow: vi.fn(async () => null),
  listResources: vi.fn(async () => fixtureResources),
  setResourceSelection: vi.fn(async () => null),
  resourceSnapshot: vi.fn(async () => null),
  outlineDocument: vi.fn(async () => ({
    id: 'd1', title: '发布流程', text: '# 发布流程\n\n第一步：合并 PR。', url: 'https://wiki.example.com/doc/d1', updatedAt: '2025-01-02T10:00:00Z',
  })),
  ...overrides,
});

describe('AppsView', () => {
  it('renders preview fixture as clearly sample data with disabled actions', async () => {
    render(<AppsView preview />);
    expect(await screen.findByText('示例数据 · 未连接应用')).toBeInTheDocument();
    expect(screen.getByText('产品迭代看板')).toBeInTheDocument();
    expect(screen.getByText('实现 Trello 只读同步')).toBeInTheDocument();
    expect(screen.getAllByTitle('清单进度')[0]).toHaveTextContent('2/4');
    expect(screen.getAllByTitle('评论数')[0]).toHaveTextContent('3');
    expect(screen.getAllByTitle('附件数')[0]).toHaveTextContent('2');
    expect(screen.getByRole('button', { name: /立即同步/ })).toBeDisabled();
  });

  it('opens read-only card details without rendering description as html', async () => {
    render(<AppsView preview />);
    fireEvent.click(await screen.findByText('实现 Trello 只读同步'));
    const dialog = await screen.findByRole('dialog');
    expect(dialog).toHaveTextContent('示例数据：轮询 actions，变化后刷新快照。');
    expect(dialog).toHaveTextContent('只读同步，不能在 Maestro 中修改');
    expect(dialog.querySelector('script')).toBeNull();
  });

  it('saves selected resources through the connector controller', async () => {
    const setResourceSelection = vi.fn(async () => null);
    render(<AppsView controller={makeController({ setResourceSelection })} />);
    fireEvent.click(await screen.findByRole('button', { name: '连接设置' }));
    fireEvent.click(await screen.findByRole('button', { name: /运营计划/ }));
    fireEvent.click(screen.getByRole('button', { name: '保存资源选择' }));
    await waitFor(() => expect(setResourceSelection).toHaveBeenCalledWith(
      fixtureConnector.id,
      fixtureResources.map((resource) => ({ ...resource, selected: true })),
    ));
  });

  it('shows a type picker where trello and jira are available and outline is not', async () => {
    render(<AppsView controller={makeController({ connectors: [] })} />);
    expect(await screen.findByRole('radiogroup', { name: '应用类型' })).toBeInTheDocument();
    const trello = screen.getByRole('radio', { name: /Trello/ });
    const jira = screen.getByRole('radio', { name: /Jira/ });
    const outline = screen.getByRole('radio', { name: /Outline/ });
    expect(trello).toHaveAttribute('aria-checked', 'true');
    expect(jira).toBeEnabled();
    expect(outline).toBeEnabled();
    expect(screen.queryByText(/即将支持/)).not.toBeInTheDocument();
  });

  it('switches form fields when the jira type is chosen and submits typed config', async () => {
    const saveConnector = vi.fn(async () => null);
    render(<AppsView controller={makeController({ connectors: [], saveConnector })} />);
    fireEvent.click(await screen.findByRole('radio', { name: /Jira/ }));
    fireEvent.change(screen.getByLabelText('连接名称'), { target: { value: '团队 Jira' } });
    fireEvent.change(screen.getByLabelText('实例地址'), { target: { value: 'https://team.atlassian.net' } });
    fireEvent.change(screen.getByLabelText('邮箱'), { target: { value: 'dev@example.com' } });
    fireEvent.change(screen.getByLabelText('API Token'), { target: { value: 'jira-token' } });
    fireEvent.click(screen.getByRole('button', { name: '验证并连接' }));
    await waitFor(() => expect(saveConnector).toHaveBeenCalledWith(expect.objectContaining({
      kind: 'jira',
      name: '团队 Jira',
      config: { type: 'jira', baseUrl: 'https://team.atlassian.net', email: 'dev@example.com' },
      token: 'jira-token',
    })));
  });

  it('submits credentials with typed config through the backend boundary', async () => {
    const saveConnector = vi.fn(async () => null);
    render(<AppsView controller={makeController({ connectors: [], saveConnector })} />);
    fireEvent.change(await screen.findByLabelText('连接名称'), { target: { value: '团队 Trello' } });
    fireEvent.change(screen.getByLabelText('API Key'), { target: { value: 'key' } });
    fireEvent.change(screen.getByLabelText('User Token'), { target: { value: 'token' } });
    fireEvent.click(screen.getByRole('button', { name: '验证并连接' }));
    await waitFor(() => expect(saveConnector).toHaveBeenCalledWith(expect.objectContaining({
      connectorId: null,
      kind: 'trello',
      name: '团队 Trello',
      pollSeconds: 30,
      config: { type: 'trello' },
      apiKey: 'key',
      token: 'token',
    })));
  });

  it('renders a jira board snapshot with keys and priority chips', async () => {
    const jiraConnector = { ...fixtureConnector, kind: 'jira' as const };
    const controller = makeController({
      connectors: [jiraConnector],
      resourceSnapshot: vi.fn(async () => fixtureJiraSnapshot),
    });
    render(<AppsView controller={controller} />);
    expect(await screen.findByText('MAE-42')).toBeInTheDocument();
    expect(screen.getByText('实现连接器泛化')).toBeInTheDocument();
    expect(screen.getByText('High')).toBeInTheDocument();
    fireEvent.click(screen.getByText('实现连接器泛化'));
    const dialog = await screen.findByRole('dialog');
    expect(dialog).toHaveTextContent('只读同步，不能在 Maestro 中修改');
    expect(dialog).toHaveTextContent('任务');
  });

  it('renders the outline document tree and loads document bodies lazily', async () => {
    const outlineConnector = { ...fixtureConnector, kind: 'outline' as const };
    const outlineDocument = vi.fn(async () => ({
      id: 'd1', title: '发布流程', text: '# 发布流程\n\n第一步：合并 PR。', url: 'https://wiki.example.com/doc/d1', updatedAt: '2025-01-02T10:00:00Z',
    }));
    const controller = makeController({
      connectors: [outlineConnector],
      outlineDocument,
      resourceSnapshot: vi.fn(async () => ({
        type: 'outlineCollection' as const,
        formatVersion: 1,
        collectionId: 'c1',
        name: '团队知识库',
        url: 'https://wiki.example.com/collection/c1',
        syncedAt: 1700000000,
        partial: false,
        documents: [
          { id: 'd1', title: '发布流程', parentId: null, url: 'https://wiki.example.com/doc/d1', updatedAt: null },
          { id: 'd2', title: '检查清单', parentId: 'd1', url: 'https://wiki.example.com/doc/d2', updatedAt: null },
        ],
      })),
    });
    render(<AppsView controller={controller} />);
    expect(await screen.findByText('团队知识库')).toBeInTheDocument();
    expect(screen.getByText('选择左侧文档开始阅读')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /发布流程/ }));
    expect(await screen.findByText('第一步：合并 PR。')).toBeInTheDocument();
    await waitFor(() => expect(outlineDocument).toHaveBeenCalledWith(outlineConnector.id, 'd1'));
    expect(screen.getByText('检查清单')).toBeInTheDocument();
  });

  it('follows launcher focus for connector, tab and setup state', async () => {
    const controller = makeController();
    const { rerender } = render(<AppsView controller={controller} focus={null} />);
    expect(await screen.findByRole('button', { name: '看板' })).toHaveClass('active');
    rerender(<AppsView controller={controller} focus={{ id: fixtureConnector.id, tab: 'settings', tick: 1 }} />);
    expect(await screen.findByRole('button', { name: '连接设置' })).toHaveClass('active');
    expect(await screen.findByText('同步资源')).toBeInTheDocument();
    rerender(<AppsView controller={controller} focus={{ id: fixtureConnector.id, tab: 'boards', tick: 2 }} />);
    await waitFor(() => expect(screen.getByRole('button', { name: '看板' })).toHaveClass('active'));
  });
});
