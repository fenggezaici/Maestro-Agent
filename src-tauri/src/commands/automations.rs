//! 自动任务 IPC：任务 CRUD、暂停/恢复、手动触发、运行历史。
//! 薄透传层——调度/相位/完结语义都在 services/automations.rs 与 domain/automation.rs。
use std::sync::Arc;

use tauri::{State, WebviewWindow};

use crate::{
    commands::require_main,
    domain::{
        next_fire, unix_now, validate_schedule, AppResult, Automation, AutomationModelConfig,
        AutomationRun, AutomationStatus, Mode, Schedule,
    },
    services::kernel::Kernel,
};

/// 编辑器输入：创建/更新共用（前端整表单提交）。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationInput {
    pub title: String,
    pub prompt: String,
    pub project_id: Option<i64>,
    pub schedule: Schedule,
    pub mode: Mode,
    pub model: AutomationModelConfig,
    pub end_date: Option<i64>,
    pub max_runs: Option<u32>,
}

fn validate_input(kernel: &Kernel, input: &AutomationInput) -> AppResult<()> {
    let _ = kernel;
    if input.title.trim().is_empty() || input.title.len() > 120 {
        return Err("标题须为 1-120 字符".into());
    }
    let prompt = input.prompt.trim();
    if prompt.is_empty() || prompt.len() > 8192 {
        return Err("指令须为 1-8192 字符（与 run 上限一致）".into());
    }
    validate_schedule(&input.schedule)?;
    if input.model.base_url.trim().is_empty() || input.model.model.trim().is_empty() {
        return Err("模型配置不完整".into());
    }
    if let Some(max) = input.max_runs {
        if max == 0 || max > 10000 {
            return Err("运行次数上限须在 1-10000 之间".into());
        }
    }
    Ok(())
}

/// 创建/变更时刻的首次相位：anchor = now（ZCode：间隔从创建/变更起算）。
fn initial_next(input: &AutomationInput, now: i64) -> Option<i64> {
    let next = next_fire(&input.schedule, now, now)?;
    if let Some(end) = input.end_date {
        if next > end {
            return None;
        }
    }
    Some(next)
}

#[tauri::command]
pub async fn list_automations(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
) -> AppResult<Vec<Automation>> {
    require_main(&window)?;
    kernel.database().list_automations().await
}

#[tauri::command]
pub async fn create_automation(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    input: AutomationInput,
) -> AppResult<Automation> {
    require_main(&window)?;
    validate_input(&kernel, &input)?;
    if let Some(project_id) = input.project_id {
        let project = kernel
            .database()
            .get_project(project_id)
            .await?
            .ok_or("项目不存在")?;
        if project.archived {
            return Err("项目已归档，不可绑定任务".into());
        }
    }
    let now = unix_now();
    let next = initial_next(&input, now);
    let schedule_json = serde_json::to_string(&input.schedule).map_err(|_| "调度序列化失败")?;
    let model_json = serde_json::to_string(&input.model).map_err(|_| "模型配置序列化失败")?;
    let id = kernel
        .database()
        .create_automation(
            input.title.trim(),
            input.prompt.trim(),
            input.project_id,
            &schedule_json,
            input.mode.as_str(),
            &model_json,
            input.end_date,
            input.max_runs,
            next,
        )
        .await?;
    // 一次性已过期/完结条件即刻满足的边界：直接以 completed 落库。
    if next.is_none() {
        kernel
            .database()
            .set_automation_status(id, "completed", None)
            .await?;
    }
    kernel
        .database()
        .get_automation(id)
        .await?
        .ok_or_else(|| "任务创建后读取失败".into())
}

#[tauri::command]
pub async fn update_automation(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    id: i64,
    input: AutomationInput,
) -> AppResult<Automation> {
    require_main(&window)?;
    validate_input(&kernel, &input)?;
    let existing = kernel
        .database()
        .get_automation(id)
        .await?
        .ok_or("任务不存在")?;
    // 项目绑定不可变更（ZCode 语义）；忽略 input.project_id 与既有值的差异。
    let now = unix_now();
    let next = if matches!(existing.status, AutomationStatus::Paused) {
        // 暂停中编辑：保持暂停（next 置空由暂停语义持有），相位在恢复时重算。
        None
    } else {
        initial_next(&input, now)
    };
    let schedule_json = serde_json::to_string(&input.schedule).map_err(|_| "调度序列化失败")?;
    let model_json = serde_json::to_string(&input.model).map_err(|_| "模型配置序列化失败")?;
    kernel
        .database()
        .update_automation(
            id,
            input.title.trim(),
            input.prompt.trim(),
            &schedule_json,
            input.mode.as_str(),
            &model_json,
            input.end_date,
            input.max_runs,
            next,
        )
        .await?;
    // 编辑后完结条件即刻满足的落入 completed；编辑也可能把 failure 救回 active。
    let current_status = existing.status;
    if matches!(current_status, AutomationStatus::Failure) {
        kernel
            .database()
            .set_automation_status(id, if next.is_some() { "active" } else { "completed" }, next)
            .await?;
    } else if next.is_none() && matches!(current_status, AutomationStatus::Active) {
        kernel
            .database()
            .set_automation_status(id, "completed", None)
            .await?;
    }
    kernel
        .database()
        .get_automation(id)
        .await?
        .ok_or_else(|| "任务更新后读取失败".into())
}

#[tauri::command]
pub async fn delete_automation(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    id: i64,
) -> AppResult<()> {
    require_main(&window)?;
    kernel.database().delete_automation(id).await
}

#[tauri::command]
pub async fn set_automation_paused(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    id: i64,
    paused: bool,
) -> AppResult<Automation> {
    require_main(&window)?;
    let task = kernel
        .database()
        .get_automation(id)
        .await?
        .ok_or("任务不存在")?;
    if matches!(task.status, AutomationStatus::Completed | AutomationStatus::Failure) {
        return Err("已完成或失败的任务不可暂停/恢复".into());
    }
    if paused {
        kernel
            .database()
            .set_automation_status(id, "paused", None)
            .await?;
    } else {
        // 恢复：以恢复时刻为锚重算相位（ZCode 分钟间隔语义的自然延伸）。
        let now = unix_now();
        let next = next_fire(&task.schedule, now, now);
        if next.is_none() {
            kernel
                .database()
                .set_automation_status(id, "completed", None)
                .await?;
        } else {
            kernel
                .database()
                .set_automation_status(id, "active", next)
                .await?;
        }
    }
    kernel
        .database()
        .get_automation(id)
        .await?
        .ok_or_else(|| "任务读取失败".into())
}

/// 失败任务重启：清零计数并复活的快捷路径（ZCode Restart）。
#[tauri::command]
pub async fn restart_automation(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    id: i64,
) -> AppResult<Automation> {
    require_main(&window)?;
    let task = kernel
        .database()
        .get_automation(id)
        .await?
        .ok_or("任务不存在")?;
    if !matches!(task.status, AutomationStatus::Failure) {
        return Err("仅失败任务可重启".into());
    }
    let now = unix_now();
    let next = next_fire(&task.schedule, now, now);
    kernel
        .database()
        .set_automation_status(id, if next.is_some() { "active" } else { "completed" }, next)
        .await?;
    kernel
        .database()
        .get_automation(id)
        .await?
        .ok_or_else(|| "任务读取失败".into())
}

#[tauri::command]
pub async fn run_automation_now(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    id: i64,
) -> AppResult<()> {
    require_main(&window)?;
    crate::services::automations::run_now(&kernel, id).await
}

#[tauri::command]
pub async fn automation_history(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    id: i64,
) -> AppResult<Vec<AutomationRun>> {
    require_main(&window)?;
    kernel.database().automation_history(id).await
}

#[tauri::command]
pub async fn delete_automation_run_record(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    record_id: i64,
) -> AppResult<()> {
    require_main(&window)?;
    kernel.database().delete_automation_run_record(record_id).await
}
