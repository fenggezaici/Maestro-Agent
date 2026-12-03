import { describe, expect, it } from 'vitest';
import type { TimelineItem } from './conversation';
import { projectExecutionTimeline } from './executionTimeline';

const reasoning = (text: string): TimelineItem => ({ kind: 'reasoning', segment: { text, startedAt: 0, endedAt: 1000 } });
const tool = (index: number): TimelineItem => ({ kind: 'tool', index });
const content = (text: string): TimelineItem => ({ kind: 'content', text });
const steering = (text: string): TimelineItem => ({ kind: 'steering', text });

describe('projectExecutionTimeline', () => {
  it('folds process rows and extracts only the trailing final answer after completion', () => {
    const rows = projectExecutionTimeline([
      reasoning('先分析'), tool(0), content('中间说明'), tool(1), content('最终回复'),
    ], 'completed');

    expect(rows).toHaveLength(2);
    expect(rows[0]).toMatchObject({ kind: 'work', running: false });
    expect(rows[0].kind === 'work' && rows[0].items.map((item) => item.kind)).toEqual(['reasoning', 'tool', 'content', 'tool']);
    expect(rows[1]).toMatchObject({ kind: 'content', text: '最终回复' });
  });

  it('keeps streaming content inside the active work area while running', () => {
    const rows = projectExecutionTimeline([reasoning('思考'), content('正在输出')], 'running');
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ kind: 'work', running: true });
    expect(rows[0].kind === 'work' && rows[0].items.map((item) => item.kind)).toEqual(['reasoning', 'content']);
  });

  it('does not promote content from an earlier steering segment to the final answer', () => {
    const rows = projectExecutionTimeline([
      content('前段说明'), steering('继续'), tool(0), content('最终回复'),
    ], 'completed');

    expect(rows.map((row) => row.kind)).toEqual(['work', 'steering', 'work', 'content']);
    expect(rows[0].kind === 'work' && rows[0].items[0]).toMatchObject({ kind: 'content', text: '前段说明' });
    expect(rows[1]).toMatchObject({ kind: 'steering', text: '继续' });
    expect(rows[3]).toMatchObject({ kind: 'content', text: '最终回复' });
  });

  it('keeps all work folded when a terminal run never produced a trailing answer', () => {
    const rows = projectExecutionTimeline([reasoning('思考'), tool(0), content('中间说明'), tool(1)], 'failed');
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ kind: 'work', running: false });
    expect(rows[0].kind === 'work' && rows[0].items.map((item) => item.kind)).toEqual(['reasoning', 'tool', 'content', 'tool']);
  });

  it('returns no work row for a pure final answer without process rows', () => {
    expect(projectExecutionTimeline([content('直接回答')], 'completed')).toEqual([
      expect.objectContaining({ kind: 'content', text: '直接回答' }),
    ]);
  });
});
