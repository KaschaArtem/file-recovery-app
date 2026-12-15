//! Этап 1 (acceptance): консольное сканирование — определение exFAT-разделов
//! и чтение первых 512 байт VBR из файла-образа.

use exfat_core::scan::{self, DeviceCandidate, DeviceKind};
use exfat_core::testimg::{self, Layout};

/// Временный файл образа (удаляется после теста).
fn write_temp_image(name: &str, bytes: &[u8]) -> String {
    let mut path = std::env::temp_dir();
    path.push(format!("exfat_stage1_{}_{}", std::process::id(), name));
    std::fs::write(&path, bytes).expect("запись тестового образа");
    path.display().to_string()
}

#[test]
fn detects_exfat_image_and_reads_vbr() {
    let layout = Layout::default();
    let img = layout.build();
    let path = write_temp_image("exfat.img", &img);

    let candidate = DeviceCandidate {
        path: path.clone(),
        kind: DeviceKind::Image,
    };

    // 1. Обнаружение: образ распознаётся как exFAT с корректной геометрией.
    let detected = scan::detect(&candidate).expect("детект не должен падать");
    assert!(detected.is_exfat, "образ должен распознаваться как exFAT");
    assert_eq!(detected.sector_size, 512);
    assert_eq!(detected.cluster_size, testimg::CLUSTER_SIZE as u32);
    assert_eq!(detected.serial_number, layout.volume_serial);
    assert_eq!(
        detected.total_size,
        layout.total_sectors() * testimg::SECTOR_SIZE as u64,
        "total_size — размер раздела, без MBR"
    );

    // 2. Чтение VBR первого сектора раздела (критерий приёмки этапа 1).
    let mut device = scan::open_device(&candidate).expect("открытие образа");
    let mut vbr = [0u8; 512];
    let base = layout.partition_lba as u64 * testimg::SECTOR_SIZE as u64;
    let read = device.read_at(base, &mut vbr).expect("чтение VBR");
    assert_eq!(read, 512);
    assert_eq!(&vbr[0x03..0x0B], exfat_core::boot::EXFAT_SIGNATURE);
    assert_eq!(&vbr[0x1FE..0x200], &[0x55, 0xAA]);

    std::fs::remove_file(&path).ok();
}

#[test]
fn rejects_non_exfat_image() {
    // Имитация FAT32-образа: сигнатура не совпадает.
    let mut img = vec![0u8; 4096];
    img[0x52..0x5A].copy_from_slice(b"FAT32   ");
    img[0x1FE] = 0x55;
    img[0x1FF] = 0xAA;
    let path = write_temp_image("fat32.img", &img);

    let candidate = DeviceCandidate {
        path: path.clone(),
        kind: DeviceKind::Image,
    };
    let detected = scan::detect(&candidate).expect("детект не должен падать");
    assert!(!detected.is_exfat, "FAT32-образ не должен считаться exFAT");

    std::fs::remove_file(&path).ok();
}

/// P3-2: exFAT-раздел на **GPT-диске** обнаруживается — VBR находится
/// по LBA из таблицы GPT, а MBR содержит только protective-запись `0xEE`.
#[test]
fn detects_gpt_disk() {
    let layout = Layout::default();
    let mut img = layout.build();
    testimg::wrap_gpt(&mut img, layout.partition_lba);
    let path = write_temp_image("gpt.img", &img);

    let candidate = DeviceCandidate {
        path: path.clone(),
        kind: DeviceKind::Image,
    };
    let detected = scan::detect(&candidate).expect("детект не должен падать");
    assert!(detected.is_exfat, "GPT-раздел с exFAT должен распознаваться");
    assert_eq!(detected.sector_size, 512);
    assert_eq!(detected.serial_number, layout.volume_serial);

    std::fs::remove_file(&path).ok();
}

#[test]
fn enumerates_candidates_without_panicking() {
    // На машине без прав администратора список может быть пуст — важно,
    // что перечисление не паникует и не возвращает мусор.
    let candidates = scan::enumerate_candidates();
    for candidate in &candidates {
        assert!(candidate.path.starts_with("\\\\.\\"), "путь должен быть Win32-путём");
    }
    let _ = scan::scan_system();
}
