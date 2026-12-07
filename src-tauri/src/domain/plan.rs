use serde::Serialize;

use crate::domain::error::AppResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    Approved,
    Rejected,
    Invalidated,
}

impl PlanStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Invalidated => "invalidated",
        }
    }
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanDecision {
    Approve,
    Reject,
    /// 用户选择修订：源计划立即作废，后续由替代计划接管。
    Revise,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanHandoffKind {
    Implement,
    Revise,
}

/// 计划审批后的类型化交接：前端只传计划 id 与动作，正文由后端从数据库
/// 权威 draft 生成，避免把机器指令伪装成用户消息或信任客户端副本。
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanHandoff {
    pub kind: PlanHandoffKind,
    pub plan_id: i64,
}

const PLAN_MARKDOWN_BUDGET: usize = 5200;
const TRUNCATED_MARK: &str = "\n…（内容过长已截断）";

fn truncate_utf8_prefix(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_string();
    }
    let mut end = budget.saturating_sub(TRUNCATED_MARK.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{TRUNCATED_MARK}", &text[..end])
}

/// 与审批卡一致的 auditable Markdown；仅用于模型交接，不进入用户气泡。
pub fn plan_draft_markdown(draft: &PlanDraft) -> String {
    let steps = draft
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| format!("{}. {}", index + 1, step))
        .collect::<Vec<_>>()
        .join("\n");
    let diffs = if draft.diffs.is_empty() {
        "（未提供逐文件 Diff）".to_string()
    } else {
        draft
            .diffs
            .iter()
            .map(|diff| {
                format!(
                    "### {}\n**修改前**\n```\n{}\n```\n**修改后**\n```\n{}\n```",
                    diff.path, diff.before, diff.after
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    format!(
        "# {}\n\n{}\n\n## 实施步骤\n{}\n\n## 预期变更\n{}",
        draft.title, draft.summary, steps, diffs
    )
}

/// 应用生成的隐藏交接上下文。它是 system 上下文而不是用户输入；正文仍
/// 持久化进 run_messages，保证中断后的后续轮次能回放同一事实。
pub fn plan_handoff_context(kind: PlanHandoffKind, draft: &PlanDraft) -> String {
    let instruction = match kind {
        PlanHandoffKind::Implement => {
            "用户已批准以下实施计划。当前用户消息只是实施触发；请按计划直接修改文件、运行必要验证，并在完成后总结实际改动与验证结果。不要重新输出计划。"
        }
        PlanHandoffKind::Revise => {
            "用户已选择修订以下实施计划，当前用户消息包含用户的修改反馈。当前仍处于 Plan 模式：不要修改文件；完成分析后必须再次调用 exit_plan_mode 提交修订后的计划，不要只输出文字说明。"
        }
    };
    format!(
        "【系统生成的计划交接上下文】\n{}\n\n【计划正文】\n{}",
        instruction,
        truncate_utf8_prefix(&plan_draft_markdown(draft), PLAN_MARKDOWN_BUDGET)
    )
}

/// Task-tracker step status, rendered live by the frontend plan panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub description: String,
    pub status: PlanStepStatus,
}

/// Bounded contract for the model-supplied `update_plan` payload.
pub fn validate_plan_steps(steps: &[PlanStep]) -> AppResult<()> {
    if steps.is_empty() || steps.len() > 50 {
        return Err("update_plan 需要 1–50 个步骤".into());
    }
    let mut ids = std::collections::HashSet::new();
    for step in steps {
        if step.id.trim().is_empty()
            || step.id.chars().count() > 64
            || step.description.trim().is_empty()
            || step.description.chars().count() > 1024
        {
            return Err("update_plan 的 id 须为 1–64 字符、description 须为 1–1024 字符".into());
        }
        if !ids.insert(step.id.as_str()) {
            return Err(format!("update_plan 的步骤 id 重复：{}", step.id));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProposedDiff {
    pub path: String,
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanDraft {
    pub title: String,
    pub summary: String,
    pub steps: Vec<String>,
    #[serde(default)]
    pub diffs: Vec<ProposedDiff>,
}

impl PlanDraft {
    pub fn validate(&self) -> AppResult<()> {
        if self.title.trim().is_empty()
            || self.title.len() > 256
            || self.summary.len() > 16384
            || self.steps.is_empty()
            || self.steps.len() > 20
            || self.steps.iter().any(|step| step.len() > 4096)
            || self.diffs.len() > 20
            || self
                .diffs
                .iter()
                .any(|diff| diff.path.len() > 512 || diff.before.len() + diff.after.len() > 65536)
        {
            return Err("Invalid or oversized plan proposal".into());
        }
        for diff in &self.diffs {
            if diff.path.is_empty()
                || diff.path.starts_with('/')
                || diff.path.contains(['\\', ':'])
                || diff
                    .path
                    .split('/')
                    .any(|part| part == ".." || part.is_empty())
            {
                return Err("Proposed diff paths must be relative and scoped".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanCard {
    pub id: i64,
    pub session_id: i64,
    pub run_id: i64,
    pub status: PlanStatus,
    pub draft: PlanDraft,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_contract_and_paths_are_scoped() {
        let mut draft = PlanDraft {
            title: "proposal".into(),
            summary: "not applied".into(),
            steps: vec!["review".into()],
            diffs: vec![ProposedDiff {
                path: "docs/plan.md".into(),
                before: String::new(),
                after: "proposal".into(),
            }],
        };
        draft.validate().unwrap();
        for path in ["../outside", "/absolute", "C:\\file", "docs/../file"] {
            draft.diffs[0].path = path.into();
            assert!(draft.validate().is_err());
        }
    }

    fn step(id: &str, description: &str) -> PlanStep {
        PlanStep {
            id: id.into(),
            description: description.into(),
            status: PlanStepStatus::Pending,
        }
    }

    #[test]
    fn task_plan_steps_are_bounded_and_unique() {
        validate_plan_steps(&[step("1", "read"), step("2", "edit")]).unwrap();
        assert!(validate_plan_steps(&[]).is_err());
        assert!(validate_plan_steps(&[step("", "read")]).is_err());
        assert!(validate_plan_steps(&[step("1", "  ")]).is_err());
        assert!(validate_plan_steps(&[step(&"x".repeat(65), "read")]).is_err());
        assert!(validate_plan_steps(&[step("1", &"x".repeat(1025))]).is_err());
        assert!(validate_plan_steps(&[step("1", "read"), step("1", "edit")]).is_err());
    }

    #[test]
    fn handoff_context_is_typed_bounded_and_utf8_safe() {
        let mut draft = PlanDraft {
            title: "重构登录流程".into(),
            summary: "先只读分析".into(),
            steps: vec!["读取现状".into(), "提交计划".into()],
            diffs: vec![ProposedDiff {
                path: "src/auth.ts".into(),
                before: "前".repeat(4000),
                after: "后".repeat(4000),
            }],
        };
        let implement = plan_handoff_context(PlanHandoffKind::Implement, &draft);
        assert!(implement.contains("【系统生成的计划交接上下文】"));
        assert!(implement.contains("不要重新输出计划"));
        assert!(implement.contains("# 重构登录流程"));
        let revise = plan_handoff_context(PlanHandoffKind::Revise, &draft);
        assert!(revise.contains("exit_plan_mode"));
        assert!(revise.contains("当前仍处于 Plan 模式"));
        assert!(revise.len() < 7600, "context unexpectedly large: {}", revise.len());

        draft.steps[0] = "步".repeat(10000);
        let truncated = plan_handoff_context(PlanHandoffKind::Revise, &draft);
        assert!(truncated.contains("内容过长已截断"));
        assert!(truncated.len() <= 5200 + 512, "{}", truncated.len());
        assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());
    }
}
