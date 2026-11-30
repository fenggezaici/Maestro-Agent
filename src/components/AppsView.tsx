import { useEffect, useMemo, useState, useSyncExternalStore, type ReactNode } from 'react';
import * as Dialog from '@radix-ui/react-dialog';
import * as Switch from '@radix-ui/react-switch';
import { AlignLeft, CheckSquare, Eye, ExternalLink, FileText, MessageSquare, Paperclip, RefreshCw, Square, Trash2, Kanban, X } from 'lucide-react';

import type { ConnectorConfig, ConnectorKind, ConnectorResource, ConnectorSnapshot, ConnectorView, JiraBoardSnapshot, JiraCard, OutlineCollectionSnapshot, OutlineDocNode, OutlineDocument, TrelloBoardSnapshot, TrelloCard } from '../api/connectors';
import MarkdownMessage from './MarkdownMessage';
import { useConnectors, type ConnectorsController } from '../hooks/useConnectors';
import { fixtureResources, fixtureConnector, fixtureSnapshot } from './appsFixture';

function fmtTime(value: number | null) {
  if (!value) return '尚未同步';
  return new Date(value * 1000).toLocaleString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' });
}

function statusText(connector: ConnectorView) {
  if (connector.syncing) return '同步中';
  if (!connector.enabled) return '已停用';
  if (connector.status === 'connected') return '已连接';
  if (connector.status === 'error') return '连接异常';
  return '未连接';
}

// ---- 类型注册表 -------------------------------------------------------------
// 表单/文案全部由该表驱动：新增连接器类型时只需加一行，不出现类型硬编码散落。
// available=false 的类型在选择器中展示但禁用，作为「即将支持」的预告。

interface SecretFieldSpec { key: 'apiKey' | 'token'; label: string; placeholder: string }
interface ConfigFieldSpec { key: 'baseUrl' | 'email'; label: string; placeholder: string }
interface ConnectorTypeSpec {
  kind: ConnectorKind;
  label: string;
  description: string;
  available: boolean;
  defaultName: string;
  secretFields: SecretFieldSpec[];
  configFields: ConfigFieldSpec[];
  credentialHelp: string;
}

const CONNECTOR_TYPES: ConnectorTypeSpec[] = [
  {
    kind: 'trello',
    label: 'Trello',
    description: '只读同步看板、列表与卡片',
    available: true,
    defaultName: 'Trello',
    secretFields: [
      { key: 'apiKey', label: 'API Key', placeholder: '在 Trello App 管理页生成' },
      { key: 'token', label: 'User Token', placeholder: '授权页面显示的令牌' },
    ],
    configFields: [],
    credentialHelp: 'API Key 在 trello.com/apps/admin 创建 App 后生成；User Token 通过授权链接获取（scope=read 即可）。',
  },
  {
    kind: 'jira',
    label: 'Jira',
    description: '只读同步看板与事务',
    available: true,
    defaultName: 'Jira',
    secretFields: [{ key: 'token', label: 'API Token', placeholder: 'Atlassian 账户 API token' }],
    configFields: [
      { key: 'baseUrl', label: '实例地址', placeholder: 'https://your-team.atlassian.net' },
      { key: 'email', label: '邮箱', placeholder: 'Atlassian 账户邮箱' },
    ],
    credentialHelp: 'API Token 在 id.atlassian.com 的安全设置中创建。',
  },
  {
    kind: 'outline',
    label: 'Outline',
    description: '只读浏览知识库文档',
    available: true,
    defaultName: 'Outline',
    secretFields: [{ key: 'token', label: 'API Key', placeholder: 'ol_api_ 开头的密钥' }],
    configFields: [{ key: 'baseUrl', label: '实例地址', placeholder: 'https://app.getoutline.com 或自建地址' }],
    credentialHelp: 'API Key 在 Outline 设置 → API & Apps 中创建。',
  },
];

function typeSpec(kind: ConnectorKind) {
  return CONNECTOR_TYPES.find((spec) => spec.kind === kind) ?? CONNECTOR_TYPES[0];
}

function buildConfig(kind: ConnectorKind, data: FormData): ConnectorConfig {
  if (kind === 'jira') return { type: 'jira', baseUrl: String(data.get('baseUrl') ?? ''), email: String(data.get('email') ?? '') };
  if (kind === 'outline') return { type: 'outline', baseUrl: String(data.get('baseUrl') ?? '') };
  return { type: 'trello' };
}

function ConnectorSetup({ connector, pending, disabled, onCancel, onSubmit }: {
  connector: ConnectorView | null;
  pending: boolean;
  disabled: boolean;
  onCancel: (() => void) | null;
  onSubmit: (values: { kind: ConnectorKind; name: string; enabled: boolean; pollSeconds: number; config: ConnectorConfig; apiKey: string; token: string }) => Promise<string | null>;
}) {
  const editing = connector !== null;
  const [kind, setKind] = useState<ConnectorKind>(connector?.kind ?? 'trello');
  const [error, setError] = useState<string | null>(null);
  const spec = typeSpec(kind);
  const config = connector?.config;
  const configDefault = (key: 'baseUrl' | 'email') => {
    if (!config) return '';
    if (config.type === 'jira') return key === 'email' ? config.email : config.baseUrl;
    if (config.type === 'outline') return key === 'baseUrl' ? config.baseUrl : '';
    return '';
  };
  // 编辑时类型锁定：类型决定凭据结构、同步逻辑与视图，中途换类型等价于换连接。
  return <form className="connector-setup" onSubmit={(event) => {
    event.preventDefault();
    const data = new FormData(event.currentTarget);
    void onSubmit({
      kind,
      name: String(data.get('name') ?? ''),
      enabled: data.get('enabled') === 'on',
      pollSeconds: Number(data.get('pollSeconds') ?? 30),
      config: buildConfig(kind, data),
      apiKey: String(data.get('apiKey') ?? ''),
      token: String(data.get('token') ?? ''),
    }).then(setError);
  }}>
    <div className="connector-setup-heading">
      <span className="connector-icon"><Kanban size={18} /></span>
      <div><h3>{editing ? `编辑 ${connector.name}` : '连接应用'}</h3><p>只读同步数据；不会在远程应用中创建或修改任何内容。</p></div>
    </div>
    {!editing && <div className="connector-type-picker" role="radiogroup" aria-label="应用类型">
      {CONNECTOR_TYPES.map((item) => <button
        type="button"
        key={item.kind}
        role="radio"
        aria-checked={kind === item.kind}
        className={`connector-type-choice${kind === item.kind ? ' selected' : ''}`}
        disabled={!item.available || disabled || pending}
        onClick={() => setKind(item.kind)}
      >
        <strong>{item.label}</strong>
        <em>{item.available ? item.description : `${item.description} · 即将支持`}</em>
      </button>)}
    </div>}
    <label>连接名称<input name="name" required maxLength={80} defaultValue={connector?.name ?? spec.defaultName} disabled={disabled || pending} /></label>
    {spec.configFields.length > 0 && <div className="connector-form-grid">
      {spec.configFields.map((field) => <label key={field.key}>{field.label}<input name={field.key} required placeholder={field.placeholder} defaultValue={configDefault(field.key)} disabled={disabled || pending} /></label>)}
    </div>}
    <div className="connector-form-grid">
      {spec.secretFields.map((field) => <label key={field.key}>{field.label}<input name={field.key} type="password" autoComplete="off" placeholder={editing ? '留空则保留已保存凭据' : field.placeholder} required={!editing && field.key === 'token'} disabled={disabled || pending} /></label>)}
    </div>
    <div className="connector-form-grid connector-form-inline">
      <label>同步频率（秒）<input name="pollSeconds" type="number" min={15} max={300} step={1} defaultValue={connector?.pollSeconds ?? 30} disabled={disabled || pending} /></label>
      <label className="connector-switch-row">启用同步<Switch.Root name="enabled" className="settings-switch" defaultChecked={connector?.enabled ?? true} disabled={disabled || pending}><Switch.Thumb /></Switch.Root></label>
    </div>
    <p className="connector-help">{spec.credentialHelp}凭据会先在后端验证，再使用系统 DPAPI 保护存储；明文不会写入 SQLite、日志或前端持久化。</p>
    {error && <p role="alert" className="settings-form-error">{error}</p>}
    <div className="connector-setup-actions">
      {onCancel && <button type="button" className="button-ghost" onClick={onCancel} disabled={pending}>取消</button>}
      <button type="submit" className="button-approve" disabled={disabled || pending}>{pending ? '验证中…' : editing ? '保存连接' : '验证并连接'}</button>
    </div>
  </form>;
}

function ResourceSelection({ resources, disabled, pending, onSave }: {
  resources: ConnectorResource[];
  disabled: boolean;
  pending: boolean;
  onSave: (resources: ConnectorResource[]) => Promise<string | null>;
}) {
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set());
  const [error, setError] = useState<string | null>(null);
  useEffect(() => setSelected(new Set(resources.filter((resource) => resource.selected).map((resource) => resource.id))), [resources]);
  const toggle = (id: string) => setSelected((current) => {
    const next = new Set(current);
    if (next.has(id)) next.delete(id); else if (next.size < 10) next.add(id);
    return next;
  });
  return <section className="connector-board-picker" aria-label="同步资源选择">
    <div className="extension-section-heading"><h4><CheckSquare size={14} />同步资源</h4><span>{selected.size}/10</span></div>
    {resources.length === 0 && <p className="sidebar-empty">未找到可同步的资源。请确认凭据有读取权限。</p>}
    <div className="connector-board-list">
      {resources.map((resource) => <button type="button" key={resource.id} className={`connector-board-choice${selected.has(resource.id) ? ' selected' : ''}`} disabled={disabled || pending} onClick={() => toggle(resource.id)}>
        {selected.has(resource.id) ? <CheckSquare size={15} /> : <Square size={15} />}
        <span>{resource.name}</span>{resource.archived && <em>已归档</em>}
      </button>)}
    </div>
    {error && <p role="alert" className="settings-form-error">{error}</p>}
    <button type="button" className="button-approve" disabled={disabled || pending} onClick={() => {
      void onSave(resources.map((resource) => ({ ...resource, selected: selected.has(resource.id) }))).then(setError);
    }}>{pending ? '保存中…' : '保存资源选择'}</button>
  </section>;
}


function CardBadges({ card }: { card: TrelloCard }) {
  const complete = card.checkItems > 0 && card.checkItemsChecked === card.checkItems;
  const badges = [
    card.checkItems > 0 ? { key: 'check', icon: <CheckSquare size={12} />, text: `${card.checkItemsChecked}/${card.checkItems}`, title: '清单进度', complete } : null,
    card.comments > 0 ? { key: 'comments', icon: <MessageSquare size={12} />, text: String(card.comments), title: '评论数', complete: false } : null,
    card.attachments > 0 ? { key: 'attachments', icon: <Paperclip size={12} />, text: String(card.attachments), title: '附件数', complete: false } : null,
    card.hasDescription ? { key: 'description', icon: <AlignLeft size={12} />, text: '', title: '包含描述', complete: false } : null,
    card.subscribed ? { key: 'subscribed', icon: <Eye size={12} />, text: '', title: '已订阅', complete: false } : null,
    card.votes > 0 ? { key: 'votes', icon: <span className="kanban-badge-vote">▲</span>, text: String(card.votes), title: '投票数', complete: false } : null,
  ].filter(Boolean);
  if (badges.length === 0) return null;
  return <span className="kanban-card-badges">{badges.map((badge) => <span key={badge!.key} className={`kanban-badge${badge!.complete ? ' complete' : ''}`} title={badge!.title}>{badge!.icon}{badge!.text}</span>)}</span>;
}

function CardDetail({ card, snapshot, onClose }: { card: TrelloCard | null; snapshot: TrelloBoardSnapshot | null; onClose: () => void }) {
  const labels = useMemo(() => new Map(snapshot?.labels.map((label) => [label.id, label]) ?? []), [snapshot]);
  const members = useMemo(() => new Map(snapshot?.members.map((member) => [member.id, member]) ?? []), [snapshot]);
  return <Dialog.Root open={card !== null} onOpenChange={(open) => !open && onClose()}>
    <Dialog.Portal><Dialog.Overlay className="dialog-overlay" /><Dialog.Content className="dialog-content connector-card-dialog">
      {card && <>
        <div className="dialog-heading"><Dialog.Title>{card.name}</Dialog.Title><Dialog.Close asChild><button type="button" className="icon-button" aria-label="关闭卡片详情"><X size={14} /></button></Dialog.Close></div>
        <CardBadges card={card} />
        <div className="connector-card-meta">
          {card.labelIds.map((id) => labels.get(id)).filter(Boolean).map((label) => <span key={label!.id} className={`trello-label color-${label!.color ?? 'none'}`}>{label!.name || '标签'}</span>)}
          {card.memberIds.map((id) => members.get(id)).filter(Boolean).map((member) => <span key={member!.id} className="trello-member">{member!.fullName || member!.username}</span>)}
        </div>
        {card.due && <p className="connector-detail-line">截止日期：{new Date(card.due).toLocaleString('zh-CN')}{card.dueComplete ? ' · 已完成' : ''}</p>}
        <p className="connector-detail-line">状态：{card.closed ? '已归档' : '打开'} · 只读同步，不能在 Maestro 中修改</p>
        <div className="connector-card-desc">{card.desc ? card.desc.split('\n').map((line, index) => <p key={index}>{line}</p>) : <p className="sidebar-empty">（无描述）</p>}</div>
        {card.url.startsWith('https://trello.com/') && <a className="button-ghost connector-open-link" href={card.url} target="_blank" rel="noreferrer">在 Trello 中打开<ExternalLink size={13} /></a>}
      </>}
    </Dialog.Content></Dialog.Portal>
  </Dialog.Root>;
}

function TrelloBoard({ snapshot, loading, partialNote }: { snapshot: TrelloBoardSnapshot | null; loading: boolean; partialNote?: boolean }) {
  const [card, setCard] = useState<TrelloCard | null>(null);
  const labels = useMemo(() => new Map(snapshot?.labels.map((label) => [label.id, label]) ?? []), [snapshot]);
  if (loading && !snapshot) return <div className="connector-loading">正在读取看板快照…</div>;
  if (!snapshot) return <div className="connector-empty"><Kanban size={30} /><h3>尚未同步看板</h3><p>在“连接设置”中选择看板后，后端会在下一次同步时缓存快照。</p></div>;
  const lists = snapshot.lists.filter((list) => !list.closed);
  return <div className="trello-board-view">
    <div className="trello-board-toolbar">
      <div><h3>{snapshot.name}</h3><p>只读快照 · {fmtTime(snapshot.syncedAt)}{snapshot.partial || partialNote ? ' · 部分数据（超过卡片上限）' : ''}</p></div>
      {snapshot.url.startsWith('https://trello.com/') && <a className="button-ghost" href={snapshot.url} target="_blank" rel="noreferrer">打开 Trello<ExternalLink size={13} /></a>}
    </div>
    <div className="kanban-scroll" aria-label={`${snapshot.name} 看板列`}>
      {lists.map((list) => <section className="kanban-column" key={list.id}>
        <header><strong>{list.name}</strong><span>{list.cards.length}</span></header>
        <div className="kanban-cards">
          {list.cards.map((item) => <button type="button" className="kanban-card" key={item.id} onClick={() => setCard(item)}>
            <span className="kanban-card-title">{item.name}</span>
            <CardBadges card={item} />
            {(item.labelIds.length > 0 || item.due) && <span className="kanban-card-meta">
              {item.labelIds.slice(0, 4).map((id) => labels.get(id)).filter(Boolean).map((label) => <i key={label!.id} className={`trello-dot color-${label!.color ?? 'none'}`} title={label!.name} />)}
              {item.due && <em>{new Date(item.due).toLocaleDateString('zh-CN', { month: '2-digit', day: '2-digit' })}</em>}
            </span>}
          </button>)}
          {list.cards.length === 0 && <p className="kanban-empty">无卡片</p>}
        </div>
      </section>)}
    </div>
    <CardDetail card={card} snapshot={snapshot} onClose={() => setCard(null)} />
  </div>;
}

function JiraCardDetail({ card, onClose }: { card: JiraCard | null; onClose: () => void }) {
  return <Dialog.Root open={card !== null} onOpenChange={(open) => !open && onClose()}>
    <Dialog.Portal><Dialog.Overlay className="dialog-overlay" /><Dialog.Content className="dialog-content connector-card-dialog">
      {card && <>
        <div className="dialog-heading"><Dialog.Title>{card.key} · {card.summary}</Dialog.Title><Dialog.Close asChild><button type="button" className="icon-button" aria-label="关闭事务详情"><X size={14} /></button></Dialog.Close></div>
        <div className="connector-card-meta">
          <span className="jira-chip">{card.issueType}</span>
          {card.priority && <span className="jira-chip">{card.priority}</span>}
          <span className="jira-chip">{card.status}</span>
          {card.assignee && <span className="trello-member">{card.assignee}</span>}
        </div>
        {card.updated && <p className="connector-detail-line">更新于：{new Date(card.updated).toLocaleString('zh-CN')}</p>}
        <p className="connector-detail-line">只读同步，不能在 Maestro 中修改</p>
        <a className="button-ghost connector-open-link" href={card.url} target="_blank" rel="noreferrer">在 Jira 中打开<ExternalLink size={13} /></a>
      </>}
    </Dialog.Content></Dialog.Portal>
  </Dialog.Root>;
}

function JiraBoard({ snapshot, loading }: { snapshot: JiraBoardSnapshot | null; loading: boolean }) {
  const [card, setCard] = useState<JiraCard | null>(null);
  if (loading && !snapshot) return <div className="connector-loading">正在读取看板快照…</div>;
  if (!snapshot) return <div className="connector-empty"><Kanban size={30} /><h3>尚未同步看板</h3><p>在“连接设置”中选择看板后，后端会在下一次同步时缓存快照。</p></div>;
  return <div className="trello-board-view">
    <div className="trello-board-toolbar">
      <div><h3>{snapshot.name}</h3><p>只读快照 · {fmtTime(snapshot.syncedAt)}{snapshot.partial ? ' · 部分数据（超过事务上限）' : ''}</p></div>
      <a className="button-ghost" href={snapshot.url} target="_blank" rel="noreferrer">打开 Jira<ExternalLink size={13} /></a>
    </div>
    <div className="kanban-scroll" aria-label={`${snapshot.name} 看板列`}>
      {snapshot.columns.map((column) => <section className="kanban-column" key={column.id}>
        <header><strong>{column.name}</strong><span>{column.cards.length}</span></header>
        <div className="kanban-cards">
          {column.cards.map((item) => <button type="button" className="kanban-card" key={item.id} onClick={() => setCard(item)}>
            <span className="kanban-card-title"><em className="jira-key">{item.key}</em>{item.summary}</span>
            {(item.priority || item.assignee) && <span className="kanban-card-meta">
              {item.priority && <em className="jira-chip small">{item.priority}</em>}
              {item.assignee && <em className="jira-assignee">{item.assignee}</em>}
            </span>}
          </button>)}
          {column.cards.length === 0 && <p className="kanban-empty">无事务</p>}
        </div>
      </section>)}
    </div>
    <JiraCardDetail card={card} onClose={() => setCard(null)} />
  </div>;
}

// 代码高亮需要精确的亮/暗标志；主题存在 documentElement 的 data-theme 上，
// 用 MutationObserver 订阅切换而不是定时轮询。
function useLightTheme() {
  return useSyncExternalStore(
    (onStoreChange) => {
      const observer = new MutationObserver(onStoreChange);
      observer.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] });
      return () => observer.disconnect();
    },
    () => document.documentElement.dataset.theme === 'light',
  );
}

function OutlineBrowser({ snapshot, loading, loadDocument }: {
  snapshot: OutlineCollectionSnapshot | null;
  loading: boolean;
  loadDocument: (documentId: string) => Promise<OutlineDocument>;
}) {
  const light = useLightTheme();
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [document, setDocument] = useState<OutlineDocument | null>(null);
  const [documentError, setDocumentError] = useState<string | null>(null);
  const [documentLoading, setDocumentLoading] = useState(false);
  const childrenOf = useMemo(() => {
    const map = new Map<string | null, OutlineDocNode[]>();
    for (const node of snapshot?.documents ?? []) {
      const key = node.parentId && snapshot?.documents.some((candidate) => candidate.id === node.parentId) ? node.parentId : null;
      const list = map.get(key) ?? [];
      list.push(node);
      map.set(key, list);
    }
    return map;
  }, [snapshot]);
  // 切换集合/连接器后旧选中态可能指向另一棵树的文档，必须重置而不是脏读。
  useEffect(() => {
    setSelectedId(null);
    setDocument(null);
    setDocumentError(null);
  }, [snapshot?.collectionId]);
  useEffect(() => {
    if (!selectedId) return;
    let cancelled = false;
    setDocumentLoading(true);
    setDocumentError(null);
    loadDocument(selectedId)
      .then((item) => { if (!cancelled) setDocument(item); })
      .catch((reason) => { if (!cancelled) { setDocument(null); setDocumentError(reason instanceof Error ? reason.message : String(reason)); } })
      .finally(() => { if (!cancelled) setDocumentLoading(false); });
    return () => { cancelled = true; };
  }, [selectedId]);

  if (loading && !snapshot) return <div className="connector-loading">正在读取文档树快照…</div>;
  if (!snapshot) return <div className="connector-empty"><Kanban size={30} /><h3>尚未同步文档库</h3><p>在“连接设置”中选择集合后，后端会在下一次同步时缓存文档树。</p></div>;
  const renderNodes = (parentId: string | null, depth: number): ReactNode => {
    const nodes = childrenOf.get(parentId) ?? [];
    return nodes.map((node) => <div key={node.id}>
      <button type="button" className={`outline-tree-node${selectedId === node.id ? ' selected' : ''}`} style={{ paddingLeft: 10 + depth * 16 }} onClick={() => setSelectedId(node.id)}>
        <FileText size={12} /><span>{node.title || '无标题文档'}</span>
      </button>
      {renderNodes(node.id, depth + 1)}
    </div>);
  };
  return <div className="trello-board-view">
    <div className="trello-board-toolbar">
      <div><h3>{snapshot.name}</h3><p>只读快照 · {fmtTime(snapshot.syncedAt)} · {snapshot.documents.length} 篇文档{snapshot.partial ? ' · 部分数据（超过文档上限）' : ''}</p></div>
      {snapshot.url.startsWith('http') && <a className="button-ghost" href={snapshot.url} target="_blank" rel="noreferrer">打开 Outline<ExternalLink size={13} /></a>}
    </div>
    <div className="outline-browser">
      <div className="outline-tree" role="tree" aria-label={`${snapshot.name} 文档树`}>
        {snapshot.documents.length === 0 && <p className="kanban-empty">无文档</p>}
        {renderNodes(null, 0)}
      </div>
      <div className="outline-reader">
        {!selectedId && <div className="connector-empty"><FileText size={26} /><p>选择左侧文档开始阅读</p></div>}
        {selectedId && documentLoading && <div className="connector-loading">正在加载文档…</div>}
        {selectedId && documentError && <p role="alert" className="settings-form-error">{documentError}</p>}
        {selectedId && !documentLoading && document && <article className="outline-article">
          <header><h3>{document.title || '无标题文档'}</h3><p>{document.updatedAt ? `更新于 ${new Date(document.updatedAt).toLocaleString('zh-CN')}` : ''} · 只读</p></header>
          <MarkdownMessage content={document.text || '（空文档）'} light={light} />
        </article>}
      </div>
    </div>
  </div>;
}

// 快照视图按标记联合的 type 分派：不看形状猜类型。
function SnapshotView({ snapshot, loading, loadDocument }: {
  snapshot: ConnectorSnapshot | null;
  loading: boolean;
  loadDocument: (documentId: string) => Promise<OutlineDocument>;
}) {
  if (snapshot === null || snapshot.type === 'trelloBoard') {
    return <TrelloBoard snapshot={snapshot} loading={loading} />;
  }
  if (snapshot.type === 'jiraBoard') {
    return <JiraBoard snapshot={snapshot} loading={loading} />;
  }
  return <OutlineBrowser snapshot={snapshot} loading={loading} loadDocument={loadDocument} />;
}

export interface AppsFocus {
  id: number | null;
  tab: 'boards' | 'settings';
  setup?: 'new' | 'edit' | null;
  tick: number;
}

export default function AppsView({ preview = false, controller, focus }: { preview?: boolean; controller?: ConnectorsController; focus?: AppsFocus | null }) {
  const live = useConnectors(!preview && !controller);
  const c = controller ?? live;
  const connectors = preview ? [fixtureConnector] : c.connectors;
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [tab, setTab] = useState<'boards' | 'settings'>('boards');
  const [setup, setSetup] = useState<'new' | 'edit' | null>(null);
  const [resources, setResources] = useState<ConnectorResource[]>(preview ? fixtureResources : []);
  const [resourcesError, setResourcesError] = useState<string | null>(null);
  const [resourceKey, setResourceKey] = useState<string | null>(preview && fixtureSnapshot.type === 'trelloBoard' ? fixtureSnapshot.boardId : null);
  const [snapshot, setSnapshot] = useState<ConnectorSnapshot | null>(preview ? fixtureSnapshot : null);
  const [snapshotLoading, setSnapshotLoading] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const [deleting, setDeleting] = useState<ConnectorView | null>(null);
  const connector = connectors.find((item) => item.id === selectedId) ?? connectors[0] ?? null;

  useEffect(() => {
    if (!selectedId && connector) setSelectedId(connector.id);
  }, [selectedId, connector]);
  // 导航弹层是应用切换的唯一入口：每次选择生成新 tick，即使同一连接器
  // 也能从设置页切回看板或强制进入新建流程。
  useEffect(() => {
    if (!focus) return;
    if (focus.id !== null) setSelectedId(focus.id);
    setTab(focus.tab);
    setSetup(focus.setup ?? null);
  }, [focus?.tick]);
  useEffect(() => {
    if (preview) { setResources(fixtureResources); return; }
    if (!connector) { setResources([]); return; }
    let cancelled = false;
    setResourcesError(null);
    c.listResources(connector.id)
      .then((items) => { if (!cancelled) setResources(items); })
      .catch((reason) => { if (!cancelled) setResourcesError(reason instanceof Error ? reason.message : String(reason)); });
    return () => { cancelled = true; };
  }, [connector?.id, preview]);
  const selectedResources = useMemo(() => resources.filter((resource) => resource.selected), [resources]);
  useEffect(() => {
    if (!selectedResources.some((resource) => resource.id === resourceKey)) setResourceKey(selectedResources[0]?.id ?? null);
  }, [selectedResources, resourceKey]);
  useEffect(() => {
    if (preview) { setSnapshot(fixtureSnapshot); return; }
    if (!connector || !resourceKey) { setSnapshot(null); return; }
    let cancelled = false;
    setSnapshotLoading(true);
    c.resourceSnapshot(connector.id, resourceKey)
      .then((item) => { if (!cancelled) setSnapshot(item); })
      .catch(() => { if (!cancelled) setSnapshot(null); })
      .finally(() => { if (!cancelled) setSnapshotLoading(false); });
    return () => { cancelled = true; };
  }, [connector?.id, resourceKey, preview, c.connectorResourcesTick]);

  const saveConnector = async (values: { kind: ConnectorKind; name: string; enabled: boolean; pollSeconds: number; config: ConnectorConfig; apiKey: string; token: string }) => {
    if (preview) return '预览模式使用示例数据，不能连接应用';
    const result = await c.saveConnector({ ...values, connectorId: setup === 'edit' ? connector?.id ?? null : null });
    if (!result) { setSetup(null); setTab('settings'); }
    return result;
  };
  const saveSelection = async (items: ConnectorResource[]) => {
    if (preview || !connector) return '预览模式不能修改资源选择';
    const result = await c.setResourceSelection(connector.id, items);
    if (!result) { setResources(items); setTab('boards'); }
    return result;
  };
  const syncNow = async () => {
    if (!connector) return;
    if (preview) { setActionError('预览模式使用示例数据，同步按钮不可用'); return; }
    setActionError(null);
    const result = await c.syncNow(connector.id);
    setActionError(result);
  };

  const showSetup = setup !== null || (!preview && connectors.length === 0);
  return <div className="apps-view">
    {preview && <div className="preview-fixture-banner">示例数据 · 未连接应用</div>}
    <section className="apps-content">
      {!preview && c.error && <p role="alert" className="settings-form-error">{c.error}</p>}
      {!connector && !showSetup && <div className="connector-empty"><Kanban size={34} /><h3>连接你的第一个应用</h3><p>把任务看板与知识库只读同步到 Maestro。</p><button type="button" className="button-approve" disabled={preview} onClick={() => setSetup('new')}>连接应用</button></div>}
      {showSetup && <ConnectorSetup connector={setup === 'edit' ? connector : null} pending={c.pending === 'save'} disabled={preview} onCancel={connectors.length > 0 ? () => setSetup(null) : null} onSubmit={saveConnector} />}
      {!showSetup && connector && <>
        <header className="apps-header">
          <div><span className="eyebrow">{typeSpec(connector.kind).label} CONNECTOR</span><h2>{connector.name}</h2><p>{statusText(connector)} · 最近同步 {fmtTime(connector.lastSyncAt)}{connector.lastError ? ` · ${connector.lastError}` : ''}</p></div>
          <div className="apps-header-actions">
            <button type="button" className="button-ghost" disabled={preview || c.pending === `sync-${connector.id}` || !connector.enabled} onClick={() => void syncNow()}><RefreshCw size={13} />{c.pending === `sync-${connector.id}` ? '同步中…' : '立即同步'}</button>
            <Switch.Root aria-label="启用连接器" className="settings-switch" checked={connector.enabled} disabled={preview || c.pending === `enable-${connector.id}`} onCheckedChange={(enabled) => void c.setEnabled(connector.id, enabled).then(setActionError)}><Switch.Thumb /></Switch.Root>
            <button type="button" className="icon-button" aria-label="删除连接器" disabled={preview} onClick={() => setDeleting(connector)}><Trash2 size={14} /></button>
          </div>
        </header>
        {actionError && <p role="alert" className="settings-form-error">{actionError}</p>}
        <nav className="apps-tabs" aria-label="连接器页面"><button type="button" className={tab === 'boards' ? 'active' : ''} onClick={() => setTab('boards')}>看板</button><button type="button" className={tab === 'settings' ? 'active' : ''} onClick={() => setTab('settings')}>连接设置</button></nav>
        {tab === 'settings' ? <div className="connector-settings-page">
          <ResourceSelection resources={resources} disabled={preview || !connector.enabled} pending={c.pending === `boards-${connector.id}`} onSave={saveSelection} />
          {resourcesError && <p role="alert" className="settings-form-error">{resourcesError}</p>}
          <button type="button" className="button-ghost" disabled={preview} onClick={() => setSetup('edit')}>编辑凭据与同步频率</button>
        </div> : <div className="connector-boards-page">
          {selectedResources.length > 1 && <div className="board-selector">{selectedResources.map((resource) => <button type="button" key={resource.id} className={resource.id === resourceKey ? 'active' : ''} onClick={() => setResourceKey(resource.id)}>{resource.name}</button>)}</div>}
          {selectedResources.length === 0 ? <div className="connector-empty"><CheckSquare size={30} /><h3>尚未选择资源</h3><p>先在连接设置中选择最多 10 个要同步的资源。</p><button type="button" className="button-approve" onClick={() => setTab('settings')}>选择资源</button></div> : <SnapshotView snapshot={snapshot} loading={snapshotLoading} loadDocument={(documentId) => {
            if (preview || !connector) return Promise.reject(new Error('预览模式使用示例数据，不能加载文档'));
            return c.outlineDocument(connector.id, documentId);
          }} />}
        </div>}
      </>}
    </section>
    <ConfirmDelete connector={deleting} onClose={() => setDeleting(null)} onConfirm={() => {
      if (!deleting) return;
      void c.deleteConnector(deleting.id).then((error) => { setActionError(error); if (!error) setDeleting(null); });
    }} />
  </div>;
}

function ConfirmDelete({ connector, onClose, onConfirm }: { connector: ConnectorView | null; onClose: () => void; onConfirm: () => void }) {
  return <Dialog.Root open={connector !== null} onOpenChange={(open) => !open && onClose()}>
    <Dialog.Portal><Dialog.Overlay className="dialog-overlay" /><Dialog.Content className="dialog-content connector-delete-dialog">
      <Dialog.Title>删除连接器</Dialog.Title>
      <p>删除「{connector?.name}」后会移除本地缓存和受保护凭据。此操作不可撤销，但不会修改远程应用数据。</p>
      <div className="connector-setup-actions"><button type="button" className="button-ghost" onClick={onClose}>取消</button><button type="button" className="button-approve danger" onClick={onConfirm}>删除</button></div>
    </Dialog.Content></Dialog.Portal>
  </Dialog.Root>;
}
