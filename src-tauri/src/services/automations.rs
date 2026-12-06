//! 自动化调度器：Kernel 内嵌 worker，按周期唤醒扫描到点任务并驱动既有内核执行。
//!
//! 语义对齐 ZCode Scheduled Tasks：
//! - 应用即调度宿主：窗口关闭即无触发，错过的窗口（超过宽限期）记 skipped 不补跑；
//! - 每任务并发闸：进行中不重入也不排队，等下一周期；
//! - 启动失败自动退避重试 30s/1m/2m/4m，连续 5 次 → 任务转 failure；
//! - run 终态联动由 kernel finish() 同步写入（不在此轮询）；
//! - run_now 手动触发不改动调度相位与额度。
//!
//! 宽限期语义统一了启动补记与运行期迟到：next_run_at 落在
//! `now - SKIP_GRACE` 之前一律视为错过（逐窗口补记 skipped），
//! 宽限期内的迟到照常派发——30s tick 粒度本身的迟到不会被误杀。

use std::sync::Arc;

use crate::{
    adapters::llm::{ChatConfig, Provider},
    domain::{next_fire, unix_now, Automation, AutomationStatus, TriggerKind},
    services::kernel::Kernel,
};

pub const TICK_SECS: u64 = 30;
const SKIP_GRACE_SECS: i64 = 60;
const MAX_START_FAILURES: i64 = 5;
const BACKOFF_SECS: [i64; 4] = [30, 60, 120, 240];
/// 错过窗口补记封顶——长停机（数周）不产生海量历史垃圾。
const MAX_CATCHUP_RECORDS: u32 = 5;

/// 调度 worker：首次立即 tick（启动补记即此路径），之后固定周期。
/// 进程退出即终止——无托盘常驻是既有架构事实，错过窗口由下次启动补记。
pub fn spawn_scheduler(kernel: &Arc<Kernel>) {
    let kernel = kernel.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tick(&kernel).await;
            tokio::time::sleep(std::time::Duration::from_secs(TICK_SECS)).await;
        }
    });
}

/// 单周期扫描：due 任务逐个处理（错过补记 / 并发闸 / 派发）。
/// 任何单任务失败不外溢——一个坏任务不能拖死整个调度循环。
async fn tick(kernel: &Arc<Kernel>) {
    let now = unix_now();
    let Ok(due) = kernel.database().due_automations(now).await else {
        return;
    };
    for task in due {
        let Some(next) = task.next_run_at else { continue };
        if next < now - SKIP_GRACE_SECS {
            catchup_missed(kernel, &task, now).await;
            continue;
        }
        // 并发闸：进行中不重入不排队（ZCode 语义），相位不动等自然推进。
        if kernel
            .database()
            .active_automation_run(task.id)
            .await
            .unwrap_or(false)
        {
            continue;
        }
        dispatch(kernel, &task, TriggerKind::Scheduled, now).await;
    }
}

/// 手动触发入口（IPC run_now）：并发闸相同；不动 next_run_at/额度/相位。
pub async fn run_now(kernel: &Arc<Kernel>, automation_id: i64) -> Result<(), String> {
    let task = kernel
        .database()
        .get_automation(automation_id)
        .await
        .map_err(|reason| reason.to_string())?
        .ok_or_else(|| "任务不存在".to_string())?;
    if matches!(task.status, AutomationStatus::Completed) {
        return Err("任务已完成，不可再触发".into());
    }
    if kernel
        .database()
        .active_automation_run(automation_id)
        .await
        .map_err(|reason| reason.to_string())?
    {
        return Err("上一次运行仍在进行中".into());
    }
    let now = unix_now();
    dispatch(kernel, &task, TriggerKind::Manual, now).await;
    Ok(())
}

/// 派发一次执行：项目解析 → 建会话 → 装配配置 → 启动 run → 写历史与推进相位。
/// 失败路径全部落历史行；「无法启动」走退避计数，与 ZCode 对齐。
async fn dispatch(kernel: &Arc<Kernel>, task: &Automation, trigger: TriggerKind, now: i64) {
    match try_dispatch(kernel, task, trigger, now).await {
        Ok(()) => {}
        Err(reason) => {
            let _ = kernel
                .database()
                .insert_finished_automation_run(
                    task.id,
                    trigger.as_str(),
                    "failed",
                    Some(&reason),
                    now,
                )
                .await;
            // 启动失败退避：30s/1m/2m/4m 后重试；连续 5 次转 failure。
            // 手动触发不计退避（用户即刻看到失败，不需后台重试骚扰）。
            if trigger == TriggerKind::Scheduled {
                let failures = task.consecutive_start_failures + 1;
                if failures >= MAX_START_FAILURES {
                    let _ = kernel
                        .database()
                        .set_automation_status(task.id, "failure", None)
                        .await;
                } else {
                    let backoff = BACKOFF_SECS[(failures.max(1) as usize - 1).min(3)];
                    let _ = kernel
                        .database()
                        .record_start_failure(task.id, Some(now + backoff))
                        .await;
                }
            }
        }
    }
}

async fn try_dispatch(
    kernel: &Arc<Kernel>,
    task: &Automation,
    trigger: TriggerKind,
    now: i64,
) -> Result<(), String> {
    // 项目解析：项目缺失/归档/路径无效 = 无法启动。
    let project_id = task.project_id.ok_or("任务未绑定项目")?;
    let project = kernel
        .database()
        .get_project(project_id)
        .await
        .map_err(|reason| reason.to_string())?
        .ok_or_else(|| "项目不存在".to_string())?;
    if project.archived {
        return Err("项目已归档".into());
    }
    let project_path = project.path.clone().filter(|path| !path.trim().is_empty());
    let Some(project_path) = project_path else {
        return Err("项目未绑定磁盘路径".into());
    };
    let workspace = std::path::PathBuf::from(&project_path);
    if !workspace.is_dir() {
        return Err(format!("项目路径不可用：{project_path}"));
    }
    // 会话先行：run 失败也会留下可检索的会话外壳（历史行引用一致）。
    let session = kernel
        .database()
        .create_automation_session(project_id, task.id, &format!("{}（自动）", task.title))
        .await
        .map_err(|reason| reason.to_string())?;
    // 模型配置：任务快照 + 凭据现取（key 永不入库）。
    let provider = parse_provider(&task.model.provider);
    let credential_key = task
        .model
        .credential_provider
        .as_deref()
        .unwrap_or_else(|| provider.name());
    let api_key = kernel
        .credentials()
        .get(credential_key)
        .ok()
        .flatten()
        .unwrap_or_default();
    let config = ChatConfig {
        api_key,
        base_url: task.model.base_url.clone(),
        model: task.model.model.clone(),
        provider,
        reasoning: task.model.reasoning_effort.clone(),
        max_output: None,
        context_window: None,
        session: None,
        vision_capable: task.model.vision_capable,
        memory_enabled: task.model.memory_enabled,
    };
    let mode = task.mode;
    let run_id = kernel
        .start_automation_run(session.id, task.prompt.clone(), config, mode, Some(workspace))
        .await
        .map_err(|reason| reason.to_string())?;
    kernel
        .database()
        .insert_automation_run(task.id, Some(run_id), Some(session.id), trigger.as_str(), now)
        .await
        .map_err(|reason| reason.to_string())?;
    // 调度推进：仅 scheduled 计入额度与相位；手动触发不动调度。
    if trigger == TriggerKind::Scheduled {
        advance_after_fire(kernel, task, now).await;
    } else {
        // run_count 仍累计（ZCode：dispatch 成功即累计），相位不动。
        let current = kernel
            .database()
            .get_automation(task.id)
            .await
            .ok()
            .flatten()
            .and_then(|t| t.next_run_at);
        let _ = kernel
            .database()
            .advance_automation_schedule(task.id, current, true)
            .await;
    }
    Ok(())
}

/// 触发后的相位推进与完结判定：end_date 过期 / max_runs 用尽 / 一次性已发 → completed。
async fn advance_after_fire(kernel: &Arc<Kernel>, task: &Automation, now: i64) {
    let next = compute_next(kernel, task, now).await;
    if next.is_none() {
        let _ = kernel
            .database()
            .set_automation_status(task.id, "completed", None)
            .await;
        return;
    }
    let _ = kernel
        .database()
        .advance_automation_schedule(task.id, next, true)
        .await;
}

/// 计算下一次触发：None = 任务完结。
async fn compute_next(kernel: &Arc<Kernel>, task: &Automation, now: i64) -> Option<i64> {
    // end_date 是「该日结束」的截止（epoch 已在创建时对齐到当日 23:59:59 本地）。
    if let Some(end) = task.end_date {
        if now > end {
            return None;
        }
    }
    // max_runs：已消耗的 scheduled 触发（skipped/manual 不算）。
    if let Some(max) = task.max_runs {
        let consumed = kernel
            .database()
            .count_scheduled_runs(task.id)
            .await
            .unwrap_or(0);
        if consumed >= i64::from(max) {
            return None;
        }
    }
    let next = next_fire(&task.schedule, now, task.updated_at)?;
    if let Some(end) = task.end_date {
        if next > end {
            return None;
        }
    }
    Some(next)
}

/// 错过窗口补记：逐窗口写 skipped（封顶），相位推进到未来或完结。
async fn catchup_missed(kernel: &Arc<Kernel>, task: &Automation, now: i64) {
    let mut cursor = task.next_run_at.unwrap_or(now);
    let mut recorded = 0_u32;
    while cursor < now - SKIP_GRACE_SECS && recorded < MAX_CATCHUP_RECORDS {
        let _ = kernel
            .database()
            .insert_finished_automation_run(task.id, "scheduled", "skipped", None, cursor)
            .await;
        recorded += 1;
        match next_fire(&task.schedule, cursor, task.updated_at) {
            Some(next) if next > cursor => cursor = next,
            _ => break,
        }
    }
    // 相位推进到未来（或完结）；跳过的窗口也消耗 max_runs 语义之外的额度——
    // skipped 不计入 count_scheduled_runs，额度语义已在上层区分。
    advance_after_fire(kernel, task, now).await;
}

fn parse_provider(name: &str) -> Provider {
    match name.to_ascii_lowercase().as_str() {
        "deepseek" => Provider::Deepseek,
        "anthropic" => Provider::Anthropic,
        "ollama" => Provider::Ollama,
        // 自定义供应商走 OpenAI 兼容协议——与 stream_chat 的线格式解析一致。
        _ => Provider::Openai,
    }
}

