//! Разбор Main Boot Sector (VBR) тома exFAT.
//!
//! Структуры читаются вручную из байтов (`little-endian`, с проверкой границ),
//! без `transmute` и без `#[repr(packed)]`-доступа к невыровненной памяти —
//! это защищает от UB на данных с диска.

use crate::error::ParseError;
use crate::util::{is_zero, le_u16, le_u32, le_u64};

/// Сигнатура exFAT: 8 байт `"EXFAT   "` по смещению `0x03`.
pub const EXFAT_SIGNATURE: &[u8; 8] = b"EXFAT   ";

/// Минимальный размер VBR, который имеет смысл разбирать.
pub const VBR_MIN_SIZE: usize = 512;

/// Число секторов Main Boot Region, участвующих в расчёте контрольной суммы.
pub const BOOT_REGION_SECTORS: usize = 11;

/// Контрольная сумма Main Boot Region (спецификация Microsoft exFAT, §3.4).
///
/// `region` — 11 секторов Region подряд (`sector_size * 11` байт).
/// Алгоритм: **побайтовый** проход `sum = rotate_right(sum, 1) + byte`
/// (32-битное переполнение). Байты с глобальными индексами 106, 107
/// (`VolumeFlags`) и 112 (`PercentInUse`) пропускаются — эти поля могут
/// меняться после форматирования без пересчёта суммы.
pub fn boot_checksum(region: &[u8]) -> u32 {
    let mut sum: u32 = 0;
    for (i, byte) in region.iter().enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        sum = sum.rotate_right(1);
        sum = sum.wrapping_add(*byte as u32);
    }
    sum
}

/// Проверить контрольную суммy Boot Region, начинающейся с байтового
/// смещения `region_offset`.
///
/// Для основного Region `region_offset` — начало тома, для Backup — начало
/// тома плюс 12 секторов. `sector_size` — размер сектора **тома**
/// (`boot.bytes_per_sector()`), а не размер сектора устройства и не
/// пробуемая единица LBA (P1-11): на образе с неизвестной геометрией диска
/// эти величины могут различаться.
///
/// Сумма считается по 11 секторам Region размера `sector_size`, а 12-й
/// сектор Region хранит её, повторённую на весь сектор — сверяются все
/// 32-битные слова.
pub fn verify_boot_checksum(
    device: &mut dyn crate::device::BlockDevice,
    region_offset: u64,
    sector_size: u64,
) -> crate::error::IoResult<bool> {
    let sector_size = sector_size.max(VBR_MIN_SIZE as u64);
    let mut region = Vec::with_capacity(BOOT_REGION_SECTORS * sector_size as usize);
    let mut buf = vec![0u8; sector_size as usize];
    for i in 0..BOOT_REGION_SECTORS {
        buf.fill(0);
        device.read_exact_at(region_offset + i as u64 * sector_size, &mut buf)?;
        region.extend_from_slice(&buf);
    }
    let computed = boot_checksum(&region);

    // Сохранённая сумма лежит в 11-м секторе Region (0..10 участвуют в
    // расчёте, 11 хранит результат) и повторяется на весь сектор.
    buf.fill(0);
    device.read_exact_at(
        region_offset + BOOT_REGION_SECTORS as u64 * sector_size,
        &mut buf,
    )?;
    Ok(buf
        .as_chunks::<4>()
        .0
        .iter()
        .all(|word| u32::from_le_bytes(*word) == computed))
}

/// Смещения полей Main Boot Sector (спецификация Microsoft exFAT).
mod offset {
    pub const SIGNATURE: usize = 0x03;
    pub const PARTITION_OFFSET: usize = 0x40;
    pub const VOLUME_LENGTH: usize = 0x48;
    pub const FAT_OFFSET: usize = 0x50;
    pub const FAT_LENGTH: usize = 0x54;
    pub const CLUSTER_HEAP_OFFSET: usize = 0x58;
    pub const CLUSTER_COUNT: usize = 0x5C;
    pub const ROOT_CLUSTER: usize = 0x60;
    pub const VOLUME_SERIAL: usize = 0x64;
    pub const FILE_SYSTEM_REVISION: usize = 0x68;
    pub const VOLUME_FLAGS: usize = 0x6A;
    pub const BYTES_PER_SECTOR_SHIFT: usize = 0x6C;
    pub const SECTORS_PER_CLUSTER_SHIFT: usize = 0x6D;
    pub const NUMBER_OF_FATS: usize = 0x6E;
    pub const PERCENT_IN_USE: usize = 0x70;
    pub const BOOT_SIGNATURE: usize = 0x1FE;
}

/// Разобранный Main Boot Sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSector {
    pub partition_offset: u64,
    /// Длина тома в секторах.
    pub volume_length: u64,
    /// Смещение FAT в секторах.
    pub fat_offset: u32,
    /// Длина FAT в секторах.
    pub fat_length: u32,
    /// Смещение кластерной кучи в секторах.
    pub cluster_heap_offset: u32,
    pub cluster_count: u32,
    pub first_cluster_of_root_directory: u32,
    pub volume_serial_number: u32,
    pub file_system_revision: u16,
    pub volume_flags: u16,
    pub bytes_per_sector_shift: u8,
    pub sectors_per_cluster_shift: u8,
    pub number_of_fats: u8,
    pub percent_in_use: u8,
    /// Первый сектор тома на диске — **в секторах тома**
    /// ([`Self::bytes_per_sector`]),0 для superfloppy. Вычисляется при
    /// открытии как байтовое смещение начала тома, разделённое на размер
    /// сектора тома: единица LBA раздела (512/4096) может отличаться от
    /// размера сектора самого тома (P1-11). Все смещения
    /// [`Self::cluster_offset`] и [`Self::fat_offset_bytes`] возвращаются
    /// в абсолютных байтах диска.
    pub base_sector: u64,
}

impl BootSector {
    /// Разобрать Main Boot Sector из сырых байтов.
    pub fn parse(data: &[u8]) -> Result<BootSector, ParseError> {
        if data.len() < VBR_MIN_SIZE {
            return Err(ParseError::TooShort {
                need: VBR_MIN_SIZE,
                got: data.len(),
            });
        }

        // Сигнатура "EXFAT   " на смещении 0x03.
        let sig = data
            .get(offset::SIGNATURE..offset::SIGNATURE + 8)
            .ok_or(ParseError::TooShort {
                need: offset::SIGNATURE + 8,
                got: data.len(),
            })?;
        if sig != EXFAT_SIGNATURE {
            return Err(ParseError::BadSignature);
        }

        // Поле MustBeZero[53] (0x0B..0x40) обязано быть нулевым.
        if !is_zero(data, 0x0B, 0x40 - 0x0B) {
            return Err(ParseError::InvalidField("MustBeZero"));
        }

        // Подпись 0xAA55 в конце сектора.
        match le_u16(data, offset::BOOT_SIGNATURE) {
            Some(0xAA55) => {}
            _ => return Err(ParseError::InvalidField("BootSignature")),
        }

        let bytes_per_sector_shift = data[offset::BYTES_PER_SECTOR_SHIFT];
        let sectors_per_cluster_shift = data[offset::SECTORS_PER_CLUSTER_SHIFT];
        let number_of_fats = data[offset::NUMBER_OF_FATS];

        // Размер сектора: 512 … 4096 (сдвиг 9..=12).
        if !(9..=12).contains(&bytes_per_sector_shift) {
            return Err(ParseError::InvalidField("BytesPerSectorShift"));
        }
        // Размер кластера не превышает 32 МиБ (2^25 байт).
        if bytes_per_sector_shift as u16 + sectors_per_cluster_shift as u16 > 25 {
            return Err(ParseError::InvalidField("SectorsPerClusterShift"));
        }
        // В спецификации допускается только 1 или 2 FAT.
        if number_of_fats == 0 || number_of_fats > 2 {
            return Err(ParseError::InvalidField("NumberOfFats"));
        }

        let cluster_count = le_u32(data, offset::CLUSTER_COUNT).ok_or(ParseError::TooShort {
            need: offset::CLUSTER_COUNT + 4,
            got: data.len(),
        })?;
        let fat_offset = le_u32(data, offset::FAT_OFFSET).ok_or(ParseError::TooShort {
            need: offset::FAT_OFFSET + 4,
            got: data.len(),
        })?;
        let cluster_heap_offset =
            le_u32(data, offset::CLUSTER_HEAP_OFFSET).ok_or(ParseError::TooShort {
                need: offset::CLUSTER_HEAP_OFFSET + 4,
                got: data.len(),
            })?;
        let root_cluster =
            le_u32(data, offset::ROOT_CLUSTER).ok_or(ParseError::TooShort {
                need: offset::ROOT_CLUSTER + 4,
                got: data.len(),
            })?;

        // Кластерные кластера нумеруются с 2; мусорные значения отбрасываем.
        if cluster_count > 0 && root_cluster < 2 {
            return Err(ParseError::InvalidField("FirstClusterOfRootDirectory"));
        }
        if fat_offset < 24 {
            // FAT всегда начинается не раньше Backup Boot Region (сектора 12–23).
            return Err(ParseError::InvalidField("FatOffset"));
        }
        if cluster_heap_offset < fat_offset {
            return Err(ParseError::InvalidField("ClusterHeapOffset"));
        }

        let volume_length = le_u64(data, offset::VOLUME_LENGTH).ok_or(ParseError::TooShort {
            need: offset::VOLUME_LENGTH + 8,
            got: data.len(),
        })?;

        Ok(BootSector {
            partition_offset: le_u64(data, offset::PARTITION_OFFSET).unwrap_or(0),
            volume_length,
            fat_offset,
            fat_length: le_u32(data, offset::FAT_LENGTH).unwrap_or(0),
            cluster_heap_offset,
            cluster_count,
            first_cluster_of_root_directory: root_cluster,
            volume_serial_number: le_u32(data, offset::VOLUME_SERIAL).unwrap_or(0),
            file_system_revision: le_u16(data, offset::FILE_SYSTEM_REVISION).unwrap_or(0),
            volume_flags: le_u16(data, offset::VOLUME_FLAGS).unwrap_or(0),
            bytes_per_sector_shift,
            sectors_per_cluster_shift,
            number_of_fats,
            percent_in_use: data[offset::PERCENT_IN_USE],
            // Смещение тома определяется при открытии (MBR → LBA раздела).
            base_sector: 0,
        })
    }

    /// Размер сектора в байтах.
    pub fn bytes_per_sector(&self) -> u32 {
        1u32 << self.bytes_per_sector_shift
    }

    /// Размер кластера в байтах.
    pub fn cluster_size(&self) -> u32 {
        1u32 << (self.bytes_per_sector_shift + self.sectors_per_cluster_shift)
    }

    /// Общая длина тома в байтах.
    pub fn volume_size_bytes(&self) -> u64 {
        self.volume_length.saturating_mul(self.bytes_per_sector() as u64)
    }

    /// Байтовое смещение кластера `cluster` на диске (кластеры с 2).
    ///
    /// `BaseSector * SectorSize + ClusterHeapOffset * SectorSize +
    /// (cluster - 2) * ClusterSize` — абсолютное смещение с учётом того,
    /// что том может находиться внутри раздела MBR.
    pub fn cluster_offset(&self, cluster: u32) -> Option<u64> {
        // P1-8: допустимый диапазон кластерной кучи — 2..=cluster_count + 1.
        if cluster < 2 || cluster > self.cluster_count.saturating_add(1) {
            return None;
        }
        let sector_size = self.bytes_per_sector() as u64;
        let base = self.base_sector.saturating_mul(sector_size);
        let heap_start = (self.cluster_heap_offset as u64) * sector_size;
        let delta = (cluster as u64 - 2) * (self.cluster_size() as u64);
        Some(base.saturating_add(heap_start).saturating_add(delta))
    }

    /// Абсолютное байтовое смещение первого сектора FAT на диске.
    pub fn fat_offset_bytes(&self) -> u64 {
        let sector_size = self.bytes_per_sector() as u64;
        self.base_sector.saturating_mul(sector_size) + (self.fat_offset as u64) * sector_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Минимальный валидный VBR для тестов.
    fn valid_vbr() -> Vec<u8> {
        let mut vbr = vec![0u8; 512];
        vbr[0x03..0x0B].copy_from_slice(EXFAT_SIGNATURE);
        // PartitionOffset
        vbr[0x40..0x48].copy_from_slice(&0u64.to_le_bytes());
        // VolumeLength = 100000 секторов
        vbr[0x48..0x50].copy_from_slice(&100_000u64.to_le_bytes());
        // FatOffset = 24, FatLength = 100
        vbr[0x50..0x54].copy_from_slice(&24u32.to_le_bytes());
        vbr[0x54..0x58].copy_from_slice(&100u32.to_le_bytes());
        // ClusterHeapOffset = 124, ClusterCount = 10000
        vbr[0x58..0x5C].copy_from_slice(&124u32.to_le_bytes());
        vbr[0x5C..0x60].copy_from_slice(&10_000u32.to_le_bytes());
        // Root cluster = 4
        vbr[0x60..0x64].copy_from_slice(&4u32.to_le_bytes());
        // Serial
        vbr[0x64..0x68].copy_from_slice(&0xDEADBEEFu32.to_le_bytes());
        // Revision 1.00
        vbr[0x68..0x6A].copy_from_slice(&0x0100u16.to_le_bytes());
        // Flags
        vbr[0x6A..0x6C].copy_from_slice(&0u16.to_le_bytes());
        // BytesPerSectorShift = 9 (512), SectorsPerClusterShift = 3 (4К кластеры)
        vbr[0x6C] = 9;
        vbr[0x6D] = 3;
        // NumberOfFats = 1, DriveSelect = 0x80, PercentInUse = 0xFF
        vbr[0x6E] = 1;
        vbr[0x6F] = 0x80;
        vbr[0x70] = 0xFF;
        // BootSignature
        vbr[0x1FE..0x200].copy_from_slice(&0xAA55u16.to_le_bytes());
        vbr
    }

    #[test]
    fn parses_valid_boot_sector() {
        let boot = BootSector::parse(&valid_vbr()).expect("валидный VBR должен разбираться");
        assert_eq!(boot.bytes_per_sector(), 512);
        assert_eq!(boot.cluster_size(), 4096);
        assert_eq!(boot.volume_serial_number, 0xDEADBEEF);
        assert_eq!(boot.volume_length, 100_000);
        assert_eq!(boot.volume_size_bytes(), 100_000 * 512);
        assert_eq!(boot.cluster_count, 10_000);
        assert_eq!(boot.first_cluster_of_root_directory, 4);
        assert_eq!(boot.number_of_fats, 1);
    }

    #[test]
    fn rejects_bad_signature() {
        let mut vbr = valid_vbr();
        vbr[0x03..0x0B].copy_from_slice(b"FAT32   ");
        assert_eq!(BootSector::parse(&vbr), Err(ParseError::BadSignature));
    }

    #[test]
    fn rejects_short_buffer() {
        let vbr = valid_vbr();
        assert!(matches!(
            BootSector::parse(&vbr[..100]),
            Err(ParseError::TooShort { .. })
        ));
    }

    #[test]
    fn rejects_nonzero_must_be_zero_field() {
        let mut vbr = valid_vbr();
        vbr[0x20] = 1;
        assert_eq!(
            BootSector::parse(&vbr),
            Err(ParseError::InvalidField("MustBeZero"))
        );
    }

    #[test]
    fn rejects_bad_boot_signature() {
        let mut vbr = valid_vbr();
        vbr[0x1FE] = 0;
        assert_eq!(
            BootSector::parse(&vbr),
            Err(ParseError::InvalidField("BootSignature"))
        );
    }

    #[test]
    fn rejects_impossible_geometry() {
        let mut vbr = valid_vbr();
        vbr[0x6C] = 4; // 16 байт/сектор — невозможно
        assert_eq!(
            BootSector::parse(&vbr),
            Err(ParseError::InvalidField("BytesPerSectorShift"))
        );

        let mut vbr = valid_vbr();
        vbr[0x6C] = 12; // 4096 байт/сектор
        vbr[0x6D] = 20; // кластер 4К * 2^20 = 4 ГиБ > 32 МиБ
        assert_eq!(
            BootSector::parse(&vbr),
            Err(ParseError::InvalidField("SectorsPerClusterShift"))
        );
    }

    #[test]
    fn computes_cluster_offsets() {
        let boot = BootSector::parse(&valid_vbr()).expect("parse");
        // heap_start = 124 * 512 = 63488; кластер 2 => 63488
        assert_eq!(boot.cluster_offset(2), Some(63_488));
        // кластер 3 => 63488 + 4096
        assert_eq!(boot.cluster_offset(3), Some(67_584));
        // кластер 0/1 не существуют
        assert_eq!(boot.cluster_offset(0), None);
        assert_eq!(boot.cluster_offset(1), None);
        // P1-8: последний кластер кучи — cluster_count + 1 = 10001;
        // за границей кучи смещения нет (10001 - 2) * 4096 + 63488.
        assert_eq!(boot.cluster_offset(10_001), Some(41_019_392));
        assert_eq!(boot.cluster_offset(10_002), None);
        assert_eq!(boot.fat_offset_bytes(), 24 * 512);
    }

    /// Эталонная реализация из спецификации Microsoft exFAT §3.4 — дословно
    /// как в util-linux `blkid` и ядре Linux:
    /// `sum = ((sum & 1) ? 0x8000_0000 : 0) + (sum >> 1) + byte`.
    ///
    /// Записана намеренно иначе, чем [`boot_checksum`] (без `rotate_right`),
    /// чтобы тест ловил регрессию при изменении алгоритма.
    fn reference_checksum(region: &[u8]) -> u32 {
        let mut sum: u32 = 0;
        for (i, byte) in region.iter().enumerate() {
            if i == 106 || i == 107 || i == 112 {
                continue;
            }
            sum = ((sum & 1) << 31) + (sum >> 1) + *byte as u32;
        }
        sum
    }

    #[test]
    fn boot_checksum_matches_specification_reference() {
        // Буфер из 11 секторов с непрерывным паттерном.
        let mut region = vec![0u8; 11 * 512];
        for (i, byte) in region.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        assert_eq!(boot_checksum(&region), reference_checksum(&region));

        // Побайтовый проход не теряет хвост, не кратный 4 байтам
        // (в отличие от обхода по 32-битным словам).
        assert_eq!(boot_checksum(&[1, 2, 3, 4, 5]), reference_checksum(&[1, 2, 3, 4, 5]));
        assert_ne!(boot_checksum(&[1, 2, 3, 4, 5]), boot_checksum(&[1, 2, 3, 4]));
    }

    #[test]
    fn boot_checksum_skips_volume_flags_and_percent_in_use() {
        let mut region = vec![0u8; 11 * 512];
        for (i, byte) in region.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        let base = boot_checksum(&region);

        // VolumeFlags (байты 106, 107) и PercentInUse (байт 112) не влияют.
        region[106] ^= 0xFF;
        region[107] ^= 0xFF;
        region[112] ^= 0xFF;
        assert_eq!(boot_checksum(&region), base);

        // Любой соседний байт — влияет.
        region[105] ^= 0x01;
        assert_ne!(boot_checksum(&region), base);
    }
}
