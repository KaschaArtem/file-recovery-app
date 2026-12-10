//! FAT (File Allocation Table) — таблица размещения кластеров exFAT.
//!
//! Таблица читается лениво, блоками по 1 МиБ (буферизованное чтение, ТЗ п.5),
//! чтобы не загружать в память целиком FAT больших томов (для 128 ГиБ тома
//! FAT занимает сотни мегабайт).

use crate::boot::BootSector;
use crate::device::BlockDevice;
use crate::error::{IoError, IoResult};

/// Значение конца цепочки (End of Chain) после маски 28 бит: `>= FAT_EOC`.
///
/// Спецификация exFAT: значения `0x0FFFFFF8 … 0x0FFFFFFF` — конец цепочки,
/// `0x0FFFFFF7` — повреждённый кластер (значения FAT уже замаскированы).
pub const FAT_EOC: u32 = 0x0FFF_FFF8;
/// Помеченный как повреждённый кластер.
pub const FAT_BAD: u32 = 0x0FFF_FFF7;
/// Маска значений (exFAT использует младшие 28 бит).
const FAT_ENTRY_MASK: u32 = 0x0FFF_FFFF;
/// Размер окна чтения (ТЗ: 64 КБ – 1 МБ за вызов).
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
        if boot.cluster_count + 2 > entry_count {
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

        // Окно выравнивается вниз до границы WINDOW_SIZE (кратна 512 — это
        // не нарушает требования выравнивания unbuffered I/O).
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

    /// Следующий кластер в цепочке. `None` — конец цепочки (EOC) или
    /// номер кластера вне диапазона.
    pub fn next(
        &mut self,
        device: &mut dyn BlockDevice,
        cluster: u32,
    ) -> IoResult<Option<u32>> {
        let value = self.entry_value(device, cluster)?;
        match value {
            Some(v) if v >= FAT_EOC || v == FAT_BAD || v < 2 => Ok(None),
            Some(v) => Ok(Some(v)),
            None => Ok(None),
        }
    }

    /// Сырое (замаскированное 28 бит) значение записи FAT для кластера.
    ///
    /// `0` — кластер свободен, `>= FAT_EOC` — конец цепочки.
    /// `None` — номер кластера вне диапазона FAT.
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
            Some(bytes) => Ok(Some(
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & FAT_ENTRY_MASK,
            )),
            None => Err(IoError::UnexpectedEof {
                offset: abs,
                requested: 4,
                got: self.window.len().saturating_sub(rel),
            }),
        }
    }

    /// Развернуть цепочку кластеров от `start` (не больше `limit` звеньев).
    ///
    /// Циклы в повреждённой FAT обрываются по `limit` — без паник.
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

    #[test]
    fn mask_and_eoc_detection() {
        const { assert!(FAT_EOC > FAT_BAD) };
        // Значения EOC в FAT (0xFFFFFFFF) после маски дают 0x0FFFFFFF >= EOC.
        assert_eq!(FAT_ENTRY_MASK, 0x0FFF_FFFF);
        const { assert!(0x0FFF_FFFF >= FAT_EOC) };
        assert_eq!(FAT_EOC, 0x0FFF_FFF8);
    }
}
