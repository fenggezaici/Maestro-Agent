//! Connector IPC: thin validation/window guard + Kernel delegation.
use std::sync::Arc;

use tauri::{State, WebviewWindow};

use crate::{
    commands::require_main,
    domain::{
        AppResult, ConnectorConfig, ConnectorKind, ConnectorResource, ConnectorSnapshot,
        ConnectorView, OutlineDocument,
    },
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
    kind: ConnectorKind,
    name: String,
    enabled: bool,
    poll_seconds: u64,
    config: ConnectorConfig,
    api_key: Option<String>,
    token: Option<String>,
) -> AppResult<i64> {
    require_main(&window)?;
    kernel
        .save_connector(
            connector_id,
            kind,
            name,
            enabled,
            poll_seconds,
            config,
            api_key,
            token,
        )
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
pub async fn list_connector_resources(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
) -> AppResult<Vec<ConnectorResource>> {
    require_main(&window)?;
    kernel.list_connector_resources(connector_id).await
}

#[tauri::command]
pub async fn set_connector_resource_selection(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
    resources: Vec<ConnectorResource>,
) -> AppResult<()> {
    require_main(&window)?;
    kernel
        .set_connector_resource_selection(connector_id, resources)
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
pub async fn get_connector_resource_snapshot(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
    resource_key: String,
) -> AppResult<Option<ConnectorSnapshot>> {
    require_main(&window)?;
    kernel
        .connector_resource_snapshot(connector_id, resource_key)
        .await
}

/// Lazy document body fetch for the Outline reader. Bodies are cached in the
/// kernel for five minutes; the command stays thin on purpose.
#[tauri::command]
pub async fn get_outline_document(
    window: WebviewWindow,
    kernel: State<'_, Arc<Kernel>>,
    connector_id: i64,
    document_id: String,
) -> AppResult<OutlineDocument> {
    require_main(&window)?;
    kernel.outline_document(connector_id, document_id).await
}
