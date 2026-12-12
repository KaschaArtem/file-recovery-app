//! exFAT Recovery Tool — GUI (eframe/egui).
//!
//! Три экрана (ТЗ п. 4.4):
//! 1. выбор диска/образа;
//! 2. файловый менеджер (дерево + таблица + фильтры);
//! 3. отчёт о восстановлении (модальное окно).
//!
//! Сканирование и восстановление выполняются в фоновых потоках
//! (`std::thread`) и общаются с UI через `std::sync::mpsc`.

// Release-запускается без консольного окна (GUI-подсистема Windows).
// Debug остаётся консольным: по нему видно вывод и паники при отладке,
// тесты (`cargo test`) тоже идут в debug и сохраняют консоль.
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
