//! Этап 6 (acceptance): Raw Carving и полировка.
//!
//! * поиск JPEG/PNG/PDF/ZIP по сигнатурам в свободных кластерах;
//! * вывод найденного в виртуальную папку `$CarvedFiles`;
//! * восстановление карвинг-файла с проверкой содержимого;
//! * адаптивный размер чанка чтения для больших томов.

use exfat_core::carve::{carve_free_space, carve_free_space_limited, CarveKind};
use exfat_core::device::{BlockDevice, ImageFileDevice};
use exfat_core::error::{IoError, IoResult};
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

/// Открыть модифицированный образ для карвинга без построения дерева.
fn open_image(img: &[u8], name: &str) -> (String, ImageFileDevice, Volume) {
    let path = {
        let mut p = std::env::temp_dir();
        p.push(format!("exfat_stage6_{}_{}", std::process::id(), name));
        p.display().to_string()
    };
    std::fs::write(&path, img).expect("запись образа");

    let mut device = ImageFileDevice::open(&path).expect("открытие образа");
    let volume = Volume::open(&mut device).expect("открытие тома");
    (path, device, volume)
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

/// Устройство, отказывающее читать заданные диапазоны смещений.
struct FailingDevice {
    inner: ImageFileDevice,
    fail: Vec<(u64, u64)>,
}

impl BlockDevice for FailingDevice {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> IoResult<usize> {
        let end = offset.saturating_add(buf.len() as u64);
        if self.fail.iter().any(|&(s, e)| offset < e && s < end) {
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

/// P0-5: чтение прогона частями не должно пропускать его остаток —
/// сигнатура в 100-м свободном кластере должна быть найдена.
#[test]
fn carve_finds_signature_in_100th_free_cluster() {
    let layout = Layout::default();
    let mut img = layout.build();

    // Свободные кластеры — по битам Allocation Bitmap (бит N = кластер N + 2).
    let bitmap_off = layout
        .cluster_offset(layout.bitmap_cluster)
        .expect("смещение bitmap") as usize;
    let free: Vec<u32> = (2..layout.cluster_count)
        .filter(|&c| {
            let bit = (c - 2) as usize;
            img[bitmap_off + bit / 8] & (1u8 << (bit % 8)) == 0
        })
        .collect();
    assert!(free.len() >= 100, "свободных кластеров: {}", free.len());
    let target = free[99];

    let png = testimg::fake_png();
    let off = layout
        .cluster_offset(target)
        .expect("смещение целевого кластера") as usize;
    img[off..off + png.len()].copy_from_slice(&png);

    let (path, mut device, volume) = open_image(&img, "carve100.img");
    let report = carve_free_space(&mut device, &volume, &mut |_, _| {}).expect("карвинг");

    let found = report
        .files
        .iter()
        .find(|f| f.first_cluster == target)
        .unwrap_or_else(|| {
            panic!(
                "сигнатура в 100-м свободном кластере {target} не найдена: {:?}",
                report.files
            )
        });
    assert_eq!(found.kind, CarveKind::Png);
    assert!(!found.truncated);

    std::fs::remove_file(&path).ok();
}

/// P1-8: допустимый диапазон кластеров — `2..=cluster_count + 1`:
/// файл в последнем кластере кластерной кучи должен находиться.
#[test]
fn carve_finds_file_in_last_cluster_of_heap() {
    let layout = Layout::default();
    let mut img = layout.build();
    let last = layout.cluster_count + 1;

    let png = testimg::fake_png();
    let off = layout.cluster_offset(last).expect("смещение последнего кластера") as usize;
    img[off..off + png.len()].copy_from_slice(&png);

    let (path, mut device, volume) = open_image(&img, "carve_last.img");
    let report = carve_free_space(&mut device, &volume, &mut |_, _| {}).expect("карвинг");

    let found = report
        .files
        .iter()
        .find(|f| f.first_cluster == last)
        .unwrap_or_else(|| {
            panic!("файл в последнем кластере {last} не найден: {:?}", report.files)
        });
    assert_eq!(found.kind, CarveKind::Png);
    assert!(!found.truncated);

    std::fs::remove_file(&path).ok();
}

/// P1-8: файл, упирающийся в край кучи, в допустимом диапазоне —
/// проверка границ в `carve_into` не отбрасывает его как несуществующий.
#[test]
fn carved_file_at_heap_edge_is_intact() {
    let layout = Layout::default();
    let mut img = layout.build();
    // PNG в предпоследнем кластере: first + span = cluster_count + 1.
    let target = layout.cluster_count;

    let png = testimg::fake_png();
    let off = layout.cluster_offset(target).expect("смещение кластера") as usize;
    img[off..off + png.len()].copy_from_slice(&png);

    let (path, mut device, mut volume) = open_image(&img, "carve_edge.img");
    let mut fs = VirtualFileSystem::build(&mut volume, &mut device).expect("VFS");
    fs.carve_into(&mut device, &volume, &mut |_, _| {})
        .expect("carve_into");

    let carved = fs
        .nodes
        .iter()
        .find(|n| n.is_directory && n.name == CARVED_FILES_DIR)
        .expect("$CarvedFiles");
    let node = fs
        .children_of(carved.index)
        .find(|n| n.first_cluster == target)
        .unwrap_or_else(|| panic!("карвинг-файл в кластере {target} не найден"));
    assert_eq!(
        node.status,
        exfat_core::vfs::RecoveryStatus::Intact,
        "край кучи — валидный диапазон, файл цел"
    );

    std::fs::remove_file(&path).ok();
}

/// P0-5: файл, пересекающий границу пачки (64 кластера), дочитывается
/// по свободным кластерам до маркера конца.
#[test]
fn carve_reads_file_longer_than_64_clusters() {
    let layout = Layout::default();
    let mut img = layout.build();

    // PNG из 100 кластеров: подпись в кластере 19 (первый свободный
    // кластер большого прогона), маркер IEND — в кластере 118.
    let start = 19u32;
    let end = 118u32;
    let sig = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let off = layout
        .cluster_offset(start)
        .expect("смещение начала файла") as usize;
    img[off..off + sig.len()].copy_from_slice(&sig);
    let mark = layout
        .cluster_offset(end)
        .expect("смещение конца файла") as usize;
    img[mark..mark + 4].copy_from_slice(b"IEND");
    img[mark + 4..mark + 8].copy_from_slice(&[0xAE, 0x42, 0x60, 0x82]);

    let (path, mut device, volume) = open_image(&img, "carve_long.img");
    let report = carve_free_space(&mut device, &volume, &mut |_, _| {}).expect("карвинг");

    let found = report
        .files
        .iter()
        .find(|f| f.first_cluster == start)
        .unwrap_or_else(|| panic!("файл из 100 кластеров не найден: {:?}", report.files));
    assert!(
        !found.truncated,
        "маркер конца за границей пачки должен быть найден"
    );
    // IEND начинается в 100-м кластере файла: (118 - 19) * 4096 + 4 + 4.
    let expected = (end - start) as u64 * testimg::CLUSTER_SIZE as u64 + 8;
    assert_eq!(found.data_length, expected);

    std::fs::remove_file(&path).ok();
}

/// P0-5: ошибка чтения одного кластера не должна пропускать весь прогон —
/// сигнатура после сбойного кластера в той же пачке находится.
#[test]
fn carve_continues_after_single_cluster_read_error() {
    let layout = Layout::default();
    let mut img = layout.build();

    // JPEG в кластере 60 — после сбойного кластера 50 в том же пачке.
    let jpeg = testimg::fake_jpeg();
    let off = layout
        .cluster_offset(60)
        .expect("смещение кластера 60") as usize;
    img[off..off + jpeg.len()].copy_from_slice(&jpeg);

    let (path, device, volume) = open_image(&img, "carve_err.img");
    let fail_start = layout
        .cluster_offset(50)
        .expect("смещение кластера 50");
    let mut faulty = FailingDevice {
        inner: device,
        fail: vec![(fail_start, fail_start + testimg::CLUSTER_SIZE as u64)],
    };

    let report = carve_free_space(&mut faulty, &volume, &mut |_, _| {}).expect("карвинг");

    assert!(
        report.files.iter().any(|f| f.first_cluster == 60),
        "ошибка чтения кластера 50 не должна пропускать прогон: {:?}",
        report.files
    );

    std::fs::remove_file(&path).ok();
}

/// P3-3: OOXML-контейнеры различаются по именам записей ZIP — карвинг
/// именует файл `.docx`/`.xlsx`, а не `.zip`.
#[test]
fn carving_distinguishes_ooxml_containers() {
    let layout = Layout::default();
    let mut img = layout.build();

    // Свободные кластеры 21 (docx) и 22 (xlsx): сигнатура PK в обоих.
    let docx = testimg::fake_ooxml("word/document.xml");
    let xlsx = testimg::fake_ooxml("xl/workbook.xml");
    let docx_off = layout.cluster_offset(21).expect("смещение 21") as usize;
    let xlsx_off = layout.cluster_offset(22).expect("смещение 22") as usize;
    img[docx_off..docx_off + docx.len()].copy_from_slice(&docx);
    img[xlsx_off..xlsx_off + xlsx.len()].copy_from_slice(&xlsx);

    let (path, mut device, volume) = open_image(&img, "carve_ooxml.img");
    let report = carve_free_space(&mut device, &volume, &mut |_, _| {}).expect("карвинг");

    let docx_file = report
        .files
        .iter()
        .find(|f| f.first_cluster == 21)
        .unwrap_or_else(|| panic!("docx в кластере 21 не найден: {:?}", report.files));
    assert_eq!(docx_file.kind, CarveKind::Zip);
    assert!(docx_file.name.ends_with(".docx"), "имя: {}", docx_file.name);
    assert!(!docx_file.truncated);
    assert_eq!(docx_file.data_length, docx.len() as u64);

    let xlsx_file = report
        .files
        .iter()
        .find(|f| f.first_cluster == 22)
        .unwrap_or_else(|| panic!("xlsx в кластере 22 не найден: {:?}", report.files));
    assert!(xlsx_file.name.ends_with(".xlsx"), "имя: {}", xlsx_file.name);
    assert_eq!(xlsx_file.data_length, xlsx.len() as u64);

    std::fs::remove_file(&path).ok();
}

/// P0-5: лимит проверенного объёма сохраняется, и достижение лимита
/// показывается в отчёте.
#[test]
fn carve_reports_scan_limit_reached() {
    let img = Layout::default().build();
    let (path, mut device, volume) = open_image(&img, "carve_limit.img");

    // Лимит меньше объёма свободного места тома (~1 МиБ): сканирование
    // останавливается досрочно, факт остановки попадает в отчёт.
    let limit = 64 * 1024u64;
    let report =
        carve_free_space_limited(&mut device, &volume, limit, &mut |_, _| {}).expect("карвинг");

    assert!(
        report.scan_limit_reached,
        "достигнутый лимит должен быть показан в отчёте"
    );
    assert!(
        report.bytes_scanned >= limit,
        "прочитано меньше лимита: {} < {limit}",
        report.bytes_scanned
    );
    // Сигнатуры до лимита найдены.
    assert!(report.files.iter().any(|f| f.kind == CarveKind::Jpeg));
    assert!(report.files.iter().any(|f| f.kind == CarveKind::Png));

    std::fs::remove_file(&path).ok();
}
