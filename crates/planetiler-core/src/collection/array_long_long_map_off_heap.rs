//! Port of `collection/ArrayLongLongMapOffHeap.java` and `util/AnonymousMemory.java`: an
//! [`Array`](super::long_long_map::LongLongMapType) node map backed by a single sparse region of anonymous memory
//! in transparent huge pages (Linux only), which `direct` storage selects.
//!
//! The kernel only backs the pages that get written, so the region is reserved much larger than it will end up using.
//! Java needs native calls for this; here `memmap2` maps and unmaps it.
//!
//! Missing values are stored as 0, so a value of 0 reads back as [`MISSING_VALUE`].

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};

use memmap2::{Advice, MmapOptions, MmapRaw};

use super::array_long_long_map_ram::MAX_KEY;
use super::long_long_map::{LongLongMap, LongLongMapWriter, MISSING_VALUE};

pub(crate) struct ArrayLongLongMapOffHeap {
    memory: MmapRaw,
    max_key: u64,
    /// one more than the highest key written, for the memory estimate
    written_keys: AtomicU64,
    sealed: AtomicBool,
    active_writers: AtomicUsize,
}

impl ArrayLongLongMapOffHeap {
    pub(crate) fn new() -> std::io::Result<ArrayLongLongMapOffHeap> {
        Self::with_max_key(MAX_KEY)
    }

    fn with_max_key(max_key: u64) -> std::io::Result<ArrayLongLongMapOffHeap> {
        // fails with strict overcommit (vm.overcommit_memory=2), which ignores MAP_NORESERVE
        let memory = MmapOptions::new().len(max_key as usize * 8).no_reserve_swap().map_anon()?;
        if let Err(e) = memory.advise(Advice::HugePage) {
            tracing::debug!("madvise(MADV_HUGEPAGE) failed, using regular pages: {e}");
        }
        Ok(ArrayLongLongMapOffHeap {
            memory: MmapRaw::from(memory),
            max_key,
            written_keys: AtomicU64::new(0),
            sealed: AtomicBool::new(false),
            active_writers: AtomicUsize::new(0),
        })
    }

    #[inline]
    fn slot(&self, key: u64) -> &AtomicI64 {
        assert!(key < self.max_key);
        // SAFETY: the mapping is page-aligned, `max_key * 8` bytes long and lives as long as `self`, so the slot is in
        // bounds and aligned. All access goes through atomics, so concurrent writers don't race.
        unsafe { &*(self.memory.as_ptr() as *const AtomicI64).add(key as usize) }
    }
}

struct Writer<'a> {
    map: &'a ArrayLongLongMapOffHeap,
    written_keys: u64,
}

impl LongLongMapWriter for Writer<'_> {
    #[inline]
    fn put(&mut self, key: i64, value: i64) -> anyhow::Result<()> {
        if key < 0 || key as u64 >= self.map.max_key {
            anyhow::bail!("Key {key} is outside the array node map's range [0, {})", self.map.max_key);
        }
        if self.map.sealed.load(Ordering::Relaxed) {
            anyhow::bail!("Cannot write to map after it has been read");
        }
        let key = key as u64;
        self.map.slot(key).store(value, Ordering::Relaxed);
        if key >= self.written_keys {
            // publish progress every ~1M keys so memory usage shows up in the logs while writes are still going
            if key >> 20 != self.written_keys >> 20 {
                self.map.written_keys.fetch_max(key + 1, Ordering::Relaxed);
            }
            self.written_keys = key + 1;
        }
        Ok(())
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        self.map.written_keys.fetch_max(self.written_keys, Ordering::Relaxed);
        self.map.active_writers.fetch_sub(1, Ordering::AcqRel);
    }
}

impl LongLongMap for ArrayLongLongMapOffHeap {
    fn new_writer(&self) -> Box<dyn LongLongMapWriter + '_> {
        self.active_writers.fetch_add(1, Ordering::AcqRel);
        Box::new(Writer { map: self, written_keys: 0 })
    }

    #[inline]
    fn get(&self, key: i64) -> i64 {
        if !self.sealed.load(Ordering::Relaxed) {
            assert_eq!(0, self.active_writers.load(Ordering::Acquire), "cannot read while writers are still open");
            self.sealed.store(true, Ordering::Release);
        }
        if key < 0 || key as u64 >= self.max_key {
            return MISSING_VALUE;
        }
        let result = self.slot(key as u64).load(Ordering::Relaxed);
        if result == 0 { MISSING_VALUE } else { result }
    }

    /// An upper bound based on the highest key written (some pages might not have been written).
    fn estimate_memory_usage_bytes(&self) -> u64 {
        self.written_keys.load(Ordering::Relaxed) * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::array_long_long_map_mmap::tests::run_parallel_tests;
    use crate::collection::long_long_map::tests::run_sequential_tests;

    #[test]
    fn sequential_and_parallel() {
        run_sequential_tests(&|_| Box::new(ArrayLongLongMapOffHeap::new().unwrap()));
        run_parallel_tests(&|_| Box::new(ArrayLongLongMapOffHeap::new().unwrap()), true);
    }

    #[test]
    fn key_range() {
        let map = ArrayLongLongMapOffHeap::with_max_key(1 << 21).unwrap();
        {
            let mut writer = map.new_writer();
            writer.put((1 << 21) - 1, 5).unwrap();
            assert!(writer.put(1 << 21, 1).is_err());
            assert!(writer.put(-1, 1).is_err());
        }
        assert_eq!(5, map.get((1 << 21) - 1));
        assert_eq!(MISSING_VALUE, map.get(1 << 21));
        assert_eq!(MISSING_VALUE, map.get(-1));
        assert_eq!(8 << 21, map.estimate_memory_usage_bytes());
        assert!(map.new_writer().put(1, 1).is_err());
    }
}
