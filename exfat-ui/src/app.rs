//! Состояние приложения и маршрутизация экранов.

use std::collections::HashSet;
use std::sync::mpsc::Receiver;

use eframe::egui;

use exfat_core::device::BlockDevice;
use exfat_core::scan::DetectedDevice;
use exfat_core::recovery::RecoveryReport;
use exfat_core::vfs::{ScanProgress, VirtualFileSystem};
use exfat_core::volume::Volume;

use crate::{recover_thread, scan_thread};

/// Текущий экран.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// Экран 1: выбор диска / образа.
    DiskSelect,
    /// Экран 2: файловый менеджер.
    FileManager,
}

/// Открытая сессия: устройство + том + дерево файлов.
///
/// Перемещается в фоновый поток восстановления и возвращается обратно.
pub struct Session {
    pub device_path: String,
    pub device: Box<dyn BlockDevice>,
    pub volume: Volume,
    pub fs: VirtualFileSystem,
}

/// Сообщения фонового сканирования.
pub enum ScanMsg {
    Progress(ScanProgress, String),
    Done(Box<Session>),
    Failed(String),
}

/// Сообщения фонового перечисления носителей.
pub enum DevicesMsg {
    Done(Vec<DetectedDevice>),
}

/// Сообщения фонового восстановления.
pub enum RecoverMsg {
    /// Прогресс: обработано файлов из общего числа.
    Progress(usize, usize),
    Done(RecoveryReport, Box<Session>),
    /// Ошибка; сессия возвращается, чтобы пользователь мог исправить путь.
    Failed(String, Box<Session>),
}

/// Прогресс восстановления (в файлах).
#[derive(Debug, Clone, Copy, Default)]
pub struct RecoverProgress {
    pub done: usize,
    pub total: usize,
}

pub struct App {
    pub screen: Screen,

    // --- Экран 1 ---
    pub devices: Vec<DetectedDevice>,
    pub devices_rx: Option<Receiver<DevicesMsg>>,
    pub selected_device: Option<usize>,
    /// HWND главного окна (0 — не получен): владелец нативного диалога
    /// выбора файла. Обновляется каждый кадр из `eframe::Frame`.
    pub native_hwnd: usize,
    pub notice: Option<String>,
    /// Флажок «Carving» на экране выбора диска (под большой кнопкой Open):
    /// искать сигнатуры JPEG/PNG/PDF/ZIP в свободном пространстве при
    /// сканировании (папка $CarvedFiles).
    pub carve: bool,

    // --- Сканирование ---
    pub scan_rx: Option<Receiver<ScanMsg>>,
    pub scanning: bool,
    pub scan_stage: String,
    pub progress: ScanProgress,

    // --- Экран 2 ---
    pub session: Option<Session>,
    pub selected_dir: usize,
    pub filter: String,
    pub only_deleted: bool,
    pub checked: HashSet<usize>,
    pub expanded: HashSet<usize>,

    // --- Восстановление ---
    pub target_dir: String,
    pub recovering: bool,
    pub recover_progress: RecoverProgress,
    pub recover_rx: Option<Receiver<RecoverMsg>>,
    pub report: Option<RecoveryReport>,
    pub show_report: bool,
    pub report_error: Option<String>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // Тёмная тема по умолчанию — меньше нагрузки на глаза при работе
        // с большими таблицами.
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        Self::new_headless()
    }

    /// Конструктор без `CreationContext` (для headless-тестов).
    pub fn new_headless() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        // Перечисление носителей — I/O, выносим в фон.
        std::thread::spawn(move || {
            let devices = exfat_core::scan::scan_system();
            let _ = tx.send(DevicesMsg::Done(devices));
        });

        // Папка восстановления по умолчанию.
        let mut target_dir = std::env::temp_dir();
        target_dir.push("exfat_recovered");

        App {
            screen: Screen::DiskSelect,
            devices: Vec::new(),
            devices_rx: Some(rx),
            selected_device: None,
            native_hwnd: 0,
            notice: None,
            carve: true,
            scan_rx: None,
            scanning: false,
            scan_stage: String::new(),
            progress: ScanProgress::default(),
            session: None,
            selected_dir: 0,
            filter: String::new(),
            only_deleted: false,
            checked: HashSet::new(),
            expanded: HashSet::new(),
            target_dir: target_dir.display().to_string(),
            recovering: false,
            recover_progress: RecoverProgress::default(),
            recover_rx: None,
            report: None,
            show_report: false,
            report_error: None,
        }
    }

    /// Начать фоновое сканирование выбранного носителя/образа.
    pub fn start_scan(&mut self, path: String, kind: exfat_core::scan::DeviceKind) {
        if self.scanning {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.scan_rx = Some(rx);
        self.scanning = true;
        self.scan_stage = "Connecting…".to_string();
        self.progress = ScanProgress::default();
        self.notice = None;
        self.screen = Screen::FileManager;
        self.session = None;
        self.checked.clear();

        // Карвинг — только по флажку с экрана выбора диска: без него
        // сканирование лишь читает дерево файлов ($CarvedFiles не будет).
        scan_thread::spawn(path, kind, self.carve, tx);
    }

    /// Начать фоновое восстановление отмеченных файлов.
    pub fn start_recovery(&mut self) {
        let session = match self.session.take() {
            Some(s) => s,
            None => return,
        };
        if self.recovering {
            self.session = Some(session);
            return;
        }

        let mut indices: Vec<usize> = self.checked.iter().copied().collect();
        indices.sort_unstable();
        if indices.is_empty() {
            self.session = Some(session);
            self.notice = Some("Select at least one file to recover.".to_string());
            return;
        }

        let target = self.target_dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.recover_rx = Some(rx);
        self.recovering = true;
        self.recover_progress = RecoverProgress {
            done: 0,
            total: indices.len(),
        };
        self.report = None;
        self.show_report = false;
        self.report_error = None;

        recover_thread::spawn(session, indices, target, tx);
    }

    /// Опросить каналы фоновых потоков (вызывается каждый кадр).
    pub fn poll(&mut self, ctx: &egui::Context) {
        let mut repaint = false;

        if let Some(rx) = self.devices_rx.take() {
            match rx.try_recv() {
                Ok(DevicesMsg::Done(devices)) => {
                    self.devices = devices;
                    if self.selected_device.is_none() && !self.devices.is_empty() {
                        // По умолчанию выделяем первый exFAT-носитель.
                        self.selected_device = self
                            .devices
                            .iter()
                            .position(|d| d.is_exfat)
                            .or(Some(0));
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.devices_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
            repaint = true;
        }

        if let Some(rx) = self.scan_rx.take() {
            let mut keep = true;
            loop {
                match rx.try_recv() {
                    Ok(ScanMsg::Progress(p, stage)) => {
                        self.progress = p;
                        self.scan_stage = stage;
                        repaint = true;
                    }
                    Ok(ScanMsg::Done(session)) => {
                        self.progress = ScanProgress::default();
                        self.scan_stage = String::new();
                        self.scanning = false;
                        self.selected_dir = session.fs.root;
                        self.expanded.clear();
                        self.expanded.insert(session.fs.root);
                        self.filter.clear();
                        self.only_deleted = false;
                        self.session = Some(*session);
                        repaint = true;
                        keep = false;
                        break;
                    }
                    Ok(ScanMsg::Failed(message)) => {
                        self.scanning = false;
                        self.scan_stage = String::new();
                        self.screen = Screen::DiskSelect;
                        self.notice = Some(message);
                        repaint = true;
                        keep = false;
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.scanning = false;
                        keep = false;
                        break;
                    }
                }
            }
            if keep {
                self.scan_rx = Some(rx);
            }
        }

        if let Some(rx) = self.recover_rx.take() {
            let mut keep = true;
            loop {
                match rx.try_recv() {
                    Ok(RecoverMsg::Progress(done, total)) => {
                        self.recover_progress = RecoverProgress { done, total };
                        repaint = true;
                    }
                    Ok(RecoverMsg::Done(report, session)) => {
                        self.recovering = false;
                        self.recover_progress = RecoverProgress::default();
                        self.session = Some(*session);
                        self.report = Some(report);
                        self.show_report = true;
                        repaint = true;
                        keep = false;
                        break;
                    }
                    Ok(RecoverMsg::Failed(message, session)) => {
                        self.recovering = false;
                        self.recover_progress = RecoverProgress::default();
                        self.session = Some(*session);
                        self.report_error = Some(message);
                        self.show_report = true;
                        repaint = true;
                        keep = false;
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.recovering = false;
                        keep = false;
                        break;
                    }
                }
            }
            if keep {
                self.recover_rx = Some(rx);
            }
        }

        if repaint {
            ctx.request_repaint();
        }
    }

    /// Отрисовать текущий экран (вызывается из `eframe::App::update`
    /// и из headless-тестов).
    pub fn render(&mut self, ctx: &egui::Context) {
        self.poll(ctx);

        match self.screen {
            Screen::DiskSelect => crate::ui_disk::show(self, ctx),
            Screen::FileManager => crate::ui_files::show(self, ctx),
        }

        if self.show_report {
            crate::ui_report::show(self, ctx);
        }
    }

    /// Перейти в каталог `index`.
    ///
    /// Заодно дерево приводится в каноническое состояние: раскрыты только
    /// `index` и его предки до корня, все остальные ветки свёрнуты. Поэтому
    /// при переходе строка каталога и его родители всегда на виду, а чужие
    /// ветки не засоряют дерево. Повторный клик по уже открытому каталогу
    /// (в том числе по корневой строке) просто возвращает это состояние.
    pub fn select_dir(&mut self, index: usize) {
        self.selected_dir = index;
        self.expanded.clear();

        // Идём от каталога вверх, пока не упрёмся в корень (у корня
        // родителя нет — цепочка предков заканчивается).
        let mut cursor = Some(index);
        let mut steps = 0;
        while let Some(i) = cursor {
            self.expanded.insert(i);
            steps += 1;
            if steps >= 64 {
                break; // защита от цикла в повреждённом дереве
            }
            cursor = self
                .session
                .as_ref()
                .and_then(|s| s.fs.parent_of(i))
                .filter(|&p| p != i);
        }

        // Корень раскрыт всегда: если цепочка предков оборвалась (битый
        // узел без parent), текущий каталог всё равно должен быть виден.
        if let Some(session) = &self.session {
            self.expanded.insert(session.fs.root);
        }
    }

    /// Индексы файлов в текущем каталоге с учётом фильтров.
    pub fn visible_files(&self) -> Vec<usize> {
        let fs = match &self.session {
            Some(s) => &s.fs,
            None => return Vec::new(),
        };
        let query = self.filter.trim().to_lowercase();
        let mut out = Vec::new();
        for child in fs.children_of(self.selected_dir) {
            if child.is_directory {
                continue;
            }
            if self.only_deleted && !child.deleted {
                continue;
            }
            if !query.is_empty() && !child.name.to_lowercase().contains(&query) {
                continue;
            }
            out.push(child.index);
        }
        out
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // HWND окна нужен нативному диалогу выбора файла (см. `file_dialog`).
        self.native_hwnd = crate::file_dialog::owner_hwnd(frame);
        self.render(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exfat_core::device::ImageFileDevice;
    use exfat_core::recovery::{RecoveryReport, RecoveryFailure, FileResult};
    use exfat_core::testimg::Layout;
    use exfat_core::vfs::VirtualFileSystem;
    use exfat_core::volume::Volume;

    /// Прогнать несколько кадров без окна (headless).
    fn run_frames(app: &mut App, ctx: &egui::Context, frames: usize) {
        for _ in 0..frames {
            let _ = ctx.run(egui::RawInput::default(), |ctx| app.render(ctx));
        }
    }

    fn temp_image(name: &str) -> String {
        let img = Layout::default().build();
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_ui_test_{}_{name}", std::process::id()));
        std::fs::write(&p, &img).expect("запись тестового образа");
        p.display().to_string()
    }

    #[test]
    fn disk_screen_renders_headless() {
        let ctx = egui::Context::default();
        let mut app = App::new_headless();
        run_frames(&mut app, &ctx, 3);
        assert_eq!(app.screen, Screen::DiskSelect);
        assert!(app.session.is_none());
    }

    #[test]
    fn select_dir_collapses_other_branches() {
        let path = temp_image("nav.img");
        let mut device = ImageFileDevice::open(&path).expect("открытие образа");
        let mut volume = Volume::open(&mut device).expect("открытие тома");
        let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("VFS");

        // В тестовом образе есть каталог docs/ внутри корня.
        let docs = fs
            .children_of(fs.root)
            .find(|n| n.name == "docs")
            .map(|n| n.index)
            .expect("каталог docs в тестовом образе");

        let mut app = App::new_headless();
        app.session = Some(Session {
            device_path: path.clone(),
            device: Box::new(device),
            volume,
            fs,
        });
        app.screen = Screen::FileManager;
        let root = app.session.as_ref().expect("сессия").fs.root;
        app.selected_dir = root;

        // «Раскрыто всё подряд»: корень и все его прямые дети.
        app.expanded.clear();
        app.expanded.insert(root);
        let root_children: Vec<usize> = app
            .session
            .as_ref()
            .expect("сессия")
            .fs
            .children_of(root)
            .map(|n| n.index)
            .collect();
        assert!(root_children.len() >= 2, "нужно несколько детей в корне");
        for index in root_children {
            app.expanded.insert(index);
        }

        // Переход в docs сворачивает чужие ветки, оставляя предков.
        app.select_dir(docs);
        assert_eq!(app.selected_dir, docs);
        assert!(app.expanded.contains(&root), "корень должен остаться раскрытым");
        assert!(app.expanded.contains(&docs));
        assert_eq!(
            app.expanded.len(),
            2,
            "чужие ветки должны свернуться: {:?}",
            app.expanded
        );

        // Переход в корень сворачивает вообще всё, кроме корня.
        app.select_dir(root);
        assert_eq!(app.expanded.len(), 1);
        assert!(app.expanded.contains(&root));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn file_manager_screen_renders_with_session() {
        let path = temp_image("fm.img");
        let mut device = ImageFileDevice::open(&path).expect("открытие образа");
        let mut volume = Volume::open(&mut device).expect("открытие тома");
        let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("VFS");

        let mut app = App::new_headless();
        app.session = Some(Session {
            device_path: path.clone(),
            device: Box::new(device),
            volume,
            fs,
        });
        app.screen = Screen::FileManager;
        app.selected_dir = 0;
        app.expanded.insert(0);

        let ctx = egui::Context::default();
        run_frames(&mut app, &ctx, 3);

        // Переход в подкаталог docs.
        let docs = app
            .session
            .as_ref()
            .expect("сессия")
            .fs
            .children_of(0)
            .find(|n| n.name == "docs")
            .map(|n| n.index);
        if let Some(index) = docs {
            app.selected_dir = index;
            run_frames(&mut app, &ctx, 2);
        }

        // Фильтры не должны ронять интерфейс.
        app.filter = "txt".to_string();
        app.only_deleted = true;
        run_frames(&mut app, &ctx, 2);
        let _ = app.visible_files();

        // Выделение файлов для восстановления.
        for index in app.visible_files() {
            app.checked.insert(index);
        }
        run_frames(&mut app, &ctx, 2);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn report_window_renders() {
        let mut app = App::new_headless();
        app.show_report = true;
        app.report = Some(RecoveryReport {
            results: vec![
                FileResult {
                    source_path: "/hello.txt".into(),
                    target_name: "hello.txt".into(),
                    bytes_written: 13,
                    bytes_expected: 13,
                    damaged: false,
                    contiguous_fallback: false,
                    failure: None,
                },
                FileResult {
                    source_path: "/gone.txt".into(),
                    target_name: String::new(),
                    bytes_written: 0,
                    bytes_expected: 1024,
                    damaged: false,
                    contiguous_fallback: false,
                    failure: Some(RecoveryFailure::Overwritten),
                },
            ],
            target_dir: std::env::temp_dir(),
        });

        let ctx = egui::Context::default();
        run_frames(&mut app, &ctx, 3);
        assert!(app.show_report, "окно отчёта должно остаться открытым");
    }

    /// Дождаться `Done` от фонового сканирования (с таймаутом).
    fn scan_blocking(path: &str, carve: bool) -> Session {
        let (tx, rx) = std::sync::mpsc::channel();
        crate::scan_thread::spawn(
            path.to_string(),
            exfat_core::scan::DeviceKind::Image,
            carve,
            tx,
        );
        loop {
            match rx.recv_timeout(std::time::Duration::from_secs(30)) {
                Ok(ScanMsg::Done(session)) => return *session,
                Ok(ScanMsg::Failed(message)) => panic!("сканирование не удалось: {message}"),
                Ok(ScanMsg::Progress(..)) => continue,
                Err(e) => panic!("канал сканирования закрыт: {e}"),
            }
        }
    }

    #[test]
    fn background_scan_builds_tree_and_carved_files() {
        let path = temp_image("bgscan.img");
        let session = scan_blocking(&path, true);

        // Дерево построено.
        assert!(session.fs.nodes.len() > 1, "дерево должно содержать узлы");
        let root_names: Vec<&str> = session
            .fs
            .children_of(session.fs.root)
            .map(|n| n.name.as_str())
            .collect();
        assert!(root_names.contains(&"hello.txt"), "{root_names:?}");

        // Карвинг нашёл сигнатуры в свободных кластерах.
        let carved = session
            .fs
            .nodes
            .iter()
            .find(|n| n.is_directory && n.name == exfat_core::vfs::CARVED_FILES_DIR)
            .expect("папка $CarvedFiles после карвинга");
        assert_eq!(carved.children.len(), 2, "ожидались JPEG и PNG");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn background_scan_without_carving_skips_signatures() {
        let path = temp_image("nocarve.img");
        let session = scan_blocking(&path, false);
        let has_carved = session
            .fs
            .nodes
            .iter()
            .any(|n| n.is_directory && n.name == exfat_core::vfs::CARVED_FILES_DIR);
        assert!(!has_carved, "без карвинга папки $CarvedFiles быть не должно");

        std::fs::remove_file(&path).ok();
    }

    /// Дождаться завершения сканирования, запущенного `App::start_scan`.
    fn scan_via_app(app: &mut App, ctx: &egui::Context) -> Session {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while app.scanning {
            assert!(
                std::time::Instant::now() < deadline,
                "сканирование не завершилось: {}",
                app.scan_stage
            );
            app.poll(ctx);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        match app.session.take() {
            Some(session) => session,
            None => panic!("сканирование не удалось: {:?}", app.notice),
        }
    }

    /// Карвинг запускается только при выставленном флажке `App::carve`
    /// (галочка на экране выбора диска под большой кнопкой Open).
    #[test]
    fn start_scan_carving_follows_flag() {
        let path = temp_image("carve_flag.img");
        let ctx = egui::Context::default();
        let mut app = App::new_headless();
        app.devices_rx = None;

        // По умолчанию флажок установлен — прежнее поведение сохраняется.
        assert!(app.carve, "карвинг должен быть включён по умолчанию");

        // Флаг снят: дерево читается, сигнатуры в свободном пространстве
        // не ищутся.
        app.carve = false;
        app.start_scan(path.clone(), exfat_core::scan::DeviceKind::Image);
        let session = scan_via_app(&mut app, &ctx);
        let has_carved = session
            .fs
            .nodes
            .iter()
            .any(|n| n.is_directory && n.name == exfat_core::vfs::CARVED_FILES_DIR);
        assert!(!has_carved, "без флага папки $CarvedFiles быть не должно");

        // Флаг установлен: карвинг находит JPEG и PNG.
        app.carve = true;
        app.start_scan(path.clone(), exfat_core::scan::DeviceKind::Image);
        let session = scan_via_app(&mut app, &ctx);
        let carved = session
            .fs
            .nodes
            .iter()
            .find(|n| n.is_directory && n.name == exfat_core::vfs::CARVED_FILES_DIR)
            .expect("папка $CarvedFiles при выставленном флаге");
        assert_eq!(carved.children.len(), 2, "ожидались JPEG и PNG");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn background_recovery_returns_report_and_session() {
        let path = temp_image("bgrec.img");
        let session = scan_blocking(&path, false);

        // Выбираем hello.txt.
        let index = session
            .fs
            .all_files()
            .find(|n| n.name == "hello.txt")
            .map(|n| n.index)
            .expect("hello.txt");

        let out = {
            let mut p = std::env::temp_dir();
            p.push(format!("exfat_ui_rec_out_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            p.display().to_string()
        };

        let (tx, rx) = std::sync::mpsc::channel();
        crate::recover_thread::spawn(session, vec![index], out.clone(), tx);

        let (report, back) = loop {
            match rx.recv_timeout(std::time::Duration::from_secs(30)) {
                Ok(RecoverMsg::Progress(..)) => continue,
                Ok(RecoverMsg::Done(report, session)) => break (report, *session),
                Ok(RecoverMsg::Failed(message, _)) => panic!("восстановление не удалось: {message}"),
                Err(e) => panic!("канал восстановления закрыт: {e}"),
            }
        };

        assert_eq!(report.success_count(), 1, "отчёт: {}", report.to_text());
        let restored = std::fs::read(std::path::Path::new(&out).join("hello.txt"))
            .expect("восстановленный файл");
        assert_eq!(restored, b"Hello, exFAT!");

        // Сессия возвращена — можно продолжать работу.
        assert!(!back.fs.nodes.is_empty());
        assert_eq!(back.device_path, path);

        let _ = std::fs::remove_dir_all(&out);
        std::fs::remove_file(&path).ok();
    }
}
