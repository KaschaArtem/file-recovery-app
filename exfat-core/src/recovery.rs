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

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::device::BlockDevice;
use crate::dir_entry::FileNode;
use crate::error::{IoError, IoResult};
use crate::vfs::VirtualFileSystem;
use crate::volume::Volume;

/// Максимальное число кластеров в цепочке одного файла (защита от циклов).
const MAX_CHAIN: usize = 1_000_000;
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
    /// Имя файла в целевой директории.
    pub target_name: String,
    pub bytes_written: u64,
    pub bytes_expected: u64,
    /// Файл был частично повреждён, но данные записаны.
    pub damaged: bool,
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
                    "      → {} ({} bytes{})\n",
                    r.target_name,
                    r.bytes_written,
                    if r.damaged { ", partially damaged" } else { "" }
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

/// Защита: путь назначения не должен находиться на сканируемом томе.
///
/// `source_path` — путь устройства/образа (`\\.\C:`, `\\.\PhysicalDrive0`
/// или файл образа). Для томов сверяется буква диска; для образов — каталог.
pub fn target_on_source_volume(target: &Path, source_path: &str) -> bool {
    // Физические диски: сверять буквы бессмысленно — считаем безопасным.
    if source_path.starts_with("\\\\.\\PhysicalDrive") {
        return false;
    }

    // Логический том `\\.\X:` → сравниваем букву диска.
    if let Some(rest) = source_path.strip_prefix("\\\\.\\") {
        if rest.len() == 2 && rest.ends_with(':') {
            if let Some(src_letter) = rest.chars().next() {
                // Канонизируем, чтобы цель вроде `\\?\C:\Out` тоже сработала;
                // если канонизация не удалась — сравниваем как есть.
                let target_canon = target.canonicalize().unwrap_or_else(|_| target.to_path_buf());
                if let Some(tgt_letter) = drive_letter(&target_canon) {
                    return tgt_letter.eq_ignore_ascii_case(&src_letter);
                }
            }
        }
    }

    // Образ диска: цель не должна лежать в том же каталоге, что и образ
    // (консервативная эвристика для тестов/отладки).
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
    pub fn clusters_for(&mut self, node: &FileNode) -> IoResult<Vec<u32>> {
        node.cluster_chain(
            self.device,
            &mut self.volume.fat,
            self.volume.cluster_size,
            MAX_CHAIN,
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
                failure: Some(RecoveryFailure::TargetWrite(e.to_string())),
            };
        }

        // Цепочка кластеров: последовательно (NoFatChain) или по FAT.
        let clusters = match self.clusters_for(node) {
            Ok(c) if !c.is_empty() => c,
            Ok(_) => {
                return FileResult {
                    source_path: source_path_str,
                    target_name: String::new(),
                    bytes_written: 0,
                    bytes_expected: node.data_length,
                    damaged: false,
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
                    failure: Some(RecoveryFailure::BrokenChain(e.to_string())),
                }
            }
        };

        // Уникальное имя в целевом каталоге.
        let target_name = unique_name(target_dir, &node.name, used_names);
        let target_file = target_dir.join(&target_name);

        let expected = node.data_length;
        let (written, damaged, failure) =
            self.copy_clusters(&clusters, expected, &target_file);

        // Пустой результат при полном отказе — удаляем файл-заглушку.
        if written == 0 && failure.is_some() {
            let _ = fs::remove_file(&target_file);
            return FileResult {
                source_path: source_path_str,
                target_name,
                bytes_written: 0,
                bytes_expected: expected,
                damaged,
                failure,
            };
        }

        FileResult {
            source_path: source_path_str,
            target_name,
            bytes_written: written,
            bytes_expected: expected,
            damaged,
            failure,
        }
    }

    /// Последовательное копирование кластеров в файл с посекторным откатом.
    ///
    /// При ошибке чтения блока сектора читаются поштучно; сбойные сектора
    /// записываются нулями, файл помечается повреждённым, чтение продолжается.
    ///
    /// Возвращает `(байт_записано, повреждён, причина_отказа)`.
    fn copy_clusters(
        &mut self,
        clusters: &[u32],
        expected: u64,
        target: &Path,
    ) -> (u64, bool, Option<RecoveryFailure>) {
        let cluster_size = self.volume.cluster_size as usize;
        let sector_size = self.volume.sector_size.max(512) as usize;

        let file = match fs::File::create(target) {
            Ok(f) => f,
            Err(e) => {
                return (0, false, Some(RecoveryFailure::TargetWrite(e.to_string())));
            }
        };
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
                Ok(true) => {} // полностью прочитано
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

            if let Err(e) = writer.write_all(&buf) {
                let _ = writer.flush();
                return (
                    written,
                    damaged,
                    Some(RecoveryFailure::TargetWrite(e.to_string())),
                );
            }
            written += chunk_len as u64;
        }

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
    /// Возвращает `Ok(true)` — всё прочитано, `Ok(false)` — часть секторов
    /// заменена нулями, `Err` — блок не читается вовсе.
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

    fn read_sector_by_sector(
        &mut self,
        offset: u64,
        buf: &mut [u8],
        sector_size: usize,
    ) -> IoResult<bool> {
        let mut any_ok = false;
        let mut all_failed = true;
        let mut pos = 0usize;
        while pos < buf.len() {
            let len = sector_size.min(buf.len() - pos);
            let mut sector = vec![0u8; len];
            match self.device.read_at(offset + pos as u64, &mut sector) {
                Ok(n) if n >= len => {
                    buf[pos..pos + len].copy_from_slice(&sector);
                    all_failed = false;
                    any_ok = true;
                }
                Ok(n) => {
                    // частично — остальное нулями
                    buf[pos..pos + n].copy_from_slice(&sector[..n]);
                    for b in buf[pos + n..pos + len].iter_mut() {
                        *b = 0;
                    }
                    all_failed = false;
                    any_ok = true;
                }
                Err(_) => {
                    for b in buf[pos..pos + len].iter_mut() {
                        *b = 0;
                    }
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
        Ok(any_ok)
    }
}

/// Уникальное имя файла в целевой директории (без перезаписи).
fn unique_name(dir: &Path, name: &str, used: &mut HashSet<String>) -> String {
    let mut candidate = name.to_string();
    if used.contains(&candidate.to_lowercase()) || dir.join(&candidate).exists() {
        let (stem, ext) = split_name(name);
        for i in 1..10_000 {
            candidate = format!("{stem} ({i}){ext}");
            if !used.contains(&candidate.to_lowercase()) && !dir.join(&candidate).exists() {
                break;
            }
        }
    }
    used.insert(candidate.to_lowercase());
    candidate
}

fn split_name(name: &str) -> (String, String) {
    match name.rfind('.') {
        Some(pos) if pos > 0 => (name[..pos].to_string(), name[pos..].to_string()),
        _ => (name.to_string(), String::new()),
    }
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
    let mut used_names = HashSet::new();
    let mut engine = RecoveryEngine::new(device, volume);
    let total = indices.len();
    let mut done = 0usize;

    for &index in indices {
        let node = match fs.nodes.get(index) {
            Some(n) => n.clone(),
            None => continue,
        };
        if node.is_directory {
            continue; // каталоги создаются при восстановлении содержимого
        }
        let source_path = fs.path_of(index);
        let result =
            engine.recover_node(&node, device_path, &source_path, target_dir, &mut used_names);
        report.results.push(result);
        done += 1;
        progress(done, total);
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    failure: None,
                },
                FileResult {
                    source_path: "/b.txt".into(),
                    target_name: String::new(),
                    bytes_written: 0,
                    bytes_expected: 5,
                    damaged: false,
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
}
