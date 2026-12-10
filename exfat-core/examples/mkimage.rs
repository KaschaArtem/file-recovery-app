//! Генерация демонстрационного exFAT-образа для ручного тестирования.
//!
//! Образ содержит дерево из вложенных папок, активные и удалённые файлы
//! с разными статусами восстанавливаемости и одну «потерявшуюся» цепочку.
//!
//! Расширение выходного файла `.vhd` — образ оборачивается в fixed VHD,
//! который монтируется Проводником Windows (ПКМ → «Смонтировать»); raw
//! `.img` проводником нативно не поддерживается.
//!
//! Запуск: `cargo run -p exfat-core --example mkimage -- выход.img`
//! Просмотр: `cargo run -p exfat-core --example scan -- выход.img`

use exfat_core::testimg::{self, Layout};

fn main() {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "demo.img".to_string());

    let layout = Layout::default();
    // build() уже включает каталоги, записи файлов и их данные.
    let img = layout.build();

    // .vhd — fixed VHD (Проводник: ПКМ → «Смонтировать»), иначе raw-образ.
    let lower = out.to_lowercase();
    let (bytes, note) = if lower.ends_with(".vhd") {
        (testimg::wrap_vhd(&img), ", fixed VHD")
    } else {
        (img, "")
    };

    match std::fs::write(&out, &bytes) {
        Ok(()) => println!(
            "Image written '{out}': {} bytes ({} sectors of 512 B, cluster {} B{note})",
            bytes.len(),
            layout.total_sectors(),
            testimg::CLUSTER_SIZE
        ),
        Err(e) => eprintln!("Failed to write '{out}': {e}"),
    }
}
