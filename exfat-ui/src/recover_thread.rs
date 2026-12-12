//! Фоновый поток восстановления: пакетное извлечение с прогрессом.

use std::path::PathBuf;
use std::sync::mpsc::Sender;

use exfat_core::recovery::{batch_recover_with, target_on_source_volume};

use crate::app::{RecoverMsg, Session};

/// Запустить восстановление в отдельном потоке.
///
/// Сессия (устройство + том + дерево) перемещается в поток и возвращается
/// обратно вместе с отчётом, чтобы UI мог продолжить работу.
pub fn spawn(
    session: Session,
    indices: Vec<usize>,
    target_dir: String,
    tx: Sender<RecoverMsg>,
) {
    std::thread::spawn(move || {
        let Session {
            device_path: dev_path,
            mut device,
            mut volume,
            fs,
        } = session;

        let target = PathBuf::from(&target_dir);

        // Защита: цель не должна совпадать со сканируемым томом.
        if target_on_source_volume(&target, &dev_path) {
            let message = format!(
                "The target folder '{target_dir}' is on the volume being scanned.\n\
                 Choose a different folder for recovery."
            );
            let back = Session {
                device_path: dev_path,
                device,
                volume,
                fs,
            };
            let _ = tx.send(RecoverMsg::Failed(message, Box::new(back)));
            return;
        }

        let report = batch_recover_with(
            &fs,
            &mut *device,
            &mut volume,
            &indices,
            &dev_path,
            &target,
            &mut |done, total| {
                let _ = tx.send(RecoverMsg::Progress(done, total));
            },
        );

        let back = Session {
            device_path: dev_path,
            device,
            volume,
            fs,
        };
        let _ = tx.send(RecoverMsg::Done(report, Box::new(back)));
    });
}
