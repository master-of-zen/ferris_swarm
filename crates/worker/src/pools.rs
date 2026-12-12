//! CPU semaphore pool, per-slot thread clamping, atomic disk-headroom ledger, and EWMA telemetry.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ferris_swarm_domain::{CapacityHint, DomainError, PoolCapacity};
use sysinfo::{Disks, System};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const EWMA_ALPHA: f64 = 0.25;
const DEFAULT_WAIT_MS: u64 = 2_000;
const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Debug)]
struct EwmaStats {
    ewma_fps: f64,
    ewma_encode_ms: f64,
}

impl Default for EwmaStats {
    fn default() -> Self {
        Self {
            ewma_fps: 0.0,
            ewma_encode_ms: DEFAULT_WAIT_MS as f64,
        }
    }
}

/// RAII guard decrementing reserved disk bytes when an attempt finishes or cancels.
#[derive(Debug)]
pub struct DiskReservationGuard {
    reserved: Arc<AtomicU64>,
    bytes: u64,
}

impl Drop for DiskReservationGuard {
    fn drop(&mut self) {
        self.reserved.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Worker-owned CPU slot semaphore, thread-clamping calculator, and atomic disk reservation ledger.
#[derive(Debug)]
pub struct ResourcePools {
    cpu_semaphore: Arc<Semaphore>,
    total_cpu_slots: u32,
    threads_per_slot: u32,
    reserved_disk_bytes: Arc<AtomicU64>,
    ewma: Mutex<EwmaStats>,
}

impl ResourcePools {
    /// Creates a new CPU resource pool sized automatically via `sysinfo` unless `override_slots`
    /// is specified.
    pub fn new(override_slots: Option<u32>) -> Self {
        let physical_cores = System::physical_core_count().unwrap_or(2).max(1) as u32;
        let available_ram_gib = System::new().ok().map_or(4, |mut sys| {
            sys.refresh_memory();
            (sys.available_memory() / GIB).max(2) as u32
        });

        let total_cpu_slots = override_slots.map_or_else(
            || (physical_cores / 4).min(available_ram_gib / 2).max(1),
            |s| s.max(1),
        );

        let threads_per_slot = (physical_cores / total_cpu_slots).max(1);

        Self {
            cpu_semaphore: Arc::new(Semaphore::new(total_cpu_slots as usize)),
            total_cpu_slots,
            threads_per_slot,
            reserved_disk_bytes: Arc::new(AtomicU64::new(0)),
            ewma: Mutex::new(EwmaStats::default()),
        }
    }

    /// Returns per-slot thread clamp count.
    pub const fn threads_per_slot(&self) -> u32 {
        self.threads_per_slot
    }

    /// Returns static and live pool capacity snapshot.
    pub fn pool_capacity(&self) -> PoolCapacity {
        PoolCapacity {
            total_slots: self.total_cpu_slots,
            free_slots: self.cpu_semaphore.available_permits() as u32,
            threads_per_slot: self.threads_per_slot,
        }
    }

    /// Returns live [`CapacityHint`] for `429` backpressure and `/v1/capabilities`.
    pub fn capacity_hint(&self) -> CapacityHint {
        let free_slots = self.cpu_semaphore.available_permits() as u32;
        let stats = self.ewma.lock().expect("ewma lock poisoned");
        let estimated_wait_ms = if free_slots > 0 {
            0
        } else {
            (stats.ewma_encode_ms / f64::from(self.total_cpu_slots.max(1))).round() as u64
        };
        CapacityHint {
            free_slots,
            total_slots: self.total_cpu_slots,
            estimated_wait_ms: estimated_wait_ms.max(if free_slots == 0 { 250 } else { 0 }),
            ewma_fps: stats.ewma_fps,
        }
    }

    /// Non-blocking slot acquisition for remote HTTP admission (`429` on saturation).
    pub fn try_acquire_cpu_slot(&self) -> Result<OwnedSemaphorePermit, CapacityHint> {
        self.cpu_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| self.capacity_hint())
    }

    /// Async slot acquisition for in-process local execution.
    pub async fn acquire_cpu_slot(&self) -> Result<OwnedSemaphorePermit, DomainError> {
        self.cpu_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| DomainError::Cancelled)
    }

    /// Updates EWMA FPS and encode duration after a completed chunk.
    pub fn record_completion(&self, avg_fps: f64, encode_ms: u64) {
        let mut stats = self.ewma.lock().expect("ewma lock poisoned");
        if stats.ewma_fps == 0.0 {
            stats.ewma_fps = avg_fps;
            stats.ewma_encode_ms = encode_ms.max(100) as f64;
        } else {
            stats.ewma_fps = EWMA_ALPHA * avg_fps + (1.0 - EWMA_ALPHA) * stats.ewma_fps;
            stats.ewma_encode_ms = EWMA_ALPHA * (encode_ms.max(100) as f64)
                + (1.0 - EWMA_ALPHA) * stats.ewma_encode_ms;
        }
    }

    /// Atomically checks free disk space for `temp_dir` minus currently reserved bytes and reserves
    /// `reserve_bytes` for the attempt lifetime.
    pub fn reserve_disk(
        &self,
        temp_dir: &Path,
        reserve_bytes: u64,
        min_free_disk_bytes: u64,
    ) -> Result<DiskReservationGuard, DomainError> {
        let available = available_disk_bytes(temp_dir);
        let required = reserve_bytes.saturating_add(min_free_disk_bytes);

        loop {
            let current_reserved = self.reserved_disk_bytes.load(Ordering::Acquire);
            let effective_free = available.saturating_sub(current_reserved);
            if effective_free < required {
                return Err(DomainError::DiskHeadroomLow {
                    available_bytes: effective_free,
                    required_bytes: required,
                });
            }
            let next_reserved = current_reserved.saturating_add(reserve_bytes);
            if self
                .reserved_disk_bytes
                .compare_exchange(
                    current_reserved,
                    next_reserved,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Ok(DiskReservationGuard {
                    reserved: Arc::clone(&self.reserved_disk_bytes),
                    bytes: reserve_bytes,
                });
            }
        }
    }

    /// Checks whether `temp_dir` currently meets minimum free disk headroom without reserving.
    pub fn has_disk_headroom(&self, temp_dir: &Path, required_bytes: u64) -> bool {
        let available = available_disk_bytes(temp_dir);
        let current_reserved = self.reserved_disk_bytes.load(Ordering::Acquire);
        available.saturating_sub(current_reserved) >= required_bytes
    }
}

/// Returns available bytes on the filesystem mount containing `path`.
pub fn available_disk_bytes(path: &Path) -> u64 {
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let Ok(disks) = Disks::new_with_refreshed_list() else {
        return u64::MAX / 2;
    };
    let mut best_match_len = 0_usize;
    let mut best_avail = None;
    for disk in &disks {
        let mp = disk.mount_point();
        if target.starts_with(mp) {
            let len = mp.as_os_str().len();
            if len >= best_match_len {
                best_match_len = len;
                best_avail = Some(disk.available_space());
            }
        }
    }
    // Fallback if mount detection cannot match (e.g., virtual/temp FS): assume generous headroom
    // unless a real mount reports low space.
    best_avail.unwrap_or(u64::MAX / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_pool_enforces_slots_and_returns_capacity_hint_on_saturation() {
        let pools = ResourcePools::new(Some(2));
        let p1 = pools.try_acquire_cpu_slot().expect("slot 1");
        let p2 = pools.try_acquire_cpu_slot().expect("slot 2");
        let hint = pools
            .try_acquire_cpu_slot()
            .expect_err("slot 3 must saturate");
        assert_eq!(hint.free_slots, 0);
        assert_eq!(hint.total_slots, 2);
        drop(p1);
        assert_eq!(pools.pool_capacity().free_slots, 1);
        drop(p2);
    }

    #[test]
    fn disk_reservation_tracks_and_releases_atomically() {
        let pools = ResourcePools::new(Some(1));
        let tmp = tempfile::tempdir().expect("tempdir");
        let g = pools
            .reserve_disk(tmp.path(), 1024, 0)
            .expect("small reservation should succeed");
        assert_eq!(pools.reserved_disk_bytes.load(Ordering::Acquire), 1024);
        drop(g);
        assert_eq!(pools.reserved_disk_bytes.load(Ordering::Acquire), 0);

        let err = pools
            .reserve_disk(tmp.path(), u64::MAX / 2, u64::MAX / 2)
            .expect_err("impossibly large reservation must fail");
        assert!(matches!(err, DomainError::DiskHeadroomLow { .. }));
    }
}
