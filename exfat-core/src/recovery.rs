//! Движок восстановления файлов: извлечение данных на целевой диск.
//!
//! Возможности (ТЗ п.4.3–4.4, roadmap этап 4):
//! * два режима чтения — последовательный (`NoFatChain`/затёртая FAT) и по
//!   цепочке FAT;
//! * отказоустойчивое чтение: посекторный откат при ошибке чтения с заполнением
//!   битых участков нулями (файл остаётся частично восстановимым);
//! * защита от записи на сканируемый том (цель не должна совпадать с источником);
//! * пакетное восстановление с детальным отчётом (`RecoveryReport`), которое
//!   не прерывается при частичных ошибках.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::device::{volume_disk_numbers, BlockDevice};
use crate::dir_entry::{sanitize_file_name, FileNode};
use crate::error::{IoError, IoResult};
use crate::vfs::VirtualFileSystem;
use crate::volume::Volume;

/// Сколько раз подряд пропускать сбойный сектор, прежде чем сдаться.
const MAX_SECTOR_RETRIES: usize = 2;

/// Причина, по которой файл восстановить не удалось.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryFailure {
    /// Ошибка системного чтения (сектор/блок).
    Io(String),
    /// Кластеры перезаписаны чужими данными.
    Overwritten,
    /// Цепочка кластеров критически повреждена.
    BrokenChain(String),
    /// Ошибка записи в целевой каталог.
    TargetWrite(String),
    /// Файл пуст или не имеет данных.
    NoData,
    /// Целевой путь совпадает с исходным томом.
    SameVolume,
}

impl fmt::Display for RecoveryFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecoveryFailure::Io(msg) => write!(f, "Sector read error: {msg}"),
            RecoveryFailure::Overwritten => write!(f, "Clusters overwritten"),
            RecoveryFailure::BrokenChain(msg) => write!(f, "Broken cluster chain: {msg}"),
            RecoveryFailure::TargetWrite(msg) => write!(f, "Write error: {msg}"),
            RecoveryFailure::NoData => write!(f, "No data (empty file)"),
            RecoveryFailure::SameVolume => {
                write!(f, "Target folder is on the volume being scanned")
            }
        }
    }
}

/// Результат восстановления одного файла.
#[derive(Debug, Clone)]
pub struct FileResult {
    /// Путь в дереве (например `/docs/report.txt`).
    pub source_path: String,
    /// Путь файла относительно целевой папки (включая каталоги источника,
    /// например `docs/report.txt`) — P3-1: структура папок сохраняется.
    pub target_name: String,
    pub bytes_written: u64,
    pub bytes_expected: u64,
    /// Файл был частично повреждён, но данные записаны.
    pub damaged: bool,
    /// FAT-цепочка оказалась короче `data_length` (FAT обрезана) — файл
    /// читался как непрерывный от `first_cluster` (P1-9).
    pub contiguous_fallback: bool,
    pub failure: Option<RecoveryFailure>,
}

impl FileResult {
    pub fn is_success(&self) -> bool {
        self.failure.is_none()
    }
}

/// Итоговый отчёт пакетного восстановления.
#[derive(Debug, Default, Clone)]
pub struct RecoveryReport {
    pub results: Vec<FileResult>,
    /// Целевая директория (для кнопки «открыть папку»).
    pub target_dir: PathBuf,
}

impl RecoveryReport {
    pub fn succeeded(&self) -> impl Iterator<Item = &FileResult> {
        self.results.iter().filter(|r| r.is_success())
    }

    pub fn failed(&self) -> impl Iterator<Item = &FileResult> {
        self.results.iter().filter(|r| !r.is_success())
    }

    pub fn success_count(&self) -> usize {
        self.results.iter().filter(|r| r.is_success()).count()
    }

    pub fn failure_count(&self) -> usize {
        self.results.len() - self.success_count()
    }

    pub fn total_bytes(&self) -> u64 {
        self.succeeded().map(|r| r.bytes_written).sum()
    }

    /// Многострочный текстовый отчёт (для сохранения в лог).
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str("=== Recovery report ===\n");
        out.push_str(&format!("Target folder: {}\n", self.target_dir.display()));
        out.push_str(&format!(
            "Succeeded: {}, failed: {}, bytes written: {}\n\n",
            self.success_count(),
            self.failure_count(),
            self.total_bytes()
        ));
        for r in &self.results {
            let mark = if r.is_success() { "OK " } else { "ERR" };
            out.push_str(&format!("[{mark}] {}\n", r.source_path));
            if r.is_success() {
                out.push_str(&format!(
                    "      → {} ({} bytes{}{})\n",
                    r.target_name,
                    r.bytes_written,
                    if r.damaged { ", partially damaged" } else { "" },
                    if r.contiguous_fallback {
                        ", short FAT chain: read contiguous"
                    } else {
                        ""
                    }
                ));
            } else if let Some(reason) = &r.failure {
                out.push_str(&format!("      reason: {reason}\n"));
            }
        }
        out
    }
}

/// Извлечь букву диска из пути (`C:\...`, `\\?\C:\...`, `/mnt/...`).
fn drive_letter(path: &Path) -> Option<char> {
    let s = path.to_string_lossy();
    // Отрезаем канонический префикс \\?\ и UNC-начало \\server\share.
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let s = s.strip_prefix(r"\\").unwrap_or(s);
    let mut chars = s.chars();
    let first = chars.next()?;
    let second = chars.next()?;
    if second == ':' && first.is_ascii_alphabetic() {
        return Some(first);
    }
    None
}

/// Разобранный путь сканируемого источника.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScanSource {
    /// Физический диск `\\.\PhysicalDriveN`.
    PhysicalDrive(u32),
    /// Логический том `\\.\X:`.
    Volume(char),
    /// Файл-образ диска (или иной путь): сравнение идёт по каталогу.
    Path(String),
}

/// Разобрать путь источника в [`ScanSource`].
fn parse_scan_source(source_path: &str) -> ScanSource {
    if let Some(number) = crate::scan::physical_drive_number(source_path) {
        return ScanSource::PhysicalDrive(number);
    }
    if let Some(rest) = source_path.strip_prefix(r"\\.\") {
        let mut chars = rest.chars();
        if let (Some(letter), Some(':'), None) = (chars.next(), chars.next(), chars.next()) {
            if letter.is_ascii_alphabetic() {
                return ScanSource::Volume(letter);
            }
        }
    }
    ScanSource::Path(source_path.to_string())
}

/// Чистая логика сравнения цели со сканируемым **устройством**.
///
/// Не обращается ни к файловой системе, ни к IOCTL — тестируется без
/// реальных дисков.
///
/// * `target_drive` — буква диска, на котором лежит цель
///   (`None` — определить не удалось);
/// * `source` — разобранный путь источника;
/// * `target_disks` — номера физических дисков тома цели (пусто — запрос
///   `volume_disk_numbers` не удался или том к дискам не привязан).
///
/// Во всех неопределённых случаях возвращается отказ (`true`): цель на
/// сканируемом диске, неопределимый диск цели, недоступный IOCTL.
fn target_conflicts(target_drive: Option<char>, source: &ScanSource, target_disks: &[u32]) -> bool {
    match source {
        ScanSource::PhysicalDrive(number) => match target_drive {
            // Диск цели определить не удалось — отказ.
            None => true,
            // Том цели не привязан к физическим дискам (IOCTL запрещён или
            // том не поддерживает экстенты) — исключить совпадение нельзя →
            // отказ.
            Some(_) if target_disks.is_empty() => true,
            Some(_) => target_disks.contains(number),
        },
        ScanSource::Volume(letter) => match target_drive {
            None => true,
            Some(drive) => drive.eq_ignore_ascii_case(letter),
        },
        // Файл-образ: сравнение по каталогу выполняется вызывающим кодом
        // (требуется канонизация обоих путей).
        ScanSource::Path(_) => false,
    }
}

/// Привести путь к абсолютному: относительные пути отсчитываются от
/// текущего каталога.
fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path.to_path_buf(),
    }
}

/// Канонизация цели, которая ещё не существует: канонизируется ближайший
/// существующий родитель, к нему дописываются оставшиеся компоненты.
///
/// Без этого цель вида `D:\Out` (папка создастся позже) не получила бы
/// букву диска, и защита от записи на источник срабатывала бы не всегда.
fn canonicalize_target(target: &Path) -> PathBuf {
    let abs = absolute_path(target);
    let mut remaining: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(canon) = cur.canonicalize() {
            let mut out = canon;
            for part in remaining.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                remaining.push(name.to_os_string());
                cur = parent;
            }
            // Дошли до корня (или UNC-шары) — возвращаем абсолютный путь как есть.
            _ => return abs,
        }
    }
}

/// Цель лежит в том же каталоге, что и файл-образ источника
/// (консервативная эвристика для тестов/отладки).
fn same_directory_as_image(target: &Path, source_path: &str) -> bool {
    if let Ok(source_canon) = Path::new(source_path).canonicalize() {
        if let (Some(src_parent), Some(tgt_parent)) = (
            source_canon.parent().and_then(|p| p.canonicalize().ok()),
            target.canonicalize().ok(),
        ) {
            return src_parent == tgt_parent;
        }
    }
    false
}

/// Защита: путь назначения не должен находиться на сканируемом томе.
///
/// `source_path` — путь устройства/образа (`\\.\C:`, `\\.\PhysicalDrive0`
/// или файл образа).
///
/// * Для логического тома сверяется буква диска цели.
/// * Для физического диска цель отклоняется, если её том размещён на этом
///   диске (номера берутся из `volume_disk_numbers`); если диск цели
///   определить не удалось — тоже отказ.
/// * Для образа сверяется каталог (эвристика).
pub fn target_on_source_volume(target: &Path, source_path: &str) -> bool {
    let source = parse_scan_source(source_path);
    match source {
        ScanSource::Path(image) => same_directory_as_image(target, &image),
        ref device => {
            // Относительные пути → абсолютные, несуществующая цель →
            // канонизация ближайшего существующего родителя.
            let resolved = canonicalize_target(target);
            let drive = drive_letter(&resolved);
            let target_disks: Vec<u32> = match drive {
                Some(letter) => volume_disk_numbers(&format!(r"\\.\{letter}:")),
                None => Vec::new(),
            };
            target_conflicts(drive, device, &target_disks)
        }
    }
}

/// Движок восстановления одного файла.
pub struct RecoveryEngine<'a> {
    pub device: &'a mut dyn BlockDevice,
    pub volume: &'a mut Volume,
}

impl<'a> RecoveryEngine<'a> {
    pub fn new(device: &'a mut dyn BlockDevice, volume: &'a mut Volume) -> Self {
        RecoveryEngine { device, volume }
    }

    /// Вычислить цепочку кластеров файла (последовательно или по FAT).
    ///
    /// Ограничение длины — число кластеров тома (P1-10): цикл в
    /// повреждённой FAT не даёт больше звеньев.
    pub fn clusters_for(&mut self, node: &FileNode) -> IoResult<Vec<u32>> {
        node.cluster_chain(
            self.device,
            &mut self.volume.fat,
            self.volume.cluster_size,
            self.volume.boot.cluster_count as usize,
            self.volume.boot.cluster_count,
        )
    }

    /// Восстановить файл `node` в каталог `target_dir`.
    ///
    /// * `device_path` — путь сканируемого устройства/образа (для проверки
    ///   совпадения с целевым томом);
    /// * `source_path` — полный путь узла в дереве (для отчёта).
    ///
    /// Возвращает результат с детальной статистикой; частичные повреждения
    /// не прерывают процесс — битые сектора заполняются нулями.
    pub fn recover_node(
        &mut self,
        node: &FileNode,
        device_path: &str,
        source_path: &str,
        target_dir: &Path,
        used_names: &mut HashSet<String>,
    ) -> FileResult {
        let source_path_str = source_path.to_string();

        if node.is_directory {
            return FileResult {
                source_path: source_path_str,
                target_name: String::new(),
                bytes_written: 0,
                bytes_expected: 0,
                damaged: false,
                contiguous_fallback: false,
                failure: Some(RecoveryFailure::NoData),
            };
        }

        if target_on_source_volume(target_dir, device_path) {
            return FileResult {
                source_path: source_path_str,
                target_name: String::new(),
                bytes_written: 0,
                bytes_expected: 0,
                damaged: false,
                contiguous_fallback: false,
                failure: Some(RecoveryFailure::SameVolume),
            };
        }

        if node.data_length == 0 || node.first_cluster < 2 {
            return FileResult {
                source_path: source_path_str,
                target_name: String::new(),
                bytes_written: 0,
                bytes_expected: 0,
                damaged: false,
                contiguous_fallback: false,
                failure: Some(RecoveryFailure::NoData),
            };
        }

        // Целевой каталог создаём заранее.
        if let Err(e) = fs::create_dir_all(target_dir) {
            return FileResult {
                source_path: source_path_str,
                target_name: String::new(),
                bytes_written: 0,
                bytes_expected: node.data_length,
                damaged: false,
                contiguous_fallback: false,
                failure: Some(RecoveryFailure::TargetWrite(e.to_string())),
            };
        }

        // Цепочка кластеров: последовательно (NoFatChain) или по FAT.
        let mut clusters = match self.clusters_for(node) {
            Ok(c) if !c.is_empty() => c,
            Ok(_) => {
                return FileResult {
                    source_path: source_path_str,
                    target_name: String::new(),
                    bytes_written: 0,
                    bytes_expected: node.data_length,
                    damaged: false,
                    contiguous_fallback: false,
                    failure: Some(RecoveryFailure::BrokenChain(
                        "empty chain with non-zero length".to_string(),
                    )),
                }
            }
            Err(e) => {
                return FileResult {
                    source_path: source_path_str,
                    target_name: String::new(),
                    bytes_written: 0,
                    bytes_expected: node.data_length,
                    damaged: false,
                    contiguous_fallback: false,
                    failure: Some(RecoveryFailure::BrokenChain(e.to_string())),
                }
            }
        };

        // P1-9: FAT-цепочка короче data_length (FAT обрезана/битая) —
        // читаем файл как непрерывный от first_cluster и помечаем это
        // в отчёте.
        let mut contiguous_fallback = false;
        let needed = node.data_length.div_ceil(self.volume.cluster_size.max(1));
        if !node.no_fat_chain && (clusters.len() as u64) < needed {
            let contiguous = self.contiguous_clusters(node.first_cluster, needed);
            if !contiguous.is_empty() {
                clusters = contiguous;
                contiguous_fallback = true;
            }
        }

        // Уникальное имя в целевом каталоге (санитизировано, не существует).
        let target_name = unique_name(target_dir, &node.name, used_names);
        let target_file = target_dir.join(&target_name);

        // Открываем через `create_new`: существующий файл никогда не
        // перезаписывается, даже если он появился после проверки имён.
        // При отказе просто возвращаем ошибку — чужой файл не трогаем.
        let file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target_file)
        {
            Ok(f) => f,
            Err(e) => {
                return FileResult {
                    source_path: source_path_str,
                    target_name,
                    bytes_written: 0,
                    bytes_expected: node.data_length,
                    damaged: false,
                    contiguous_fallback: false,
                    failure: Some(RecoveryFailure::TargetWrite(e.to_string())),
                };
            }
        };

        let expected = node.data_length;
        // P1-12: байты за ValidDataLength на диске недостоверны.
        let valid = node.valid_data_length.min(expected);
        let (written, damaged, failure) = self.copy_clusters(&clusters, expected, valid, file);

        // Пустой результат при полном отказе — удаляем файл-заглушку
        // (файл создан нами через `create_new` выше).
        if written == 0 && failure.is_some() {
            let _ = fs::remove_file(&target_file);
            return FileResult {
                source_path: source_path_str,
                target_name,
                bytes_written: 0,
                bytes_expected: expected,
                damaged,
                contiguous_fallback,
                failure,
            };
        }

        FileResult {
            source_path: source_path_str,
            target_name,
            bytes_written: written,
            bytes_expected: expected,
            damaged,
            contiguous_fallback,
            failure,
        }
    }

    /// Непрерывная цепочка от `first_cluster` длиной `needed` кластеров,
    /// не выходящая за край кластерной кучи `2..=cluster_count + 1` (P1-9).
    ///
    /// Пустая, если `first_cluster` сам вне кучи — тогда вызывающий
    /// оставляет исходную цепочку.
    fn contiguous_clusters(&self, first_cluster: u32, needed: u64) -> Vec<u32> {
        let last_valid = self.volume.boot.cluster_count.saturating_add(1);
        if first_cluster < 2 || first_cluster > last_valid {
            return Vec::new();
        }
        let by_heap = u64::from(last_valid - first_cluster) + 1;
        let n = needed.min(by_heap) as u32;
        (0..n).map(|i| first_cluster + i).collect()
    }

    /// Последовательное копирование кластеров в открытый файл с посекторным
    /// откатом.
    ///
    /// При ошибке чтения блока сектора читаются поштучно; сбойные сектора
    /// записываются нулями, файл помечается повреждённым, чтение продолжается.
    ///
    /// Байты начиная с `valid` (ValidDataLength, P1-12) заменяются нулями:
    /// за границей достоверных данных на диске может лежать что угодно.
    ///
    /// `file` должен быть открыт на запись вызывающим кодом (см.
    /// `create_new` в [`Self::recover_node`]).
    ///
    /// Возвращает `(байт_записано, повреждён, причина_отказа)`.
    fn copy_clusters(
        &mut self,
        clusters: &[u32],
        expected: u64,
        valid: u64,
        file: fs::File,
    ) -> (u64, bool, Option<RecoveryFailure>) {
        let cluster_size = self.volume.cluster_size as usize;
        let sector_size = self.volume.sector_size.max(512) as usize;

        let mut writer = std::io::BufWriter::new(file);

        let mut written: u64 = 0;
        let mut damaged = false;
        let mut consecutive_failures = 0usize;

        for &cluster in clusters {
            if written >= expected {
                break;
            }
            let remaining = (expected - written) as usize;
            let chunk_len = cluster_size.min(remaining);
            let offset = match self.volume.cluster_offset(cluster) {
                Some(o) => o,
                None => {
                    damaged = true;
                    break;
                }
            };

            let mut buf = vec![0u8; chunk_len];
            match self.read_block_resilient(offset, &mut buf, sector_size) {
                Ok(true) => {
                    // Полностью прочитано — счётчик подряд идущих ошибок
                    // сбрасывается (P0-4): единичные сбои не должны копиться.
                    consecutive_failures = 0;
                }
                Ok(false) => {
                    // Часть данных заменена нулями (битые сектора).
                    damaged = true;
                    consecutive_failures = 0;
                }
                Err(e) => {
                    // Критическая ошибка: заполняем нулями и продолжаем.
                    damaged = true;
                    consecutive_failures += 1;
                    if consecutive_failures > MAX_SECTOR_RETRIES {
                        // Записываем нулями остаток и сообщаем об ошибке.
                        let zeros = vec![0u8; chunk_len];
                        if writer.write_all(&zeros).is_err() {
                            let _ = writer.flush();
                            return (
                                written,
                                true,
                                Some(RecoveryFailure::Io(e.to_string())),
                            );
                        }
                        written += chunk_len as u64;
                        let _ = writer.flush();
                        return (
                            written,
                            true,
                            Some(RecoveryFailure::Io(e.to_string())),
                        );
                    }
                }
            }

            // P1-12: байты за ValidDataLength на диске недостоверны —
            // пишем нули, размер файла при этом не уменьшается.
            if valid < expected {
                let zero_from = valid.saturating_sub(written) as usize;
                if zero_from < buf.len() {
                    buf[zero_from..].fill(0);
                }
            }

            if let Err(e) = writer.write_all(&buf) {
                let _ = writer.flush();
                return (
                    written,
                    damaged,
                    Some(RecoveryFailure::TargetWrite(e.to_string())),
                );
            }
            written += chunk_len as u64;        }

        if let Err(e) = writer.flush() {
            return (
                written,
                damaged,
                Some(RecoveryFailure::TargetWrite(e.to_string())),
            );
        }

        let failure = if written < expected && !damaged {
            // Цепочка оборвалась раньше срока.
            Some(RecoveryFailure::BrokenChain(format!(
                "read {written} of {expected} bytes"
            )))
        } else {
            None
        };
        (written, damaged, failure)
    }

    /// Чтение блока с посекторным откатом.
    ///
    /// Возвращает `Ok(true)` — всё прочитано без единой ошибки,
    /// `Ok(false)` — часть секторов заменена нулями (ошибка или короткое
    /// чтение), `Err` — блок не читается вовсе.
    fn read_block_resilient(
        &mut self,
        offset: u64,
        buf: &mut [u8],
        sector_size: usize,
    ) -> IoResult<bool> {
        match self.device.read_at(offset, buf) {
            Ok(n) if n >= buf.len() => Ok(true),
            Ok(n) => {
                // Короткое чтение: остаток — нули.
                for byte in buf[n..].iter_mut() {
                    *byte = 0;
                }
                Ok(false)
            }
            Err(_) => {
                // Блочное чтение упало — пробуем посекторно.
                self.read_sector_by_sector(offset, buf, sector_size)
            }
        }
    }

    /// Посекторное чтение блока: сбойные сектора заменяются нулями.
    ///
    /// Возвращает `Ok(true)` только если **ни один** сектор не дал ошибки
    /// и не прочитался коротко: раньше здесь возвращалось `Ok(any_ok)` —
    /// один битый сектор среди удачных считался успехом, и файл
    /// помечался целым (ложный успех при частично повреждённом кластере).
    fn read_sector_by_sector(
        &mut self,
        offset: u64,
        buf: &mut [u8],
        sector_size: usize,
    ) -> IoResult<bool> {
        let mut had_error = false;
        let mut all_failed = true;
        let mut pos = 0usize;
        while pos < buf.len() {
            let len = sector_size.min(buf.len() - pos);
            let mut sector = vec![0u8; len];
            match self.device.read_at(offset + pos as u64, &mut sector) {
                Ok(n) if n >= len => {
                    buf[pos..pos + len].copy_from_slice(&sector);
                    all_failed = false;
                }
                Ok(n) => {
                    // частично — остальное нулями (короткое чтение = сбой).
                    buf[pos..pos + n].copy_from_slice(&sector[..n]);
                    for b in buf[pos + n..pos + len].iter_mut() {
                        *b = 0;
                    }
                    all_failed = false;
                    had_error = true;
                }
                Err(_) => {
                    for b in buf[pos..pos + len].iter_mut() {
                        *b = 0;
                    }
                    had_error = true;
                }
            }
            pos += len;
        }
        if all_failed {
            return Err(IoError::ReadFailed {
                offset,
                requested: buf.len(),
                code: 0,
            });
        }
        Ok(!had_error)
    }
}

/// Уникальное имя файла в целевой директории (без перезаписи).
///
/// Имя сначала санитизируется ([`crate::dir_entry::sanitize_file_name`]),
/// затем, если оно занято, к нему добавляется счётчик `name (1).ext`.
/// После исчерпания счётчика берётся имя с уникальным токеном
/// (pid + атомарный счётчик) — существующий путь не возвращается никогда;
/// окончательную гарантию даёт открытие файла через `create_new`.
fn unique_name(dir: &Path, name: &str, used: &mut HashSet<String>) -> String {
    let sanitized = sanitize_file_name(name);
    let (stem, ext) = split_name(&sanitized);

    let mut candidate = sanitized;
    if name_taken(dir, &candidate, used) {
        let mut free = None;
        for i in 1..UNIQUE_COUNTER_LIMIT {
            let attempt = format!("{stem} ({i}){ext}");
            if !name_taken(dir, &attempt, used) {
                free = Some(attempt);
                break;
            }
        }
        candidate = free.unwrap_or_else(|| token_name(dir, &stem, &ext, used));
    }
    used.insert(candidate.to_lowercase());
    candidate
}

/// Обычный счётчик дубликатов исчерпывается — дальше только токен.
const UNIQUE_COUNTER_LIMIT: u32 = 10_000;

/// Имя после исчерпания счётчика: `stem (pid_n)ext`.
///
/// Каждый кандидат проверяется по `used` и по диску; каталог содержит
/// конечное число файлов, а кандидаты различны, поэтому цикл завершается.
fn token_name(dir: &Path, stem: &str, ext: &str, used: &HashSet<String>) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let mut n = NEXT.load(Ordering::Relaxed);
    loop {
        let candidate = format!("{stem} ({pid}_{n}){ext}");
        n = n.wrapping_add(1);
        if !name_taken(dir, &candidate, used) {
            NEXT.store(n, Ordering::Relaxed);
            return candidate;
        }
    }
}

/// Имя занято в наборе `used` либо уже существует в `dir`.
fn name_taken(dir: &Path, candidate: &str, used: &HashSet<String>) -> bool {
    used.contains(&candidate.to_lowercase()) || dir.join(candidate).exists()
}

fn split_name(name: &str) -> (String, String) {
    match name.rfind('.') {
        Some(pos) if pos > 0 => (name[..pos].to_string(), name[pos..].to_string()),
        _ => (name.to_string(), String::new()),
    }
}

/// Относительный путь узла в целевом дереве: компоненты пути источника
/// санитизируются **по отдельности** ([`sanitize_file_name`]) — `..`, `.`,
/// пустые и запрещённые компоненты не могут вывести запись за пределы
/// целевой папки (P3-1: структура папок).
fn sanitized_relative_path(source_path: &str) -> PathBuf {
    source_path
        .split('/')
        .filter(|c| !c.is_empty())
        .map(sanitize_file_name)
        .collect()
}

/// Пакетное восстановление выбранных узлов.
///
/// Не прерывается при ошибках: каждый файл обрабатывается независимо,
/// результаты собираются в [`RecoveryReport`].
pub fn batch_recover(
    fs: &VirtualFileSystem,
    device: &mut dyn BlockDevice,
    volume: &mut Volume,
    indices: &[usize],
    device_path: &str,
    target_dir: &Path,
) -> RecoveryReport {
    batch_recover_with(fs, device, volume, indices, device_path, target_dir, &mut |_, _| {})
}

/// Пакетное восстановление с отчётом о прогрессе: `progress(done, total)`
/// вызывается после каждого обработанного файла.
///
/// P3-1: структура папок сохраняется — каждый файл лежит в целевой
/// папке по своему пути в источнике (`/docs/report.txt` →
/// `target/docs/report.txt`), каталоги источника (включая пустые)
/// создаются в целевом дереве. Имена в [`FileResult::target_name`]
/// относятся к целевой папке и открываются от неё же.
pub fn batch_recover_with(
    fs: &VirtualFileSystem,
    device: &mut dyn BlockDevice,
    volume: &mut Volume,
    indices: &[usize],
    device_path: &str,
    target_dir: &Path,
    progress: &mut dyn FnMut(usize, usize),
) -> RecoveryReport {
    let mut report = RecoveryReport {
        results: Vec::new(),
        target_dir: target_dir.to_path_buf(),
    };
    // Занятые имена — отдельно на каждый каталог: одно и то же имя в
    // разных папках конфликта не создаёт.
    let mut used_names: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut engine = RecoveryEngine::new(device, volume);
    let total = indices.len();
    let mut done = 0usize;
    // Цель на сканируемом томе: каталоги источника не создаём (запись
    // на источник запрещена); файлы и так получат SameVolume.
    let target_blocked = target_on_source_volume(target_dir, device_path);

    for &index in indices {
        let node = match fs.nodes.get(index) {
            Some(n) => n.clone(),
            None => continue,
        };
        let source_path = fs.path_of(index);
        let rel = sanitized_relative_path(&source_path);

        if node.is_directory {
            // Каталог создаётся даже пустым — структура папок сохраняется.
            if !target_blocked {
                let _ = fs::create_dir_all(target_dir.join(&rel));
            }
            continue;
        }

        let parent = rel.parent().map(Path::to_path_buf).unwrap_or_default();
        let dir = target_dir.join(&parent);
        let used = used_names.entry(parent.clone()).or_default();
        let mut result =
            engine.recover_node(&node, device_path, &source_path, &dir, used);
        // В отчёте путь относительно целевой папки (с каталогами).
        if !result.target_name.is_empty() {
            let mut full = parent;
            full.push(&result.target_name);
            result.target_name = full.to_string_lossy().into_owned();
        }
        report.results.push(result);
        done += 1;
        progress(done, total);
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::ImageFileDevice;

    #[test]
    fn unique_names_avoid_collisions() {
        let dir = std::env::temp_dir();
        let mut used = HashSet::new();
        let a = unique_name(&dir, "file.txt", &mut used);
        assert_eq!(a, "file.txt");
        let b = unique_name(&dir, "file.txt", &mut used);
        assert_ne!(b, "file.txt");
        assert!(b.starts_with("file (1)"));
    }

    #[test]
    fn splits_names() {
        assert_eq!(split_name("archive.tar.gz"), ("archive.tar".into(), ".gz".into()));
        assert_eq!(split_name("README"), ("README".into(), "".into()));
        assert_eq!(split_name(".hidden"), (".hidden".into(), "".into()));
    }

    #[test]
    fn detects_same_volume_for_logical_drives() {
        // Цель на C: при сканировании C: — опасно.
        let target = Path::new("C:\\Recovery");
        assert!(target_on_source_volume(target, "\\\\.\\C:"));
        // Цель на D: при сканировании C: — безопасно.
        let other = Path::new("D:\\Recovery");
        assert!(!target_on_source_volume(other, "\\\\.\\C:"));
    }

    /// Регрессия: раньше для `\\.\PhysicalDriveN` проверка **всегда**
    /// возвращала `false` — цель на сканируемом физическом диске не
    /// отклонялась, и восстановление могло затереть источник.
    #[test]
    fn rejects_target_on_scanned_physical_drive() {
        // Сканируем диск, на котором лежит цель C:\Recovery: либо IOCTL
        // подтвердил привязку C: к этому диску, либо IOCTL недоступен —
        // в обоих случаях диск цели не удалось исключить → отказ.
        let disks = volume_disk_numbers(r"\\.\C:");
        let scanned = disks.first().copied().unwrap_or(0);
        assert!(target_on_source_volume(
            Path::new("C:\\Recovery"),
            &format!(r"\\.\PhysicalDrive{scanned}")
        ));
    }

    /// Цель на другом физическом диске разрешается (если IOCTL доступен).
    #[test]
    fn allows_target_on_another_physical_drive() {
        let disks = volume_disk_numbers(r"\\.\C:");
        if disks.is_empty() {
            // IOCTL запрещён без прав администратора: диск цели определить
            // не удалось → отказ по правилам безопасности. Кейс «разрешено»
            // покрыт чистой функцией `target_conflicts` ниже.
            return;
        }
        let other = (0..1024u32)
            .find(|n| !disks.contains(n))
            .expect("хотя бы один номер вне привязок C:");
        assert!(!target_on_source_volume(
            Path::new("C:\\Recovery"),
            &format!(r"\\.\PhysicalDrive{other}")
        ));
    }

    /// Чистая логика сравнения: тестируется без реальных дисков и IOCTL.
    #[test]
    fn pure_check_decides_by_disk_numbers() {
        let source = ScanSource::PhysicalDrive(2);
        // Цель на сканируемом диске — отказ.
        assert!(target_conflicts(Some('E'), &source, &[2]));
        assert!(target_conflicts(Some('E'), &source, &[0, 2, 5]));
        // Цель на другом диске — разрешено.
        assert!(!target_conflicts(Some('E'), &source, &[0, 1]));
        // Диск цели определить не удалось — отказ.
        assert!(target_conflicts(None, &source, &[]));
        assert!(target_conflicts(None, &source, &[1]));
        // Том цели не привязан к физическим дискам — отказ.
        assert!(target_conflicts(Some('E'), &source, &[]));
    }

    /// Чистая логика для логических томов: сравнение букв дисков.
    #[test]
    fn pure_check_compares_volume_letters() {
        assert!(target_conflicts(
            Some('C'),
            &ScanSource::Volume('C'),
            &[]
        ));
        assert!(target_conflicts(
            Some('c'),
            &ScanSource::Volume('C'),
            &[]
        ));
        assert!(!target_conflicts(
            Some('D'),
            &ScanSource::Volume('C'),
            &[]
        ));
        assert!(target_conflicts(None, &ScanSource::Volume('C'), &[]));
    }

    /// Разбор пути источника.
    #[test]
    fn parses_scan_sources() {
        assert_eq!(
            parse_scan_source(r"\\.\PhysicalDrive0"),
            ScanSource::PhysicalDrive(0)
        );
        assert_eq!(
            parse_scan_source(r"\\.\PhysicalDrive12"),
            ScanSource::PhysicalDrive(12)
        );
        assert_eq!(parse_scan_source(r"\\.\C:"), ScanSource::Volume('C'));
        assert_eq!(
            parse_scan_source(r"\\.\e:"),
            ScanSource::Volume('e')
        );
        assert_eq!(
            parse_scan_source(r"C:\dump\demo.img"),
            ScanSource::Path(r"C:\dump\demo.img".to_string())
        );
        assert_eq!(parse_scan_source("PhysicalDrive3"), ScanSource::Path("PhysicalDrive3".into()));
    }

    /// Хостойные имена санитизируются перед `join`: выхода за пределы
    /// целевой папки и создания имён с запрещёнными символами быть не должно.
    #[test]
    fn unique_name_sanitizes_hostile_names() {
        let dir = std::env::temp_dir();
        for (hostile, safe) in [
            (r"..\..\x", ".._.._x"),
            (r"C:\x", "C__x"),
            ("a:b", "a_b"),
            ("CON.txt", "_CON.txt"),
            ("<no name>", "_no name_"),
            ("name. ", "name"),
            ("name...", "name"),
            ("bad|char", "bad_char"),
            ("bell\u{7}", "bell_"),
        ] {
            let mut used = HashSet::new();
            assert_eq!(
                unique_name(&dir, hostile, &mut used),
                safe,
                "имя {hostile:?} должно стать {safe:?}"
            );
        }
        // `.`, `..`, пустое имя и имя из одних пробелов → `_`.
        for name in ["", ".", "..", "   "] {
            let mut used = HashSet::new();
            assert_eq!(unique_name(&dir, name, &mut used), "_", "имя {name:?}");
        }
    }

    /// После исчерпания счётчика `unique_name` не возвращает существующий
    /// путь (раньше возвращался последний занятый кандидат).
    #[test]
    fn unique_name_never_returns_taken_path_after_counter_exhaustion() {
        let dir = std::env::temp_dir();
        let mut taken: HashSet<String> = (1..10_000u32).map(|i| format!("file ({i}).txt")).collect();
        taken.insert("file.txt".to_string());
        let mut used = taken.clone();

        let name = unique_name(&dir, "file.txt", &mut used);

        assert_ne!(name, "file.txt");
        assert!(
            !taken.contains(&name.to_lowercase()),
            "занятый путь не должен возвращаться: {name}"
        );
        assert!(!dir.join(&name).exists(), "путь не должен существовать: {name}");
    }

    /// Целевой файл открывается через `create_new`: существующий файл никогда
    /// не перезаписывается, даже если он появился после проверки имён.
    #[test]
    fn recovery_never_overwrites_existing_file() {
        let (base, img_path, mut device, mut volume, out) = recovery_fixture("no_overwrite");
        fs::create_dir_all(&out).expect("out");
        fs::write(out.join("file.txt"), b"SENTINEL").expect("сентинел");

        let node = file_node_named("file.txt");
        let mut used = HashSet::new();
        let result = RecoveryEngine::new(&mut device, &mut volume).recover_node(
            &node,
            &img_path.display().to_string(),
            "/file.txt",
            &out,
            &mut used,
        );

        assert!(result.is_success(), "{:?}", result.failure);
        assert_ne!(result.target_name, "file.txt", "имя должно отличаться");
        assert_eq!(
            fs::read(out.join("file.txt")).expect("сентинел"),
            b"SENTINEL",
            "существующий файл нельзя перезаписывать"
        );
        assert_eq!(
            fs::read(out.join(&result.target_name)).expect("восстановленный"),
            b"Hello, exFAT!"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// Регрессия: `..\..\x`, `C:\x`, `a:b`, `CON.txt`, `<no name>` создают
    /// обычные файлы строго внутри целевой папки.
    #[test]
    fn hostile_names_create_files_inside_target_dir() {
        let (base, img_path, mut device, mut volume, out) = recovery_fixture("hostile");
        let device_path = img_path.display().to_string();

        let expected = [
            (r"..\..\x", ".._.._x"),
            (r"C:\x", "C__x"),
            ("a:b", "a_b"),
            ("CON.txt", "_CON.txt"),
            ("<no name>", "_no name_"),
        ];

        let mut used = HashSet::new();
        let mut engine = RecoveryEngine::new(&mut device, &mut volume);
        for (name, safe) in expected {
            let node = file_node_named(name);
            let result = engine.recover_node(&node, &device_path, "/x", &out, &mut used);
            assert!(result.is_success(), "имя {name:?}: {:?}", result.failure);
            assert_eq!(result.target_name, safe, "имя {name:?} должно санитизироваться");
            let created = out.join(&result.target_name);
            assert!(created.is_file(), "файл {created:?} должен существовать внутри out");
            assert_eq!(fs::read(&created).expect("чтение"), b"Hello, exFAT!");
        }

        // Ровно 5 файлов, все — внутри целевой папки.
        assert_eq!(fs::read_dir(&out).expect("read_dir").count(), expected.len());
        let out_canon = out.canonicalize().expect("out канонизирован");
        for entry in fs::read_dir(&out).expect("read_dir") {
            let path = entry.expect("entry").path();
            let canon = path.canonicalize().expect("канонизация");
            assert!(canon.starts_with(&out_canon), "{canon:?} вне {out_canon:?}");
        }
        // Рядом с целевой папкой нет посторонних файлов (нет выхода на уровень выше).
        let mut siblings: Vec<String> = fs::read_dir(&base)
            .expect("base")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        siblings.sort();
        assert_eq!(siblings, vec!["out".to_string(), "src.img".to_string()]);

        let _ = fs::remove_dir_all(&base);
    }

    /// Общая обвязка: образ тестового тома + открытый том + целевая папка
    /// в отдельном каталоге (образ лежит в родителе — эвристика «тот же
    /// каталог» не срабатывает, target лежит в подкаталоге `out`).
    fn recovery_fixture(tag: &str) -> (PathBuf, PathBuf, ImageFileDevice, Volume, PathBuf) {
        let img = crate::testimg::Layout::default().build();
        let base = std::env::temp_dir().join(format!("exfat_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("base");
        let img_path = base.join("src.img");
        fs::write(&img_path, &img).expect("образ");

        let mut device = ImageFileDevice::open(&img_path).expect("устройство");
        let volume = Volume::open(&mut device).expect("том");
        let device = ImageFileDevice::open(&img_path).expect("устройство");
        let out = base.join("out");
        (base, img_path, device, volume, out)
    }

    /// Файл-узел с данными hello.txt (кластер 5, 13 байт, NoFatChain).
    fn file_node_named(name: &str) -> FileNode {
        FileNode {
            name: name.to_string(),
            attributes: 0x20,
            deleted: true,
            first_cluster: 5,
            data_length: 13,
            valid_data_length: 13,
            no_fat_chain: true,
            is_directory: false,
            parent: None,
            children: Vec::new(),
            index: 0,
            status: crate::vfs::RecoveryStatus::Unknown,
        }
    }

    /// Несуществующая цель: канонизируется ближайший существующий родитель,
    /// относительные пути приводятся к абсолютным — буква диска определяется
    /// даже до создания целевой папки.
    #[test]
    fn resolves_drive_of_missing_and_relative_targets() {
        let missing = canonicalize_target(Path::new(r"C:\definitely\missing\out_dir"));
        assert_eq!(drive_letter(&missing), Some('C'));

        let cwd = std::env::current_dir().expect("cwd");
        let rel = canonicalize_target(Path::new("some_missing_subdir_xyz"));
        assert!(rel.is_absolute(), "относительный путь должен стать абсолютным");
        assert_eq!(drive_letter(&rel), drive_letter(&cwd));
    }

    #[test]
    fn report_text_contains_failures() {
        let report = RecoveryReport {
            results: vec![
                FileResult {
                    source_path: "/a.txt".into(),
                    target_name: "a.txt".into(),
                    bytes_written: 10,
                    bytes_expected: 10,
                    damaged: false,
                    contiguous_fallback: false,
                    failure: None,
                },
                FileResult {
                    source_path: "/b.txt".into(),
                    target_name: String::new(),
                    bytes_written: 0,
                    bytes_expected: 5,
                    damaged: false,
                    contiguous_fallback: false,
                    failure: Some(RecoveryFailure::Overwritten),
                },
            ],
            target_dir: PathBuf::from("C:\\Out"),
        };
        assert_eq!(report.success_count(), 1);
        assert_eq!(report.failure_count(), 1);
        let text = report.to_text();
        assert!(text.contains("/a.txt"));
        assert!(text.contains("Clusters overwritten"));
    }

    /// Устройство-заглушка с управляемыми сбоями чтения.
    ///
    /// * `dead` — диапазоны, которые не читаются вообще (падает и блочное
    ///   чтение, и посекторное);
    /// * `block_only` — диапазоны, где падает только блочное чтение
    ///   (длина больше сектора): посекторный откат читает их успешно.
    struct FaultyDevice {
        inner: ImageFileDevice,
        dead: Vec<(u64, u64)>,
        block_only: Vec<(u64, u64)>,
        sector: u64,
    }

    impl FaultyDevice {
        fn new(inner: ImageFileDevice) -> Self {
            let sector = inner.sector_size() as u64;
            Self {
                inner,
                dead: Vec::new(),
                block_only: Vec::new(),
                sector,
            }
        }

        fn intersects(ranges: &[(u64, u64)], offset: u64, len: u64) -> bool {
            let end = offset.saturating_add(len);
            ranges.iter().any(|&(s, e)| offset < e && s < end)
        }
    }

    impl BlockDevice for FaultyDevice {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> IoResult<usize> {
            let len = buf.len() as u64;
            if Self::intersects(&self.dead, offset, len) {
                return Err(IoError::ReadFailed {
                    offset,
                    requested: buf.len(),
                    code: 0,
                });
            }
            if buf.len() as u64 > self.sector && Self::intersects(&self.block_only, offset, len) {
                return Err(IoError::ReadFailed {
                    offset,
                    requested: buf.len(),
                    code: 0,
                });
            }
            self.inner.read_at(offset, buf)
        }

        fn sector_size(&self) -> u32 {
            self.inner.sector_size()
        }

        fn total_size(&self) -> u64 {
            self.inner.total_size()
        }

        fn name(&self) -> &str {
            self.inner.name()
        }
    }

    /// Регрессия (P0-4): один сбойный сектор в кластере не должен давать
    /// ложный успех — файл помечается повреждённым, сектор — нулями.
    #[test]
    fn single_bad_sector_marks_file_damaged() {
        let (base, img_path, device, mut volume, out) = recovery_fixture("bad_sector");
        fs::create_dir_all(&out).expect("out");

        // Сбойный сектор: второй сектор кластера 11 (цепочка partial.bin 10 → 11).
        let cluster11 = volume.cluster_offset(11).expect("смещение кластера 11");
        let mut faulty = FaultyDevice::new(device);
        faulty.dead.push((cluster11 + 512, cluster11 + 1024));

        // partial.bin: цепочка 10 → 11 по FAT, 8192 байт.
        let node = FileNode {
            name: "partial.bin".to_string(),
            attributes: 0x20,
            deleted: true,
            first_cluster: 10,
            data_length: crate::testimg::CLUSTER_SIZE as u64 * 2,
            valid_data_length: crate::testimg::CLUSTER_SIZE as u64 * 2,
            no_fat_chain: false,
            is_directory: false,
            parent: None,
            children: Vec::new(),
            index: 0,
            status: crate::vfs::RecoveryStatus::PartiallyOverwritten,
        };

        let mut used = HashSet::new();
        let result = RecoveryEngine::new(&mut faulty, &mut volume).recover_node(
            &node,
            &img_path.display().to_string(),
            "/partial.bin",
            &out,
            &mut used,
        );

        assert!(result.is_success(), "{:?}", result.failure);
        assert!(
            result.damaged,
            "один сбойный сектор должен давать damaged == true (ложный успех)"
        );
        assert_eq!(result.bytes_written, crate::testimg::CLUSTER_SIZE as u64 * 2);

        let data = fs::read(out.join(&result.target_name)).expect("восстановленный файл");
        assert_eq!(data.len(), crate::testimg::CLUSTER_SIZE * 2);
        // Кластер 10 читается целиком.
        assert!(data[..4096].iter().all(|&b| b == 0xAA), "кластер 10");
        // Сбойный сектор кластера 11 заменён нулями, соседние сектора читаются.
        let bad = 4096 + 512;
        assert!(
            data[bad..bad + 512].iter().all(|&b| b == 0),
            "сбойный сектор должен быть нулями"
        );
        assert!(
            data[4096 + 1024..].iter().all(|&b| b == 0xBB),
            "остальные сектора кластера 11 читаются"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// P1-9: FAT-цепочка короче `data_length` (FAT обрезана) — файл
    /// читается как непрерывный от `first_cluster`, и это помечается
    /// в отчёте (`contiguous_fallback`).
    #[test]
    fn short_fat_chain_reads_contiguous_and_marks_report() {
        let (base, img_path, mut device, mut volume, out) = recovery_fixture("short_chain");
        fs::create_dir_all(&out).expect("out");

        // deleted.docx: кластер 6, FAT[6] = EOC — цепочка из одного
        // кластера, но data_length требует 2 кластера.
        let node = FileNode {
            name: "deleted.docx".to_string(),
            attributes: 0x20,
            deleted: true,
            first_cluster: 6,
            data_length: crate::testimg::CLUSTER_SIZE as u64 * 2,
            valid_data_length: crate::testimg::CLUSTER_SIZE as u64 * 2,
            no_fat_chain: false,
            is_directory: false,
            parent: None,
            children: Vec::new(),
            index: 0,
            status: crate::vfs::RecoveryStatus::PartiallyOverwritten,
        };

        let mut used = HashSet::new();
        let result = RecoveryEngine::new(&mut device, &mut volume).recover_node(
            &node,
            &img_path.display().to_string(),
            "/deleted.docx",
            &out,
            &mut used,
        );

        assert!(result.is_success(), "{:?}", result.failure);
        assert_eq!(
            result.bytes_written,
            crate::testimg::CLUSTER_SIZE as u64 * 2,
            "непрерывное чтение от first_cluster закрывает весь data_length"
        );
        assert!(
            result.contiguous_fallback,
            "короткая FAT-цепочка должна быть помечена в отчёте"
        );

        let data = fs::read(out.join(&result.target_name)).expect("восстановленный файл");
        assert_eq!(data.len(), crate::testimg::CLUSTER_SIZE * 2);

        let _ = fs::remove_dir_all(&base);
    }

    /// Регрессия (P0-4): после каждого успешного чтения счётчик подряд
    /// идущих ошибок сбрасывается — единичные сбои не обрывают чтение.
    #[test]
    fn successful_read_resets_failure_counter() {
        let (base, img_path, device, mut volume, out) = recovery_fixture("fail_counter");
        fs::create_dir_all(&out).expect("out");

        // Кластеры 10, 11, 13 нечитаемы вовсе; кластер 12 читается только
        // посекторно (блоковое чтение падает); кластер 14 читается нормально.
        let offset_of = |n: u32| volume.cluster_offset(n).expect("смещение кластера");
        let dead: Vec<(u64, u64)> = [10u32, 11, 13]
            .map(|n| {
                let start = offset_of(n);
                (start, start + crate::testimg::CLUSTER_SIZE as u64)
            })
            .to_vec();
        let flaky_start = offset_of(12);

        let mut faulty = FaultyDevice::new(device);
        faulty.dead = dead;
        faulty
            .block_only
            .push((flaky_start, flaky_start + crate::testimg::CLUSTER_SIZE as u64));

        // Файл из 5 кластеров 10..15 (NoFatChain).
        let node = FileNode {
            name: "big.bin".to_string(),
            attributes: 0x20,
            deleted: true,
            first_cluster: 10,
            data_length: crate::testimg::CLUSTER_SIZE as u64 * 5,
            valid_data_length: crate::testimg::CLUSTER_SIZE as u64 * 5,
            no_fat_chain: true,
            is_directory: false,
            parent: None,
            children: Vec::new(),
            index: 0,
            status: crate::vfs::RecoveryStatus::PartiallyOverwritten,
        };

        let mut used = HashSet::new();
        let result = RecoveryEngine::new(&mut faulty, &mut volume).recover_node(
            &node,
            &img_path.display().to_string(),
            "/big.bin",
            &out,
            &mut used,
        );

        // Без сброса счётчика чтение прервалось бы ошибкой на кластере 13
        // (ошибки 10, 11 + успех 12 не обнуляли бы счётчик).
        assert!(
            result.is_success(),
            "счётчик ошибок не должен обрывать чтение: {:?}",
            result.failure
        );
        assert_eq!(
            result.bytes_written,
            crate::testimg::CLUSTER_SIZE as u64 * 5,
            "все 5 кластеров должны быть записаны"
        );
        assert!(result.damaged, "нечитаемые кластеры дают damaged");

        let data = fs::read(out.join(&result.target_name)).expect("восстановленный файл");
        let cs = crate::testimg::CLUSTER_SIZE;
        // Нечитаемые кластеры — нули.
        assert!(data[..cs * 2].iter().all(|&b| b == 0), "кластеры 10 и 11 — нули");
        assert!(
            data[cs * 3..cs * 4].iter().all(|&b| b == 0),
            "кластер 13 — нули"
        );
        // Кластер 12 прочитан посекторно (реальное содержимое).
        assert!(
            data[cs * 2..].starts_with(b"orphaned chain data"),
            "кластер 12 содержит реальные данные"
        );
        // Кластер 14 прочитан целиком (сигнатура PNG в начале кластера).
        let png = crate::testimg::fake_png();
        assert!(
            data[cs * 4..].starts_with(&png),
            "кластер 14 содержит данные PNG"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
