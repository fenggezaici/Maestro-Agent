import type { PlanCard, PlanDraft } from '../api/types';

const PLAN_MARKDOWN_BUDGET = 5200;
const REVISION_FEEDBACK_BUDGET = 1800;
const TRUNCATED_MARK = '\n…（内容过长已截断）';

function byteLength(text: string) {
  return new TextEncoder().encode(text).length;
}

function truncateUtf8(text: string, budget: number) {
  if (byteLength(text) <= budget) return text;
  const suffixBudget = Math.max(0, budget - byteLength(TRUNCATED_MARK));
  let low = 0;
  let high = text.length;
  while (low < high) {
    const middle = Math.ceil((low + high) / 2);
    if (byteLength(text.slice(0, middle)) <= suffixBudget) low = middle;
    else high = middle - 1;
  }
  return `${text.slice(0, low)}${TRUNCATED_MARK}`;
}

/// Render the structured plan in the same auditable form the user approved.
export function planDraftToMarkdown(draft: PlanDraft) {
  const steps = draft.steps.map((step, index) => `${index + 1}. ${step}`).join('\n');
  const diffs = draft.diffs.length ? draft.diffs.map((diff) => [
    `### ${diff.path}`,
    '**修改前**',
    '```',
    diff.before,
    '```',
    '**修改后**',
    '```',
    diff.after,
    '```',
  ].join('\n')).join('\n\n') : '（未提供逐文件 Diff）';
  return [
    `# ${draft.title}`,
    '',
    draft.summary,
    '',
    '## 实施步骤',
    steps,
    '',
    '## 预期变更',
    diffs,
  ].join('\n');
}

/// The implementation run is a real user message: this keeps the automatic
/// handoff visible in history instead of hiding it in a system side-channel.
export function buildPlanImplementationPrompt(plan: Pick<PlanCard, 'draft'>) {
  return [
    '请实施以下已经批准的计划。现在已进入 Code 模式：请按计划直接修改文件、运行必要验证，并在完成后总结实际改动与验证结果。不要重新输出计划。',
    '',
    '【已批准的计划】',
    truncateUtf8(planDraftToMarkdown(plan.draft), PLAN_MARKDOWN_BUDGET),
  ].join('\n');
}

/// Revision stays in Plan mode: the model must produce a replacement plan
/// through `exit_plan_mode`, while the old pending card remains the fallback.
export function buildPlanRevisionPrompt(plan: Pick<PlanCard, 'draft'>, feedback: string) {
  return [
    '请根据用户反馈修订以下实施计划。当前仍处于 Plan 模式：不要修改文件；完成分析后必须再次调用 exit_plan_mode 提交修订后的计划，不要只输出文字说明。',
    '',
    '【原计划】',
    truncateUtf8(planDraftToMarkdown(plan.draft), PLAN_MARKDOWN_BUDGET),
    '',
    '【用户反馈】',
    truncateUtf8(feedback.trim(), REVISION_FEEDBACK_BUDGET),
  ].join('\n');
}
