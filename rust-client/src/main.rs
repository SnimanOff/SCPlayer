#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod catalog;
mod mpv;
mod presence;
mod settings;
mod soundcloud;

use eframe::egui;

fn main() -> eframe::Result {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("sc-player")
        .enable_all()
        .build()
        .expect("не удалось запустить фоновые задачи");
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([410.0, 700.0])
        .with_min_inner_size([345.0, 540.0]);
    let viewport = match eframe::icon_data::from_png_bytes(include_bytes!(
        "../../internal/icon/sc-player.png"
    )) {
        Ok(icon) => viewport.with_icon(icon),
        Err(_) => viewport,
    };
    let result = eframe::run_native(
        "SC Player",
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(|cc| Ok(Box::new(app::App::new(cc, runtime.handle().clone())?))),
    );
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}
