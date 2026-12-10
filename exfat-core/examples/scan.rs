//! Консольный тест этапа 1: список дисков в системе, определение
//! exFAT-разделов и чтение первых байт VBR.
//!
//! Запуск:
//!   cargo run -p exfat-core --example scan
//!   cargo run -p exfat-core --example scan -- путь/к/образу.img

use exfat_core::scan;

fn main() {
    let image_path = std::env::args().nth(1);

    if let Some(path) = image_path {
        // Режим образа: безопасное тестирование без прав администратора.
        println!("=== Scanning image: {} ===\n", path);
        let candidate = scan::DeviceCandidate {
            path: path.clone(),
            kind: scan::DeviceKind::Image,
        };
        print_detected(&candidate);
        return;
    }

    println!("=== Scanning devices ===\n");
    println!("(no arguments — scanning disks; pass an image path as an argument)\n");

    let candidates = scan::enumerate_candidates();
    if candidates.is_empty() {
        println!("No devices found (missing privileges? Run as administrator).");
        return;
    }

    for candidate in &candidates {
        print_detected(candidate);
    }

    let exfat_count = scan::scan_system().iter().filter(|d| d.is_exfat).count();
    println!("\nTotal: exFAT devices found: {exfat_count}");
}

fn print_detected(candidate: &scan::DeviceCandidate) {
    match scan::detect(candidate) {
        Ok(dev) => {
            let status = if dev.is_exfat { "exFAT OK" } else { "not exFAT" };
            println!(
                "{:<30} [{:<15}] {:<10} sector {} B, cluster {} B, serial {:08X}, {}",
                candidate.path,
                candidate.kind.to_string(),
                status,
                dev.sector_size,
                dev.cluster_size,
                dev.serial_number,
                exfat_core::device::format_size(dev.total_size),
            );
            if dev.is_exfat {
                // Демонстрация чтения VBR: первые 16 байт сектора 0.
                if let Ok(mut device) = scan::open_device(candidate) {
                    let mut buf = [0u8; 16];
                    if device.read_at(0, &mut buf).is_ok() {
                        println!("   VBR[0..16]: {:02X?}", buf);
                    }
                }
            }
        }
        Err(e) => println!("{:<30} error: {e}", candidate.path),
    }
}
