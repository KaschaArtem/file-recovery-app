//! Перечисление доступных носителей и проверка сигнатуры exFAT.
//!
//! Этап 1: получить список логических томов (`\\.\X:`) и физических дисков
//! (`\\.\PhysicalDriveN`), прочитать сектор 0 (VBR) и определить, является ли
//! раздел exFAT по сигнатуре `"EXFAT   "` (смещение `0x03`, 8 байт).

use std::collections::{HashMap, HashSet};

use crate::boot::{self, BootSector};
use crate::device::{volume_disk_numbers, BlockDevice, ImageFileDevice, WindowsVolumeDevice};
use crate::error::IoResult;

/// Тип носителя.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    /// Логический том (`\\.\C:`).
    LogicalVolume,
    /// Физический диск (`\\.\PhysicalDriveN`).
    PhysicalDrive,
    /// Файл-образ диска (`.img` / `.dd`).
    Image,
}

impl std::fmt::Display for DeviceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceKind::LogicalVolume => write!(f, "Logical volume"),
            DeviceKind::PhysicalDrive => write!(f, "Physical disk"),
            DeviceKind::Image => write!(f, "Disk image"),
        }
    }
}

/// Найденный носитель с результатом быстрой проверки на exFAT.
#[derive(Debug, Clone)]
pub struct DetectedDevice {
    pub path: String,
    pub kind: DeviceKind,
    /// Метка тома / краткое описание (заполняется, если VBR разобран).
    pub label: Option<String>,
    /// Общий размер в байтах (0 — неизвестно).
    pub total_size: u64,
    pub sector_size: u32,
    /// Размер кластера в байтах (0 — не exFAT / неизвестно).
    pub cluster_size: u32,
    pub serial_number: u32,
    pub is_exfat: bool,
}

/// Кандидат на открытие: просто путь + тип, ещё без чтения.
#[derive(Debug, Clone)]
pub struct DeviceCandidate {
    pub path: String,
    pub kind: DeviceKind,
}

/// Перечислить кандидатов: логические тома `C:`…`Z:` и физические диски
/// `PhysicalDrive0`…`PhysicalDrive15`.
///
/// Устройства, которые не удалось открыть (нет прав, снимок и т.п.),
/// просто не попадают в список — проверка происходит при открытии.
pub fn enumerate_candidates() -> Vec<DeviceCandidate> {
    let mut out = Vec::new();

    for letter in b'C'..=b'Z' {
        let path = format!("\\\\.\\{}:", letter as char);
        if WindowsVolumeDevice::open(&path).is_ok() {
            out.push(DeviceCandidate {
                path,
                kind: DeviceKind::LogicalVolume,
            });
        }
    }

    for index in 0..16 {
        let path = format!("\\\\.\\PhysicalDrive{index}");
        if WindowsVolumeDevice::open(&path).is_ok() {
            out.push(DeviceCandidate {
                path,
                kind: DeviceKind::PhysicalDrive,
            });
        }
    }

    out
}

/// Открыть кандидата и выполнить быстрое сканирование VBR.
pub fn detect(candidate: &DeviceCandidate) -> IoResult<DetectedDevice> {
    let mut device = open_device(candidate)?;
    probe(&mut device, candidate.path.clone(), candidate.kind)
}

/// Открыть кандидата как [`BlockDevice`].
pub fn open_device(candidate: &DeviceCandidate) -> IoResult<Box<dyn BlockDevice>> {
    match candidate.kind {
        DeviceKind::Image => Ok(Box::new(ImageFileDevice::open(&candidate.path)?)),
        _ => Ok(Box::new(WindowsVolumeDevice::open(&candidate.path)?)),
    }
}

/// Открыть файл-образ диска.
pub fn open_image(path: &str) -> IoResult<Box<dyn BlockDevice>> {
    Ok(Box::new(ImageFileDevice::open(path)?))
}

/// Прочитать сектор 0 и определить, является ли носитель exFAT.
///
/// Поддерживает и «superfloppy» (VBR в секторе 0), и диск с таблицей разделов
/// MBR — тогда VBR ищется в первом секторе каждого раздела.
pub fn probe(
    device: &mut Box<dyn BlockDevice>,
    path: String,
    kind: DeviceKind,
) -> IoResult<DetectedDevice> {
    let sector_size = device.sector_size().max(512);
    let mut sector0 = vec![0u8; sector_size as usize];
    let read = device.read_at(0, &mut sector0)?;

    let mut detected = DetectedDevice {
        path,
        kind,
        label: None,
        total_size: device.total_size(),
        sector_size: device.sector_size(),
        cluster_size: 0,
        serial_number: 0,
        is_exfat: false,
    };
    if read < boot::VBR_MIN_SIZE {
        return Ok(detected);
    }

    // Кандидаты: superfloppy (VBR в секторе 0) и разделы из MBR.
    let vbr_at_zero = BootSector::parse(&sector0).is_ok();
    for base in crate::mbr::volume_candidates(&sector0, vbr_at_zero) {
        let vbr: Vec<u8> = if base == 0 {
            sector0.clone()
        } else {
            let mut buf = vec![0u8; sector_size as usize];
            match device.read_at(base.saturating_mul(sector_size as u64), &mut buf) {
                Ok(n) if n >= boot::VBR_MIN_SIZE => buf,
                _ => continue,
            }
        };
        let boot_sector = match BootSector::parse(&vbr) {
            Ok(b) => b,
            Err(_) => continue,
        };

        detected.total_size = if boot_sector.volume_length > 0 {
            boot_sector
                .volume_length
                .saturating_mul(boot_sector.bytes_per_sector() as u64)
        } else {
            device.total_size()
        };
        detected.sector_size = boot_sector.bytes_per_sector();
        detected.cluster_size = boot_sector.cluster_size();
        detected.serial_number = boot_sector.volume_serial_number;
        // Метка тома хранится в записи 0x83 корневого каталога, а не в VBR —
        // она будет подтянута при разборе каталогов (см. `vfs`).
        detected.label = None;
        detected.is_exfat = true;
        return Ok(detected);
    }

    Ok(detected)
}

/// Полное сканирование системы: список кандидатов + определение exFAT.
///
/// Результат очищается от дубликатов одного носителя: логический том и его
/// физический диск описываются одной и той же флешкой, поэтому в списке
/// остаётся только одна запись (см. [`dedup_devices`]).
pub fn scan_system() -> Vec<DetectedDevice> {
    let mut devices: Vec<DetectedDevice> = enumerate_candidates()
        .iter()
        .filter_map(|candidate| detect(candidate).ok())
        .collect();

    // Связь «том → физический диск» одним IOCTL на том; при отказе запроса
    // (нет прав, нестандартный том) карта остаётся пустой и дедупликация
    // просто не применяется — список остаётся прежним.
    let volume_disks: HashMap<String, Vec<u32>> = devices
        .iter()
        .filter(|d| d.kind == DeviceKind::LogicalVolume)
        .map(|d| (d.path.clone(), volume_disk_numbers(&d.path)))
        .filter(|(_, disks)| !disks.is_empty())
        .collect();

    dedup_devices(&mut devices, &volume_disks);
    devices
}

/// Номер физического диска из пути `\\.\PhysicalDriveN`.
pub(crate) fn physical_drive_number(path: &str) -> Option<u32> {
    path.strip_prefix(r"\\.\PhysicalDrive")?.parse().ok()
}

/// Убрать дубликаты «логический том ↔ физический диск» одного носителя.
///
/// `volume_disks` — пути логических томов и номера их физических дисков
/// (см. [`volume_disk_numbers`]); тома, отсутствующие в карте, не трогаются.
///
/// Правила:
/// * если физический диск тома присутствует в списке, то скрывается **том** —
///   показываем диск целиком, он вместимее и не зависит от привязки букв;
/// * исключение: том exFAT на диске, который сам не распознан как exFAT
///   (например, GPT с защитным MBR) — остаётся **том**, а диск скрывается,
///   иначе пользователь не увидит работающий exFAT-носитель;
/// * том, не являющийся exFAT, скрывается всегда, даже если диск тоже не
///   распознан: битая/чужая запись нам не интересна.
fn dedup_devices(devices: &mut Vec<DetectedDevice>, volume_disks: &HashMap<String, Vec<u32>>) {
    // Индекс физического диска по его номеру.
    let physical: HashMap<u32, usize> = devices
        .iter()
        .enumerate()
        .filter(|(_, d)| d.kind == DeviceKind::PhysicalDrive)
        .filter_map(|(index, d)| physical_drive_number(&d.path).map(|n| (n, index)))
        .collect();

    let mut hidden: HashSet<String> = HashSet::new();

    for device in devices.iter() {
        if device.kind != DeviceKind::LogicalVolume {
            continue;
        }
        let Some(parent) = volume_disks
            .get(&device.path)
            .and_then(|disks| disks.iter().find_map(|n| physical.get(n)))
        else {
            continue;
        };

        if devices[*parent].is_exfat {
            // Диск сам по себе exFAT — показываем его, том избыточен.
            hidden.insert(device.path.clone());
        } else if device.is_exfat {
            // Том exFAT на «нераспознанном» диске (GPT) — показываем том.
            hidden.insert(devices[*parent].path.clone());
        } else {
            hidden.insert(device.path.clone());
        }
    }

    devices.retain(|d| !hidden.contains(&d.path));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detected(path: &str, kind: DeviceKind, is_exfat: bool) -> DetectedDevice {
        DetectedDevice {
            path: path.to_string(),
            kind,
            label: None,
            total_size: 0,
            sector_size: 512,
            cluster_size: 0,
            serial_number: 0,
            is_exfat,
        }
    }

    fn paths(devices: &[DetectedDevice]) -> Vec<&str> {
        devices.iter().map(|d| d.path.as_str()).collect()
    }

    #[test]
    fn physical_drive_number_parses_only_disk_paths() {
        assert_eq!(physical_drive_number(r"\\.\PhysicalDrive0"), Some(0));
        assert_eq!(physical_drive_number(r"\\.\PhysicalDrive12"), Some(12));
        assert_eq!(physical_drive_number(r"\\.\C:"), None);
        assert_eq!(physical_drive_number("PhysicalDrive3"), None);
        assert_eq!(physical_drive_number(r"\\.\PhysicalDriveX"), None);
    }

    /// exFAT-диск + его том: остаётся диск.
    #[test]
    fn hides_volume_when_parent_disk_is_exfat() {
        let mut devices = vec![
            detected(r"\\.\E:", DeviceKind::LogicalVolume, true),
            detected(r"\\.\PhysicalDrive3", DeviceKind::PhysicalDrive, true),
        ];
        let map = HashMap::from([(r"\\.\E:".to_string(), vec![3u32])]);

        dedup_devices(&mut devices, &map);
        assert_eq!(paths(&devices), vec![r"\\.\PhysicalDrive3"]);
    }

    /// Том exFAT на GPT-диске (диск не распознан): остаётся том.
    #[test]
    fn keeps_exfat_volume_and_hides_unrecognized_disk() {
        let mut devices = vec![
            detected(r"\\.\E:", DeviceKind::LogicalVolume, true),
            detected(r"\\.\PhysicalDrive3", DeviceKind::PhysicalDrive, false),
        ];
        let map = HashMap::from([(r"\\.\E:".to_string(), vec![3u32])]);

        dedup_devices(&mut devices, &map);
        assert_eq!(paths(&devices), vec![r"\\.\E:"]);
    }

    /// Не-exFAT-том на видимом диске скрывается всегда.
    #[test]
    fn hides_non_exfat_volume_on_visible_disk() {
        let mut devices = vec![
            detected(r"\\.\E:", DeviceKind::LogicalVolume, false),
            detected(r"\\.\PhysicalDrive3", DeviceKind::PhysicalDrive, false),
        ];
        let map = HashMap::from([(r"\\.\E:".to_string(), vec![3u32])]);

        dedup_devices(&mut devices, &map);
        assert_eq!(paths(&devices), vec![r"\\.\PhysicalDrive3"]);
    }

    /// Диска нет в списке — том остаётся (дедупликация неприменима).
    #[test]
    fn keeps_volume_when_disk_is_not_enumerated() {
        let mut devices = vec![
            detected(r"\\.\E:", DeviceKind::LogicalVolume, true),
            detected(r"\\.\C:", DeviceKind::LogicalVolume, true),
        ];
        let map = HashMap::from([
            (r"\\.\E:".to_string(), vec![7u32]), // диска 7 в списке нет
            (r"\\.\C:".to_string(), Vec::new()), // том не привязан к дискам
        ]);

        dedup_devices(&mut devices, &map);
        assert_eq!(paths(&devices), vec![r"\\.\E:", r"\\.\C:"]);
    }

    /// Несколько томов на одном exFAT-диске — скрываются все.
    #[test]
    fn hides_all_volumes_of_exfat_disk() {
        let mut devices = vec![
            detected(r"\\.\E:", DeviceKind::LogicalVolume, true),
            detected(r"\\.\F:", DeviceKind::LogicalVolume, false),
            detected(r"\\.\PhysicalDrive1", DeviceKind::PhysicalDrive, true),
        ];
        let map = HashMap::from([
            (r"\\.\E:".to_string(), vec![1u32]),
            (r"\\.\F:".to_string(), vec![1u32]),
        ]);

        dedup_devices(&mut devices, &map);
        assert_eq!(paths(&devices), vec![r"\\.\PhysicalDrive1"]);
    }

    /// Образы дисков дедупликации не подлежат.
    #[test]
    fn images_are_never_filtered() {
        let mut devices = vec![detected(
            r"C:\dump\demo.img",
            DeviceKind::Image,
            true,
        )];
        dedup_devices(&mut devices, &HashMap::new());
        assert_eq!(paths(&devices), vec![r"C:\dump\demo.img"]);
    }
}
