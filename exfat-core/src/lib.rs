//! # exfat-core
//!
//! Ядро утилиты восстановления данных с exFAT.
//!
//! * Работа с ФС — **только** на стандартной библиотеке Rust (`std`).
//! * `windows-sys` используется исключительно для низкоуровневого доступа к
//!   блочным устройствам Windows.
//! * Доступ к носителю строго read-only: методов записи в [`device::BlockDevice`]
//!   не существует.
//! * На данных, прочитанных с диска, запрещены `.unwrap()` / `.expect()` —
//!   любая повреждённая структура возвращает `Result`.

pub mod boot;
pub mod bitmap;
pub mod carve;
pub mod device;
pub mod dir_entry;
pub mod error;
pub mod fat;
pub mod gpt;
pub mod mbr;
pub mod recovery;
pub mod scan;
pub mod testimg;
pub mod upcase;
pub mod util;
pub mod volume;
pub mod vfs;

pub use device::{BlockDevice, ImageFileDevice, WindowsVolumeDevice};
pub use error::{IoError, IoResult, ParseError, RecoveryError};
pub use volume::{BootSource, Volume};
