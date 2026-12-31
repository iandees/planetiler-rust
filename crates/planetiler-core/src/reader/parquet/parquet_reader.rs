//! Port of `reader/parquet/ParquetReader.java`: reads features from one or more
//! [geoparquet](https://github.com/opengeospatial/geoparquet/blob/main/format-specs/geoparquet.md) files.
//!
//! If files don't contain geoparquet metadata then it tries to get geometry from `geometry`, `wkb_geometry` or
//! `wkt_geometry` fields. Row groups ("blocks") of all files are processed in parallel by
//! `feature_process_threads` threads.
//!
//! [`ParquetReader::process`] (Java's `process(sourcePaths, writer, config)`) runs the profile on each feature and
//! renders into a `FeatureGroup`; [`ParquetReader::process_with`] hands features to caller-provided per-thread
//! closures instead.
//!
//! Like Java, each processing thread reads whole blocks but passes its work through a shared [`Distributor`] so
//! threads that run out of blocks help with the others' (for example one stuck on a huge row group). While every
//! thread is busy, work stays on the thread that read it. Each thread keeps its own profile processor and
//! `FeatureGroup` encoder/sink, so the only shared state in the hot path is the distributor's `done` counter (and
//! its bounded queue once some threads are idle). Difference from Java: the unit of work handed off is a chunk of up
//! to 256 decoded arrow rows ([`RowChunk`]), not a built feature; see `Progress::process_blocks`.
//!
//! [`ParquetReader::process_remote`] reads files that aren't on local disk with HTTP range requests, fetching each row
//! group with one request that starts shortly before a worker needs it.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use parking_lot::Mutex;
use tracing::{error, info};

use crate::collection::feature_group::FeatureGroup;
use crate::config::bounds::Bounds;
use crate::config::planetiler_config::PlanetilerConfig;
use crate::expression::expression::PartialInput;
use crate::profile::Profile;
use crate::reader::parquet::parquet_feature::ParquetFeature;
use crate::reader::parquet::parquet_input_file::{Block, IdGenerator, ParquetInputFile, RowChunk};
use crate::reader::remote::cached_range_file::CachedRangeFile;
use crate::reader::remote::download_mode::DownloadMode;
use crate::reader::remote::range_file::{self, RangeFile};
use crate::reader::source_feature_processor::{CHUNK_ROWS, DISTRIBUTOR_CAPACITY, process_sources};
use crate::reader::source_reader::{FeatureBatch, SourceProgress, SourceReader};
use crate::stats::counter::{Counter, ThreadCounter};
use crate::stats::process_info;
use crate::stats::progress_loggers::ProgressLoggers;
use crate::stats::stats::StatsRef;
use crate::util::completable_futures::{in_completion_order, join_all_or_close};
use crate::util::downloader::Downloader;
use crate::util::format;
use crate::util::request_planner::Plan;
use crate::value::{Tags, Value};
use crate::worker::Done;
use crate::worker::distributor::Distributor;
use crate::worker::worker_pipeline::{Builder, WorkerPipeline};

pub const DEFAULT_LAYER: &str = "features";

/// Parquet files keep their metadata in a footer, so fetching a generous chunk of the end of a remote file with the
/// request that opens it avoids a round trip per metadata read.
const FOOTER_PREFETCH_BYTES: usize = 1 << 20;

/// Opens the file at a path.
type OpenFile<'a> = &'a (dyn Fn(&Path) -> Result<Arc<dyn RangeFile>> + Sync);

/// Computes the layer name for a file from its hive partition fields.
pub type LayerGenerator = Arc<dyn Fn(&Tags) -> Value + Send + Sync>;

/// Processes one feature (called from a processing thread).
pub type ParquetProcessFn = Box<dyn FnMut(ParquetFeature) -> Result<()> + Send>;

/// Progress counters shared by the processing threads of one run.
#[derive(Clone)]
struct Progress {
    blocks: Counter,
    features: Counter,
    /// Number of blocks currently being processed, by layer.
    working_on: Arc<Mutex<BTreeMap<String, i64>>>,
}

impl Progress {
    /// Decodes `block` into row chunks passed to `f`, updating the block counters.
    fn read_block(
        &self,
        block: &Block,
        blocks: &ThreadCounter,
        f: &mut dyn FnMut(RowChunk) -> Result<()>,
    ) -> Result<()> {
        let layer = block.layer();
        {
            let mut working_on = self.working_on.lock();
            match working_on.get_mut(layer) {
                Some(count) => *count += 1,
                None => {
                    working_on.insert(layer.to_string(), 1);
                }
            }
        }
        block.read_chunks(CHUNK_ROWS, f)?;
        blocks.inc();
        if let Some(count) = self.working_on.lock().get_mut(layer) {
            *count -= 1;
        }
        Ok(())
    }

    /// The body of one processing thread: reads every block from `blocks_in` and passes each feature to `process`.
    ///
    /// With a `distributor` (Java's `Distributor<ParquetFeature>`), the decoded rows go through it in chunks of
    /// [`CHUNK_ROWS`]: while every thread is busy this thread converts and processes them itself, once some threads
    /// have run out of blocks they take chunks from this one; when this thread runs out of blocks it processes
    /// chunks from the others until they are all done (Java's `consumer.close()`). Difference from Java: Java hands
    /// off individual features after the reading thread has built them. Here the unit is a chunk of decoded arrow
    /// rows, so building each feature's tags and ID (about as much work as running a simple profile on it) also moves
    /// to the idle threads instead of staying serial on the thread that reads a big row group, and one handoff covers
    /// many cheap features.
    ///
    /// The first `process` error stops reading and is returned; chunks handed to this thread after that are
    /// dropped (the pipeline is failing anyway).
    fn process_blocks(
        &self,
        blocks_in: impl IntoIterator<Item = Block>,
        distributor: Option<&Distributor<RowChunk>>,
        process: &mut dyn FnMut(ParquetFeature) -> Result<()>,
    ) -> Result<()> {
        // avoid contention trying to get the thread-local counters by getting them once when thread starts
        let (blocks, elements) = (self.blocks.counter_for_thread(), self.features.counter_for_thread());
        let error = RefCell::new(None);
        let mut consume = |chunk: RowChunk| {
            if error.borrow().is_some() {
                return;
            }
            let result = chunk.read(&mut |feature| {
                let result = process(feature);
                elements.inc();
                result
            });
            if let Err(e) = result {
                *error.borrow_mut() = Some(e);
            }
        };
        // stops reading after an error; the error itself stays in `error` (so later chunks are skipped) until the end
        let check = || {
            if error.borrow().is_some() { Err(anyhow::anyhow!("processing a parquet feature failed")) } else { Ok(()) }
        };
        let read_all = |accept: &mut dyn FnMut(RowChunk)| -> Result<()> {
            for block in blocks_in {
                self.read_block(&block, &blocks, &mut |chunk| {
                    accept(chunk);
                    check()
                })?;
            }
            Ok(())
        };
        let result = match distributor {
            None => read_all(&mut consume),
            Some(distributor) => {
                let mut consumer = distributor.for_thread(consume);
                let result = read_all(&mut |chunk| consumer.accept(chunk));
                // do work for other threads that are still processing blocks (or just discard it after an error)
                consumer.close();
                result
            }
        };
        match error.into_inner() {
            Some(e) => Err(e),
            None => result,
        }
    }
}

/// Reads features from geoparquet files.
#[derive(Clone)]
pub struct ParquetReader {
    source_name: String,
    id_generator: Option<IdGenerator>,
    layer_generator: Option<LayerGenerator>,
    hive_partitioning: bool,
    load_balancing: bool,
    stats: StatsRef,
    /// Bytes to fetch from the end of a remote file with the request that opens it, smaller only in tests.
    footer_prefetch_bytes: usize,
}

/// Returns `key=value` fields from the components of `path` (hive partitioning), or `None` if there are none.
pub fn get_hive_partition_fields(path: &Path) -> Option<Tags> {
    let mut fields = Tags::default();
    for part in path.iter() {
        let string = part.to_string_lossy();
        if string.contains('=') {
            let mut parts = string.split('=');
            if let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                fields.insert(k.to_string(), Value::str(v));
            }
        }
    }
    if fields.is_empty() { None } else { Some(fields) }
}

impl ParquetReader {
    pub fn new(source_name: &str, stats: StatsRef) -> ParquetReader {
        Self::with_options(source_name, stats, None, None, false)
    }

    /// `get_id` computes feature IDs from tags, `get_layer` computes the layer name from hive partition fields (when
    /// `hive_partitioning` is enabled).
    pub fn with_options(
        source_name: &str,
        stats: StatsRef,
        get_id: Option<IdGenerator>,
        get_layer: Option<LayerGenerator>,
        hive_partitioning: bool,
    ) -> ParquetReader {
        ParquetReader {
            source_name: source_name.to_string(),
            footer_prefetch_bytes: FOOTER_PREFETCH_BYTES,
            id_generator: get_id,
            layer_generator: get_layer,
            hive_partitioning,
            load_balancing: true,
            stats,
        }
    }

    /// Sets whether features from large blocks are handed off to processing threads that have run out of blocks of
    /// their own (the default, like Java). With `false`, each thread processes the features of the blocks it reads.
    pub fn with_load_balancing(mut self, load_balancing: bool) -> ParquetReader {
        self.load_balancing = load_balancing;
        self
    }

    fn new_distributor(&self) -> Option<Distributor<RowChunk>> {
        self.load_balancing.then(|| Distributor::create_with_capacity(DISTRIBUTOR_CAPACITY))
    }

    fn get_layer_name(&self, path: &Path) -> String {
        if self.hive_partitioning
            && let Some(generator) = &self.layer_generator
        {
            let fields = get_hive_partition_fields(path).unwrap_or_default();
            let layer = generator(&fields);
            if !layer.is_null() {
                return layer.to_string_lossy().into_owned();
            }
        }
        DEFAULT_LAYER.to_string()
    }

    /// Opens every input file (skipping `_SUCCESS` marker files), dropping ones that `cares_about` returns false for
    /// or that are outside `bounds`.
    pub fn open_files(
        &self,
        source_paths: &[PathBuf],
        bounds: &Bounds,
        cares_about: &dyn Fn(&PartialInput) -> bool,
    ) -> Result<Vec<ParquetInputFile>> {
        self.open_files_with(source_paths, bounds, cares_about, &|path| range_file::open_local(path), false)
    }

    /// Like [`ParquetReader::open_files`] but opens the file at each path with `open`, on a thread per file if
    /// `parallel` (opening a remote file and reading its footer take a round trip or two each).
    fn open_files_with(
        &self,
        source_paths: &[PathBuf],
        bounds: &Bounds,
        cares_about: &dyn Fn(&PartialInput) -> bool,
        open: OpenFile<'_>,
        parallel: bool,
    ) -> Result<Vec<ParquetInputFile>> {
        let paths: Vec<&PathBuf> =
            source_paths.iter().filter(|path| !path.file_name().is_some_and(|n| n == "_SUCCESS")).collect();
        let open_new = |path: &PathBuf| -> Result<ParquetInputFile> {
            let hive_partition_fields = if self.hive_partitioning { get_hive_partition_fields(path) } else { None };
            let layer = self.get_layer_name(path);
            let file = open(path)?;
            ParquetInputFile::with_range_file(
                &self.source_name,
                &layer,
                path,
                file.clone(),
                None,
                bounds,
                hive_partition_fields,
                self.id_generator.clone(),
            )
            .inspect_err(|_| {
                // not closed by a ParquetInputFile that failed to open
                let _ = file.close();
            })
        };
        let open_one = |path: &PathBuf| -> Result<ParquetInputFile> {
            let input_file = open_new(path)?;
            // Use the local cached file if it contains all bytes necessary without any network request, otherwise
            // check if the remote version changed and if so then create a new file
            if let Some(cached) = input_file.file().as_any().downcast_ref::<CachedRangeFile>()
                && input_file.needs_fetch()
            {
                let unchanged = cached.connect_if_unchanged().inspect_err(|_| {
                    let _ = input_file.close();
                })?;
                if !unchanged {
                    input_file.close()?;
                    return open_new(path);
                }
            }
            Ok(input_file)
        };
        let results: Vec<Result<ParquetInputFile>> = if parallel {
            std::thread::scope(|scope| {
                let handles: Vec<_> = paths.iter().map(|path| scope.spawn(|| open_one(path))).collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap_or_else(|_| Err(anyhow!("opening a parquet file panicked"))))
                    .collect()
            })
        } else {
            let mut results = vec![];
            for path in paths {
                let result = open_one(path);
                let failed = result.is_err();
                results.push(result);
                if failed {
                    break;
                }
            }
            results
        };
        let opened = join_all_or_close(results, |file| file.close())?;
        let mut result = vec![];
        for file in opened {
            if file.should_skip(cares_about) {
                file.close()?;
            } else {
                result.push(file);
            }
        }
        Ok(result)
    }

    /// Renders map features for every feature in `source_paths` within `config.bounds` based on the mapping logic
    /// defined in `profile`, writing them to `writer` (Java's `ParquetReader.process(sourcePaths, writer, config)`),
    /// then calls [`Profile::finish`].
    ///
    /// Files and row groups that `profile.cares_about` rules out are skipped without being read. Blocks (row groups)
    /// are processed in parallel on `config.feature_process_threads` threads; each [`ParquetFeature`] is passed to the
    /// profile directly as a [`SourceFeature`](crate::reader::source_feature::SourceFeature), so geometries are only
    /// decoded if the profile asks for them. Does nothing if `profile.cares_about_source(source_name)` is false.
    pub fn process(
        &self,
        source_paths: &[PathBuf],
        writer: &Arc<FeatureGroup>,
        config: &Arc<PlanetilerConfig>,
        profile: &Arc<dyn Profile>,
    ) -> Result<()> {
        let paths = source_paths.to_vec();
        self.process_source(
            |reader| reader.source(move || Ok(paths.clone()), Done::completed(), config, profile),
            writer,
            config,
            profile,
        )
    }

    /// Like [`ParquetReader::process`] but reads files that aren't on local disk from their URL.
    ///
    /// `path_to_url` maps where each file is (or would be) on local disk to its URL. Files that are complete on local
    /// disk get read from there, the others from their URL according to `mode` (see [`range_file::open`]).
    #[allow(clippy::too_many_arguments)]
    pub fn process_remote(
        &self,
        path_to_url: &BTreeMap<PathBuf, String>,
        mode: DownloadMode,
        refresh: bool,
        downloader: &Downloader,
        writer: &Arc<FeatureGroup>,
        config: &Arc<PlanetilerConfig>,
        profile: &Arc<dyn Profile>,
    ) -> Result<()> {
        let path_to_url = path_to_url.clone();
        self.process_source(
            |reader| reader.remote_source(move || Ok(path_to_url), mode, refresh, downloader, config, profile),
            writer,
            config,
            profile,
        )
    }

    fn process_source(
        &self,
        source: impl FnOnce(ParquetReader) -> ParquetSource,
        writer: &Arc<FeatureGroup>,
        config: &Arc<PlanetilerConfig>,
        profile: &Arc<dyn Profile>,
    ) -> Result<()> {
        if !profile.cares_about_source(&self.source_name) {
            tracing::debug!("Skipping {} because the profile does not use it", self.source_name);
            return Ok(());
        }
        let (name, stats) = (self.source_name.clone(), self.stats.clone());
        process_sources(&name, vec![Arc::new(source(self.clone()))], vec![], writer, config, profile, &stats)
    }

    /// Returns a source that reads the local files listed by `paths` once `downloaded` completes, to process together
    /// with other sources in [`process_sources`].
    pub fn source(
        self,
        paths: impl Fn() -> Result<Vec<PathBuf>> + Send + Sync + 'static,
        downloaded: Done,
        config: &PlanetilerConfig,
        profile: &Arc<dyn Profile>,
    ) -> ParquetSource {
        // local files open quickly, so the read thread opens them when it gets to this source
        ParquetSource::new(self, downloaded, Some(Box::new(paths)), config, profile)
    }

    /// Returns a source that reads local or remote files like [`ParquetReader::process_remote`], to process together
    /// with other sources in [`process_sources`].
    ///
    /// Starts opening the files as soon as `path_to_url` returns, so they are usually open long before a read thread
    /// gets to this source.
    pub fn remote_source(
        self,
        path_to_url: impl FnOnce() -> Result<BTreeMap<PathBuf, String>> + Send + 'static,
        mode: DownloadMode,
        refresh: bool,
        downloader: &Downloader,
        config: &PlanetilerConfig,
        profile: &Arc<dyn Profile>,
    ) -> ParquetSource {
        let source = ParquetSource::new(self, Done::new(), None, config, profile);
        let (reader, files, bounds) = (source.reader.clone(), source.files.clone(), source.bounds.clone());
        let (profile, ready, client) = (profile.clone(), source.ready.clone(), downloader.clone());
        let opening = downloader.spawn(move || {
            let path_to_url = path_to_url()?;
            let paths: Vec<PathBuf> = path_to_url.keys().cloned().collect();
            let open = |path: &Path| {
                range_file::open(path, &path_to_url[path], reader.footer_prefetch_bytes, mode, refresh, &client)
            };
            // opening a remote file and reading its footer take a round trip or two each, so open them all at once
            let opened = reader.open_files_with(&paths, &bounds, &|input| profile.cares_about(input), &open, true)?;
            files.lock().opened(opened)
        });
        opening.on_complete(move |result| {
            ready.complete(result.clone());
        });
        source
    }

    /// Reads every feature in `source_paths` within `config.bounds`, processing them on `config.feature_process_threads`
    /// threads with closures created by `processor_factory` (one per thread). Errors from a processing closure are
    /// logged and the feature skipped.
    pub fn process_with<P>(
        &self,
        source_paths: &[PathBuf],
        config: &PlanetilerConfig,
        cares_about: &dyn Fn(&PartialInput) -> bool,
        processor_factory: P,
    ) -> Result<()>
    where
        P: Fn() -> ParquetProcessFn + Send + Sync + 'static,
    {
        let process_threads = config.feature_process_threads.max(1);
        let distributor = self.new_distributor();
        self.run(source_paths, config, cares_about, &|path| range_file::open_local(path), false, |builder, progress| {
            builder.sink_to("process", process_threads, move |prev| {
                let mut process = processor_factory();
                progress.process_blocks(prev, distributor.as_ref(), &mut |feature| {
                    let id = feature.id();
                    if let Err(e) = process(feature) {
                        error!("Error processing parquet feature {id}: {e:#}");
                    }
                    Ok(())
                })
            })
        })
    }

    /// Opens the input files, starts the pipeline that `build` creates from the blocks of every file, and logs
    /// progress until it completes.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        source_paths: &[PathBuf],
        config: &PlanetilerConfig,
        cares_about: &dyn Fn(&PartialInput) -> bool,
        open: OpenFile<'_>,
        parallel_open: bool,
        build: impl FnOnce(Builder<Block>, Progress) -> WorkerPipeline,
    ) -> Result<()> {
        let timer = self.stats.start_stage(&self.source_name);
        let input_files = self.open_files_with(source_paths, &config.bounds, cares_about, open, parallel_open)?;
        let result = self.run_files(&input_files, config, build);
        let closed: Result<()> = input_files.iter().try_for_each(|file| file.close());
        result?;
        closed?;
        timer.stop();
        Ok(())
    }

    fn run_files(
        &self,
        input_files: &[ParquetInputFile],
        config: &PlanetilerConfig,
        build: impl FnOnce(Builder<Block>, Progress) -> WorkerPipeline,
    ) -> Result<()> {
        let start = std::time::Instant::now();
        // don't show % complete on features when a filter is present because to determine total # elements would
        // take an expensive initial query, and % complete on blocks gives a good enough proxy
        let feature_count: u64 = if input_files.iter().any(ParquetInputFile::has_filter) {
            0
        } else {
            input_files.iter().map(|f| f.count()).sum()
        };
        let progress = Progress {
            blocks: Counter::new_multi_thread_counter(),
            features: Counter::new_multi_thread_counter(),
            working_on: Arc::new(Mutex::new(BTreeMap::new())),
        };
        let process_threads = config.feature_process_threads.max(1);
        let FetchPlan {
            range_files,
            remote,
            block_count,
            bytes_to_fetch,
            requests_to_fetch,
            look_ahead,
            bytes_fetched_before,
            requests_made_before,
        } = FetchPlan::new(input_files, process_threads);
        let input_blocks: Vec<Block> = input_files.iter().flat_map(ParquetInputFile::get).collect();

        let start_pipeline = WorkerPipeline::start(&self.source_name, self.stats.clone());
        let builder = if remote {
            let blocks = Mutex::new(Some(input_blocks));
            start_pipeline
                .from_generator("fetch", move |next| {
                    // Start processing a block as soon as it's ready, which may not be in file-order. Reading in
                    // file-order would block streaming/cached downloads on a previous slow request
                    in_completion_order(
                        blocks.lock().take().unwrap_or_default(),
                        look_ahead,
                        |block| {
                            block.start_fetch_if_necessary();
                            block.when_fetched()
                        },
                        |block| next.accept(block),
                    );
                    Ok(())
                })
                .add_buffer("blocks", process_threads)
        } else {
            start_pipeline.read_from_tiny("blocks", input_blocks)
        };
        let pipeline = build(builder, progress.clone());

        let (features, blocks, working) =
            (progress.features.clone(), progress.blocks.clone(), progress.working_on.clone());
        let mut loggers = ProgressLoggers::create()
            .add_rate_percent_counter("read", feature_count as i64, move || features.get(), true)
            .add_rate_percent_counter("blocks", block_count as i64, move || blocks.get(), false);
        if remote {
            let (fetched, made) = (range_files.clone(), range_files.clone());
            loggers = loggers
                .add_storage_rate_percent_counter(
                    "download",
                    bytes_to_fetch as i64,
                    move || fetched.iter().map(|f| f.bytes_fetched()).sum::<u64>() as i64 - bytes_fetched_before as i64,
                    false,
                )
                .add(move || {
                    format!(
                        " ({}/{})",
                        format::numeric(
                            made.iter().map(|f| f.requests_made()).sum::<u64>() as i64 - requests_made_before as i64,
                            false
                        ),
                        format::numeric(requests_to_fetch as i64, false)
                    )
                });
        }
        let loggers = loggers
            .new_line()
            .add(move || {
                let working = working.lock();
                let mut entries: Vec<_> = working.iter().filter(|(_, v)| **v > 0).collect();
                entries.sort_by(|a, b| b.1.cmp(a.1));
                entries.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(", ")
            })
            .new_line()
            .add_process_stats()
            .new_line()
            .add_pipeline_stats(&pipeline);
        pipeline.await_and_log(&loggers, config.log_interval)?;
        drop(loggers);
        drop(pipeline);

        let count = progress.features.get();
        let elapsed = start.elapsed().as_secs_f64().max(1e-9);
        let downloaded = if remote {
            format!(
                ", downloaded {} in {} requests",
                format::storage(range_files.iter().map(|f| f.bytes_fetched()).sum::<u64>() as i64, false),
                format::integer(range_files.iter().map(|f| f.requests_made()).sum::<u64>() as i64)
            )
        } else {
            String::new()
        };
        info!(
            "Processed {} parquet features ({}/s, {} blocks, {} files{downloaded}) in {:.1}s",
            format::integer(count),
            format::numeric(count as f64 / elapsed, false),
            format::integer(progress.blocks.get()),
            format::integer(input_files.len() as i64),
            elapsed
        );
        Ok(())
    }

    /// Reads (and decodes the geometry of) every feature in `source_paths` within `bounds` using `threads` threads,
    /// passing each one to `sink` (which may be called concurrently from different threads).
    pub fn read_features(
        &self,
        source_paths: &[PathBuf],
        bounds: &Bounds,
        threads: usize,
        sink: &(dyn Fn(ParquetFeature) -> Result<()> + Sync),
    ) -> Result<()> {
        let files = self.open_files(source_paths, bounds, &|_| true)?;
        let blocks: Vec<Block> = files.iter().flat_map(ParquetInputFile::get).collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let result: Result<()> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..threads.max(1).min(blocks.len().max(1)))
                .map(|_| {
                    scope.spawn(|| -> Result<()> {
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(block) = blocks.get(i) else { return Ok(()) };
                            block.read(&mut |f| sink(f))?;
                        }
                    })
                })
                .collect();
            for handle in handles {
                handle.join().map_err(|_| anyhow::anyhow!("parquet reader thread panicked"))??;
            }
            Ok(())
        });
        let closed: Result<()> = files.iter().try_for_each(|file| file.close());
        result?;
        closed
    }
}

type Paths = Box<dyn Fn() -> Result<Vec<PathBuf>> + Send + Sync>;

/// The files a [`ParquetSource`] has open.
#[derive(Default)]
struct OpenFiles {
    files: Vec<ParquetInputFile>,
    closed: bool,
}

impl OpenFiles {
    /// Keeps `files` to be closed with the source, or closes them right away if it was closed while they were opening.
    fn opened(&mut self, files: Vec<ParquetInputFile>) -> Result<()> {
        if self.closed {
            files.iter().try_for_each(ParquetInputFile::close)
        } else {
            self.files = files;
            Ok(())
        }
    }
}

/// The files of a [`ParquetReader`] as one source in the shared source pipeline.
pub struct ParquetSource {
    reader: Arc<ParquetReader>,
    ready: Done,
    /// Lists local files to open when reading, or `None` for remote files that get opened ahead of time.
    local: Option<Paths>,
    files: Arc<Mutex<OpenFiles>>,
    bounds: Bounds,
    profile: Arc<dyn Profile>,
    process_threads: usize,
    progress: Arc<SourceProgress>,
}

impl ParquetSource {
    fn new(
        reader: ParquetReader,
        ready: Done,
        local: Option<Paths>,
        config: &PlanetilerConfig,
        profile: &Arc<dyn Profile>,
    ) -> ParquetSource {
        let progress = SourceProgress::new(&reader.source_name);
        ParquetSource {
            reader: Arc::new(reader),
            ready,
            local,
            files: Arc::default(),
            bounds: config.bounds.clone(),
            profile: profile.clone(),
            process_threads: config.feature_process_threads.max(1),
            progress,
        }
    }
}

impl SourceReader for ParquetSource {
    fn when_ready(&self) -> Done {
        self.ready.clone()
    }

    fn read(&self, next: &mut dyn FnMut(FeatureBatch)) -> Result<()> {
        if let Some(paths) = &self.local {
            let cares_about = |input: &PartialInput| self.profile.cares_about(input);
            let opened = self.reader.open_files(&paths()?, &self.bounds, &cares_about)?;
            self.files.lock().opened(opened)?;
        }
        let input_files = self.files.lock().files.clone();
        // don't show % complete on features when a filter is present because to determine total # elements would
        // take an expensive initial query, and % complete on blocks gives a good enough proxy
        let feature_count: u64 = if input_files.iter().any(ParquetInputFile::has_filter) {
            0
        } else {
            input_files.iter().map(|f| f.count()).sum()
        };
        let plan = FetchPlan::new(&input_files, self.process_threads);
        self.progress.start_reading(feature_count, plan.block_count as u64);
        if plan.remote {
            let (fetched, before) = (plan.range_files.clone(), plan.bytes_fetched_before);
            let total = plan.bytes_to_fetch;
            self.progress.set_download(
                move || fetched.iter().map(|f| f.bytes_fetched()).sum::<u64>().saturating_sub(before),
                move || total,
            );
        }
        // Pass on a block as soon as it's fetched, which may not be in file-order. Reading in file-order would
        // block streaming/cached downloads on a previous slow request
        in_completion_order(
            input_files.iter().flat_map(ParquetInputFile::get),
            plan.look_ahead,
            |block| {
                block.start_fetch_if_necessary();
                block.when_fetched()
            },
            |block| next(FeatureBatch::Block(block)),
        );
        Ok(())
    }

    fn progress(&self) -> &Arc<SourceProgress> {
        &self.progress
    }

    fn queue_capacity(&self, process_threads: usize) -> usize {
        // remote blocks wait in memory, so don't queue more of them than the look-ahead needs
        if self.local.is_none() { process_threads } else { 100 }
    }

    fn load_balancing(&self) -> bool {
        self.reader.load_balancing
    }

    fn close(&self) -> Result<()> {
        // processing threads read blocks from the files until the pipeline is done, so they stay open until here
        let files = {
            let mut open = self.files.lock();
            open.closed = true;
            std::mem::take(&mut open.files)
        };
        files.iter().try_for_each(ParquetInputFile::close)
    }
}

/// What it takes to read the blocks of some files: how much to download and how far ahead.
struct FetchPlan {
    range_files: Vec<Arc<dyn RangeFile>>,
    /// Whether any file is not on local disk.
    remote: bool,
    block_count: usize,
    bytes_to_fetch: u64,
    requests_to_fetch: u64,
    look_ahead: usize,
    bytes_fetched_before: u64,
    requests_made_before: u64,
}

impl FetchPlan {
    /// Must be called before any block of `input_files` starts fetching.
    fn new(input_files: &[ParquetInputFile], process_threads: usize) -> FetchPlan {
        let block_count: usize = input_files.iter().map(ParquetInputFile::block_count).sum();
        let range_files: Vec<Arc<dyn RangeFile>> = input_files.iter().map(|f| f.file().clone()).collect();
        // files complete on local disk and caches with every range needed fetch nothing, the others made a request to
        // open the remote file by now
        let remote = range_files.iter().any(|file| file.requests_made() > 0);
        // progress counts the row group bytes only, not the footers fetched already
        let plans: Vec<Plan> = input_files.iter().map(ParquetInputFile::plan_fetch).collect();
        // files get read one after another, so the look-ahead only needs to cover one file's requests in flight
        let bytes_in_flight = plans.iter().map(Plan::bytes_in_flight).max().unwrap_or(0);
        FetchPlan {
            remote,
            block_count,
            bytes_to_fetch: plans.iter().map(Plan::bytes).sum(),
            requests_to_fetch: plans.iter().map(|plan| plan.http_requests.len() as u64).sum(),
            look_ahead: look_ahead_blocks(
                block_count as u64,
                input_files.iter().map(ParquetInputFile::bytes_to_read).sum(),
                bytes_in_flight,
                process_threads,
            ),
            bytes_fetched_before: range_files.iter().map(|f| f.bytes_fetched()).sum(),
            requests_made_before: range_files.iter().map(|f| f.requests_made()).sum(),
            range_files,
        }
    }
}

/// Returns how many blocks to fetch ahead of the workers: enough to keep the `bytes_in_flight` of requests made at
/// once busy twice over (so the next requests start as soon as some finish) and at least one per worker, but no more
/// than 1/8 of the memory.
fn look_ahead_blocks(blocks: u64, bytes: u64, bytes_in_flight: u64, process_threads: usize) -> usize {
    let average_block_bytes = bytes.checked_div(blocks).map_or(1, |average| average.max(1));
    let wanted = (process_threads as u64).max((2 * bytes_in_flight).div_ceil(average_block_bytes));
    let memory_limit = process_info::get_max_memory_bytes() / 8;
    wanted.min(memory_limit / average_block_bytes).clamp(1, i32::MAX as u64) as usize
}

#[cfg(test)]
mod tests {
    use geo::Centroid;

    use super::*;
    use crate::geo::geo_utils;
    use crate::reader::with_tags::WithTags;
    use crate::stats::stats::InMemoryStats;
    use crate::tags;
    use crate::util::parse::parse_double_or_null;

    fn bostons() -> Vec<PathBuf> {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/resources/parquet");
        let mut result: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("boston"))
            .collect();
        result.sort();
        result
    }

    #[test]
    fn read_overture_parquet() {
        for path in bostons() {
            let ids = Arc::new(Mutex::new(vec![]));
            let geoms = Arc::new(Mutex::new(vec![]));
            let height = Arc::new(Mutex::new(0.0));
            let reader = ParquetReader::new("source", InMemoryStats::arc());
            let (i, g, h) = (ids.clone(), geoms.clone(), height.clone());
            reader
                .process_with(std::slice::from_ref(&path), &PlanetilerConfig::defaults(), &|_| true, move || {
                    let (i, g, h) = (i.clone(), g.clone(), h.clone());
                    Box::new(move |feature: ParquetFeature| {
                        i.lock().push(feature.get_string("id").unwrap());
                        *h.lock() += feature.get_tag("height").and_then(parse_double_or_null).unwrap_or(0.0);
                        g.lock().push(feature.lat_lon_geometry()?.clone());
                        Ok(())
                    })
                })
                .unwrap();
            let mut ids = ids.lock().clone();
            ids.sort();
            assert_eq!(
                vec![
                    "08b2a306638a0fff02001c5b97636c80",
                    "08b2a306638a0fff0200a75c80c3d54b",
                    "08b2a306638a0fff0200d1814977faca"
                ],
                ids,
                "{path:?}"
            );
            let center = geo_types::GeometryCollection(geoms.lock().clone()).centroid().unwrap();
            assert!((center.x() - -71.07448).abs() < 1e-5 && (center.y() - 42.35626).abs() < 1e-5, "{center:?}");
            assert!((*height.lock() - 4.7).abs() < 1e-9, "{path:?}");
        }
    }

    /// Java `ParquetReaderTest.testReadOvertureParquet`: runs a profile through [`ParquetReader::process`].
    #[test]
    fn read_overture_parquet_with_profile() {
        use crate::feature_collector::FeatureCollector;
        use crate::reader::source_feature::SourceFeature;
        use crate::reader::source_feature_processor::test_support::{config, run_with_group};

        #[derive(Default)]
        struct OvertureProfile {
            ids: Mutex<Vec<String>>,
            geoms: Mutex<Vec<geo_types::Geometry<f64>>>,
            height: Mutex<f64>,
            finished: Mutex<Vec<String>>,
        }
        impl Profile for OvertureProfile {
            fn process_feature(&self, source_feature: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
                assert_eq!(Some("source"), source_feature.source());
                assert_eq!(Some(DEFAULT_LAYER), source_feature.source_layer());
                assert!(source_feature.as_any_feature().downcast_ref::<ParquetFeature>().is_some());
                self.ids.lock().push(source_feature.get_string("id").unwrap());
                *self.height.lock() += source_feature.get_tag("height").and_then(parse_double_or_null).unwrap_or(0.0);
                self.geoms.lock().push(source_feature.lat_lon_geometry().unwrap().clone());
                features.centroid("buildings").set_zoom_range(0, 0);
            }

            fn finish(
                &self,
                source_name: &str,
                _factory: &crate::feature_collector::Factory,
                _next: &mut crate::profile::FeatureConsumer<'_>,
            ) {
                self.finished.lock().push(source_name.to_string());
            }
        }

        for (i, path) in bostons().into_iter().enumerate() {
            let profile = Arc::new(OvertureProfile::default());
            let output = run_with_group(config(i % 2 == 0), profile.clone(), |group, config, dyn_profile, stats| {
                ParquetReader::new("source", stats).process(std::slice::from_ref(&path), group, config, dyn_profile)
            });
            let mut ids = profile.ids.lock().clone();
            ids.sort();
            assert_eq!(
                vec![
                    "08b2a306638a0fff02001c5b97636c80",
                    "08b2a306638a0fff0200a75c80c3d54b",
                    "08b2a306638a0fff0200d1814977faca"
                ],
                ids,
                "{path:?}"
            );
            let center = geo_types::GeometryCollection(profile.geoms.lock().clone()).centroid().unwrap();
            assert!((center.x() - -71.07448).abs() < 1e-5 && (center.y() - 42.35626).abs() < 1e-5, "{center:?}");
            assert!((*profile.height.lock() - 4.7).abs() < 1e-9, "{path:?}");
            assert_eq!(3, output.len(), "{path:?}");
            assert_eq!(vec!["source"], *profile.finished.lock());
        }
    }

    /// `profile.cares_about` rules out the file so nothing gets read.
    #[test]
    fn process_skips_files_profile_does_not_care_about() {
        use crate::feature_collector::FeatureCollector;
        use crate::reader::source_feature::SourceFeature;
        use crate::reader::source_feature_processor::test_support::{config, run_with_group};

        struct IgnoreAll;
        impl Profile for IgnoreAll {
            fn process_feature(&self, _source_feature: &dyn SourceFeature, _features: &mut FeatureCollector<'_>) {
                panic!("should not be called");
            }

            fn cares_about(&self, input: &PartialInput) -> bool {
                !input.source.contains("source")
            }
        }
        let output = run_with_group(config(false), Arc::new(IgnoreAll), |group, config, profile, stats| {
            ParquetReader::new("source", stats).process(&bostons(), group, config, profile)
        });
        assert!(output.is_empty());
    }

    /// Writes a WKB GeoParquet file with one row group per entry of `row_groups` (its number of rows); row `i` of the
    /// file gets `id = first_id + i` and a small square polygon whose position depends on the id.
    fn write_geoparquet(path: &Path, first_id: i64, row_groups: &[usize]) {
        use arrow::array::{BinaryArray, Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use parquet::arrow::ArrowWriter;
        use parquet::file::metadata::KeyValue;
        use parquet::file::properties::WriterProperties;

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("geometry", DataType::Binary, false),
        ]));
        let geo = r#"{"version": "1.0.0", "primary_column": "geometry", "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["Polygon"]}}}"#;
        let props = WriterProperties::builder()
            .set_key_value_metadata(Some(vec![KeyValue::new("geo".to_string(), geo.to_string())]))
            .set_max_row_group_row_count(None)
            .build();
        let mut writer =
            ArrowWriter::try_new(std::fs::File::create(path).unwrap(), schema.clone(), Some(props)).unwrap();
        let mut id = first_id;
        for &rows in row_groups {
            let ids: Vec<i64> = (id..id + rows as i64).collect();
            id += rows as i64;
            let names: Vec<Option<String>> = ids.iter().map(|i| (i % 3 != 0).then(|| format!("name {i}"))).collect();
            let geoms: Vec<Vec<u8>> = ids
                .iter()
                .map(|i| {
                    let (x, y) = ((i % 97) as f64 * 0.5 - 24.0, (i % 89) as f64 * 0.4 - 17.0);
                    let ring = vec![(x, y), (x + 0.3, y), (x + 0.3, y + 0.3), (x, y + 0.3), (x, y)];
                    geo_utils::write_wkb(&geo_types::Polygon::new(ring.into(), vec![]).into()).unwrap()
                })
                .collect();
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(Int64Array::from(ids)),
                    Arc::new(StringArray::from(names)),
                    Arc::new(BinaryArray::from_iter_values(geoms.iter())),
                ],
            )
            .unwrap();
            writer.write(&batch).unwrap();
            writer.flush().unwrap();
        }
        writer.close().unwrap();
    }

    /// One huge row group and many tiny ones: the output must not depend on whether features get handed off between
    /// threads, or on the number of threads; with load balancing, idle threads must take over part of the big block.
    #[test]
    fn uneven_row_groups_same_output_with_and_without_load_balancing() {
        use std::collections::HashSet;
        use std::thread::ThreadId;

        use crate::feature_collector::FeatureCollector;
        use crate::reader::source_feature::SourceFeature;
        use crate::reader::source_feature_processor::test_support::{config, run_with_group};

        // bigger than one 4,096-row arrow batch, so the big row group is decoded as more than one batch
        const BIG: usize = 5_000;
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.parquet"), dir.path().join("b.parquet"));
        let mut groups_a = vec![3, BIG];
        groups_a.extend(std::iter::repeat_n(5, 20));
        write_geoparquet(&a, 0, &groups_a);
        write_geoparquet(&b, 1_000_000, &[7; 40]);
        assert_eq!(22, ParquetInputFile::new("s", "l", &a).unwrap().block_count());

        /// Emits each feature's polygon (z2-4) and centroid (z0-1); features from the big row group are slow to
        /// process, and the threads that processed them are recorded.
        #[derive(Default)]
        struct SlowBigBlock {
            big_threads: Mutex<HashSet<ThreadId>>,
            /// `(id tag, feature id)` of every feature
            seen: Mutex<Vec<(i64, i64)>>,
        }
        impl Profile for SlowBigBlock {
            fn process_feature(&self, source_feature: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
                let id = source_feature.get_long("id");
                self.seen.lock().push((id, source_feature.id()));
                if (3..3 + BIG as i64).contains(&id) {
                    self.big_threads.lock().insert(std::thread::current().id());
                    let start = std::time::Instant::now();
                    while start.elapsed() < std::time::Duration::from_micros(40) {
                        std::hint::spin_loop();
                    }
                }
                features
                    .polygon("polygons")
                    .set_zoom_range(2, 4)
                    .set_min_pixel_size(0.0)
                    .set_attr("id", id)
                    .inherit_attr_from_source("name");
                features.centroid("points").set_zoom_range(0, 1).set_attr("id", id);
            }
        }

        let run = |threads: usize, write_threads: bool, load_balancing: bool| {
            let profile = Arc::new(SlowBigBlock::default());
            let mut config = config(write_threads);
            config.feature_process_threads = threads;
            let paths = vec![a.clone(), b.clone()];
            let mut output = run_with_group(config, profile.clone(), |group, config, dyn_profile, stats| {
                ParquetReader::new("source", stats).with_load_balancing(load_balancing).process(
                    &paths,
                    group,
                    config,
                    dyn_profile,
                )
            });
            output.sort_by_cached_key(|f| format!("{f:?}"));
            let mut seen = profile.seen.lock().clone();
            seen.sort_unstable();
            let big_threads = profile.big_threads.lock().len();
            (output, seen, big_threads)
        };

        // feature IDs (no ID generator) hash the file, row group index and 1-based row index within the row group
        let mut ids = vec![];
        for (path, first_id, groups) in [(&a, 0, &groups_a[..]), (&b, 1_000_000, &[7; 40][..])] {
            let file_hash = crate::util::hashing::fnv1a64(path.to_string_lossy().as_bytes());
            let mut id = first_id;
            for (index, &rows) in groups.iter().enumerate() {
                let block_hash = crate::util::hashing::fnv1a64_with_init(file_hash, &(index as i32).to_be_bytes());
                for row in 1..=rows as i64 {
                    ids.push((id, crate::util::hashing::fnv1a64_with_init(block_hash, &row.to_be_bytes()) as i64));
                    id += 1;
                }
            }
        }
        ids.sort_unstable();
        let (expected, expected_seen, _) = run(1, false, false);
        assert_eq!(ids, expected_seen);
        // every feature has a centroid at z0 and z1 and a polygon in at least one tile at z2-4
        assert!(expected.len() >= ids.len() * 5, "{}", expected.len());
        for (threads, write_threads, load_balancing) in
            [(1, false, true), (1, true, true), (6, false, false), (6, false, true), (6, true, true)]
        {
            let (output, seen, big_threads) = run(threads, write_threads, load_balancing);
            let case = format!("threads={threads} write_threads={write_threads} load_balancing={load_balancing}");
            assert_eq!(expected_seen, seen, "{case}");
            assert!(expected == output, "{case}: output differs");
            if load_balancing && threads > 1 {
                assert!(big_threads > 1, "{case}: big block was processed by {big_threads} thread(s)");
            } else if !load_balancing {
                assert_eq!(1, big_threads, "{case}");
            }
        }
    }

    /// The first error from processing a feature is returned, and nothing is processed after it.
    #[test]
    fn process_blocks_stops_at_first_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.parquet");
        write_geoparquet(&path, 0, &[300, 300, 300]);
        for load_balancing in [false, true] {
            let progress = Progress {
                blocks: Counter::new_multi_thread_counter(),
                features: Counter::new_multi_thread_counter(),
                working_on: Arc::new(Mutex::new(BTreeMap::new())),
            };
            let blocks = ParquetInputFile::new("source", "layer", &path).unwrap().get();
            let distributor = load_balancing.then(|| Distributor::create_with_capacity(DISTRIBUTOR_CAPACITY));
            let mut calls = 0;
            let result = progress.process_blocks(blocks, distributor.as_ref(), &mut |_| {
                calls += 1;
                if calls == 10 { Err(anyhow::anyhow!("boom")) } else { Ok(()) }
            });
            assert_eq!("boom", result.unwrap_err().to_string(), "load_balancing={load_balancing}");
            assert_eq!(10, calls, "load_balancing={load_balancing}");
        }
    }

    #[test]
    fn read_features_parallel() {
        let reader = ParquetReader::new("source", InMemoryStats::arc());
        let count = std::sync::atomic::AtomicUsize::new(0);
        reader
            .read_features(&bostons(), &Bounds::world(), 4, &|f| {
                f.lat_lon_geometry()?;
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            })
            .unwrap();
        assert_eq!(3 * bostons().len(), count.into_inner());
    }

    /// Java `ParquetReaderTest.testNothingToRead`: bounds that miss every file, and no files at all (e.g. Overture
    /// bounds over open ocean).
    #[test]
    fn nothing_to_read() {
        use crate::reader::source_feature_processor::test_support::{CollectingProfile, config, run_with_group};

        let mut outside_boston = config(true);
        outside_boston.bounds = Bounds::new(Some(crate::geo::envelope::Envelope::new(7.40, 7.44, 43.72, 43.75)));
        let profile = Arc::new(CollectingProfile::default());
        let files = bostons();
        let output = run_with_group(outside_boston, profile.clone(), |group, config, dyn_profile, stats| {
            let reader = ParquetReader::new("source", stats);
            reader.process(&files, group, config, dyn_profile)?;
            reader.process(&[], group, config, dyn_profile)
        });
        assert!(output.is_empty());
        assert!(profile.seen.lock().is_empty());
    }

    /// Reads boston.parquet from a stub server in `mode` and from local disk, and compares the features.
    fn remote_matches_local(mode: DownloadMode) {
        use crate::reader::source_feature_processor::test_support::{CollectingProfile, config, run_with_group};
        use crate::testing::stub_downloader::StubDownloader;

        let url = "http://host/boston.parquet";
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/resources/parquet/boston.parquet");
        let downloader = StubDownloader::new(PlanetilerConfig::defaults());
        downloader.put(url, &std::fs::read(&source).unwrap());
        // feature ids come from the file's path, so the local run reads the same path the remote one would cache to
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sources").join("boston.parquet");

        let remote_profile = Arc::new(CollectingProfile::default());
        let remote_output = run_with_group(config(true), remote_profile.clone(), |group, config, profile, stats| {
            let urls = BTreeMap::from([(path.clone(), url.to_string())]);
            ParquetReader::new("source", stats).process_remote(&urls, mode, false, &downloader, group, config, profile)
        });
        assert!(!downloader.requests().is_empty());
        assert_eq!(mode == DownloadMode::Cached, path.exists(), "cached keeps a local copy, streaming doesn't");

        if !path.exists() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::copy(&source, &path).unwrap();
        }
        let local_profile = Arc::new(CollectingProfile::default());
        let local_output = run_with_group(config(true), local_profile.clone(), |group, config, profile, stats| {
            ParquetReader::new("source", stats).process(std::slice::from_ref(&path), group, config, profile)
        });

        assert_eq!(3, local_output.len());
        let sorted = |profile: &CollectingProfile| {
            let mut seen = profile.seen.lock().clone();
            seen.sort();
            seen
        };
        assert_eq!(sorted(&local_profile), sorted(&remote_profile));
        type Output = crate::reader::source_feature_processor::test_support::Output;
        let sorted_output = |mut output: Vec<Output>| {
            output.sort_by_key(|(tile, layer, tags)| (tile.encoded, layer.clone(), format!("{tags:?}")));
            output
        };
        assert_eq!(sorted_output(local_output), sorted_output(remote_output));
    }

    #[test]
    fn process_remote_streaming() {
        remote_matches_local(DownloadMode::Streaming);
    }

    #[test]
    fn process_remote_cached() {
        remote_matches_local(DownloadMode::Cached);
    }

    #[test]
    fn look_ahead() {
        // at least one block per worker
        assert_eq!(4, look_ahead_blocks(100, 100 * 1_000_000, 0, 4));
        // enough to keep the bytes in flight busy twice over
        assert_eq!(40, look_ahead_blocks(100, 100 * 1_000_000, 20_000_000, 4));
        // never fewer than one
        assert_eq!(1, look_ahead_blocks(0, 0, 0, 0));
    }

    #[test]
    fn hive_partition_fields() {
        assert_eq!(None, get_hive_partition_fields(Path::new("")));
        assert_eq!(None, get_hive_partition_fields(Path::new("a")));
        assert_eq!(None, get_hive_partition_fields(&Path::new("a").join("b")));
        assert_eq!(Some(tags! {"c" => "d"}), get_hive_partition_fields(&Path::new("a").join("b").join("c=d")));
        assert_eq!(
            Some(tags! {"c" => "d", "e" => "f"}),
            get_hive_partition_fields(&Path::new("a").join("b").join("c=d").join("e=f"))
        );
        assert_eq!(
            Some(tags! {"a" => "b", "c" => "d", "e" => "f"}),
            get_hive_partition_fields(&Path::new("a=b").join("b").join("c=d").join("e=f"))
        );
    }

    #[test]
    fn layer_from_hive_partitions() {
        let reader = ParquetReader::with_options(
            "source",
            InMemoryStats::arc(),
            None,
            Some(Arc::new(|tags: &Tags| tags.get("type").cloned().unwrap_or_default())),
            true,
        );
        assert_eq!("building", reader.get_layer_name(&Path::new("theme=buildings").join("type=building").join("x")));
        assert_eq!(DEFAULT_LAYER, reader.get_layer_name(Path::new("x")));
    }

    #[test]
    fn test_read_percent_comes_from_blocks_when_filtered_to_bounds() {
        // the bounds filter leaves the number of features to read unknown until they have all been read
        let mut config = PlanetilerConfig::defaults();
        config.bounds = Bounds::new(Some(crate::geo::envelope::Envelope::new(-71.1, -71.0, 42.3, 42.4)));
        let config = Arc::new(config);
        let profile: Arc<dyn Profile> = Arc::new(crate::profile::NullProfile);
        let stats: StatsRef = InMemoryStats::arc();
        let order = crate::geo::tile_order::TileOrder::Tms;
        let group = Arc::new(FeatureGroup::new_in_memory(order, profile.clone(), config.clone(), stats.clone()));
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/resources/parquet/boston.parquet");
        let reader = ParquetReader::new("source", stats.clone());
        let source = reader.source(move || Ok(vec![path.clone()]), Done::completed(), &config, &profile);
        let progress = source.progress().clone();

        process_sources("source", vec![Arc::new(source)], vec![], &group, &config, &profile, &stats).unwrap();

        assert_eq!(3, progress.features_read());
        assert_eq!(Some(1.0), progress.fraction_read());
    }

    #[test]
    fn test_rerun_fetches_ranges_missing_from_cache() {
        use crate::reader::source_feature_processor::test_support::{CollectingProfile, config, run_with_group};
        use crate::testing::stub_downloader::StubDownloader;

        let url = "http://host/boston.parquet";
        let bytes = std::fs::read(&bostons()[0]).unwrap();
        let stub = |etag: &str| {
            let downloader = StubDownloader::new(PlanetilerConfig::defaults());
            downloader.put_with_validators(url, &bytes, Some(etag), None);
            downloader
        };
        for changed_on_server in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("boston.parquet");
            let read_cached = |downloader: &StubDownloader, bounds: Option<crate::geo::envelope::Envelope>| {
                let mut config = config(true);
                config.bounds = Bounds::new(bounds);
                let profile = Arc::new(CollectingProfile::default());
                run_with_group(config, profile.clone(), |group, config, profile, stats| {
                    let mut reader = ParquetReader::new("source", stats);
                    // The test files are smaller than the footer prefetch, so prefetch only the last 8 bytes to leave
                    // the row groups out of the cache when bounds skip them.
                    reader.footer_prefetch_bytes = 8;
                    let urls = BTreeMap::from([(path.clone(), url.to_string())]);
                    reader.process_remote(&urls, DownloadMode::Cached, false, downloader, group, config, profile)
                });
                let mut seen = profile.seen.lock().clone();
                seen.sort();
                seen
            };
            // bounds that miss the file leave only its footer in the cache
            let outside_boston = crate::geo::envelope::Envelope::new(7.40, 7.44, 43.72, 43.75);
            assert!(read_cached(&stub("\"v1\""), Some(outside_boston)).is_empty());
            let downloader = stub(if changed_on_server { "\"v2\"" } else { "\"v1\"" });

            let seen = read_cached(&downloader, None);

            assert_eq!(3, seen.len());
            // starting over fetches the footer again with the request that opens the file
            let requests = downloader.requests();
            assert_eq!(
                changed_on_server,
                requests.iter().any(|r| r.range.as_ref().is_some_and(|r| r.starts_with("bytes=-"))),
                "{requests:?}"
            );
            // the next run has every range it needs, so it makes no requests
            let offline = StubDownloader::new(PlanetilerConfig::defaults());
            assert_eq!(seen, read_cached(&offline, None));
            assert!(offline.requests().is_empty());
        }
    }
}
