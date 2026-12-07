//! 后台记忆抽取：每个成功完成的非 Plan 主循环轮次后，用一次性 LLM 调用
//! 复盘本轮对话并写入项目记忆。设计对齐 ZCode 的后台记忆 Agent，差异在
//! 执行形态——ZCode 是多轮工具循环（全历史 + 写权限白名单），这里是一次性
//! 结构化输出：输入有界（仅本轮 transcript）、无工具攻击面、成本可预测；
//! 记忆文件很小（正文随清单全量嵌入），多轮 Read 的收益有限。
//!
//! 失败对用户完全无感：不阻塞 finish、不报错到 UI，只落 audit；
//! 连续失败 3 次熔断到应用重启（与 compaction 熔断同构）。
use std::{
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex},
};

use tokio::sync::watch;

use crate::{
    adapters::llm::{ChatConfig, StreamEvent},
    domain::{ChatMessage, MemoryEntry, MemoryType, SessionDetail},
    services::kernel::Kernel,
};

/// 单次抽取的输入快照——detached 任务自足，不回读 kernel 运行态。
pub struct ExtractionJob {
    pub run_id: i64,
    pub session_id: i64,
    pub workspace_root: PathBuf,
    pub config: ChatConfig,
}

/// 调度器状态（kernel 持有）：一次只跑一个抽取，运行中新任务合并保留最新；
/// failures 为连续失败计数，达熔断上限后本轮进程不再抽取。
#[derive(Default)]
pub struct ExtractionState {
    running: bool,
    pending: Option<ExtractionJob>,
    failures: u32,
}

pub type SharedExtractionState = StdMutex<ExtractionState>;

const FAILURE_BREAKER: u32 = 3;
const MAX_OPS_PER_EXTRACTION: usize = 5;
/// 已有记忆正文嵌入预算：文件本身很小（单条 ≤8KB 上限），6KB 覆盖典型项目；
/// 超预算时 manifest 自动降级为只列条目头（adapters::memory::manifest）。
const MEMORY_BODY_BUDGET: usize = 6 * 1024;
/// transcript 单段截断：输出太长时保留头尾以外的中间省略由调用方自行控制，
/// 这里直接截断——抽取只需要「发生了什么」而非逐字全文。
const TRANSCRIPT_SECTION_CHARS: usize = 3000;

/// 一次抽取结束后的状态结算（纯函数便于单测）：成功清零失败计数、失败累加；
/// 未熔断时取出合并的下一个任务，熔断或无任务时调度循环终止并清空 pending。
fn settle(
    state: &mut ExtractionState,
    outcome: Result<(), String>,
) -> (Option<(u32, String)>, Option<ExtractionJob>) {
    let failure_audit = match outcome {
        Ok(()) => {
            state.failures = 0;
            None
        }
        Err(reason) => {
            state.failures += 1;
            Some((state.failures, reason))
        }
    };
    let next = match state.pending.take() {
        Some(job) if state.failures < FAILURE_BREAKER => Some(job),
        _ => {
            state.running = false;
            state.pending = None;
            None
        }
    };
    (failure_audit, next)
}

/// 调度一次抽取。所有廉价跳过判定都在调用方（run 收尾处）与本函数前置：
/// 熔断、合并、隐性失败都不产生任何用户可见信号。
pub fn schedule(kernel: &Arc<Kernel>, state: &Arc<SharedExtractionState>, job: ExtractionJob) {
    let spawn_job = {
        let mut guard = state.lock().unwrap();
        if guard.failures >= FAILURE_BREAKER {
            return;
        }
        if guard.running {
            // 合并语义：只保留最新快照——它包含更新的对话回合。
            guard.pending = Some(job);
            return;
        }
        guard.running = true;
        Some(job)
    };
    let Some(job) = spawn_job else { return };
    let kernel = kernel.clone();
    let state = state.clone();
    tauri::async_runtime::spawn(async move {
        let mut current = job;
        loop {
            let outcome = run_extraction(&kernel, &current).await;
            // 先在锁内结算状态（不得跨 await 持锁——std guard 非 Send），
            // 再在锁外做审计 IO。
            let (failure_audit, next) = {
                let mut guard = state.lock().unwrap();
                settle(&mut guard, outcome)
            };
            if let Some((failures, reason)) = failure_audit {
                // 审计而非日志：用户无感，但事后可查（含熔断瞬间）。
                kernel
                    .audit_memory_extraction(
                        current.run_id,
                        format!("抽取失败（连续 {failures} 次）：{reason}"),
                    )
                    .await;
            }
            match next {
                Some(job) => current = job,
                None => break,
            }
        }
    });
}

/// 值得抽取的用户输入判定：CJK 字符按字计、拉丁词按空白分词（≥2 字符）计，
/// 合计 ≥3 才算有实质内容——修正 ZCode 纯空白分词对中文不友好的缺陷
/// （整句中文只算一个「词」，纯中文短句永不触发）。
fn has_substance(text: &str) -> bool {
    let words = text
        .split_whitespace()
        .filter(|token| token.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 2)
        .count();
    let cjk = text
        .chars()
        .filter(|c| ('\u{3400}'..='\u{9fff}').contains(c))
        .count();
    cjk + words >= 3
}

/// 本轮主 Agent 是否已直接操作过记忆工具——是则跳过抽取（对齐 ZCode 的
/// direct-memory-write 短路：对话内已处理，不重复提炼）。
fn used_memory_tools(detail: &SessionDetail, run_id: i64) -> bool {
    detail.tools.iter().any(|call| {
        call.run_id == run_id && matches!(call.tool.as_str(), "save_memory" | "forget_memory")
    })
}

fn transcript_of(detail: &SessionDetail, run_id: i64) -> Option<String> {
    let run = detail.runs.iter().find(|run| run.id == run_id)?;
    if !has_substance(&run.prompt) {
        return None;
    }
    if used_memory_tools(detail, run_id) {
        return None;
    }
    let truncate = |text: &str| -> String {
        if text.chars().count() > TRANSCRIPT_SECTION_CHARS {
            text.chars()
                .take(TRANSCRIPT_SECTION_CHARS)
                .collect::<String>()
                + "\n…（截断）"
        } else {
            text.to_string()
        }
    };
    let tools: Vec<_> = detail
        .tools
        .iter()
        .filter(|call| call.run_id == run_id)
        .collect();
    let start = tools.len().saturating_sub(12);
    let tool_lines = tools[start..]
        .iter()
        .map(|call| {
            format!(
                "- {} · {}",
                call.tool,
                call.detail
                    .replace(['\n', '\r'], " ")
                    .chars()
                    .take(120)
                    .collect::<String>()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!(
        "用户：{}\n\n助手：{}\n\n执行过的工具：\n{}",
        truncate(&run.prompt),
        truncate(&run.output),
        if tool_lines.is_empty() {
            "（无）".into()
        } else {
            tool_lines
        }
    ))
}

const EXTRACTION_SYSTEM: &str = "你是记忆提取器。复盘最近一次对话回合，判断是否有值得跨会话保留的项目记忆。只输出以下两种之一：
1. 严格 JSON 数组（```json 代码块或裸数组均可）：每个元素是 {\"op\":\"upsert\",\"name\":\"kebab-case\",\"type\":\"user|feedback|project|reference\",\"description\":\"单行索引描述\",\"body\":\"正文\"} 或 {\"op\":\"delete\",\"name\":\"...\"}
2. 文本 Nothing to save.（没有值得保存的内容时——只输出这句，不要解释）

规则：
- 只提取四类：user（用户身份/专长/偏好）、feedback（用户对工作方式的纠正或确认，body 含 **Why:** 与 **How to apply:**）、project（代码与 git 历史看不出的项目目标/约束/进展，相对日期改写为绝对日期）、reference（外部资源指针）
- 不要提取：可从代码、git 历史或项目说明文件推导的内容；只对当前对话有意义的临时信息；已有记忆已覆盖的内容
- 已有相似记忆时用相同 name 做 upsert 更新；确认错误的记忆用 delete；不换名重复建档
- 用户明确要求记住的必须保存；明确要求忘掉的必须 delete
- name 为 1-64 位 kebab-case（小写字母/数字/单连字符）；description 单行不超过 200 字符；body 不超过 8KB
- 最多输出 5 个操作";

enum ParsedExtraction {
    Nothing,
    Ops(Vec<MemoryOp>),
    Malformed,
}

struct MemoryOp {
    upsert: bool,
    name: String,
    memory_type: Option<MemoryType>,
    description: String,
    body: String,
}

/// 容错解析抽取输出：先找「Nothing to save」短路；否则截取最外层 `[...]`
/// 按 JSON 数组严格解析。找不到数组视为 Nothing（模型唠叨但没给操作——
/// 重试不会更好，只会烧 token）；找到数组但 JSON 非法才算 Malformed。
fn parse_extraction_output(text: &str) -> ParsedExtraction {
    let trimmed = text.trim();
    // 找不到数组一律按 Nothing 处理：模型唠叨但没给操作时重试不会更好，
    // 只会烧 token——只有「给了数组但 JSON 非法」才计入熔断失败。
    let (Some(start), Some(end)) = (trimmed.find('['), trimmed.rfind(']')) else {
        return ParsedExtraction::Nothing;
    };
    if end <= start {
        return ParsedExtraction::Nothing;
    }
    let array: Result<Vec<serde_json::Value>, _> = serde_json::from_str(&trimmed[start..=end]);
    let array = match array {
        Ok(array) => array,
        Err(_) => return ParsedExtraction::Malformed,
    };
    let mut ops = Vec::new();
    for value in array.into_iter().take(MAX_OPS_PER_EXTRACTION) {
        let op = value.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let name = value
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        match op {
            "upsert" => ops.push(MemoryOp {
                upsert: true,
                name,
                memory_type: value
                    .get("type")
                    .and_then(|v| v.as_str())
                    .and_then(MemoryType::parse),
                description: value
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                body: value
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            }),
            "delete" => ops.push(MemoryOp {
                upsert: false,
                name,
                memory_type: None,
                description: String::new(),
                body: String::new(),
            }),
            _ => {}
        }
    }
    ParsedExtraction::Ops(ops)
}

/// 一次性抽取调用：复用 summarize 的「小请求 + 无工具 + 超时」形态。
async fn run_extraction(kernel: &Arc<Kernel>, job: &ExtractionJob) -> Result<(), String> {
    let detail = kernel
        .session_detail(job.session_id)
        .await
        .map_err(|error| format!("读取会话失败：{error}"))?;
    let Some(transcript) = transcript_of(&detail, job.run_id) else {
        // 无实质输入或本轮已直接操作记忆——正常跳过，不算失败。
        return Ok(());
    };
    let memory_dir =
        crate::adapters::memory::project_memory_dir(&kernel.maestro_dir(), &job.workspace_root);
    let existing = crate::adapters::memory::manifest(&memory_dir, MEMORY_BODY_BUDGET);
    let messages = vec![
        ChatMessage::text("system", EXTRACTION_SYSTEM),
        ChatMessage::text(
            "user",
            format!("[最近一轮对话]\n{transcript}\n\n[已有记忆]\n{existing}"),
        ),
    ];
    let config = ChatConfig {
        api_key: job.config.api_key.clone(),
        base_url: job.config.base_url.clone(),
        model: job.config.model.clone(),
        provider: job.config.provider,
        reasoning: None,
        max_output: Some(2000),
        context_window: None,
        session: job.config.session.clone(),
        vision_capable: false,
        memory_enabled: false,
    };
    let provider = kernel.llm_provider(&config);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    // sender 必须活到请求结束：watch sender drop 会让 changed() 立即完成，
    // stream_common 会把尚未开始的 utility 请求误判为取消。
    let (_cancel_tx, mut cancel) = watch::channel(false);
    let streamed = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        provider
            .clone()
            .stream(&config, &messages, &[], &mut cancel, tx),
    )
    .await
    .map_err(|_| "抽取请求超时".to_string())?
    .map_err(|error| format!("抽取请求失败：{error}"))?;
    if !streamed.done {
        return Err("抽取请求未完成".into());
    }
    let mut text = String::new();
    while let Ok(event) = rx.try_recv() {
        if let StreamEvent::Token(token) = event {
            text.push_str(&token);
        }
    }
    if text.trim().is_empty() {
        return Err("抽取输出为空".into());
    }
    match parse_extraction_output(&text) {
        ParsedExtraction::Nothing => Ok(()),
        ParsedExtraction::Malformed => Err("抽取输出 JSON 无法解析".into()),
        ParsedExtraction::Ops(ops) => {
            if ops.is_empty() {
                return Ok(());
            }
            let dir = crate::adapters::memory::ensure_project_dir(
                &kernel.maestro_dir(),
                &job.workspace_root,
            )?;
            let mut applied = 0usize;
            let mut rejected = 0usize;
            for op in ops {
                if op.upsert {
                    let Some(memory_type) = op.memory_type else {
                        rejected += 1;
                        continue;
                    };
                    let entry = MemoryEntry {
                        name: op.name.clone(),
                        memory_type,
                        description: op.description.clone(),
                        body: op.body.clone(),
                    };
                    match crate::adapters::memory::save(&dir, &entry) {
                        Ok(()) => applied += 1,
                        Err(_) => rejected += 1,
                    }
                } else {
                    match crate::adapters::memory::forget(&dir, &op.name) {
                        Ok(_) => applied += 1,
                        Err(_) => rejected += 1,
                    }
                }
            }
            if applied > 0 {
                kernel
                    .audit_memory_extraction(
                        job.run_id,
                        format!("已写入 {applied} 条记忆操作（拒绝 {rejected} 条）"),
                    )
                    .await;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(run_id: i64) -> ExtractionJob {
        ExtractionJob {
            run_id,
            session_id: 1,
            workspace_root: PathBuf::from("D:/ws"),
            config: ChatConfig {
                api_key: String::new(),
                base_url: String::new(),
                model: String::new(),
                provider: crate::adapters::llm::Provider::Openai,
                reasoning: None,
                max_output: None,
                context_window: None,
                session: None,
                vision_capable: false,
                memory_enabled: false,
            },
        }
    }

    #[test]
    fn settle_success_resets_failures_and_dequeues_pending() {
        let mut state = ExtractionState {
            running: true,
            pending: Some(job(2)),
            failures: 2,
        };
        let (audit, next) = settle(&mut state, Ok(()));
        assert!(audit.is_none());
        assert_eq!(state.failures, 0);
        assert_eq!(next.map(|job| job.run_id), Some(2));
        assert!(state.running, "有后续任务时循环仍在跑");
    }

    #[test]
    fn settle_failure_counts_and_breaker_trips_at_limit() {
        // 前两次失败：未熔断，pending 仍出队。
        let mut state = ExtractionState {
            running: true,
            pending: Some(job(2)),
            failures: 0,
        };
        let (audit, next) = settle(&mut state, Err("boom".into()));
        assert_eq!(audit, Some((1, "boom".to_string())));
        assert!(next.is_some());
        assert_eq!(state.failures, 1);

        // 连续失败达到熔断上限：pending 清空、循环终止、running 复位。
        let mut state = ExtractionState {
            running: true,
            pending: Some(job(3)),
            failures: FAILURE_BREAKER - 1,
        };
        let (audit, next) = settle(&mut state, Err("boom".into()));
        assert_eq!(audit.map(|(count, _)| count), Some(FAILURE_BREAKER));
        assert!(next.is_none());
        assert!(!state.running);
        assert!(state.pending.is_none(), "熔断后合并任务一并丢弃");
    }

    #[test]
    fn substance_gate_counts_cjk_chars_and_latin_words() {
        assert!(!has_substance("继续"));
        assert!(!has_substance("ok"));
        assert!(!has_substance(""));
        assert!(has_substance("把按钮颜色改成蓝色"));
        assert!(has_substance("use pnpm please"));
        assert!(!has_substance("um"));
    }

    #[test]
    fn parse_output_accepts_fenced_and_bare_json() {
        let fenced = "```json\n[{\"op\":\"upsert\",\"name\":\"pnpm-only\",\"type\":\"project\",\"description\":\"d\",\"body\":\"b\"}]\n```";
        match parse_extraction_output(fenced) {
            ParsedExtraction::Ops(ops) => {
                assert_eq!(ops.len(), 1);
                assert_eq!(ops[0].name, "pnpm-only");
                assert_eq!(ops[0].memory_type, Some(MemoryType::Project));
            }
            _ => panic!("fenced json must parse"),
        }
        let bare = "[{\"op\":\"delete\",\"name\":\"stale\"}]";
        match parse_extraction_output(bare) {
            ParsedExtraction::Ops(ops) => {
                assert!(!ops[0].upsert);
                assert_eq!(ops[0].name, "stale");
            }
            _ => panic!("bare json must parse"),
        }
    }

    #[test]
    fn parse_output_nothing_and_malformed() {
        assert!(matches!(
            parse_extraction_output("Nothing to save."),
            ParsedExtraction::Nothing
        ));
        // 无数组的唠叨按 Nothing 处理（不烧熔断额度）。
        assert!(matches!(
            parse_extraction_output("我觉得没什么可记的"),
            ParsedExtraction::Nothing
        ));
        assert!(matches!(
            parse_extraction_output("[{broken json]"),
            ParsedExtraction::Malformed
        ));
        // 空数组 = 合法但无操作。
        match parse_extraction_output("[]") {
            ParsedExtraction::Ops(ops) => assert!(ops.is_empty()),
            _ => panic!("empty array is valid"),
        }
        // 未知 op 被丢弃。
        match parse_extraction_output("[{\"op\":\"explode\",\"name\":\"x\"}]") {
            ParsedExtraction::Ops(ops) => assert!(ops.is_empty()),
            _ => panic!("unknown ops are dropped, not malformed"),
        }
    }

    #[test]
    fn transcript_requires_substance_and_skips_memory_tool_rounds() {
        // transcript_of 依赖 SessionDetail 完整结构，这里只验证门槛函数本身
        // （集成路径由 kernel 测试覆盖）。
        assert!(!has_substance("好"));
        assert!(has_substance("记住这个项目的分支策略"));
    }
}
