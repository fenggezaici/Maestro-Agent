import { useState } from 'react';
import type { PlanCard as Plan } from '../api/types';
import { useT } from '../i18n';
import { ArrowUpRight, Check, ChevronDown, FileCheck2, NotepadText, Pencil, X } from 'lucide-react';

const REVISION_FEEDBACK_LIMIT = 1800;

export const planLabels = {
  pending: '待审批', approved: '已批准', rejected: '已拒绝', invalidated: '已失效',
};

interface Props {
  plan: Plan;
  preview?: boolean;
  canDecide: boolean;
  pending: boolean;
  onReview: (id: number) => void;
  onImplement: (plan: Plan) => void;
  onRevise: (plan: Plan, feedback: string) => boolean | Promise<boolean>;
}

export default function PlanCard({ plan, canDecide, pending, preview = false, onReview, onImplement, onRevise }: Props) {
  const settled = plan.status !== 'pending';
  const [expanded, setExpanded] = useState(!settled);
  const [seenStatus, setSeenStatus] = useState(plan.status);
  const [revising, setRevising] = useState(false);
  const [feedback, setFeedback] = useState('');
  const [submittingRevision, setSubmittingRevision] = useState(false);
  const t = useT();
  const actionable = plan.status === 'pending';
  const disabled = !canDecide || pending;
  if (seenStatus !== plan.status) {
    const becameSettled = seenStatus === 'pending' && plan.status !== 'pending';
    setSeenStatus(plan.status);
    if (becameSettled) {
      setExpanded(false);
      setRevising(false);
      setFeedback('');
      setSubmittingRevision(false);
    }
  }
  const submitRevision = () => {
    const text = feedback.trim();
    if (!text) return;
    setSubmittingRevision(true);
    // 不立即清空本地草稿：revise 决策失败时保留反馈并解除提交态便于重试；
    // 成功决策会把卡片置为 invalidated，becameSettled 分支统一关闭并清理。
    void Promise.resolve(onRevise(plan, text))
      .then((accepted) => { if (!accepted) setSubmittingRevision(false); })
      .catch(() => setSubmittingRevision(false));
  };
  const previewStep = plan.draft.steps[0];
  return (
    <article aria-label={`计划审批 ${plan.id}`} className="approval-card" data-collapsed={!expanded}>
      <button type="button" className="approval-heading plan-summary-row" aria-expanded={expanded}
        aria-label={`${expanded ? '折叠' : '展开'}计划 ${plan.draft.title}`} onClick={() => setExpanded((value) => !value)}>
        <span className="approval-icon"><NotepadText size={17} strokeWidth={1.6} /></span>
        <div className="flex-1"><p className="eyebrow">{t.proposedPlan}</p><h3>{plan.draft.title}</h3></div>
        <span className={`plan-status plan-${plan.status}`}>{planLabels[plan.status]}</span>
        <ChevronDown size={14} className="plan-collapse-icon" />
      </button>
      {!expanded && <div className="plan-preview-card">
        <div className="plan-preview-body">
          <p className="plan-preview-summary">{plan.draft.summary}</p>
          {previewStep && <div className="plan-preview-step">
            <span className="step-number">01</span>
            <p>{previewStep}</p>
          </div>}
        </div>
        <div className="plan-preview-footer">
          <button type="button" className="plan-view-full" onClick={() => setExpanded(true)}>查看全文</button>
          <span className="plan-preview-meta">{plan.draft.steps.length} 步 · {plan.draft.diffs.length} 个文件</span>
        </div>
      </div>}
      {expanded && <>
        <p className="plan-summary">{plan.draft.summary}</p>
        <ol className="plan-steps">
          {plan.draft.steps.map((step, index) => <li key={index}>
            <span className="step-number">{String(index + 1).padStart(2, '0')}</span>
            <div><span className="step-label">Step {index + 1}</span><p>{step}</p></div>
          </li>)}
        </ol>
        <div className="approval-actions">
          <button type="button" className="text-button" onClick={() => onReview(plan.id)}><FileCheck2 size={14} />审查 Diff<ArrowUpRight size={12} /></button>
          <div className="flex-1" />
          {actionable && <>
            <button type="button" aria-label="修改计划" className="button-ghost" disabled={disabled}
              onClick={() => setRevising((value) => !value)}><Pencil size={14} />修改计划</button>
            <button type="button" aria-label="实施计划" className="button-approve" disabled={disabled}
              onClick={() => onImplement(plan)}><Check size={14} />实施计划</button>
          </>}
        </div>
        {actionable && revising && <div className="plan-revision-panel" aria-label={`修改计划面板 ${plan.id}`}>
          <label htmlFor={`plan-feedback-${plan.id}`}>告诉 Agent 需要怎样修改计划</label>
          <textarea id={`plan-feedback-${plan.id}`} value={feedback} rows={4} autoFocus maxLength={REVISION_FEEDBACK_LIMIT}
            placeholder="例如：把验证拆成单独步骤；不要修改鉴权模块；先补测试再重构…"
            onChange={(event) => setFeedback(event.target.value)} />
          <div className="plan-revision-actions">
            <span className="plan-revision-count">{feedback.length}/{REVISION_FEEDBACK_LIMIT}</span>
            <button type="button" className="button-ghost" onClick={() => { setRevising(false); setFeedback(''); setSubmittingRevision(false); }}><X size={13} />取消</button>
            <button type="button" className="button-approve" disabled={disabled || submittingRevision || !feedback.trim()} onClick={submitRevision}><Pencil size={13} />{submittingRevision ? '提交中…' : '提交修改'}</button>
          </div>
        </div>}
        <p className="approval-footnote">{preview ? '静态预览：按钮仅供展示，不执行或应用修改。' : '实施计划会批准计划并自动进入 Code 模式；提交修改会使原计划立即失效，并保持 Plan 模式发起修订。'}</p>
        {actionable && !canDecide && !preview && <p className="approval-footnote">等待本轮 Agent 完成后才能实施或修改计划。</p>}
        {plan.status === 'approved' && <p className="approval-footnote">计划已批准，实施过程会作为新的运行记录在对话中。</p>}
        {plan.status === 'invalidated' && <p className="approval-footnote">计划已失效：可能已被用户修订/替代，或来源运行取消、失败、中断；不可再审批。</p>}
      </>}
    </article>
  );
}
