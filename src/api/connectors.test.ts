import { beforeEach, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));

const { connectorsApi } = await import('./connectors');

beforeEach(() => {
  mocks.invoke.mockReset();
});

it('sends save_connector arguments in Tauri camelCase form with typed config', async () => {
  await connectorsApi.save({
    connectorId: 7,
    kind: 'trello',
    name: 'Trello',
    enabled: true,
    pollSeconds: 30,
    config: { type: 'trello' },
    apiKey: 'key',
    token: 'token',
  });
  expect(mocks.invoke).toHaveBeenCalledWith('save_connector', {
    connectorId: 7,
    kind: 'trello',
    name: 'Trello',
    enabled: true,
    pollSeconds: 30,
    config: { type: 'trello' },
    apiKey: 'key',
    token: 'token',
  });
});

it('omitting secrets serializes them as null so the backend keeps stored credentials', async () => {
  await connectorsApi.save({
    connectorId: 7,
    kind: 'jira',
    name: 'Jira',
    enabled: true,
    pollSeconds: 30,
    config: { type: 'jira', baseUrl: 'https://team.atlassian.net', email: 'a@b.c' },
  });
  expect(mocks.invoke).toHaveBeenCalledWith('save_connector', expect.objectContaining({
    apiKey: null,
    token: null,
  }));
});

it('sends connectorId in camelCase for connector lifecycle commands', async () => {
  await connectorsApi.delete(7);
  await connectorsApi.setEnabled(7, false);
  await connectorsApi.listResources(7);
  await connectorsApi.syncNow(7);

  expect(mocks.invoke).toHaveBeenNthCalledWith(1, 'delete_connector', { connectorId: 7 });
  expect(mocks.invoke).toHaveBeenNthCalledWith(2, 'set_connector_enabled', { connectorId: 7, enabled: false });
  expect(mocks.invoke).toHaveBeenNthCalledWith(3, 'list_connector_resources', { connectorId: 7 });
  expect(mocks.invoke).toHaveBeenNthCalledWith(4, 'sync_connector_now', { connectorId: 7 });
});

it('sends resource identifiers in camelCase for selection and snapshot commands', async () => {
  const resources = [{ id: 'b1', name: 'Board', url: 'https://trello.com/b/b1', archived: false, selected: true }];
  await connectorsApi.setResourceSelection(7, resources);
  await connectorsApi.resourceSnapshot(7, 'b1');

  expect(mocks.invoke).toHaveBeenNthCalledWith(1, 'set_connector_resource_selection', { connectorId: 7, resources });
  expect(mocks.invoke).toHaveBeenNthCalledWith(2, 'get_connector_resource_snapshot', { connectorId: 7, resourceKey: 'b1' });
});
