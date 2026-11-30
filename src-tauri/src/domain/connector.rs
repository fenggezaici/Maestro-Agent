//! Connector-facing data contracts. Pure types only; network, credential
//! storage and synchronization live in adapters/services.
use serde::{Deserialize, Serialize};

pub const MAX_CONNECTORS: usize = 20;
pub const MAX_SELECTED_BOARDS: usize = 10;
pub const MAX_CARDS_PER_BOARD: usize = 5000;
pub const MIN_POLL_SECONDS: u64 = 15;
pub const MAX_POLL_SECONDS: u64 = 300;
pub const DEFAULT_POLL_SECONDS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorKind {
    Trello,
}

impl ConnectorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trello => "trello",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "trello" => Some(Self::Trello),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorStatus {
    Disconnected,
    Connected,
    Error,
}

impl ConnectorStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connected => "connected",
            Self::Error => "error",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "connected" => Self::Connected,
            "error" => Self::Error,
            _ => Self::Disconnected,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorView {
    pub id: i64,
    pub kind: ConnectorKind,
    pub name: String,
    pub enabled: bool,
    pub status: ConnectorStatus,
    pub last_error: Option<String>,
    pub poll_seconds: u64,
    pub last_sync_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub resource_count: usize,
    /// Runtime-only state: not persisted, so an interrupted process cannot
    /// leave a connector permanently stuck in a "syncing" state.
    pub syncing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloBoardSummary {
    pub id: String,
    pub name: String,
    pub url: String,
    pub closed: bool,
    pub selected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloLabel {
    pub id: String,
    pub name: String,
    /// Constrained to Trello's known color vocabulary; unknown values become null.
    pub color: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloMember {
    pub id: String,
    pub full_name: String,
    pub username: String,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloCard {
    pub id: String,
    pub name: String,
    pub desc: String,
    pub url: String,
    pub closed: bool,
    pub pos: f64,
    pub list_id: String,
    pub label_ids: Vec<String>,
    pub member_ids: Vec<String>,
    pub due: Option<String>,
    pub due_complete: bool,
    pub last_activity: Option<String>,
    #[serde(default)]
    pub check_items: u32,
    #[serde(default)]
    pub check_items_checked: u32,
    #[serde(default)]
    pub comments: u32,
    #[serde(default)]
    pub attachments: u32,
    #[serde(default)]
    pub has_description: bool,
    #[serde(default)]
    pub subscribed: bool,
    #[serde(default)]
    pub votes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloList {
    pub id: String,
    pub name: String,
    pub closed: bool,
    pub pos: f64,
    pub cards: Vec<TrelloCard>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloBoardSnapshot {
    #[serde(default)]
    pub format_version: u32,
    pub board_id: String,
    pub name: String,
    pub url: String,
    pub synced_at: i64,
    pub partial: bool,
    pub lists: Vec<TrelloList>,
    pub labels: Vec<TrelloLabel>,
    pub members: Vec<TrelloMember>,
}

pub fn validate_connector_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("连接名称不能为空".to_string());
    }
    if trimmed.chars().count() > 80 {
        return Err("连接名称不能超过 80 个字符".to_string());
    }
    Ok(trimmed.to_string())
}

pub fn validate_poll_seconds(seconds: u64) -> Result<u64, String> {
    if !(MIN_POLL_SECONDS..=MAX_POLL_SECONDS).contains(&seconds) {
        return Err(format!(
            "同步频率必须在 {MIN_POLL_SECONDS} 到 {MAX_POLL_SECONDS} 秒之间"
        ));
    }
    Ok(seconds)
}

pub fn truncate_card_text(value: &str) -> String {
    const MAX_CHARS: usize = 8192;
    if value.chars().count() <= MAX_CHARS {
        return value.to_string();
    }
    value.chars().take(MAX_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::TrelloCard;

    #[test]
    fn snapshots_from_format_v1_default_missing_badge_fields() {
        let card: TrelloCard = serde_json::from_str(r#"{
            "id":"c1","name":"card","desc":"","url":"https://trello.com/c/c1",
            "closed":false,"pos":1.0,"listId":"l1","labelIds":[],"memberIds":[],
            "due":null,"dueComplete":false,"lastActivity":null
        }"#).unwrap();
        assert_eq!(card.check_items, 0);
        assert_eq!(card.check_items_checked, 0);
        assert_eq!(card.comments, 0);
        assert_eq!(card.attachments, 0);
        assert!(!card.has_description);
    }
}
