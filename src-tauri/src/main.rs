#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // CLI 子命令优先于桌面启动：无参数走 Tauri GUI；`maestro run …` 等走
    // 无头路径（不构建 Tauri app——单实例插件因此天然不约束 CLI 进程）。
    if maestro_lib::cli::is_cli_invocation(&args) {
        maestro_lib::cli::attach_console();
        std::process::exit(maestro_lib::cli::main_cli(&args));
    }
    maestro_lib::run();
}
