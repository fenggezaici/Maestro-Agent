//! 上下文压缩的共享摘要能力：自动压缩（agent_loop 轮次中段）与手动压缩
//! （kernel `compact_session`）共用同一套「LLM 摘要 + 启发式兜底」。

use std::{sync::Arc, time::Duration};

use tokio::sync::{mpsc, watch};

use crate::adapters::llm::{ChatConfig, LlmProvider, StreamEvent};
use crate::domain::ChatMessage;

/// 零模型成本的机械折叠摘要：逐条截断拼接，永远是可用的兜底。
pub fn heuristic_summary(messages: &[ChatMessage]) -> String {
    let mut summary = String::from("[启发式压缩] 早期对话摘要：\n");
    for message in messages {
        summary.push_str(&format!(
            "- {}: {}\n",
            message.role,
            message.content.chars().take(300).collect::<String>()
        ));
    }
    summary.chars().take(12000).collect()
}

/// 付费一次小请求让模型压缩转录文本。任何失败（网络/超时/空输出）返回
/// `None`——调用方负责回退 `heuristic_summary`，压缩操作本身永不失败。
pub async fn summarize_with_model(
    provider: &Arc<dyn LlmProvider>,
    config: &ChatConfig,
    transcript: &str,
    cancel: &mut watch::Receiver<bool>,
) -> Option<String> {
    let summary_config = ChatConfig {
        api_key: config.api_key.clone(),
        base_url: config.base_url.clone(),
        model: config.model.clone(),
        provider: config.provider,
        reasoning: None,
        max_output: Some(1024),
        context_window: None,
        session: config.session.clone(),
        vision_capable: false,
        memory_enabled: false,
    };
    let messages = vec![
        ChatMessage::text(
            "system",
            "你是上下文压缩器。把下面的历史压缩成简洁中文摘要，必须保留：已完成的工作、涉及的文件路径、未完成事项、关键结论与风险。不要调用工具，不要编造。",
        ),
        ChatMessage::text("user", transcript),
    ];
    let (tx, mut rx) = mpsc::unbounded_channel();
    let streamed = tokio::time::timeout(
        Duration::from_secs(60),
        provider
            .clone()
            .stream(&summary_config, &messages, &[], cancel, tx),
    )
    .await
    .ok()?
    .ok()?;
    if !streamed.done {
        return None;
    }
    let mut text = String::new();
    while let Ok(event) = rx.try_recv() {
        if let StreamEvent::Token(token) = event {
            text.push_str(&token);
        }
    }
    (!text.trim().is_empty()).then_some(text)
}
