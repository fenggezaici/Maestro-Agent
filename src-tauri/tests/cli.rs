//! 无头 CLI 端到端测试：真实二进制 + 本地 mock OpenAI SSE 服务。
//! 验证 JSONL 事件契约、退出码、以及 kernel 在非 GUI 进程的全链路可用性
//! （tauri async_runtime 无桌面环境运行的实证）。
use std::io::Write as _;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// mock OpenAI SSE 服务：`rounds` 按请求次序应答，超出后重复最后一组。
async fn mock_provider_rounds(rounds: Vec<Vec<&'static str>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        // 最多服务 8 次请求（模型可能在工具结果后追问）。
        for round in 0..8usize {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let parts = &rounds[round.min(rounds.len() - 1)];
            let mut request = Vec::new();
            let mut buffer = [0u8; 8192];
            while let Ok(count) = socket.read(&mut buffer).await {
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
                // 与 llm_stream harness 一致：必须读满 content-length 的完整
                // 请求体再应答，否则 reqwest 视为连接截断。
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|line| line.trim().parse().ok())
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                if request.len() > 1 << 20 {
                    break;
                }
            }
            let length: usize = parts.iter().map(|part| part.len()).sum();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
            );
            if socket.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            for part in parts {
                if socket.write_all(part.as_bytes()).await.is_err() {
                    return;
                }
            }
        }
    });
    url
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_maestro")
}

struct CliOutput {
    stdout: String,
    stderr: String,
    code: i32,
}

fn run_cli(args: &[&str], workspace: &std::path::Path) -> CliOutput {
    let mut command = std::process::Command::new(binary());
    command
        .args(args)
        .current_dir(workspace)
        .env("MAESTRO_API_KEY", "test-key")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 隔离：不读写真实用户配置/数据库。
    let home = workspace.join("home");
    std::fs::create_dir_all(&home).unwrap();
    command
        .env("USERPROFILE", &home)
        .env("HOME", &home)
        .env("APPDATA", home.join("appdata"));
    let output = command.output().expect("spawn maestro cli");
    CliOutput {
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        code: output.status.code().unwrap_or(-1),
    }
}

#[tokio::test]
async fn cli_run_streams_jsonl_and_exits_zero_on_completion() {
    let url = mock_provider_rounds(vec![vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"，CLI\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n",
    ]])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let result = tokio::task::spawn_blocking({
        let workspace = workspace.path().to_path_buf();
        move || {
            run_cli(
                &[
                    "run",
                    "--prompt",
                    "打个招呼",
                    "--mode",
                    "plan",
                    "--base-url",
                    &url,
                    "--model",
                    "test-model",
                    "--json",
                ],
                &workspace,
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(result.code, 0, "stderr: {}", result.stderr);
    // JSONL：每行一个事件；至少一条 content token，终态 completed。
    let lines: Vec<serde_json::Value> = result
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        lines.iter().any(|event| event["type"] == "content"
            && event["token"].as_str().is_some_and(|t| t.contains("你好"))),
        "stdout: {}",
        result.stdout
    );
    assert!(
        lines.iter().any(|event| event["type"] == "status"
            && event["run"]["status"] == "completed"),
        "stdout: {}",
        result.stdout
    );
}

#[tokio::test]
async fn cli_run_without_prompt_or_stdin_is_usage_error() {
    let workspace = tempfile::tempdir().unwrap();
    // stdin 为空（piped 立即 EOF）且无 --prompt → 64。
    let result = tokio::task::spawn_blocking({
        let workspace = workspace.path().to_path_buf();
        move || run_cli(&["run", "--model", "x", "--json"], &workspace)
    })
    .await
    .unwrap();
    assert_eq!(result.code, 64, "stdout: {}", result.stdout);
}

#[tokio::test]
async fn cli_headless_approval_is_denied_not_hung() {
    // Confirm 模式下一切工具都需要审批；无头闭环必须拒绝且不悬挂。
    // 第二轮模型收到工具失败后转为普通回答——run 应正常完成。
    let url = mock_provider_rounds(vec![
        vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ],
        vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"无法执行该命令\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ],
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(30), tokio::task::spawn_blocking({
        let workspace = workspace.path().to_path_buf();
        move || {
            run_cli(
                &[
                    "run",
                    "--prompt",
                    "读取文件",
                    "--mode",
                    "confirm",
                    "--base-url",
                    &url,
                    "--model",
                    "test-model",
                    "--json",
                ],
                &workspace,
            )
        }
    }))
    .await
    .expect("headless approval must not hang")
    .unwrap();
    // 超时未触发即证明无悬挂；run 应在工具被拒后由模型收尾为 completed。
    assert_eq!(result.code, 0, "stdout: {}\nstderr: {}", result.stdout, result.stderr);
    // 工具事件必须以 failed/blocked 闭环，绝不停留在 awaiting_approval。
    assert!(
        result.stdout.contains("tool_call") && !result.stdout.contains("\"phase\":\"awaiting_approval\",\"detail\":null"),
        "stdout: {}",
        result.stdout
    );
    std::io::stderr().flush().ok();
}
