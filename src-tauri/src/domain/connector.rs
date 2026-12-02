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
    Jira,
    Outline,
}

impl ConnectorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trello => "trello",
            Self::Jira => "jira",
            Self::Outline => "outline",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "trello" => Some(Self::Trello),
            "jira" => Some(Self::Jira),
            "outline" => Some(Self::Outline),
            _ => None,
        }
    }

    /// Resource type string used in connector_resources rows. Each kind has
    /// exactly one syncable resource shape in v1.
    pub fn resource_type(self) -> &'static str {
        match self {
            Self::Trello => "trello_board",
            Self::Jira => "jira_board",
            Self::Outline => "outline_collection",
        }
    }
}

/// Non-secret per-kind configuration. Stored in SQLite config_json (never in
/// the credential store) so edit forms can prefill it; only secrets are DPAPI
/// protected. Serialized as a tagged union across IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ConnectorConfig {
    #[serde(rename = "trello")]
    Trello,
    #[serde(rename = "jira", rename_all = "camelCase")]
    Jira { base_url: String, email: String },
    #[serde(rename = "outline", rename_all = "camelCase")]
    Outline { base_url: String },
}

impl ConnectorConfig {
    pub fn for_kind(kind: ConnectorKind) -> Self {
        match kind {
            ConnectorKind::Trello => Self::Trello,
            ConnectorKind::Jira => Self::Jira {
                base_url: String::new(),
                email: String::new(),
            },
            ConnectorKind::Outline => Self::Outline {
                base_url: String::new(),
            },
        }
    }

    pub fn kind(&self) -> ConnectorKind {
        match self {
            Self::Trello => ConnectorKind::Trello,
            Self::Jira { .. } => ConnectorKind::Jira,
            Self::Outline { .. } => ConnectorKind::Outline,
        }
    }
}

/// Secret material only. Stored as JSON in the DPAPI credential store, never
/// in SQLite. `api_key` is Trello-only; other kinds use `token` alone. Blank
/// fields in edit forms mean "keep the stored secret" and never reach this
/// struct.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorSecrets {
    #[serde(default)]
    pub api_key: Option<String>,
    pub token: String,
}

/// Resource rows exposed across IPC. Selection UI is uniform across kinds;
/// kind-specific extras stay out of v1 deliberately.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorResource {
    pub id: String,
    pub name: String,
    pub url: String,
    pub selected: bool,
    /// Archived/closed resources stay listed but are visually de-emphasized.
    pub archived: bool,
}

/// Validated instance URL: trailing slashes stripped, only http/https. Jira
/// and Outline instances can be self-hosted, so http is legitimate intranet
/// configuration rather than a hard error.
pub fn validate_base_url(value: &str, label: &str) -> Result<String, String> {
    let trimmed = value.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(format!("{label}实例地址不能为空"));
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err(format!("{label}实例地址必须以 https:// 或 http:// 开头"));
    }
    if trimmed.chars().any(char::is_whitespace) || trimmed.len() > 200 {
        return Err(format!("{label}实例地址格式无效"));
    }
    Ok(trimmed.to_string())
}

pub fn validate_email(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    let valid = trimmed.len() <= 200
        && trimmed.matches('@').count() == 1
        && !trimmed.starts_with('@')
        && !trimmed.ends_with('@')
        && !trimmed.chars().any(char::is_whitespace);
    if valid {
        Ok(trimmed.to_string())
    } else {
        Err("邮箱格式无效".to_string())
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
    pub config: ConnectorConfig,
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

// ---- Jira snapshot shapes --------------------------------------------------
// Columns come from the board configuration's status mapping; issues land in
// the column containing their status. Kept deliberately flat so the shared
// kanban frontend skeleton can render both Trello and Jira.

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JiraCard {
    pub id: String,
    pub key: String,
    pub summary: String,
    pub url: String,
    pub issue_type: String,
    pub priority: Option<String>,
    pub status: String,
    pub status_id: String,
    pub assignee: Option<String>,
    pub updated: Option<String>,
    pub pos: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JiraColumn {
    pub id: String,
    pub name: String,
    pub pos: f64,
    pub cards: Vec<JiraCard>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JiraBoardSnapshot {
    #[serde(default)]
    pub format_version: u32,
    pub board_id: String,
    pub name: String,
    pub url: String,
    pub synced_at: i64,
    pub partial: bool,
    pub columns: Vec<JiraColumn>,
}

// ---- Outline snapshot shapes -----------------------------------------------
// Document trees are metadata only; bodies are fetched lazily because a full
// wiki can be arbitrarily large.

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineDocNode {
    pub id: String,
    pub title: String,
    pub parent_id: Option<String>,
    pub url: String,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineCollectionSnapshot {
    #[serde(default)]
    pub format_version: u32,
    pub collection_id: String,
    pub name: String,
    pub url: String,
    pub synced_at: i64,
    pub partial: bool,
    pub documents: Vec<OutlineDocNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineDocument {
    pub id: String,
    pub title: String,
    pub text: String,
    pub url: String,
    pub updated_at: Option<String>,
}

/// Tagged snapshot union returned by get_connector_resource_snapshot. The tag
/// lets the frontend dispatch to the correct view without probing shapes.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum ConnectorSnapshot {
    #[serde(rename = "trelloBoard")]
    TrelloBoard(TrelloBoardSnapshot),
    #[serde(rename = "jiraBoard")]
    JiraBoard(JiraBoardSnapshot),
    #[serde(rename = "outlineCollection")]
    OutlineCollection(OutlineCollectionSnapshot),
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
        let card: TrelloCard = serde_json::from_str(
            r#"{
            "id":"c1","name":"card","desc":"","url":"https://trello.com/c/c1",
            "closed":false,"pos":1.0,"listId":"l1","labelIds":[],"memberIds":[],
            "due":null,"dueComplete":false,"lastActivity":null
        }"#,
        )
        .unwrap();
        assert_eq!(card.check_items, 0);
        assert_eq!(card.check_items_checked, 0);
        assert_eq!(card.comments, 0);
        assert_eq!(card.attachments, 0);
        assert!(!card.has_description);
    }
}
