//! Экран 3: модальное окно отчёта о восстановлении.

use eframe::egui;

use exfat_core::device::format_size;

use crate::app::App;

pub fn show(app: &mut App, ctx: &egui::Context) {
    let mut open = true;
    let mut close_requested = false;

    egui::Window::new("Recovery report")
        .id(egui::Id::new("recovery_report"))
        .collapsible(false)
        .resizable(true)
        .default_width(620.0)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .open(&mut open)
        .show(ctx, |ui| {
            if let Some(error) = app.report_error.clone() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.colored_label(egui::Color32::LIGHT_RED, &error);
                });
                ui.add_space(8.0);
            }

            let report = match &app.report {
                Some(r) => r,
                None => {
                    ui.weak("Report is unavailable.");
                    return;
                }
            };

            let total = report.results.len();
            let ok = report.success_count();
            let failed = report.failure_count();
            let bytes = report.total_bytes();
            let target_dir = report.target_dir.clone();

            ui.horizontal(|ui| {
                ui.strong(format!("Total files: {total}"));
                ui.separator();
                ui.colored_label(egui::Color32::LIGHT_GREEN, format!("succeeded: {ok}"));
                ui.separator();
                if failed > 0 {
                    ui.colored_label(egui::Color32::LIGHT_RED, format!("failed: {failed}"));
                } else {
                    ui.weak("failed: 0");
                }
                ui.separator();
                ui.weak(format!("written {}", format_size(bytes)));
            });
            ui.add_space(6.0);
            ui.weak(format!("Target folder: {}", target_dir.display()));
            ui.add_space(8.0);

            // --- Список результатов ---
            egui::ScrollArea::vertical()
                .id_salt("report_list")
                .max_height(320.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("report_grid")
                        .num_columns(3)
                        .spacing([12.0, 3.0])
                        .striped(true)
                        .show(ui, |ui| {
                            for r in &report.results {
                                if r.is_success() {
                                    ui.colored_label(egui::Color32::LIGHT_GREEN, "OK");
                                } else {
                                    ui.colored_label(egui::Color32::LIGHT_RED, "ERR");
                                }
                                ui.label(&r.source_path);
                                if r.is_success() {
                                    let note = if r.damaged {
                                        format!(
                                            "{} — partially damaged ({} bytes)",
                                            r.target_name, r.bytes_written
                                        )
                                    } else {
                                        format!("{} — {} bytes", r.target_name, r.bytes_written)
                                    };
                                    ui.label(note);
                                } else {
                                    let reason = r
                                        .failure
                                        .as_ref()
                                        .map(|f| f.to_string())
                                        .unwrap_or_else(|| "unknown error".to_string());
                                    ui.colored_label(egui::Color32::YELLOW, reason);
                                }
                                ui.end_row();
                            }
                        });
                });

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);

            // --- Действия ---
            ui.horizontal(|ui| {
                if ui.button("Open folder").clicked() {
                    std::fs::create_dir_all(&target_dir).ok();
                    // Открываем проводник в целевой папке (Windows).
                    let _ = std::process::Command::new("explorer")
                        .arg(&target_dir)
                        .spawn();
                }

                if ui.button("Close").clicked() {
                    close_requested = true;
                }
            });
        });

    if !open || close_requested {
        app.show_report = false;
        app.report = None;
        app.report_error = None;
        app.checked.clear();
    }
}
