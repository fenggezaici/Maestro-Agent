import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import MemorySettings from './MemorySettings';
import { defaultUiPreferences } from '../uiPreferences';

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));

const workspaceList = [
  { id: 'proj-aaaabbbbccccdddd', label: 'project-a', files: [
    { name: 'user-prefers-pnpm.md', entry: 'user-prefers-pnpm', memoryType: 'user', description: '包管理一律用 corepack pnpm', updatedAt: 1, sizeBytes: 100 },
    { name: 'verify-gate.md', entry: 'verify-gate', memoryType: 'project', description: '推送前门禁是 corepack pnpm verify', updatedAt: 1, sizeBytes: 80 },
  ] },
  { id: 'proj-eeeeffff00001111', label: 'project-b', files: [
    { name: 'rust-msvc.md', entry: 'rust-msvc', memoryType: 'project', description: 'Rust 编译必须在 MSVC 环境', updatedAt: 1, sizeBytes: 60 },
  ] },
];

const mockInvoke = () => {
  mocks.invoke.mockImplementation(async (command: string, args?: { workspace_id?: string; name?: string }) => {
    switch (command) {
      case 'list_project_memories': return structuredClone(workspaceList);
      case 'read_memory_file': return `---\nname: ${args?.name}\n---\n记忆正文`;
      default: throw new Error(`Unexpected command ${command}`);
    }
  });
};

beforeEach(() => { vi.clearAllMocks(); mockInvoke(); });

describe('MemorySettings', () => {
  it('toggles the extraction switch through preferences', async () => {
    const onPreferences = vi.fn();
    render(<MemorySettings preview={false} preferences={defaultUiPreferences} onPreferences={onPreferences} />);
    await screen.findByLabelText('后台记忆抽取');
    fireEvent.keyDown(screen.getByLabelText('后台记忆抽取'), { key: 'ArrowDown' });
    fireEvent.click(await screen.findByRole('option', { name: '关闭' }));
    expect(onPreferences).toHaveBeenCalledWith(expect.objectContaining({ memoryEnabled: false }));
  });

  it('lists workspace memory files, filters by search and previews a file read-only', async () => {
    render(<MemorySettings preview={false} preferences={defaultUiPreferences} onPreferences={vi.fn()} />);
    expect(await screen.findByText('user-prefers-pnpm')).toBeInTheDocument();
    expect(screen.getByText('verify-gate')).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText('搜索记忆'), { target: { value: '门禁' } });
    await waitFor(() => expect(screen.queryByText('user-prefers-pnpm')).not.toBeInTheDocument());
    expect(screen.getByText('verify-gate')).toBeInTheDocument();

    // 过滤后仅剩 verify-gate 可见——点击它打开行内只读预览。
    fireEvent.click(screen.getByText('verify-gate'));
    await waitFor(() => expect(screen.getByTestId('memory-file-content').textContent).toContain('记忆正文'));
    expect(mocks.invoke).toHaveBeenCalledWith('read_memory_file', expect.objectContaining({ workspace_id: 'proj-aaaabbbbccccdddd', name: 'verify-gate.md' }));
  });

  it('switches workspaces and never invokes IPC in preview mode', async () => {
    render(<MemorySettings preview={false} preferences={defaultUiPreferences} onPreferences={vi.fn()} />);
    await screen.findByText('user-prefers-pnpm');
    fireEvent.keyDown(screen.getByLabelText('工作区'), { key: 'ArrowDown' });
    fireEvent.click(await screen.findByRole('option', { name: 'project-b' }));
    expect(await screen.findByText('rust-msvc')).toBeInTheDocument();
    expect(screen.queryByText('user-prefers-pnpm')).not.toBeInTheDocument();
  });

  it('renders preview data without touching IPC', async () => {
    vi.clearAllMocks();
    render(<MemorySettings preview={true} preferences={defaultUiPreferences} onPreferences={vi.fn()} />);
    expect(await screen.findByText('verify-gate')).toBeInTheDocument();
    expect(mocks.invoke).not.toHaveBeenCalled();
  });
});
