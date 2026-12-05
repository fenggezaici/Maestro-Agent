//! 无头 CLI：`maestro run` 非交互运行器。
//!
//! 与桌面共享同一 Kernel/SQLite/凭据库——CLI 运行的会话在桌面端可见。
//! 无审批客户端：RequireApproval 在 kernel 内直接按拒绝闭环（见
//! `Kernel::set_headless`），模型收到失败后可自行调整或终止。
//!
//! 输出契约：stdout 是用户界面（答案流/JSONL 事件），不是诊断日志；
//! 操作错误走 stderr + 退出码（0 完成 / 1 失败 / 2 取消 / 64 用法）。

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    adapters::llm::{ChatConfig, Provider},
    domain::{EventData, KernelEvent, Mode, RunStatus},
    services::kernel::Kernel,
};

const EXIT_OK: i32 = 0;
const EXIT_FAILED: i32 = 1;
const EXIT_CANCELLED: i32 = 2;
const EXIT_USAGE: i32 = 64;

/// 第一个位置参数命中 CLI 子命令时走无头路径；否则启动桌面。
pub fn is_cli_invocation(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some("run" | "doctor" | "help" | "--help" | "-h" | "--version" | "-V")
    )
}

#[cfg(windows)]
pub fn attach_console() {
    use windows_sys::Win32::System::Console::{
        AttachConsole, SetConsoleOutputCP, ATTACH_PARENT_PROCESS,
    };
    unsafe {
        // 从终端启动时挂接父控制台，stdout 才能落到调用者的 shell；
        // 失败（如无父控制台）不致命——管道/重定向场景本就不需要。
        AttachConsole(ATTACH_PARENT_PROCESS);
        // 65001 = CP_UTF8：中文输出在 Windows 终端不按 ANSI 码页乱码。
        SetConsoleOutputCP(65001);
    }
}

#[cfg(not(windows))]
pub fn attach_console() {}

fn usage() -> &'static str {
    "Maestro-Agent 无头 CLI\n\
     用法：\n\
     \x20 maestro run --prompt \"<任务>\" [选项]\n\
     \x20 maestro doctor\n\
     \x20 maestro --version\n\
     \n\
     run 选项：\n\
     \x20 --prompt <text>        任务文本；缺省或为 - 时从 stdin 读取\n\
     \x20 --workspace <path>     工作区目录（默认：当前目录）\n\
     \x20 --mode <plan|code|confirm|auto>  权限模式（默认：code）\n\
     \x20 --provider <openai|deepseek|anthropic|ollama>  默认 openai\n\
     \x20 --base-url <url>       API 端点（环境变量 MAESTRO_BASE_URL 亦可）\n\
     \x20 --model <name>         模型名（环境变量 MAESTRO_MODEL 亦可）\n\
     \x20 --reasoning <level>    推理强度（low|medium|high，按服务商支持）\n\
     \x20 --session <id>         续写已有会话（默认新建）\n\
     \x20 --json                 以 JSONL 输出全部内核事件\n\
     \x20 --no-mcp               不启动已配置的 MCP 服务\n\
     \n\
     凭据：与桌面共享 OS 保护的凭据库；环境变量 MAESTRO_API_KEY 可覆盖。\n\
     退出码：0 完成 / 1 失败 / 2 取消 / 64 用法错误"
}

struct RunOptions {
    prompt: Option<String>,
    workspace: PathBuf,
    mode: Mode,
    provider: Provider,
    base_url: Option<String>,
    model: Option<String>,
    reasoning: Option<String>,
    session: Option<i64>,
    json: bool,
    mcp: bool,
}

fn parse_mode(value: &str) -> Option<Mode> {
    match value {
        "plan" => Some(Mode::Plan),
        "code" => Some(Mode::Code),
        "confirm" => Some(Mode::Confirm),
        "auto" => Some(Mode::Auto),
        _ => None,
    }
}

fn parse_provider(value: &str) -> Option<Provider> {
    match value.to_ascii_lowercase().as_str() {
        "openai" => Some(Provider::Openai),
        "deepseek" => Some(Provider::Deepseek),
        "anthropic" => Some(Provider::Anthropic),
        "ollama" => Some(Provider::Ollama),
        _ => None,
    }
}

fn default_base_url(provider: Provider) -> &'static str {
    match provider {
        Provider::Openai => "https://api.openai.com/v1",
        Provider::Deepseek => "https://api.deepseek.com/v1",
        Provider::Anthropic => "https://api.anthropic.com",
        Provider::Ollama => "http://localhost:11434",
    }
}

fn parse_run_args(args: &[String]) -> Result<RunOptions, String> {
    let mut options = RunOptions {
        prompt: None,
        workspace: std::env::current_dir().map_err(|e| e.to_string())?,
        mode: Mode::Code,
        provider: Provider::Openai,
        base_url: None,
        model: None,
        reasoning: None,
        session: None,
        json: false,
        mcp: true,
    };
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut value = |flag: &str| -> Result<String, String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{flag} 缺少参数值"))
        };
        match flag {
            "--prompt" => options.prompt = Some(value(flag)?),
            "--workspace" => options.workspace = PathBuf::from(value(flag)?),
            "--mode" => {
                let raw = value(flag)?;
                options.mode = parse_mode(&raw)
                    .ok_or_else(|| format!("未知模式：{raw}（可选 plan|code|confirm|auto）"))?;
            }
            "--provider" => {
                let raw = value(flag)?;
                options.provider = parse_provider(&raw)
                    .ok_or_else(|| format!("未知服务商：{raw}"))?;
            }
            "--base-url" => options.base_url = Some(value(flag)?),
            "--model" => options.model = Some(value(flag)?),
            "--reasoning" => options.reasoning = Some(value(flag)?),
            "--session" => {
                options.session = Some(
                    value(flag)?
                        .parse()
                        .map_err(|_| "--session 需要数字会话 id".to_string())?,
                )
            }
            "--json" => options.json = true,
            "--no-mcp" => options.mcp = false,
            other => return Err(format!("未知参数：{other}")),
        }
        index += 1;
    }
    Ok(options)
}

/// 与桌面一致的 SQLite 路径（tauri app_data_dir 等价物）：CLI/桌面共享
/// 同一份运行台账，session 互相可见。
fn app_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("dev.maestro.agent")
    }
    #[cfg(target_os = "macos")]
    {
        home_dir().join("Library/Application Support/dev.maestro.agent")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_dir().join(".config"))
            .join("dev.maestro.agent")
    }
}

fn home_dir() -> PathBuf {
    std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn read_prompt(options: &RunOptions) -> Result<String, String> {
    match options.prompt.as_deref().map(str::trim) {
        Some(prompt) if !prompt.is_empty() && prompt != "-" => Ok(prompt.to_string()),
        _ => {
            use std::io::Read;
            let mut buffer = String::new();
            std::io::stdin()
                .read_to_string(&mut buffer)
                .map_err(|reason| format!("读取 stdin 失败：{reason}"))?;
            let trimmed = buffer.trim().to_string();
            if trimmed.is_empty() {
                Err("缺少任务文本：用 --prompt 或通过 stdin 传入".into())
            } else {
                Ok(trimmed)
            }
        }
    }
}

pub fn main_cli(args: &[String]) -> i32 {
    let first = args.first().map(String::as_str).unwrap_or("");
    match first {
        "--version" | "-V" => {
            println!("maestro {}", env!("CARGO_PKG_VERSION"));
            EXIT_OK
        }
        "help" | "--help" | "-h" => {
            println!("{}", usage());
            EXIT_OK
        }
        "doctor" => tauri::async_runtime::block_on(doctor()),
        "run" => match parse_run_args(&args[1..]) {
            Ok(options) => tauri::async_runtime::block_on(run_headless(options)),
            Err(reason) => {
                eprintln!("参数错误：{reason}\n\n{}", usage());
                EXIT_USAGE
            }
        },
        other => {
            eprintln!("未知子命令：{other}\n\n{}", usage());
            EXIT_USAGE
        }
    }
}

async fn doctor() -> i32 {
    let db = app_data_dir().join("maestro.sqlite3");
    let maestro = home_dir().join(".maestro");
    println!("maestro {}", env!("CARGO_PKG_VERSION"));
    println!("数据库：{}（{}）", db.display(), if db.is_file() { "存在" } else { "不存在" });
    println!("配置目录：{}（{}）", maestro.display(), if maestro.is_dir() { "存在" } else { "不存在" });
    let kernel = match open_kernel().await {
        Ok((kernel, _rx)) => kernel,
        Err(reason) => {
            eprintln!("kernel 初始化失败：{reason}");
            return EXIT_FAILED;
        }
    };
    for provider in [Provider::Openai, Provider::Deepseek, Provider::Anthropic, Provider::Ollama] {
        let stored = kernel
            .credentials()
            .get(provider.name())
            .ok()
            .flatten()
            .is_some_and(|key| !key.trim().is_empty());
        let env_set = std::env::var("MAESTRO_API_KEY").is_ok_and(|v| !v.trim().is_empty());
        println!(
            "{}：{}",
            provider.name(),
            if stored || env_set { "凭据已配置" } else { "凭据未配置" }
        );
    }
    let _ = kernel.shutdown().await;
    EXIT_OK
}

fn open_kernel_sink(
) -> (
    crate::services::kernel::EventSink,
    tokio::sync::mpsc::UnboundedReceiver<KernelEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<KernelEvent>();
    let sink: crate::services::kernel::EventSink = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    (sink, rx)
}

async fn open_kernel(
) -> Result<(Arc<Kernel>, tokio::sync::mpsc::UnboundedReceiver<KernelEvent>), String> {
    let data = app_data_dir();
    std::fs::create_dir_all(&data).map_err(|reason| format!("创建数据目录失败：{reason}"))?;
    let maestro = home_dir().join(".maestro");
    std::fs::create_dir_all(&maestro).map_err(|reason| format!("创建配置目录失败：{reason}"))?;
    let (sink, rx) = open_kernel_sink();
    Kernel::open(data.join("maestro.sqlite3"), maestro, sink)
        .await
        .map_err(|reason| reason.to_string())
        .map(|kernel| (kernel, rx))
}

async fn run_headless(options: RunOptions) -> i32 {
    // 缺任务文本属用法错误（64），先于任何运行时初始化失败暴露。
    if let Err(reason) = read_prompt(&options) {
        eprintln!("{reason}");
        return EXIT_USAGE;
    }
    if let Err(reason) = run_inner(options).await {
        eprintln!("{reason}");
        return EXIT_FAILED;
    }
    EXIT_OK
}

async fn run_inner(options: RunOptions) -> Result<(), String> {
    let prompt = read_prompt(&options)?;
    let workspace = options
        .workspace
        .canonicalize()
        .map_err(|_| format!("工作区不存在：{}", options.workspace.display()))?;
    if !workspace.is_dir() {
        return Err(format!("工作区不是目录：{}", workspace.display()));
    }
    let (kernel, mut rx) = open_kernel().await?;
    kernel.set_headless();
    kernel.set_workspace_root(Some(workspace.clone())).await;
    kernel
        .set_mode(options.mode)
        .await
        .map_err(|reason| reason.to_string())?;
    if options.mcp {
        let kernel_clone = kernel.clone();
        tauri::async_runtime::spawn(async move {
            kernel_clone.start_enabled_mcp().await;
        });
    }

    let base_url = options
        .base_url
        .clone()
        .or_else(|| std::env::var("MAESTRO_BASE_URL").ok())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| default_base_url(options.provider).to_string());
    let model = options
        .model
        .clone()
        .or_else(|| std::env::var("MAESTRO_MODEL").ok())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "缺少模型：用 --model 或 MAESTRO_MODEL 指定".to_string())?;
    let api_key = std::env::var("MAESTRO_API_KEY")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            kernel
                .credentials()
                .get(options.provider.name())
                .ok()
                .flatten()
        })
        .unwrap_or_default();

    let session_id = match options.session {
        Some(id) => id,
        None => {
            kernel
                .create_session(None)
                .await
                .map_err(|reason| reason.to_string())?
                .id
        }
    };
    let config = ChatConfig {
        api_key,
        base_url,
        model,
        provider: options.provider,
        reasoning: options.reasoning.clone(),
        max_output: None,
        context_window: None,
        session: None,
        vision_capable: false,
        memory_enabled: true,
    };
    let run_id = kernel
        .start_model(session_id, prompt, Vec::new(), config)
        .await
        .map_err(|reason| reason.to_string())?;

    // 事件循环：渲染输出并等待本 run 的终态。Ctrl-C 直接结束进程——
    // 桌面端重启时会把 running 标记为 interrupted，与桌面崩溃语义一致。
    let mut exit = EXIT_FAILED;
    let stdout = std::io::stdout();
    while let Some(event) = rx.recv().await {
        if options.json {
            if let Ok(line) = serde_json::to_string(&event) {
                let mut handle = stdout.lock();
                let _ = writeln!(handle, "{line}");
                let _ = handle.flush();
            }
        } else {
            render_human(&event, run_id, &stdout);
        }
        if let EventData::Status { run } = &event.data {
            if run.id == run_id {
                match run.status {
                    RunStatus::Completed => {
                        exit = EXIT_OK;
                        break;
                    }
                    RunStatus::Failed => {
                        if !options.json {
                            eprintln!(
                                "\n运行失败：{}",
                                run.error.as_deref().unwrap_or("未知错误")
                            );
                        }
                        exit = EXIT_FAILED;
                        break;
                    }
                    RunStatus::Cancelled => {
                        exit = EXIT_CANCELLED;
                        break;
                    }
                    RunStatus::Running => {}
                }
            }
        }
    }
    // 终态后排干：后台任务/MCP 子进程清理，DB worker 退出。
    let _ = kernel.shutdown().await;
    if exit == EXIT_OK && !options.json {
        println!();
    }
    std::process::exit(exit);
}

fn render_human(event: &KernelEvent, run_id: i64, stdout: &std::io::Stdout) {
    match &event.data {
        EventData::Content {
            run_id: event_run,
            token,
            ..
        } if *event_run == run_id => {
            let mut handle = stdout.lock();
            let _ = write!(handle, "{token}");
            let _ = handle.flush();
        }
        EventData::ToolCall {
            run_id: event_run,
            tool,
            phase,
            detail,
            ..
        } if *event_run == run_id => {
            use crate::domain::ToolPhase;
            let label = match phase {
                ToolPhase::Started => "执行",
                ToolPhase::AwaitingApproval => "等待审批",
                ToolPhase::Finished => "完成",
                ToolPhase::Failed => "失败",
                ToolPhase::Blocked => "拦截",
            };
            let short: String = detail.chars().take(96).collect();
            eprintln!("[tool] {tool} {label} {short}");
        }
        EventData::BackendError { message } => {
            eprintln!("[backend-error] {message}");
        }
        _ => {}
    }
}

#[allow(dead_code)]
fn workspace_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}
