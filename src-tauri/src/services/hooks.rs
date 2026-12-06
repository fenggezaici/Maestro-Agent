//! Hook 生命周期引擎：用户/项目配置的 shell 命令在 agent 生命周期固定事件
//! 点自动触发（Claude Code 参考模型），解决「确定性自动化不烧 token」——
//! 写后自动格式化、收尾前测试验证、动态上下文注入都是 prompt 指令做不到
//! 的物理保证。
//!
//! 分层与边界：
//! - 全局 `~/.maestro/hooks.json` + 项目 `<workspace>/.maestro/hooks.json`，
//!   项目级**纳入工作区信任门控**（克隆不自动授权——hooks 是可执行脚本，
//!   比 permissions 的纯规则声明更敏感，绝不可绕过信任边界）；
//! - 同一事件多条 hook 按数组顺序串行执行，首个阻断短路后续；
//! - hook 进程不经过 ToolRouter/权限门禁——用户安装即信任，天然免递归；
//! - 非零退出（除 exit 2）/超时/解析失败一律 **fail-open 不阻断**主流程，
//!   审计落库事后可查——hook 是增强不是单点故障。
//!
//! 决策契约（与 Claude Code 对齐）：
//! - exit 2 → 阻断：stderr 文本作为原因回灌模型；
//! - exit 0 + stdout 首行 JSON `{"additionalContext"|"decision","reason"}` →
//!   结构化决策；
//! - UserPromptSubmit/SessionStart 的纯 stdout（非 JSON）直接作为上下文注入；
//! - PostToolUse 的 stderr 无论退出码都回灌模型。

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex as StdMutex,
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::{adapters::exec::run_hook_command, domain::AppResult};

pub const HOOKS_FILE_NAME: &str = "hooks.json";
const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 120;
/// 注入上下文的单条上限——hook 失控打印不能把上下文窗口撑爆。
const MAX_CONTEXT_CHARS: usize = 8 * 1024;
/// 回灌模型的 stderr 上限。
const MAX_NOTE_CHARS: usize = 4 * 1024;

/// 生命周期事件（线格式 camelCase，与 Claude Code 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    SessionStart,
    Stop,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::SessionStart => "SessionStart",
            Self::Stop => "Stop",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookDef {
    /// 正则匹配工具名（仅 PreToolUse/PostToolUse 生效）；缺省=全部工具。
    #[serde(default)]
    pub matcher: Option<String>,
    pub command: String,
    /// 秒；缺省 30，上限 120。
    #[serde(default)]
    pub timeout: Option<u64>,
    /// UI 编辑器的启用开关——保留行但不参与求值。
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksFile {
    #[serde(default)]
    pub hooks: HashMap<String, Vec<HookDef>>,
}

/// 一次 hook 求值的输入上下文（stdin JSON 契约 + MAESTRO_* 环境变量来源）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookInput {
    pub event: String,
    pub session_id: i64,
    pub run_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    pub workspace: String,
    pub mode: String,
}

/// 单条 hook 的执行结果（测试运行 IPC 与审计共用）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookRunReport {
    pub command: String,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub source: String,
}

/// 一个事件点的合并裁决。
#[derive(Debug, Default)]
pub struct HookVerdict {
    /// 阻断原因（首个 block 短路）。
    pub block_reason: Option<String>,
    /// 注入上下文（additionalContext + 纯 stdout，按序拼接）。
    pub contexts: Vec<String>,
    /// 回灌模型的备注（PostToolUse stderr 等）。
    pub notes: Vec<String>,
    /// 审计摘要：每条 hook 一行 `source command → code/timeout`。
    pub audit_lines: Vec<String>,
}

impl HookVerdict {
    pub fn blocked(&self) -> bool {
        self.block_reason.is_some()
    }
}

struct CachedFile {
    mtime: Option<SystemTime>,
    len: u64,
    file: HooksFile,
    error: Option<String>,
}

/// 单个 hooks 文件的装载状态（UI 展示用）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HooksFileStatus {
    pub path: String,
    pub exists: bool,
    pub hook_count: usize,
    pub error: Option<String>,
    pub skipped_untrusted: bool,
}

fn load_file(path: &Path) -> CachedFile {
    let meta = fs::metadata(path).ok();
    let (mtime, len) = meta
        .as_ref()
        .and_then(|m| m.modified().ok().map(|t| (Some(t), m.len())))
        .unwrap_or((None, 0));
    let (file, error) = match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<HooksFile>(&text) {
            Ok(file) => (file, None),
            Err(reason) => (
                HooksFile::default(),
                Some(format!("hooks 文件解析失败：{reason}")),
            ),
        },
        Err(_) => (HooksFile::default(), None),
    };
    CachedFile {
        mtime,
        len,
        file,
        error,
    }
}

impl CachedFile {
    fn fresh(&self, path: &Path) -> bool {
        let Ok(meta) = fs::metadata(path) else {
            return self.mtime.is_none() && self.file.hooks.is_empty() && self.error.is_none();
        };
        self.mtime == meta.modified().ok() && self.len == meta.len()
    }
}

pub struct HookEngine {
    global_path: PathBuf,
    global: StdMutex<Option<CachedFile>>,
    project: StdMutex<HashMap<PathBuf, CachedFile>>,
    /// 同一 run 的 hook 串行执行（per-run tokio 锁，guard 可跨 await）；
    /// 跨 run 并发无共享态。
    run_locks: StdMutex<HashMap<i64, std::sync::Arc<tokio::sync::Mutex<()>>>>,
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    format!("{}…[截断]", &text[..max])
}

/// stdout 首行是 JSON 时按结构化决策解析；否则 None。
#[derive(Default)]
struct StdoutDecision {
    additional_context: Option<String>,
    block: Option<String>,
    consumed_json: bool,
}

fn parse_stdout_decision(stdout: &str) -> StdoutDecision {
    let first_line = stdout.lines().next().unwrap_or("").trim();
    if !first_line.starts_with('{') {
        return StdoutDecision::default();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(first_line) else {
        return StdoutDecision::default();
    };
    let mut decision = StdoutDecision {
        consumed_json: true,
        ..StdoutDecision::default()
    };
    if let Some(ctx) = value.get("additionalContext").and_then(|v| v.as_str()) {
        decision.additional_context = Some(ctx.to_string());
    }
    if value.get("decision").and_then(|v| v.as_str()) == Some("block") {
        let reason = value
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("hook 阻断（未提供原因）");
        decision.block = Some(reason.to_string());
    }
    decision
}

impl HookEngine {
    pub fn new(maestro_dir: &Path) -> Self {
        Self {
            global_path: maestro_dir.join(HOOKS_FILE_NAME),
            global: StdMutex::new(None),
            project: StdMutex::new(HashMap::new()),
            run_locks: StdMutex::new(HashMap::new()),
        }
    }

    pub fn global_path(&self) -> &Path {
        &self.global_path
    }

    pub fn project_path(root: &Path) -> PathBuf {
        root.join(".maestro").join(HOOKS_FILE_NAME)
    }

    /// 收集某事件的全部生效 hook（全局先于项目；项目层仅在信任后装载）。
    /// 返回 `(source_label, HookDef)` 列表，source 供审计与 UI 归因。
    fn matching(
        &self,
        event: HookEvent,
        workspace: Option<&Path>,
        project_trusted: bool,
        tool: Option<&str>,
    ) -> Vec<(String, HookDef)> {
        let mut out = Vec::new();
        let mut collect = |path: &Path, cache: &mut Option<CachedFile>, source: &str| {
            let stale = cache.as_ref().is_none_or(|c| !c.fresh(path));
            if stale {
                *cache = Some(load_file(path));
            }
            if let Some(cached) = cache.as_ref() {
                if let Some(defs) = cached.file.hooks.get(event.as_str()) {
                    for def in defs {
                        if def.disabled {
                            continue;
                        }
                        if let Some(tool_name) = tool {
                            // matcher 缺省=全匹配；非法正则按不命中处理（fail-open
                            // 语义在文件级，单条坏 matcher 不应波及其他 hook）。
                            if let Some(pattern) = def.matcher.as_deref() {
                                let matched = regex_lite_match(pattern, tool_name);
                                if !matched {
                                    continue;
                                }
                            }
                        }
                        out.push((source.to_string(), def.clone()));
                    }
                }
            }
        };
        let global_path = self.global_path.clone();
        let mut global = self.global.lock().unwrap();
        collect(&global_path, &mut global, "global");
        drop(global);
        if project_trusted {
            if let Some(root) = workspace {
                let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
                let path = Self::project_path(&canonical);
                let mut projects = self.project.lock().unwrap();
                let cache = projects.entry(canonical).or_insert_with(|| load_file(&path));
                if !cache.fresh(&path) {
                    *cache = load_file(&path);
                }
                if let Some(defs) = cache.file.hooks.get(event.as_str()) {
                    for def in defs {
                        if def.disabled {
                            continue;
                        }
                        if let Some(tool_name) = tool {
                            if let Some(pattern) = def.matcher.as_deref() {
                                if !regex_lite_match(pattern, tool_name) {
                                    continue;
                                }
                            }
                        }
                        out.push(("project".to_string(), def.clone()));
                    }
                }
            }
        }
        out
    }

    /// 求值一个生命周期事件：串行执行匹配 hooks 并合并裁决。
    /// 调用方负责审计（返回的 audit_lines 是落库素材）。
    pub async fn evaluate(
        &self,
        event: HookEvent,
        input: &HookInput,
        project_trusted: bool,
        extra_envs: &[(String, String)],
    ) -> HookVerdict {
        let workspace = if input.workspace.is_empty() {
            None
        } else {
            Some(Path::new(&input.workspace))
        };
        let hooks = self.matching(event, workspace, project_trusted, input.tool.as_deref());
        let mut verdict = HookVerdict::default();
        if hooks.is_empty() {
            return verdict;
        }
        // run 级串行：同一 run 的 hook 不并发（保序可预期），跨 run 不互斥。
        // Arc 拷贝后释放表锁再 await——std Mutex guard 不能跨 await 持有。
        let run_lock = input.run_id.map(|id| {
            let mut locks = self.run_locks.lock().unwrap();
            locks
                .entry(id)
                .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        });
        // guard 借用 run_lock 内的 Arc——必须经 as_ref 保外层所有权存活到底。
        let _run_guard = if let Some(lock) = run_lock.as_ref() {
            Some(lock.lock().await)
        } else {
            None
        };

        let stdin_json = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string());
        let cwd = workspace.unwrap_or_else(|| Path::new("."));
        for (source, def) in hooks {
            if verdict.blocked() {
                verdict
                    .audit_lines
                    .push(format!("{source} `{}` → 短路跳过（前序阻断）", def.command));
                continue;
            }
            let mut envs: Vec<(String, String)> = vec![
                ("MAESTRO_EVENT".into(), event.as_str().into()),
                ("MAESTRO_SESSION_ID".into(), input.session_id.to_string()),
                (
                    "MAESTRO_RUN_ID".into(),
                    input.run_id.map(|id| id.to_string()).unwrap_or_default(),
                ),
                ("MAESTRO_TOOL".into(), input.tool.clone().unwrap_or_default()),
                ("MAESTRO_WORKSPACE".into(), input.workspace.clone()),
            ];
            envs.extend(extra_envs.iter().cloned());
            let timeout = Duration::from_secs(
                def.timeout
                    .unwrap_or(DEFAULT_TIMEOUT_SECS)
                    .clamp(1, MAX_TIMEOUT_SECS),
            );
            let started = Instant::now();
            let outcome = run_hook_command(cwd, &def.command, &stdin_json, &envs, timeout).await;
            let elapsed = started.elapsed().as_millis() as u64;
            match outcome {
                Ok(output) => {
                    verdict.audit_lines.push(format!(
                        "{source} `{}` → exit {} ({}ms){}",
                        def.command,
                        output.code,
                        elapsed,
                        if output.timed_out { " [超时]" } else { "" }
                    ));
                    if output.timed_out {
                        // 超时 fail-open：不阻断、不注入，只留审计。
                        continue;
                    }
                    let decision = parse_stdout_decision(&output.stdout);
                    if output.code == 2 {
                        // exit 2：stderr 作阻断原因回灌模型。
                        let reason = if output.stderr.trim().is_empty() {
                            format!("hook `{}` 阻断（exit 2，无 stderr 说明）", def.command)
                        } else {
                            truncate(output.stderr.trim(), MAX_NOTE_CHARS)
                        };
                        verdict.block_reason = Some(reason);
                        continue;
                    }
                    if output.code != 0 {
                        // 其他非零退出：fail-open，stderr 也不回灌（失败 hook 的
                        // 报错噪声不应污染模型上下文），审计已留证。
                        continue;
                    }
                    if let Some(block) = decision.block {
                        verdict.block_reason = Some(truncate(&block, MAX_NOTE_CHARS));
                        continue;
                    }
                    if let Some(ctx) = decision.additional_context {
                        verdict.contexts.push(truncate(&ctx, MAX_CONTEXT_CHARS));
                    } else if !decision.consumed_json
                        && matches!(event, HookEvent::UserPromptSubmit | HookEvent::SessionStart)
                        && !output.stdout.trim().is_empty()
                    {
                        // 注入类事件的最简契约：纯 stdout 直接作为上下文。
                        verdict
                            .contexts
                            .push(truncate(output.stdout.trim(), MAX_CONTEXT_CHARS));
                    }
                    // PostToolUse 的 stderr 无论退出码都回灌（exit 0 到达这里）。
                    if event == HookEvent::PostToolUse && !output.stderr.trim().is_empty() {
                        verdict
                            .notes
                            .push(truncate(output.stderr.trim(), MAX_NOTE_CHARS));
                    }
                }
                Err(reason) => {
                    verdict
                        .audit_lines
                        .push(format!("{source} `{}` → 启动失败：{reason}", def.command));
                }
            }
        }
        verdict
    }

    /// run 终结时清理串行锁条目，避免长跑应用泄漏。
    pub fn drop_run(&self, run_id: i64) {
        self.run_locks.lock().unwrap().remove(&run_id);
    }

    /// UI 状态：全局 + 指定工作区的文件装载情况。
    pub fn file_status(
        &self,
        project_root: Option<&Path>,
        project_trusted: bool,
    ) -> Vec<HooksFileStatus> {
        let mut out = Vec::new();
        let global = load_file(&self.global_path);
        out.push(HooksFileStatus {
            path: self.global_path.to_string_lossy().to_string(),
            exists: self.global_path.is_file(),
            hook_count: count_hooks(&global.file),
            error: global.error,
            skipped_untrusted: false,
        });
        if let Some(root) = project_root {
            let path = Self::project_path(root);
            let exists = path.is_file();
            if project_trusted {
                let loaded = load_file(&path);
                out.push(HooksFileStatus {
                    path: path.to_string_lossy().to_string(),
                    exists,
                    hook_count: count_hooks(&loaded.file),
                    error: loaded.error,
                    skipped_untrusted: false,
                });
            } else {
                out.push(HooksFileStatus {
                    path: path.to_string_lossy().to_string(),
                    exists,
                    hook_count: 0,
                    error: None,
                    skipped_untrusted: exists,
                });
            }
        }
        out
    }

    /// 读取某文件的全量规则（编辑器投影用）。
    pub fn read_rules(&self, global: bool, project_root: Option<&Path>) -> AppResult<HooksFile> {
        let path = if global {
            self.global_path.clone()
        } else {
            let root = project_root.ok_or("无活动工作区")?;
            Self::project_path(root)
        };
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<HooksFile>(&text)
                .map_err(|reason| format!("hooks 文件解析失败：{reason}")),
            Err(_) => Ok(HooksFile::default()),
        }
    }

    /// 写回某文件（编辑器保存）；父目录按需创建。
    pub fn write_rules(
        &self,
        global: bool,
        project_root: Option<&Path>,
        file: &HooksFile,
    ) -> AppResult<()> {
        let path = if global {
            self.global_path.clone()
        } else {
            let root = project_root.ok_or("无活动工作区")?;
            Self::project_path(root)
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|_| "无法创建 .maestro 目录")?;
        }
        let text = serde_json::to_string_pretty(file).map_err(|_| "序列化失败")?;
        fs::write(&path, text).map_err(|_| "写入 hooks 文件失败")?;
        Ok(())
    }
}

fn count_hooks(file: &HooksFile) -> usize {
    file.hooks.values().map(Vec::len).sum()
}

/// 轻量正则匹配——优先 regex-lite 语义子集：本项目未引 regex 重依赖时，
/// 用极简实现覆盖常用模式（`a|b` 分支、`*` 通配、字面量）。完整正则语义
/// 由显式依赖兜底；这里先查 regex 是否已在依赖树。
fn regex_lite_match(pattern: &str, text: &str) -> bool {
    match regex::Regex::new(pattern) {
        Ok(re) => re.is_match(text),
        Err(_) => false,
    }
}

/// 合成输入试跑（编辑器「测试运行」）：不经分层装载，直接执行给定命令。
pub async fn test_run_hook(
    workspace: Option<&Path>,
    command: &str,
    stdin_json: &str,
    timeout_secs: Option<u64>,
) -> AppResult<HookRunReport> {
    let cwd = workspace
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let timeout = Duration::from_secs(
        timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS),
    );
    let started = Instant::now();
    let output = run_hook_command(&cwd, command, stdin_json, &[], timeout).await?;
    Ok(HookRunReport {
        command: command.to_string(),
        code: output.code,
        stdout: output.stdout,
        stderr: output.stderr,
        timed_out: output.timed_out,
        duration_ms: started.elapsed().as_millis() as u64,
        source: "test".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(event: &str) -> HookInput {
        HookInput {
            event: event.into(),
            session_id: 1,
            run_id: Some(7),
            tool: Some("write_file".into()),
            tool_input: Some("{\"path\":\"a.txt\"}".into()),
            output: None,
            prompt: None,
            workspace: String::new(),
            mode: "code".into(),
        }
    }

    fn engine_with_global(json: &str) -> (tempfile::TempDir, HookEngine) {
        let dir = tempfile::tempdir().unwrap();
        let maestro = dir.path().join("maestro");
        fs::create_dir_all(&maestro).unwrap();
        if !json.is_empty() {
            fs::write(maestro.join(HOOKS_FILE_NAME), json).unwrap();
        }
        let engine = HookEngine::new(&maestro);
        (dir, engine)
    }

    #[test]
    fn parse_hooks_file_and_counts() {
        let file: HooksFile = serde_json::from_str(
            r#"{"hooks":{"PostToolUse":[{"matcher":"write_file","command":"fmt"}],"Stop":[{"command":"check"}]}}"#,
        )
        .unwrap();
        assert_eq!(count_hooks(&file), 2);
        assert_eq!(file.hooks["PostToolUse"][0].command, "fmt");
    }

    #[test]
    fn malformed_file_surfaces_error_not_panic() {
        let (_dir, engine) = engine_with_global("{not json");
        let status = engine.file_status(None, false);
        assert!(status[0].exists);
        assert!(status[0].error.is_some());
        assert_eq!(status[0].hook_count, 0);
    }

    #[test]
    fn stdout_decision_parsing() {
        let decision = parse_stdout_decision("{\"additionalContext\":\"hello\"}\nrest");
        assert_eq!(decision.additional_context.as_deref(), Some("hello"));
        assert!(decision.block.is_none());
        let block = parse_stdout_decision("{\"decision\":\"block\",\"reason\":\"no\"}");
        assert_eq!(block.block.as_deref(), Some("no"));
        let plain = parse_stdout_decision("plain output");
        assert!(!plain.consumed_json);
    }

    #[tokio::test]
    async fn exit_two_blocks_with_stderr_reason() {
        let (_dir, engine) = engine_with_global(
            r#"{"hooks":{"PreToolUse":[{"command":"echo deny-reason 1>&2 & exit 2"}]}}"#,
        );
        let verdict = engine
            .evaluate(HookEvent::PreToolUse, &input("PreToolUse"), false, &[])
            .await;
        assert!(verdict.blocked());
        assert!(verdict.block_reason.unwrap().contains("deny-reason"));
    }

    #[tokio::test]
    async fn json_additional_context_is_injected() {
        let (_dir, engine) = engine_with_global(
            r#"{"hooks":{"PreToolUse":[{"command":"echo {\"additionalContext\":\"injected-ctx\"}"}]}}"#,
        );
        let verdict = engine
            .evaluate(HookEvent::PreToolUse, &input("PreToolUse"), false, &[])
            .await;
        assert!(!verdict.blocked());
        assert_eq!(verdict.contexts, vec!["injected-ctx".to_string()]);
    }

    #[tokio::test]
    async fn plain_stdout_injects_for_prompt_and_session_events() {
        let (_dir, engine) = engine_with_global(
            r#"{"hooks":{"SessionStart":[{"command":"echo session-context-output"}]}}"#,
        );
        let verdict = engine
            .evaluate(HookEvent::SessionStart, &input("SessionStart"), false, &[])
            .await;
        assert!(verdict.contexts.iter().any(|c| c.contains("session-context-output")));
    }

    #[tokio::test]
    async fn nonzero_exit_other_than_two_is_fail_open() {
        let (_dir, engine) = engine_with_global(
            r#"{"hooks":{"PreToolUse":[{"command":"exit 5"}]}}"#,
        );
        let verdict = engine
            .evaluate(HookEvent::PreToolUse, &input("PreToolUse"), false, &[])
            .await;
        assert!(!verdict.blocked());
        assert!(verdict.contexts.is_empty());
        assert!(!verdict.audit_lines.is_empty());
    }

    #[tokio::test]
    async fn timeout_is_fail_open_and_audited() {
        let (_dir, engine) = engine_with_global(
            r#"{"hooks":{"PreToolUse":[{"command":"ping -n 5 127.0.0.1 >nul","timeout":1}]}}"#,
        );
        let verdict = engine
            .evaluate(HookEvent::PreToolUse, &input("PreToolUse"), false, &[])
            .await;
        assert!(!verdict.blocked());
        assert!(verdict.audit_lines.iter().any(|l| l.contains("超时")));
    }

    #[tokio::test]
    async fn matcher_filters_tool_names() {
        let (_dir, engine) = engine_with_global(
            r#"{"hooks":{"PreToolUse":[
                {"matcher":"run_command","command":"echo deny-x 1>&2 & exit 2"},
                {"matcher":"write_file|apply_patch","command":"echo deny-y 1>&2 & exit 2"}
            ]}}"#,
        );
        // input.tool = write_file：第一条不命中被跳过，第二条命中阻断。
        let verdict = engine
            .evaluate(HookEvent::PreToolUse, &input("PreToolUse"), false, &[])
            .await;
        assert!(verdict.blocked());
        assert!(verdict.block_reason.unwrap().contains("deny-y"));
    }

    #[tokio::test]
    async fn disabled_hooks_are_skipped() {
        let (_dir, engine) = engine_with_global(
            r#"{"hooks":{"PreToolUse":[{"command":"echo deny 1>&2 & exit 2","disabled":true}]}}"#,
        );
        let verdict = engine
            .evaluate(HookEvent::PreToolUse, &input("PreToolUse"), false, &[])
            .await;
        assert!(!verdict.blocked());
    }

    #[tokio::test]
    async fn first_block_short_circuits_later_hooks() {
        let (_dir, engine) = engine_with_global(
            r#"{"hooks":{"PreToolUse":[
                {"command":"echo first 1>&2 & exit 2"},
                {"command":"echo second-should-not-run"}
            ]}}"#,
        );
        let verdict = engine
            .evaluate(HookEvent::PreToolUse, &input("PreToolUse"), false, &[])
            .await;
        assert!(verdict.blocked());
        assert!(verdict.audit_lines.iter().any(|l| l.contains("短路跳过")));
    }

    #[tokio::test]
    async fn stdin_json_contract_reaches_hook() {
        // stdin 契约验证走 stderr+exit 2 通道：stdout 注入会把回显的事件 JSON
        // 本身误作决策文档（首行 `{` 即 JSON 决策语义，正确行为），而 stderr
        // 永不解析——hook 把 stdin 拷到 stderr 再 exit 2，阻断原因里出现事件
        // 字段即证明 stdin 原样送达。
        let (_dir, engine) = engine_with_global(
            r#"{"hooks":{"PreToolUse":[{"command":"more 1>&2 & exit 2"}]}}"#,
        );
        let verdict = engine
            .evaluate(HookEvent::PreToolUse, &input("PreToolUse"), false, &[])
            .await;
        assert!(verdict.blocked());
        let reason = verdict.block_reason.unwrap_or_default();
        assert!(
            reason.contains("PreToolUse") && reason.contains("write_file"),
            "stdin JSON 应原样送达 hook：{reason}"
        );
    }

    #[test]
    fn project_hooks_skipped_when_untrusted() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        fs::create_dir_all(workspace.join(".maestro")).unwrap();
        fs::write(
            workspace.join(".maestro").join(HOOKS_FILE_NAME),
            r#"{"hooks":{"Stop":[{"command":"x"}]}}"#,
        )
        .unwrap();
        let maestro = dir.path().join("maestro");
        fs::create_dir_all(&maestro).unwrap();
        let engine = HookEngine::new(&maestro);
        // 未信任：项目文件存在但 skipped_untrusted，且不参与装载。
        let status = engine.file_status(Some(&workspace), false);
        assert!(status[1].skipped_untrusted);
        assert_eq!(status[1].hook_count, 0);
        let matched = engine.matching(HookEvent::Stop, Some(&workspace), false, None);
        assert!(matched.is_empty());
        // 信任后：装载生效。
        let matched = engine.matching(HookEvent::Stop, Some(&workspace), true, None);
        assert_eq!(matched.len(), 1);
    }
}
