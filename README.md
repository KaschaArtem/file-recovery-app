# file-recovery-app

Инструмент восстановления файлов с носителей **exFAT** (строго read-only) для Windows 10/11 x86_64.

* **`exfat-core`** — ядро на Rust: разбор загрузочной области, FAT, Allocation Bitmap, Up-case Table, записей каталогов, VFS-дерево, восстановление удалённых файлов и raw carving. Внешних зависимостей нет, кроме `windows-sys` для низкоуровневого I/O.
* **`exfat-ui`** — GUI на `eframe`/`egui`: выбор диска/образа, дерево файлов, фоновые потоки сканирования и восстановления.

## Требования

* Windows 10/11 (x86_64)
* Rust toolchain (cargo), stable

## Создание тестового образа диска

В репозитории есть конструктор тестового exFAT-образа с удалёнными, частично затёртыми и «потерянными» файлами:

```bat
:: raw-образ (.img) — для примеров и тестов самой программы
cargo run -p exfat-core --example mkimage -- demo.img

:: fixed VHD (.vhd) — монтируется в Windows: ПКМ по файлу -> Смонтировать
cargo run -p exfat-core --example mkimage -- demo.vhd
```

Если путь не указан, создаётся `demo.img` (кластер 4 КиБ, сектор 512 Б). Сгенерированные `*.img` / `*.vhd` в `.gitignore` и в репозиторий не попадают.

Проверить образ можно примерами:

```bat
:: разобрать и показать содержимое тома (суперфлоппи или раздел MBR)
cargo run -p exfat-core --example scan -- demo.img

:: вывести VFS-дерево со статусами восстановления файлов
cargo run -p exfat-core --example tree -- demo.img

:: диагностика реальных дисков/томов Windows (требует прав администратора)
cargo run -p exfat-core --example diag
```

## Сборка программы

```bat
:: весь workspace (ядро + GUI)
cargo build --release

:: только GUI
cargo build --release -p exfat-ui

:: запуск из исходников
cargo run --release -p exfat-ui
```

Готовый бинарник: `target\release\exfat-ui.exe`.

* **Release-сборка** встраивает манифест с `requireAdministrator` — это обязательно для открытия `\\.\PhysicalDriveN` и сырых томов; консольное окно не создаётся (`windows_subsystem = "windows"`).
* **Debug-сборка** (`cargo build`, `cargo run`) манифест не подключает, UAC-запрос не появляется — удобно для отладки и `cargo test`; физические диски в debug могут не открываться из-за прав.

## Тесты

```bat
cargo test --workspace
```

Тесты сами создают временные тестовые образы дисков, отдельная подготовка не нужна.
