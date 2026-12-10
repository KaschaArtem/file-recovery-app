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

        // Кандидаты: superfloppy (VBR в секторе 0) и разделы таблицы MBR.
        let vbr_at_zero = BootSector::parse(&sector0).is_ok();
        let candidates = crate::mbr::volume_candidates(&sector0, vbr_at_zero);

        let mut any_parsed = false;
        let mut last_error: Option<ParseError> = None;

        for base in candidates {
            // VBR кандидата: для base = 0 — уже прочитанный первый сектор.
            let vbr: Vec<u8> = if base == 0 {
                sector0.clone()
            } else {
                let mut buf = vec![0u8; sector_size as usize];
                match device.read_at(base.saturating_mul(sector_size), &mut buf) {
                    Ok(read) if read >= boot::VBR_MIN_SIZE => buf,
                    _ => continue, // за пределами носителя — не кандидат
                }
            };
            let mut boot_sector = match BootSector::parse(&vbr) {
                Ok(b) => b,
                Err(e) => {
                    last_error.get_or_insert(e);
                    continue;
                }
            };
            boot_sector.base_sector = base;
            any_parsed = true;

            // Основной Region, затем фоллбэк на Backup (сектора base+12..base+24).
            let source = if boot::verify_boot_checksum(device, base).unwrap_or(false) {
                BootSource::Main
            } else if boot::verify_boot_checksum(device, base + 12).unwrap_or(false) {
                BootSource::Backup
            } else {
                continue; // оба Region повреждены — пробуем следующего кандидата
            };

            return Self::open_parsed(device, boot_sector, source);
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
        let upcase =
            UpcaseTable::load(device, &boot, upcase_spec.0, upcase_spec.1)
                .map_err(RecoveryError::Io)?;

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
