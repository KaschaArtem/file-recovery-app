//! Разбор GPT (GUID Partition Table) для поиска exFAT-раздела.
//!
//! Носители, размеченные под UEFI, почти всегда используют GPT: сектор 0
//! содержит только protective MBR (одна запись типа `0xEE`), а настоящая
//! таблица разделов лежит в LBA 1 (заголовок) и LBA 2+ (записи). Без
//! поддержки GPT такие диски не находятся вообще — `mbr::parse` видит
//! только protective-запись, которая не является томом.
//!
//! Политика проверок:
//! * заголовок принимается только с сигнатурей `EFI PART` и сходящимся
//!   CRC-32 (UEFI: поле CRC считается по заголовку с обнулённым полем);
//! * CRC-32 самой таблицы записей **не** проверяется: повреждённая таблица
//!   всё равно может содержать валидные LBA, а каждый кандидат в итоге
//!   проверяется парсингом VBR ([`crate::volume`]) — ложных срабатываний
//!   это не даёт;
//! * записи с нулевым типом (свободные) и с невозможным диапазоном
//!   (`first_lba == 0`, `last < first`) отбрасываются.

use crate::device::BlockDevice;
use crate::util::{is_zero, le_u32, le_u64};

/// Microsoft Basic Data Partition (`EBD0A0A2-B9E5-4433-87C0-68B6B72699C7`).
///
/// GUID в порядке байтов GPT: первые три поля little-endian. Так Windows
/// размечает на GPT и exFAT, и NTFS — финальное решение о файловой системе
/// всё равно принимает проверка VBR, здесь — только порядок опроса.
pub const BASIC_DATA_GUID: [u8; 16] = [
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
];

/// Разумный потолок числа записей: стандартные таблицы содержат 128 записей.
const MAX_ENTRIES: u32 = 4096;
/// Потолок размера таблицы записей в байтах — защита от мусорных заголовков.
const MAX_TABLE_BYTES: u64 = 1024 * 1024;
/// Минимальный размер записи (спецификация UEFI: структура до имени = 128).
const MIN_ENTRY_SIZE: u32 = 128;

/// Одна запись таблицы разделов GPT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GptPartition {
    /// Тип раздела (16 байт в порядке байтов GPT).
    pub type_guid: [u8; 16],
    /// Первый сектор раздела (LBA, в единицах сектора устройства).
    pub first_lba: u64,
    /// Последний сектор раздела (включительно).
    pub last_lba: u64,
}

impl GptPartition {
    /// Microsoft Basic Data Partition — так Windows размечает exFAT/NTFS на GPT.
    pub fn is_basic_data(&self) -> bool {
        self.type_guid == BASIC_DATA_GUID
    }
}

/// Разобранная таблица разделов GPT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GptTable {
    /// Записи в порядке таблицы (свободные уже исключены).
    pub partitions: Vec<GptPartition>,
}

/// Разобранные поля заголовка, необходимые для чтения таблицы записей.
struct Header {
    entries_lba: u64,
    entry_count: u32,
    entry_size: u32,
}

/// Прочитать и разобрать GPT с устройства (P3-2).
///
/// `None` — GPT отсутствует или повреждён: это не ошибка, диск может быть
/// размечен MBR или вообще без разделов. Единица LBA пробуется та же, что
/// и при поиске VBR ([`crate::volume::sector_sizes_to_try`]): заявленная
/// устройством, затем 512 и 4096 — для образов геометрия неизвестна.
pub fn load(device: &mut dyn BlockDevice) -> Option<GptTable> {
    for unit in crate::volume::sector_sizes_to_try(device) {
        if let Some(table) = load_at(device, unit) {
            return Some(table);
        }
    }
    None
}

/// Прочитать GPT, считая что LBA измеряется в `unit` байтах.
fn load_at(device: &mut dyn BlockDevice, unit: u64) -> Option<GptTable> {
    let mut sector = vec![0u8; unit as usize];
    // Заголовок — LBA 1.
    device.read_exact_at(unit, &mut sector).ok()?;
    let header = parse_header(&sector)?;

    // Таблица записей: entries_lba * unit, размер ограничен заголовком.
    let table_len = header.entry_count as usize * header.entry_size as usize;
    let offset = header.entries_lba.checked_mul(unit)?;
    let mut entries = vec![0u8; table_len];
    device.read_exact_at(offset, &mut entries).ok()?;

    Some(GptTable {
        partitions: parse_entries(&entries, header.entry_count, header.entry_size),
    })
}

/// Разобрать заголовок GPT из сектора LBA 1.
///
/// `None` — нет сигнатуры `EFI PART`, чужая ревизия, не сходится CRC-32
/// или поля таблицы невозможны (запись за пределами сектора, нулевой
/// `entries_lba`, слишком большой размер).
fn parse_header(sector: &[u8]) -> Option<Header> {
    if sector.get(0..8)? != &b"EFI PART"[..] {
        return None;
    }
    // Ревизия 1.0 — единственная существующая.
    if le_u32(sector, 8)? != 0x0001_0000 {
        return None;
    }
    let header_size = le_u32(sector, 12)? as usize;
    // Спецификация: размер заголовка не меньше 92 и не больше сектора.
    if header_size < 92 || header_size > sector.len() {
        return None;
    }
    // CRC-32 заголовка считается с обнулённым полем CRC.
    let stored_crc = le_u32(sector, 16)?;
    let mut buf = sector.get(..header_size)?.to_vec();
    buf[16..20].fill(0);
    if crc32(&buf) != stored_crc {
        return None;
    }

    let entries_lba = le_u64(sector, 72)?;
    let entry_count = le_u32(sector, 80)?;
    let entry_size = le_u32(sector, 84)?;
    if entries_lba == 0 || entry_count == 0 || entry_count > MAX_ENTRIES {
        return None;
    }
    if !(MIN_ENTRY_SIZE..=4096).contains(&entry_size) || entry_size % 8 != 0 {
        return None;
    }
    if u64::from(entry_count).saturating_mul(u64::from(entry_size)) > MAX_TABLE_BYTES {
        return None;
    }
    Some(Header {
        entries_lba,
        entry_count,
        entry_size,
    })
}

/// Разобрать сырую таблицу записей: пропустить свободные (нулевой тип)
/// и записи с невозможным диапазоном секторов.
fn parse_entries(entries: &[u8], count: u32, size: u32) -> Vec<GptPartition> {
    let mut out = Vec::new();
    let size = size as usize;
    // Запись короче 48 байт не содержит полей first/last LBA.
    if size < 48 {
        return out;
    }
    for raw in entries.chunks_exact(size).take(count as usize) {
        let Some(guid) = raw.get(..16) else { break };
        if is_zero(guid, 0, 16) {
            continue; // свободная запись
        }
        let (Some(first_lba), Some(last_lba)) = (le_u64(raw, 32), le_u64(raw, 40)) else {
            continue;
        };
        if first_lba == 0 || last_lba < first_lba {
            continue;
        }
        let mut type_guid = [0u8; 16];
        type_guid.copy_from_slice(guid);
        out.push(GptPartition {
            type_guid,
            first_lba,
            last_lba,
        });
    }
    out
}

/// CRC-32 (ISO 3309 / IEEE 802.3, полином 0xEDB88320) — контрольная сумма
/// заголовка и таблицы записей GPT (UEFI).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Контрольное значение CRC-32/ISO-HDLC для строки "123456789".
    #[test]
    fn crc32_matches_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    /// GUID Microsoft Basic Data в порядке байтов GPT
    /// (`EBD0A0A2-B9E5-4433-87C0-68B6B72699C7`).
    #[test]
    fn basic_data_guid_matches_microsoft_uuid() {
        assert_eq!(
            BASIC_DATA_GUID,
            [
                0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26,
                0x99, 0xC7,
            ]
        );
    }

    /// Сектор заголовка (512 байт) и таблица записей (128 × 128) с одним
    /// разделом Microsoft Basic Data на LBA 2048..4095.
    fn sample_gpt() -> (Vec<u8>, Vec<u8>) {
        let mut entries = vec![0u8; 128 * 128];
        entries[0..16].copy_from_slice(&BASIC_DATA_GUID);
        entries[16..32].copy_from_slice(&[0x11; 16]); // уникальный GUID
        entries[32..40].copy_from_slice(&2048u64.to_le_bytes());
        entries[40..48].copy_from_slice(&4095u64.to_le_bytes());

        let mut header = vec![0u8; 92];
        header[0..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&1u64.to_le_bytes()); // текущий LBA
        header[32..40].copy_from_slice(&1000u64.to_le_bytes()); // backup LBA
        header[40..48].copy_from_slice(&34u64.to_le_bytes()); // первый usable
        header[48..56].copy_from_slice(&966u64.to_le_bytes()); // последний usable
        header[72..80].copy_from_slice(&2u64.to_le_bytes()); // LBA записей
        header[80..84].copy_from_slice(&128u32.to_le_bytes()); // записей
        header[84..88].copy_from_slice(&128u32.to_le_bytes()); // размер записи
        header[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
        // CRC заголовка — с обнулённым полем (оно ещё нулевое).
        let crc = crc32(&header);
        header[16..20].copy_from_slice(&crc.to_le_bytes());
        (header, entries)
    }

    fn header_sector(header: &[u8]) -> Vec<u8> {
        let mut sector = vec![0u8; 512];
        sector[..header.len()].copy_from_slice(header);
        sector
    }

    #[test]
    fn parses_header_and_partition() {
        let (header, entries) = sample_gpt();
        let parsed = parse_header(&header_sector(&header)).expect("валидный заголовок");
        assert_eq!(parsed.entries_lba, 2);
        assert_eq!(parsed.entry_count, 128);
        assert_eq!(parsed.entry_size, 128);

        let partitions = parse_entries(&entries, parsed.entry_count, parsed.entry_size);
        assert_eq!(partitions.len(), 1, "свободные записи пропускаются");
        assert_eq!(partitions[0].first_lba, 2048);
        assert_eq!(partitions[0].last_lba, 4095);
        assert!(partitions[0].is_basic_data());
    }

    #[test]
    fn rejects_broken_header() {
        let (header, _) = sample_gpt();
        let sector = header_sector(&header);

        // Нет сигнатуры EFI PART.
        let mut bad = sector.clone();
        bad[0] = b'X';
        assert!(parse_header(&bad).is_none(), "без сигнатуры — не GPT");

        // Испорчен CRC заголовка.
        let mut bad = sector.clone();
        bad[16] ^= 0xFF;
        assert!(parse_header(&bad).is_none(), "CRC заголовка должен сходиться");

        // Слишком короткий буфер.
        assert!(parse_header(&sector[..64]).is_none());

        // Нулевой LBA таблицы записей.
        let mut bad = sector.clone();
        bad[72..80].fill(0);
        assert!(parse_header(&bad).is_none());
    }

    #[test]
    fn skips_unused_and_invalid_entries() {
        let mut entries = vec![0u8; 128 * 4];
        // Запись 0: нулевой тип — свободна (остаётся нулевой).
        // Запись 1: валидная.
        entries[128..144].copy_from_slice(&BASIC_DATA_GUID);
        entries[160..168].copy_from_slice(&2048u64.to_le_bytes());
        entries[168..176].copy_from_slice(&4095u64.to_le_bytes());
        // Запись 2: first_lba == 0 — невозможна.
        entries[256..272].copy_from_slice(&BASIC_DATA_GUID);
        entries[296..304].copy_from_slice(&100u64.to_le_bytes());
        // Запись 3: last < first — невозможна.
        entries[384..400].copy_from_slice(&BASIC_DATA_GUID);
        entries[416..424].copy_from_slice(&500u64.to_le_bytes());
        entries[424..432].copy_from_slice(&100u64.to_le_bytes());

        let partitions = parse_entries(&entries, 4, 128);
        assert_eq!(partitions.len(), 1, "только валидная запись");
        assert_eq!(partitions[0].first_lba, 2048);
    }
}
