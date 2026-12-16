//! Таблица размещения кластеров exFAT, читаемая лениво блоками.

use crate::boot::BootSector;
use crate::device::BlockDevice;
use crate::error::{IoError, IoResult};

/// Значение конца цепочки (EOC).
pub const FAT_EOC: u32 = 0xFFFF_FFFF;
/// Маркер повреждённого кластера.
pub const FAT_BAD: u32 = 0xFFFF_FFF7;
/// Размер окна чтения.
const WINDOW_SIZE: usize = 1024 * 1024;

/// Ленивая таблица FAT.
pub struct FatTable {
    /// Байтовое смещение первой FAT.
    offset: u64,
    /// Общий размер FAT в байтах.
    length: u64,
    /// Число записей (кластеров + 2).
    entry_count: u32,
    /// Текущее окно чтения.
    window: Vec<u8>,
    /// Абсолютное смещение окна.
    window_offset: u64,
}

impl FatTable {
    /// Подготовить доступ к FAT по геометрии тома (без чтения).
    pub fn new(boot: &BootSector) -> IoResult<FatTable> {
        let bytes_per_sector = boot.bytes_per_sector() as u64;
        let length = boot.fat_length as u64 * bytes_per_sector;
        if length < 8 {
            return Err(IoError::InvalidParameter(format!(
                "FAT too small: {length} bytes"
            )));
        }
        let entry_count = (length / 4) as u32;
        // Проверка cluster_count + 2 в u64 на переполнение.
        if u64::from(boot.cluster_count) + 2 > u64::from(entry_count) {
            return Err(IoError::InvalidParameter(format!(
                "FAT has {} entries but {} clusters",
                entry_count, boot.cluster_count
            )));
        }
        Ok(FatTable {
            offset: boot.fat_offset_bytes(),
            length,
            entry_count,
            window: Vec::new(),
            window_offset: u64::MAX,
        })
    }

    /// Число записей FAT.
    pub fn entry_count(&self) -> u32 {
        self.entry_count
    }

    /// Обновить окно так, чтобы оно покрывало байтовое смещение `abs_offset`.
    fn ensure_window(&mut self, device: &mut dyn BlockDevice, abs_offset: u64) -> IoResult<()> {
        if self.window_offset <= abs_offset
            && abs_offset < self.window_offset + self.window.len() as u64
        {
            return Ok(()); // уже в окне
        }

        // Окно выравнивается вниз до границы WINDOW_SIZE.
        let start = abs_offset - (abs_offset % WINDOW_SIZE as u64);
        let mut size = WINDOW_SIZE as u64;
        if start + size > self.offset + self.length {
            size = self.offset + self.length - start;
        }
        if size == 0 {
            return Err(IoError::UnexpectedEof {
                offset: abs_offset,
                requested: 4,
                got: 0,
            });
        }

        let mut buf = vec![0u8; size as usize];
        let read = device.read_at(start, &mut buf)?;
        if read == 0 {
            return Err(IoError::UnexpectedEof {
                offset: start,
                requested: size as usize,
                got: 0,
            });
        }
        buf.truncate(read);
        self.window = buf;
        self.window_offset = start;
        Ok(())
    }

    /// Возвращает следующий кластер в цепочке, `None` — конец цепочки.
    pub fn next(
        &mut self,
        device: &mut dyn BlockDevice,
        cluster: u32,
    ) -> IoResult<Option<u32>> {
        let value = self.entry_value(device, cluster)?;
        match value {
            // 0 — свободен, 1 — недопустим.
            Some(v) if v < 2 => Ok(None),
            // bad и выше — тоже обрыв.
            Some(v) if v >= FAT_BAD => Ok(None),
            Some(v) => Ok(Some(v)),
            None => Ok(None),
        }
    }

    /// Возвращает сырое 32-битное значение записи FAT.
    pub fn entry_value(
        &mut self,
        device: &mut dyn BlockDevice,
        cluster: u32,
    ) -> IoResult<Option<u32>> {
        if cluster >= self.entry_count {
            return Ok(None);
        }
        let abs = self.offset + cluster as u64 * 4;
        self.ensure_window(device, abs)?;
        let rel = (abs - self.window_offset) as usize;
        match self.window.get(rel..rel + 4) {
            Some(bytes) => Ok(Some(u32::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ]))),
            None => Err(IoError::UnexpectedEof {
                offset: abs,
                requested: 4,
                got: self.window.len().saturating_sub(rel),
            }),
        }
    }

    /// Разворачивает цепочку кластеров от `start` не длиннее `limit`.
    pub fn chain(
        &mut self,
        device: &mut dyn BlockDevice,
        start: u32,
        limit: usize,
    ) -> IoResult<Vec<u32>> {
        let mut out = Vec::new();
        if start < 2 {
            return Ok(out);
        }
        let mut current = start;
        for _ in 0..limit {
            out.push(current);
            match self.next(device, current)? {
                Some(next) if next != current => current = next,
                _ => break, // EOC, bad или цикл
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Устройство-заглушка: данные лежат в памяти.
    struct MemDevice {
        data: Vec<u8>,
    }

    impl BlockDevice for MemDevice {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> IoResult<usize> {
            if offset >= self.data.len() as u64 {
                return Ok(0);
            }
            let start = offset as usize;
            let n = buf.len().min(self.data.len() - start);
            buf[..n].copy_from_slice(&self.data[start..start + n]);
            Ok(n)
        }

        fn sector_size(&self) -> u32 {
            512
        }

        fn total_size(&self) -> u64 {
            self.data.len() as u64
        }

        fn name(&self) -> &str {
            "mem"
        }
    }

    /// Валидная геометрия для тестов.
    fn test_boot(cluster_count: u32) -> BootSector {
        BootSector {
            partition_offset: 0,
            volume_length: 1000,
            fat_offset: 24,
            fat_length: 1,
            cluster_heap_offset: 25,
            cluster_count,
            first_cluster_of_root_directory: 4,
            volume_serial_number: 0,
            file_system_revision: 0x0100,
            volume_flags: 0,
            bytes_per_sector_shift: 9,
            sectors_per_cluster_shift: 3,
            number_of_fats: 1,
            percent_in_use: 0xFF,
            base_sector: 0,
        }
    }

    /// FAT в памяти: запись `index` = `value` по смещению сектора 24.
    fn mem_with_fat(entries: &[(u32, u32)]) -> MemDevice {
        let mut data = vec![0u8; 25 * 512];
        for &(index, value) in entries {
            let at = 24 * 512 + index as usize * 4;
            data[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        MemDevice { data }
    }

    /// Значения конца цепочки и повреждённого кластера по спецификации.
    #[test]
    fn eoc_and_bad_constants() {
        const { assert!(FAT_EOC > FAT_BAD) };
        assert_eq!(FAT_EOC, 0xFFFF_FFFF);
        assert_eq!(FAT_BAD, 0xFFFF_FFF7);
    }

    /// Записи FAT — 32-битные, маска не применяется.
    #[test]
    fn entry_values_are_raw_32_bit() {
        let mut fat = FatTable::new(&test_boot(10)).expect("FAT");
        let mut device = mem_with_fat(&[(5, 0x1234_5678), (6, 0xFFFF_FFF9)]);

        assert_eq!(
            fat.entry_value(&mut device, 5).expect("FAT[5]"),
            Some(0x1234_5678),
            "старшие 4 бит не должны отбрасываться"
        );
        assert_eq!(
            fat.entry_value(&mut device, 6).expect("FAT[6]"),
            Some(0xFFFF_FFF9),
            "значение возвращается как записано"
        );
    }

    /// Значения от `0xFFFF_FFF7` обрывают цепочку, ниже — нет.
    #[test]
    fn values_from_bad_cluster_break_chain() {
        let mut fat = FatTable::new(&test_boot(10)).expect("FAT");
        let mut device = mem_with_fat(&[
            (5, 0xFFFF_FFF7), // bad cluster
            (6, 0xFFFF_FFF8), // EOC
            (7, 0xFFFF_FFFF), // EOC
            (8, 0x0FFF_FFF7), // не bad: маски больше нет
        ]);

        assert_eq!(fat.next(&mut device, 5).expect("bad"), None);
        assert_eq!(fat.next(&mut device, 6).expect("eoc"), None);
        assert_eq!(fat.next(&mut device, 7).expect("eoc-max"), None);
        assert_eq!(
            fat.next(&mut device, 8).expect("старое bad"),
            Some(0x0FFF_FFF7),
            "0x0FFF_FFF7 — обычный указатель, а не bad"
        );
    }

    /// Проверка `cluster_count + 2` на переполнение.
    #[test]
    fn new_rejects_huge_cluster_count_without_overflow() {
        let result = FatTable::new(&test_boot(u32::MAX));
        assert!(
            matches!(result, Err(IoError::InvalidParameter(_))),
            "ожидалась ошибка параметра, получено: {:?}",
            result.err().map(|e| e.to_string())
        );
    }
}
