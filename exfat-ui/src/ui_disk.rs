//! Экран 1: выбор носителя или файла-образа.

use eframe::egui;

use exfat_core::device::format_size;
use exfat_core::scan::DeviceKind;

use crate::app::App;

pub fn show(app: &mut App, ctx: &egui::Context) {
    egui::TopBottomPanel::top("disk_top").show(ctx, |ui| {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.heading("exFAT Recovery Tool");
            ui.separator();
            ui.weak("Deleted file recovery");
        });
        ui.add_space(6.0);
    });

    egui::CentralPanel::default().show(ctx, |ui| {
        ui.add_space(8.0);

        if let Some(notice) = app.notice.clone() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.colored_label(egui::Color32::LIGHT_RED, notice);
            });
            ui.add_space(8.0);
        }

        if app.devices_rx.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Enumerating devices…");
            });
            return;
        }

        // --- Таблица носителей ---
        ui.horizontal(|ui| {
            ui.strong("Detected devices");
            if ui.button("Refresh").clicked() {
                let (tx, rx) = std::sync::mpsc::channel();
                app.devices_rx = Some(rx);
                app.devices.clear();
                app.selected_device = None;
                std::thread::spawn(move || {
                    let devices = exfat_core::scan::scan_system();
                    let _ = tx.send(crate::app::DevicesMsg::Done(devices));
                });
            }
            if ui.button("Open disk image…").clicked() {
                // Нативный диалог выбора файла-образа.
                if let Some(path) = crate::file_dialog::open_image(app.native_hwnd) {
                    app.notice = None;
                    app.start_scan(path, DeviceKind::Image);
                }
            }
        });
        ui.add_space(4.0);

        if app.devices.is_empty() {
            ui.weak(
                "No devices found. Real disks require administrator privileges:\n\
                 open a disk image file (.img / .dd / .vhd) instead.",
            );
        }
        ui.add_space(4.0);

        // Двойной клик по строке открывает носитель.
        let mut open_request: Option<usize> = None;

        // Высота списка ограничена, чтобы блоки ниже оставались видимыми.
        const BELOW_LIST: f32 = 290.0;
        let list_height = (ui.available_height() - BELOW_LIST).max(120.0);

        egui::ScrollArea::vertical()
            .id_salt("disk_list")
            .max_height(list_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Grid::new("disk_grid")
                    .num_columns(5)
                    .spacing([12.0, 4.0])
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("");
                        ui.strong("Path");
                        ui.strong("Type");
                        ui.strong("Size");
                        ui.strong("Status");
                        ui.end_row();

                        for (i, device) in app.devices.iter().enumerate() {
                            let selected = app.selected_device == Some(i);

                            // Метка строки: «■»/«☐» вместо круглых маркеров, которых нет в шрифте egui.
                            if ui
                                .selectable_label(selected, if selected { "■" } else { "☐" })
                                .clicked()
                            {
                                app.selected_device = Some(i);
                            }

                            let path = ui.selectable_label(selected, &device.path);
                            if path.clicked() {
                                app.selected_device = Some(i);
                            }
                            if path.double_clicked() {
                                open_request = Some(i);
                            }

                            let kind = ui.selectable_label(selected, device.kind.to_string());
                            if kind.clicked() {
                                app.selected_device = Some(i);
                            }

                            let size = ui.selectable_label(selected, format_size(device.total_size));
                            if size.clicked() {
                                app.selected_device = Some(i);
                            }

                            let status = if device.is_exfat {
                                // «✔» вместо «✓»: такого глифа нет в шрифтовом наборе egui.
                                egui::RichText::new("exFAT ✔").color(egui::Color32::LIGHT_GREEN)
                            } else {
                                egui::RichText::new("not exFAT").weak()
                            };
                            if ui.selectable_label(selected, status).clicked() {
                                app.selected_device = Some(i);
                            }
                            ui.end_row();
                        }
                    });
            });

        ui.add_space(10.0);

        // Кнопка открытия выбранного носителя: неактивна без выбранной exFAT-строки.
        let target = scan_target(app);
        let (label, enabled, reason) = match &target {
            Some((path, _, true)) => (format!("Open {path}"), true, String::new()),
            Some((path, _, false)) => (
                format!("Open {path}"),
                false,
                "selected device is not exFAT — nothing to open".to_string(),
            ),
            None => (
                "Open device".to_string(),
                false,
                "select a row in the list first".to_string(),
            ),
        };
        if ui
            .add_enabled(
                enabled,
                egui::Button::new(label).min_size(egui::vec2(420.0, 30.0)),
            )
            .clicked()
        {
            if let Some((path, kind, _)) = target {
                app.start_scan(path, kind);
            }
        }
        if !reason.is_empty() {
            ui.weak(reason.as_str());
        }

        // Флажок карвинга, передаётся в `start_scan`.
        ui.add_space(6.0);
        ui.checkbox(
            &mut app.carve,
            "Carving — search for file signatures in free space",
        );
        ui.weak("Adds found files to the $CarvedFiles folder.");

        if let Some(index) = open_request {
            if let Some(device) = app.devices.get(index) {
                if device.is_exfat {
                    let path = device.path.clone();
                    let kind = device.kind;
                    app.start_scan(path, kind);
                } else {
                    app.notice = Some("The selected device is not exFAT.".to_string());
                }
            }
        }
    });
}

/// Путь, тип и признак exFAT выбранного носителя; `None`, если строка не выбрана.
fn scan_target(app: &App) -> Option<(String, DeviceKind, bool)> {
    app.selected_device
        .and_then(|i| app.devices.get(i))
        .map(|d| (d.path.clone(), d.kind, d.is_exfat))
}

#[cfg(test)]
mod tests {
    use super::*;
    use exfat_core::scan::DetectedDevice;

    fn device(path: &str, kind: DeviceKind, is_exfat: bool) -> DetectedDevice {
        DetectedDevice {
            path: path.to_string(),
            kind,
            label: None,
            total_size: 1024,
            sector_size: 512,
            cluster_size: 4096,
            serial_number: 0,
            is_exfat,
        }
    }

    #[test]
    fn scan_target_follows_selected_row() {
        let mut app = App::new_headless();
        app.devices = vec![
            device(r"\\.\D:", DeviceKind::LogicalVolume, true),
            device(r"\\.\PhysicalDrive1", DeviceKind::PhysicalDrive, true),
        ];

        // Ничего не выбрано.
        app.selected_device = None;
        assert!(scan_target(&app).is_none());

        // Выбранная строка даёт правильный путь, тип и признак exFAT.
        app.selected_device = Some(1);
        assert_eq!(
            scan_target(&app),
            Some((
                r"\\.\PhysicalDrive1".to_string(),
                DeviceKind::PhysicalDrive,
                true
            ))
        );

        // Носитель не exFAT — кнопка «Открыть» должна быть неактивна.
        app.devices[1].is_exfat = false;
        assert_eq!(scan_target(&app).map(|(_, _, exfat)| exfat), Some(false));
        app.devices[1].is_exfat = true;

        // Индекс за пределами списка (после «Обновить») — кнопка гаснет.
        app.selected_device = Some(7);
        assert!(scan_target(&app).is_none());
    }

    #[test]
    fn disk_screen_shows_selection_headless() {
        let ctx = egui::Context::default();
        let mut app = App::new_headless();
        // Отключаем реальное перечисление носителей.
        app.devices_rx = None;
        app.devices = vec![device(r"\\.\D:", DeviceKind::LogicalVolume, true)];
        app.selected_device = Some(0);

        for _ in 0..3 {
            let _ = ctx.run(egui::RawInput::default(), |ctx| app.render(ctx));
        }

        assert_eq!(app.selected_device, Some(0));
        assert_eq!(
            scan_target(&app).map(|(p, _, _)| p),
            Some(r"\\.\D:".to_string())
        );
    }
}
