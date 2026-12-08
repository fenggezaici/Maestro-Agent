import { useEffect, useState } from 'react';
import { Bot } from 'lucide-react';
import { agentDefaultsApi, listAgentsApi, saveAgentApi, saveAgentDefaultsApi, type AgentDefaults, type AgentDefinition, type AgentSource } from '../api/agents';
import { workspaceApi } from '../api/workspace';

const READ_ONLY_TOOLS = ['read_file', 'list_dir', 'grep_files', 'glob_files', 'repo_map', 'load_skill'];
const WRITE_TOOLS = ['write_file', 'apply_patch'];
const EXEC_TOOLS = ['run_command'];
const SOURCE_LABEL: Record<AgentSource, string> = { builtin: '内置', global: '全局', project: '项目' };
const SOURCE_ORDER: AgentSource[] = ['builtin', 'global', 'project'];

const BUILTIN: AgentDefinition[] = [
  { name: 'explore', description: '只读代码调研：并行查找文件、证据路径与风险', category: '研究', mode: 'subagent', prompt: '', tools: ['read_file', 'list_dir', 'load_skill', 'grep_files', 'glob_files', 'repo_map', 'run_command'], commandMode: 'readonly', steps: null, hidden: false, color: '#8B5CF6', source: 'builtin' },
  { name: 'general', description: '只读分析总结：整理多来源信息并给出结论', category: '研究', mode: 'subagent', prompt: '', tools: ['read_file', 'list_dir', 'load_skill', 'grep_files', 'glob_files', 'repo_map', 'run_command'], commandMode: 'readonly', steps: null, hidden: false, color: '#22D3EE', source: 'builtin' },
  { name: 'coder', description: '编码实现：按任务最小修改、读写代码并自行验证', category: '交付', mode: 'subagent', prompt: '', tools: ['read_file', 'list_dir', 'grep_files', 'glob_files', 'repo_map', 'write_file', 'apply_patch', 'run_command'], commandMode: 'parent', steps: null, hidden: false, color: '#34D399', source: 'builtin' },
  { name: 'reviewer', description: '只读代码审查：检查正确性、回归风险与测试缺口', category: '交付', mode: 'subagent', prompt: '', tools: ['read_file', 'list_dir', 'grep_files', 'glob_files', 'repo_map', 'run_command'], commandMode: 'readonly', steps: null, hidden: false, color: '#F59E0B', source: 'builtin' },
  { name: 'tester', description: '测试验收：识别并执行项目验证命令，如实报告结果', category: '交付', mode: 'subagent', prompt: '', tools: ['read_file', 'list_dir', 'grep_files', 'glob_files', 'run_command'], commandMode: 'parent', steps: null, hidden: false, color: '#F97316', source: 'builtin' },
];

type Draft = { agent: AgentDefinition; scope: 'global' | 'project'; isNew: boolean };

/// 扩展面板「编辑 / 新建」的深链目标：name 为 null 表示新建草稿。
export interface AgentFocus {
  name: string | null;
  tick: number;
}

const newDraft = (): Draft => ({
  agent: { name: '', description: '', category: '研究', mode: 'subagent', prompt: '', tools: ['read_file', 'list_dir', 'load_skill'], commandMode: 'readonly', steps: null, toolBudget: null, hidden: false, color: '#8B5CF6', source: 'global' },
  scope: 'global',
  isNew: true,
});

const EMPTY_DEFAULTS: AgentDefaults = { model: null, steps: null, toolBudget: null, maxParallel: null, maxTotal: null };

export default function AgentsSettings({ preview, focus }: { preview: boolean; focus?: AgentFocus | null }) {
  const [agents, setAgents] = useState<AgentDefinition[]>(preview ? BUILTIN : []);
  const [draft, setDraft] = useState<Draft | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [hasWorkspace, setHasWorkspace] = useState(false);
  const [defaults, setDefaults] = useState<AgentDefaults>(EMPTY_DEFAULTS);
  const [defaultsNote, setDefaultsNote] = useState<string | null>(null);

  useEffect(() => {
    if (preview) return;
    void listAgentsApi('all').then((list) => { setAgents(list); setError(null); }).catch((reason) => setError(String(reason)));
    void agentDefaultsApi().then(setDefaults).catch((reason) => setError(String(reason)));
    void workspaceApi.info().then((info) => setHasWorkspace(Boolean(info.path))).catch(() => setHasWorkspace(false));
  }, [preview]);

  const patchDefaults = (value: Partial<AgentDefaults>) => { setDefaults((current) => ({ ...current, ...value })); setDefaultsNote(null); };
  const numberOrNull = (raw: string, min = 1, max = 128) => {
    if (raw.trim() === '') return null;
    const value = Number(raw);
    return Number.isFinite(value) ? Math.min(max, Math.max(min, Math.trunc(value))) : null;
  };
  const saveDefaults = () => {
    if (preview) { setDefaultsNote('预览模式不会写入'); return; }
    void saveAgentDefaultsApi(defaults).then(() => setDefaultsNote('已保存全局默认')).catch((reason) => setError(String(reason)));
  };

  const refresh = () => listAgentsApi('all').then((list) => { setAgents(list); setError(null); }).catch((reason) => setError(String(reason)));

  // 深链：扩展面板点「编辑 / 新建」直达此处；列表可能尚未加载完，依赖 agents 再解析。
  useEffect(() => {
    if (!focus) return;
    if (focus.name === null) { setDraft(newDraft()); return; }
    const target = agents.find((agent) => agent.name === focus.name);
    if (target) setDraft({ agent: target, scope: target.source === 'project' ? 'project' : 'global', isNew: false });
  }, [focus, agents]);

  const select = (name: string) => {
    if (!name) { setDraft(null); return; }
    const target = agents.find((agent) => agent.name === name);
    if (target) setDraft({ agent: target, scope: target.source === 'project' ? 'project' : 'global', isNew: false });
  };

  const patch = (value: Partial<AgentDefinition>) => setDraft((current) => current ? { ...current, agent: { ...current.agent, ...value } } : current);
  const toggleTool = (tool: string) => setDraft((current) => current ? {
    ...current,
    agent: { ...current.agent, tools: current.agent.tools.includes(tool) ? current.agent.tools.filter((item) => item !== tool) : [...current.agent.tools, tool] },
  } : current);

  const save = () => {
    if (!draft || !draft.agent.name.trim()) return;
    if (preview) {
      const saved = { ...draft.agent, source: draft.scope };
      setAgents((current) => [...current.filter((agent) => agent.name !== saved.name), saved]);
      setDraft(null);
      return;
    }
    void saveAgentApi(draft.agent, draft.scope).then(refresh).then(() => setDraft(null)).catch((reason) => setError(String(reason)));
  };

  const note = !draft || draft.isNew ? null
    : draft.agent.source === 'builtin' ? '保存会写入全局覆盖文件，内置定义本身不变；删除覆盖后恢复内置。'
    : `保存到${SOURCE_LABEL[draft.agent.source ?? 'global']}作用域，名称不可修改。`;

  return <div className="agents-settings">
    <p className="agent-editor-note">管理安装、搜索与批量导入在「扩展 → 子智能体」中进行；此处负责全局默认与单个子智能体的配置。</p>
    <h4 className="agents-section-title">全局默认</h4>
    <div className="agent-editor">
      <label>默认模型（留空跟随会话）<input value={defaults.model ?? ''} onChange={(event) => patchDefaults({ model: event.target.value.trim() || null })} placeholder="跟随会话模型" /></label>
      <p className="agent-editor-note agent-editor-wide">子智能体跑到模型自然收尾，上下文自动压缩；无轮次/预算硬上限（ZCode 同款）。模型流静默超时（默认 300 秒）判卡死诚实失败。模型留空跟随会话模型。</p>
      <div className="agent-editor-actions">{defaultsNote && <span className="agent-editor-note">{defaultsNote}</span>}<button type="button" className="button-approve" onClick={saveDefaults}>保存全局默认</button></div>
    </div>
    <h4 className="agents-section-title">单个子智能体</h4>
    <label className="agents-picker">配置对象
      <select aria-label="选择要配置的子智能体" value={draft && !draft.isNew ? draft.agent.name : ''} onChange={(event) => select(event.target.value)}>
        <option value="">选择要配置的子智能体…</option>
        {SOURCE_ORDER.map((source) => {
          const group = agents.filter((agent) => (agent.source ?? 'global') === source);
          return group.length > 0 ? <optgroup key={source} label={SOURCE_LABEL[source]}>{group.map((agent) => <option key={agent.name} value={agent.name}>{agent.name}{agent.hidden ? '（已禁用）' : ''}</option>)}</optgroup> : null;
        })}
      </select>
    </label>
    {error && <p role="alert" className="settings-form-error">{error}</p>}
    {draft && <div className="agent-editor">
      <label>名称<input value={draft.agent.name} disabled={!draft.isNew} onChange={(event) => patch({ name: event.target.value })} placeholder="reviewer" /></label>
      <label>描述<input value={draft.agent.description} onChange={(event) => patch({ description: event.target.value })} /></label>
      <label>分类<input value={draft.agent.category ?? ''} onChange={(event) => patch({ category: event.target.value })} /></label>
      <label>模型（留空继承全局默认/会话）<input value={draft.agent.model ?? ''} onChange={(event) => patch({ model: event.target.value || null })} /></label>
      <label>作用域<select value={draft.scope} disabled={!draft.isNew} onChange={(event) => setDraft({ ...draft, scope: event.target.value as Draft['scope'] })}><option value="global">全局 ~/.maestro/agents</option><option value="project" disabled={!hasWorkspace}>项目 &lt;workspace&gt;/.maestro/agents</option></select></label>
      <label className="agent-editor-wide agent-disabled-toggle"><input type="checkbox" checked={draft.agent.hidden} onChange={(event) => patch({ hidden: event.target.checked })} />禁用（hidden：从派发枚举与沙盘物料中隐藏，定义保留）</label>
      <div className="agent-editor-wide agent-tools"><span>只读工具</span>{READ_ONLY_TOOLS.map((tool) => <label key={tool}><input type="checkbox" checked={draft.agent.tools.includes(tool)} onChange={() => toggleTool(tool)} />{tool}</label>)}<small>全不勾选时使用旧的只读研究工具面</small></div>
      <div className="agent-editor-wide agent-tools"><span>写入工具</span>{WRITE_TOOLS.map((tool) => <label key={tool}><input type="checkbox" checked={draft.agent.tools.includes(tool)} onChange={() => toggleTool(tool)} />{tool}</label>)}<small>显式勾选 write_file 或 apply_patch 后才继承父会话写权限；Plan 仍物理剥离</small></div>
      <div className="agent-editor-wide agent-tools"><span>执行工具</span>{EXEC_TOOLS.map((tool) => <label key={tool}><input type="checkbox" checked={draft.agent.tools.includes(tool)} onChange={() => toggleTool(tool)} />{tool}</label>)}<small>命令本身可能产生构建产物或执行项目代码；后台命令未开放</small></div>
      <label className="agent-editor-wide">命令执行能力
        <select value={draft.agent.commandMode ?? 'readonly'} disabled={!draft.agent.tools.includes('run_command')} onChange={(event) => patch({ commandMode: event.target.value as AgentDefinition['commandMode'] })}>
          <option value="readonly">只读命令（即使父会话是 Code/Auto）</option>
          <option value="parent">继承父会话命令执行模式</option>
        </select>
      </label>
      <p className="agent-editor-note agent-editor-wide">「继承父会话」只影响 run_command 的模式，不会暴露写文件工具；勾选 write_file/apply_patch 的编码角色本身就会继承父会话写/执行能力。Plan 父会话永不升格。</p>
      <label className="agent-editor-wide">Prompt<textarea rows={5} value={draft.agent.prompt} onChange={(event) => patch({ prompt: event.target.value })} /></label>
      {note && <p className="agent-editor-note agent-editor-wide">{note}</p>}
      <div className="agent-editor-actions"><button type="button" className="button-ghost" onClick={() => setDraft(null)}>取消</button><button type="button" className="button-approve" onClick={save}>保存</button></div>
    </div>}
    {!draft && <div className="agents-empty"><Bot size={26} /><strong>选择要配置的子智能体</strong><p>从上方下拉选择要配置的子智能体；新建与批量导入在「扩展 → 子智能体」中进行。</p></div>}
  </div>;
}
