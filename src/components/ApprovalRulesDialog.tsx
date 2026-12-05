import { useEffect, useState } from 'react';
import { FileCode2, Loader2, Pencil, ShieldCheck, Trash2 } from 'lucide-react';
import { Dialog, DialogContent, DialogDescription, DialogTitle } from './ui/dialog';
import { kernelApi } from '../api/kernel';
import type { ApprovalRuleView, PermissionFileStatus, PermissionRuleView } from '../api/types';

const sameRule = (left: ApprovalRuleView, right: ApprovalRuleView) =>
  left.tool === right.tool && left.pattern === right.pattern && left.prefix === right.prefix;

const effectLabel = (effect: PermissionRuleView['effect']) =>
  effect === 'allow' ? '允许' : effect === 'ask' ? '询问' : '拒绝';

const TEMPLATE = `{
  "permissions": [
    { "action": "shell", "resource": "git status *", "effect": "allow" },
    { "action": "shell", "resource": "git push *", "effect": "deny" },
    { "action": "edit", "resource": "src/generated/*", "effect": "ask" },
    { "action": "webfetch", "resource": "https://docs.rs/*", "effect": "allow" }
  ]
}
`;

/// 统一权限管理面板：文件层静态规则（全局/项目，最高优先级）+ 本会话审批记忆。
/// 文件层规则在编辑前不落盘——后端 write_permission_file 会再次校验，坏 JSON 永不写入。
export default function ApprovalRulesDialog({ runId, open, onOpenChange }: {
  runId: number; open: boolean; onOpenChange: (open: boolean) => void;
}) {
  const [rules, setRules] = useState<ApprovalRuleView[]>([]);
  const [fileRules, setFileRules] = useState<PermissionRuleView[]>([]);
  const [fileStatus, setFileStatus] = useState<PermissionFileStatus[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<'global' | 'project' | null>(null);
  const [draft, setDraft] = useState('');
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    setLoading(true);
    setError(null);
    setEditing(null);
    Promise.all([
      kernelApi.listApprovalRules(runId),
      kernelApi.listPermissionRules(),
      kernelApi.permissionFileStatus(),
    ])
      .then(([session, files, status]) => {
        if (cancelled) return;
        setRules(session);
        setFileRules(files);
        setFileStatus(status);
      })
      .catch((reason: unknown) => { if (!cancelled) setError(reason instanceof Error ? reason.message : String(reason)); })
      .finally(() => { if (!cancelled) setLoading(false); });
    return () => { cancelled = true; };
  }, [open, runId]);

  const revoke = (rule: ApprovalRuleView) => {
    setError(null);
    kernelApi.revokeApprovalRule(runId, rule)
      .then(() => setRules((current) => current.filter((item) => !sameRule(item, rule))))
      .catch((reason: unknown) => setError(reason instanceof Error ? reason.message : String(reason)));
  };

  const startEdit = (scope: 'global' | 'project') => {
    setError(null);
    kernelApi.readPermissionFile(scope)
      .then((content) => {
        setDraft(content.trim() ? content : TEMPLATE);
        setEditing(scope);
      })
      .catch((reason: unknown) => setError(reason instanceof Error ? reason.message : String(reason)));
  };

  const saveEdit = () => {
    if (!editing) return;
    setSaving(true);
    setError(null);
    kernelApi.writePermissionFile(editing, draft)
      .then(() => kernelApi.listPermissionRules())
      .then((files) => {
        setFileRules(files);
        setEditing(null);
        return kernelApi.permissionFileStatus();
      })
      .then((status) => setFileStatus(status))
      .catch((reason: unknown) => setError(reason instanceof Error ? reason.message : String(reason)))
      .finally(() => setSaving(false));
  };

  return <Dialog open={open} onOpenChange={onOpenChange}>
    <DialogContent variant="form" className="confirm-dialog">
      <DialogTitle className="confirm-dialog-title"><ShieldCheck size={18} />权限规则</DialogTitle>
      <DialogDescription className="confirm-dialog-description">
        文件层规则（全局/项目）是最高优先级的静态策略：拒绝在所有模式生效，允许只免除审批且不能突破计划模式的物理剥离。会话记忆规则只在本次会话内免除审批。
      </DialogDescription>
      {loading ? <p><Loader2 size={13} className="spin" />正在读取规则…</p> : <>
        <section className="approval-rules-section">
          <h4 className="approval-rules-heading"><FileCode2 size={13} />文件层规则（静态策略）</h4>
          {fileStatus.map((file) => (
            <div className="approval-file-row" key={file.path}>
              <code>{file.path}</code>
              <em>
                {!file.exists ? '尚未创建' : file.skippedUntrusted ? '存在但未生效：工作区未信任' : `${file.ruleCount} 条规则`}
                {file.error ? ` · ${file.error}` : ''}
              </em>
            </div>
          ))}
          {fileRules.length === 0
            ? <p>还没有生效的文件层规则。可编辑全局或项目 permissions.json。</p>
            : <div className="approval-rules-list">
              {fileRules.map((rule, index) => <div className="approval-rule-row" key={`${rule.source}:${rule.action}:${rule.resource}:${index}`}>
                <div>
                  <strong>{rule.action}</strong>
                  <code>{rule.resource}</code>
                  <em>{effectLabel(rule.effect)} · {rule.source === 'global' ? '全局' : '项目'}{rule.source === 'project' ? '（后匹配优先）' : ''}</em>
                </div>
              </div>)}
            </div>}
          <div className="approval-rules-actions">
            <button type="button" className="button-ghost" onClick={() => startEdit('global')}><Pencil size={12} />编辑全局规则</button>
            <button type="button" className="button-ghost" onClick={() => startEdit('project')}><Pencil size={12} />编辑项目规则</button>
          </div>
          {editing && <div className="permission-editor">
            <textarea
              aria-label={`${editing === 'global' ? '全局' : '项目'}权限规则 JSON`}
              rows={12}
              value={draft}
              onChange={(event) => setDraft(event.target.value)}
              spellCheck={false}
            />
            <div className="approval-rules-actions">
              <button type="button" className="button-primary" disabled={saving} onClick={saveEdit}>
                {saving ? <Loader2 size={12} className="spin" /> : null}校验并保存{editing === 'global' ? '全局' : '项目'}规则
              </button>
              <button type="button" className="button-ghost" onClick={() => setEditing(null)}>取消</button>
            </div>
          </div>}
        </section>
        <section className="approval-rules-section">
          <h4 className="approval-rules-heading">本会话授权记忆</h4>
          {rules.length === 0 ? <p>当前会话还没有「始终允许」规则。</p>
            : <div className="approval-rules-list">
              {rules.map((rule) => <div className="approval-rule-row" key={`${rule.tool}:${rule.pattern}:${rule.prefix}`}>
                <div>
                  <strong>{rule.tool === '*' ? '本会话全部放行' : rule.tool}</strong>
                  <code>{rule.tool === '*' ? '所有需要审批的调用' : rule.prefix ? `${rule.pattern} *` : rule.pattern}</code>
                  <em>{rule.tool === '*'
                    ? '仅本会话、不持久化；计划模式下不生效'
                    : rule.prefix ? '前缀：同前缀的其他命令也会免审' : '精确匹配'}</em>
                </div>
                <button type="button" className="button-ghost" aria-label={`撤销规则 ${rule.tool} ${rule.pattern}`} onClick={() => revoke(rule)}>
                  <Trash2 size={12} />撤销
                </button>
              </div>)}
            </div>}
        </section>
      </>}
      {error && <p role="alert" className="settings-form-error">{error}</p>}
    </DialogContent>
  </Dialog>;
}
