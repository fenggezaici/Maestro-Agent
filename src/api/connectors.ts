import { invoke } from '@tauri-apps/api/core';

export type ConnectorStatus = 'disconnected' | 'connected' | 'error';

export interface ConnectorView {
  id: number;
  kind: 'trello';
  name: string;
  enabled: boolean;
  status: ConnectorStatus;
  lastError: string | null;
  pollSeconds: number;
  lastSyncAt: number | null;
  createdAt: number;
  updatedAt: number;
  resourceCount: number;
  syncing: boolean;
}

export interface TrelloBoardSummary {
  id: string;
  name: string;
  url: string;
  closed: boolean;
  selected: boolean;
}

export interface TrelloLabel { id: string; name: string; color: string | null }
export interface TrelloMember { id: string; fullName: string; username: string; avatarUrl: string | null }
export interface TrelloCard {
  id: string; name: string; desc: string; url: string; closed: boolean; pos: number;
  listId: string; labelIds: string[]; memberIds: string[]; due: string | null; dueComplete: boolean; lastActivity: string | null;
}
export interface TrelloList { id: string; name: string; closed: boolean; pos: number; cards: TrelloCard[] }
export interface TrelloBoardSnapshot {
  boardId: string; name: string; url: string; syncedAt: number; partial: boolean;
  lists: TrelloList[]; labels: TrelloLabel[]; members: TrelloMember[];
}

export const connectorsApi = {
  list: () => invoke<ConnectorView[]>('list_connectors'),
  save: (input: { connectorId?: number | null; name: string; enabled: boolean; pollSeconds: number; apiKey: string; token: string }) =>
    invoke<number>('save_connector', {
      connector_id: input.connectorId ?? null,
      name: input.name,
      enabled: input.enabled,
      poll_seconds: input.pollSeconds,
      api_key: input.apiKey,
      token: input.token,
    }),
  delete: (connectorId: number) => invoke<void>('delete_connector', { connector_id: connectorId }),
  setEnabled: (connectorId: number, enabled: boolean) => invoke<void>('set_connector_enabled', { connector_id: connectorId, enabled }),
  listTrelloBoards: (connectorId: number) => invoke<TrelloBoardSummary[]>('list_trello_boards', { connector_id: connectorId }),
  setTrelloBoardSelection: (connectorId: number, boards: TrelloBoardSummary[]) =>
    invoke<void>('set_trello_board_selection', { connector_id: connectorId, boards }),
  syncNow: (connectorId: number) => invoke<void>('sync_connector_now', { connector_id: connectorId }),
  trelloBoardSnapshot: (connectorId: number, boardId: string) =>
    invoke<TrelloBoardSnapshot | null>('get_trello_board_snapshot', { connector_id: connectorId, board_id: boardId }),
};
