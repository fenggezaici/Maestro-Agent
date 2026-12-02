//! Extension subsystem service: on-disk Skills plus stdio MCP servers.
use std::path::{Path, PathBuf};

use crate::{
    adapters::{mcp::McpManager, plugins::PluginStore, skills::SkillStore},
    domain::{AppResult, ToolSpec},
};

/// Owns both extension stores; paths are injected at app setup so tests stay hermetic.
pub struct ExtensionManager {
    pub skills: SkillStore,
    pub mcp: McpManager,
    /// 声明式插件清单（`.maestro/plugins/*.json`）—— 无独立插件运行时。
    pub plugins: PluginStore,
    maestro_dir: PathBuf,
}

impl ExtensionManager {
    /// `maestro_dir` is the global `~/.maestro` root (skills/, mcp.json).
    pub fn new(maestro_dir: PathBuf) -> AppResult<Self> {
        std::fs::create_dir_all(maestro_dir.join("skills"))
            .map_err(|_| "无法创建 ~/.maestro/skills 目录".to_string())?;
        // Slash-command templates live next to skills; an empty dir is fine.
        std::fs::create_dir_all(maestro_dir.join("commands"))
            .map_err(|_| "无法创建 ~/.maestro/commands 目录".to_string())?;
        let mcp = McpManager::default();
        mcp.set_config_path(maestro_dir.join("mcp.json"));
        Ok(Self {
            skills: SkillStore::default(),
            mcp,
            plugins: PluginStore::default(),
            maestro_dir,
        })
    }

    pub fn maestro_dir(&self) -> &Path {
        &self.maestro_dir
    }

    /// Tools offered to the model this turn: the built-in loader plus every
    /// running MCP server's tools namespaced `mcp__<server>__<tool>`.
    pub async fn tool_specs(&self) -> Vec<ToolSpec> {
        let mut tools = vec![ToolSpec {
            name: "load_skill".into(),
            description:
                "加载指定名称的技能(SKILL.md)完整指令内容。当任务匹配某个已安装技能时调用。".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "技能名称（kebab-case）" }
                },
                "required": ["name"]
            }),
        }];
        tools.extend(self.mcp.tool_specs().await);
        tools
    }
}
