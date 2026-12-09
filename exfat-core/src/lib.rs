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

pub mod error;
pub mod util;

pub use error::{IoError, IoResult, ParseError, RecoveryError};
