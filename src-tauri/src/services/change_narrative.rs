//! 白话变更说明生成（plannotator 式 change narrative）。
//!
//! 每个完成且留有文件变更的 run 收尾后，detached 后台任务用当前 provider
//! 生成三段式 markdown 说明（总览/逐文件/影响面），落 `run_change_narratives`
//! 表并发 `ChangeNarrativeReady` 事件。失败对用户无感：只落 audit。

use crate::adapters::llm::{ChatConfig, StreamEvent};
use crate::domain::{merge_file_changes, ChatMessage};
use crate::services::kernel::Kernel;
use std::sync::Arc;
use tokio::sync::watch;

/// 输入预算：用户意图 4KB、每文件 before/after 各 6KB、总拼贴 ≤32KB。
const PROMPT_BUDGET: usize = 4096;
const FILE_BUDGET: usize = 6144;
const TOTAL_BUDGET: usize = 32768;

pub struct NarrativeJob {
    pub run_id: i64,
    pub session_id: i64,
    pub prompt: String,
    pub config: ChatConfig,
}

/// 每 run 独立——无单飞/合并：并发上限即同时收尾的 run 数，天然有界。
pub fn schedule(kernel: &Arc<Kernel>, job: NarrativeJob) {
    let kernel = kernel.clone();
    tauri::async_runtime::spawn(async move {
        // pending 先行：卡片立即显示「生成中」。
        if kernel
            .record_change_narrative(job.run_id, job.session_id, "pending".into(), String::new())
            .await
            .is_err()
        {
            return;
        }
        kernel.emit_change_narrative_ready(job.run_id);
        let outcome = run_narrative(&kernel, &job).await;
        let (status, text) = match outcome {
            Ok(text) => ("done", text),
            Err(reason) => {
                kernel
                    .audit_change_narrative(job.run_id, format!("生成失败：{reason}"))
                    .await;
                ("failed", String::new())
            }
        };
        let _ = kernel
            .record_change_narrative(job.run_id, job.session_id, status.into(), text)
            .await;
        kernel.emit_change_narrative_ready(job.run_id);
    });
}

fn clip(text: &str, budget: usize) -> String {
    if text.chars().count() > budget {
        text.chars().take(budget).collect::<String>() + "\n…（截断）"
    } else {
        text.to_string()
    }
}

/// 组装 user 消息：意图 + 逐文件净差。总预算内按文件顺序取舍——放不下的
/// 文件留 path+计数（说明仍提文件名，内容省略）。
pub(crate) fn narrative_prompt(prompt: &str, changes: &[crate::domain::RunFileChange]) -> String {
    let merged = merge_file_changes(changes.to_vec());
    let mut body = format!("[用户意图]\n{}\n\n[变更文件]", clip(prompt, PROMPT_BUDGET));
    for change in &merged {
        let header = format!(
            "\n\n### {} (+{}/−{})",
            change.path, change.added, change.removed
        );
        let content = format!(
            "{}\n[改动前]\n{}\n[改动后]\n{}",
            header,
            clip(&change.before, FILE_BUDGET),
            clip(&change.after, FILE_BUDGET)
        );
        if body.len() + content.len() <= TOTAL_BUDGET {
            body.push_str(&content);
        } else {
            body.push_str(&header);
            body.push_str("（内容过大，略）");
        }
    }
    body
}

const NARRATIVE_SYSTEM: &str = "你是代码变更说明撰写者。根据用户意图与逐文件改动，用直白的中文描述这次改动做了什么。

输出固定三段 markdown（不要其他内容）：
**总览**：一段话说明这轮改动的目的与做法。
**逐文件**：每文件一条 bullet（`路径`：功能层面改了什么——新增/修改/删除了哪些函数、逻辑或配置，不要罗列行号）。
**影响面**：依赖、接口、数据流或模块边界的变化；没有则写「无外部影响」。

规则：
- 用功能语言而非 diff 语言（说「新增了重试逻辑」而非「第 42 行加了 while」）
- 不确定的行为不要编造，拿不准就写「疑似」
- 不超过 400 字";

async fn run_narrative(kernel: &Arc<Kernel>, job: &NarrativeJob) -> Result<String, String> {
    let changes = kernel
        .run_changes(job.run_id)
        .await
        .map_err(|error| format!("读取变更失败：{error}"))?;
    if changes.is_empty() {
        return Err("无变更记录".into());
    }
    let messages = vec![
        ChatMessage::text("system", NARRATIVE_SYSTEM),
        ChatMessage::text("user", narrative_prompt(&job.prompt, &changes)),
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
    .map_err(|_| "生成请求超时".to_string())?
    .map_err(|error| format!("生成请求失败：{error}"))?;
    if !streamed.done {
        return Err("生成请求未完成".into());
    }
    let mut text = String::new();
    while let Ok(event) = rx.try_recv() {
        if let StreamEvent::Token(token) = event {
            text.push_str(&token);
        }
    }
    if text.trim().is_empty() {
        return Err("生成输出为空".into());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::RunFileChange;

    fn change(path: &str, before: &str, after: &str) -> RunFileChange {
        RunFileChange {
            path: path.into(),
            added: 3,
            removed: 1,
            before: before.into(),
            after: after.into(),
            created_at: 0,
        }
    }

    #[test]
    fn narrative_prompt_includes_intent_and_files() {
        let body = narrative_prompt("修一下登录跳转", &[change("src/a.ts", "old", "new")]);
        assert!(body.contains("修一下登录跳转"));
        // merge_file_changes 用 LCS 重算净差：old→new = +1/−1，非行数累加值。
        assert!(body.contains("src/a.ts (+1/−1)"));
        assert!(body.contains("[改动前]\nold"));
        assert!(body.contains("[改动后]\nnew"));
    }

    #[test]
    fn narrative_prompt_merges_same_path_rows() {
        let rows = vec![change("a.ts", "v1", "v2"), change("a.ts", "v2", "v3")];
        let body = narrative_prompt("x", &rows);
        // 合并后净差 = first before + last after，只出现一次该文件头。
        assert_eq!(body.matches("### a.ts").count(), 1);
        assert!(body.contains("v1"));
        assert!(body.contains("v3"));
    }

    #[test]
    fn narrative_prompt_clips_oversized_file_content() {
        let huge = "x".repeat(FILE_BUDGET * 3);
        let body = narrative_prompt("p", &[change("big.rs", &huge, &huge)]);
        assert!(body.len() < FILE_BUDGET * 3);
        assert!(body.contains("（截断）"));
    }

    #[test]
    fn narrative_prompt_keeps_header_when_budget_exhausted() {
        let mut rows = Vec::new();
        // 填满预算：每个文件内容逼近 6KB×2，多文件挤爆 32KB。
        for i in 0..8 {
            rows.push(change(
                &format!("f{i}.rs"),
                &"a".repeat(FILE_BUDGET),
                &"b".repeat(FILE_BUDGET),
            ));
        }
        let body = narrative_prompt("p", &rows);
        assert!(body.len() <= TOTAL_BUDGET + 256);
        // 末尾被挤掉的文件仍留文件名+计数。
        assert!(body.contains("### f7.rs"));
        assert!(body.contains("（内容过大，略）"));
    }
}
