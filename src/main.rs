#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod conflict;
mod creds;
mod diff;
mod format;
mod graph_layout;
mod graph_view;
mod rebase;
mod repo;
mod theme;

fn main() -> eframe::Result {
    // When git re-invokes this executable as its interactive-rebase sequence / commit editor,
    // handle the request and exit without opening a window.
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = rebase::run_editor_helper(&args) {
        std::process::exit(code);
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Git Graph Studio")
            .with_app_id("git-graph-studio")
            .with_min_inner_size([900.0, 560.0])
            // Open maximized so the graph and the right-hand panel have the whole display.
            .with_maximized(true),
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "Git Graph Studio",
        options,
        Box::new(|cc| Ok(Box::new(app::GitGraphApp::new(cc)))),
    )
}
