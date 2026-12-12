//! Сборка `exfat-ui`: встроить манифест Windows в исполняемый файл.
//!
//! Манифест (`app.manifest`) поднимает процесс до `requireAdministrator`:
//! без этого `CreateFileW` на `\\.\PhysicalDriveN` и `\\.\X:` возвращает
//! `ERROR_ACCESS_DENIED` (5) — прямой доступ к носителям требует UAC.
//!
//! **Профиль `release`** (релизный `.exe`, который и поставляется
//! пользователю) получает манифест с `requireAdministrator`.
//!
//! **Профиль `debug`** манифест не получает: он работает «как есть»
//! (`asInvoker`), поэтому `cargo test` и отладочный запуск не дёргают
//! диалог UAC и не требуют прав администратора. Отладка на образах дисков
//! (`.img`) прав администратора не требует в принципе.

fn main() {
    #[cfg(target_os = "windows")]
    {
        let profile = std::env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
        if profile != "release" {
            // Debug: манифест не встраиваем (см. док-ку модуля).
            println!("cargo:rerun-if-changed=app.manifest");
            return;
        }

        println!("cargo:rerun-if-changed=app.manifest");

        let mut res = winres::WindowsResource::new();
        res.set("ProductName", "exFAT Recovery Tool");
        res.set("FileDescription", "exFAT Recovery Tool — восстановление удалённых файлов с exFAT");
        res.set("CompanyName", "SoftProg");
        res.set("LegalCopyright", "MIT License");
        res.set("OriginalFilename", "exfat-ui.exe");
        res.set_manifest_file("app.manifest");

        if let Err(e) = res.compile() {
            // Не фейлим сборку: без rc.exe релиз соберётся, но без манифеста.
            println!("cargo:warning=манифест не встроен: {e}");
        }
    }
}
