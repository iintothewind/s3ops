#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod dialogs;
mod file_table;
mod listing;
mod tasks;

use std::sync::Arc;

use eframe::egui;
use s3ops_core::config::ConfigStore;
use s3ops_core::platform::AppPaths;
use s3ops_core::service::CoreHandle;

fn main() -> eframe::Result {
    let paths = match AppPaths::resolve() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("s3ops: {e}");
            std::process::exit(1);
        }
    };
    let journal_file = paths.journal_file();
    let store = ConfigStore::new(paths.config_file);
    let loaded = store.load().map_err(|e| e.to_string());

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("s3ops")
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native(
        "s3ops",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let core = CoreHandle::start(Arc::new(move || ctx.request_repaint()), &journal_file)?;
            Ok(Box::new(app::App::new(core, store, loaded)))
        }),
    )
}
