//! Этап 3 (acceptance): парсинг записей каталогов и построение VFS.
//!
//! На тестовом образе с вложенными папками и удаленными файлами движок
//! строит полное дерево, видит удалённые записи и корректно помечает
//! перезаписанные кластеры.

use exfat_core::device::ImageFileDevice;
use exfat_core::testimg::Layout;
use exfat_core::vfs::{RecoveryStatus, VirtualFileSystem, LOST_FILES_DIR};
use exfat_core::volume::Volume;

fn build_fs(name: &str) -> (String, VirtualFileSystem) {
    let layout = Layout::default();
    let img = layout.build();
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage3_{}_{}", std::process::id(), name));
        p
    };
    std::fs::write(&path, &img).expect("запись образа");

    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let mut volume = Volume::open(&mut device).expect("открытие тома");
    let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("построение VFS");
    (path.display().to_string(), fs)
}

#[test]
fn builds_full_tree_with_nested_folders() {
    let (path, fs) = build_fs("tree.img");

    // Корень содержит: hello.txt, docs, deleted.docx, gone.txt, partial.bin, $LostFiles.
    let root_names: Vec<&str> = fs.children_of(fs.root).map(|n| n.name.as_str()).collect();
    for expected in ["hello.txt", "docs", "deleted.docx", "gone.txt", "partial.bin"] {
        assert!(
            root_names.contains(&expected),
            "в корне нет '{expected}': {root_names:?}"
        );
    }

    // Подкаталог docs содержит report.txt.
    let docs = fs
        .children_of(fs.root)
        .find(|n| n.name == "docs")
        .expect("каталог docs должен существовать");
    assert!(docs.is_directory);
    let docs_index = docs.index;
    let inner: Vec<&str> = fs.children_of(docs_index).map(|n| n.name.as_str()).collect();
    assert_eq!(inner, vec!["report.txt"], "в docs должен быть report.txt");
    assert_eq!(fs.parent_of(docs_index), Some(fs.root));

    // Пути строятся корректно.
    let report = fs
        .children_of(docs_index)
        .find(|n| n.name == "report.txt")
        .unwrap();
    assert_eq!(fs.path_of(report.index), "/docs/report.txt");
    assert_eq!(fs.parent_of(report.index), Some(docs_index));

    // У корня родителя нет; у несуществующего узла — тоже.
    assert!(fs.parent_of(fs.root).is_none());
    assert!(fs.parent_of(usize::MAX).is_none());

    std::fs::remove_file(&path).ok();
}

#[test]
fn marks_deleted_files() {
    let (path, fs) = build_fs("deleted.img");

    let deleted: Vec<&str> = fs
        .all_files()
        .filter(|n| n.deleted)
        .map(|n| n.name.as_str())
        .collect();
    assert!(deleted.contains(&"deleted.docx"), "нет deleted.docx: {deleted:?}");
    assert!(deleted.contains(&"gone.txt"), "нет gone.txt: {deleted:?}");
    assert!(deleted.contains(&"partial.bin"), "нет partial.bin: {deleted:?}");

    // Активные файлы не помечены удалёнными.
    let active: Vec<&str> = fs
        .all_files()
        .filter(|n| !n.deleted)
        .map(|n| n.name.as_str())
        .collect();
    assert!(active.contains(&"hello.txt"));
    assert!(active.contains(&"report.txt"));

    std::fs::remove_file(&path).ok();
}

#[test]
fn estimates_recovery_status_from_bitmap() {
    let (path, fs) = build_fs("status.img");

    let status_of = |name: &str| {
        fs.all_files()
            .find(|n| n.name == name)
            .unwrap_or_else(|| panic!("файл {name} не найден"))
            .status
    };

    // Активный файл — целый.
    assert_eq!(status_of("hello.txt"), RecoveryStatus::Intact);
    // Удалённый, кластер свободен в bitmap — данные не тронуты.
    assert_eq!(status_of("deleted.docx"), RecoveryStatus::Intact);
    // Удалённый, кластер 9 занят чужими данными — перезаписан.
    assert_eq!(status_of("gone.txt"), RecoveryStatus::Overwritten);
    // Удалённый, цепочка 10→11: кластер 10 занят, 11 свободен — частично.
    assert_eq!(status_of("partial.bin"), RecoveryStatus::PartiallyOverwritten);

    std::fs::remove_file(&path).ok();
}

/// P1-9: FAT-цепочка короче DataLength (FAT обрезана) — статус файла
/// не выше `PartiallyOverwritten`, а не `Intact`.
#[test]
fn short_fat_chain_is_not_intact() {
    let layout = Layout::default();
    let mut img = layout.build();

    // P1-9: у deleted.docx (кластер 6, FAT[6] = EOC) выключаем флаг
    // NoFatChain и увеличиваем DataLength до 2 кластеров — цепочка по FAT
    // [6] окажется короче needed = 2.
    let root_off = layout
        .cluster_offset(layout.root_cluster)
        .expect("смещение корня") as usize;
    let mut patched = false;
    for e in img[root_off..root_off + 4096].as_chunks_mut::<32>().0 {
        let first = u32::from_le_bytes([e[20], e[21], e[22], e[23]]);
        if e[0] == 0x40 && first == 6 {
            e[1] &= !0x02; // GeneralSecondaryFlags: снять NoFatChain
            e[24..32].copy_from_slice(&(2u64 * 4096).to_le_bytes());
            patched = true;
        }
    }
    assert!(patched, "Stream Extension deleted.docx не найден");

    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage3_{}_short_chain.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись образа");

    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let mut volume = Volume::open(&mut device).expect("открытие тома");
    let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("построение VFS");

    let docx = fs
        .all_files()
        .find(|n| n.name == "deleted.docx")
        .expect("deleted.docx");
    assert!(docx.deleted);
    assert_eq!(docx.data_length, 8192, "DataLength должен быть исправлен");
    assert!(!docx.no_fat_chain, "тест требует цепочку по FAT");
    assert_eq!(
        docx.status,
        RecoveryStatus::PartiallyOverwritten,
        "цепочка [6] короче needed=2 — файл не может быть Intact"
    );

    std::fs::remove_file(&path).ok();
}

/// P1-15: полные цепочки системных данных (bitmap, up-case, корень)
/// считаются занятыми — их кластеры не попадают в `$LostFiles`.
#[test]
fn system_chains_not_listed_as_lost_files() {
    let layout = Layout::default();
    let img = layout.build();
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage3_{}_system_chains.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись образа");

    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let mut volume = Volume::open(&mut device).expect("открытие тома");

    // Делаем bitmap и up-case много-кластерными: FAT[2] = 13 → EOC,
    // FAT[3] = 14 → EOC. Кластеры 13 и 14 в дереве не заняты.
    use std::io::{Seek, Write};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("образ на запись");
    let fat = volume.boot.fat_offset_bytes();
    f.seek(std::io::SeekFrom::Start(fat + 2 * 4))
        .expect("seek FAT[2]");
    f.write_all(&13u32.to_le_bytes()).expect("FAT[2] = 13");
    f.seek(std::io::SeekFrom::Start(fat + 13 * 4))
        .expect("seek FAT[13]");
    f.write_all(&0xFFFF_FFFFu32.to_le_bytes()).expect("FAT[13] = EOC");
    f.seek(std::io::SeekFrom::Start(fat + 3 * 4))
        .expect("seek FAT[3]");
    f.write_all(&14u32.to_le_bytes()).expect("FAT[3] = 14");
    f.seek(std::io::SeekFrom::Start(fat + 14 * 4))
        .expect("seek FAT[14]");
    f.write_all(&0xFFFF_FFFFu32.to_le_bytes()).expect("FAT[14] = EOC");
    drop(f);

    let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("построение VFS");

    let lost_index = fs
        .lost_files
        .expect("$LostFiles должна существовать (кластер 12)");
    let lost_clusters: Vec<u32> = fs.children_of(lost_index).map(|n| n.first_cluster).collect();
    assert!(
        !lost_clusters.contains(&13),
        "кластер 13 — продолжение цепочки bitmap, не потерянный: {lost_clusters:?}"
    );
    assert!(
        !lost_clusters.contains(&14),
        "кластер 14 — продолжение цепочки up-case, не потерянный: {lost_clusters:?}"
    );
    // Осиротевшая цепочка образа (кластер 12) по-прежнему находится.
    assert!(lost_clusters.contains(&12), "кластер 12 потерян: {lost_clusters:?}");

    std::fs::remove_file(&path).ok();
}

/// P1-10: длина цепочки ограничена `cluster_count`, а не константой
/// `MAX_CHAIN = 1_000_000`: циклическая FAT в потерянной цепочке не
/// даёт узел с `data_length` больше всего тома.
#[test]
fn lost_chain_cycle_bounded_by_cluster_count() {
    let layout = Layout::default();
    let img = layout.build();
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage3_{}_cycle.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись образа");

    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let mut volume = Volume::open(&mut device).expect("открытие тома");

    // Цикл в FAT: 12 → 13 → 12 (кластер 12 — потерянная цепочка образа).
    use std::io::{Seek, Write};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("образ на запись");
    f.seek(std::io::SeekFrom::Start(volume.boot.fat_offset_bytes() + 12 * 4))
        .expect("seek FAT[12]");
    f.write_all(&13u32.to_le_bytes()).expect("FAT[12] = 13");
    f.seek(std::io::SeekFrom::Start(volume.boot.fat_offset_bytes() + 13 * 4))
        .expect("seek FAT[13]");
    f.write_all(&12u32.to_le_bytes()).expect("FAT[13] = 12");
    drop(f);

    let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("VFS");

    let lost_index = fs.lost_files.expect("$LostFiles должна существовать");
    let lost: Vec<_> = fs.children_of(lost_index).collect();
    assert!(!lost.is_empty(), "циклическая цепочка должна найтись");

    let volume_bytes = layout.cluster_count as u64 * exfat_core::testimg::CLUSTER_SIZE as u64;
    for node in lost {
        assert!(
            node.data_length <= volume_bytes,
            "{}: data_length {} больше тома ({volume_bytes})",
            node.name,
            node.data_length
        );
    }

    std::fs::remove_file(&path).ok();
}

#[test]
fn finds_orphaned_chains_in_lost_files() {
    let (path, fs) = build_fs("lost.img");

    let lost_index = fs
        .lost_files
        .expect("виртуальная папка $LostFiles должна существовать");
    assert_eq!(fs.nodes[lost_index].name, LOST_FILES_DIR);

    let lost: Vec<&str> = fs.children_of(lost_index).map(|n| n.name.as_str()).collect();
    assert!(!lost.is_empty(), "ожидалась хотя бы одна потерянная цепочка");

    // Потерянная цепочка не перезаписана (кластер 12 свободен).
    let first = fs.children_of(lost_index).next().unwrap();
    assert_eq!(first.status, RecoveryStatus::Intact);
    assert_eq!(first.first_cluster, 12);

    std::fs::remove_file(&path).ok();
}

/// NoFatChain-каталог на несколько кластеров с нулевыми FAT-записями:
/// читаются все файлы, включая записи во втором кластере каталога.
#[test]
fn reads_multicluster_nofatchain_directory() {
    let (path, fs) = build_fs("multi.img");

    let multi = fs
        .children_of(fs.root)
        .find(|n| n.name == "multi")
        .expect("каталог multi должен существовать");
    assert!(multi.is_directory);
    assert!(multi.no_fat_chain, "multi — NoFatChain-каталог");
    assert_eq!(
        multi.data_length,
        (exfat_core::testimg::CLUSTER_SIZE * 2) as u64,
        "каталог занимает два кластера"
    );

    // Все файлы каталога: 42 заполнителя первого кластера и deep1/deep2,
    // чьи записи лежат во втором кластере каталога.
    let names: Vec<&str> = fs
        .children_of(multi.index)
        .map(|n| n.name.as_str())
        .collect();
    assert_eq!(
        names.len(),
        44,
        "прочитано {} из 44 записей каталога: {names:?}",
        names.len()
    );
    assert!(names.contains(&"deep1.txt"), "нет deep1.txt: {names:?}");
    assert!(names.contains(&"deep2.txt"), "нет deep2.txt: {names:?}");

    // Условие воспроизводимости: FAT-записи кластеров каталога нулевые —
    // чтение только по FAT находит лишь первый кластер.
    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let mut volume = Volume::open(&mut device).expect("открытие тома");
    assert_eq!(
        volume.fat.entry_value(&mut device, 15).expect("FAT[15]"),
        Some(0),
        "FAT[15] должен быть нулевым"
    );
    assert_eq!(
        volume.fat.entry_value(&mut device, 16).expect("FAT[16]"),
        Some(0),
        "FAT[16] должен быть нулевым"
    );

    std::fs::remove_file(&path).ok();
}

#[test]
fn no_panics_on_garbage_directory() {
    // Образ с полностью затёртым корневым каталогом.
    let layout = Layout::default();
    let mut img = layout.build();
    if let Some(offset) = layout.cluster_offset(layout.root_cluster) {
        let offset = offset as usize;
        // Мусор вместо записей каталога.
        for (i, byte) in img[offset..offset + 4096].iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(41) | 0x01;
        }
    }
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage3_garbage_{}.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись образа");

    let mut device = ImageFileDevice::open(&path).expect("открытие");
    let result = Volume::open(&mut device).and_then(|mut volume| {
        VirtualFileSystem::build(&mut volume, &mut device)});
    // Допустим и успех (мусор проигнорирован), и аккуратная ошибка — но не паника.
    match result {
        Ok(fs) => assert!(!fs.nodes.is_empty()),
        Err(e) => println!("ошибка обработки мусорного каталога: {e}"),
    }

    std::fs::remove_file(&path).ok();
}

/// Устройство, возвращающее ошибку чтения в указанных диапазонах байт.
struct FlakyDevice {
    inner: ImageFileDevice,
    /// Диапазоны `[start, end)`, чтение из которых падает.
    fail: Vec<(u64, u64)>,
}

impl exfat_core::device::BlockDevice for FlakyDevice {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> exfat_core::error::IoResult<usize> {
        let end = offset.saturating_add(buf.len() as u64);
        if self.fail.iter().any(|&(s, e)| offset < e && s < end) {
            return Err(exfat_core::error::IoError::ReadFailed {
                offset,
                requested: buf.len(),
                code: 5,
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

/// P1-13: ошибка чтения каталога не обрывает построение дерева — его
/// содержимое пропускается, в `warnings` попадает предупреждение.
#[test]
fn dir_read_error_does_not_abort_tree_build() {
    let layout = Layout::default();
    let img = layout.build();
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage3_{}_dir_err.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись образа");

    // Кластер каталога docs/ (7) нечитаем.
    let docs = layout.cluster_offset(7).expect("смещение docs");
    let mut device = FlakyDevice {
        inner: ImageFileDevice::open(&path).expect("открытие образа"),
        fail: vec![(docs, docs + 4096)],
    };
    let mut volume = Volume::open(&mut device).expect("открытие тома");
    let fs = VirtualFileSystem::build(&mut volume, &mut device)
        .expect("ошибка чтения каталога не должна обрывать построение дерева");

    // Остальное дерево построено.
    let root_names: Vec<&str> = fs.children_of(fs.root).map(|n| n.name.as_str()).collect();
    assert!(root_names.contains(&"hello.txt"), "корень: {root_names:?}");
    assert!(root_names.contains(&"deleted.docx"), "корень: {root_names:?}");

    // Узел docs существует, но его содержимое пропущено.
    let docs_node = fs
        .children_of(fs.root)
        .find(|n| n.name == "docs")
        .expect("docs должен существовать");
    assert_eq!(
        fs.children_of(docs_node.index).count(),
        0,
        "содержимое docs пропущено"
    );

    assert!(
        !fs.warnings.is_empty(),
        "ошибка должна попасть в warnings: {:?}",
        fs.warnings
    );

    std::fs::remove_file(&path).ok();
}

/// P1-13: ошибка чтения сектора FAT не обрывает построение дерева —
/// записывается предупреждение, поиск потерянных цепочек пропускается.
#[test]
fn fat_read_error_does_not_abort_tree_build() {
    let layout = Layout::default();
    let img = layout.build();
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage3_{}_fat_err.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись образа");

    // FAT нечитаем целиком.
    let sector = exfat_core::testimg::SECTOR_SIZE as u64;
    let base = layout.partition_lba as u64 * sector;
    let fat_start = base + layout.fat_offset as u64 * sector;
    let fat_end = fat_start + layout.fat_length as u64 * sector;
    let mut device = FlakyDevice {
        inner: ImageFileDevice::open(&path).expect("открытие образа"),
        fail: vec![(fat_start, fat_end)],
    };
    let mut volume = Volume::open(&mut device).expect("открытие тома");
    let fs = VirtualFileSystem::build(&mut volume, &mut device)
        .expect("ошибка чтения FAT не должна обрывать построение дерева");

    let root_names: Vec<&str> = fs.children_of(fs.root).map(|n| n.name.as_str()).collect();
    assert!(root_names.contains(&"hello.txt"), "корень: {root_names:?}");
    assert!(
        fs.warnings.iter().any(|w| w.contains("FAT")),
        "предупреждение о FAT: {:?}",
        fs.warnings
    );

    std::fs::remove_file(&path).ok();
}

/// P1-16: несовпадение EntrySetChecksum набора записей — предупреждение
/// в `warnings`, файл остаётся в дереве.
#[test]
fn checksum_mismatch_warns_but_keeps_file() {
    let layout = Layout::default();
    let mut img = layout.build();

    // Портим контрольную сумму набора hello.txt: в корне первая запись
    // 0x85 — это hello.txt (метка тома, bitmap и up-case идут перед ней).
    let root_off = layout
        .cluster_offset(layout.root_cluster)
        .expect("смещение корня") as usize;
    let mut patched = false;
    for e in img[root_off..root_off + 4096].as_chunks_mut::<32>().0 {
        if e[0] == 0x85 {
            e[2] ^= 0xFF; // старший байт поля Checksum
            patched = true;
            break;
        }
    }
    assert!(patched, "запись hello.txt не найдена в корне");

    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage3_{}_badsum.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись образа");

    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let mut volume = Volume::open(&mut device).expect("открытие тома");
    let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("построение VFS");

    // Файл не отброшен.
    let hello = fs
        .children_of(fs.root)
        .find(|n| n.name == "hello.txt")
        .expect("hello.txt не должен отбрасываться из-за checksum");
    assert!(!hello.deleted);

    // Ровно одно предупреждение о контрольной сумме: остальные наборы
    // образа (включая удалённые) сходятся.
    let checksum_warns: Vec<&String> = fs
        .warnings
        .iter()
        .filter(|w| w.contains("EntrySetChecksum"))
        .collect();
    assert_eq!(
        checksum_warns.len(),
        1,
        "warnings: {:?}",
        fs.warnings
    );

    std::fs::remove_file(&path).ok();
}

/// P1-17: имя с эмодзи (символ вне BMP — суррогатная пара UTF-16)
/// в удалённой записи собирается из File Name Entries целиком и
/// файл находится в дереве.
#[test]
fn parses_emoji_name_of_deleted_file() {
    let (path, fs) = build_fs("emoji.img");

    let node = fs
        .all_files()
        .find(|n| n.name == "старый🎵.txt")
        .expect("файл с эмодзи в имени должен найтись в дереве");
    assert!(node.deleted, "запись должна быть удалённой");
    // Кластер 19 свободен в bitmap — данные не тронуты.
    assert_eq!(
        node.status,
        RecoveryStatus::Intact,
        "удалённый файл со свободным кластером восстановим целиком"
    );
    assert_eq!(node.data_length, 31, "EMOJI_CONTENT = 31 байт");

    std::fs::remove_file(&path).ok();
}
