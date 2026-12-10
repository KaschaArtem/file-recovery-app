//! Этап 2 (acceptance): разбор загрузочных структур и системных таблиц exFAT.
//!
//! Тесты выполняются на синтетическом `.img`-образе (см. `testimg`),
//! который полностью соответствует спецификации.

use exfat_core::boot;
use exfat_core::device::ImageFileDevice;
use exfat_core::fat::FAT_EOC;
use exfat_core::testimg::{self, Layout};
use exfat_core::volume::{BootSource, Volume};
use exfat_core::RecoveryError;

fn temp_image(name: &str, bytes: &[u8]) -> String {
    let mut path = std::env::temp_dir();
    path.push(format!("exfat_stage2_{}_{}", std::process::id(), name));
    std::fs::write(&path, bytes).expect("запись тестового образа");
    path.display().to_string()
}

fn open_volume(name: &str, bytes: &[u8]) -> (String, Volume) {
    let path = temp_image(name, bytes);
    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let volume = Volume::open(&mut device).expect("открытие тома");
    (path, volume)
}

#[test]
fn parses_geometry_and_cluster_offsets() {
    let layout = Layout::default();
    let img = layout.build();
    let (path, volume) = open_volume("geometry.img", &img);

    // Источник загрузочного сектора и контрольная сумма.
    assert_eq!(volume.boot_source, BootSource::Main);

    // Размер тома и секторов/кластеров.
    assert_eq!(
        volume.total_size,
        layout.total_sectors() * testimg::SECTOR_SIZE as u64,
        "total_size — размер раздела, без MBR"
    );
    assert_eq!(volume.sector_size, 512);
    assert_eq!(volume.cluster_size, testimg::CLUSTER_SIZE as u64);
    assert_eq!(volume.boot.cluster_count, layout.cluster_count);
    assert_eq!(volume.boot.volume_length, layout.total_sectors());

    // Точное совпадение рассчитанных смещений кластеров.
    for cluster in [2u32, 3, 4, 5, 100, 257] {
        assert_eq!(
            volume.cluster_offset(cluster),
            layout.cluster_offset(cluster),
            "смещение кластера {cluster} рассчитано неверно"
        );
    }
    assert_eq!(volume.cluster_offset(0), None);
    assert_eq!(volume.cluster_offset(1), None);

    // Контрольная сумма Main Boot Region сходится; Backup — точная копия
    // Main в тестовом образе, поэтому его сумма тоже сходится.
    // Регионы лежат внутри раздела: base = LBA раздела.
    let base = layout.partition_lba as u64;
    let mut device = ImageFileDevice::open(&path).expect("открытие");
    assert!(boot::verify_boot_checksum(&mut device, base).expect("проверка main"));
    assert!(boot::verify_boot_checksum(&mut device, base + 12).expect("проверка backup"));
    assert_eq!(
        volume.boot.base_sector, base,
        "том должен быть открыт по LBA раздела"
    );

    std::fs::remove_file(&path).ok();
}

#[test]
fn loads_fat_bitmap_and_upcase() {
    let layout = Layout::default();
    let img = layout.build();
    let (path, mut volume) = open_volume("tables.img", &img);

    // FAT: системные кластеры — концы цепочек (EOC).
    let mut device = ImageFileDevice::open(&path).expect("открытие");
    assert!(volume.fat.next(&mut device, layout.bitmap_cluster).is_ok());
    assert_eq!(
        volume.fat.next(&mut device, layout.bitmap_cluster).unwrap(),
        None,
        "кластер битовой карты должен быть EOC"
    );
    assert_eq!(
        volume.fat.next(&mut device, layout.root_cluster).unwrap(),
        None,
        "корневой каталог должен быть EOC"
    );
    // Цепочка корня — ровно один кластер.
    let chain = volume
        .fat
        .chain(&mut device, layout.root_cluster, 16)
        .expect("цепочка");
    assert_eq!(chain, vec![layout.root_cluster]);

    // Allocation Bitmap: системные кластеры заняты, остальные свободны.
    assert!(volume.bitmap.is_allocated(layout.bitmap_cluster));
    assert!(volume.bitmap.is_allocated(layout.upcase_cluster));
    assert!(volume.bitmap.is_allocated(layout.root_cluster));
    assert!(volume.bitmap.is_free(100));
    assert!(volume.bitmap.is_free(200));

    // Up-case Table: регистронезависимое сравнение ASCII.
    assert_eq!(volume.upcase.to_upper(b'a' as u16), b'A' as u16);
    assert_eq!(volume.upcase.to_upper(b'Z' as u16), b'Z' as u16);
    assert_eq!(volume.upcase.to_upper_str("Doc.TXT"), "DOC.TXT");

    std::fs::remove_file(&path).ok();
}

#[test]
fn detects_corrupted_main_and_falls_back_to_backup() {
    let layout = Layout::default();
    let mut img = layout.build();
    let base = layout.partition_lba as usize * testimg::SECTOR_SIZE;

    // Портим Main Boot Sector: меняем байт в коде загрузчика (не в полях),
    // из-за чего контрольная сумма перестаёт сходиться.
    img[base + 0x80] ^= 0xFF;

    let (path, volume) = open_volume("fallback.img", &img);
    assert_eq!(
        volume.boot_source,
        BootSource::Backup,
        "том должен открыться из Backup Boot Region"
    );
    // Геометрия из Backup идентична.
    assert_eq!(
        volume.total_size,
        layout.total_sectors() * testimg::SECTOR_SIZE as u64
    );
    assert_eq!(volume.boot.volume_serial_number, layout.volume_serial);

    std::fs::remove_file(&path).ok();
}

#[test]
fn fails_cleanly_when_both_boot_regions_corrupted() {
    let layout = Layout::default();
    let mut img = layout.build();
    let base = layout.partition_lba as usize * testimg::SECTOR_SIZE;

    // Портим и Main, и Backup VBR (сигнатуры).
    img[base + 0x03] = b'X';
    img[base + 12 * 512 + 0x03] = b'X';

    let path = temp_image("both_bad.img", &img);
    let mut device = ImageFileDevice::open(&path).expect("открытие");
    let result = Volume::open(&mut device);
    assert!(
        matches!(result, Err(RecoveryError::Parse(_))),
        "ожидалась ошибка парсинга, получено: {:?}",
        result.err().map(|e| e.to_string())
    );

    std::fs::remove_file(&path).ok();
}

#[test]
fn volume_label_found_in_root_directory() {
    let layout = Layout::default();
    let img = layout.build();
    let (path, volume) = open_volume("label.img", &img);
    assert_eq!(volume.volume_label.as_deref(), Some("TESTVOL"));
    std::fs::remove_file(&path).ok();
}

#[test]
fn opens_superfloppy_image_without_partition_table() {
    // Образ без таблицы разделов: VBR сразу в секторе 0.
    let layout = Layout {
        partition_lba: 0,
        ..Layout::default()
    };
    let img = layout.build();
    let (path, volume) = open_volume("superfloppy.img", &img);
    assert_eq!(volume.boot_source, BootSource::Main);
    assert_eq!(volume.boot.base_sector, 0, "superfloppy: том в секторе 0");
    assert_eq!(volume.volume_label.as_deref(), Some("TESTVOL"));
    std::fs::remove_file(&path).ok();
}

#[test]
fn probe_detects_exfat_through_mbr_partition() {
    let layout = Layout::default();
    let img = layout.build();
    let path = temp_image("probe_mbr.img", &img);

    let candidate = exfat_core::scan::DeviceCandidate {
        path: path.clone(),
        kind: exfat_core::scan::DeviceKind::Image,
    };
    let detected = exfat_core::scan::detect(&candidate).expect("сканирование образа");
    assert!(detected.is_exfat, "MBR-раздел exFAT должен быть распознан");
    assert_eq!(detected.cluster_size, testimg::CLUSTER_SIZE as u32);
    assert_eq!(detected.serial_number, layout.volume_serial);
    assert_eq!(detected.sector_size, 512);

    std::fs::remove_file(&path).ok();
}

#[test]
fn probe_detects_superfloppy_image() {
    let layout = Layout {
        partition_lba: 0,
        ..Layout::default()
    };
    let img = layout.build();
    let path = temp_image("probe_super.img", &img);

    let candidate = exfat_core::scan::DeviceCandidate {
        path: path.clone(),
        kind: exfat_core::scan::DeviceKind::Image,
    };
    let detected = exfat_core::scan::detect(&candidate).expect("сканирование образа");
    assert!(detected.is_exfat, "superfloppy exFAT должен быть распознан");

    std::fs::remove_file(&path).ok();
}

#[test]
fn probe_reports_non_exfat_when_vbr_destroyed() {
    // Раздел на месте, но VBR затёрт — это не exFAT.
    let layout = Layout::default();
    let mut img = layout.build();
    let base = layout.partition_lba as usize * testimg::SECTOR_SIZE;
    img[base + 0x03..base + 0x0B].copy_from_slice(b"FAT32   ");

    let path = temp_image("probe_fat.img", &img);
    let candidate = exfat_core::scan::DeviceCandidate {
        path: path.clone(),
        kind: exfat_core::scan::DeviceKind::Image,
    };
    let detected = exfat_core::scan::detect(&candidate).expect("сканирование образа");
    assert!(!detected.is_exfat, "чужая ФС не должна считаться exFAT");

    std::fs::remove_file(&path).ok();
}

#[test]
fn fat_entry_mask_and_eoc_constant() {
    // Спецификация: EOC = 0x0FFFFFF8..0x0FFFFFFF (28-битные значения FAT).
    assert_eq!(FAT_EOC, 0x0FFF_FFF8);
}
