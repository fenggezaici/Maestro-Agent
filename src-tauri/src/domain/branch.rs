use crate::domain::{RunView, SessionBranch, SessionDetail};
use std::collections::{HashMap, HashSet};

fn effective_run_branch(run: &RunView, root_branch: Option<i64>) -> Option<i64> {
    run.branch_id.or(root_branch)
}

/// Ordered run ids visible from a branch: all runs on the branch itself, plus
/// ancestor-branch runs only up to the fork point that created each child.
pub fn visible_run_ids(branch_id: i64, branches: &[SessionBranch], runs: &[RunView]) -> Vec<i64> {
    let branches_by_id: HashMap<i64, &SessionBranch> =
        branches.iter().map(|branch| (branch.id, branch)).collect();
    let Some(target) = branches_by_id.get(&branch_id) else {
        return Vec::new();
    };
    let root_branch = branches
        .iter()
        .find(|branch| branch.session_id == target.session_id && branch.parent_branch_id.is_none())
        .map(|branch| branch.id);
    let mut visible = HashSet::new();
    let mut current = Some(branch_id);
    let mut cutoff = None;
    let mut guard = HashSet::new();
    while let Some(id) = current {
        if !guard.insert(id) {
            break;
        }
        let Some(branch) = branches_by_id.get(&id).copied() else {
            break;
        };
        for run in runs.iter().filter(|run| {
            effective_run_branch(run, root_branch) == Some(id)
                && cutoff.is_none_or(|through| run.id <= through)
        }) {
            visible.insert(run.id);
        }
        cutoff = branch.fork_run_id;
        current = branch.parent_branch_id;
    }
    let mut ids = visible.into_iter().collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

/// Restrict one fully loaded session detail to the active branch's visible
/// lineage. Branchless compactions are retained only when their boundary is
/// visible in that lineage; otherwise a sibling summary would leak context.
pub fn filter_detail_to_branch(
    mut detail: SessionDetail,
    branches: &[SessionBranch],
    branch_id: Option<i64>,
) -> SessionDetail {
    let Some(branch_id) = branch_id else {
        return detail;
    };
    if branches.is_empty() {
        return detail;
    }
    let visible: HashSet<i64> = visible_run_ids(branch_id, branches, &detail.runs)
        .into_iter()
        .collect();
    detail.runs.retain(|run| visible.contains(&run.id));
    detail.plans.retain(|plan| visible.contains(&plan.run_id));
    detail
        .metrics
        .retain(|metric| visible.contains(&metric.run_id));
    detail.tools.retain(|tool| visible.contains(&tool.run_id));
    detail
        .run_messages
        .retain(|message| visible.contains(&message.run_id));
    detail
        .reasoning
        .retain(|run_id, _| visible.contains(run_id));
    detail.parts.retain(|run_id, _| visible.contains(run_id));
    detail
        .run_images
        .retain(|run_id, _| visible.contains(run_id));
    detail
        .compactions
        .retain(|compaction| visible.contains(&compaction.through_run_id));
    detail
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        ContextCompaction, Mode, PlanCard, PlanDraft, PlanStatus, ReasoningSegment, RunMessage,
        RunMetrics, RunPart, RunStatus, SessionDetail, SessionView, ToolCallView,
    };

    fn branch(id: i64, parent_branch_id: Option<i64>, fork_run_id: Option<i64>) -> SessionBranch {
        SessionBranch {
            id,
            session_id: 7,
            name: format!("b{id}"),
            parent_branch_id,
            fork_run_id,
            created_at: id,
            archived: false,
            summary: None,
            summary_through_run_id: None,
        }
    }

    fn run(id: i64, branch_id: i64) -> RunView {
        RunView {
            id,
            session_id: 7,
            prompt: String::new(),
            mode: Mode::Code,
            status: RunStatus::Completed,
            output: String::new(),
            error: None,
            created_at: id,
            branch_id: Some(branch_id),
            parent_run_id: None,
        }
    }

    #[test]
    fn lineage_excludes_parent_runs_after_the_fork_and_siblings() {
        let branches = vec![branch(1, None, None), branch(2, Some(1), Some(2))];
        let runs = vec![run(1, 1), run(2, 1), run(3, 1), run(4, 2), run(5, 2)];
        assert_eq!(visible_run_ids(2, &branches, &runs), vec![1, 2, 4, 5]);
    }

    #[test]
    fn nested_lineage_applies_each_fork_cutoff() {
        let branches = vec![
            branch(1, None, None),
            branch(2, Some(1), Some(2)),
            branch(3, Some(2), Some(4)),
        ];
        let runs = vec![
            run(1, 1),
            run(2, 1),
            run(3, 1),
            run(4, 2),
            run(5, 2),
            run(6, 3),
        ];
        assert_eq!(visible_run_ids(3, &branches, &runs), vec![1, 2, 4, 6]);
    }

    #[test]
    fn detail_filtering_keeps_all_run_scoped_surfaces_on_the_same_lineage() {
        let branches = vec![branch(1, None, None), branch(2, Some(1), Some(2))];
        let runs = vec![run(1, 1), run(2, 1), run(3, 1), run(4, 2)];
        let metric = |run_id| RunMetrics {
            run_id,
            session_id: 7,
            provider: "test".into(),
            model: "test".into(),
            input_tokens: None,
            output_tokens: None,
            cache_hit_tokens: None,
            elapsed_ms: 0,
            first_token_ms: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            attempts: 0,
            last_input_tokens: None,
            last_output_tokens: None,
            last_elapsed_ms: 0,
            last_first_token_ms: None,
            ttft_steps: 0,
            decode_ms: 0,
            decode_tokens: 0,
            tool_ms: 0,
            live_surface_tokens: None,
        };
        let message = |run_id| RunMessage {
            run_id,
            session_id: 7,
            seq: 0,
            role: "user".into(),
            content: String::new(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thinking: None,
            is_error: false,
        };
        let tool = |run_id| ToolCallView {
            run_id,
            tool: "read_file".into(),
            detail: String::new(),
            allowed: true,
            blocked: None,
            subagent_id: None,
            pending: None,
            target: None,
        };
        let plan = |run_id| PlanCard {
            id: run_id,
            session_id: 7,
            run_id,
            status: PlanStatus::Approved,
            draft: PlanDraft {
                title: "plan".into(),
                summary: String::new(),
                steps: vec!["step".into()],
                diffs: Vec::new(),
            },
        };
        let detail = SessionDetail {
            session: SessionView {
                id: 7,
                title: "test".into(),
                updated_at: 0,
                run_count: 4,
                project_id: 1,
                archived: false,
                active_branch_id: Some(2),
                automation_id: None,
            },
            runs,
            plans: vec![plan(1), plan(3), plan(4)],
            metrics: vec![metric(1), metric(3), metric(4)],
            tools: vec![tool(1), tool(3), tool(4)],
            compactions: [2, 3, 4]
                .into_iter()
                .map(|through_run_id| ContextCompaction {
                    operation_id: format!("op{through_run_id}"),
                    session_id: 7,
                    through_run_id,
                    summary: String::new(),
                    trigger: "manual".into(),
                    status: "completed".into(),
                    pre_tokens: 0,
                    post_tokens: None,
                    created_at: through_run_id,
                })
                .collect(),
            run_messages: vec![message(1), message(3), message(4)],
            reasoning: HashMap::from([
                (1, vec![ReasoningSegment::default()]),
                (3, vec![ReasoningSegment::default()]),
                (4, vec![ReasoningSegment::default()]),
            ]),
            parts: HashMap::from([
                (
                    1,
                    vec![RunPart {
                        kind: "content".into(),
                        text: String::new(),
                        index: None,
                        started_at: 0,
                        ended_at: None,
                    }],
                ),
                (
                    3,
                    vec![RunPart {
                        kind: "content".into(),
                        text: String::new(),
                        index: None,
                        started_at: 0,
                        ended_at: None,
                    }],
                ),
                (
                    4,
                    vec![RunPart {
                        kind: "content".into(),
                        text: String::new(),
                        index: None,
                        started_at: 0,
                        ended_at: None,
                    }],
                ),
            ]),
            run_images: HashMap::from([
                (1, vec!["image".into()]),
                (3, vec!["image".into()]),
                (4, vec!["image".into()]),
            ]),
        };
        let filtered = filter_detail_to_branch(detail, &branches, Some(2));
        let expected = vec![1, 2, 4];
        assert_eq!(
            filtered.runs.iter().map(|run| run.id).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            filtered
                .plans
                .iter()
                .map(|plan| plan.run_id)
                .collect::<Vec<_>>(),
            vec![1, 4]
        );
        assert_eq!(
            filtered
                .metrics
                .iter()
                .map(|metric| metric.run_id)
                .collect::<Vec<_>>(),
            vec![1, 4]
        );
        assert_eq!(
            filtered
                .tools
                .iter()
                .map(|tool| tool.run_id)
                .collect::<Vec<_>>(),
            vec![1, 4]
        );
        assert_eq!(
            filtered
                .run_messages
                .iter()
                .map(|message| message.run_id)
                .collect::<Vec<_>>(),
            vec![1, 4]
        );
        assert!(filtered
            .reasoning
            .keys()
            .all(|run_id| [1, 4].contains(run_id)));
        assert!(filtered.parts.keys().all(|run_id| [1, 4].contains(run_id)));
        assert!(filtered
            .run_images
            .keys()
            .all(|run_id| [1, 4].contains(run_id)));
        assert_eq!(
            filtered
                .compactions
                .iter()
                .map(|compaction| compaction.through_run_id)
                .collect::<Vec<_>>(),
            vec![2, 4]
        );
    }
}
