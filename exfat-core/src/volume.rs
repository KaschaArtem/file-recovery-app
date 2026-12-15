//! Открытый том exFAT: VBR (с фоллбэком на Backup), FAT, Bitmap, Up-case.
//!
//! `Volume` — точка входа этапа 2: после [`Volume::open`] доступна полная
//! геометрия тома и системные таблицы, необходимые для обхода каталогов.

use crate::bitmap::AllocationBitmap;
use crate::boot::{self, BootSector};
use crate::device::BlockDevice;
use crate::error::{IoError, IoResult, ParseError, RecoveryError};
use crate::fat::FatTable;
use crate::upcase::UpcaseTable;

/// Источник разобранного загрузочного сектора.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootSource {
    /// Main Boot Region (сектора 0–11), контрольная сумма сошлась.
    Main,
    /// Backup Boot Region (сектора 12–23) — основной повреждён.
    Backup,
}

pub struct Volume {
    pub boot: BootSector,
    pub boot_source: BootSource,
    pub fat: FatTable,
    pub bitmap: AllocationBitmap,
    pub upcase: UpcaseTable,
    /// Метка тома из записи 0x83 (если найдена).
    pub volume_label: Option<String>,
    /// Общее число байт тома.
    pub total_size: u64,
    /// Размер кластера в байтах.
    pub cluster_size: u64,
    /// Размер сектора в байтах.
    pub sector_size: u32,
}

impl Volume {
    /// Открыть том: определить расположение VBR (superfloppy или раздел MBR),
    /// проверить контрольную сумму Boot Region (при повреждении — откатиться
    /// на Backup), загрузить FAT, Allocation Bitmap и Up-case Table из
    /// корневого каталога.
    pub fn open(device: &mut dyn BlockDevice) -> Result<Volume, RecoveryError> {
        let sector_size = device.sector_size().max(boot::VBR_MIN_SIZE as u32) as u64;
        let mut sector0 = vec![0u8; sector_size as usize];
        device.read_exact_at(0, &mut sector0)?;

        // Кандидаты: сектор 0 — всегда, даже обнулённый (P0-6), разделы GPT
        // (P3-2) и разделы MBR.
        let gpt = crate::gpt::load(device);
        let candidates = crate::mbr::volume_candidates(&sector0, gpt.as_ref());

        let mut any_parsed = false;
        let mut last_error: Option<ParseError> = None;

        for base in candidates {
            match find_boot(device, base) {
                BootSearch::Found(boot, source) => return Self::open_parsed(device, boot, source),
                BootSearch::ChecksumFailed => any_parsed = true,
                BootSearch::NotParsed(e) => {
                    last_error.get_or_insert(e);
                }
            }
        }

        // Ни один кандидат не оказался валидным томом exFAT.
        Err(match (any_parsed, last_error) {
            (true, _) => RecoveryError::Parse(ParseError::BadChecksum),
            (false, Some(e)) => RecoveryError::Parse(e),
            (false, None) => RecoveryError::Parse(ParseError::BadSignature),
        })
    }

    /// Загрузить системные таблицы тома с уже разобранным VBR.
    fn open_parsed(
        device: &mut dyn BlockDevice,
        boot: BootSector,
        source: BootSource,
    ) -> Result<Volume, RecoveryError> {
        // Таблицы системных структур из корневого каталога.
        let (bitmap_spec, upcase_spec, volume_label) =
            read_system_entries(device, &boot).map_err(RecoveryError::Io)?;

        let bitmap_spec = bitmap_spec.ok_or_else(|| {
            RecoveryError::Io(IoError::InvalidParameter(
                "Allocation Bitmap entry (0x81) not found in the root directory".to_string(),
            ))
        })?;
        let upcase_spec = upcase_spec.ok_or_else(|| {
            RecoveryError::Io(IoError::InvalidParameter(
                "Up-case Table entry (0x82) not found in the root directory".to_string(),
            ))
        })?;

        let bitmap =
            AllocationBitmap::load(device, &boot, bitmap_spec.0, bitmap_spec.1)
                .map_err(RecoveryError::Io)?;
        // P1-13: ошибка загрузки Up-case Table не мешает открытию тома —
        // таблица остаётся пустой (сравнение имён становится регистрозависимым),
        // первый кластер сохраняется, чтобы он не попал в $LostFiles.
        let upcase = UpcaseTable::load(device, &boot, upcase_spec.0, upcase_spec.1)
            .unwrap_or_else(|_| UpcaseTable::empty(upcase_spec.0));

        let fat = FatTable::new(&boot).map_err(RecoveryError::Io)?;

        Ok(Volume {
            total_size: boot.volume_size_bytes(),
            cluster_size: boot.cluster_size() as u64,
            sector_size: boot.bytes_per_sector(),
            boot,
            boot_source: source,
            fat,
            bitmap,
            upcase,
            volume_label,
        })
    }

    /// Смещение кластера в байтах.
    pub fn cluster_offset(&self, cluster: u32) -> Option<u64> {
        self.boot.cluster_offset(cluster)
    }
}

/// Размеры сектора, которые пробуются при поиске VBR (P0-6): заявленный
/// устройством (не меньше [`boot::VBR_MIN_SIZE`] — его значение может быть
/// неверным), затем стандартные 512 и 4096. Та же последовательность
/// используется для чтения заголовка GPT (P3-2).
pub(crate) fn sector_sizes_to_try(device: &dyn BlockDevice) -> Vec<u64> {
    let mut sizes = vec![device.sector_size().max(boot::VBR_MIN_SIZE as u32) as u64];
    for size in [512u64, 4096u64] {
        if !sizes.contains(&size) {
            sizes.push(size);
        }
    }
    sizes
}

/// Прочитать VBR по байтовому смещению `offset` (буфер `read_size` байт).
///
/// `None` — чтение не удалось или прочитано меньше [`boot::VBR_MIN_SIZE`].
fn read_vbr(device: &mut dyn BlockDevice, offset: u64, read_size: u64) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; read_size.max(boot::VBR_MIN_SIZE as u64) as usize];
    match device.read_at(offset, &mut buf) {
        Ok(read) if read >= boot::VBR_MIN_SIZE => Some(buf),
        _ => None,
    }
}

/// Результат поиска VBR кандидата (см. [`find_boot`]).
#[derive(Debug)]
pub(crate) enum BootSearch {
    /// VBR разобрался и прошёл проверку контрольной суммы Boot Region.
    Found(BootSector, BootSource),
    /// Хотя бы один VBR разобрался, но ни один Region не прошёл проверку.
    ChecksumFailed,
    /// Ни один VBR не разобрался (содержит первую ошибку парсинга).
    NotParsed(ParseError),
}

/// Размеры сектора, с которыми пробуется Backup Region (P1-11).
///
/// Если основной VBR разобрался — в первую очередь его размер сектора:
/// Backup Region лежит ровно через 12 секторов тома от начала. Далее —
/// единица, с которой читался основной VBR, и стандартные 512/4096: для
/// образов геометрия диска неизвестна, а LBA раздела может быть записан
/// в любой из этих единиц.
fn backup_sector_sizes(main: Option<u64>, unit: u64) -> Vec<u64> {
    let mut sizes = Vec::new();
    if let Some(size) = main {
        sizes.push(size);
    }
    for size in [unit, 512, 4096] {
        if !sizes.contains(&size) {
            sizes.push(size);
        }
    }
    sizes
}

/// Найти валидный VBR тома, начиная с сектора `base` (P0-6, P1-11).
///
/// Один и тот же алгоритм используют [`Volume::open`] и [`crate::scan::probe`]:
/// для каждого пробуемого размера сектора (512 и 4096, см.
/// [`sector_sizes_to_try`]) LBA кандидата переводится в байты этой
/// единицей — так для образов пробуется и 512, и 4096; затем парсится
/// основной VBR и проверяется сумма Main Boot Region **по размеру сектора
/// самого тома** (`boot.bytes_per_sector()`), затем — VBR из Backup Region
/// (через 12 секторов тома от начала). Геометрия возвращается из того VBR,
/// который прошёл проверку: при [`BootSource::Backup`] — из backup, а не из
/// основного; `base_sector` всегда — начало тома в секторах тома (а не в
/// единицах LBA и не Backup Region).
pub(crate) fn find_boot(device: &mut dyn BlockDevice, base: u64) -> BootSearch {
    let mut any_parsed = false;
    let mut last_error: Option<ParseError> = None;

    for unit in sector_sizes_to_try(device) {
        // Начало тома: LBA кандидата в пробуемой единице (P1-11).
        let start = base.saturating_mul(unit);

        // Основной Boot Region (секторы base..base+11 тома).
        let mut main_sector_size: Option<u64> = None;
        if let Some(vbr) = read_vbr(device, start, unit) {
            match BootSector::parse(&vbr) {
                Ok(mut boot) => {
                    any_parsed = true;
                    let sector_size = u64::from(boot.bytes_per_sector());
                    if boot::verify_boot_checksum(device, start, sector_size).unwrap_or(false) {
                        boot.base_sector = start / sector_size;
                        return BootSearch::Found(boot, BootSource::Main);
                    }
                    main_sector_size = Some(sector_size);
                }
                Err(e) => {
                    last_error.get_or_insert(e);
                }
            }
        }

        // Фоллбэк на Backup Boot Region: читается и парсится собственный VBR
        // через 12 секторов тома — его геометрия и становится геометрией тома.
        for sector_size in backup_sector_sizes(main_sector_size, unit) {
            let backup = start + 12 * sector_size;
            let Some(vbr) = read_vbr(device, backup, sector_size) else {
                continue;
            };
            match BootSector::parse(&vbr) {
                Ok(mut boot) => {
                    any_parsed = true;
                    let b = u64::from(boot.bytes_per_sector());
                    if boot::verify_boot_checksum(device, backup, b).unwrap_or(false) {
                        boot.base_sector = start / b;
                        return BootSearch::Found(boot, BootSource::Backup);
                    }
                }
                Err(e) => {
                    last_error.get_or_insert(e);
                }
            }
        }
    }

    if any_parsed {
        BootSearch::ChecksumFailed
    } else {
        BootSearch::NotParsed(last_error.unwrap_or(ParseError::BadSignature))
    }
}

/// Спецификация системной записи: (первый кластер, длина в байтах).
type EntrySpec = (u32, u64);

/// Прочитать корневой каталог и найти записи:
/// `0x81` Allocation Bitmap, `0x82` Up-case Table, `0x83` Volume Label.
///
/// Это минимальный скан, нужный для загрузки системных таблиц; полный
/// разбор каталогов выполняется на этапе 3.
fn read_system_entries(
    device: &mut dyn BlockDevice,
    boot: &BootSector,
) -> IoResult<(Option<EntrySpec>, Option<EntrySpec>, Option<String>)> {
    let root_cluster = boot.first_cluster_of_root_directory;
    if root_cluster < 2 {
        return Err(IoError::InvalidParameter(
            "root directory points to an invalid cluster".to_string(),
        ));
    }

    // Корень обычно не фрагментирован (запись в FAT может быть затёрта) —
    // читаем последовательно, ограничиваясь 64 кластерами (256 КиБ).
    const MAX_ROOT_CLUSTERS: u64 = 64;
    let cluster_size = boot.cluster_size() as u64;
    let mut offset = boot.cluster_offset(root_cluster).ok_or_else(|| {
        IoError::InvalidParameter("invalid root directory cluster".to_string())
    })?;

    let mut bitmap: Option<EntrySpec> = None;
    let mut upcase: Option<EntrySpec> = None;
    let mut label: Option<String> = None;

    let mut buf = vec![0u8; cluster_size as usize];
    for _ in 0..MAX_ROOT_CLUSTERS {
        buf.fill(0);
        let read = device.read_at(offset, &mut buf)?;
        if read == 0 {
            break;
        }

        let mut end_of_dir = false;
        for entry in buf[..read].as_chunks::<32>().0 {
            let entry_type = entry[0];
            if entry_type == 0x00 {
                end_of_dir = true; // конец списка записей каталога
                break;
            }
            match entry_type {
                0x81 => {
                    let cluster = u32::from_le_bytes([entry[20], entry[21], entry[22], entry[23]]);
                    let len = u64::from_le_bytes([
                        entry[24], entry[25], entry[26], entry[27], entry[28], entry[29],
                        entry[30], entry[31],
                    ]);
                    if cluster >= 2 && len > 0 {
                        bitmap = Some((cluster, len));
                    }
                }
                0x82 => {
                    let cluster = u32::from_le_bytes([entry[20], entry[21], entry[22], entry[23]]);
                    let len = u64::from_le_bytes([
                        entry[24], entry[25], entry[26], entry[27], entry[28], entry[29],
                        entry[30], entry[31],
                    ]);
                    if cluster >= 2 && len > 0 {
                        upcase = Some((cluster, len));
                    }
                }
                0x83 => {
                    // Метка тома: UTF-16LE, до 11 символов (байты 2..24).
                    let mut units = Vec::new();
                    for pair in entry[2..24].as_chunks::<2>().0 {
                        let unit = u16::from_le_bytes([pair[0], pair[1]]);
                        if unit == 0 {
                            break;
                        }
                        units.push(unit);
                    }
                    if !units.is_empty() {
                        label = Some(String::from_utf16_lossy(&units));
                    }
                }
                _ => {}
            }
        }

        if end_of_dir || bitmap.is_some() && upcase.is_some() {
            break;
        }
        offset += cluster_size;
    }

    Ok((bitmap, upcase, label))
}
