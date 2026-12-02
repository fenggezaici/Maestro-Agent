//! LLM adapter layer: one `LlmProvider` trait, per-vendor wire formats, and a
//! shared streaming transport. No SQLite, no Kernel — events flow out through
//! a channel so callers decide what to do with them.
mod anthropic;
mod catalog;
mod openai;
mod sse;

use std::{sync::Arc, time::Duration};

use futures_util::{future::BoxFuture, StreamExt};
use reqwest::Url;
use serde::Deserialize;
use tokio::sync::{mpsc, watch};

use crate::domain::{AppResult, ChatMessage, ToolCallSpec, ToolSpec};

pub use anthropic::AnthropicProvider;
pub use catalog::{fetch_models, model_catalog, CatalogModel, FetchedModel};
pub use openai::OpenAiProvider;
pub(crate) use sse::{Frame, SseDecoder};

// Deliberately no Debug/Serialize: credentials must not enter logs/events/database records.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    Openai,
    Deepseek,
    Anthropic,
    Ollama,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Deepseek => "deepseek",
            Self::Anthropic => "anthropic",
            Self::Ollama => "ollama",
        }
    }
}

// Clone 供后台记忆抽取复制 run 配置（key 只在内存中传递，不落日志/事件/数据库——
// 与 Debug/Serialize 的刻意缺失不冲突）。
#[derive(Clone)]
pub struct ChatConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub provider: Provider,
    pub reasoning: Option<String>,
    pub max_output: Option<u64>,
    /// Model context window, used by automatic compaction.
    pub context_window: Option<u64>,
    /// Stable per-conversation id. OpenCode gateways require it as
    /// `x-opencode-session` so requests can be routed/cached together.
    pub session: Option<String>,
    /// 前端模型能力表解析出的视觉支持——后端无模型目录，图像注入
    /// （read_file 工具结果）依此门控；非视觉模型走元数据降级。
    pub vision_capable: bool,
    /// 项目记忆开关（设置页「工作区记忆」，随 run 下发）：启用且有工作区时
    /// 注入 MEMORY.md 索引、追加记忆工具，并在成功轮次后调度后台抽取。
    pub memory_enabled: bool,
}

/// Loopback hosts may keep plaintext HTTP (local Ollama and proxies).
fn is_local_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]")
        || host.ends_with(".localhost")
}

impl ChatConfig {
    pub fn validate(&self) -> AppResult<Url> {
        if (self.api_key.trim().is_empty() && !matches!(self.provider, Provider::Ollama))
            || self.api_key.len() > 8192
            || self.api_key.chars().any(char::is_control)
        {
            return Err("API Key 不能为空或包含控制字符".into());
        }
        if self.model.trim().is_empty() || self.model.len() > 256 {
            return Err("Model 不能为空或过长".into());
        }
        let mut url =
            Url::parse(self.base_url.trim()).map_err(|_| "Base URL 格式无效".to_string())?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("Base URL 必须为 HTTP(S)，且不能含账号、查询参数或片段".into());
        }
        // Plaintext HTTP would expose the key on the wire; only local endpoints
        // (Ollama, local proxies) keep the http exception.
        if url.scheme() == "http" && !is_local_host(url.host_str().unwrap_or_default()) {
            return Err("Base URL 必须使用 HTTPS（本地地址除外）".into());
        }
        let path = url.path().trim_end_matches('/').to_string();
        let suffix = if matches!(self.provider, Provider::Anthropic) {
            "/messages"
        } else {
            "/chat/completions"
        };
        let endpoint = if path.ends_with(suffix) {
            path
        } else {
            format!("{path}{suffix}")
        };
        url.set_path(&endpoint);
        Ok(url)
    }

    pub fn redact(&self, message: &str) -> String {
        message
            .replace(
                if self.api_key.trim().is_empty() {
                    "\u{0}"
                } else {
                    self.api_key.trim()
                },
                "[redacted]",
            )
            .chars()
            .take(700)
            .filter(|character| !character.is_control() || *character == '\n')
            .collect()
    }
}

/// OpenCode Go/Zen gateways: their docs require a session header there, while
/// other providers must not receive it.
pub(crate) fn is_opencode_host(base_url: &str) -> bool {
    Url::parse(base_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "opencode.ai" || host.ends_with(".opencode.ai"))
}

/// Attach `x-opencode-session` when talking to an OpenCode gateway; every other
/// provider gets the request untouched. A fixed fallback covers sessionless
/// utility calls (model listing).
pub(crate) fn identity_headers(
    request: reqwest::RequestBuilder,
    config: &ChatConfig,
) -> reqwest::RequestBuilder {
    if is_opencode_host(&config.base_url) {
        request.header(
            "x-opencode-session",
            config.session.as_deref().unwrap_or("maestro-utility"),
        )
    } else {
        request
    }
}

/// Normalized streaming events every provider emits.
#[derive(Debug, PartialEq)]
pub enum StreamEvent {
    Token(String),
    /// Model reasoning/thinking channel (DeepSeek `reasoning_content`,
    /// Anthropic `thinking_delta`, inline `<think>` blocks).
    Reasoning(String),
    /// 计时边界事件：一段工具调用参数 delta 到达（DSH `isTokenDelta` 口径 —
    /// 非空 argumentsDelta 或 name 已知的 tool-call-delta 也算可见输出）。
    /// 载荷是本 chunk 的可见参数文本（name 或 arguments 片段），用于首
    /// token/decode 窗口打点与 live surface 估算（参数属于 provider 计费的
    /// 输出 token）；不转发 UI、不计入输出大小上限。
    ToolCallDelta(String),
    /// 中流失败后整步重发的打点（正文 Token 未流出时）：agent_loop 收到后
    /// 重置本 attempt 的计时与 metrics——DSH 口径下失败 attempt 不进统计。
    Retry,
    Usage {
        input: Option<u64>,
        output: Option<u64>,
        cache_hit: Option<u64>,
        cache_write: Option<u64>,
        reasoning: Option<u64>,
    },
    Done,
}

/// One model turn: either the stream completed (`done`, possibly with
/// `tool_calls` to execute) or it was cancelled.
#[derive(Default)]
pub struct TurnOutcome {
    pub done: bool,
    pub tool_calls: Vec<ToolCallSpec>,
    /// Streamed assistant text for this turn. Replayed into `messages` so the
    /// model keeps its own narration between tool calls.
    pub content: String,
    /// Provider thinking blocks replayed verbatim (Anthropic `thinking` /
    /// `redacted_thinking`); `None` for OpenAI-compatible providers.
    pub thinking: Option<serde_json::Value>,
    /// Provider stop/finish reason (`stop`, `length`, `end_turn`, `max_tokens`…).
    pub finish_reason: Option<String>,
    /// Tool-call fragments the provider streamed but the parser could not
    /// reconcile (e.g. missing function name) — zero when nothing was dropped.
    pub dropped_tool_calls: usize,
    /// Last input-token usage the provider reported on this turn. Feeds the
    /// compaction trigger (provider usage is authoritative over char
    /// estimates: it counts system prompt, tool schemas and framing).
    pub input_tokens: Option<u64>,
}

impl TurnOutcome {
    /// Cancelled/aborted turn: nothing the provider produced gets replayed.
    fn cancelled() -> Self {
        Self::default()
    }

    fn completed(parser: &mut dyn FrameParser) -> Self {
        let tool_calls = parser.drain_tool_calls();
        Self {
            done: true,
            dropped_tool_calls: parser.dropped_tool_call_count(),
            tool_calls,
            content: parser.take_content(),
            thinking: parser.take_thinking(),
            finish_reason: parser.finish_reason(),
            input_tokens: None,
        }
    }
}

/// A model provider: builds its wire payload and interprets its own frames.
/// Implementations stay Kernel-free — streaming events are pushed through
/// `events` for the agent loop to relay.
pub trait LlmProvider: Send + Sync {
    fn stream<'a>(
        self: Arc<Self>,
        config: &'a ChatConfig,
        messages: &'a [ChatMessage],
        tools: &'a [ToolSpec],
        cancel: &'a mut watch::Receiver<bool>,
        events: mpsc::UnboundedSender<StreamEvent>,
    ) -> BoxFuture<'a, AppResult<TurnOutcome>>;
}

/// Resolve the concrete provider implementation for a `Provider` variant.
/// The resolver seam is how tests substitute a stub without touching HTTP.
pub type ProviderResolver = Arc<dyn Fn(Provider) -> Arc<dyn LlmProvider> + Send + Sync>;

pub fn provider_for(provider: Provider) -> Arc<dyn LlmProvider> {
    match provider {
        Provider::Anthropic => Arc::new(AnthropicProvider),
        _ => Arc::new(OpenAiProvider),
    }
}

/// Per-provider frame interpretation. Implemented by each vendor module; the
/// shared transport feeds `Frame`s and drains accumulated tool calls at Done.
pub(crate) trait FrameParser: Send {
    fn handle(&mut self, frame: Frame) -> AppResult<Vec<StreamEvent>>;
    /// End of the HTTP body; error when the provider's own finish marker was
    /// never seen (truncated stream).
    fn finish(&mut self) -> AppResult<Vec<StreamEvent>>;
    fn drain_tool_calls(&mut self) -> Vec<ToolCallSpec>;
    /// 最近一次 drain 丢弃的残缺碎片数（累积了 id/args 但始终缺 name）——
    /// 网关发出无法归并的调用时据此区分「模型没发」与「发了没解析出来」。
    fn dropped_tool_call_count(&self) -> usize {
        0
    }
    /// Streamed assistant text accumulated this attempt; taken when the turn
    /// completes so the caller can replay it into `messages`.
    fn take_content(&mut self) -> String;
    /// Provider thinking blocks captured this attempt (Anthropic only).
    fn take_thinking(&mut self) -> Option<serde_json::Value> {
        None
    }
    /// Provider stop/finish reason observed on this attempt, if any.
    fn finish_reason(&self) -> Option<String> {
        None
    }
    /// 中流重试清空 per-attempt 状态：半截 tool-call 参数、`<think>` 缓冲等
    /// 不得拼接到重发 attempt 的流上。
    fn reset(&mut self);
}

/// Translate our neutral `ToolSpec` list into the provider's wire shape.
pub(crate) fn wire_tools(tools: &[ToolSpec], anthropic: bool) -> serde_json::Value {
    if anthropic {
        tools
            .iter()
            .map(|tool| {
                serde_json::json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect()
    } else {
        tools
            .iter()
            .map(|tool| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    },
                })
            })
            .collect()
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OUTPUT_BYTES: usize = 1048576;

/// Shared HTTP/SSE transport: send the request, feed frames through the
/// provider's parser, forward normalized events, honor cancellation and the
/// output size cap.
const RETRY_MAX_RETRIES: usize = 5;
const RETRY_INITIAL_DELAY_MS: u64 = 2_000;
const RETRY_MAX_DELAY_MS: u64 = 30_000;
/// 流中途断开的整请求重发上限：只允许在可见正文 Token 还没产出时重发
/// （reasoning/tool-arg delta 不阻断——重生成仅让思考折叠段出现重复），
/// 否则会让正文从头生成、UI 出现重复文本。
const STREAM_RETRY_MAX: usize = 3;

fn should_retry_stream(content_seen: u64, stream_retries: usize, retryable: bool) -> bool {
    content_seen == 0 && stream_retries < STREAM_RETRY_MAX && retryable
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 524)
}

fn retryable_error(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_timeout() || error.is_request()
}

fn retryable_stream_error(error: &reqwest::Error) -> bool {
    error.is_decode() || error.is_body() || error.is_timeout() || error.is_request()
}

fn is_sse_response(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"))
}

fn stream_error_message(error: &reqwest::Error, config: &ChatConfig) -> String {
    let detail = config
        .redact(&error.to_string())
        .chars()
        .take(200)
        .collect::<String>();
    if error.is_timeout() {
        format!("等待模型流超时：{detail}")
    } else if error.is_decode() {
        format!("模型流响应体解码失败（网关/代理提前关闭或分块传输损坏）：{detail}（可重试本轮）")
    } else if error.is_body() {
        format!("模型流响应体传输中断：{detail}（可重试本轮）")
    } else {
        format!("读取模型流失败，网络连接已中断：{detail}")
    }
}

fn retry_after_ms(response: &reqwest::Response) -> Option<u64> {
    let headers = response.headers();
    if let Some(value) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
    {
        if let Ok(ms) = value.parse::<f64>() {
            return Some(ms.max(0.0) as u64);
        }
    }
    headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<f64>().ok())
        .map(|seconds| (seconds.max(0.0) * 1000.0) as u64)
}

fn retry_delay(attempt: usize, retry_after: Option<u64>) -> Duration {
    if let Some(ms) = retry_after {
        return Duration::from_millis(ms.min(RETRY_MAX_DELAY_MS));
    }
    let base = RETRY_INITIAL_DELAY_MS.saturating_mul(1u64 << attempt.min(4));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.subsec_nanos())
        .unwrap_or(0);
    let jitter = (base as f64 * 0.25 * (nanos as f64 / 1_000_000_000.0)) as u64;
    Duration::from_millis((base + jitter).min(RETRY_MAX_DELAY_MS))
}

pub(crate) async fn stream_common(
    config: &ChatConfig,
    request: reqwest::RequestBuilder,
    parser: &mut dyn FrameParser,
    cancel: &mut watch::Receiver<bool>,
    events: mpsc::UnboundedSender<StreamEvent>,
) -> AppResult<TurnOutcome> {
    if *cancel.borrow() {
        return Ok(TurnOutcome::cancelled());
    }
    let host = request
        .try_clone()
        .and_then(|builder| builder.build().ok())
        .and_then(|request| request.url().host_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into());
    let mut attempt = 0usize;
    let response = loop {
        let Some(builder) = request.try_clone() else {
            return Err("模型请求无法重试".into());
        };
        let result = tokio::select! {
            biased;
            _ = cancel.changed() => return Ok(TurnOutcome::cancelled()),
            response = builder.send() => response,
        };
        match result {
            Ok(response) => {
                let status = response.status().as_u16();
                if response.status().is_success()
                    || !retryable_status(status)
                    || attempt >= RETRY_MAX_RETRIES
                {
                    break response;
                }
                let delay = retry_delay(attempt, retry_after_ms(&response));
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = cancel.changed() => return Ok(TurnOutcome::cancelled()),
                }
                attempt += 1;
            }
            Err(error) => {
                if attempt < RETRY_MAX_RETRIES && retryable_error(&error) {
                    let delay = retry_delay(attempt, None);
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = cancel.changed() => return Ok(TurnOutcome::cancelled()),
                    }
                    attempt += 1;
                    continue;
                }
                return Err(if error.is_timeout() {
                    format!("模型连接超时（{host}）")
                } else if error.is_connect() {
                    format!("无法连接模型服务（{host}）：连接被拒绝或不可达")
                } else if error.is_request() {
                    format!("无法连接模型服务（{host}）：TLS/请求错误")
                } else {
                    format!("无法连接模型服务（{host}）：{error}")
                });
            }
        }
    };
    if !response.status().is_success() {
        let code = response.status().as_u16();
        // Surface the provider's own error body (e.g. "Model Not Exist") so the
        // user sees the real reason instead of a generic guess — still redacted.
        let body = response.text().await.unwrap_or_default();
        let detail = config.redact(&body).chars().take(300).collect::<String>();
        let suffix = if detail.trim().is_empty() {
            String::new()
        } else {
            format!("：{}", detail.trim())
        };
        return Err(match code {
            401 | 403 => format!("模型服务 HTTP {code}：请检查 API Key 与访问权限{suffix}"),
            429 => format!("模型服务 HTTP 429：请求过多或配额不足{suffix}"),
            _ => format!("模型服务返回 HTTP {code}，请检查 Base URL 与 Model{suffix}"),
        });
    }
    if !is_sse_response(&response) {
        return Err("模型服务未返回 text/event-stream，请确认接口支持 stream: true".into());
    }
    let mut body = response.bytes_stream();
    let mut decoder = SseDecoder::new();
    let mut output_bytes = 0usize;
    let mut deltas_seen = 0u64;
    let mut stream_retries = 0usize;
    let mut content_seen = 0u64;
    let mut last_input_tokens: Option<u64> = None;
    macro_rules! finish_turn {
        () => {{
            let mut outcome = TurnOutcome::completed(parser);
            outcome.input_tokens = last_input_tokens;
            return Ok(outcome);
        }};
    }
    let mut process = |frames: Vec<Frame>,
                       parser: &mut dyn FrameParser,
                       events: &mpsc::UnboundedSender<StreamEvent>,
                       deltas_seen: &mut u64,
                       content_seen: &mut u64|
     -> AppResult<bool> {
        for frame in frames {
            for event in parser.handle(frame)? {
                if let StreamEvent::Usage { input, .. } = &event {
                    if input.is_some() {
                        last_input_tokens = *input;
                    }
                }
                if let StreamEvent::Token(ref token) = event {
                    output_bytes += token.len();
                    *content_seen += 1;
                    if output_bytes > MAX_OUTPUT_BYTES {
                        return Err("模型回复超过 1 MiB 限制".into());
                    }
                }
                if matches!(
                    event,
                    StreamEvent::Token(_)
                        | StreamEvent::Reasoning(_)
                        | StreamEvent::ToolCallDelta(_)
                ) {
                    *deltas_seen += 1;
                }
                let done = matches!(event, StreamEvent::Done);
                let _ = events.send(event);
                if done {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    };
    loop {
        if *cancel.borrow() {
            return Ok(TurnOutcome::cancelled());
        }
        let chunk = tokio::select! {
            biased;
            _ = cancel.changed() => return Ok(TurnOutcome::cancelled()),
            // Watch notifications can be missed around receiver clones; polling
            // the value guarantees stop within 250ms regardless.
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                if *cancel.borrow() {
                    return Ok(TurnOutcome::cancelled());
                }
                continue;
            }
            chunk = tokio::time::timeout(CHUNK_TIMEOUT, body.next()) => chunk.map_err(|_| "等待模型 token 超时".to_string())?,
        };
        match chunk {
            Some(Ok(bytes)) => {
                if process(
                    decoder.push(&bytes)?,
                    parser,
                    &events,
                    &mut deltas_seen,
                    &mut content_seen,
                )? {
                    finish_turn!();
                }
            }
            Some(Err(error)) => {
                if should_retry_stream(content_seen, stream_retries, retryable_stream_error(&error))
                {
                    let Some(builder) = request.try_clone() else {
                        return Err(stream_error_message(&error, config));
                    };
                    let delay = retry_delay(stream_retries, None);
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = cancel.changed() => return Ok(TurnOutcome::cancelled()),
                    }
                    let retried = tokio::select! {
                        biased;
                        _ = cancel.changed() => return Ok(TurnOutcome::cancelled()),
                        response = builder.send() => response,
                    };
                    match retried {
                        Ok(next) if next.status().is_success() && is_sse_response(&next) => {
                            stream_retries += 1;
                            decoder = SseDecoder::new();
                            parser.reset();
                            body = next.bytes_stream();
                            let _ = events.send(StreamEvent::Retry);
                            continue;
                        }
                        Ok(next) if !next.status().is_success() => {
                            return Err(format!("模型服务返回 HTTP {}", next.status().as_u16()));
                        }
                        Ok(_) => {
                            return Err(
                                "模型服务未返回 text/event-stream，请确认接口支持 stream: true"
                                    .into(),
                            );
                        }
                        Err(next_error) => return Err(stream_error_message(&next_error, config)),
                    }
                }
                let message = stream_error_message(&error, config);
                return Err(if deltas_seen > 0 {
                    format!("{message}；已生成内容已保留")
                } else {
                    message
                });
            }
            None => {
                if process(
                    decoder.finish()?,
                    parser,
                    &events,
                    &mut deltas_seen,
                    &mut content_seen,
                )? {
                    finish_turn!();
                }
                for event in parser.finish()? {
                    let done = matches!(event, StreamEvent::Done);
                    let _ = events.send(event);
                    if done {
                        finish_turn!();
                    }
                }
                finish_turn!();
            }
        }
    }
}

pub(crate) fn http_client() -> AppResult<reqwest::Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT_ENCODING,
        reqwest::header::HeaderValue::from_static("identity"),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        // OpenCode (and similar gateways) reject generic SDK/HTTP-library UAs.
        .user_agent(concat!("Maestro-Agent/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| "无法初始化模型 HTTP 客户端".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_endpoint_rejects_unsafe_credentials_and_redacts_key() {
        let mut config = ChatConfig {
            api_key: "test-secret".into(),
            base_url: "https://example.com/v1/".into(),
            model: "test-model".into(),
            provider: Provider::Openai,
            reasoning: None,
            max_output: None,
            context_window: None,
            session: None,
            vision_capable: false,
            memory_enabled: false,
        };
        assert_eq!(
            config.validate().unwrap().as_str(),
            "https://example.com/v1/chat/completions"
        );
        assert!(!config.redact("error test-secret").contains("test-secret"));
        for url in [
            "file:///tmp/model",
            "https://user:pass@example.com/v1",
            "https://example.com/v1?key=test-secret",
            "http://remote.example.com/v1",
        ] {
            config.base_url = url.into();
            assert!(config.validate().is_err(), "{url}");
        }
        for url in ["http://localhost:11434/v1", "http://127.0.0.1:1234/v1"] {
            config.base_url = url.into();
            assert!(config.validate().is_ok(), "{url}");
        }
        assert!(
            crate::domain::validate_messages(&[ChatMessage::text("system", "bypass")]).is_err()
        );
    }

    fn config_for(base_url: &str, session: Option<&str>) -> ChatConfig {
        ChatConfig {
            api_key: "test-secret".into(),
            base_url: base_url.into(),
            model: "test-model".into(),
            provider: Provider::Openai,
            reasoning: None,
            max_output: None,
            context_window: None,
            session: session.map(str::to_string),
            vision_capable: false,
            memory_enabled: false,
        }
    }

    #[test]
    fn opencode_gateway_gets_a_stable_session_header() {
        assert!(is_opencode_host("https://opencode.ai/zen/go/v1"));
        assert!(is_opencode_host("https://sub.opencode.ai/v1"));
        assert!(!is_opencode_host("https://api.openai.com/v1"));
        assert!(!is_opencode_host("https://notopencode.ai/v1"));

        let client = reqwest::Client::new();
        let url = "https://opencode.ai/zen/go/v1/chat/completions";
        let opencode = config_for("https://opencode.ai/zen/go/v1", Some("maestro-7"));
        let request = identity_headers(client.post(url), &opencode)
            .build()
            .unwrap();
        assert_eq!(
            request.headers().get("x-opencode-session").unwrap(),
            "maestro-7"
        );

        let fallback = config_for("https://opencode.ai/zen/go/v1", None);
        let request = identity_headers(client.post(url), &fallback)
            .build()
            .unwrap();
        assert_eq!(
            request.headers().get("x-opencode-session").unwrap(),
            "maestro-utility"
        );

        let other = config_for("https://api.openai.com/v1", Some("maestro-7"));
        let request = identity_headers(client.post(url), &other).build().unwrap();
        assert!(request.headers().get("x-opencode-session").is_none());
    }

    #[test]
    fn stream_retry_only_before_the_first_visible_content_delta() {
        // content_seen 只计正文 Token：reasoning/tool-arg delta 不阻断重发
        // （重生成只让思考折叠段重复，正文不会产生可见重复）。
        assert!(should_retry_stream(0, 0, true));
        assert!(should_retry_stream(0, STREAM_RETRY_MAX - 1, true));
        // 正文 Token 已流出 → 重发会从头生成正文导致可见重复，禁止。
        assert!(!should_retry_stream(1, 0, true));
        // 重试耗尽、错误不可重试 → 禁止。
        assert!(!should_retry_stream(0, STREAM_RETRY_MAX, true));
        assert!(!should_retry_stream(0, 0, false));
    }
}
