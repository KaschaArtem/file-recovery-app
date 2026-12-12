//! Нативный диалог выбора файла-образа (`comdlg32!GetOpenFileNameW`).
//!
//! Диалог модальный и блокирующий — это штатное поведение Win32-диалогов,
//! он вызывается из потока GUI по клику пользователя. Владелец (HWND окна
//! eframe) берётся из [`eframe::Frame`] в `eframe::App::update`, чтобы
//! диалог был модальным относительно главного окна.

use std::mem::size_of;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
    COINIT_DISABLE_OLE1DDE,
};
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OPENFILENAMEW, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR,
    OFN_PATHMUSTEXIST,
};
use windows_sys::Win32::UI::Shell::{
    SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW,
};

/// Ёмкость буфера пути (UTF-16-символы). Диалог сам обрезает слишком длинный
/// путь и возвращает `FALSE`, поэтому запас просто исключает отказ.
const PATH_BUFFER: usize = 32 * 1024;

/// Перевод строки в UTF-16 с завершающим нулём.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Строка фильтра для `lpstrFilter`: «описание\0маска\0…\0\0».
fn filter() -> Vec<u16> {
    wide("Disk images (*.img;*.dd;*.raw;*.vhd)\0*.img;*.dd;*.raw;*.vhd\0All files (*.*)\0*.*\0")
}

/// HWND родительского окна eframe; `0`, если получить не удалось.
///
/// Хранится как `usize`, чтобы не таскать сырый указатель по структуре `App`.
/// Диалог без владельца тоже открывается, но теряет модальность — поэтому
/// значение по умолчанию именно `0`, а не ошибка.
pub fn owner_hwnd(frame: &eframe::Frame) -> usize {
    match frame.window_handle() {
        Ok(handle) => match handle.as_raw() {
            RawWindowHandle::Win32(window) => window.hwnd.get() as usize,
            _ => 0,
        },
        Err(_) => 0,
    }
}

/// Открыть модальный диалог выбора файла-образа.
///
/// `owner` — HWND родительского окна (`0` — без родителя).
/// Возвращает путь к выбранному файлу либо `None` (отмена или отказ диалога).
pub fn open_image(owner: usize) -> Option<String> {
    let filter = filter();
    let title = wide("Open disk image");
    let mut buffer = vec![0u16; PATH_BUFFER];

    // SAFETY: нулевая инициализация валидна для `OPENFILENAMEW`
    // (все поля — целые числа, указатели и `Option<fn>`).
    let mut info: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    info.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    info.hwndOwner = owner as HWND;
    info.lpstrFilter = filter.as_ptr();
    info.nFilterIndex = 1; // «Образы диска» — первая строка фильтра (с 1)
    info.lpstrFile = buffer.as_mut_ptr();
    info.nMaxFile = buffer.len() as u32;
    info.lpstrTitle = title.as_ptr();
    // Файл обязан существовать, путь тоже; OFN_NOCHANGEDIR не даёт диалогу
    // менять текущий каталог процесса (иначе ломается поиск относительных путей).
    info.Flags =
        OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY;

    // SAFETY: все указатели выше ведут на живые буферы, размеры согласованы.
    let ok = unsafe { GetOpenFileNameW(&mut info) };
    if ok == 0 {
        return None;
    }

    let len = buffer.iter().position(|&c| c == 0)?;
    if len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// Открыть модальный диалог выбора папки (`shell32!SHBrowseForFolderW`).
///
/// `owner` — HWND родительского окна (`0` — без родителя).
/// Возвращает путь к выбранной папке либо `None` (отмена).
///
/// Новый стиль диалога требует инициализации COM на потоке; если COM уже
/// инициализирован в другом режиме (`RPC_E_CHANGEDMODE`), используется
/// старый стиль — он работает без COM.
pub fn pick_directory(owner: usize) -> Option<String> {
    let com_hr = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    // S_OK (0) / S_FALSE (1) — COM инициализирован этим вызовом.
    let com_ok = com_hr >= 0;

    let mut display = [0u16; 260];
    let title = wide("Select a folder for recovered files");

    // SAFETY: нулевая инициализация валидна для `BROWSEINFOW`
    // (все поля — целые числа, указатели и `Option<fn>`).
    let mut info: BROWSEINFOW = unsafe { std::mem::zeroed() };
    info.hwndOwner = owner as HWND;
    info.pszDisplayName = display.as_mut_ptr();
    info.lpszTitle = title.as_ptr();
    info.ulFlags = if com_ok {
        BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE
    } else {
        BIF_RETURNONLYFSDIRS
    };

    let pidl = unsafe { SHBrowseForFolderW(&info) };
    if com_ok {
        unsafe { CoUninitialize() };
    }
    if pidl.is_null() {
        return None;
    }

    let mut buffer = [0u16; 1024];
    let ok = unsafe { SHGetPathFromIDListW(pidl, buffer.as_mut_ptr()) };
    unsafe { CoTaskMemFree(pidl as _) };
    if ok == 0 {
        return None;
    }

    let len = buffer.iter().position(|&c| c == 0)?;
    if len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buffer[..len]))
}
