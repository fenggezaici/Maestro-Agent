import { useEffect, useMemo, useState } from 'react';
import * as Dialog from '@radix-ui/react-dialog';
import * as Switch from '@radix-ui/react-switch';
import { AlignLeft, CheckSquare, Eye, ExternalLink, MessageSquare, Paperclip, PlugZap, RefreshCw, Square, Trash2, Kanban, X } from 'lucide-react';

import type { ConnectorView, TrelloBoardSnapshot, TrelloBoardSummary, TrelloCard } from '../api/connectors';
import { useConnectors, type ConnectorsController } from '../hooks/useConnectors';
import { fixtureBoards, fixtureConnector, fixtureSnapshot } from './appsFixture';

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

function ConnectorSetup({ connector, pending, disabled, onCancel, onSubmit }: {
  connector: ConnectorView | null;
  pending: boolean;
  disabled: boolean;
  onCancel: (() => void) | null;
  onSubmit: (values: { name: string; enabled: boolean; pollSeconds: number; apiKey: string; token: string }) => Promise<string | null>;
}) {
  const [error, setError] = useState<string | null>(null);
  const editing = connector !== null;
  return <form className="connector-setup" onSubmit={(event) => {
    event.preventDefault();
    const data = new FormData(event.currentTarget);
    void onSubmit({
      name: String(data.get('name') ?? ''),
      enabled: data.get('enabled') === 'on',
      pollSeconds: Number(data.get('pollSeconds') ?? 30),
      apiKey: String(data.get('apiKey') ?? ''),
      token: String(data.get('token') ?? ''),
    }).then(setError);
  }}>
    <div className="connector-setup-heading">
      <span className="connector-icon"><Kanban size={18} /></span>
      <div><h3>{editing ? `编辑 ${connector.name}` : '连接 Trello'}</h3><p>只读同步看板、列表与卡片；不会在 Trello 中创建或修改任何内容。</p></div>
    </div>
    <label>连接名称<input name="name" required maxLength={80} defaultValue={connector?.name ?? 'Trello'} disabled={disabled || pending} /></label>
    <div className="connector-form-grid">
      <label>API Key<input name="apiKey" type="password" autoComplete="off" placeholder={editing ? '留空则保留已保存凭据' : 'Trello API Key'} required={!editing} disabled={disabled || pending} /></label>
      <label>User Token<input name="token" type="password" autoComplete="off" placeholder={editing ? '留空则保留已保存凭据' : 'Trello User Token'} required={!editing} disabled={disabled || pending} /></label>
    </div>
    <div className="connector-form-grid connector-form-inline">
      <label>同步频率（秒）<input name="pollSeconds" type="number" min={15} max={300} step={1} defaultValue={connector?.pollSeconds ?? 30} disabled={disabled || pending} /></label>
      <label className="connector-switch-row">启用同步<Switch.Root name="enabled" className="settings-switch" defaultChecked={connector?.enabled ?? true} disabled={disabled || pending}><Switch.Thumb /></Switch.Root></label>
    </div>
    <p className="connector-help">凭据会先在后端验证，再使用系统 DPAPI 保护存储；明文不会写入 SQLite、日志或前端持久化。</p>
    {error && <p role="alert" className="settings-form-error">{error}</p>}
    <div className="connector-setup-actions">
      {onCancel && <button type="button" className="button-ghost" onClick={onCancel} disabled={pending}>取消</button>}
      <button type="submit" className="button-approve" disabled={disabled || pending}>{pending ? '验证中…' : editing ? '保存连接' : '验证并连接'}</button>
    </div>
  </form>;
}

function BoardSelection({ boards, disabled, pending, onSave }: {
  boards: TrelloBoardSummary[];
  disabled: boolean;
  pending: boolean;
  onSave: (boards: TrelloBoardSummary[]) => Promise<string | null>;
}) {
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set());
  const [error, setError] = useState<string | null>(null);
  useEffect(() => setSelected(new Set(boards.filter((board) => board.selected).map((board) => board.id))), [boards]);
  const toggle = (id: string) => setSelected((current) => {
    const next = new Set(current);
    if (next.has(id)) next.delete(id); else if (next.size < 10) next.add(id);
    return next;
  });
  return <section className="connector-board-picker" aria-label="Trello 看板选择">
    <div className="extension-section-heading"><h4><CheckSquare size={14} />同步看板</h4><span>{selected.size}/10</span></div>
    {boards.length === 0 && <p className="sidebar-empty">未找到可看板。请确认 Token 有读取权限。</p>}
    <div className="connector-board-list">
      {boards.map((board) => <button type="button" key={board.id} className={`connector-board-choice${selected.has(board.id) ? ' selected' : ''}`} disabled={disabled || pending} onClick={() => toggle(board.id)}>
        {selected.has(board.id) ? <CheckSquare size={15} /> : <Square size={15} />}
        <span>{board.name}</span>{board.closed && <em>已归档</em>}
      </button>)}
    </div>
    {error && <p role="alert" className="settings-form-error">{error}</p>}
    <button type="button" className="button-approve" disabled={disabled || pending} onClick={() => {
      void onSave(boards.map((board) => ({ ...board, selected: selected.has(board.id) }))).then(setError);
    }}>{pending ? '保存中…' : '保存看板选择'}</button>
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

export default function AppsView({ preview = false, controller }: { preview?: boolean; controller?: ConnectorsController }) {
  const live = useConnectors(!preview && !controller);
  const c = controller ?? live;
  const connectors = preview ? [fixtureConnector] : c.connectors;
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [tab, setTab] = useState<'boards' | 'settings'>('boards');
  const [setup, setSetup] = useState<'new' | 'edit' | null>(null);
  const [boards, setBoards] = useState<TrelloBoardSummary[]>(preview ? fixtureBoards : []);
  const [boardsError, setBoardsError] = useState<string | null>(null);
  const [boardId, setBoardId] = useState<string | null>(preview ? fixtureSnapshot.boardId : null);
  const [snapshot, setSnapshot] = useState<TrelloBoardSnapshot | null>(preview ? fixtureSnapshot : null);
  const [snapshotLoading, setSnapshotLoading] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const [deleting, setDeleting] = useState<ConnectorView | null>(null);
  const connector = connectors.find((item) => item.id === selectedId) ?? connectors[0] ?? null;

  useEffect(() => {
    if (!selectedId && connector) setSelectedId(connector.id);
  }, [selectedId, connector]);
  useEffect(() => {
    if (preview) { setBoards(fixtureBoards); return; }
    if (!connector) { setBoards([]); return; }
    let cancelled = false;
    setBoardsError(null);
    c.listTrelloBoards(connector.id)
      .then((items) => { if (!cancelled) setBoards(items); })
      .catch((reason) => { if (!cancelled) setBoardsError(reason instanceof Error ? reason.message : String(reason)); });
    return () => { cancelled = true; };
  }, [connector?.id, preview]);
  const selectedBoards = useMemo(() => boards.filter((board) => board.selected), [boards]);
  useEffect(() => {
    if (!selectedBoards.some((board) => board.id === boardId)) setBoardId(selectedBoards[0]?.id ?? null);
  }, [selectedBoards, boardId]);
  useEffect(() => {
    if (preview) { setSnapshot(fixtureSnapshot); return; }
    if (!connector || !boardId) { setSnapshot(null); return; }
    let cancelled = false;
    setSnapshotLoading(true);
    c.trelloBoardSnapshot(connector.id, boardId)
      .then((item) => { if (!cancelled) setSnapshot(item); })
      .catch(() => { if (!cancelled) setSnapshot(null); })
      .finally(() => { if (!cancelled) setSnapshotLoading(false); });
    return () => { cancelled = true; };
  }, [connector?.id, boardId, preview, c.connectorResourcesTick]);

  const saveConnector = async (values: { name: string; enabled: boolean; pollSeconds: number; apiKey: string; token: string }) => {
    if (preview) return '预览模式使用示例数据，不能连接 Trello';
    const result = await c.saveConnector({ ...values, connectorId: setup === 'edit' ? connector?.id ?? null : null });
    if (!result) { setSetup(null); setTab('settings'); }
    return result;
  };
  const saveSelection = async (items: TrelloBoardSummary[]) => {
    if (preview || !connector) return '预览模式不能修改看板选择';
    const result = await c.setTrelloBoardSelection(connector.id, items);
    if (!result) { setBoards(items); setTab('boards'); }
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
    {preview && <div className="preview-fixture-banner">示例数据 · 未连接 Trello</div>}
    <aside className="apps-sidebar" aria-label="应用连接列表">
      <div className="apps-sidebar-heading"><h3>应用连接</h3><button type="button" className="icon-button" aria-label="新增连接" disabled={preview} onClick={() => setSetup('new')}><PlugZap size={15} /></button></div>
      {connectors.map((item) => <button type="button" key={item.id} className={`connector-row${connector?.id === item.id ? ' active' : ''}`} onClick={() => { setSelectedId(item.id); setSetup(null); }}>
        <span className="connector-icon"><Kanban size={16} /></span>
        <span className="connector-row-main"><strong>{item.name}</strong><em>{statusText(item)} · {item.resourceCount} 个看板</em></span>
        <i className={`connector-state-dot ${item.enabled ? item.status : 'disabled'}`} />
      </button>)}
      {!preview && c.loading && <p className="sidebar-empty">正在读取连接…</p>}
      {!preview && c.error && <p role="alert" className="settings-form-error">{c.error}</p>}
    </aside>
    <section className="apps-content">
      {!connector && !showSetup && <div className="connector-empty"><Kanban size={34} /><h3>连接你的第一个应用</h3><p>从 Trello 开始，把看板只读同步到 Maestro。</p><button type="button" className="button-approve" disabled={preview} onClick={() => setSetup('new')}>连接 Trello</button></div>}
      {showSetup && <ConnectorSetup connector={setup === 'edit' ? connector : null} pending={c.pending === 'save'} disabled={preview} onCancel={connectors.length > 0 ? () => setSetup(null) : null} onSubmit={saveConnector} />}
      {!showSetup && connector && <>
        <header className="apps-header">
          <div><span className="eyebrow">APP CONNECTOR</span><h2>{connector.name}</h2><p>{statusText(connector)} · 最近同步 {fmtTime(connector.lastSyncAt)}{connector.lastError ? ` · ${connector.lastError}` : ''}</p></div>
          <div className="apps-header-actions">
            <button type="button" className="button-ghost" disabled={preview || c.pending === `sync-${connector.id}` || !connector.enabled} onClick={() => void syncNow()}><RefreshCw size={13} />{c.pending === `sync-${connector.id}` ? '同步中…' : '立即同步'}</button>
            <Switch.Root aria-label="启用连接器" className="settings-switch" checked={connector.enabled} disabled={preview || c.pending === `enable-${connector.id}`} onCheckedChange={(enabled) => void c.setEnabled(connector.id, enabled).then(setActionError)}><Switch.Thumb /></Switch.Root>
            <button type="button" className="icon-button" aria-label="删除连接器" disabled={preview} onClick={() => setDeleting(connector)}><Trash2 size={14} /></button>
          </div>
        </header>
        {actionError && <p role="alert" className="settings-form-error">{actionError}</p>}
        <nav className="apps-tabs" aria-label="连接器页面"><button type="button" className={tab === 'boards' ? 'active' : ''} onClick={() => setTab('boards')}>看板</button><button type="button" className={tab === 'settings' ? 'active' : ''} onClick={() => setTab('settings')}>连接设置</button></nav>
        {tab === 'settings' ? <div className="connector-settings-page">
          <BoardSelection boards={boards} disabled={preview || !connector.enabled} pending={c.pending === `boards-${connector.id}`} onSave={saveSelection} />
          {boardsError && <p role="alert" className="settings-form-error">{boardsError}</p>}
          <button type="button" className="button-ghost" disabled={preview} onClick={() => setSetup('edit')}>编辑凭据与同步频率</button>
        </div> : <div className="connector-boards-page">
          {selectedBoards.length > 1 && <div className="board-selector">{selectedBoards.map((board) => <button type="button" key={board.id} className={board.id === boardId ? 'active' : ''} onClick={() => setBoardId(board.id)}>{board.name}</button>)}</div>}
          {selectedBoards.length === 0 ? <div className="connector-empty"><CheckSquare size={30} /><h3>尚未选择看板</h3><p>先在连接设置中选择最多 10 个要同步的 Trello 看板。</p><button type="button" className="button-approve" onClick={() => setTab('settings')}>选择看板</button></div> : <TrelloBoard snapshot={snapshot} loading={snapshotLoading} />}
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
      <p>删除「{connector?.name}」后会移除本地看板缓存和受保护凭据。此操作不可撤销，但不会修改 Trello 数据。</p>
      <div className="connector-setup-actions"><button type="button" className="button-ghost" onClick={onClose}>取消</button><button type="button" className="button-approve danger" onClick={onConfirm}>删除</button></div>
    </Dialog.Content></Dialog.Portal>
  </Dialog.Root>;
}
