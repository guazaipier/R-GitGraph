#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod diff;
mod format;
mod graph_layout;
mod graph_view;
mod repo;
mod theme;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Git Graph Studio")
            .with_app_id("git-graph-studio")
            .with_inner_size([1200.0, 760.0])
            .with_min_inner_size([900.0, 560.0]),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "Git Graph Studio",
        options,
        Box::new(|cc| Ok(Box::new(app::GitGraphApp::new(cc)))),
    )
}
