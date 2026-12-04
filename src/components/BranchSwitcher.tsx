import { useMemo, useState, type CSSProperties } from 'react';
import * as Popover from '@radix-ui/react-popover';
import { Check, ChevronDown, GitBranch } from 'lucide-react';
import type { SessionBranch } from '../api/types';

interface BranchRow {
  branch: SessionBranch;
  depth: number;
}

function treeRows(branches: SessionBranch[]): BranchRow[] {
  const byParent = new Map<number | null, SessionBranch[]>();
  for (const branch of [...branches].sort((a, b) => a.id - b.id)) {
    const key = branch.parentBranchId ?? null;
    byParent.set(key, [...(byParent.get(key) ?? []), branch]);
  }
  const rows: BranchRow[] = [];
  const visit = (branch: SessionBranch, depth: number, seen: Set<number>) => {
    if (seen.has(branch.id)) return;
    seen.add(branch.id);
    rows.push({ branch, depth });
    for (const child of byParent.get(branch.id) ?? []) visit(child, depth + 1, seen);
  };
  const seen = new Set<number>();
  for (const root of byParent.get(null) ?? []) visit(root, 0, seen);
  for (const branch of [...branches].sort((a, b) => a.id - b.id)) {
    if (!seen.has(branch.id)) visit(branch, 0, seen);
  }
  return rows;
}

export default function BranchSwitcher({ branches, activeBranchId, disabled, canSwitch = true, onSwitch }: {
  branches: SessionBranch[];
  activeBranchId?: number | null;
  disabled?: boolean;
  canSwitch?: boolean;
  onSwitch: (branchId: number) => void;
}) {
  const [open, setOpen] = useState(false);
  const rows = useMemo(() => treeRows(branches), [branches]);
  const active = branches.find((branch) => branch.id === activeBranchId)
    ?? branches.find((branch) => branch.parentBranchId === null)
    ?? branches[0];
  if (!active) return null;
  if (branches.length <= 1) return null;
  return <Popover.Root open={open} onOpenChange={setOpen}>
    <Popover.Trigger asChild>
      <button type="button" className="branch-switcher-trigger" aria-label="切换会话分支" title="切换分支只改变对话上下文，不回滚工作区文件" disabled={disabled}>
        <GitBranch size={12} /><span>{active.name}</span><ChevronDown size={11} />
      </button>
    </Popover.Trigger>
    <Popover.Portal>
      <Popover.Content className="branch-switcher-menu" side="bottom" align="start" sideOffset={7} collisionPadding={12}>
        <div className="branch-switcher-title">会话分支</div>
        <div role="menu" aria-label="会话分支列表">
          {rows.map(({ branch, depth }) => {
            const checked = branch.id === active.id;
            return <button key={branch.id} type="button" role="menuitemradio" aria-checked={checked}
              className="branch-switcher-row" style={{ '--branch-depth': depth } as CSSProperties}
              disabled={!canSwitch}
              onClick={() => { if (!canSwitch) return; setOpen(false); if (!checked) onSwitch(branch.id); }}>
              <span className="branch-switcher-copy"><strong>{branch.name}</strong>{branch.forkRunId != null && <small>从 #{branch.forkRunId} 分叉</small>}{branch.summary && <small className="branch-switcher-summary">{branch.summary}</small>}</span>
              {checked && <Check size={13} aria-label="当前分支" />}
            </button>;
          })}
        </div>
        <p className="branch-switcher-note">切换只改变对话上下文，不回滚工作区文件。</p>
      </Popover.Content>
    </Popover.Portal>
  </Popover.Root>;
}
