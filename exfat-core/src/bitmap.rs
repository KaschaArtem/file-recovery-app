//! Битовая карта занятости кластеров exFAT.

use crate::boot::BootSector;
use crate::device::BlockDevice;
use crate::error::{IoError, IoResult};

pub struct AllocationBitmap {
    /// Сырые биты (по 8 кластеров на байт).
    data: Vec<u8>,
    /// Первый кластер карты.
    pub first_cluster: u32,
    /// Число кластеров тома.
    cluster_count: u32,
}

impl AllocationBitmap {
    /// Загружает битовую карту с кластера `first_cluster`.
    pub fn load(
        device: &mut dyn BlockDevice,
        boot: &BootSector,
        first_cluster: u32,
        data_length: u64,
    ) -> IoResult<AllocationBitmap> {
        if first_cluster < 2 {
            return Err(IoError::InvalidParameter(
                "Allocation Bitmap starts at an invalid cluster".to_string(),
            ));
        }
        // Карта занимает ceil(ClusterCount / 8) байт.
        let expected = (boot.cluster_count as u64).div_ceil(8);
        if data_length == 0 || data_length > expected.max(8) {
            return Err(IoError::InvalidParameter(format!(
                "invalid Allocation Bitmap size: {data_length} bytes (expected ~{expected})",
            )));
        }

        let offset = boot.cluster_offset(first_cluster).ok_or(IoError::InvalidParameter(
            "invalid Allocation Bitmap cluster".to_string(),
        ))?;
        let mut data = vec![0u8; data_length as usize];
        device.read_exact_at(offset, &mut data)?;

        Ok(AllocationBitmap {
            data,
            first_cluster,
            cluster_count: boot.cluster_count,
        })
    }

    /// Проверяет кластер в диапазоне `2..=cluster_count + 1`.
    fn in_range(&self, cluster: u32) -> bool {
        (2..=self.cluster_count.saturating_add(1)).contains(&cluster)
    }

    /// Проверяет, занят ли кластер.
    pub fn is_allocated(&self, cluster: u32) -> bool {
        if cluster < 2 {
            return true; // зарезервированные кластеры 0/1
        }
        if !self.in_range(cluster) {
            return false; // вне кластерной кучи — не существует
        }
        // Бит N карты = кластер N + 2.
        let idx = (cluster - 2) as usize;
        match self.data.get(idx / 8) {
            Some(byte) => byte & (1u8 << (idx % 8)) != 0,
            None => false,
        }
    }

    /// Проверяет, свободен ли кластер.
    pub fn is_free(&self, cluster: u32) -> bool {
        if !self.in_range(cluster) {
            return false;
        }
        !self.is_allocated(cluster)
    }

    /// Проверяет, что все кластеры цепочки свободны.
    pub fn all_free(&self, clusters: &[u32]) -> bool {
        clusters.iter().all(|&c| self.is_free(c))
    }

    /// Число байт карты.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_bits() {
        // Кластеры 2 и 10 — это биты 0 и 8.
        let mut data = vec![0u8; 2];
        data[0] = 1 << 0;
        data[1] = 1 << 0;
        let bitmap = AllocationBitmap {
            data,
            first_cluster: 2,
            cluster_count: 16,
        };
        assert!(bitmap.is_allocated(2));
        assert!(bitmap.is_allocated(10));
        assert!(bitmap.is_free(3));
        // Зарезервированные кластеры 0/1 картой не покрываются.
        assert!(bitmap.is_allocated(0));
        assert!(bitmap.is_allocated(1));
        // Вне диапазона кластер не считается свободным.
        assert!(!bitmap.is_free(1000));
        assert!(!bitmap.is_free(18), "cluster_count = 16 → последний кластер 17");
        assert!(bitmap.all_free(&[3, 4, 5]));
        assert!(!bitmap.all_free(&[3, 10]));
    }

    #[test]
    fn bit_index_matches_spec_offset() {
        // Бит N соответствует кластеру N + 2.
        let bitmap = AllocationBitmap {
            data: vec![0b0000_0100, 0b0000_0000], // бит 2 → кластер 4
            first_cluster: 2,
            cluster_count: 16,
        };
        assert!(bitmap.is_allocated(4));
        assert!(bitmap.is_free(6));
        assert!(bitmap.is_allocated(4));
    }
}
