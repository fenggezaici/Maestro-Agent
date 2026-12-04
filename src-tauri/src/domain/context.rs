use crate::domain::ChatMessage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemSection {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMessageRef {
    pub role: String,
    pub bytes: usize,
    pub truncated: bool,
    /// Source run for replayed/synthetic conversation items. System policy
    /// sections and compaction summaries have no single source run.
    pub run_id: Option<i64>,
    /// Exact run_messages.seq when this message came from the granular tool
    /// transcript; prompt/final-output synthesized items use None.
    pub seq: Option<i64>,
}

impl ContextMessageRef {
    pub fn synthetic(role: &str, content: &str, run_id: Option<i64>, seq: Option<i64>) -> Self {
        Self {
            role: role.into(),
            bytes: content.len(),
            truncated: content.contains(
                "
…
",
            ) || content.contains("…["),
            run_id,
            seq,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextProjection {
    pub schema_version: i64,
    pub system_sections: Vec<SystemSection>,
    pub messages: Vec<ChatMessage>,
    pub message_refs: Vec<ContextMessageRef>,
    pub compaction_operation_id: Option<String>,
    pub replayed_run_ids: Vec<i64>,
    pub omitted_run_ids: Vec<i64>,
    pub system_hash: String,
    pub prompt_hash: String,
    pub tools_hash: Option<String>,
    pub estimated_tokens: usize,
}

impl ContextProjection {
    pub fn new(
        messages: Vec<ChatMessage>,
        replayed_run_ids: Vec<i64>,
        compaction_operation_id: Option<String>,
        estimated_tokens: usize,
    ) -> Self {
        let system_sections = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == "system")
            .map(|(i, m)| SystemSection {
                name: format!("system_{i}"),
                content: m.content.clone(),
            })
            .collect();
        let message_refs = messages
            .iter()
            .map(|message| {
                ContextMessageRef::synthetic(&message.role, &message.content, None, None)
            })
            .collect();
        let system_hash = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_string(&system_sections)
                    .unwrap_or_default()
                    .as_bytes()
            )
        );
        let prompt_hash = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_string(&messages)
                    .unwrap_or_default()
                    .as_bytes()
            )
        );
        Self {
            schema_version: 1,
            system_sections,
            messages,
            message_refs,
            compaction_operation_id,
            replayed_run_ids,
            omitted_run_ids: Vec::new(),
            system_hash,
            prompt_hash,
            tools_hash: None,
            estimated_tokens,
        }
    }

    pub fn with_message_refs(
        messages: Vec<ChatMessage>,
        replayed_run_ids: Vec<i64>,
        compaction_operation_id: Option<String>,
        estimated_tokens: usize,
        message_refs: Vec<ContextMessageRef>,
    ) -> Self {
        let mut projection = Self::new(
            messages,
            replayed_run_ids,
            compaction_operation_id,
            estimated_tokens,
        );
        debug_assert_eq!(projection.messages.len(), message_refs.len());
        projection.message_refs = message_refs;
        projection
    }

    /// Bounded audit copy for SQLite: images already live in runs.images, and
    /// replayed text is available in its source rows. Keep enough content for
    /// inspection without amplifying long sessions into quadratic duplicate
    /// storage; prompt_hash is always computed before this redaction.
    pub fn for_storage(mut self) -> Self {
        const PER_MESSAGE: usize = 4096;
        const TOTAL: usize = 256 * 1024;
        let mut total = 0usize;
        for message in &mut self.messages {
            message.images = None;
            if message.content.len() > PER_MESSAGE {
                let keep = PER_MESSAGE / 2;
                let head: String = message.content.chars().take(keep).collect();
                let tail: String = message
                    .content
                    .chars()
                    .rev()
                    .take(keep)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                message.content = format!("{head}\n…[上下文快照单条消息已截断]…\n{tail}");
            }
            total += message.content.len();
        }
        if total > TOTAL {
            let messages = std::mem::take(&mut self.messages);
            let refs = std::mem::take(&mut self.message_refs);
            let mut kept = Vec::new();
            let mut kept_refs = Vec::new();
            let mut used = 0usize;
            for (index, message) in messages.into_iter().enumerate() {
                let len = message.content.len();
                if used + len > TOTAL {
                    break;
                }
                used += len;
                kept.push(message);
                if let Some(reference) = refs.get(index) {
                    kept_refs.push(reference.clone());
                }
            }
            self.messages = kept;
            self.message_refs = kept_refs;
        }
        self
    }
}

/// Stable audit hash of the exact tool declarations offered with a request.
pub fn hash_tool_specs(tools: &[crate::domain::ToolSpec]) -> String {
    let value = serde_json::json!(tools
        .iter()
        .map(|tool| serde_json::json!({
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
        }))
        .collect::<Vec<_>>());
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_copy_strips_images_and_keeps_refs_aligned() {
        let messages = (0..80)
            .map(|index| {
                let mut message = ChatMessage::text("user", "x".repeat(4096));
                if index == 0 {
                    message.images = Some(vec!["data:image/png;base64,xx".into()]);
                }
                message
            })
            .collect::<Vec<_>>();
        let projection = ContextProjection::new(messages, vec![], None, 1).for_storage();
        assert!(projection
            .messages
            .iter()
            .all(|message| message.images.is_none()));
        assert_eq!(projection.messages.len(), projection.message_refs.len());
        assert!(projection.messages.len() < 80);
        assert!(
            projection
                .messages
                .iter()
                .map(|message| message.content.len())
                .sum::<usize>()
                <= 256 * 1024
        );
    }
}
