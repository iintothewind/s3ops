#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod bookmarks;
mod dialogs;
mod file_table;
mod listing;
mod options;
mod tasks;
mod theme;

use std::sync::Arc;

use eframe::egui;
use s3ops_core::config::ConfigStore;
use s3ops_core::logging;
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
    // Kept alive until exit so buffered log lines are flushed (LOG-1).
    let _log = logging::init(&paths.log_dir())
        .map_err(|e| eprintln!("s3ops: file log disabled: {e}"))
        .ok();
    let journal_file = paths.journal_file();
    let ssh = match paths.ssh() {
        Ok(ssh) => ssh,
        Err(e) => {
            eprintln!("s3ops: {e}");
            std::process::exit(1);
        }
    };
    let store = ConfigStore::new(paths.config_file);
    let loaded = store.load().map_err(|e| e.to_string());

    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon.png"))
        .expect("the bundled icon is a valid PNG");
    let theme_choice = loaded.as_ref().map(|c| c.settings.general.theme).unwrap_or_default();
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("s3ops")
            .with_app_id("s3ops")
            .with_icon(icon)
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    // Prefer the integrated GPU (eframe defaults to HighPerformance). On hybrid-graphics X11
    // machines the desktop is composed by the iGPU; rendering on the discrete GPU and presenting
    // across GPUs froze the display. A 2D UI gains nothing from a discrete GPU, and machines
    // without an iGPU still get theirs. `WGPU_POWER_PREF=high` overrides.
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.power_preference =
            eframe::wgpu::PowerPreference::from_env().unwrap_or(eframe::wgpu::PowerPreference::LowPower);
    }
    eframe::run_native(
        "s3ops",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            theme::install(&ctx);
            theme::apply(&ctx, theme_choice);
            let core = CoreHandle::start(Arc::new(move || ctx.request_repaint()), &journal_file, ssh.clone())?;
            Ok(Box::new(app::App::new(core, store, loaded, ssh.ssh_dir)))
        }),
    )
}
