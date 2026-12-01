import { useEffect, useMemo, useState } from 'react';
import { Database, RefreshCw, Search } from 'lucide-react';
import { memoryApi, type ProjectMemoryFile, type ProjectMemoryWorkspace } from '../api/memory';
import { Button, Choice } from './ui';
import type { UiPreferences } from '../uiPreferences';

const PREVIEW_WORKSPACES: ProjectMemoryWorkspace[] = [
  { id: 'demo-0000000000000000', label: 'demo-project', files: [
    { name: 'user-prefers-pnpm.md', entry: 'user-prefers-pnpm', memoryType: 'user', description: '包管理一律用 corepack pnpm', updatedAt: 0, sizeBytes: 0 },
    { name: 'verify-gate.md', entry: 'verify-gate', memoryType: 'project', description: '推送前门禁是 corepack pnpm verify 而非 pnpm ci', updatedAt: 0, sizeBytes: 0 },
  ] },
];

/// 设置页「记忆」分区：后台抽取开关 + 跨项目记忆查看器（只读）。
/// 写路径刻意不开放——增删改经对话或文件系统（对齐 ZCode 查看器语义）。
export default function MemorySettings({ preview, preferences, onPreferences }: {
  preview: boolean;
  preferences: UiPreferences;
  onPreferences: (value: UiPreferences) => void;
}) {
  const [workspaces, setWorkspaces] = useState<ProjectMemoryWorkspace[]>(preview ? PREVIEW_WORKSPACES : []);
  const [workspaceId, setWorkspaceId] = useState<string>('');
  const [query, setQuery] = useState('');
  const [selected, setSelected] = useState<string | null>(null);
  const [content, setContent] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = () => {
    if (preview) return;
    void memoryApi.listProjectMemories().then((list) => {
      setWorkspaces(list);
      setError(null);
      if (list.length && !list.some((workspace) => workspace.id === workspaceId)) setWorkspaceId(list[0].id);
    }).catch((reason) => setError(String(reason)));
  };

  useEffect(refresh, [preview]);

  const workspace = useMemo(
    () => workspaces.find((item) => item.id === workspaceId) ?? workspaces[0] ?? null,
    [workspaces, workspaceId],
  );
  useEffect(() => { if (workspace && workspace.id !== workspaceId) setWorkspaceId(workspace.id); }, [workspace, workspaceId]);

  const files = useMemo(() => {
    const list = workspace?.files ?? [];
    const needle = query.trim().toLowerCase();
    return needle ? list.filter((file) => `${file.name} ${file.description}`.toLowerCase().includes(needle)) : list;
  }, [workspace, query]);

  const open = (file: ProjectMemoryFile) => {
    if (!workspace) return;
    setSelected(file.name);
    if (preview) { setContent(`---\nname: ${file.name}\n---\n（预览模式不读取真实文件）`); return; }
    void memoryApi.readMemoryFile(workspace.id, file.name).then(setContent).catch((reason) => setError(String(reason)));
  };

  return <>
    <div className="preference-row">
      <div><strong>后台记忆抽取</strong><p>每轮成功对话后从转录中提取项目记忆；会额外消耗 token，对新会话生效</p></div>
      <Choice label="后台记忆抽取" value={preferences.memoryEnabled ? 'on' : 'off'} onChange={(value) => onPreferences({ ...preferences, memoryEnabled: value === 'on' })} options={[{ value: 'on', label: '开启' }, { value: 'off', label: '关闭' }]} />
    </div>
    {error && <p role="alert" className="settings-form-error">{error}</p>}
    <div className="memory-viewer">
      <div className="memory-toolbar">
        {workspaces.length > 0
          ? <Choice label="工作区" value={workspace?.id ?? ''} onChange={(value) => { setWorkspaceId(value); setSelected(null); setContent(null); }} options={workspaces.map((item) => ({ value: item.id, label: item.label }))} />
          : <span className="memory-empty-hint">暂无项目记忆</span>}
        <label className="shortcut-search memory-search"><Search size={13} /><input aria-label="搜索记忆" value={query} onChange={(event) => setQuery(event.target.value)} placeholder="搜索记忆…" /></label>
        <Button size="xs" variant="ghost" disabled={preview} aria-label="刷新记忆列表" onClick={refresh}><RefreshCw size={12} /></Button>
      </div>
      {files.length > 0 && <ul className="memory-file-list">
        {files.map((file) => <li key={file.name}>
          <button type="button" className="memory-file-item" aria-current={selected === file.name ? 'true' : undefined} onClick={() => open(file)}>
            <Database size={12} />
            <span className="memory-file-name">{file.entry}</span>
            {file.memoryType && <span className="memory-file-type">{file.memoryType}</span>}
          </button>
        </li>)}
      </ul>}
      {workspace && files.length === 0 && <p className="memory-empty-hint">{query ? '没有匹配的记忆' : '该工作区还没有记忆'}</p>}
      {content !== null && <pre className="memory-file-content" data-testid="memory-file-content">{content}</pre>}
    </div>
  </>;
}
