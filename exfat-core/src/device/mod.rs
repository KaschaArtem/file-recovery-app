//! Абстракция блочного устройства: сырые тома Windows и образы дисков.

mod image;
mod windows;

pub use image::ImageFileDevice;
pub use windows::{volume_disk_numbers, WindowsVolumeDevice};

use crate::error::IoResult;

/// Базовый размер читаемых блоков (требование ТЗ: минимум 64 КБ за вызов).
pub const DEFAULT_CHUNK: usize = 1024 * 1024; // 1 MiB

/// Порог, начиная с которого том считается «большим».
pub const HUGE_VOLUME: u64 = 128 * 1024 * 1024 * 1024; // 128 GiB

/// Размер чанка чтения для объёма тома.
///
/// Типичный том читается блоками по 1 МиБ (ТЗ: 64 КБ – 1 МБ за вызов
/// `ReadFile`, размер кратен размеру сектора). Для томов больше
/// [`HUGE_VOLUME`] чанк увеличивается до 4 МиБ: на гигабайтных
/// последовательных чтениях число системных вызовов и перемещений
/// указателя уменьшается вчетверо, что заметно ускоряет сканирование.
pub fn chunk_size_for(total_size: u64) -> usize {
    if total_size > HUGE_VOLUME {
        4 * 1024 * 1024
    } else {
        DEFAULT_CHUNK
    }
}

/// Абстракция источника сырых данных (том, физический диск или образ).
///
/// Все операции строго чтение-ориентированы: запись на сканируемый носитель
/// запрещена контрактом (методов записи здесь нет).
///
/// `Send` обязателен: устройства открываются в фоновом потоке сканирования
/// и передаются в UI-поток (см. `exfat-ui`).
pub trait BlockDevice: Send {
    /// Прочитать до `buf.len()` байт по смещению `offset`.
    /// Возвращает фактически прочитанное число байт (может быть меньше
    /// из-за конца устройства).
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> IoResult<usize>;

    /// Прочитать ровно `buf.len()` байт; короткое чтение — ошибка.
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> IoResult<()> {
        let mut total = 0usize;
        while total < buf.len() {
            let n = self.read_at(offset + total as u64, &mut buf[total..])?;
            if n == 0 {
                return Err(crate::error::IoError::UnexpectedEof {
                    offset: offset + total as u64,
                    requested: buf.len() - total,
                    got: 0,
                });
            }
            total += n;
        }
        Ok(())
    }

    /// Размер физического/логического сектора в байтах.
    fn sector_size(&self) -> u32;

    /// Общий размер устройства в байтах (0, если размер определить не удалось).
    fn total_size(&self) -> u64;

    /// Человекочитаемое имя устройства (путь или метка).
    fn name(&self) -> &str;

    /// Краткое описание для отображения в UI/логах.
    fn description(&self) -> String {
        format!(
            "{} (sector {} B, {})",
            self.name(),
            self.sector_size(),
            format_size(self.total_size())
        )
    }
}

/// Форматирование размера в байтах для отображения.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::{chunk_size_for, format_size, DEFAULT_CHUNK, HUGE_VOLUME};

    #[test]
    fn formats_sizes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(1536 * 1024 * 1024), "1.5 GiB");
    }

    #[test]
    fn chunk_size_grows_for_huge_volumes() {
        // Обычные тома читаются блоками по 1 МиБ (ТЗ: 64 КБ – 1 МБ).
        assert_eq!(chunk_size_for(0), DEFAULT_CHUNK);
        assert_eq!(chunk_size_for(64 * 1024 * 1024), DEFAULT_CHUNK);
        assert_eq!(chunk_size_for(HUGE_VOLUME), DEFAULT_CHUNK);
        // Большие томы — чанк 4 МиБ (roadmap, этап 6).
        assert_eq!(chunk_size_for(HUGE_VOLUME + 1), 4 * 1024 * 1024);
        assert_eq!(chunk_size_for(4 * 1024 * 1024 * 1024 * 1024), 4 * 1024 * 1024);
        // Чанк всегда кратен размеру сектора 4096.
        assert!(chunk_size_for(HUGE_VOLUME + 1).is_multiple_of(4096));
    }
}
