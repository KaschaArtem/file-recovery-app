//! Разбор 32-байтных записей каталогов exFAT в структуры [`FileNode`].
//!
//! Записи каталога представляют собой связки:
//! `File Entry (0x85/0x05)` → `Stream Extension (0xC0/0x40)` →
//! `File Name Entry (0xC1/0x41, может быть несколько)`.
//!
//! Старший бит (`0x80`) типа записи сброшен — запись удалена.

use crate::device::BlockDevice;
use crate::error::IoResult;
use crate::fat::FatTable;
use crate::util::le_u16;

/// Размер одной записи каталога.
pub const ENTRY_SIZE: usize = 32;

/// Санитизировать имя файла перед созданием файла на целевом носителе.
///
/// Windows запрещает в именах файлов символы `\ / : * ? " < > |` и
/// управляющие символы — такие байты могут прийти из повреждённой записи
/// каталога и разрешить выход за пределы целевой папки (`..\..\x`),
/// ссылку на другой диск (`C:\x`) или имя-устройство (`CON.txt`).
///
/// Правила:
/// * запрещённые и управляющие символы заменяются на `_`;
/// * убираются хвостовые точки и пробелы (Windows отрезает их при
///   создании файла, иначе созданное имя не совпало бы с запрошенным);
/// * пустое имя, `.`, `..` и имена из одних точек/пробелов → `_`;
/// * зарезервированные имена (`CON`, `PRN`, `AUX`, `NUL`, `COM1`…`COM9`,
///   `LPT1`…`LPT9`), включая вид с расширением (`CON.txt`), получают
///   префикс `_`;
/// * заглушка `<no name>` (пустое имя из записи каталога) превращается
///   в `_no name_` и не попадает в имя файла как есть.
pub fn sanitize_file_name(name: &str) -> String {
    /// Символы, запрещённые в именах файлов Windows.
    const ILLEGAL: [char; 9] = ['\\', '/', ':', '*', '?', '"', '<', '>', '|'];

    let mut out: String = name
        .chars()
        .map(|c| if c.is_control() || ILLEGAL.contains(&c) { '_' } else { c })
        .collect();

    // Хвостовые точки и пробелы Windows молча отрезает — убираем сами,
    // чтобы созданное имя совпадало с запрошенным.
    while out.ends_with(['.', ' ']) {
        out.pop();
    }
    if out.is_empty() {
        return "_".to_string();
    }

    // Зарезервированные имена: проверяется часть до первой точки
    // (`CON.txt`, `con.tar.gz` — тоже зарезервированы).
    let base = out.split('.').next().unwrap_or("");
    if is_reserved_name(base) {
        out.insert(0, '_');
    }
    out
}

/// Имя Windows зарезервировано системой (консоль/устройства).
fn is_reserved_name(base: &str) -> bool {
    let upper = base.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    // COM1..COM9, LPT1..LPT9 (COM0/LPT0 зарезервированы не являются).
    upper.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.as_bytes()[3].is_ascii_digit()
        && upper.as_bytes()[3] != b'0'
}

/// Флаги атрибутов exFAT.
pub mod attrs {
    pub const READ_ONLY: u16 = 0x0001;
    pub const HIDDEN: u16 = 0x0002;
    pub const SYSTEM: u16 = 0x0004;
    pub const DIRECTORY: u16 = 0x0010;
    pub const ARCHIVE: u16 = 0x0020;
}

/// Типы записей каталога.
///
/// Важно: в `parse_entries` тип маскируется через `etype & 0x7F`, поэтому
/// здесь указаны значения после маски (старший бит = флаг «запись удалена»):
/// `0x85 → 0x05`, `0xC0 → 0x40`, `0xC1 → 0x41`.
mod entry_type {
    pub const FILE: u8 = 0x05;
    pub const STREAM: u8 = 0x40;
    pub const NAME: u8 = 0x41;
    /// Конец списка записей каталога.
    pub const EOD: u8 = 0x00;
}

/// Узел виртуального дерева файлов.
#[derive(Debug, Clone)]
pub struct FileNode {
    pub name: String,
    pub attributes: u16,
    /// Запись была удалена (старший бит типа сброшен).
    pub deleted: bool,
    pub first_cluster: u32,
    pub data_length: u64,
    /// Данные записаны последовательно (NoFatChain) — цепочка вычисляется.
    pub no_fat_chain: bool,
    pub is_directory: bool,
    /// Каталог, в котором лежит запись (None — корень).
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    /// Индекс в [`crate::vfs::VirtualFileSystem::nodes`].
    pub index: usize,
    /// Оценка восстанавливаемости (заполняется при построении дерева).
    pub status: crate::vfs::RecoveryStatus,
}

impl FileNode {
    /// Цепочка кластеров файла: по FAT либо последовательно от `first_cluster`.
    ///
    /// Возвращает `(кластеры, полная_длина_цепочки_считалась)`.
    pub fn cluster_chain(
        &self,
        device: &mut dyn BlockDevice,
        fat: &mut FatTable,
        cluster_size: u64,
        max_clusters: usize,
    ) -> IoResult<Vec<u32>> {
        if self.first_cluster < 2 || self.data_length == 0 {
            return Ok(Vec::new());
        }
        let needed = self.data_length.div_ceil(cluster_size.max(1)) as usize;
        let limit = needed.min(max_clusters);

        if self.no_fat_chain {
            // Данные лежат последовательно: считаем кластеры подряд.
            return Ok((0..limit as u32)
                .map(|i| self.first_cluster + i)
                .collect());
        }
        // Чтение по цепочке FAT (фрагментированные/активные файлы).
        fat.chain(device, self.first_cluster, limit.max(1))
    }
}

/// Результат сборки одной связки записей.
#[derive(Debug, Clone)]
struct PendingFile {
    name: String,
    attributes: u16,
    deleted: bool,
    first_cluster: u32,
    data_length: u64,
    no_fat_chain: bool,
}

/// Состояние конечного автомата сборки связки записей.
enum State {
    Idle,
    /// Встречена File Entry, ждём Stream Extension.
    GotFile(PendingFile),
    /// Stream Extension получен, собираем имя из File Name Entries.
    GotStream(PendingFile),
}

impl State {
    fn take(&mut self) -> PendingFile {
        match std::mem::replace(self, State::Idle) {
            State::GotFile(f) | State::GotStream(f) => f,
            State::Idle => PendingFile {
                name: String::new(),
                attributes: 0,
                deleted: false,
                first_cluster: 0,
                data_length: 0,
                no_fat_chain: false,
            },
        }
    }
}

/// Разобрать сырые записи каталога в список [`FileNode`] (без иерархии).
///
/// Каждый узел получает `parent = None` — родительские связи выставляет
/// вызывающий код (см. [`crate::vfs::VirtualFileSystem`]).
pub fn parse_entries(raw: &[u8]) -> Vec<FileNode> {
    let mut out = Vec::new();
    let mut state = State::Idle;

    for entry in raw.as_chunks::<ENTRY_SIZE>().0 {
        let etype = entry[0];
        let deleted = etype & 0x80 == 0;
        let base = etype & 0x7F;

        match base {
            entry_type::EOD => {
                // Конец каталога — завершаем незаконченную связку.
                if let State::GotStream(_) | State::GotFile(_) = &state {
                    let file = state.take();
                    out.push(file.into_node());
                }
                break;
            }
            entry_type::FILE => {
                // Новая связка: если предыдущая не закрыта — закрываем.
                if let State::GotStream(_) = &state {
                    let file = state.take();
                    out.push(file.into_node());
                }
                let attributes = le_u16(entry, 4).unwrap_or(0);
                state = State::GotFile(PendingFile {
                    name: String::new(),
                    attributes,
                    deleted,
                    first_cluster: 0,
                    data_length: 0,
                    no_fat_chain: false,
                });
            }
            entry_type::STREAM => {
                if let State::GotFile(_) = &state {
                    let mut file = state.take();
                    let flags = entry[1];
                    file.no_fat_chain = flags & 0x02 != 0;
                    // Раскладка Stream Extension (0xC0) по спецификации exFAT:
                    // NameLength @3, ValidDataLength @8, FirstCluster (u32) @20,
                    // DataLength (u64) @24. Раньше кластер читался с 16
                    // (там Reserved3, обычно ноль), а длина — с 20 (там
                    // FirstCluster + младшая половина DataLength): у реальных
                    // записей, написанных Windows, получался мусорный размер
                    // вроде «146.9 TiB» и нулевой первый кластер — файл было
                    // невозможно восстановить.
                    file.first_cluster = le_u32_at(entry, 20);
                    file.data_length = le_u64_at(entry, 24);
                    // Флаги атрибутов живут в File Entry; если файл удалён,
                    // флаг удаления наследуется от File Entry.
                    state = State::GotStream(file);
                }
                // Stream без File Entry — мусор, пропускаем.
            }
            entry_type::NAME => {
                if let State::GotStream(file) = &mut state {
                    // Имя: UTF-16LE, до 15 символов в записи, начиная с байта 2.
                    for pair in entry[2..ENTRY_SIZE].as_chunks::<2>().0 {
                        let unit = u16::from_le_bytes([pair[0], pair[1]]);
                        if unit == 0 {
                            break;
                        }
                        if let Some(ch) = char::from_u32(unit as u32) {
                            file.name.push(ch);
                        }
                    }
                }
            }
            // Служебные записи (метка тома, bitmap, up-case) — не файлы.
            _ => {}
        }
    }

    // Незавершённая связка в конце буфера.
    if let State::GotStream(_) = &state {
        let file = state.take();
        out.push(file.into_node());
    }

    out
}

impl PendingFile {
    fn into_node(self) -> FileNode {
        let is_directory = self.attributes & attrs::DIRECTORY != 0;
        let mut name = self.name;
        if name.is_empty() {
            name = "<no name>".to_string();
        }
        FileNode {
            name,
            attributes: self.attributes,
            deleted: self.deleted,
            first_cluster: self.first_cluster,
            data_length: self.data_length,
            no_fat_chain: self.no_fat_chain,
            is_directory,
            parent: None,
            children: Vec::new(),
            index: 0,
            status: crate::vfs::RecoveryStatus::Unknown,
        }
    }
}

fn le_u32_at(entry: &[u8], offset: usize) -> u32 {
    match entry.get(offset..offset + 4) {
        Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        None => 0,
    }
}

fn le_u64_at(entry: &[u8], offset: usize) -> u64 {
    match entry.get(offset..offset + 8) {
        Some(b) => u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        None => 0,
    }
}

/// Чтение записей каталога по готовым смещениям кластеров (см. VFS).
pub fn read_directory_at(
    device: &mut dyn BlockDevice,
    cluster_offsets: &[u64],
    cluster_size: u64,
) -> IoResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; cluster_size as usize];
    for &offset in cluster_offsets {
        buf.fill(0);
        let read = device.read_at(offset, &mut buf)?;
        if read == 0 {
            break;
        }
        out.extend_from_slice(&buf[..read]);
        // Ранний выход на записи 0x00 (конец каталога).
        if out.as_chunks::<ENTRY_SIZE>().0.iter().any(|e| e[0] == 0x00) {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16le(v: u16) -> [u8; 2] {
        v.to_le_bytes()
    }

    /// Связка записей: File + Stream + Name.
    fn file_set(name: &str, deleted: bool, cluster: u32, len: u64, no_fat: bool) -> Vec<u8> {
        let mut file = [0u8; 32];
        file[0] = if deleted { 0x05 } else { 0x85 };
        // SecondaryCount считает только вторичные записи (Stream + Name),
        // первичная File в счёт не входит — по спецификации exFAT.
        file[1] = 2;
        file[4..6].copy_from_slice(&u16le(attrs::ARCHIVE));

        let mut stream = [0u8; 32];
        stream[0] = if deleted { 0x40 } else { 0xC0 };
        stream[1] = 0x01 | if no_fat { 0x02 } else { 0 };
        stream[3] = name.len() as u8;
        // Смещения по спецификации: FirstCluster @20 (u32), DataLength @24 (u64).
        stream[20..24].copy_from_slice(&cluster.to_le_bytes());
        stream[24..32].copy_from_slice(&len.to_le_bytes());

        let mut name_entry = [0u8; 32];
        name_entry[0] = if deleted { 0x41 } else { 0xC1 };
        for (i, unit) in name.encode_utf16().enumerate() {
            name_entry[2 + i * 2..4 + i * 2].copy_from_slice(&u16le(unit));
        }

        let mut out = Vec::new();
        out.extend_from_slice(&file);
        out.extend_from_slice(&stream);
        out.extend_from_slice(&name_entry);
        out
    }

    #[test]
    fn builds_active_file_node() {
        let raw = file_set("hello.txt", false, 5, 13, true);
        let nodes = parse_entries(&raw);
        assert_eq!(nodes.len(), 1);
        let node = &nodes[0];
        assert_eq!(node.name, "hello.txt");
        assert!(!node.deleted);
        assert_eq!(node.first_cluster, 5);
        assert_eq!(node.data_length, 13);
        assert!(node.no_fat_chain);
        assert!(!node.is_directory);
    }

    #[test]
    fn builds_deleted_file_node() {
        let raw = file_set("deleted.docx", true, 6, 4096, true);
        let nodes = parse_entries(&raw);
        assert_eq!(nodes.len(), 1);
        assert!(nodes[0].deleted, "файл должен быть помечен удалённым");
        assert_eq!(nodes[0].name, "deleted.docx");
    }

    #[test]
    fn stream_fields_follow_spec_offsets() {
        // Раскладка Stream Extension (0xC0) по спецификации exFAT:
        // FirstCluster (u32) @20, DataLength (u64) @24. Регрессия: при
        // старых смещениях 16/20 запись, сделанная Windows, давала
        // мусорный размер («146.9 TiB») и нулевой первый кластер,
        // из-за чего целый файл нельзя было восстановить.
        let raw = file_set("photo.jpg", false, 42, 37_600, false);
        let stream = &raw[32..64];
        assert_eq!(u32::from_le_bytes(stream[20..24].try_into().unwrap()), 42);
        assert_eq!(u64::from_le_bytes(stream[24..32].try_into().unwrap()), 37_600);

        let nodes = parse_entries(&raw);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].first_cluster, 42);
        assert_eq!(nodes[0].data_length, 37_600);
    }

    #[test]
    fn assembles_long_name_from_multiple_entries() {
        // Имя длиннее 15 символов требует двух File Name Entries.
        let name = "очень длинное имя файла больше пятнадцати символов";
        let mut raw = file_set("x", false, 5, 10, true);
        raw.truncate(64); // оставляем File + Stream
        let units: Vec<u16> = name.encode_utf16().collect();
        for chunk in units.chunks(15) {
            let mut entry = [0u8; 32];
            entry[0] = 0xC1;
            for (i, u) in chunk.iter().enumerate() {
                entry[2 + i * 2..4 + i * 2].copy_from_slice(&u16le(*u));
            }
            raw.extend_from_slice(&entry);
        }
        let nodes = parse_entries(&raw);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, name);
    }

    #[test]
    fn stops_at_end_of_directory_marker() {
        let mut raw = file_set("a.txt", false, 5, 1, true);
        raw.extend_from_slice(&[0u8; 32]); // EOD
        // Запись после EOD игнорируется.
        raw.extend_from_slice(&file_set("ghost.txt", false, 6, 1, true));
        let nodes = parse_entries(&raw);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "a.txt");
    }

    #[test]
    fn ignores_unrelated_entries() {
        let mut raw = vec![0u8; 32];
        raw[0] = 0x83; // Volume Label
        raw.extend_from_slice(&file_set("ok.txt", false, 5, 1, true));
        let nodes = parse_entries(&raw);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "ok.txt");
    }

    #[test]
    fn handles_garbage_without_panicking() {
        // Случайный мусор вместо записей — не должно паниковать.
        let garbage: Vec<u8> = (0..320u16).map(|i| (i as u8).wrapping_mul(37)).collect();
        let _nodes = parse_entries(&garbage);
        // Пустой буфер.
        assert!(parse_entries(&[]).is_empty());
        // Оборванная связка (File без Stream).
        let mut partial = vec![0u8; 32];
        partial[0] = 0x85;
        assert!(parse_entries(&partial).is_empty());
    }

    #[test]
    fn sanitizes_illegal_characters() {
        // Запрещённые символы → `_`.
        assert_eq!(sanitize_file_name(r"..\..\x"), ".._.._x");
        assert_eq!(sanitize_file_name(r"C:\x"), "C__x");
        assert_eq!(sanitize_file_name("a:b"), "a_b");
        assert_eq!(sanitize_file_name("a/b*c?d\"e|f<g>h"), "a_b_c_d_e_f_g_h");
        // Управляющие символы → `_`.
        assert_eq!(sanitize_file_name("bell\u{7}tab\u{9}"), "bell_tab_");
        // Валидные имена не меняются.
        assert_eq!(sanitize_file_name("report.txt"), "report.txt");
        assert_eq!(sanitize_file_name(".hidden"), ".hidden");
        assert_eq!(sanitize_file_name("имя файла.png"), "имя файла.png");
    }

    #[test]
    fn sanitizes_dots_spaces_and_empty_names() {
        // `.`, `..`, пустое и имя из пробелов → `_`.
        assert_eq!(sanitize_file_name("."), "_");
        assert_eq!(sanitize_file_name(".."), "_");
        assert_eq!(sanitize_file_name(""), "_");
        assert_eq!(sanitize_file_name("   "), "_");
        assert_eq!(sanitize_file_name("..."), "_");
        // Хвостовые точки и пробелы убираются.
        assert_eq!(sanitize_file_name("name."), "name");
        assert_eq!(sanitize_file_name("name. "), "name");
        assert_eq!(sanitize_file_name("name  "), "name");
        // Точки в середине и ведущие — остаются.
        assert_eq!(sanitize_file_name("v1.2.3"), "v1.2.3");
        assert_eq!(sanitize_file_name("..hidden"), "..hidden");
    }

    #[test]
    fn sanitizes_reserved_windows_names() {
        // Зарезервированные имена, с расширением и без, в любом регистре.
        assert_eq!(sanitize_file_name("CON"), "_CON");
        assert_eq!(sanitize_file_name("con.txt"), "_con.txt");
        assert_eq!(sanitize_file_name("NUL.txt"), "_NUL.txt");
        assert_eq!(sanitize_file_name("com1"), "_com1");
        assert_eq!(sanitize_file_name("LPT9.bin"), "_LPT9.bin");
        assert_eq!(sanitize_file_name("Aux.tar.gz"), "_Aux.tar.gz");
        // Не зарезервированные — не трогаем.
        assert_eq!(sanitize_file_name("COM0"), "COM0");
        assert_eq!(sanitize_file_name("COM10"), "COM10");
        assert_eq!(sanitize_file_name("console.txt"), "console.txt");
        assert_eq!(sanitize_file_name("NULed"), "NULed");
    }

    #[test]
    fn sanitizes_no_name_placeholder() {
        // Заглушка пустого имени не должна попадать в имя файла как есть.
        assert_eq!(sanitize_file_name("<no name>"), "_no name_");
        assert_ne!(sanitize_file_name("<no name>"), "<no name>");
    }
}
