import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import BranchSwitcher from './BranchSwitcher';
import type { SessionBranch } from '../api/types';

const main = { id: 1, sessionId: 7, name: 'main', parentBranchId: null, forkRunId: null, createdAt: 1, archived: false };
const child = { id: 2, sessionId: 7, name: '实验方案', parentBranchId: 1, forkRunId: 12, createdAt: 2, archived: false };
const grandchild = { id: 3, sessionId: 7, name: '子实验', parentBranchId: 2, forkRunId: 18, createdAt: 3, archived: false };

describe('BranchSwitcher', () => {
  it('stays invisible for a linear single-branch session', () => {
    render(<BranchSwitcher branches={[main]} activeBranchId={1} disabled={false} onSwitch={vi.fn()} />);
    expect(screen.queryByText('main')).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: '切换会话分支' })).not.toBeInTheDocument();
  });

  it('shows the branch tree with fork metadata and switches another branch', async () => {
    const onSwitch = vi.fn();
    render(<BranchSwitcher branches={[grandchild, child, main]} activeBranchId={2} disabled={false} onSwitch={onSwitch} />);
    fireEvent.click(screen.getByRole('button', { name: '切换会话分支' }));
    expect(await screen.findByRole('menu')).toBeInTheDocument();
    expect(screen.getByText('从 #12 分叉')).toBeInTheDocument();
    expect(screen.getByText('从 #18 分叉')).toBeInTheDocument();
    expect(screen.getByRole('menuitemradio', { name: /实验方案/ })).toHaveAttribute('aria-checked', 'true');
    fireEvent.click(screen.getByRole('menuitemradio', { name: /main/ }));
    expect(onSwitch).toHaveBeenCalledWith(1);
  });

  it('disables switching while a run is active', () => {
    render(<BranchSwitcher branches={[main, child]} activeBranchId={1} disabled onSwitch={vi.fn()} />);
    expect(screen.getByRole('button', { name: '切换会话分支' })).toBeDisabled();
  });
});
