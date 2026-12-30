#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod cmd_log;
mod command;
mod conflict;
mod creds;
mod diff;
mod dock;
mod file_tree;
mod format;
mod git_msg;
mod graph_layout;
mod graph_view;
mod recovery;
mod rebase;
mod repo;
mod theme;
mod title_bar;

/// 程序入口：作为 git 编辑器助手时处理参数后退出，否则启动桌面窗口
///
/// # 返回值
/// eframe 运行结果
fn main() -> eframe::Result {
    // git 以交互式 rebase 序列编辑器或提交信息编辑器身份重新调用本程序时，
    // 处理请求后直接退出，不创建窗口
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = rebase::run_editor_helper(&args) {
        std::process::exit(code);
    }
    if args.iter().any(|a| a == "--stdio") {
        start_stdio_bridge();
    }
    if let Some(pos) = args.iter().position(|a| a == "--cmd") {
        if let Some(text) = args.get(pos + 1) {
            match command::CommandCall::parse(text) {
                Ok(call) => {
                    command::submit(call);
                }
                Err(err) => eprintln!("{err}"),
            }
        }
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Git Graph Studio")
            .with_app_id("git-graph-studio")
            .with_decorations(false)
            .with_min_inner_size([900.0, 560.0]),
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "Git Graph Studio",
        options,
        Box::new(|cc| Ok(Box::new(app::GitGraphApp::new(cc)))),
    )
}

/// 启动 stdin/stdout JSON 行桥接线程，供外部 AI 或脚本通过管道直接调用所有命令
///
/// 每行输入一条 JSON（`{"cmd":"id","args":{...}}`）或文本命令，每行返回一行 JSON 结果
fn start_stdio_bridge() {
    use std::io::{BufRead, Write};
    std::thread::spawn(|| {
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let result = command::CommandCall::parse(&line)
                .and_then(|call| command::call_blocking(call, std::time::Duration::from_secs(180)));
            let response = match result {
                Ok(msg) => {
                    if msg.starts_with('{') || msg.starts_with('[') {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&msg) {
                            serde_json::json!({"ok": true, "result": val}).to_string()
                        } else {
                            serde_json::json!({"ok": true, "result": msg}).to_string()
                        }
                    } else {
                        serde_json::json!({"ok": true, "result": msg}).to_string()
                    }
                }
                Err(err) => serde_json::json!({"ok": false, "error": err}).to_string(),
            };
            if writeln!(stdout, "{response}").is_err() || stdout.flush().is_err() {
                break;
            }
        }
    });
}
