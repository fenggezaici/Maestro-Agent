//! 记忆查看器的只读 IPC：列出全部项目记忆目录、读取单个记忆文件。
//! 写路径刻意不开放——查看器只读（对齐 ZCode），增删改经对话或文件系统。
use std::sync::Arc;

use tauri::{State, WebviewWindow};

use crate::{
    commands::require_main,
    domain::{AppResult, ProjectMemoryWorkspaceView},
    services::kernel::Kernel,
};

#[tauri::command(rename_all = "snake_case")]
pub async fn list_project_memories(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
) -> AppResult<Vec<ProjectMemoryWorkspaceView>> {
    require_main(&window)?;
    Ok(crate::adapters::memory::list_workspaces(
        &kernel.maestro_dir(),
    ))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn read_memory_file(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    workspace_id: String,
    name: String,
) -> AppResult<String> {
    require_main(&window)?;
    crate::adapters::memory::read_file_for_viewer(&kernel.maestro_dir(), &workspace_id, &name)
}
