//! Диагностика: почему не открываются тома/диски (коды Win32-ошибок).

use exfat_core::device::{volume_disk_numbers, BlockDevice, WindowsVolumeDevice};

fn main() {
    for letter in *b"CDE" {
        let path = format!("\\\\.\\{}:", letter as char);
        match WindowsVolumeDevice::open(&path) {
            Ok(dev) => println!("{path}: OK, sector {}, size {}", dev.sector_size(), dev.total_size()),
            Err(e) => println!("{path}: {e}"),
        }
        // Связь «том → физический диск»: нужна для дедупликации в scan_system.
        println!(
            "   volume disks: {:?}",
            volume_disk_numbers(&path)
        );
    }
    for i in 0..3 {
        let path = format!("\\\\.\\PhysicalDrive{i}");
        match WindowsVolumeDevice::open(&path) {
            Ok(dev) => println!("{path}: OK, sector {}, size {}", dev.sector_size(), dev.total_size()),
            Err(e) => println!("{path}: {e}"),
        }
    }
}
