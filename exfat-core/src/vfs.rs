//! Виртуальное дерево файлов (VFS), восстановленное из каталогов exFAT.
//!
//! Строит иерархию активных и удалённых записей, оценивает восстанавливаемость
//! каждого файла по Allocation Bitmap и добавляет виртуальную папку
//! `$LostFiles` для «потерявшихся» цепочек кластеров (записи о которых
//! утеряны полностью).

use std::collections::HashSet;

use crate::dir_entry::{self, FileNode};
use crate::device::BlockDevice;
use crate::error::RecoveryError;
use crate::volume::Volume;

/// Максимальная глубина вложенности каталогов (защита от циклов/мусора).
const MAX_DEPTH: usize = 32;
/// Максимум узлов в дереве (защита от раздувания на повреждённых томах).
const MAX_NODES: usize = 500_000;
/// Максимум предупреждений в списке (защита от раздувания памяти на
/// полностью нечитаемых томах).
const MAX_WARNINGS: usize = 1000;
/// Имя виртуальной папки потерянных цепочек.
pub const LOST_FILES_DIR: &str = "$LostFiles";
/// Имя виртуальной папки файлов, найденных карвингом.
pub const CARVED_FILES_DIR: &str = "$CarvedFiles";

/// Оценка восстанавливаемости файла (ТЗ: Good / Warning / Bad).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryStatus {
    /// Все кластеры свободны в Bitmap — данные не перезаписаны.
    Intact,
    /// Часть кластеров занята чужими данными.
    PartiallyOverwritten,
    /// Все кластеры заняты — данные утеряны.
    Overwritten,
    /// Статус определить не удалось (нет данных/цепочки).
    Unknown,
}

impl RecoveryStatus {
    /// Краткая метка для UI (Good / Warning / Bad).
    pub fn label(&self) -> &'static str {
        match self {
            RecoveryStatus::Intact => "Good",
            RecoveryStatus::PartiallyOverwritten => "Warning",
            RecoveryStatus::Overwritten => "Bad",
            RecoveryStatus::Unknown => "—",
        }
    }

    /// Можно ли восстанавливать (для сортировки/фильтрации).
    pub fn is_recoverable(&self) -> bool {
        !matches!(self, RecoveryStatus::Overwritten)
    }
}

impl std::fmt::Display for RecoveryStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

pub struct VirtualFileSystem {
    pub nodes: Vec<FileNode>,
    /// Индекс корневого каталога (обычно 0).
    pub root: usize,
    /// Метка тома.
    pub volume_label: Option<String>,
    /// Индекс виртуальной папки `$LostFiles` (если найдены потерянные цепочки).
    pub lost_files: Option<usize>,
    /// Предупреждения, накопленные при построении дерева (P1-13): ошибки
    /// чтения каталогов и секторов FAT. Не обрывают сканирование — только
    /// сообщают, что часть дерева не была прочитана.
    pub warnings: Vec<String>,
}

/// Прогресс построения дерева (для отображения в UI).
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanProgress {
    /// Найдено узлов (файлов + каталогов).
    pub nodes: usize,
    /// Из них удалённых записей.
    pub deleted: usize,
    /// Из них каталогов.
    pub directories: usize,
    /// Кластер каталога, который читается в данный момент.
    pub current_cluster: u32,
}

impl VirtualFileSystem {
    /// Построить дерево из открытого тома (без отчёта о прогрессе).
    pub fn build(
        volume: &mut Volume,
        device: &mut dyn BlockDevice,
    ) -> Result<VirtualFileSystem, RecoveryError> {
        Self::build_with(volume, device, &mut |_p| {})
    }

    /// Построить дерево, вызывая `progress` после каждого обработанного каталога.
    ///
    /// Позволяет UI-слою показывать прогресс сканирования без заморозки окна
    /// (дерево строится в фоновом потоке, см. `exfat-ui`).
    pub fn build_with(
        volume: &mut Volume,
        device: &mut dyn BlockDevice,
        progress: &mut dyn FnMut(ScanProgress),
    ) -> Result<VirtualFileSystem, RecoveryError> {
        let cluster_size = volume.cluster_size;
        let root_cluster = volume.boot.first_cluster_of_root_directory;

        let mut fs = VirtualFileSystem {
            nodes: Vec::new(),
            root: 0,
            volume_label: volume.volume_label.clone(),
            lost_files: None,
            warnings: Vec::new(),
        };

        // Корневой узел.
        fs.nodes.push(FileNode {
            name: "/".to_string(),
            attributes: dir_entry::attrs::DIRECTORY,
            deleted: false,
            first_cluster: root_cluster,
            data_length: 0,
            valid_data_length: 0,
            no_fat_chain: true,
            is_directory: true,
            parent: None,
            children: Vec::new(),
            index: 0,
            status: RecoveryStatus::Intact,
        });
        fs.root = 0;

        // P1-13: Up-case Table не загрузилась — сравнение имён регистрозависимое.
        if volume.upcase.is_empty() {
            fs.warn("Up-case Table не загружена: сравнение имён регистрозависимое".to_string());
        }

        // Все кластеры, уже занятые деревом (для поиска потерянных цепочек).
        let mut used_clusters: HashSet<u32> = HashSet::new();
        // Кластеры посещённых каталогов (защита от циклов в дереве).
        let mut visited_dirs: HashSet<u32> = HashSet::new();

        fs.walk(
            volume,
            device,
            0,
            root_cluster,
            0,
            true,  // no_fat_chain корня (ирелевантен: корень всегда по FAT)
            true,  // is_root
            cluster_size,
            0,
            &mut used_clusters,
            &mut visited_dirs,
            progress,
        )?;

        // Кластеры всех узлов дерева (файлов и каталогов) заняты — чтобы
        // поиск потерянных цепочек не принимал обычные файлы за «потерянные».
        let nodes_count = fs.nodes.len();
        for i in 0..nodes_count {
            let chain = match fs.nodes.get(i) {
                Some(node) if node.first_cluster >= 2 && !node.is_directory => node
                    .cluster_chain(
                        device,
                        &mut volume.fat,
                        cluster_size,
                        volume.boot.cluster_count as usize,
                        volume.boot.cluster_count,
                    )
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            for c in chain {
                used_clusters.insert(c);
            }
        }

        progress(fs.snapshot_progress(0));

        // Оценка восстанавливаемости для всех узлов.
        let nodes_count = fs.nodes.len();
        for i in 0..nodes_count {
            let status = fs.estimate_status(volume, device, i, cluster_size);
            if let Some(node) = fs.nodes.get_mut(i) {
                node.status = status;
            }
        }

        progress(fs.snapshot_progress(0));

        // Потерянные цепочки кластеров → $LostFiles.
        fs.collect_lost_files(volume, device, cluster_size, &used_clusters)?;

        progress(fs.snapshot_progress(0));

        Ok(fs)
    }

    /// Добавить предупреждение в список (P1-13). Не обрывает сканирование;
    /// список ограничен [`MAX_WARNINGS`], чтобы не раздувать память.
    fn warn(&mut self, message: String) {
        if self.warnings.len() < MAX_WARNINGS {
            self.warnings.push(message);
        }
    }

    /// Снимок прогресса по текущему содержимому дерева.
    fn snapshot_progress(&self, current_cluster: u32) -> ScanProgress {
        let mut p = ScanProgress {
            nodes: self.nodes.len(),
            current_cluster,
            ..Default::default()
        };
        for n in &self.nodes {
            if n.deleted {
                p.deleted += 1;
            }
            if n.is_directory {
                p.directories += 1;
            }
        }
        p
    }

    /// Просканировать свободное пространство и добавить найденные файлы
    /// в виртуальную папку [`CARVED_FILES_DIR`].
    ///
    /// Возвращает число добавленных файлов. `progress(scanned, total_free)`
    /// вызывается по ходу сканирования.
    pub fn carve_into(
        &mut self,
        device: &mut dyn BlockDevice,
        volume: &Volume,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<usize, RecoveryError> {
        let report = crate::carve::carve_free_space(device, volume, progress)
            .map_err(RecoveryError::Io)?;
        if report.files.is_empty() {
            return Ok(0);
        }

        let cluster_size = volume.cluster_size.max(1);
        let cluster_count = volume.boot.cluster_count;

        // Виртуальная папка $CarvedFiles (создаётся один раз).
        let existing = self
            .nodes
            .iter()
            .position(|n| n.is_directory && n.name == CARVED_FILES_DIR);
        let dir_index = match existing {
            Some(i) => i,
            None => {
                let index = self.nodes.len();
                self.nodes.push(FileNode {
                    name: CARVED_FILES_DIR.to_string(),
                    attributes: dir_entry::attrs::DIRECTORY | dir_entry::attrs::HIDDEN,
                    deleted: true,
                    first_cluster: 0,
                    data_length: 0,
                    valid_data_length: 0,
                    no_fat_chain: true,
                    is_directory: true,
                    parent: Some(self.root),
                    children: Vec::new(),
                    index,
                    status: RecoveryStatus::Unknown,
                });
                if let Some(root) = self.nodes.get_mut(self.root) {
                    root.children.push(index);
                }
                index
            }
        };

        let mut added = 0usize;
        for file in report.files {
            if self.nodes.len() >= MAX_NODES {
                break;
            }

            // Оценка: карвинг читает только свободные кластеры, но длина
            // может выйти за границы кластерного пространства тома.
            // P1-8: валидный диапазон `2..=cluster_count + 1` — файл,
            // упирающийся в край кучи, существует и оценивается.
            let span = file.data_length.div_ceil(cluster_size);
            let in_range = file.first_cluster >= 2
                && (u64::from(file.first_cluster) + span) <= u64::from(cluster_count) + 2;
            let status = if !in_range {
                RecoveryStatus::Unknown
            } else {
                let all_free = (0..span)
                    .all(|i| volume.bitmap.is_free((u64::from(file.first_cluster) + i) as u32));
                if all_free {
                    RecoveryStatus::Intact
                } else {
                    RecoveryStatus::PartiallyOverwritten
                }
            };

            let index = self.nodes.len();
            self.nodes.push(FileNode {
                name: file.name,
                attributes: dir_entry::attrs::ARCHIVE | dir_entry::attrs::HIDDEN,
                // Данные лежат в свободном пространстве — для дерева это
                // «восстановленное», а не активное имя.
                deleted: true,
                first_cluster: file.first_cluster,
                data_length: file.data_length,
                // Карвинг не знает ValidDataLength — весь объём считается
                // достоверным (P1-12).
                valid_data_length: file.data_length,
                // Карвинг всегда ограничен одним свободным прогоном.
                no_fat_chain: true,
                is_directory: false,
                parent: Some(dir_index),
                children: Vec::new(),
                index,
                status,
            });
            if let Some(dir) = self.nodes.get_mut(dir_index) {
                dir.children.push(index);
            }
            added += 1;
        }

        Ok(added)
    }

    /// Рекурсивный обход каталога, заполняющий узлы с родителем `parent`.
    ///
    /// `cluster` / `data_length` / `no_fat_chain` — параметры самого
    /// обходимого каталога; `is_root` — корень, который всегда читается
    /// по FAT (его узел хранит `no_fat_chain: true` и `data_length: 0`:
    /// в загрузочной записи длины корня нет).
    ///
    /// Параметры разнесены по рекурсивным вызовам; объединять их в структуру
    /// ради линтера — значит усложнять читаемость без выигрыша.
    #[allow(clippy::too_many_arguments)]
    fn walk(
        &mut self,
        volume: &mut Volume,
        device: &mut dyn BlockDevice,
        parent: usize,
        cluster: u32,
        data_length: u64,
        no_fat_chain: bool,
        is_root: bool,
        cluster_size: u64,
        depth: usize,
        used: &mut HashSet<u32>,
        visited: &mut HashSet<u32>,
        progress: &mut dyn FnMut(ScanProgress),
    ) -> Result<(), RecoveryError> {
        if depth > MAX_DEPTH || self.nodes.len() >= MAX_NODES {
            return Ok(());
        }
        if cluster < 2 {
            return Ok(());
        }
        // Защита от циклов: каталог, чей первый кластер уже посещён,
        // повторно не читается (иначе A → B → A строит дерево бесконечно).
        if visited.contains(&cluster) {
            return Ok(());
        }

        // Цепочка кластеров каталога.
        let chain = if is_root {
            // Корень всегда по FAT (см. doc у метода).
            self.fat_chain(volume, device, cluster)
        } else if no_fat_chain {
            // NoFatChain-каталог: кластеры лежат подряд от `first_cluster`,
            // их FAT-записи нулевые — чтение по FAT теряет всё начиная со
            // второго кластера. Число кластеров — по DataLength каталога,
            // но не дальше границы кластерной кучи `2..=cluster_count + 1`
            // (P1-8: чтение за кучу недопустимо).
            let start = cluster as u64;
            let last_valid = u64::from(volume.boot.cluster_count.saturating_add(1));
            let available = if start <= last_valid {
                last_valid - start + 1
            } else {
                0
            };
            let count = data_length
                .div_ceil(cluster_size.max(1))
                .max(1)
                .min(available);
            (0..count)
                .map(|i| (start + i) as u32)
                .collect()
        } else {
            self.fat_chain(volume, device, cluster)
        };
        if chain.is_empty() {
            return Ok(());
        }
        for &c in &chain {
            used.insert(c);
            visited.insert(c);
        }

        let offsets: Vec<u64> = chain
            .iter()
            .filter_map(|&c| volume.cluster_offset(c))
            .collect();
        // P1-13: ошибка чтения каталога не обрывает построение дерева —
        // содержимое этого каталога пропускается, ошибка пишется в warnings.
        let raw = match dir_entry::read_directory_at(device, &offsets, cluster_size) {
            Ok(raw) => raw,
            Err(e) => {
                self.warn(format!("каталог (кластер {cluster}): ошибка чтения: {e}"));
                return Ok(());
            }
        };
        // P1-16: проверка набора записей (EntrySetChecksum, SecondaryCount) —
        // несовпадение пишется в warnings, файл не отбрасывается.
        for message in dir_entry::verify_entry_sets(&raw) {
            self.warn(format!("каталог (кластер {cluster}): {message}"));
        }
        let entries = dir_entry::parse_entries(&raw);

        progress(self.snapshot_progress(cluster));

        for mut node in entries {
            if self.nodes.len() >= MAX_NODES {
                break;
            }
            // Защита от мусорного поля DataLength: файл физически не может
            // быть больше самого тома, поэтому длину ограничиваем его
            // размером (иначе в таблице появляются размеры вроде «146.9 TiB»).
            if volume.total_size > 0 && node.data_length > volume.total_size {
                node.data_length = volume.total_size;
            }
            node.parent = Some(parent);
            node.index = self.nodes.len();
            let index = node.index;
            let is_dir = node.is_directory;
            let child_cluster = node.first_cluster;
            let child_length = node.data_length;
            let child_nofat = node.no_fat_chain;

            self.nodes.push(node);
            if let Some(p) = self.nodes.get_mut(parent) {
                p.children.push(index);
            }

            if is_dir {
                self.walk(
                    volume,
                    device,
                    index,
                    child_cluster,
                    child_length,
                    child_nofat,
                    false,
                    cluster_size,
                    depth + 1,
                    used,
                    visited,
                    progress,
                )?;
            }
        }

        Ok(())
    }

    /// Цепочка кластеров каталога по FAT: не больше числа кластеров тома —
    /// цикл в повреждённой FAT не даёт больше звеньев (P1-10); при ошибке
    /// чтения — один кластер и предупреждение в [`VirtualFileSystem::warnings`]
    /// (P1-13: ошибка сектора FAT не обрывает построение дерева).
    fn fat_chain(
        &mut self,
        volume: &mut Volume,
        device: &mut dyn BlockDevice,
        cluster: u32,
    ) -> Vec<u32> {
        if volume.boot.cluster_count > 0 {
            let limit = volume.boot.cluster_count as usize;
            match volume.fat.chain(device, cluster, limit) {
                Ok(chain) => chain,
                Err(e) => {
                    self.warn(format!("FAT: ошибка чтения цепочки кластера {cluster}: {e}"));
                    vec![cluster]
                }
            }
        } else {
            vec![cluster]
        }
    }

    /// Оценка восстанавливаемости узла по Allocation Bitmap.
    fn estimate_status(
        &self,
        volume: &mut Volume,
        device: &mut dyn BlockDevice,
        index: usize,
        cluster_size: u64,
    ) -> RecoveryStatus {
        let node = match self.nodes.get(index) {
            Some(n) => n,
            None => return RecoveryStatus::Unknown,
        };

        // Пустые файлы и каталоги не оцениваются.
        if node.data_length == 0 || node.first_cluster < 2 {
            return if node.is_directory {
                RecoveryStatus::Intact
            } else {
                RecoveryStatus::Unknown
            };
        }

        // Активные файлы считаются целыми: их кластеры заняты по определению,
        // оценка нужна только для удалённых записей.
        if !node.deleted {
            return RecoveryStatus::Intact;
        }

        let chain = match node.cluster_chain(
            device,
            &mut volume.fat,
            cluster_size,
            volume.boot.cluster_count as usize,
            volume.boot.cluster_count,
        ) {
            Ok(chain) if !chain.is_empty() => chain,
            _ => return RecoveryStatus::Unknown,
        };

        let free = chain.iter().filter(|&&c| volume.bitmap.is_free(c)).count();
        let status = match free {
            0 => RecoveryStatus::Overwritten,
            n if n == chain.len() => RecoveryStatus::Intact,
            _ => RecoveryStatus::PartiallyOverwritten,
        };
        // P1-9: цепочка короче data_length (FAT обрезана) — данных файла
        // может не хватать, статус не выше PartiallyOverwritten.
        let needed = node.data_length.div_ceil(cluster_size.max(1));
        if status == RecoveryStatus::Intact && (chain.len() as u64) < needed {
            RecoveryStatus::PartiallyOverwritten
        } else {
            status
        }
    }

    /// Найти кластеры, на которые не ссылается ни один узел дерева, но
    /// которые содержат данные (EOC в FAT) → виртуальная папка `$LostFiles`.
    fn collect_lost_files(
        &mut self,
        volume: &mut Volume,
        device: &mut dyn BlockDevice,
        cluster_size: u64,
        used: &HashSet<u32>,
    ) -> Result<(), RecoveryError> {
        let cluster_count = volume.boot.cluster_count;
        if cluster_count == 0 {
            return Ok(());
        }

        // Системные кластеры тоже заняты — целиком, а не только первым
        // кластером (P1-15): продолжения цепочек bitmap, up-case и корня
        // иначе выглядят как осиротевшие и попадают в $LostFiles.
        let mut occupied = used.clone();
        // P1-13: предупреждение о нечитаемой FAT пишется один раз.
        let mut fat_warned = false;
        for start in [
            volume.boot.first_cluster_of_root_directory,
            volume.bitmap.first_cluster,
            volume.upcase.first_cluster,
        ] {
            if start < 2 {
                continue;
            }
            occupied.insert(start);
            if volume.boot.cluster_count == 0 {
                continue;
            }
            match volume.fat.chain(device, start, volume.boot.cluster_count as usize) {
                Ok(chain) => occupied.extend(chain),
                Err(e) => {
                    if !fat_warned {
                        self.warn(format!("FAT: ошибка чтения системной цепочки {start}: {e}"));
                        fat_warned = true;
                    }
                }
            }
        }

        let mut lost: Vec<u32> = Vec::new();
        let mut seen: HashSet<u32> = HashSet::new();

        for cluster in 2..=cluster_count.saturating_add(1) {
            if occupied.contains(&cluster) || seen.contains(&cluster) {
                continue;
            }
            let value = match volume.fat.entry_value(device, cluster) {
                Ok(Some(v)) => v,
                Ok(None) => continue,
                Err(e) => {
                    // Ошибка чтения сектора FAT не обрывает построение дерева:
                    // поиск потерянных цепочек пропускается целиком.
                    if !fat_warned {
                        self.warn(format!("FAT: ошибка чтения при поиске потерянных цепочек: {e}"));
                        fat_warned = true;
                    }
                    break;
                }
            };
            // Кандидат: кластер — начало цепочки (на него никто не ссылается)
            // и цепочка не упомянута в дереве. Проверяем «осиротевший» EOC:
            // значение FAT не является следующим звеном для предыдущих.
            if value == 0 {
                continue; // свободен
            }
            // Цепочка от кластера: не больше числа кластеров тома (P1-10).
            let chain = match volume.fat.chain(device, cluster, volume.boot.cluster_count as usize)
            {
                Ok(chain) => chain,
                Err(e) => {
                    if !fat_warned {
                        self.warn(format!("FAT: ошибка чтения цепочки кластера {cluster}: {e}"));
                        fat_warned = true;
                    }
                    break;
                }
            };
            let all_unused = chain.iter().all(|&c| !occupied.contains(&c) && !seen.contains(&c));
            if !all_unused {
                for &c in &chain {
                    seen.insert(c);
                }
                continue;
            }
            for &c in &chain {
                seen.insert(c);
                lost.push(c);
            }
        }

        if lost.is_empty() {
            return Ok(());
        }

        // Виртуальная папка $LostFiles.
        let lost_dir_index = self.nodes.len();
        self.nodes.push(FileNode {
            name: LOST_FILES_DIR.to_string(),
            attributes: dir_entry::attrs::DIRECTORY | dir_entry::attrs::HIDDEN,
            deleted: true,
            first_cluster: 0,
            data_length: 0,
            valid_data_length: 0,
            no_fat_chain: true,
            is_directory: true,
            parent: Some(self.root),
            children: Vec::new(),
            index: lost_dir_index,
            status: RecoveryStatus::Unknown,
        });
        if let Some(root) = self.nodes.get_mut(self.root) {
            root.children.push(lost_dir_index);
        }

        // Каждую потерянную цепочку оформляем как файл-кандидат.
        let mut i = 0;
        while i < lost.len() {
            let start = lost[i];
            let chain: Vec<u32> = match volume.fat.chain(
                device,
                start,
                volume.boot.cluster_count as usize,
            ) {
                Ok(chain) => chain,
                Err(e) => {
                    if !fat_warned {
                        self.warn(format!("FAT: ошибка чтения цепочки кластера {start}: {e}"));
                        fat_warned = true;
                    }
                    vec![start]
                }
            };
            let len = chain.len();
            for &c in &chain {
                occupied.insert(c);
            }
            i += len.max(1);

            let status = if chain.iter().all(|&c| volume.bitmap.is_free(c)) {
                RecoveryStatus::Intact
            } else if chain.iter().any(|&c| volume.bitmap.is_free(c)) {
                RecoveryStatus::PartiallyOverwritten
            } else {
                RecoveryStatus::Overwritten
            };

            let index = self.nodes.len();
            self.nodes.push(FileNode {
                name: format!("lost_{start:08X}.bin"),
                attributes: dir_entry::attrs::ARCHIVE | dir_entry::attrs::HIDDEN,
                deleted: true,
                first_cluster: start,
                data_length: len as u64 * cluster_size,
                // Потерянная цепочка: ValidDataLength неизвестен — весь
                // объём считается достоверным (P1-12).
                valid_data_length: len as u64 * cluster_size,
                no_fat_chain: false,
                is_directory: false,
                parent: Some(lost_dir_index),
                children: Vec::new(),
                index,
                status,
            });
            if let Some(dir) = self.nodes.get_mut(lost_dir_index) {
                dir.children.push(index);
            }
        }

        self.lost_files = Some(lost_dir_index);
        Ok(())
    }

    /// Узлы непосредственного каталога `index`.
    pub fn children_of(&self, index: usize) -> impl Iterator<Item = &FileNode> {
        self.nodes
            .get(index)
            .map(|n| n.children.clone())
            .unwrap_or_default()
            .into_iter()
            .filter_map(move |i| self.nodes.get(i))
    }

    /// Индекс родительского каталога; `None` для корня и для несуществующего
    /// узла. Используется кнопкой «Наверх» в файловом менеджере.
    pub fn parent_of(&self, index: usize) -> Option<usize> {
        if index == self.root {
            return None;
        }
        self.nodes.get(index)?.parent.filter(|&p| p != index)
    }

    /// Полный путь узла (для отчётов/логов).
    pub fn path_of(&self, index: usize) -> String {
        let mut parts = Vec::new();
        let mut current = Some(index);
        while let Some(i) = current {
            match self.nodes.get(i) {
                Some(node) => {
                    // Корень ("/") не участвует в склейке путей.
                    if i != self.root {
                        parts.push(node.name.clone());
                    }
                    current = node.parent;
                }
                None => break,
            }
        }
        parts.reverse();
        format!("/{}", parts.join("/"))
    }

    /// Все узлы-файлы (для массовых операций/поиска).
    pub fn all_files(&self) -> impl Iterator<Item = &FileNode> {
        self.nodes.iter().filter(|n| !n.is_directory)
    }

    /// Полный путь узла в дереве (для отчётов/логов), например `/docs/report.txt`.
    pub fn path_of_node(&self, node: &FileNode) -> String {
        self.path_of(node.index)
    }

    /// Количество удалённых записей.
    pub fn deleted_count(&self) -> usize {
        self.nodes.iter().filter(|n| n.deleted).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_labels_match_requirements() {
        assert_eq!(RecoveryStatus::Intact.label(), "Good");
        assert_eq!(RecoveryStatus::PartiallyOverwritten.label(), "Warning");
        assert_eq!(RecoveryStatus::Overwritten.label(), "Bad");
        assert!(RecoveryStatus::Intact.is_recoverable());
        assert!(RecoveryStatus::PartiallyOverwritten.is_recoverable());
        assert!(!RecoveryStatus::Overwritten.is_recoverable());
    }
}
