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
