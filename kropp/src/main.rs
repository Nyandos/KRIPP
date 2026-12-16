#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clips;
mod form;
mod player;
mod theme;
mod timeline;
mod win_dialog;

use app::{KroppApp, SETTINGS_WINDOW_SIZE};
use eframe::egui;
use kripp_shared::ipc;

fn main() -> eframe::Result<()> {
    // Single-instance behavior: if KROPP is already open, focus it and exit immediately.
    if ipc::focus_window_by_title(ipc::KROPP_WINDOW_TITLE) {
        return Ok(());
    }

    let icon_rgba = include_bytes!("../../assets/kropp_32.rgba").to_vec();
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport: egui::ViewportBuilder::default()
            .with_title(ipc::KROPP_WINDOW_TITLE)
            .with_icon(egui::IconData {
                rgba: icon_rgba,
                width: 32,
                height: 32,
            })
            .with_inner_size(SETTINGS_WINDOW_SIZE)
            .with_min_inner_size([500.0, 560.0])
            .with_resizable(true)
            .with_maximize_button(false),
        ..Default::default()
    };

    eframe::run_native(
        ipc::KROPP_WINDOW_TITLE,
        options,
        Box::new(|cc| Ok(Box::new(KroppApp::new(cc)))),
    )
}
