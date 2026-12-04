import { fireEvent, render, screen } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import ChangeSummaryCard from './ChangeSummaryCard';
import type { RunChangeNarrative, RunChangeSummary, RunFileChange } from '../api/changes';

vi.mock('./MarkdownMessage', () => ({ default: ({ content }: { content: string }) => <div data-testid="md">{content}</div> }));

const summary: RunChangeSummary = { files: 1, additions: 3, deletions: 1, state: 'applied' };
const changes: RunFileChange[] = [{ path: 'src/a.ts', added: 3, removed: 1, before: 'old', after: 'new', createdAt: 0 }];
const narrative = (status: RunChangeNarrative['status'], text = ''): RunChangeNarrative => ({ runId: 1, status, text });
const props = {
  summary, changes, loading: false, error: null, running: false,
  onExpand: vi.fn(), onReview: vi.fn(), onOpen: vi.fn(), onRevert: vi.fn(),
};

function expanded(extra: Partial<typeof props> & { narrative?: RunChangeNarrative | null } = {}) {
  render(<ChangeSummaryCard {...props} {...extra} />);
  fireEvent.click(screen.getByRole('button', { expanded: false }));
}

it('done 说明在展开时渲染 markdown 文本', () => {
  expanded({ narrative: narrative('done', '**总览** 改了登录') });
  expect(screen.getByTestId('md').textContent).toContain('**总览** 改了登录');
});

it('pending 显示生成中占位', () => {
  expanded({ narrative: narrative('pending') });
  expect(screen.getByText('正在生成变更说明…')).toBeTruthy();
});

it('failed 与缺省不渲染说明块', () => {
  expanded({ narrative: narrative('failed', 'x') });
  expect(screen.queryByTestId('md')).toBeNull();
  expect(screen.queryByText('正在生成变更说明…')).toBeNull();
});

it('无 narrative 时文件行仍正常渲染', () => {
  expanded();
  expect(screen.getByText('a.ts')).toBeTruthy();
});
