//! Разбор MBR (Master Boot Record) для поиска exFAT-раздела.
//!
//! Реальные носители почти всегда разбиты на разделы: сектор 0 содержит MBR
//! с таблицей разделов, а VBR файловой системы лежит в первом секторе
//! раздела. Утилита должна уметь читать и такой диск, и «superfloppy»
//! (образ без таблицы разделов, VBR сразу в секторе 0).

/// Запись таблицы разделов MBR (16 байт).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartitionEntry {
    /// Статус: `0x80` — активный, `0x00` — обычный.
    pub status: u8,
    /// Код типа раздела (например, `0x07` — exFAT/NTFS).
    pub type_code: u8,
    /// Первый сектор раздела (LBA).
    pub lba_start: u32,
    /// Число секторов в разделе.
    pub sector_count: u32,
}

/// Типы разделов, в которых может оказаться exFAT.
///
/// `0x07` — NTFS/exFAT/HPFS (так Windows размечает exFAT-разделы);
/// `0x0B`/`0x0C` — FAT32; `0x0E` — FAT16 LBA. Финальное решение всё равно
/// принимается проверкой VBR: здесь — только порядок опроса кандидатов.
pub fn looks_like_exfat(type_code: u8) -> bool {
    matches!(type_code, 0x07 | 0x0B | 0x0C | 0x0E)
}

/// Разобрать MBR из первого сектора диска.
///
/// Возвращает `Some(...)` при наличии подписи `0xAA55` на смещении 510
/// (даже если записей разделов нет), и `None` — если сектор не является MBR.
/// Невалидные записи (нулевой тип, нулевой LBA или длина) отбрасываются.
pub fn parse(sector: &[u8]) -> Option<Vec<PartitionEntry>> {
    if sector.len() < 512 {
        return None;
    }
    if sector[510] != 0x55 || sector[511] != 0xAA {
        return None;
    }

    let mut out = Vec::new();
    for index in 0..4usize {
        let offset = 446 + index * 16;
        let raw = &sector[offset..offset + 16];
        let type_code = raw[4];
        if type_code == 0 {
            continue;
        }
        let lba_start = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let sector_count = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]);
        if lba_start == 0 || sector_count == 0 {
            continue;
        }
        out.push(PartitionEntry {
            status: raw[0],
            type_code,
            lba_start,
            sector_count,
        });
    }
    Some(out)
}

/// Кандидаты на расположение VBR: сектор 0 и разделы MBR.
///
/// Сектор 0 возвращается всегда и первым — даже если он обнулён или
/// повреждён (P0-6): на superfloppy-томе основной Region может быть
/// уничтожен, а валидный VBR остаётся в Backup Region (сектора 12–23).
/// Затем идут разделы — с типами exFAT вперёд. Дубликаты отбрасываются.
pub fn volume_candidates(sector0: &[u8]) -> Vec<u64> {
    let mut bases: Vec<u64> = vec![0];
    if let Some(entries) = parse(sector0) {
        let mut ordered: Vec<u64> = entries
            .iter()
            .filter(|e| looks_like_exfat(e.type_code))
            .map(|e| e.lba_start as u64)
            .collect();
        ordered.extend(
            entries
                .iter()
                .filter(|e| !looks_like_exfat(e.type_code))
                .map(|e| e.lba_start as u64),
        );
        for base in ordered {
            if !bases.contains(&base) {
                bases.push(base);
            }
        }
    }
    bases
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MBR с одним активным exFAT-разделом на LBA 2048.
    fn sample_mbr() -> Vec<u8> {
        let mut mbr = vec![0u8; 512];
        mbr[446] = 0x80; // активный
        mbr[450] = 0x07; // exFAT/NTFS
        mbr[454..458].copy_from_slice(&2048u32.to_le_bytes());
        mbr[458..462].copy_from_slice(&1000u32.to_le_bytes());
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        mbr
    }

    #[test]
    fn parses_single_exfat_partition() {
        let entries = parse(&sample_mbr()).expect("MBR с подписью должен разбираться");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].type_code, 0x07);
        assert_eq!(entries[0].lba_start, 2048);
        assert_eq!(entries[0].sector_count, 1000);
        assert_eq!(entries[0].status, 0x80);
        assert!(looks_like_exfat(entries[0].type_code));
    }

    #[test]
    fn rejects_sector_without_signature() {
        let mut mbr = sample_mbr();
        mbr[510] = 0;
        assert!(parse(&mbr).is_none());
        assert!(parse(&[0u8; 100]).is_none());
    }

    #[test]
    fn skips_zero_length_and_empty_entries() {
        let mut mbr = sample_mbr();
        // Обнуляем единственный раздел — записей не остаётся.
        mbr[446..462].fill(0);
        assert_eq!(parse(&mbr).expect("подпись сохраняется"), Vec::new());
    }

    #[test]
    fn candidates_prefer_exfat_types_and_dedupe() {
        let mut mbr = vec![0u8; 512];
        // Раздел 0: чужой тип (0x83 — Linux) на LBA 63.
        mbr[446] = 0x00;
        mbr[450] = 0x83;
        mbr[454..458].copy_from_slice(&63u32.to_le_bytes());
        mbr[458..462].copy_from_slice(&100u32.to_le_bytes());
        // Раздел 1: exFAT (0x07) на LBA 2048.
        mbr[462] = 0x80;
        mbr[466] = 0x07;
        mbr[470..474].copy_from_slice(&2048u32.to_le_bytes());
        mbr[474..478].copy_from_slice(&2000u32.to_le_bytes());
        mbr[510] = 0x55;
        mbr[511] = 0xAA;

        let bases = volume_candidates(&mbr);
        assert_eq!(
            bases,
            vec![0, 2048, 63],
            "сектор 0 — первый, за ним exFAT-раздел"
        );
    }

    #[test]
    fn superfloppy_vbr_comes_first() {
        let bases = volume_candidates(&sample_mbr());
        assert_eq!(bases[0], 0, "VBR на секторе 0 — первый кандидат");
        assert!(bases.contains(&2048));
    }

    /// P0-6: обнулённый сектор 0 остаётся кандидатом — том может
    /// открываться из Backup Region (сектора 12–23).
    #[test]
    fn zeroed_sector_zero_is_still_a_candidate() {
        assert_eq!(volume_candidates(&[0u8; 512]), vec![0]);
        assert_eq!(volume_candidates(&[]), vec![0]);
    }
}
