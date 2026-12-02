//! Outline REST adapter (read-only). Outline exposes an RPC-style API: every
//! method is a POST to `{base}/api/{method}` with a JSON body, authenticated
//! by a Bearer token created in Settings → API & Apps. Errors are normalized
//! and redacted so tokens cannot leak into logs, SQLite or the UI.
use serde::Deserialize;

use crate::domain::{OutlineCollectionSnapshot, OutlineDocNode, OutlineDocument};

const TIMEOUT_SECONDS: u64 = 20;
const MAX_COLLECTIONS: usize = 100;
pub const MAX_DOCUMENTS_PER_COLLECTION: usize = 500;

#[derive(Clone)]
pub struct OutlineClient {
    client: reqwest::Client,
    base_url: String,
    token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutlineFailureKind {
    Network,
    Unauthorized,
    NotFound,
    RateLimited,
    Api,
}

#[derive(Debug, Clone)]
pub struct OutlineError {
    pub kind: OutlineFailureKind,
    pub message: String,
}

impl OutlineError {
    fn new(kind: OutlineFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

pub fn error_message(error: &OutlineError) -> String {
    error.message.clone()
}

impl OutlineClient {
    pub fn new(base_url: String, token: String) -> Result<Self, String> {
        if token.trim().is_empty()
            || token.chars().count() > 1024
            || token.chars().any(char::is_control)
        {
            return Err("Outline API Key 格式无效".to_string());
        }
        if !base_url.starts_with("https://") && !base_url.starts_with("http://") {
            return Err("Outline 实例地址必须是 http(s) 地址".to_string());
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(TIMEOUT_SECONDS))
            .build()
            .map_err(|_| "无法初始化 Outline 网络客户端".to_string())?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.trim().to_string(),
        })
    }

    async fn post<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        body: serde_json::Value,
    ) -> Result<T, OutlineError> {
        let url = format!("{}/api/{method}", self.base_url);
        let response = self
            .client
            .post(url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", self.token),
            )
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                let kind = if error.is_timeout() || error.is_connect() {
                    OutlineFailureKind::Network
                } else {
                    OutlineFailureKind::Api
                };
                OutlineError::new(kind, "无法连接 Outline，请检查实例地址与网络后重试")
            })?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|_| OutlineError::new(OutlineFailureKind::Network, "读取 Outline 响应失败"))?;
        if !status.is_success() {
            let detail = text
                .replace(&self.token, "[redacted]")
                .chars()
                .take(240)
                .collect::<String>();
            let (kind, prefix) = match status.as_u16() {
                401 | 403 => (
                    OutlineFailureKind::Unauthorized,
                    "Outline 凭据无效或权限不足",
                ),
                404 => (OutlineFailureKind::NotFound, "Outline 资源不存在或无权访问"),
                429 => (OutlineFailureKind::RateLimited, "Outline 请求过于频繁"),
                _ => (OutlineFailureKind::Api, "Outline API 请求失败"),
            };
            return Err(OutlineError::new(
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
        serde_json::from_str(&text)
            .map_err(|_| OutlineError::new(OutlineFailureKind::Api, "Outline 返回了无法解析的数据"))
    }

    /// Credential validation: `auth.info` is the lightest authenticated method.
    pub async fn validate(&self) -> Result<(), OutlineError> {
        let _: serde_json::Value = self.post("auth.info", serde_json::json!({})).await?;
        Ok(())
    }

    pub async fn list_collections(&self) -> Result<Vec<OutlineCollectionSummary>, OutlineError> {
        let mut collections = Vec::new();
        let mut offset = 0usize;
        loop {
            let page: RpcPage<RpcCollection> = self
                .post(
                    "collections.list",
                    serde_json::json!({ "offset": offset, "limit": 25 }),
                )
                .await?;
            let count = page.data.len();
            for collection in page.data {
                collections.push(OutlineCollectionSummary {
                    id: collection.id,
                    name: collection.name,
                    url: format!("{}{}", self.base_url, collection.url),
                    selected: false,
                    archived: false,
                });
            }
            if count < 25 || collections.len() >= MAX_COLLECTIONS {
                break;
            }
            offset += count;
        }
        collections.truncate(MAX_COLLECTIONS);
        Ok(collections)
    }

    /// Collection snapshot: the document tree is flattened depth-first into a
    /// parent-linked list. Bodies are not included — they are fetched lazily
    /// per document because a full wiki can be arbitrarily large.
    pub async fn collection_snapshot(
        &self,
        collection_id: &str,
    ) -> Result<OutlineCollectionSnapshot, OutlineError> {
        if collection_id.is_empty() || collection_id.chars().count() > 100 {
            return Err(OutlineError::new(
                OutlineFailureKind::Api,
                "Outline 集合 ID 无效",
            ));
        }
        let response: RpcData<Vec<RpcTreeDocument>> = self
            .post(
                "collections.documents",
                serde_json::json!({ "id": collection_id }),
            )
            .await?;
        let mut documents = Vec::new();
        let mut stack: Vec<(Option<String>, RpcTreeDocument)> = response
            .data
            .into_iter()
            .rev()
            .map(|node| (None, node))
            .collect();
        while let Some((parent_id, node)) = stack.pop() {
            let id_valid = !node.id.is_empty() && node.id.chars().count() <= 100;
            if !id_valid {
                continue;
            }
            for child in node.children.into_iter().rev() {
                stack.push((Some(node.id.clone()), child));
            }
            documents.push(OutlineDocNode {
                id: node.id,
                title: node.title,
                parent_id,
                url: format!("{}{}", self.base_url, node.url),
                updated_at: node.updated_at,
            });
            if documents.len() >= MAX_DOCUMENTS_PER_COLLECTION {
                break;
            }
        }
        let partial = documents.len() >= MAX_DOCUMENTS_PER_COLLECTION;
        // Collection name/url come from the listing endpoint; the tree method
        // only carries documents. Snapshot naming happens in the caller.
        Ok(OutlineCollectionSnapshot {
            format_version: 1,
            collection_id: collection_id.to_string(),
            name: String::new(),
            url: String::new(),
            synced_at: crate::domain::unix_now(),
            partial,
            documents,
        })
    }

    /// Lazy document body fetch for the reader view.
    pub async fn document(&self, document_id: &str) -> Result<OutlineDocument, OutlineError> {
        if document_id.is_empty() || document_id.chars().count() > 100 {
            return Err(OutlineError::new(
                OutlineFailureKind::Api,
                "Outline 文档 ID 无效",
            ));
        }
        let response: RpcData<RpcDocument> = self
            .post("documents.info", serde_json::json!({ "id": document_id }))
            .await?;
        Ok(OutlineDocument {
            id: response.data.id,
            title: response.data.title,
            text: response.data.text,
            url: format!("{}{}", self.base_url, response.data.url),
            updated_at: response.data.updated_at,
        })
    }
}

pub struct OutlineCollectionSummary {
    pub id: String,
    pub name: String,
    pub url: String,
    pub selected: bool,
    pub archived: bool,
}

#[derive(Deserialize)]
struct RpcPage<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct RpcData<T> {
    data: T,
}

#[derive(Deserialize)]
struct RpcCollection {
    id: String,
    name: String,
    #[serde(default)]
    url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcTreeDocument {
    id: String,
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    children: Vec<RpcTreeDocument>,
    #[serde(default)]
    updated_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcDocument {
    id: String,
    title: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    updated_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_document_tree_for_flattening() {
        let json = r#"{"data": [
            {"id": "d1", "title": "根文档", "url": "/doc/root", "children": [
                {"id": "d2", "title": "子文档", "url": "/doc/child", "children": []}
            ]}
        ]}"#;
        let response: RpcData<Vec<RpcTreeDocument>> = serde_json::from_str(json).unwrap();
        assert_eq!(response.data.len(), 1);
        assert_eq!(response.data[0].children[0].id, "d2");
        assert_eq!(response.data[0].children[0].title, "子文档");
    }

    #[test]
    fn parses_document_body_with_missing_optional_fields() {
        let json = r##"{"data": {"id": "d1", "title": "正文", "text": "# 标题\n内容"}}"##;
        let response: RpcData<RpcDocument> = serde_json::from_str(json).unwrap();
        assert_eq!(response.data.text, "# 标题\n内容");
        assert!(response.data.updated_at.is_none());
    }

    #[test]
    fn rejects_blank_or_control_character_tokens() {
        assert!(OutlineClient::new("https://app.getoutline.com".into(), "  ".into()).is_err());
        assert!(OutlineClient::new("https://app.getoutline.com".into(), "ol_api_x".into()).is_ok());
        assert!(OutlineClient::new("not-a-url".into(), "ol_api_x".into()).is_err());
    }
}
