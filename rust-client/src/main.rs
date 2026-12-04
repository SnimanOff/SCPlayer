#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod catalog;
mod mpv;
mod presence;
mod settings;
mod soundcloud;
#[cfg(windows)]
mod windows_ui;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("sc-player")
        .enable_all()
        .build()
        .expect("не удалось запустить фоновые задачи");
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("SC Player")
        .with_inner_size([410.0, 700.0])
        .with_min_inner_size([345.0, 540.0]);
    if let Ok(icon) = image::load_from_memory(include_bytes!("../../internal/icon/sc-player.png")) {
        let rgba = icon.into_rgba8();
        viewport = viewport.with_icon(egui::IconData {
            width: rgba.width(),
            height: rgba.height(),
            rgba: rgba.into_raw(),
        });
    }
    #[cfg(windows)]
    let result = windows_ui::run(viewport, runtime.handle().clone());
    #[cfg(not(windows))]
    let result = eframe::run_native(
        "SC Player",
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(|cc| {
            Ok(Box::new(app::App::new(
                &cc.egui_ctx,
                runtime.handle().clone(),
            )?))
        }),
    );
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result?;
    Ok(())
}
