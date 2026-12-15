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

    /// Расширение файла по его содержимому (P3-3).
    ///
    /// Для ZIP структура архива определяет контейнер: OOXML-документы
    /// (`.docx`, `.xlsx`) используют ту же сигнатуру `PK`, что и `.zip`,
    /// и различаются только по именам записей архива.
    pub fn extension_for(self, body: &[u8]) -> &'static str {
        match self {
            CarveKind::Zip => zip_extension(body),
            other => other.extension(),
        }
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
                    // кластеры, пока структура файла не покажет конец
                    // (P3-3) или пока не упрёмся в лимит/конец цепочки.
                    let head_end = (i + length).min(data.len());
                    let head = &data[i..head_end];
                    let mut file = head.to_vec();
                    let mut state = tail_state(head, kind);
                    let mut ext = start_cluster.saturating_add(length.div_ceil(cluster_size) as u32);
                    let file_limit = MAX_CARVE_CLUSTERS * cluster_size;
                    loop {
                        if file.len() >= file_limit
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
                        file.extend_from_slice(&cbuf);

                        // Поиск конца идёт только по новым байтам
                        // (с перекрытием маркера) — без пересмотра файла.
                        if let Some(end) = find_tail_end(&file, kind, &mut state) {
                            length = end;
                            truncated = false;
                            break;
                        }
                        ext += 1;
                    }
                    if truncated {
                        length = file.len();
                    }
                    // Дочитанные кластеры уже проверены — сканирование
                    // продолжается после найденного файла.
                    resume = start_cluster + length.div_ceil(cluster_size) as u32;
                }

                // Имя с расширением по содержимому: ZIP может оказаться
                // OOXML-контейнером (docx/xlsx) — P3-3.
                let body_end = i.saturating_add(length).min(data.len());
                report.files.push(CarvedFile {
                    kind,
                    name: format!(
                        "carved_{start_cluster:08X}.{}",
                        kind.extension_for(&data[i..body_end])
                    ),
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

/// Определить длину файла по его структуре (P3-3).
///
/// Возвращает `(длина_в_байтах, обрезан_ли)`. Каждый формат разбирается
/// по своей структуре:
/// * JPEG — по маркерам: сегменты с полем длины пропускаются целиком,
///   поэтому вложенный JPEG (миниатюра в EXIF/APP1) не обрывает файл;
/// * PDF — по трейлеру `startxref … %%EOF`: обычный `%%EOF` внутри
///   потока данных — не конец файла;
/// * ZIP — по EOCD, чья central directory указывает внутрь архива:
///   ложный `PK\x05\x06` внутри данных отбрасывается;
/// * PNG — по маркеру IEND (как раньше).
///
/// Если в доступных байтах конец не виден (структура ещё не разобрана
/// до конца), файл помечается обрезанным — его дочитывает вызывающий
/// код ([`find_tail_end`]). Для JPEG с битой длиной сегмента остаётся
/// прежний поиск первого маркера конца ([`naive_end`]).
fn measure(data: &[u8], start: usize, kind: CarveKind, available: usize) -> (usize, bool) {
    let end_limit = (start + available).min(data.len());
    if start >= end_limit {
        return (0, true);
    }
    let body = &data[start..end_limit];
    match kind {
        CarveKind::Jpeg => match jpeg_walk(body, 2) {
            JpegEnd::Eoi(end) => (end, false),
            JpegEnd::NeedMore(_) => (body.len(), true),
            JpegEnd::Broken => naive_end(body, kind),
        },
        // Без трейлера файл продолжается: голый `%%EOF` в потоке данных
        // не является концом, а дочитывание решит, где настоящий трейлер.
        CarveKind::Pdf => match pdf_trailer_end(body, 0).0 {
            Some(end) => (end, false),
            None => (body.len(), true),
        },
        // Ложный EOCD без валидной central directory — не конец: конец
        // либо в следующих байтах, либо файла обрезан.
        CarveKind::Zip => match zip_eocd_end(body, 0).0 {
            Some(end) => (end, false),
            None => (body.len(), true),
        },
        CarveKind::Png => naive_end(body, kind),
    }
}

/// Прежнее поведение: первое вхождение маркера конца в данных,
/// начинающихся с сигнатуры файла. Основной путь для PNG и фоллбэк для
/// JPEG с битой структурой сегментов.
fn naive_end(body: &[u8], kind: CarveKind) -> (usize, bool) {
    let marker = kind.end_marker();
    let from = kind.signature().len().min(body.len());
    let rel = match find_subslice(&body[from..], marker) {
        Some(pos) => from + pos,
        None => return (body.len(), true),
    };
    let length = (rel + marker.len() + kind.trailer_bytes(body, rel)).min(body.len());
    (length, false)
}

/// Результат структурного обхода JPEG.
enum JpegEnd {
    /// EOI найден: позиция ПОСЛЕ `FF D9`.
    Eoi(usize),
    /// Данные кончились: `usize` — позиция, с которой продолжить обход
    /// после дочитывания (незавершённый маркер или поиск `FF` в потоке).
    NeedMore(usize),
    /// Битая структура (длина сегмента меньше 2) — обход невозможен.
    Broken,
}

/// Структурный обход JPEG (P3-3): маркеры с полем длины пропускаются
/// целиком, поэтому `FF D9` внутри сегмента (вложенная миниатюра в
/// APP1/EXIF) не считается концом файла. Данные после SOS ищут EOI:
/// `FF 00` — стаффинг, `FF D0..D7` — повторы кадра, любые другие маркеры
/// разбираются как сегменты.
///
/// `start` — позиция после SOI (2) либо точка возобновления при
/// дочитывании файла за границей пачки: обход всегда детерминирован,
/// одни и те же байты дают одинаковый результат, поэтому повторный вызов
/// с [`JpegEnd::NeedMore`] позиции обрабатывает только новые байты.
fn jpeg_walk(body: &[u8], start: usize) -> JpegEnd {
    let mut pos = start;
    loop {
        let Some(rel) = find_subslice(&body[pos..], &[0xFF]) else {
            return JpegEnd::NeedMore(body.len()); // FF нет — искать в новых байтах
        };
        let ff = pos + rel;
        if ff + 1 >= body.len() {
            return JpegEnd::NeedMore(ff); // FF в конце — дочитать байт маркера
        }
        let marker = body[ff + 1];
        if marker == 0x00 || marker == 0xFF {
            pos = ff + 2; // стаффинг или байты-заполнители — не маркер
            continue;
        }
        if marker == 0xD9 {
            return JpegEnd::Eoi(ff + 2);
        }
        if matches!(marker, 0x01 | 0xD8 | 0xD0..=0xD7) {
            pos = ff + 2; // одиночные маркеры (TEM, SOI, RSTn) без длины
            continue;
        }
        // Сегмент: 2 байта длины (big-endian, включая сами себя).
        if ff + 4 > body.len() {
            return JpegEnd::NeedMore(ff); // длину не дочитали
        }
        let len = usize::from(u16::from_be_bytes([body[ff + 2], body[ff + 3]]));
        if len < 2 {
            return JpegEnd::Broken; // длина меньше поля длины — битые данные
        }
        let seg_end = ff + 2 + len;
        if seg_end > body.len() {
            return JpegEnd::NeedMore(ff); // сегмент не влез — дочитать
        }
        pos = seg_end;
    }
}

/// Трейлер `startxref … %%EOF` в PDF (P3-3).
///
/// Возвращает `(конец_файла, новая_позиция_водяного_знака)`. Обход —
/// линейный по `%%EOF`, начиная с `scanned - 4` (перекрытие на длину
/// маркера): позиции до `scanned` уже проверены, а валидность трейлера
/// зависит только от байтов СЛЕВА от `%%EOF`, поэтому повторная проверка
/// не нужна.
///
/// «Голые» `%%EOF` (данные потока) отбрасываются. Из нескольких
/// трейлеров берётся последний: инкрементальные обновления PDF
/// дописывают трейлер в конец файла. Если между трейлерами появился
/// заголовок `%PDF` — следующий трейлер принадлежит уже другому файлу
/// (соседнему в свободном пространстве) и конец остаётся прежним.
///
/// `None` — трейлеров нет: файл ещё не виден целиком или обрезан.
fn pdf_trailer_end(body: &[u8], scanned: usize) -> (Option<usize>, usize) {
    let mut last: Option<usize> = None;
    let mut i = scanned.saturating_sub(4); // перекрытие: %%EOF длиной 5
    while i + 5 <= body.len() {
        if &body[i..i + 5] == b"%%EOF" && pdf_trailer_before(body, i) {
            if let Some(prev) = last {
                // Новый файл между трейлерами — конец нашего: prev.
                if find_subslice(&body[prev..i], b"%PDF").is_some() {
                    return (Some(prev), body.len());
                }
            }
            last = Some(i + 5);
        }
        i += 1;
    }
    (last, body.len())
}

/// Перед `%%EOF` на позиции `eof` — `startxref`, число и пробелы.
///
/// Возврат ограничен 512 байтами: у валидного трейлера между
/// `startxref` и `%%EOF` не бывает большого расстояния, а неограниченный
/// просмотр назад позволил бы файлу из пробелов занимать линейное время
/// на каждое вхождение `%%EOF`.
fn pdf_trailer_before(body: &[u8], eof: usize) -> bool {
    let min = eof.saturating_sub(512);
    let mut i = eof;
    while i > min && matches!(body[i - 1], b' ' | b'\r' | b'\n' | b'\t') {
        i -= 1;
    }
    let digits_end = i;
    while i > min && body[i - 1].is_ascii_digit() {
        i -= 1;
    }
    if i == digits_end {
        return false; // перед %%EOF нет числа
    }
    while i > min && matches!(body[i - 1], b' ' | b'\r' | b'\n' | b'\t') {
        i -= 1;
    }
    i >= 9 && &body[i - 9..i] == b"startxref"
}

/// Конец ZIP по EOCD (P3-3).
///
/// Возвращает `(конец_файла, новая_позиция_водяного_знака)`. Ищется
/// линейно по сигнатуре `PK\x05\x06`, начиная с `scanned - 3` (перекрытие
/// на длину маркера). Настоящий EOCD определяется по central directory:
/// `cd_offset + cd_size == eocd` и сигнатура `PK\x01\x02` на смещении
/// `cd_offset` — ложный `PK\x05\x06` внутри данных отбрасывается.
///
/// Если запись EOCD ещё не дочитана (меньше 22 байтов или не виден
/// комментарий), возвращается водяной знак на позицию кандидата: проверка
/// повторится после дочитывания. `None` — EOCD нет в проверенных байтах.
fn zip_eocd_end(body: &[u8], scanned: usize) -> (Option<usize>, usize) {
    let mut i = scanned.saturating_sub(3); // перекрытие: сигнатура длиной 4
    while i + 4 <= body.len() {
        if body[i..i + 4] == [0x50, 0x4B, 0x05, 0x06] {
            // Запись EOCD (22 байта) не дочитана — вернуться позже.
            if i + 22 > body.len() {
                return (None, i);
            }
            if eocd_is_valid(body, i) {
                let comment = usize::from(u16::from_le_bytes([body[i + 20], body[i + 21]]));
                let end = i + 22 + comment;
                // Комментарий не влез в прочитанные байты — дочитать.
                if end > body.len() {
                    return (None, i);
                }
                return (Some(end), body.len());
            }
        }
        i += 1;
    }
    (None, body.len())
}

/// Проверка EOCD: central directory заканчивается там, где начинается
/// EOCD, и содержит свою сигнатуру. Ложный `PK\x05\x06` внутри данных
/// совпасть с обоими условиями практически не может.
fn eocd_is_valid(body: &[u8], eocd: usize) -> bool {
    let Some(fields) = body.get(eocd + 12..eocd + 20) else {
        return false;
    };
    let cd_size = u64::from(u32::from_le_bytes([fields[0], fields[1], fields[2], fields[3]]));
    let cd_offset =
        u64::from(u32::from_le_bytes([fields[4], fields[5], fields[6], fields[7]]));
    if cd_offset.saturating_add(cd_size) != eocd as u64 {
        return false;
    }
    let start = cd_offset as usize;
    body.get(start..start + 4) == Some(&[0x50, 0x4B, 0x01, 0x02][..])
}

/// Расширение ZIP-архива по именам записей (P3-3).
///
/// Сначала разбираются локальные заголовки (`PK\x03\x04`): первый
/// компонент пути (`word/`, `xl/`) отличает OOXML-документы. Если заголовки
/// разобрать не удалось (флаг data descriptor, повреждение) — ищутся
/// уникальные пути главных частей документа.
fn zip_extension(body: &[u8]) -> &'static str {
    let mut pos = 0usize;
    // Следующий заголовок всегда минимум через 30 байт — обход конечен.
    while let Some((name, next)) = zip_local_entry_name(body, pos) {
        if let Some(ext) = ooxml_extension(name) {
            return ext;
        }
        pos = next;
    }
    if find_subslice(body, b"word/document.xml").is_some() {
        return "docx";
    }
    if find_subslice(body, b"xl/workbook.xml").is_some() {
        return "xlsx";
    }
    "zip"
}

/// Имя записи из локального заголовка ZIP на позиции `pos` и позиция
/// следующего заголовка. `None` — заголовок не разобрался (конец данных
/// или не `PK\x03\x04`).
fn zip_local_entry_name(body: &[u8], pos: usize) -> Option<(&str, usize)> {
    let name_start = pos.checked_add(30)?;
    let header = body.get(pos..name_start)?;
    if header[0..4] != [0x50, 0x4B, 0x03, 0x04] {
        return None;
    }
    let flags = u16::from_le_bytes([header[6], header[7]]);
    let comp_size = u32::from_le_bytes([header[18], header[19], header[20], header[21]]) as usize;
    let name_len = usize::from(u16::from_le_bytes([header[26], header[27]]));
    let extra_len = usize::from(u16::from_le_bytes([header[28], header[29]]));
    let name = std::str::from_utf8(body.get(name_start..name_start + name_len)?).ok()?;
    // Флаг bit3 (data descriptor): размеры в локальном заголовке нулевые,
    // настоящий размер даёт central directory — обход останавливается.
    let data_len = if flags & 0x0008 != 0 { 0 } else { comp_size };
    Some((name, name_start + name_len + extra_len + data_len))
}

/// OOXML-часть документа по имени записи: `word/` — docx, `xl/` — xlsx.
fn ooxml_extension(name: &str) -> Option<&'static str> {
    if name.starts_with("word/") {
        Some("docx")
    } else if name.starts_with("xl/") {
        Some("xlsx")
    } else {
        None
    }
}

/// Инкрементальное состояние поиска конца файла при дочитывании (P3-3).
///
/// Дочитывание добавляет к буферу файла по одному кластеру, поэтому
/// поиск конца не должен пересматривать весь буфер на каждой итерации:
/// состояние запоминает, что уже проверено.
#[derive(Debug, Clone, Copy)]
enum TailState {
    /// JPEG: позиция, с которой продолжается структурный обход маркеров
    /// (см. [`jpeg_walk`]).
    Walk(usize),
    /// Позиция, до которой проверены позиции маркера конца: следующая
    /// проверка начинается с перекрытием на длину маркера.
    Scanned(usize),
}

/// Состояние поиска для файла, обрезанного на границе пачки.
///
/// `head` — уже прочитанная часть файла (результат [`measure`] с
/// `truncated == true`), по нему вычисляется, с чего продолжать.
fn tail_state(head: &[u8], kind: CarveKind) -> TailState {
    match kind {
        CarveKind::Jpeg => match jpeg_walk(head, 2) {
            // Конец найден — дочитывание не запускается (недостижимо).
            JpegEnd::Eoi(_) => TailState::Scanned(head.len()),
            JpegEnd::NeedMore(resume) => TailState::Walk(resume),
            // Битая структура: measure уже искал EOI по всему head.
            JpegEnd::Broken => TailState::Scanned(head.len()),
        },
        // Ложный EOCD без валидной central directory мог остаться
        // недочитанным — водяной знак возвращает его позицию.
        CarveKind::Zip => {
            let (_, next) = zip_eocd_end(head, 0);
            TailState::Scanned(next)
        }
        // PDF и PNG: все позиции маркеров в head уже проверены
        // (валидность трейлера зависит только от байтов слева).
        _ => TailState::Scanned(head.len()),
    }
}

/// Поиск конца файла в накопленных байтах при дочитывании (P3-3).
///
/// Работает только с новыми байтами (плюс перекрытие на длину маркера),
/// обновляя `state`; `None` — конец ещё не виден, файл продолжается.
fn find_tail_end(file: &[u8], kind: CarveKind, state: &mut TailState) -> Option<usize> {
    // JPEG в режиме структурного обхода (см. tail_state).
    if kind == CarveKind::Jpeg {
        if let TailState::Walk(resume) = state {
            return match jpeg_walk(file, *resume) {
                JpegEnd::Eoi(end) => Some(end),
                JpegEnd::NeedMore(next) => {
                    *resume = next;
                    None
                }
                // Битая длина сегмента: обход дальше невозможен, конец ищется
                // наивно по первому EOI — включая уже прочитанные байты.
                JpegEnd::Broken => {
                    *state = TailState::Scanned(0);
                    None
                }
            };
        }
    }
    let TailState::Scanned(scanned) = *state else {
        // Недостижимо: Walk создаётся только для JPEG (обработан выше).
        return None;
    };
    let (end, next) = match kind {
        // Наивный поиск EOI: структура JPEG оказалась неразбираемой.
        CarveKind::Jpeg => {
            let from = scanned.saturating_sub(1);
            match find_subslice(&file[from..], &[0xFF, 0xD9]) {
                // Конец найден — состояние больше не используется.
                Some(rel) => (Some(from + rel + 2), file.len()),
                None => (None, file.len()),
            }
        }
        CarveKind::Png => {
            let from = scanned.saturating_sub(3);
            match find_subslice(&file[from..], b"IEND") {
                // IEND + 4 байта CRC (как в measure/naive_end).
                Some(rel) => (Some((from + rel + 8).min(file.len())), file.len()),
                None => (None, file.len()),
            }
        }
        CarveKind::Pdf => pdf_trailer_end(file, scanned),
        CarveKind::Zip => zip_eocd_end(file, scanned),
    };
    *state = TailState::Scanned(next);
    end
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
        // JPEG: сигнатура + валидный сегмент APP0 (длина 16, включая
        // поле длины) + EOI. Раньше здесь стояла длина 0x1122 — битая
        // структура, которую структурный обход не может разобрать.
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpeg.extend_from_slice(b"JFIF\0\0\0\0"); // payload 1: 8 байт
        jpeg.extend_from_slice(&[0x00; 6]); // payload 2: 8 + 6 = 14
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

    /// P3-3: JPEG разбирается по структуре маркеров — вложенный JPEG
    /// (миниатюра в APP1/EXIF) со своим `FF D9` внутри сегмента не
    /// обрывает файл раньше настоящего EOI.
    #[test]
    fn jpeg_walk_skips_embedded_thumbnail() {
        let mut jpeg = vec![0xFF, 0xD8]; // SOI
        // APP1, внутри — вложенный JPEG целиком (SOI + EOI).
        let embedded = [0xFFu8, 0xD8, 0xFF, 0xD9];
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&((2 + embedded.len()) as u16).to_be_bytes());
        jpeg.extend_from_slice(&embedded);
        // Основное изображение: SOS + данные + настоящий EOI.
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02]);
        jpeg.extend_from_slice(&[0x11, 0x22]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        let (len, truncated) = measure(&jpeg, 0, CarveKind::Jpeg, jpeg.len());
        assert!(!truncated, "EOI найден в пределах данных");
        assert_eq!(
            len,
            jpeg.len(),
            "внутренний EOI не должен обрывать файл раньше настоящего"
        );
    }

    /// P3-3: PDF заканчивается по трейлеру `startxref … %%EOF` — `%%EOF`
    /// внутри потока данных не является концом файла.
    #[test]
    fn pdf_ends_at_startxref_trailer_not_plain_eof() {
        let mut pdf = b"%PDF-1.7\n".to_vec();
        pdf.extend_from_slice(b"1 0 obj\nstream\n%%EOF\nendstream\nendobj\n");
        pdf.extend_from_slice(b"startxref\n123\n%%EOF");

        let (len, truncated) = measure(&pdf, 0, CarveKind::Pdf, pdf.len());
        assert!(!truncated, "трейлер найден в пределах данных");
        assert_eq!(
            len,
            pdf.len(),
            "первый %%EOF в потоке не должен обрывать PDF"
        );
    }

    /// P3-3: конец ZIP определяется по EOCD, который указывает на свою
    /// central directory — ложный `PK\x05\x06` внутри данных не обрывает
    /// архив.
    #[test]
    fn zip_ends_at_eocd_pointing_to_central_directory() {
        // Stored-данные записи содержат ложный EOCD.
        let zip = crate::testimg::fake_zip(&[("doc.bin", b"decoy PK\x05\x06 inside")]);
        let (len, truncated) = measure(&zip, 0, CarveKind::Zip, zip.len());
        assert!(!truncated, "настоящий EOCD найден в пределах данных");
        assert_eq!(
            len,
            zip.len(),
            "ложный EOCD внутри данных не должен обрывать ZIP"
        );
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
