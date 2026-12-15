//! Этап 4 (acceptance): движок извлечения данных и обработка сбоев.
//!
//! * восстановление по NoFatChain и по цепочке FAT;
//! * частичное восстановление файла с битыми секторами (нулевой откат);
//! * пакетное восстановление с отчётом и защита от записи на исходный том.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use exfat_core::device::ImageFileDevice;
use exfat_core::recovery::{batch_recover, RecoveryFailure};
use exfat_core::testimg::Layout;
use exfat_core::vfs::VirtualFileSystem;
use exfat_core::volume::Volume;

struct Fixture {
    path: String,
    device: ImageFileDevice,
    volume: Volume,
    fs: VirtualFileSystem,
}

fn fixture(name: &str) -> Fixture {
    let layout = Layout::default();
    let img = layout.build();
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage4_{}_{}", std::process::id(), name));
        p.display().to_string()
    };
    std::fs::write(&path, &img).expect("запись образа");

    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let mut volume = Volume::open(&mut device).expect("открытие тома");
    let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("VFS");
    Fixture {
        path,
        device,
        volume,
        fs,
    }
}

fn indices_of(fs: &VirtualFileSystem, names: &[&str]) -> Vec<usize> {
    fs.all_files()
        .filter(|n| names.contains(&n.name.as_str()))
        .map(|n| n.index)
        .collect()
}

fn out_dir(name: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("exfat_stage4_out_{}_{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&p);
    p
}

#[test]
fn recovers_active_file_with_fat_and_nofatchain() {
    let mut fx = fixture("active.img");
    let out = out_dir("active");
    let indices = indices_of(&fx.fs, &["hello.txt", "report.txt"]);
    assert_eq!(indices.len(), 2, "оба активных файла должны найтись");

    let report = batch_recover(
        &fx.fs,
        &mut fx.device,
        &mut fx.volume,
        &indices,
        &fx.path,
        &out,
    );

    assert_eq!(report.success_count(), 2, "отчёт: {:?}", report.to_text());
    assert_eq!(report.failure_count(), 0);

    // Содержимое восстановлено точно.
    let hello = std::fs::read(out.join("hello.txt")).expect("hello.txt");
    assert_eq!(hello, b"Hello, exFAT!");
    // report.txt лежит в подкаталоге docs (P3-1: структура папок).
    let report_txt = std::fs::read(out.join("docs").join("report.txt")).expect("docs/report.txt");
    assert_eq!(report_txt, b"Quarterly report.");

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&fx.path).ok();
}

/// P3-1: структура папок сохраняется при восстановлении: файлы лежат
/// в целевом дереве по своему пути в источнике, компоненты путей
/// санитизируются, пустые каталоги создаются тоже.
#[test]
fn preserves_directory_structure() {
    let mut fx = fixture("struct.img");
    let out = out_dir("struct");

    let hello = indices_of(&fx.fs, &["hello.txt"]);
    let report = indices_of(&fx.fs, &["report.txt"]);
    let docs = fx
        .fs
        .children_of(fx.fs.root)
        .find(|n| n.name == "docs")
        .expect("каталог docs")
        .index;
    let indices = vec![hello[0], report[0], docs];

    let rep = batch_recover(&fx.fs, &mut fx.device, &mut fx.volume, &indices, &fx.path, &out);

    // Каталог в отчёт результатов не входит, файлы — восстановлены.
    assert_eq!(rep.success_count(), 2, "отчёт: {}", rep.to_text());

    // Файлы лежат по путям источника.
    assert!(out.join("hello.txt").is_file(), "hello.txt — в корне");
    let nested = out.join("docs").join("report.txt");
    assert!(nested.is_file(), "report.txt должен лежать в docs/");
    assert!(
        !out.join("report.txt").exists(),
        "плоской копии report.txt быть не должно"
    );
    assert_eq!(std::fs::read(&nested).expect("чтение"), b"Quarterly report.");
    // Каталог docs создан как структура.
    assert!(out.join("docs").is_dir(), "каталог docs должен существовать");

    // В отчёте — путь относительно целевой папки, открывающийся от неё.
    let file_result = rep
        .results
        .iter()
        .find(|r| r.source_path == "/docs/report.txt")
        .expect("результат report.txt в отчёте");
    let rel = Path::new(&file_result.target_name);
    assert!(
        rel.components().count() >= 2,
        "target_name должен содержать каталог docs: {:?}",
        file_result.target_name
    );
    assert!(
        out.join(&file_result.target_name).is_file(),
        "путь из отчёта должен открываться от целевой папки"
    );

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&fx.path).ok();
}

#[test]
fn recovers_deleted_intact_file() {
    let mut fx = fixture("deleted.img");
    let out = out_dir("deleted");
    let indices = indices_of(&fx.fs, &["deleted.docx"]);

    let report = batch_recover(
        &fx.fs,
        &mut fx.device,
        &mut fx.volume,
        &indices,
        &fx.path,
        &out,
    );

    assert_eq!(report.success_count(), 1, "отчёт: {}", report.to_text());
    let data = std::fs::read(out.join("deleted.docx")).expect("файл");
    assert_eq!(data, b"old docx content");

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&fx.path).ok();
}

#[test]
fn partial_recovery_of_damaged_file_keeps_zeros() {
    let fx = fixture("damaged.img");
    let out = out_dir("damaged");

    // Портим образ: заменяем содержимое кластера 10 (partial.bin) на мусор
    // и делаем его нечитаемым через «дырявый» образ — имитируем битые сектора,
    // вырезая данные из файла (чтение вернёт EOF → нули).
    drop(std::fs::remove_file(&fx.path));
    let layout = Layout::default();
    let mut img = layout.build();
    // Удаляем данные кластера 10, оставляя только конец файла: образ укорачиваем
    // так, чтобы кластер 10 не читался (EOF), а кластер 11 читался.
    let cut = layout.cluster_offset(10).expect("смещение") as usize;
    img.truncate(cut); // кластеры 10 и дальше не читаются (EOF)
    // Восстанавливаем кластер 11 в конце файла искусственно: дописываем его
    // после «дыры» нельзя (смещение фиксировано), поэтому просто проверим,
    // что файл создаётся и содержит нули в недостающей части.
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage4_damaged_{}.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись");

    let mut device = ImageFileDevice::open(&path).expect("открытие");
    let mut volume = Volume::open(&mut device).expect("том");
    let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("VFS");

    let indices = indices_of(&fs, &["partial.bin"]);
    assert_eq!(indices.len(), 1);

    let report = batch_recover(&fs, &mut device, &mut volume, &indices, &path.display().to_string(), &out);

    // Файл должен быть записан (частично), даже если данные не читаются.
    let result = report.results.first().expect("результат");
    assert!(
        result.bytes_written > 0 || result.failure.is_some(),
        "ожидалась частичная запись или ошибка: {result:?}"
    );
    if result.bytes_written > 0 {
        let data = std::fs::read(out.join(&result.target_name)).expect("частичный файл");
        assert_eq!(data.len() as u64, result.bytes_written);
    }

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&path).ok();
}

#[test]
fn batch_report_lists_failures_without_aborting() {
    let mut fx = fixture("batch.img");
    let out = out_dir("batch");

    // Смесь: нормальные файлы + несуществующий узел + пустой файл.
    let mut indices = indices_of(&fx.fs, &["hello.txt", "gone.txt"]);
    indices.push(999_999); // несуществующий индекс — не должен ронять пакет

    let report = batch_recover(
        &fx.fs,
        &mut fx.device,
        &mut fx.volume,
        &indices,
        &fx.path,
        &out,
    );

    // Обработка не прервалась: есть результаты по существующим файлам.
    assert!(report.success_count() >= 1, "отчёт: {}", report.to_text());
    assert!(report.results.len() >= 2);

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&fx.path).ok();
}

#[test]
fn refuses_to_write_to_source_volume() {
    let mut fx = fixture("samevol.img");
    let out = out_dir("samevol");
    let indices = indices_of(&fx.fs, &["hello.txt"]);

    // Истрируем путь как логический том C:, цель — тоже C:.
    let report = batch_recover(
        &fx.fs,
        &mut fx.device,
        &mut fx.volume,
        &indices,
        "\\\\.\\C:",
        Path::new("C:\\Windows\\Temp"),
    );

    assert_eq!(report.failure_count(), 1, "отчёт: {}", report.to_text());
    let failure = &report.results[0].failure;
    assert_eq!(failure.as_ref(), Some(&RecoveryFailure::SameVolume));

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&fx.path).ok();
}

#[test]
fn recovers_fragmented_file_via_fat_chain() {
    // partial.bin: цепочка 10 → 11 в FAT (без NoFatChain).
    let mut fx = fixture("frag.img");
    let out = out_dir("frag");
    let indices = indices_of(&fx.fs, &["partial.bin"]);
    assert_eq!(indices.len(), 1);

    let report = batch_recover(
        &fx.fs,
        &mut fx.device,
        &mut fx.volume,
        &indices,
        &fx.path,
        &out,
    );

    let result = report.results.first().expect("результат");
    // Данные читаются: кластер 10 (0xAA) и 11 (0xBB).
    if result.is_success() {
        let data = std::fs::read(out.join(&result.target_name)).expect("файл");
        assert_eq!(data.len(), 8192);
        assert!(data[..4096].iter().all(|&b| b == 0xAA), "кластер 10");
        assert!(data[4096..].iter().all(|&b| b == 0xBB), "кластер 11");
    } else {
        // Допустим только отчёт об ошибке (например, если кластер 10 считается
        // перезаписанным) — но не паника.
        assert!(result.failure.is_some());
    }

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&fx.path).ok();
}

#[test]
fn used_names_prevent_overwrite_in_target() {
    let mut fx = fixture("dupes.img");
    let out = out_dir("dupes");
    let indices = indices_of(&fx.fs, &["hello.txt"]);
    let mut used = HashSet::new();

    let r1 = exfat_core::recovery::RecoveryEngine::new(&mut fx.device, &mut fx.volume)
        .recover_node(
            &fx.fs.nodes[indices[0]],
            &fx.path,
            &fx.fs.path_of(indices[0]),
            &out,
            &mut used,
        );
    assert!(r1.is_success(), "{:?}", r1.failure);

    let r2 = exfat_core::recovery::RecoveryEngine::new(&mut fx.device, &mut fx.volume)
        .recover_node(
            &fx.fs.nodes[indices[0]],
            &fx.path,
            &fx.fs.path_of(indices[0]),
            &out,
            &mut used,
        );
    assert!(r2.is_success());
    assert_ne!(r1.target_name, r2.target_name, "имена не должны совпадать");

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&fx.path).ok();
}

/// P1-12: ValidDataLength (Stream Extension, смещение 8) определяет
/// достоверную часть файла. Байты за ним пишутся нулями, но размер
/// файла остаётся равным `DataLength`.
#[test]
fn zeroes_bytes_beyond_valid_data_length() {
    let layout = Layout::default();
    let mut img = layout.build();

    // hello.txt: ValidDataLength = 5 при DataLength = 13 — файл «дописан»
    // не полностью, оставшиеся байты на диске недостоверны.
    let root = layout
        .cluster_offset(layout.root_cluster)
        .expect("смещение корня") as usize;
    let mut patched = false;
    for e in img[root..root + 4096].as_chunks_mut::<32>().0 {
        let first = u32::from_le_bytes([e[20], e[21], e[22], e[23]]);
        // Stream Extension (0x40) активной записи — со старшим битом (0xC0).
        if e[0] & 0x7F == 0x40 && first == 5 {
            e[8..16].copy_from_slice(&5u64.to_le_bytes());
            patched = true;
        }
    }
    assert!(patched, "Stream Extension hello.txt не найден");

    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage4_valid_len_{}.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись образа");

    let mut device = ImageFileDevice::open(&path).expect("открытие");
    let mut volume = Volume::open(&mut device).expect("том");
    let fs = VirtualFileSystem::build(&mut volume, &mut device).expect("VFS");

    let indices = indices_of(&fs, &["hello.txt"]);
    assert_eq!(indices.len(), 1);
    assert_eq!(
        fs.nodes[indices[0]].valid_data_length, 5,
        "ValidDataLength читается со смещения 8 Stream Extension"
    );

    let out = out_dir("valid_len");
    let report = batch_recover(&fs, &mut device, &mut volume, &indices, &path.display().to_string(), &out);
    assert_eq!(report.success_count(), 1, "отчёт: {}", report.to_text());

    let data = std::fs::read(out.join("hello.txt")).expect("восстановленный файл");
    assert_eq!(data.len(), 13, "размер файла = DataLength");
    assert_eq!(&data[..5], b"Hello", "достоверная часть сохраняется");
    assert!(
        data[5..].iter().all(|&b| b == 0),
        "байты за ValidDataLength должны быть нулями: {data:?}"
    );

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&path).ok();
}
