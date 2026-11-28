//! Connector IPC: thin validation/window guard + Kernel delegation.
use std::sync::Arc;

use tauri::{State, WebviewWindow};

use crate::{
    commands::require_main,
    domain::{AppResult, ConnectorView, TrelloBoardSnapshot, TrelloBoardSummary},
    services::kernel::Kernel,
};

#[tauri::command]
pub async fn list_connectors(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
) -> AppResult<Vec<ConnectorView>> {
    require_main(&window)?;
    kernel.list_connectors().await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn save_connector(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: Option<i64>,
    name: String,
    enabled: bool,
    poll_seconds: u64,
    api_key: String,
    token: String,
) -> AppResult<i64> {
    require_main(&window)?;
    kernel
        .save_connector(connector_id, name, enabled, poll_seconds, api_key, token)
        .await
}

#[tauri::command]
pub async fn delete_connector(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
) -> AppResult<()> {
    require_main(&window)?;
    kernel.delete_connector(connector_id).await
}

#[tauri::command]
pub async fn set_connector_enabled(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
    enabled: bool,
) -> AppResult<()> {
    require_main(&window)?;
    kernel.set_connector_enabled(connector_id, enabled).await
}

#[tauri::command]
pub async fn list_trello_boards(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
) -> AppResult<Vec<TrelloBoardSummary>> {
    require_main(&window)?;
    kernel.list_trello_boards(connector_id).await
}

#[tauri::command]
pub async fn set_trello_board_selection(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
    boards: Vec<TrelloBoardSummary>,
) -> AppResult<()> {
    require_main(&window)?;
    kernel
        .set_trello_board_selection(connector_id, boards)
        .await
}

#[tauri::command]
pub async fn sync_connector_now(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
) -> AppResult<()> {
    require_main(&window)?;
    kernel.sync_connector_now(connector_id).await
}

#[tauri::command]
pub async fn get_trello_board_snapshot(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
    board_id: String,
) -> AppResult<Option<TrelloBoardSnapshot>> {
    require_main(&window)?;
    kernel.trello_board_snapshot(connector_id, board_id).await
}
