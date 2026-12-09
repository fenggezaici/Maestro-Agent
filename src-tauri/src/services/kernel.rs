use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use tokio::sync::{oneshot, watch, Mutex};

use std::sync::Mutex as StdMutex;

use crate::{
    adapters::{
        credentials::CredentialStore,
        db::Database,
        llm::{provider_for, ChatConfig, LlmProvider, ProviderResolver},
    },
    domain::{
        canonical_json, command_policy, format_answers, line_change_counts, merge_file_changes,
        parse_questions,
        policy::{self, ToolEffect, ToolGate},
        validate_answers, validate_connector_name, validate_poll_seconds, AppResult,
        ApprovalCandidate, ApprovalDecision, ApprovalRule, ArmedObligation, ChatMessage,
        CommandScope, ConnectorKind, ConnectorStatus, ConnectorView, ContextCompaction, EventData,
        GraphDecision, HistoryEntry, KernelEvent, Mode, PlanCard, PlanDecision, PlanDraft,
        PlanHandoff, PlanHandoffKind, ProjectView, Question, QuestionAnswer, ReasoningSegment,
        RunMessage, RunMetrics, RunPart, RunStatus, RunView, SessionDetail, SessionView, Snapshot,
        SubagentStatus, SubagentTokenKind, SubagentView, ToolCallView, ToolPhase, ToolSpec,
        TraceStatus, TraceStep, TrelloBoardSnapshot, WorkspaceTrustStatus, DEFAULT_POLL_SECONDS,
        MAX_CONNECTORS, MAX_RULE_PATTERN_CHARS, MAX_SELECTED_BOARDS,
    },
    services::{
        agent_loop,
        extensions::ExtensionManager,
        tool_router::{ToolOutcome, ToolRouter},
    },
};

/// 工具执行产出的模型可见载荷：文本 + 图像 data URL 列表（目前仅
/// read_file 读图产生）。Err 路径与此前一致——错误本就纯文本。
type ToolPayload = (String, Vec<String>);

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

pub const EVENT_NAME: &str = "kernel-event";
pub type EventSink = Arc<dyn Fn(KernelEvent) + Send + Sync>;

/// start_run 的显式覆盖包：默认全 None = 从全局状态捕获（UI 路径现状）；
/// 自动化调度器填入任务快照值，实现 per-run 的 mode/workspace 隔离。
#[derive(Default)]
struct RunOverrides {
    mode: Option<Mode>,
    workspace: Option<PathBuf>,
    /// 类型化计划交接的应用生成上下文；不出现在 runs.prompt/用户气泡，
    /// 由 agent loop 作为 system 消息注入并持久化到 run_messages。
    handoff_context: Option<String>,
}

struct Control {
    cancel: watch::Sender<bool>,
    done: watch::Receiver<bool>,
    finishing: bool,
    /// Workspace root captured when this run started. Tool execution must use
    /// this snapshot — a mid-run Explorer/project switch can change the global
    /// root, and writes/commands must stay in the directory the run began in.
    workspace_root: Option<PathBuf>,
    /// A tool call suspended awaiting the user's approval decision. At most
    /// one can exist (the agent loop is serial); dropping the responder
    /// without answering counts as rejection.
    pending: Option<PendingApproval>,
    /// 本批剩余挂起调用的批量决定（allow_batch/deny_batch 写入）。在
    /// `execute_tool_calls_scoped` 入口清空——决定不外泄到下一批。
    approval_lock: Arc<tokio::sync::Mutex<()>>,
    /// `ask_user` suspension; separate from approvals so neither overwrites
    /// the other. Dropping the responder counts as cancellation.
    pending_question: Option<PendingQuestion>,
}

struct PendingApproval {
    responder: oneshot::Sender<ApprovalResponse>,
    session_id: i64,
    candidates: Vec<ApprovalCandidate>,
}

struct ApprovalResponse {
    decision: ApprovalDecision,
    feedback: Option<String>,
}

struct PendingQuestion {
    request_id: String,
    questions: Vec<Question>,
    responder: oneshot::Sender<Option<Vec<QuestionAnswer>>>,
}

static QUESTION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Per-run metrics accumulate across model turns; the relay reports one
/// snapshot per turn, so a single `RunMetrics` row otherwise only keeps the
/// last turn.
#[derive(Default)]
struct MetricsAccumulator {
    /// Identity of the reporting stream, kept so a tool-close snapshot can
    /// re-emit the same cumulative row without a model turn in flight.
    run_id: i64,
    session_id: i64,
    provider: String,
    model: String,
    /// Last prompt size the provider ever reported. Metrics arrive before usage
    /// exists, so the projection must never regress to `None` once known.
    last_known_input: Option<u64>,
    input: Option<u64>,
    output: Option<u64>,
    cache: Option<u64>,
    cache_write: Option<u64>,
    reasoning: Option<u64>,
    attempts: u32,
    elapsed: u64,
    /// Σ 首 token 延迟，只覆盖记录了首 delta 的完成请求（DSH ttftSteps 口径）。
    first: u64,
    ttft_steps: u32,
    /// Σ decode 窗口（首 delta → 流结束），只在「首 token 与 output usage
    /// 同有」的请求上成对累计 —— DSH sessionStats decodeMs/decodeTokens。
    decode_ms: u64,
    decode_tokens: u64,
    /// Σ 工具墙钟：emit_tool_scoped 的 Started→终态配对（DSH tool/call→result）。
    tool_ms: u64,
    /// 未完成工具调用的 Started 时刻队列；终态按 FIFO 配对（事件本就按序发出）。
    tool_starts: VecDeque<i64>,
    /// 最近一次完成请求的快照字段，供工具配对快照与持久化使用。
    last_output: Option<u64>,
    last_elapsed: u64,
    last_first: Option<u64>,
    current: Option<RunMetrics>,
    /// 自上次持久化后 tool_ms 有新增：finish 时补一次最终落库。
    dirty: bool,
}

/// `list_approval_rules` 中会话全部放行合成行的 tool 字段。
const SESSION_GRANT_TOOL: &str = "*";

/// Why a call ran without a prompt — ordered strongest evidence first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AuditKind {
    /// 历史 "always allow" 规则命中。
    RuleApproved,
    /// 权限规则 v2（用户文件层）显式 allow 命中。
    FileRule,
    /// 本会话「全部放行」生效中。
    SessionGranted,
    /// 只读白名单直接执行（无 shell）。
    ReadOnlyAllowlist,
    /// 自主模式：未命中危险规则。
    Autonomous,
    /// 其余工具（MCP 只读、扩展工具等）。
    Extension,
}

fn sum_tokens(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (None, None) => None,
        (left, right) => Some(left.unwrap_or(0) + right.unwrap_or(0)),
    }
}

/// Agent 自主分叉的待执行请求：run 内登记、run 持久化完成后才执行。
/// 纯内存——进程重启时 run 本身也被打断，请求随 run 失效，不需要落库。
struct PendingBranchFork {
    fork_run_id: Option<i64>,
    reason: String,
}

/// 并发 run 上限：并行是生产力特性，但无界并行会让审批/写冲突失控。
/// 同一会话内也允许多 run（用户明确决策），各自独立取消/审批/插话。
pub(crate) const MAX_CONCURRENT_RUNS: usize = 8;

struct RuntimeState {
    mode: Mode,
    /// 并行 run 注册表：run_id → 视图。终态后移除（持久化失败时保留以便核对）。
    active_runs: HashMap<i64, RunView>,
    last_run: Option<RunView>,
    /// run_id → 控制面（取消/审批/提问通道）；run 终态时移除。
    controls: HashMap<i64, Control>,
    /// Independent cancellation flags: the watch notification is a hint, this is
    /// the source of truth the agent loop polls.
    cancelled_runs: HashSet<i64>,
    sequence: u64,
    /// Reasoning bursts keyed by run; persisted on finish so replay can
    /// still show "思考 X 秒" after a restart.
    reasoning: HashMap<i64, Vec<ReasoningSegment>>,
    /// Ordered timeline parts keyed by run (ZCode-style parts).
    parts: HashMap<i64, Vec<RunPart>>,
    shutting_down: bool,
    storage_failed: bool,
}

/// Per-run 按路径累计的 (首版 before, 最新 after) 净差表。
type RunWriteNet = StdMutex<HashMap<i64, HashMap<String, (String, String)>>>;

pub struct Kernel {
    database: Arc<Database>,
    /// Tool registry/dispatcher: extension stores + workspace root.
    router: ToolRouter,
    state: Mutex<RuntimeState>,
    // Serializes mutating commands, without blocking an async worker on SQLite.
    commands: Mutex<()>,
    sink: EventSink,
    /// Resolves a `Provider` to its adapter; tests substitute a stub.
    llm_resolver: StdMutex<ProviderResolver>,
    /// Live child traces keyed by subagent id; persisted copies live in SQLite.
    subagents: StdMutex<HashMap<String, SubagentView>>,
    /// Cancellation channels for running children, so one child can stop alone.
    subagent_cancels: StdMutex<HashMap<String, watch::Sender<bool>>>,
    metrics_acc: StdMutex<HashMap<i64, MetricsAccumulator>>,
    /// Per-run 按路径累计的 首版 before → 最新 after：write_result 载荷里的
    /// before/after 有截断上限，面板合并多次写入时无法重算净差，由此下发权威计数。
    write_net: RunWriteNet,
    /// 无头（CLI）运行：无审批客户端——RequireApproval 立即按拒绝闭环并给出
    /// 模型可读的补救指引，ask_user 直接报错，绝不悬挂等待永不到来的输入。
    headless: std::sync::atomic::AtomicBool,
    /// 权限规则 v2：全局/项目文件分层装载（项目层信任门控），在模式门与
    /// 审批记忆之前求值——用户显式静态策略优先级最高。
    permissions: crate::services::permissions::Permissions,
    /// Hook 生命周期引擎：用户/项目 shell 命令在事件点自动触发（确定性
    /// 自动化，Claude Code 参考模型）；项目层信任门控、fail-open 不阻断。
    hooks: crate::services::hooks::HookEngine,
    /// SessionStart 已触发的会话集合（应用生命周期内每会话一次）。
    hook_session_fired: StdMutex<HashSet<i64>>,
    /// Session-scoped "always allow" rules; cleared when the app exits.
    approval_rules: StdMutex<HashMap<i64, Vec<ApprovalRule>>>,
    /// 会话级「全部放行」（ZCode full access 对应物）：纯内存不落库，
    /// 应用退出即失效；只能在非 Plan 模式下豁免 RequireApproval。
    full_access_sessions: StdMutex<HashSet<i64>>,
    /// Provider API keys at rest (DPAPI on Windows); the webview never persists them.
    credentials: CredentialStore,
    /// 弱自引用：`set_workspace_root` 触发后台 MCP 补恢复需要 'static Kernel。
    self_ref: std::sync::OnceLock<std::sync::Weak<Kernel>>,
    /// 上次 MCP 恢复所见到的工作区根——root 变更时幂等补跑一次恢复
    ///（启动恢复时 root 尚未就位，工作区相对命令的解析不同）。
    mcp_restored_for: Mutex<Option<PathBuf>>,
    connector_worker: StdMutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    connector_syncing: StdMutex<HashSet<i64>>,
    /// Unix timestamp before which a connector must not be polled again.
    connector_backoff: StdMutex<HashMap<i64, i64>>,
    outline_document_cache: StdMutex<HashMap<(i64, String), (i64, crate::domain::OutlineDocument)>>,
    connector_failures: StdMutex<HashMap<i64, u32>>,
    /// 后台记忆抽取调度器：一次一个 + 最新合并 + 连续失败熔断（进程级）。
    memory_extraction: Arc<crate::services::memory_extraction::SharedExtractionState>,
    /// 运行中插话通道：run_id → 消息队列。`steer_run` 推入，agent 循环
    /// 每轮顶部 drain 注入【用户插话】user 消息（经 saved_upto 自动持久化）。
    steering: StdMutex<HashMap<i64, std::collections::VecDeque<String>>>,
    /// run_id → 本轮结束后待执行的自主分叉请求。
    pending_branch_forks: StdMutex<HashMap<i64, PendingBranchFork>>,
}

impl Kernel {
    pub async fn open(
        path: PathBuf,
        maestro_dir: PathBuf,
        sink: EventSink,
    ) -> AppResult<Arc<Self>> {
        let database = Arc::new(Database::open(path).await?);
        let last_run = database.list_runs().await?.into_iter().next();
        let credentials = CredentialStore::open(&maestro_dir.join("credentials"))?;
        let kernel = Arc::new(Self {
            headless: std::sync::atomic::AtomicBool::new(false),
            permissions: crate::services::permissions::Permissions::new(&maestro_dir),
            hooks: crate::services::hooks::HookEngine::new(&maestro_dir),
            hook_session_fired: StdMutex::new(HashSet::new()),
            router: ToolRouter::new(maestro_dir, database.clone())?,
            database,
            state: Mutex::new(RuntimeState {
                mode: Mode::Plan,
                active_runs: HashMap::new(),
                last_run,
                controls: HashMap::new(),
                cancelled_runs: HashSet::new(),
                sequence: 0,
                reasoning: HashMap::new(),
                parts: HashMap::new(),
                shutting_down: false,
                storage_failed: false,
            }),
            commands: Mutex::new(()),
            sink,
            llm_resolver: StdMutex::new(Arc::new(|provider| provider_for(provider))),
            subagents: StdMutex::new(HashMap::new()),
            subagent_cancels: StdMutex::new(HashMap::new()),
            metrics_acc: StdMutex::new(HashMap::new()),
            write_net: StdMutex::new(HashMap::new()),
            approval_rules: StdMutex::new(HashMap::new()),
            full_access_sessions: StdMutex::new(HashSet::new()),
            credentials,
            self_ref: std::sync::OnceLock::new(),
            mcp_restored_for: Mutex::new(None),
            connector_worker: StdMutex::new(None),
            connector_syncing: StdMutex::new(HashSet::new()),
            connector_backoff: StdMutex::new(HashMap::new()),
            outline_document_cache: StdMutex::new(HashMap::new()),
            connector_failures: StdMutex::new(HashMap::new()),
            memory_extraction: Arc::new(StdMutex::new(
                crate::services::memory_extraction::ExtractionState::default(),
            )),
            pending_branch_forks: StdMutex::new(HashMap::new()),
            steering: StdMutex::new(HashMap::new()),
        });
        let _ = kernel.self_ref.set(Arc::downgrade(&kernel));
        // 全局架构规则不依赖工作区，启动即装载（项目规则随 set_workspace_root 生效）。
        kernel.router.reload_architecture().await;
        kernel.emit_locked(&mut *kernel.state.lock().await, EventData::Ready);
        Ok(kernel)
    }

    pub fn extensions(&self) -> &ExtensionManager {
        self.router.extensions()
    }

    pub fn credentials(&self) -> &CredentialStore {
        &self.credentials
    }

    /// 调度器/IPC 只读访问持久层（crate 内）；外部不经此口写库。
    pub(crate) fn database(&self) -> &Arc<Database> {
        &self.database
    }

    /// Startup restore for MCP servers the user left enabled. Failures stay
    /// per-server and never block the app.
    pub async fn start_enabled_mcp(&self) {
        self.extensions()
            .mcp
            .start_enabled(&|_| self.emit_extensions_changed())
            .await;
    }

    /// MCP 状态变化的内容无关刷新提示：try_lock 争用时可丢——下一次
    /// 状态变更会再发一次，事件本身不携带数据。
    fn emit_extensions_changed(&self) {
        if let Ok(mut state) = self.state.try_lock() {
            self.emit_locked(&mut state, EventData::ExtensionsChanged);
        }
    }

    /// 变更说明状态翻转的刷新提示：try_lock 争用可丢（下一次写库会再发）。
    pub(crate) fn emit_change_narrative_ready(&self, run_id: i64) {
        if let Ok(mut state) = self.state.try_lock() {
            self.emit_locked(&mut state, EventData::ChangeNarrativeReady { run_id });
        }
    }

    pub(crate) fn emit_connector_event(&self, data: EventData) {
        if let Ok(mut state) = self.state.try_lock() {
            self.emit_locked(&mut state, data);
        }
    }

    /// Resolve the LLM adapter for this run's provider.
    pub(crate) fn llm_provider(&self, config: &ChatConfig) -> Arc<dyn LlmProvider> {
        (self.llm_resolver.lock().unwrap())(config.provider)
    }

    /// stream_chat supplies the workspace so skills/tools resolve project files.
    /// A directory carrying untrusted `.maestro/` assets raises a one-shot
    /// trust request — project-scope scans stay empty until `trust_workspace`.
    pub async fn set_workspace_root(&self, root: Option<PathBuf>) {
        if let Some(status) = self.workspace_trust_status(root.as_deref()).await {
            let mut state = self.state.lock().await;
            self.emit_locked(
                &mut state,
                EventData::WorkspaceTrustRequired {
                    path: status.path,
                    assets: status.assets,
                },
            );
        }
        self.router.set_workspace_root(root.clone()).await;
        // 启动恢复发生时 root 尚未就位——工作区相对命令的解析不同，恢复时
        // 失败的 spawn 在手动重勾时反而能成。root 变更时后台幂等补跑一次
        //（running 中的服务早退，不阻塞本调用）。
        if let Some(path) = root {
            let mut restored = self.mcp_restored_for.lock().await;
            if restored.as_ref() != Some(&path) {
                *restored = Some(path);
                drop(restored);
                if let Some(kernel) = self.self_ref.get().and_then(|weak| weak.upgrade()) {
                    tauri::async_runtime::spawn(async move {
                        kernel.start_enabled_mcp().await;
                    });
                }
            }
        }
    }

    /// `Some` when the root carries project `.maestro/` assets the user has
    /// not yet trusted — the payload the UI needs for its trust prompt.
    pub async fn workspace_trust_status(
        &self,
        root: Option<&std::path::Path>,
    ) -> Option<WorkspaceTrustStatus> {
        let root = root?;
        let assets = crate::adapters::agents::has_maestro_assets(root);
        if assets.is_empty() {
            return None;
        }
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let trusted = self
            .router
            .is_trusted_canonical(&canonical.to_string_lossy())
            .await;
        (!trusted).then(|| WorkspaceTrustStatus {
            path: root.to_string_lossy().to_string(),
            assets: assets.iter().map(|dir| dir.to_string()).collect(),
        })
    }

    /// Trust grant recorded against the canonical path so junction/relative
    /// spellings of the same directory cannot bypass the gate.
    pub async fn trust_workspace(&self, path: String) -> AppResult<()> {
        let root = PathBuf::from(&path);
        let canonical = root.canonicalize().unwrap_or_else(|_| root.clone());
        self.database
            .trust_workspace(canonical.to_string_lossy().to_string())
            .await?;
        // 同步内存副本——trusted_project_root 的读路径是零 DB 缓存。
        self.router
            .mark_trusted(canonical.to_string_lossy().to_string());
        let mut state = self.state.lock().await;
        self.emit_locked(&mut state, EventData::WorkspaceTrusted { path });
        Ok(())
    }

    /// Project-scope asset scans resolve through this — `None` when the
    /// workspace is untrusted so `.maestro/` content stays inert.
    pub async fn trusted_project_root(&self, root: Option<&std::path::Path>) -> Option<PathBuf> {
        self.router.trusted_project_root(root).await
    }

    /// 启动预热：载入 trusted_workspaces 内存副本，run 期间读路径零 DB。
    pub async fn prefetch_workspace_trust(&self) {
        self.router.prefetch_trusted().await;
    }

    /// e2e/debug 注入面：在 DB 里建真 session + running run，并经 emit_locked
    /// 注入 Content 洪水（真实 channel、sequence、合并窗口）——回归
    /// 「流式期间 invoke/沙盘加载不被 JS 渲染饥饿饿死」。仅 debug 构建存在。
    #[cfg(debug_assertions)]
    pub async fn debug_fake_stream(
        self: &Arc<Self>,
        session_id: Option<i64>,
        seconds: u32,
    ) -> AppResult<(i64, i64)> {
        let session_id = match session_id {
            Some(id) => id,
            None => self.create_session(None).await?.id,
        };
        let run_id = self
            .database
            .create_run_in_session(session_id, "e2e flood".into(), Mode::Auto, Vec::new())
            .await?;
        let kernel = self.clone();
        tauri::async_runtime::spawn(async move {
            // ~1KB token 每 25ms：与真实流式同速率注入，未修复的渲染路径
            // （每事件全量 concat + remark 重解析）会被迅速压满。
            let chunk = "0123456789abcdef e2e-flood token burst.\n".repeat(24);
            for _ in 0..seconds.saturating_mul(40) {
                {
                    let mut state = kernel.state.lock().await;
                    kernel.emit_locked(
                        &mut state,
                        EventData::Content {
                            run_id,
                            session_id,
                            token: chunk.clone(),
                        },
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            let mut state = kernel.state.lock().await;
            kernel.emit_locked(&mut state, EventData::SessionsChanged);
        });
        Ok((session_id, run_id))
    }

    fn emit_locked(&self, state: &mut RuntimeState, data: EventData) {
        state.sequence += 1;
        (self.sink)(KernelEvent {
            sequence: state.sequence,
            data,
        });
    }

    pub async fn snapshot(&self) -> Snapshot {
        let state = self.state.lock().await;
        let mut active_runs: Vec<_> = state.active_runs.values().cloned().collect();
        active_runs.sort_by_key(|run| run.id);
        Snapshot {
            ready: !state.shutting_down && !state.storage_failed,
            mode: state.mode,
            active_run: active_runs.first().cloned(),
            active_runs,
            last_run: state.last_run.clone(),
            sequence: state.sequence,
        }
    }

    pub async fn set_mode(&self, mode: Mode) -> AppResult<()> {
        // `execute` exists only so historical run rows deserialize; it must
        // never be selectable again — it bypasses every approval gate.
        if mode == Mode::Execute {
            return Err("execute 模式已废弃，仅用于历史记录，不可选择".into());
        }
        let _command = self.commands.lock().await;
        {
            let state = self.state.lock().await;
            if state.shutting_down || state.storage_failed {
                return Err("Application is shutting down".into());
            }
            // 并行 run 语义：模式在 run 启动时捕获进 RunView/DB，切换全局
            // 模式不再影响进行中的 run，因而无需阻塞。
            if state.mode == mode {
                return Ok(());
            }
        }
        self.database.record_mode(mode).await?;
        let mut state = self.state.lock().await;
        state.mode = mode;
        self.emit_locked(&mut state, EventData::ModeChanged { mode });
        Ok(())
    }

    /// `stream_chat` entry: validate the message list, resolve the session,
    /// then start the run. Validation lives here because it precedes the run.
    pub async fn start_chat(
        self: &Arc<Self>,
        session_id: Option<i64>,
        messages: Vec<ChatMessage>,
        config: ChatConfig,
        plan_handoff: Option<PlanHandoff>,
    ) -> AppResult<i64> {
        config.validate()?;
        let (prompt, images) = crate::domain::validate_messages(&messages)?;
        let id = match session_id {
            Some(id) => id,
            None => self.create_session(None).await?.id,
        };
        let handoff_context = match plan_handoff {
            Some(handoff) => {
                let plan = self.database.plan(id, handoff.plan_id).await?;
                match (handoff.kind, plan.status) {
                    (PlanHandoffKind::Implement, crate::domain::PlanStatus::Approved)
                    | (PlanHandoffKind::Revise, crate::domain::PlanStatus::Invalidated) => {}
                    (PlanHandoffKind::Implement, _) => {
                        return Err("实施交接要求计划已批准".into());
                    }
                    (PlanHandoffKind::Revise, _) => {
                        return Err("修订交接要求源计划已失效".into());
                    }
                }
                // 模式是权限边界而不只是 UI 状态：revise 绝不能因前端切换
                // 失败而在 Code 模式获得写权限；implement 也不能在 Plan 模式
                // 里启动一个注定无法写文件的实施运行。
                let mode = self.state.lock().await.mode;
                match (handoff.kind, mode) {
                    (PlanHandoffKind::Implement, Mode::Code)
                    | (PlanHandoffKind::Revise, Mode::Plan) => {}
                    (PlanHandoffKind::Implement, _) => {
                        return Err("实施交接要求当前处于 Code 模式".into());
                    }
                    (PlanHandoffKind::Revise, _) => {
                        return Err("修订交接要求当前处于 Plan 模式".into());
                    }
                }
                Some(crate::domain::plan_handoff_context(
                    handoff.kind,
                    &plan.draft,
                ))
            }
            None => None,
        };
        self.start_run(
            id,
            prompt,
            images,
            config,
            RunOverrides {
                handoff_context,
                ..RunOverrides::default()
            },
        )
        .await
    }

    pub async fn start_model(
        self: &Arc<Self>,
        session_id: i64,
        prompt: String,
        images: Vec<String>,
        config: ChatConfig,
    ) -> AppResult<i64> {
        config.validate()?;
        self.start_run(session_id, prompt, images, config, RunOverrides::default())
            .await
    }

    /// 自动化任务专用入口：mode/workspace 按任务快照显式覆盖，
    /// 不受 UI 全局模式与资源管理器工作区影响（并行隔离的语义基础）。
    pub async fn start_automation_run(
        self: &Arc<Self>,
        session_id: i64,
        prompt: String,
        config: ChatConfig,
        mode: Mode,
        workspace: Option<PathBuf>,
    ) -> AppResult<i64> {
        config.validate()?;
        self.start_run(
            session_id,
            prompt,
            Vec::new(),
            config,
            RunOverrides {
                mode: Some(mode),
                workspace,
                handoff_context: None,
            },
        )
        .await
    }

    async fn start_run(
        self: &Arc<Self>,
        session_id: i64,
        prompt: String,
        images: Vec<String>,
        mut config: ChatConfig,
        overrides: RunOverrides,
    ) -> AppResult<i64> {
        let prompt = prompt.trim().to_string();
        if prompt.is_empty() || prompt.len() > 8192 {
            return Err("Prompt must contain 1–8192 UTF-8 bytes".into());
        }
        // OpenCode gateways route/cache per conversation: keep one stable id
        // for every turn of this session.
        config.session = Some(format!("maestro-{session_id}"));
        let _command = self.commands.lock().await;
        let mode = {
            let state = self.state.lock().await;
            if state.shutting_down || state.storage_failed {
                return Err("Application is shutting down".into());
            }
            if state.active_runs.len() >= MAX_CONCURRENT_RUNS {
                return Err(format!(
                    "已达并发运行上限（{MAX_CONCURRENT_RUNS}），请等待现有运行完成"
                ));
            }
            overrides.mode.unwrap_or(state.mode)
        };
        // Workspace fallback: sessions live inside projects — use the project's
        // path so read tools work even before the user opens the Explorer.
        // （原位于建 run 之后；hook 求值需要正确工作区，提前——不依赖 run id）
        // 自动化 run 携带显式 workspace 时跳过本块：既不读也不写全局 router
        // root——UI 用户打开的工作区与自动化任务的项目互不串扰。
        if overrides.workspace.is_none() && self.router.workspace_root().await.is_none() {
            if let Ok(Some(path)) = self.database.project_path_for_session(session_id).await {
                if !path.trim().is_empty() {
                    self.router
                        .set_workspace_root(Some(std::path::PathBuf::from(path)))
                        .await;
                }
            }
        }
        // Hook SessionStart（每会话每应用生命周期一次）→ UserPromptSubmit：
        // 阻断在建 run 前直接报错（无持久化垃圾）；上下文注入 prompt 前部，
        // 随 run_messages 持久化保持回放一致。审计延迟到 run 创建后落库。
        let mut prompt = prompt;
        let mut hook_audit: Vec<String> = Vec::new();
        {
            let workspace = match overrides.workspace.clone() {
                Some(root) => root.to_string_lossy().to_string(),
                None => self
                    .router
                    .workspace_root()
                    .await
                    .map(|root| root.to_string_lossy().to_string())
                    .unwrap_or_default(),
            };
            let first_in_session = self.hook_session_fired.lock().unwrap().insert(session_id);
            let mut contexts: Vec<String> = Vec::new();
            if first_in_session {
                let input = crate::services::hooks::HookInput {
                    event: "SessionStart".into(),
                    session_id,
                    run_id: None,
                    tool: None,
                    tool_input: None,
                    output: None,
                    prompt: None,
                    workspace: workspace.clone(),
                    mode: mode.as_str().to_string(),
                };
                let verdict = self
                    .evaluate_hook(crate::services::hooks::HookEvent::SessionStart, &input, &[])
                    .await;
                hook_audit.extend(
                    verdict
                        .audit_lines
                        .iter()
                        .map(|line| format!("SessionStart: {line}")),
                );
                contexts.extend(verdict.contexts);
            }
            let input = crate::services::hooks::HookInput {
                event: "UserPromptSubmit".into(),
                session_id,
                run_id: None,
                tool: None,
                tool_input: None,
                output: None,
                prompt: Some(prompt.clone()),
                workspace,
                mode: mode.as_str().to_string(),
            };
            let verdict = self
                .evaluate_hook(
                    crate::services::hooks::HookEvent::UserPromptSubmit,
                    &input,
                    &[],
                )
                .await;
            hook_audit.extend(
                verdict
                    .audit_lines
                    .iter()
                    .map(|line| format!("UserPromptSubmit: {line}")),
            );
            if let Some(reason) = verdict.block_reason {
                return Err(format!("【hook 拦截】{reason}"));
            }
            contexts.extend(verdict.contexts);
            if !contexts.is_empty() {
                // 注入总量封顶：hook 失控输出不能挤爆 prompt 预算。
                let joined = contexts.join("\n\n");
                let joined = joined.chars().take(4096).collect::<String>();
                prompt = format!("【hook 上下文】\n{joined}\n\n{prompt}");
            }
        }
        let id = self
            .database
            .create_run_in_session(session_id, prompt.clone(), mode, images)
            .await?;
        if !hook_audit.is_empty() {
            let _ = self
                .database
                .record_anomaly(id, "hook".into(), hook_audit.join(" | "))
                .await;
        }
        self.metrics_acc.lock().unwrap().remove(&id);
        self.write_net.lock().unwrap().remove(&id);
        // 视觉门控按 run 键控生效：read_file 读图据此决定注入图像还是降级
        // 元数据；并行 run 各自独立（键在 finish 时随 run 清理）。
        self.router
            .set_vision_capable(id, config.vision_capable)
            .await;
        let (branch_id, parent_run_id) = self.database.run_branch_info(id).await?;
        let run = RunView {
            id,
            session_id,
            prompt,
            mode,
            status: RunStatus::Running,
            output: String::new(),
            error: None,
            created_at: crate::domain::unix_now(),
            branch_id,
            parent_run_id,
        };
        let run_root = match overrides.workspace.clone() {
            Some(root) => Some(root),
            None => self.router.workspace_root().await,
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        {
            let mut state = self.state.lock().await;
            state.active_runs.insert(id, run.clone());
            state.controls.insert(
                id,
                Control {
                    cancel: cancel_tx,
                    done: done_rx,
                    finishing: false,
                    workspace_root: run_root,
                    pending: None,
                    approval_lock: Arc::new(tokio::sync::Mutex::new(())),
                    pending_question: None,
                },
            );
            state.cancelled_runs.remove(&id);
            self.emit_locked(&mut state, EventData::Status { run: run.clone() });
            self.emit_locked(&mut state, EventData::SessionsChanged);
        }
        let kernel = self.clone();
        tauri::async_runtime::spawn(async move {
            agent_loop::run(kernel, run, config, overrides.handoff_context, cancel_rx).await;
            let _ = done_tx.send(true);
        });
        Ok(id)
    }

    pub async fn cancel(&self, run_id: i64) -> AppResult<()> {
        // Idempotent best-effort: a stale id (e.g. a retried abort for a run
        // that already finished) must never cancel a NEW active run or its
        // children — scope every effect to the run the caller actually saw.
        {
            let mut map = self.subagents.lock().unwrap();
            let senders: Vec<_> = self
                .subagent_cancels
                .lock()
                .unwrap()
                .iter()
                .filter(|(id, _)| map.get(*id).is_none_or(|view| view.run_id == run_id))
                .map(|(_, sender)| sender.clone())
                .collect();
            for sender in senders {
                let _ = sender.send(true);
            }
            // Cascade: child subagents must stop even when the parent run is
            // already gone (otherwise a stopped run leaves orphaned children).
            for view in map.values_mut() {
                if view.run_id == run_id && view.status == SubagentStatus::Running {
                    view.status = SubagentStatus::Cancelled;
                    view.finished_at = Some(crate::domain::unix_now());
                }
            }
        }
        // Cancellation must never queue behind the command gate: a long
        // mutating command would otherwise make "stop" feel dead.
        let mut state = self.state.lock().await;
        // run_id 键控定位：陈旧的取消请求天然落空（键已移除），绝不会误伤
        // 其他并行 run——这正是注册表语义相对单例的核心收益。
        let Some(control) = state.controls.get_mut(&run_id) else {
            return Ok(());
        };
        if control.finishing {
            return Ok(());
        }
        // send_replace also works when no receiver is currently polling.
        control.cancel.send_replace(true);
        // Unblock any call suspended on an approval so the loop can observe
        // the cancellation and finish instead of hanging on the user's answer.
        if let Some(pending) = control.pending.take() {
            let _ = pending.responder.send(ApprovalResponse {
                decision: ApprovalDecision::Deny,
                feedback: None,
            });
        }
        if let Some(question) = control.pending_question.take() {
            let _ = question.responder.send(None);
        }
        // Flag after the control borrow ends: the loop polls this even if the
        // watch notification is lost.
        state.cancelled_runs.insert(run_id);
        Ok(())
    }

    /// 运行中插话：用户在 run 活动期提交的即时指令。校验 run 确为当前
    /// 活动 run 后入队并广播 Steering 事件（UI 渲染插话气泡）；agent
    /// 循环每轮顶部 drain 注入为【用户插话】user 消息——方向错了不必
    /// 停下重发，已完成的工具进度得以保留。
    pub async fn steer_run(&self, run_id: i64, text: &str) -> AppResult<()> {
        let text = text.trim();
        if text.is_empty() {
            return Err("插话内容为空".into());
        }
        if text.chars().count() > 4096 {
            return Err("插话内容超过 4096 字符限制".into());
        }
        let session_id = {
            let state = self.state.lock().await;
            let Some(run) = state.active_runs.get(&run_id) else {
                return Err("该运行已结束或不存在，无法插话".into());
            };
            if state.controls.get(&run_id).is_none_or(|c| c.finishing) {
                return Err("运行正在收尾，无法插话".into());
            }
            run.session_id
        };
        self.steering
            .lock()
            .unwrap()
            .entry(run_id)
            .or_default()
            .push_back(text.to_string());
        let mut state = self.state.lock().await;
        self.emit_locked(
            &mut state,
            EventData::Steering {
                run_id,
                session_id,
                text: text.to_string(),
            },
        );
        Ok(())
    }

    /// Drain 本 run 的插话队列（agent 循环每轮顶部调用）。顺带清理已结束
    /// run 的残留条目——单活动 run 语义下任何非本 run 的 key 都是死条目。
    pub(crate) fn drain_steering(&self, run_id: i64) -> Vec<String> {
        let mut map = self.steering.lock().unwrap();
        map.retain(|id, _| *id == run_id);
        map.remove(&run_id)
            .map(|queue| queue.into_iter().collect())
            .unwrap_or_default()
    }

    /// True once cancellation was requested for this run. The agent loop polls
    /// this between turns/tools so a missed watch notification cannot hang it.
    pub(crate) async fn is_cancelled(&self, run_id: i64) -> bool {
        let state = self.state.lock().await;
        state.cancelled_runs.contains(&run_id)
            || state
                .controls
                .get(&run_id)
                .is_none_or(|control| control.finishing || *control.cancel.borrow())
    }

    /// Authorization is tied to the active run, never to a frontend-supplied mode.
    /// Goes through the router so `mcp__*` tools resolve their readOnlyHint.
    pub async fn authorize_tool(&self, run_id: i64, tool: &str) -> AppResult<ToolEffect> {
        let run = {
            let state = self.state.lock().await;
            Self::active_run_locked(&state, run_id)?
        };
        let effect = self.router.classify(tool).await?;
        match policy::gate(run.mode, effect) {
            ToolGate::Deny => Err(format!(
                "Plan Mode blocked tool: {tool}; only read tools are allowed"
            )),
            _ => Ok(effect),
        }
    }

    fn active_run_locked(state: &RuntimeState, run_id: i64) -> AppResult<RunView> {
        let run = state
            .active_runs
            .get(&run_id)
            .ok_or("No matching active run")?;
        if state.shutting_down
            || state.storage_failed
            || state.cancelled_runs.contains(&run_id)
            || state
                .controls
                .get(&run_id)
                .is_none_or(|control| control.finishing || *control.cancel.borrow())
        {
            return Err("Run was cancelled or application is shutting down".into());
        }
        Ok(run.clone())
    }

    /// Emit one `tool_call` event while the run is still active.
    pub(crate) async fn emit_tool(&self, run_id: i64, tool: &str, phase: ToolPhase, detail: &str) {
        self.emit_tool_scoped(run_id, None, tool, phase, detail)
            .await;
    }

    /// Spawn rows carry their trace id so the UI can open the drill-down.
    pub(crate) async fn emit_spawn(
        &self,
        run_id: i64,
        subagent_id: &str,
        phase: ToolPhase,
        detail: &str,
    ) {
        let mut state = self.state.lock().await;
        if Self::active_run_locked(&state, run_id).is_ok() {
            if phase == ToolPhase::Started {
                let parts = state.parts.entry(run_id).or_default();
                if let Some(part) = parts.last_mut() {
                    if part.ended_at.is_none() {
                        part.ended_at = Some(now_ms());
                    }
                }
                let index = parts.iter().filter(|part| part.kind == "tool").count();
                parts.push(RunPart {
                    kind: "tool".into(),
                    text: String::new(),
                    index: Some(index),
                    started_at: now_ms(),
                    ended_at: None,
                });
            }
            self.emit_locked(
                &mut state,
                EventData::ToolCall {
                    run_id,
                    tool: "spawn_subagent".into(),
                    phase,
                    detail: detail.into(),
                    subagent_id: Some(subagent_id.into()),
                },
            );
        }
    }

    async fn emit_tool_scoped(
        &self,
        run_id: i64,
        subagent_id: Option<&str>,
        tool: &str,
        phase: ToolPhase,
        detail: &str,
    ) {
        if let Some(id) = subagent_id {
            self.subagent_tool(run_id, id, tool, phase, detail).await;
            return;
        }
        // DSH tool/call→tool/result 口径：父级工具按 Started→终态（Finished/
        // Failed/Blocked）FIFO 配对累计墙钟；ask_user 是用户等待而非工具执行，
        // spawn_subagent 走 emit_spawn 独立路径，均不计入 tool_ms。
        if tool != "ask_user" {
            let snapshot = {
                let mut map = self.metrics_acc.lock().unwrap();
                // 工具可能早于首个 metrics 报告到达（首个请求 <200ms 完成即派
                // 工具），此时 acc 尚无身份：照样记录配对，只在已有身份的 acc
                // 上 emit 快照，避免发出 run_id=0 的空 Metrics。
                let acc = map.entry(run_id).or_default();
                let now = now_ms();
                let mut snapshot = None;
                match phase {
                    ToolPhase::Started => acc.tool_starts.push_back(now),
                    ToolPhase::Finished | ToolPhase::Failed | ToolPhase::Blocked => {
                        if let Some(started) = acc.tool_starts.pop_front() {
                            acc.tool_ms += now.saturating_sub(started) as u64;
                            acc.dirty = true;
                            if acc.run_id != 0 {
                                snapshot = Some(Self::metrics_view(acc));
                            }
                        }
                    }
                    _ => {}
                }
                snapshot
            };
            if let Some(metrics) = snapshot {
                let mut state = self.state.lock().await;
                if Self::active_run_locked(&state, run_id).is_ok() {
                    self.emit_locked(&mut state, EventData::Metrics { metrics });
                }
            }
        }
        let mut state = self.state.lock().await;
        if Self::active_run_locked(&state, run_id).is_ok() {
            self.emit_locked(
                &mut state,
                EventData::ToolCall {
                    run_id,
                    tool: tool.into(),
                    phase,
                    detail: detail.into(),
                    subagent_id: None,
                },
            );
        }
    }

    pub(crate) fn register_subagent_cancel(&self, id: String, sender: watch::Sender<bool>) {
        self.subagent_cancels.lock().unwrap().insert(id, sender);
    }

    pub(crate) fn unregister_subagent_cancel(&self, id: &str) {
        self.subagent_cancels.lock().unwrap().remove(id);
    }

    /// Stop one child without touching its siblings or the parent run.
    pub async fn cancel_subagent(&self, run_id: i64, subagent_id: &str) -> AppResult<()> {
        // The stop button must work even after the parent run finished: the
        // child keeps its own cancel handle and status.
        let _ = run_id;
        if let Some(sender) = self.subagent_cancels.lock().unwrap().get(subagent_id) {
            let _ = sender.send(true);
        }
        let mut map = self.subagents.lock().unwrap();
        if let Some(view) = map.get_mut(subagent_id) {
            if view.status == SubagentStatus::Running {
                view.status = SubagentStatus::Cancelled;
                view.finished_at = Some(crate::domain::unix_now());
            }
        }
        Ok(())
    }

    /// Persist and announce a new child trace. Called before the first turn so
    /// the drill-down can open immediately.
    pub async fn start_subagent(&self, view: SubagentView) -> AppResult<()> {
        self.database.insert_subagent_trace(view.clone()).await?;
        self.subagents
            .lock()
            .unwrap()
            .insert(view.id.clone(), view.clone());
        let mut state = self.state.lock().await;
        self.emit_locked(
            &mut state,
            EventData::SubagentStarted {
                run_id: view.run_id,
                subagent: view,
            },
        );
        Ok(())
    }

    pub async fn subagent_token(
        &self,
        run_id: i64,
        subagent_id: &str,
        kind: SubagentTokenKind,
        token: &str,
    ) {
        {
            let mut map = self.subagents.lock().unwrap();
            if let Some(view) = map.get_mut(subagent_id) {
                match kind {
                    SubagentTokenKind::Content => view.content.push_str(token),
                    SubagentTokenKind::Reasoning => view.reasoning.push_str(token),
                }
            }
        }
        let mut state = self.state.lock().await;
        if Self::active_run_locked(&state, run_id).is_ok() {
            self.emit_locked(
                &mut state,
                EventData::SubagentToken {
                    run_id,
                    subagent_id: subagent_id.into(),
                    kind,
                    token: token.into(),
                },
            );
        }
    }

    pub(crate) async fn subagent_tool(
        &self,
        run_id: i64,
        subagent_id: &str,
        tool: &str,
        phase: ToolPhase,
        detail: &str,
    ) {
        {
            let mut map = self.subagents.lock().unwrap();
            if let Some(view) = map.get_mut(subagent_id) {
                Self::apply_trace_tool(view, tool, phase, detail);
            }
        }
        let mut state = self.state.lock().await;
        if Self::active_run_locked(&state, run_id).is_ok() {
            self.emit_locked(
                &mut state,
                EventData::SubagentTool {
                    run_id,
                    subagent_id: subagent_id.into(),
                    tool: tool.into(),
                    phase,
                    detail: detail.into(),
                },
            );
        }
    }

    /// Persist the terminal trace state and notify the UI.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_subagent(
        &self,
        subagent_id: &str,
        status: SubagentStatus,
        summary: String,
        error: Option<String>,
        content: String,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
        first_token_ms: Option<u64>,
        elapsed_ms: u64,
        decode_ms: u64,
        decode_tokens: u64,
        last_input_tokens: Option<u64>,
    ) -> AppResult<()> {
        let mut view = self
            .subagents
            .lock()
            .unwrap()
            .get(subagent_id)
            .cloned()
            .ok_or("Subagent trace not found")?;
        if matches!(
            view.status,
            SubagentStatus::Completed | SubagentStatus::Failed | SubagentStatus::Cancelled
        ) {
            return Ok(());
        }
        let finished_at = crate::domain::unix_now();
        view.status = status;
        view.summary = summary.clone();
        view.error = error.clone();
        view.content = content;
        view.tool_count = view.tools.len();
        view.input_tokens = input_tokens.or(view.input_tokens);
        view.output_tokens = output_tokens.or(view.output_tokens);
        view.reasoning_tokens = reasoning_tokens.or(view.reasoning_tokens);
        view.first_token_ms = first_token_ms.or(view.first_token_ms);
        view.elapsed_ms = elapsed_ms;
        view.decode_ms = decode_ms;
        view.decode_tokens = decode_tokens;
        view.last_input_tokens = last_input_tokens.or(view.last_input_tokens);
        view.finished_at = Some(finished_at);
        self.database
            .finish_subagent_trace(
                view.id.clone(),
                status,
                summary.clone(),
                error.clone(),
                view.content.clone(),
                view.tools.clone(),
                view.input_tokens,
                view.output_tokens,
                view.reasoning_tokens,
                view.first_token_ms,
                view.elapsed_ms,
                view.decode_ms,
                view.decode_tokens,
                view.last_input_tokens,
                finished_at,
            )
            .await?;
        self.subagents
            .lock()
            .unwrap()
            .insert(view.id.clone(), view.clone());
        self.unregister_subagent_cancel(subagent_id);
        let mut state = self.state.lock().await;
        if Self::active_run_locked(&state, view.run_id).is_ok() {
            self.emit_locked(
                &mut state,
                EventData::SubagentFinished {
                    run_id: view.run_id,
                    subagent_id: view.id.clone(),
                    status,
                    summary,
                    error,
                    tool_count: view.tool_count,
                    input_tokens: view.input_tokens,
                    output_tokens: view.output_tokens,
                    reasoning_tokens: view.reasoning_tokens,
                    first_token_ms: view.first_token_ms,
                    elapsed_ms: view.elapsed_ms,
                    decode_ms: view.decode_ms,
                    decode_tokens: view.decode_tokens,
                    last_input_tokens: view.last_input_tokens,
                    finished_at,
                },
            );
        }
        Ok(())
    }

    pub async fn save_run_messages(&self, messages: Vec<RunMessage>) -> AppResult<()> {
        self.database.save_run_messages(messages).await
    }

    pub async fn save_run_context_projection(
        &self,
        run_id: i64,
        session_id: i64,
        projection: crate::domain::ContextProjection,
    ) -> AppResult<()> {
        self.database
            .save_run_context_projection(run_id, session_id, projection)
            .await
    }
    pub async fn run_context_projection(
        &self,
        run_id: i64,
    ) -> AppResult<Option<crate::domain::ContextProjection>> {
        self.database.run_context_projection(run_id).await
    }

    pub async fn save_compaction(&self, compaction: ContextCompaction) -> AppResult<()> {
        self.database.save_compaction(compaction.clone()).await?;
        let mut state = self.state.lock().await;
        self.emit_locked(&mut state, EventData::ContextCompaction { compaction });
        Ok(())
    }

    /// 分支摘要：压缩该分支**自有**的终态 run（不含继承自父分支的 lineage），
    /// 供切换前的分支选择器展示「这条路径做了什么」。LLM 失败时回退机械折叠，
    /// 与压缩管线同口径——摘要生成本身永不失败。
    pub async fn generate_branch_summary(
        &self,
        session_id: i64,
        branch_id: i64,
        config: ChatConfig,
    ) -> AppResult<()> {
        // 会话级禁令（并行 run 语义）：摘要改写本会话分支元数据，仅当本
        // 会话无活动 run 才安全；其他会话的并行 run 不受影响。
        if self
            .state
            .lock()
            .await
            .active_runs
            .values()
            .any(|run| run.session_id == session_id)
        {
            return Err("生成分支摘要需要本会话无运行中的任务".into());
        }
        // 必须读未过滤的原始 detail：非 active 分支的自有 run 不在当前 lineage 投影里。
        let detail = self.database.session_detail(session_id).await?;
        let branches = self.database.list_session_branches(session_id).await?;
        let Some(branch) = branches.iter().find(|item| item.id == branch_id) else {
            return Err("分支不存在".into());
        };
        let own: Vec<_> = detail
            .runs
            .iter()
            .filter(|run| run.branch_id == Some(branch_id) && run.status != RunStatus::Running)
            .collect();
        let Some(latest) = own.last() else {
            return Ok(());
        };
        if branch.summary_through_run_id == Some(latest.id) {
            return Ok(());
        }
        let mut fold = format!(
            "[分支摘要] 路径「{}」的探索记录：
",
            branch.name
        );
        for run in &own {
            fold.push_str(&format!(
                "- [{}] {}: {}
",
                run.status.as_str(),
                run.prompt.chars().take(200).collect::<String>(),
                run.output.chars().take(500).collect::<String>()
            ));
        }
        let fold: String = fold.chars().take(12000).collect();
        let (_cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let provider = self.llm_provider(&config);
        let summary = crate::services::summarize::summarize_with_model(
            &provider,
            &config,
            &fold,
            &mut cancel_rx,
        )
        .await
        .unwrap_or(fold);
        self.database
            .save_branch_summary(branch_id, latest.id, summary)
            .await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(())
    }

    /// Manual `/compact`: fold terminal runs into one persisted summary. The
    /// next run replays the summary instead of the covered runs. Preferred
    /// path is a paid model summary (same compressor as mid-run auto
    /// compaction); any failure falls back to the zero-cost mechanical fold,
    /// so the operation itself never fails.
    pub async fn compact_session(&self, session_id: i64, config: ChatConfig) -> AppResult<()> {
        // 会话级禁令（并行 run 语义）：压缩改写本会话的历史投影，仅当本
        // 会话无活动 run 才安全；其他会话的并行 run 不受影响。
        if self
            .state
            .lock()
            .await
            .active_runs
            .values()
            .any(|run| run.session_id == session_id)
        {
            return Err("压缩上下文需要本会话无运行中的任务".into());
        }
        let detail = self.session_detail(session_id).await?;
        let terminal: Vec<_> = detail
            .runs
            .iter()
            .filter(|run| run.status != RunStatus::Running)
            .collect();
        let Some(latest) = terminal.last() else {
            return Ok(());
        };
        // 机械折叠物料双用：既是喂给压缩器的转录，也是失败时的兜底摘要。
        let mut fold = String::from("[手动压缩] 会话历史摘要：\n");
        for run in &terminal {
            fold.push_str(&format!(
                "- [{}] {}: {}\n",
                run.status.as_str(),
                run.prompt.chars().take(200).collect::<String>(),
                run.output.chars().take(500).collect::<String>()
            ));
            let calls: Vec<_> = detail
                .tools
                .iter()
                .filter(|call| call.run_id == run.id)
                .collect();
            let start = calls.len().saturating_sub(12);
            for call in &calls[start..] {
                fold.push_str(&format!(
                    "  · {} · {}\n",
                    call.tool,
                    call.detail
                        .replace(['\n', '\r'], " ")
                        .chars()
                        .take(120)
                        .collect::<String>()
                ));
            }
        }
        let fold: String = fold.chars().take(12000).collect();
        let pre: u64 = terminal
            .iter()
            .map(|run| (run.prompt.len() + run.output.len()) as u64 / 4)
            .sum();
        let operation_id = format!(
            "compact-manual-{}-{}",
            session_id,
            crate::domain::unix_now()
        );
        let running = ContextCompaction {
            operation_id: operation_id.clone(),
            session_id,
            through_run_id: latest.id,
            post_tokens: None,
            summary: String::new(),
            trigger: "manual".into(),
            status: "running".into(),
            pre_tokens: pre,
            created_at: crate::domain::unix_now(),
        };
        self.save_compaction(running.clone()).await?;
        // 一次性命令没有外部取消通道，给一个永不触发的 receiver 即可。
        let (_cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let provider = self.llm_provider(&config);
        let summary = crate::services::summarize::summarize_with_model(
            &provider,
            &config,
            &fold,
            &mut cancel_rx,
        )
        .await
        .unwrap_or(fold);
        self.save_compaction(ContextCompaction {
            operation_id,
            post_tokens: Some((summary.len() / 4) as u64),
            summary,
            status: "completed".into(),
            ..running
        })
        .await
    }

    pub async fn latest_compaction(&self, session_id: i64) -> AppResult<Option<ContextCompaction>> {
        Ok(self
            .database
            .list_compactions(session_id)
            .await?
            .into_iter()
            .rfind(|item| item.status == "completed"))
    }

    pub async fn list_subagent_traces(&self, session_id: i64) -> AppResult<Vec<SubagentView>> {
        let mut traces = self.database.list_subagent_traces(session_id).await?;
        let live = self.subagents.lock().unwrap();
        for trace in &mut traces {
            if let Some(view) = live.get(&trace.id) {
                *trace = view.clone();
            }
        }
        Ok(traces)
    }

    /// Bounded report block injected into later turns of the same session.
    pub async fn recent_subagent_reports(&self, session_id: i64) -> AppResult<String> {
        let traces = self.database.recent_subagent_reports(session_id, 6).await?;
        Ok(Self::format_subagent_reports(&traces))
    }

    /// `history_target` 约定为 `"type/description"`——Requirement/派发义务按类型前缀命中。
    pub(crate) async fn record_spawn(
        &self,
        run_id: i64,
        subagent_id: &str,
        description: &str,
        history_target: &str,
    ) {
        let _ = self
            .database
            .record_tool(
                run_id,
                "spawn_subagent".into(),
                format!("{subagent_id} · {description}"),
                true,
            )
            .await;
        let _ = self
            .database
            .record_tool_history(run_id, "spawn_subagent".into(), history_target.into())
            .await;
    }

    /// 派发结局落库：target 与 spawn 历史同构（`type/description`），
    /// outcome ∈ clean/violated/failed——重派封顶与收尾门禁的机器依据。
    pub(crate) async fn record_spawn_outcome(&self, run_id: i64, target: &str, outcome: &str) {
        let _ = self
            .database
            .record_spawn_outcome(run_id, target.to_string(), outcome.to_string())
            .await;
    }

    /// The only registered tool dispatcher. No frontend-selected effect or arbitrary SQL/path.
    /// Exercised by the kernel test suite; the agent loop uses execute_model_tool.
    #[allow(dead_code)]
    pub(crate) async fn dispatch_tool(
        &self,
        run_id: i64,
        tool: &str,
    ) -> AppResult<serde_json::Value> {
        let _command = self.commands.lock().await;
        let run = Self::active_run_locked(&*self.state.lock().await, run_id)?;
        let authorization = self
            .router
            .classify(tool)
            .await
            .and_then(|effect| match policy::gate(run.mode, effect) {
                ToolGate::Allow => Ok(effect),
                ToolGate::RequireApproval => Err(
                    "Tool requires interactive approval; only the agent loop can request it".into(),
                ),
                ToolGate::Deny => Err(format!(
                    "Plan Mode blocked tool: {tool}; only read tools are allowed"
                )),
            });
        if let Err(reason) = authorization {
            self.database
                .record_tool(run_id, tool.into(), reason.clone(), false)
                .await?;
            self.emit_tool(run_id, tool, ToolPhase::Blocked, &reason)
                .await;
            return Err(reason);
        }
        let root = {
            let state = self.state.lock().await;
            state
                .controls
                .get(&run_id)
                .and_then(|control| control.workspace_root.clone())
        };
        let text = self
            .router
            .execute(run_id, run.session_id, tool, "{}", root.as_deref(), None)
            .await?
            .text;
        self.database
            .record_tool(run_id, tool.into(), "read-only".into(), true)
            .await?;
        let _ = self
            .database
            .record_tool_history(run_id, tool.into(), ToolRouter::history_target(tool, "{}"))
            .await;
        serde_json::from_str(&text).or_else(|_| {
            if text.is_empty() {
                Err("No registered tool executor".into())
            } else {
                Ok(serde_json::Value::String(text))
            }
        })
    }

    /// Tool definitions offered to the model this run, already filtered by the
    /// run's mode: denied tools never reach the request sent to the provider.
    /// `root` is the run-bound workspace (agents/skills scan source).
    pub async fn agent_tools(&self, mode: Mode, root: Option<&std::path::Path>) -> Vec<ToolSpec> {
        self.router.tool_specs(mode, root).await
    }

    /// 项目记忆工具表（仅主循环在记忆启用且有工作区时追加；子智能体不加）。
    pub(crate) async fn memory_tools(&self, mode: Mode) -> Vec<ToolSpec> {
        self.router.memory_tool_specs(mode).await
    }

    /// Drain 后台任务完成队列（agent 主循环每轮顶部调用；子智能体无 bg
    /// 权限不注入）。
    pub(crate) fn take_bg_completions(&self) -> Vec<crate::services::tool_router::BgCompletion> {
        self.router.take_bg_completions()
    }

    /// 全局 `~/.maestro` 根——记忆目录解析（`memory/projects/<slug>-<hash>`）用。
    pub(crate) fn maestro_dir(&self) -> std::path::PathBuf {
        self.router.maestro_dir().to_path_buf()
    }

    /// The tool's resolved effect (MCP tools consult the server readOnlyHint).
    /// Subagent tool lists use this effect to keep the first writable surface
    /// scoped to explicit file-write/command capabilities.
    pub(crate) async fn tool_effect(&self, tool: &str) -> AppResult<ToolEffect> {
        self.router.classify(tool).await
    }

    /// The workspace root bound to `run_id` at start (None when no run is
    /// active or the run never had one).
    pub(crate) async fn run_workspace_root(&self, run_id: i64) -> Option<PathBuf> {
        let state = self.state.lock().await;
        state
            .controls
            .get(&run_id)
            .and_then(|control| control.workspace_root.clone())
    }

    /// 授权/拒绝路径在模型可见错误前标注「未执行」，避免把权限拦截
    /// 误读成命令已经运行后的 shell/PATH 失败。审计与事件仍保留原始原因。
    fn not_executed_error(reason: &str) -> String {
        if reason.starts_with("【命令未执行】") {
            reason.to_string()
        } else {
            format!("【命令未执行】{reason}")
        }
    }

    async fn block_tool_scoped(
        &self,
        run_id: i64,
        subagent_id: Option<&str>,
        tool: &str,
        reason: String,
    ) -> AppResult<ToolPayload> {
        if subagent_id.is_none() {
            let _ = self
                .database
                .record_tool(run_id, tool.into(), reason.clone(), false)
                .await;
        }
        self.emit_tool_scoped(run_id, subagent_id, tool, ToolPhase::Blocked, &reason)
            .await;
        Err(Self::not_executed_error(&reason))
    }

    /// Resolve a suspended tool call: `true` executes it, `false` rejects it.
    /// A run holds at most one pending approval; unknown/stale calls error.
    pub async fn resolve_approval(
        &self,
        run_id: i64,
        decision: ApprovalDecision,
        command_scope: CommandScope,
        feedback: Option<String>,
    ) -> AppResult<()> {
        let _command = self.commands.lock().await;
        // Release the state guard before any DB await: `cancel()` takes the
        // same lock and must never queue behind the persistence worker.
        let (pending, new_rules) = {
            let mut state = self.state.lock().await;
            Self::active_run_locked(&state, run_id)?;
            let control = state
                .controls
                .get_mut(&run_id)
                .ok_or("没有等待批准的工具调用")?;
            let pending = control.pending.take().ok_or("没有等待批准的工具调用")?;
            // 会话放行写入 Kernel 级内存集；批量决定由执行批次局部持有，
            // 避免在并行子智能体之间串线。
            if decision == ApprovalDecision::AllowSession {
                self.full_access_sessions
                    .lock()
                    .unwrap()
                    .insert(pending.session_id);
            }
            let mut new_rules = Vec::new();
            if decision == ApprovalDecision::AllowAlways {
                let mut rules = self.approval_rules.lock().unwrap();
                let entry = rules.entry(pending.session_id).or_default();
                for candidate in &pending.candidates {
                    let Some(rule) = ApprovalRule::from_candidate(candidate, command_scope) else {
                        continue;
                    };
                    if !entry.contains(&rule) {
                        entry.push(rule.clone());
                        new_rules.push(rule);
                    }
                }
            }
            (pending, new_rules)
        };
        // Persist before resolving so a crash can never grant without
        // recording. Rules live per project (not in `.maestro/` on disk) —
        // a cloned repo must never ship its own pre-approvals.
        if !new_rules.is_empty() {
            if let Ok(Some(project_id)) = self
                .database
                .project_id_for_session(pending.session_id)
                .await
            {
                for rule in &new_rules {
                    let _ = self.database.save_approval_rule(project_id, rule).await;
                }
            }
        }
        let _ = pending
            .responder
            .send(ApprovalResponse { decision, feedback });
        Ok(())
    }

    /// Ask the user a structured question and wait for the answer. The UI
    /// opens a modal from the `UserQuestion` event; `answer_user_question`
    /// resolves it. Cancellation resolves the wait as an error.
    pub async fn ask_user(
        &self,
        run_id: i64,
        arguments_json: &str,
        mut cancel: watch::Receiver<bool>,
    ) -> AppResult<String> {
        // 无头模式没有提问通道：立即报错而不是悬挂死等——模型应自行决策或
        // 在最终答复中向用户说明需要的信息。
        if self.is_headless() {
            return Err(
                "ask_user is unavailable in headless mode: no interactive client is connected"
                    .into(),
            );
        }
        let arguments: serde_json::Value =
            serde_json::from_str(arguments_json).unwrap_or_else(|_| serde_json::json!({}));
        let questions = parse_questions(&arguments)?;
        let request_id = format!(
            "q-{run_id}-{}",
            QUESTION_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.state.lock().await;
            Self::active_run_locked(&state, run_id)?;
            let control = state
                .controls
                .get_mut(&run_id)
                .ok_or("Run has no control channel")?;
            control.pending_question = Some(PendingQuestion {
                request_id: request_id.clone(),
                questions: questions.clone(),
                responder: tx,
            });
            self.emit_locked(
                &mut state,
                EventData::UserQuestion {
                    run_id,
                    request_id: request_id.clone(),
                    questions: questions.clone(),
                },
            );
        }
        self.emit_tool(
            run_id,
            "ask_user",
            ToolPhase::Started,
            &format!("{} 个问题", questions.len()),
        )
        .await;
        let answer = tokio::select! {
            biased;
            result = rx => result.ok().flatten(),
            _ = cancel.changed() => None,
        };
        {
            let mut state = self.state.lock().await;
            if let Some(control) = state.controls.get_mut(&run_id) {
                if control
                    .pending_question
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == request_id)
                {
                    control.pending_question = None;
                }
            }
        }
        let Some(answers) = answer else {
            self.emit_tool(run_id, "ask_user", ToolPhase::Failed, "用户取消了提问")
                .await;
            return Err("用户取消了提问".into());
        };
        let result = format_answers(&questions, &answers);
        let payload = serde_json::json!({
            "requestId": request_id,
            "questions": questions,
            "answers": answers,
        })
        .to_string();
        let payload = payload.chars().take(8192).collect::<String>();
        let _ = self
            .database
            .record_tool(run_id, "ask_user".into(), payload.clone(), true)
            .await;
        let _ = self
            .database
            .record_tool_history(
                run_id,
                "ask_user".into(),
                ToolRouter::history_target("ask_user", arguments_json),
            )
            .await;
        self.emit_tool(run_id, "ask_user", ToolPhase::Finished, &payload)
            .await;
        Ok(result)
    }

    /// Resolve the active `ask_user` suspension with structured answers.
    pub async fn answer_user_question(
        &self,
        run_id: i64,
        request_id: &str,
        answers: Vec<QuestionAnswer>,
    ) -> AppResult<()> {
        let mut state = self.state.lock().await;
        Self::active_run_locked(&state, run_id)?;
        let control = state
            .controls
            .get_mut(&run_id)
            .ok_or("Run has no control channel")?;
        let questions = control
            .pending_question
            .as_ref()
            .filter(|pending| pending.request_id == request_id)
            .map(|pending| pending.questions.clone())
            .ok_or("没有等待回答的提问")?;
        validate_answers(&questions, &answers)?;
        let pending = control
            .pending_question
            .take()
            .ok_or("没有等待回答的提问")?;
        let _ = pending.responder.send(Some(answers));
        Ok(())
    }

    fn command_arg(arguments_json: &str) -> Option<String> {
        serde_json::from_str::<serde_json::Value>(arguments_json)
            .ok()
            .and_then(|value| {
                value
                    .get("command")
                    .and_then(|command| command.as_str())
                    .map(str::to_string)
            })
    }

    fn approval_candidate(tool: &str, arguments_json: &str) -> ApprovalCandidate {
        let value: serde_json::Value =
            serde_json::from_str(arguments_json).unwrap_or_else(|_| serde_json::json!({}));
        let command = (tool == "run_command")
            .then(|| {
                value
                    .get("command")
                    .and_then(|item| item.as_str())
                    .map(str::to_string)
            })
            .flatten();
        let (target, scopable) = if let Some(command) = &command {
            (command.clone(), true)
        } else if tool.starts_with("mcp__") {
            // MCP calls have no single "target" argument: the whole canonical
            // argument set is the identity, so a different argument set never
            // reuses an earlier approval.
            let canonical = canonical_json(&value);
            let bounded = canonical.chars().count() <= MAX_RULE_PATTERN_CHARS;
            (if bounded { canonical } else { String::new() }, bounded)
        } else {
            let path = value
                .get("path")
                .and_then(|item| item.as_str())
                .map(str::to_string);
            (
                path.unwrap_or_else(|| ToolRouter::call_target(tool, arguments_json)),
                true,
            )
        };
        ApprovalCandidate {
            tool: tool.into(),
            target,
            command,
            scopable,
        }
    }

    /// Seed the session's in-memory rules from the persisted project set —
    /// once per session, so later grants propagate to future sessions while
    /// the live view stays stable.
    async fn ensure_rules_loaded(&self, session_id: i64) {
        if self
            .approval_rules
            .lock()
            .unwrap()
            .contains_key(&session_id)
        {
            return;
        }
        let loaded = match self.database.project_id_for_session(session_id).await {
            Ok(Some(project_id)) => self
                .database
                .approval_rules_for_project(project_id)
                .await
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        self.approval_rules
            .lock()
            .unwrap()
            .entry(session_id)
            .or_insert(loaded);
    }

    fn is_auto_approved(&self, session_id: i64, candidate: &ApprovalCandidate) -> bool {
        self.approval_rules
            .lock()
            .unwrap()
            .get(&session_id)
            .is_some_and(|rules| rules.iter().any(|rule| rule.matches(candidate)))
    }

    /// 权限规则 v2 求值：提取调用的 (action, resource) 对，read/edit 的绝对
    /// 路径逃出工作区时追加 external_directory 对，再按分层文件规则求值。
    /// 返回 None 表示无规则命中——调用方回落到模式门与审批记忆。
    async fn permission_effect(
        &self,
        run_root: Option<&std::path::Path>,
        tool: &str,
        arguments_json: &str,
    ) -> Option<crate::domain::PermissionEffect> {
        let mut pairs = crate::domain::action_and_resources(tool, arguments_json);
        if pairs.is_empty() {
            return None;
        }
        if let Some(root) = run_root {
            if matches!(
                tool,
                "read_file"
                    | "write_file"
                    | "apply_patch"
                    | "list_dir"
                    | "glob_files"
                    | "grep_files"
            ) {
                if let Some((_, resource)) = pairs.first() {
                    let path = std::path::Path::new(resource);
                    if path.is_absolute() && !path.starts_with(root) {
                        let dir = path
                            .parent()
                            .map(|parent| parent.to_path_buf())
                            .unwrap_or_else(|| path.to_path_buf());
                        pairs.push((
                            "external_directory".into(),
                            dir.to_string_lossy().to_string(),
                        ));
                    }
                }
            }
        }
        // 项目文件层复用 .maestro 信任边界：未信任工作区只生效全局规则。
        let trusted = self.router.trusted_project_root(run_root).await;
        self.permissions.evaluate(trusted.as_deref(), &pairs)
    }

    pub(crate) fn permissions(&self) -> &crate::services::permissions::Permissions {
        &self.permissions
    }

    pub(crate) fn hooks(&self) -> &crate::services::hooks::HookEngine {
        &self.hooks
    }

    /// Hook 触发审计回放（UI 审计抽屉）：薄透传，业务语义在 db 层。
    pub(crate) async fn hook_audit(&self, limit: i64) -> AppResult<Vec<(i64, i64, String, i64)>> {
        self.database.list_hook_audit(limit).await
    }

    /// Hook 求值统一入口：信任判定 + 审计落库。项目层 hooks 只在工作区已
    /// 信任时参与（trusted_project_root 返回 None 即未信任）。
    pub(crate) async fn evaluate_hook(
        &self,
        event: crate::services::hooks::HookEvent,
        input: &crate::services::hooks::HookInput,
        extra_envs: &[(String, String)],
    ) -> crate::services::hooks::HookVerdict {
        let run_root = if input.workspace.is_empty() {
            None
        } else {
            Some(std::path::Path::new(&input.workspace))
        };
        let trusted = self.router.trusted_project_root(run_root).await;
        let verdict = self
            .hooks
            .evaluate(event, input, trusted.is_some(), extra_envs)
            .await;
        if !verdict.audit_lines.is_empty() {
            let detail = format!("{}: {}", event.as_str(), verdict.audit_lines.join(" | "));
            let _ = self
                .database
                .record_anomaly(input.run_id.unwrap_or(0), "hook".into(), detail)
                .await;
        }
        verdict
    }

    /// 写类/文件类工具的 path 参数提取（MAESTRO_FILE 环境变量来源）。
    fn hook_file_target(tool: &str, arguments_json: &str) -> Option<String> {
        if !matches!(
            tool,
            "write_file" | "apply_patch" | "read_file" | "edit_file" | "append_file"
        ) {
            return None;
        }
        serde_json::from_str::<serde_json::Value>(arguments_json)
            .ok()
            .and_then(|value| {
                value
                    .get("path")
                    .or_else(|| value.get("file"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
    }

    /// 工具结果统一后处理（两条返回路径共用）：
    /// 1. PreToolUse hook 的 additionalContext 追加进成功结果尾部；
    /// 2. PostToolUse hook 逐调用求值（仅成功结果），stderr/备注同样尾部回灌。
    ///
    /// 失败结果不求值——工具未运行成功时 hook 语义不明（PostToolUseFailure
    /// 细分留作后续增量）。
    #[allow(clippy::too_many_arguments)]
    async fn apply_hook_postprocessing(
        &self,
        run_id: i64,
        session_id: i64,
        mode: Mode,
        run_root: Option<&PathBuf>,
        calls: &[(String, String)],
        hook_contexts: &[Vec<String>],
        mut results: Vec<AppResult<ToolPayload>>,
    ) -> Vec<AppResult<ToolPayload>> {
        let workspace = run_root
            .map(|root| root.to_string_lossy().to_string())
            .unwrap_or_default();
        for (index, result) in results.iter_mut().enumerate() {
            let Ok((text, _)) = result else {
                continue;
            };
            let contexts = hook_contexts.get(index).cloned().unwrap_or_default();
            if !contexts.is_empty() {
                text.push_str("\n\n[hook 上下文]\n");
                text.push_str(&contexts.join("\n\n"));
            }
            let Some((tool, arguments_json)) = calls.get(index) else {
                continue;
            };
            let input = crate::services::hooks::HookInput {
                event: "PostToolUse".into(),
                session_id,
                run_id: Some(run_id),
                tool: Some(tool.clone()),
                tool_input: Some(arguments_json.chars().take(64 * 1024).collect()),
                output: Some(text.chars().take(32 * 1024).collect()),
                prompt: None,
                workspace: workspace.clone(),
                mode: mode.as_str().to_string(),
            };
            let mut envs = Vec::new();
            if let Some(file) = Self::hook_file_target(tool, arguments_json) {
                envs.push(("MAESTRO_FILE".to_string(), file));
            }
            let verdict = self
                .evaluate_hook(
                    crate::services::hooks::HookEvent::PostToolUse,
                    &input,
                    &envs,
                )
                .await;
            for note in verdict.notes.iter().chain(verdict.contexts.iter()) {
                text.push_str("\n\n[hook]\n");
                text.push_str(note);
            }
        }
        results
    }

    /// CLI 入口在进入运行前调用：此后所有审批悬挂点走无头闭环。
    pub fn set_headless(&self) {
        self.headless.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_headless(&self) -> bool {
        self.headless.load(Ordering::Relaxed)
    }

    /// 工作区根的 .maestro 信任判定结果（None = 无根或未信任）——权限文件层
    /// 与 skills/架构规则共用同一边界。
    pub async fn router_trusted_root(&self, root: Option<&std::path::Path>) -> Option<PathBuf> {
        self.router.trusted_project_root(root).await
    }

    /// Session-scoped rules currently in force, for display and revocation.
    /// Addressed by run id so the UI never has to trust a session it inferred.
    /// 会话全部放行以 `tool == "*"` 的合成行出现（内存态，不入库）。
    pub async fn list_approval_rules(&self, run_id: i64) -> AppResult<Vec<ApprovalRule>> {
        let session_id = self.session_for_run(run_id).await?;
        self.ensure_rules_loaded(session_id).await;
        let mut rules = self
            .approval_rules
            .lock()
            .unwrap()
            .get(&session_id)
            .cloned()
            .unwrap_or_default();
        if self
            .full_access_sessions
            .lock()
            .unwrap()
            .contains(&session_id)
        {
            rules.insert(
                0,
                ApprovalRule {
                    tool: SESSION_GRANT_TOOL.into(),
                    pattern: "本会话全部放行".into(),
                    prefix: false,
                },
            );
        }
        Ok(rules)
    }

    pub async fn revoke_approval_rule(&self, run_id: i64, rule: &ApprovalRule) -> AppResult<bool> {
        let session_id = self.session_for_run(run_id).await?;
        // 会话全部放行是内存态而非持久规则，撤销走自己的存储。
        if rule.tool == SESSION_GRANT_TOOL {
            return Ok(self
                .full_access_sessions
                .lock()
                .unwrap()
                .remove(&session_id));
        }
        self.ensure_rules_loaded(session_id).await;
        let removed = {
            let mut rules = self.approval_rules.lock().unwrap();
            let Some(entry) = rules.get_mut(&session_id) else {
                return Ok(false);
            };
            let before = entry.len();
            entry.retain(|item| item != rule);
            entry.len() != before
        };
        if removed {
            if let Ok(Some(project_id)) = self.database.project_id_for_session(session_id).await {
                let _ = self.database.delete_approval_rule(project_id, rule).await;
            }
        }
        Ok(removed)
    }

    async fn session_for_run(&self, run_id: i64) -> AppResult<i64> {
        if let Some(session_id) = self
            .state
            .lock()
            .await
            .active_runs
            .get(&run_id)
            .map(|run| run.session_id)
        {
            return Ok(session_id);
        }
        self.database
            .list_runs()
            .await?
            .into_iter()
            .find(|run| run.id == run_id)
            .map(|run| run.session_id)
            .ok_or_else(|| "运行记录不存在".to_string())
    }

    /// Execute one model-requested tool call: classify, apply the mode gate
    /// (deny / suspend-for-approval / allow), route, audit, and return bounded
    /// text for the next conversation turn. The approval wait never holds the
    /// commands lock, so cancel/resolve/shutdown can always interpose.
    #[cfg(test)]
    pub(crate) async fn execute_model_tool(
        &self,
        run_id: i64,
        tool: &str,
        arguments_json: &str,
    ) -> AppResult<String> {
        self.execute_tool_calls(run_id, &[(tool.to_string(), arguments_json.to_string())])
            .await
            .into_iter()
            .next()
            .unwrap_or_else(|| Err("missing tool result".into()))
            .map(|(text, _)| text)
    }

    /// Execute a batch of model-requested calls that share ONE approval
    /// decision: every suspended call emits its own Started + AwaitingApproval
    /// event (each with its own preview), but the batch registers a single
    /// responder — one Approve executes all, one Reject blocks all.
    pub(crate) async fn execute_tool_calls(
        &self,
        run_id: i64,
        calls: &[(String, String)],
    ) -> Vec<AppResult<ToolPayload>> {
        self.execute_tool_calls_scoped(run_id, calls, None, None)
            .await
    }

    /// Same batch semantics, but the caller may pin the authorization mode.
    /// Subagents pass `Mode::Plan` so a hallucinated write/command is denied
    /// instead of inheriting the parent run's mode.
    #[cfg(test)]
    pub(crate) async fn execute_tool_calls_as(
        &self,
        run_id: i64,
        calls: &[(String, String)],
        mode: Option<Mode>,
    ) -> Vec<AppResult<ToolPayload>> {
        self.execute_tool_calls_scoped(run_id, calls, mode, None)
            .await
    }

    /// Child-scoped batch: tool lifecycle goes to `SubagentTool`, never to the
    /// parent timeline, and the child trace owns the persisted record.
    pub(crate) async fn execute_subagent_tool_calls(
        &self,
        run_id: i64,
        subagent_id: &str,
        calls: &[(String, String)],
        mode: Option<Mode>,
    ) -> Vec<AppResult<ToolPayload>> {
        self.execute_tool_calls_scoped(run_id, calls, mode, Some(subagent_id))
            .await
    }

    async fn execute_tool_calls_scoped(
        &self,
        run_id: i64,
        calls: &[(String, String)],
        mode: Option<Mode>,
        subagent_id: Option<&str>,
    ) -> Vec<AppResult<ToolPayload>> {
        enum Gate {
            Denied(AppResult<ToolPayload>),
            Allow(ToolEffect),
            Suspended(ToolEffect, ApprovalCandidate),
        }
        let (run, run_root, run_cancel) = {
            let _command = self.commands.lock().await;
            let state = self.state.lock().await;
            match Self::active_run_locked(&state, run_id) {
                Ok(run) => {
                    (
                        run,
                        state
                            .controls
                            .get(&run_id)
                            .and_then(|control| control.workspace_root.clone()),
                        state
                            .controls
                            .get(&run_id)
                            .map(|control| control.cancel.clone()),
                    )
                }
                Err(reason) => return calls.iter().map(|_| Err(reason.clone())).collect(),
            }
        };
        let mode = mode.unwrap_or(run.mode);
        // Phase 1: classify + gate every call before any execution so the
        // batch knows which calls suspend. Each suspended call carries its own
        // approval candidate — decisions are resolved per call, never shared.
        let mut gates = Vec::with_capacity(calls.len());
        let mut audit_kinds: Vec<AuditKind> = Vec::with_capacity(calls.len());
        // PreToolUse hook 注入的上下文按调用索引暂存，执行成功后追加进结果。
        let mut hook_contexts: Vec<Vec<String>> = vec![Vec::new(); calls.len()];
        let mut any_suspended = false;
        let mut batch_decision: Option<(bool, Option<String>)> = None;
        // 会话全部放行只在非 Plan 模式生效，且不能越过模式的绝对禁止
        // （它豁免的是 RequireApproval，Plan 的 Deny 在此之前就已分流）。
        let full_access = mode != Mode::Plan
            && self
                .full_access_sessions
                .lock()
                .unwrap()
                .contains(&run.session_id);
        self.ensure_rules_loaded(run.session_id).await;
        // 架构沙盘：存在生效规则（或规则文件损坏）时载入本会话工具历史；
        // Requirement/Extension 满足度据此判定，跨 Run 持久化于 audit 表。
        let has_rules = self.router.has_architecture_rules().await;
        let mut history: Vec<HistoryEntry> = if has_rules {
            self.database
                .session_tool_history(run.session_id)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        for (index, (tool, arguments_json)) in calls.iter().enumerate() {
            let target = ToolRouter::call_target(tool, arguments_json);
            self.emit_tool_scoped(run_id, subagent_id, tool, ToolPhase::Started, &target)
                .await;
            let is_child_background = subagent_id.is_some()
                && tool == "run_command"
                && serde_json::from_str::<serde_json::Value>(arguments_json)
                    .ok()
                    .and_then(|value| value.get("background").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
            if is_child_background {
                audit_kinds.push(AuditKind::Autonomous);
                gates.push(Gate::Denied(
                    self.block_tool_scoped(
                        run_id,
                        subagent_id,
                        tool,
                        "子智能体第一版不支持后台命令（background:true）；请改用前台命令".into(),
                    )
                    .await,
                ));
                continue;
            }
            let candidate = Self::approval_candidate(tool, arguments_json);
            let command = Self::command_arg(arguments_json);
            audit_kinds.push(
                if tool == "run_command"
                    && command
                        .as_deref()
                        .is_some_and(command_policy::is_read_only_safe)
                {
                    AuditKind::ReadOnlyAllowlist
                } else if tool == "run_command" {
                    AuditKind::Autonomous
                } else {
                    AuditKind::Extension
                },
            );
            // A historical "always allow" rule or a session grant only waives
            // an approval that the current mode would otherwise demand. It can
            // never lift a mode's absolute denial (Plan), and in Plan every
            // side-effect call must ask explicitly — rules are ignored there
            // too (会话放行对 Plan 早已无效，见上方 full_access 排除)。
            let auto = mode != Mode::Plan && self.is_auto_approved(run.session_id, &candidate);
            // Plan 下 background:true 走 shell 路径，按非只读拒绝：command 置
            // 空后 gate_call 的只读白名单判定失败，自然落回 Deny。
            let command = if mode == Mode::Plan
                && tool == "run_command"
                && serde_json::from_str::<serde_json::Value>(arguments_json)
                    .ok()
                    .and_then(|value| value.get("background").and_then(|v| v.as_bool()))
                    .unwrap_or(false)
            {
                None
            } else {
                command
            };
            let mut gate = match self.router.classify(tool).await {
                Err(reason) => Gate::Denied(
                    self.block_tool_scoped(run_id, subagent_id, tool, reason)
                        .await,
                ),
                Ok(effect) => {
                    let raw_gate = policy::gate_call(mode, tool, effect, command.as_deref());
                    // 权限规则 v2（用户显式静态策略）先于审批记忆求值：
                    // - deny 全模式生效（含 Auto；Plan 的 Deny 本就分流在前）；
                    // - allow 只豁免 RequireApproval，永不升格 Plan 的绝对拒绝；
                    // - ask 把 Allow 升级为 RequireApproval，且不被审批记忆或
                    //   会话全部放行豁免（文件规则是最高优先级的静态策略）。
                    let permission = self
                        .permission_effect(run_root.as_deref(), tool, arguments_json)
                        .await;
                    let force_ask = permission == Some(crate::domain::PermissionEffect::Ask);
                    let ruled_gate = match (permission, raw_gate) {
                        (Some(crate::domain::PermissionEffect::Deny), _) => ToolGate::Deny,
                        (
                            Some(crate::domain::PermissionEffect::Allow),
                            ToolGate::RequireApproval,
                        ) => {
                            audit_kinds[index] = AuditKind::FileRule;
                            ToolGate::Allow
                        }
                        (Some(crate::domain::PermissionEffect::Ask), ToolGate::Allow) => {
                            ToolGate::RequireApproval
                        }
                        _ => raw_gate,
                    };
                    let tool_gate = ruled_gate;
                    match tool_gate {
                        ToolGate::Deny => Gate::Denied(
                            self.block_tool_scoped(
                                run_id,
                                subagent_id,
                                tool,
                                if permission == Some(crate::domain::PermissionEffect::Deny)
                                    && raw_gate != ToolGate::Deny
                                {
                                    format!(
                                        "Permission rule denied tool: {tool}; a user permission rule denies this action/resource in every mode"
                                    )
                                } else if tool == "run_command" {
                                    // 拒绝原因透明化：模型需要知道是命令本身危险
                                    // 还是仅仅没登记，否则只能盲目换标志试探。
                                    // 用原始命令文本（不受上方 background 置空影响）。
                                    let cmd = Self::command_arg(arguments_json)
                                        .unwrap_or_default()
                                        .chars()
                                        .take(200)
                                        .collect::<String>();
                                    let wants_background =
                                        serde_json::from_str::<serde_json::Value>(arguments_json)
                                            .ok()
                                            .and_then(|value| {
                                                value.get("background").and_then(|v| v.as_bool())
                                            })
                                            .unwrap_or(false);
                                    if cmd.is_empty() {
                                        format!(
                                            "Plan Mode blocked tool: {tool}; only read tools and allowlisted read-only commands are allowed"
                                        )
                                    } else if wants_background {
                                        format!(
                                            "Plan 模式拒绝：background 后台命令在 Plan 模式不可用（走 shell 无法保证只读）。请去掉 background 以前台重试 `{cmd}`；白名单只读命令可直接执行"
                                        )
                                    } else if command_policy::is_dangerous(&cmd) {
                                        format!(
                                            "Plan 模式拒绝：命令 `{cmd}` 命中危险/写操作分类（Plan 只允许只读命令）。确需执行请切换到 Code 模式后重试"
                                        )
                                    } else {
                                        format!(
                                            "Plan 模式拒绝：命令 `{cmd}` 未命中只读命令白名单。git status/diff/log/show/blame/rev-parse/ls-files、rg/fd/grep/cat/ls/head/tail/wc/sort（相对路径）等常用只读形态可直放；含空格或 * ? 等字符的参数用引号包裹后重试（如 git ls-files \"*.rs\"）；写/危险命令请切到 Code 模式"
                                        )
                                    }
                                } else {
                                    format!(
                                        "Plan Mode blocked tool: {tool}; only read tools and allowlisted read-only commands are allowed"
                                    )
                                },
                            )
                            .await,
                        ),
                        ToolGate::RequireApproval if (auto || full_access) && !force_ask => {
                            audit_kinds[index] = if auto {
                                AuditKind::RuleApproved
                            } else {
                                AuditKind::SessionGranted
                            };
                            Gate::Allow(effect)
                        }
                        ToolGate::RequireApproval => {
                            any_suspended = true;
                            Gate::Suspended(effect, candidate)
                        }
                        ToolGate::Allow => Gate::Allow(effect),
                    }
                }
            };
            // Hook PreToolUse：静态门禁（模式/权限）之后、架构沙盘之前。
            // 已 Deny 的调用不再求值（省进程成本）；hook 阻断转为 Denied
            // 回灌模型，additionalContext 暂存待执行成功后注入结果。
            if matches!(gate, Gate::Allow(_) | Gate::Suspended(_, _)) {
                let workspace = run_root
                    .as_ref()
                    .map(|root| root.to_string_lossy().to_string())
                    .unwrap_or_default();
                let input = crate::services::hooks::HookInput {
                    event: "PreToolUse".into(),
                    session_id: run.session_id,
                    run_id: Some(run_id),
                    tool: Some(tool.clone()),
                    tool_input: Some(arguments_json.chars().take(64 * 1024).collect()),
                    output: None,
                    prompt: None,
                    workspace,
                    mode: mode.as_str().to_string(),
                };
                let mut envs = Vec::new();
                if let Some(file) = Self::hook_file_target(tool, arguments_json) {
                    envs.push(("MAESTRO_FILE".to_string(), file));
                }
                envs.push((
                    "MAESTRO_TARGET".to_string(),
                    target.chars().take(4096).collect::<String>(),
                ));
                let verdict = self
                    .evaluate_hook(crate::services::hooks::HookEvent::PreToolUse, &input, &envs)
                    .await;
                if let Some(reason) = verdict.block_reason {
                    gate = Gate::Denied(
                        self.block_tool_scoped(
                            run_id,
                            subagent_id,
                            tool,
                            format!("【hook 拦截】{reason}"),
                        )
                        .await,
                    );
                } else {
                    hook_contexts[index].extend(verdict.contexts);
                }
            }
            // 架构预检（审批前）：本会话历史 + 本批次此前调用的乐观快照。
            // 命中阻断即在进入审批前拦下；是否可放行仍以 Phase 3 真实历史为准。
            if has_rules {
                let effect = match &gate {
                    Gate::Allow(effect) | Gate::Suspended(effect, _) => Some(*effect),
                    Gate::Denied(_) => None,
                };
                if let Some(effect) = effect {
                    let mut optimistic = history.clone();
                    for (prior_tool, prior_args) in calls.iter().take(index) {
                        optimistic.push(HistoryEntry {
                            tool: prior_tool.clone(),
                            target: ToolRouter::history_target(prior_tool, prior_args),
                            run_id,
                            outcome: None,
                        });
                    }
                    let decision = self
                        .router
                        .architecture_decision(
                            tool,
                            arguments_json,
                            effect,
                            &optimistic,
                            run_id,
                            run_root.as_deref(),
                            run.prompt.as_str(),
                            subagent_id.is_some(),
                        )
                        .await;
                    self.emit_architecture_trace(
                        run_id,
                        run.session_id,
                        subagent_id,
                        tool,
                        &target,
                        &decision,
                    )
                    .await;
                    if decision.blocked {
                        gate = Gate::Denied(
                            self.block_tool_scoped(
                                run_id,
                                subagent_id,
                                tool,
                                Self::architecture_reason(&decision),
                            )
                            .await,
                        );
                    }
                }
            }
            gates.push(gate);
        }
        // Pure read-only batches run concurrently — 仅当没有架构规则时：
        // 读工具同样可能被 Trigger(read) 命中，且历史顺序必须串行记录。
        if !any_suspended
            && !has_rules
            && !calls.is_empty()
            && gates
                .iter()
                .all(|gate| matches!(gate, Gate::Allow(ToolEffect::ReadOnly)))
        {
            let outcomes =
                futures_util::future::join_all(calls.iter().map(|(tool, arguments_json)| {
                    self.router.execute_scoped(
                        run_id,
                        run.session_id,
                        tool,
                        arguments_json,
                        run_root.as_deref(),
                        run_cancel.as_ref().map(|cancel| cancel.subscribe()),
                        subagent_id.unwrap_or(""),
                    )
                }))
                .await;
            let mut results = Vec::with_capacity(calls.len());
            for ((tool, arguments_json), outcome) in calls.iter().zip(outcomes) {
                let target = ToolRouter::call_target(tool, arguments_json);
                results.push(
                    self.finish_tool_outcome(
                        run_id,
                        run.session_id,
                        subagent_id,
                        tool,
                        arguments_json,
                        &target,
                        "extension",
                        ToolEffect::ReadOnly,
                        outcome,
                    )
                    .await,
                );
            }
            return self
                .apply_hook_postprocessing(
                    run_id,
                    run.session_id,
                    mode,
                    run_root.as_ref(),
                    calls,
                    &hook_contexts,
                    results,
                )
                .await;
        }

        // Phase 2: execute calls in order. Every suspended call gets its own
        // preview, its own wait, and its own decision — a single approval can
        // no longer smuggle a batch of mixed side effects through (ZCode
        // per-call approval baseline).
        let mut results = Vec::with_capacity(calls.len());
        for (index, (tool, arguments_json)) in calls.iter().enumerate() {
            // A batch can be large; stop before the next side effect instead of
            // finishing every call after the user pressed stop.
            let cancelled = {
                let state = self.state.lock().await;
                state
                    .controls
                    .get(&run_id)
                    .is_none_or(|control| *control.cancel.borrow())
            };
            if cancelled {
                results.push(Err("Run cancelled".into()));
                continue;
            }
            match &mut gates[index] {
                Gate::Denied(result) => {
                    results.push(std::mem::replace(result, Ok((String::new(), Vec::new()))))
                }
                Gate::Suspended(effect, candidate) => {
                    // 本批已有批量决定：不再弹卡，直接套用（clone 而非 take —
                    // 同一决定对批内所有后续挂起生效，批入口负责清空）。
                    let bulk = batch_decision.clone();
                    if let Some(bulk) = bulk {
                        if !bulk.0 {
                            let reason = bulk
                                .1
                                .as_deref()
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                                .map(|value| format!("用户拒绝了该操作：{value}"))
                                .unwrap_or_else(|| "用户拒绝了该操作".into());
                            results.push(
                                self.block_tool_scoped(run_id, subagent_id, tool, reason)
                                    .await,
                            );
                            continue;
                        }
                        let target = ToolRouter::call_target(tool, arguments_json);
                        let (blocked, reminder) = self
                            .architecture_gate(
                                run_id,
                                run.session_id,
                                subagent_id,
                                tool,
                                arguments_json,
                                &target,
                                *effect,
                                &history,
                                has_rules,
                                run_root.as_deref(),
                                run.prompt.as_str(),
                            )
                            .await;
                        if let Some(blocked) = blocked {
                            results.push(blocked);
                            continue;
                        }
                        let mut result = self
                            .finish_tool(
                                run_id,
                                run.session_id,
                                subagent_id,
                                tool,
                                arguments_json,
                                &target,
                                "batch approved",
                                *effect,
                            )
                            .await;
                        if let (Ok((text, _)), Some(reminder)) = (&mut result, &reminder) {
                            text.push_str("\n\n");
                            text.push_str(reminder);
                        }
                        if result.is_ok() {
                            history.push(HistoryEntry {
                                tool: tool.clone(),
                                target: ToolRouter::history_target(tool, arguments_json),
                                run_id,
                                outcome: None,
                            });
                        }
                        results.push(result);
                        continue;
                    }
                    let approval_lock = {
                        let state = self.state.lock().await;
                        state.controls.get(&run_id).map(|control| control.approval_lock.clone())
                    };
                    let Some(approval_lock) = approval_lock else {
                        results.push(Err("Run was cancelled or application is shutting down".into()));
                        continue;
                    };
                    let _approval_guard = approval_lock.lock().await;
                    // Snapshot the write target right before the card is
                    // shown, so an edit made while the user decides is
                    // detected instead of overwritten.
                    let baseline = self
                        .router
                        .write_baseline(run_root.as_deref(), tool, arguments_json)
                        .await;
                    let preview = self
                        .router
                        .approval_preview(run_root.as_deref(), tool, arguments_json)
                        .await;
                    self.emit_tool_scoped(
                        run_id,
                        subagent_id,
                        tool,
                        ToolPhase::AwaitingApproval,
                        &preview,
                    )
                    .await;
                    // 无头模式没有审批客户端：悬挂等于死等。直接按拒绝闭环并
                    // 给出模型可补救的指引（调整模式或权限规则后重试）。
                    if self.is_headless() {
                        results.push(
                            self.block_tool_scoped(
                                run_id,
                                subagent_id,
                                tool,
                                format!(
                                    "Maestro requested permission to use {tool}, but no approval client is configured (headless mode). Rerun with a more permissive mode or add an explicit allow rule to permissions.json"
                                ),
                            )
                            .await,
                        );
                        continue;
                    }
                    let (approved, feedback, decision) = self
                        .wait_for_approval(run_id, run.session_id, candidate.clone())
                        .await;
                    match decision {
                        Some(ApprovalDecision::AllowBatch) => batch_decision = Some((true, None)),
                        Some(ApprovalDecision::DenyBatch) => batch_decision = Some((false, feedback.clone())),
                        _ => {}
                    }
                    if !approved {
                        let reason = feedback
                            .as_deref()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(|value| format!("用户拒绝了该操作：{value}"))
                            .unwrap_or_else(|| "用户拒绝了该操作".into());
                        results.push(
                            self.block_tool_scoped(run_id, subagent_id, tool, reason)
                                .await,
                        );
                        continue;
                    }
                    // An approved write must still match what the user saw.
                    if let Err(conflict) = self
                        .router
                        .verify_write_baseline(run_root.as_deref(), tool, arguments_json, &baseline)
                        .await
                    {
                        results.push(
                            self.block_tool_scoped(run_id, subagent_id, tool, conflict)
                                .await,
                        );
                        continue;
                    }
                    let target = ToolRouter::call_target(tool, arguments_json);
                    let (blocked, reminder) = self
                        .architecture_gate(
                            run_id,
                            run.session_id,
                            subagent_id,
                            tool,
                            arguments_json,
                            &target,
                            *effect,
                            &history,
                            has_rules,
                            run_root.as_deref(),
                            run.prompt.as_str(),
                        )
                        .await;
                    if let Some(blocked) = blocked {
                        results.push(blocked);
                        continue;
                    }
                    let mut result = self
                        .finish_tool(
                            run_id,
                            run.session_id,
                            subagent_id,
                            tool,
                            arguments_json,
                            &target,
                            "user approved",
                            *effect,
                        )
                        .await;
                    if let (Ok((text, _)), Some(reminder)) = (&mut result, &reminder) {
                        // 放行+附言：提醒跟工具结果一起回到模型上下文。
                        text.push_str("\n\n");
                        text.push_str(reminder);
                    }
                    if result.is_ok() {
                        history.push(HistoryEntry {
                            tool: tool.clone(),
                            target: ToolRouter::history_target(tool, arguments_json),
                            run_id,
                            outcome: None,
                        });
                    }
                    results.push(result);
                }
                Gate::Allow(effect) => {
                    let audit = Self::audit_label(audit_kinds[index]);
                    let target = ToolRouter::call_target(tool, arguments_json);
                    let (blocked, reminder) = self
                        .architecture_gate(
                            run_id,
                            run.session_id,
                            subagent_id,
                            tool,
                            arguments_json,
                            &target,
                            *effect,
                            &history,
                            has_rules,
                            run_root.as_deref(),
                            run.prompt.as_str(),
                        )
                        .await;
                    if let Some(blocked) = blocked {
                        results.push(blocked);
                        continue;
                    }
                    let mut result = self
                        .finish_tool(
                            run_id,
                            run.session_id,
                            subagent_id,
                            tool,
                            arguments_json,
                            &target,
                            audit,
                            *effect,
                        )
                        .await;
                    if let (Ok((text, _)), Some(reminder)) = (&mut result, &reminder) {
                        text.push_str("\n\n");
                        text.push_str(reminder);
                    }
                    if result.is_ok() {
                        history.push(HistoryEntry {
                            tool: tool.clone(),
                            target: ToolRouter::history_target(tool, arguments_json),
                            run_id,
                            outcome: None,
                        });
                    }
                    results.push(result);
                }
            }
        }
        self.apply_hook_postprocessing(
            run_id,
            run.session_id,
            mode,
            run_root.as_ref(),
            calls,
            &hook_contexts,
            results,
        )
        .await
    }

    /// Phase 3 架构权威检查（执行前最后一次）：真实历史上的完整求值，
    /// 命中时发出 trace 事件；返回 (Some(Err), _) 表示拦截结果，
    /// 放行时可能带回 reminder（Remind 动作 / 欠账自动提醒），由调用点
    /// 拼进工具结果随结果回到模型上下文。
    #[allow(clippy::too_many_arguments)]
    async fn architecture_gate(
        &self,
        run_id: i64,
        session_id: i64,
        subagent_id: Option<&str>,
        tool: &str,
        arguments_json: &str,
        target: &str,
        effect: ToolEffect,
        history: &[HistoryEntry],
        has_rules: bool,
        run_root: Option<&std::path::Path>,
        user_message: &str,
    ) -> (Option<AppResult<ToolPayload>>, Option<String>) {
        if !has_rules {
            return (None, None);
        }
        let decision = self
            .router
            .architecture_decision(
                tool,
                arguments_json,
                effect,
                history,
                run_id,
                run_root,
                user_message,
                subagent_id.is_some(),
            )
            .await;
        self.emit_architecture_trace(run_id, session_id, subagent_id, tool, target, &decision)
            .await;
        if decision.blocked {
            return (
                Some(
                    self.block_tool_scoped(
                        run_id,
                        subagent_id,
                        tool,
                        Self::architecture_reason(&decision),
                    )
                    .await,
                ),
                None,
            );
        }
        (None, decision.reminder)
    }

    /// 特殊通道调用（`ask_user`/`spawn_subagent`——不走 execute_tool_calls）
    /// 的架构检查：读最新会话历史，语义与批内 `architecture_gate` 一致。
    /// `Ok(reminder)` 放行（reminder 附进工具结果）；`Err(reason)` 拦截。
    pub(crate) async fn architecture_check_special(
        &self,
        run_id: i64,
        session_id: i64,
        tool: &str,
        arguments_json: &str,
        user_message: &str,
    ) -> Result<Option<String>, String> {
        if !self.router.has_architecture_rules().await {
            return Ok(None);
        }
        let effect = match self.router.classify(tool).await {
            Ok(effect) => effect,
            Err(_) => return Ok(None),
        };
        let run_root = self.run_workspace_root(run_id).await;
        let history = self
            .database
            .session_tool_history(session_id)
            .await
            .unwrap_or_default();
        let target = ToolRouter::history_target(tool, arguments_json);
        // 特殊通道只服务父循环（子循环成员派发走 run_subagent 内部路径），
        // 且 spawn/ask_user/exit_plan 均非写调用——in_child_loop 恒 false。
        let decision = self
            .router
            .architecture_decision(
                tool,
                arguments_json,
                effect,
                &history,
                run_id,
                run_root.as_deref(),
                user_message,
                false,
            )
            .await;
        self.emit_architecture_trace(run_id, session_id, None, tool, &target, &decision)
            .await;
        if decision.blocked {
            return Err(Self::architecture_reason(&decision));
        }
        // 严格委托重派封顶：连续非 clean 结局耗尽重派次数后拒绝再次派发——
        // 验收失败的死循环在机器层终止，剩余选择是如实上报用户。
        if tool == "spawn_subagent" {
            let spawn_type = serde_json::from_str::<serde_json::Value>(arguments_json)
                .ok()
                .and_then(|value| {
                    value
                        .get("subagent_type")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "explore".into());
            let strict = self.router.strict_isolation_nodes().await;
            if strict.iter().any(|(_, name)| name == &spawn_type) {
                let failures =
                    crate::domain::consecutive_spawn_failures(&history, run_id, &spawn_type);
                if failures > crate::domain::MAX_SQUAD_REDISPATCH {
                    return Err(format!(
                        "军团/子智能体 {spawn_type} 已连续 {failures} 次验收未通过或编排违例，重派上限（{} 次）耗尽：请在最终答复中向用户如实上报验收未通过及失败原因，不要继续重派",
                        crate::domain::MAX_SQUAD_REDISPATCH
                    ));
                }
            }
        }
        Ok(decision.reminder)
    }

    /// 命中 Trigger 时向前端发出节点级执行轨迹（仅父 Run；子智能体评估
    /// 照常，但不发事件以免污染父画布）。
    async fn emit_architecture_trace(
        &self,
        run_id: i64,
        session_id: i64,
        subagent_id: Option<&str>,
        tool: &str,
        target: &str,
        decision: &GraphDecision,
    ) {
        if subagent_id.is_some() || !decision.matched {
            return;
        }
        let mut state = self.state.lock().await;
        if Self::active_run_locked(&state, run_id).is_ok() {
            self.emit_locked(
                &mut state,
                EventData::ArchitectureTrace {
                    run_id,
                    session_id,
                    tool: tool.into(),
                    target: target.into(),
                    blocked: decision.blocked,
                    message: decision.message.clone(),
                    steps: decision.trace.clone(),
                },
            );
        }
    }

    /// 注入 agent_loop 请求的架构契约文本；无规则时为空串。
    pub async fn architecture_brief(&self, run_root: Option<&std::path::Path>) -> String {
        self.router.architecture_brief(run_root).await
    }

    /// 规则暂停（运行态、不持久化——重启自动恢复）：暂停后
    /// `has_architecture_rules` 恒 false，三条求值入口与契约注入全短路。
    pub fn set_architecture_paused(&self, paused: bool) {
        self.router.set_architecture_paused(paused);
    }

    pub fn architecture_paused(&self) -> bool {
        self.router.architecture_paused()
    }

    /// 沙盘装配：该类型子智能体经 Extension → Subagent 绑定获得的扩展授权。
    pub async fn subagent_grants(
        &self,
        run_root: Option<&std::path::Path>,
        agent: &str,
    ) -> Vec<crate::services::tool_router::SubagentGrant> {
        self.router.subagent_grants(run_root, agent).await
    }

    /// 军团运行时解析：squads[name] → 指挥/成员/各级装配授权。
    /// spawn_subagent 的 type 在 agent 定义未命中时走这里；成员/孙级不查。
    pub async fn squad_runtime(
        &self,
        run_root: Option<&std::path::Path>,
        squad: &str,
    ) -> Option<crate::services::tool_router::ResolvedSquad> {
        self.router.squad_runtime(run_root, squad).await
    }

    /// Run 末欠账查询：会话历史中仍挂着未验收的事后义务（optional 义务也计入——
    /// 它不拦调用但会追问）。非空时向画布发 pending trace 让节点亮琥珀色。
    pub async fn architecture_outstanding(
        &self,
        run_id: i64,
        session_id: i64,
        run_root: Option<&std::path::Path>,
        user_message: &str,
    ) -> Vec<ArmedObligation> {
        self.ensure_rules_loaded(session_id).await;
        if !self.router.has_architecture_rules().await {
            return Vec::new();
        }
        let history = self
            .database
            .session_tool_history(session_id)
            .await
            .unwrap_or_default();
        let mut outstanding = self
            .router
            .architecture_outstanding(&history, run_id, run_root, user_message)
            .await;
        // 严格委托验收追问：最近一次派发结局非 clean 且重派未超封顶——
        // 验收未通过前不许收尾交差；超封顶后 spawn 通道已拒绝，不再追问。
        for (node_id, name) in self.router.strict_isolation_nodes().await {
            let failures = crate::domain::consecutive_spawn_failures(&history, run_id, &name);
            if (1..=crate::domain::MAX_SQUAD_REDISPATCH).contains(&failures) {
                let remaining = crate::domain::MAX_SQUAD_REDISPATCH - failures + 1;
                outstanding.push(ArmedObligation {
                    node_id,
                    message: format!(
                        "军团/子智能体 {name} 验收未通过或编排违例（连续 {failures} 次）：须重派修复（还可重派 {remaining} 次）；重派耗尽后须在最终答复中向用户如实上报验收未通过"
                    ),
                });
            }
        }
        if !outstanding.is_empty() {
            let decision = GraphDecision {
                matched: true,
                blocked: false,
                warn: false,
                message: Some(
                    outstanding
                        .iter()
                        .map(|item| item.message.clone())
                        .collect::<Vec<_>>()
                        .join("；"),
                ),
                reminder: None,
                trace: outstanding
                    .iter()
                    .map(|item| TraceStep {
                        node_id: item.node_id.clone(),
                        status: TraceStatus::Pending,
                    })
                    .collect(),
            };
            self.emit_architecture_trace(run_id, session_id, None, "__run_end__", "", &decision)
                .await;
        }
        outstanding
    }

    /// 保存规则后刷新运行时缓存（架构沙盘 IPC 调用）。
    pub async fn reload_architecture(&self) {
        self.router.reload_architecture().await;
    }

    /// One call's approval wait: installs the responder on the run's control
    /// channel and returns the decision. `allow_always` rules are recorded by
    /// `resolve_approval` against exactly this call's candidate.
    async fn wait_for_approval(
        &self,
        run_id: i64,
        session_id: i64,
        candidate: ApprovalCandidate,
    ) -> (bool, Option<String>, Option<ApprovalDecision>) {
        let (tx, rx) = oneshot::channel();
        let waiting = {
            let mut state = self.state.lock().await;
            if Self::active_run_locked(&state, run_id).is_ok() {
                if let Some(control) = state.controls.get_mut(&run_id) {
                    control.pending = Some(PendingApproval {
                        responder: tx,
                        session_id,
                        candidates: vec![candidate],
                    });
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !waiting {
            return (false, None, None);
        }
        match rx.await {
            Ok(ApprovalResponse { decision, feedback }) => {
                if decision.is_allow() {
                    (true, None, Some(decision))
                } else {
                    (false, feedback, Some(decision))
                }
            }
            Err(_) => (false, None, None),
        }
    }

    /// 架构拦截的模型可读理由：Warn 动作用警告前缀，仍属拦截。
    fn architecture_reason(decision: &GraphDecision) -> String {
        let message = decision
            .message
            .clone()
            .unwrap_or_else(|| "架构规则拦截".into());
        if decision.warn {
            format!("【架构警告】{message}")
        } else {
            message
        }
    }

    fn audit_label(kind: AuditKind) -> &'static str {
        match kind {
            AuditKind::RuleApproved => "auto-approved",
            AuditKind::FileRule => "permission rule",
            AuditKind::SessionGranted => "session granted",
            AuditKind::ReadOnlyAllowlist => "read-only allowlist",
            AuditKind::Autonomous => "autonomous",
            AuditKind::Extension => "extension",
        }
    }

    fn apply_trace_tool(view: &mut SubagentView, tool: &str, phase: ToolPhase, detail: &str) {
        let pending = view
            .tools
            .iter()
            .position(|call| call.tool == tool && call.pending == Some(true));
        let entry = ToolCallView {
            run_id: view.run_id,
            tool: tool.into(),
            detail: detail.into(),
            allowed: !matches!(phase, ToolPhase::Failed | ToolPhase::Blocked),
            blocked: matches!(phase, ToolPhase::Blocked).then_some(true),
            subagent_id: Some(view.id.clone()),
            pending: matches!(phase, ToolPhase::Started | ToolPhase::AwaitingApproval)
                .then_some(true),
            target: (phase == ToolPhase::Started).then(|| detail.to_string()),
        };
        match pending {
            Some(index) => {
                let target = view.tools[index].target.clone().or(entry.target);
                view.tools[index] = ToolCallView { target, ..entry };
            }
            None => view.tools.push(entry),
        }
    }

    fn format_subagent_reports(traces: &[SubagentView]) -> String {
        let mut body = String::new();
        for trace in traces {
            let summary: String = trace.summary.chars().take(4000).collect();
            if summary.trim().is_empty() {
                continue;
            }
            let indented = summary
                .lines()
                .map(|line| format!("  {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            let block = format!(
                "- [{}] {} · {} · {} 次工具\n{}\n",
                trace.agent,
                trace.description,
                trace.status.label(),
                trace.tool_count,
                indented
            );
            if body.len() + block.len() > 16_000 {
                break;
            }
            body.push_str(&block);
        }
        if body.is_empty() {
            String::new()
        } else {
            format!("## 本会话此前的子智能体报告（只读证据，不要当作新任务）\n{body}")
        }
    }

    /// Execute the routed call, audit the terminal result, emit
    /// Finished/Failed and refresh the workspace on any side effect.
    #[allow(clippy::too_many_arguments)]
    async fn finish_tool(
        &self,
        run_id: i64,
        session_id: i64,
        subagent_id: Option<&str>,
        tool: &str,
        arguments_json: &str,
        target: &str,
        audit: &str,
        effect: ToolEffect,
    ) -> AppResult<ToolPayload> {
        // A running command must stop when the user stops the run, instead of
        // waiting out its timeout: hand the exec adapter the run's cancel signal.
        let (cancel, run_root) = {
            let state = self.state.lock().await;
            let control = state.controls.get(&run_id);
            (
                control.map(|control| control.cancel.subscribe()),
                control.and_then(|control| control.workspace_root.clone()),
            )
        };
        let outcome = self
            .router
            .execute_scoped(
                run_id,
                session_id,
                tool,
                arguments_json,
                run_root.as_deref(),
                cancel,
                subagent_id.unwrap_or(""),
            )
            .await;
        self.finish_tool_outcome(
            run_id,
            session_id,
            subagent_id,
            tool,
            arguments_json,
            target,
            audit,
            effect,
            outcome,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_tool_outcome(
        &self,
        run_id: i64,
        session_id: i64,
        subagent_id: Option<&str>,
        tool: &str,
        arguments_json: &str,
        target: &str,
        audit: &str,
        effect: ToolEffect,
        outcome: AppResult<ToolOutcome>,
    ) -> AppResult<ToolPayload> {
        match outcome {
            Ok(outcome) => {
                let images = outcome.images.clone();
                let write_counts = if let Some(report) = &outcome.write {
                    let (added, removed) = line_change_counts(&report.before, &report.after);
                    let _ = self
                        .database
                        .record_file_change(
                            run_id,
                            session_id,
                            report.path.clone(),
                            added,
                            removed,
                            report.before.clone(),
                            report.after.clone(),
                        )
                        .await;
                    // 累计净差：与 DB merge_file_changes 同口径（首 before → 末 after），
                    // 含子代理写入（同一 run_id）；before/after 截断后这是唯一权威计数。
                    let net = {
                        let mut map = self.write_net.lock().unwrap();
                        let entry = map
                            .entry(run_id)
                            .or_default()
                            .entry(report.path.clone())
                            .or_insert_with(|| (report.before.clone(), report.after.clone()));
                        entry.1 = report.after.clone();
                        line_change_counts(&entry.0, &entry.1)
                    };
                    Some((added, removed, net.0, net.1))
                } else {
                    None
                };
                let detail = if target.is_empty() {
                    audit.to_string()
                } else {
                    format!("{audit} · {target}")
                };
                if subagent_id.is_none() {
                    self.database
                        .record_tool(run_id, tool.into(), detail, true)
                        .await?;
                    // 架构沙盘 Session 历史：跨 Run 判定 Requirement/扩展满足度。
                    let _ = self
                        .database
                        .record_tool_history(
                            run_id,
                            tool.into(),
                            ToolRouter::history_target(tool, arguments_json),
                        )
                        .await;
                }
                if let Some(steps) = &outcome.plan {
                    let mut state = self.state.lock().await;
                    if Self::active_run_locked(&state, run_id).is_ok() {
                        self.emit_locked(
                            &mut state,
                            EventData::TaskPlanUpdated {
                                run_id,
                                session_id,
                                steps: steps.clone(),
                            },
                        );
                    }
                }
                let event_detail = match &outcome.write {
                    Some(report) => serde_json::json!({
                        "kind": "write_result",
                        "path": report.path,
                        "before": report.before.chars().take(8192).collect::<String>(),
                        "after": report.after.chars().take(8192).collect::<String>(),
                        // before/after are display-bounded — ship the full-content
                        // counts so panels never recompute on truncated text.
                        "added": write_counts.map(|counts| counts.0).unwrap_or_default(),
                        "removed": write_counts.map(|counts| counts.1).unwrap_or_default(),
                        // 同文件多次写入的累计净差（首 before → 末 after），与变更卡口径一致。
                        "net_added": write_counts.map(|counts| counts.2).unwrap_or_default(),
                        "net_removed": write_counts.map(|counts| counts.3).unwrap_or_default(),
                    })
                    .to_string(),
                    None => outcome.text.chars().take(2048).collect::<String>(),
                };
                self.emit_tool_scoped(
                    run_id,
                    subagent_id,
                    tool,
                    ToolPhase::Finished,
                    &event_detail,
                )
                .await;
                if effect != ToolEffect::ReadOnly {
                    let mut state = self.state.lock().await;
                    self.emit_locked(&mut state, EventData::WorkspaceChanged);
                }
                Ok((outcome.text, images))
            }
            Err(reason) => {
                if subagent_id.is_none() {
                    let _ = self
                        .database
                        .record_tool(run_id, tool.into(), reason.clone(), false)
                        .await;
                }
                self.emit_tool_scoped(run_id, subagent_id, tool, ToolPhase::Failed, &reason)
                    .await;
                Err(reason)
            }
        }
    }

    pub async fn list_agents(
        &self,
        scope: String,
    ) -> AppResult<Vec<crate::domain::AgentDefinition>> {
        let workspace = self.router.workspace_root().await;
        // "all" is the runtime/spawn view — untrusted project agents stay out.
        // Explicit scopes keep the raw root so the UI can still inspect or
        // delete a hostile definition from an untrusted checkout.
        let workspace = if scope == "all" {
            self.router.trusted_project_root(workspace.as_deref()).await
        } else {
            workspace
        };
        Ok(crate::adapters::agents::list(
            self.router.extensions().maestro_dir(),
            workspace.as_deref(),
            &scope,
        ))
    }

    pub async fn save_agent(
        &self,
        scope: String,
        agent: crate::domain::AgentDefinition,
    ) -> AppResult<()> {
        let workspace = self.router.workspace_root().await;
        crate::adapters::agents::save(
            self.router.extensions().maestro_dir(),
            workspace.as_deref(),
            &scope,
            &agent,
        )
    }

    pub async fn delete_agent(&self, scope: String, name: String) -> AppResult<()> {
        let workspace = self.router.workspace_root().await;
        crate::adapters::agents::delete(
            self.router.extensions().maestro_dir(),
            workspace.as_deref(),
            &scope,
            &name,
        )
    }

    /// 批量启用/禁用（hidden 即禁用语义）；逐项三态，单项失败不阻断其余。
    /// set_hidden 按 effective() 的 def.source 定位实际文件（item.scope 仅作卡片身份）。
    pub async fn set_agents_hidden(
        &self,
        items: Vec<crate::domain::AgentItemRef>,
        hidden: bool,
    ) -> AppResult<Vec<crate::domain::AgentImportOutcome>> {
        let workspace = self.router.workspace_root().await;
        Ok(crate::adapters::agents::set_hidden(
            self.router.extensions().maestro_dir(),
            workspace.as_deref(),
            &items,
            hidden,
        ))
    }

    /// 批量删除：逐项三态；builtin 记 failed。
    pub async fn delete_agents(
        &self,
        items: Vec<crate::domain::AgentItemRef>,
    ) -> AppResult<Vec<crate::domain::AgentImportOutcome>> {
        let workspace = self.router.workspace_root().await;
        Ok(crate::adapters::agents::delete_many(
            self.router.extensions().maestro_dir(),
            workspace.as_deref(),
            &items,
        ))
    }

    /// 批量导入本地目录 Agent ——写入全局 ~/.maestro/agents，不经工作区 scope。
    pub async fn import_agents_dir(
        &self,
        path: String,
    ) -> AppResult<Vec<crate::domain::AgentImportOutcome>> {
        crate::adapters::agents::import_from_dir(self.router.extensions().maestro_dir(), &path)
    }

    /// 浅克隆 GitHub 仓库后批量导入 Agent（agency-agents-zh 类格式转换）。
    pub async fn import_agents_github(
        &self,
        repo_url: String,
    ) -> AppResult<Vec<crate::domain::AgentImportOutcome>> {
        crate::adapters::agents::import_from_github(
            self.router.extensions().maestro_dir(),
            &repo_url,
        )
        .await
    }

    /// 全局子智能体默认（~/.maestro/agents.json）；每次 spawn 读取——文件仅数百字节。
    pub fn agent_defaults(&self) -> AppResult<crate::domain::SubagentDefaults> {
        crate::adapters::agents::load_defaults(self.router.extensions().maestro_dir())
    }

    pub async fn save_agent_defaults(
        &self,
        defaults: crate::domain::SubagentDefaults,
    ) -> AppResult<()> {
        crate::adapters::agents::save_defaults(self.router.extensions().maestro_dir(), &defaults)
    }

    pub async fn run_change_summary(
        &self,
        run_id: i64,
    ) -> AppResult<crate::domain::RunChangeSummary> {
        // Keep DB-side files/state, but report net additions/deletions over the
        // merged per-path diff (first before → last after) so the summary card
        // matches the diff the review panel actually renders.
        let mut summary = self.database.run_change_summary(run_id).await?;
        let merged = merge_file_changes(self.database.run_changes(run_id).await?);
        summary.additions = merged.iter().map(|change| change.added).sum();
        summary.deletions = merged.iter().map(|change| change.removed).sum();
        summary.files = merged.len() as i64;
        Ok(summary)
    }

    pub async fn run_changes(&self, run_id: i64) -> AppResult<Vec<crate::domain::RunFileChange>> {
        Ok(merge_file_changes(self.database.run_changes(run_id).await?))
    }

    pub async fn change_narrative(
        &self,
        run_id: i64,
    ) -> AppResult<Option<crate::domain::RunChangeNarrative>> {
        self.database.change_narrative(run_id).await
    }

    pub async fn record_change_narrative(
        &self,
        run_id: i64,
        session_id: i64,
        status: String,
        text: String,
    ) -> AppResult<()> {
        self.database
            .record_change_narrative(run_id, session_id, status, text)
            .await
    }

    /// 调度白话变更说明生成（成功收尾且有文件变更的非 Plan 轮次）；
    /// detached——pending/done/failed 三态落库，失败只进 audit。
    pub(crate) fn schedule_change_narrative(
        self: &Arc<Self>,
        job: crate::services::change_narrative::NarrativeJob,
    ) {
        crate::services::change_narrative::schedule(self, job);
    }

    async fn visible_change_run_ids(
        &self,
        session_id: i64,
    ) -> AppResult<std::collections::HashSet<i64>> {
        Ok(self
            .database
            .session_detail(session_id)
            .await?
            .runs
            .into_iter()
            .map(|run| run.id)
            .collect())
    }

    pub async fn session_run_change_summaries(
        &self,
        session_id: i64,
    ) -> AppResult<Vec<crate::domain::RunChangeSummaryEntry>> {
        let visible = self.visible_change_run_ids(session_id).await?;
        let rows = self
            .database
            .session_file_change_rows(session_id)
            .await?
            .into_iter()
            .filter(|row| visible.contains(&row.run_id))
            .collect::<Vec<_>>();
        let mut order: Vec<i64> = Vec::new();
        let mut grouped: std::collections::HashMap<i64, Vec<crate::domain::SessionFileChangeRow>> =
            std::collections::HashMap::new();
        for row in rows {
            if !grouped.contains_key(&row.run_id) {
                order.push(row.run_id);
            }
            grouped.entry(row.run_id).or_default().push(row);
        }
        Ok(order
            .into_iter()
            .filter_map(|run_id| {
                let rows = grouped.remove(&run_id)?;
                let reverted = !rows.is_empty() && rows.iter().all(|row| row.reverted_at.is_some());
                let merged =
                    merge_file_changes(rows.iter().map(|row| row.as_file_change()).collect());
                (merged.len() as i64 > 0).then(|| crate::domain::RunChangeSummaryEntry {
                    run_id,
                    files: merged.len() as i64,
                    additions: merged.iter().map(|change| change.added).sum(),
                    deletions: merged.iter().map(|change| change.removed).sum(),
                    state: if reverted { "reverted" } else { "applied" }.to_string(),
                })
            })
            .collect())
    }

    pub async fn session_changes(
        &self,
        session_id: i64,
    ) -> AppResult<Vec<crate::domain::RunFileChange>> {
        let visible = self.visible_change_run_ids(session_id).await?;
        let rows = self.database.session_file_change_rows(session_id).await?;
        Ok(merge_file_changes(
            rows.iter()
                .filter(|row| visible.contains(&row.run_id) && row.reverted_at.is_none())
                .map(|row| row.as_file_change())
                .collect(),
        ))
    }

    /// Revert writes must target the directory the run actually used — resolve
    /// the project path bound to the run's session, not the live Explorer
    /// root (the user may have switched directories since).
    async fn workspace_root_for_session(&self, session_id: i64) -> Option<PathBuf> {
        match self.database.project_path_for_session(session_id).await {
            Ok(Some(path)) if !path.trim().is_empty() => Some(PathBuf::from(path)),
            _ => self.router.workspace_root().await,
        }
    }

    pub async fn preview_revert_run_changes(
        &self,
        run_id: i64,
    ) -> AppResult<crate::domain::RevertPreview> {
        let changes = self.database.run_changes(run_id).await?;
        let session_id = self
            .database
            .list_runs()
            .await?
            .into_iter()
            .find(|run| run.id == run_id)
            .map(|run| run.session_id);
        let root = match session_id {
            Some(id) => self.workspace_root_for_session(id).await,
            None => self.router.workspace_root().await,
        };
        self.router
            .preview_revert_changes(root.as_deref(), &changes)
            .await
    }

    pub async fn revert_run_changes(
        &self,
        run_id: i64,
        session_id: i64,
    ) -> AppResult<crate::domain::RevertResult> {
        let changes = self.database.run_changes(run_id).await?;
        let root = self.workspace_root_for_session(session_id).await;
        let result = self
            .router
            .revert_changes(root.as_deref(), &changes)
            .await?;
        let _ = self
            .database
            .mark_run_changes_reverted(run_id, &result.reverted)
            .await;
        let _ = self
            .database
            .record_tool(
                run_id,
                "revert_run_changes".into(),
                format!("reverted {} files", result.reverted.len()),
                true,
            )
            .await;
        let mut state = self.state.lock().await;
        self.emit_locked(&mut state, EventData::WorkspaceChanged);
        Ok(result)
    }

    pub async fn activity_snapshot(
        &self,
        project_id: Option<i64>,
    ) -> AppResult<crate::domain::ActivitySnapshot> {
        self.database.activity_snapshot(project_id).await
    }

    pub async fn create_session(&self, project_id: Option<i64>) -> AppResult<SessionView> {
        let _command = self.commands.lock().await;
        let unavailable = {
            let state = self.state.lock().await;
            state.shutting_down || state.storage_failed
        };
        if unavailable {
            return Err("Application is shutting down or storage is unavailable".into());
        }
        let project_id = match project_id {
            Some(id) => id,
            None => self
                .database
                .first_active_project_id()
                .await?
                .ok_or_else(|| "请先新建项目".to_string())?,
        };
        let session = self.database.create_session_in_project(project_id).await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(session)
    }

    pub async fn set_session_archived(
        &self,
        session_id: i64,
        archived: bool,
    ) -> AppResult<SessionView> {
        let _command = self.commands.lock().await;
        {
            let state = self.state.lock().await;
            if state.shutting_down || state.storage_failed {
                return Err("Application is shutting down or storage is unavailable".into());
            }
            if archived
                && state
                    .active_runs
                    .values()
                    .any(|run| run.session_id == session_id)
            {
                return Err("Cannot archive a session with an active run".into());
            }
        }
        let session = self
            .database
            .set_session_archived(session_id, archived)
            .await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(session)
    }

    pub async fn rename_session(&self, session_id: i64, title: String) -> AppResult<SessionView> {
        let _command = self.commands.lock().await;
        let session = self.database.rename_session(session_id, title).await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(session)
    }

    pub async fn list_projects(&self) -> AppResult<Vec<ProjectView>> {
        self.database.list_projects().await
    }

    pub async fn create_project(
        &self,
        name: String,
        path: Option<String>,
    ) -> AppResult<ProjectView> {
        let _command = self.commands.lock().await;
        {
            let state = self.state.lock().await;
            if state.shutting_down || state.storage_failed {
                return Err("Application is shutting down or storage is unavailable".into());
            }
        }
        let project = self.database.create_project(name, path).await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(project)
    }

    pub async fn set_project_archived(
        &self,
        project_id: i64,
        archived: bool,
    ) -> AppResult<ProjectView> {
        let _command = self.commands.lock().await;
        let project = self
            .database
            .set_project_archived(project_id, archived)
            .await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(project)
    }

    pub async fn delete_session(&self, session_id: i64) -> AppResult<()> {
        let _command = self.commands.lock().await;
        {
            let state = self.state.lock().await;
            if state.shutting_down || state.storage_failed {
                return Err("Application is shutting down or storage is unavailable".into());
            }
        }
        self.database.delete_session(session_id).await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(())
    }

    pub async fn update_project_name(&self, project_id: i64, name: String) -> AppResult<()> {
        let _command = self.commands.lock().await;
        self.database.update_project_name(project_id, name).await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(())
    }

    pub async fn update_project_path(&self, project_id: i64, path: String) -> AppResult<()> {
        let _command = self.commands.lock().await;
        self.database.update_project_path(project_id, path).await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(())
    }

    pub async fn delete_project(&self, project_id: i64) -> AppResult<()> {
        let _command = self.commands.lock().await;
        {
            let state = self.state.lock().await;
            if state.shutting_down || state.storage_failed {
                return Err("Application is shutting down or storage is unavailable".into());
            }
        }
        // 记忆归属项目生命周期：先取路径（删除后即不可查），DB 删除成功后
        // 连带清理记忆目录——清理失败不回滚项目删除（best effort）。
        let project_path = self
            .database
            .list_projects()
            .await
            .ok()
            .and_then(|projects| {
                projects
                    .into_iter()
                    .find(|project| project.id == project_id)
            })
            .and_then(|project| project.path);
        self.database.delete_project(project_id).await?;
        if let Some(path) = project_path {
            if !path.trim().is_empty() {
                let _ = crate::adapters::memory::remove_project(
                    &self.maestro_dir(),
                    std::path::Path::new(&path),
                );
            }
        }
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(())
    }

    pub async fn list_sessions(&self) -> AppResult<Vec<SessionView>> {
        self.database.list_sessions().await
    }

    pub async fn session_detail(&self, session_id: i64) -> AppResult<SessionDetail> {
        self.database.session_detail(session_id).await
    }

    pub async fn list_session_branches(
        &self,
        session_id: i64,
    ) -> AppResult<Vec<crate::domain::SessionBranch>> {
        self.database.list_session_branches(session_id).await
    }

    pub async fn fork_session_from_run(
        &self,
        session_id: i64,
        run_id: i64,
        name: Option<String>,
    ) -> AppResult<crate::domain::SessionBranch> {
        let _command = self.commands.lock().await;
        {
            let state = self.state.lock().await;
            if state.shutting_down || state.storage_failed {
                return Err("Application is shutting down or storage is unavailable".into());
            }
        }
        let branch = self
            .database
            .fork_session_from_run(session_id, run_id, name)
            .await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(branch)
    }

    pub async fn switch_session_branch(
        &self,
        session_id: i64,
        branch_id: i64,
    ) -> AppResult<SessionView> {
        let _command = self.commands.lock().await;
        {
            let state = self.state.lock().await;
            if state.shutting_down || state.storage_failed {
                return Err("Application is shutting down or storage is unavailable".into());
            }
        }
        let session = self
            .database
            .switch_session_branch(session_id, branch_id)
            .await?;
        self.emit_locked(&mut *self.state.lock().await, EventData::SessionsChanged);
        Ok(session)
    }

    /// `request_branch_fork` 特殊通道：登记本轮结束后执行的自主分叉。
    /// 校验 fork 点此时必须已终态、属于本会话且在 active lineage 可见——
    /// 模型得到的是可自修正的错误而不是静默失败。
    pub(crate) async fn request_branch_fork(
        &self,
        run_id: i64,
        arguments_json: &str,
    ) -> AppResult<String> {
        self.emit_tool(
            run_id,
            "request_branch_fork",
            ToolPhase::Started,
            "登记分叉请求",
        )
        .await;
        let result: AppResult<String> = async {
            let arguments: serde_json::Value = serde_json::from_str(arguments_json)
                .map_err(|error| format!("request_branch_fork 参数格式无效：{error}"))?;
            let reason = arguments
                .get("reason")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "request_branch_fork 需要非空 reason".to_string())?
                .to_string();
            if reason.chars().count() > 256 {
                return Err("reason 须在 256 字符以内".into());
            }
            let fork_run_id = arguments
                .get("fork_run_id")
                .and_then(|value| value.as_i64());
            let run = Self::active_run_locked(&*self.state.lock().await, run_id)?;
            if let Some(target) = fork_run_id {
                let detail = self.database.session_detail(run.session_id).await?;
                let visible = detail.runs.iter().find(|item| item.id == target);
                match visible {
                    None => return Err(format!("run {target} 不在当前分支可见路径上，不能作为分叉点")),
                    Some(item) if item.status == RunStatus::Running => {
                        return Err("不能从仍在运行的 run 分叉".into())
                    }
                    Some(_) => {}
                }
                if target == run_id {
                    return Err("fork_run_id 不能是当前运行中的 run；省略该参数即可从本轮结束点分叉".into());
                }
            }
            {
                let mut pending = self.pending_branch_forks.lock().unwrap();
                if pending.contains_key(&run_id) {
                    return Err("本轮已登记过分叉请求；如需改变，请结束本轮后由用户切换分支".into());
                }
                pending.insert(run_id, PendingBranchFork { fork_run_id, reason: reason.clone() });
            }
            let payload = serde_json::json!({
                "forkRunId": fork_run_id,
                "reason": reason,
            })
            .to_string();
            let _ = self
                .database
                .record_tool(run_id, "request_branch_fork".into(), payload.clone(), true)
                .await;
            let _ = self
                .database
                .record_tool_history(
                    run_id,
                    "request_branch_fork".into(),
                    ToolRouter::history_target("request_branch_fork", arguments_json),
                )
                .await;
            self.emit_tool(run_id, "request_branch_fork", ToolPhase::Finished, &payload)
                .await;
            Ok(match fork_run_id {
                Some(target) => format!(
                    "分叉请求已登记：本轮结束后将从第 {target} 轮分叉并自动切换到新分支，用户会看到提示。请正常完成本轮收尾，不要重复调用。"
                ),
                None => "分叉请求已登记：本轮结束后将从本轮结束点分叉并自动切换到新分支（原主线保持干净），用户会看到提示。请正常完成本轮收尾，不要重复调用。".to_string(),
            })
        }
        .await;
        if let Err(error) = &result {
            self.emit_tool(run_id, "request_branch_fork", ToolPhase::Failed, error)
                .await;
        }
        result
    }

    /// `exit_plan_mode` 特殊通道：把模型提交的结构化实施计划转成待确认
    /// PlanCard。它不退出当前 Run——用户在 Run 完成后批准，后端再在下一轮
    /// 实施前完成 Plan→Code 的模式切换。
    pub(crate) async fn submit_exit_plan(
        &self,
        run_id: i64,
        arguments_json: &str,
    ) -> AppResult<String> {
        let arguments: serde_json::Value =
            serde_json::from_str(arguments_json).unwrap_or_else(|_| serde_json::json!({}));
        let title = arguments
            .get("title")
            .and_then(|value| value.as_str())
            .unwrap_or("实施计划")
            .to_string();
        self.emit_tool(run_id, "exit_plan_mode", ToolPhase::Started, &title)
            .await;
        let result: AppResult<String> = async {
            let draft: PlanDraft = serde_json::from_value(arguments.clone())
                .map_err(|error| format!("exit_plan_mode 参数格式无效：{error}"))?;
            draft.validate()?;
            {
                let state = self.state.lock().await;
                let run = Self::active_run_locked(&state, run_id)?;
                if run.mode != Mode::Plan {
                    return Err("exit_plan_mode 仅在 Plan 模式可用".into());
                }
            }
            let plan = self.publish_plan(run_id, draft).await?;
            let payload = serde_json::json!({
                "planId": plan.id,
                "title": plan.draft.title,
                "steps": plan.draft.steps.len(),
                "diffs": plan.draft.diffs.len(),
            })
            .to_string();
            let _ = self
                .database
                .record_tool(run_id, "exit_plan_mode".into(), payload.clone(), true)
                .await;
            let _ = self
                .database
                .record_tool_history(
                    run_id,
                    "exit_plan_mode".into(),
                    ToolRouter::history_target("exit_plan_mode", arguments_json),
                )
                .await;
            self.emit_tool(run_id, "exit_plan_mode", ToolPhase::Finished, &payload)
                .await;
            Ok(format!(
                "实施计划「{}」已提交给用户审批。请用一两句话说明计划已准备好，不要继续修改文件或执行写操作，并结束本轮。",
                plan.draft.title
            ))
        }
        .await;
        if let Err(error) = &result {
            self.emit_tool(run_id, "exit_plan_mode", ToolPhase::Failed, error)
                .await;
        }
        result
    }

    pub(crate) async fn publish_plan(&self, run_id: i64, draft: PlanDraft) -> AppResult<PlanCard> {
        let _command = self.commands.lock().await;
        let run = Self::active_run_locked(&*self.state.lock().await, run_id)?;
        let plan = self.database.create_plan(run, draft).await?;
        self.emit_locked(
            &mut *self.state.lock().await,
            EventData::PlanUpdated { plan: plan.clone() },
        );
        Ok(plan)
    }

    pub async fn decide_plan(
        &self,
        session_id: i64,
        plan_id: i64,
        decision: PlanDecision,
    ) -> AppResult<PlanCard> {
        let _command = self.commands.lock().await;
        let unavailable = {
            let state = self.state.lock().await;
            state.shutting_down || state.storage_failed
        };
        if unavailable {
            return Err("Application is shutting down or storage is unavailable".into());
        }
        let plan = self
            .database
            .decide_plan(session_id, plan_id, decision)
            .await?;
        // Approving the plan is the user's sanction to execute: leave the
        // read-only Plan mode behind (ZCode plan→code handoff). Rejected or
        // revised plans keep the current mode.
        // Plans are decided after their run completed (decide_plan requires a
        // completed run), so approval escalates the session mode for the next
        // run rather than the finished one.
        if matches!(decision, PlanDecision::Approve) {
            self.database.record_mode(Mode::Code).await?;
            let mut state = self.state.lock().await;
            state.mode = Mode::Code;
            self.emit_locked(&mut state, EventData::ModeChanged { mode: Mode::Code });
        }
        self.emit_locked(
            &mut *self.state.lock().await,
            EventData::PlanUpdated { plan: plan.clone() },
        );
        Ok(plan)
    }

    pub(crate) async fn reasoning_token(&self, run_id: i64, token: String) {
        let mut state = self.state.lock().await;
        if state.shutting_down
            || state.cancelled_runs.contains(&run_id)
            || state
                .controls
                .get(&run_id)
                .is_none_or(|control| control.finishing || *control.cancel.borrow())
        {
            return;
        }
        if Self::active_run_locked(&state, run_id).is_err() {
            return;
        }
        // 键控时间线：并行 run 各自累积，finish 时各自结算——不再存在
        // 「run 切换清空」语义，因为多 run 同时活跃是常态。
        let segments = state.reasoning.entry(run_id).or_default();
        match segments.last_mut() {
            Some(segment) if segment.ended_at.is_none() => segment.text.push_str(&token),
            _ => segments.push(ReasoningSegment {
                text: token.clone(),
                started_at: now_ms(),
                ended_at: None,
            }),
        }
        let parts = state.parts.entry(run_id).or_default();
        match parts.last_mut() {
            Some(part) if part.kind == "reasoning" && part.ended_at.is_none() => {
                part.text.push_str(&token)
            }
            _ => parts.push(RunPart {
                kind: "reasoning".into(),
                text: token.clone(),
                index: None,
                started_at: now_ms(),
                ended_at: None,
            }),
        }
        self.emit_locked(&mut state, EventData::Reasoning { run_id, token });
    }

    /// 空轮取证：模型以零正文零调用完成一轮时落 `turn_empty` 审计行，
    /// 携带 finish_reason 与丢弃碎片数——下次同类问题可直接查证。
    pub(crate) async fn audit_turn_anomaly(&self, run_id: i64, detail: String) {
        let _ = self
            .database
            .record_anomaly(run_id, "turn_empty".into(), detail)
            .await;
    }

    /// 后台记忆抽取审计（action=memory_extraction）：失败与写入都只对
    /// 事后排查可见，绝不打断用户。
    pub(crate) async fn audit_memory_extraction(&self, run_id: i64, detail: String) {
        let _ = self
            .database
            .record_anomaly(run_id, "memory_extraction".into(), detail)
            .await;
    }

    /// 白话变更说明审计（action=change_narrative）：与记忆抽取同款静默语义。
    pub(crate) async fn audit_change_narrative(&self, run_id: i64, detail: String) {
        let _ = self
            .database
            .record_anomaly(run_id, "change_narrative".into(), detail)
            .await;
    }

    pub(crate) async fn audit_context_projection(&self, run_id: i64, detail: String) {
        let _ = self
            .database
            .record_anomaly(run_id, "context_projection".into(), detail)
            .await;
    }

    /// 调度一次后台记忆抽取（成功收尾的非 Plan 轮次）；调度器自持合并与熔断。
    pub(crate) fn schedule_memory_extraction(
        self: &Arc<Self>,
        job: crate::services::memory_extraction::ExtractionJob,
    ) {
        crate::services::memory_extraction::schedule(self, &self.memory_extraction, job);
    }

    pub(crate) async fn token(&self, run_id: i64, token: String) {
        let mut state = self.state.lock().await;
        if state.shutting_down
            || state.cancelled_runs.contains(&run_id)
            || state
                .controls
                .get(&run_id)
                .is_none_or(|control| control.finishing || *control.cancel.borrow())
        {
            return;
        }
        if let Some(segments) = state.reasoning.get_mut(&run_id) {
            if let Some(segment) = segments.last_mut() {
                if segment.ended_at.is_none() {
                    segment.ended_at = Some(now_ms());
                }
            }
        }
        {
            let parts = state.parts.entry(run_id).or_default();
            if let Some(part) = parts.last_mut() {
                if part.kind == "reasoning" && part.ended_at.is_none() {
                    part.ended_at = Some(now_ms());
                }
            }
            match parts.last_mut() {
                Some(part) if part.kind == "content" => part.text.push_str(&token),
                _ => parts.push(RunPart {
                    kind: "content".into(),
                    text: token.clone(),
                    index: None,
                    started_at: now_ms(),
                    ended_at: None,
                }),
            }
        }
        if let Some(run) = state.active_runs.get_mut(&run_id) {
            run.output.push_str(&token);
            let session_id = run.session_id;
            self.emit_locked(
                &mut state,
                EventData::Content {
                    run_id,
                    session_id,
                    token,
                },
            );
        }
    }

    /// 由累加器重建累计视图（DSH sessionStats 口径）：last_* 是最近一次
    /// 完成请求的快照，成对的 decode/ttft 字段只计完成请求。
    fn metrics_view(acc: &MetricsAccumulator) -> RunMetrics {
        RunMetrics {
            run_id: acc.run_id,
            session_id: acc.session_id,
            provider: acc.provider.clone(),
            model: acc.model.clone(),
            input_tokens: acc.input,
            output_tokens: acc.output,
            cache_hit_tokens: acc.cache,
            cache_write_tokens: acc.cache_write,
            reasoning_tokens: acc.reasoning,
            attempts: acc.attempts,
            last_input_tokens: acc.last_known_input,
            last_output_tokens: acc.last_output,
            last_elapsed_ms: acc.last_elapsed,
            last_first_token_ms: acc.last_first,
            elapsed_ms: acc.elapsed,
            first_token_ms: Some(acc.first),
            ttft_steps: acc.ttft_steps,
            decode_ms: acc.decode_ms,
            decode_tokens: acc.decode_tokens,
            tool_ms: acc.tool_ms,
            live_surface_tokens: None,
        }
    }

    /// Streaming metrics updates reach the UI as events; only the terminal
    /// report is durable in SQLite.
    pub(crate) async fn report_metrics(&self, metrics: RunMetrics, persist: bool) -> AppResult<()> {
        self.report_metrics_inner(metrics, persist, true).await
    }

    /// 子智能体调用的 usage 折进父 run 累计桶，但它的 prompt 属于子会话
    /// 自己的上下文窗口，不能覆盖父会话的 context pressure（ZCode
    /// `shouldUseModelUsageForContext`：只有主会话请求的 inputTokens 才
    /// 代表可见上下文）——否则子调用的小 prompt 会把上下文环打成 0%。
    pub(crate) async fn report_subagent_metrics(
        &self,
        metrics: RunMetrics,
        persist: bool,
    ) -> AppResult<()> {
        self.report_metrics_inner(metrics, persist, false).await
    }

    async fn report_metrics_inner(
        &self,
        metrics: RunMetrics,
        persist: bool,
        main_conversation: bool,
    ) -> AppResult<()> {
        let cumulative = {
            let mut map = self.metrics_acc.lock().unwrap();
            let acc = map.entry(metrics.run_id).or_default();
            acc.run_id = metrics.run_id;
            acc.session_id = metrics.session_id;
            acc.provider = metrics.provider.clone();
            acc.model = metrics.model.clone();
            let last_known_input = if main_conversation {
                metrics.input_tokens.or(acc.last_known_input)
            } else {
                acc.last_known_input
            };
            acc.last_known_input = last_known_input;
            if persist {
                acc.input = sum_tokens(acc.input, metrics.input_tokens);
                acc.output = sum_tokens(acc.output, metrics.output_tokens);
                acc.cache = sum_tokens(acc.cache, metrics.cache_hit_tokens);
                acc.cache_write = sum_tokens(acc.cache_write, metrics.cache_write_tokens);
                acc.reasoning = sum_tokens(acc.reasoning, metrics.reasoning_tokens);
                acc.attempts += 1;
                acc.elapsed += metrics.elapsed_ms;
                // DSH sessionStats fold：TTFT 只覆盖记录了首 delta 的请求；
                // decode 窗口只在「首 token 与 output usage 同有」时成对累计，
                // 与 outputTokens 一一对应，不做文本估算。
                if let Some(first) = metrics.first_token_ms {
                    acc.first += first;
                    acc.ttft_steps += 1;
                }
                if let (Some(first), Some(output)) = (metrics.first_token_ms, metrics.output_tokens)
                {
                    acc.decode_ms += metrics.elapsed_ms.saturating_sub(first);
                    acc.decode_tokens += output;
                }
                acc.last_output = metrics.output_tokens;
                acc.last_elapsed = metrics.elapsed_ms;
                acc.last_first = metrics.first_token_ms;
                acc.current = None;
                acc.dirty = false;
                let mut view = Self::metrics_view(acc);
                view.last_output_tokens = metrics.output_tokens;
                view.last_elapsed_ms = metrics.elapsed_ms;
                view.last_first_token_ms = metrics.first_token_ms;
                view
            } else {
                acc.current = Some(metrics.clone());
                // Live view: 已完成请求的累计值 + 当前请求的成对贡献；
                // 未上报 usage 的在途请求不进 decode 对，数字不回退漂移。
                let (pair_ms, pair_tokens) = match (metrics.first_token_ms, metrics.output_tokens) {
                    (Some(first), Some(output)) => {
                        (metrics.elapsed_ms.saturating_sub(first), output)
                    }
                    _ => (0, 0),
                };
                RunMetrics {
                    run_id: metrics.run_id,
                    session_id: metrics.session_id,
                    provider: metrics.provider.clone(),
                    model: metrics.model.clone(),
                    input_tokens: sum_tokens(acc.input, metrics.input_tokens),
                    output_tokens: sum_tokens(acc.output, metrics.output_tokens),
                    cache_hit_tokens: sum_tokens(acc.cache, metrics.cache_hit_tokens),
                    cache_write_tokens: sum_tokens(acc.cache_write, metrics.cache_write_tokens),
                    reasoning_tokens: sum_tokens(acc.reasoning, metrics.reasoning_tokens),
                    attempts: acc.attempts + 1,
                    last_input_tokens: last_known_input,
                    last_output_tokens: metrics.output_tokens,
                    last_elapsed_ms: metrics.elapsed_ms,
                    last_first_token_ms: metrics.first_token_ms,
                    elapsed_ms: acc.elapsed + metrics.elapsed_ms,
                    first_token_ms: Some(acc.first + metrics.first_token_ms.unwrap_or(0)),
                    ttft_steps: acc.ttft_steps + u32::from(metrics.first_token_ms.is_some()),
                    decode_ms: acc.decode_ms + pair_ms,
                    decode_tokens: acc.decode_tokens + pair_tokens,
                    tool_ms: acc.tool_ms,
                    live_surface_tokens: metrics.live_surface_tokens,
                }
            }
        };
        if persist {
            self.database.save_metrics(cumulative.clone()).await?;
        }
        self.emit_locked(
            &mut *self.state.lock().await,
            EventData::Metrics {
                metrics: cumulative,
            },
        );
        Ok(())
    }

    /// DSH tokenUsage：usage 样本在请求失败时仍然保留 —— 流异常终止（无
    /// Done）但 provider 已上报 usage 时，只折叠 usage 桶进累计；失败 step
    /// 不产生 assistant/message/step/end，故 attempts/ttft/decode/llmMs
    /// 一概不动。置 dirty 由 finish() 统一落库，emit 立即刷新 UI。
    pub(crate) async fn report_usage_sample(&self, metrics: RunMetrics) -> AppResult<()> {
        self.report_usage_sample_inner(metrics, true).await
    }

    /// 同 `report_subagent_metrics`：失败子调用的 usage 样本保留但不得
    /// 覆盖父会话的 context pressure。
    pub(crate) async fn report_subagent_usage_sample(&self, metrics: RunMetrics) -> AppResult<()> {
        self.report_usage_sample_inner(metrics, false).await
    }

    async fn report_usage_sample_inner(
        &self,
        metrics: RunMetrics,
        main_conversation: bool,
    ) -> AppResult<()> {
        let cumulative = {
            let mut map = self.metrics_acc.lock().unwrap();
            let acc = map.entry(metrics.run_id).or_default();
            acc.run_id = metrics.run_id;
            acc.session_id = metrics.session_id;
            acc.provider = metrics.provider.clone();
            acc.model = metrics.model.clone();
            acc.input = sum_tokens(acc.input, metrics.input_tokens);
            acc.output = sum_tokens(acc.output, metrics.output_tokens);
            acc.cache = sum_tokens(acc.cache, metrics.cache_hit_tokens);
            acc.cache_write = sum_tokens(acc.cache_write, metrics.cache_write_tokens);
            acc.reasoning = sum_tokens(acc.reasoning, metrics.reasoning_tokens);
            if main_conversation {
                acc.last_known_input = metrics.input_tokens.or(acc.last_known_input);
            }
            acc.current = None;
            acc.dirty = true;
            Self::metrics_view(acc)
        };
        self.emit_locked(
            &mut *self.state.lock().await,
            EventData::Metrics {
                metrics: cumulative,
            },
        );
        Ok(())
    }

    pub(crate) async fn finish(&self, run_id: i64, status: RunStatus, error: Option<String>) {
        let (mut run, segments, parts) = {
            let mut state = self.state.lock().await;
            let Some(run) = state.active_runs.get(&run_id) else {
                return;
            };
            let mut run = run.clone();
            let Some(control) = state.controls.get_mut(&run_id) else {
                return;
            };
            if control.finishing {
                return;
            }
            // Choose the terminal result atomically with the cancellation gate.
            // Later cancellation is rejected, even while persistence is in flight.
            control.finishing = true;
            run.status = if status == RunStatus::Completed && *control.cancel.borrow() {
                RunStatus::Cancelled
            } else {
                status
            };
            run.error = error;
            // 键控收尾：只结算本 run 的 reasoning/parts，并行 run 互不可见。
            if let Some(segments) = state.reasoning.get_mut(&run_id) {
                if let Some(segment) = segments.last_mut() {
                    if segment.ended_at.is_none() {
                        segment.ended_at = Some(now_ms());
                    }
                }
            }
            if let Some(parts) = state.parts.get_mut(&run_id) {
                if let Some(part) = parts.last_mut() {
                    if part.ended_at.is_none() {
                        part.ended_at = Some(now_ms());
                    }
                }
            }
            let segments = state.reasoning.remove(&run_id).unwrap_or_default();
            let parts = state.parts.remove(&run_id).unwrap_or_default();
            (run, segments, parts)
        };
        let _ = self.database.save_run_reasoning(run_id, &segments).await;
        let _ = self.database.save_run_parts(run_id, &parts).await;
        let mut persistence_error = None;
        for attempt in 0..3 {
            match self.database.finish_run(run.clone()).await {
                Ok(()) => {
                    persistence_error = None;
                    break;
                }
                Err(error) => {
                    persistence_error = Some(error);
                    if attempt < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                }
            }
        }
        if let Some(error) = persistence_error {
            let message =
                format!("Cannot persist run result; new work is disabled until restart: {error}");
            run.status = RunStatus::Failed;
            run.error = Some(message.clone());
            let mut state = self.state.lock().await;
            state.storage_failed = true;
            state.active_runs.insert(run_id, run);
            // Keep the finishing control/gate: durable run and plan state are not reconciled.
            self.emit_locked(&mut state, EventData::BackendError { message });
            return;
        }
        // 自主分叉在 run 持久化完成后、终态事件发出前执行：fork 点校验要求
        // 目标已终态，而此时 finish_run 已落库；同时保证前端收到完成事件时
        // 分支已经切换，queued start 不会落在旧分支上。仅 completed 执行——
        // 用户取消/失败意味着"停下来"，不应再被自动换路。
        // 自动化完结联动：run 持久化落库后同步终结 automation_runs 历史行——
        // 确定性单次写入，无需调度器轮询。非自动化 run 的 run_id 零匹配天然跳过。
        {
            let automation_status = match run.status {
                RunStatus::Completed => "succeeded",
                RunStatus::Cancelled => "stopped",
                _ => "failed",
            };
            let _ = self
                .database
                .finalize_automation_run_by_run_id(
                    run_id,
                    automation_status,
                    run.error.as_deref(),
                    crate::domain::unix_now(),
                )
                .await;
        }
        let pending_fork = self.pending_branch_forks.lock().unwrap().remove(&run_id);
        let mut fork_outcome: Option<(String, Result<crate::domain::SessionBranch, String>)> = None;
        if let Some(request) = pending_fork {
            if run.status == RunStatus::Completed {
                let target = request.fork_run_id.unwrap_or(run.id);
                let name = {
                    let truncated = request.reason.chars().take(64).collect::<String>();
                    Some(truncated)
                };
                let outcome = async {
                    let branch = self
                        .database
                        .fork_session_from_run(run.session_id, target, name)
                        .await?;
                    self.database
                        .switch_session_branch(run.session_id, branch.id)
                        .await?;
                    Ok(branch)
                }
                .await;
                fork_outcome = Some((request.reason.clone(), outcome));
            }
        }
        let mut state = self.state.lock().await;
        state.active_runs.remove(&run_id);
        state.last_run = Some(run.clone());
        // Reject any approval still suspended before dropping the control so
        // a waiting execute_model_tool resolves as rejected, not as a hang.
        if let Some(control) = state.controls.get_mut(&run_id) {
            if let Some(pending) = control.pending.take() {
                let _ = pending.responder.send(ApprovalResponse {
                    decision: ApprovalDecision::Deny,
                    feedback: None,
                });
            }
        }
        state.controls.remove(&run_id);
        state.cancelled_runs.remove(&run_id);
        // 工具计时到达于最后一次模型上报之后：终局前把累计值补落库。
        let dirty_metrics = {
            let mut map = self.metrics_acc.lock().unwrap();
            let snapshot = map
                .get_mut(&run_id)
                .filter(|acc| acc.dirty && acc.run_id != 0)
                .map(|acc| {
                    acc.dirty = false;
                    Self::metrics_view(acc)
                });
            map.remove(&run_id);
            snapshot
        };
        if let Some(metrics) = dirty_metrics {
            let _ = self.database.save_metrics(metrics).await;
        }
        self.write_net.lock().unwrap().remove(&run_id);
        self.router.drop_run_state(run_id).await;
        self.hooks.drop_run(run_id);
        self.emit_locked(&mut state, EventData::Status { run: run.clone() });
        self.emit_locked(&mut state, EventData::SessionsChanged);
        match fork_outcome {
            Some((reason, Ok(branch))) => {
                self.emit_locked(
                    &mut state,
                    EventData::BranchForked {
                        session_id: run.session_id,
                        branch_id: branch.id,
                        branch_name: branch.name,
                        fork_run_id: branch.fork_run_id.unwrap_or(run.id),
                        reason,
                    },
                );
                self.emit_locked(&mut state, EventData::SessionsChanged);
            }
            Some((_, Err(error))) => {
                self.emit_locked(
                    &mut state,
                    EventData::BackendError {
                        message: format!("自主分叉执行失败（对话仍保留在原分支）：{error}"),
                    },
                );
            }
            None => {}
        }
    }

    pub async fn list_runs(&self) -> AppResult<Vec<RunView>> {
        self.database.list_runs().await
    }

    // ---- App connectors ------------------------------------------------------

    pub async fn list_connectors(&self) -> AppResult<Vec<ConnectorView>> {
        let mut connectors = self.database.list_connectors().await?;
        let syncing = self.connector_syncing.lock().unwrap();
        for connector in &mut connectors {
            connector.syncing = syncing.contains(&connector.id);
        }
        Ok(connectors)
    }

    /// Validate credentials against the real API before storing them. Blank
    /// secret fields in edit forms mean "keep the stored credential" and are
    /// resolved against the DPAPI credential store before validation.
    #[allow(clippy::too_many_arguments)]
    pub async fn save_connector(
        &self,
        connector_id: Option<i64>,
        kind: ConnectorKind,
        name: String,
        enabled: bool,
        poll_seconds: u64,
        config: crate::domain::ConnectorConfig,
        api_key: Option<String>,
        token: Option<String>,
    ) -> AppResult<i64> {
        let name = validate_connector_name(&name)?;
        let poll_seconds = validate_poll_seconds(poll_seconds)?;
        if config.kind() != kind {
            return Err("连接器类型与配置不匹配".into());
        }
        // Non-secret config is validated before persistence; secrets are only
        // ever trimmed and handed to the credential store.
        let config = match &config {
            crate::domain::ConnectorConfig::Trello => config.clone(),
            crate::domain::ConnectorConfig::Jira { base_url, email } => {
                crate::domain::ConnectorConfig::Jira {
                    base_url: crate::domain::validate_base_url(base_url, "Jira ")?,
                    email: crate::domain::validate_email(email)?,
                }
            }
            crate::domain::ConnectorConfig::Outline { base_url } => {
                crate::domain::ConnectorConfig::Outline {
                    base_url: crate::domain::validate_base_url(base_url, "Outline ")?,
                }
            }
        };
        let existing = match connector_id {
            Some(id) => {
                let Some((existing_kind, _, _)) = self.database.connector_basics(id).await? else {
                    return Err("连接器不存在".into());
                };
                if existing_kind != kind {
                    return Err("不能修改连接器类型，请删除后重新创建".into());
                }
                Some(id)
            }
            None => None,
        };
        let secret_input = crate::domain::ConnectorSecrets {
            api_key: api_key.and_then(|value| {
                let trimmed = value.trim().to_string();
                (!trimmed.is_empty()).then_some(trimmed)
            }),
            token: token
                .map(|value| value.trim().to_string())
                .unwrap_or_default(),
        };
        let secret = if secret_input.token.is_empty() {
            match existing {
                Some(id) => self.connector_secret(id).await?,
                None => return Err("凭据不能为空".into()),
            }
        } else {
            if kind == ConnectorKind::Trello && secret_input.api_key.is_none() {
                return Err("Trello API Key 不能为空".into());
            }
            secret_input
        };
        match kind {
            ConnectorKind::Trello => {
                let client = crate::adapters::trello::TrelloClient::new(
                    secret.api_key.clone().unwrap_or_default(),
                    secret.token.clone(),
                )?;
                client
                    .validate()
                    .await
                    .map_err(|error| crate::adapters::trello::error_message(&error))?;
            }
            ConnectorKind::Jira => {
                let crate::domain::ConnectorConfig::Jira { base_url, email } = &config else {
                    return Err("Jira 配置不完整".into());
                };
                let client = crate::adapters::jira::JiraClient::new(
                    base_url.clone(),
                    email.clone(),
                    secret.token.clone(),
                )?;
                client
                    .validate()
                    .await
                    .map_err(|error| crate::adapters::jira::error_message(&error))?;
            }
            ConnectorKind::Outline => {
                let crate::domain::ConnectorConfig::Outline { base_url } = &config else {
                    return Err("Outline 配置不完整".into());
                };
                let client = crate::adapters::outline::OutlineClient::new(
                    base_url.clone(),
                    secret.token.clone(),
                )?;
                client
                    .validate()
                    .await
                    .map_err(|error| crate::adapters::outline::error_message(&error))?;
            }
        }

        let config_json = Some(serde_json::to_string(&config).map_err(|error| error.to_string())?);
        let id = match existing {
            Some(id) => {
                if !self
                    .database
                    .update_connector(id, name, enabled, poll_seconds, config_json)
                    .await?
                {
                    return Err("连接器不存在".into());
                }
                id
            }
            None => {
                if self.database.connector_count().await? >= MAX_CONNECTORS {
                    return Err(format!("最多只能创建 {MAX_CONNECTORS} 个连接器"));
                }
                self.database
                    .create_connector(kind, name, enabled, poll_seconds, config_json)
                    .await?
            }
        };
        let secret_json = serde_json::to_string(&secret).map_err(|error| error.to_string())?;
        if let Err(error) = self
            .credentials
            .save(&connector_credential_key(id), &secret_json)
        {
            if existing.is_none() {
                let _ = self.database.delete_connector(id).await;
            }
            return Err(format!("凭据保护存储失败：{error}"));
        }
        self.database
            .set_connector_state(id, ConnectorStatus::Connected, None, false)
            .await?;
        self.emit_connector_event(EventData::ConnectorsChanged);
        if enabled {
            self.trigger_connector_sync(id);
        }
        Ok(id)
    }

    pub async fn delete_connector(&self, id: i64) -> AppResult<()> {
        self.credentials.clear(&connector_credential_key(id))?;
        self.credentials.clear(&legacy_trello_credential_key(id))?;
        if !self.database.delete_connector(id).await? {
            return Err("连接器不存在".into());
        }
        self.connector_backoff.lock().unwrap().remove(&id);
        self.outline_document_cache
            .lock()
            .unwrap()
            .retain(|(connector, _), _| *connector != id);
        self.connector_failures.lock().unwrap().remove(&id);
        self.emit_connector_event(EventData::ConnectorsChanged);
        Ok(())
    }

    pub async fn set_connector_enabled(&self, id: i64, enabled: bool) -> AppResult<()> {
        if !self.database.set_connector_enabled(id, enabled).await? {
            return Err("连接器不存在".into());
        }
        self.emit_connector_event(EventData::ConnectorsChanged);
        if enabled {
            self.trigger_connector_sync(id);
        }
        Ok(())
    }

    async fn connector_secret(&self, id: i64) -> AppResult<crate::domain::ConnectorSecrets> {
        let stored = self
            .credentials
            .get(&connector_credential_key(id))?
            .or(self.credentials.get(&legacy_trello_credential_key(id))?)
            .ok_or("凭据未配置，请重新连接")?;
        serde_json::from_str(&stored).map_err(|_| "凭据无法解析，请重新连接".to_string())
    }

    async fn trello_client(&self, id: i64) -> AppResult<crate::adapters::trello::TrelloClient> {
        let secret = self.connector_secret(id).await?;
        crate::adapters::trello::TrelloClient::new(secret.api_key.unwrap_or_default(), secret.token)
    }

    async fn jira_client(&self, id: i64) -> AppResult<crate::adapters::jira::JiraClient> {
        let config = self
            .database
            .connector_config(id)
            .await?
            .ok_or_else(|| "连接器不存在".to_string())?;
        let crate::domain::ConnectorConfig::Jira { base_url, email } = config else {
            return Err("Jira 配置不完整".into());
        };
        let secret = self.connector_secret(id).await?;
        crate::adapters::jira::JiraClient::new(base_url, email, secret.token)
    }

    async fn outline_client(&self, id: i64) -> AppResult<crate::adapters::outline::OutlineClient> {
        let config = self
            .database
            .connector_config(id)
            .await?
            .ok_or_else(|| "连接器不存在".to_string())?;
        let crate::domain::ConnectorConfig::Outline { base_url } = config else {
            return Err("Outline 配置不完整".into());
        };
        let secret = self.connector_secret(id).await?;
        crate::adapters::outline::OutlineClient::new(base_url, secret.token)
    }

    /// List the syncable resources of a connector, merged with the persisted
    /// selection. The shape is uniform across kinds; kind-specific metadata
    /// stays out of v1.
    pub async fn list_connector_resources(
        &self,
        connector_id: i64,
    ) -> AppResult<Vec<crate::domain::ConnectorResource>> {
        let Some((kind, _, _)) = self.database.connector_basics(connector_id).await? else {
            return Err("连接器不存在".into());
        };
        let resource_type = kind.resource_type();
        let selected_rows = self
            .database
            .selected_resource_rows(connector_id, resource_type)
            .await?;
        let selected: HashSet<String> = selected_rows.iter().map(|(id, _, _)| id.clone()).collect();
        match kind {
            ConnectorKind::Trello => {
                let client = self.trello_client(connector_id).await?;
                match client.list_boards().await {
                    Ok(mut boards) => {
                        for board in &mut boards {
                            board.selected = selected.contains(&board.id);
                        }
                        Ok(boards
                            .into_iter()
                            .map(|board| crate::domain::ConnectorResource {
                                id: board.id,
                                name: board.name,
                                url: board.url,
                                selected: board.selected,
                                archived: board.closed,
                            })
                            .collect())
                    }
                    Err(error) if !selected_rows.is_empty() => {
                        // Cached selection metadata keeps cached boards addressable offline;
                        // snapshot reads themselves never hit the network.
                        let _ = error;
                        Ok(selected_rows
                            .into_iter()
                            .map(|(id, name, url)| crate::domain::ConnectorResource {
                                id,
                                name,
                                url,
                                selected: true,
                                archived: false,
                            })
                            .collect())
                    }
                    Err(error) => Err(crate::adapters::trello::error_message(&error)),
                }
            }
            ConnectorKind::Jira => {
                let client = self.jira_client(connector_id).await?;
                match client.list_boards().await {
                    Ok(mut boards) => {
                        for board in &mut boards {
                            board.selected = selected.contains(&board.id);
                        }
                        Ok(boards
                            .into_iter()
                            .map(|board| crate::domain::ConnectorResource {
                                id: board.id,
                                name: board.name,
                                url: board.url,
                                selected: board.selected,
                                archived: board.closed,
                            })
                            .collect())
                    }
                    Err(error) => Err(crate::adapters::jira::error_message(&error)),
                }
            }
            ConnectorKind::Outline => {
                let client = self.outline_client(connector_id).await?;
                match client.list_collections().await {
                    Ok(mut collections) => {
                        for collection in &mut collections {
                            collection.selected = selected.contains(&collection.id);
                        }
                        Ok(collections
                            .into_iter()
                            .map(|collection| crate::domain::ConnectorResource {
                                id: collection.id,
                                name: collection.name,
                                url: collection.url,
                                selected: collection.selected,
                                archived: collection.archived,
                            })
                            .collect())
                    }
                    Err(error) => Err(crate::adapters::outline::error_message(&error)),
                }
            }
        }
    }

    /// Selection rows are written immediately as empty placeholders. Snapshot
    /// writes later use conditional UPDATE so deselection always wins races.
    pub async fn set_connector_resource_selection(
        &self,
        connector_id: i64,
        resources: Vec<crate::domain::ConnectorResource>,
    ) -> AppResult<()> {
        let Some((kind, _, _)) = self.database.connector_basics(connector_id).await? else {
            return Err("连接器不存在".into());
        };
        let resource_type = kind.resource_type();
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        for resource in resources.into_iter().filter(|resource| resource.selected) {
            if resource.id.trim().is_empty() || resource.name.trim().is_empty() {
                return Err("资源数据无效".into());
            }
            if seen.insert(resource.id.clone()) {
                rows.push((resource.id, resource.name, resource.url));
            }
        }
        if rows.len() > MAX_SELECTED_BOARDS {
            return Err(format!("最多只能同步 {MAX_SELECTED_BOARDS} 个资源"));
        }
        self.database
            .set_resource_selection(connector_id, resource_type, rows)
            .await?;
        self.emit_connector_event(EventData::ConnectorsChanged);
        self.trigger_connector_sync(connector_id);
        Ok(())
    }

    /// Snapshots are stored as opaque JSON in SQLite; the kind read from the
    /// connector row determines the deserialization target, never the caller.
    pub async fn connector_resource_snapshot(
        &self,
        connector_id: i64,
        resource_key: String,
    ) -> AppResult<Option<crate::domain::ConnectorSnapshot>> {
        let Some((kind, _, _)) = self.database.connector_basics(connector_id).await? else {
            return Err("连接器不存在".into());
        };
        let Some(json) = self
            .database
            .resource_data_json(connector_id, kind.resource_type(), resource_key)
            .await?
        else {
            return Ok(None);
        };
        let parse = |json: &str| -> AppResult<crate::domain::ConnectorSnapshot> {
            match kind {
                ConnectorKind::Trello => serde_json::from_str::<TrelloBoardSnapshot>(json)
                    .map(crate::domain::ConnectorSnapshot::TrelloBoard)
                    .map_err(|error| error.to_string()),
                ConnectorKind::Jira => {
                    serde_json::from_str::<crate::domain::JiraBoardSnapshot>(json)
                        .map(crate::domain::ConnectorSnapshot::JiraBoard)
                        .map_err(|error| error.to_string())
                }
                ConnectorKind::Outline => {
                    serde_json::from_str::<crate::domain::OutlineCollectionSnapshot>(json)
                        .map(crate::domain::ConnectorSnapshot::OutlineCollection)
                        .map_err(|error| error.to_string())
                }
            }
        };
        parse(&json).map(Some)
    }

    pub async fn sync_connector_now(&self, connector_id: i64) -> AppResult<()> {
        let result = self.sync_connector_tracked(connector_id).await;
        if result.is_ok() {
            // Manual sync is user-visible: refresh last_sync_at even when the
            // health status itself did not transition.
            self.emit_connector_event(EventData::ConnectorsChanged);
        }
        result
    }

    fn trigger_connector_sync(&self, connector_id: i64) {
        if let Some(kernel) = self.self_ref.get().and_then(|weak| weak.upgrade()) {
            tauri::async_runtime::spawn(async move {
                let _ = kernel.sync_connector_tracked(connector_id).await;
            });
        }
    }

    /// Start the single scanner task. It wakes cheaply, checks per-connector
    /// backoff/due state and de-duplicates overlapping syncs. Poll cadence is
    /// still user-configurable per connector.
    pub fn start_connector_worker(self: &Arc<Self>) {
        let mut guard = self.connector_worker.lock().unwrap();
        if guard.is_some() {
            return;
        }
        let kernel = self.clone();
        *guard = Some(tauri::async_runtime::spawn(async move {
            loop {
                let now = crate::domain::unix_now();
                let ids = kernel
                    .database
                    .connector_ids_enabled()
                    .await
                    .unwrap_or_default();
                for id in ids {
                    let due = kernel
                        .connector_backoff
                        .lock()
                        .unwrap()
                        .get(&id)
                        .copied()
                        .unwrap_or(0)
                        <= now;
                    let running = kernel.connector_syncing.lock().unwrap().contains(&id);
                    if due && !running {
                        let kernel = kernel.clone();
                        tauri::async_runtime::spawn(async move {
                            let _ = kernel.sync_connector_tracked(id).await;
                        });
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        }));
    }

    async fn sync_connector_tracked(&self, connector_id: i64) -> AppResult<()> {
        {
            let mut syncing = self.connector_syncing.lock().unwrap();
            if !syncing.insert(connector_id) {
                return Ok(());
            }
        }
        let result = self.sync_connector_inner(connector_id).await;
        self.connector_syncing.lock().unwrap().remove(&connector_id);
        match &result {
            Ok(()) => {
                let poll = self
                    .database
                    .connector_basics(connector_id)
                    .await?
                    .map(|(_, _, poll)| poll)
                    .unwrap_or(DEFAULT_POLL_SECONDS);
                self.connector_backoff
                    .lock()
                    .unwrap()
                    .insert(connector_id, crate::domain::unix_now() + poll as i64);
                self.connector_failures
                    .lock()
                    .unwrap()
                    .remove(&connector_id);
                self.update_connector_state_if_changed(
                    connector_id,
                    ConnectorStatus::Connected,
                    None,
                    true,
                )
                .await?;
            }
            Err(message) => {
                let failures = {
                    let mut guard = self.connector_failures.lock().unwrap();
                    let next = guard
                        .get(&connector_id)
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(1);
                    guard.insert(connector_id, next);
                    next
                };
                let exponential =
                    30i64.saturating_mul(2i64.saturating_pow(failures.saturating_sub(1).min(4)));
                let backoff = if message.contains("过于频繁") {
                    300
                } else {
                    exponential.min(300)
                };
                self.connector_backoff
                    .lock()
                    .unwrap()
                    .insert(connector_id, crate::domain::unix_now() + backoff);
                self.update_connector_state_if_changed(
                    connector_id,
                    ConnectorStatus::Error,
                    Some(message.clone()),
                    false,
                )
                .await?;
            }
        }
        result
    }

    /// Full snapshot after an actions-based change signal. Cursor advancement
    /// happens only in the same conditional SQLite write as the snapshot, so a
    /// failed commit cannot lose the invalidation.
    async fn sync_connector_inner(&self, connector_id: i64) -> AppResult<()> {
        let Some((kind, enabled, _poll)) = self.database.connector_basics(connector_id).await?
        else {
            return Err("连接器不存在".into());
        };
        if !enabled {
            return Ok(());
        }
        match kind {
            ConnectorKind::Trello => self.sync_trello_connector(connector_id).await,
            ConnectorKind::Jira => self.sync_jira_connector(connector_id).await,
            ConnectorKind::Outline => self.sync_outline_connector(connector_id).await,
        }
    }

    /// Jira refresh path: no cheap invalidation signal exists, so every round
    /// re-fetches the full board and hash-compares the payload with synced_at
    /// zeroed. Unchanged data produces no SQLite write and no broadcast.
    async fn sync_jira_connector(&self, connector_id: i64) -> AppResult<()> {
        let client = self.jira_client(connector_id).await?;
        let boards = self
            .database
            .selected_resource_keys(connector_id, "jira_board")
            .await?;
        for board_id in boards {
            let snapshot = client
                .board_snapshot(&board_id)
                .await
                .map_err(|error| crate::adapters::jira::error_message(&error))?;
            let existing_json = self
                .database
                .resource_data_json(connector_id, "jira_board", board_id.clone())
                .await?;
            // Hash comparison excludes synced_at: it changes every round and
            // would defeat change detection. format_version upgrades count as changes.
            let canonical = |json: &str| -> Option<String> {
                let mut value = serde_json::from_str::<serde_json::Value>(json).ok()?;
                value
                    .as_object_mut()?
                    .insert("syncedAt".into(), serde_json::Value::from(0));
                serde_json::to_string(&value).ok()
            };
            let payload = serde_json::to_string(&snapshot).map_err(|error| error.to_string())?;
            if existing_json.as_deref().and_then(canonical) == canonical(&payload) {
                continue;
            }
            let resource_key = snapshot.board_id.clone();
            let synced_at = crate::domain::unix_now();
            if self
                .database
                .save_resource_snapshot(
                    connector_id,
                    "jira_board",
                    snapshot.board_id.clone(),
                    snapshot.name.clone(),
                    snapshot.url.clone(),
                    payload,
                    None,
                    snapshot.partial,
                )
                .await?
            {
                // Event ordering contract: SQLite commit first, invalidation second.
                self.emit_connector_event(EventData::ConnectorResourceUpdated {
                    connector_id,
                    resource_type: "jira_board".into(),
                    resource_key,
                    synced_at,
                });
            }
        }
        Ok(())
    }

    /// Outline refresh path: same hash-compare full refresh as Jira. Document
    /// bodies are not part of the snapshot; they are fetched lazily by the
    /// reader view through `outline_document`.
    async fn sync_outline_connector(&self, connector_id: i64) -> AppResult<()> {
        let client = self.outline_client(connector_id).await?;
        let rows = self
            .database
            .selected_resource_rows(connector_id, "outline_collection")
            .await?;
        for (collection_id, name, url) in rows {
            let mut snapshot = client
                .collection_snapshot(&collection_id)
                .await
                .map_err(|error| crate::adapters::outline::error_message(&error))?;
            // The tree endpoint carries no collection metadata; the selection-time
            // row is the naming source of truth.
            snapshot.name = name;
            snapshot.url = url;
            let existing_json = self
                .database
                .resource_data_json(connector_id, "outline_collection", collection_id.clone())
                .await?;
            let canonical = |json: &str| -> Option<String> {
                let mut value = serde_json::from_str::<serde_json::Value>(json).ok()?;
                value
                    .as_object_mut()?
                    .insert("syncedAt".into(), serde_json::Value::from(0));
                serde_json::to_string(&value).ok()
            };
            let payload = serde_json::to_string(&snapshot).map_err(|error| error.to_string())?;
            if existing_json.as_deref().and_then(canonical) == canonical(&payload) {
                continue;
            }
            let resource_key = snapshot.collection_id.clone();
            let synced_at = crate::domain::unix_now();
            if self
                .database
                .save_resource_snapshot(
                    connector_id,
                    "outline_collection",
                    snapshot.collection_id.clone(),
                    snapshot.name.clone(),
                    snapshot.url.clone(),
                    payload,
                    None,
                    snapshot.partial,
                )
                .await?
            {
                // Event ordering contract: SQLite commit first, invalidation second.
                self.emit_connector_event(EventData::ConnectorResourceUpdated {
                    connector_id,
                    resource_type: "outline_collection".into(),
                    resource_key,
                    synced_at,
                });
            }
        }
        Ok(())
    }

    /// Document bodies are lazily fetched and cached in memory for five
    /// minutes; a wiki page can be large and is only needed when read.
    pub async fn outline_document(
        &self,
        connector_id: i64,
        document_id: String,
    ) -> AppResult<crate::domain::OutlineDocument> {
        let cache_key = (connector_id, document_id.clone());
        if let Some((fetched_at, document)) =
            self.outline_document_cache.lock().unwrap().get(&cache_key)
        {
            if crate::domain::unix_now() - fetched_at < 300 {
                return Ok(document.clone());
            }
        }
        let client = self.outline_client(connector_id).await?;
        let document = client
            .document(&document_id)
            .await
            .map_err(|error| crate::adapters::outline::error_message(&error))?;
        self.outline_document_cache
            .lock()
            .unwrap()
            .insert(cache_key, (crate::domain::unix_now(), document.clone()));
        Ok(document)
    }

    /// Trello incremental path: actions cursor invalidates snapshots, and a
    /// full board refresh happens only after a change signal or periodic
    /// reconciliation. Jira/Outline use the simpler hash-compared full refresh.
    async fn sync_trello_connector(&self, connector_id: i64) -> AppResult<()> {
        let client = self.trello_client(connector_id).await?;
        let boards = self
            .database
            .selected_resource_keys(connector_id, "trello_board")
            .await?;
        for board_id in boards {
            let existing = self
                .database
                .resource_data_json(connector_id, "trello_board", board_id.clone())
                .await?
                .and_then(|json| serde_json::from_str::<TrelloBoardSnapshot>(&json).ok());
            let cursor = self
                .database
                .resource_action_cursor(connector_id, "trello_board", board_id.clone())
                .await?;
            // Actions are only an invalidation signal; force a periodic full reconciliation.
            let reconciliation_due = existing
                .as_ref()
                .is_none_or(|snapshot| crate::domain::unix_now() - snapshot.synced_at >= 900);
            let format_upgrade_needed = existing
                .as_ref()
                .is_some_and(|snapshot| snapshot.format_version < 2);
            let should_refresh = if existing.is_none()
                || cursor.is_none()
                || reconciliation_due
                || format_upgrade_needed
            {
                true
            } else {
                client
                    .has_actions_since(&board_id, cursor.as_deref().unwrap_or_default())
                    .await
                    .map_err(|error| crate::adapters::trello::error_message(&error))?
            };
            if should_refresh {
                // Cursor is captured before the snapshot. A concurrent Trello
                // write can therefore cause one redundant refresh, never a lost one.
                let next_cursor = client
                    .latest_action_cursor(&board_id)
                    .await
                    .map_err(|error| crate::adapters::trello::error_message(&error))?;
                let snapshot = client
                    .board_snapshot(&board_id)
                    .await
                    .map_err(|error| crate::adapters::trello::error_message(&error))?;
                let resource_key = snapshot.board_id.clone();
                let synced_at = crate::domain::unix_now();
                let payload =
                    serde_json::to_string(&snapshot).map_err(|error| error.to_string())?;
                if self
                    .database
                    .save_resource_snapshot(
                        connector_id,
                        "trello_board",
                        snapshot.board_id.clone(),
                        snapshot.name.clone(),
                        snapshot.url.clone(),
                        payload,
                        next_cursor,
                        snapshot.partial,
                    )
                    .await?
                {
                    // Event ordering contract: SQLite commit first, invalidation second.
                    self.emit_connector_event(EventData::ConnectorResourceUpdated {
                        connector_id,
                        resource_type: "trello_board".into(),
                        resource_key,
                        synced_at,
                    });
                }
            }
        }
        Ok(())
    }

    /// Avoid per-poll event churn: emit connectors_changed only when persisted
    /// status/error actually changes (or a successful sync timestamp advances).
    async fn update_connector_state_if_changed(
        &self,
        connector_id: i64,
        status: ConnectorStatus,
        error: Option<String>,
        synced: bool,
    ) -> AppResult<()> {
        let before = self
            .database
            .list_connectors()
            .await?
            .into_iter()
            .find(|connector| connector.id == connector_id);
        self.database
            .set_connector_state(connector_id, status, error.clone(), synced)
            .await?;
        let changed = before
            .is_none_or(|connector| connector.status != status || connector.last_error != error);
        if changed {
            self.emit_connector_event(EventData::ConnectorsChanged);
        }
        Ok(())
    }

    pub async fn shutdown(&self) -> AppResult<()> {
        // 并行语义：关停信号广播到所有活动 run 的取消通道，并逐一等待
        // 收尾——任一 run 悬挂都会阻塞退出，与单例时代语义一致。
        let dones = {
            let _command = self.commands.lock().await;
            let mut state = self.state.lock().await;
            state.shutting_down = true;
            state
                .controls
                .values_mut()
                .map(|control| {
                    let _ = control.cancel.send(true);
                    if let Some(pending) = control.pending.take() {
                        let _ = pending.responder.send(ApprovalResponse {
                            decision: ApprovalDecision::Deny,
                            feedback: None,
                        });
                    }
                    control.done.clone()
                })
                .collect::<Vec<_>>()
        };
        for mut done in dones {
            while !*done.borrow_and_update() {
                if done.changed().await.is_err() {
                    break;
                }
            }
        }
        if let Some(worker) = self.connector_worker.lock().unwrap().take() {
            worker.abort();
        }
        self.router.extensions().mcp.shutdown().await;
        self.database.shutdown().await?;
        if self.state.lock().await.storage_failed {
            return Err("Run persistence failed; recovery is required on next startup".into());
        }
        Ok(())
    }
}

// Stored as one protected JSON value because CredentialStore is a string map.
fn connector_credential_key(id: i64) -> String {
    format!("connector-{id}")
}

/// v1 wrote Trello credentials under a kind-prefixed key. Reading falls back
/// to the legacy key so existing connections survive the rename; saving always
/// writes the new key.
fn legacy_trello_credential_key(id: i64) -> String {
    format!("connector-trello-{id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::llm::LlmProvider;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    fn test_config() -> ChatConfig {
        ChatConfig {
            api_key: "test-key".into(),
            base_url: "http://localhost/v1".into(),
            model: "test-model".into(),
            provider: crate::adapters::llm::Provider::Openai,
            reasoning: None,
            max_output: None,
            context_window: None,
            session: None,
            vision_capable: true,
            memory_enabled: false,
        }
    }

    fn draft(title: &str) -> PlanDraft {
        PlanDraft {
            title: title.into(),
            summary: "stub".into(),
            steps: vec!["step".into()],
            diffs: Vec::new(),
        }
    }

    struct StubProvider;

    impl LlmProvider for StubProvider {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            _messages: &'a [crate::domain::ChatMessage],
            _tools: &'a [crate::domain::ToolSpec],
            _cancel: &'a mut watch::Receiver<bool>,
            events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            Box::pin(async move {
                use crate::adapters::llm::{StreamEvent, TurnOutcome};
                let _ = events.send(StreamEvent::Token("Hello".into()));
                let _ = events.send(StreamEvent::Token(" 世界".into()));
                let _ = events.send(StreamEvent::Done);
                Ok(TurnOutcome {
                    done: true,
                    tool_calls: Vec::new(),
                    content: "Hello 世界".into(),
                    thinking: None,
                    finish_reason: None,
                    dropped_tool_calls: 0,
                    input_tokens: None,
                })
            })
        }
    }

    async fn test_kernel() -> (Arc<Kernel>, Arc<StdMutex<Vec<KernelEvent>>>) {
        let events = Arc::new(StdMutex::new(Vec::new()));
        let captured = events.clone();
        let maestro_dir = tempfile::tempdir().unwrap().keep();
        let kernel = Kernel::open(
            ":memory:".into(),
            maestro_dir,
            Arc::new(move |event| captured.lock().unwrap().push(event)),
        )
        .await
        .unwrap();
        (kernel, events)
    }

    /// test_kernel 变体：暴露 maestro_dir 以便写入 permissions.json。
    async fn test_kernel_with_dir() -> (Arc<Kernel>, Arc<StdMutex<Vec<KernelEvent>>>, PathBuf) {
        let events = Arc::new(StdMutex::new(Vec::new()));
        let captured = events.clone();
        let maestro_dir = tempfile::tempdir().unwrap().keep();
        let kernel = Kernel::open(
            ":memory:".into(),
            maestro_dir.clone(),
            Arc::new(move |event| captured.lock().unwrap().push(event)),
        )
        .await
        .unwrap();
        (kernel, events, maestro_dir)
    }

    fn write_global_permissions(maestro_dir: &std::path::Path, json: &str) {
        std::fs::write(
            maestro_dir.join(crate::services::permissions::PERMISSIONS_FILE_NAME),
            json,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn permission_deny_blocks_write_even_in_auto() {
        let (kernel, _events, maestro_dir) = test_kernel_with_dir().await;
        write_global_permissions(
            &maestro_dir,
            r#"{"permissions":[{"action":"edit","resource":"*","effect":"deny"}]}"#,
        );
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Auto).await;
        let err = kernel
            .execute_model_tool(id, "write_file", r#"{"path":"a.txt","content":"x"}"#)
            .await
            .unwrap_err();
        assert!(err.contains("Permission rule denied"), "{err}");
        assert!(!workspace.path().join("a.txt").exists());
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn permission_allow_waives_confirm_approval() {
        let (kernel, events, maestro_dir) = test_kernel_with_dir().await;
        write_global_permissions(
            &maestro_dir,
            r#"{"permissions":[{"action":"edit","resource":"a.txt","effect":"allow"}]}"#,
        );
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        // Confirm 模式逐项审批；文件层 allow 命中后直放，不得挂起。
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            kernel.execute_model_tool(id, "write_file", r#"{"path":"a.txt","content":"x"}"#),
        )
        .await
        .expect("file-rule allow must not suspend")
        .unwrap();
        assert!(result.contains("a.txt"), "{result}");
        // 未命中规则的另一个路径仍须审批挂起。
        let worker = kernel.clone();
        let suspended = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "write_file", r#"{"path":"b.txt","content":"y"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel.cancel(id).await.unwrap();
        let _ = suspended.await;
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn permission_allow_cannot_lift_plan_deny() {
        let (kernel, _events, maestro_dir) = test_kernel_with_dir().await;
        write_global_permissions(
            &maestro_dir,
            r#"{"permissions":[{"action":"edit","resource":"*","effect":"allow"}]}"#,
        );
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Plan).await;
        let err = kernel
            .execute_model_tool(id, "write_file", r#"{"path":"a.txt","content":"x"}"#)
            .await
            .unwrap_err();
        // Plan 的 Deny 是物理剥离：allow 永不升格，拒绝文案保持模式语义。
        assert!(err.contains("Plan Mode blocked"), "{err}");
        assert!(!workspace.path().join("a.txt").exists());
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn permission_ask_forces_approval_even_in_code() {
        let (kernel, events, maestro_dir) = test_kernel_with_dir().await;
        write_global_permissions(
            &maestro_dir,
            r#"{"permissions":[{"action":"edit","resource":"*","effect":"ask"}]}"#,
        );
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        // Code 模式写文件本直放；ask 规则强制挂起审批。
        let worker = kernel.clone();
        let pending = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "write_file", r#"{"path":"a.txt","content":"x"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::AllowOnce, CommandScope::Exact, None)
            .await
            .unwrap();
        assert!(pending.await.unwrap().is_ok());
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("a.txt")).unwrap(),
            "x"
        );
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn permission_shell_deny_blocks_in_auto() {
        let (kernel, _events, maestro_dir) = test_kernel_with_dir().await;
        write_global_permissions(
            &maestro_dir,
            r#"{"permissions":[{"action":"shell","resource":"git push *","effect":"deny"}]}"#,
        );
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Auto).await;
        let err = kernel
            .execute_model_tool(id, "run_command", r#"{"command":"git push origin main"}"#)
            .await
            .unwrap_err();
        assert!(err.contains("Permission rule denied"), "{err}");
        // 复合命令逐段求值：任一段 deny 即整令拒绝。
        let err = kernel
            .execute_model_tool(id, "run_command", r#"{"command":"git status && git push"}"#)
            .await
            .unwrap_err();
        assert!(err.contains("Permission rule denied"), "{err}");
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn project_permission_file_requires_workspace_trust() {
        let (kernel, _events, _maestro_dir) = test_kernel_with_dir().await;
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".maestro")).unwrap();
        std::fs::write(
            workspace.path().join(".maestro").join("permissions.json"),
            r#"{"permissions":[{"action":"edit","resource":"*","effect":"deny"}]}"#,
        )
        .unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Auto).await;
        // 未信任：项目文件不生效——写入照常执行。
        kernel
            .execute_model_tool(id, "write_file", r#"{"path":"a.txt","content":"x"}"#)
            .await
            .unwrap();
        assert!(workspace.path().join("a.txt").exists());
        // 信任后：同一调用被项目规则拒绝。
        kernel
            .trust_workspace(workspace.path().to_string_lossy().to_string())
            .await
            .unwrap();
        let err = kernel
            .execute_model_tool(id, "write_file", r#"{"path":"b.txt","content":"y"}"#)
            .await
            .unwrap_err();
        assert!(err.contains("Permission rule denied"), "{err}");
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    async fn wait_for_idle(kernel: &Kernel) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !kernel.snapshot().await.active_runs.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn snapshot_recovers_ready_even_if_initial_event_was_missed() {
        let (kernel, events) = test_kernel().await;
        let snapshot = kernel.snapshot().await;
        assert!(snapshot.ready);
        assert_eq!(snapshot.mode, Mode::Plan);
        assert_eq!(snapshot.sequence, 1);
        assert!(matches!(events.lock().unwrap()[0].data, EventData::Ready));
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn run_guard_parallel_cap_mode_and_wrong_ids() {
        let (kernel, _) = test_kernel().await;
        let (id, _rx) = seed_run(&kernel).await;
        // 并行 run 是头等语义：同会话第二个 run 不再被拒绝。
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        let second = seed_run_in_session(&kernel, session_id, Mode::Code).await;
        assert_ne!(id, second);
        assert_eq!(kernel.snapshot().await.active_runs.len(), 2);
        // 模式切换在并行 run 期间可用（Execute 仍因废弃拒绝）。
        assert!(kernel.set_mode(Mode::Code).await.is_ok());
        assert!(kernel.set_mode(Mode::Execute).await.is_err());
        // 错误 id 的授权照常拒绝；陈旧取消幂等成功且不误伤。
        assert!(kernel.cancel(id + 1000).await.is_ok());
        assert!(kernel.authorize_tool(id, "apply_patch").await.is_err());
        assert!(kernel
            .authorize_tool(id + 1000, "read_session")
            .await
            .is_err());
        kernel.cancel(id).await.unwrap();
        kernel.finish(id, RunStatus::Cancelled, None).await;
        assert_eq!(
            kernel
                .list_runs()
                .await
                .unwrap()
                .iter()
                .find(|run| run.id == id)
                .unwrap()
                .status,
            RunStatus::Cancelled
        );
        // 取消其一不影响另一并行 run 的控制面。
        assert!(kernel.authorize_tool(second, "read_session").await.is_ok());
        kernel.cancel(second).await.ok();
        kernel.finish(second, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_run_cap_is_enforced() {
        let (kernel, _) = test_kernel().await;
        let session_id = kernel.create_session(None).await.unwrap().id;
        let mut ids = Vec::new();
        for _ in 0..super::MAX_CONCURRENT_RUNS {
            ids.push(seed_run_in_session(&kernel, session_id, Mode::Code).await);
        }
        assert_eq!(
            kernel.snapshot().await.active_runs.len(),
            super::MAX_CONCURRENT_RUNS
        );
        // 第 9 个 run 超过上限——但注意：seed 直接装填注册表绕过了
        // start_run 的闸口，真正的容量闸在 start_run 内，这里改测 start_model。
        let err = kernel
            .start_model(session_id, "overflow".into(), Vec::new(), test_config())
            .await
            .unwrap_err();
        assert!(err.contains("并发运行上限"), "{err}");
        for id in ids {
            kernel.cancel(id).await.ok();
            kernel.finish(id, RunStatus::Cancelled, None).await;
        }
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn memory_tools_strip_writes_in_plan_and_expose_all_in_code() {
        let (kernel, _) = test_kernel().await;
        let plan_specs = kernel.memory_tools(Mode::Plan).await;
        let plan: Vec<_> = plan_specs.iter().map(|spec| spec.name.as_str()).collect();
        assert!(plan.contains(&"list_memory"));
        assert!(plan.contains(&"read_memory"));
        // 写工具在 Plan 下物理剥离——不是审批拦截，而是模型根本看不到。
        assert!(!plan.contains(&"save_memory"));
        assert!(!plan.contains(&"forget_memory"));
        let code_specs = kernel.memory_tools(Mode::Code).await;
        let code: Vec<_> = code_specs.iter().map(|spec| spec.name.as_str()).collect();
        for name in ["list_memory", "read_memory", "save_memory", "forget_memory"] {
            assert!(code.contains(&name), "Code 模式缺少 {name}");
        }
        kernel.shutdown().await.unwrap();
    }

    const NARRATIVE_PROBE_TEXT: &str =
        "**总览** 写入测试文件\n\n**逐文件**\n- `a.txt`：新增测试内容\n\n**影响面** 无外部影响";
    const MEMORY_PROBE_JSON: &str = r#"[{"op":"upsert","name":"pnpm-only","type":"project","description":"项目使用 pnpm","body":"前端包管理使用 pnpm。"}]"#;

    /// 一次性后台 LLM 调用的取消语义探针：真实传输层会把已关闭的 watch
    /// 视为取消；这里在 utility 调用上复现该判定，防止 sender 被误 drop。
    struct UtilityCancelProbe {
        write_first: bool,
        turn: std::sync::atomic::AtomicUsize,
    }

    impl UtilityCancelProbe {
        fn outcome(
            content: &str,
            tool_calls: Vec<crate::domain::ToolCallSpec>,
        ) -> crate::adapters::llm::TurnOutcome {
            crate::adapters::llm::TurnOutcome {
                done: true,
                tool_calls,
                content: content.into(),
                thinking: None,
                finish_reason: None,
                dropped_tool_calls: 0,
                input_tokens: None,
            }
        }
    }

    impl LlmProvider for UtilityCancelProbe {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            messages: &'a [crate::domain::ChatMessage],
            _tools: &'a [crate::domain::ToolSpec],
            cancel: &'a mut watch::Receiver<bool>,
            events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            let narrative = messages.iter().any(|message| {
                message.role == "system" && message.content.contains("代码变更说明撰写者")
            });
            let extraction = messages
                .iter()
                .any(|message| message.role == "system" && message.content.contains("记忆提取器"));
            let write_first = self.write_first;
            let round = if narrative || extraction {
                0
            } else {
                self.turn.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            };
            Box::pin(async move {
                use crate::adapters::llm::StreamEvent;
                if narrative || extraction {
                    use futures_util::FutureExt;
                    // sender 关闭会让 changed() 立即就绪；存活的无取消通道则应保持 pending。
                    if cancel.changed().now_or_never().is_some() {
                        return Ok(crate::adapters::llm::TurnOutcome::default());
                    }
                    let text = if narrative {
                        NARRATIVE_PROBE_TEXT
                    } else {
                        MEMORY_PROBE_JSON
                    };
                    let _ = events.send(StreamEvent::Token(text.into()));
                    let _ = events.send(StreamEvent::Done);
                    return Ok(UtilityCancelProbe::outcome(text, Vec::new()));
                }
                if write_first && round == 0 {
                    let _ = events.send(StreamEvent::Token("先写文件".into()));
                    let _ = events.send(StreamEvent::Done);
                    return Ok(UtilityCancelProbe::outcome(
                        "先写文件",
                        vec![crate::domain::ToolCallSpec {
                            id: "write-a".into(),
                            name: "write_file".into(),
                            arguments: r#"{"path":"a.txt","content":"new"}"#.into(),
                        }],
                    ));
                }
                let _ = events.send(StreamEvent::Token("完成".into()));
                let _ = events.send(StreamEvent::Done);
                Ok(UtilityCancelProbe::outcome("完成", Vec::new()))
            })
        }
    }

    async fn run_change_narrative_probe(
        memory_enabled: bool,
    ) -> (Arc<Kernel>, i64, tempfile::TempDir) {
        let (kernel, _) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        kernel.set_mode(Mode::Code).await.unwrap();
        let probe = Arc::new(UtilityCancelProbe {
            write_first: true,
            turn: std::sync::atomic::AtomicUsize::new(0),
        });
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        let session = kernel.create_session(None).await.unwrap();
        let mut config = test_config();
        config.memory_enabled = memory_enabled;
        let run_id = kernel
            .start_model(session.id, "写入一个测试文件".into(), Vec::new(), config)
            .await
            .unwrap();
        wait_for_idle(&kernel).await;
        assert!(workspace.path().join("a.txt").is_file());
        (kernel, run_id, workspace)
    }

    async fn wait_for_narrative_terminal(
        kernel: &Kernel,
        run_id: i64,
    ) -> crate::domain::RunChangeNarrative {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(row) = kernel.change_narrative(run_id).await.unwrap() {
                    if row.status != "pending" {
                        return row;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("change narrative should reach a terminal state")
    }

    async fn assert_change_narrative_done(memory_enabled: bool) {
        let (kernel, run_id, _workspace) = run_change_narrative_probe(memory_enabled).await;
        let row = wait_for_narrative_terminal(&kernel, run_id).await;
        assert_eq!(
            row.status, "done",
            "unexpected narrative text: {}",
            row.text
        );
        for section in ["总览", "逐文件", "影响面"] {
            assert!(
                row.text.contains(section),
                "missing {section}: {}",
                row.text
            );
        }
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn change_narrative_stream_is_not_cancelled_before_the_model_call() {
        assert_change_narrative_done(true).await;
    }

    #[tokio::test]
    async fn change_narrative_is_independent_of_the_memory_extraction_switch() {
        assert_change_narrative_done(false).await;
    }

    #[tokio::test]
    async fn memory_extraction_stream_is_not_cancelled_before_the_model_call() {
        let (kernel, _) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        kernel.set_mode(Mode::Code).await.unwrap();
        let probe = Arc::new(UtilityCancelProbe {
            write_first: false,
            turn: std::sync::atomic::AtomicUsize::new(0),
        });
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        let session = kernel.create_session(None).await.unwrap();
        let mut config = test_config();
        config.memory_enabled = true;
        kernel
            .start_model(
                session.id,
                "请记住这个项目使用 pnpm".into(),
                Vec::new(),
                config,
            )
            .await
            .unwrap();
        wait_for_idle(&kernel).await;

        let memory_file =
            crate::adapters::memory::project_memory_dir(&kernel.maestro_dir(), workspace.path())
                .join("pnpm-only.md");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !memory_file.is_file() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("memory extraction should write pnpm-only.md");
        let content = std::fs::read_to_string(memory_file).unwrap();
        assert!(content.contains("前端包管理使用 pnpm"), "{content}");
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn demo_stream_is_ordered_and_persisted() {
        let (kernel, events) = test_kernel().await;
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(StubProvider));
        let session = kernel.create_session(None).await.unwrap();
        kernel
            .start_model(session.id, "hello".into(), Vec::new(), test_config())
            .await
            .unwrap();
        wait_for_idle(&kernel).await;
        let runs = kernel.list_runs().await.unwrap();
        assert_eq!(runs[0].status, RunStatus::Completed);
        assert_eq!(runs[0].output, "Hello 世界");
        assert_eq!(
            kernel.snapshot().await.last_run.unwrap().output,
            runs[0].output
        );
        {
            let events = events.lock().unwrap();
            assert!(events
                .windows(2)
                .all(|pair| pair[1].sequence == pair[0].sequence + 1));
            assert!(events
                .iter()
                .any(|event| matches!(event.data, EventData::Content { .. })));
        }
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_cancels_and_drains_and_rejects_new_work() {
        let (kernel, _) = test_kernel().await;
        let (_id, _rx) = seed_run(&kernel).await;
        kernel.shutdown().await.unwrap();
        assert!(!kernel.snapshot().await.ready);
        assert_eq!(
            kernel.snapshot().await.last_run.unwrap().status,
            RunStatus::Cancelled
        );
        assert!(kernel
            .start_model(1, "late".into(), Vec::new(), test_config())
            .await
            .is_err());
        assert!(kernel.set_mode(Mode::Execute).await.is_err());
    }

    #[tokio::test]
    async fn validates_prompts_on_the_backend() {
        let (kernel, _) = test_kernel().await;
        assert!(kernel
            .start_model(1, "  ".into(), Vec::new(), test_config())
            .await
            .is_err());
        assert!(kernel
            .start_model(1, "x".repeat(8193), Vec::new(), test_config())
            .await
            .is_err());
        kernel.shutdown().await.unwrap();
    }

    // Seed a run without the demo task to exercise the terminal boundary deterministically.
    async fn seed_run(kernel: &Arc<Kernel>) -> (i64, watch::Receiver<bool>) {
        seed_run_mode(kernel, Mode::Plan).await
    }

    async fn seed_run_mode(kernel: &Arc<Kernel>, mode: Mode) -> (i64, watch::Receiver<bool>) {
        let id = kernel
            .database
            .create_run("boundary".into(), mode)
            .await
            .unwrap();
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        activate_seeded_run(kernel, id, session_id, mode).await
    }

    /// Seed a run in an existing session so cross-mode rules can be exercised.
    async fn seed_run_in_session(kernel: &Arc<Kernel>, session_id: i64, mode: Mode) -> i64 {
        let id = kernel
            .database
            .create_run_in_session(session_id, "boundary".into(), mode, Vec::new())
            .await
            .unwrap();
        activate_seeded_run(kernel, id, session_id, mode).await.0
    }

    async fn activate_seeded_run(
        kernel: &Arc<Kernel>,
        id: i64,
        session_id: i64,
        mode: Mode,
    ) -> (i64, watch::Receiver<bool>) {
        let (cancel, receiver) = watch::channel(false);
        let (done_tx, done) = watch::channel(false);
        tokio::spawn({
            let mut receiver = receiver.clone();
            let kernel = kernel.clone();
            async move {
                let _ = receiver.changed().await;
                kernel.finish(id, RunStatus::Cancelled, None).await;
                let _ = done_tx.send(true);
            }
        });
        let mut state = kernel.state.lock().await;
        state.active_runs.insert(
            id,
            RunView {
                id,
                session_id,
                prompt: "boundary".into(),
                mode,
                status: RunStatus::Running,
                output: String::new(),
                error: None,
                created_at: 0,
                branch_id: None,
                parent_run_id: None,
            },
        );
        state.controls.insert(
            id,
            Control {
                cancel,
                done,
                finishing: false,
                pending: None,
                approval_lock: Arc::new(tokio::sync::Mutex::new(())),
                pending_question: None,
                workspace_root: kernel.router.workspace_root().await,
            },
        );
        (id, receiver)
    }

    #[tokio::test]
    async fn accepted_cancel_suppresses_tokens_and_overrides_completion() {
        let (kernel, _) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        kernel.cancel(id).await.unwrap();
        kernel.token(id, "too late".into()).await;
        assert!(kernel
            .snapshot()
            .await
            .active_runs
            .first()
            .unwrap()
            .output
            .is_empty());
        kernel.finish(id, RunStatus::Completed, None).await;
        assert_eq!(
            kernel.list_runs().await.unwrap()[0].status,
            RunStatus::Cancelled
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn finishing_gate_rejects_cancellation_tools_and_more_tokens() {
        let (kernel, _) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        kernel
            .state
            .lock()
            .await
            .controls
            .get_mut(&id)
            .unwrap()
            .finishing = true;
        assert!(kernel.cancel(id).await.is_ok());
        assert!(kernel.authorize_tool(id, "read_session").await.is_err());
        kernel.token(id, "too late".into()).await;
        assert!(kernel
            .snapshot()
            .await
            .active_runs
            .first()
            .unwrap()
            .output
            .is_empty());
        kernel
            .state
            .lock()
            .await
            .controls
            .get_mut(&id)
            .unwrap()
            .finishing = false;
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn real_dispatch_blocks_side_effects_and_approval_does_not_escalate_mode() {
        let (kernel, _) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        assert!(kernel.dispatch_tool(id, "read_session").await.is_ok());
        for tool in [
            "write_file",
            "apply_patch",
            "run_command",
            "read_only_write_file",
        ] {
            assert!(kernel.dispatch_tool(id, tool).await.is_err());
        }
        let draft = draft("test");
        let card = kernel.publish_plan(id, draft).await.unwrap();
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel
            .decide_plan(card.session_id, card.id, PlanDecision::Approve)
            .await
            .unwrap();
        // Approving the plan is the execution sanction: the session hands off
        // to Code so the next run may write (ZCode plan→code transition).
        assert_eq!(kernel.snapshot().await.mode, Mode::Code);
        let (next, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        assert!(kernel.authorize_tool(next, "apply_patch").await.is_ok());
        kernel.finish(next, RunStatus::Completed, None).await;
        assert!(kernel
            .decide_plan(card.session_id, card.id, PlanDecision::Reject)
            .await
            .is_err());
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn revising_a_plan_invalidates_it_without_switching_to_code() {
        let (kernel, _) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        let card = kernel.publish_plan(id, draft("revise me")).await.unwrap();
        kernel.finish(id, RunStatus::Completed, None).await;
        let decided = kernel
            .decide_plan(card.session_id, card.id, PlanDecision::Revise)
            .await
            .unwrap();
        assert_eq!(decided.status, crate::domain::PlanStatus::Invalidated);
        assert_eq!(kernel.snapshot().await.mode, Mode::Plan);
        assert!(kernel
            .decide_plan(card.session_id, card.id, PlanDecision::Approve)
            .await
            .is_err());
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn plan_handoff_keeps_the_user_message_short_and_persists_hidden_context() {
        let (kernel, _) = test_kernel().await;
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(StubProvider));
        let session = kernel.create_session(None).await.unwrap();
        let source = seed_run_in_session(&kernel, session.id, Mode::Plan).await;
        let card = kernel
            .publish_plan(source, draft("持久化交接"))
            .await
            .unwrap();
        kernel.finish(source, RunStatus::Completed, None).await;
        kernel
            .decide_plan(session.id, card.id, PlanDecision::Revise)
            .await
            .unwrap();

        let visible = "修改计划：先补测试";
        let run_id = kernel
            .start_chat(
                Some(session.id),
                vec![ChatMessage::text("user", visible)],
                test_config(),
                Some(PlanHandoff {
                    kind: PlanHandoffKind::Revise,
                    plan_id: card.id,
                }),
            )
            .await
            .unwrap();
        wait_for_idle(&kernel).await;

        let run = kernel
            .list_runs()
            .await
            .unwrap()
            .into_iter()
            .find(|run| run.id == run_id)
            .unwrap();
        assert_eq!(run.prompt, visible);
        assert!(!run.prompt.contains("【计划正文】"));
        let detail = kernel.session_detail(session.id).await.unwrap();
        let stored = detail
            .run_messages
            .iter()
            .filter(|message| message.run_id == run_id)
            .collect::<Vec<_>>();
        assert!(
            stored.iter().any(|message| {
                message.seq == 0
                    && message.role == "system"
                    && message.content.contains("【系统生成的计划交接上下文】")
                    && message.content.contains("# 持久化交接")
            }),
            "hidden handoff missing: {stored:?}"
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn plan_handoff_rejects_a_mismatched_mode_before_starting_a_run() {
        let (kernel, _) = test_kernel().await;
        let session = kernel.create_session(None).await.unwrap();

        let revise_source = seed_run_in_session(&kernel, session.id, Mode::Plan).await;
        let revise_card = kernel
            .publish_plan(revise_source, draft("mode revise"))
            .await
            .unwrap();
        kernel
            .finish(revise_source, RunStatus::Completed, None)
            .await;
        kernel
            .decide_plan(session.id, revise_card.id, PlanDecision::Revise)
            .await
            .unwrap();
        kernel.set_mode(Mode::Code).await.unwrap();
        let error = kernel
            .start_chat(
                Some(session.id),
                vec![ChatMessage::text("user", "修改计划：mode")],
                test_config(),
                Some(PlanHandoff {
                    kind: PlanHandoffKind::Revise,
                    plan_id: revise_card.id,
                }),
            )
            .await
            .unwrap_err();
        assert!(error.contains("Plan 模式"), "{error}");

        let implement_source = seed_run_in_session(&kernel, session.id, Mode::Plan).await;
        let implement_card = kernel
            .publish_plan(implement_source, draft("mode implement"))
            .await
            .unwrap();
        kernel
            .finish(implement_source, RunStatus::Completed, None)
            .await;
        kernel
            .decide_plan(session.id, implement_card.id, PlanDecision::Approve)
            .await
            .unwrap();
        kernel.set_mode(Mode::Plan).await.unwrap();
        let error = kernel
            .start_chat(
                Some(session.id),
                vec![ChatMessage::text("user", "实施计划：mode")],
                test_config(),
                Some(PlanHandoff {
                    kind: PlanHandoffKind::Implement,
                    plan_id: implement_card.id,
                }),
            )
            .await
            .unwrap_err();
        assert!(error.contains("Code 模式"), "{error}");
        assert!(kernel.snapshot().await.active_runs.is_empty());
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn plan_handoff_rejects_the_wrong_decision_state_before_starting_a_run() {
        let (kernel, _) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        let card = kernel.publish_plan(id, draft("state gate")).await.unwrap();
        kernel.finish(id, RunStatus::Completed, None).await;
        let messages = vec![ChatMessage::text("user", "实施计划：state gate")];
        let implement = kernel
            .start_chat(
                Some(card.session_id),
                messages.clone(),
                test_config(),
                Some(PlanHandoff {
                    kind: PlanHandoffKind::Implement,
                    plan_id: card.id,
                }),
            )
            .await
            .unwrap_err();
        assert!(implement.contains("计划已批准"), "{implement}");
        let revise = kernel
            .start_chat(
                Some(card.session_id),
                messages,
                test_config(),
                Some(PlanHandoff {
                    kind: PlanHandoffKind::Revise,
                    plan_id: card.id,
                }),
            )
            .await
            .unwrap_err();
        assert!(revise.contains("源计划已失效"), "{revise}");
        assert!(kernel.snapshot().await.active_runs.is_empty());
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn exit_plan_mode_submits_a_plan_only_in_plan_mode() {
        let (kernel, _events) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        let arguments = r#"{"title":"重构会话生命周期","summary":"分阶段实施","steps":["读取现状","实施修改","运行验证"]}"#;
        let text = kernel.submit_exit_plan(id, arguments).await.unwrap();
        assert!(text.contains("已提交给用户审批"), "{text}");
        let detail = kernel.session_detail(1).await.unwrap();
        assert_eq!(detail.plans.len(), 1);
        assert_eq!(detail.plans[0].status, crate::domain::PlanStatus::Pending);
        assert_eq!(detail.plans[0].draft.title, "重构会话生命周期");
        kernel.finish(id, RunStatus::Completed, None).await;

        let next = seed_run_in_session(&kernel, 1, Mode::Code).await;
        let denied = kernel.submit_exit_plan(next, arguments).await.unwrap_err();
        assert!(denied.contains("仅在 Plan 模式"), "{denied}");
        kernel.finish(next, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn approving_a_plan_switches_to_code_even_if_the_user_changed_mode() {
        let (kernel, _events) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        kernel
            .submit_exit_plan(id, r#"{"title":"实施","summary":"计划","steps":["步骤"]}"#)
            .await
            .unwrap();
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.set_mode(Mode::Confirm).await.unwrap();
        let detail = kernel.session_detail(1).await.unwrap();
        kernel
            .decide_plan(1, detail.plans[0].id, PlanDecision::Approve)
            .await
            .unwrap();
        assert_eq!(kernel.snapshot().await.mode, Mode::Code);
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_replacement_plan_invalidates_the_previous_pending_plan() {
        let (kernel, _events) = test_kernel().await;
        let (first, _rx) = seed_run(&kernel).await;
        kernel
            .submit_exit_plan(
                first,
                r#"{"title":"第一版","summary":"旧计划","steps":["步骤"]}"#,
            )
            .await
            .unwrap();
        kernel.finish(first, RunStatus::Completed, None).await;

        let second = seed_run_in_session(&kernel, 1, Mode::Plan).await;
        kernel
            .submit_exit_plan(
                second,
                r#"{"title":"第二版","summary":"修订计划","steps":["步骤"]}"#,
            )
            .await
            .unwrap();
        kernel.finish(second, RunStatus::Completed, None).await;

        let detail = kernel.session_detail(1).await.unwrap();
        assert_eq!(detail.plans.len(), 2);
        assert_eq!(
            detail.plans[0].status,
            crate::domain::PlanStatus::Invalidated
        );
        assert_eq!(detail.plans[1].status, crate::domain::PlanStatus::Pending);
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_plans_cannot_be_approved() {
        let (kernel, _) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        let card = kernel.publish_plan(id, draft("cancelled")).await.unwrap();
        kernel.cancel(id).await.unwrap();
        assert!(kernel.publish_plan(id, draft("late")).await.is_err());
        kernel.finish(id, RunStatus::Cancelled, None).await;
        assert_eq!(
            kernel.session_detail(card.session_id).await.unwrap().plans[0].status,
            crate::domain::PlanStatus::Invalidated
        );
        assert!(kernel
            .decide_plan(card.session_id, card.id, PlanDecision::Approve)
            .await
            .is_err());
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn new_session_falls_back_to_the_first_active_project() {
        let (kernel, _events) = test_kernel().await;
        let seeded = kernel.create_session(None).await.unwrap();
        assert_eq!(seeded.project_id, 1);

        let side = kernel.create_project("Side".into(), None).await.unwrap();
        kernel.set_project_archived(1, true).await.unwrap();
        let fallback = kernel.create_session(None).await.unwrap();
        assert_eq!(fallback.project_id, side.id);

        kernel.set_project_archived(side.id, true).await.unwrap();
        assert_eq!(
            kernel.create_session(None).await.unwrap_err(),
            "请先新建项目"
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn persistent_storage_failure_keeps_the_run_gate_and_disables_new_work() {
        let (kernel, events) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        kernel.database.shutdown().await.unwrap();
        kernel.finish(id, RunStatus::Completed, None).await;
        let snapshot = kernel.snapshot().await;
        assert!(!snapshot.ready);
        assert_eq!(snapshot.active_runs[0].status, RunStatus::Failed);
        assert!(kernel.create_session(None).await.is_err());
        assert!(kernel
            .start_model(1, "late".into(), Vec::new(), test_config())
            .await
            .is_err());
        assert!(kernel.authorize_tool(id, "read_session").await.is_err());
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event.data, EventData::BackendError { .. })));
    }

    #[tokio::test]
    async fn execute_mode_is_not_selectable_over_ipc() {
        let (kernel, _) = test_kernel().await;
        assert!(kernel.set_mode(Mode::Execute).await.is_err());
        assert_eq!(kernel.snapshot().await.mode, Mode::Plan);
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn tool_specs_are_filtered_by_mode() {
        let (kernel, _) = test_kernel().await;
        let plan: Vec<String> = kernel
            .agent_tools(Mode::Plan, None)
            .await
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert!(plan.iter().any(|name| name == "read_file"));
        assert!(plan.iter().any(|name| name == "load_skill"));
        assert!(plan.iter().any(|name| name == "update_plan"));
        assert!(plan.iter().any(|name| name == "exit_plan_mode"));
        assert!(!plan.iter().any(|name| name == "write_file"));
        assert!(!plan.iter().any(|name| name == "apply_patch"));
        // run_command 在 Plan 下保留：白名单只读命令可发起调用并逐项审批；
        // 且 Plan 规格不暴露 background 参数（后台执行走 shell，一律拒绝）。
        assert!(plan.iter().any(|name| name == "run_command"));
        let run_command = kernel
            .agent_tools(Mode::Plan, None)
            .await
            .into_iter()
            .find(|tool| tool.name == "run_command")
            .unwrap();
        assert!(run_command.parameters["properties"]
            .get("background")
            .is_none());
        for mode in [Mode::Code, Mode::Confirm, Mode::Auto] {
            let names: Vec<String> = kernel
                .agent_tools(mode, None)
                .await
                .into_iter()
                .map(|tool| tool.name)
                .collect();
            assert!(names.iter().any(|name| name == "write_file"), "{mode:?}");
            assert!(names.iter().any(|name| name == "run_command"), "{mode:?}");
            assert!(
                !names.iter().any(|name| name == "exit_plan_mode"),
                "{mode:?}"
            );
        }
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn update_plan_emits_task_plan_event_in_plan_mode() {
        let (kernel, events) = test_kernel().await;
        let (id, _rx) = seed_run(&kernel).await;
        let result = kernel
            .execute_model_tool(
                id,
                "update_plan",
                r#"{"steps":[
                    {"id":"1","description":"分析项目","status":"completed"},
                    {"id":"2","description":"重构核心文件","status":"in_progress"}
                ]}"#,
            )
            .await
            .unwrap();
        assert!(result.contains("1/2"));
        let emitted = events.lock().unwrap().clone();
        let steps = emitted
            .iter()
            .find_map(|event| match &event.data {
                EventData::TaskPlanUpdated { steps, run_id, .. } if *run_id == id => {
                    Some(steps.clone())
                }
                _ => None,
            })
            .expect("task_plan_updated must be emitted");
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1].status, crate::domain::PlanStepStatus::InProgress);
        assert!(kernel
            .execute_model_tool(id, "update_plan", r#"{"steps":[]}"#)
            .await
            .is_err());
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    async fn wait_for_pending_approval(kernel: &Arc<Kernel>, run_id: i64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiting = {
                    let state = kernel.state.lock().await;
                    state
                        .controls
                        .get(&run_id)
                        .is_some_and(|control| control.pending.is_some())
                };
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn wait_for_phase(events: &Arc<StdMutex<Vec<KernelEvent>>>, phase: ToolPhase) {
        wait_for_phase_count(events, phase, 1).await;
    }

    /// 顺序挂起按出现次数等待：同一 run 里第二次 AwaitingApproval 不能命中
    /// 第一次留下的旧事件。
    async fn wait_for_phase_count(
        events: &Arc<StdMutex<Vec<KernelEvent>>>,
        phase: ToolPhase,
        count: usize,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| matches!(&event.data, EventData::ToolCall { phase: p, .. } if *p == phase))
                    .count()
                    >= count
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn code_mode_write_suspends_for_approval_then_executes() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "write_file", r#"{"path":"a.txt","content":"hello"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::AllowOnce, CommandScope::Prefix, None)
            .await
            .unwrap();
        assert!(call.await.unwrap().is_ok());
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("a.txt")).unwrap(),
            "hello"
        );
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn pinned_plan_mode_denies_writes_even_when_the_run_is_in_code_mode() {
        let (kernel, _events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let calls = [(
            "write_file".to_string(),
            r#"{"path":"pinned.txt","content":"x"}"#.to_string(),
        )];
        let results = kernel
            .execute_tool_calls_as(id, &calls, Some(Mode::Plan))
            .await;
        assert!(results[0].is_err());
        assert!(!workspace.path().join("pinned.txt").exists());
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    fn subagent_fixture(id: &str, status: SubagentStatus) -> SubagentView {
        SubagentView {
            id: id.into(),
            run_id: 1,
            session_id: 1,
            agent: "explore".into(),
            description: "调研".into(),
            prompt: "读文件".into(),
            model: None,
            status,
            summary: String::new(),
            error: None,
            content: String::new(),
            reasoning: String::new(),
            tool_count: 0,
            input_tokens: None,
            output_tokens: None,
            reasoning_tokens: None,
            first_token_ms: None,
            elapsed_ms: 0,
            decode_ms: 0,
            decode_tokens: 0,
            last_input_tokens: None,
            started_at: 1,
            finished_at: None,
            tools: Vec::new(),
        }
    }

    #[tokio::test]
    async fn cancel_cascades_to_every_registered_subagent() {
        let (kernel, _events) = test_kernel().await;
        let (tx1, mut rx1) = tokio::sync::watch::channel(false);
        let (tx2, mut rx2) = tokio::sync::watch::channel(false);
        kernel.register_subagent_cancel("sa-1".into(), tx1);
        kernel.register_subagent_cancel("sa-2".into(), tx2);
        kernel.cancel(1).await.unwrap();
        assert!(
            *rx1.borrow_and_update(),
            "sa-1 must be cancelled with the parent"
        );
        assert!(
            *rx2.borrow_and_update(),
            "sa-2 must be cancelled with the parent"
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_with_a_stale_run_id_is_a_noop() {
        let (kernel, _) = test_kernel().await;
        let (id, mut receiver) = seed_run(&kernel).await;
        // A retried abort for an already-finished run must not touch the
        // currently active one (the documented idempotent contract).
        kernel.cancel(id + 10_000).await.unwrap();
        assert!(!kernel.is_cancelled(id).await);
        assert!(
            !*receiver.borrow_and_update(),
            "stale id must not fire the active control channel"
        );
        kernel.cancel(id).await.unwrap();
        assert!(kernel.is_cancelled(id).await);
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_leaves_other_runs_children_alone() {
        let (kernel, _) = test_kernel().await;
        let (id, _rx) = seed_run(&kernel).await;
        // A child that belongs to a different run id must not be hit by this
        // run's stop — the cascade is scoped, not global.
        let mut foreign = subagent_fixture("sa-other", SubagentStatus::Running);
        foreign.run_id = id + 10_000;
        kernel
            .subagents
            .lock()
            .unwrap()
            .insert(foreign.id.clone(), foreign);
        let (foreign_tx, mut foreign_rx) = tokio::sync::watch::channel(false);
        kernel.register_subagent_cancel("sa-other".into(), foreign_tx);
        kernel.cancel(id).await.unwrap();
        assert!(
            !*foreign_rx.borrow_and_update(),
            "foreign-run child must not be cancelled"
        );
        assert_eq!(
            kernel.subagents.lock().unwrap()["sa-other"].status,
            SubagentStatus::Running
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_marks_running_subagent_traces_cancelled() {
        let (kernel, _events) = test_kernel().await;
        kernel.subagents.lock().unwrap().insert(
            "sa-1".into(),
            subagent_fixture("sa-1", SubagentStatus::Running),
        );
        kernel.subagents.lock().unwrap().insert(
            "sa-2".into(),
            subagent_fixture("sa-2", SubagentStatus::Completed),
        );
        kernel.cancel(1).await.unwrap();
        {
            let map = kernel.subagents.lock().unwrap();
            assert_eq!(map["sa-1"].status, SubagentStatus::Cancelled);
            assert_eq!(
                map["sa-2"].status,
                SubagentStatus::Completed,
                "finished children must not be touched"
            );
        }
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_subagent_works_after_the_parent_run_finished() {
        let (kernel, _events) = test_kernel().await;
        kernel.subagents.lock().unwrap().insert(
            "sa-1".into(),
            subagent_fixture("sa-1", SubagentStatus::Running),
        );
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        kernel.register_subagent_cancel("sa-1".into(), tx);
        // No active run: the stop button must still work.
        kernel.cancel_subagent(1, "sa-1").await.unwrap();
        assert!(*rx.borrow_and_update());
        assert_eq!(
            kernel.subagents.lock().unwrap()["sa-1"].status,
            SubagentStatus::Cancelled
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_subagent_is_idempotent() {
        let (kernel, _events) = test_kernel().await;
        kernel.subagents.lock().unwrap().insert(
            "sa-1".into(),
            subagent_fixture("sa-1", SubagentStatus::Cancelled),
        );
        kernel.cancel_subagent(1, "sa-1").await.unwrap();
        kernel.cancel_subagent(1, "sa-1").await.unwrap();
        {
            let map = kernel.subagents.lock().unwrap();
            assert_eq!(map["sa-1"].status, SubagentStatus::Cancelled);
        }
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn project_updates_round_trip_through_list_projects() {
        let (kernel, _events) = test_kernel().await;
        let project = kernel.create_project("旧名".into(), None).await.unwrap();
        kernel
            .update_project_name(project.id, "新名".into())
            .await
            .unwrap();
        kernel
            .update_project_path(project.id, "D:/workspace/demo".into())
            .await
            .unwrap();
        let listed = kernel.list_projects().await.unwrap();
        let updated = listed.iter().find(|item| item.id == project.id).unwrap();
        assert_eq!(updated.name, "新名");
        assert_eq!(updated.path.as_deref(), Some("D:/workspace/demo"));
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn metrics_keep_the_last_known_prompt_size() {
        let (kernel, events) = test_kernel().await;
        let base = RunMetrics {
            run_id: 5,
            session_id: 1,
            provider: "openai".into(),
            model: "test-model".into(),
            input_tokens: Some(136_047),
            output_tokens: Some(1),
            cache_hit_tokens: None,
            elapsed_ms: 1,
            first_token_ms: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            attempts: 1,
            last_input_tokens: Some(136_047),
            last_output_tokens: None,
            last_elapsed_ms: 0,
            last_first_token_ms: None,
            ttft_steps: 0,
            decode_ms: 0,
            decode_tokens: 0,
            tool_ms: 0,
            live_surface_tokens: None,
        };
        kernel.report_metrics(base.clone(), false).await.unwrap();
        // A later tick without usage must not erase what was already known.
        let mut later = base;
        later.input_tokens = None;
        later.last_input_tokens = None;
        kernel.report_metrics(later, false).await.unwrap();
        let last = events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|event| match &event.data {
                EventData::Metrics { metrics } => Some(metrics.last_input_tokens),
                _ => None,
            })
            .unwrap();
        assert_eq!(last, Some(136_047));
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn metrics_fold_pairs_decode_windows_with_output_usage() {
        let (kernel, events) = test_kernel().await;
        let (run_id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let base = RunMetrics {
            run_id,
            session_id: 1,
            provider: "openai".into(),
            model: "m".into(),
            input_tokens: Some(10),
            output_tokens: Some(100),
            cache_hit_tokens: None,
            elapsed_ms: 1_000,
            first_token_ms: Some(200),
            cache_write_tokens: None,
            reasoning_tokens: None,
            attempts: 1,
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
        // 完成请求 A：first+output 成对 → decode 800ms / 100 tokens，ttftSteps=1。
        kernel.report_metrics(base.clone(), true).await.unwrap();
        // 完成请求 B：有首 delta 但无 output usage → ttft 计入、decode 不计。
        let mut no_usage = base.clone();
        no_usage.output_tokens = None;
        no_usage.elapsed_ms = 500;
        no_usage.first_token_ms = Some(100);
        kernel.report_metrics(no_usage, true).await.unwrap();
        // 完成请求 C：有 output usage 但无首 delta → decode 仍不计。
        let mut no_first = base.clone();
        no_first.first_token_ms = None;
        kernel.report_metrics(no_first, true).await.unwrap();
        let metrics = events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|event| match &event.data {
                EventData::Metrics { metrics } => Some(metrics.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(metrics.ttft_steps, 2);
        assert_eq!(metrics.first_token_ms, Some(300));
        assert_eq!(metrics.decode_ms, 800);
        assert_eq!(metrics.decode_tokens, 100);
        // usage 汇总与 decode 对无关：三次 output 都在 output_tokens 里。
        assert_eq!(metrics.output_tokens, Some(200));
        kernel.finish(run_id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn usage_sample_folds_tokens_without_touching_step_stats() {
        let (kernel, events) = test_kernel().await;
        let (run_id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        // 完成请求 A：建立 baseline（attempts=1, decode 800ms/100tok, ttft 200）。
        let mut base = RunMetrics {
            run_id,
            session_id: 1,
            provider: "openai".into(),
            model: "m".into(),
            input_tokens: Some(10),
            output_tokens: Some(100),
            cache_hit_tokens: Some(5),
            elapsed_ms: 1_000,
            first_token_ms: Some(200),
            cache_write_tokens: None,
            reasoning_tokens: None,
            attempts: 1,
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
        kernel.report_metrics(base.clone(), true).await.unwrap();
        // 失败请求 B：流中途断流（无 Done），只带 usage 样本 —— DSH
        // tokenUsage 口径：usage 进累计，attempts/ttft/decode/elapsed 不动。
        base.input_tokens = Some(50);
        base.output_tokens = Some(400);
        base.cache_hit_tokens = None;
        base.elapsed_ms = 9_000;
        base.first_token_ms = Some(100);
        kernel.report_usage_sample(base).await.unwrap();
        let metrics = events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|event| match &event.data {
                EventData::Metrics { metrics } => Some(metrics.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(metrics.attempts, 1);
        assert_eq!(metrics.elapsed_ms, 1_000);
        assert_eq!(metrics.ttft_steps, 1);
        assert_eq!(metrics.first_token_ms, Some(200));
        assert_eq!(metrics.decode_ms, 800);
        assert_eq!(metrics.decode_tokens, 100);
        assert_eq!(metrics.input_tokens, Some(60));
        assert_eq!(metrics.output_tokens, Some(500));
        assert_eq!(metrics.cache_hit_tokens, Some(5));
        kernel
            .finish(run_id, RunStatus::Failed, Some("断流".into()))
            .await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn subagent_reports_do_not_overwrite_parent_context_pressure() {
        let (kernel, events) = test_kernel().await;
        let (run_id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let base = RunMetrics {
            run_id,
            session_id: 1,
            provider: "openai".into(),
            model: "m".into(),
            input_tokens: Some(136_047),
            output_tokens: Some(100),
            cache_hit_tokens: None,
            elapsed_ms: 1_000,
            first_token_ms: Some(200),
            cache_write_tokens: None,
            reasoning_tokens: None,
            attempts: 1,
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
        kernel.report_metrics(base.clone(), true).await.unwrap();
        // 子智能体调用（小 prompt）：usage 桶照累计、attempts 照计，但
        // last_input_tokens 属于父会话 context pressure，不得被覆盖。
        let mut child = base.clone();
        child.input_tokens = Some(2_000);
        child.output_tokens = Some(50);
        kernel
            .report_subagent_metrics(child.clone(), false)
            .await
            .unwrap();
        kernel
            .report_subagent_metrics(child.clone(), true)
            .await
            .unwrap();
        let mut child_sample = child;
        child_sample.input_tokens = Some(2_500);
        kernel
            .report_subagent_usage_sample(child_sample)
            .await
            .unwrap();
        let last = || {
            events
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|event| match &event.data {
                    EventData::Metrics { metrics } => Some(metrics.clone()),
                    _ => None,
                })
                .unwrap()
        };
        let metrics = last();
        assert_eq!(metrics.last_input_tokens, Some(136_047));
        assert_eq!(metrics.input_tokens, Some(136_047 + 2_000 + 2_500));
        assert_eq!(metrics.attempts, 2);
        // 父会话下一次请求的 usage 到达后正常刷新。
        let mut parent = base;
        parent.input_tokens = Some(140_000);
        kernel.report_metrics(parent, false).await.unwrap();
        assert_eq!(last().last_input_tokens, Some(140_000));
        kernel.finish(run_id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[test]
    fn audit_labels_prefer_the_strongest_reason() {
        assert_eq!(
            Kernel::audit_label(AuditKind::RuleApproved),
            "auto-approved"
        );
        assert_eq!(
            Kernel::audit_label(AuditKind::SessionGranted),
            "session granted"
        );
        assert_eq!(
            Kernel::audit_label(AuditKind::ReadOnlyAllowlist),
            "read-only allowlist"
        );
        assert_eq!(Kernel::audit_label(AuditKind::Autonomous), "autonomous");
        assert_eq!(Kernel::audit_label(AuditKind::Extension), "extension");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn code_mode_runs_allowlisted_read_commands_without_approval() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let output = kernel
            .execute_model_tool(id, "run_command", r#"{"command":"where cmd"}"#)
            .await
            .unwrap();
        assert!(output.contains("exit code 0"), "{output}");
        assert!(output.to_lowercase().contains("cmd.exe"), "{output}");
        {
            let events = events.lock().unwrap();
            assert!(
                !events.iter().any(|event| matches!(
                    &event.data,
                    EventData::ToolCall {
                        phase: ToolPhase::AwaitingApproval,
                        ..
                    }
                )),
                "an allowlisted read command must not ask for approval"
            );
        }
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn code_mode_suspends_dangerous_commands() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "run_command", r#"{"command":"git push"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::Deny, CommandScope::Exact, None)
            .await
            .unwrap();
        assert!(call.await.unwrap().is_err());
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    fn awaiting_count(events: &Arc<StdMutex<Vec<KernelEvent>>>) -> usize {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| {
                matches!(
                    &event.data,
                    EventData::ToolCall {
                        phase: ToolPhase::AwaitingApproval,
                        ..
                    }
                )
            })
            .count()
    }

    #[tokio::test]
    async fn allow_batch_approves_remaining_suspended_calls() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_tool_calls(
                    id,
                    &[
                        ("run_command".into(), r#"{"command":"git push"}"#.into()),
                        (
                            "run_command".into(),
                            r#"{"command":"git push --force"}"#.into(),
                        ),
                    ],
                )
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::AllowBatch, CommandScope::Exact, None)
            .await
            .unwrap();
        let results = call.await.unwrap();
        assert_eq!(results.len(), 2);
        // 一次弹卡解决整批：第二个调用不再等待，也没有第二张卡。
        assert_eq!(awaiting_count(&events), 1);
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn deny_batch_rejects_remaining_suspended_calls() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_tool_calls(
                    id,
                    &[
                        ("run_command".into(), r#"{"command":"git push"}"#.into()),
                        ("run_command".into(), r#"{"command":"rm -rf build"}"#.into()),
                    ],
                )
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(
                id,
                ApprovalDecision::DenyBatch,
                CommandScope::Exact,
                Some("不要推送".into()),
            )
            .await
            .unwrap();
        let results = call.await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|result| result.is_err()));
        assert!(results.iter().all(|result| {
            result
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("不要推送")
        }));
        assert_eq!(awaiting_count(&events), 1);
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn batch_decision_does_not_leak_into_the_next_batch() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_tool_calls(
                    id,
                    &[
                        ("run_command".into(), r#"{"command":"git push"}"#.into()),
                        (
                            "run_command".into(),
                            r#"{"command":"git push --force"}"#.into(),
                        ),
                    ],
                )
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::AllowBatch, CommandScope::Exact, None)
            .await
            .unwrap();
        call.await.unwrap();
        events.lock().unwrap().clear();
        // 下一批的危险调用重新挂起——批量决定不外泄。
        let worker = kernel.clone();
        let next = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "run_command", r#"{"command":"git push"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::Deny, CommandScope::Exact, None)
            .await
            .unwrap();
        assert!(next.await.unwrap().is_err());
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn allow_session_waives_future_approvals_until_revoked() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "run_command", r#"{"command":"git push"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(
                id,
                ApprovalDecision::AllowSession,
                CommandScope::Exact,
                None,
            )
            .await
            .unwrap();
        let _ = call.await.unwrap();
        // 合成行出现在授权规则列表，可撤销。
        let rules = kernel.list_approval_rules(id).await.unwrap();
        assert!(rules.iter().any(|rule| rule.tool == "*"));
        events.lock().unwrap().clear();
        // 后续危险调用（新批次）直接执行，无卡片。
        let result = kernel
            .execute_model_tool(id, "run_command", r#"{"command":"git push --force"}"#)
            .await;
        let _ = result;
        assert_eq!(awaiting_count(&events), 0);
        // 撤销后恢复风险询问。
        let grant = ApprovalRule {
            tool: "*".into(),
            pattern: "本会话全部放行".into(),
            prefix: false,
        };
        assert!(kernel.revoke_approval_rule(id, &grant).await.unwrap());
        assert!(kernel
            .list_approval_rules(id)
            .await
            .unwrap()
            .iter()
            .all(|rule| rule.tool != "*"));
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_grant_never_lifts_a_plan_deny() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "run_command", r#"{"command":"git push"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(
                id,
                ApprovalDecision::AllowSession,
                CommandScope::Exact,
                None,
            )
            .await
            .unwrap();
        let _ = call.await.unwrap();
        // 同会话切到 Plan：非白名单命令的绝对拒绝优先于会话放行。
        let results = kernel
            .execute_tool_calls_as(
                id,
                &[("run_command".into(), r#"{"command":"git push"}"#.into())],
                Some(Mode::Plan),
            )
            .await;
        assert!(results[0].is_err());
        // 白名单命令在 Plan 下直放免审批——严格 argv+无 shell 执行，不再需要
        // 逐项审批环节。
        let results = kernel
            .execute_tool_calls_as(
                id,
                &[("run_command".into(), r#"{"command":"git status"}"#.into())],
                Some(Mode::Plan),
            )
            .await;
        assert!(results[0].is_ok(), "{:?}", results[0]);
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_rules_are_listed_and_revocable() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "write_file", r#"{"path":"a.txt","content":"one"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::AllowAlways, CommandScope::Exact, None)
            .await
            .unwrap();
        assert!(call.await.unwrap().is_ok());

        let rules = kernel.list_approval_rules(id).await.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].tool, "write_file");
        assert_eq!(rules[0].pattern, "a.txt");
        assert!(!rules[0].prefix);
        let candidate =
            Kernel::approval_candidate("write_file", r#"{"path":"a.txt","content":"two"}"#);
        assert!(kernel.is_auto_approved(session_id, &candidate));

        assert!(kernel.revoke_approval_rule(id, &rules[0]).await.unwrap());
        assert!(kernel.list_approval_rules(id).await.unwrap().is_empty());
        assert!(!kernel.is_auto_approved(session_id, &candidate));
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[test]
    fn mcp_candidates_are_identified_by_their_full_argument_set() {
        let first =
            Kernel::approval_candidate("mcp__fs__write", r#"{"path":"a.txt","content":"one"}"#);
        let same =
            Kernel::approval_candidate("mcp__fs__write", r#"{"content":"one","path":"a.txt"}"#);
        let other =
            Kernel::approval_candidate("mcp__fs__write", r#"{"path":"a.txt","content":"two"}"#);
        assert!(!first.target.is_empty());
        assert!(first.scopable);
        assert_eq!(first.target, same.target);
        assert_ne!(first.target, other.target);
    }

    #[tokio::test]
    async fn an_external_edit_during_approval_cancels_the_write() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        std::fs::write(workspace.path().join("a.txt"), "original").unwrap();
        let (id, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        // Read-before-write: the model must observe the file before edits.
        // In Confirm mode the read itself also needs approval.
        let reader = kernel.clone();
        let read_call = tokio::spawn(async move {
            reader
                .execute_model_tool(id, "read_file", r#"{"path":"a.txt"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::AllowOnce, CommandScope::Exact, None)
            .await
            .unwrap();
        read_call.await.unwrap().unwrap();
        // Clear the read's stale approval event so the next wait tracks the
        // write call only.
        events.lock().unwrap().clear();
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_model_tool(
                    id,
                    "write_file",
                    r#"{"path":"a.txt","content":"from-model"}"#,
                )
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        // The user edits the file while the approval card is open.
        std::fs::write(workspace.path().join("a.txt"), "edited-outside").unwrap();
        kernel
            .resolve_approval(id, ApprovalDecision::AllowOnce, CommandScope::Exact, None)
            .await
            .unwrap();
        let error = call.await.unwrap().unwrap_err();
        assert!(error.contains("外部修改"), "{error}");
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("a.txt")).unwrap(),
            "edited-outside"
        );
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn revert_refuses_a_file_edited_after_the_preview() {
        let (kernel, _events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        std::fs::write(workspace.path().join("a.txt"), "after-model").unwrap();
        let change = crate::domain::RunFileChange {
            path: "a.txt".into(),
            added: 1,
            removed: 1,
            before: "before-model".into(),
            after: "after-model".into(),
            created_at: 1,
        };
        // Simulate an edit between the revert preview and the write itself by
        // checking the write path directly (the preview would have said safe).
        assert_eq!(
            kernel
                .router
                .preview_revert_changes(Some(workspace.path()), std::slice::from_ref(&change))
                .await
                .unwrap()
                .safe_files
                .len(),
            1
        );
        std::fs::write(workspace.path().join("a.txt"), "edited-outside").unwrap();
        let result = kernel
            .router
            .revert_changes(Some(workspace.path()), &[change])
            .await
            .unwrap();
        assert!(result.reverted.is_empty());
        assert_eq!(result.conflicts, vec!["a.txt".to_string()]);
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("a.txt")).unwrap(),
            "edited-outside"
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejected_approval_blocks_the_write() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "write_file", r#"{"path":"b.txt","content":"nope"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(
                id,
                ApprovalDecision::Deny,
                CommandScope::Prefix,
                Some("不要写 b.txt".into()),
            )
            .await
            .unwrap();
        let error = call.await.unwrap().unwrap_err();
        assert!(error.contains("不要写 b.txt"), "{error}");
        assert!(!workspace.path().join("b.txt").exists());
        assert!(events.lock().unwrap().iter().any(|event| matches!(
            event.data,
            EventData::ToolCall {
                phase: ToolPhase::Blocked,
                ..
            }
        )));
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn allow_always_skips_the_next_approval_for_the_same_target() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let worker = kernel.clone();
        let first = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "write_file", r#"{"path":"a.txt","content":"one"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(
                id,
                ApprovalDecision::AllowAlways,
                CommandScope::Prefix,
                None,
            )
            .await
            .unwrap();
        assert!(first.await.unwrap().is_ok());
        let second = tokio::time::timeout(
            Duration::from_secs(2),
            kernel.execute_model_tool(id, "write_file", r#"{"path":"a.txt","content":"two"}"#),
        )
        .await
        .expect("allow-always must not suspend the same target again")
        .unwrap();
        assert!(second.contains("a.txt"));
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn historical_allow_always_cannot_bypass_plan_writes() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (confirm_run, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        let worker = kernel.clone();
        let first = tokio::spawn(async move {
            worker
                .execute_model_tool(
                    confirm_run,
                    "write_file",
                    r#"{"path":"a.txt","content":"one"}"#,
                )
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(
                confirm_run,
                ApprovalDecision::AllowAlways,
                CommandScope::Exact,
                None,
            )
            .await
            .unwrap();
        assert!(first.await.unwrap().is_ok());
        kernel.finish(confirm_run, RunStatus::Completed, None).await;

        let plan_run = seed_run_in_session(&kernel, session_id, Mode::Plan).await;
        let denied = kernel
            .execute_model_tool(
                plan_run,
                "write_file",
                r#"{"path":"a.txt","content":"two"}"#,
            )
            .await
            .unwrap_err();
        assert!(denied.contains("Plan Mode blocked"), "{denied}");
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("a.txt")).unwrap(),
            "one"
        );
        assert!(events.lock().unwrap().iter().any(|event| matches!(
            &event.data,
            EventData::ToolCall { tool, phase: ToolPhase::Blocked, .. } if tool == "write_file"
        )));
        kernel.finish(plan_run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn historical_allow_always_does_not_waive_plan_command_approvals() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (confirm_run, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        let worker = kernel.clone();
        let first = tokio::spawn(async move {
            worker
                .execute_model_tool(confirm_run, "run_command", r#"{"command":"whoami"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(
                confirm_run,
                ApprovalDecision::AllowAlways,
                CommandScope::Exact,
                None,
            )
            .await
            .unwrap();
        assert!(first.await.unwrap().is_ok());
        kernel.finish(confirm_run, RunStatus::Completed, None).await;

        // Plan 模式：白名单只读命令直放免审批——严格 argv 解析+无 shell 执行
        // 比 read_file 更安全，挂起是纯摩擦。
        let plan_run = seed_run_in_session(&kernel, session_id, Mode::Plan).await;
        let output = kernel
            .execute_model_tool(plan_run, "run_command", r#"{"command":"whoami"}"#)
            .await
            .unwrap();
        assert!(!output.trim().is_empty());
        kernel.finish(plan_run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn plan_mode_denies_non_allowlisted_and_background_commands() {
        let (kernel, _events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (plan_run, _rx) = seed_run_mode(&kernel, Mode::Plan).await;
        // 非白名单命令：不挂起，直接拒绝——拒绝原因对模型透明（区分未登记
        // 只读形态与危险/写操作，background 单列）。
        let cases: [(&str, &str); 3] = [
            (r#"{"command":"npm install"}"#, "未命中只读命令白名单"),
            (r#"{"command":"git push"}"#, "命中危险/写操作分类"),
            (r#"{"command":"whoami","background":true}"#, "background 后台命令在 Plan 模式不可用"),
        ];
        for (arguments, expected) in cases {
            let denied = kernel
                .execute_model_tool(plan_run, "run_command", arguments)
                .await
                .unwrap_err();
            assert!(denied.contains("【命令未执行】"), "{denied}");
            assert!(denied.contains(expected), "{denied}");
        }
        // 白名单命令直放：无审批环节，直接执行返回输出。
        let output = kernel
            .execute_model_tool(plan_run, "run_command", r#"{"command":"whoami"}"#)
            .await
            .unwrap();
        assert!(
            output.contains("【命令已执行｜runner=direct argv"),
            "{output}"
        );
        assert!(output.contains("exit code 0"), "{output}");
        kernel.finish(plan_run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn subagent_scoped_calls_keep_plan_readonly_gate() {
        let (kernel, _events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (plan_run, _rx) = seed_run_mode(&kernel, Mode::Plan).await;
        // 白名单只读命令：子智能体作用域同样直放（用户拍板——研究离不开
        // git 只读感知）；非白名单命令依旧拒绝。
        let calls = [(
            "run_command".to_string(),
            r#"{"command":"whoami"}"#.to_string(),
        )];
        let results = kernel
            .execute_subagent_tool_calls(plan_run, "sub-plan", &calls, Some(Mode::Plan))
            .await;
        assert!(results[0].as_ref().is_ok(), "{:?}", results[0]);
        let denied = [(
            "run_command".to_string(),
            r#"{"command":"git push"}"#.to_string(),
        )];
        let results = kernel
            .execute_subagent_tool_calls(plan_run, "sub-plan", &denied, Some(Mode::Plan))
            .await;
        assert!(
            results[0]
                .as_ref()
                .unwrap_err()
                .contains("命中危险/写操作分类"),
            "{:?}",
            results[0]
        );
        kernel.finish(plan_run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn subagent_write_executes_in_code_mode_and_background_is_rejected() {
        let (kernel, _events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (run, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let write = [("write_file".to_string(), r#"{"path":"new.txt","content":"child"}"#.to_string())];
        let results = kernel
            .execute_subagent_tool_calls(run, "sub-write", &write, Some(Mode::Code))
            .await;
        assert!(results[0].as_ref().is_ok(), "{:?}", results[0]);
        assert_eq!(std::fs::read_to_string(workspace.path().join("new.txt")).unwrap(), "child");
        let background = [("run_command".to_string(), r#"{"command":"whoami","background":true}"#.to_string())];
        let results = kernel
            .execute_subagent_tool_calls(run, "sub-bg", &background, Some(Mode::Code))
            .await;
        assert!(results[0].as_ref().unwrap_err().contains("不支持后台命令"), "{:?}", results[0]);
        kernel.finish(run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_subagent_approvals_are_serialized_instead_of_overwritten() {
        let (kernel, _events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (run, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let worker_a = kernel.clone();
        let task_a = tokio::spawn(async move {
            let calls = [("write_file".to_string(), r#"{"path":"approval-a.txt","content":"A"}"#.to_string())];
            worker_a
                .execute_subagent_tool_calls(run, "sub-approval-a", &calls, Some(Mode::Confirm))
                .await
        });
        let worker_b = kernel.clone();
        let task_b = tokio::spawn(async move {
            let calls = [("write_file".to_string(), r#"{"path":"approval-b.txt","content":"B"}"#.to_string())];
            worker_b
                .execute_subagent_tool_calls(run, "sub-approval-b", &calls, Some(Mode::Confirm))
                .await
        });
        wait_for_pending_approval(&kernel, run).await;
        kernel
            .resolve_approval(run, ApprovalDecision::AllowOnce, CommandScope::Exact, None)
            .await
            .unwrap();
        wait_for_pending_approval(&kernel, run).await;
        kernel
            .resolve_approval(run, ApprovalDecision::AllowOnce, CommandScope::Exact, None)
            .await
            .unwrap();
        let (a, b) = tokio::join!(task_a, task_b);
        assert!(a.unwrap()[0].as_ref().is_ok());
        assert!(b.unwrap()[0].as_ref().is_ok());
        assert_eq!(std::fs::read_to_string(workspace.path().join("approval-a.txt")).unwrap(), "A");
        assert_eq!(std::fs::read_to_string(workspace.path().join("approval-b.txt")).unwrap(), "B");
        kernel.finish(run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn subagent_read_only_batch_records_evidence_in_the_child_scope() {
        let (kernel, _events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("scoped.txt"), "base").unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (run, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let read = [("read_file".to_string(), r#"{"path":"scoped.txt"}"#.to_string())];
        let results = kernel
            .execute_subagent_tool_calls(run, "sub-scoped", &read, Some(Mode::Code))
            .await;
        assert!(results[0].as_ref().is_ok(), "{results:?}");
        let write = [("write_file".to_string(), r#"{"path":"scoped.txt","content":"child"}"#.to_string())];
        let results = kernel
            .execute_subagent_tool_calls(run, "sub-scoped", &write, Some(Mode::Code))
            .await;
        assert!(results[0].as_ref().is_ok(), "{results:?}");
        assert_eq!(std::fs::read_to_string(workspace.path().join("scoped.txt")).unwrap(), "child");
        kernel.finish(run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn subagent_batch_decision_does_not_leak_to_a_parallel_sibling() {
        let (kernel, _events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (run, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let worker_a = kernel.clone();
        let task_a = tokio::spawn(async move {
            let calls = [
                ("write_file".to_string(), r#"{"path":"batch-a1.txt","content":"A1"}"#.to_string()),
                ("write_file".to_string(), r#"{"path":"batch-a2.txt","content":"A2"}"#.to_string()),
            ];
            worker_a
                .execute_subagent_tool_calls(run, "sub-batch-a", &calls, Some(Mode::Confirm))
                .await
        });
        wait_for_pending_approval(&kernel, run).await;
        let worker_b = kernel.clone();
        let task_b = tokio::spawn(async move {
            let calls = [("write_file".to_string(), r#"{"path":"batch-b.txt","content":"B"}"#.to_string())];
            worker_b
                .execute_subagent_tool_calls(run, "sub-batch-b", &calls, Some(Mode::Confirm))
                .await
        });
        kernel
            .resolve_approval(run, ApprovalDecision::AllowBatch, CommandScope::Exact, None)
            .await
            .unwrap();
        wait_for_pending_approval(&kernel, run).await;
        kernel
            .resolve_approval(run, ApprovalDecision::Deny, CommandScope::Exact, Some("B 不批准".into()))
            .await
            .unwrap();
        let (a, b) = tokio::join!(task_a, task_b);
        let a = a.unwrap();
        assert!(a.iter().all(|result| result.is_ok()), "{a:?}");
        assert!(b.unwrap()[0].as_ref().unwrap_err().contains("B 不批准"));
        assert!(workspace.path().join("batch-a1.txt").exists());
        assert!(workspace.path().join("batch-a2.txt").exists());
        assert!(!workspace.path().join("batch-b.txt").exists());
        kernel.finish(run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn parallel_subagent_writes_to_one_path_do_not_silently_overwrite() {
        let (kernel, _events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("same.txt"), "base").unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (run, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        for scope in ["sub-a", "sub-b"] {
            kernel
                .router
                .execute_scoped(run, session_id, "read_file", r#"{"path":"same.txt"}"#, Some(workspace.path()), None, scope)
                .await
                .unwrap();
        }
        let calls_a = [("write_file".to_string(), r#"{"path":"same.txt","content":"A"}"#.to_string())];
        let calls_b = [("write_file".to_string(), r#"{"path":"same.txt","content":"B"}"#.to_string())];
        let (a, b) = tokio::join!(
            kernel.execute_subagent_tool_calls(run, "sub-a", &calls_a, Some(Mode::Code)),
            kernel.execute_subagent_tool_calls(run, "sub-b", &calls_b, Some(Mode::Code))
        );
        let outcomes = [a.into_iter().next().unwrap(), b.into_iter().next().unwrap()];
        let successes = outcomes.iter().filter(|result| result.is_ok()).count();
        let conflicts = outcomes
            .iter()
            .filter_map(|result| result.as_ref().err())
            .filter(|error| error.contains("请先 read_file 再写入") || error.contains("外部修改"))
            .count();
        assert_eq!((successes, conflicts), (1, 1), "{outcomes:?}");
        kernel.finish(run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn historical_allow_always_still_waives_approval_in_an_allowing_mode() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (confirm_run, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        let worker = kernel.clone();
        let first = tokio::spawn(async move {
            worker
                .execute_model_tool(
                    confirm_run,
                    "write_file",
                    r#"{"path":"b.txt","content":"one"}"#,
                )
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(
                confirm_run,
                ApprovalDecision::AllowAlways,
                CommandScope::Exact,
                None,
            )
            .await
            .unwrap();
        assert!(first.await.unwrap().is_ok());
        kernel.finish(confirm_run, RunStatus::Completed, None).await;

        // Confirm again in the same session: the rule still removes the prompt.
        let second_run = seed_run_in_session(&kernel, session_id, Mode::Confirm).await;
        // 键控 read-before-write 语义：run 2 是独立任务，run 1 的印章不再
        // 继承——必须先在本 run 内读过 b.txt 才允许覆写。router 直调绕开
        // 审批门（本测试考察的是写的豁免，不是读的审批）。
        kernel
            .router
            .execute(
                second_run,
                session_id,
                "read_file",
                r#"{"path":"b.txt"}"#,
                Some(workspace.path()),
                None,
            )
            .await
            .unwrap();
        let second = tokio::time::timeout(
            Duration::from_secs(2),
            kernel.execute_model_tool(
                second_run,
                "write_file",
                r#"{"path":"b.txt","content":"two"}"#,
            ),
        )
        .await
        .expect("a session rule must still waive approval outside Plan")
        .unwrap();
        assert!(second.contains("b.txt"));
        kernel.finish(second_run, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_is_not_queued_behind_other_commands() {
        let (kernel, _) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        // Simulate a long mutating command holding the command gate: stop must
        // still reach the run instead of waiting for the queue.
        let gate = kernel.commands.lock().await;
        let cancelled = tokio::time::timeout(Duration::from_millis(200), kernel.cancel(id)).await;
        drop(gate);
        assert!(
            cancelled.is_ok(),
            "cancel must not wait for the command gate"
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_run_flag_is_visible_to_the_loop() {
        let (kernel, _) = test_kernel().await;
        let (id, _receiver) = seed_run(&kernel).await;
        assert!(!kernel.is_cancelled(id).await);
        kernel.state.lock().await.cancelled_runs.insert(id);
        assert!(kernel.is_cancelled(id).await);
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_rejects_a_suspended_approval() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let worker = kernel.clone();
        let call = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "write_file", r#"{"path":"c.txt","content":"x"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel.cancel(id).await.unwrap();
        assert!(call.await.unwrap().is_err());
        assert!(!workspace.path().join("c.txt").exists());
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn write_result_carries_cumulative_net_counts_across_writes() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Code).await;
        kernel
            .execute_model_tool(
                id,
                "write_file",
                r#"{"path":"n.txt","content":"a\nb\nc\n"}"#,
            )
            .await
            .unwrap();
        kernel
            .execute_model_tool(id, "write_file", r#"{"path":"n.txt","content":"a\nx\n"}"#)
            .await
            .unwrap();
        let details: Vec<serde_json::Value> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match &event.data {
                EventData::ToolCall {
                    phase: ToolPhase::Finished,
                    detail,
                    ..
                } if detail.contains("write_result") => Some(serde_json::from_str(detail).unwrap()),
                _ => None,
            })
            .collect();
        assert_eq!(details.len(), 2);
        // 首次写入：净差与逐次计数一致（新文件 3 行）。
        assert_eq!(details[0]["added"], 3);
        assert_eq!(details[0]["net_added"], 3);
        assert_eq!(details[0]["net_removed"], 0);
        // 第二次写入逐次 diff：a\nb\nc\n → a\nx\n = +1 −2；
        // 净差按 首版 before("")→ 最新 after 计 = +2 −0，与 DB 合并口径一致。
        assert_eq!(details[1]["added"], 1);
        assert_eq!(details[1]["removed"], 2);
        assert_eq!(details[1]["net_added"], 2);
        assert_eq!(details[1]["net_removed"], 0);
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn code_mode_run_command_suspends_then_executes_after_approval() {
        let (kernel, events) = test_kernel().await;
        let workspace = tempfile::tempdir().unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let worker = kernel.clone();
        // whoami 在 Windows(System32) 与 Unix 上都是 PATH 常驻二进制；
        // echo 依赖 Git usr\bin，纯 PowerShell 环境解析不到。
        let call = tokio::spawn(async move {
            worker
                .execute_model_tool(id, "run_command", r#"{"command":"whoami"}"#)
                .await
        });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::AllowOnce, CommandScope::Prefix, None)
            .await
            .unwrap();
        let output = call.await.unwrap().unwrap();
        assert!(output.contains("exit code 0"), "{output}");
        assert!(output.trim().len() > "exit code 0".len(), "{output}");
        kernel.finish(id, RunStatus::Completed, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn confirm_mode_suspends_even_read_tools() {
        let (kernel, events) = test_kernel().await;
        let (id, _rx) = seed_run_mode(&kernel, Mode::Confirm).await;
        let worker = kernel.clone();
        let call =
            tokio::spawn(async move { worker.execute_model_tool(id, "list_sessions", "{}").await });
        wait_for_phase(&events, ToolPhase::AwaitingApproval).await;
        kernel
            .resolve_approval(id, ApprovalDecision::AllowOnce, CommandScope::Prefix, None)
            .await
            .unwrap();
        assert!(call.await.unwrap().is_ok());
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn load_skill_body_is_wrapped_in_a_system_warning() {
        let (kernel, _) = test_kernel().await;
        let skill_dir = kernel
            .extensions()
            .maestro_dir()
            .join("skills")
            .join("demo-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\n---\n\nskill body text",
        )
        .unwrap();
        let (id, _rx) = seed_run(&kernel).await;
        let text = kernel
            .execute_model_tool(id, "load_skill", r#"{"name":"demo-skill"}"#)
            .await
            .unwrap();
        assert!(text.contains("<system_warning>"));
        assert!(text.contains("skill body text"));
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    /// trigger(plan)→squad 派发义务图：全局/项目两文件各一段。
    fn rules_json(squad_edge: bool) -> String {
        let (nodes, edges, squads) = if squad_edge {
            (
                r#"[{"id":"gt","type":"trigger","position":{"x":0,"y":0},"data":{"action":"plan"}},
                   {"id":"gsq","type":"squad","position":{"x":0,"y":0},"data":{"squad":"team"}}]"#,
                r#"[{"id":"ge1","source":"gt","target":"gsq","sourceHandle":"out","targetHandle":"in"}]"#,
                r#""squads":{"team":{"nodes":[{"id":"m","type":"subagent","position":{"x":0,"y":0},"data":{"agent":"explore"}}],"edges":[]}}"#,
            )
        } else {
            (
                r#"[{"id":"pt","type":"trigger","position":{"x":0,"y":0},"data":{"action":"modify","targetDir":"src"}},
                   {"id":"pa","type":"action","position":{"x":0,"y":0},"data":{"result":"block","message":"stop"}}]"#,
                r#"[{"id":"pe1","source":"pt","target":"pa","sourceHandle":"out","targetHandle":"in"}]"#,
                r#""squads":{}"#,
            )
        };
        format!(r#"{{"version":1,"nodes":{nodes},"edges":{edges},{squads}}}"#)
    }

    #[tokio::test]
    async fn special_channel_calls_pass_through_architecture() {
        // ask_user/spawn_subagent 不走 execute_tool_calls——专属检查要与
        // 批内 gate 同语义：plan 触发链的派发义务拦 ask_user，spawn 自满足放行。
        let (kernel, _) = test_kernel().await;
        std::fs::write(
            kernel.extensions().maestro_dir().join("graph_rules.json"),
            rules_json(true),
        )
        .unwrap();
        kernel.router.reload_architecture().await;
        let (id, _rx) = seed_run(&kernel).await;
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        // 未派发军团 → ask_user（plan 触发器覆盖）被拦。
        let hit = kernel
            .architecture_check_special(id, session_id, "ask_user", "{}", "调研")
            .await;
        assert!(hit.is_err(), "义务未满足应拦截 ask_user");
        // spawn 派发该军团本身不被拦（self-satisfying）。
        let spawn = kernel
            .architecture_check_special(
                id,
                session_id,
                "spawn_subagent",
                r#"{"subagent_type":"team","description":"调研"}"#,
                "调研",
            )
            .await;
        assert!(spawn.is_ok(), "派发军团自身应放行");
        // record_spawn 写入 "type/description" 历史 → 义务满足 → ask_user 放行。
        kernel.record_spawn(id, "sa-1", "调研", "team/调研").await;
        let pass = kernel
            .architecture_check_special(id, session_id, "ask_user", "{}", "调研")
            .await;
        assert!(
            pass.is_ok(),
            "派发后应放行，此前 description 原文的历史 target 永不命中"
        );
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn architecture_rules_merge_global_and_project() {
        // 全局与项目规则文件合并生效（不再文件级遮蔽）：全局义务图 +
        // 项目阻断图各自命中各自的链。
        let (kernel, _) = test_kernel().await;
        std::fs::write(
            kernel.extensions().maestro_dir().join("graph_rules.json"),
            rules_json(true),
        )
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".maestro")).unwrap();
        std::fs::write(
            workspace.path().join(".maestro").join("graph_rules.json"),
            rules_json(false),
        )
        .unwrap();
        kernel
            .trust_workspace(workspace.path().to_string_lossy().to_string())
            .await
            .unwrap();
        kernel
            .set_workspace_root(Some(workspace.path().to_path_buf()))
            .await;
        let (id, _rx) = seed_run(&kernel).await;
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        // 项目图：写 src/ → 拦。
        let project_hit = kernel
            .architecture_check_special(
                id,
                session_id,
                "write_file",
                r#"{"path":"src/a.ts","content":"x"}"#,
                "",
            )
            .await;
        assert!(
            project_hit.is_err(),
            "项目规则应命中：{}",
            project_hit.err().unwrap_or_default()
        );
        // 全局图：plan 触发链义务未满足 → 拦。
        let global_hit = kernel
            .architecture_check_special(id, session_id, "ask_user", "{}", "")
            .await;
        assert!(
            global_hit.is_err(),
            "全局军团义务应命中（合并后不再被项目文件遮蔽）"
        );
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    /// 收尾轮探针 provider：记录每轮 tools 载荷长度；工具被剥离时输出
    /// 最终结论文本，否则按 fanout 扇出互异 read_file 调用（避开停滞检测）。
    struct SynthProbeProvider {
        seen: StdMutex<Vec<usize>>,
        counter: std::sync::atomic::AtomicUsize,
        fanout: usize,
    }

    impl LlmProvider for SynthProbeProvider {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            _messages: &'a [crate::domain::ChatMessage],
            tools: &'a [crate::domain::ToolSpec],
            _cancel: &'a mut watch::Receiver<bool>,
            events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            self.seen.lock().unwrap().push(tools.len());
            let stripped = tools.is_empty();
            let fanout = self.fanout;
            let base = self
                .counter
                .fetch_add(fanout, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async move {
                use crate::adapters::llm::{StreamEvent, TurnOutcome};
                if stripped {
                    let _ = events.send(StreamEvent::Token("最终综合结论".into()));
                    let _ = events.send(StreamEvent::Done);
                    return Ok(TurnOutcome {
                        done: true,
                        tool_calls: Vec::new(),
                        content: "最终综合结论".into(),
                        thinking: None,
                        finish_reason: None,
                        dropped_tool_calls: 0,
                        input_tokens: None,
                    });
                }
                let _ = events.send(StreamEvent::Token("继续读取".into()));
                let _ = events.send(StreamEvent::Done);
                let tool_calls = (0..fanout)
                    .map(|i| crate::domain::ToolCallSpec {
                        id: format!("call-{}", base + i),
                        name: "read_file".into(),
                        arguments: format!("{{\"path\":\"f{}.rs\"}}", base + i),
                    })
                    .collect();
                Ok(TurnOutcome {
                    done: true,
                    tool_calls,
                    content: "继续读取".into(),
                    thinking: None,
                    finish_reason: None,
                    dropped_tool_calls: 0,
                    input_tokens: None,
                })
            })
        }
    }

    /// 主 Agent 回归探针：前 `tool_rounds` 轮每轮发起一个互异 read_file，
    /// 随后自然输出最终结论；用于证明主循环没有 64 轮硬顶。
    struct BoundedToolProbeProvider {
        seen: StdMutex<Vec<usize>>,
        turn: std::sync::atomic::AtomicUsize,
        tool_rounds: usize,
    }

    impl LlmProvider for BoundedToolProbeProvider {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            _messages: &'a [crate::domain::ChatMessage],
            tools: &'a [crate::domain::ToolSpec],
            _cancel: &'a mut watch::Receiver<bool>,
            events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            self.seen.lock().unwrap().push(tools.len());
            let round = self.turn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tool_rounds = self.tool_rounds;
            Box::pin(async move {
                use crate::adapters::llm::{StreamEvent, TurnOutcome};
                if round < tool_rounds {
                    let _ = events.send(StreamEvent::Token("继续读取".into()));
                    let _ = events.send(StreamEvent::Done);
                    return Ok(TurnOutcome {
                        done: true,
                        tool_calls: vec![crate::domain::ToolCallSpec {
                            id: format!("main-call-{round}"),
                            name: "read_file".into(),
                            arguments: format!("{{\"path\":\"probe-{round}.rs\"}}"),
                        }],
                        content: "继续读取".into(),
                        thinking: None,
                        finish_reason: None,
                        dropped_tool_calls: 0,
                        input_tokens: None,
                    });
                }
                let _ = events.send(StreamEvent::Token("超过 64 轮后自然完成".into()));
                let _ = events.send(StreamEvent::Done);
                Ok(TurnOutcome {
                    done: true,
                    tool_calls: Vec::new(),
                    content: "超过 64 轮后自然完成".into(),
                    thinking: None,
                    finish_reason: None,
                    dropped_tool_calls: 0,
                    input_tokens: None,
                })
            })
        }
    }

    /// 内建 explore 已无硬顶（ZCode 哲学）——测试收尾轮安全阀须显式设上限的
    /// 自定义定义。克隆内建改名后写入全局，caps 由调用方按场景指定。
    async fn save_capped_explore(
        kernel: &Arc<Kernel>,
        steps: Option<u32>,
        tool_budget: Option<u32>,
    ) {
        let mut capped = crate::domain::AgentDefinition::builtin("explore").unwrap();
        capped.name = "capped-explore".into();
        capped.steps = steps;
        capped.tool_budget = tool_budget;
        kernel.save_agent("global".into(), capped).await.unwrap();
    }

    async fn drive_explore_subagent(kernel: &Arc<Kernel>) -> String {
        drive_typed_subagent(kernel, "capped-explore", &test_config())
            .await
            .unwrap()
    }

    async fn drive_typed_subagent(
        kernel: &Arc<Kernel>,
        subagent_type: &str,
        config: &ChatConfig,
    ) -> AppResult<String> {
        let (run_id, rx) = seed_run(kernel).await;
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        crate::services::agent_loop::run_subagent(
            kernel.clone(),
            config,
            session_id,
            run_id,
            "sub-probe".into(),
            &format!(r#"{{"description":"测试调研","prompt":"调研仓库结构","subagent_type":"{subagent_type}"}}"#),
            rx,
            false,
            Mode::Plan,
            Vec::new(),
        )
        .await
    }

    #[tokio::test]
    async fn main_agent_continues_beyond_64_rounds_until_the_model_stops() {
        let (kernel, _) = test_kernel().await;
        let provider = Arc::new(BoundedToolProbeProvider {
            seen: StdMutex::new(Vec::new()),
            turn: std::sync::atomic::AtomicUsize::new(0),
            tool_rounds: 66,
        });
        let probe = provider.clone();
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        let session = kernel.create_session(None).await.unwrap();
        kernel
            .start_model(session.id, "长跑任务".into(), Vec::new(), test_config())
            .await
            .unwrap();
        wait_for_idle(&kernel).await;
        let seen = provider.seen.lock().unwrap().clone();
        assert_eq!(
            seen.len(),
            67,
            "66 个工具轮之后还应有一次自然收尾轮：{seen:?}"
        );
        let runs = kernel.list_runs().await.unwrap();
        assert_eq!(runs[0].status, RunStatus::Completed);
        assert!(runs[0].output.contains("超过 64 轮后自然完成"));
        assert!(
            !runs[0].output.contains("工具调用达到上限"),
            "主 Agent 不应再注入 64 轮上限收尾：{}",
            runs[0].output
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn final_step_strips_tools_and_returns_a_synthesis() {
        let (kernel, _) = test_kernel().await;
        let provider = Arc::new(SynthProbeProvider {
            seen: StdMutex::new(Vec::new()),
            counter: std::sync::atomic::AtomicUsize::new(0),
            fanout: 1,
        });
        let probe = provider.clone();
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        save_capped_explore(&kernel, Some(8), None).await;
        let summary = drive_explore_subagent(&kernel).await;
        let seen = provider.seen.lock().unwrap().clone();
        // 显式 8 轮上限：前 7 轮带工具载荷，最后一轮工具必须为空。
        assert_eq!(seen.len(), 8, "应恰好跑满 8 轮：{seen:?}");
        assert!(
            seen[..7].iter().all(|count| *count > 0),
            "前 7 轮应带工具：{seen:?}"
        );
        assert_eq!(seen[7], 0, "最后一轮工具必须剥离：{seen:?}");
        assert!(
            summary.contains("最终综合结论"),
            "收尾结论必须送达父级：{summary}"
        );
        assert!(
            summary.contains("轮次上限（8 轮）"),
            "截断标注应透传父模型：{summary}"
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn budget_exhaustion_triggers_the_synthesis_round_instead_of_fragments() {
        let (kernel, _) = test_kernel().await;
        let provider = Arc::new(SynthProbeProvider {
            seen: StdMutex::new(Vec::new()),
            counter: std::sync::atomic::AtomicUsize::new(0),
            fanout: 120,
        });
        let probe = provider.clone();
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        save_capped_explore(&kernel, None, Some(100)).await;
        let summary = drive_explore_subagent(&kernel).await;
        let seen = provider.seen.lock().unwrap().clone();
        // 第一轮 120 次调用直接击穿 100 显式预算：第二轮即收尾轮。
        assert_eq!(seen.len(), 2, "预算耗尽后只应再跑一个收尾轮：{seen:?}");
        assert_eq!(seen[1], 0, "收尾轮工具必须剥离：{seen:?}");
        assert!(
            summary.contains("最终综合结论"),
            "预算耗尽也必须拿到综合结论：{summary}"
        );
        assert!(
            summary.contains("工具预算（100 次）"),
            "预算截断标注应透传父模型：{summary}"
        );
        kernel.shutdown().await.unwrap();
    }

    /// 永不输出永不返回的探针——模拟卡死的模型连接，喂给看门狗。
    struct SilentProbeProvider;

    impl LlmProvider for SilentProbeProvider {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            _messages: &'a [crate::domain::ChatMessage],
            _tools: &'a [crate::domain::ToolSpec],
            _cancel: &'a mut watch::Receiver<bool>,
            _events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            Box::pin(async move {
                std::future::pending::<AppResult<crate::adapters::llm::TurnOutcome>>().await
            })
        }
    }

    #[tokio::test]
    async fn silent_stream_is_aborted_by_the_idle_watchdog() {
        // 5s 是 env 下限——探针零输出，看门狗必须在此处而非总超时（1800s）处决。
        // env 进程级共享但不影响并行测试：其余探针即时响应，远够不到静默阈值。
        unsafe { std::env::set_var("MAESTRO_SUBAGENT_IDLE_TIMEOUT", "5") };
        let (kernel, _) = test_kernel().await;
        let probe = Arc::new(SilentProbeProvider);
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        save_capped_explore(&kernel, Some(8), None).await;
        let started = std::time::Instant::now();
        let outcome = drive_typed_subagent(&kernel, "capped-explore", &test_config()).await;
        let elapsed = started.elapsed().as_secs();
        // 连续静默=重排队一次仍静默后才诚实失败（Err 上抛，父级拿诊断原文）。
        let error = outcome.unwrap_err();
        assert!(error.contains("静默"), "看门狗诊断应如实标注：{error}");
        // 重试语义下耗时约 2×5s+，仍须远早于总超时。
        assert!(elapsed < 60, "看门狗必须在总超时前处决（实际 {elapsed}s）");
        assert!(
            elapsed >= 9,
            "首次静默应重排队一轮而非立即杀死（实际 {elapsed}s）"
        );
        kernel.shutdown().await.unwrap();
    }

    /// 首次调用永久静默、重试后正常的探针：验证 idle 重试能救活排队静默，
    /// 且 messages/轮次工作保留（子智能体最终正常完工而非失败）。
    struct FlakeySilentProbe {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl LlmProvider for FlakeySilentProbe {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            _messages: &'a [crate::domain::ChatMessage],
            _tools: &'a [crate::domain::ToolSpec],
            _cancel: &'a mut watch::Receiver<bool>,
            events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            let call = self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async move {
                use crate::adapters::llm::{StreamEvent, TurnOutcome};
                if call == 0 {
                    return std::future::pending::<AppResult<TurnOutcome>>().await;
                }
                let _ = events.send(StreamEvent::Token("重试后完工".into()));
                let _ = events.send(StreamEvent::Done);
                Ok(TurnOutcome {
                    done: true,
                    tool_calls: Vec::new(),
                    content: "重试后完工".into(),
                    thinking: None,
                    finish_reason: None,
                    dropped_tool_calls: 0,
                    input_tokens: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn idle_stream_is_retried_once_and_can_recover() {
        unsafe { std::env::set_var("MAESTRO_SUBAGENT_IDLE_TIMEOUT", "5") };
        let (kernel, _) = test_kernel().await;
        let probe = Arc::new(FlakeySilentProbe {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        save_capped_explore(&kernel, Some(8), None).await;
        let started = std::time::Instant::now();
        let summary = drive_typed_subagent(&kernel, "capped-explore", &test_config())
            .await
            .unwrap();
        let elapsed = started.elapsed().as_secs();
        assert!(
            summary.contains("重试后完工"),
            "重试后续跑应完工：{summary}"
        );
        assert!(
            elapsed >= 5,
            "必须等满一个静默周期才重试（实际 {elapsed}s）"
        );
        assert!(elapsed < 30, "恢复后不应拖延（实际 {elapsed}s）");
        kernel.shutdown().await.unwrap();
    }

    /// 持续产出的流绝不应被看门狗触碰：每 1.5s 一个 token（慢于 drain 但稳
    /// 定），总时长跨越两个静默周期。验证转发任务链路完整——事件经 导线tap
    /// →drain 全通且 activity 被持续喂饱。
    struct TrickleProbe;

    impl LlmProvider for TrickleProbe {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            _messages: &'a [crate::domain::ChatMessage],
            _tools: &'a [crate::domain::ToolSpec],
            _cancel: &'a mut watch::Receiver<bool>,
            events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            Box::pin(async move {
                use crate::adapters::llm::{StreamEvent, TurnOutcome};
                for i in 0..8 {
                    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                    let piece = if i == 7 { "细流完工" } else { "滴" };
                    if events.send(StreamEvent::Token(piece.into())).is_err() {
                        break;
                    }
                }
                let _ = events.send(StreamEvent::Done);
                Ok(TurnOutcome {
                    done: true,
                    tool_calls: Vec::new(),
                    content: "细流完工".into(),
                    thinking: None,
                    finish_reason: None,
                    dropped_tool_calls: 0,
                    input_tokens: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn steadily_producing_stream_is_never_touched_by_the_watchdog() {
        unsafe { std::env::set_var("MAESTRO_SUBAGENT_IDLE_TIMEOUT", "5") };
        let (kernel, _) = test_kernel().await;
        let probe = Arc::new(TrickleProbe);
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        save_capped_explore(&kernel, Some(8), None).await;
        let summary = drive_typed_subagent(&kernel, "capped-explore", &test_config())
            .await
            .unwrap();
        assert!(
            summary.contains("细流完工"),
            "持续产出必须存活到完工：{summary}"
        );
        kernel.shutdown().await.unwrap();
    }

    /// 并行 spawn 探针：父级首轮派发 slow+fast 两个子智能体（slow 先派），
    /// 子流按 prompt 标记区分速度——slow 睡 700ms，fast 即时完工。
    struct ParallelSpawnProbe;

    impl LlmProvider for ParallelSpawnProbe {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            messages: &'a [crate::domain::ChatMessage],
            _tools: &'a [crate::domain::ToolSpec],
            _cancel: &'a mut watch::Receiver<bool>,
            events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            use crate::adapters::llm::{StreamEvent, TurnOutcome};
            let joined = messages
                .iter()
                .map(|m| m.content.clone())
                .collect::<Vec<_>>()
                .join(
                    "
",
                );
            let is_continuation = messages.iter().any(|m| m.role == "tool");
            let slow = joined.contains("慢速调研");
            let fast = joined.contains("快速调研");
            Box::pin(async move {
                let done = |content: &str, tool_calls| TurnOutcome {
                    done: true,
                    tool_calls,
                    content: content.to_string(),
                    thinking: None,
                    finish_reason: None,
                    dropped_tool_calls: 0,
                    input_tokens: None,
                };
                if slow {
                    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                    let _ = events.send(StreamEvent::Token("慢完成".into()));
                    let _ = events.send(StreamEvent::Done);
                    return Ok(done("慢完成", Vec::new()));
                }
                if fast {
                    let _ = events.send(StreamEvent::Token("快完成".into()));
                    let _ = events.send(StreamEvent::Done);
                    return Ok(done("快完成", Vec::new()));
                }
                if is_continuation {
                    let _ = events.send(StreamEvent::Done);
                    return Ok(done("父级收尾", Vec::new()));
                }
                // 父级首轮：slow 先派、fast 后派——逐完成发射下 fast 的 finish
                // 必须先于 slow 到达（整批捆绑时代则是派发顺序）。
                let spawns = vec![
                    crate::domain::ToolCallSpec {
                        id: "spawn-slow".into(),
                        name: "spawn_subagent".into(),
                        arguments: r#"{"subagent_type":"explore","prompt":"慢速调研任务","description":"slow"}"#.into(),
                    },
                    crate::domain::ToolCallSpec {
                        id: "spawn-fast".into(),
                        name: "spawn_subagent".into(),
                        arguments: r#"{"subagent_type":"explore","prompt":"快速调研任务","description":"fast"}"#.into(),
                    },
                ];
                let _ = events.send(StreamEvent::Done);
                Ok(done("派发中", spawns))
            })
        }
    }

    #[tokio::test]
    async fn parallel_spawn_finish_events_arrive_per_completion_not_batch_order() {
        let (kernel, events) = test_kernel().await;
        let probe = Arc::new(ParallelSpawnProbe);
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        let session_id = kernel.database.create_session().await.unwrap().id;
        kernel
            .start_model(session_id, "并行调研".into(), Vec::new(), test_config())
            .await
            .unwrap();
        wait_for_idle(&kernel).await;
        use crate::domain::event::{EventData, ToolPhase};
        let (slow_seq, fast_seq) = {
            let captured = events.lock().unwrap();
            let mut desc_by_id = std::collections::HashMap::new();
            let mut finish_seq = std::collections::HashMap::new();
            for event in captured.iter() {
                if let EventData::ToolCall {
                    tool,
                    phase,
                    detail,
                    subagent_id,
                    ..
                } = &event.data
                {
                    if tool == "spawn_subagent" {
                        if *phase == ToolPhase::Started {
                            if let Some(id) = subagent_id {
                                desc_by_id.insert(id.clone(), detail.clone());
                            }
                        }
                        if *phase == ToolPhase::Finished {
                            if let Some(id) = subagent_id {
                                finish_seq.insert(id.clone(), event.sequence);
                            }
                        }
                    }
                }
            }
            let slow_id = desc_by_id
                .iter()
                .find(|(_, desc)| desc.contains("slow"))
                .map(|(id, _)| id.clone())
                .expect("slow spawn started");
            let fast_id = desc_by_id
                .iter()
                .find(|(_, desc)| desc.contains("fast"))
                .map(|(id, _)| id.clone())
                .expect("fast spawn started");
            (
                finish_seq
                    .get(&slow_id)
                    .copied()
                    .expect("slow finish emitted"),
                finish_seq
                    .get(&fast_id)
                    .copied()
                    .expect("fast finish emitted"),
            )
        };
        assert!(
            fast_seq < slow_seq,
            "fast 的 finish 必须先于 slow 到达（fast={fast_seq} slow={slow_seq}）——整批捆绑复活"
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn subagent_compacts_midflight_when_context_fills() {
        let (kernel, _) = test_kernel().await;
        let provider = Arc::new(SynthProbeProvider {
            seen: StdMutex::new(Vec::new()),
            counter: std::sync::atomic::AtomicUsize::new(0),
            fanout: 1,
        });
        let probe = provider.clone();
        *kernel.llm_resolver.lock().unwrap() = Arc::new(move |_| probe.clone());
        // 极小上下文窗口：几轮累积即越线——压缩必须中途接管而非让子智能体
        // 死于溢出。压缩记录落库是最硬的可观测断言面。
        let mut config = test_config();
        config.context_window = Some(400);
        // 探针永续吐工具调用——无硬顶下循环永不自然终止，须显式上限保证测试收口；
        // 压缩是否中途接管不受上限影响（窗口 400 几轮即越线）。
        save_capped_explore(&kernel, Some(6), None).await;
        let summary = drive_typed_subagent(&kernel, "capped-explore", &config)
            .await
            .unwrap();
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        let compactions = kernel.database.list_compactions(session_id).await.unwrap();
        assert!(
            compactions.iter().any(|c| c.status == "completed"),
            "子智能体循环必须接线压缩并落库：{compactions:?}"
        );
        assert!(
            summary.contains("最终综合结论"),
            "压缩后续跑仍应收尾：{summary}"
        );
        kernel.shutdown().await.unwrap();
    }

    struct FailProvider;

    impl LlmProvider for FailProvider {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            _messages: &'a [crate::domain::ChatMessage],
            _tools: &'a [crate::domain::ToolSpec],
            _cancel: &'a mut watch::Receiver<bool>,
            _events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            Box::pin(async move { Err("provider down".into()) })
        }
    }

    #[tokio::test]
    async fn session_change_projections_group_turns_and_merge_cumulative_rows() {
        let (kernel, _) = test_kernel().await;
        let session = kernel.create_session(None).await.unwrap();
        let run1 = kernel
            .database
            .create_run_in_session(session.id, "第一轮".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        let run2 = kernel
            .database
            .create_run_in_session(session.id, "第二轮".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        kernel
            .database
            .record_file_change(
                run1,
                session.id,
                "a.ts".into(),
                1,
                0,
                "v0".into(),
                "v1
line"
                    .into(),
            )
            .await
            .unwrap();
        kernel
            .database
            .record_file_change(
                run2,
                session.id,
                "a.ts".into(),
                0,
                1,
                "v1
line"
                    .into(),
                "v2".into(),
            )
            .await
            .unwrap();
        let summaries = kernel
            .session_run_change_summaries(session.id)
            .await
            .unwrap();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].run_id, run1);
        assert_eq!(summaries[1].run_id, run2);
        assert!(summaries.iter().all(|summary| summary.state == "applied"));
        let cumulative = kernel.session_changes(session.id).await.unwrap();
        assert_eq!(cumulative.len(), 1);
        assert_eq!(cumulative[0].before, "v0");
        assert_eq!(cumulative[0].after, "v2");
        kernel
            .database
            .mark_run_changes_reverted(run1, &["a.ts".to_string()])
            .await
            .unwrap();
        let summaries = kernel
            .session_run_change_summaries(session.id)
            .await
            .unwrap();
        assert_eq!(summaries[0].state, "reverted");
        let cumulative = kernel.session_changes(session.id).await.unwrap();
        assert_eq!(cumulative.len(), 1);
        assert_eq!(
            cumulative[0].before,
            "v1
line"
        );
        assert_eq!(cumulative[0].after, "v2");
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn request_branch_fork_executes_after_completion_and_switches() {
        let (kernel, events) = test_kernel().await;
        let session = kernel.create_session(None).await.unwrap();
        let id = seed_run_in_session(&kernel, session.id, Mode::Code).await;
        kernel
            .request_branch_fork(id, r#"{"reason":"用户改变方向，探索替代方案"}"#)
            .await
            .unwrap();
        kernel.finish(id, RunStatus::Completed, None).await;

        let branches = kernel
            .database
            .list_session_branches(session.id)
            .await
            .unwrap();
        assert_eq!(branches.len(), 2);
        let forked = branches
            .iter()
            .find(|branch| branch.parent_branch_id.is_some())
            .unwrap();
        assert_eq!(forked.name, "用户改变方向，探索替代方案");
        assert_eq!(forked.fork_run_id, Some(id));
        let detail = kernel.session_detail(session.id).await.unwrap();
        assert_eq!(detail.session.active_branch_id, Some(forked.id));
        {
            let events = events.lock().unwrap();
            assert!(events.iter().any(|event| matches!(
                &event.data,
                EventData::BranchForked { branch_id, .. } if *branch_id == forked.id
            )));
        }
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn request_branch_fork_from_earlier_run_excludes_the_requesting_run() {
        let (kernel, _events) = test_kernel().await;
        let session = kernel.create_session(None).await.unwrap();
        let first = seed_terminal_run(&kernel, session.id).await;
        let id = seed_run_in_session(&kernel, session.id, Mode::Code).await;
        kernel
            .request_branch_fork(
                id,
                &format!(r#"{{"reason":"方向错误","fork_run_id":{first}}}"#),
            )
            .await
            .unwrap();
        kernel.finish(id, RunStatus::Completed, None).await;
        let detail = kernel.session_detail(session.id).await.unwrap();
        let ids = detail.runs.iter().map(|run| run.id).collect::<Vec<_>>();
        assert_eq!(ids, vec![first], "新分支不应包含发起分叉的那一轮");
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn request_branch_fork_does_not_execute_when_cancelled_or_failed() {
        let (kernel, _events) = test_kernel().await;
        let session = kernel.create_session(None).await.unwrap();
        let id = seed_run_in_session(&kernel, session.id, Mode::Code).await;
        kernel
            .request_branch_fork(id, r#"{"reason":"被取消的分叉"}"#)
            .await
            .unwrap();
        kernel.finish(id, RunStatus::Cancelled, None).await;
        let branches = kernel
            .database
            .list_session_branches(session.id)
            .await
            .unwrap();
        assert_eq!(branches.len(), 1, "取消的 run 不得执行分叉");
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn request_branch_fork_rejects_invalid_fork_points_and_duplicates() {
        let (kernel, _events) = test_kernel().await;
        let session = kernel.create_session(None).await.unwrap();
        let id = seed_run_in_session(&kernel, session.id, Mode::Code).await;
        assert!(kernel
            .request_branch_fork(id, r#"{"reason":"x","fork_run_id":9999}"#)
            .await
            .is_err());
        assert!(kernel
            .request_branch_fork(id, &format!(r#"{{"reason":"x","fork_run_id":{id}}}"#))
            .await
            .is_err());
        assert!(kernel
            .request_branch_fork(id, r#"{"reason":""}"#)
            .await
            .is_err());
        kernel
            .request_branch_fork(id, r#"{"reason":"第一次"}"#)
            .await
            .unwrap();
        assert!(kernel
            .request_branch_fork(id, r#"{"reason":"第二次"}"#)
            .await
            .is_err());
        kernel.finish(id, RunStatus::Cancelled, None).await;
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn branch_change_projections_exclude_sibling_branch_runs() {
        let (kernel, _) = test_kernel().await;
        let session = kernel.create_session(None).await.unwrap();
        let fork_run = seed_terminal_run(&kernel, session.id).await;
        let branch = kernel
            .database
            .fork_session_from_run(session.id, fork_run, None)
            .await
            .unwrap();
        let main_later = seed_terminal_run(&kernel, session.id).await;
        kernel
            .database
            .switch_session_branch(session.id, branch.id)
            .await
            .unwrap();
        let child_run = seed_terminal_run(&kernel, session.id).await;
        kernel
            .database
            .record_file_change(
                main_later,
                session.id,
                "main.ts".into(),
                1,
                0,
                "".into(),
                "main".into(),
            )
            .await
            .unwrap();
        kernel
            .database
            .record_file_change(
                child_run,
                session.id,
                "child.ts".into(),
                1,
                0,
                "".into(),
                "child".into(),
            )
            .await
            .unwrap();

        let summaries = kernel
            .session_run_change_summaries(session.id)
            .await
            .unwrap();
        assert_eq!(
            summaries
                .iter()
                .map(|entry| entry.run_id)
                .collect::<Vec<_>>(),
            vec![child_run]
        );
        let cumulative = kernel.session_changes(session.id).await.unwrap();
        assert_eq!(
            cumulative
                .iter()
                .map(|change| change.path.as_str())
                .collect::<Vec<_>>(),
            vec!["child.ts"]
        );

        kernel
            .database
            .switch_session_branch(session.id, branch.parent_branch_id.unwrap())
            .await
            .unwrap();
        let summaries = kernel
            .session_run_change_summaries(session.id)
            .await
            .unwrap();
        assert_eq!(
            summaries
                .iter()
                .map(|entry| entry.run_id)
                .collect::<Vec<_>>(),
            vec![main_later]
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn branch_summary_covers_only_own_terminal_runs_and_is_incremental() {
        let (kernel, _) = test_kernel().await;
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(StubProvider));
        let session = kernel.create_session(None).await.unwrap();
        let fork_run = seed_terminal_run(&kernel, session.id).await;
        let branch = kernel
            .database
            .fork_session_from_run(session.id, fork_run, None)
            .await
            .unwrap();
        kernel
            .database
            .switch_session_branch(session.id, branch.id)
            .await
            .unwrap();
        let child_run = seed_terminal_run(&kernel, session.id).await;

        kernel
            .generate_branch_summary(session.id, branch.id, test_config())
            .await
            .unwrap();
        let branches = kernel
            .database
            .list_session_branches(session.id)
            .await
            .unwrap();
        let updated = branches.iter().find(|item| item.id == branch.id).unwrap();
        // 摘要边界是子分支最后一个自有 run——fork 点物理上属于父分支，不计入。
        assert_eq!(updated.summary_through_run_id, Some(child_run));
        assert!(updated.summary_through_run_id != Some(fork_run));
        assert!(updated.summary.as_deref().unwrap_or_default().len() > 10);

        // 已最新时重复生成是 no-op：summary 内容不变。
        let first = updated.summary.clone();
        kernel
            .generate_branch_summary(session.id, branch.id, test_config())
            .await
            .unwrap();
        let again = kernel
            .database
            .list_session_branches(session.id)
            .await
            .unwrap();
        assert_eq!(
            again
                .iter()
                .find(|item| item.id == branch.id)
                .unwrap()
                .summary,
            first
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn branch_summary_guard_is_scoped_to_the_same_session() {
        let (kernel, _) = test_kernel().await;
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(StubProvider));
        let session = kernel.create_session(None).await.unwrap();
        let fork_run = seed_terminal_run(&kernel, session.id).await;
        let branch = kernel
            .database
            .fork_session_from_run(session.id, fork_run, None)
            .await
            .unwrap();
        kernel
            .database
            .switch_session_branch(session.id, branch.id)
            .await
            .unwrap();
        seed_terminal_run(&kernel, session.id).await;

        // 其他会话的活动 run 不阻塞本会话摘要。
        let other_session = kernel.create_session(None).await.unwrap();
        let other_active = seed_run_in_session(&kernel, other_session.id, Mode::Code).await;
        kernel
            .generate_branch_summary(session.id, branch.id, test_config())
            .await
            .unwrap();

        // 本会话存在活动 run 时拒绝；活动 run 取消后本身也成为该分支的终态
        // 自有 run，因此恢复后的摘要边界应推进到它（同时折叠此前新增的终态 run）。
        let _terminal_before_active = seed_terminal_run(&kernel, session.id).await;
        let same_active = seed_run_in_session(&kernel, session.id, Mode::Code).await;
        let error = kernel
            .generate_branch_summary(session.id, branch.id, test_config())
            .await
            .unwrap_err();
        assert!(error.contains("本会话无运行中的任务"), "{error}");
        kernel.finish(same_active, RunStatus::Cancelled, None).await;
        kernel
            .generate_branch_summary(session.id, branch.id, test_config())
            .await
            .unwrap();
        let branches = kernel
            .database
            .list_session_branches(session.id)
            .await
            .unwrap();
        assert_eq!(
            branches
                .iter()
                .find(|item| item.id == branch.id)
                .unwrap()
                .summary_through_run_id,
            Some(same_active)
        );

        kernel
            .finish(other_active, RunStatus::Cancelled, None)
            .await;
        kernel.shutdown().await.unwrap();
    }

    async fn seed_terminal_run(kernel: &Arc<Kernel>, session_id: i64) -> i64 {
        let id = kernel
            .database
            .create_run_in_session(session_id, "迁移数据库".into(), Mode::Code, Vec::new())
            .await
            .unwrap();
        let mut run = kernel
            .database
            .list_runs()
            .await
            .unwrap()
            .into_iter()
            .find(|run| run.id == id)
            .unwrap();
        run.status = RunStatus::Completed;
        run.output = "迁移完成，涉及 migrations.sql 与回滚脚本".into();
        kernel.database.finish_run(run).await.unwrap();
        id
    }

    #[tokio::test]
    async fn manual_compact_uses_model_summary_when_provider_succeeds() {
        let (kernel, _) = test_kernel().await;
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(StubProvider));
        let session = kernel.create_session(None).await.unwrap();
        let run_id = seed_terminal_run(&kernel, session.id).await;
        kernel
            .compact_session(session.id, test_config())
            .await
            .unwrap();
        let compaction = kernel
            .latest_compaction(session.id)
            .await
            .unwrap()
            .expect("压缩应落库");
        assert_eq!(compaction.status, "completed");
        assert_eq!(compaction.through_run_id, run_id);
        assert_eq!(compaction.trigger, "manual");
        assert_eq!(
            compaction.summary, "Hello 世界",
            "应采用模型压缩器摘要：{}",
            compaction.summary
        );
        assert!(compaction.pre_tokens > 0);
        assert!(compaction.post_tokens.unwrap() > 0);
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn manual_compact_falls_back_to_mechanical_fold_when_provider_fails() {
        let (kernel, _) = test_kernel().await;
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(FailProvider));
        let session = kernel.create_session(None).await.unwrap();
        seed_terminal_run(&kernel, session.id).await;
        // 压缩操作本身永不失败——LLM 摘要不可用时回退机械折叠。
        kernel
            .compact_session(session.id, test_config())
            .await
            .unwrap();
        let compaction = kernel
            .latest_compaction(session.id)
            .await
            .unwrap()
            .expect("兜底压缩也应落库");
        assert_eq!(compaction.status, "completed");
        assert!(
            compaction.summary.starts_with("[手动压缩]"),
            "应回退机械折叠：{}",
            compaction.summary
        );
        assert!(
            compaction.summary.contains("迁移数据库"),
            "折叠物料应保留轮次要点：{}",
            compaction.summary
        );
        kernel.shutdown().await.unwrap();
    }

    struct HangProvider;

    impl LlmProvider for HangProvider {
        fn stream<'a>(
            self: Arc<Self>,
            _config: &'a ChatConfig,
            _messages: &'a [crate::domain::ChatMessage],
            _tools: &'a [crate::domain::ToolSpec],
            _cancel: &'a mut watch::Receiver<bool>,
            _events: tokio::sync::mpsc::UnboundedSender<crate::adapters::llm::StreamEvent>,
        ) -> futures_util::future::BoxFuture<'a, AppResult<crate::adapters::llm::TurnOutcome>>
        {
            Box::pin(async move {
                futures_util::future::pending::<()>().await;
                unreachable!()
            })
        }
    }

    #[tokio::test]
    async fn manual_compact_is_refused_while_a_run_is_active() {
        let (kernel, _) = test_kernel().await;
        // 挂起 provider：run 永续活动，杜绝「run 先失败退出」的测试竞争。
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(HangProvider));
        let (_run_id, _rx) = seed_run(&kernel).await;
        let session_id = kernel.database.list_runs().await.unwrap()[0].session_id;
        let result = kernel.compact_session(session_id, test_config()).await;
        assert!(result.is_err(), "活动 run 期间压缩必须被拒绝");
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn steer_run_requires_the_matching_active_run() {
        let (kernel, _) = test_kernel().await;
        // 无活动 run
        assert!(kernel.steer_run(1, "hello").await.is_err());
        // 活动 run 存在但 id 不匹配
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(HangProvider));
        let (run_id, _rx) = seed_run(&kernel).await;
        assert!(kernel.steer_run(run_id + 999, "hello").await.is_err());
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn steer_run_queues_in_order_and_drains_once() {
        let (kernel, events) = test_kernel().await;
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(HangProvider));
        let (run_id, _rx) = seed_run(&kernel).await;
        kernel.steer_run(run_id, "第一条").await.unwrap();
        kernel.steer_run(run_id, "第二条").await.unwrap();
        // 事件广播：UI 渲染插话气泡的数据源
        assert!(
            events.lock().unwrap().iter().any(|e| matches!(
                &e.data,
                EventData::Steering { run_id: id, text, .. } if *id == run_id && text == "第一条"
            )),
            "Steering 事件必须广播"
        );
        let drained = kernel.drain_steering(run_id);
        assert_eq!(drained, vec!["第一条".to_string(), "第二条".to_string()]);
        assert!(
            kernel.drain_steering(run_id).is_empty(),
            "drain 后队列必须为空"
        );
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn steer_run_rejects_empty_and_oversized_text() {
        let (kernel, _) = test_kernel().await;
        *kernel.llm_resolver.lock().unwrap() = Arc::new(|_| Arc::new(HangProvider));
        let (run_id, _rx) = seed_run(&kernel).await;
        assert!(kernel.steer_run(run_id, "   ").await.is_err());
        assert!(kernel.steer_run(run_id, &"x".repeat(4097)).await.is_err());
        assert!(kernel.steer_run(run_id, &"x".repeat(4096)).await.is_ok());
        kernel.shutdown().await.unwrap();
    }
}
