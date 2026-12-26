#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod cmd_log;
mod conflict;
mod creds;
mod diff;
mod dock;
mod file_tree;
mod format;
mod graph_layout;
mod graph_view;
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
