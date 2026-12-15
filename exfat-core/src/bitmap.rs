//! Allocation Bitmap — битовая карта занятости кластеров тома exFAT.
//!
//! По спецификации бит `N` карты соответствует кластеру `N + 2`: кластеры
//! 0 и 1 зарезервированы и картой не покрываются (Linux:
//! `CLUSTER_TO_BITMAP_ENT = clu - 2`). `1` — кластер выделен (занят),
//! `0` — свободен. Карта нужна для оценки целостности удаляемых файлов:
//! если кластеры удалённого файла снова помечены как занятые — данные
//! перезаписаны.

use crate::boot::BootSector;
use crate::device::BlockDevice;
use crate::error::{IoError, IoResult};

pub struct AllocationBitmap {
    /// Сырые биты (по 8 кластеров на байт).
    data: Vec<u8>,
    /// Первый кластер карты (из записи 0x81 корневого каталога).
    pub first_cluster: u32,
    /// Число кластеров тома: допустимый диапазон `2..=cluster_count + 1` (P1-8).
    cluster_count: u32,
}

impl AllocationBitmap {
    /// Загрузить битовую карту, начиная с кластера `first_cluster`,
    /// длиной `data_length` байт (из записи 0x81).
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
        // Карта занимает ceil(ClusterCount / 8) байт; большие значения — мусор.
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

    /// Допустимый диапазон кластеров тома: `2..=cluster_count + 1` (P1-8).
    fn in_range(&self, cluster: u32) -> bool {
        (2..=self.cluster_count.saturating_add(1)).contains(&cluster)
    }

    /// Состояние кластера: `true` — занят (бит установлен).
    ///
    /// Кластеры 0 и 1 зарезервированы и картой не покрываются — считаются
    /// занятыми. Кластер вне диапазона `2..=cluster_count + 1` не
    /// существует — считается не занятым (см. [`Self::is_free`]).
    pub fn is_allocated(&self, cluster: u32) -> bool {
        if cluster < 2 {
            return true; // зарезервированные кластеры 0/1
        }
        if !self.in_range(cluster) {
            return false; // вне кластерной кучи — не существует
        }
        // Бит N карты = кластер N + 2 (см. модульную документацию).
        let idx = (cluster - 2) as usize;
        match self.data.get(idx / 8) {
            Some(byte) => byte & (1u8 << (idx % 8)) != 0,
            None => false,
        }
    }

    /// Кластер свободен (подходит для оценки «файл не перезаписан»).
    ///
    /// Кластер вне диапазона `2..=cluster_count + 1` не свободен и не
    /// занят: утверждение «данные не тронуты» неприменимо к
    /// несуществующему кластеру (P1-8).
    pub fn is_free(&self, cluster: u32) -> bool {
        if !self.in_range(cluster) {
            return false;
        }
        !self.is_allocated(cluster)
    }

    /// Оценка цепочки кластеров файла.
    ///
    /// * `true` — все кластеры свободны (файл не тронут другими данными);
    /// * `false` — хотя бы один кластер занят (перезаписан).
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
        // Бит N карты = кластер N + 2. Помечаем кластеры 2 и 10 занятыми:
        // это биты 0 и 8, т.е. бит 0 первого и бит 0 второго байта.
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
        // Вне допустимого диапазона 2..=cluster_count + 1 — не свободен:
        // «свободен» означает «данные не тронуты», а несуществующего
        // кластера это утверждение не поддерживает (P1-8).
        assert!(!bitmap.is_free(1000));
        assert!(!bitmap.is_free(18), "cluster_count = 16 → последний кластер 17");
        assert!(bitmap.all_free(&[3, 4, 5]));
        assert!(!bitmap.all_free(&[3, 10]));
    }

    #[test]
    fn bit_index_matches_spec_offset() {
        // Спека: бит N соответствует кластеру N + 2.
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
