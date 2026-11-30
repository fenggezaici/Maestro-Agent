import { invoke } from '@tauri-apps/api/core';

export type ConnectorKind = 'trello' | 'jira' | 'outline';
export type ConnectorStatus = 'disconnected' | 'connected' | 'error';

/// Non-secret per-kind configuration, mirrored from the backend tagged union.
/// Stored in SQLite rather than the credential store so edit forms can prefill.
export type ConnectorConfig =
  | { type: 'trello' }
  | { type: 'jira'; baseUrl: string; email: string }
  | { type: 'outline'; baseUrl: string };

export interface ConnectorView {
  id: number;
  kind: ConnectorKind;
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
  config: ConnectorConfig;
}

/// Uniform resource row across kinds; selection UI is kind-agnostic.
export interface ConnectorResource {
  id: string;
  name: string;
  url: string;
  selected: boolean;
  archived: boolean;
}

export interface TrelloLabel { id: string; name: string; color: string | null }
export interface TrelloMember { id: string; fullName: string; username: string; avatarUrl: string | null }
export interface TrelloCard {
  id: string; name: string; desc: string; url: string; closed: boolean; pos: number;
  listId: string; labelIds: string[]; memberIds: string[]; due: string | null; dueComplete: boolean; lastActivity: string | null;
  checkItems: number; checkItemsChecked: number; comments: number; attachments: number;
  hasDescription: boolean; subscribed: boolean; votes: number;
}
export interface TrelloList { id: string; name: string; closed: boolean; pos: number; cards: TrelloCard[] }
export interface TrelloBoardSnapshot {
  formatVersion: number;
  boardId: string; name: string; url: string; syncedAt: number; partial: boolean;
  lists: TrelloList[]; labels: TrelloLabel[]; members: TrelloMember[];
}

export interface JiraCard {
  id: string; key: string; summary: string; url: string;
  issueType: string; priority: string | null; status: string; statusId: string;
  assignee: string | null; updated: string | null; pos: number;
}
export interface JiraColumn { id: string; name: string; pos: number; cards: JiraCard[] }
export interface JiraBoardSnapshot {
  formatVersion: number;
  boardId: string; name: string; url: string; syncedAt: number; partial: boolean;
  columns: JiraColumn[];
}

export interface OutlineDocument {
  id: string; title: string; text: string; url: string; updatedAt: string | null;
}

export interface OutlineDocNode {
  id: string; title: string; parentId: string | null; url: string; updatedAt: string | null;
}
export interface OutlineCollectionSnapshot {
  formatVersion: number;
  collectionId: string; name: string; url: string; syncedAt: number; partial: boolean;
  documents: OutlineDocNode[];
}

/// Tagged snapshot union; the `type` tag drives view dispatch, never shape probing.
export type ConnectorSnapshot =
  | ({ type: 'trelloBoard' } & TrelloBoardSnapshot)
  | ({ type: 'jiraBoard' } & JiraBoardSnapshot)
  | ({ type: 'outlineCollection' } & OutlineCollectionSnapshot);

export interface SaveConnectorInput {
  connectorId?: number | null;
  kind: ConnectorKind;
  name: string;
  enabled: boolean;
  pollSeconds: number;
  config: ConnectorConfig;
  apiKey?: string;
  token?: string;
}

export const connectorsApi = {
  list: () => invoke<ConnectorView[]>('list_connectors'),
  save: (input: SaveConnectorInput) =>
    invoke<number>('save_connector', {
      connectorId: input.connectorId ?? null,
      kind: input.kind,
      name: input.name,
      enabled: input.enabled,
      pollSeconds: input.pollSeconds,
      config: input.config,
      apiKey: input.apiKey ?? null,
      token: input.token ?? null,
    }),
  delete: (connectorId: number) => invoke<void>('delete_connector', { connectorId }),
  setEnabled: (connectorId: number, enabled: boolean) => invoke<void>('set_connector_enabled', { connectorId, enabled }),
  listResources: (connectorId: number) => invoke<ConnectorResource[]>('list_connector_resources', { connectorId }),
  setResourceSelection: (connectorId: number, resources: ConnectorResource[]) =>
    invoke<void>('set_connector_resource_selection', { connectorId, resources }),
  syncNow: (connectorId: number) => invoke<void>('sync_connector_now', { connectorId }),
  resourceSnapshot: (connectorId: number, resourceKey: string) =>
    invoke<ConnectorSnapshot | null>('get_connector_resource_snapshot', { connectorId, resourceKey }),
  outlineDocument: (connectorId: number, documentId: string) =>
    invoke<OutlineDocument>('get_outline_document', { connectorId, documentId }),
};
