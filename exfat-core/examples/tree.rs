//! Демонстрация построения VFS: дерево каталогов со статусами восстановления.
//!
//! Запуск: `cargo run -p exfat-core --example tree -- образ.img`

use exfat_core::device::ImageFileDevice;
use exfat_core::testimg::Layout;
use exfat_core::vfs::{RecoveryStatus, VirtualFileSystem};
use exfat_core::volume::Volume;

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| {
        // По умолчанию — сгенерировать демонстрационный образ во временной папке.
        let mut p = std::env::temp_dir();
        p.push("exfat_tree_demo.img");
        let img = Layout::default().build();
        std::fs::write(&p, &img).expect("write demo image");
        p.display().to_string()
    });

    println!("=== VFS: {path} ===\n");

    let mut device = match ImageFileDevice::open(&path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("failed to open image: {e}");
            return;
        }
    };
    let mut volume = match Volume::open(&mut device) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("failed to open volume: {e}");
            return;
        }
    };
    let mut fs = match VirtualFileSystem::build(&mut volume, &mut device) {
        Ok(fs) => fs,
        Err(e) => {
            eprintln!("failed to build the tree: {e}");
            return;
        }
    };

    // Raw Carving: ищем сигнатуры форматов в свободном пространстве.
    let mut carved = 0usize;
    match fs.carve_into(&mut device, &volume, &mut |_, _| {}) {
        Ok(n) => carved = n,
        Err(e) => eprintln!("carving skipped: {e}"),
    }

    if let Some(label) = &fs.volume_label {
        println!("Volume label: {label}");
    }
    println!(
        "Total nodes: {}, deleted: {}, carved: {}\n",
        fs.nodes.len(),
        fs.deleted_count(),
        carved
    );

    print_dir(&fs, fs.root, 0);

    let deleted = fs.deleted_count();
    println!("\nDeleted entries: {deleted}");
    if let Some(lost) = fs.lost_files {
        let count = fs.children_of(lost).count();
        println!("Lost chains in $LostFiles: {count}");
    }
}

fn print_dir(fs: &VirtualFileSystem, index: usize, depth: usize) {
    for node in fs.children_of(index) {
        let indent = "  ".repeat(depth);
        let kind = if node.is_directory { "[dir] " } else { "      " };
        let state = if node.deleted { " DELETED" } else { "" };
        let size = if node.is_directory {
            String::new()
        } else {
            format!(" {} B", node.data_length)
        };
        let status = match node.status {
            RecoveryStatus::Unknown if node.is_directory => String::new(),
            s => format!(" <{s}>"),
        };
        println!("{indent}{kind}{}{size}{state}{status}", node.name);
        if node.is_directory {
            print_dir(fs, node.index, depth + 1);
        }
    }
}
