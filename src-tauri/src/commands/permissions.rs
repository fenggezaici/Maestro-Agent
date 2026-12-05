use std::sync::Arc;

use tauri::{State, WebviewWindow};

use crate::{
    adapters::fs::workspace::WorkspaceService,
    commands::require_main,
    domain::AppResult,
    services::{kernel::Kernel, permissions::PermissionFileStatus},
};

/// 合并生效中的文件层权限规则（全局 + 已信任项目），带来源标注——只读视图，
/// 编辑走 `read/write_permission_file`。审批记忆（always-allow）不在此列，
/// 它由 `list_approval_rules` 按会话展示。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRuleView {
    pub action: String,
    pub resource: String,
    pub effect: String,
    /// `global` 或 `project`——项目层后匹配优先。
    pub source: String,
}

#[tauri::command]
pub async fn list_permission_rules(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    workspace: State<'_, WorkspaceService>,
) -> AppResult<Vec<PermissionRuleView>> {
    require_main(&window)?;
    let root = workspace.current_root();
    let trusted = kernel.router_trusted_root(root.as_deref()).await;
    let permissions = kernel.permissions();
    let mut out = Vec::new();
    let global = permissions.rules_for(None);
    let global_len = global.len();
    for (index, rule) in permissions.rules_for(trusted.as_deref()).into_iter().enumerate() {
        out.push(PermissionRuleView {
            action: rule.action,
            resource: rule.resource,
            effect: match rule.effect {
                crate::domain::PermissionEffect::Allow => "allow",
                crate::domain::PermissionEffect::Ask => "ask",
                crate::domain::PermissionEffect::Deny => "deny",
            }
            .into(),
            source: if index < global_len { "global" } else { "project" }.into(),
        });
    }
    Ok(out)
}

#[tauri::command]
pub async fn permission_file_status(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    workspace: State<'_, WorkspaceService>,
) -> AppResult<Vec<PermissionFileStatus>> {
    require_main(&window)?;
    let root = workspace.current_root();
    let trusted = kernel.router_trusted_root(root.as_deref()).await;
    Ok(kernel
        .permissions()
        .file_status(root.as_deref(), trusted.is_some()))
}

/// 读取权限文件原文（不存在返回空串）。`scope` 为 `global` 或 `project`；
/// project 需要已打开工作区。读取不受信任门限制——用户查看自己磁盘的文件
/// 不构成风险，信任门只管“是否生效”。
#[tauri::command]
pub async fn read_permission_file(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    workspace: State<'_, WorkspaceService>,
    scope: String,
) -> AppResult<String> {
    require_main(&window)?;
    let path = permission_file_path(&kernel, &workspace, &scope)?;
    Ok(std::fs::read_to_string(&path).unwrap_or_default())
}

/// 校验并写入权限文件。内容必须能解析为合法 PermissionFile——坏文件绝不落盘
/// （落盘坏文件会让用户误以为规则在生效）。写入是用户显式行为，不受信任门
/// 限制；生效与否仍按信任门控制。
#[tauri::command]
pub async fn write_permission_file(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    workspace: State<'_, WorkspaceService>,
    scope: String,
    content: String,
) -> AppResult<()> {
    require_main(&window)?;
    if content.trim().is_empty() {
        return Err("权限文件内容为空".into());
    }
    serde_json::from_str::<crate::domain::PermissionFile>(&content)
        .map_err(|reason| format!("权限文件校验失败，未写入：{reason}"))?;
    let path = permission_file_path(&kernel, &workspace, &scope)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|reason| format!("创建目录失败：{reason}"))?;
    }
    std::fs::write(&path, content).map_err(|reason| format!("写入权限文件失败：{reason}"))?;
    Ok(())
}

fn permission_file_path(
    kernel: &Kernel,
    workspace: &WorkspaceService,
    scope: &str,
) -> AppResult<std::path::PathBuf> {
    match scope {
        "global" => Ok(kernel.permissions().global_path().to_path_buf()),
        "project" => {
            let root = workspace
                .current_root()
                .ok_or_else(|| "尚未打开工作区，无法定位项目权限文件".to_string())?;
            Ok(crate::services::permissions::Permissions::project_path(&root))
        }
        other => Err(format!("未知权限文件范围：{other}")),
    }
}
