import type { RunStatus } from '../api/types';
import type { TimelineItem } from './conversation';

/// One display row projected from the raw ordered timeline. ZCode semantics:
/// process rows before the final answer live inside a collapsible work area;
/// only the trailing answer remains outside it after the turn finishes.
export type ExecutionDisplayItem =
  | { kind: 'work'; key: string; items: TimelineItem[]; running: boolean }
  | { kind: 'steering'; key: string; text: string }
  | { kind: 'content'; key: string; text: string };

/// Project the persisted/live timeline into render rows. `content` is not a
/// boundary anymore: while running it is progress output inside the active
/// work area; after completion only a trailing content part becomes the
/// visible final answer. Steering messages are user input and split segments.
export function projectExecutionTimeline(timeline: TimelineItem[] | undefined, status: RunStatus): ExecutionDisplayItem[] {
  if (!timeline?.length) return [];
  const rows: ExecutionDisplayItem[] = [];
  let work: TimelineItem[] = [];
  let workStart = -1;

  const flush = (lastSegment: boolean) => {
    if (!work.length) return;
    let items = work;
    let finalContent: Extract<TimelineItem, { kind: 'content' }> | null = null;
    if (lastSegment && status !== 'running' && items[items.length - 1]?.kind === 'content') {
      finalContent = items[items.length - 1] as Extract<TimelineItem, { kind: 'content' }>;
      items = items.slice(0, -1);
    }
    if (items.length) {
      rows.push({ kind: 'work', key: `w${workStart}`, items, running: status === 'running' && lastSegment });
    }
    if (finalContent) {
      rows.push({ kind: 'content', key: `c${workStart + items.length}`, text: finalContent.text });
    }
    work = [];
    workStart = -1;
  };

  timeline.forEach((item, index) => {
    if (item.kind === 'steering') {
      flush(false);
      rows.push({ kind: 'steering', key: `s${index}`, text: item.text });
      return;
    }
    if (!work.length) workStart = index;
    work.push(item);
  });
  flush(true);
  return rows;
}
