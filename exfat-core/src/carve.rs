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
    /// Достигнут лимит проверенного объёма — сканирование остановлено
    /// досрочно (см. [`carve_free_space_limited`]).
    pub scan_limit_reached: bool,
}

/// Просканировать свободные кластеры тома в поисках сигнатур.
///
/// `progress(scanned_clusters, total_free_clusters)` вызывается периодически.
pub fn carve_free_space(
    device: &mut dyn BlockDevice,
    volume: &Volume,
    progress: &mut dyn FnMut(u64, u64),
) -> IoResult<CarveReport> {
    carve_free_space_limited(device, volume, MAX_SCAN_BYTES, progress)
}

/// Просканировать свободные кластеры с явным лимитом объёма.
///
/// Карвинг не должен превращать сканирование в чтение всего свободного
/// места тома: при достижении `max_scan_bytes` проверка прекращается,
/// а в отчёте выставляется [`CarveReport::scan_limit_reached`].
pub fn carve_free_space_limited(
    device: &mut dyn BlockDevice,
    volume: &Volume,
    max_scan_bytes: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> IoResult<CarveReport> {
    let cluster_size = volume.cluster_size.max(1) as usize;
    let cluster_count = volume.boot.cluster_count;
    if cluster_count < 3 {
        return Ok(CarveReport::default());
    }
    // P1-8: валидный диапазон кластеров `2..=cluster_count + 1`.
    let last_cluster = u64::from(cluster_count) + 1;

    // Считаем свободные кластеры для отображения прогресса.
    let mut total_free = 0u64;
    for c in 2..=cluster_count.saturating_add(1) {
        if volume.bitmap.is_free(c) {
            total_free += 1;
        }
    }

    let mut report = CarveReport::default();
    let mut batch = vec![0u8; cluster_size * SCAN_BATCH.min(cluster_count as usize)];
    let mut last_progress = std::time::Instant::now();

    let mut cluster = 2u32;
    'runs: while u64::from(cluster) <= last_cluster && report.files.len() < MAX_CARVED_FILES {
        // Пропуск выделенных кластеров.
        if !volume.bitmap.is_free(cluster) {
            cluster += 1;
            continue;
        }

        // Границы свободного прогона.
        let run_start = cluster;
        let mut run_end = cluster;
        while u64::from(run_end) <= last_cluster && volume.bitmap.is_free(run_end) {
            run_end += 1;
        }

        // Прогон читается пачками по SCAN_BATCH кластеров: следующая
        // пачка начинается там, где закончилась прочитанная часть, —
        // остаток прогона не пропускается (раньше чтение части прогона
        // прыгало сразу на run_end).
        let mut pos = run_start;
        while pos < run_end && report.files.len() < MAX_CARVED_FILES {
            let take = SCAN_BATCH.min((run_end - pos) as usize);
            let buf = &mut batch[..take * cluster_size];
            let mut filled = 0usize;
            for i in 0..take {
                let c = pos + i as u32;
                let Some(offset) = volume.cluster_offset(c) else {
                    break; // кластер вне кучи — читать нечего
                };
                let dst = &mut buf[filled * cluster_size..(filled + 1) * cluster_size];
                match device.read_at(offset, dst) {
                    Ok(n) if n >= cluster_size => {}
                    Ok(n) => dst[n..].fill(0),
                    // Ошибка чтения одного кластера не прерывает прогон:
                    // кластер считается нулями, сканирование продолжается.
                    Err(_) => dst.fill(0),
                }
                filled += 1;
            }
            if filled == 0 {
                break; // прочитать не удалось — выходим из прогона
            }
            let data = &buf[..filled * cluster_size];

            report.clusters_scanned += filled as u64;
            report.bytes_scanned += filled as u64 * cluster_size as u64;

            // Позиция продолжения сканирования: растёт вперёд, если файл
            // дочитывался за границей пачки (его кластеры уже прочитаны).
            let mut resume = pos + filled as u32;

            // Поиск сигнатур на границах кластеров внутри пачки.
            let mut i = 0usize;
            while i + 3 < data.len() && report.files.len() < MAX_CARVED_FILES {
                let cluster_index = i / cluster_size;
                let Some(kind) = CarveKind::detect(&data[i..]) else {
                    i += cluster_size;
                    continue;
                };

                let start_cluster = pos + cluster_index as u32;
                // Сколько байт файла доступно в буфере пачки.
                let avail = (filled - cluster_index) * cluster_size;
                let (mut length, mut truncated) = measure(data, i, kind, avail);

                if truncated {
                    // Файл пересек границу пачки: дочитываем свободные
                    // кластеры до маркера конца или MAX_CARVE_CLUSTERS.
                    let mut tail: Vec<u8> = Vec::new();
                    let mut searched = 0usize;
                    let mut ext = start_cluster.saturating_add(length.div_ceil(cluster_size) as u32);
                    let file_limit = MAX_CARVE_CLUSTERS * cluster_size;
                    loop {
                        if length + tail.len() >= file_limit
                            || report.bytes_scanned >= max_scan_bytes
                            // P1-8: дочитывание не выходит за край кучи.
                            || u64::from(ext) > last_cluster
                            || !volume.bitmap.is_free(ext)
                        {
                            break;
                        }
                        let Some(offset) = volume.cluster_offset(ext) else {
                            break;
                        };
                        let mut cbuf = vec![0u8; cluster_size];
                        match device.read_at(offset, &mut cbuf) {
                            Ok(n) if n >= cluster_size => {}
                            Ok(n) => cbuf[n..].fill(0),
                            Err(_) => cbuf.fill(0),
                        }
                        report.clusters_scanned += 1;
                        report.bytes_scanned += cluster_size as u64;
                        tail.extend_from_slice(&cbuf);

                        // Маркер конца может начинаться в конце предыдущего
                        // прочитанного кластера — ищем с перекрытием.
                        let marker = kind.end_marker();
                        let from = searched.saturating_sub(marker.len().saturating_sub(1));
                        if let Some(rel) = find_subslice(&tail[from..], marker) {
                            let marker_pos = from + rel;
                            let end = marker_pos
                                + marker.len()
                                + kind.trailer_bytes(&tail, marker_pos);
                            length = avail + end.min(tail.len());
                            truncated = false;
                            break;
                        }
                        searched = tail.len();
                        ext += 1;
                    }
                    if truncated {
                        length = avail + tail.len();
                    }
                    // Дочитанные кластеры уже проверены — сканирование
                    // продолжается после найденного файла.
                    resume = start_cluster + length.div_ceil(cluster_size) as u32;
                }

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

            pos = resume;

            if last_progress.elapsed() >= std::time::Duration::from_millis(100) {
                last_progress = std::time::Instant::now();
                progress(report.clusters_scanned, total_free);
            }

            // Лимит проверенного объёма: карвинг не должен читать весь
            // свободный том; остановка фиксируется в отчёте.
            if report.bytes_scanned >= max_scan_bytes {
                report.scan_limit_reached = true;
                break 'runs;
            }
        }

        cluster = run_end;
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
