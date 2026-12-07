import type { PlanCard } from '../api/types';

/// User-visible implementation trigger. The approved plan body travels in the
/// typed backend handoff instead of masquerading as a user-written wall of text.
export function buildPlanImplementationPrompt(plan: Pick<PlanCard, 'draft'>) {
  return `实施计划：${plan.draft.title.trim()}`;
}

/// User-visible revision trigger. `feedback` is the only user-authored content;
/// the source plan and mode instructions are reconstructed backend-side from planId.
export function buildPlanRevisionPrompt(_plan: Pick<PlanCard, 'draft'>, feedback: string) {
  return `修改计划：${feedback.trim()}`;
}
