//! Этап 6 (acceptance): Raw Carving и полировка.
//!
//! * поиск JPEG/PNG/PDF/ZIP по сигнатурам в свободных кластерах;
//! * вывод найденного в виртуальную папку `$CarvedFiles`;
//! * восстановление карвинг-файла с проверкой содержимого;
//! * адаптивный размер чанка чтения для больших томов.

use exfat_core::device::ImageFileDevice;
use exfat_core::recovery::batch_recover;
use exfat_core::testimg::{self, Layout};
use exfat_core::vfs::{VirtualFileSystem, CARVED_FILES_DIR};
use exfat_core::volume::Volume;

struct Fixture {
    path: String,
    device: ImageFileDevice,
    volume: Volume,
    fs: VirtualFileSystem,
}

fn fixture(name: &str) -> Fixture {
    let img = Layout::default().build();
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage6_{}_{}", std::process::id(), name));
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

#[test]
fn carving_finds_signatures_in_free_clusters() {
    let mut fx = fixture("carve.img");

    let mut calls = 0u32;
    let added = fx
        .fs
        .carve_into(&mut fx.device, &fx.volume, &mut |_, _| calls += 1)
        .expect("карвинг");

    assert_eq!(added, 2, "должны найтись JPEG и PNG");
    assert!(calls > 0, "должен поступать прогресс");

    let carved = fx
        .fs
        .nodes
        .iter()
        .find(|n| n.is_directory && n.name == CARVED_FILES_DIR)
        .expect("папка $CarvedFiles должна существовать");
    assert_eq!(carved.children.len(), 2);

    let names: Vec<&str> = fx
        .fs
        .children_of(carved.index)
        .map(|n| n.name.as_str())
        .collect();
    assert!(
        names.iter().any(|n| n.ends_with(".jpg")),
        "нет jpg: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.ends_with(".png")),
        "нет png: {names:?}"
    );

    // Все карвинг-файлы считаются целыми: они лежат в свободных кластерах.
    for node in fx.fs.children_of(carved.index) {
        assert_eq!(
            node.status,
            exfat_core::vfs::RecoveryStatus::Intact,
            "{} должен быть Intact",
            node.name
        );
        assert!(node.deleted);
        assert!(node.no_fat_chain);
    }

    std::fs::remove_file(&fx.path).ok();
}

#[test]
fn carved_files_are_recoverable_with_exact_content() {
    let mut fx = fixture("carve_recover.img");
    fx.fs
        .carve_into(&mut fx.device, &fx.volume, &mut |_, _| {})
        .expect("карвинг");

    let carved_dir = fx
        .fs
        .nodes
        .iter()
        .find(|n| n.is_directory && n.name == CARVED_FILES_DIR)
        .expect("$CarvedFiles")
        .index;

    let indices: Vec<usize> = fx.fs.children_of(carved_dir).map(|n| n.index).collect();
    assert_eq!(indices.len(), 2);

    let out = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage6_out_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    };

    let report = batch_recover(
        &fx.fs,
        &mut fx.device,
        &mut fx.volume,
        &indices,
        &fx.path,
        &out,
    );
    assert_eq!(
        report.success_count(),
        2,
        "отчёт: {}",
        report.to_text()
    );

    // Содержимое восстановленного JPEG совпадает с оригиналом.
    let jpg_name = report
        .results
        .iter()
        .find(|r| r.target_name.ends_with(".jpg"))
        .map(|r| r.target_name.clone())
        .expect("jpg в отчёте");
    let restored = std::fs::read(out.join(&jpg_name)).expect("чтение jpg");
    assert_eq!(restored, testimg::fake_jpeg(), "содержимое JPEG");

    let png_name = report
        .results
        .iter()
        .find(|r| r.target_name.ends_with(".png"))
        .map(|r| r.target_name.clone())
        .expect("png в отчёте");
    let restored = std::fs::read(out.join(&png_name)).expect("чтение png");
    assert_eq!(restored, testimg::fake_png(), "содержимое PNG");

    let _ = std::fs::remove_dir_all(&out);
    std::fs::remove_file(&fx.path).ok();
}

#[test]
fn carving_is_idempotent() {
    // Повторный запуск не создаёт дубликатов папки и файлов.
    let mut fx = fixture("carve_twice.img");
    let first = fx
        .fs
        .carve_into(&mut fx.device, &fx.volume, &mut |_, _| {})
        .expect("первый проход");
    let second = fx
        .fs
        .carve_into(&mut fx.device, &fx.volume, &mut |_, _| {})
        .expect("второй проход");
    assert_eq!(first, 2);
    assert_eq!(second, 2);

    let dirs: Vec<_> = fx
        .fs
        .nodes
        .iter()
        .filter(|n| n.is_directory && n.name == CARVED_FILES_DIR)
        .collect();
    assert_eq!(dirs.len(), 1, "папка $CarvedFiles должна быть одна");

    std::fs::remove_file(&fx.path).ok();
}

#[test]
fn no_carved_files_without_signatures() {
    // Образ, в котором сигнатуры вычищены.
    let layout = Layout::default();
    let mut img = layout.build();
    for cluster in [13u32, 14u32] {
        if let Some(offset) = layout.cluster_offset(cluster) {
            let offset = offset as usize;
            for byte in img[offset..offset + 64].iter_mut() {
                *byte = 0x00;
            }
        }
    }
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage6_nosig_{}.img", std::process::id()));
        p
    };
    std::fs::write(&path, &img).expect("запись");

    let mut device = ImageFileDevice::open(&path).expect("открытие");
    let mut volume = Volume::open(&mut device).expect("том");
    let mut fs = VirtualFileSystem::build(&mut volume, &mut device).expect("VFS");

    let added = fs
        .carve_into(&mut device, &volume, &mut |_, _| {})
        .expect("карвинг");
    assert_eq!(added, 0, "без сигнатур не должно быть находок");

    std::fs::remove_file(&path).ok();
}
