//! Raw Carving — восстановление файлов по сигнатурам в свободном пространстве.
//!
//! Файлы, чьи записи в каталогах уничтожены полностью, недоступны через
//! дерево VFS. Модуль сканирует **свободные** кластеры (по Allocation Bitmap)
//! и ищет в них начало известных форматов. Найденные файлы попадают в
//! виртуальную папку `$CarvedFiles`.
//!
//! Сканирование выровнено по границам кластеров: реальные файлы начинаются
//! с кластера, что делает поиск быстрым (проверка первых байт кластера)
//! и не требует чтения всего свободного пространства по байту.

use crate::device::BlockDevice;
use crate::error::IoResult;
use crate::volume::Volume;

/// Максимум карвинг-файлов (защита от раздувания на мусорных томах).
const MAX_CARVED_FILES: usize = 10_000;
/// Максимальный размер одного карвинг-файла (кластеров).
const MAX_CARVE_CLUSTERS: usize = 4096;
/// Сколько кластеров читается за один раз при поиске сигнатур.
const SCAN_BATCH: usize = 64;
/// Максимум проверенного свободного пространства за один проход (256 МиБ).
///
/// «Базовый» карвинг (roadmap, этап 6) не должен превращать сканирование
/// в чтение всего свободного места тома — лимит ограничивает время работы,
/// оставляя дереву каталогов приоритет.
const MAX_SCAN_BYTES: u64 = 256 * 1024 * 1024;

/// Поддерживаемые форматы для карвинга.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarveKind {
    Jpeg,
    Png,
    Pdf,
    Zip,
}

impl CarveKind {
    /// Все поддерживаемые форматы.
    pub const ALL: [CarveKind; 4] = [
        CarveKind::Jpeg,
        CarveKind::Png,
        CarveKind::Pdf,
        CarveKind::Zip,
    ];

    /// Сигнатура в начале файла.
    pub fn signature(self) -> &'static [u8] {
        match self {
            CarveKind::Jpeg => &[0xFF, 0xD8, 0xFF],
            CarveKind::Png => &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
            CarveKind::Pdf => b"%PDF",
            CarveKind::Zip => &[0x50, 0x4B, 0x03, 0x04],
        }
    }

    /// Расширение файла.
    pub fn extension(self) -> &'static str {
        match self {
            CarveKind::Jpeg => "jpg",
            CarveKind::Png => "png",
            CarveKind::Pdf => "pdf",
            CarveKind::Zip => "zip",
        }
    }

    /// Маркер конца файла (ищется в накопленных данных).
    fn end_marker(self) -> &'static [u8] {
        match self {
            // EOI (End Of Image).
            CarveKind::Jpeg => &[0xFF, 0xD9],
            // Псевдографика IEND + CRC.
            CarveKind::Png => b"IEND",
            CarveKind::Pdf => b"%%EOF",
            // End Of Central Directory record.
            CarveKind::Zip => &[0x50, 0x4B, 0x05, 0x06],
        }
    }

    /// Определить формат по первым байтам кластера.
    fn detect(head: &[u8]) -> Option<CarveKind> {
        CarveKind::ALL.into_iter().find(|k| {
            let sig = k.signature();
            head.len() >= sig.len() && &head[..sig.len()] == sig
        })
    }

    /// Дополнительные байты после маркера конца.
    ///
    /// Маркер не всегда совпадает с концом файла: у PNG после `IEND` идёт
    /// 4-байтовый CRC, а у ZIP запись EOCD длиннее 4-байтовой сигнатуры
    /// (22 байта + длина комментария).
    fn trailer_bytes(self, body: &[u8], marker_pos: usize) -> usize {
        match self {
            // CRC чанка IEND.
            CarveKind::Png => 4,
            CarveKind::Zip => {
                // Длина комментария — u16 LE по смещению 20 от сигнатуры.
                let at = marker_pos + 20;
                let comment = body
                    .get(at..at + 2)
                    .map(|b| u16::from_le_bytes([b[0], b[1]]) as usize)
                    .unwrap_or(0);
                // 22 (размер записи EOCD) - 4 (сигнатура) + комментарий.
                18 + comment
            }
            _ => 0,
        }
    }
}

/// Найденный карвинг-файл.
#[derive(Debug, Clone)]
pub struct CarvedFile {
    pub kind: CarveKind,
    /// Имя вида `carved_0000000C.jpg` (по номеру первого кластера).
    pub name: String,
    pub first_cluster: u32,
    pub data_length: u64,
    /// Файл не помечен концом — размер ограничен лимитом карвинга.
    pub truncated: bool,
}

/// Результат сканирования свободного пространства.
#[derive(Debug, Default)]
pub struct CarveReport {
    pub files: Vec<CarvedFile>,
    /// Сколько свободных кластеров проверено.
    pub clusters_scanned: u64,
    /// Общий объём проверенного свободного пространства (байт).
    pub bytes_scanned: u64,
}

/// Просканировать свободные кластеры тома в поисках сигнатур.
///
/// `progress(scanned_clusters, total_free_clusters)` вызывается периодически.
pub fn carve_free_space(
    device: &mut dyn BlockDevice,
    volume: &Volume,
    progress: &mut dyn FnMut(u64, u64),
) -> IoResult<CarveReport> {
    let cluster_size = volume.cluster_size.max(1) as usize;
    let cluster_count = volume.boot.cluster_count;
    if cluster_count < 3 {
        return Ok(CarveReport::default());
    }

    // Считаем свободные кластеры для отображения прогресса.
    let mut total_free = 0u64;
    for c in 2..cluster_count {
        if volume.bitmap.is_free(c) {
            total_free += 1;
        }
    }

    let mut report = CarveReport::default();
    let mut batch = vec![0u8; cluster_size * SCAN_BATCH.min(cluster_count as usize)];
    let mut last_progress = std::time::Instant::now();

    let mut cluster = 2u32;
    while cluster < cluster_count && report.files.len() < MAX_CARVED_FILES {
        // Пропуск выделенных кластеров пачками.
        if !volume.bitmap.is_free(cluster) {
            cluster += 1;
            continue;
        }

        // Определяем границы свободного прогона.
        let run_start = cluster;
        let mut run_end = cluster;
        while run_end < cluster_count
            && volume.bitmap.is_free(run_end)
            && (run_end - run_start) < MAX_CARVE_CLUSTERS as u32
        {
            run_end += 1;
        }

        // Читаем свободный прогон (не больше буфера).
        let run_len = (run_end - run_start) as usize;
        let read_len = run_len.min(batch.len() / cluster_size.max(1));
        if read_len == 0 {
            cluster = run_end;
            continue;
        }
        let buf = &mut batch[..read_len * cluster_size];
        let mut filled = 0usize;
        for i in 0..read_len {
            let c = run_start + i as u32;
            let offset = match volume.cluster_offset(c) {
                Some(o) => o,
                None => break,
            };
            match device.read_at(offset, &mut buf[filled..filled + cluster_size]) {
                Ok(n) if n > 0 => {
                    // Дозаполняем нулями, если прочитано меньше кластера.
                    for b in buf[filled + n..filled + cluster_size].iter_mut() {
                        *b = 0;
                    }
                    filled += cluster_size;
                }
                _ => break,
            }
        }
        if filled == 0 {
            cluster = run_end;
            continue;
        }
        let data = &buf[..filled];

        report.clusters_scanned += read_len as u64;
        report.bytes_scanned += filled as u64;

        // Лимит объёма: карвинг не должен читать весь свободный том.
        let limit_reached = report.bytes_scanned >= MAX_SCAN_BYTES;

        // Поиск сигнатур на границах кластеров внутри прогона.
        let mut i = 0usize;
        while i + 3 < data.len() && report.files.len() < MAX_CARVED_FILES {
            let cluster_index = i / cluster_size;
            let kind = match CarveKind::detect(&data[i..]) {
                Some(k) => k,
                None => {
                    i += cluster_size;
                    continue;
                }
            };

            let start_cluster = run_start + cluster_index as u32;
            let (length, truncated) = measure(data, i, kind, (read_len - cluster_index) * cluster_size);

            report.files.push(CarvedFile {
                kind,
                name: format!("carved_{start_cluster:08X}.{}", kind.extension()),
                first_cluster: start_cluster,
                data_length: length as u64,
                truncated,
            });

            // Пропускаем найденный файл целиком.
            let skip_clusters = length.div_ceil(cluster_size).max(1);
            i += skip_clusters * cluster_size;
        }

        cluster = run_end;

        if limit_reached {
            break; // лимит проверенного свободного пространства исчерпан
        }

        if last_progress.elapsed() >= std::time::Duration::from_millis(100) {
            last_progress = std::time::Instant::now();
            progress(report.clusters_scanned, total_free);
        }
    }

    progress(report.clusters_scanned, total_free);
    Ok(report)
}

/// Определить длину файла по маркеру конца.
///
/// Возвращает `(длина_в_байтах, обрезан_ли)`. Если маркер не найден —
/// файл занимает весь доступный объём и помечается обрезанным.
fn measure(data: &[u8], start: usize, kind: CarveKind, available: usize) -> (usize, bool) {
    let end_limit = (start + available).min(data.len());
    if start >= end_limit {
        return (0, true);
    }
    let body = &data[start..end_limit];
    let marker = kind.end_marker();

    // Ищем первое вхождение маркера, начиная после сигнатуры.
    let from = kind.signature().len().min(body.len());
    let rel = match find_subslice(&body[from..], marker) {
        Some(pos) => from + pos,
        None => return (body.len(), true),
    };

    let length = (rel + marker.len() + kind.trailer_bytes(body, rel)).min(body.len());
    (length, false)
}

/// Поиск подпоследовательности (без внешних крейтов).
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let last = haystack.len() - needle.len();
    for i in 0..=last {
        if &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_supported_signatures() {
        assert_eq!(
            CarveKind::detect(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]),
            Some(CarveKind::Jpeg)
        );
        assert_eq!(
            CarveKind::detect(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            Some(CarveKind::Png)
        );
        assert_eq!(
            CarveKind::detect(b"%PDF-1.7\n"),
            Some(CarveKind::Pdf)
        );
        assert_eq!(
            CarveKind::detect(&[0x50, 0x4B, 0x03, 0x04, 0x14]),
            Some(CarveKind::Zip)
        );
        assert_eq!(CarveKind::detect(b"plain text"), None);
        assert_eq!(CarveKind::detect(&[0xFF]), None);
    }

    #[test]
    fn measures_length_up_to_end_marker() {
        // JPEG: сигнатура + данные + EOI.
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.extend_from_slice(&[0x11, 0x22, 0x33]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        let (len, truncated) = measure(&jpeg, 0, CarveKind::Jpeg, jpeg.len());
        assert!(!truncated);
        assert_eq!(len, jpeg.len());

        // Без маркера — обрезан на весь доступный объём.
        let mut raw = vec![0xFF, 0xD8, 0xFF, 0xE0];
        raw.extend_from_slice(&[0x11; 50]);
        let (len, truncated) = measure(&raw, 0, CarveKind::Jpeg, raw.len());
        assert!(truncated);
        assert_eq!(len, raw.len());
    }

    #[test]
    fn finds_subslice() {
        assert_eq!(find_subslice(b"hello world", b"world"), Some(6));
        assert_eq!(find_subslice(b"hello", b"xyz"), None);
        assert_eq!(find_subslice(b"ab", b"abc"), None);
        assert_eq!(find_subslice(b"abc", b""), None);
    }

    #[test]
    fn png_end_marker_detected() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D]);
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&[0xAE, 0x42, 0x60, 0x82]);
        let (len, truncated) = measure(&png, 0, CarveKind::Png, png.len());
        assert!(!truncated);
        assert_eq!(len, png.len());
    }
}
