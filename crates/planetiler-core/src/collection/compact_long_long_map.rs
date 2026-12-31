//! Port of `collection/CompactLongLongMap.java`: a [`LongLongMap`] that compresses values written in key order in
//! [blocks](super::compact_block) of 64 consecutive IDs, using delta encoding inside each block. This requires ~4-5
//! bytes per node location on OSM data however large the node ids get.
//!
//! Each writer must write keys in ascending order, and the keys it writes between two
//! [`finish_block`](LongLongMapWriter::finish_block) calls (pass 1: one PBF block) must not interleave with keys from
//! other blocks. [`LongLongMap::get_cached`] keeps the most recently decoded blocks, so most lookups for way nodes come
//! from the cache because nearby ways share nodes from the same blocks.
//!
//! Inspired by the node store in [osmflow](https://github.com/nyurik/osmflow).
//!
//! # Layout
//!
//! - **Blocks**: keys are grouped in aligned blocks of 64 (`key >> 6`), each encoded with
//!   [`compact_block`](super::compact_block).
//! - **Ranges**: a sequence of blocks one writer wrote between two `finish_block` calls, so its keys don't overlap any
//!   other range's. After its last block comes a table with one entry per block:
//!   - block number (`key / 64`) relative to the range's first block (2 bytes, so a range spans at most [`MAX_SPAN`]
//!     block numbers)
//!   - how many bytes before the table the block starts (2 bytes, so a range's blocks take at most [`MAX_SPAN`] bytes)
//! - **Pages**: each writer appends finished ranges to its own 256 KB pages in a [`PageStore`] (in memory or on disk).
//!   Writers share nothing but the page number counter until they are finished and hand their ranges to the map.
//! - **Directory**: a global index of the ranges in every writer's pages, created on the first read. It contains for
//!   each range, sorted by first key, the first key, the last key, and a reference packing (from the high bits down)
//!   the page number (34 bits), the position of the table in the page ([`PAGE_BITS`]) and the number of blocks minus 1
//!   ([`BLOCKS_BITS`]), so a lookup reads one table entry and nothing else from the table. It also holds "buckets" of
//!   the key space that point to the first range starting in each, to narrow the search.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use parking_lot::Mutex;

use super::compact_block::{self, Zigzag};
use super::long_long_map::{LongLongMap, LongLongMapWriter, MISSING_VALUE, ReadCache};
use super::page_store::{PageStore, Pages};
use super::storage::{Storage, StorageParams};

const BLOCK_BITS: u32 = 6;
const BLOCK_SIZE: usize = 1 << BLOCK_BITS;
const BLOCK_MASK: i64 = (1 << BLOCK_BITS) - 1;
// 256 KB pages are small enough that the last partially filled page of each writer doesn't matter.
const PAGE_BITS: u32 = 18;
const PAGE_SIZE: usize = 1 << PAGE_BITS;
/// 2 MB of decoded values per reader: enough to keep the blocks of the nodes nearby ways share.
const MAX_CACHE_SLOTS: u64 = 4096;
const TABLE_ENTRY_BYTES: usize = 4;
const MAX_SPAN: usize = 0xFFFF;
const BLOCKS_BITS: u32 = 12;
const MAX_BLOCKS: usize = 1 << BLOCKS_BITS;

/// The bit for `key` in its block's mask of present keys.
#[inline]
fn key_bit(key: i64) -> u64 {
    1 << (key & BLOCK_MASK)
}

#[inline]
fn block_value(key: i64, present_mask: u64, values: &[i64; BLOCK_SIZE]) -> i64 {
    let bit = key_bit(key);
    if present_mask & bit == 0 { MISSING_VALUE } else { values[(present_mask & (bit - 1)).count_ones() as usize] }
}

/// The keys one range holds and where to find it, the unit the directory indexes.
#[derive(Clone, Copy, Debug)]
struct Range {
    first_key: i64,
    last_key: i64,
    reference: u64,
}

impl Range {
    fn reference(page_number: u64, table_position: usize, blocks: usize) -> u64 {
        ((page_number << PAGE_BITS | table_position as u64) << BLOCKS_BITS) | (blocks as u64 - 1)
    }

    fn page_number(&self) -> usize {
        (self.reference >> (BLOCKS_BITS + PAGE_BITS)) as usize
    }

    fn table_position(&self) -> usize {
        (self.reference >> BLOCKS_BITS) as usize & (PAGE_SIZE - 1)
    }

    fn num_blocks(&self) -> usize {
        (self.reference as usize & (MAX_BLOCKS - 1)) + 1
    }

    /// Returns the position in `page` of the range's block number `target` (relative to its first block), or `None` if
    /// the range doesn't have it.
    #[inline]
    fn block_position(&self, page: &[u8], target: usize) -> Option<usize> {
        let table_position = self.table_position();
        let num_blocks = self.num_blocks();
        let read = |pos: usize| u16::from_le_bytes([page[pos], page[pos + 1]]) as usize;
        let block_number = |entry: usize| read(table_position + TABLE_ENTRY_BYTES * entry);
        // ranges of densely packed ids have every block, so block i is entry i
        let entry = if target < num_blocks && block_number(target) == target {
            target
        } else {
            let (mut low, mut high) = (0, num_blocks);
            loop {
                if low >= high {
                    return None;
                }
                let mid = (low + high) / 2;
                match block_number(mid).cmp(&target) {
                    std::cmp::Ordering::Less => low = mid + 1,
                    std::cmp::Ordering::Greater => high = mid,
                    std::cmp::Ordering::Equal => break mid,
                }
            }
        };
        Some(table_position - read(table_position + TABLE_ENTRY_BYTES * entry + 2))
    }
}

/// Everything readers need, built once all writers are finished.
struct Directory {
    pages: Pages,
    /// sorted by key, stored inline so a lookup touches one cache line per range it checks
    ranges: Vec<Range>,
    /// Ranges whose first key is in bucket `b` (`first_key >> bucket_shift == b`) start at `bucket_starts[b]`. Sized to
    /// about one range per bucket, so finding a range is one lookup and a short search instead of a binary search over
    /// all ranges.
    bucket_shift: u32,
    bucket_starts: Vec<u32>,
    cache_slots: usize,
}

impl Directory {
    fn new(pages: Pages, mut ranges: Vec<Range>, blocks: u64) -> Directory {
        ranges.sort_unstable_by_key(|r| r.first_key);
        for pair in ranges.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            assert!(
                b.first_key > a.last_key,
                "Nodes must be sorted ascending by ID, writers wrote overlapping ids {}-{} and {}-{}",
                a.first_key,
                a.last_key,
                b.first_key,
                b.last_key
            );
        }
        let max_key = ranges.last().map_or(0, |r| r.last_key);
        let mut bucket_shift = 0;
        while (max_key >> bucket_shift) as u64 > ranges.len() as u64 {
            bucket_shift += 1;
        }
        let num_buckets = (max_key >> bucket_shift) as usize + 1;
        let mut bucket_starts = Vec::with_capacity(num_buckets + 1);
        let mut range = 0;
        for bucket in 0..=num_buckets {
            while range < ranges.len() && ((ranges[range].first_key >> bucket_shift) as usize) < bucket {
                range += 1;
            }
            bucket_starts.push(u32::try_from(range).expect("fewer than 2^32 ranges"));
        }
        let cache_slots = blocks.clamp(1, MAX_CACHE_SLOTS).next_power_of_two() as usize;
        Directory { pages, ranges, bucket_shift, bucket_starts, cache_slots }
    }

    /// Returns the index of the range that includes `key`.
    #[inline]
    fn find_range(&self, key: i64) -> Option<usize> {
        let (first, last) = (self.ranges.first()?, self.ranges.last()?);
        if key < first.first_key || key > last.last_key {
            return None;
        }
        let bucket = (key >> self.bucket_shift) as usize;
        // the last range with first_key <= key is the one before this bucket's ranges or one of them
        let low = (self.bucket_starts[bucket] as usize).saturating_sub(1);
        let high = self.bucket_starts[bucket + 1] as usize;
        let range = low + self.ranges[low + 1..high.max(low + 1)].partition_point(|r| r.first_key <= key);
        (key <= self.ranges[range].last_key).then_some(range)
    }

    #[inline]
    fn range_contains(&self, range: usize, key: i64) -> bool {
        self.ranges.get(range).is_some_and(|r| r.first_key <= key && key <= r.last_key)
    }

    /// Decodes `block` from `range` into `out` and returns its mask of present keys (0 if the range doesn't have the
    /// block).
    #[inline]
    fn decode(&self, range: usize, block: i64, out: &mut [i64; BLOCK_SIZE], zigzag: &mut Zigzag) -> u64 {
        let range = self.ranges[range];
        let page = self.pages.get(range.page_number());
        let target = (block - (range.first_key >> BLOCK_BITS)) as usize;
        range.block_position(page, target).map_or(0, |position| compact_block::decode(page, position, out, zigzag))
    }

    /// Looks up one key, decoding its whole block.
    fn get(&self, key: i64) -> i64 {
        let Some(range) = self.find_range(key) else {
            return MISSING_VALUE;
        };
        let mut values = [0; BLOCK_SIZE];
        let present_mask = self.decode(range, key >> BLOCK_BITS, &mut values, &mut [0; 128]);
        block_value(key, present_mask, &values)
    }
}

#[derive(Clone, Copy)]
struct Slot {
    block: i64,
    present_mask: u64,
    /// the range the block was decoded from, since a block split between two ranges needs both
    range: usize,
}

const EMPTY_SLOT: Slot = Slot { block: -1, present_mask: 0, range: usize::MAX };

/// A direct-mapped cache of decoded blocks: block `n` goes in slot `n % slots`. Belongs to the map it was first used
/// with.
pub(crate) struct CompactCache {
    map_id: u64,
    slots: Box<[Slot]>,
    values: Box<[[i64; BLOCK_SIZE]]>,
    zigzag: Zigzag,
    last_range: usize,
}

impl CompactCache {
    fn new(map_id: u64, slots: usize) -> CompactCache {
        CompactCache {
            map_id,
            slots: vec![EMPTY_SLOT; slots].into_boxed_slice(),
            values: vec![[0; BLOCK_SIZE]; slots].into_boxed_slice(),
            zigzag: [0; 128],
            last_range: usize::MAX,
        }
    }

    #[inline]
    fn get(&mut self, directory: &Directory, key: i64) -> i64 {
        let block = key >> BLOCK_BITS;
        // the number of slots is a power of two
        let index = block as usize & (self.slots.len() - 1);
        let slot = self.slots[index];
        if slot.block == block {
            let bit = key_bit(key);
            if slot.present_mask & bit != 0 {
                return self.values[index][(slot.present_mask & (bit - 1)).count_ones() as usize];
            }
        }
        self.load(directory, key, block, index)
    }

    fn load(&mut self, directory: &Directory, key: i64, block: i64, index: usize) -> i64 {
        // consecutive lookups usually stay in the same range, so check it before searching the directory
        let range = if directory.range_contains(self.last_range, key) {
            Some(self.last_range)
        } else {
            directory.find_range(key)
        };
        let slot = &mut self.slots[index];
        let Some(range) = range else {
            return MISSING_VALUE;
        };
        if slot.block == block && slot.range == range {
            return MISSING_VALUE;
        }
        self.last_range = range;
        let values = &mut self.values[index];
        let present_mask = directory.decode(range, block, values, &mut self.zigzag);
        *slot = Slot { block, present_mask, range };
        block_value(key, present_mask, values)
    }
}

/// What writers hand to the map when they finish.
#[derive(Default)]
struct Written {
    ranges: Vec<Range>,
    blocks: u64,
    error: Option<String>,
}

/// Sorted-input, parallel-write compressed node map, see
/// [`LongLongMapType::Compact`](super::long_long_map::LongLongMapType).
pub struct CompactLongLongMap {
    id: u64,
    // declared before `store` so the mapping is released before the store deletes its file
    directory: OnceLock<Directory>,
    store: PageStore,
    next_page_number: AtomicU64,
    written: Mutex<Written>,
    sealed: AtomicBool,
    open_writers: AtomicUsize,
}

impl CompactLongLongMap {
    /// Creates a map that keeps its pages in `storage` (in the file at `params.path` for [`Storage::Mmap`]).
    pub fn new(storage: Storage, params: &StorageParams) -> anyhow::Result<CompactLongLongMap> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Ok(CompactLongLongMap {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            directory: OnceLock::new(),
            store: PageStore::create(storage, params)?,
            next_page_number: AtomicU64::new(0),
            written: Mutex::new(Written::default()),
            sealed: AtomicBool::new(false),
            open_writers: AtomicUsize::new(0),
        })
    }

    #[inline]
    fn directory(&self) -> &Directory {
        self.directory.get_or_init(|| {
            let mut written = self.written.lock();
            assert_eq!(0, self.open_writers.load(Ordering::Acquire), "cannot read while writers are still open");
            if let Some(error) = &written.error {
                panic!("Failed to write node map: {error}");
            }
            self.sealed.store(true, Ordering::Release);
            let pages = self.store.finish().unwrap_or_else(|e| panic!("Unable to map node map: {e}"));
            Directory::new(pages, std::mem::take(&mut written.ranges), written.blocks)
        })
    }
}

impl LongLongMap for CompactLongLongMap {
    fn new_writer(&self) -> Box<dyn LongLongMapWriter + '_> {
        // register under the lock the directory is built under
        let _written = self.written.lock();
        self.open_writers.fetch_add(1, Ordering::AcqRel);
        Box::new(Writer::new(self))
    }

    /// Decodes the key's whole block on every call, so use [`LongLongMap::get_cached`] for many lookups.
    fn get(&self, key: i64) -> i64 {
        self.directory().get(key)
    }

    #[inline]
    fn get_cached(&self, key: i64, cache: &mut ReadCache) -> i64 {
        let directory = self.directory();
        let cache = match &mut cache.compact {
            Some(cache) if cache.map_id == self.id => cache,
            slot => slot.insert(Box::new(CompactCache::new(self.id, directory.cache_slots))),
        };
        cache.get(directory, key)
    }

    fn disk_usage_bytes(&self) -> u64 {
        self.store.disk_usage_bytes()
    }

    fn estimate_memory_usage_bytes(&self) -> u64 {
        let directory = self.directory.get().map_or(0, |d| {
            (d.ranges.len() * size_of::<Range>() + d.bucket_starts.len() * 4 + d.pages.len() * 16) as u64
        });
        self.store.estimate_memory_usage_bytes() + directory
    }
}

/// The open range: its blocks are already in the page, [`Writer::finish_range`] appends its table.
#[derive(Default)]
struct OpenRange {
    /// each block's number minus the range's first block number, and its position in the page minus the range's start
    table: Vec<(u16, u16)>,
    first_key: i64,
    last_key: i64,
    first_block: i64,
    start: usize,
}

/// Collects one 64-key block at a time and encodes it into this writer's own page.
struct Writer<'a> {
    map: &'a CompactLongLongMap,
    ranges: Vec<Range>,
    blocks: u64,
    values: [i64; BLOCK_SIZE],
    /// the page being filled, allocated on the first block so threads that get no nodes cost nothing
    page: Vec<u8>,
    page_number: Option<u64>,
    page_position: usize,
    range: OpenRange,
    last_key: i64,
    /// the 64-key block being collected
    current_block: i64,
    present_mask: u64,
    value_count: usize,
    finished: bool,
}

impl<'a> Writer<'a> {
    fn new(map: &'a CompactLongLongMap) -> Writer<'a> {
        Writer {
            map,
            ranges: Vec::new(),
            blocks: 0,
            values: [0; BLOCK_SIZE],
            page: Vec::new(),
            page_number: None,
            page_position: 0,
            range: OpenRange::default(),
            last_key: -1,
            current_block: -1,
            present_mask: 0,
            value_count: 0,
            finished: false,
        }
    }

    fn write_block(&mut self) -> anyhow::Result<()> {
        if self.value_count == 0 {
            return Ok(());
        }
        if !self.range.table.is_empty() && !self.range_has_room_for_block() {
            self.finish_range();
        }
        // the page needs room for the block, the range's table with it, and the decoding padding
        let table_bytes = TABLE_ENTRY_BYTES * (self.range.table.len() + 1);
        if self.page_position + compact_block::MAX_BYTES + table_bytes + compact_block::PADDING > PAGE_SIZE {
            self.finish_range();
            self.finish_page()?;
        }
        if self.page.is_empty() {
            self.page = vec![0; PAGE_SIZE];
        }
        let block = self.current_block;
        if self.range.table.is_empty() {
            // the range's reference holds its page number, so reserve one before the page is stored
            if self.page_number.is_none() {
                self.page_number = Some(self.map.next_page_number.fetch_add(1, Ordering::Relaxed));
            }
            self.range.first_block = block;
            self.range.first_key = (block << BLOCK_BITS) | self.present_mask.trailing_zeros() as i64;
            self.range.start = self.page_position;
        }
        self.range
            .table
            .push(((block - self.range.first_block) as u16, (self.page_position - self.range.start) as u16));
        self.page_position = compact_block::encode(&mut self.page, self.page_position, self.present_mask, &self.values);
        self.range.last_key = (block << BLOCK_BITS) | (63 - self.present_mask.leading_zeros() as i64);
        self.present_mask = 0;
        self.value_count = 0;
        Ok(())
    }

    /// Whether the range's 16-bit table entries can still point to the current block.
    fn range_has_room_for_block(&self) -> bool {
        self.range.table.len() < MAX_BLOCKS
            && self.current_block - self.range.first_block <= MAX_SPAN as i64
            && self.page_position - self.range.start + compact_block::MAX_BYTES <= MAX_SPAN
    }

    fn finish_range(&mut self) {
        let blocks = self.range.table.len();
        if blocks == 0 {
            return;
        }
        let table_position = self.page_position;
        let range_length = table_position - self.range.start;
        for &(number, position) in &self.range.table {
            let entry = &mut self.page[self.page_position..self.page_position + TABLE_ENTRY_BYTES];
            entry[..2].copy_from_slice(&number.to_le_bytes());
            entry[2..].copy_from_slice(&((range_length - position as usize) as u16).to_le_bytes());
            self.page_position += TABLE_ENTRY_BYTES;
        }
        let page_number = self.page_number.expect("page reserved when the range started");
        self.ranges.push(Range {
            first_key: self.range.first_key,
            last_key: self.range.last_key,
            reference: Range::reference(page_number, table_position, blocks),
        });
        self.blocks += blocks as u64;
        self.range.table.clear();
    }

    fn finish_page(&mut self) -> anyhow::Result<()> {
        if let Some(number) = self.page_number.take() {
            let end = self.page_position + compact_block::PADDING;
            self.page[self.page_position..end].fill(0);
            self.page_position = 0;
            self.map.store.put(number as usize, &self.page[..end])?;
        }
        Ok(())
    }

    fn finish_all(&mut self) -> anyhow::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let result = self.finish_block().and_then(|()| self.finish_page());
        let mut written = self.map.written.lock();
        match &result {
            Ok(()) => {
                written.ranges.append(&mut self.ranges);
                written.blocks += self.blocks;
            }
            Err(e) => written.error = Some(format!("{e:#}")),
        }
        self.map.open_writers.fetch_sub(1, Ordering::AcqRel);
        result
    }
}

impl LongLongMapWriter for Writer<'_> {
    #[inline]
    fn put(&mut self, key: i64, value: i64) -> anyhow::Result<()> {
        if self.finished || self.map.sealed.load(Ordering::Relaxed) {
            anyhow::bail!("Cannot write to the node map after it has been read or the writer finished");
        }
        if key <= self.last_key {
            anyhow::bail!("Nodes must be sorted ascending by ID, {key} came after {}", self.last_key);
        }
        let block = key >> BLOCK_BITS;
        if block != self.current_block {
            self.write_block()?;
            self.current_block = block;
        }
        self.present_mask |= key_bit(key);
        self.values[self.value_count] = value;
        self.value_count += 1;
        self.last_key = key;
        Ok(())
    }

    fn finish_block(&mut self) -> anyhow::Result<()> {
        self.write_block()?;
        self.finish_range();
        self.current_block = -1;
        self.last_key = -1;
        Ok(())
    }

    fn finish(&mut self) -> anyhow::Result<()> {
        self.finish_all()
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        // an error is kept in the map and reported on the first read
        let _ = self.finish_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::long_long_map::tests::run_sequential_tests;

    fn new_map(dir: &std::path::Path, storage: Storage) -> CompactLongLongMap {
        CompactLongLongMap::new(storage, &StorageParams::new(dir.join("node.db"), true)).unwrap()
    }

    fn check(map: &CompactLongLongMap, expected: &std::collections::BTreeMap<i64, i64>, keys: &[i64]) {
        let mut cache = ReadCache::default();
        for &key in keys {
            let value = expected.get(&key).copied().unwrap_or(MISSING_VALUE);
            assert_eq!(value, map.get(key), "get {key}");
            assert_eq!(value, map.get_cached(key, &mut cache), "cached {key}");
        }
    }

    /// keys around every written key, in order and reversed
    fn probes(expected: &std::collections::BTreeMap<i64, i64>) -> Vec<i64> {
        let mut keys: Vec<i64> = expected.keys().flat_map(|&k| [k - 1, k, k + 1, k + 64]).collect();
        keys.extend([-100, -64, -1, 0, i64::MAX, i64::MIN + 1]);
        let reversed: Vec<i64> = keys.iter().rev().copied().collect();
        keys.extend(reversed);
        keys
    }

    #[test]
    fn sequential() {
        for storage in Storage::VALUES {
            run_sequential_tests(&|p| Box::new(new_map(p, storage)));
        }
    }

    #[test]
    fn parallel() {
        for storage in Storage::VALUES {
            crate::collection::array_long_long_map_mmap::tests::run_parallel_tests(
                &|p| Box::new(new_map(p, storage)),
                false,
            );
        }
    }

    #[test]
    fn many_ranges_pages_and_gaps() {
        for storage in Storage::VALUES {
            let dir = tempfile::tempdir().unwrap();
            let map = new_map(dir.path(), storage);
            let mut expected = std::collections::BTreeMap::new();
            // blocks handed out alternately to two writers, with gaps wider than a range can span
            {
                let mut writers = [map.new_writer(), map.new_writer()];
                let mut key = 0i64;
                for block in 0..200 {
                    let writer = &mut writers[block % 2];
                    for i in 0..1000i64 {
                        key += if i % 300 == 299 { 70_000 * 64 } else { 1 + (i * 7 + block as i64) % 9 / 8 * 100 };
                        let value = (key * 31) ^ (i << 40);
                        writer.put(key, value).unwrap();
                        expected.insert(key, value);
                    }
                    writer.finish_block().unwrap();
                }
            }
            assert!(map.directory().pages.len() > 1);
            let keys = probes(&expected);
            check(&map, &expected, &keys);
        }
    }

    #[test]
    fn block_split_between_two_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let map = new_map(dir.path(), Storage::Ram);
        {
            let mut writer = map.new_writer();
            writer.put(10, 1).unwrap();
            writer.put(11, 2).unwrap();
            writer.finish_block().unwrap();
            writer.put(12, 3).unwrap();
            writer.finish_block().unwrap();
            // a later block may hold lower keys
            writer.put(1, 4).unwrap();
        }
        let expected = [(1, 4), (10, 1), (11, 2), (12, 3)].into();
        check(&map, &expected, &[1, 10, 11, 12, 13, 10, 12, 1, 9, 2]);
    }

    #[test]
    fn cache_is_not_shared_between_maps() {
        let dir = tempfile::tempdir().unwrap();
        let a = new_map(dir.path(), Storage::Ram);
        let b = new_map(dir.path(), Storage::Ram);
        a.new_writer().put(1, 2).unwrap();
        b.new_writer().put(1, 3).unwrap();
        let mut cache = ReadCache::default();
        assert_eq!(2, a.get_cached(1, &mut cache));
        assert_eq!(3, b.get_cached(1, &mut cache));
        assert_eq!(2, a.get_cached(1, &mut cache));
    }

    #[test]
    fn rejects_unordered_and_late_writes() {
        let dir = tempfile::tempdir().unwrap();
        let map = new_map(dir.path(), Storage::Ram);
        {
            let mut writer = map.new_writer();
            writer.put(5, 1).unwrap();
            assert!(writer.put(5, 1).is_err());
            assert!(writer.put(4, 1).is_err());
            assert!(writer.put(-5, 1).is_err());
        }
        assert_eq!(1, map.get(5));
        assert!(map.new_writer().put(6, 1).is_err());
    }

    #[test]
    #[should_panic(expected = "overlapping ids")]
    fn rejects_interleaved_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let map = new_map(dir.path(), Storage::Ram);
        {
            let mut a = map.new_writer();
            let mut b = map.new_writer();
            a.put(1, 1).unwrap();
            a.put(1000, 1).unwrap();
            b.put(500, 1).unwrap();
        }
        map.get(1);
    }

    #[test]
    #[should_panic(expected = "cannot read while writers are still open")]
    fn read_with_open_writer_panics() {
        let dir = tempfile::tempdir().unwrap();
        let map = new_map(dir.path(), Storage::Ram);
        let mut writer = map.new_writer();
        writer.put(1, 2).unwrap();
        map.get(1);
    }

    #[test]
    fn stores_dense_locations_compactly() {
        let dir = tempfile::tempdir().unwrap();
        let map = new_map(dir.path(), Storage::Mmap);
        {
            let mut writer = map.new_writer();
            for i in 0..1_000_000i64 {
                writer.put(i, ((1000 + i % 100) << 32) | (2000 + i % 77)).unwrap();
            }
        }
        map.get(0);
        assert!(map.disk_usage_bytes() < 3_000_000, "{}", map.disk_usage_bytes());
        assert!(dir.path().join("node.db").exists());
        drop(map);
        assert!(!dir.path().join("node.db").exists());
    }
}
