//! Domain layer: pure data structures and side-effect-free rules.
pub mod activity;
pub mod automation;
pub mod agent;
pub mod approval;
pub mod architecture;
pub mod branch;
mod change;
pub mod command_policy;
pub mod compaction;
pub mod connector;
pub mod context;
pub mod error;
pub mod event;
pub mod extension;
pub mod memory;
pub mod permission;
pub mod message;
pub mod metrics;
pub mod plan;
pub mod policy;
pub mod session;
pub mod subagent;
pub mod user_question;

pub use automation::{
    describe_schedule, next_fire, validate_schedule, Automation, AutomationModelConfig,
    AutomationRun, AutomationRunStatus, AutomationStatus, Schedule, TriggerKind,
};
pub use activity::{ActivityDay, ActivitySnapshot, ModelTrendDay, ModelUsage};
pub use agent::{
    AgentDefinition, AgentItemRef, AgentSource, SubagentCommandMode, SubagentDefaults,
    MAX_SUBAGENT_TOOL_BUDGET,
};
pub use approval::{
    canonical_json, ApprovalCandidate, ApprovalDecision, ApprovalRule, CommandScope,
    MAX_RULE_PATTERN_CHARS,
};
pub use architecture::{
    armed_obligations, consecutive_spawn_failures, describe_obligation, effective_after_set,
    evaluate as evaluate_architecture, evaluate_scoped,
    merge_graphs, obligation_trigger_ancestors, optional_extensions, parse_graph, path_matches,
    strict_isolation_nodes,
    required_extensions, squad_bindings, squad_plan, subagent_bindings, trigger_ancestors,
    validate_graph, ActionResult, ArchitectureGraph, ArmedObligation, BoundExtension,
    ExtensionData, ExtensionKind, ExtensionRequirement, ExtensionSnapshot, GateMode, GateTiming,
    GraphDecision, GraphEdge, GraphNode, GraphNodeData, GraphPosition, HistoryEntry, NodeKind,
    PendingCall, ResolvedPlugin, SatisfyScope, SquadGraph, SquadMember, SquadPlan, TraceStatus,
    TraceStep, TriggerAction, GRAPH_VERSION, MAX_SQUAD_REDISPATCH, RULES_FILE_NAME,
};
pub use branch::{filter_detail_to_branch, visible_run_ids};
pub use change::{
    line_change_counts, merge_file_changes, RevertIssue, RevertPreview, RevertResult,
    RunChangeNarrative, RunChangeSummary, RunChangeSummaryEntry, RunFileChange,
    SessionFileChangeRow,
};
pub use compaction::ContextCompaction;
pub use connector::{
    truncate_card_text, validate_base_url, validate_connector_name, validate_email,
    validate_poll_seconds, ConnectorConfig, ConnectorKind, ConnectorResource, ConnectorSecrets,
    ConnectorSnapshot, ConnectorStatus, ConnectorView, JiraBoardSnapshot, JiraCard, JiraColumn,
    OutlineCollectionSnapshot, OutlineDocNode, OutlineDocument, TrelloBoardSnapshot,
    TrelloBoardSummary, TrelloCard, TrelloLabel, TrelloList, TrelloMember, DEFAULT_POLL_SECONDS,
    MAX_CARDS_PER_BOARD, MAX_CONNECTORS, MAX_POLL_SECONDS, MAX_SELECTED_BOARDS, MIN_POLL_SECONDS,
};
pub use context::{ContextMessageRef, ContextProjection, SystemSection};
pub use error::AppResult;
pub use event::{EventData, KernelEvent, ToolPhase};
pub use extension::{
    AgentImportOutcome, CommandView, McpConfigFile, McpServerConfig, McpServerView, McpToolView,
    McpTransport, PluginCondition, PluginKind, PluginManifest, PluginView, RecommendedItem,
    SkillImportOutcome, SkillSource, SkillView, WorkspaceTrustStatus,
};
pub use memory::{
    index_line, memory_body, parse_memory_file, render_memory_file, truncate_index,
    validate_memory_entry, validate_memory_name, MemoryEntry, MemoryType, ProjectMemoryFileView,
    ProjectMemoryWorkspaceView, INDEX_FILE_NAME, MAX_MEMORIES_PER_PROJECT, WORKSPACE_META_NAME,
};
pub use message::{validate_messages, ChatMessage, ToolCallSpec, ToolSpec};
pub use metrics::RunMetrics;
pub use permission::{
    action_and_resources, evaluate_rules, resource_matches, PermissionEffect, PermissionFile,
    PermissionRule,
};
pub use plan::{
    plan_handoff_context, validate_plan_steps, PlanCard, PlanDecision, PlanDraft, PlanHandoff,
    PlanHandoffKind, PlanStatus, PlanStep, PlanStepStatus, ProposedDiff,
};
pub use policy::{authorize, classify, gate, gate_call, spec_visible, ToolEffect, ToolGate};
pub use session::{
    unix_now, Mode, ProjectView, ReasoningSegment, RunMessage, RunPart, RunStatus, RunView,
    SessionBranch, SessionDetail, SessionView, Snapshot, ToolCallView,
};
pub use subagent::{SubagentStatus, SubagentTokenKind, SubagentView};
pub use user_question::{
    format_answers, parse_questions, validate_answers, Question, QuestionAnswer, QuestionOption,
};
