use serde::{Deserialize, Serialize};

/// Where a definition came from. Resolution precedence is
/// builtin < global < project; the same name in a higher source wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSource {
    Builtin,
    Global,
    Project,
}

fn default_source() -> AgentSource {
    AgentSource::Builtin
}

/// 子智能体命令执行面。`readonly` 只允许 Plan 式只读命令；`parent` 在
/// 显式声明 run_command 时继承父会话模式，但不会因此暴露写文件工具。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentCommandMode {
    #[default]
    #[serde(rename = "readonly")]
    Readonly,
    #[serde(rename = "parent")]
    Parent,
}

impl SubagentCommandMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Readonly => "readonly",
            Self::Parent => "parent",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "readonly" => Some(Self::Readonly),
            "parent" => Some(Self::Parent),
            _ => None,
        }
    }
}

/// 批量操作的目标项（scope+name）；set_hidden 时以 effective() 的
/// def.source 定位实际文件，scope 仅作前端卡片身份标识。
#[derive(Debug, Clone, Deserialize)]
pub struct AgentItemRef {
    pub scope: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub command_mode: SubagentCommandMode,
    #[serde(default)]
    pub steps: Option<u32>,
    /// Tool-call budget per subagent run; `None`（且全局默认也为空）= 无硬顶，
    /// 子循环跑到模型自然收尾——显式设置只是安全阀。
    #[serde(default)]
    pub tool_budget: Option<u32>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default = "default_source")]
    pub source: AgentSource,
}

fn default_mode() -> String {
    "subagent".into()
}

/// Upper bound applied to a configured budget to catch absurd values.
pub const MAX_SUBAGENT_TOOL_BUDGET: u32 = 1000;

/// Global defaults for every subagent field; a `None` field on an
/// `AgentDefinition` falls back here before the built-in constant. Stored at
/// `~/.maestro/agents.json` — the settings UI edits it so imported agent packs
/// need no per-agent tuning.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SubagentDefaults {
    /// Falls back to the session model when unset.
    pub model: Option<String>,
    pub steps: Option<u32>,
    pub tool_budget: Option<u32>,
    /// Per-round parallel spawns (clamped 1-4 at resolution).
    pub max_parallel: Option<u32>,
    /// Total spawn allowance per run (clamped 1-16 at resolution).
    pub max_total: Option<u32>,
}

impl AgentDefinition {
    pub fn builtin(name: &str) -> Option<Self> {
        match name {
            "explore" => Some(Self {
                name: "explore".into(),
                description: "只读代码调研：并行查找文件、证据路径与风险".into(),
                category: Some("研究".into()), mode: "subagent".into(), model: None,
                prompt: "你是只读代码调研子智能体。工作流程：第一轮优先用 repo_map 获取仓库符号全貌（陌生代码库），按需用 glob_files/grep_files 精确定位，然后每轮批量并行 read_file 多个关键文件；不写文件、不执行命令；输出结论、证据路径和风险。".into(),
                tools: vec![
                    "read_file".into(),
                    "list_dir".into(),
                    "grep_files".into(),
                    "glob_files".into(),
                    "repo_map".into(),
                    "run_command".into(),
                    "load_skill".into(),
                ],
                command_mode: SubagentCommandMode::Readonly,
                steps: None, tool_budget: None, hidden: false, color: Some("#8B5CF6".into()), source: AgentSource::Builtin,
            }),
            "general" => Some(Self {
                name: "general".into(),
                description: "只读分析总结：整理多来源信息并给出结论".into(),
                category: Some("研究".into()), mode: "subagent".into(), model: None,
                prompt: "你是只读分析子智能体。工作流程：每轮批量并行读取多个关键文件，避免逐文件顺序读取；不写文件、不执行命令；输出结论、证据路径和风险。".into(),
                tools: vec![
                    "read_file".into(),
                    "list_dir".into(),
                    "grep_files".into(),
                    "glob_files".into(),
                    "repo_map".into(),
                    "run_command".into(),
                    "load_skill".into(),
                ],
                command_mode: SubagentCommandMode::Readonly,
                steps: None, tool_budget: None, hidden: false, color: Some("#22D3EE".into()), source: AgentSource::Builtin,
            }),
            "coder" => Some(Self {
                name: "coder".into(),
                description: "编码实现：按任务最小修改、读写代码并自行验证".into(),
                category: Some("交付".into()), mode: "subagent".into(), model: None,
                prompt: "你是编码实现子智能体。职责：理解派发任务后做最小必要修改；修改前必须读取相关文件；遵守项目现有风格；完成后尽量运行与改动相符的验证命令；最终汇报修改文件、关键实现、验证结果与未完成风险。不要越出派发范围做无关重构。".into(),
                tools: vec![
                    "read_file".into(),
                    "list_dir".into(),
                    "grep_files".into(),
                    "glob_files".into(),
                    "repo_map".into(),
                    "write_file".into(),
                    "apply_patch".into(),
                    "run_command".into(),
                ],
                command_mode: SubagentCommandMode::Parent,
                steps: None, tool_budget: None, hidden: false, color: Some("#34D399".into()), source: AgentSource::Builtin,
            }),
            "reviewer" => Some(Self {
                name: "reviewer".into(),
                description: "只读代码审查：检查正确性、回归风险与测试缺口".into(),
                category: Some("交付".into()), mode: "subagent".into(), model: None,
                prompt: "你是只读代码审查子智能体。职责：基于任务目标和当前工作区改动审查正确性、边界条件、回归风险、越权改动与测试缺口；可以读取文件和只读 git/status/diff 信息；不得修改文件。输出按严重度排序的问题清单；无阻断问题时明确说明。".into(),
                tools: vec![
                    "read_file".into(),
                    "list_dir".into(),
                    "grep_files".into(),
                    "glob_files".into(),
                    "repo_map".into(),
                    "run_command".into(),
                ],
                command_mode: SubagentCommandMode::Readonly,
                steps: None, tool_budget: None, hidden: false, color: Some("#F59E0B".into()), source: AgentSource::Builtin,
            }),
            "tester" => Some(Self {
                name: "tester".into(),
                description: "测试验收：识别并执行项目验证命令，如实报告结果".into(),
                category: Some("交付".into()), mode: "subagent".into(), model: None,
                prompt: "你是测试验收子智能体。职责：先查看项目配置识别合适的测试/构建/静态检查命令，再执行最有针对性的验证；如实区分未执行、执行失败与执行通过；不得修改源码来让测试通过。最终报告执行过的命令、退出结果、失败摘要和验收结论。".into(),
                tools: vec![
                    "read_file".into(),
                    "list_dir".into(),
                    "grep_files".into(),
                    "glob_files".into(),
                    "run_command".into(),
                ],
                command_mode: SubagentCommandMode::Parent,
                steps: None, tool_budget: None, hidden: false, color: Some("#F97316".into()), source: AgentSource::Builtin,
            }),
            _ => None,
        }
    }
}
