//! Jira REST adapter (read-only). Authentication is HTTP Basic with
//! `email:api_token` per Atlassian Cloud documentation. Errors are normalized
//! and redacted so credentials cannot leak into logs, SQLite or the UI.
//!
//! Endpoints used:
//! - `GET /rest/api/3/myself`                    credential validation
//! - `GET /rest/agile/1.0/board`                 board listing (paginated)
//! - `GET /rest/agile/1.0/board/{id}/configuration` column/status mapping
//! - `GET /rest/agile/1.0/board/{id}/issue`      board issues (paginated)
use serde::Deserialize;

use crate::domain::{JiraBoardSnapshot, JiraCard, JiraColumn};

const TIMEOUT_SECONDS: u64 = 20;
const PAGE_SIZE: usize = 100;
const MAX_BOARDS: usize = 100;
pub const MAX_ISSUES_PER_BOARD: usize = 500;

#[derive(Clone)]
pub struct JiraClient {
    client: reqwest::Client,
    base_url: String,
    auth_header: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JiraFailureKind {
    Network,
    Unauthorized,
    NotFound,
    RateLimited,
    Api,
}

#[derive(Debug, Clone)]
pub struct JiraError {
    pub kind: JiraFailureKind,
    pub message: String,
}

impl JiraError {
    fn new(kind: JiraFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

pub fn error_message(error: &JiraError) -> String {
    error.message.clone()
}

impl JiraClient {
    pub fn new(base_url: String, email: String, token: String) -> Result<Self, String> {
        if token.trim().is_empty()
            || token.chars().count() > 1024
            || token.chars().any(char::is_control)
        {
            return Err("Jira API Token 格式无效".to_string());
        }
        if !base_url.starts_with("https://") && !base_url.starts_with("http://") {
            return Err("Jira 实例地址必须是 http(s) 地址".to_string());
        }
        use base64::Engine as _;
        let auth_header = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!(
                "{}:{}",
                email.trim(),
                token.trim()
            ))
        );
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(TIMEOUT_SECONDS))
            .build()
            .map_err(|_| "无法初始化 Jira 网络客户端".to_string())?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            auth_header,
        })
    }

    fn url(&self, path: &str, extra: &[(&str, &str)]) -> Result<reqwest::Url, JiraError> {
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.base_url))
            .map_err(|_| JiraError::new(JiraFailureKind::Api, "Jira 地址构造失败"))?;
        if !extra.is_empty() {
            let mut query = url.query_pairs_mut();
            for (name, value) in extra {
                query.append_pair(name, value);
            }
        }
        Ok(url)
    }

    async fn get<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        extra: &[(&str, &str)],
    ) -> Result<T, JiraError> {
        let url = self.url(path, extra)?;
        let response = self
            .client
            .get(url)
            .header(reqwest::header::AUTHORIZATION, &self.auth_header)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| {
                let kind = if error.is_timeout() || error.is_connect() {
                    JiraFailureKind::Network
                } else {
                    JiraFailureKind::Api
                };
                JiraError::new(kind, "无法连接 Jira，请检查实例地址与网络后重试")
            })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|_| JiraError::new(JiraFailureKind::Network, "读取 Jira 响应失败"))?;
        if !status.is_success() {
            let detail = body.chars().take(240).collect::<String>();
            let (kind, prefix) = match status.as_u16() {
                401 | 403 => (JiraFailureKind::Unauthorized, "Jira 凭据无效或权限不足"),
                404 => (JiraFailureKind::NotFound, "Jira 资源不存在或无权访问"),
                429 => (JiraFailureKind::RateLimited, "Jira 请求过于频繁"),
                _ => (JiraFailureKind::Api, "Jira API 请求失败"),
            };
            return Err(JiraError::new(
                kind,
                format!(
                    "{prefix}（HTTP {}）{}",
                    status.as_u16(),
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!("：{detail}")
                    }
                ),
            ));
        }
        serde_json::from_str(&body)
            .map_err(|_| JiraError::new(JiraFailureKind::Api, "Jira 返回了无法解析的数据"))
    }

    /// Credential validation: `myself` is the lightest authenticated endpoint.
    pub async fn validate(&self) -> Result<(), JiraError> {
        let _: serde_json::Value = self.get("/rest/api/3/myself", &[]).await?;
        Ok(())
    }

    pub async fn list_boards(&self) -> Result<Vec<JiraBoardSummary>, JiraError> {
        let mut boards = Vec::new();
        let mut start_at = 0usize;
        loop {
            let page: AgilePage<AgileBoard> = self
                .get(
                    "/rest/agile/1.0/board",
                    &[("maxResults", "50"), ("startAt", &start_at.to_string())],
                )
                .await?;
            let is_last = page.is_last.unwrap_or(true);
            for board in page.values {
                boards.push(JiraBoardSummary {
                    id: board.id.to_string(),
                    name: board.name,
                    url: format!(
                        "{}/secure/RapidBoard.jspa?rapidView={}",
                        self.base_url, board.id
                    ),
                    closed: false,
                    selected: false,
                });
            }
            if is_last || boards.len() >= MAX_BOARDS {
                break;
            }
            start_at += 50;
        }
        boards.truncate(MAX_BOARDS);
        Ok(boards)
    }

    /// Full board snapshot: column/status mapping first, then all issues in
    /// rank order. Jira has no cheap invalidation signal comparable to Trello
    /// actions, so callers hash-compare the payload to skip redundant writes.
    pub async fn board_snapshot(&self, board_id: &str) -> Result<JiraBoardSnapshot, JiraError> {
        if board_id.is_empty() || !board_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(JiraError::new(JiraFailureKind::Api, "Jira 看板 ID 无效"));
        }
        let configuration: BoardConfiguration = self
            .get(
                &format!("/rest/agile/1.0/board/{board_id}/configuration"),
                &[],
            )
            .await?;
        let mut columns: Vec<JiraColumn> = Vec::new();
        let mut status_to_column = std::collections::HashMap::new();
        for (index, column) in configuration.column_config.columns.into_iter().enumerate() {
            for status in &column.statuses {
                status_to_column.insert(status.id.clone(), index);
            }
            columns.push(JiraColumn {
                id: column.name.clone(),
                name: column.name,
                pos: index as f64,
                cards: Vec::new(),
            });
        }

        let mut issues = Vec::new();
        let mut start_at = 0usize;
        let mut total = usize::MAX;
        while start_at < total && issues.len() < MAX_ISSUES_PER_BOARD {
            let page: IssuePage = self
                .get(
                    &format!("/rest/agile/1.0/board/{board_id}/issue"),
                    &[
                        ("maxResults", &PAGE_SIZE.to_string()),
                        ("startAt", &start_at.to_string()),
                        (
                            "fields",
                            "summary,status,issuetype,priority,assignee,updated",
                        ),
                    ],
                )
                .await?;
            total = page.total;
            let count = page.issues.len();
            issues.extend(page.issues);
            if count == 0 {
                break;
            }
            start_at += count;
        }
        let partial = issues.len() >= MAX_ISSUES_PER_BOARD && start_at < total;

        for (pos, issue) in issues.iter().enumerate() {
            let status_id = issue.fields.status.id.clone();
            let card = JiraCard {
                id: issue.id.clone(),
                key: issue.key.clone(),
                summary: issue.fields.summary.clone(),
                url: format!("{}/browse/{}", self.base_url, issue.key),
                issue_type: issue.fields.issue_type.name.clone(),
                priority: issue
                    .fields
                    .priority
                    .as_ref()
                    .map(|priority| priority.name.clone()),
                status: issue.fields.status.name.clone(),
                status_id: status_id.clone(),
                assignee: issue
                    .fields
                    .assignee
                    .as_ref()
                    .map(|assignee| assignee.display_name.clone()),
                updated: issue.fields.updated.clone(),
                pos: pos as f64,
            };
            match status_to_column
                .get(&status_id)
                .and_then(|index| columns.get_mut(*index))
            {
                Some(column) => column.cards.push(card),
                // Status unmapped from any column (workflow drift): keep the
                // card visible in the first column instead of dropping it.
                None => {
                    if let Some(first) = columns.first_mut() {
                        first.cards.push(card);
                    }
                }
            }
        }

        Ok(JiraBoardSnapshot {
            format_version: 1,
            board_id: board_id.to_string(),
            name: configuration.name,
            url: format!(
                "{}/secure/RapidBoard.jspa?rapidView={board_id}",
                self.base_url
            ),
            synced_at: crate::domain::unix_now(),
            partial,
            columns,
        })
    }
}

pub struct JiraBoardSummary {
    pub id: String,
    pub name: String,
    pub url: String,
    pub closed: bool,
    pub selected: bool,
}

#[derive(Deserialize)]
struct AgilePage<T> {
    values: Vec<T>,
    #[serde(rename = "isLast")]
    is_last: Option<bool>,
}

#[derive(Deserialize)]
struct IssuePage {
    issues: Vec<AgileIssue>,
    #[serde(default)]
    total: usize,
}

#[derive(Deserialize)]
struct AgileBoard {
    id: i64,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BoardConfiguration {
    name: String,
    column_config: ColumnConfig,
}

#[derive(Deserialize)]
struct ColumnConfig {
    columns: Vec<ConfigColumn>,
}

// The config payload is deserialized twice: once typed for column order, once
// raw for the status-id mapping. Keeping both in one struct avoids losing the
// index association between columns and their status ids.
#[derive(Deserialize, Clone)]
struct ConfigColumn {
    name: String,
    #[serde(default)]
    statuses: Vec<ConfigStatus>,
}

#[derive(Deserialize, Clone)]
struct ConfigStatus {
    id: String,
}

#[derive(Deserialize)]
struct AgileIssue {
    id: String,
    key: String,
    fields: IssueFields,
}

#[derive(Deserialize)]
struct IssueFields {
    summary: String,
    status: IssueStatus,
    #[serde(rename = "issuetype")]
    issue_type: IssueType,
    priority: Option<IssuePriority>,
    assignee: Option<IssueAssignee>,
    updated: Option<String>,
}

#[derive(Deserialize)]
struct IssueStatus {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct IssueType {
    name: String,
}

#[derive(Deserialize)]
struct IssuePriority {
    name: String,
}

#[derive(Deserialize)]
struct IssueAssignee {
    #[serde(rename = "displayName")]
    display_name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_board_configuration_columns_and_status_mapping() {
        let json = r#"{
            "id": 1,
            "name": "团队看板",
            "columnConfig": {
                "columns": [
                    {"name": "To Do", "statuses": [{"id": "10001", "name": "待办"}]},
                    {"name": "In Progress", "statuses": [{"id": "10002"}]},
                    {"name": "Done", "statuses": [{"id": "10003"}]}
                ]
            }
        }"#;
        let configuration: BoardConfiguration = serde_json::from_str(json).unwrap();
        assert_eq!(configuration.name, "团队看板");
        assert_eq!(configuration.column_config.columns.len(), 3);
        assert_eq!(
            configuration.column_config.columns[0].statuses[0].id,
            "10001"
        );
    }

    #[test]
    fn parses_issue_pages_with_optional_fields_missing() {
        let json = r#"{
            "startAt": 0, "maxResults": 100, "total": 1,
            "issues": [{
                "id": "10010", "key": "MAE-42",
                "fields": {
                    "summary": "实现同步",
                    "status": {"id": "10002", "name": "In Progress"},
                    "issuetype": {"name": "任务"},
                    "updated": "2025-01-01T10:00:00.000+0000"
                }
            }]
        }"#;
        let page: IssuePage = serde_json::from_str(json).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.issues[0].key, "MAE-42");
        assert!(page.issues[0].fields.priority.is_none());
        assert!(page.issues[0].fields.assignee.is_none());
    }

    #[test]
    fn rejects_blank_or_control_character_tokens() {
        assert!(JiraClient::new(
            "https://x.atlassian.net".into(),
            "a@b.c".into(),
            "  ".into()
        )
        .is_err());
        assert!(JiraClient::new(
            "https://x.atlassian.net".into(),
            "a@b.c".into(),
            "ok".into()
        )
        .is_ok());
        assert!(JiraClient::new("not-a-url".into(), "a@b.c".into(), "ok".into()).is_err());
    }
}
