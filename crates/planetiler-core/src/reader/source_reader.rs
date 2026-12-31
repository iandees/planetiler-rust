//! Port of `reader/SourceReader.java` and `reader/SimpleSourceReader.java`: one source of features that
//! [`process_sources`](crate::reader::source_feature_processor::process_sources) reads in the same pipeline as others.
//!
//! Differences from Java: a batch is an enum of the two kinds of input the readers produce (a list of
//! [`ReaderFeature`]s, or a parquet block) instead of an `Iterable<SourceFeature>`, so features can't name a source
//! other than the one that read them, and [`SourceProgress`] only tracks what is read and downloaded (not the features
//! written or CPU time used per source).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use parking_lot::Mutex;

use crate::geo::envelope::Envelope;
use crate::reader::parquet::parquet_input_file::Block;
use crate::reader::simple_reader::{ReaderFeature, SimpleReader};
use crate::stats::counter::Counter;
use crate::util::format;
use crate::worker::Done;

// Hand features off from reader to workers in batches of up to 16 features to improve throughput for many small
// features, but pass big features off in their own batch, capping total points across all features in a batch to ~1k
const PROCESS_BATCH_SIZE: usize = 16;
const PROCESS_BATCH_MAX_POINTS: usize = 1_000;

/// Number of batches that may wait for a processing thread.
const QUEUE_CAPACITY: usize = 100;

/// Features that a source hands to one processing thread.
pub enum FeatureBatch {
    /// Features that have been read already.
    Features(Vec<ReaderFeature>),
    /// A parquet row group, decoded by the processing thread.
    Block(Block),
}

/// A source of features that is processed together with others in one pipeline.
pub trait SourceReader: Send + Sync {
    /// Completes once this source can be read, for example once it has been downloaded, or fails if it can't be.
    fn when_ready(&self) -> Done;

    /// Reads every feature, passing batches of them to `next`. Called once, from a read thread, after
    /// [`SourceReader::when_ready`] completes successfully.
    fn read(&self, next: &mut dyn FnMut(FeatureBatch)) -> anyhow::Result<()>;

    /// What this source is doing, to show in logs. Its name is the source name.
    fn progress(&self) -> &Arc<SourceProgress>;

    /// Number of batches from this source that may wait for a processing thread.
    fn queue_capacity(&self, process_threads: usize) -> usize {
        let _ = process_threads;
        QUEUE_CAPACITY
    }

    /// Whether features from a large block may be handed to processing threads that have nothing else to do.
    fn load_balancing(&self) -> bool {
        true
    }

    /// Releases what this source holds open, whether or not it was read.
    fn close(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

type Getter = Box<dyn Fn() -> u64 + Send>;

struct DownloadProgress {
    done: Getter,
    total: Getter,
}

/// Progress of reading (and downloading) one source.
pub struct SourceProgress {
    name: Arc<str>,
    /// Features handed to the profile, plus ones the reader skipped.
    pub(crate) features: Counter,
    /// Parquet blocks processed.
    pub(crate) blocks: Counter,
    total_features: AtomicU64,
    total_blocks: AtomicU64,
    reading: AtomicBool,
    download: Mutex<Option<DownloadProgress>>,
    /// Values and time at the last log, to compute rates.
    last: Mutex<(u64, u64, Instant)>,
}

impl SourceProgress {
    pub fn new(name: &str) -> Arc<SourceProgress> {
        Arc::new(SourceProgress {
            name: name.into(),
            features: Counter::new_multi_thread_counter(),
            blocks: Counter::new_multi_thread_counter(),
            total_features: AtomicU64::new(0),
            total_blocks: AtomicU64::new(0),
            reading: AtomicBool::new(false),
            download: Mutex::new(None),
            last: Mutex::new((0, 0, Instant::now())),
        })
    }

    pub fn name(&self) -> &Arc<str> {
        &self.name
    }

    /// Returns the number of features read so far.
    pub fn features_read(&self) -> u64 {
        self.features.get() as u64
    }

    /// Marks that this source is being read. `features` is the number of features it has, or 0 if not known, in which
    /// case the fraction of `blocks` processed says how far along it is.
    pub fn start_reading(&self, features: u64, blocks: u64) {
        self.total_features.store(features, Ordering::Relaxed);
        self.total_blocks.store(blocks, Ordering::Relaxed);
        self.reading.store(true, Ordering::Release);
    }

    /// Shows download progress from `done` bytes out of `total`.
    pub fn set_download(&self, done: impl Fn() -> u64 + Send + 'static, total: impl Fn() -> u64 + Send + 'static) {
        *self.download.lock() = Some(DownloadProgress { done: Box::new(done), total: Box::new(total) });
    }

    /// Returns the fraction of this source that has been read, or `None` if not known yet.
    pub fn fraction_read(&self) -> Option<f64> {
        if !self.reading.load(Ordering::Acquire) {
            return None;
        }
        let features = self.total_features.load(Ordering::Relaxed);
        let blocks = self.total_blocks.load(Ordering::Relaxed);
        if features > 0 {
            Some(self.features.get() as f64 / features as f64)
        } else if blocks > 0 {
            Some(self.blocks.get() as f64 / blocks as f64)
        } else {
            None
        }
    }

    /// Returns `" read: [ count pct% rate/s ]"` and, if the source is downloading, `" download: [ ... ]"`.
    pub(crate) fn render(&self) -> String {
        let read = self.features_read();
        let download = self.download.lock().as_ref().map(|d| ((d.done)(), (d.total)()));
        let downloaded = download.map_or(0, |(done, _)| done);
        let (features_per_second, bytes_per_second) = {
            let mut last = self.last.lock();
            let now = Instant::now();
            let seconds = now.duration_since(last.2).as_secs_f64().max(1e-9);
            let rates = (
                read.saturating_sub(last.0) as f64 / seconds,
                downloaded.saturating_sub(last.1) as f64 / seconds,
            );
            *last = (read, downloaded, now);
            rates
        };
        let percent = |fraction: Option<f64>| fraction.map_or("-".to_string(), format::percent);
        let mut result = String::new();
        if let Some((done, total)) = download {
            let fraction = (total > 0).then(|| done as f64 / total as f64);
            result.push_str(&format!(
                " download: [ {}B {} {}B/s ]",
                format::storage(done, true),
                format::pad_left(&percent(fraction), 4),
                format::storage(bytes_per_second, true)
            ));
        }
        if self.reading.load(Ordering::Acquire) {
            result.push_str(&format!(
                " read: [ {} {} {}/s ]",
                format::numeric(read, true),
                format::pad_left(&percent(self.fraction_read()), 4),
                format::numeric(features_per_second, true)
            ));
        }
        result
    }
}

type Paths = Box<dyn Fn() -> anyhow::Result<Vec<PathBuf>> + Send + Sync>;

type ReaderFactory<R> = Box<dyn Fn(&Path) -> anyhow::Result<R> + Send + Sync>;

/// A source read from files with a [`SimpleReader`] per file, one file after another, on one read thread (Java's
/// `SimpleSourceReader.ofFiles`).
pub struct FileSource<R: SimpleReader> {
    paths: Paths,
    factory: ReaderFactory<R>,
    ready: Done,
    bounds: Envelope,
    progress: Arc<SourceProgress>,
}

impl<R: SimpleReader> FileSource<R> {
    /// Returns a source named `name` that reads the files listed by `paths` once `ready` completes. Readers may skip
    /// features outside `bounds`.
    pub fn new(
        name: &str,
        paths: impl Fn() -> anyhow::Result<Vec<PathBuf>> + Send + Sync + 'static,
        factory: impl Fn(&Path) -> anyhow::Result<R> + Send + Sync + 'static,
        ready: Done,
        bounds: Envelope,
    ) -> FileSource<R> {
        FileSource {
            paths: Box::new(paths),
            factory: Box::new(factory),
            ready,
            bounds,
            progress: SourceProgress::new(name),
        }
    }

    /// Opens a reader for every path and returns them with the total number of features.
    ///
    /// Java opens one reader per path to count features and another one to read them. Here the readers used to count
    /// are kept and used to read, so expensive setup (extracting a zipped sqlite file, inflating a zipped shapefile to
    /// filter its records by bounds) happens once per run instead of twice.
    pub(crate) fn open_readers(
        paths: &[PathBuf],
        factory: &dyn Fn(&Path) -> anyhow::Result<R>,
    ) -> anyhow::Result<(Vec<R>, u64)> {
        let mut count = 0;
        let mut readers = Vec::with_capacity(paths.len());
        for path in paths {
            let mut reader = factory(path)?;
            // start each file's IDs where the previous one left off so they don't collide
            reader.set_feature_id_offset(count as i64);
            count += reader.feature_count()?;
            readers.push(reader);
        }
        Ok((readers, count))
    }
}

impl<R: SimpleReader> SourceReader for FileSource<R> {
    fn when_ready(&self) -> Done {
        self.ready.clone()
    }

    fn read(&self, next: &mut dyn FnMut(FeatureBatch)) -> anyhow::Result<()> {
        let (readers, count) = Self::open_readers(&(self.paths)()?, &self.factory)?;
        self.progress.start_reading(count, 0);
        let skipped = |n: u64| self.progress.features.inc_by(n as i64);
        let mut batch = Vec::new();
        let mut points = 0;
        for reader in &readers {
            reader.read_features_within(&self.bounds, &skipped, &mut |feature| {
                points += feature.num_points();
                batch.push(feature);
                if batch.len() >= PROCESS_BATCH_SIZE || points >= PROCESS_BATCH_MAX_POINTS {
                    points = 0;
                    next(FeatureBatch::Features(std::mem::take(&mut batch)));
                }
                Ok(())
            })?;
        }
        if !batch.is_empty() {
            next(FeatureBatch::Features(batch));
        }
        Ok(())
    }

    fn progress(&self) -> &Arc<SourceProgress> {
        &self.progress
    }
}
