import { describe, expect, it } from 'vitest';
import { buildPlanImplementationPrompt, buildPlanRevisionPrompt } from './planActions';

const draft = {
  title: '实施计划审批闭环',
  summary: '先接通计划提交，再实现审批后的自动实施。',
  steps: ['实现 exit_plan_mode', '实现实施/修改按钮', '补验证'],
  diffs: [{ path: 'src/a.ts', before: 'old', after: 'new' }],
};

describe('planActions', () => {
  it('implementation handoff is a compact visible user message', () => {
    const prompt = buildPlanImplementationPrompt({ draft });
    expect(prompt).toBe('实施计划：实施计划审批闭环');
    expect(prompt).not.toContain('【已批准的计划】');
    expect(prompt).not.toContain('实现 exit_plan_mode');
    expect(prompt).not.toContain('src/a.ts');
  });

  it('revision handoff keeps only the user feedback visible', () => {
    const prompt = buildPlanRevisionPrompt({ draft }, '把验证拆成单独步骤');
    expect(prompt).toBe('修改计划：把验证拆成单独步骤');
    expect(prompt).not.toContain('【原计划】');
    expect(prompt).not.toContain('exit_plan_mode');
    expect(prompt).not.toContain('实现实施/修改按钮');
  });

  it('visible prompts stay concise even for oversized drafts', () => {
    const huge = {
      ...draft,
      title: `超长标题${'长'.repeat(1000)}`,
      summary: '长'.repeat(10000),
      diffs: [{ path: 'src/huge.ts', before: '前'.repeat(10000), after: '后'.repeat(10000) }],
    };
    expect(new TextEncoder().encode(buildPlanImplementationPrompt({ draft: huge })).length).toBeLessThanOrEqual(8192);
    expect(buildPlanRevisionPrompt({ draft: huge }, '反馈')).toBe('修改计划：反馈');
  });
});
