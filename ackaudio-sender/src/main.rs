//! AckAudio Windows 发送端入口。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod capture;
mod config;
mod discovery;
mod ui;

fn main() -> eframe::Result {
    use eframe::egui;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(egui::vec2(760.0, 780.0))
            .with_min_inner_size(egui::vec2(680.0, 640.0)),
        ..Default::default()
    };
    eframe::run_native(
        "AckAudio 发送端",
        options,
        Box::new(|cc| Ok(Box::new(ui::SenderApp::new(cc)))),
    )
}
