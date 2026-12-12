//! Фоновый поток сканирования: открытие тома + построение дерева VFS.

use std::sync::mpsc::Sender;

use exfat_core::device::BlockDevice;
use exfat_core::scan::DeviceKind;
use exfat_core::vfs::{ScanProgress, VirtualFileSystem};
use exfat_core::volume::Volume;

use crate::app::{ScanMsg, Session};

/// Запустить сканирование в отдельном потоке.
pub fn spawn(path: String, kind: DeviceKind, carve: bool, tx: Sender<ScanMsg>) {
    std::thread::spawn(move || {
        run(path, kind, carve, &tx);
    });
}

fn run(path: String, kind: DeviceKind, carve: bool, tx: &Sender<ScanMsg>) {
    let _ = tx.send(ScanMsg::Progress(
        ScanProgress::default(),
        format!("Opening {path}…"),
    ));

    // 1. Открытие устройства (строго на чтение).
    let candidate = exfat_core::scan::DeviceCandidate { path: path.clone(), kind };
    let mut device: Box<dyn BlockDevice> = match exfat_core::scan::open_device(&candidate) {
        Ok(d) => d,
        Err(e) => {
            let _ = tx.send(ScanMsg::Failed(format!(
                "Failed to open '{path}': {e}\n\
                 Administrator privileges are required for physical disks."
            )));
            return;
        }
    };

    let _ = tx.send(ScanMsg::Progress(
        ScanProgress::default(),
        "Reading boot area…".to_string(),
    ));

    // 2. Разбор VBR и системных таблиц (с фоллбэком на Backup).
    let mut volume = match Volume::open(&mut *device) {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(ScanMsg::Failed(format!(
                "Failed to parse exFAT volume '{path}': {e}"
            )));
            return;
        }
    };

    // 3. Обход каталогов с отчётом о прогрессе.
    let mut last_sent = std::time::Instant::now();
    let mut progress_cb = |p: ScanProgress| {
        // Ограничиваем частоту сообщений, чтобы не забивать канал.
        if last_sent.elapsed() >= std::time::Duration::from_millis(80) {
            last_sent = std::time::Instant::now();
            let stage = format!(
                "Directory walk: {} nodes, {} deleted, {} folders",
                p.nodes, p.deleted, p.directories
            );
            let _ = tx.send(ScanMsg::Progress(p, stage));
        }
    };

    let mut fs = match VirtualFileSystem::build_with(&mut volume, &mut *device, &mut progress_cb) {
        Ok(fs) => fs,
        Err(e) => {
            let _ = tx.send(ScanMsg::Failed(format!(
                "Directory walk error for '{path}': {e}"
            )));
            return;
        }
    };

    // 4. Raw Carving: поиск JPEG/PNG/PDF/ZIP в свободном пространстве.
    if carve {
        let _ = tx.send(ScanMsg::Progress(
            ScanProgress::default(),
            "Searching for file signatures (carving)…".to_string(),
        ));
        let mut last = std::time::Instant::now();
        let mut carve_cb = |scanned: u64, total: u64| {
            if last.elapsed() >= std::time::Duration::from_millis(100) {
                last = std::time::Instant::now();
                let _ = tx.send(ScanMsg::Progress(
                    ScanProgress::default(),
                    format!("Carving: scanned {scanned} of {total} free clusters"),
                ));
            }
        };
        match fs.carve_into(&mut *device, &volume, &mut carve_cb) {
            Ok(added) if added > 0 => {
                let _ = tx.send(ScanMsg::Progress(
                    ScanProgress::default(),
                    format!("Carving: {added} files found"),
                ));
            }
            Ok(_) => {}
            Err(e) => {
                // Карвинг — вспомогательная функция: его ошибка не должна
                // отменять уже построенное дерево каталогов.
                let _ = tx.send(ScanMsg::Progress(
                    ScanProgress::default(),
                    format!("Carving skipped: {e}"),
                ));
            }
        }
    }

    let _ = tx.send(ScanMsg::Done(Box::new(Session {
        device_path: path,
        device,
        volume,
        fs,
    })));
}
