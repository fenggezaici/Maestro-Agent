//! Hook 生命周期配置的 IPC：文件状态/规则读写、合成输入试跑、触发审计回放。
//! 薄透传层——装载/求值语义都在 services/hooks.rs。

use std::sync::Arc;

use tauri::{State, WebviewWindow};

use crate::{
    adapters::fs::workspace::WorkspaceService,
    commands::require_main,
    domain::AppResult,
    services::{
        hooks::{test_run_hook, HookRunReport, HooksFile, HooksFileStatus},
        kernel::Kernel,
    },
};

/// 编辑器投影：一个作用域的文件状态 + 全量规则文本。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HooksScopeView {
    pub status: HooksFileStatus,
    /// 格式化后的规则 JSON（编辑器初值；解析失败时为空串，错误在 status 里）。
    pub content: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HooksConfigView {
    pub global: HooksScopeView,
    /// 无活动工作区时为 None。
    pub project: Option<HooksScopeView>,
    pub project_trusted: bool,
}

fn read_content(file: &HooksFile, raw_exists: bool, path: &std::path::Path) -> String {
    if raw_exists {
        std::fs::read_to_string(path).unwrap_or_default()
    } else {
        serde_json::to_string_pretty(file).unwrap_or_default()
    }
}

#[tauri::command]
pub async fn list_hooks(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    workspace: State<'_, WorkspaceService>,
) -> AppResult<HooksConfigView> {
    require_main(&window)?;
    let root = workspace.current_root();
    let trusted = kernel.router_trusted_root(root.as_deref()).await;
    let hooks = kernel.hooks();
    let statuses = hooks.file_status(root.as_deref(), trusted.is_some());
    let global_status = statuses.first().cloned().ok_or("全局状态缺失")?;
    let global_rules = hooks.read_rules(true, None)?;
    let global_path = hooks.global_path().to_path_buf();
    let global = HooksScopeView {
        content: read_content(&global_rules, global_status.exists, &global_path),
        status: global_status,
    };
    let project = if let Some(project_status) = statuses.get(1) {
        let rules = if trusted.is_some() {
            hooks.read_rules(false, root.as_deref()).unwrap_or_default()
        } else {
            HooksFile::default()
        };
        let path = root
            .as_ref()
            .map(|r| crate::services::hooks::HookEngine::project_path(r))
            .unwrap_or_default();
        Some(HooksScopeView {
            content: read_content(&rules, project_status.exists, &path),
            status: project_status.clone(),
        })
    } else {
        None
    };
    Ok(HooksConfigView {
        global,
        project,
        project_trusted: trusted.is_some(),
    })
}

/// 保存编辑器内容（整文件覆盖写）。project 作用域要求工作区已信任——
/// 未信任时拒绝写入，防止「绕过信任门先种文件」的语义漏洞。
#[tauri::command]
pub async fn save_hooks(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    workspace: State<'_, WorkspaceService>,
    scope: String,
    content: String,
) -> AppResult<()> {
    require_main(&window)?;
    let file: HooksFile = serde_json::from_str(&content)
        .map_err(|reason| format!("hooks JSON 解析失败：{reason}"))?;
    let root = workspace.current_root();
    if scope == "project" {
        let trusted = kernel.router_trusted_root(root.as_deref()).await;
        if trusted.is_none() {
            return Err("工作区未信任：项目级 hooks 是可执行脚本，需先信任该工作区".into());
        }
        kernel.hooks().write_rules(false, root.as_deref(), &file)
    } else if scope == "global" {
        kernel.hooks().write_rules(true, None, &file)
    } else {
        Err("scope 必须是 global 或 project".into())
    }
}

/// 编辑器「测试运行」：合成输入试跑命令，不进分层装载、不写审计。
#[tauri::command]
pub async fn test_hook(
    window: WebviewWindow,
    workspace: State<'_, WorkspaceService>,
    command: String,
    stdin_json: String,
    timeout_secs: Option<u64>,
) -> AppResult<HookRunReport> {
    require_main(&window)?;
    let root = workspace.current_root();
    test_run_hook(root.as_deref(), &command, &stdin_json, timeout_secs).await
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookAuditView {
    pub id: i64,
    pub run_id: i64,
    pub detail: String,
    pub created_at: i64,
}

#[tauri::command]
pub async fn list_hook_audit(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
) -> AppResult<Vec<HookAuditView>> {
    require_main(&window)?;
    Ok(kernel
        .hook_audit(200)
        .await?
        .into_iter()
        .map(|(id, run_id, detail, created_at)| HookAuditView {
            id,
            run_id,
            detail,
            created_at,
        })
        .collect())
}
