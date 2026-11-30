import { Kanban, PlugZap, Settings2 } from 'lucide-react';

import type { ConnectorView } from '../api/connectors';

function statusLabel(connector: ConnectorView) {
  if (connector.syncing) return '同步中';
  if (!connector.enabled) return '已停用';
  if (connector.status === 'connected') return '已连接';
  if (connector.status === 'error') return '连接异常';
  return '未连接';
}

/// 应用启动器弹层内容：只列已连接应用 + 管理/连接入口，不做应用市场目录。
export default function AppsLauncher({ connectors, loading, onSelect, onManage, onConnect }: {
  connectors: ConnectorView[];
  loading?: boolean;
  onSelect: (id: number) => void;
  onManage: (id: number) => void;
  onConnect: () => void;
}) {
  return <div className="apps-launcher" aria-label="已连接应用">
    <div className="apps-launcher-heading">应用连接</div>
    {loading && connectors.length === 0 && <p className="apps-launcher-empty">正在读取连接…</p>}
    {!loading && connectors.length === 0 && <p className="apps-launcher-empty">尚未连接应用</p>}
    <div className="apps-launcher-list">
      {connectors.map((item) => <div className="apps-launcher-row" key={item.id}>
        <button type="button" className="apps-launcher-item" onClick={() => onSelect(item.id)}>
          <span className="connector-icon"><Kanban size={15} /></span>
          <span className="apps-launcher-main">
            <strong>{item.name}</strong>
            <em>{statusLabel(item)} · {item.resourceCount} 个看板</em>
          </span>
          <i className={`connector-state-dot ${item.enabled ? item.status : 'disabled'}`} />
        </button>
        <button type="button" className="icon-button apps-launcher-manage" aria-label={`管理 ${item.name}`} onClick={() => onManage(item.id)}><Settings2 size={13} /></button>
      </div>)}
    </div>
    <button type="button" className="apps-launcher-connect" onClick={onConnect}><PlugZap size={13} />连接应用</button>
  </div>;
}
