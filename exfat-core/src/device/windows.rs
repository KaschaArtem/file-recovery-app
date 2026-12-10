//! Реализация `BlockDevice` для сырых томов и физических дисков Windows.
//!
//! Открытие выполняется строго на чтение (`GENERIC_READ`), с разрешением
//! совместного доступа на запись (`FILE_SHARE_WRITE`), чтобы антивирус/система
//! могли работать с носителем, но сама программа записать ничего не может —
//! методов записи в `BlockDevice` нет по определению.
//!
//! Используется unbuffered I/O (`FILE_FLAG_NO_BUFFERING`), поэтому все читаемые
//! блоки выравниваются по размеру сектора, а данные проходят через внутренний
//! выровненный буфер.

use std::alloc::{alloc, dealloc, Layout};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, SetFilePointerEx, FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ,
    FILE_SHARE_WRITE, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
};
use windows_sys::Win32::System::Ioctl::{
    DISK_EXTENT, DISK_GEOMETRY, GET_LENGTH_INFORMATION, IOCTL_DISK_GET_DRIVE_GEOMETRY,
    IOCTL_DISK_GET_LENGTH_INFO,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::{chunk_size_for, BlockDevice};
use crate::error::{IoError, IoResult};

/// Выровненный по размеру сектора буфер для unbuffered I/O.
struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
    align: usize,
}

// Буфер владеет голым указателем; перемещение между потоками безопасно,
// потому что он не разделяется (никакого aliasing).
unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    fn new(len: usize, align: usize) -> IoResult<Self> {
        if align == 0 || !align.is_power_of_two() || len == 0 {
            return Err(IoError::InvalidParameter(format!(
                "invalid buffer size/alignment: len={len}, align={align}"
            )));
        }
        let layout = Layout::from_size_align(len, align).map_err(|e| {
            IoError::InvalidParameter(format!("impossible buffer layout: {e}"))
        })?;
        // SAFETY: layout непустой и корректно выровнен.
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            return Err(IoError::InvalidParameter(
                "failed to allocate an aligned buffer".to_string(),
            ));
        }
        Ok(AlignedBuf { ptr, len, align })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: ptr выделен с этим же layout и жив, пока жив AlignedBuf.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    fn len(&self) -> usize {
        self.len
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if let Ok(layout) = Layout::from_size_align(self.len, self.align) {
            // SAFETY: тот же layout, что при аллокации.
            unsafe { dealloc(self.ptr, layout) };
        }
    }
}

/// Том Windows (`\\.\C:`) или физический диск (`\\.\PhysicalDriveN`).
pub struct WindowsVolumeDevice {
    handle: HANDLE,
    path: String,
    sector_size: u32,
    total_size: u64,
    scratch: AlignedBuf,
}

impl WindowsVolumeDevice {
    /// Открыть устройство строго на чтение.
    pub fn open(path: &str) -> IoResult<Self> {
        let wide = to_wide(path);
        // SAFETY: wide-строка корректно завершена нулём, остальные параметры безопасны.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(IoError::OpenFailed {
                path: path.to_string(),
                code: unsafe { GetLastError() },
            });
        }

        let (sector_size, total_size) = query_geometry(handle);

        // Буфер кратен размеру сектора и выровнен по нему (требование
        // unbuffered I/O); для томов > 128 ГиБ чанк увеличивается
        // (см. `chunk_size_for`), ТЗ: 64 КБ – 1 МБ за вызов ReadFile.
        let align = sector_size.max(512) as usize;
        let mut len = chunk_size_for(total_size);
        if !len.is_multiple_of(align) {
            len += align - (len % align);
        }
        let scratch = AlignedBuf::new(len, align)?;

        Ok(WindowsVolumeDevice {
            handle,
            path: path.to_string(),
            sector_size,
            total_size,
            scratch,
        })
    }

    /// Фактическое чтение из Win32 с предварительным перемещением указателя.
    ///
    /// `offset` и длина всегда кратны размеру сектора (гарантируется
    /// [`Self::read_at`]), буфер выровнен — это соответствует требованиям
    /// `FILE_FLAG_NO_BUFFERING`.
    fn read_aligned(&mut self, offset: u64, len: usize) -> IoResult<usize> {
        // SAFETY: handle валиден (иначе мы бы не создали устройство).
        let moved = unsafe {
            SetFilePointerEx(
                self.handle,
                offset as i64,
                ptr::null_mut(),
                0, // FILE_BEGIN
            )
        };
        if moved == 0 {
            return Err(IoError::SeekFailed {
                offset,
                code: unsafe { GetLastError() },
            });
        }

        let buf = self.scratch.as_mut_slice();
        let mut read: u32 = 0;
        // SAFETY: buf.len() >= len (гарантируется вызывающим кодом), handle валиден.
        let ok = unsafe {
            ReadFile(
                self.handle,
                buf.as_mut_ptr(),
                len as u32,
                &mut read,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            // Частичное чтение у конца устройства: Win32 возвращает ошибку,
            // но заполняет счётчик — считаем его успехом.
            if read == 0 {
                return Err(IoError::ReadFailed {
                    offset,
                    requested: len,
                    code,
                });
            }
        }
        Ok(read as usize)
    }
}

impl BlockDevice for WindowsVolumeDevice {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> IoResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.total_size > 0 && offset >= self.total_size {
            return Ok(0); // чтение за концом устройства — EOF
        }

        let sector = self.sector_size.max(1) as u64;
        let mut done = 0usize;

        while done < buf.len() {
            let abs = offset + done as u64;
            let block_start = abs - (abs % sector);
            let skip = (abs - block_start) as usize;

            // Хотим прочитать skip + остаток, но не больше буфера и не дальше
            // конца устройства; размер кратен сектору.
            let mut want = skip + (buf.len() - done);
            if want > self.scratch.len() {
                want = self.scratch.len();
            }
            if self.total_size > 0 {
                let max_read = (self.total_size - block_start) as usize;
                if want > max_read {
                    want = max_read;
                }
            }
            let mut chunk = round_up(want, sector as usize);
            if chunk > self.scratch.len() {
                chunk = self.scratch.len();
            }
            if chunk <= skip {
                break; // за концом устройства
            }

            let n = self.read_aligned(block_start, chunk)?;
            if n == 0 {
                break;
            }

            let available = n.saturating_sub(skip);
            if available == 0 {
                break;
            }
            let copy = available.min(buf.len() - done);
            let src = self.scratch.as_mut_slice();
            buf[done..done + copy].copy_from_slice(&src[skip..skip + copy]);
            done += copy;

            if done < buf.len() && n < chunk {
                break; // короткое чтение — дошли до конца устройства
            }
        }

        Ok(done)
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn total_size(&self) -> u64 {
        self.total_size
    }

    fn name(&self) -> &str {
        &self.path
    }
}

impl Drop for WindowsVolumeDevice {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            // SAFETY: handle открыт в open() и ещё не закрыт.
            unsafe { CloseHandle(self.handle) };
        }
    }
}

// SAFETY: HANDLE владеет исключительно этот экземпляр (никакого разделения
// между потоками); устройство только перемещается между потоками и
// закрывается в Drop. Это соответствует контракту `BlockDevice: Send`.
unsafe impl Send for WindowsVolumeDevice {}

/// Запрос геометрии и длины устройства. При ошибке — значения по умолчанию
/// (512 байт / неизвестная длина), чтобы не падать на нестандартных устройствах.
fn query_geometry(handle: HANDLE) -> (u32, u64) {
    let mut sector_size: u32 = 512;
    let mut total_size: u64 = 0;

    unsafe {
        let mut geo = zeroed::<DISK_GEOMETRY>();
        let mut returned: u32 = 0;
        let ok = DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY,
            ptr::null(),
            0,
            &mut geo as *mut DISK_GEOMETRY as *mut c_void,
            size_of::<DISK_GEOMETRY>() as u32,
            &mut returned,
            ptr::null_mut(),
        );
        if ok != 0 && geo.BytesPerSector != 0 {
            sector_size = geo.BytesPerSector;
        }


        let mut info = zeroed::<GET_LENGTH_INFORMATION>();
        let ok = DeviceIoControl(
            handle,
            IOCTL_DISK_GET_LENGTH_INFO,
            ptr::null(),
            0,
            &mut info as *mut GET_LENGTH_INFORMATION as *mut c_void,
            size_of::<GET_LENGTH_INFORMATION>() as u32,
            &mut returned,
            ptr::null_mut(),
        );
        if ok != 0 && info.Length > 0 {
            total_size = info.Length as u64;
        }
    }

    // Защита от мусора: размер сектора обязан быть степенью двойки в разумных
    // пределах (512 … 4096).
    if !sector_size.is_power_of_two() || !(512..=4096).contains(&sector_size) {
        sector_size = 512;
    }
    (sector_size, total_size)
}

/// Округление вверх до кратности `align` (align > 0).
fn round_up(value: usize, align: usize) -> usize {
    if align == 0 {
        return value;
    }
    let rem = value % align;
    if rem == 0 {
        value
    } else {
        value + (align - rem)
    }
}

/// Перевод строки в UTF-16 с завершающим нулём (для Win32 API).
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Буфер ответа `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS` (до 16 экстентов).
///
/// Раскладка совпадает с Win32 `VOLUME_DISK_EXTENTS`: `u32` счётчик, затем
/// выравнивание по 8 байт и массив `DISK_EXTENT`.
#[repr(C)]
struct VolumeDiskExtents {
    number_of_disk_extents: u32,
    extents: [DISK_EXTENT; 16],
}

/// Номера физических дисков, на которых размещён том (`\\.\C:` → `[0]`).
///
/// Один и тот же носитель виден в системе дважды — и как логический том, и как
/// `\\.\PhysicalDriveN`. Этот запрос даёт связь «том → диск» и позволяет
/// убрать дубликат из списка (см. [`crate::scan::scan_system`]).
///
/// Возвращает пустой вектор, если том не привязан к физическим дискам
/// (сетевой/виртуальный диск) либо запрос не поддерживается или запрещён —
/// в этом случае дедупликация просто не применяется.
///
/// Открытие строго на чтение (`GENERIC_READ`), без флагов unbuffered I/O:
/// IOCTL не требует выравнивания буфера.
pub fn volume_disk_numbers(path: &str) -> Vec<u32> {
    let wide = to_wide(path);
    // SAFETY: wide-строка завершена нулём, остальные параметры безопасны.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Vec::new();
    }

    // SAFETY: handle валиден; буфер больше штатного `VOLUME_DISK_EXTENTS`.
    let mut buffer = unsafe { zeroed::<VolumeDiskExtents>() };
    let mut returned: u32 = 0;
    // SAFETY: параметры выше; `returned` заполняется системой.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            ptr::null(),
            0,
            &mut buffer as *mut VolumeDiskExtents as *mut c_void,
            size_of::<VolumeDiskExtents>() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    // SAFETY: handle открыт выше и ещё не закрыт.
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return Vec::new();
    }

    let count = (buffer.number_of_disk_extents as usize).min(buffer.extents.len());
    buffer.extents[..count]
        .iter()
        .map(|extent| extent.DiskNumber)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{round_up, volume_disk_numbers};

    #[test]
    fn rounds_up_to_sector() {
        assert_eq!(round_up(0, 512), 0);
        assert_eq!(round_up(1, 512), 512);
        assert_eq!(round_up(512, 512), 512);
        assert_eq!(round_up(513, 512), 1024);
        assert_eq!(round_up(100, 0), 100);
    }

    /// Несуществующее/не-томовое устройство → пустой список, без паники.
    #[test]
    fn volume_disk_numbers_is_fail_safe() {
        assert!(volume_disk_numbers(r"\\.\PhysicalDrive999").is_empty());
        assert!(volume_disk_numbers("не-устройство").is_empty());
    }
}
