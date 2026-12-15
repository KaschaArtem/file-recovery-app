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
    /// Достоверная длина данных (Stream Extension, смещение 8) — байты за
    /// ней на диске неопределены и при восстановлении пишутся нулями
    /// (P1-12). Всегда ≤ [`Self::data_length`].
    pub valid_data_length: u64,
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
    /// `cluster_count` — число кластеров тома: допустимый диапазон
    /// `2..=cluster_count + 1`; кластеры вне его не включаются в цепочку
    /// и не читаются с диска (P1-8).
    ///
    /// Возвращает `(кластеры, полная_длина_цепочки_считалась)`.
    pub fn cluster_chain(
        &self,
        device: &mut dyn BlockDevice,
        fat: &mut FatTable,
        cluster_size: u64,
        max_clusters: usize,
        cluster_count: u32,
    ) -> IoResult<Vec<u32>> {
        if self.first_cluster < 2 || self.data_length == 0 {
            return Ok(Vec::new());
        }
        // P1-8: последний кластер кластерной кучи (2..=cluster_count + 1).
        let last_valid = cluster_count.saturating_add(1);
        if self.first_cluster > last_valid {
            return Ok(Vec::new()); // первый кластер за границей кучи
        }
        let needed = self.data_length.div_ceil(cluster_size.max(1)) as usize;
        // P1-8: сколько кластеров ни требовало DataLength, цепочка не
        // выходит за границы кучи — без переполнения u32.
        let by_heap = (u64::from(last_valid - self.first_cluster) + 1) as usize;
        let limit = needed.min(max_clusters).min(by_heap);

        if self.no_fat_chain {
            // Данные лежат последовательно: first_cluster + i ≤ last_valid.
            return Ok((0..limit as u32)
                .map(|i| self.first_cluster + i)
                .collect());
        }
        // Чтение по цепочке FAT (фрагментированные/активные файлы).
        // Первое звено за границей кучи цепочку обрывает (P1-8).
        let chain = fat.chain(device, self.first_cluster, limit.max(1))?;
        Ok(chain
            .into_iter()
            .take_while(|&c| c <= last_valid)
            .collect())
    }
}

/// Результат сборки одной связки записей.
#[derive(Debug, Clone)]
struct PendingFile {
    /// Имя: UTF-16 единицы, собранные из всех File Name Entries.
    /// Декодируются целиком в [`PendingFile::into_node`] — иначе
    /// суррогатные пары символов вне BMP теряются (P1-14).
    name_units: Vec<u16>,
    /// NameLength из Stream Extension @3: число UTF-16 единиц имени.
    name_length: usize,
    attributes: u16,
    deleted: bool,
    first_cluster: u32,
    data_length: u64,
    valid_data_length: u64,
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
                name_units: Vec::new(),
                name_length: 0,
                attributes: 0,
                deleted: false,
                first_cluster: 0,
                data_length: 0,
                valid_data_length: 0,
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
                    name_units: Vec::new(),
                    name_length: 0,
                    attributes,
                    deleted,
                    first_cluster: 0,
                    data_length: 0,
                    valid_data_length: 0,
                    no_fat_chain: false,
                });
            }
            entry_type::STREAM => {
                // P1-14: старший бит Stream Extension должен совпадать с
                // File Entry — иначе набор смешан (записи удалённого и
                // активного файлов) и данных из него не берём.
                if matches!(&state, State::GotFile(f) if f.deleted != deleted) {
                    state = State::Idle;
                    continue;
                }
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
                    // NameLength @3: сколько UTF-16 единиц имени ожидается
                    // (P1-14) — записи имени обрезаются по этой границе.
                    file.name_length = entry[3] as usize;
                    // ValidDataLength @8 (P1-12): граница достоверных данных.
                    // За пределами DataLength поле не имеет смысла —
                    // обрезаем, чтобы не читать мусор из соседних полей.
                    file.valid_data_length = le_u64_at(entry, 8).min(file.data_length);
                    // Флаги атрибутов живут в File Entry; если файл удалён,
                    // флаг удаления наследуется от File Entry.
                    state = State::GotStream(file);
                }
                // Stream без File Entry — мусор, пропускаем.
            }
            entry_type::NAME => {
                if let State::GotStream(file) = &mut state {
                    // P1-14: запись имени с чужим старшим битом к набору не
                    // относится — не смешиваем удалённые и активные записи.
                    if file.deleted != deleted {
                        continue;
                    }
                    // Имя: UTF-16LE, до 15 единиц в записи, начиная с байта 2;
                    // суммарно — не больше NameLength единиц (Stream @3).
                    let room = file.name_length.saturating_sub(file.name_units.len());
                    for pair in entry[2..ENTRY_SIZE].as_chunks::<2>().0.iter().take(room) {
                        let unit = u16::from_le_bytes([pair[0], pair[1]]);
                        if unit == 0 {
                            break;
                        }
                        file.name_units.push(unit);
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

/// Проверить наборы записей каталога: EntrySetChecksum и SecondaryCount.
///
/// Несовпадение не отбрасывает файл — возвращается предупреждение,
/// которое вызывающий код пишет в `warnings` (P1-16): повреждённая
/// контрольная сумма отменяет только доверие к набору, а не само
/// восстановление данных.
///
/// Контрольная сумма считается по байтам набора, пропуская поле Checksum
/// (байты 2..4 File Entry). Перед расчётом старший бит типа каждой
/// записи выставляется: в активном наборе он и так установлен, а Windows
/// при удалении файла сбрасывает бит, не пересчитывая сумму — проверено
/// на дампе тома с файлами, удалёнными Windows (4 из 4 наборов сходятся
/// только с возвращённым битом 0x80).
pub fn verify_entry_sets(raw: &[u8]) -> Vec<String> {
    let chunks = raw.as_chunks::<ENTRY_SIZE>().0;
    let mut out = Vec::new();

    for (i, entry) in chunks.iter().enumerate() {
        if entry[0] & 0x7F != entry_type::FILE {
            continue;
        }
        let sec = entry[1] as usize;
        let end = i + 1 + sec;
        let offset = i * ENTRY_SIZE;

        // SecondaryCount рисует набор из File + Stream + имён: если записей
        // не хватает (набор обрезан) — это уже несовпадение.
        if sec < 1 || end > chunks.len() {
            out.push(format!(
                "набор записей (смещение {offset}): SecondaryCount={sec}, \
                 записей в каталоге после File Entry — {}",
                chunks.len().saturating_sub(i + 1)
            ));
            continue;
        }
        // Типы вторичных записей: первая — Stream Extension, остальные —
        // File Name. Иначе набор поглощает чужие записи.
        let types_ok = chunks[i + 1][0] & 0x7F == entry_type::STREAM
            && chunks[i + 2..end]
                .iter()
                .all(|e| e[0] & 0x7F == entry_type::NAME);
        if !types_ok {
            out.push(format!(
                "набор записей (смещение {offset}): SecondaryCount={sec} \
                 не совпадает с типами вторичных записей"
            ));
            continue;
        }

        let set = &raw[offset..end * ENTRY_SIZE];
        let stored = u16::from_le_bytes([entry[2], entry[3]]);
        let computed = verify_checksum(set);
        if stored != computed {
            out.push(format!(
                "набор записей (смещение {offset}): EntrySetChecksum не сходится \
                 (на диске {stored}, расчёт {computed})"
            ));
        }
    }
    out
}

/// Контрольная сумма набора записей для проверки (спецификация exFAT).
///
/// Поле Checksum (байты 2..4 File Entry) в расчёт не входит. Старший бит
/// типа каждой записи (байты 0, 32, 64, …) перед расчётом выставляется —
/// см. doc у [`verify_entry_sets`].
fn verify_checksum(set: &[u8]) -> u16 {
    let mut sum: u16 = 0;
    for (i, byte) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        let byte = if i % ENTRY_SIZE == 0 {
            *byte | 0x80
        } else {
            *byte
        };
        sum = sum.rotate_right(1);
        sum = sum.wrapping_add(byte as u16);
    }
    sum
}

impl PendingFile {
    fn into_node(self) -> FileNode {
        let is_directory = self.attributes & attrs::DIRECTORY != 0;
        // P1-14: все UTF-16 единицы декодируются целиком — суррогатные
        // пары символов вне BMP сохраняются.
        let mut name = String::from_utf16_lossy(&self.name_units);
        if name.is_empty() {
            name = "<no name>".to_string();
        }
        FileNode {
            name,
            attributes: self.attributes,
            deleted: self.deleted,
            first_cluster: self.first_cluster,
            data_length: self.data_length,
            valid_data_length: self.valid_data_length,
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

    /// Связка записей: File + Stream + Name (+ доп. записи имени по 15 единиц).
    fn file_set(name: &str, deleted: bool, cluster: u32, len: u64, no_fat: bool) -> Vec<u8> {
        let name_utf16: Vec<u16> = name.encode_utf16().collect();
        let name_entries = name_utf16.len().div_ceil(15);

        let mut file = [0u8; 32];
        file[0] = if deleted { 0x05 } else { 0x85 };
        // SecondaryCount считает только вторичные записи (Stream + Name),
        // первичная File в счёт не входит — по спецификации exFAT.
        file[1] = (1 + name_entries) as u8;
        file[4..6].copy_from_slice(&u16le(attrs::ARCHIVE));

        let mut stream = [0u8; 32];
        stream[0] = if deleted { 0x40 } else { 0xC0 };
        stream[1] = 0x01 | if no_fat { 0x02 } else { 0 };
        // NameLength — число UTF-16 единиц, а не байт (P1-14).
        stream[3] = name_utf16.len() as u8;
        // Смещения по спецификации: FirstCluster @20 (u32), DataLength @24 (u64).
        stream[20..24].copy_from_slice(&cluster.to_le_bytes());
        stream[24..32].copy_from_slice(&len.to_le_bytes());

        let mut out = Vec::new();
        out.extend_from_slice(&file);
        out.extend_from_slice(&stream);
        for chunk in name_utf16.chunks(15) {
            let mut name_entry = [0u8; 32];
            name_entry[0] = if deleted { 0x41 } else { 0xC1 };
            for (i, unit) in chunk.iter().enumerate() {
                name_entry[2 + i * 2..4 + i * 2].copy_from_slice(&u16le(*unit));
            }
            out.extend_from_slice(&name_entry);
        }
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
    fn keeps_surrogate_pairs_in_names() {
        // P1-14: символ вне BMP кодируется суррогатной парой (2 UTF-16
        // единицы) и может пересекать границу File Name Entries — единицы
        // собираются целиком и декодируются через from_utf16_lossy,
        // а не поштучно через char::from_u32 (который отбрасывает
        // суррогаты).
        let name = format!("{}{}", "x".repeat(14), "\u{1D11E}"); // 16 единиц = 2 записи
        let raw = file_set(&name, false, 5, 10, true);
        let nodes = parse_entries(&raw);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, name);
    }

    #[test]
    fn truncates_name_by_name_length() {
        // P1-14: NameLength (Stream Extension @3) задаёт число UTF-16
        // единиц имени — мусор за этой границей в имя не попадает.
        let mut raw = file_set("hello.txt", false, 5, 10, true);
        raw[32 + 3] = 3; // NameLength = 3
        for unit in raw[64 + 2..64 + 32].as_chunks_mut::<2>().0 {
            // Нулевой терминатор заменяем мусором, чтобы проверялась
            // именно граница NameLength, а не остановка по нулю.
            if u16::from_le_bytes([unit[0], unit[1]]) == 0 {
                unit.copy_from_slice(&u16le(b'z' as u16));
            }
        }
        let nodes = parse_entries(&raw);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "hel");
    }

    #[test]
    fn does_not_mix_deleted_and_active_entries_in_one_set() {
        // P1-14: File Entry активна, а Stream/Name удалены — набор
        // смешанный (записи двух наборов), данные и имя не берём.
        let mut raw = file_set("zombie.txt", false, 5, 10, true);
        raw[32] &= 0x7F; // Stream: старший бит сброшен
        raw[64] &= 0x7F; // Name: старший бит сброшен
        let nodes = parse_entries(&raw);
        assert!(
            nodes.is_empty(),
            "смешанный набор не должен давать узел: {nodes:?}"
        );

        // Обратная сторона: удалённая File Entry + активные вторичные.
        let mut raw = file_set("old.txt", true, 5, 10, true);
        raw[32] |= 0x80; // Stream: старший бит установлен
        raw[64] |= 0x80; // Name: старший бит установлен
        let nodes = parse_entries(&raw);
        assert!(
            nodes.is_empty(),
            "смешанный набор не должен давать узел: {nodes:?}"
        );
    }

    #[test]
    fn ignores_name_entry_with_mismatched_in_use_bit() {
        // File и Stream активны, Name удалена: данные восстановимы,
        // но чужое имя не подмешиваем — узел остаётся без имени.
        let mut raw = file_set("ghost.txt", false, 5, 10, true);
        raw[64] &= 0x7F; // Name: старший бит сброшен
        let nodes = parse_entries(&raw);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "<no name>");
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
        // NameLength должен соответствовать имени (Stream Extension @3) —
        // иначе записи имени обрезаются по границе (P1-14).
        raw[32 + 3] = units.len() as u8;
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
        // И проверка наборов на мусоре не паникует.
        let _ = verify_entry_sets(&garbage);
        let _ = verify_entry_sets(&partial);
        let _ = verify_entry_sets(&[]);
    }

    /// Активный набор с правильной контрольной суммой. Алгоритм берётся
    /// из `testimg` — независимая от производственного проверяльщика
    /// реализация, записывающая сумму в поле Checksum.
    fn with_checksum(mut set: Vec<u8>) -> Vec<u8> {
        let sum = crate::testimg::entry_set_checksum(&set);
        set[2..4].copy_from_slice(&sum.to_le_bytes());
        set
    }

    /// Копия набора со старшим битом типа каждой записи, возвращённым.
    /// Так выглядит набор «до удаления»: Windows сбрасывает бит 0x80,
    /// не пересчитывая EntrySetChecksum.
    fn restore_in_use_bits(set: &[u8]) -> Vec<u8> {
        let mut out = set.to_vec();
        for entry in out.chunks_mut(32) {
            if let Some(first) = entry.first_mut() {
                *first |= 0x80;
            }
        }
        out
    }

    /// P1-16: несовпадение EntrySetChecksum — предупреждение,
    /// файл НЕ отбрасывается.
    #[test]
    fn warns_on_checksum_mismatch_but_keeps_file() {
        let raw = with_checksum(file_set("keep.txt", false, 5, 10, true));
        let warns = verify_entry_sets(&raw);
        assert!(
            warns.is_empty(),
            "сходящийся набор предупреждать не должен: {warns:?}"
        );

        // Ломаем байт вне поля Checksum (атрибуты File Entry).
        let mut broken = raw;
        broken[4] ^= 0x01;
        let warns = verify_entry_sets(&broken);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("EntrySetChecksum"), "{warns:?}");

        // Файл при несовпадении остаётся в дереве.
        let nodes = parse_entries(&broken);
        assert_eq!(
            nodes.len(),
            1,
            "файл не отбрасывается при несовпадении checksum"
        );
        assert_eq!(nodes[0].name, "keep.txt");
    }

    /// P1-16: при удалении Windows сбрасывает бит 0x80 типа записи, не
    /// пересчитывая EntrySetChecksum — при проверке бит нужно вернуть
    /// (дамп тома с файлами, удалёнными Windows: 4 из 4 наборов сходятся
    /// только с возвращённым битом).
    #[test]
    fn deleted_set_checksum_is_verified_with_bit_restored() {
        let mut raw = file_set("old.txt", true, 5, 10, true);
        // Сумма по записям с битом 0x80 — именно её оставляет Windows.
        let windows_sum = crate::testimg::entry_set_checksum(&restore_in_use_bits(&raw));
        raw[2..4].copy_from_slice(&windows_sum.to_le_bytes());
        let warns = verify_entry_sets(&raw);
        assert!(
            warns.is_empty(),
            "набор, удалённый как Windows, должен сходиться: {warns:?}"
        );

        // Расчёт «как есть» (после сброса бита) даёт другую сумму: набор
        // с ней обязан ругаться, иначе проверка ничего не проверяет.
        let as_is = crate::testimg::entry_set_checksum(&raw);
        assert_ne!(
            as_is, windows_sum,
            "суммы до и после сброса бита должны расходиться"
        );
        let mut wrong = raw;
        wrong[2..4].copy_from_slice(&as_is.to_le_bytes());
        let warns = verify_entry_sets(&wrong);
        assert_eq!(
            warns.len(),
            1,
            "сумма, пересчитанная после сброса бита, должна давать предупреждение: {warns:?}"
        );
        assert!(warns[0].contains("EntrySetChecksum"), "{warns:?}");
    }

    /// P1-16: SecondaryCount обязан совпадать с фактическим составом набора.
    #[test]
    fn warns_when_secondary_count_does_not_match_set() {
        // Завышенный SecondaryCount: набор не помещается в каталог.
        let mut raw = with_checksum(file_set("cut.txt", false, 5, 10, true));
        raw[1] += 5;
        let warns = verify_entry_sets(&raw);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("SecondaryCount"), "{warns:?}");
        // Файл не отбрасывается.
        assert_eq!(parse_entries(&raw).len(), 1);

        // Набор поглощает чужую File Entry: вторичная запись не того типа.
        let mut two = with_checksum(file_set("a.txt", false, 5, 10, true));
        two.extend_from_slice(&with_checksum(file_set("b.txt", false, 6, 10, true)));
        two[1] += 1; // после Stream и Name уже лежит чужая File Entry
        let warns = verify_entry_sets(&two);
        assert!(warns.iter().any(|w| w.contains("SecondaryCount")), "{warns:?}");
        assert_eq!(parse_entries(&two).len(), 2, "оба файла остаются в дереве");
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

    /// Устройство-заглушка: данные лежат в памяти (для чтения FAT).
    struct MemDevice {
        data: Vec<u8>,
    }

    impl BlockDevice for MemDevice {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> IoResult<usize> {
            if offset >= self.data.len() as u64 {
                return Ok(0);
            }
            let start = offset as usize;
            let n = buf.len().min(self.data.len() - start);
            buf[..n].copy_from_slice(&self.data[start..start + n]);
            Ok(n)
        }

        fn sector_size(&self) -> u32 {
            512
        }

        fn total_size(&self) -> u64 {
            self.data.len() as u64
        }

        fn name(&self) -> &str {
            "mem"
        }
    }

    /// Геометрия для тестов: FAT на секторе 24, длиной 1 сектор (128 записей).
    fn test_boot(cluster_count: u32) -> crate::boot::BootSector {
        crate::boot::BootSector {
            partition_offset: 0,
            volume_length: 1000,
            fat_offset: 24,
            fat_length: 1,
            cluster_heap_offset: 25,
            cluster_count,
            first_cluster_of_root_directory: 4,
            volume_serial_number: 0,
            file_system_revision: 0x0100,
            volume_flags: 0,
            bytes_per_sector_shift: 9,
            sectors_per_cluster_shift: 3,
            number_of_fats: 1,
            percent_in_use: 0xFF,
            base_sector: 0,
        }
    }

    fn file_node(first_cluster: u32, data_length: u64, no_fat_chain: bool) -> FileNode {
        FileNode {
            name: "f.bin".to_string(),
            attributes: attrs::ARCHIVE,
            deleted: true,
            first_cluster,
            data_length,
            valid_data_length: data_length,
            no_fat_chain,
            is_directory: false,
            parent: None,
            children: Vec::new(),
            index: 0,
            status: crate::vfs::RecoveryStatus::Unknown,
        }
    }

    /// P1-8: NoFatChain-цепочка не выходит за границы кластерной кучи —
    /// файл из 20 кластеров упирается в последний кластер тома.
    #[test]
    fn cluster_chain_stays_inside_cluster_heap() {
        let mut fat = FatTable::new(&test_boot(100)).expect("FAT");
        let mut device = MemDevice {
            data: vec![0u8; 25 * 512],
        };
        // Кластеры тома: 2..=101 (cluster_count = 100).
        let node = file_node(95, 20 * 4096, true);
        let chain = node
            .cluster_chain(&mut device, &mut fat, 4096, usize::MAX, 100)
            .expect("цепочка");
        assert_eq!(chain, (95..=101).collect::<Vec<u32>>());
    }

    /// P1-8: NoFatChain-цепочка не переполняет u32 — кластер за границей
    /// кучи просто не включается (раньше `first_cluster + i` переполнялся).
    #[test]
    fn cluster_chain_does_not_wrap_u32() {
        let mut fat = FatTable::new(&test_boot(100)).expect("FAT");
        let mut device = MemDevice {
            data: vec![0u8; 25 * 512],
        };
        let node = file_node(u32::MAX - 1, 3 * 4096, true);
        let chain = node
            .cluster_chain(&mut device, &mut fat, 4096, usize::MAX, 100)
            .expect("цепочка");
        assert!(
            chain.is_empty(),
            "кластер за кучей не должен попадать в цепочку: {chain:?}"
        );
    }

    /// P1-8: FAT-цепочка обрывается первым кластером за границей кучи.
    #[test]
    fn fat_chain_stops_at_heap_edge() {
        let mut fat = FatTable::new(&test_boot(100)).expect("FAT");
        let mut data = vec![0u8; 25 * 512];
        // FAT[5] = 105: за границей кучи (последний кластер — 101).
        let at = 24 * 512 + 5 * 4;
        data[at..at + 4].copy_from_slice(&105u32.to_le_bytes());
        let mut device = MemDevice { data };

        let node = file_node(5, 2 * 4096, false);
        let chain = node
            .cluster_chain(&mut device, &mut fat, 4096, usize::MAX, 100)
            .expect("цепочка");
        assert_eq!(chain, vec![5], "кластер 105 за границей кучи");
    }
}
