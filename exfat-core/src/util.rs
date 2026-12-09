//! Маленькие помощники для чтения little-endian полей из сырых байтов.
//!
//! Все функции безопасны и не паникуют: выход за границы буфера — это `None`.

/// Чтение `u16` (LE) с проверкой границ.
pub fn le_u16(data: &[u8], offset: usize) -> Option<u16> {
    let b = data.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

/// Чтение `u32` (LE) с проверкой границ.
pub fn le_u32(data: &[u8], offset: usize) -> Option<u32> {
    let b = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Чтение `u64` (LE) с проверкой границ.
pub fn le_u64(data: &[u8], offset: usize) -> Option<u64> {
    let b = data.get(offset..offset + 8)?;
    Some(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

/// Проверка, что все байты диапазона равны нулю (для зарезервированных полей).
pub fn is_zero(data: &[u8], offset: usize, len: usize) -> bool {
    match data.get(offset..offset + len) {
        Some(slice) => slice.iter().all(|&b| b == 0),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_little_endian_integers() {
        let data = [0x34, 0x12, 0x78, 0x56, 0x34, 0x12];
        assert_eq!(le_u16(&data, 0), Some(0x1234));
        assert_eq!(le_u32(&data, 0), Some(0x56781234));
        assert_eq!(le_u64(&data, 0), None); // выходим за границы
        assert_eq!(le_u32(&data, 4), None);
    }

    #[test]
    fn zero_check() {
        let data = [0u8, 0, 0, 1];
        assert!(is_zero(&data, 0, 3));
        assert!(!is_zero(&data, 0, 4));
        assert!(!is_zero(&data, 2, 10));
    }
}
