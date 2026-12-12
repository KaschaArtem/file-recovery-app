//! Экран 2: файловый менеджер (дерево + таблица + фильтры).

use eframe::egui;

use exfat_core::device::format_size;
use exfat_core::vfs::RecoveryStatus;

use crate::app::{App, Screen};

/// Строка таблицы файлов (владение данными, чтобы не держать заимствование).
struct Row {
    index: usize,
    name: String,
    size: u64,
    deleted: bool,
    status: RecoveryStatus,
}

/// Узел дерева каталогов (клонируется, чтобы не конфликтовать с `&mut App`).
struct TreeItem {
    index: usize,
    name: String,
    is_dir: bool,
    deleted: bool,
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    // --- Верхняя панель: навигация, поиск, действие ---
    egui::TopBottomPanel::top("fm_toolbar").show(ctx, |ui| {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            // Навигация по каталогам — в дереве слева: корневая строка «/»
            // возвращает в корень, клик по каталогу переходит в него.
            if ui.button("Back to disk selection").clicked() {
                app.screen = Screen::DiskSelect;
                app.session = None;
                app.checked.clear();
            }

            ui.separator();

            if let Some(session) = &app.session {
                let label = match &session.fs.volume_label {
                    Some(l) => format!("Volume: {l}"),
                    None => "Volume: —".to_string(),
                };
                ui.strong(label);
                ui.weak(&session.device_path);
            } else if app.scanning {
                ui.spinner();
                ui.strong("Scanning…");
            }
        });

        ui.horizontal(|ui| {
            ui.label("Search:");
            ui.add(
                egui::TextEdit::singleline(&mut app.filter)
                    .hint_text("file name or mask")
                    .desired_width(240.0),
            );
            ui.checkbox(&mut app.only_deleted, "Deleted only");

            ui.separator();

            let count = app.checked.len();
            let label = if count == 0 {
                "Recover selected".to_string()
            } else {
                format!("Recover selected ({count})")
            };
            let enabled = app.session.is_some() && !app.recovering;
            if ui
                .add_enabled(enabled, egui::Button::new(label).min_size(egui::vec2(220.0, 0.0)))
                .clicked()
            {
                app.start_recovery();
            }

            if ui.button("Clear selection").clicked() {
                app.checked.clear();
            }
        });

        ui.horizontal(|ui| {
            ui.label("Save to:");
            ui.add(
                egui::TextEdit::singleline(&mut app.target_dir)
                    .hint_text(r"e.g. D:\recovered")
                    .desired_width(420.0),
            );
            // Нативный диалог выбора папки — не надо вводить путь вручную.
            if ui.button("Browse…").clicked() {
                if let Some(dir) = crate::file_dialog::pick_directory(app.native_hwnd) {
                    app.target_dir = dir;
                }
            }
        });

        // Прогресс сканирования / восстановления.
        if app.scanning {
            ui.add_space(4.0);
            let total_nodes = app.progress.nodes.max(1);
            let fraction = (app.progress.nodes as f32 / (total_nodes as f32 + 40.0)).min(0.95);
            ui.add(egui::ProgressBar::new(fraction).text(format!(
                "{} — {} files/folders found, {} deleted",
                app.scan_stage, app.progress.nodes, app.progress.deleted
            )));
        }
        if app.recovering {
            ui.add_space(4.0);
            let p = app.recover_progress;
            let fraction = if p.total == 0 {
                0.0
            } else {
                p.done as f32 / p.total as f32
            };
            ui.add(
                egui::ProgressBar::new(fraction)
                    .text(format!("Recovering: {} of {}", p.done, p.total)),
            );
        }

        if let Some(notice) = app.notice.clone() {
            ui.add_space(4.0);
            ui.colored_label(egui::Color32::LIGHT_RED, notice);
        }

        ui.add_space(6.0);
    });

    // --- Левая панель: дерево каталогов ---
    egui::SidePanel::left("fm_tree")
        .resizable(true)
        .default_width(260.0)
        .width_range(180.0..=1200.0)
        .show(ctx, |ui| {
            ui.add_space(6.0);
            ui.strong("Folders");
            ui.separator();
            egui::ScrollArea::vertical()
                .id_salt("tree_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let root = match &app.session {
                        Some(session) => session.fs.root,
                        None => {
                            ui.weak("No volume is open.");
                            return;
                        }
                    };

                    // Корневая строка дерева: клик по ней возвращает в
                    // корневую директорию тома (см. `App::select_dir`).
                    // Ветки раскрываются/сворачиваются кнопкой +/-, переход —
                    // кликом по подписи.
                    let root_item = TreeItem {
                        index: root,
                        name: "/".to_string(),
                        is_dir: true,
                        deleted: false,
                    };
                    render_tree(ui, app, vec![root_item], 0);
                });
        });

    // --- Центр: таблица файлов ---
    egui::CentralPanel::default().show(ctx, |ui| {
        if app.session.is_none() {
            ui.add_space(20.0);
            if app.scanning {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Scanning the volume…");
                });
            } else {
                ui.weak("No volume is open. Go back to disk selection.");
            }
            return;
        }

        ui.add_space(6.0);

        let rows = collect_rows(app);
        let visible_count = rows.len();

        ui.horizontal(|ui| {
            let current_path = {
                let session = app.session.as_ref().unwrap();
                session.fs.path_of(app.selected_dir)
            };
            // Глубокий путь не должен вытеснять счётчики справа:
            // обрезаем троеточием, целиком — во всплывающей подсказке.
            let full = format!("Path: {current_path}");
            let shown = truncate_to_width(ui, &full, ui.available_width() - 340.0);
            let truncated = shown != full;
            let response = ui.strong(shown);
            if truncated {
                response.on_hover_text(&full);
            }
            ui.separator();
            ui.weak(format!("Files shown: {visible_count}"));
            ui.separator();
            let deleted = rows.iter().filter(|r| r.deleted).count();
            ui.weak(format!("deleted: {deleted}"));
        });
        ui.add_space(4.0);

        if visible_count == 0 {
            ui.weak("No files match the filter.");
            return;
        }

        egui::ScrollArea::both()
            .id_salt("file_table")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Длинное имя не должно растягивать таблицу за пределы
                // окна: ограничиваем колонку имени шириной панели минус
                // запас под остальные колонки (чекбокс, размер, состояние,
                // восстановление + отступы).
                let name_max = (ui.available_width() - 370.0).max(60.0);

                egui::Grid::new("file_grid")
                    .num_columns(5)
                    .spacing([14.0, 3.0])
                    .striped(true)
                    .min_col_width(70.0)
                    .show(ui, |ui| {
                        // Шапка с массовым выделением.
                        let all_checked = !rows.is_empty()
                            && rows.iter().all(|r| app.checked.contains(&r.index));
                        let mut header = all_checked;
                        if ui.checkbox(&mut header, "").changed() {
                            for r in &rows {
                                if header {
                                    app.checked.insert(r.index);
                                } else {
                                    app.checked.remove(&r.index);
                                }
                            }
                        }
                        ui.strong("Name");
                        ui.strong("Size");
                        ui.strong("Status");
                        ui.strong("Recovery");
                        ui.end_row();

                        for row in &rows {
                            let mut checked = app.checked.contains(&row.index);
                            if ui.checkbox(&mut checked, "").changed() {
                                if checked {
                                    app.checked.insert(row.index);
                                } else {
                                    app.checked.remove(&row.index);
                                }
                            }

                            // Без эмодзи: 🗑/📄 не входят в шрифтовый набор
                            // egui и рисуются квадратом. Удалённые файлы и так
                            // выделены цветом и колонкой «Состояние».
                            // Длинное имя обрезаем троеточием, чтобы не
                            // растягивать колонку за пределы окна.
                            let name = truncate_to_width(ui, row.name.as_str(), name_max);
                            let truncated = name != row.name;
                            let response = if row.deleted {
                                ui.colored_label(egui::Color32::LIGHT_RED, name)
                            } else {
                                ui.label(name)
                            };
                            if truncated {
                                response.on_hover_text(&row.name);
                            }

                            ui.label(format_size(row.size));

                            if row.deleted {
                                ui.colored_label(egui::Color32::YELLOW, "deleted");
                            } else {
                                ui.colored_label(egui::Color32::LIGHT_GREEN, "active");
                            }

                            let (color, _) = status_style(row.status);
                            ui.colored_label(color, row.status.label());

                            ui.end_row();
                        }
                    });
            });
    });
}

/// Цвет и подсказка для статуса восстановления.
fn status_style(status: RecoveryStatus) -> (egui::Color32, &'static str) {
    match status {
        RecoveryStatus::Intact => (egui::Color32::LIGHT_GREEN, "all clusters free"),
        RecoveryStatus::PartiallyOverwritten => (egui::Color32::YELLOW, "partially overwritten"),
        RecoveryStatus::Overwritten => (egui::Color32::LIGHT_RED, "data overwritten"),
        RecoveryStatus::Unknown => (egui::Color32::GRAY, "estimate unavailable"),
    }
}

/// Обрезать строку под ширину `max_width`, дописав в конец «…».
///
/// Ширина измеряется шрифтом egui; если строка помещается целиком,
/// возвращается оригинал. Для обрезанных строк стоит показывать полный
/// текст через `Response::on_hover_text`.
fn truncate_to_width(ui: &egui::Ui, text: &str, max_width: f32) -> String {
    if max_width <= 0.0 {
        return String::new();
    }
    let font_id = egui::FontId::proportional(ui.text_style_height(&egui::TextStyle::Body));
    let measure = |s: &str| -> f32 {
        ui.fonts(|fonts| {
            fonts
                .layout_no_wrap(s.to_owned(), font_id.clone(), egui::Color32::WHITE)
                .size()
                .x
        })
    };

    if measure(text) <= max_width {
        return text.to_string();
    }

    // Место под саму «…»: без неё обрезка бессмысленна.
    let target = (max_width - measure("…")).max(0.0);
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len()); // lo — влезает, hi — нет
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        let prefix: String = chars[..mid].iter().collect();
        if measure(&prefix) <= target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push('…');
    out
}

/// Собрать строки текущего каталога с учётом фильтров.
fn collect_rows(app: &App) -> Vec<Row> {
    let indices = app.visible_files();
    let session = match &app.session {
        Some(s) => s,
        None => return Vec::new(),
    };
    indices
        .into_iter()
        .filter_map(|i| session.fs.nodes.get(i))
        .map(|n| Row {
            index: n.index,
            name: n.name.clone(),
            size: n.data_length,
            deleted: n.deleted,
            status: n.status,
        })
        .collect()
}

/// Дочерние узлы каталога (клонирование для разрыва заимствования).
fn children_of_session(app: &App, index: usize) -> Vec<TreeItem> {
    match &app.session {
        Some(s) => s
            .fs
            .children_of(index)
            .map(|n| TreeItem {
                index: n.index,
                name: n.name.clone(),
                is_dir: n.is_directory,
                deleted: n.deleted,
            })
            .collect(),
        None => Vec::new(),
    }
}

fn render_tree(ui: &mut egui::Ui, app: &mut App, items: Vec<TreeItem>, depth: usize) {
    for item in items {
        let selected = app.selected_dir == item.index;
        let expanded = app.expanded.contains(&item.index);

        ui.horizontal(|ui| {
            ui.add_space(depth as f32 * 12.0);

            if item.is_dir {
                // «+»/«-» вместо ▸/▾: этих глифов нет в шрифтовом наборе egui
                // (Ubuntu-Light/NotoEmoji/emoji-icon-font) и они рисуются
                // квадратом.
                let arrow = if expanded { "-" } else { "+" };
                if ui.small_button(arrow).clicked() {
                    if expanded {
                        app.expanded.remove(&item.index);
                    } else {
                        app.expanded.insert(item.index);
                    }
                }
                let mut label = item.name.clone();
                if item.deleted {
                    label.push_str(" (del.)");
                }
                // Длинное имя обрезаем троеточием, чтобы панель не уезжала
                // за правый край; целиком — во всплывающей подсказке.
                let shown = truncate_to_width(ui, &label, ui.available_width() - 4.0);
                let truncated = shown != label;
                let response = ui.selectable_label(selected, shown);
                if response.clicked() {
                    // Переход сворачивает чужие ветки и раскрывает предков
                    // каталога — включая корневую строку «/».
                    app.select_dir(item.index);
                }
                if truncated {
                    response.on_hover_text(&label);
                }
            } else {
                ui.add_space(20.0);
                let shown = truncate_to_width(ui, &item.name, ui.available_width() - 4.0);
                let truncated = shown != item.name;
                let response = ui.weak(shown);
                if truncated {
                    response.on_hover_text(&item.name);
                }
            }
        });

        if item.is_dir && expanded {
            let children = children_of_session(app, item.index);
            render_tree(ui, app, children, depth + 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_names_get_ellipsis() {
        let ctx = egui::Context::default();
        let mut long_shown = String::new();
        let mut short_shown = String::new();

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let long = "очень_длинное_имя_файла_".repeat(20);
                long_shown = truncate_to_width(ui, &long, 120.0);
                short_shown = truncate_to_width(ui, "hello.txt", 400.0);
            });
        });

        // Длинная строка обрезана, заканчивается троеточием и сильно короче
        // оригинала (120 px ≈ 15-20 знаков).
        assert!(long_shown.ends_with('…'), "{long_shown}");
        assert!(
            long_shown.chars().count() < 50,
            "строка должна быть обрезана: {}",
            long_shown.chars().count()
        );

        // Короткая строка возвращается без изменений.
        assert_eq!(short_shown, "hello.txt");
    }

    #[test]
    fn truncate_never_panics_on_empty_budget() {
        let ctx = egui::Context::default();
        let mut zero = String::new();
        let mut negative = String::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                zero = truncate_to_width(ui, "abc", 0.0);
                negative = truncate_to_width(ui, "abc", -5.0);
            });
        });
        assert!(zero.is_empty());
        assert!(negative.is_empty());
    }
}
