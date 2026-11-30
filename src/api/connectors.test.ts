import { beforeEach, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));

const { connectorsApi } = await import('./connectors');

beforeEach(() => {
  mocks.invoke.mockReset();
});

it('sends save_connector arguments in Tauri camelCase form', async () => {
  await connectorsApi.save({
    connectorId: 7,
    name: 'Trello',
    enabled: true,
    pollSeconds: 30,
    apiKey: 'key',
    token: 'token',
  });
  expect(mocks.invoke).toHaveBeenCalledWith('save_connector', {
    connectorId: 7,
    name: 'Trello',
    enabled: true,
    pollSeconds: 30,
    apiKey: 'key',
    token: 'token',
  });
});

it('sends connectorId in camelCase for connector lifecycle commands', async () => {
  await connectorsApi.delete(7);
  await connectorsApi.setEnabled(7, false);
  await connectorsApi.listTrelloBoards(7);
  await connectorsApi.syncNow(7);

  expect(mocks.invoke).toHaveBeenNthCalledWith(1, 'delete_connector', { connectorId: 7 });
  expect(mocks.invoke).toHaveBeenNthCalledWith(2, 'set_connector_enabled', { connectorId: 7, enabled: false });
  expect(mocks.invoke).toHaveBeenNthCalledWith(3, 'list_trello_boards', { connectorId: 7 });
  expect(mocks.invoke).toHaveBeenNthCalledWith(4, 'sync_connector_now', { connectorId: 7 });
});

it('sends board identifiers in camelCase for selection and snapshot commands', async () => {
  const boards = [{ id: 'b1', name: 'Board', url: 'https://trello.com/b/b1', closed: false, selected: true }];
  await connectorsApi.setTrelloBoardSelection(7, boards);
  await connectorsApi.trelloBoardSnapshot(7, 'b1');

  expect(mocks.invoke).toHaveBeenNthCalledWith(1, 'set_trello_board_selection', { connectorId: 7, boards });
  expect(mocks.invoke).toHaveBeenNthCalledWith(2, 'get_trello_board_snapshot', { connectorId: 7, boardId: 'b1' });
});
