//! GUI восстановления данных exFAT на eframe/egui.

// Release запускается без консольного окна, Debug остаётся консольным для отладки.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod file_dialog;
mod recover_thread;
mod scan_thread;
mod ui_disk;
mod ui_files;
mod ui_report;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 740.0])
            .with_min_inner_size([860.0, 540.0])
            .with_title("exFAT Recovery Tool"),
        ..Default::default()
    };

    eframe::run_native(
        "exFAT Recovery Tool",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
