use std::sync::Arc;

use tauri::{State, WebviewWindow};

use crate::{
    adapters::llm::{ChatConfig, Provider},
    commands::require_main,
    domain::{
        AppResult, PlanCard, PlanDecision, ProjectView, SessionBranch, SessionDetail, SessionView,
    },
    services::kernel::Kernel,
};

#[tauri::command]
pub async fn create_session(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    project_id: Option<i64>,
) -> AppResult<SessionView> {
    require_main(&window)?;
    kernel.create_session(project_id).await
}

#[tauri::command]
pub async fn set_session_archived(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    session_id: i64,
    archived: bool,
) -> AppResult<SessionView> {
    require_main(&window)?;
    kernel.set_session_archived(session_id, archived).await
}

#[tauri::command]
pub async fn rename_session(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    session_id: i64,
    title: String,
) -> AppResult<SessionView> {
    require_main(&window)?;
    kernel.rename_session(session_id, title).await
}

#[tauri::command]
pub async fn delete_session(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    session_id: i64,
) -> AppResult<()> {
    require_main(&window)?;
    kernel.delete_session(session_id).await
}

#[tauri::command]
pub async fn list_projects(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
) -> AppResult<Vec<ProjectView>> {
    require_main(&window)?;
    kernel.list_projects().await
}

#[tauri::command]
pub async fn create_project(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    name: String,
    path: Option<String>,
) -> AppResult<ProjectView> {
    require_main(&window)?;
    kernel.create_project(name, path).await
}

#[tauri::command]
pub async fn set_project_archived(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    project_id: i64,
    archived: bool,
) -> AppResult<ProjectView> {
    require_main(&window)?;
    kernel.set_project_archived(project_id, archived).await
}

#[tauri::command]
pub async fn update_project_name(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    project_id: i64,
    name: String,
) -> AppResult<()> {
    require_main(&window)?;
    kernel.update_project_name(project_id, name).await
}

#[tauri::command]
pub async fn update_project_path(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    project_id: i64,
    path: String,
) -> AppResult<()> {
    require_main(&window)?;
    kernel.update_project_path(project_id, path).await
}

#[tauri::command]
pub async fn delete_project(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    project_id: i64,
) -> AppResult<()> {
    require_main(&window)?;
    kernel.delete_project(project_id).await
}

#[tauri::command]
pub async fn list_sessions(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
) -> AppResult<Vec<SessionView>> {
    require_main(&window)?;
    kernel.list_sessions().await
}

#[tauri::command]
pub async fn get_session(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    session_id: i64,
) -> AppResult<SessionDetail> {
    require_main(&window)?;
    kernel.session_detail(session_id).await
}

#[tauri::command]
pub async fn decide_plan(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    session_id: i64,
    plan_id: i64,
    decision: PlanDecision,
) -> AppResult<PlanCard> {
    require_main(&window)?;
    kernel.decide_plan(session_id, plan_id, decision).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn list_session_branches(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    session_id: i64,
) -> AppResult<Vec<SessionBranch>> {
    require_main(&window)?;
    kernel.list_session_branches(session_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn fork_session_from_run(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    session_id: i64,
    run_id: i64,
    name: Option<String>,
) -> AppResult<SessionBranch> {
    require_main(&window)?;
    kernel.fork_session_from_run(session_id, run_id, name).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn switch_session_branch(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    session_id: i64,
    branch_id: i64,
) -> AppResult<SessionView> {
    require_main(&window)?;
    kernel.switch_session_branch(session_id, branch_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_run_context_projection(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    run_id: i64,
) -> AppResult<Option<crate::domain::ContextProjection>> {
    require_main(&window)?;
    kernel.run_context_projection(run_id).await
}
/// 生成/刷新分支摘要：前端在切离某分支后后台触发，config 与 compact_session
/// 同口径——key 从 OS 凭据库解析，不经请求体。
#[allow(clippy::too_many_arguments)]
#[tauri::command(rename_all = "snake_case")]
pub async fn summarize_session_branch(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    session_id: i64,
    branch_id: i64,
    base_url: String,
    model: String,
    provider: Option<Provider>,
    credential_provider: Option<String>,
) -> AppResult<()> {
    require_main(&window)?;
    let provider = provider.unwrap_or_default();
    let api_key = kernel
        .credentials()
        .get(
            credential_provider
                .as_deref()
                .unwrap_or_else(|| provider.name()),
        )?
        .unwrap_or_default();
    let config = ChatConfig {
        api_key,
        base_url,
        model,
        provider,
        reasoning: None,
        max_output: None,
        context_window: None,
        session: None,
        vision_capable: false,
        memory_enabled: false,
    };
    kernel
        .generate_branch_summary(session_id, branch_id, config)
        .await
}
