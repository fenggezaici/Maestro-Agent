//! Process execution adapter: the `run_command` tool body. Commands run
//! through the platform shell inside the workspace root with a hard timeout,
//! a bounded output budget and a killable process tree — the model never
//! controls cwd, lifetime, or limits.
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::watch,
    task::JoinHandle,
};

use crate::domain::AppResult;

pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_COMMAND_CHARS: usize = 4096;
/// Per-stream retention budget, split head+tail: the first HEAD_CAP bytes are
/// pinned, overflow rolls through a TAIL_CAP window. Test failures, compiler
/// errors and panic stacks all print at the END of a stream — a head-only cap
/// used to discard exactly the bytes the model needs to diagnose failure.
/// The pipes keep being drained past the cap so a chatty child can never
/// block, but retained memory stays bounded regardless of how much it prints.
const HEAD_CAP: usize = 32 * 1024;
const TAIL_CAP: usize = 32 * 1024;
const STREAM_CAP: usize = HEAD_CAP + TAIL_CAP;
/// How long a killed tree gets to close its pipes before the drain tasks are
/// abandoned. A grandchild that escaped the job can still hold them open.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// 输出落盘序列号：同一进程内文件名唯一（`exec-<unix>-<seq>-<stream>.log`）。
static SPILL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Head+tail bounded retention with optional spill-to-disk. Bytes arrive in
/// order; while under cap the render is contiguous, past cap the middle drops
/// out and the omission count is reported. On first overflow the complete
/// output so far is written to a spill file and every later chunk is appended
/// — the model gets a paging path (`read_file`) instead of a data hole.
/// Spill failure degrades to memory-only truncation; it never fails the drain.
struct CappedBuffer {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: u64,
    spill: Option<(std::fs::File, PathBuf)>,
}

impl CappedBuffer {
    fn new() -> Self {
        Self {
            head: Vec::new(),
            tail: Vec::new(),
            total: 0,
            spill: None,
        }
    }

    fn push(&mut self, bytes: &[u8], spill_dir: Option<&Path>, stream_label: &str) {
        self.total += bytes.len() as u64;
        if self.spill.is_none() && self.total as usize > STREAM_CAP {
            if let Some(dir) = spill_dir {
                self.open_spill(dir, stream_label);
            }
        }
        if let Some((file, _)) = self.spill.as_mut() {
            use std::io::Write;
            let _ = file.write_all(bytes);
        }
        let head_room = HEAD_CAP.saturating_sub(self.head.len());
        let (to_head, rest) = bytes.split_at(bytes.len().min(head_room));
        self.head.extend_from_slice(to_head);
        if !rest.is_empty() {
            self.tail.extend_from_slice(rest);
            if self.tail.len() > TAIL_CAP {
                let excess = self.tail.len() - TAIL_CAP;
                self.tail.drain(..excess);
            }
        }
    }

    /// First overflow: the file starts with everything received so far (head
    /// is complete, tail has not rolled yet at this point), later chunks are
    /// appended in `push` — so the file is the *complete* stream.
    fn open_spill(&mut self, dir: &Path, stream_label: &str) {
        use std::io::Write;
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        prune_old_spills(dir);
        let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let path = dir.join(format!(
            "exec-{}-{seq}-{stream_label}.log",
            crate::domain::unix_now()
        ));
        let Ok(mut file) = std::fs::File::create(&path) else {
            return;
        };
        let _ = file.write_all(&self.head);
        let _ = file.write_all(&self.tail);
        self.spill = Some((file, path));
    }

    /// Workspace-relative spill path for the model-facing note.
    fn spill_rel_path(&self) -> Option<String> {
        self.spill.as_ref().map(|(_, path)| {
            format!(
                ".maestro/tmp/{}",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("exec.log")
            )
        })
    }

    /// Render head+tail. Under cap the two are contiguous (the full stream);
    /// past cap a marker with the omitted byte count sits in the middle, plus
    /// the spill reference when the full output landed on disk.
    fn render(&self) -> String {
        let omitted = self
            .total
            .saturating_sub((self.head.len() + self.tail.len()) as u64);
        let head = String::from_utf8_lossy(&self.head);
        let tail = String::from_utf8_lossy(&self.tail);
        if omitted == 0 {
            return format!("{head}{tail}");
        }
        let mut note = format!("\n…[省略中间 {omitted} 字节]…\n");
        if let Some(rel) = self.spill_rel_path() {
            note = format!(
                "\n…[省略中间 {omitted} 字节；完整输出已写入 {rel}，可用 read_file 分页查看]…\n"
            );
        }
        format!("{head}{note}{tail}")
    }
}

/// `.maestro/tmp` inside the workspace — read-allowed for the model (`read_file`
/// paging), write-blocked only for model-facing write tools, so internal spill
/// files land in a place the agent can read back but not forge.
fn spill_dir(root: &Path) -> PathBuf {
    root.join(".maestro").join("tmp")
}

/// Best-effort housekeeping: spill logs older than 7 days are removed when a
/// new spill opens. Runs on overflow only, so quiet workspaces never pay.
fn prune_old_spills(dir: &Path) {
    let cutoff = crate::domain::unix_now()
        .saturating_sub(7 * 24 * 3600)
        .max(0) as u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("exec-") || !name.ends_with(".log") {
            continue;
        }
        let aged_out = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() < cutoff)
            .unwrap_or(false);
        if aged_out {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Execute `command` via the platform shell (`cmd /C` on Windows, `sh -c`
/// elsewhere) with cwd pinned to the workspace root. Used for commands that
/// were not allowlisted, i.e. after the user approved them.
pub async fn run_command(root: &Path, command: &str) -> AppResult<String> {
    run_command_with_cancel(root, command, COMMAND_TIMEOUT, None).await
}

pub async fn run_command_with_timeout(
    root: &Path,
    command: &str,
    timeout: Duration,
) -> AppResult<String> {
    run_command_with_cancel(root, command, timeout, None).await
}

/// Same as [`run_command`], but the caller may cancel the command mid-flight.
/// On timeout or cancellation the whole process tree is terminated, the pipes
/// are drained for at most [`DRAIN_GRACE`], then the drain tasks are abandoned.
pub async fn run_command_with_cancel(
    root: &Path,
    command: &str,
    timeout: Duration,
    cancel: Option<watch::Receiver<bool>>,
) -> AppResult<String> {
    let command = command.trim();
    if command.is_empty() || command.len() > MAX_COMMAND_CHARS {
        return Err("命令为空或超过 4096 字符限制".into());
    }
    let cwd = root
        .canonicalize()
        .map_err(|_| "工作区不可用".to_string())?;
    let process = if cfg!(windows) {
        let mut process = Command::new("cmd");
        process.args(["/C", command]);
        process
    } else {
        let mut process = Command::new("sh");
        process.args(["-c", command]);
        process
    };
    let runner = if cfg!(windows) { "cmd /C" } else { "sh -c" };
    spawn_and_collect(
        process,
        &cwd,
        timeout,
        cancel,
        "无法启动 shell 进程",
        runner,
    )
    .await
}

/// Run an already-allowlisted program directly — no shell, so no quoting,
/// expansion or compound-command semantics apply. `program` must be an
/// absolute path resolved through [`resolve_program`].
pub async fn run_program(
    root: &Path,
    program: &Path,
    args: &[String],
    timeout: Duration,
    cancel: Option<watch::Receiver<bool>>,
) -> AppResult<String> {
    let cwd = root
        .canonicalize()
        .map_err(|_| "工作区不可用".to_string())?;
    let mut process = Command::new(program);
    process.args(hardened_git_args(program, args));
    apply_git_env(&mut process, program);
    spawn_and_collect(
        process,
        &cwd,
        timeout,
        cancel,
        "无法启动命令",
        "direct argv",
    )
    .await
}

fn is_git(program: &Path) -> bool {
    program
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("git"))
}

/// git would otherwise spawn a pager and refresh the index; both would make
/// a "read-only" command write or block.
fn apply_git_env(process: &mut Command, program: &Path) {
    if is_git(program) {
        process
            .env("GIT_PAGER", "cat")
            .env("PAGER", "cat")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0");
    }
}

/// 仓库 `.git/config` 可把 `core.fsmonitor` 配成一个 hook 命令，git 扫描工作
/// 区时会拉起它——即使 `git status` 这类白名单只读命令也不例外。CLI `-c` 优先
/// 级高于仓库配置，且模型无法经白名单传入 `-c`（`git_args` 拒收一切非良性全局
/// 选项），所以在 argv 最前注入该覆盖可收口此执行面而不给命令行任何新影响。
fn hardened_git_args(program: &Path, args: &[String]) -> Vec<String> {
    if is_git(program) {
        let mut hardened = Vec::with_capacity(args.len() + 2);
        hardened.push("-c".to_string());
        hardened.push("core.fsmonitor=false".to_string());
        hardened.extend(args.iter().cloned());
        hardened
    } else {
        args.to_vec()
    }
}

/// Execute an allowlisted read-only pipeline: direct argv processes chained
/// stdout→stdin through real pipe fds — never a shell anywhere. Large upstream
/// output streams through instead of hitting memory caps, and a `head`-style
/// terminator backpressures the chain exactly like a shell pipeline.
pub async fn run_pipeline(
    root: &Path,
    segments: &[(PathBuf, Vec<String>)],
    timeout: Duration,
    cancel: Option<watch::Receiver<bool>>,
) -> AppResult<String> {
    let cwd = root
        .canonicalize()
        .map_err(|_| "工作区不可用".to_string())?;
    if segments.is_empty() {
        return Err("空管道".into());
    }
    let mut children: Vec<Child> = Vec::with_capacity(segments.len());
    let mut trees = Vec::new();
    let mut stderr_tasks = Vec::new();
    let mut prev_stdout: Option<tokio::process::ChildStdout> = None;
    let mut names: Vec<String> = Vec::new();
    for (program, args) in segments {
        let mut process = Command::new(program);
        process.args(hardened_git_args(program, args));
        apply_git_env(&mut process, program);
        names.push(format!(
            "{} {}",
            program.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
            args.join(" ")
        ));
        let stdin = match prev_stdout.take() {
            Some(stdout) => {
                let stdout: std::process::Stdio = stdout
                    .try_into()
                    .map_err(|_| "无法接管管道输出".to_string())?;
                stdout
            }
            None => std::process::Stdio::null(),
        };
        let mut child = process
            .current_dir(&cwd)
            .stdin(stdin)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| format!("无法启动命令：{}", program.display()))?;
        prev_stdout = child.stdout.take();
        if let Some(stderr) = child.stderr.take() {
            stderr_tasks.push(tokio::spawn(drain_capped(
                stderr,
                spill_dir(&cwd),
                "stderr",
            )));
        }
        trees.push(ProcessTree::attach(&child));
        children.push(child);
    }
    let stdout_pipe = prev_stdout.ok_or("无法获取 stdout")?;
    let stdout_task = tokio::spawn(drain_capped(stdout_pipe, spill_dir(&cwd), "stdout"));

    // 等全部子进程退出；timeout/cancel 时整链回收。select 取消等待 future 不
    // 会 drop Child（在 vec 里），必须显式逐段 terminate。
    let wait_all = async {
        let mut codes = Vec::new();
        for child in children.iter_mut() {
            codes.push(child.wait().await);
        }
        codes
    };
    let mut cancel = cancel;
    enum PipeEnd {
        Exited(Vec<std::io::Result<std::process::ExitStatus>>),
        TimedOut,
        Cancelled,
    }
    let end = tokio::select! {
        codes = wait_all => PipeEnd::Exited(codes),
        () = tokio::time::sleep(timeout) => PipeEnd::TimedOut,
        () = wait_for_cancel(cancel.as_mut()) => PipeEnd::Cancelled,
    };
    if !matches!(end, PipeEnd::Exited(_)) {
        for (tree, child) in trees.iter_mut().zip(children.iter_mut()) {
            tree.terminate(child);
            let _ = child.wait().await;
        }
        let _ = join_drain(stdout_task).await;
        for task in stderr_tasks {
            let _ = join_drain(task).await;
        }
        return Err(match end {
            PipeEnd::TimedOut => format!("命令执行超时（{}s），已终止", timeout.as_secs()),
            _ => "命令已取消".into(),
        });
    }
    let PipeEnd::Exited(results) = end else {
        unreachable!()
    };
    let stdout = join_drain(stdout_task).await;
    // 各段 stderr 各自 head+tail 保留（必要时各自落盘）——拼接渲染文本，
    // 段间边界对诊断不重要，保留尾部错误才是关键。
    let mut stderr_all = String::new();
    for task in stderr_tasks {
        stderr_all.push_str(&join_drain(task).await.render());
    }
    let mut failures = Vec::new();
    for (index, status) in results.iter().enumerate() {
        let code = status.as_ref().ok().and_then(|s| s.code()).unwrap_or(-1);
        if code != 0 {
            failures.push(format!(
                "第 {} 段（{}）退出码 {}",
                index + 1,
                names[index],
                code
            ));
        }
    }
    let last_code = results
        .last()
        .and_then(|s| s.as_ref().ok())
        .and_then(|s| s.code())
        .unwrap_or(-1);
    let mut text = format!("【命令已执行｜runner=direct argv pipeline】exit code {last_code}");
    if !failures.is_empty() {
        text.push_str(&format!("（{}）", failures.join("；")));
    }
    append_stream(&mut text, "stdout", &stdout.render());
    append_stream(&mut text, "stderr", &stderr_all);
    Ok(text)
}

/// Resolve a bare program name through `PATH`, never through the current
/// directory and never to a file inside the workspace: a repository that drops
/// a `git.exe` next to its sources must not be able to hijack the allowlist.
pub fn resolve_program(name: &str, path: &OsStr, workspace_root: &Path) -> Option<PathBuf> {
    let root = workspace_root.canonicalize().ok()?;
    for dir in std::env::split_paths(path) {
        if dir.as_os_str().is_empty() {
            // An empty PATH entry means "current directory" on Windows.
            continue;
        }
        for candidate_name in program_candidates(name) {
            let candidate = dir.join(candidate_name);
            if !candidate.is_file() {
                continue;
            }
            let Ok(resolved) = candidate.canonicalize() else {
                continue;
            };
            if resolved.starts_with(&root) {
                continue;
            }
            return Some(resolved);
        }
    }
    None
}

/// Convenience wrapper that reads the process `PATH`. On Windows a plain Git
/// install puts only `Git\cmd` on PATH while the unix tools live in
/// `Git\usr\bin` — fall back to scanning the well-known install roots so
/// `ls`/`wc`/`sort` resolve for the typical user.
pub fn resolve_in_path(name: &str, workspace_root: &Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PATH") {
        if let Some(found) = resolve_program(name, &path, workspace_root) {
            return Some(found);
        }
    }
    #[cfg(windows)]
    {
        let mut extra = std::ffi::OsString::new();
        for base in [
            std::env::var_os("ProgramFiles"),
            std::env::var_os("ProgramFiles(x86)"),
        ]
        .into_iter()
        .flatten()
        {
            let candidate = Path::new(&base).join("Git").join("usr").join("bin");
            if candidate.is_dir() {
                if !extra.is_empty() {
                    extra.push(";");
                }
                extra.push(candidate.as_os_str());
            }
        }
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            let candidate = Path::new(&base)
                .join("Programs")
                .join("Git")
                .join("usr")
                .join("bin");
            if candidate.is_dir() {
                if !extra.is_empty() {
                    extra.push(";");
                }
                extra.push(candidate.as_os_str());
            }
        }
        if !extra.is_empty() {
            return resolve_program(name, &extra, workspace_root);
        }
    }
    None
}

fn program_candidates(name: &str) -> Vec<String> {
    if cfg!(windows) {
        vec![format!("{name}.exe"), name.to_string()]
    } else {
        vec![name.to_string()]
    }
}

async fn spawn_and_collect(
    mut process: Command,
    cwd: &Path,
    timeout: Duration,
    cancel: Option<watch::Receiver<bool>>,
    spawn_error: &str,
    runner: &str,
) -> AppResult<String> {
    let mut child = process
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| spawn_error.to_string())?;
    let stdout_pipe = child.stdout.take().ok_or("无法获取 stdout")?;
    let stderr_pipe = child.stderr.take().ok_or("无法获取 stderr")?;
    let mut tree = ProcessTree::attach(&child);
    // Drain concurrently so a chatty child cannot deadlock on a full pipe
    // buffer; retention is head+tail bounded, overflow spills to disk.
    let spill = spill_dir(cwd);
    let stdout_task = tokio::spawn(drain_capped(stdout_pipe, spill.clone(), "stdout"));
    let stderr_task = tokio::spawn(drain_capped(stderr_pipe, spill, "stderr"));

    let mut cancel = cancel;
    let end = tokio::select! {
        status = child.wait() => End::Exited(status),
        () = tokio::time::sleep(timeout) => End::TimedOut,
        () = wait_for_cancel(cancel.as_mut()) => End::Cancelled,
    };

    match end {
        End::Exited(Ok(status)) => {
            let code = status.code().unwrap_or(-1);
            let stdout = join_drain(stdout_task).await;
            let stderr = join_drain(stderr_task).await;
            let mut text = format!("【命令已执行｜runner={runner}】exit code {code}");
            append_stream(&mut text, "stdout", &stdout.render());
            append_stream(&mut text, "stderr", &stderr.render());
            Ok(text)
        }
        End::Exited(Err(_)) => {
            tree.terminate(&mut child);
            let _ = child.wait().await;
            Err("无法读取命令输出".into())
        }
        End::TimedOut => {
            tree.terminate(&mut child);
            let _ = child.wait().await;
            let _ = join_drain(stdout_task).await;
            let _ = join_drain(stderr_task).await;
            Err(format!("命令执行超时（{}s），已终止", timeout.as_secs()))
        }
        End::Cancelled => {
            tree.terminate(&mut child);
            let _ = child.wait().await;
            let _ = join_drain(stdout_task).await;
            let _ = join_drain(stderr_task).await;
            Err("命令已取消".into())
        }
    }
}

enum End {
    Exited(std::io::Result<std::process::ExitStatus>),
    TimedOut,
    Cancelled,
}

/// Structured result of a lifecycle-hook command: unlike `run_command` (which
/// renders one model-facing blob), hooks need the raw exit code and separated
/// streams — exit 2 is a blocking verdict, stdout may carry a JSON decision,
/// stderr is model feedback.
pub struct HookOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// Execute a lifecycle-hook shell command: JSON event context arrives on
/// stdin (Claude Code contract), `MAESTRO_*` env vars expose the same facts
/// for one-liner scripts. Timeout terminates the process tree and reports
/// `timed_out` instead of erroring — the hooks engine decides fail-open.
pub async fn run_hook_command(
    root: &Path,
    command: &str,
    stdin_payload: &str,
    envs: &[(String, String)],
    timeout: Duration,
) -> AppResult<HookOutput> {
    let command = command.trim();
    if command.is_empty() || command.len() > MAX_COMMAND_CHARS {
        return Err("hook 命令为空或超过长度限制".into());
    }
    let cwd = root
        .canonicalize()
        .map_err(|_| "工作区不可用".to_string())?;
    let process = if cfg!(windows) {
        // cmd /C 把剩余命令行原样当作命令执行——不能用 MSVCRT 转义的 args
        // 拼接（含引号的命令会被加上 cmd 不认识的 `\"` 反斜杠）。raw_arg
        // 逐字传递，echo JSON、带引号路径等用户脚本才能按预期工作。
        let mut process = Command::new("cmd");
        process.arg("/C").raw_arg(command);
        process
    } else {
        let mut process = Command::new("sh");
        process.args(["-c", command]);
        process
    };
    run_hook_process(process, &cwd, stdin_payload, envs, timeout).await
}

async fn run_hook_process(
    mut process: Command,
    cwd: &Path,
    stdin_payload: &str,
    envs: &[(String, String)],
    timeout: Duration,
) -> AppResult<HookOutput> {
    use tokio::io::AsyncWriteExt;
    for (key, value) in envs {
        process.env(key, value);
    }
    let mut child = process
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "无法启动 hook 进程".to_string())?;
    let stdout_pipe = child.stdout.take().ok_or("无法获取 stdout")?;
    let stderr_pipe = child.stderr.take().ok_or("无法获取 stderr")?;
    let mut tree = ProcessTree::attach(&child);
    let spill = spill_dir(cwd);
    let stdout_task = tokio::spawn(drain_capped(stdout_pipe, spill.clone(), "stdout"));
    let stderr_task = tokio::spawn(drain_capped(stderr_pipe, spill, "stderr"));
    // Feed the JSON payload on a side task: a hook that never reads stdin
    // must not deadlock the writer on a full pipe buffer.
    let mut stdin_pipe = child.stdin.take();
    let payload = stdin_payload.to_string();
    let stdin_task = tokio::spawn(async move {
        if let Some(pipe) = stdin_pipe.as_mut() {
            let _ = pipe.write_all(payload.as_bytes()).await;
            let _ = pipe.shutdown().await;
        }
    });

    let end = tokio::select! {
        status = child.wait() => End::Exited(status),
        () = tokio::time::sleep(timeout) => End::TimedOut,
    };
    let timed_out = matches!(end, End::TimedOut);
    if timed_out {
        tree.terminate(&mut child);
        let _ = child.wait().await;
    }
    let _ = stdin_task.await;
    let stdout = join_drain(stdout_task).await;
    let stderr = join_drain(stderr_task).await;
    match end {
        End::Exited(Ok(status)) => Ok(HookOutput {
            code: status.code().unwrap_or(-1),
            stdout: stdout.render(),
            stderr: stderr.render(),
            timed_out,
        }),
        End::Exited(Err(_)) => Err("无法读取 hook 输出".into()),
        End::TimedOut => Ok(HookOutput {
            code: -1,
            stdout: stdout.render(),
            stderr: stderr.render(),
            timed_out: true,
        }),
        End::Cancelled => unreachable!("hook 执行无取消通道"),
    }
}

/// A detached command: pipes drain into the shared bounded buffer, the
/// waiter task applies the same timeout/cancel/tree-kill semantics as the
/// foreground path, and `status` transitions to a terminal label exactly
/// once (`exited:<code>` / `timeout` / `cancelled` / `failed`).
pub struct BackgroundHandle {
    output: std::sync::Arc<std::sync::Mutex<CappedBuffer>>,
    pub status: std::sync::Arc<std::sync::Mutex<String>>,
    pub cancel: watch::Sender<bool>,
    /// 终态广播：waiter 写入退出标签时同时经此通道通知——router 的监控
    /// 任务据此把「后台任务完成」注入 agent 循环（模型不再靠轮询发现）。
    pub status_watch: watch::Receiver<String>,
}

impl BackgroundHandle {
    /// 当前输出的 head+tail 渲染（含截断标记与落盘引用）。
    pub fn render_output(&self) -> String {
        self.output.lock().unwrap().render()
    }

    /// 输出末尾 N 字符——完成注入只带尾部，模型需要全文时走 task_output/落盘。
    pub fn output_tail(&self, chars: usize) -> String {
        self.output_view().tail(chars)
    }

    /// 共享输出视图——router 的完成监控任务借此在任务终了后读取尾部，
    /// 无需持有 BackgroundHandle 本体（本体归 task_output/task_stop 所有）。
    pub fn output_view(&self) -> BgOutputView {
        BgOutputView {
            output: self.output.clone(),
        }
    }
}

/// 后台任务输出的只读视图（clone 廉价，内部 Arc 共享）。
pub struct BgOutputView {
    output: std::sync::Arc<std::sync::Mutex<CappedBuffer>>,
}

impl BgOutputView {
    pub fn render(&self) -> String {
        self.output.lock().unwrap().render()
    }

    pub fn tail(&self, chars: usize) -> String {
        let rendered = self.render();
        let skip = rendered.chars().count().saturating_sub(chars);
        rendered.chars().skip(skip).collect()
    }
}

/// Spawn `command` without awaiting it (ZCode `run_in_background`): returns a
/// handle for `task_output`/`task_stop`. The process tree is still bound to a
/// job object and killed on timeout/cancel — nothing escapes the sandbox.
pub fn spawn_background(
    root: &Path,
    command: &str,
    timeout: Duration,
) -> AppResult<BackgroundHandle> {
    let command = command.trim();
    if command.is_empty() || command.len() > MAX_COMMAND_CHARS {
        return Err("命令为空或超过 4096 字符限制".into());
    }
    let cwd = root
        .canonicalize()
        .map_err(|_| "工作区不可用".to_string())?;
    let mut process = if cfg!(windows) {
        let mut process = Command::new("cmd");
        process.args(["/C", command]);
        process
    } else {
        let mut process = Command::new("sh");
        process.args(["-c", command]);
        process
    };
    let mut child = process
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "无法启动 shell 进程".to_string())?;
    let stdout_pipe = child.stdout.take().ok_or("无法获取 stdout")?;
    let stderr_pipe = child.stderr.take().ok_or("无法获取 stderr")?;
    let mut tree = ProcessTree::attach(&child);
    let output = std::sync::Arc::new(std::sync::Mutex::new(CappedBuffer::new()));
    let status = std::sync::Arc::new(std::sync::Mutex::new("running".to_string()));
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let (status_tx, status_watch) = watch::channel("running".to_string());
    let spill = spill_dir(&cwd);
    let sink = output.clone();
    let spill_out = spill.clone();
    tokio::spawn(drain_labelled(stdout_pipe, "stdout", sink, spill_out));
    let sink = output.clone();
    tokio::spawn(drain_labelled(stderr_pipe, "stderr", sink, spill));
    let status_slot = status.clone();
    tokio::spawn(async move {
        let end = tokio::select! {
            result = child.wait() => End::Exited(result),
            () = tokio::time::sleep(timeout) => End::TimedOut,
            () = wait_for_cancel(Some(&mut cancel_rx)) => End::Cancelled,
        };
        let label = match end {
            End::Exited(Ok(status)) => {
                format!("exited:{}", status.code().unwrap_or(-1))
            }
            End::Exited(Err(_)) => "failed".to_string(),
            End::TimedOut => "timeout".to_string(),
            End::Cancelled => "cancelled".to_string(),
        };
        if !matches!(end, End::Exited(_)) {
            tree.terminate(&mut child);
            let _ = child.wait().await;
        }
        *status_slot.lock().unwrap() = label.clone();
        let _ = status_tx.send(label);
    });
    Ok(BackgroundHandle {
        output,
        status,
        cancel: cancel_tx,
        status_watch,
    })
}

/// Drain one stream into the shared buffer with a header once it produces
/// content; retention stays bounded so a chatty server cannot grow memory.
/// Drain one stream into the shared head+tail buffer with a header once it
/// produces content; retention stays bounded so a chatty server cannot grow
/// memory, and overflow spills to `.maestro/tmp` like the foreground path.
async fn drain_labelled<R>(
    mut pipe: R,
    label: &str,
    out: std::sync::Arc<std::sync::Mutex<CappedBuffer>>,
    spill: PathBuf,
) where
    R: AsyncReadExt + Unpin,
{
    let mut header_written = false;
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let mut guard = out.lock().unwrap();
                if !header_written {
                    guard.push(format!("--- {label} ---\n").as_bytes(), Some(&spill), label);
                    header_written = true;
                }
                guard.push(&buf[..read], Some(&spill), label);
            }
        }
    }
}

async fn wait_for_cancel(cancel: Option<&mut watch::Receiver<bool>>) {
    let Some(receiver) = cancel else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *receiver.borrow() {
            return;
        }
        if receiver.changed().await.is_err() {
            // Sender gone without a cancel request: never resolve.
            std::future::pending::<()>().await;
        }
    }
}

async fn drain_capped<R>(
    mut pipe: R,
    spill_dir: PathBuf,
    stream_label: &'static str,
) -> CappedBuffer
where
    R: AsyncReadExt + Unpin,
{
    let mut buffer = CappedBuffer::new();
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.push(&buf[..read], Some(&spill_dir), stream_label),
        }
    }
    buffer
}

async fn join_drain(mut task: JoinHandle<CappedBuffer>) -> CappedBuffer {
    tokio::select! {
        result = &mut task => result.unwrap_or_else(|_| CappedBuffer::new()),
        () = tokio::time::sleep(DRAIN_GRACE) => {
            task.abort();
            CappedBuffer::new()
        }
    }
}

fn append_stream(text: &mut String, label: &str, rendered: &str) {
    if rendered.trim().is_empty() {
        return;
    }
    text.push_str(&format!("\n--- {label} ---\n{rendered}"));
}

/// Windows job object bound to the spawned shell. Closing the last handle
/// terminates the whole tree, which is what `kill_on_drop` alone cannot do for
/// grandchildren. Attaching is best-effort: if any step fails we keep the
/// single-process kill and report the limitation through the same behaviour.
struct ProcessTree {
    #[cfg(windows)]
    job: Option<JobHandle>,
}

#[cfg(windows)]
struct JobHandle(windows_sys::Win32::Foundation::HANDLE);

// The job handle is only ever used from the task that owns the child; handing
// the raw pointer across threads is what tokio's spawn bound needs.
#[cfg(windows)]
unsafe impl Send for JobHandle {}

impl ProcessTree {
    #[cfg(windows)]
    fn attach(child: &tokio::process::Child) -> Self {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::{
                JobObjects::{
                    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                },
                Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE},
            },
        };
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Self { job: None };
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            let Some(pid) = child.id() else {
                CloseHandle(job);
                return Self { job: None };
            };
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if configured == 0 || process.is_null() {
                CloseHandle(job);
                if !process.is_null() {
                    CloseHandle(process);
                }
                return Self { job: None };
            }
            let assigned = AssignProcessToJobObject(job, process);
            CloseHandle(process);
            if assigned == 0 {
                CloseHandle(job);
                return Self { job: None };
            }
            Self {
                job: Some(JobHandle(job)),
            }
        }
    }

    #[cfg(not(windows))]
    fn attach(_child: &tokio::process::Child) -> Self {
        Self {}
    }

    fn terminate(&mut self, child: &mut tokio::process::Child) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            if let Some(job) = &self.job {
                unsafe {
                    TerminateJobObject(job.0, 1);
                }
                return;
            }
        }
        let _ = child.start_kill();
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(job.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_program_skips_the_workspace_and_empty_path_entries() {
        let base = tempfile::tempdir().unwrap();
        let bin = base.path().join("bin");
        let workspace = base.path().join("workspace");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let tool = if cfg!(windows) { "tool.exe" } else { "tool" };
        std::fs::write(bin.join(tool), b"x").unwrap();
        std::fs::write(workspace.join(tool), b"x").unwrap();

        // A workspace-local binary must never win, even when it is first in PATH.
        let path = std::env::join_paths([workspace.as_os_str(), bin.as_os_str()]).unwrap();
        assert_eq!(
            resolve_program("tool", &path, &workspace).unwrap(),
            bin.join(tool).canonicalize().unwrap()
        );

        let only_workspace = std::env::join_paths([workspace.as_os_str()]).unwrap();
        assert!(resolve_program("tool", &only_workspace, &workspace).is_none());

        // An empty PATH entry means "current directory" on Windows: skipped.
        let with_empty = std::env::join_paths([OsStr::new(""), bin.as_os_str()]).unwrap();
        assert!(resolve_program("tool", &with_empty, &workspace).is_some());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn run_program_runs_an_allowlisted_query_without_a_shell() {
        let root = tempfile::tempdir().unwrap();
        let program = resolve_in_path("where", root.path()).expect("where.exe must exist");
        let out = run_program(
            root.path(),
            &program,
            &["cmd".to_string()],
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        assert!(out.contains("exit code 0"), "{out}");
        assert!(out.to_lowercase().contains("cmd.exe"), "{out}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_program_passes_metacharacters_literally() {
        let root = tempfile::tempdir().unwrap();
        let out = run_program(
            root.path(),
            Path::new("/bin/echo"),
            &["a&b".to_string(), "c".to_string()],
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        assert!(out.contains("a&b c"), "{out}");
    }

    #[test]
    fn git_argv_is_hardened_against_repo_fsmonitor_hooks() {
        let git = if cfg!(windows) {
            Path::new("C:/Program Files/Git/cmd/git.exe")
        } else {
            Path::new("/usr/bin/git")
        };
        let hardened = hardened_git_args(git, &["status".to_string(), "--short".to_string()]);
        assert_eq!(
            hardened,
            vec!["-c", "core.fsmonitor=false", "status", "--short"],
            "CLI -c 必须在 argv 最前且先于子命令"
        );
        // 全局选项原样保留在注入之后（`--no-pager` 等良性前缀不影响注入位置）。
        let hardened = hardened_git_args(git, &["--no-pager".to_string(), "diff".to_string()]);
        assert_eq!(
            hardened,
            vec!["-c", "core.fsmonitor=false", "--no-pager", "diff"]
        );
        // 非 git 程序 argv 原样不动。
        let plain = hardened_git_args(Path::new("/bin/echo"), &["x".to_string()]);
        assert_eq!(plain, vec!["x"]);
    }

    #[tokio::test]
    async fn echo_runs_inside_the_workspace_and_reports_exit_code() {
        let root = tempfile::tempdir().unwrap();
        let out = run_command(root.path(), "echo hello-maestro")
            .await
            .unwrap();
        assert!(out.contains("exit code 0"), "{out}");
        assert!(out.contains("hello-maestro"), "{out}");
    }

    #[tokio::test]
    async fn nonzero_exit_is_reported_as_fact_not_success() {
        let root = tempfile::tempdir().unwrap();
        let out = run_command(root.path(), "exit 3").await.unwrap();
        assert!(out.contains("【命令已执行｜runner="), "{out}");
        assert!(out.contains("exit code 3"), "{out}");
    }

    #[tokio::test]
    async fn empty_or_oversized_commands_are_refused() {
        let root = tempfile::tempdir().unwrap();
        assert!(run_command(root.path(), "   ").await.is_err());
        assert!(run_command(root.path(), &"x".repeat(4097)).await.is_err());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn timeout_kills_the_child() {
        let root = tempfile::tempdir().unwrap();
        // ~9s of pings must die at the 500ms timeout.
        let result = run_command_with_timeout(
            root.path(),
            "ping -n 10 127.0.0.1",
            Duration::from_millis(500),
        )
        .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("超时"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_child() {
        let root = tempfile::tempdir().unwrap();
        let result =
            run_command_with_timeout(root.path(), "sleep 10", Duration::from_millis(500)).await;
        assert!(result.is_err());
    }

    #[test]
    fn capped_buffer_keeps_head_and_tail_and_counts_the_middle() {
        let mut buffer = CappedBuffer::new();
        // head 标记 + 中部填充 + tail 标记：三段可区分的内容
        let mut data = b"HEAD-START-".to_vec();
        data.extend(vec![b'x'; STREAM_CAP]);
        data.extend_from_slice(b"-TAIL-END");
        buffer.push(&data, None, "stdout");
        let rendered = buffer.render();
        assert!(
            rendered.starts_with("HEAD-START-"),
            "head pinned at the front"
        );
        assert!(
            rendered.ends_with("-TAIL-END"),
            "tail keeps the latest bytes"
        );
        assert!(
            rendered.contains("省略中间"),
            "omission marker present: {rendered}"
        );
        // 中部被丢弃的 'x' 计入省略量：总量 - (head + tail)
        let omitted = data.len() - (HEAD_CAP + TAIL_CAP);
        assert!(
            rendered.contains(&omitted.to_string()),
            "omitted byte count {omitted} in marker"
        );
    }

    #[test]
    fn capped_buffer_under_cap_renders_contiguously() {
        let mut buffer = CappedBuffer::new();
        buffer.push(b"hello ", None, "stdout");
        buffer.push(b"world", None, "stdout");
        assert_eq!(buffer.render(), "hello world");
    }

    #[test]
    fn capped_buffer_spills_full_output_to_disk() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".maestro").join("tmp");
        let mut buffer = CappedBuffer::new();
        let data = vec![b'y'; STREAM_CAP + 1_000];
        buffer.push(&data, Some(&dir), "stdout");
        let rendered = buffer.render();
        let rel = buffer
            .spill_rel_path()
            .expect("overflow must spill to disk");
        assert!(rendered.contains(&rel), "render references the spill file");
        assert!(
            rendered.contains("read_file"),
            "render tells the model how to page it"
        );
        let on_disk = std::fs::read(root.path().join(&rel)).unwrap();
        assert_eq!(on_disk.len(), data.len(), "spill holds the COMPLETE stream");
    }

    #[tokio::test]
    async fn output_beyond_the_cap_is_truncated_and_reported() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("big.txt"), "x".repeat(200_000)).unwrap();
        let command = if cfg!(windows) {
            "type big.txt"
        } else {
            "cat big.txt"
        };
        let out = run_command_with_timeout(root.path(), command, Duration::from_secs(30))
            .await
            .unwrap();
        assert!(out.contains("省略中间"), "{}", &out[..out.len().min(200)]);
        assert!(
            out.contains("完整输出已写入"),
            "spill reference present: {}",
            &out[..out.len().min(300)]
        );
        // head+tail 总量有界：远小于输入的 200K
        assert!(
            out.len() <= STREAM_CAP + 2048,
            "retained {} chars",
            out.len()
        );
    }

    #[tokio::test]
    async fn a_cancel_request_ends_the_command_immediately() {
        let root = tempfile::tempdir().unwrap();
        let (cancel, receiver) = watch::channel(false);
        let task = tokio::spawn({
            let root = root.path().to_path_buf();
            async move {
                run_command_with_cancel(
                    &root,
                    if cfg!(windows) {
                        "ping -n 30 127.0.0.1"
                    } else {
                        "sleep 30"
                    },
                    Duration::from_secs(60),
                    Some(receiver),
                )
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.send(true).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("cancel must end the command, not wait for the 60s timeout")
            .unwrap();
        assert!(result.unwrap_err().contains("取消"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipeline_chains_stdout_into_stdin_without_a_shell() {
        let root = tempfile::tempdir().unwrap();
        let echo = resolve_in_path("echo", root.path()).expect("echo must exist");
        let sort = resolve_in_path("sort", root.path()).expect("sort must exist");
        let head = resolve_in_path("head", root.path()).expect("head must exist");
        let out = run_pipeline(
            root.path(),
            &[
                (
                    echo,
                    ["b
a
c"
                    .to_string()]
                    .into(),
                ),
                (sort, vec![]),
                (head, ["-n".into(), "2".into()]),
            ],
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        assert!(out.contains("exit code 0"), "{out}");
        // sort 后 head 截两行：a、b——顺序证明 stdout 真的接进了 stdin。
        assert!(out.contains("a"), "{out}");
        assert!(out.contains("b"), "{out}");
        assert!(
            !out.contains(
                "
c"
            ),
            "{out}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipeline_reports_segment_failure() {
        let root = tempfile::tempdir().unwrap();
        let echo = resolve_in_path("echo", root.path()).expect("echo must exist");
        let grep = resolve_in_path("grep", root.path()).expect("grep must exist");
        // grep 无匹配退出码 1——如实上报段失败而不是静默。
        let out = run_pipeline(
            root.path(),
            &[
                (echo, ["hello".to_string()].into()),
                (grep, ["zzz-no-match".to_string()].into()),
            ],
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        assert!(out.contains("退出码 1"), "{out}");
    }
}
