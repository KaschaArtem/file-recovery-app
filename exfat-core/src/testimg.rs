//! Конструктор синтетических exFAT-образов для тестов и отладки.
//!
//! Полностью соответствует спецификации Microsoft exFAT (VBR, Main/Backup Boot
//! Regions, контрольная сумма, FAT, Allocation Bitmap, Up-case Table, корневой
//! каталог), поэтому позволяет проверять парсер без реальных носителей и без
//! прав администратора.
//!
//! Модуль входит в библиотеку только как вспомогательный инструмент для
//! тестов/демонстрации; в продакшен-коде восстановления он не используется.

/// Размер сектора тестового образа.
pub const SECTOR_SIZE: usize = 512;
/// Секторов на кластер (кластер = 4 КиБ).
pub const SECTORS_PER_CLUSTER: usize = 8;
/// Размер кластера тестового образа.
pub const CLUSTER_SIZE: usize = SECTOR_SIZE * SECTORS_PER_CLUSTER;

/// Геометрия и раскладка тестового образа.
#[derive(Debug, Clone)]
pub struct Layout {
    pub cluster_count: u32,
    pub fat_offset: u32,
    pub fat_length: u32,
    pub cluster_heap_offset: u32,
    pub bitmap_cluster: u32,
    pub upcase_cluster: u32,
    pub root_cluster: u32,
    pub volume_serial: u32,
    pub volume_label: String,
    /// Первый сектор тома на диске: `0` — «superfloppy» (без таблицы
    /// разделов), иначе — LBA раздела в MBR (как у настоящей флешки).
    pub partition_lba: u32,
}

impl Default for Layout {
    fn default() -> Self {
        // Раскладка (в секторах, от начала раздела):
        //   0..12   Main Boot Region (VBR + 9 Extended + OEM + Checksum)
        //   12..24  Backup Boot Region
        //   24..27  FAT (3 сектора = 1536 байт = 384 записи)
        //   27..    Кластерная куча (256 кластеров по 8 секторов)
        // Диск разделён: сектор 0 — MBR, раздел начинается с LBA 2048.
        Layout {
            cluster_count: 256,
            fat_offset: 24,
            fat_length: 3,
            cluster_heap_offset: 27,
            bitmap_cluster: 2,
            upcase_cluster: 3,
            root_cluster: 4,
            volume_serial: 0x1234_5678,
            volume_label: "TESTVOL".to_string(),
            partition_lba: 2048,
        }
    }
}

impl Layout {
    /// Общее число секторов тома.
    pub fn total_sectors(&self) -> u64 {
        self.cluster_heap_offset as u64 + self.cluster_count as u64 * SECTORS_PER_CLUSTER as u64
    }

    /// Общий размер файла образа в байтах (MBR-сектор + раздел тома).
    pub fn total_bytes(&self) -> u64 {
        (self.partition_lba as u64 + self.total_sectors()) * SECTOR_SIZE as u64
    }

    /// Байтовое смещение кластера в файле образа (абсолютное).
    pub fn cluster_offset(&self, cluster: u32) -> Option<u64> {
        if cluster < 2 {
            return None;
        }
        let base = self.partition_lba as u64 * SECTOR_SIZE as u64;
        let heap = self.cluster_heap_offset as u64 * SECTOR_SIZE as u64;
        Some(base + heap + (cluster as u64 - 2) * CLUSTER_SIZE as u64)
    }

    /// Собрать полный образ тома.
    pub fn build(&self) -> Vec<u8> {
        // MBR-диск: сектор 0 — таблица разделов, том начинается с partition_lba.
        let base = self.partition_lba as usize * SECTOR_SIZE;
        let mut img = vec![0u8; self.total_bytes() as usize];
        if self.partition_lba > 0 {
            img[..SECTOR_SIZE].copy_from_slice(&self.build_mbr());
        }

        // 1. Main Boot Region тома: сектор 0 (относительно раздела) — VBR.
        let boot = self.build_boot_sector();
        img[base..base + SECTOR_SIZE].copy_from_slice(&boot);

        // 2. Extended Boot Sectors 1..9 (подпись 0xAA550000 в конце каждого).
        for sector in 1..10u32 {
            let start = base + sector as usize * SECTOR_SIZE;
            img[start + 0x1FC..start + 0x200].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
        }
        // Сектор 10 (OEM Parameters) остаётся нулевым — OEM-параметров нет.

        // 3. Сектор 11 — контрольная сумма Boot Region: по спецификации она
        //    повторяется на весь сектор (128 копий по 4 байта).
        let checksum = boot_checksum(&img[base..base + 11 * SECTOR_SIZE]);
        let csum_start = base + 11 * SECTOR_SIZE;
        for word in img[csum_start..csum_start + SECTOR_SIZE].as_chunks_mut::<4>().0 {
            word.copy_from_slice(&checksum.to_le_bytes());
        }

        // 4. Backup Boot Region — копия секторов 0..12 тома.
        let main: Vec<u8> = img[base..base + 12 * SECTOR_SIZE].to_vec();
        img[base + 12 * SECTOR_SIZE..base + 24 * SECTOR_SIZE].copy_from_slice(&main);

        // 5. FAT.
        let fat_start = base + self.fat_offset as usize * SECTOR_SIZE;
        let fat = &mut img[fat_start..fat_start + self.fat_length as usize * SECTOR_SIZE];
        // Спецификация: FAT[0] = 0xFFFFFFF8, FAT[1] = 0xFFFFFFFF.
        fat[0..4].copy_from_slice(&0xFFFF_FFF8u32.to_le_bytes());
        fat[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // Системные кластеры и однокластерные файлы — концы цепочек (EOC).
        for cluster in [
            self.bitmap_cluster,
            self.upcase_cluster,
            self.root_cluster,
            5,  // hello.txt
            6,  // deleted.docx
            7,  // каталог docs/
            8,  // docs/report.txt
            9,  // gone.txt
            11, // конец цепочки partial.bin
            12, // потерявшаяся цепочка (кандидат в $LostFiles)
            17, // deep1.txt (данные в каталоге multi)
            18, // deep2.txt
            // Кластеры 15 и 16 (каталог multi, NoFatChain) намеренно
            // остаются с НУЛЕВЫМИ FAT-записями: их содержимое читается
            // только последовательно (см. P0-3).
        ] {
            let idx = cluster as usize * 4;
            if idx + 4 <= fat.len() {
                fat[idx..idx + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            }
        }
        // partial.bin: фрагментированная цепочка 10 -> 11.
        let idx10 = 10usize * 4;
        if idx10 + 4 <= fat.len() {
            fat[idx10..idx10 + 4].copy_from_slice(&11u32.to_le_bytes());
        }

        // 6. Allocation Bitmap (кластер 2). По спецификации бит N карты
        //    соответствует кластеру N + 2 (кластеры 0 и 1 зарезервированы
        //    и картой не покрываются) — так же читает Linux
        //    (CLUSTER_TO_BITMAP_ENT = clu - 2).
        //    Заняты: 2 (bitmap), 3 (upcase), 4 (root), 5 (hello.txt),
        //            7 (docs), 8 (report.txt), 9 (gone.txt — данные затёрты),
        //            10 (partial.bin), 15..18 (каталог multi + deep1/deep2).
        //    Свободны: 6 (deleted.docx), 11 (хвост partial), 12 (orphan),
        //              13, 14 (кандидаты Raw Carving).
        if let Some(off) = self.cluster_offset(self.bitmap_cluster) {
            let off = off as usize;
            // Бит (кластер - 2): кластеры 2..9 → биты 0..7 (байт 0),
            // свободен только кластер 6 → бит 4 = 0.
            img[off] = 0b1110_1111; // кластеры 2..9:   свободен только 6
            // Кластеры 10..17: заняты 10, 15, 16, 17 (байты 1: биты 0,5,6,7);
            // свободны 11 (хвост partial), 12 (orphan), 13, 14 (carving).
            img[off + 1] = 0b1110_0001;
            // Кластер 18 (данные deep2.txt) — бит 0 второго байта.
            img[off + 2] = 0b0000_0001;
        }

        // 7. Up-case Table (кластер 3): 128 ASCII-символов + контрольная сумма.
        if let Some(off) = self.cluster_offset(self.upcase_cluster) {
            let table = build_upcase_table();
            let off = off as usize;
            img[off..off + table.len() * 2].copy_from_slice(
                &table.iter().flat_map(|u| u.to_le_bytes()).collect::<Vec<u8>>(),
            );
        }

        // 8. Корневой каталог (кластер 4), каталог docs (кластер 7) и
        //    NoFatChain-каталог multi (кластеры 15..16).
        if let Some(off) = self.cluster_offset(self.root_cluster) {
            let entries = self.build_root_entries();
            let off = off as usize;
            let end = (off + entries.len()).min(img.len());
            img[off..end].copy_from_slice(&entries[..end - off]);
        }
        if let Some(off) = self.cluster_offset(7) {
            let entries = Layout::build_docs_entries();
            let off = off as usize;
            let end = (off + entries.len()).min(img.len());
            img[off..end].copy_from_slice(&entries[..end - off]);
        }
        // Кластеры 15 и 16 идут в куче подряд — пишем одним куском.
        if let Some(off) = self.cluster_offset(15) {
            let entries = Layout::build_multi_entries();
            let off = off as usize;
            let end = (off + entries.len()).min(img.len());
            img[off..end].copy_from_slice(&entries[..end - off]);
        }

        // 9. Данные файлов.
        for (cluster, data) in file_payloads(self) {
            if let Some(off) = self.cluster_offset(cluster) {
                let off = off as usize;
                let end = (off + data.len()).min(img.len());
                img[off..end].copy_from_slice(&data[..end - off]);
            }
        }

        img
    }

    /// Main Boot Sector (512 байт).
    fn build_boot_sector(&self) -> [u8; SECTOR_SIZE] {
        let mut vbr = [0u8; SECTOR_SIZE];
        // JumpBoot
        vbr[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        // FileSystemName = "EXFAT   "
        vbr[0x03..0x0B].copy_from_slice(crate::boot::EXFAT_SIGNATURE);
        // PartitionOffset = смещение раздела в секторах (0 — superfloppy)
        vbr[0x40..0x48].copy_from_slice(&(self.partition_lba as u64).to_le_bytes());
        // VolumeLength
        vbr[0x48..0x50].copy_from_slice(&self.total_sectors().to_le_bytes());
        // FatOffset / FatLength
        vbr[0x50..0x54].copy_from_slice(&self.fat_offset.to_le_bytes());
        vbr[0x54..0x58].copy_from_slice(&self.fat_length.to_le_bytes());
        // ClusterHeapOffset / ClusterCount
        vbr[0x58..0x5C].copy_from_slice(&self.cluster_heap_offset.to_le_bytes());
        vbr[0x5C..0x60].copy_from_slice(&self.cluster_count.to_le_bytes());
        // FirstClusterOfRootDirectory
        vbr[0x60..0x64].copy_from_slice(&self.root_cluster.to_le_bytes());
        // VolumeSerialNumber
        vbr[0x64..0x68].copy_from_slice(&self.volume_serial.to_le_bytes());
        // FileSystemRevision = 1.00
        vbr[0x68..0x6A].copy_from_slice(&0x0100u16.to_le_bytes());
        // VolumeFlags = 0
        vbr[0x6A..0x6C].copy_from_slice(&0u16.to_le_bytes());
        // BytesPerSectorShift = 9, SectorsPerClusterShift = 3
        vbr[0x6C] = 9;
        vbr[0x6D] = 3;
        // NumberOfFats = 1, DriveSelect = 0x80, PercentInUse = 0xFF (неизвестно)
        vbr[0x6E] = 1;
        vbr[0x6F] = 0x80;
        vbr[0x70] = 0xFF;
        // BootSignature
        vbr[0x1FE..0x200].copy_from_slice(&0xAA55u16.to_le_bytes());
        vbr
    }

    /// Main Boot Record: сектор 0 диска с одной записью раздела.
    ///
    /// Так размечены настоящие флешки — раздел типа `0x07` (exFAT/NTFS)
    /// начинается с [`Self::partition_lba`]. CHS-поля заполняются заглушкой
    /// `0xFE 0xFF 0xFF` (LBA вне старой CHS-геометрии), ОС используют LBA.
    fn build_mbr(&self) -> [u8; SECTOR_SIZE] {
        let mut mbr = [0u8; SECTOR_SIZE];
        let start = self.partition_lba;
        let count = self.total_sectors().min(u32::MAX as u64) as u32;

        // Запись раздела 0 (смещение 446).
        mbr[446] = 0x80; // активный
        mbr[447..450].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // CHS начала
        mbr[450] = 0x07; // тип: exFAT / NTFS
        mbr[451..454].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // CHS конца
        mbr[454..458].copy_from_slice(&start.to_le_bytes()); // LBA начала
        mbr[458..462].copy_from_slice(&count.to_le_bytes()); // число секторов

        // Подпись MBR.
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        mbr
    }

    /// Записи корневого каталога: метка тома, битовая карта, up-case, файлы.
    ///
    /// Структура тестового дерева:
    /// ```text
    /// / (root, кластер 4)
    /// ├── hello.txt        (активный, кластер 5, NoFatChain)
    /// ├── docs/            (каталог, кластер 7)
    /// │   └── report.txt   (активный, кластер 8)
    /// ├── multi/           (NoFatChain-каталог, кластеры 15..16, FAT нулевой)
    /// │   ├── f00..f39.dat, longname_padding_*.dat  (заполнители 1-го кластера)
    /// │   ├── deep1.txt    (активный, кластер 17 — запись во 2-м кластере)
    /// │   └── deep2.txt    (активный, кластер 18)
    /// ├── deleted.docx     (удалённый, кластер 6 — свободен → Intact)
    /// ├── gone.txt         (удалённый, кластер 9 — занят → Overwritten)
    /// ├── partial.bin      (удалённый, цепочка 10→11 — частично занят → Partial)
    /// └── старый🎵.txt     (удалённый, кластер 19 — свободен → Intact;
    ///                       имя с эмодзи = суррогатная пара UTF-16)
    /// ```
    fn build_root_entries(&self) -> Vec<u8> {
        let mut out = Vec::new();

        // 0x83 — Volume Label.
        let mut label = [0u8; 32];
        label[0] = 0x83;
        let utf16: Vec<u16> = self.volume_label.encode_utf16().collect();
        label[1] = utf16.len().min(11) as u8; // CharacterCount
        for (i, ch) in utf16.iter().take(11).enumerate() {
            label[2 + i * 2..4 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }
        out.extend_from_slice(&label);

        // 0x81 — Allocation Bitmap.
        let mut bitmap = [0u8; 32];
        bitmap[0] = 0x81;
        bitmap[20..24].copy_from_slice(&self.bitmap_cluster.to_le_bytes());
        let bitmap_len = (self.cluster_count as u64).div_ceil(8);
        bitmap[24..32].copy_from_slice(&bitmap_len.to_le_bytes());
        out.extend_from_slice(&bitmap);

        // 0x82 — Up-case Table.
        let mut upcase = [0u8; 32];
        upcase[0] = 0x82;
        upcase[20..24].copy_from_slice(&self.upcase_cluster.to_le_bytes());
        let upcase_len = (build_upcase_table().len() * 2) as u64;
        upcase[24..32].copy_from_slice(&upcase_len.to_le_bytes());
        out.extend_from_slice(&upcase);

        // Активный файл "hello.txt" (кластер 5, данные "Hello, exFAT!").
        out.extend_from_slice(&file_entry_set(
            "hello.txt",
            0x20, // ARCHIVE
            Some((5u32, b"Hello, exFAT!".len() as u64)),
        ));

        // Каталог "docs" (кластер 7, атрибут DIRECTORY).
        out.extend_from_slice(&file_entry_set("docs", 0x10, Some((7u32, CLUSTER_SIZE as u64))));

        // Каталог "multi" (кластеры 15 и 16, NoFatChain): его FAT-записи
        // намеренно нулевые — содержимое читается только последовательно
        // (см. P0-3: чтение NoFatChain-каталогов в vfs::walk).
        out.extend_from_slice(&file_entry_set(
            "multi",
            0x10,
            Some((15u32, CLUSTER_SIZE as u64 * 2)),
        ));

        // Удалённые файлы: старший бит типа записи сброшен (0x85 → 0x05).
        let mut deleted = file_entry_set(
            "deleted.docx",
            0x20,
            Some((6u32, b"old docx content".len() as u64)),
        );
        mark_deleted(&mut deleted);
        out.extend_from_slice(&deleted);

        let mut gone = file_entry_set("gone.txt", 0x20, Some((9u32, 1024)));
        mark_deleted(&mut gone);
        out.extend_from_slice(&gone);

        // partial.bin: фрагментированная цепочка 10 → 11 (без NoFatChain).
        let mut partial = file_entry_set("partial.bin", 0x20, Some((10u32, CLUSTER_SIZE as u64 * 2)));
        // Снимаем флаг NoFatChain: цепочка хранится в FAT.
        partial[32 + 1] &= !0x02;
        // Флаг изменился после расчёта контрольной суммы в file_entry_set —
        // пересчитываем по байтам «до удаления» (биты 0x80 ещё установлены),
        // иначе набор на диске не сойдётся (P1-16).
        let sum = entry_set_checksum(&partial);
        partial[2..4].copy_from_slice(&sum.to_le_bytes());
        mark_deleted(&mut partial);
        out.extend_from_slice(&partial);

        // Имя с эмодзи: символ вне BMP (U+1F3B5) кодируется суррогатной
        // парой из двух UTF-16 единиц — имя должно собраться целиком.
        // Кластер 19 свободен в bitmap → файл восстанавливается (Intact).
        let mut emoji = file_entry_set(
            "старый🎵.txt",
            0x20,
            Some((19u32, EMOJI_CONTENT.len() as u64)),
        );
        mark_deleted(&mut emoji);
        out.extend_from_slice(&emoji);

        out
    }

    /// Содержимое каталога `docs` (кластер 7): файл report.txt (кластер 8).
    pub fn build_docs_entries() -> Vec<u8> {
        file_entry_set("report.txt", 0x20, Some((8u32, b"Quarterly report.".len() as u64)))
    }

    /// Содержимое NoFatChain-каталога `multi` (кластеры 15 и 16).
    ///
    /// Первый кластер заполнен записями ровно под завязку: 40 наборов с
    /// коротким именем (3 записи × 32 = 96 байт) и 2 набора с длинным
    /// именем (4 записи × 32 = 128 байт) — 40 × 96 + 2 × 128 = 4096 байт.
    /// Записи deep1.txt и deep2.txt лежат в начале второго кластера:
    /// чтение только первого кластера их не находит.
    pub fn build_multi_entries() -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..40u8 {
            out.extend_from_slice(&file_entry_set(&format!("f{i:02}.dat"), 0x20, None));
        }
        // Имя из 23 символов → File + Stream + 2 Name = 4 записи = 128 байт.
        for i in 0..2u8 {
            out.extend_from_slice(&file_entry_set(
                &format!("longname_padding_{i:02}.dat"),
                0x20,
                None,
            ));
        }
        debug_assert_eq!(out.len(), CLUSTER_SIZE, "первый кластер должен быть заполнен под завязку");

        out.extend_from_slice(&file_entry_set(
            "deep1.txt",
            0x20,
            Some((17u32, DEEP1_CONTENT.len() as u64)),
        ));
        out.extend_from_slice(&file_entry_set(
            "deep2.txt",
            0x20,
            Some((18u32, DEEP2_CONTENT.len() as u64)),
        ));
        out
    }
}

/// Данные `deep1.txt` (кластер 17, запись — во втором кластере каталога).
const DEEP1_CONTENT: &[u8] = b"Deep file number one.";
/// Данные `deep2.txt` (кластер 18, запись — во втором кластере каталога).
const DEEP2_CONTENT: &[u8] = b"Deep file number two.";
/// Данные удалённого файла с эмодзи в имени (кластер 19, свободен в bitmap).
const EMOJI_CONTENT: &[u8] = b"Emoji name survived the delete.";

/// Данные кластеров файлов тестового образа.
pub fn file_payloads(_layout: &Layout) -> Vec<(u32, Vec<u8>)> {
    vec![
        // hello.txt — активный файл.
        (5, b"Hello, exFAT!".to_vec()),
        // deleted.docx — удалённый, кластер свободен в bitmap (Intact).
        (6, b"old docx content".to_vec()),
        // docs/report.txt — активный файл в подкаталоге.
        (8, b"Quarterly report.".to_vec()),
        // gone.txt — удалённый, кластер 9 занят чужими данными (Overwritten).
        (9, b"NEW DATA OVERWROTE THIS FILE!!!".to_vec()),
        // partial.bin — цепочка 10 → 11: кластер 10 занят, 11 свободен.
        (10, vec![0xAAu8; CLUSTER_SIZE]),
        (11, vec![0xBBu8; CLUSTER_SIZE]),
        // Кластер 12 — «потерявшаяся» цепочка (не упоминается в каталогах).
        (12, b"orphaned chain data".to_vec()),
        // Данные файлов каталога multi (записи — во втором кластере каталога).
        (17, DEEP1_CONTENT.to_vec()),
        (18, DEEP2_CONTENT.to_vec()),
        // Удалённый файл с эмодзи в имени: кластер 19 свободен в Bitmap.
        (19, EMOJI_CONTENT.to_vec()),
        // Кластеры 13 и 14 свободны в Bitmap, но содержат сигнатуры форматов —
        // кандидаты для Raw Carving (этап 6).
        (13, fake_jpeg()),
        (14, fake_png()),
    ]
}

/// Мини-JPEG: сигнатура + «данные» + маркер EOI.
pub fn fake_jpeg() -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    out.extend_from_slice(b"JFIF\0\0\0\0");
    out.extend_from_slice(&[0x5A; 96]); // имитация потока сканирования
    out.extend_from_slice(&[0xFF, 0xD9]); // End Of Image
    out
}

/// Мини-PNG: сигнатура + «чанк» + маркер IEND.
pub fn fake_png() -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D]); // длина IHDR
    out.extend_from_slice(b"IHDR");
    out.extend_from_slice(&[0x77; 20]);
    out.extend_from_slice(b"IEND");
    out.extend_from_slice(&[0xAE, 0x42, 0x60, 0x82]);
    out
}

/// Мини-ZIP (stored, без сжатия): локальные заголовки, central directory
/// и EOCD. CRC-32 записей не заполняется — парсер карвинга его не проверяет.
///
/// Используется тестами P3-3: различение OOXML-контейнеров (docx/xlsx)
/// по именам записей архива.
pub fn fake_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    let mut offsets = Vec::new();

    // Локальные заголовки + данные записей.
    for (name, data) in entries {
        offsets.push(out.len() as u32);
        out.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04]); // сигнатура
        out.extend_from_slice(&20u16.to_le_bytes()); // версия
        out.extend_from_slice(&0u16.to_le_bytes()); // флаги
        out.extend_from_slice(&0u16.to_le_bytes()); // метод: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // время
        out.extend_from_slice(&0x2115u16.to_le_bytes()); // дата
        out.extend_from_slice(&0u32.to_le_bytes()); // crc32
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
    }

    // Central directory (46 байт + имя на запись).
    let cd_offset = out.len() as u32;
    for ((name, data), offset) in entries.iter().zip(&offsets) {
        cd.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02]); // сигнатура
        cd.extend_from_slice(&20u16.to_le_bytes()); // версия made by
        cd.extend_from_slice(&20u16.to_le_bytes()); // версия needed
        cd.extend_from_slice(&0u16.to_le_bytes()); // флаги
        cd.extend_from_slice(&0u16.to_le_bytes()); // метод
        cd.extend_from_slice(&0u16.to_le_bytes()); // время
        cd.extend_from_slice(&0x2115u16.to_le_bytes()); // дата
        cd.extend_from_slice(&0u32.to_le_bytes()); // crc32
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
        cd.extend_from_slice(&0u16.to_le_bytes()); // внутр. атрибуты
        cd.extend_from_slice(&0u32.to_le_bytes()); // внеш. атрибуты
        cd.extend_from_slice(&offset.to_le_bytes()); // смещение локального заголовка
        cd.extend_from_slice(name.as_bytes());
    }
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // End Of Central Directory (22 байта).
    out.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06]); // сигнатура
    out.extend_from_slice(&0u16.to_le_bytes()); // диск
    out.extend_from_slice(&0u16.to_le_bytes()); // диск CD
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // длина комментария
    out
}

/// Мини-OOXML-контейнер: `[Content_Types].xml` + главная часть документа
/// (`word/document.xml` для docx, `xl/workbook.xml` для xlsx).
pub fn fake_ooxml(main_part: &str) -> Vec<u8> {
    fake_zip(&[
        ("[Content_Types].xml", b"<Types/>"),
        (main_part, b"<doc/>"),
    ])
}

/// Обернуть raw-образ диска в формат **fixed VHD** (Microsoft VHD Image Format).
///
/// Windows нативно монтирует VHD через Проводник (ПКМ → «Смонтировать»)
/// и показывает его как обычный диск с таблицей разделов; формат raw `.img`
/// проводником не поддерживается. Файл = данные образа + футер 512 байт.
pub fn wrap_vhd(raw: &[u8]) -> Vec<u8> {
    const FOOTER_SIZE: usize = 512;
    let size = raw.len() as u64;
    let mut footer = [0u8; FOOTER_SIZE];

    // Cookie
    footer[0..8].copy_from_slice(b"conectix");
    // Features: бит 1 обязан быть установлен.
    footer[8..12].copy_from_slice(&2u32.to_be_bytes());
    // File Format Version = 1.0
    footer[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    // Data Offset: у fixed-диска — все единицы.
    footer[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
    // Timestamp: секунды, отсчитанные от 2000-01-01 UTC.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let vhd_time = now.saturating_sub(946_684_800) as u32;
    footer[24..28].copy_from_slice(&vhd_time.to_be_bytes());
    // Creator Application = "win ", Creator Version = 1.0, Host OS = "Win ".
    footer[28..32].copy_from_slice(b"win ");
    footer[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    footer[36..40].copy_from_slice(b"Win ");
    // Original Size / Current Size — размер данных без футера.
    footer[40..48].copy_from_slice(&size.to_be_bytes());
    footer[48..56].copy_from_slice(&size.to_be_bytes());
    // Disk Geometry (CHS): heads = 16, sectors per track = 63.
    let sectors = size / 512;
    let cylinders = if sectors > 65_535 * 16 * 63 {
        65_535u16
    } else {
        (sectors / (16 * 63)) as u16
    };
    let geometry = ((cylinders as u32) << 16) | (16u32 << 8) | 63u32;
    footer[56..60].copy_from_slice(&geometry.to_be_bytes());
    // Disk Type = 0x00000002 — fixed.
    footer[60..64].copy_from_slice(&2u32.to_be_bytes());
    // UUID: детерминированная, выводится из содержимого образа.
    let h1 = fnv1a(raw, 0xcbf2_9ce4_8422_2325);
    let h2 = fnv1a(raw, 0x9e37_79b9_7f4a_7c15);
    footer[68..76].copy_from_slice(&h1.to_be_bytes());
    footer[76..84].copy_from_slice(&h2.to_be_bytes());
    // Checksum: инверсия суммы всех байтов футера (поле считается нулём).
    let mut sum = 0u32;
    for byte in footer {
        sum = sum.wrapping_add(byte as u32);
    }
    footer[64..68].copy_from_slice(&(!sum).to_be_bytes());
    // Saved State = 0, остальное — резерв под нулями.

    let mut out = Vec::with_capacity(raw.len() + FOOTER_SIZE);
    out.extend_from_slice(raw);
    out.extend_from_slice(&footer);
    out
}

/// Обернуть образ диска в **GPT** (GUID Partition Table): protective MBR
/// (сектор 0), заголовок GPT (сектор 1) и таблица записей (секторы 2..34)
/// с одним разделом Microsoft Basic Data, начинающимся с `partition_lba`.
///
/// Тестовая заготовка P3-2: на таком диске MBR не содержит записей типа
/// exFAT — том находится только через LBA из GPT. Требования к образу:
/// `partition_lba >= 34` (таблица из 128 записей по 128 байт занимает
/// секторы 2..33) и `partition_lba` не за концом образа.
pub fn wrap_gpt(image: &mut [u8], partition_lba: u32) {
    const ENTRY_COUNT: usize = 128;
    const ENTRY_SIZE: usize = 128;
    const ENTRIES_LBA: usize = 2;
    let total_sectors = image.len() as u64 / SECTOR_SIZE as u64;

    // Protective MBR: один раздел типа 0xEE на весь диск (UEFI).
    let mut mbr = [0u8; SECTOR_SIZE];
    let count = (total_sectors - 1).min(u32::MAX as u64) as u32;
    mbr[450] = 0xEE; // тип раздела
    mbr[454..458].copy_from_slice(&1u32.to_le_bytes()); // первый LBA
    mbr[458..462].copy_from_slice(&count.to_le_bytes()); // число секторов
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    image[..SECTOR_SIZE].copy_from_slice(&mbr);

    // Таблица записей в секторах 2..33: запись 0 — Basic Data с разделом
    // на partition_lba, остальные свободны (нулевой тип).
    let entries_start = ENTRIES_LBA * SECTOR_SIZE;
    let entries_len = ENTRY_COUNT * ENTRY_SIZE;
    image[entries_start..entries_start + entries_len].fill(0);
    let entry = &mut image[entries_start..entries_start + ENTRY_SIZE];
    entry[0..16].copy_from_slice(&crate::gpt::BASIC_DATA_GUID);
    entry[16..32].copy_from_slice(&[0x5A; 16]); // уникальный GUID (заглушка)
    entry[32..40].copy_from_slice(&(partition_lba as u64).to_le_bytes());
    entry[40..48].copy_from_slice(&(total_sectors - 1).to_le_bytes());
    for (i, unit) in "exFAT".encode_utf16().enumerate() {
        entry[56 + i * 2..58 + i * 2].copy_from_slice(&unit.to_le_bytes());
    }
    let entries_crc = crate::gpt::crc32(&image[entries_start..entries_start + entries_len]);

    // Заголовок GPT в секторе 1: 92 байта из 512, остальное ноль.
    let mut header = [0u8; 92];
    header[0..8].copy_from_slice(b"EFI PART");
    header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // ревизия 1.0
    header[12..16].copy_from_slice(&92u32.to_le_bytes()); // размер заголовка
    // header[16..20] — CRC заголовка, считается ниже (поле равно нулю).
    header[24..32].copy_from_slice(&1u64.to_le_bytes()); // текущий LBA = 1
    header[32..40].copy_from_slice(&(total_sectors - 1).to_le_bytes()); // backup LBA
    header[40..48].copy_from_slice(&34u64.to_le_bytes()); // первый usable LBA
    header[48..56].copy_from_slice(&(total_sectors - 34).to_le_bytes()); // последний usable
    header[56..72].copy_from_slice(&[0x77; 16]); // GUID диска
    header[72..80].copy_from_slice(&(ENTRIES_LBA as u64).to_le_bytes());
    header[80..84].copy_from_slice(&(ENTRY_COUNT as u32).to_le_bytes());
    header[84..88].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
    header[88..92].copy_from_slice(&entries_crc.to_le_bytes());
    let header_crc = crate::gpt::crc32(&header);
    header[16..20].copy_from_slice(&header_crc.to_le_bytes());
    image[SECTOR_SIZE..SECTOR_SIZE + 92].copy_from_slice(&header);
}

/// Хеш FNV-1a (для детерминированного UUID в футере VHD).
fn fnv1a(data: &[u8], seed: u64) -> u64 {
    let mut hash = seed;
    for byte in data {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Собрать набор записей каталога для одного файла:
/// File Entry (0x85) + Stream Extension (0xC0) + File Name Entry (0xC1).
pub fn file_entry_set(name: &str, attributes: u16, content: Option<(u32, u64)>) -> Vec<u8> {
    let name_utf16: Vec<u16> = name.encode_utf16().collect();
    let name_len = name_utf16.len().min(255) as u8;
    let name_entries = name_len.div_ceil(15) as usize;

    // Первичная запись File (0x85). SecondaryCount считает ТОЛЬКО вторичные
    // записи (Stream + Name) — сама File первичная. Раньше здесь был лишний
    // +1: драйвер брал набор из `SecondaryCount + 1` записей, в него
    // попадала первичная запись следующего файла, валидация типа падала и
    // Windows/отображал смонтированный том как полностью пустой.
    let mut file = [0u8; 32];
    file[0] = 0x85;
    file[1] = (1 + name_entries) as u8; // SecondaryCount
    file[4..6].copy_from_slice(&attributes.to_le_bytes());

    // Stream Extension.
    let mut stream = [0u8; 32];
    stream[0] = 0xC0;
    stream[1] = 0x01; // GeneralSecondaryFlags: AllocationPossible
    stream[3] = name_len;
    // NameHash @4: контрольная сумма UTF-16LE-байтов имени в верхнем
    // регистре. Драйвер сравнивает его ДО сравнения имён при поиске файла
    // по пути — без него файл на смонтированном томе не открывается.
    stream[4..6].copy_from_slice(&name_hash(name).to_le_bytes());
    let (first_cluster, data_length) = content.unwrap_or((0, 0));
    if content.is_some() {
        stream[1] |= 0x02; // NoFatChain: данные лежат последовательно
    }
    // Смещения по спецификации exFAT: ValidDataLength @8 (u64),
    // FirstCluster @20 (u32), DataLength @24 (u64).
    stream[8..16].copy_from_slice(&data_length.to_le_bytes());
    stream[20..24].copy_from_slice(&first_cluster.to_le_bytes());
    stream[24..32].copy_from_slice(&data_length.to_le_bytes());

    // File Name Entries (по 15 UTF-16 символов в каждой).
    let mut names = Vec::new();
    for chunk in name_utf16.chunks(15) {
        let mut entry = [0u8; 32];
        entry[0] = 0xC1;
        for (i, ch) in chunk.iter().enumerate() {
            entry[2 + i * 2..4 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }
        names.extend_from_slice(&entry);
    }

    // Checksum набора записей (File + Stream + Name), байты 2..4 File Entry
    // пропускаются (в них сам checksum).
    let mut set = Vec::new();
    set.extend_from_slice(&file);
    set.extend_from_slice(&stream);
    set.extend_from_slice(&names);
    let checksum = entry_set_checksum(&set);
    file[2..4].copy_from_slice(&checksum.to_le_bytes());
    set[..32].copy_from_slice(&file);

    // Для удалённых файлов старший бит каждого типа записи сброшен.
    set
}

/// Удалённый вариант набора записей: старший бит типа сброшен
/// (0x85 -> 0x05, 0xC0 -> 0x40, 0xC1 -> 0x41).
///
/// Контрольная сумма при этом НЕ пересчитывается: Windows при удалении
/// файла сбрасывает бит, не трогая EntrySetChecksum — проверено на дампе
/// реального тома (4 из 4 удалённых наборов сходятся только с возвратом
/// бита 0x80). Сумма, посчитанная в [`file_entry_set`] до сброса бита,
/// и есть та, что останется на диске.
pub fn mark_deleted(set: &mut [u8]) {
    for entry in set.chunks_mut(32) {
        if let Some(first) = entry.first_mut() {
            *first &= 0x7F;
        }
    }
}

/// Контрольная сумма набора записей каталога (спецификация exFAT).
pub fn entry_set_checksum(set: &[u8]) -> u16 {
    let mut sum: u16 = 0;
    for (i, byte) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue; // поле Checksum самой записи не участвует
        }
        sum = sum.rotate_right(1);
        sum = sum.wrapping_add(*byte as u16);
    }
    sum
}

/// NameHash поля Stream Extension: 16-битная контрольная сумма UTF-16LE
/// байтов имени **в верхнем регистре**, без пропусков, старт 0.
///
/// Ровно так драйверы считают хеш перед сравнением имён (Linux:
/// `exfat_calc_chksum16(upname, len, 0, CS_DEFAULT)`), поэтому запись
/// без него не находится по имени на смонтированном томе.
pub fn name_hash(name: &str) -> u16 {
    let mut sum: u16 = 0;
    for unit in name.encode_utf16().map(upcase_utf16) {
        for byte in unit.to_le_bytes() {
            sum = sum.rotate_right(1);
            sum = sum.wrapping_add(byte as u16);
        }
    }
    sum
}

/// ASCII-upcase UTF-16-кода — соответствует таблице [`build_upcase_table`]
/// (a-z → A-Z, остальное без изменений).
fn upcase_utf16(unit: u16) -> u16 {
    if (0x61..=0x7A).contains(&unit) {
        unit - 0x20
    } else {
        unit
    }
}

/// Контрольная сумма Main Boot Region.
///
/// Делегирует в [`crate::boot::boot_checksum`], чтобы генератор образов и
/// парсер тома гарантированно использовали один и тот же алгоритм.
pub fn boot_checksum(region: &[u8]) -> u32 {
    crate::boot::boot_checksum(region)
}

/// Таблица регистронезависимого сравнения для ASCII (128 символов).
///
/// `table[c] = uppercase(c)` — контрольной суммы в начале таблицы в exFAT нет.
pub fn build_upcase_table() -> Vec<u16> {
    let mut table: Vec<u16> = (0..128u16).collect();
    for ch in b'a'..=b'z' {
        table[ch as usize] = (ch - 0x20) as u16;
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot::BootSector;

    #[test]
    fn built_image_has_valid_boot_sector() {
        let layout = Layout::default();
        let img = layout.build();
        assert_eq!(img.len() as u64, layout.total_bytes());
        let base = layout.partition_lba as usize * SECTOR_SIZE;

        let boot = BootSector::parse(&img[base..base + 512]).expect("VBR тестового образа валиден");
        assert_eq!(boot.bytes_per_sector(), 512);
        assert_eq!(boot.cluster_size() as usize, CLUSTER_SIZE);
        assert_eq!(boot.volume_serial_number, layout.volume_serial);
        assert_eq!(boot.volume_length, layout.total_sectors());
        assert_eq!(boot.cluster_count, layout.cluster_count);
        assert_eq!(boot.first_cluster_of_root_directory, layout.root_cluster);
        assert_eq!(boot.fat_offset, layout.fat_offset);
        assert_eq!(boot.partition_offset, layout.partition_lba as u64);
    }

    #[test]
    fn image_starts_with_mbr_partition_table() {
        // Настоящая флешка разделена: сектор 0 — MBR с активным exFAT-разделом.
        let layout = Layout::default();
        let img = layout.build();

        assert_eq!(img[510], 0x55);
        assert_eq!(img[511], 0xAA);
        assert_eq!(img[446], 0x80, "раздел должен быть активным");
        assert_eq!(img[450], 0x07, "тип exFAT/NTFS");
        let lba = u32::from_le_bytes([img[454], img[455], img[456], img[457]]);
        assert_eq!(lba, layout.partition_lba);
        let count = u32::from_le_bytes([img[458], img[459], img[460], img[461]]);
        assert_eq!(count as u64, layout.total_sectors());

        // VBR лежит в первом секторе раздела, а не в секторе 0.
        let sig0 = &img[3..11];
        assert_ne!(sig0, crate::boot::EXFAT_SIGNATURE, "сектор 0 — MBR, а не VBR");
        let base = layout.partition_lba as usize * SECTOR_SIZE;
        assert_eq!(&img[base + 3..base + 11], crate::boot::EXFAT_SIGNATURE);
    }

    #[test]
    fn superfloppy_layout_has_vbr_at_zero() {
        // Образ без таблицы разделов: VBR сразу в секторе 0.
        let layout = Layout {
            partition_lba: 0,
            ..Layout::default()
        };
        let img = layout.build();
        assert_eq!(
            &img[3..11],
            crate::boot::EXFAT_SIGNATURE,
            "superfloppy: VBR в секторе 0"
        );
        let boot = BootSector::parse(&img[0..512]).expect("VBR валиден");
        assert_eq!(boot.partition_offset, 0);
        assert_eq!(boot.base_sector, 0);
    }

    #[test]
    fn boot_checksum_repeats_across_whole_sector_11() {
        // Спецификация exFAT: checksum повторяется на весь 11-й сектор
        // (128 копий по 4 байта) — именно так его проверяет blkid.
        let layout = Layout::default();
        let img = layout.build();
        let base = layout.partition_lba as usize * SECTOR_SIZE;
        let expected = boot_checksum(&img[base..base + 11 * SECTOR_SIZE]);
        let sector11 = &img[base + 11 * SECTOR_SIZE..base + 12 * SECTOR_SIZE];
        for (i, word) in sector11.as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(
                u32::from_le_bytes(*word),
                expected,
                "копия №{i} в секторе 11 не совпала"
            );
        }
    }

    #[test]
    fn backup_boot_region_copies_main() {
        let layout = Layout::default();
        let img = layout.build();
        let base = layout.partition_lba as usize * SECTOR_SIZE;
        assert_eq!(
            &img[base..base + 12 * SECTOR_SIZE],
            &img[base + 12 * SECTOR_SIZE..base + 24 * SECTOR_SIZE]
        );
    }

    #[test]
    fn vhd_footer_is_valid() {
        let layout = Layout::default();
        let raw = layout.build();
        let vhd = wrap_vhd(&raw);
        assert_eq!(vhd.len(), raw.len() + 512, "fixed VHD = данные + футер");

        let footer = &vhd[raw.len()..];
        let be32 = |o: usize| u32::from_be_bytes([footer[o], footer[o + 1], footer[o + 2], footer[o + 3]]);
        let be64 = |o: usize| {
            u64::from_be_bytes([
                footer[o], footer[o + 1], footer[o + 2], footer[o + 3], footer[o + 4],
                footer[o + 5], footer[o + 6], footer[o + 7],
            ])
        };

        assert_eq!(&footer[0..8], b"conectix", "Cookie");
        assert_eq!(be32(8), 2, "Features: бит 1 установлен");
        assert_eq!(be32(12), 0x0001_0000, "File Format Version 1.0");
        assert_eq!(be64(16), u64::MAX, "Data Offset = все единицы (fixed)");
        assert_eq!(be64(40), raw.len() as u64, "Original Size");
        assert_eq!(be64(48), raw.len() as u64, "Current Size");
        assert_eq!(be32(60), 2, "Disk Type = fixed");
        assert_eq!(footer[511], 0, "Saved State = 0");

        // Checksum: инверсия суммы всех байтов футера, поле считается нулём.
        let stored = be32(64);
        let mut sum = 0u32;
        for (i, byte) in footer.iter().enumerate() {
            if !(64..68).contains(&i) {
                sum = sum.wrapping_add(*byte as u32);
            }
        }
        assert_eq!(stored, !sum, "checksum футера должен сходиться");

        // Данные VHD идентичны raw-образу — MBR и раздел на месте.
        assert_eq!(&vhd[..raw.len()], &raw[..]);
        assert_eq!(vhd[510], 0x55);
        assert_eq!(vhd[511], 0xAA);
    }

    #[test]
    fn stream_entry_follows_spec_layout() {
        // Раскладка Stream Extension (0xC0): NameHash @4, ValidDataLength @8,
        // FirstCluster @20, DataLength @24 (спецификация exFAT).
        let set = file_entry_set("photo.jpg", 0x20, Some((42u32, 37_600)));
        let stream = &set[32..64];

        let name_hash_field = u16::from_le_bytes([stream[4], stream[5]]);
        assert_eq!(name_hash_field, name_hash("photo.jpg"));
        assert_eq!(u64::from_le_bytes(stream[8..16].try_into().unwrap()), 37_600);
        assert_eq!(u32::from_le_bytes(stream[20..24].try_into().unwrap()), 42);
        assert_eq!(u64::from_le_bytes(stream[24..32].try_into().unwrap()), 37_600);
    }

    #[test]
    fn secondary_count_counts_only_secondary_entries() {
        // File + Stream + 1 Name = 2 вторичные записи; File — первичная.
        // Лишний счётчик ломал монтирование: драйвер читал набор
        // «SecondaryCount + 1» записей и упирался в чужую первичную запись.
        let set = file_entry_set("hello.txt", 0x20, Some((5u32, 13)));
        assert_eq!(set[1], 2, "SecondaryCount = Stream + Name");
        assert_eq!(set.len() / 32 - 1, set[1] as usize);

        // Длинное имя (2 записи имени): 1 + 1 + 2 = 4 записи, 3 вторичные.
        let long = "abcdefghijklmnop"; // 16 символов → 2 записи имени
        let set = file_entry_set(long, 0x20, None);
        assert_eq!(set.len() / 32 - 1, set[1] as usize);
        assert_eq!(set[1], 3);
    }

    #[test]
    fn deleted_set_keeps_checksum_computed_before_bit_clear() {
        // Windows при удалении сбрасывает старший бит типа записи и НЕ
        // пересчитывает EntrySetChecksum (дамп тома: 4 из 4 удалённых
        // наборов сходятся только с возвращённым битом 0x80) — mark_deleted
        // обязан сохранять исходную сумму, посчитанную до сброса бита.
        for name in ["deleted.docx", "gone.txt", "partial.bin"] {
            let mut set = file_entry_set(name, 0x20, Some((9u32, 1024)));
            let before = u16::from_le_bytes([set[2], set[3]]);
            mark_deleted(&mut set);
            let stored = u16::from_le_bytes([set[2], set[3]]);
            assert_eq!(stored, before, "mark_deleted не должен менять checksum '{name}'");

            // Сходится именно с возвратом бита 0x80 (так проверяет движок).
            let mut restored = set.clone();
            for entry in restored.chunks_mut(32) {
                if let Some(first) = entry.first_mut() {
                    *first |= 0x80;
                }
            }
            assert_eq!(
                stored,
                entry_set_checksum(&restored),
                "checksum '{name}' должен сходиться с возвратом бита 0x80"
            );
            // А расчёт «как есть» (по байтам после сброса) — другой:
            // именно он и не должен совпадать с тем, что лежит на диске.
            assert_ne!(
                stored,
                entry_set_checksum(&set),
                "расчёт после сброса бита обязан расходиться для '{name}'"
            );
        }
    }

    #[test]
    fn name_hash_pins_spec_vectors() {
        // Ручной расчёт: 'A' = 0x41, UTF-16LE → байты 41 00.
        // h = ror(0)+0x41 = 0x0041; h = ror(0x0041)+0x00 = 0x8020.
        assert_eq!(name_hash("a"), 0x8020);
        // "ab" → байты 41 00 42 00: 0x0041 → 0x8020 → 0x4052 → 0x2029.
        assert_eq!(name_hash("ab"), 0x2029);
        // Хеш считается по верхнему регистру — регистр не важен.
        assert_eq!(name_hash("A"), name_hash("a"));
        assert_eq!(name_hash("HELLO.TXT"), name_hash("hello.txt"));
        // Пустое имя — нулевой хеш.
        assert_eq!(name_hash(""), 0);
    }
}
