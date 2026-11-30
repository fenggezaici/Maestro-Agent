import type { ConnectorResource, ConnectorSnapshot, ConnectorView } from '../api/connectors';

export const fixtureConnector: ConnectorView = {
  id: 1,
  kind: 'trello',
  name: '产品 Trello',
  enabled: true,
  status: 'connected',
  lastError: null,
  pollSeconds: 30,
  lastSyncAt: Math.floor(Date.now() / 1000) - 45,
  createdAt: Math.floor(Date.now() / 1000) - 86400,
  updatedAt: Math.floor(Date.now() / 1000) - 45,
  resourceCount: 1,
  syncing: false,
  config: { type: 'trello' },
};

export const fixtureResources: ConnectorResource[] = [
  { id: 'board-demo', name: '产品迭代看板', url: 'https://trello.com/b/demo', selected: true, archived: false },
  { id: 'board-ops', name: '运营计划', url: 'https://trello.com/b/ops', selected: false, archived: false },
];

export const fixtureSnapshot: ConnectorSnapshot = {
  type: 'trelloBoard',
  formatVersion: 2,
  boardId: 'board-demo',
  name: '产品迭代看板',
  url: 'https://trello.com/b/demo',
  syncedAt: Math.floor(Date.now() / 1000) - 45,
  partial: false,
  labels: [
    { id: 'label-1', name: '桌面端', color: 'blue' },
    { id: 'label-2', name: '高优先级', color: 'red' },
  ],
  members: [{ id: 'member-1', fullName: '示例成员', username: 'demo', avatarUrl: null }],
  lists: [
    { id: 'list-todo', name: '待办', closed: false, pos: 1, cards: [
      { id: 'card-1', name: '设计连接器设置页', desc: '示例数据：梳理 API Key、Token 与看板选择流程。', url: 'https://trello.com/c/demo1', closed: false, pos: 1, listId: 'list-todo', labelIds: ['label-1'], memberIds: ['member-1'], due: null, dueComplete: false, lastActivity: null, checkItems: 4, checkItemsChecked: 2, comments: 3, attachments: 2, hasDescription: true, subscribed: false, votes: 0 },
    ] },
    { id: 'list-doing', name: '进行中', closed: false, pos: 2, cards: [
      { id: 'card-2', name: '实现 Trello 只读同步', desc: '示例数据：轮询 actions，变化后刷新快照。', url: 'https://trello.com/c/demo2', closed: false, pos: 1, listId: 'list-doing', labelIds: ['label-1', 'label-2'], memberIds: [], due: null, dueComplete: false, lastActivity: null, checkItems: 4, checkItemsChecked: 2, comments: 3, attachments: 2, hasDescription: true, subscribed: false, votes: 0 },
    ] },
    { id: 'list-done', name: '已完成', closed: false, pos: 3, cards: [] },
  ],
};
export const fixtureJiraSnapshot: ConnectorSnapshot = {
  type: 'jiraBoard',
  formatVersion: 1,
  boardId: '7',
  name: '后端迭代',
  url: 'https://team.atlassian.net/secure/RapidBoard.jspa?rapidView=7',
  syncedAt: Math.floor(Date.now() / 1000),
  partial: false,
  columns: [
    {
      id: 'To Do', name: 'To Do', pos: 0,
      cards: [
        { id: '10010', key: 'MAE-42', summary: '实现连接器泛化', url: 'https://team.atlassian.net/browse/MAE-42', issueType: '任务', priority: 'High', status: '待办', statusId: '10001', assignee: '琪', updated: '2025-01-01T10:00:00.000+0000', pos: 0 },
      ],
    },
    { id: 'Done', name: 'Done', pos: 1, cards: [] },
  ],
};
