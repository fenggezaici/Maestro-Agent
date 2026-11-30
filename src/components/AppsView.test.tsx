import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

import AppsView from './AppsView';
import { fixtureBoards, fixtureConnector } from './appsFixture';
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
  listTrelloBoards: vi.fn(async () => fixtureBoards),
  setTrelloBoardSelection: vi.fn(async () => null),
  trelloBoardSnapshot: vi.fn(async () => null),
  ...overrides,
});

describe('AppsView', () => {
  it('renders preview fixture as clearly sample data with disabled actions', async () => {
    render(<AppsView preview />);
    expect(await screen.findByText('示例数据 · 未连接 Trello')).toBeInTheDocument();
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

  it('saves selected trello boards through the connector controller', async () => {
    const setTrelloBoardSelection = vi.fn(async () => null);
    render(<AppsView controller={makeController({ setTrelloBoardSelection })} />);
    fireEvent.click(await screen.findByRole('button', { name: '连接设置' }));
    fireEvent.click(await screen.findByRole('button', { name: /运营计划/ }));
    fireEvent.click(screen.getByRole('button', { name: '保存看板选择' }));
    await waitFor(() => expect(setTrelloBoardSelection).toHaveBeenCalledWith(
      fixtureConnector.id,
      fixtureBoards.map((board) => ({ ...board, selected: true })),
    ));
  });

  it('submits credentials for validation and storage through the backend boundary', async () => {
    const saveConnector = vi.fn(async () => null);
    render(<AppsView controller={makeController({ connectors: [], saveConnector })} />);
    fireEvent.change(await screen.findByLabelText('连接名称'), { target: { value: '团队 Trello' } });
    fireEvent.change(screen.getByLabelText('API Key'), { target: { value: 'key' } });
    fireEvent.change(screen.getByLabelText('User Token'), { target: { value: 'token' } });
    fireEvent.click(screen.getByRole('button', { name: '验证并连接' }));
    await waitFor(() => expect(saveConnector).toHaveBeenCalledWith(expect.objectContaining({
      connectorId: null,
      name: '团队 Trello',
      pollSeconds: 30,
      apiKey: 'key',
      token: 'token',
    })));
  });

  it('follows launcher focus for connector, tab and setup state', async () => {
    const controller = makeController();
    const { rerender } = render(<AppsView controller={controller} focus={null} />);
    expect(await screen.findByRole('button', { name: '看板' })).toHaveClass('active');
    rerender(<AppsView controller={controller} focus={{ id: fixtureConnector.id, tab: 'settings', tick: 1 }} />);
    expect(await screen.findByRole('button', { name: '连接设置' })).toHaveClass('active');
    expect(await screen.findByText('同步看板')).toBeInTheDocument();
    rerender(<AppsView controller={controller} focus={{ id: fixtureConnector.id, tab: 'boards', tick: 2 }} />);
    await waitFor(() => expect(screen.getByRole('button', { name: '看板' })).toHaveClass('active'));
  });
});
