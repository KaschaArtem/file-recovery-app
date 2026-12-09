//! Типы ошибок `exfat-core`.
//!
//! Правило проекта: на данных, прочитанных с диска, запрещены `.unwrap()` и
//! `.expect()` — все повреждённые структуры и невалидные смещения должны
//! возвращаться через `Result`.

use std::fmt;

/// Ошибки ввода-вывода при работе с блочным устройством.
#[derive(Debug)]
pub enum IoError {
    /// Не удалось открыть устройство/файл (`CreateFileW` / `File::open`).
    OpenFailed { path: String, code: u32 },
    /// Ошибка системного вызова чтения (`ReadFile` / `read`).
    ReadFailed { offset: u64, requested: usize, code: u32 },
    /// Ошибка системного вызова перемещения указателя.
    SeekFailed { offset: u64, code: u32 },
    /// Устройство вернуло меньше данных, чем запрошено (конец тома/образа).
    UnexpectedEof { offset: u64, requested: usize, got: usize },
    /// Некорректный параметр (например, нулевой размер буфера).
    InvalidParameter(String),
    /// Устройство не найдено в системе.
    NotFound(String),
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IoError::OpenFailed { path, code } => {
                write!(f, "failed to open '{path}': Win32 error {code}")
            }
            IoError::ReadFailed { offset, requested, code } => {
                write!(
                    f,
                    "read error at offset {offset} (requested {requested} bytes): Win32 error {code}"
                )
            }
            IoError::SeekFailed { offset, code } => {
                write!(f, "seek to offset {offset} failed: Win32 error {code}")
            }
            IoError::UnexpectedEof { offset, requested, got } => {
                write!(
                    f,
                    "unexpected end of data at offset {offset}: read {got} of {requested} bytes"
                )
            }
            IoError::InvalidParameter(msg) => write!(f, "invalid parameter: {msg}"),
            IoError::NotFound(msg) => write!(f, "device not found: {msg}"),
        }
    }
}

impl std::error::Error for IoError {}

impl From<std::io::Error> for IoError {
    fn from(err: std::io::Error) -> Self {
        IoError::ReadFailed {
            offset: 0,
            requested: 0,
            code: err.raw_os_error().map(|c| c as u32).unwrap_or(0),
        }
    }
}

/// Ошибки разбора бинарных структур exFAT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// Буфер меньше обязательного размера структуры.
    TooShort { need: usize, got: usize },
    /// Отсутствует сигнатура `"EXFAT   "`.
    BadSignature,
    /// Поле структуры содержит значение, запрещённое спецификацией.
    InvalidField(&'static str),
    /// Контрольная сумма загрузочной области не сошлась.
    BadChecksum,
    /// Повреждённая структура ссылается на несуществующий кластер/смещение.
    OutOfRange { what: &'static str, value: u64 },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::TooShort { need, got } => {
                write!(f, "buffer too small: need {need}, got {got} bytes")
            }
            ParseError::BadSignature => write!(f, "signature \"EXFAT   \" not found"),
            ParseError::InvalidField(name) => write!(f, "invalid field value: {name}"),
            ParseError::BadChecksum => write!(f, "invalid Boot Region checksum"),
            ParseError::OutOfRange { what, value } => {
                write!(f, "value {what} = {value} out of range")
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// Сводная ошибка ядра (I/O + парсинг).
#[derive(Debug)]
pub enum RecoveryError {
    Io(IoError),
    Parse(ParseError),
}

impl fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecoveryError::Io(e) => write!(f, "{e}"),
            RecoveryError::Parse(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RecoveryError {}

impl From<IoError> for RecoveryError {
    fn from(e: IoError) -> Self {
        RecoveryError::Io(e)
    }
}

impl From<ParseError> for RecoveryError {
    fn from(e: ParseError) -> Self {
        RecoveryError::Parse(e)
    }
}

/// Короткий псевдоним результата для I/O-слоя.
pub type IoResult<T> = Result<T, IoError>;
