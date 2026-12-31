//! Port of `collection/SortedRuns.java` and `collection/StagedFeatures.java` (upstream #1754, #1755): features sorted
//! by key (unsigned) then value bytes, stored as sorted runs that readers merge one tile range at a time.
//!
//! Each writing thread stages the features it gets in memory, and once they reach `max_run_bytes` (or the writer is
//! closed) sorts them and stores them as a run, so there is no separate sort stage. After every writer is closed, any
//! number of threads can each merge a different range of tiles with [`SortedRuns::iterator`], using
//! [`SortedRuns::for_each_tile_range`] to split the work into ranges of about the same size.
//!
//! A run is a sequence of spans of `key: u64 LE, len: u32 LE, value` records. A span starts at the first feature of a
//! tile and holds at least [`SPAN_BYTES`] unless it is the last one, so the index of span start tiles splits the run
//! into slices of whole tiles. Run files are the spans (each optionally lz4-compressed on its own), then the index (the
//! first tile, uncompressed start and file position of each span, as `u64 LE`), then the number of spans (`u32 LE`) and
//! a compressed flag. They are read through a memory map. Without a directory (`--features_in_memory`, tests) runs
//! stay on the heap.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use anyhow::{Context, ensure};
use crossbeam_channel::{Receiver, Sender, bounded};
use memmap2::Mmap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use super::long_merger;
use super::sortable_feature::SortableFeature;
use crate::config::planetiler_config::PlanetilerConfig;
use crate::stats::counter::{Counter, ThreadCounter};
use crate::stats::process_info;

/// One past the largest tile ID that a feature key can hold.
pub const END_TILE: u64 = 1 << 33;
/// Number of key bits below the tile ID.
const TILE_SHIFT: u32 = 31;
const HEADER_BYTES: usize = 12;
/// Bigger spans make the index smaller but make readers read more than they need at the edges of a tile range.
pub const SPAN_BYTES: usize = 16 * 1024;
const FOOTER_BYTES: usize = 5;
const WRITE_BUFFER_BYTES: usize = 1 << 20;

/// A boxed iterator over sorted features. It panics if a temporary file is corrupt (Java throws
/// `UncheckedIOException`).
pub type FeatureIter = Box<dyn Iterator<Item = SortableFeature> + Send>;

#[inline]
fn tile_of(key: u64) -> u64 {
    key >> TILE_SHIFT
}

/// A range of tiles from `start_tile` (inclusive) to `end_tile` (exclusive) holding `bytes` of features.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileRange {
    pub start_tile: u64,
    pub end_tile: u64,
    pub bytes: u64,
}

/// A feature staged in memory: its key and where its value is.
struct Entry {
    key: u64,
    offset: u32,
    len: u32,
}

/// Features that one writer has accepted but not yet stored in a run.
#[derive(Default)]
struct Staged {
    values: Vec<u8>,
    entries: Vec<Entry>,
}

impl Staged {
    fn add(&mut self, key: i64, value: &[u8]) -> anyhow::Result<()> {
        // consecutive features often have the same value (ocean fills in every tile), so only store it once
        let repeat =
            self.entries.last().filter(|e| e.len as usize == value.len() && self.value(e) == value).map(|e| e.offset);
        let offset = match repeat {
            Some(offset) => offset,
            None => {
                let offset = u32::try_from(self.values.len()).context("too many staged feature bytes")?;
                self.values.extend_from_slice(value);
                offset
            }
        };
        let len = u32::try_from(value.len()).context("feature too large")?;
        self.entries.push(Entry { key: key as u64, offset, len });
        Ok(())
    }

    #[inline]
    fn value(&self, e: &Entry) -> &[u8] {
        &self.values[e.offset as usize..e.offset as usize + e.len as usize]
    }

    fn memory_bytes(&self) -> usize {
        self.values.len() + self.entries.len() * size_of::<Entry>()
    }

    /// Sorts by key (unsigned), then by value bytes so that a run does not depend on the order features arrived in.
    fn sort(&mut self) {
        let values = &self.values;
        let value = |e: &Entry| &values[e.offset as usize..e.offset as usize + e.len as usize];
        self.entries.sort_unstable_by(|a, b| {
            a.key.cmp(&b.key).then_with(|| {
                if a.offset == b.offset && a.len == b.len { std::cmp::Ordering::Equal } else { value(a).cmp(value(b)) }
            })
        });
    }

    fn clear(&mut self) {
        self.values.clear();
        self.entries.clear();
    }
}

enum Data {
    Heap(Vec<u8>),
    Mapped(Mmap),
}

/// A sorted run.
struct Run {
    /// The first tile in each span.
    tiles: Vec<u64>,
    /// Where each span starts in the uncompressed run, plus the total length.
    starts: Vec<u64>,
    /// Where each span starts in `data`, plus the total length.
    positions: Vec<u64>,
    data: Data,
    compressed: bool,
    path: Option<PathBuf>,
}

impl Run {
    fn spans(&self) -> usize {
        self.tiles.len()
    }

    /// Uncompressed bytes of the run.
    fn bytes(&self) -> u64 {
        self.starts[self.spans()]
    }

    fn data(&self) -> &[u8] {
        match &self.data {
            Data::Heap(data) => data,
            Data::Mapped(map) => map,
        }
    }

    fn map(file: &File) -> io::Result<Mmap> {
        // SAFETY: run files are private temp files that are not modified once written.
        unsafe { Mmap::map(file) }
    }

    /// Reads a run file written by [`RunBuilder`].
    fn open(path: PathBuf) -> anyhow::Result<Run> {
        let map = Run::map(&File::open(&path)?)?;
        let footer = map.len().checked_sub(FOOTER_BYTES).context("truncated run file")?;
        let spans = u32::from_le_bytes(map[footer..footer + 4].try_into()?) as usize;
        let compressed = map[footer + 4] != 0;
        let index = footer.checked_sub((3 * spans + 2) * 8).context("truncated run file")?;
        let mut numbers = map[index..footer].as_chunks::<8>().0.iter().map(|b| u64::from_le_bytes(*b));
        let tiles: Vec<u64> = numbers.by_ref().take(spans).collect();
        let starts: Vec<u64> = numbers.by_ref().take(spans + 1).collect();
        let positions: Vec<u64> = numbers.collect();
        ensure!(
            starts.is_sorted() && positions.is_sorted() && positions[spans] == index as u64,
            "corrupt run file index"
        );
        Ok(Run { tiles, starts, positions, data: Data::Mapped(map), compressed, path: Some(path) })
    }
}

/// Cuts sorted records into spans that start at tile boundaries and writes them to `out`.
struct RunBuilder<W: Write> {
    out: W,
    compress: bool,
    tiles: Vec<u64>,
    starts: Vec<u64>,
    positions: Vec<u64>,
    span: Vec<u8>,
    bytes: u64,
    written: u64,
}

impl<W: Write> RunBuilder<W> {
    fn build(out: W, compress: bool, staged: &Staged) -> io::Result<Self> {
        let mut builder = RunBuilder {
            out,
            compress,
            tiles: Vec::new(),
            starts: Vec::new(),
            positions: Vec::new(),
            span: Vec::with_capacity(2 * SPAN_BYTES),
            bytes: 0,
            written: 0,
        };
        let mut last_tile = None;
        for entry in &staged.entries {
            let tile = tile_of(entry.key);
            if last_tile != Some(tile) {
                if builder.span.len() >= SPAN_BYTES {
                    builder.finish_span()?;
                }
                if builder.span.is_empty() {
                    builder.tiles.push(tile);
                    builder.starts.push(builder.bytes);
                }
                last_tile = Some(tile);
            }
            builder.span.extend_from_slice(&entry.key.to_le_bytes());
            builder.span.extend_from_slice(&entry.len.to_le_bytes());
            builder.span.extend_from_slice(staged.value(entry));
            builder.bytes += (HEADER_BYTES + entry.len as usize) as u64;
        }
        builder.finish_span()?;
        builder.starts.push(builder.bytes);
        builder.positions.push(builder.written);
        Ok(builder)
    }

    fn finish_span(&mut self) -> io::Result<()> {
        if self.span.is_empty() {
            return Ok(());
        }
        self.positions.push(self.written);
        if self.compress {
            let compressed = lz4_flex::block::compress(&self.span);
            self.out.write_all(&compressed)?;
            self.written += compressed.len() as u64;
        } else {
            self.out.write_all(&self.span)?;
            self.written += self.span.len() as u64;
        }
        self.span.clear();
        Ok(())
    }

    /// Writes the index and footer, returning the number of bytes they take.
    fn write_index(&mut self) -> io::Result<u64> {
        for &n in self.tiles.iter().chain(&self.starts).chain(&self.positions) {
            self.out.write_all(&n.to_le_bytes())?;
        }
        let spans = u32::try_from(self.tiles.len()).map_err(io::Error::other)?;
        self.out.write_all(&spans.to_le_bytes())?;
        self.out.write_all(&[u8::from(self.compress)])?;
        Ok(((self.tiles.len() + self.starts.len() + self.positions.len()) * 8 + FOOTER_BYTES) as u64)
    }
}

/// Reads one run's features with tiles in a range.
struct Cursor {
    run: Arc<Run>,
    span: usize,
    end_tile: u64,
    /// The remaining records of the current span, in the run's data or in `buffer` if the run is compressed.
    pos: usize,
    end: usize,
    buffer: Vec<u8>,
}

impl Cursor {
    fn new(run: Arc<Run>, start_tile: u64, end_tile: u64) -> Option<Cursor> {
        // the span before the insertion point may hold the first tiles in the range
        let span = run.tiles.binary_search(&start_tile).unwrap_or_else(|i| i.saturating_sub(1));
        if span >= run.spans() || run.tiles[span] >= end_tile {
            return None;
        }
        let mut cursor = Cursor { run, span, end_tile, pos: 0, end: 0, buffer: Vec::new() };
        cursor.load_span();
        while cursor.pos < cursor.end {
            let (key, len) = cursor.header();
            if tile_of(key) >= start_tile {
                break;
            }
            cursor.pos += HEADER_BYTES + len;
        }
        Some(cursor)
    }

    fn load_span(&mut self) {
        let run = &*self.run;
        let range = run.positions[self.span] as usize..run.positions[self.span + 1] as usize;
        if run.compressed {
            let len = (run.starts[self.span + 1] - run.starts[self.span]) as usize;
            self.buffer.resize(len, 0);
            let read = lz4_flex::block::decompress_into(&run.data()[range], &mut self.buffer)
                .expect("corrupt compressed feature run");
            assert_eq!(read, len, "corrupt compressed feature run");
            (self.pos, self.end) = (0, len);
        } else {
            (self.pos, self.end) = (range.start, range.end);
        }
    }

    #[inline]
    fn records(&self) -> &[u8] {
        if self.run.compressed { &self.buffer } else { self.run.data() }
    }

    #[inline]
    fn header(&self) -> (u64, usize) {
        let header = &self.records()[self.pos..self.pos + HEADER_BYTES];
        let key = u64::from_le_bytes(header[..8].try_into().unwrap());
        let len = u32::from_le_bytes(header[8..].try_into().unwrap());
        (key, len as usize)
    }
}

impl Iterator for Cursor {
    type Item = SortableFeature;

    #[inline]
    fn next(&mut self) -> Option<SortableFeature> {
        while self.pos >= self.end {
            if self.span + 1 >= self.run.spans() || self.run.tiles[self.span + 1] >= self.end_tile {
                return None;
            }
            self.span += 1;
            self.load_span();
        }
        let (key, len) = self.header();
        if tile_of(key) >= self.end_tile {
            return None;
        }
        let start = self.pos + HEADER_BYTES;
        let value = self.records()[start..start + len].to_vec();
        self.pos = start + len;
        Some(SortableFeature::new(key as i64, value))
    }
}

/// A counting semaphore built on a bounded channel of tokens.
struct Semaphore {
    tx: Sender<()>,
    rx: Receiver<()>,
}

impl Semaphore {
    fn new(permits: usize) -> Semaphore {
        let (tx, rx) = bounded(permits);
        for _ in 0..permits {
            tx.send(()).unwrap();
        }
        Semaphore { tx, rx }
    }

    fn acquire(&self) -> Permit<'_> {
        self.rx.recv().expect("semaphore channel open");
        Permit(self)
    }
}

struct Permit<'a>(&'a Semaphore);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let _ = self.0.tx.send(());
    }
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    runs: Vec<String>,
    features: u64,
}

/// Sorted runs of features, see the [module docs](self).
pub struct SortedRuns {
    /// Directory for run files, or `None` to keep runs on the heap.
    dir: Option<PathBuf>,
    compress: bool,
    keep_files: bool,
    max_run_bytes: usize,
    file_writers: Semaphore,
    runs: Mutex<Vec<Arc<Run>>>,
    features: Counter,
    restored_features: AtomicU64,
    disk_bytes: AtomicU64,
    heap_bytes: AtomicU64,
    run_number: AtomicUsize,
}

impl SortedRuns {
    /// Creates runs in `temp_dir` (or in memory with `--features_in_memory`) using settings from `config`.
    pub fn new(temp_dir: &Path, reuse_existing: bool, config: &PlanetilerConfig) -> anyhow::Result<SortedRuns> {
        // all writers together stage about 1/16 of memory
        let writers = config.feature_process_threads.max(1) as u64;
        let max_run_bytes = (process_info::get_max_memory_bytes() / 16 / writers).clamp(1_000_000, 1_000_000_000);
        if config.features_in_memory {
            info!("Holding rendered features in memory");
            return Ok(Self::in_memory_with_run_size(max_run_bytes as usize));
        }
        if reuse_existing {
            info!("Reusing feature runs at {}", temp_dir.display());
        } else if temp_dir.exists() {
            std::fs::remove_dir_all(temp_dir).with_context(|| format!("Unable to delete {temp_dir:?}"))?;
        }
        let max_file_writers =
            if config.parallel_temp_io { config.feature_process_threads } else { config.sort_max_writers };
        Self::with_options(
            temp_dir,
            config.compress_temp_storage,
            config.reuse_feature_db || reuse_existing,
            max_run_bytes as usize,
            max_file_writers,
        )
    }

    /// Creates runs in files in `dir` with explicit options.
    pub fn with_options(
        dir: &Path,
        compress: bool,
        keep_files: bool,
        max_run_bytes: usize,
        max_file_writers: usize,
    ) -> anyhow::Result<SortedRuns> {
        std::fs::create_dir_all(dir).with_context(|| format!("Unable to initialize feature DB directory {dir:?}"))?;
        let mut runs = Self::in_memory_with_run_size(max_run_bytes);
        runs.dir = Some(dir.to_path_buf());
        runs.compress = compress;
        runs.keep_files = keep_files;
        runs.file_writers = Semaphore::new(max_file_writers.max(1));
        Ok(runs)
    }

    /// Creates runs that stay on the heap.
    pub fn in_memory() -> SortedRuns {
        Self::in_memory_with_run_size(100_000_000)
    }

    fn in_memory_with_run_size(max_run_bytes: usize) -> SortedRuns {
        SortedRuns {
            dir: None,
            compress: false,
            keep_files: false,
            // staged value offsets are 32 bits
            max_run_bytes: max_run_bytes.min(1 << 30),
            file_writers: Semaphore::new(1),
            runs: Mutex::new(Vec::new()),
            features: Counter::new(),
            restored_features: AtomicU64::new(0),
            disk_bytes: AtomicU64::new(0),
            heap_bytes: AtomicU64::new(0),
            run_number: AtomicUsize::new(0),
        }
    }

    /// Returns a writer for one thread to add features with.
    pub fn writer_for_thread(&self) -> RunWriter<'_> {
        RunWriter { sorter: self, staged: Staged::default(), features: self.features.counter_for_thread() }
    }

    pub fn num_features_written(&self) -> u64 {
        self.features.get() as u64 + self.restored_features.load(Ordering::Relaxed)
    }

    pub fn num_runs(&self) -> usize {
        self.runs.lock().len()
    }

    /// Total uncompressed bytes of all runs.
    pub fn total_bytes(&self) -> u64 {
        self.runs.lock().iter().map(|r| r.bytes()).sum()
    }

    pub fn disk_usage_bytes(&self) -> u64 {
        self.disk_bytes.load(Ordering::Relaxed)
    }

    pub fn estimate_memory_usage_bytes(&self) -> u64 {
        self.heap_bytes.load(Ordering::Relaxed)
    }

    /// Splits all tiles into consecutive ranges of whole tiles holding about `target_bytes` of features each, in tile
    /// order, and passes them to `consumer` until it returns false.
    ///
    /// A range ends before the span of some run that would push it past the target, so a tile bigger than the target
    /// gets a range (nearly) to itself. Byte counts are exact to within one span per run at each end.
    pub fn for_each_tile_range(&self, target_bytes: u64, mut consumer: impl FnMut(TileRange) -> bool) {
        let runs = self.runs.lock().clone();
        let mut next_span = vec![0; runs.len()];
        let mut heap: BinaryHeap<Reverse<(u64, usize)>> =
            runs.iter().enumerate().filter(|(_, r)| r.spans() > 0).map(|(i, r)| Reverse((r.tiles[0], i))).collect();
        let (mut start_tile, mut bytes) = (0, 0);
        while let Some(&Reverse((tile, _))) = heap.peek() {
            let mut bytes_from_tile = 0;
            // take all spans starting at this tile
            while let Some(&Reverse((t, i))) = heap.peek() {
                if t != tile {
                    break;
                }
                heap.pop();
                let span = next_span[i];
                next_span[i] += 1;
                bytes_from_tile += runs[i].starts[span + 1] - runs[i].starts[span];
                if let Some(&next) = runs[i].tiles.get(span + 1) {
                    heap.push(Reverse((next, i)));
                }
            }
            if bytes > 0 && bytes + bytes_from_tile > target_bytes {
                if !consumer(TileRange { start_tile, end_tile: tile, bytes }) {
                    return;
                }
                start_tile = tile;
                bytes = 0;
            }
            bytes += bytes_from_tile;
        }
        if bytes > 0 {
            consumer(TileRange { start_tile, end_tile: END_TILE, bytes });
        }
    }

    /// Returns the features with tiles in `[start_tile, end_tile)` in sorted order.
    pub fn iterator(&self, start_tile: u64, end_tile: u64) -> FeatureIter {
        let cursors: Vec<Cursor> =
            self.runs.lock().iter().filter_map(|r| Cursor::new(r.clone(), start_tile, end_tile)).collect();
        Box::new(long_merger::merge_iterators(cursors, SortableFeature::compare_bytes))
    }

    /// Writes a manifest of the run files to `path` so a later run can [`SortedRuns::restore`] them.
    pub fn save_manifest(&self, path: &Path) -> anyhow::Result<()> {
        let runs = self
            .runs
            .lock()
            .iter()
            .map(|r| {
                let name = r.path.as_ref().and_then(|p| p.file_name()).context("Features held in memory")?;
                Ok(name.to_string_lossy().into_owned())
            })
            .collect::<anyhow::Result<_>>()?;
        let manifest = Manifest { runs, features: self.num_features_written() };
        let file = File::create(path).with_context(|| format!("Unable to save run manifest to {path:?}"))?;
        serde_json::to_writer(BufWriter::new(file), &manifest)
            .with_context(|| format!("Unable to save run manifest to {path:?}"))
    }

    /// Adds the runs listed in a manifest from [`SortedRuns::save_manifest`].
    pub fn restore(&self, path: &Path) -> anyhow::Result<()> {
        let dir = self.dir.as_ref().context("Features held in memory can't be reused")?;
        let file = File::open(path).with_context(|| format!("Unable to load run manifest from {path:?}"))?;
        let manifest: Manifest = serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("Unable to load run manifest from {path:?}"))?;
        let mut runs = self.runs.lock();
        for name in manifest.runs {
            let path = dir.join(name);
            let run = Run::open(path.clone()).with_context(|| format!("Unable to read run {path:?}"))?;
            self.disk_bytes.fetch_add(run.data().len() as u64, Ordering::Relaxed);
            runs.push(Arc::new(run));
        }
        self.restored_features.fetch_add(manifest.features, Ordering::Relaxed);
        Ok(())
    }

    fn store(&self, staged: &mut Staged) -> anyhow::Result<()> {
        staged.sort();
        let size = staged.memory_bytes();
        let run = match &self.dir {
            None => {
                let builder = RunBuilder::build(Vec::with_capacity(size), false, staged)?;
                let RunBuilder { out, tiles, starts, positions, .. } = builder;
                self.heap_bytes.fetch_add(out.capacity() as u64, Ordering::Relaxed);
                Run { tiles, starts, positions, data: Data::Heap(out), compressed: false, path: None }
            }
            Some(dir) => {
                let path = dir.join(format!("run{}", self.run_number.fetch_add(1, Ordering::Relaxed) + 1));
                let _permit = self.file_writers.acquire();
                self.write_run(path.clone(), staged).with_context(|| format!("Unable to write run {path:?}"))?
            }
        };
        self.runs.lock().push(Arc::new(run));
        Ok(())
    }

    fn write_run(&self, path: PathBuf, staged: &Staged) -> io::Result<Run> {
        let file = File::options().read(true).write(true).create(true).truncate(true).open(&path)?;
        let mut builder = RunBuilder::build(BufWriter::with_capacity(WRITE_BUFFER_BYTES, file), self.compress, staged)?;
        let index_bytes = builder.write_index()?;
        let RunBuilder { out, tiles, starts, positions, written, compress, .. } = builder;
        let file = out.into_inner().map_err(|e| e.into_error())?;
        self.disk_bytes.fetch_add(written + index_bytes, Ordering::Relaxed);
        let data = Data::Mapped(Run::map(&file)?);
        Ok(Run { tiles, starts, positions, data, compressed: compress, path: Some(path) })
    }

    /// Logs the number and size of the runs.
    pub fn log_runs(&self) {
        let runs = self.runs.lock();
        debug!("Sorted runs: {}, {} bytes", runs.len(), runs.iter().map(|r| r.bytes()).sum::<u64>());
    }
}

impl Drop for SortedRuns {
    fn drop(&mut self) {
        // Java marks run files deleteOnExit unless the feature DB is being reused
        if !self.keep_files {
            for run in self.runs.get_mut().iter() {
                if let Some(path) = &run.path {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

/// Stages one thread's features and stores them as a sorted run when they reach the run size, and when closed.
pub struct RunWriter<'a> {
    sorter: &'a SortedRuns,
    staged: Staged,
    features: ThreadCounter,
}

impl RunWriter<'_> {
    /// Adds a feature.
    pub fn accept(&mut self, feature: SortableFeature) -> anyhow::Result<()> {
        self.accept_parts(feature.key, &feature.value)
    }

    /// Adds a feature from its parts.
    #[inline]
    pub fn accept_parts(&mut self, key: i64, value: &[u8]) -> anyhow::Result<()> {
        self.staged.add(key, value)?;
        self.features.inc();
        if self.staged.memory_bytes() >= self.sorter.max_run_bytes {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        if !self.staged.entries.is_empty() {
            self.sorter.store(&mut self.staged)?;
            self.staged.clear();
        }
        Ok(())
    }

    /// Stores the remaining features. Called automatically on drop (where errors are logged).
    pub fn close(&mut self) -> anyhow::Result<()> {
        self.flush()?;
        self.staged = Staged::default();
        Ok(())
    }
}

impl Drop for RunWriter<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.flush() {
            warn!("Error closing feature run: {e:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(tile: u64, key: u64, value: &[u8]) -> SortableFeature {
        SortableFeature::new((tile << TILE_SHIFT | key) as i64, value.to_vec())
    }

    fn read_all(runs: &SortedRuns) -> Vec<SortableFeature> {
        runs.iterator(0, END_TILE).collect()
    }

    fn write(runs: &SortedRuns, features: &[SortableFeature]) {
        let mut writer = runs.writer_for_thread();
        for f in features {
            writer.accept(f.clone()).unwrap();
        }
        writer.close().unwrap();
    }

    /// Features spread over 1,000 tiles in a scrambled order, with repeated values.
    fn random_features(n: u64) -> Vec<SortableFeature> {
        (0..n)
            .map(|i| {
                let r = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let value = vec![(r >> 8) as u8 % 4; (r % 40) as usize];
                feature((r >> 16) % 1000, r >> 60, &value)
            })
            .collect()
    }

    fn on_disk(dir: &Path, compress: bool, keep: bool) -> SortedRuns {
        SortedRuns::with_options(dir, compress, keep, 100_000, 2).unwrap()
    }

    #[test]
    fn empty() {
        let runs = SortedRuns::in_memory();
        write(&runs, &[]);
        assert_eq!(0, runs.num_runs());
        assert_eq!(Vec::<SortableFeature>::new(), read_all(&runs));
        runs.for_each_tile_range(10, |range| panic!("{range:?}"));
    }

    #[test]
    fn sorts_across_writers_and_runs() {
        let features = random_features(40_000);
        let mut expected = features.clone();
        expected.sort();
        let dir = tempfile::tempdir().unwrap();
        for runs in [
            SortedRuns::in_memory_with_run_size(100_000),
            on_disk(dir.path(), false, false),
            on_disk(&dir.path().join("compressed"), true, false),
        ] {
            std::thread::scope(|s| {
                for part in features.chunks(10_000) {
                    s.spawn(|| write(&runs, part));
                }
            });
            assert!(runs.num_runs() > 4, "{}", runs.num_runs());
            assert_eq!(features.len() as u64, runs.num_features_written());
            assert!(read_all(&runs) == expected);

            let mut ranges = Vec::new();
            runs.for_each_tile_range(50_000, |range| {
                ranges.push(range);
                true
            });
            assert!(ranges.len() > 5, "{}", ranges.len());
            assert_eq!(0, ranges[0].start_tile);
            assert_eq!(END_TILE, ranges.last().unwrap().end_tile);
            assert!(ranges.windows(2).all(|w| w[0].end_tile == w[1].start_tile));
            assert_eq!(runs.total_bytes(), ranges.iter().map(|r| r.bytes).sum::<u64>());
            let read: Vec<_> = ranges.iter().flat_map(|r| runs.iterator(r.start_tile, r.end_tile)).collect();
            assert!(read == expected);

            let in_tile: Vec<_> = expected.iter().filter(|f| tile_of(f.key as u64) == 500).cloned().collect();
            assert_eq!(in_tile, runs.iterator(500, 501).collect::<Vec<_>>());
        }
    }

    #[test]
    fn stages_repeated_values_once() {
        let mut staged = Staged::default();
        for key in [3, 1, 2] {
            staged.add(key, b"fill").unwrap();
        }
        staged.add(0, b"other").unwrap();
        staged.add(0, b"a").unwrap();
        assert_eq!(10, staged.values.len());
        staged.sort();
        let sorted: Vec<(u64, &[u8])> = staged.entries.iter().map(|e| (e.key, staged.value(e))).collect();
        let fill: &[u8] = b"fill";
        assert_eq!(vec![(0, b"a".as_slice()), (0, b"other"), (1, fill), (2, fill), (3, fill)], sorted);
    }

    #[test]
    fn sorts_unsigned_keys_then_unsigned_values() {
        let runs = SortedRuns::in_memory();
        let features = [
            SortableFeature::new(-1, vec![0]),
            SortableFeature::new(1, vec![0xff]),
            SortableFeature::new(1, vec![0x01, 0x00]),
        ];
        write(&runs, &features);
        assert_eq!(vec![features[2].clone(), features[1].clone(), features[0].clone()], read_all(&runs));
    }

    #[test]
    fn value_bigger_than_a_span() {
        let dir = tempfile::tempdir().unwrap();
        let runs = on_disk(dir.path(), true, false);
        let features =
            [feature(0, 0, &[2]), feature(1, 0, &vec![7; 10 * SPAN_BYTES]), feature(2, 0, &[1]), feature(2, 0, &[])];
        write(&runs, &features);
        let mut expected = features.to_vec();
        expected.sort();
        assert_eq!(expected, read_all(&runs));
    }

    #[test]
    fn restores_from_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("manifest");
        let features = random_features(10_000);
        let mut expected = features.clone();
        expected.sort();
        for compress in [false, true] {
            let db = dir.path().join(format!("db-{compress}"));
            {
                let runs = on_disk(&db, compress, true);
                write(&runs, &features);
                runs.save_manifest(&manifest).unwrap();
            }
            let restored = on_disk(&db, compress, false);
            restored.restore(&manifest).unwrap();
            assert_eq!(features.len() as u64, restored.num_features_written());
            assert!(restored.disk_usage_bytes() > 0);
            assert!(read_all(&restored) == expected);
            drop(restored);
            assert_eq!(0, std::fs::read_dir(&db).unwrap().count(), "run files deleted");
        }
    }

    #[test]
    fn disk_usage_counts_run_files() {
        let dir = tempfile::tempdir().unwrap();
        let runs = on_disk(dir.path(), false, false);
        write(&runs, &[feature(1, 2, b"ab")]);
        assert_eq!(14 + 5 * 8 + 5, runs.disk_usage_bytes());
    }

    #[test]
    fn can_not_save_manifest_of_runs_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let runs = SortedRuns::in_memory();
        write(&runs, &[feature(1, 2, b"ab")]);
        assert!(runs.save_manifest(&dir.path().join("manifest")).is_err());
        assert_eq!(0, runs.disk_usage_bytes());
    }
}
