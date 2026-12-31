//! Port of `collection/LongLongMap.java`: a map that stores a single `i64` value for each OSM node.
//!
//! See [`LongLongMapType`] for the available implementations and [`Storage`] for the storage options. Use
//! [`from_config`] / [`from`] to construct one.
//!
//! Threading model (same as Java): many threads write at once, each through its own [`LongLongMapWriter`] from
//! [`LongLongMap::new_writer`], one block of keys at a time ([`LongLongMapWriter::finish_block`] ends a block). Each
//! block's keys are ascending and must not interleave with any other block's keys, so with sorted input such as OSM
//! `.pbf` files use one block per block of input. Once every writer is dropped, many threads may read concurrently. The
//! first read "freezes" the map; writes after that fail.

use std::fmt;
use std::path::Path;
use std::sync::{Once, OnceLock};

use parking_lot::{Mutex, MutexGuard};

use super::array_long_long_map_mmap::ArrayLongLongMapMmap;
use super::array_long_long_map_ram::ArrayLongLongMapRam;
use super::compact_long_long_map::{CompactCache, CompactLongLongMap};
use super::storage::{Storage, StorageParams};

/// Value returned by [`LongLongMap::get`] for keys that have no value.
pub const MISSING_VALUE: i64 = i64::MIN;

/// A map from `i64` keys (OSM node IDs) to `i64` values.
pub trait LongLongMap: Send + Sync {
    /// Returns a handle a single thread can use to write blocks of keys into this map. Drop it when finished writing.
    /// Writers may hold buffers, so create one per thread, not one per block.
    fn new_writer(&self) -> Box<dyn LongLongMapWriter + '_>;

    /// Returns the value for `key` or [`MISSING_VALUE`]. Safe to call from many threads after all writers have been
    /// dropped. After the first read, all writes fail.
    fn get(&self, key: i64) -> i64;

    /// Like [`LongLongMap::get`], but may keep state in `cache` between calls (e.g. decoded blocks), so that lookups
    /// of nearby keys in a row are much faster. Each thread needs its own `cache` (Java `newReader()`).
    #[inline]
    fn get_cached(&self, key: i64, cache: &mut ReadCache) -> i64 {
        let _ = cache;
        self.get(key)
    }

    /// Whether [`LongLongMap::will_need`] makes this map read keys in the background, so callers can skip collecting
    /// keys for maps that ignore it.
    fn prefetches(&self) -> bool {
        false
    }

    /// Hints that `keys` will be looked up soon, so a map on disk can start reading them in the background. Only a
    /// hint: it never changes what [`LongLongMap::get`] returns.
    fn will_need(&self, keys: &[i64]) {
        let _ = keys;
    }

    /// Returns the values for each of `keys`.
    fn multi_get(&self, keys: &[i64]) -> Vec<i64> {
        keys.iter().map(|&k| self.get(k)).collect()
    }

    fn disk_usage_bytes(&self) -> u64 {
        0
    }

    fn estimate_memory_usage_bytes(&self) -> u64 {
        0
    }
}

/// A handle for a single thread to use to insert into a [`LongLongMap`]. Writes are flushed when dropped.
pub trait LongLongMapWriter {
    /// Writes the value for a key. Keys must be ascending within a block. Fails after the map has been read from.
    fn put(&mut self, key: i64, value: i64) -> anyhow::Result<()>;

    /// Ends a block of keys: keys written after this call may be lower than the ones before it, and other writers may
    /// write keys between them.
    fn finish_block(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Flushes everything written, returning errors that dropping the writer could only report on the first read. The
    /// writer may not be used afterwards.
    fn finish(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Per-thread state for [`LongLongMap::get_cached`].
#[derive(Default)]
pub struct ReadCache {
    pub(crate) compact: Option<Box<CompactCache>>,
}

/// Which long map implementation to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LongLongMapType {
    /// Ignore writes and panic on reads.
    Noop,
    /// Stores values compressed in blocks of 64 consecutive keys, using ~4-5 bytes per node location on OSM data
    /// however large the node ids get, with parallel writes. Requires input sorted by key.
    Compact,
    /// Stores values indexed by key without compressing unused ranges. Uses `maxNodeId * 8` bytes, so it is only faster
    /// than [`LongLongMapType::Compact`] when that fits in RAM.
    Array,
}

impl LongLongMapType {
    pub const VALUES: [LongLongMapType; 3] = [LongLongMapType::Noop, LongLongMapType::Compact, LongLongMapType::Array];

    pub fn id(&self) -> &'static str {
        match self {
            LongLongMapType::Noop => "noop",
            LongLongMapType::Compact => "compact",
            LongLongMapType::Array => "array",
        }
    }

    /// Returns the type associated with `id` (case-insensitive) or an error if no match is found.
    ///
    /// The removed `sparsearray` and `sortedtable` types return [`LongLongMapType::Compact`], with a warning.
    pub fn from_id(id: &str) -> anyhow::Result<LongLongMapType> {
        let id = id.trim();
        if let Some(found) = LongLongMapType::VALUES.into_iter().find(|t| t.id().eq_ignore_ascii_case(id)) {
            return Ok(found);
        }
        if id.eq_ignore_ascii_case("sparsearray") || id.eq_ignore_ascii_case("sortedtable") {
            // the type is parsed several times per run, warn once
            static WARNED: Once = Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    "--nodemap-type={id} was removed, using --nodemap-type={} instead",
                    LongLongMapType::Compact.id()
                );
            });
            return Ok(LongLongMapType::Compact);
        }
        anyhow::bail!("Unexpected long long map type: {id}")
    }
}

impl fmt::Display for LongLongMapType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// Returns a new long-long map from config strings (Java `LongLongMap.from(String, String, Path, boolean)`).
pub fn from_config(name: &str, storage: &str, path: &Path, madvise: bool) -> anyhow::Result<Box<dyn LongLongMap>> {
    from(LongLongMapType::from_id(name)?, Storage::from_id(storage)?, &StorageParams::new(path, madvise))
}

/// Returns a new long-long map of `map_type` using `storage`.
pub fn from(
    map_type: LongLongMapType,
    storage: Storage,
    params: &StorageParams,
) -> anyhow::Result<Box<dyn LongLongMap>> {
    Ok(match map_type {
        LongLongMapType::Noop => Box::new(NoopLongLongMap),
        LongLongMapType::Compact => Box::new(CompactLongLongMap::new(storage, params)?),
        LongLongMapType::Array => match storage {
            Storage::Mmap => Box::new(ArrayLongLongMapMmap::new(&params.path, params.madvise)?),
            Storage::Ram => Box::new(ArrayLongLongMapRam::new()),
            Storage::Direct => array_off_heap_or_ram(),
        },
    })
}

/// `direct` storage for the array map is anonymous memory on Linux, and the same as `ram` elsewhere.
fn array_off_heap_or_ram() -> Box<dyn LongLongMap> {
    #[cfg(target_os = "linux")]
    match super::array_long_long_map_off_heap::ArrayLongLongMapOffHeap::new() {
        Ok(map) => return Box::new(map),
        Err(e) => tracing::warn!(
            "Failed to reserve memory for --nodemap-storage=direct ({e}); using --nodemap-storage=ram instead"
        ),
    }
    #[cfg(not(target_os = "linux"))]
    tracing::warn!("--nodemap-storage=direct for the array node map needs Linux; using --nodemap-storage=ram instead");
    Box::new(ArrayLongLongMapRam::new())
}

/// Returns a new map using [`LongLongMapType::Compact`] and [`Storage::Ram`].
pub fn new_in_memory() -> Box<dyn LongLongMap> {
    from(LongLongMapType::Compact, Storage::Ram, &StorageParams::default()).expect("in-memory map")
}

/// Returns a map that stores no data and panics on read.
pub fn noop() -> Box<dyn LongLongMap> {
    Box::new(NoopLongLongMap)
}

/// A map that ignores writes and panics on reads.
pub struct NoopLongLongMap;

impl LongLongMap for NoopLongLongMap {
    fn new_writer(&self) -> Box<dyn LongLongMapWriter + '_> {
        struct NoopWriter;
        impl LongLongMapWriter for NoopWriter {
            fn put(&mut self, _key: i64, _value: i64) -> anyhow::Result<()> {
                Ok(())
            }
        }
        Box::new(NoopWriter)
    }

    fn get(&self, _key: i64) -> i64 {
        panic!("get not supported on noop LongLongMap");
    }
}

/// Holds mutable state `T` that is built by (single-threaded) writes, then frozen on the first read so that reads
/// from many threads are lock-free.
pub(crate) struct SealOnRead<T> {
    building: Mutex<Option<T>>,
    frozen: OnceLock<T>,
}

impl<T> SealOnRead<T> {
    pub(crate) fn new(value: T) -> SealOnRead<T> {
        SealOnRead { building: Mutex::new(Some(value)), frozen: OnceLock::new() }
    }

    /// Locks the building state, blocking until any other writer is done.
    pub(crate) fn lock_blocking(&self) -> MutexGuard<'_, Option<T>> {
        self.building.lock()
    }

    /// Returns the frozen state, freezing it on the first call. Panics if a writer is still open.
    #[inline]
    pub(crate) fn read(&self) -> &T {
        self.read_with(|_| {})
    }

    /// Like [`SealOnRead::read`] but calls `prepare` on the state once when freezing it.
    #[inline]
    pub(crate) fn read_with(&self, prepare: impl FnOnce(&mut T)) -> &T {
        if let Some(v) = self.frozen.get() {
            return v;
        }
        self.frozen.get_or_init(|| {
            let mut value = self
                .building
                .try_lock()
                .expect("cannot read from a map while a writer is still open")
                .take()
                .expect("map state missing");
            prepare(&mut value);
            value
        })
    }

    /// Returns whichever state is current without freezing.
    pub(crate) fn peek<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        if let Some(v) = self.frozen.get() {
            return Some(f(v));
        }
        self.building.try_lock().and_then(|g| g.as_ref().map(f))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Shared test cases from Java `LongLongMapTest`, run against a fresh map from `create` for each case.
    /// A map plus the temp dir it stores data in (map dropped first).
    pub(crate) struct TestMap(Box<dyn LongLongMap>, #[allow(dead_code)] tempfile::TempDir);

    impl std::ops::Deref for TestMap {
        type Target = dyn LongLongMap;
        fn deref(&self) -> &Self::Target {
            &*self.0
        }
    }

    pub(crate) fn run_sequential_tests(create: &dyn Fn(&Path) -> Box<dyn LongLongMap>) {
        fn with_map(create: &dyn Fn(&Path) -> Box<dyn LongLongMap>, puts: &[(i64, i64)]) -> TestMap {
            let dir = tempfile::tempdir().unwrap();
            let map = create(dir.path());
            {
                let mut writer = map.new_writer();
                for &(k, v) in puts {
                    writer.put(k, v).unwrap();
                }
            }
            TestMap(map, dir)
        }
        // missingValue
        assert_eq!(MISSING_VALUE, with_map(create, &[]).get(0));
        // insertLookup
        let map = with_map(create, &[(1, 1)]);
        assert_eq!(MISSING_VALUE, map.get(0));
        assert_eq!(1, map.get(1));
        assert_eq!(MISSING_VALUE, map.get(2));
        // insertLookupHighValue
        let map = with_map(create, &[(1_000_000, 1)]);
        assert_eq!(MISSING_VALUE, map.get(999_999));
        assert_eq!(1, map.get(1_000_000));
        assert_eq!(MISSING_VALUE, map.get(1_000_001));
        // insertWithGaps
        let map = with_map(create, &[(1, 2), (50, 3), (500, 4), (505, 5)]);
        for (k, v) in [
            (0, MISSING_VALUE),
            (1, 2),
            (2, MISSING_VALUE),
            (49, MISSING_VALUE),
            (50, 3),
            (51, MISSING_VALUE),
            (300, MISSING_VALUE),
            (499, MISSING_VALUE),
            (500, 4),
            (501, MISSING_VALUE),
            (505, 5),
            (506, MISSING_VALUE),
            (1_000, MISSING_VALUE),
        ] {
            assert_eq!(v, map.get(k), "key {k}");
        }
        // insertMultiLookup
        let map = with_map(create, &[(1, 3), (2, 4), (1_000_000, i64::MAX)]);
        assert_eq!(MISSING_VALUE, map.get(0));
        assert_eq!(MISSING_VALUE, map.get(3));
        assert_eq!(vec![3, 4, i64::MAX, MISSING_VALUE], map.multi_get(&[1, 2, 1_000_000, 3]));
        // insertClustersAcrossIndexPages: keys on both sides of 256-ID chunk and 131,072-ID index page boundaries, with
        // gaps of empty pages in between
        let keys = [1i64, 255, 256, 131_071, 131_072, 131_073, 1_000_000, 1_000_200];
        let puts: Vec<(i64, i64)> = keys.iter().enumerate().map(|(i, &k)| (k, i as i64 + 1)).collect();
        let map = with_map(create, &puts);
        for &(k, v) in &puts {
            assert_eq!(v, map.get(k), "key {k}");
        }
        for missing in
            [0i64, 2, 254, 257, 1_000, 131_070, 131_074, 500_000, 999_999, 1_000_001, 1_000_199, 1_000_201, 2_000_000]
        {
            assert_eq!(MISSING_VALUE, map.get(missing), "key {missing}");
        }
        // bigMultiInsert
        let puts: Vec<(i64, i64)> = (0..50_000).map(|i| (i * 4, i + 1)).collect();
        let map = with_map(create, &puts);
        let keys: Vec<i64> = puts.iter().map(|p| p.0).collect();
        let expected: Vec<i64> = puts.iter().map(|p| p.1).collect();
        assert_eq!(expected, map.multi_get(&keys));
    }

    #[test]
    fn type_from_id() {
        assert_eq!(LongLongMapType::Array, LongLongMapType::from_id("Array").unwrap());
        assert_eq!(LongLongMapType::Compact, LongLongMapType::from_id(" compact ").unwrap());
        assert_eq!(LongLongMapType::Compact, LongLongMapType::from_id("SparseArray").unwrap());
        assert_eq!(LongLongMapType::Compact, LongLongMapType::from_id("sortedtable").unwrap());
        assert!(LongLongMapType::from_id("bad").is_err());
    }

    #[test]
    fn all_implementations() {
        let dir = tempfile::tempdir().unwrap();
        for storage in Storage::VALUES {
            for map_type in LongLongMapType::VALUES {
                let variant = format!("{storage}-{map_type}");
                let params = StorageParams::new(dir.path().join(&variant), true);
                let estimate = crate::reader::osm::osm_reader::OsmReader::estimate_node_location_usage(
                    map_type,
                    storage,
                    70_000_000_000,
                    &params.path,
                );
                let usage = if storage == Storage::Mmap {
                    estimate.disk_usage()
                } else {
                    estimate.get(&[&crate::util::resource_usage::MEMORY])
                };
                match map_type {
                    LongLongMapType::Noop => {}
                    LongLongMapType::Compact => {
                        assert!(usage > 30e9 as u64 && usage < 50e9 as u64, "{variant}: {usage}");
                    }
                    LongLongMapType::Array => {
                        assert!(usage > 60e9 as u64 && usage < 120e9 as u64, "{variant}: {usage}");
                    }
                }
                let map = from(map_type, storage, &params).unwrap();
                {
                    let mut writer = map.new_writer();
                    writer.put(2, 3).unwrap();
                    writer.put(4, 5).unwrap();
                }
                if map_type != LongLongMapType::Noop {
                    assert_eq!(3, map.get(2), "{variant}");
                    assert_eq!(5, map.get(4), "{variant}");
                    assert!(map.new_writer().put(6, 7).is_err(), "{variant} write after read");
                }
            }
        }
    }

    #[test]
    #[should_panic]
    fn noop_get_panics() {
        noop().get(1);
    }
}
