//! Trello REST adapter. Credentials are query parameters required by Trello,
//! but errors are deliberately normalized/redacted so they cannot leak back
//! into logs, SQLite or the UI.
use serde::Deserialize;

use crate::domain::{
    truncate_card_text, TrelloBoardSnapshot, TrelloBoardSummary, TrelloCard, TrelloLabel,
    TrelloList, TrelloMember, MAX_CARDS_PER_BOARD,
};

const API_ROOT: &str = "https://api.trello.com/1";
const TIMEOUT_SECONDS: u64 = 20;

#[derive(Clone)]
pub struct TrelloClient {
    client: reqwest::Client,
    key: String,
    token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrelloFailureKind {
    Network,
    Unauthorized,
    NotFound,
    RateLimited,
    Api,
}

#[derive(Debug, Clone)]
pub struct TrelloError {
    pub kind: TrelloFailureKind,
    pub message: String,
}

impl TrelloError {
    fn new(kind: TrelloFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl TrelloClient {
    pub fn new(key: String, token: String) -> Result<Self, String> {
        let valid_secret = |value: &str| {
            !value.trim().is_empty()
                && value.chars().count() <= 1024
                && !value.chars().any(char::is_control)
        };
        if !valid_secret(&key) || !valid_secret(&token) {
            return Err("Trello API Key 或 Token 格式无效".to_string());
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(TIMEOUT_SECONDS))
            .build()
            .map_err(|_| "无法初始化 Trello 网络客户端".to_string())?;
        Ok(Self {
            client,
            key: key.trim().to_string(),
            token: token.trim().to_string(),
        })
    }

    fn url(&self, path: &str, extra: &[(&str, &str)]) -> Result<reqwest::Url, TrelloError> {
        let mut url = reqwest::Url::parse(&format!("{API_ROOT}/{path}"))
            .map_err(|_| TrelloError::new(TrelloFailureKind::Api, "Trello 地址构造失败"))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("key", &self.key);
            query.append_pair("token", &self.token);
            for (name, value) in extra {
                query.append_pair(name, value);
            }
        }
        Ok(url)
    }

    fn redact(&self, value: &str) -> String {
        value
            .replace(&self.key, "[redacted]")
            .replace(&self.token, "[redacted]")
    }

    async fn get<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        extra: &[(&str, &str)],
    ) -> Result<T, TrelloError> {
        let url = self.url(path, extra)?;
        let response = self.client.get(url).send().await.map_err(|error| {
            let kind = if error.is_timeout() || error.is_connect() {
                TrelloFailureKind::Network
            } else {
                TrelloFailureKind::Api
            };
            TrelloError::new(kind, "无法连接 Trello，请检查网络后重试")
        })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|_| TrelloError::new(TrelloFailureKind::Network, "读取 Trello 响应失败"))?;
        if !status.is_success() {
            let detail = self.redact(&body);
            let detail = detail.chars().take(240).collect::<String>();
            let (kind, prefix) = match status.as_u16() {
                401 | 403 => (TrelloFailureKind::Unauthorized, "Trello 凭据无效或已过期"),
                404 => (TrelloFailureKind::NotFound, "Trello 资源不存在或无权访问"),
                429 => (TrelloFailureKind::RateLimited, "Trello 请求过于频繁"),
                _ => (TrelloFailureKind::Api, "Trello API 请求失败"),
            };
            return Err(TrelloError::new(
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
            .map_err(|_| TrelloError::new(TrelloFailureKind::Api, "Trello 返回了无法解析的数据"))
    }

    pub async fn validate(&self) -> Result<(), TrelloError> {
        let _: serde_json::Value = self.get("members/me", &[("fields", "id")]).await?;
        Ok(())
    }

    pub async fn list_boards(&self) -> Result<Vec<TrelloBoardSummary>, TrelloError> {
        #[derive(Deserialize)]
        struct ApiBoard {
            id: String,
            name: String,
            url: String,
            #[serde(default)]
            closed: bool,
        }
        let mut boards: Vec<ApiBoard> = self
            .get(
                "members/me/boards",
                &[("fields", "name,url,closed"), ("filter", "all")],
            )
            .await?;
        boards.sort_by_key(|board| board.name.to_lowercase());
        Ok(boards
            .into_iter()
            .map(|board| TrelloBoardSummary {
                id: board.id,
                name: board.name,
                url: board.url,
                closed: board.closed,
                selected: false,
            })
            .collect())
    }

    pub async fn board_snapshot(&self, board_id: &str) -> Result<TrelloBoardSnapshot, TrelloError> {
        validate_board_id(board_id)?;
        #[derive(Deserialize)]
        struct ApiBoard {
            id: String,
            name: String,
            url: String,
        }
        #[derive(Deserialize)]
        struct ApiList {
            id: String,
            name: String,
            #[serde(default)]
            closed: bool,
            #[serde(default)]
            pos: f64,
            #[serde(default)]
            cards: Vec<ApiCard>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ApiBadges {
            #[serde(default, rename = "checkItems")]
            check_items: u32,
            #[serde(default, rename = "checkItemsChecked")]
            check_items_checked: u32,
            #[serde(default)]
            comments: u32,
            #[serde(default)]
            attachments: u32,
            #[serde(default)]
            description: bool,
            #[serde(default)]
            subscribed: bool,
            #[serde(default)]
            votes: u32,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ApiCard {
            id: String,
            name: String,
            #[serde(default)]
            desc: String,
            #[serde(default)]
            url: String,
            #[serde(default)]
            closed: bool,
            #[serde(default)]
            pos: f64,
            #[serde(default)]
            id_list: String,
            #[serde(default)]
            id_labels: Vec<String>,
            #[serde(default)]
            badges: Option<ApiBadges>,
            #[serde(default)]
            id_members: Vec<String>,
            #[serde(default)]
            due: Option<String>,
            #[serde(default)]
            due_complete: bool,
            #[serde(default)]
            date_last_activity: Option<String>,
        }
        #[derive(Deserialize)]
        struct ApiLabel {
            id: String,
            #[serde(default)]
            name: String,
            #[serde(default)]
            color: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ApiMember {
            id: String,
            #[serde(default)]
            full_name: String,
            #[serde(default)]
            username: String,
            #[serde(default)]
            avatar_url: Option<String>,
        }

        let board_path = format!("boards/{board_id}");
        let lists_path = format!("boards/{board_id}/lists");
        let labels_path = format!("boards/{board_id}/labels");
        let members_path = format!("boards/{board_id}/members");
        let board: ApiBoard = self.get(&board_path, &[("fields", "name,url")]).await?;
        let mut api_lists: Vec<ApiList> = self
            .get(
                &lists_path,
                &[
                    ("cards", "open"),
                    ("fields", "name,closed,pos"),
                    ("card_fields", "id,name,desc,url,closed,pos,idList,idLabels,idMembers,due,dueComplete,dateLastActivity,badges"),
                    ("filter", "all"),
                ],
            )
            .await?;
        let api_labels: Vec<ApiLabel> = self
            .get(&labels_path, &[("fields", "name,color"), ("limit", "1000")])
            .await?;
        let api_members: Vec<ApiMember> = self
            .get(&members_path, &[("fields", "fullName,username,avatarUrl")])
            .await?;

        let mut total_cards = 0usize;
        let mut truncated = false;
        api_lists.sort_by(|left, right| {
            left.pos
                .partial_cmp(&right.pos)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let lists = api_lists
            .into_iter()
            .map(|list| {
                let mut cards = list.cards;
                cards.sort_by(|left, right| {
                    left.pos
                        .partial_cmp(&right.pos)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                let remaining = MAX_CARDS_PER_BOARD.saturating_sub(total_cards);
                if cards.len() > remaining {
                    truncated = true;
                    cards.truncate(remaining);
                }
                total_cards += cards.len();
                TrelloList {
                    id: list.id,
                    name: list.name,
                    closed: list.closed,
                    pos: list.pos,
                    cards: cards
                        .into_iter()
                        .map(|card| TrelloCard {
                            id: card.id,
                            name: card.name,
                            desc: truncate_card_text(&card.desc),
                            url: card.url,
                            closed: card.closed,
                            pos: card.pos,
                            list_id: card.id_list,
                            label_ids: card.id_labels,
                            member_ids: card.id_members,
                            due: card.due,
                            due_complete: card.due_complete,
                            last_activity: card.date_last_activity,
                            check_items: card.badges.as_ref().map_or(0, |badge| badge.check_items),
                            check_items_checked: card
                                .badges
                                .as_ref()
                                .map_or(0, |badge| badge.check_items_checked),
                            comments: card.badges.as_ref().map_or(0, |badge| badge.comments),
                            attachments: card.badges.as_ref().map_or(0, |badge| badge.attachments),
                            has_description: card
                                .badges
                                .as_ref()
                                .is_some_and(|badge| badge.description),
                            subscribed: card.badges.as_ref().is_some_and(|badge| badge.subscribed),
                            votes: card.badges.as_ref().map_or(0, |badge| badge.votes),
                        })
                        .collect(),
                }
            })
            .collect();

        Ok(TrelloBoardSnapshot {
            format_version: 2,
            board_id: board.id,
            name: board.name,
            url: board.url,
            synced_at: crate::domain::unix_now(),
            partial: truncated,
            lists,
            labels: api_labels
                .into_iter()
                .map(|label| TrelloLabel {
                    id: label.id,
                    name: label.name,
                    color: normalize_label_color(label.color.as_deref()),
                })
                .collect(),
            members: api_members
                .into_iter()
                .map(|member| TrelloMember {
                    id: member.id,
                    full_name: member.full_name,
                    username: member.username,
                    avatar_url: member.avatar_url.filter(|url| url.starts_with("https://")),
                })
                .collect(),
        })
    }

    /// Latest action id used as the initial cursor. Trello returns actions in
    /// reverse chronological order, so the first item is the newest.
    pub async fn latest_action_cursor(
        &self,
        board_id: &str,
    ) -> Result<Option<String>, TrelloError> {
        validate_board_id(board_id)?;
        #[derive(Deserialize)]
        struct ApiAction {
            id: String,
        }
        let actions: Vec<ApiAction> = self
            .get(
                &format!("boards/{board_id}/actions"),
                &[("limit", "1"), ("filter", "all")],
            )
            .await?;
        Ok(actions.into_iter().next().map(|action| action.id))
    }

    pub async fn has_actions_since(
        &self,
        board_id: &str,
        cursor: &str,
    ) -> Result<bool, TrelloError> {
        validate_board_id(board_id)?;
        #[derive(Deserialize)]
        struct ApiAction {
            id: String,
        }
        let actions: Vec<ApiAction> = self
            .get(
                &format!("boards/{board_id}/actions"),
                &[("limit", "1000"), ("since", cursor), ("filter", "all")],
            )
            .await?;
        // Treat the cursor itself as already-seen even if Trello's `since`
        // boundary is inclusive; otherwise every poll would look dirty.
        Ok(actions.iter().any(|action| action.id != cursor))
    }
}

fn validate_board_id(board_id: &str) -> Result<(), TrelloError> {
    if !board_id.is_empty()
        && board_id.len() <= 80
        && board_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        Ok(())
    } else {
        Err(TrelloError::new(
            TrelloFailureKind::Api,
            "Trello 看板 ID 格式无效",
        ))
    }
}

fn normalize_label_color(color: Option<&str>) -> Option<String> {
    const COLORS: &[&str] = &[
        "yellow", "purple", "blue", "red", "green", "orange", "black", "sky", "pink", "lime",
    ];
    color
        .filter(|value| COLORS.contains(value))
        .map(str::to_string)
}

pub fn error_message(error: &TrelloError) -> String {
    error.message.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_colors_are_restricted_to_trello_vocabulary() {
        assert_eq!(
            normalize_label_color(Some("green")).as_deref(),
            Some("green")
        );
        assert_eq!(normalize_label_color(Some("javascript:alert(1)")), None);
        assert_eq!(normalize_label_color(None), None);
    }

    #[test]
    fn board_ids_are_limited_to_safe_path_characters() {
        assert!(validate_board_id("abcDEF123_-").is_ok());
        assert!(validate_board_id("../secret").is_err());
        assert!(validate_board_id("").is_err());
    }
}
