import { describe, expect, it } from 'vitest';
import { buildPlanImplementationPrompt, buildPlanRevisionPrompt, planDraftToMarkdown } from './planActions';

const draft = {
  title: '实施计划审批闭环',
  summary: '先接通计划提交，再实现审批后的自动实施。',
  steps: ['实现 exit_plan_mode', '实现实施/修改按钮', '补验证'],
  diffs: [{ path: 'src/a.ts', before: 'old', after: 'new' }],
};

describe('planActions', () => {
  it('renders title, steps and diffs as auditable markdown', () => {
    const markdown = planDraftToMarkdown(draft);
    expect(markdown).toContain('# 实施计划审批闭环');
    expect(markdown).toContain('1. 实现 exit_plan_mode');
    expect(markdown).toContain('### src/a.ts');
  });

  it('implementation prompt asks for execution rather than another plan', () => {
    const prompt = buildPlanImplementationPrompt({ draft });
    expect(prompt).toContain('现在已进入 Code 模式');
    expect(prompt).toContain('不要重新输出计划');
    expect(prompt).toContain('【已批准的计划】');
  });

  it('revision prompt keeps Plan mode and requires exit_plan_mode', () => {
    const prompt = buildPlanRevisionPrompt({ draft }, '把验证拆成单独步骤');
    expect(prompt).toContain('当前仍处于 Plan 模式');
    expect(prompt).toContain('exit_plan_mode');
    expect(prompt).toContain('把验证拆成单独步骤');
  });

  it('keeps generated prompts below the 8192-byte user-message boundary', () => {
    const huge = {
      ...draft,
      summary: '长'.repeat(10000),
      diffs: [{ path: 'src/huge.ts', before: '前'.repeat(10000), after: '后'.repeat(10000) }],
    };
    for (const prompt of [
      buildPlanImplementationPrompt({ draft: huge }),
      buildPlanRevisionPrompt({ draft: huge }, '反馈'.repeat(5000)),
    ]) {
      expect(new TextEncoder().encode(prompt).length).toBeLessThanOrEqual(8192);
      expect(prompt).toContain('内容过长已截断');
    }
  });
});
