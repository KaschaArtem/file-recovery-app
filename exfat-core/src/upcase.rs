//! Up-case Table — таблица регистронезависимого сравнения символов exFAT.
//!
//! Нужна для корректной обработки имён файлов: сопоставление символа
//! Unicode-кода в верхний регистр при сравнении имен.

use crate::boot::BootSector;
use crate::device::BlockDevice;
use crate::error::{IoError, IoResult};

pub struct UpcaseTable {
    /// Таблица: индекс = символ (код Unicode), значение = верхний регистр.
    entries: Vec<u16>,
    /// Первый кластер таблицы (запись 0x82).
    pub first_cluster: u32,
}

impl UpcaseTable {
    /// Загрузить таблицу из кластера `first_cluster`, длиной `data_length` байт
    /// (запись 0x82 корневого каталога).
    pub fn load(
        device: &mut dyn BlockDevice,
        boot: &BootSector,
        first_cluster: u32,
        data_length: u64,
    ) -> IoResult<UpcaseTable> {
        if first_cluster < 2 {
            return Err(IoError::InvalidParameter(
                "Up-case Table starts at an invalid cluster".to_string(),
            ));
        }
        // Таблица — массив u16, не длиннее 128 КиБ (спецификация).
        if data_length == 0 || data_length > 128 * 1024 || !data_length.is_multiple_of(2) {
            return Err(IoError::InvalidParameter(format!(
                "invalid Up-case Table size: {data_length} bytes",
            )));
        }

        let offset = boot.cluster_offset(first_cluster).ok_or(IoError::InvalidParameter(
            "invalid Up-case Table cluster".to_string(),
        ))?;
        let mut raw = vec![0u8; data_length as usize];
        device.read_exact_at(offset, &mut raw)?;

        let entries = raw
            .as_chunks::<2>().0.iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();

        Ok(UpcaseTable { entries, first_cluster })
    }

    /// Таблица из готовых записей (для тестов).
    pub fn from_entries(entries: Vec<u16>) -> UpcaseTable {
        UpcaseTable {
            entries,
            first_cluster: 0,
        }
    }

    /// Пустая таблица (P1-13): загрузка не удалась либо записи 0x82 нет.
    ///
    /// `to_upper` на пустой таблице возвращает символ без изменений —
    /// сравнение имён становится регистрозависимым, но не ломается.
    /// `first_cluster` сохраняется, чтобы кластер таблицы считался
    /// занятым и не попадал в `$LostFiles`.
    pub fn empty(first_cluster: u32) -> UpcaseTable {
        UpcaseTable {
            entries: Vec::new(),
            first_cluster,
        }
    }

    /// Привести символ к верхнему регистру через таблицу.
    /// Неизвестные символы возвращаются без изменений.
    pub fn to_upper(&self, ch: u16) -> u16 {
        match self.entries.get(ch as usize) {
            Some(&mapped) if mapped != 0 => mapped,
            _ => ch,
        }
    }

    /// Привести строку к верхнему регистру (для поиска/фильтрации).
    ///
    /// Единицы UTF-16 собираются и декодируются целиком
    /// ([`String::from_utf16_lossy`]) — суррогатные пары символов вне BMP
    /// не распадаются на два U+FFFD (P1-14).
    pub fn to_upper_str(&self, s: &str) -> String {
        let units: Vec<u16> = s.encode_utf16().map(|c| self.to_upper(c)).collect();
        String::from_utf16_lossy(&units)
    }

    /// Число записей таблицы.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_lowercase_to_uppercase() {
        // Таблица индексируется по символу: entries[c] = верхний регистр c.
        let mut entries = vec![0u16; 128];
        entries[b'a' as usize] = b'A' as u16;
        entries[b'b' as usize] = b'B' as u16;
        let table = UpcaseTable::from_entries(entries);
        assert_eq!(table.to_upper(b'a' as u16), b'A' as u16);
        assert_eq!(table.to_upper(b'b' as u16), b'B' as u16);
        // Неизвестный символ (вне таблицы) не меняется.
        assert_eq!(table.to_upper(0x0410), 0x0410);
        // Нулевое соответствие — «без изменений».
        assert_eq!(table.to_upper(b'c' as u16), b'c' as u16);
    }

    #[test]
    fn converts_strings() {
        let mut entries: Vec<u16> = (0..128u16).collect();
        for ch in b'a'..=b'z' {
            entries[ch as usize] = (ch - 0x20) as u16;
        }
        let table = UpcaseTable::from_entries(entries);
        assert_eq!(table.to_upper_str("Hello.TXT"), "HELLO.TXT");
    }

    #[test]
    fn to_upper_str_keeps_surrogate_pairs() {
        // P1-14: единицы UTF-16 собираются целиком и декодируются через
        // from_utf16_lossy — суррогатная пара символа вне BMP не
        // распадается на два U+FFFD.
        let mut entries: Vec<u16> = (0..128u16).collect();
        for ch in b'a'..=b'z' {
            entries[ch as usize] = (ch - 0x20) as u16;
        }
        let table = UpcaseTable::from_entries(entries);
        assert_eq!(
            table.to_upper_str("a\u{1D11E}b"),
            "A\u{1D11E}B"
        );
    }
}
