//! OpenAI-compatible provider: `POST {base}/chat/completions` with
//! `stream: true`. Shared by OpenAI, DeepSeek and Ollama — same wire format,
//! plus the `reasoning_content`/`reasoning` delta channels and inline
//! `<think>…</think>` blocks some models emit inside `content`.
use std::{collections::BTreeMap, sync::Arc};

use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::domain::{AppResult, ChatMessage, ToolCallSpec, ToolSpec};

use super::{
    http_client, identity_headers, stream_common, wire_tools, ChatConfig, Frame, FrameParser,
    LlmProvider, StreamEvent, TurnOutcome,
};

pub struct OpenAiProvider;

/// OpenAI wire format: assistant tool_calls become function objects; tool
/// results travel as `role: "tool"` messages with `tool_call_id`.
/// OpenAI 的 tool 角色不支持图像——tool 消息携带的 images 折叠进紧随的
/// 合成 user 消息（业界标准做法）；文本里已附"[图像见下条消息]"指引。
fn openai_messages(messages: &[ChatMessage]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        let wire = if let Some(calls) = &message.tool_calls {
            json!({
                "role": "assistant",
                "content": if message.content.is_empty() { Value::Null } else { message.content.clone().into() },
                "tool_calls": calls.iter().map(|call| json!({
                    "id": call.id, "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments },
                })).collect::<Vec<_>>(),
            })
        } else if message.role == "tool" {
            json!({
                "role": "tool",
                "tool_call_id": message.tool_call_id.clone().unwrap_or_default(),
                "content": message.content,
            })
        } else if message.role == "user" && message.images.as_ref().is_some_and(|v| !v.is_empty()) {
            json!({ "role": "user", "content": openai_user_content(&message.content, message.images.as_deref().unwrap_or(&[])) })
        } else {
            json!({ "role": message.role, "content": message.content })
        };
        out.push(wire);
        // tool 消息携带图像：OpenAI tool 角色无图像语义，折叠为紧随的合成
        // user 消息——对话形状改变如实反映在 wire 层，模型经文本指引理解。
        if message.role == "tool" && message.images.as_ref().is_some_and(|v| !v.is_empty()) {
            out.push(json!({
                "role": "user",
                "content": openai_user_content("[以上工具结果附带的图像]", message.images.as_deref().unwrap_or(&[])),
            }));
        }
    }
    out
}

/// user 消息 content 数组：文本块 + 图像块（data URL 超 3.5MB 字符串上限的
/// 静默丢弃——深层兜底，正常路径的压缩管线远在阈值之下）。
fn openai_user_content(text: &str, images: &[String]) -> Vec<Value> {
    let mut content = vec![json!({ "type": "text", "text": text })];
    for url in images {
        if url.starts_with("data:") && url.len() < 3_500_000 {
            content.push(json!({ "type": "image_url", "image_url": { "url": url } }));
        }
    }
    content
}

impl LlmProvider for OpenAiProvider {
    fn stream<'a>(
        self: Arc<Self>,
        config: &'a ChatConfig,
        messages: &'a [ChatMessage],
        tools: &'a [ToolSpec],
        cancel: &'a mut watch::Receiver<bool>,
        events: mpsc::UnboundedSender<StreamEvent>,
    ) -> BoxFuture<'a, AppResult<TurnOutcome>> {
        Box::pin(async move {
            let url = config.validate()?;
            let client = http_client()?;
            let mut payload = json!({ "model": config.model.trim(), "stream": true });
            if !tools.is_empty() {
                payload["tools"] = wire_tools(tools, false);
            }
            payload["messages"] = openai_messages(messages).into();
            payload["stream_options"] = json!({ "include_usage": true });
            if let Some(level) = &config.reasoning {
                if !matches!(config.provider, super::Provider::Openai)
                    || !matches!(
                        level.as_str(),
                        "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                    )
                {
                    return Err("Unsupported reasoning strength for this provider/model".into());
                }
                payload["reasoning_effort"] = level.clone().into();
            }
            let mut request = identity_headers(
                client.post(url).header("Accept", "text/event-stream"),
                config,
            );
            if !config.api_key.is_empty() {
                request = request.bearer_auth(config.api_key.trim());
            }
            let mut parser = OpenAiParser::default();
            stream_common(config, request.json(&payload), &mut parser, cancel, events).await
        })
    }
}

/// OpenAI `choices[0].delta` → normalized events. Tool call fragments
/// accumulate by their stream `index` until the turn completes.
#[derive(Default)]
pub(crate) struct OpenAiParser {
    tool_calls: BTreeMap<u64, ToolCallSpec>,
    /// 已解析但缺 `function.name` 而被 drain 丢弃的碎片数——网关把调用
    /// 打成残缺 delta（vLLM/DSML 长上下文缺 START token 等）时据此取证。
    dropped: usize,
    saw_finish: bool,
    inside_think: bool,
    think_buf: String,
    /// Visible正文累计 —— 回放给下一轮 `messages`（reasoning 不回放，
    /// DeepSeek/OpenAI 要求历史只带 content）。
    content: String,
    finish_reason: Option<String>,
}

/// 把一条工具调用片段并入 index 键控累积表。name 依次回退
/// `/function/name` → 顶层 `name` → `function` 裸字符串（部分网关
/// 打平结构）；`append_args=true` 用于流式 arguments 分片（逐段追加），
/// `false` 用于终帧完整调用（只补空缺，防止与已流式片段重复拼接）。
/// 返回本片段的可见文本（首个 name 或新增 args），供打点用。
fn merge_call(
    tool_calls: &mut BTreeMap<u64, ToolCallSpec>,
    call: &Value,
    position: usize,
    append_args: bool,
) -> String {
    let index = call
        .get("index")
        .and_then(|i| i.as_u64())
        .unwrap_or(position as u64);
    let acc = tool_calls.entry(index).or_default();
    let mut text = String::new();
    if let Some(id) = call
        .get("id")
        .and_then(|i| i.as_str())
        .filter(|id| !id.is_empty())
    {
        if acc.id.is_empty() {
            acc.id = id.into();
        }
    }
    let name = call
        .pointer("/function/name")
        .and_then(|n| n.as_str())
        .or_else(|| call.get("name").and_then(|n| n.as_str()))
        .or_else(|| call.get("function").and_then(|f| f.as_str()));
    if let Some(name) = name.filter(|n| !n.is_empty()) {
        if acc.name.is_empty() {
            acc.name = name.into();
            text.push_str(name);
        }
    }
    let args = call
        .pointer("/function/arguments")
        .and_then(|a| a.as_str())
        .or_else(|| call.get("arguments").and_then(|a| a.as_str()));
    if let Some(args) = args.filter(|a| !a.is_empty()) {
        if append_args || acc.arguments.is_empty() {
            acc.arguments.push_str(args);
            text.push_str(args);
        }
    }
    text
}

impl OpenAiParser {
    /// Route streamed text through the `<think>` tag splitter: inside-tag text
    /// becomes `Reasoning`, outside becomes `Token`. Trailing partial tags are
    /// held until the next delta resolves them.
    fn emit_text(&mut self, text: &str, events: &mut Vec<StreamEvent>) {
        self.think_buf.push_str(text);
        loop {
            let tag = if self.inside_think {
                "</think>"
            } else {
                "<think>"
            };
            match self.think_buf.find(tag) {
                Some(pos) => {
                    let (head, rest) = self.think_buf.split_at(pos);
                    push_piece(head, self.inside_think, &mut self.content, events);
                    self.think_buf = rest[tag.len()..].to_string();
                    self.inside_think = !self.inside_think;
                }
                None => {
                    // Hold back the longest suffix that could still grow into the tag.
                    let keep = (1..tag.len())
                        .rev()
                        .find(|&n| self.think_buf.ends_with(&tag[..n]))
                        .unwrap_or(0);
                    let cut = self.think_buf.len() - keep;
                    let head: String = self.think_buf.drain(..cut).collect();
                    push_piece(&head, self.inside_think, &mut self.content, events);
                    break;
                }
            }
        }
    }
}

fn push_piece(piece: &str, inside: bool, content: &mut String, events: &mut Vec<StreamEvent>) {
    if piece.is_empty() {
        return;
    }
    if inside {
        events.push(StreamEvent::Reasoning(piece.into()));
    } else {
        content.push_str(piece);
        events.push(StreamEvent::Token(piece.into()));
    }
}

impl FrameParser for OpenAiParser {
    fn handle(&mut self, frame: Frame) -> AppResult<Vec<StreamEvent>> {
        let mut events = Vec::new();
        let value = match frame {
            Frame::Done => {
                events.push(StreamEvent::Done);
                return Ok(events);
            }
            Frame::Data(value) => value,
        };
        if let Some(usage) = value.get("usage") {
            events.push(StreamEvent::Usage {
                input: usage.get("prompt_tokens").and_then(|v| v.as_u64()),
                output: usage.get("completion_tokens").and_then(|v| v.as_u64()),
                // DeepSeek: prompt_cache_hit_tokens / OpenAI: cached_tokens
                cache_hit: usage
                    .get("prompt_cache_hit_tokens")
                    .or_else(|| usage.pointer("/prompt_tokens_details/cached_tokens"))
                    .and_then(|v| v.as_u64()),
                cache_write: usage
                    .get("prompt_cache_write_tokens")
                    .or_else(|| usage.pointer("/prompt_tokens_details/cache_creation_tokens"))
                    .and_then(|v| v.as_u64()),
                reasoning: usage
                    .pointer("/completion_tokens_details/reasoning_tokens")
                    .and_then(|v| v.as_u64()),
            });
        }
        if let Some(choice) = value.get("choices").and_then(|choices| choices.get(0)) {
            if let Some(reason) = choice
                .get("finish_reason")
                .and_then(|reason| reason.as_str())
            {
                self.saw_finish = true;
                self.finish_reason = Some(reason.to_string());
            }
            if let Some(content) = choice
                .pointer("/delta/content")
                .and_then(|content| content.as_str())
                .filter(|content| !content.is_empty())
            {
                self.emit_text(content, &mut events);
            }
            for key in ["reasoning_content", "reasoning"] {
                if let Some(text) = choice
                    .pointer(&format!("/delta/{key}"))
                    .and_then(|text| text.as_str())
                    .filter(|text| !text.is_empty())
                {
                    events.push(StreamEvent::Reasoning(text.into()));
                }
            }
            if let Some(calls) = choice
                .pointer("/delta/tool_calls")
                .and_then(|calls| calls.as_array())
            {
                // DSH isTokenDelta 口径：name 出现或 arguments 非空的 tool-call
                // delta 视为可见生成输出，是首 token/decode 窗口的打点边界。
                let mut delta_text = String::new();
                for (position, call) in calls.iter().enumerate() {
                    delta_text.push_str(&merge_call(&mut self.tool_calls, call, position, true));
                }
                if !delta_text.is_empty() {
                    events.push(StreamEvent::ToolCallDelta(delta_text));
                }
            }
            // 旧版单调用格式：delta.function_call{name,arguments} → index 0。
            if let Some(call) = choice
                .pointer("/delta/function_call")
                .filter(|call| call.is_object())
            {
                let text = merge_call(&mut self.tool_calls, call, 0, true);
                if !text.is_empty() {
                    events.push(StreamEvent::ToolCallDelta(text));
                }
            }
            // 部分网关在终帧把完整调用放在 message.tool_calls（而非 delta）——
            // delta 为空时整体采用，非空时 merge_call 只补缺位、不重复拼接。
            if let Some(calls) = choice
                .pointer("/message/tool_calls")
                .and_then(|calls| calls.as_array())
            {
                let mut delta_text = String::new();
                for (position, call) in calls.iter().enumerate() {
                    delta_text.push_str(&merge_call(&mut self.tool_calls, call, position, false));
                }
                if !delta_text.is_empty() {
                    events.push(StreamEvent::ToolCallDelta(delta_text));
                }
            }
        }
        Ok(events)
    }

    fn finish(&mut self) -> AppResult<Vec<StreamEvent>> {
        // Flush any held-back partial tag; an unclosed <think> block counts as
        // reasoning (some local models never emit the closing tag).
        let mut events = Vec::new();
        let tail = std::mem::take(&mut self.think_buf);
        let inside = self.inside_think;
        push_piece(&tail, inside, &mut self.content, &mut events);
        if !self.saw_finish {
            return Err("模型流提前结束，未收到结束标记".into());
        }
        events.push(StreamEvent::Done);
        Ok(events)
    }

    fn drain_tool_calls(&mut self) -> Vec<ToolCallSpec> {
        let (ready, dropped): (Vec<_>, Vec<_>) = std::mem::take(&mut self.tool_calls)
            .into_values()
            .partition(|call| !call.name.is_empty());
        self.dropped = dropped.len();
        ready
    }

    fn dropped_tool_call_count(&self) -> usize {
        self.dropped
    }

    fn take_content(&mut self) -> String {
        std::mem::take(&mut self.content)
    }

    fn finish_reason(&self) -> Option<String> {
        self.finish_reason.clone()
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(parser: &mut OpenAiParser, wire: &[u8]) -> Vec<StreamEvent> {
        let mut decoder = crate::adapters::llm::SseDecoder::new();
        let mut events = Vec::new();
        for byte in wire {
            for frame in decoder.push(&[*byte]).unwrap() {
                events.extend(parser.handle(frame).unwrap());
            }
        }
        events
    }

    #[test]
    fn tool_result_images_fold_into_synthetic_user_message() {
        let messages = vec![ChatMessage {
            role: "tool".into(),
            content: "[图像 100×80 已编码注入]".into(),
            tool_call_id: Some("call_1".into()),
            name: Some("read_file".into()),
            tool_calls: None,
            images: Some(vec!["data:image/png;base64,AAAA".into()]),
            thinking: None,
            is_error: false,
        }];
        let wire = openai_messages(&messages);
        assert_eq!(wire.len(), 2, "tool 文本 + 合成 user 图像消息");
        assert_eq!(wire[0]["role"], "tool");
        assert_eq!(wire[1]["role"], "user");
        let parts = wire[1]["content"]
            .as_array()
            .expect("user 内容须为分块数组");
        assert!(parts.iter().any(|part| part["type"] == "image_url"
            && part["image_url"]["url"] == "data:image/png;base64,AAAA"));
        assert!(parts.iter().any(|part| part["type"] == "text"));
    }

    #[test]
    fn tool_result_without_images_stays_single_message() {
        let messages = vec![ChatMessage {
            role: "tool".into(),
            content: "plain".into(),
            tool_call_id: Some("call_1".into()),
            name: None,
            tool_calls: None,
            images: None,
            thinking: None,
            is_error: false,
        }];
        assert_eq!(openai_messages(&messages).len(), 1);
    }

    #[test]
    fn truncated_streams_are_rejected() {
        let mut parser = OpenAiParser::default();
        feed(
            &mut parser,
            b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
        );
        assert!(parser.finish().is_err());
        let mut parser = OpenAiParser::default();
        feed(
            &mut parser,
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        );
        assert_eq!(parser.finish().unwrap().last(), Some(&StreamEvent::Done));
    }

    #[test]
    fn think_blocks_split_across_chunk_boundaries_become_reasoning() {
        let frames = [
            r#"data: {"choices":[{"delta":{"content":"答<thi"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"nk>推理一"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"段</think>正文"}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ];
        let wire = frames.join("\n\n") + "\n\ndata: [DONE]\n\n";
        let mut parser = OpenAiParser::default();
        let events = feed(&mut parser, wire.as_bytes());
        assert!(events.contains(&StreamEvent::Token("答".into())));
        assert!(events.contains(&StreamEvent::Reasoning("推理一".into())));
        assert!(events.contains(&StreamEvent::Reasoning("段".into())));
        assert!(events.contains(&StreamEvent::Token("正文".into())));
    }

    #[test]
    fn message_level_tool_calls_are_adopted() {
        // 部分网关把完整调用放在终帧 message.tool_calls（而非 delta）。
        let wire = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"想了一下\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"message\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut parser = OpenAiParser::default();
        feed(&mut parser, wire.as_bytes());
        let calls = parser.drain_tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments, "{\"path\":\"a\"}");
    }

    #[test]
    fn legacy_function_call_and_flat_names_are_parsed() {
        // 旧版 delta.function_call 与打平的 name/arguments 同样归并。
        let wire = concat!(
            "data: {\"choices\":[{\"delta\":{\"function_call\":{\"name\":\"list_dir\",\"arguments\":\"{\\\"dir\"}}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"function_call\":{\"arguments\":\"\\\":\\\"x\\\"}\"}}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"name\":\"grep_files\",\"arguments\":\"{\\\"q\\\":\\\"y\\\"}\"}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut parser = OpenAiParser::default();
        feed(&mut parser, wire.as_bytes());
        let calls = parser.drain_tool_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "list_dir");
        assert_eq!(calls[0].arguments, "{\"dir\":\"x\"}");
        assert_eq!(calls[1].name, "grep_files");
        assert_eq!(calls[1].arguments, "{\"q\":\"y\"}");
    }

    #[test]
    fn nameless_fragments_are_dropped_and_counted() {
        // 只来了 arguments 没有 name 的碎片：不执行，但计数用于异常取证。
        let wire = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c9\",\"function\":{\"arguments\":\"{\\\"a\\\":1}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut parser = OpenAiParser::default();
        feed(&mut parser, wire.as_bytes());
        assert!(parser.drain_tool_calls().is_empty());
        assert_eq!(parser.dropped_tool_call_count(), 1);
    }

    #[test]
    fn tool_call_deltas_accumulate_and_emit_at_done() {
        let wire = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\"a\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut parser = OpenAiParser::default();
        let events = feed(&mut parser, wire.as_bytes());
        // DSH isTokenDelta：带 name 或非空 arguments 的 tool-call delta 是
        // 有效增量 —— 首 token 与 decode 窗口由它打点，但参数本身不进正文。
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCallDelta("read_file{\"pa".into()),
                StreamEvent::ToolCallDelta("th\":\"a\"}".into()),
                StreamEvent::Done,
            ]
        );
        let calls = parser.drain_tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments, "{\"path\":\"a\"}");
    }
}
