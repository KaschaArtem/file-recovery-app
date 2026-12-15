//! Этап 2 (acceptance): разбор загрузочных структур и системных таблиц exFAT.
//!
//! Тесты выполняются на синтетическом `.img`-образе (см. `testimg`),
//! который полностью соответствует спецификации.

use exfat_core::boot;
use exfat_core::device::ImageFileDevice;
use exfat_core::fat::{FAT_BAD, FAT_EOC};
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
    // Регионы лежат внутри раздела: base = LBA раздела, смещения — в байтах.
    let base = layout.partition_lba as u64;
    let mut device = ImageFileDevice::open(&path).expect("открытие");
    let sector_size = testimg::SECTOR_SIZE as u64;
    let region = base * sector_size;
    assert!(
        boot::verify_boot_checksum(&mut device, region, sector_size).expect("проверка main")
    );
    assert!(
        boot::verify_boot_checksum(&mut device, region + 12 * sector_size, sector_size)
            .expect("проверка backup")
    );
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

/// P1-13: ошибка загрузки Up-case Table (нечётная длина) не мешает
/// открытию тома — таблица остаётся пустой, кластер сохраняется.
#[test]
fn opens_volume_when_upcase_table_fails_to_load() {
    let layout = Layout::default();
    let mut img = layout.build();
    let root = layout.cluster_offset(layout.root_cluster).expect("корень") as usize;

    // Найдем запись 0x82 в корне и испортим DataLength (нечётное число).
    let mut patched = false;
    for entry in img[root..root + 4096].as_chunks_mut::<32>().0.iter_mut() {
        if entry[0] == 0x82 {
            entry[24..32].copy_from_slice(&5u64.to_le_bytes());
            patched = true;
            break;
        }
    }
    assert!(patched, "запись 0x82 не найдена в корне");

    let path = temp_image("bad_upcase.img", &img);
    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let volume = Volume::open(&mut device)
        .expect("ошибка загрузки Up-case Table не должна мешать открытию тома");

    assert!(
        volume.upcase.is_empty(),
        "таблица должна остаться пустой после ошибки загрузки"
    );
    assert_eq!(
        volume.upcase.first_cluster, layout.upcase_cluster,
        "первый кластер берётся из записи 0x82"
    );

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

/// P3-2: том на **GPT-диске** — protective MBR (записей типа exFAT нет),
/// заголовок GPT в LBA 1 и таблица записей с LBA раздела.
#[test]
fn opens_volume_on_gpt_disk() {
    let layout = Layout::default();
    let mut img = layout.build();
    testimg::wrap_gpt(&mut img, layout.partition_lba);
    let path = temp_image("gpt.img", &img);

    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let volume = Volume::open(&mut device).expect("том на GPT-диске должен открываться");
    assert_eq!(volume.boot.volume_serial_number, layout.volume_serial);
    assert_eq!(volume.sector_size, testimg::SECTOR_SIZE as u32);
    assert_eq!(
        volume.boot.base_sector,
        layout.partition_lba as u64,
        "начало тома — LBA раздела из GPT"
    );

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
    // Раздел на месте, но оба VBR (Main и Backup) затёрты — это не exFAT.
    // Раньше достаточно было затереть основной VBR; с фоллбэком на Backup
    // (P0-6) чужой файловой системе нельзя оставлять валидный exFAT-Backup.
    let layout = Layout::default();
    let mut img = layout.build();
    let base = layout.partition_lba as usize * testimg::SECTOR_SIZE;
    img[base + 0x03..base + 0x0B].copy_from_slice(b"FAT32   ");
    img[base + 12 * 512 + 0x03..base + 12 * 512 + 0x0B].copy_from_slice(b"FAT32   ");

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
fn fat_eoc_and_bad_constants() {
    // Спецификация exFAT: FAT-запись — 32 бита; EOC = 0xFFFFFFFF,
    // bad cluster = 0xFFFFFFF7, цепочку обрывают значения от 0xFFFFFFF7.
    assert_eq!(FAT_EOC, 0xFFFF_FFFF);
    assert_eq!(FAT_BAD, 0xFFFF_FFF7);
}

/// P0-6: обнулённый основной VBR не мешает открыть том из Backup Region.
#[test]
fn zeroed_main_vbr_opens_from_backup() {
    let layout = Layout::default();
    let mut img = layout.build();
    let base = layout.partition_lba as usize * testimg::SECTOR_SIZE;
    // Обнуляем весь Main Boot Region раздела (сектора 0..12).
    img[base..base + 12 * testimg::SECTOR_SIZE].fill(0);

    let (path, volume) = open_volume("zeroed_main.img", &img);
    assert_eq!(
        volume.boot_source,
        BootSource::Backup,
        "том должен открыться из Backup Boot Region"
    );
    assert_eq!(volume.boot.volume_serial_number, layout.volume_serial);
    assert_eq!(volume.boot.cluster_count, layout.cluster_count);
    assert_eq!(volume.volume_label.as_deref(), Some("TESTVOL"));

    std::fs::remove_file(&path).ok();
}

/// P0-6: сектор 0 остаётся кандидатом, даже обнулённый — суперфлоппи
/// с повреждённым основным Region открывается из Backup.
#[test]
fn zeroed_sector_zero_opens_superfloppy_from_backup() {
    let layout = Layout {
        partition_lba: 0,
        ..Layout::default()
    };
    let mut img = layout.build();
    // Основной Region суперфлоппи-тома — секторы 0..12.
    img[..12 * testimg::SECTOR_SIZE].fill(0);

    let (path, volume) = open_volume("zeroed_super.img", &img);
    assert_eq!(volume.boot_source, BootSource::Backup);
    assert_eq!(volume.boot.base_sector, 0, "superfloppy: том в секторе 0");
    assert_eq!(volume.boot.volume_serial_number, layout.volume_serial);

    std::fs::remove_file(&path).ok();
}

/// P0-6: если основной VBR не парсится, читается VBR из сектора base + 12.
#[test]
fn destroyed_main_signature_opens_from_backup() {
    let layout = Layout::default();
    let mut img = layout.build();
    let base = layout.partition_lba as usize * testimg::SECTOR_SIZE;
    // Сигнатура основного VBR уничтожена — парсинг падает.
    img[base + 0x03..base + 0x0B].copy_from_slice(b"FAT32   ");

    let (path, volume) = open_volume("nosig_main.img", &img);
    assert_eq!(volume.boot_source, BootSource::Backup);
    assert_eq!(volume.boot.volume_serial_number, layout.volume_serial);

    std::fs::remove_file(&path).ok();
}

/// P0-6: при `BootSource::Backup` геометрия берётся из Backup VBR,
/// а не из повреждённого основного.
#[test]
fn geometry_comes_from_backup_region() {
    let layout = Layout::default();
    let mut img = layout.build();
    let base = layout.partition_lba as usize * testimg::SECTOR_SIZE;
    // Основной VBR парсится, но его геометрия отличается от Backup;
    // изменение байта ломает и контрольную сумму основного Region.
    img[base + 0x64..base + 0x68].copy_from_slice(&0xAAAA_BBBBu32.to_le_bytes());

    let (path, volume) = open_volume("geom_backup.img", &img);
    assert_eq!(volume.boot_source, BootSource::Backup);
    assert_ne!(
        volume.boot.volume_serial_number,
        0xAAAA_BBBB,
        "серийный номер не должен браться из основного VBR"
    );
    assert_eq!(
        volume.boot.volume_serial_number,
        layout.volume_serial,
        "геометрия должна браться из Backup Region"
    );

    std::fs::remove_file(&path).ok();
}

/// Устройство, заявляющее неверный размер сектора.
struct WrongSectorSize {
    inner: ImageFileDevice,
    reported: u32,
}

impl exfat_core::device::BlockDevice for WrongSectorSize {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> exfat_core::error::IoResult<usize> {
        self.inner.read_at(offset, buf)
    }

    fn sector_size(&self) -> u32 {
        self.reported
    }

    fn total_size(&self) -> u64 {
        self.inner.total_size()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }
}

/// P0-6: пробуются размеры сектора 512 и 4096 — ложный размер сектора,
/// заявленный устройством, не мешает открыть том.
#[test]
fn opens_when_device_reports_wrong_sector_size() {
    let layout = Layout::default();
    let img = layout.build();
    let path = temp_image("wrong_sector.img", &img);
    let inner = ImageFileDevice::open(&path).expect("открытие образа");
    let mut device = WrongSectorSize {
        inner,
        reported: 4096,
    };

    let volume = Volume::open(&mut device)
        .expect("том должен открыться, несмотря на ложный размер сектора");
    assert_eq!(volume.boot_source, BootSource::Main);
    assert_eq!(
        volume.sector_size, 512,
        "размер сектора — из VBR, а не из устройства"
    );

    std::fs::remove_file(&path).ok();
}

/// P0-6: `probe` использует ту же логику — том с повреждённым основным
/// VBR распознаётся по Backup Region.
#[test]
fn probe_detects_backup_when_main_vbr_destroyed() {
    let layout = Layout::default();
    let mut img = layout.build();
    let base = layout.partition_lba as usize * testimg::SECTOR_SIZE;
    img[base + 0x03..base + 0x0B].copy_from_slice(b"FAT32   ");

    let path = temp_image("probe_backup.img", &img);
    let candidate = exfat_core::scan::DeviceCandidate {
        path: path.clone(),
        kind: exfat_core::scan::DeviceKind::Image,
    };
    let detected = exfat_core::scan::detect(&candidate).expect("сканирование образа");
    assert!(
        detected.is_exfat,
        "том с повреждённым основным VBR должен распознаваться по Backup"
    );
    assert_eq!(detected.serial_number, layout.volume_serial);

    std::fs::remove_file(&path).ok();
}

/// P1-11: LBA раздела записан в единицах 4096, а сам том — 512-байтовый.
///
/// Для образов реальный размер сектора диска неизвестен, поэтому LBA
/// пробуется и в единицах 512, и в 4096. Контрольная сумма при этом
/// считается по `boot.bytes_per_sector()` из самого VBR, а не по пробуемой
/// единице, и начало тома (`base_sector`) переводится в секторы тома.
#[test]
fn opens_partition_whose_lba_is_in_4096_byte_units() {
    use exfat_core::device::BlockDevice;

    let layout = Layout::default();
    assert_eq!(layout.partition_lba % 8, 0, "LBA должен переводиться в 4096");
    let mut img = layout.build();
    // Тот же раздел, но LBA в MBR записан в единицах 4096 — так его
    // записал бы диск с 4096-байтовыми секторами.
    img[454..458].copy_from_slice(&(layout.partition_lba / 8).to_le_bytes());

    let path = temp_image("lba_4096_units.img", &img);
    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let volume = Volume::open(&mut device).expect("том должен открыться");

    assert_eq!(volume.boot_source, BootSource::Main);
    assert_eq!(
        volume.boot.base_sector,
        layout.partition_lba as u64,
        "base_sector — в секторах тома, а не в единицах LBA"
    );

    // Данные читаются: hello.txt лежит в кластере 5.
    let mut buf = [0u8; 13];
    let read = device
        .read_at(volume.cluster_offset(5).expect("кластер 5"), &mut buf)
        .expect("чтение кластера");
    assert_eq!(&buf[..read], b"Hello, exFAT!");

    std::fs::remove_file(&path).ok();
}

/// P1-11: при уничтоженном основном VBR Backup Region находится через
/// 12 секторов тома (`boot.bytes_per_sector()`), а не в единицах LBA.
#[test]
fn destroyed_main_opens_from_backup_when_lba_is_in_4096_units() {
    let layout = Layout::default();
    let mut img = layout.build();
    img[454..458].copy_from_slice(&(layout.partition_lba / 8).to_le_bytes());
    let base = layout.partition_lba as usize * testimg::SECTOR_SIZE;
    img[base..base + testimg::SECTOR_SIZE].fill(0); // основной VBR уничтожен

    let path = temp_image("lba_4096_backup.img", &img);
    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let volume = Volume::open(&mut device).expect("том должен открыться из Backup");

    assert_eq!(volume.boot_source, BootSource::Backup);
    assert_eq!(volume.boot.base_sector, layout.partition_lba as u64);

    std::fs::remove_file(&path).ok();
}
