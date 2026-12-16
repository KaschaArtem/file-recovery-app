//! Разбор MBR и GPT для поиска exFAT-раздела.

use crate::gpt::GptTable;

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

/// Проверяет, что тип раздела может содержать exFAT.
pub fn looks_like_exfat(type_code: u8) -> bool {
    matches!(type_code, 0x07 | 0x0B | 0x0C | 0x0E)
}

/// Разбирает MBR из первого сектора, `None` — подписи `0xAA55` нет.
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

/// Собирает кандидатов на VBR: сектор 0, затем GPT, затем MBR, без дубликатов.
pub fn volume_candidates(sector0: &[u8], gpt: Option<&GptTable>) -> Vec<u64> {
    let mut bases: Vec<u64> = vec![0];
    if let Some(table) = gpt {
        for want_basic in [true, false] {
            for partition in &table.partitions {
                if partition.is_basic_data() == want_basic && !bases.contains(&partition.first_lba) {
                    bases.push(partition.first_lba);
                }
            }
        }
    }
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
    use crate::gpt::GptPartition;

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

        let bases = volume_candidates(&mbr, None);
        assert_eq!(
            bases,
            vec![0, 2048, 63],
            "сектор 0 — первый, за ним exFAT-раздел"
        );
    }

    #[test]
    fn superfloppy_vbr_comes_first() {
        let bases = volume_candidates(&sample_mbr(), None);
        assert_eq!(bases[0], 0, "VBR на секторе 0 — первый кандидат");
        assert!(bases.contains(&2048));
    }

    /// GPT-разделы попадают в кандидаты, сектор 0 остаётся первым.
    #[test]
    fn gpt_partitions_are_candidates() {
        let mut sector0 = vec![0u8; 512];
        // Protective MBR: один раздел 0xEE на весь диск (UEFI).
        sector0[450] = 0xEE;
        sector0[454..458].copy_from_slice(&1u32.to_le_bytes());
        sector0[458..462].copy_from_slice(&4096u32.to_le_bytes());
        sector0[510] = 0x55;
        sector0[511] = 0xAA;

        let table = GptTable {
            partitions: vec![
                // Чужой тип (Linux) — после Basic Data.
                GptPartition {
                    type_guid: [0x42; 16],
                    first_lba: 63,
                    last_lba: 162,
                },
                GptPartition {
                    type_guid: crate::gpt::BASIC_DATA_GUID,
                    first_lba: 2048,
                    last_lba: 4095,
                },
            ],
        };
        assert_eq!(
            volume_candidates(&sector0, Some(&table)),
            vec![0, 2048, 63, 1],
            "сектор 0, Basic Data, прочие GPT, затем MBR"
        );
        // Без GPT — только сектор 0 и protective-запись.
        assert_eq!(volume_candidates(&sector0, None), vec![0, 1]);
    }

    /// Обнулённый сектор 0 остаётся кандидатом.
    #[test]
    fn zeroed_sector_zero_is_still_a_candidate() {
        assert_eq!(volume_candidates(&[0u8; 512], None), vec![0]);
        assert_eq!(volume_candidates(&[], None), vec![0]);
    }
}
