//! Реализация `BlockDevice` поверх обычного файла-образа диска (`.img` / `.dd`).
//!
//! Используется для безопасного тестирования и отладки без доступа к
//! физическим носителям.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::BlockDevice;
use crate::error::{IoError, IoResult};

pub struct ImageFileDevice {
    file: File,
    path: String,
    size: u64,
    sector_size: u32,
}

impl ImageFileDevice {
    /// Открыть образ диска. Размер сектора считается равным 512 байтам
    /// (типичное значение для сырых дампов); реальное значение берётся из VBR.
    pub fn open(path: impl AsRef<Path>) -> IoResult<Self> {
        let path_str = path.as_ref().display().to_string();
        let file = File::open(&path_str).map_err(|e| IoError::OpenFailed {
            path: path_str.clone(),
            code: e.raw_os_error().map(|c| c as u32).unwrap_or(0),
        })?;
        let size = file
            .metadata()
            .map(|m| m.len())
            .unwrap_or(0);
        Ok(ImageFileDevice {
            file,
            path: path_str,
            size,
            sector_size: 512,
        })
    }
}

impl BlockDevice for ImageFileDevice {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> IoResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if offset >= self.size {
            return Ok(0); // чтение за концом образа — не ошибка, просто EOF
        }
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| IoError::SeekFailed {
                offset,
                code: e.raw_os_error().map(|c| c as u32).unwrap_or(0),
            })?;

        let limit = (self.size - offset) as usize;
        let target = buf.len().min(limit);
        let mut total = 0usize;
        while total < target {
            match self.file.read(&mut buf[total..target]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(IoError::ReadFailed {
                        offset: offset + total as u64,
                        requested: target - total,
                        code: e.raw_os_error().map(|c| c as u32).unwrap_or(0),
                    })
                }
            }
        }
        Ok(total)
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn total_size(&self) -> u64 {
        self.size
    }

    fn name(&self) -> &str {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::BlockDevice;
    use std::io::Write;

    fn temp_image(name: &str, data: &[u8]) -> String {
        let mut path = std::env::temp_dir();
        path.push(format!("exfat_core_test_{}_{}", std::process::id(), name));
        let mut f = File::create(&path).expect("create temp image");
        f.write_all(data).expect("write temp image");
        path.display().to_string()
    }

    #[test]
    fn reads_bytes_and_reports_eof() {
        let path = temp_image("read.img", b"Hello, exFAT!");
        let mut dev = ImageFileDevice::open(&path).expect("open image");
        assert_eq!(dev.total_size(), 13);

        let mut buf = [0u8; 5];
        assert_eq!(dev.read_at(0, &mut buf).expect("read"), 5);
        assert_eq!(&buf, b"Hello");

        let mut buf2 = [0u8; 100];
        assert_eq!(dev.read_at(7, &mut buf2).expect("read tail"), 6);
        assert_eq!(&buf2[..6], b"exFAT!");

        // Чтение за концом образа возвращает 0 байт, не ошибку.
        assert_eq!(dev.read_at(1000, &mut buf2).expect("read past end"), 0);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn read_exact_fails_on_short_read() {
        let path = temp_image("exact.img", b"1234");
        let mut dev = ImageFileDevice::open(&path).expect("open image");
        let mut buf = [0u8; 10];
        assert!(dev.read_exact_at(0, &mut buf).is_err());
        std::fs::remove_file(&path).ok();
    }
}
