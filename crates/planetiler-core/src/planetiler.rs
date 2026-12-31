//! Port of `Planetiler.java`: high-level API for creating a new map that ties together lower-level utilities in a way
//! that is suitable for the most common use-cases.
//!
//! ```no_run
//! use planetiler_core::config::arguments::Arguments;
//! use planetiler_core::planetiler::Planetiler;
//! use planetiler_core::profile::NullProfile;
//!
//! # fn main() -> anyhow::Result<()> {
//! Planetiler::create(Arguments::from_env_or_args(&std::env::args().skip(1).collect::<Vec<_>>()))?
//!     .set_profile(NullProfile)
//!     .add_osm_source("osm", "source.osm.pbf")?
//!     .set_output("output.mbtiles")?
//!     .run()
//! # }
//! ```
//!
//! Each builder method mutates the runner and returns it for more chaining (methods that read arguments or may fail
//! return `anyhow::Result<&mut Self>`).
//!
//! Differences from Java:
//! - `run()` returns an error instead of throwing, and `--help` / `--version` return `Ok(())` instead of calling
//!   `System.exit(0)`; `--tests=<file>` returns an error when a test case fails (Java exits with status 1).
//! - Stage tasks get a [`StageContext`] with the feature group, profile, config, stats and archive metadata instead of
//!   capturing the runner.
//! - `PlanetilerConfig` is shared as an `Arc`. When the map bounds are inferred from the OSM input (header or node
//!   scan), the runner swaps in a new config with those bounds; a profile constructed *before* that (profiles are
//!   built at the start of `run()` like Java) keeps the `Arc` it was given without the inferred bounds. Everything the
//!   runner drives (readers, renderer, archive writer, metadata) uses the final config.
//! - Wikidata translations loaded during `run()` are attached through a deferred provider that
//!   [`Planetiler::translations`] registers up front, since `Translations` is shared immutably (`Arc`) once a profile
//!   holds it.
//! - `free_<name>_after_read` inputs are deleted after reading like Java, but are not subtracted from the write-phase
//!   disk estimate (resource amounts are unsigned).
//! - Bounds that are read from a `.osm.pbf` are worked out before the sources are opened instead of when the bounds are
//!   first used.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;

use anyhow::{Context, anyhow, bail};

use crate::archive::tile_archive_config::TileArchiveConfig;
use crate::archive::tile_archive_metadata::TileArchiveMetadata;
use crate::archive::tile_archive_writer;
use crate::archive::tile_archives;
use crate::collection::feature_group::FeatureGroup;
use crate::collection::{long_long_map, long_long_multimap};
use crate::config::arguments::Arguments;
use crate::config::bounds::BoundsProvider;
use crate::config::planetiler_config::PlanetilerConfig;
use crate::geo::envelope::Envelope;
use crate::pmtiles::pmtiles::FileFormatException;
use crate::profile::Profile;
use crate::reader::geo_package_reader::GeoPackageReader;
use crate::reader::geojson::geo_json_reader::GeoJsonReader;
use crate::reader::natural_earth_reader::NaturalEarthReader;
use crate::reader::osm::osm_input_file::{FILE_PREFIX_BYTES, OsmInputFile};
use crate::reader::osm::osm_node_bounds_provider::OsmNodeBoundsProvider;
use crate::reader::osm::osm_reader::OsmReader;
use crate::reader::parquet::parquet_input_file::IdGenerator;
use crate::reader::parquet::parquet_reader::{LayerGenerator, ParquetReader};
use crate::reader::remote::cached_range_file::CachedRangeFile;
use crate::reader::remote::download_mode::DownloadMode;
use crate::reader::shapefile_options::ShapefileOptions;
use crate::reader::shapefile_reader::ShapefileReader;
use crate::reader::simple_reader::SimpleReader;
use crate::reader::source_feature_processor::process_sources;
use crate::reader::source_reader::{FeatureBatch, FileSource, SourceProgress, SourceReader};
use crate::stats::process_info;
use crate::stats::progress_loggers::ProgressLoggers;
use crate::stats::stats::StatsRef;
use crate::stats::timers::Finishable;
use crate::util::build_info::BuildInfo;
use crate::util::downloader::{ByteRange, Download, Downloader};
use indexmap::IndexMap;

use crate::util::disk_space_advice::{self, Disk, DiskSpaceAdvice};
use crate::util::file_utils::{self, DiskBacked};
use crate::util::format;
use crate::util::log_util::{self, RESULT, UNTIMED};
use crate::util::overture_stac::OvertureStac;
use crate::util::resource_usage::ResourceUsage;
use crate::util::translations::{TranslationProvider, Translations};
use crate::util::wikidata::{self, WikidataTranslations};
use crate::util::{ansi_colors, tile_size_stats, top_osm_tiles};
use crate::validator::java_profile_validator;
use crate::value::{Tags, Value};
use crate::worker::Done;

/// The most common OSM languages.
pub const DEFAULT_LANGUAGES: &[&str] =
    &["en", "ru", "ar", "zh", "ja", "ko", "fr", "de", "fi", "pl", "es", "be", "br", "he"];

/// Everything a stage task has access to while it runs.
pub struct StageContext<'a> {
    /// ID of the stage being run.
    pub name: &'a str,
    pub feature_group: &'a Arc<FeatureGroup>,
    pub profile: &'a Arc<dyn Profile>,
    pub config: &'a Arc<PlanetilerConfig>,
    pub stats: &'a StatsRef,
    /// Metadata that will be written to the output archive (stages can add extra metadata entries).
    pub metadata: &'a mut TileArchiveMetadata,
    pub tmp_dir: &'a Path,
}

/// A task that runs during [`Planetiler::run`] (Java `RunnableThatThrows`).
pub type StageTask = Box<dyn FnOnce(&mut StageContext<'_>) -> anyhow::Result<()>>;

/// Builds the profile once the runner is configured (Java `setProfile(Function<Planetiler, Profile>)`).
pub type ProfileProvider = Box<dyn FnOnce(&mut Planetiler) -> anyhow::Result<Arc<dyn Profile>>>;

struct Stage {
    id: String,
    details: Vec<String>,
    kind: StageKind,
}

enum StageKind {
    /// A stage that runs on its own after everything before it has finished, like reading OpenStreetMap data.
    Sequential(StageTask),
    /// A source that can be read together with the ones next to it after [`Planetiler::read_sources_together`].
    Source { fetches_while_processing: bool, waits_for_previous: bool, open: SourceOpener },
}

/// Opens a source once the map bounds are known.
type SourceOpener = Box<dyn FnOnce(&OpenContext) -> anyhow::Result<Arc<dyn SourceReader>>>;

/// What a [`SourceOpener`] has access to.
struct OpenContext {
    config: Arc<PlanetilerConfig>,
    profile: Arc<dyn Profile>,
    stats: StatsRef,
    tmp_dir: PathBuf,
    downloads: Downloads,
}

/// A file to download in full before the source `id` reads it.
struct ToDownload {
    id: String,
    url: String,
    path: PathBuf,
}

/// The downloads started so far, by source.
#[derive(Clone, Default)]
struct Downloads(Arc<Mutex<BTreeMap<String, Vec<Download>>>>);

impl Downloads {
    fn start(&self, downloader: &Downloader, id: &str, files: Vec<(String, PathBuf)>) -> anyhow::Result<()> {
        if !files.is_empty() {
            let started = downloader.start_all(id, files)?;
            self.0.lock().entry(id.to_string()).or_default().extend(started);
        }
        Ok(())
    }

    fn of(&self, id: &str) -> Vec<Download> {
        self.0.lock().get(id).cloned().unwrap_or_default()
    }

    fn all(&self) -> Vec<Download> {
        self.0.lock().values().flatten().cloned().collect()
    }

    fn contains(&self, id: &str) -> bool {
        self.0.lock().contains_key(id)
    }

    /// Completes when every download started so far for source `id` has finished.
    fn when_downloaded(&self, id: &str) -> Done {
        Done::join_all(self.of(id).iter().map(Download::done))
    }
}

/// Returns one progress row named `id` that sums up the bytes of `downloads`.
fn download_progress(id: &str, downloads: Vec<Download>) -> Arc<SourceProgress> {
    let progress = SourceProgress::new(id);
    let done = downloads.clone();
    progress.set_download(
        move || done.iter().map(Download::bytes_downloaded).sum(),
        move || downloads.iter().map(Download::bytes_to_fetch).sum(),
    );
    progress
}

/// The sources that have been opened but not read yet; closes them when dropped, like when an earlier stage failed or
/// nothing reads them.
#[derive(Default)]
struct OpenSources(BTreeMap<String, Arc<dyn SourceReader>>);

impl Drop for OpenSources {
    fn drop(&mut self) {
        for (name, source) in &self.0 {
            if let Err(e) = source.close() {
                tracing::warn!("Error closing source {name}: {e:#}");
            }
        }
    }
}

/// What reading the sources determined besides features, saved next to the feature DB so a run with
/// `reuse_feature_db` can restore it without reading the sources again.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct SourceInfo {
    /// `[min_x, min_y, max_x, max_y]`, or `None` for the whole world.
    bounds: Option<[f64; 4]>,
    metadata: BTreeMap<String, String>,
}

/// Map bounds restored from [`SourceInfo`].
struct SavedBounds(Envelope);

impl BoundsProvider for SavedBounds {
    fn get_lat_lon_bounds(&self) -> Option<Envelope> {
        Some(self.0)
    }
}

struct InputPath {
    id: String,
    path: PathBuf,
    free_after_reading: bool,
    /// True if the source can read a partially downloaded file (a sparse file from a previous `download=cached` run).
    reads_partial: bool,
}

/// The arguments of a source with a local path and a download URL.
struct SourceArgs {
    name: String,
    path: PathBuf,
    url: Option<String>,
    mode: DownloadMode,
    refresh: bool,
}

/// The downloader that whole file downloads and range requests share (so they share the bandwidth limit), created
/// the first time it is needed.
type SharedDownloader = Arc<Mutex<Option<Downloader>>>;

type SharedOvertureStac = Arc<Mutex<Option<Arc<OvertureStac>>>>;

fn shared_downloader(cell: &SharedDownloader, config: &PlanetilerConfig) -> Downloader {
    cell.lock().get_or_insert_with(|| Downloader::create(config.clone())).clone()
}

fn shared_overture_stac(
    cell: &SharedOvertureStac,
    downloader: &SharedDownloader,
    config: &PlanetilerConfig,
) -> Arc<OvertureStac> {
    cell.lock()
        .get_or_insert_with(|| {
            let downloader = shared_downloader(downloader, config);
            Arc::new(OvertureStac::new(downloader))
        })
        .clone()
}

/// Returns true if the source at `path` has to be downloaded before it can be read: it is missing, only partially
/// downloaded or should be refreshed.
fn needs_download(path: &Path, refresh: bool) -> bool {
    refresh || !path.exists() || CachedRangeFile::is_partial(path)
}

/// Adds where to download a parquet file from to the error for a file that is not parquet.
fn with_download_hint(url: Option<&str>, result: anyhow::Result<()>) -> anyhow::Result<()> {
    match (url, result) {
        (Some(url), Err(e)) if url.ends_with(".parquet") && e.chain().any(|c| c.is::<FileFormatException>()) => {
            Err(FileFormatException(format!("{}, download it from {url}", e.root_cause())).into())
        }
        (_, result) => result,
    }
}

/// Adds where to download a valid file to the error when a parquet source turns out not to be one.
struct WithDownloadHint {
    source: Arc<dyn SourceReader>,
    url: String,
}

fn with_source_download_hint(url: Option<String>, source: impl SourceReader + 'static) -> Arc<dyn SourceReader> {
    let source: Arc<dyn SourceReader> = Arc::new(source);
    match url {
        Some(url) if url.ends_with(".parquet") => Arc::new(WithDownloadHint { source, url }),
        _ => source,
    }
}

impl SourceReader for WithDownloadHint {
    fn when_ready(&self) -> Done {
        let (ready, url) = (Done::new(), self.url.clone());
        let result = ready.clone();
        self.source.when_ready().on_complete(move |r| match r {
            Err(e) if e.0.chain().any(|c| c.is::<FileFormatException>()) => {
                let hint = format!("{}, download it from {url}", e.0.root_cause());
                result.fail(FileFormatException(hint).into());
            }
            r => {
                result.complete(r.clone());
            }
        });
        ready
    }

    fn read(&self, next: &mut dyn FnMut(FeatureBatch)) -> anyhow::Result<()> {
        with_download_hint(Some(&self.url), self.source.read(next))
    }

    fn progress(&self) -> &Arc<SourceProgress> {
        self.source.progress()
    }

    fn queue_capacity(&self, process_threads: usize) -> usize {
        self.source.queue_capacity(process_threads)
    }

    fn load_balancing(&self) -> bool {
        self.source.load_balancing()
    }

    fn close(&self) -> anyhow::Result<()> {
        self.source.close()
    }
}

/// A translation provider that can be filled in after [`Translations`] is shared (used for wikidata translations
/// that are loaded during [`Planetiler::run`]).
#[derive(Default)]
struct DeferredTranslationProvider(OnceLock<Arc<dyn TranslationProvider>>);

impl TranslationProvider for DeferredTranslationProvider {
    fn get_name_translations(&self, tags: &Tags) -> Option<Cow<'_, BTreeMap<String, String>>> {
        self.0.get().and_then(|p| p.get_name_translations(tags))
    }
}

/// Error wrapper matching Java's `PlanetilerException` message for failures during a stage.
fn stage_error(id: &str, e: anyhow::Error) -> anyhow::Error {
    e.context(format!("Error occurred during stage {id}"))
}

/// High-level runner that reads sources, renders features with a profile and writes an output archive.
pub struct Planetiler {
    stages: Vec<Stage>,
    to_download: Vec<ToDownload>,
    downloads: Downloads,
    read_sources_sequentially: bool,
    read_sources_together: bool,
    next_source_waits_for_previous: bool,
    multi_source_stages: usize,
    /// Metadata read from sources, saved and restored with the feature DB when `reuse_feature_db` is set.
    source_metadata: Arc<Mutex<BTreeMap<String, String>>>,
    input_paths: Vec<InputPath>,
    overall_timer: Option<Finishable>,
    arguments: Arguments,
    stats: StatsRef,
    tmp_dir: PathBuf,
    node_db_path: PathBuf,
    multipolygon_path: PathBuf,
    feature_db_path: PathBuf,
    only_run_tests: Option<PathBuf>,
    download_sources: bool,
    download_mode: DownloadMode,
    downloader: SharedDownloader,
    overture_stac: SharedOvertureStac,
    /// Errors in arguments that are reported when running since the methods that read them don't return errors.
    argument_errors: Vec<anyhow::Error>,
    refresh_sources: bool,
    only_download_sources: bool,
    parse_node_bounds: bool,
    profile: Option<Arc<dyn Profile>>,
    profile_provider: Option<ProfileProvider>,
    config: Arc<PlanetilerConfig>,
    osm_input_file: Option<OsmInputFile>,
    output: Option<TileArchiveConfig>,
    overwrite: bool,
    ran: bool,
    /// True if the arguments ask to download, rather than downloading by default.
    explicit_download: bool,
    offline: bool,
    /// Printed at the end of a run.
    acknowledgments: Option<String>,
    /// True once every source has been read.
    sources_read: bool,
    default_languages: Vec<String>,
    translations: Option<Arc<Translations>>,
    wikidata_provider: Arc<DeferredTranslationProvider>,
    wikidata_names_file: Option<PathBuf>,
    use_wikidata: bool,
    only_fetch_wikidata: bool,
    fetch_wikidata: bool,
    wikidata_max_age: Duration,
    wikidata_update_limit: usize,
    fetch_osm_tile_stats: bool,
}

impl Planetiler {
    /// Returns a new empty runner that will get configuration from `arguments`.
    pub fn create(arguments: Arguments) -> anyhow::Result<Planetiler> {
        let stats = arguments.get_stats()?;
        let overall_timer = stats.start_stage_quietly("overall");
        let config = PlanetilerConfig::from(&arguments)?;
        stats.timers().set_log_interval(config.log_interval);
        if let Some(color) = config.color {
            ansi_colors::set_use_colors(color);
        }
        let tmp_dir = config.tmp_dir.clone();
        log_util::configure_verbosity(&arguments);
        let only_download_sources = arguments.get_boolean("only_download", "download source data then exit", false);
        let only_run_tests = arguments.file_opt("tests", "run test cases in a yaml then quit");
        let explicit_download = only_download_sources || arguments.contains("download");
        let requested_download_mode = DownloadMode::parse(&arguments.get_string(
            "download",
            "download missing sources: cached (same as true), streaming, full or false to stay offline",
            "cached",
        ))?;
        let offline = arguments.get_boolean("offline", "never download anything, same as --download=false", false);
        let download_mode = if offline { DownloadMode::None } else { requested_download_mode };
        let download_sources = only_download_sources || download_mode.enabled();
        let refresh_sources = arguments.get_boolean(
            "refresh_sources",
            "download new version of source files if they have changed",
            false,
        ) && !offline;
        // only download tile weights when asked to download
        let fetch_osm_tile_stats = arguments.get_boolean(
            "download_osm_tile_weights",
            "download OSM tile weights file",
            download_sources && explicit_download,
        );
        let node_db_path = arguments.file("temp_nodes", "temp node db location", tmp_dir.join("node.db"));
        let multipolygon_path =
            arguments.file("temp_multipolygons", "temp multipolygon db location", tmp_dir.join("multipolygon.db"));
        let feature_db_path = arguments.file("temp_features", "temp feature db location", tmp_dir.join("feature.db"));
        let parse_node_bounds =
            arguments.get_boolean("osm_parse_node_bounds", "parse bounds from OSM nodes instead of header", false);
        let read_sources_sequentially = arguments.get_boolean(
            "read_sources_sequentially",
            "read each source in its own stage even if the profile reads sources together",
            false,
        );
        Ok(Planetiler {
            stages: vec![],
            to_download: vec![],
            downloads: Downloads::default(),
            read_sources_sequentially,
            read_sources_together: false,
            next_source_waits_for_previous: false,
            multi_source_stages: 0,
            source_metadata: Arc::default(),
            input_paths: vec![],
            overall_timer: Some(overall_timer),
            arguments,
            stats,
            tmp_dir,
            node_db_path,
            multipolygon_path,
            feature_db_path,
            only_run_tests,
            download_sources,
            download_mode,
            downloader: Arc::default(),
            overture_stac: Arc::default(),
            argument_errors: vec![],
            refresh_sources,
            only_download_sources,
            parse_node_bounds,
            profile: None,
            profile_provider: None,
            config: Arc::new(config),
            osm_input_file: None,
            output: None,
            overwrite: false,
            ran: false,
            explicit_download,
            offline,
            acknowledgments: None,
            sources_read: false,
            default_languages: DEFAULT_LANGUAGES.iter().map(|s| s.to_string()).collect(),
            translations: None,
            wikidata_provider: Arc::default(),
            wikidata_names_file: None,
            use_wikidata: false,
            only_fetch_wikidata: false,
            fetch_wikidata: false,
            wikidata_max_age: Duration::ZERO,
            wikidata_update_limit: 0,
            fetch_osm_tile_stats,
        })
    }

    /// Adds a new `.osm.pbf` source that will be processed when [`Planetiler::run`] is called.
    ///
    /// To override the location of the `.osm.pbf` file, set `name_path=newpath.osm.pbf` in the arguments.
    ///
    /// OSM sources always run alone, never in parallel with other sources.
    pub fn add_osm_source(&mut self, name: &str, default_path: impl Into<PathBuf>) -> anyhow::Result<&mut Self> {
        self.add_osm_source_with_url(name, default_path, None)
    }

    /// Adds a new `.osm.pbf` source for the extract named by the `area` argument (default `default_area`), like
    /// [`Planetiler::add_osm_source_with_url`]: `download_dir/<area>.osm.pbf` downloaded from
    /// [Geofabrik](https://download.geofabrik.de/), or the latest planet from the
    /// [AWS Open Data Registry](https://registry.opendata.aws/osm/) for `area=planet`.
    ///
    /// A `name_path` that doesn't exist only gets the extract downloaded into it if `area` is set too, and fails with
    /// an error otherwise, since filling it with `default_area` usually hides a typo in the path.
    pub fn add_osm_source_for_area(
        &mut self,
        name: &str,
        download_dir: impl Into<PathBuf>,
        default_area: &str,
    ) -> anyhow::Result<&mut Self> {
        let area_is_explicit = self.arguments.contains("area");
        let area = self.arguments.get_string(
            "area",
            &format!(
                "name of the extract to download if {name}_path or {name}_url are not set (e.g. 'monaco', \
                 'rhode island', 'australia' or 'planet')"
            ),
            default_area,
        );
        // every run of other characters becomes one "_"
        let mut file_name = String::new();
        for c in area.chars() {
            if c.is_ascii_alphabetic() {
                file_name.push(c);
            } else if !file_name.ends_with('_') {
                file_name.push('_');
            }
        }
        let path = download_dir.into().join(format!("{file_name}.osm.pbf"));
        let url =
            if area.eq_ignore_ascii_case("planet") { "aws:latest".to_string() } else { format!("geofabrik:{area}") };
        self.add_osm_source_filling_path(name, path, Some(&url), area_is_explicit)
    }

    /// Adds a new `.osm.pbf` source that will be processed when [`Planetiler::run`] is called.
    ///
    /// If the file does not exist and the `download=true` argument is set, then the file will first be downloaded
    /// from `default_url` (overridden by `name_url`). As a shortcut, `default_url` can be `geofabrik:monaco` to find an
    /// extract by name from the [Geofabrik download site](https://download.geofabrik.de/) or `aws:latest` to download
    /// the latest `planet.osm.pbf` from the [AWS Open Data Registry](https://registry.opendata.aws/osm/).
    pub fn add_osm_source_with_url(
        &mut self,
        name: &str,
        default_path: impl Into<PathBuf>,
        default_url: Option<&str>,
    ) -> anyhow::Result<&mut Self> {
        self.add_osm_source_filling_path(name, default_path.into(), default_url, true)
    }

    /// Unless `default_url_fills_path`, `default_url` doesn't get downloaded into a `name_path` set by the user.
    fn add_osm_source_filling_path(
        &mut self,
        name: &str,
        default_path: PathBuf,
        default_url: Option<&str>,
        default_url_fills_path: bool,
    ) -> anyhow::Result<&mut Self> {
        if self.osm_input_file.is_some() {
            // TODO: support more than one input OSM file
            bail!("Currently only one OSM input file is supported");
        }
        let path_key = format!("{name}_path");
        let can_fill_path = default_url_fills_path || !self.arguments.contains(&path_key);
        let path = self.get_path(name, "OSM input file", default_path, default_url.filter(|_| can_fill_path));
        if !can_fill_path && !self.arguments.contains(&format!("{name}_url")) && !path.exists() {
            bail!("{} does not exist. Set --area or --{}-url to download it", path.display(), name.replace('_', "-"));
        }
        let input_file = OsmInputFile::new(&path, self.config.osm_lazy_reads);
        self.osm_input_file = Some(input_file.clone());
        let node_db_path = self.node_db_path.clone();
        let multipolygon_path = self.multipolygon_path.clone();
        let source_name = name.to_string();
        let source_metadata = self.source_metadata.clone();
        let task = self.if_source_used(
            name,
            Box::new(move |ctx: &mut StageContext<'_>| {
                let header = input_file.get_header()?;
                {
                    let mut metadata = source_metadata.lock();
                    metadata.insert(
                        format!("planetiler:{source_name}:osmosisreplicationtime"),
                        header.instant.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                    );
                    metadata.insert(
                        format!("planetiler:{source_name}:osmosisreplicationseq"),
                        header.osmosis_replication_sequence_number.to_string(),
                    );
                    metadata.insert(
                        format!("planetiler:{source_name}:osmosisreplicationurl"),
                        header.osmosis_replication_base_url,
                    );
                }
                let config = ctx.config;
                let result = (|| -> anyhow::Result<()> {
                    let node_locations = long_long_map::from_config(
                        &config.node_map_type,
                        &config.node_map_storage,
                        &node_db_path,
                        config.node_map_madvise,
                    )?;
                    let multipolygons = long_long_multimap::new_replaceable_multimap_from_config(
                        &config.multipolygon_geometry_storage,
                        &multipolygon_path,
                        config.multipolygon_geometry_madvise,
                    )?;
                    let reader = OsmReader::new(
                        &source_name,
                        input_file.get()?,
                        Arc::from(node_locations),
                        Box::new(multipolygons),
                        ctx.profile.clone(),
                        ctx.stats.clone(),
                    );
                    reader.pass1(config)?;
                    reader.pass2(ctx.feature_group, config)?;
                    reader.close();
                    Ok(())
                })();
                file_utils::delete(&[&node_db_path, &multipolygon_path]);
                result
            }),
        );
        self.append_stage(Stage {
            id: name.to_string(),
            details: vec![
                format!("{name}_pass1: Pre-process OpenStreetMap input (store node locations then relation members)"),
                format!("{name}_pass2: Process OpenStreetMap nodes, ways, then relations"),
            ],
            kind: StageKind::Sequential(task),
        })
    }

    /// Adds a new shapefile source that will be processed when [`Planetiler::run`] is called.
    ///
    /// `default_path` can be:
    /// - a single `roads.shp`, with `roads.dbf`, `roads.prj`, ... next to it
    /// - `water-polygons.zip`, containing one shapefile anywhere inside it
    /// - a directory or `.zip` file with many shapefiles, to read the ones matching [`ShapefileOptions::glob_pattern`]
    ///   like `"ne_10m_*.shp"` (in a directory, also inside each matching `.zip` file)
    ///
    /// Each feature's source layer is the name of its `.shp` file without the extension, like `roads`.
    ///
    /// If the file does not exist and the `download` argument is set, then it gets downloaded from `default_url`
    /// first. To override them, set `name_path=newpath` and `name_url=http://url/of/shapefile.zip` in the arguments.
    pub fn add_shapefile_source_with_options(
        &mut self,
        name: &str,
        default_path: impl Into<PathBuf>,
        default_url: Option<&str>,
        options: ShapefileOptions,
    ) -> anyhow::Result<&mut Self> {
        let path = self.get_path(name, "shapefile", default_path.into(), default_url);
        let description = format!("Process features in {}", path.display());
        let source_name = name.to_string();
        self.add_source(name, &description, false, move |ctx| {
            let glob = options.glob_pattern.clone();
            let paths = move || find_shapefiles(&path, &glob);
            Ok(shapefile_source(&source_name, paths, options, ctx))
        })
    }

    /// Adds a new shapefile source downloaded from multiple URLs that will be processed when [`Planetiler::run`] is
    /// called.
    ///
    /// `default_directory` can be a local directory on disk containing the file names specified in `default_urls`.
    /// When you run with `--download`, it will download those files into that directory.
    ///
    /// `default_directory` can also be a zip file containing all of the necessary files (or set
    /// `name_path=path/to/shapefiles.zip` in the arguments), and only the shapefiles named like the files in
    /// `default_urls` get read from it.
    ///
    /// Each feature's source layer is the name of its `.shp` file without the extension. To override the URLs, set
    /// `name_urls=http://url/one.zip,http://url/two.zip` in the arguments.
    ///
    /// For example, to read two Natural Earth tables, downloading only their zip files into
    /// `data/sources/natural_earth` with `--download`:
    ///
    /// ```ignore
    /// planetiler.add_shapefile_multi_url_source(
    ///     "natural_earth",
    ///     "data/sources/natural_earth",
    ///     &[
    ///         "https://naciscdn.org/naturalearth/10m/physical/ne_10m_ocean.zip",
    ///         "https://naciscdn.org/naturalearth/10m/physical/ne_10m_lakes.zip",
    ///     ],
    ///     ShapefileOptions::default(),
    /// )?;
    /// ```
    ///
    /// Or to read the same tables from the full Natural Earth package downloaded manually from
    /// [naciscdn.org](https://naciscdn.org/naturalearth/packages/natural_earth_vector.zip), pass
    /// `data/sources/natural_earth_vector.zip` as `default_directory`.
    pub fn add_shapefile_multi_url_source<S: AsRef<str>>(
        &mut self,
        name: &str,
        default_directory: impl Into<PathBuf>,
        default_urls: &[S],
        options: ShapefileOptions,
    ) -> anyhow::Result<&mut Self> {
        let arg_prefix = format!("--{}", name.replace('_', "-"));
        let path = self.arguments.file(
            &format!("{name}_path"),
            &format!("{name} shapefile directory, or a .zip file containing all the shapefiles"),
            default_directory,
        );
        // the URLs name the local files, so they're needed even when not downloading
        let urls = self.arguments.get_list(&format!("{name}_urls"), &format!("{name} shapefile urls"), default_urls);
        if self
            .arguments
            .get_string_opt(&format!("{name}_url"), &format!("not supported for {name}, use {name}_urls"))
            .is_some()
        {
            bail!(
                "{arg_prefix}-url is not supported since {name} reads {} files, set {arg_prefix}-urls (comma \
                 separated) or {arg_prefix}-path to a .zip file containing all the shapefiles instead",
                urls.len()
            );
        }
        let free_after_reading = self.arguments.get_boolean(
            &format!("free_{name}_after_read"),
            &format!("delete {name} input files after reading to make space for output (reduces peak disk usage)"),
            false,
        );
        if path.is_file() {
            // select the shapefiles now so a file without them fails before any download
            let shapefiles = find_shapefiles_matching_urls(&path, &urls, &options.glob_pattern, &arg_prefix)?;
            self.input_paths.push(InputPath {
                id: name.to_string(),
                path: path.clone(),
                free_after_reading,
                reads_partial: false,
            });
            let description = format!("Process features in {}", path.display());
            let source_name = name.to_string();
            return self.add_source(name, &description, false, move |ctx| {
                Ok(shapefile_source(&source_name, move || Ok(shapefiles.clone()), options, ctx))
            });
        }

        let refresh = self.arguments.get_boolean(
            &format!("refresh_{name}"),
            &format!("Download new version of {name} if changed"),
            self.refresh_sources,
        );
        let mut url_to_path: Vec<(String, PathBuf)> = Vec::with_capacity(urls.len());
        for url in &urls {
            let file = path.join(url.rsplit('/').next().unwrap_or(url));
            self.input_paths.push(InputPath {
                id: name.to_string(),
                path: file.clone(),
                free_after_reading,
                reads_partial: false,
            });
            url_to_path.push((url.clone(), file));
        }
        if self.download_sources || refresh {
            for (url, file) in &url_to_path {
                if !file.exists() || refresh {
                    self.to_download.push(ToDownload { id: name.to_string(), url: url.clone(), path: file.clone() });
                }
            }
        }
        let description = format!("Process features in {} files in {}", urls.len(), path.display());
        let source_name = name.to_string();
        self.add_source(name, &description, false, move |ctx| {
            let glob = options.glob_pattern.clone();
            let paths = move || {
                let mut shapefiles = vec![];
                for (_, file) in &url_to_path {
                    shapefiles.extend(find_shapefiles(file, &glob)?);
                }
                Ok(shapefiles)
            };
            Ok(shapefile_source(&source_name, paths, options, ctx))
        })
    }

    /// Alias for [`Planetiler::add_shapefile_source_with_options`] for a local shapefile with the projection it
    /// defines.
    pub fn add_shapefile_source(&mut self, name: &str, default_path: impl Into<PathBuf>) -> anyhow::Result<&mut Self> {
        self.add_shapefile_source_with_options(name, default_path, None, ShapefileOptions::default())
    }

    /// Alias for [`Planetiler::add_shapefile_source_with_options`] for a shapefile downloaded from `default_url`
    /// (overridden by `name_url`) with the projection it defines.
    pub fn add_shapefile_source_with_url(
        &mut self,
        name: &str,
        default_path: impl Into<PathBuf>,
        default_url: Option<&str>,
    ) -> anyhow::Result<&mut Self> {
        self.add_shapefile_source_with_options(name, default_path, default_url, ShapefileOptions::default())
    }

    /// Alias for [`Planetiler::add_shapefile_source_with_options`] with an explicit `projection` (`None` to infer it
    /// from the `.prj` file). The projection can be any EPSG code (`EPSG:2056`, `urn:ogc:def:crs:EPSG::2056`,
    /// optionally with a `:lon_first` / `:lat_first` suffix), a PROJ string or WKT, see [`crate::geo::crs`].
    pub fn add_shapefile_source_with_projection(
        &mut self,
        projection: Option<&str>,
        name: &str,
        default_path: impl Into<PathBuf>,
        default_url: Option<&str>,
    ) -> anyhow::Result<&mut Self> {
        self.add_shapefile_source_with_options(
            name,
            default_path,
            default_url,
            ShapefileOptions::default().with_projection(projection),
        )
    }

    /// Alias for [`Planetiler::add_shapefile_source_with_options`] for the files matching `glob_pattern` in a
    /// directory or zip archive (downloaded from `default_url` if set) with an explicit `projection`. Zip files that
    /// match are searched for `*.shp` files.
    pub fn add_shapefile_glob_source(
        &mut self,
        projection: Option<&str>,
        name: &str,
        base_path: impl Into<PathBuf>,
        glob_pattern: &str,
        default_url: Option<&str>,
    ) -> anyhow::Result<&mut Self> {
        self.add_shapefile_source_with_options(
            name,
            base_path,
            default_url,
            ShapefileOptions::default().with_projection(projection).with_glob_pattern(glob_pattern),
        )
    }

    /// Adds a new OGC GeoPackage source that will be processed when [`Planetiler::run`] is called.
    ///
    /// If given a path to a ZIP file containing one or more GeoPackages, each `.gpkg` file within will be extracted to
    /// a temporary directory at runtime (or next to the zip with `<name>_keep_unzipped`). `projection` overrides the
    /// reference system of the feature tables (same syntax as
    /// [`Planetiler::add_shapefile_source_with_projection`]).
    pub fn add_geopackage_source(
        &mut self,
        projection: Option<&str>,
        name: &str,
        default_path: impl Into<PathBuf>,
        default_url: Option<&str>,
    ) -> anyhow::Result<&mut Self> {
        let path = self.get_path(name, "geopackage", default_path.into(), default_url);
        let keep_unzipped = self.get_keep_unzipped(name);
        let projection = projection.map(str::to_string);
        let description = format!("Process features in {}", path.display());
        let source_name = name.to_string();
        self.add_source(name, &description, false, move |ctx| {
            let unzip_dir = if keep_unzipped { unzipped_sibling(&path) } else { ctx.tmp_dir.clone() };
            let paths = move || {
                let source_paths = if file_utils::has_extension(&path, "zip") {
                    file_utils::walk_path_with_pattern(&path, "*.gpkg")?
                } else {
                    vec![path.clone()]
                };
                if source_paths.is_empty() {
                    bail!("No .gpkg files found in {}", path.display());
                }
                Ok(source_paths)
            };
            let (reader_name, bounds) = (source_name.clone(), ctx.config.bounds.clone());
            let factory = move |path: &Path| {
                let projection = projection.as_deref();
                GeoPackageReader::new(projection, &reader_name, path, &unzip_dir, keep_unzipped, Some(&bounds))
            };
            Ok(file_source(&source_name, paths, factory, ctx))
        })
    }

    /// Adds a new GeoJSON or newline-delimited GeoJSON source that will be processed when [`Planetiler::run`] is
    /// called.
    pub fn add_geojson_source(
        &mut self,
        name: &str,
        default_path: impl Into<PathBuf>,
        default_url: Option<&str>,
    ) -> anyhow::Result<&mut Self> {
        let path = self.get_path(name, "geojson", default_path.into(), default_url);
        let description = format!("Process features in {}", path.display());
        let source_name = name.to_string();
        self.add_source(name, &description, false, move |ctx| {
            let reader_name = source_name.clone();
            let factory = move |path: &Path| Ok(GeoJsonReader::new(&reader_name, path));
            Ok(file_source(&source_name, move || Ok(vec![path.clone()]), factory, ctx))
        })
    }

    /// Adds a new Natural Earth sqlite file source (the `.sqlite` file or a `.zip` containing it) that will be
    /// processed when [`Planetiler::run`] is called. Deprecated in Java in favor of
    /// [`Planetiler::add_geopackage_source`].
    pub fn add_natural_earth_source(
        &mut self,
        name: &str,
        default_path: impl Into<PathBuf>,
        default_url: Option<&str>,
    ) -> anyhow::Result<&mut Self> {
        let path = self.get_path(name, "sqlite db", default_path.into(), default_url);
        let keep_unzipped = self.get_keep_unzipped(name);
        let description = format!("Process features in {}", path.display());
        let source_name = name.to_string();
        self.add_source(name, &description, false, move |ctx| {
            let unzip_dir = if keep_unzipped { unzipped_sibling(&path) } else { ctx.tmp_dir.clone() };
            let reader_name = source_name.clone();
            let factory = move |path: &Path| NaturalEarthReader::new(&reader_name, path, &unzip_dir, keep_unzipped);
            Ok(file_source(&source_name, move || Ok(vec![path.clone()]), factory, ctx))
        })
    }

    /// Adds a new [geoparquet](https://github.com/opengeospatial/geoparquet) source that will be processed when
    /// [`Planetiler::run`] is called.
    ///
    /// - `hive_partitioning`: parse extra feature tags from the file path, for example `{theme="buildings",
    ///   type="part"}` from `base/theme=buildings/type=part/file.parquet`
    /// - `get_id`: extracts a unique vector tile feature ID from each input feature (strings/binary are hashed)
    /// - `get_layer`: extracts the source layer from the properties of each input feature
    pub fn add_parquet_source(
        &mut self,
        name: &str,
        paths: Vec<PathBuf>,
        hive_partitioning: bool,
        get_id: Option<IdGenerator>,
        get_layer: Option<LayerGenerator>,
    ) -> anyhow::Result<&mut Self> {
        let resolved = paths.clone();
        let source_name = name.to_string();
        self.add_parquet_source_lazy(
            name,
            paths,
            move || Ok(resolved.clone()),
            hive_partitioning,
            get_id,
            get_layer,
            move |ctx| ctx.downloads.when_downloaded(&source_name),
            None,
        )
    }

    /// Adds a new [geoparquet](https://github.com/opengeospatial/geoparquet) source that will be processed when
    /// [`Planetiler::run`] is called.
    ///
    /// If the file does not exist and the `download` argument is set, then with `download=cached` (or `true`) or
    /// `download=streaming` only the parts of `default_url` the map bounds need get read with range requests (keeping
    /// them in a sparse file at the source's path with `cached`), and with `download=full` the whole file gets
    /// downloaded first. `download_<name>` overrides that for this source.
    ///
    /// To override the location of the file, set `name_path=newpath.parquet` in the arguments and to override the
    /// download URL set `name_url=http://url/of/file.parquet`.
    pub fn add_parquet_source_from_url(
        &mut self,
        name: &str,
        default_path: impl Into<PathBuf>,
        default_url: &str,
    ) -> anyhow::Result<&mut Self> {
        let source = self.source_args(name, "parquet", default_path.into(), Some(default_url));
        if source.mode.fetch_while_processing()
            && let Some(url) = source.url.clone()
        {
            let (source_name, hint, downloader) = (name.to_string(), default_url.to_string(), self.downloader.clone());
            let description =
                format!("Process features in {} using {} range requests to {url}", source.path.display(), source.mode);
            let (mode, refresh) = (source.mode, source.refresh);
            let path_to_url = BTreeMap::from([(source.path, url)]);
            return self.add_source(name, &description, true, move |ctx| {
                let downloader = shared_downloader(&downloader, &ctx.config);
                let reader = ParquetReader::new(&source_name, ctx.stats.clone()).remote_source(
                    move || Ok(path_to_url),
                    mode,
                    refresh,
                    &downloader,
                    &ctx.config,
                    &ctx.profile,
                );
                Ok(with_source_download_hint(Some(hint), reader))
            });
        }
        self.add_download(&source);
        let path = source.path;
        let source_name = name.to_string();
        self.add_parquet_source_lazy(
            name,
            vec![path.clone()],
            move || Ok(vec![path.clone()]),
            false,
            None,
            None,
            move |ctx| ctx.downloads.when_downloaded(&source_name),
            Some(default_url.to_string()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn add_parquet_source_lazy(
        &mut self,
        name: &str,
        base: Vec<PathBuf>,
        paths: impl Fn() -> anyhow::Result<Vec<PathBuf>> + Send + Sync + 'static,
        hive_partitioning: bool,
        get_id: Option<IdGenerator>,
        get_layer: Option<LayerGenerator>,
        downloaded: impl FnOnce(&OpenContext) -> Done + 'static,
        default_url: Option<String>,
    ) -> anyhow::Result<&mut Self> {
        let free_after_reading = self.arguments.get_boolean(
            &format!("free_{name}_after_read"),
            &format!("delete {name} input file after reading to make space for output (reduces peak disk usage)"),
            false,
        );
        let prefix = common_parent_prefix(&base);
        for path in base {
            self.input_paths.push(InputPath { id: name.to_string(), path, free_after_reading, reads_partial: true });
        }
        let source_name = name.to_string();
        self.add_source(name, &format!("Process features in {prefix}"), false, move |ctx| {
            let downloaded = downloaded(ctx);
            let reader =
                ParquetReader::with_options(&source_name, ctx.stats.clone(), get_id, get_layer, hive_partitioning)
                    .source(paths, downloaded, &ctx.config, &ctx.profile);
            Ok(with_source_download_hint(default_url, reader))
        })
    }

    /// Adds a new [Overture Maps](https://overturemaps.org/) source that reads from a mirror of overture data on disk
    /// under `root_path/theme=<theme>/type=<type>/*.parquet` (override with `<name>_path`), downloading the files
    /// from the STAC catalog first when `--download` or `--refresh_<name>` is set.
    ///
    /// With `download=cached` (or `true`) or `download=streaming`, only the parts of the files in the catalog that the
    /// map bounds need get read with range requests (keeping them in sparse files under `root_path` with `cached`),
    /// and with `download=full` the whole files in the map bounds get downloaded first. `download_<name>` overrides
    /// that for this source.
    pub fn add_overture_source(
        &mut self,
        name: &str,
        theme: &str,
        type_: &str,
        root_path: impl Into<PathBuf>,
    ) -> anyhow::Result<&mut Self> {
        let download_dir =
            self.arguments.file(&format!("{name}_path"), &format!("{name} overture download directory"), root_path);
        let refresh = self.refresh_source(name);
        let catalog_url = self.arguments.get_string(
            "overture_catalog_url",
            "Overture STAC catalog to find files in",
            crate::util::overture_stac::DEFAULT_CATALOG_URL,
        );
        let type_dir = download_dir.join(format!("theme={theme}")).join(format!("type={type_}"));
        // Files on disk without the list of files from an earlier lookup are a mirror made with another tool, so read
        // them as they are unless asked to download.
        let mirrored = !type_dir.join("stac-lookup.json").exists()
            && type_dir.is_dir()
            && file_utils::walk_path_with_pattern(&type_dir, "*.parquet").is_ok_and(|files| !files.is_empty());
        let asked_to_download =
            self.explicit_download || refresh || self.arguments.contains(&format!("download_{name}"));
        let requested_mode = self.download_mode_for(name);
        let mode = if mirrored && !asked_to_download { DownloadMode::None } else { requested_mode };
        let local_path = {
            let type_dir = type_dir.clone();
            move |url: &str| type_dir.join(url.rsplit('/').next().unwrap_or(url))
        };
        let id: IdGenerator = Arc::new(|tags: &Tags| tags.get("id").cloned().unwrap_or(Value::Null));
        let layer: LayerGenerator = Arc::new(|tags: &Tags| tags.get("type").cloned().unwrap_or(Value::Null));

        // sources get opened once the map bounds are known, so each one's catalog lookup starts then, all at once
        let lookup = {
            let (theme, type_) = (theme.to_string(), type_.to_string());
            let (downloader, stac) = (self.downloader.clone(), self.overture_stac.clone());
            let saved_list = type_dir.join("stac-lookup.json");
            move |config: &PlanetilerConfig| {
                shared_overture_stac(&stac, &downloader, config).get_parquet_urls_saved(
                    &catalog_url,
                    &theme,
                    &type_,
                    &config.bounds,
                    &saved_list,
                    refresh,
                )
            }
        };
        let downloader = self.downloader.clone();
        let source_name = name.to_string();

        if mode.fetch_while_processing() {
            let description = format!("Process features in {} using {mode} range requests", type_dir.display());
            return self.add_source(name, &description, true, move |ctx| {
                let config = ctx.config.clone();
                let path_to_url = move || {
                    Ok(lookup(&config)?.into_iter().map(|url| (local_path(&url), url)).collect::<BTreeMap<_, _>>())
                };
                let reader = ParquetReader::with_options(&source_name, ctx.stats.clone(), Some(id), Some(layer), true);
                Ok(Arc::new(reader.remote_source(
                    path_to_url,
                    mode,
                    refresh,
                    &shared_downloader(&downloader, &ctx.config),
                    &ctx.config,
                    &ctx.profile,
                )))
            });
        }

        let download = mode.enabled() || refresh;
        if download {
            // ensure parent directory exists
            file_utils::create_directory(&type_dir)?;
        }
        let find_dir = type_dir.clone();
        let download_name = name.to_string();
        self.add_parquet_source_lazy(
            name,
            vec![type_dir],
            move || {
                if !find_dir.is_dir() {
                    return Ok(vec![]);
                }
                file_utils::walk_path_with_pattern(&find_dir, "*.parquet")
            },
            true,
            Some(id),
            Some(layer),
            move |ctx| {
                if !download {
                    return Done::completed();
                }
                let (config, downloads) = (ctx.config.clone(), ctx.downloads.clone());
                let client = shared_downloader(&downloader, &config);
                client.clone().spawn(move || {
                    let files: Vec<(String, PathBuf)> = lookup(&config)?
                        .into_iter()
                        .map(|url| {
                            let path = local_path(&url);
                            (url, path)
                        })
                        .filter(|(_, path)| needs_download(path, refresh))
                        .collect();
                    downloads.start(&client, &download_name, files)?;
                    downloads.when_downloaded(&download_name).wait()
                })
            },
            None,
        )
    }

    /// Makes downloads use `downloader`, for tests to simulate a server.
    pub fn set_downloader(&mut self, downloader: Downloader) -> &mut Self {
        *self.downloader.lock() = Some(downloader);
        self
    }

    /// Makes Overture sources list their files with `overture_stac`, for tests to simulate the STAC catalog.
    pub fn set_overture_stac(&mut self, overture_stac: OvertureStac) -> &mut Self {
        *self.overture_stac.lock() = Some(Arc::new(overture_stac));
        self
    }

    fn refresh_source(&self, name: &str) -> bool {
        let refresh = self.arguments.get_boolean(
            &format!("refresh_{name}"),
            &format!("Download new version of {name} if changed"),
            self.refresh_sources,
        );
        refresh && !self.offline
    }

    fn download_mode_for(&mut self, name: &str) -> DownloadMode {
        let mode = self.arguments.get_string(
            &format!("download_{name}"),
            &format!("how to download {name}: false, cached (same as true), streaming or full"),
            self.download_mode.name(),
        );
        if self.offline {
            return DownloadMode::None;
        }
        // only_download is for running offline later, which needs whole files
        if self.only_download_sources {
            return DownloadMode::Full;
        }
        DownloadMode::parse(&mode).unwrap_or_else(|e| {
            self.argument_errors.push(e.context(format!("Invalid download_{name}")));
            self.download_mode
        })
    }

    /// Reads the arguments of a source with a local path and a download URL, each once so each gets logged once.
    fn source_args(&mut self, name: &str, type_: &str, default_path: PathBuf, default_url: Option<&str>) -> SourceArgs {
        let path = self.arguments.file(&format!("{name}_path"), &format!("{name} {type_} path"), default_path);
        let refresh = self.refresh_source(name);
        let mode = self.download_mode_for(name);
        // read even when nothing gets downloaded, so that setting it is never an unknown option
        let (key, description) = (format!("{name}_url"), format!("{name} {type_} url"));
        let url = match default_url {
            Some(default) => Some(self.arguments.get_string(&key, &description, default)),
            None => self.arguments.get_string_opt(&key, &description),
        };
        let url = url.filter(|_| mode.enabled() || refresh);
        SourceArgs { name: name.to_string(), path, url, mode, refresh }
    }

    /// Queues `source` for a full download if it is incomplete or needs a refresh.
    fn add_download(&mut self, source: &SourceArgs) {
        if let Some(url) = &source.url
            && needs_download(&source.path, source.refresh)
        {
            self.to_download.push(ToDownload { id: source.name.clone(), url: url.clone(), path: source.path.clone() });
        }
    }

    /// Adds a new stage that will be invoked when [`Planetiler::run`] is called.
    ///
    /// - `name`: string to use in stats and logs to identify this stage
    /// - `description`: details to print when logging what stages will run
    pub fn add_stage(
        &mut self,
        name: &str,
        description: &str,
        task: impl FnOnce(&mut StageContext<'_>) -> anyhow::Result<()> + 'static,
    ) -> anyhow::Result<&mut Self> {
        self.append_stage(Stage {
            id: name.to_string(),
            details: vec![format!("{name}: {description}")],
            kind: StageKind::Sequential(Box::new(task)),
        })
    }

    /// Adds a stage like [`Planetiler::add_stage`] that is skipped when the profile does not care about source
    /// `name` ([`Profile::cares_about_source`]).
    pub fn add_source_stage(
        &mut self,
        name: &str,
        description: &str,
        task: impl FnOnce(&mut StageContext<'_>) -> anyhow::Result<()> + 'static,
    ) -> anyhow::Result<&mut Self> {
        let task = self.if_source_used(name, Box::new(task));
        let details = vec![format!("{name}: {description}")];
        self.append_stage(Stage { id: name.to_string(), details, kind: StageKind::Sequential(task) })
    }

    /// Reads the sources added next to each other (anything but OpenStreetMap data) together in one shared pipeline
    /// instead of one after another, which keeps more cores busy while sources are small or still downloading.
    ///
    /// Features from sources read together reach [`Profile::process_feature`] in no particular order, and
    /// [`Profile::finish`] runs for each of them once all of them have been processed. Call
    /// [`Planetiler::wait_for_previous_sources`] before adding a source that needs the ones before it to be finished
    /// first. OpenStreetMap data and [stages](Planetiler::add_stage) always wait for the sources added before them. The
    /// `--read-sources-sequentially` argument turns this off when running.
    pub fn read_sources_together(&mut self) -> &mut Self {
        self.read_sources_together = true;
        self
    }

    /// Makes the next source added wait until the sources added before it have been processed and [`Profile::finish`]
    /// has run for them, instead of being read together with them after [`Planetiler::read_sources_together`].
    pub fn wait_for_previous_sources(&mut self) -> &mut Self {
        self.next_source_waits_for_previous = true;
        self
    }

    /// Adds a source that [`Planetiler::read_sources_together`] can read together with the sources added right before
    /// and after it. `open` gets called once the map bounds are known.
    fn add_source(
        &mut self,
        name: &str,
        description: &str,
        fetches_while_processing: bool,
        open: impl FnOnce(&OpenContext) -> anyhow::Result<Arc<dyn SourceReader>> + 'static,
    ) -> anyhow::Result<&mut Self> {
        let waits_for_previous = std::mem::take(&mut self.next_source_waits_for_previous);
        self.append_stage(Stage {
            id: name.to_string(),
            details: vec![format!("{name}: {description}")],
            kind: StageKind::Source { fetches_while_processing, waits_for_previous, open: Box::new(open) },
        })
    }

    /// Sets the default languages that will be used by [`Planetiler::translations`] when not overridden by the
    /// `languages` argument.
    pub fn set_default_languages<S: AsRef<str>>(&mut self, languages: &[S]) -> &mut Self {
        self.default_languages = languages.iter().map(|s| s.as_ref().to_string()).collect();
        self
    }

    /// Updates [`Planetiler::translations`] to use name translations fetched from wikidata based on the
    /// [wikidata tag](https://www.wikidata.org/wiki/Wikidata:OpenStreetMap) on OSM elements.
    ///
    /// When either `only_fetch_wikidata` or `fetch_wikidata` arguments are set to true, this downloads translations for
    /// every OSM element that the profile cares about and stores them to `default_wikidata_cache` (or the value of the
    /// `wikidata_cache` argument) before processing any sources.
    ///
    /// As long as `use_wikidata` is not set to false, then previously-downloaded wikidata translations will be loaded
    /// from the cache file, so you can run with `fetch_wikidata=true` once, then without it each subsequent run to only
    /// download translations once.
    pub fn fetch_wikidata_name_translations(
        &mut self,
        default_wikidata_cache: impl Into<PathBuf>,
    ) -> anyhow::Result<&mut Self> {
        let args = &self.arguments;
        self.only_fetch_wikidata =
            args.get_boolean("only_fetch_wikidata", "fetch wikidata translations then quit", self.only_fetch_wikidata);
        self.fetch_wikidata = self.only_fetch_wikidata
            || args.get_boolean("fetch_wikidata", "fetch wikidata translations then continue", self.fetch_wikidata);
        self.use_wikidata = self.fetch_wikidata || args.get_boolean("use_wikidata", "use wikidata translations", true);
        self.wikidata_names_file = Some(args.file("wikidata_cache", "wikidata cache file", default_wikidata_cache));
        self.wikidata_max_age = args.get_duration(
            "wikidata_max_age",
            "Maximum age of Wikidata translations (in ISO-8601 duration format PnDTnHnMn.nS; 0S = disabled)",
            "0s",
        )?;
        self.wikidata_update_limit = args
            .get_integer(
                "wikidata_update_limit",
                "Limit on how many old translations to update during one download (0 = disabled)",
                0,
            )?
            .max(0) as usize;
        Ok(self)
    }

    /// Returns the translations to use for names, configured from the `languages` and `transliterate` arguments
    /// (and the profile's default languages).
    pub fn translations(&mut self) -> Arc<Translations> {
        if let Some(t) = &self.translations {
            return t.clone();
        }
        let transliterate = self.arguments.get_boolean("transliterate", "attempt to transliterate latin names", false);
        let mut languages = self.arguments.get_list(
            "languages",
            "Languages to include labels for. \"default\" expands to the default set of languages configured by the profile. \"-lang\" excludes \"lang\". \"*\" includes every language not listed.",
            &self.default_languages,
        );
        if languages.iter().any(|l| l == "default") {
            languages.retain(|l| l != "default");
            languages.extend(self.default_languages.iter().cloned());
        }
        let mut translations = Translations::default_provider(&languages);
        translations
            .set_should_transliterate(transliterate)
            .set_extra_name_tags(&self.config.extra_name_tags)
            .add_fallback_translation_provider_arc(self.wikidata_provider.clone());
        let translations = Arc::new(translations);
        self.translations = Some(translations.clone());
        translations
    }

    fn append_stage(&mut self, stage: Stage) -> anyhow::Result<&mut Self> {
        if self.stages.iter().any(|other| other.id == stage.id) {
            bail!("Duplicate stage name: {}", stage.id);
        }
        self.stages.push(stage);
        Ok(self)
    }

    /// Returns whether to keep unzipped copies of source `name` (`<name>_keep_unzipped` argument).
    pub fn get_keep_unzipped(&self, name: &str) -> bool {
        self.arguments.get_boolean(
            &format!("{name}_keep_unzipped"),
            &format!("keep unzipped {name} after reading"),
            self.config.keep_unzipped_sources,
        )
    }

    /// Sets the profile implementation that controls how source features map to output map elements.
    pub fn set_profile(&mut self, profile: impl Profile + 'static) -> &mut Self {
        self.profile = Some(Arc::new(profile));
        self
    }

    /// Sets an already-shared profile.
    pub fn set_profile_arc(&mut self, profile: Arc<dyn Profile>) -> &mut Self {
        self.profile = Some(profile);
        self
    }

    /// Sets a profile that needs information from this runner (translations, config, stats) to be instantiated.
    ///
    /// Construction is deferred until [`Planetiler::profile`] or [`Planetiler::run`] is called.
    pub fn set_profile_provider(
        &mut self,
        provider: impl FnOnce(&mut Planetiler) -> anyhow::Result<Arc<dyn Profile>> + 'static,
    ) -> &mut Self {
        self.profile_provider = Some(Box::new(provider));
        self
    }

    /// Sets the location of the output archive to write rendered tiles to. Fails at [`Planetiler::run`] if the
    /// archive already exists (unless `--force` or `--append`).
    ///
    /// To override the location of the file, set `output=newpath` in the arguments. To set options for the output
    /// add `output.mbtiles?arg=value` or add command-line argument `mbtiles_arg=value`.
    pub fn set_output(&mut self, default_output_uri: impl AsRef<Path>) -> anyhow::Result<&mut Self> {
        let default = default_output_uri.as_ref().to_string_lossy().to_string();
        let uri = self.arguments.get_string("output|-o", "output tile archive URI", &default);
        self.output = Some(TileArchiveConfig::from(&uri)?);
        Ok(self)
    }

    /// Legacy `setOutput(argument, fallback)`: reads the output from `output` or `argument`.
    pub fn set_output_with_argument(
        &mut self,
        argument: &str,
        fallback: impl AsRef<Path>,
    ) -> anyhow::Result<&mut Self> {
        let default = fallback.as_ref().to_string_lossy().to_string();
        let uri = self.arguments.get_string(&format!("output|{argument}|-o"), "output tile archive path", &default);
        self.output = Some(TileArchiveConfig::from(&uri)?);
        Ok(self)
    }

    /// Like [`Planetiler::set_output`] but overwrites the archive if it already exists.
    pub fn overwrite_output(&mut self, default_output_uri: impl AsRef<Path>) -> anyhow::Result<&mut Self> {
        self.overwrite = true;
        self.set_output(default_output_uri)
    }

    /// Like [`Planetiler::set_output_with_argument`] but overwrites the archive if it already exists.
    pub fn overwrite_output_with_argument(
        &mut self,
        argument: &str,
        fallback: impl AsRef<Path>,
    ) -> anyhow::Result<&mut Self> {
        self.overwrite = true;
        self.set_output_with_argument(argument, fallback)
    }

    pub fn arguments(&self) -> &Arguments {
        &self.arguments
    }

    pub fn osm_input_file(&self) -> Option<&OsmInputFile> {
        self.osm_input_file.as_ref()
    }

    pub fn config(&self) -> &Arc<PlanetilerConfig> {
        &self.config
    }

    pub fn stats(&self) -> &StatsRef {
        &self.stats
    }

    pub fn tmp_dir(&self) -> &Path {
        &self.tmp_dir
    }

    /// The output archive, if set.
    pub fn output(&self) -> Option<&TileArchiveConfig> {
        self.output.as_ref()
    }

    /// Returns the profile, constructing it from the provider set with [`Planetiler::set_profile_provider`] if needed.
    pub fn profile(&mut self) -> anyhow::Result<Option<Arc<dyn Profile>>> {
        if self.profile.is_none()
            && let Some(provider) = self.profile_provider.take()
        {
            self.profile = Some(provider(self)?);
        }
        Ok(self.profile.clone())
    }

    fn if_source_used(&self, name: &str, task: StageTask) -> StageTask {
        let name = name.to_string();
        Box::new(move |ctx: &mut StageContext<'_>| {
            if ctx.profile.cares_about_source(&name) {
                task(ctx)
            } else {
                log_unused(&name);
                Ok(())
            }
        })
    }

    /// Resolves the input path for source `name` (`<name>_path` argument), queues a download from `<name>_url` (or
    /// `default_url`) if `--download` or `--refresh_<name>` is set and the file is missing (or refreshing), and
    /// registers it as an input that must exist (Java `getPath`).
    pub fn get_path(&mut self, name: &str, type_: &str, default_path: PathBuf, default_url: Option<&str>) -> PathBuf {
        let source = self.source_args(name, type_, default_path, default_url);
        let free_after_reading = self.arguments.get_boolean(
            &format!("free_{name}_after_read"),
            &format!("delete {name} input file after reading to make space for output (reduces peak disk usage)"),
            false,
        );
        self.add_download(&source);
        self.input_paths.push(InputPath {
            id: name.to_string(),
            path: source.path.clone(),
            free_after_reading,
            reads_partial: false,
        });
        source.path
    }

    /// Registers an input path without download handling (used by sources like parquet that take explicit paths).
    pub fn add_input_path(&mut self, name: &str, path: PathBuf, free_after_reading: bool) -> &mut Self {
        self.input_paths.push(InputPath { id: name.to_string(), path, free_after_reading, reads_partial: false });
        self
    }

    /// Whether `--download` (or `--only_download`) was set.
    pub fn download_sources(&self) -> bool {
        self.download_sources
    }

    /// Whether `--refresh_sources` was set.
    pub fn refresh_sources(&self) -> bool {
        self.refresh_sources
    }

    /// Reads all elements from all sources that have been added, generates map features according to the profile,
    /// and writes the rendered tiles to the output archive.
    pub fn run(&mut self) -> anyhow::Result<()> {
        self.run_stages().map_err(|error| {
            let Some(output) = &self.output else { return error };
            match self.disk_space_advice(output).explain_failure(&error, self.sources_read) {
                Some(advice) => error.context(advice),
                None => error,
            }
        })
    }

    fn run_stages(&mut self) -> anyhow::Result<()> {
        let show_version = self.arguments.get_boolean("version", "show version then exit", false);
        let build_info = BuildInfo::get();
        let version = build_info.version.as_deref().unwrap_or("unknown");
        tracing::debug!(
            "Planetiler {version}, git {}, built {}, {} {}, {} threads, {} of memory",
            build_info.githash.as_deref().unwrap_or("unknown"),
            build_info.build_time_string().as_deref().unwrap_or("unknown"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            self.config.threads,
            format::storage(process_info::get_max_memory_bytes(), false),
        );
        if show_version {
            tracing::info!("Planetiler {version}");
            return Ok(());
        }
        if !self.argument_errors.is_empty() {
            return Err(self.argument_errors.remove(0));
        }
        let Some(profile) = self.profile()? else { bail!("No profile specified") };
        let Some(output) = self.output.clone() else { bail!("No output specified") };
        if self.stages.is_empty() {
            bail!("No sources specified");
        }
        if self.ran {
            bail!("Can only run once");
        }
        self.ran = true;

        let help = self.arguments.help_requested();
        let layer_stats_path = self.arguments.file(
            "layer_stats",
            "layer stats output path",
            // default to <output file>.layerstats.tsv.gz
            tile_size_stats::get_default_layerstats_path(
                &output.get_local_path().unwrap_or_else(|| PathBuf::from("output")),
            ),
        );

        // These get read while writing the output, so read them now for the check below.
        tile_archives::read_options(&output, &self.config)?;
        TileArchiveMetadata::from_profile(&*profile, &self.config);
        if help {
            print!("{}", self.arguments.options_help());
            return Ok(());
        }
        // before anything gets deleted or downloaded
        self.arguments.fail_on_unknown_options()?;

        if let Some(tests) = &self.only_run_tests {
            let success = java_profile_validator::validate(&*profile, tests, &self.config)?;
            if !success {
                bail!("Profile tests in {} failed", tests.display());
            }
            return Ok(());
        } else if self.only_download_sources {
            // don't check files if not generating map
        } else if self.config.append {
            if !output.format.supports_append() {
                bail!("cannot append to {}", output.format.id());
            }
            if !output.exists() {
                bail!("{} must exist when appending", output.uri);
            }
        } else if self.overwrite || self.config.force {
            output.delete().with_context(|| format!("deleting {}", output.uri))?;
        } else if output.exists() {
            bail!("{} already exists, use the --force argument to overwrite or --append.", output.uri);
        }

        let config = self.config.clone();
        if config.tile_write_threads < 1 {
            bail!("require tile_write_threads >= 1");
        }
        if config.tile_write_threads > 1 {
            if !output.format.supports_concurrent_writes() {
                bail!("{} doesn't support concurrent writes", output.format);
            }
            for i in 1..config.tile_write_threads {
                let p = output.get_path_for_multi_threaded_writer(i)?;
                if !config.append && (self.overwrite || config.force) {
                    file_utils::delete(&[&p]);
                }
                if config.append && !output.exists_at(Some(&p)) {
                    bail!("indexed archive \"{}\" must exist when appending", p.display());
                } else if !config.append && output.exists_at(Some(&p)) {
                    bail!("indexed archive \"{}\" must not exist when not appending", p.display());
                }
            }
        }

        // Keep reuse metadata next to feature.db so it survives directory cleanup and is easy to atomically manage.
        let feature_db_name =
            self.feature_db_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let string_encoder_path = self.feature_db_path.join(format!("{feature_db_name}.strings"));
        let run_manifest_path = self.feature_db_path.join(format!("{feature_db_name}.runs"));
        let source_info_path = self.feature_db_path.join(format!("{feature_db_name}.sources"));
        let has_reusable_feature_db = self.feature_db_path.exists()
            && string_encoder_path.exists()
            && run_manifest_path.exists()
            && source_info_path.exists();
        let reuse_existing_feature_db = config.reuse_feature_db && has_reusable_feature_db;

        tracing::info!("Planetiler {version}, {} profile", profile.name());
        tracing::info!("Building {}", output.uri);
        tracing::debug!("Phases:");
        if !self.to_download.is_empty() {
            let mut ids: Vec<&str> = self.to_download.iter().map(|d| d.id.as_str()).collect();
            ids.dedup();
            tracing::debug!("  download: Download sources {ids:?}");
        }
        if !self.only_download_sources && self.fetch_wikidata {
            tracing::debug!("  wikidata: Fetch translations from wikidata query service");
        }
        if !self.only_download_sources && !self.only_fetch_wikidata {
            if reuse_existing_feature_db {
                tracing::debug!(
                    "  reuse: Reusing existing feature DB at {} (skipping source reading stages)",
                    self.feature_db_path.display()
                );
            } else {
                for stage in &self.stages {
                    for details in &stage.details {
                        tracing::debug!("  {details}");
                    }
                }
            }
            tracing::debug!("  archive: Encode each tile and write to {}", output.uri);
        }

        if reuse_existing_feature_db {
            tracing::info!("Reusing existing feature DB state at {}", self.feature_db_path.display());
        } else {
            if config.reuse_feature_db {
                tracing::info!(
                    "--reuse_featuredb enabled with no previous reusable state; building feature DB for reuse"
                );
            }
            file_utils::delete(&[&self.feature_db_path]);
        }
        // in case any temp files are left from a previous run...
        file_utils::delete(&[&self.node_db_path, &self.multipolygon_path]);
        if !reuse_existing_feature_db {
            file_utils::delete(&[&self.tmp_dir]);
        }
        file_utils::create_directory(&self.tmp_dir)?;
        let mut parents = vec![self.node_db_path.clone(), self.feature_db_path.clone(), self.multipolygon_path.clone()];
        parents.extend(output.get_local_base_path());
        file_utils::create_parent_directories(&parents)?;

        if reuse_existing_feature_db {
            // no source gets read, and the bounds come from the run that wrote the feature DB
            self.restore_source_info(&source_info_path)?;
        } else {
            self.ensure_input_files_exist(&profile)?;
            self.add_osm_bounds_fallback(&profile)?;
        }
        self.start_pending_downloads(&profile)?;
        // A reused feature DB, --only-download and --only-fetch-wikidata don't read the sources, but their downloads
        // still run, so only open the sources that need downloading.
        let only_downloads = self.only_download_sources || self.only_fetch_wikidata || reuse_existing_feature_db;
        let mut sources = self.open_sources(&profile, only_downloads)?;
        let config = self.config.clone();
        if self.fetch_osm_tile_stats {
            top_osm_tiles::download_precomputed(&shared_downloader(&self.downloader, &config));
        }

        if self.fetch_wikidata {
            self.await_downloads("wikidata", self.downloads.all())?;
            let infile = self.osm_input_file.as_ref().ok_or_else(|| anyhow!("no OSM input file to fetch wikidata"))?;
            let outfile = self.wikidata_names_file.as_ref().ok_or_else(|| anyhow!("no wikidata cache file"))?;
            wikidata::fetch_with_max_age(
                infile,
                outfile,
                &shared_downloader(&self.downloader, &config),
                wikidata::profile_filter(profile.clone()),
                self.stats.clone(),
                self.wikidata_max_age,
                self.wikidata_update_limit,
            )?;
        }
        if self.use_wikidata
            && let Some(file) = &self.wikidata_names_file
        {
            // fills in the deferred provider registered by `translations()`
            let loaded: WikidataTranslations = wikidata::load(file);
            let _ = self.wikidata_provider.0.set(Arc::new(loaded));
        }
        if only_downloads {
            // A source whose files come from a catalog lookup (Overture) only starts its downloads once the lookup
            // returns, so wait for the sources to be ready rather than for their downloads started so far.
            let other_downloads =
                self.downloads.all().into_iter().filter(|d| !sources.0.contains_key(d.id())).collect();
            self.await_sources_and_downloads("download", &sources, other_downloads)?;
            sources = OpenSources::default();
            if self.only_download_sources || self.only_fetch_wikidata {
                return Ok(()); // exit only if just fetching wikidata or downloading sources
            }
        }

        if let Some(osm_input_file) = self.osm_input_file.clone()
            && !reuse_existing_feature_db
        {
            let osm_size = self.osm_size_bytes(&osm_input_file)?;
            self.check_disk_space(&profile, osm_size, &output)?;
            self.check_memory(&profile, osm_size)?;
        }
        let config = self.config.clone();
        // must construct this after bounds providers are added in order to infer bounds from the input source if not
        // provided
        let mut metadata = TileArchiveMetadata::from_profile(&*profile, &config);

        let mut archive = tile_archives::new_writer(&output, &config)
            .map_err(|e| e.context(format!("Unable to write to {}", output.uri)))?;
        let mut feature_group = FeatureGroup::new_disk_backed(
            archive.tile_order(),
            &self.feature_db_path,
            profile.clone(),
            config.clone(),
            self.stats.clone(),
            reuse_existing_feature_db,
        )?;
        self.stats.monitor_file("nodes", self.node_db_path.clone());
        self.stats.monitor_file("features", self.feature_db_path.clone());
        self.stats.monitor_file("multipolygons", self.multipolygon_path.clone());
        let archive_path = output.get_local_path().unwrap_or_default();
        self.stats.monitor_file("archive", archive_path.clone());

        if reuse_existing_feature_db {
            feature_group.load_string_encoders(&string_encoder_path)?;
            feature_group.init_from_manifest(&run_manifest_path)?;
        } else {
            let group = Arc::new(feature_group);
            // with read_sources_together(), sources next to each other get read together, a sequential stage needs
            // everything before it to be finished
            let mut read_together = vec![];
            for stage in std::mem::take(&mut self.stages) {
                match stage.kind {
                    StageKind::Source { waits_for_previous, .. } => {
                        // a source the profile doesn't use never got opened
                        let Some(source) = sources.0.remove(&stage.id) else { continue };
                        if !self.read_sources_together || self.read_sources_sequentially || waits_for_previous {
                            self.process_together(&mut read_together, &group, &profile, &config)?;
                        }
                        // the stage that reads a source closes it
                        read_together.push((stage.id, source));
                    }
                    StageKind::Sequential(task) => {
                        self.process_together(&mut read_together, &group, &profile, &config)?;
                        self.await_downloads(&stage.id, self.downloads.of(&stage.id))
                            .map_err(|e| stage_error(&stage.id, e))?;
                        let mut ctx = StageContext {
                            name: &stage.id,
                            feature_group: &group,
                            profile: &profile,
                            config: &config,
                            stats: &self.stats,
                            metadata: &mut metadata,
                            tmp_dir: &self.tmp_dir,
                        };
                        task(&mut ctx).map_err(|e| stage_error(&stage.id, e))?;
                    }
                }
            }
            self.process_together(&mut read_together, &group, &profile, &config)?;
            feature_group =
                Arc::into_inner(group).ok_or_else(|| anyhow!("feature group still in use after reading sources"))?;

            tracing::debug!("Deleting node.db to make room for output file");
            profile.release();
            for input_path in &self.input_paths {
                if input_path.free_after_reading {
                    tracing::info!(
                        "Deleting {} ({}) to make room for output file",
                        input_path.id,
                        input_path.path.display()
                    );
                    file_utils::delete(&[&input_path.path]);
                }
            }

            self.sources_read = true;
            feature_group.prepare()?;
            if config.reuse_feature_db {
                feature_group.save_string_encoders(&string_encoder_path)?;
                feature_group.save_run_manifest(&run_manifest_path)?;
                self.save_source_info(&source_info_path, &config)?;
            }
        }
        for (key, value) in self.source_metadata.lock().iter() {
            metadata.set_extra_metadata(key.clone(), value);
        }

        let output_size = Arc::new(FileSize(archive_path));
        tile_archive_writer::write_output(
            &mut feature_group,
            archive.as_mut(),
            output_size,
            &metadata,
            Some(&layer_stats_path),
            &config,
            &self.stats,
        )
        .map_err(|e| e.context(format!("Unable to write to {}", output.uri)))?;
        archive.close().map_err(|e| e.context(format!("Unable to write to {}", output.uri)))?;
        drop(archive);
        drop(feature_group);

        if let Some(timer) = self.overall_timer.take() {
            timer.stop();
        }
        self.stats.print_summary();
        self.print_closing_lines(&output);
        self.stats.close();
        Ok(())
    }

    /// Credits, where to get help, and where the output went.
    fn print_closing_lines(&self, output: &TileArchiveConfig) {
        if let Some(acknowledgments) = &self.acknowledgments {
            tracing::info!(target: UNTIMED, "\n{acknowledgments}");
        }
        tracing::info!(target: UNTIMED, "\nQuestions or issues: https://github.com/iandees/planetiler-rust");
        tracing::info!(target: UNTIMED, "Support planetiler development: https://github.com/sponsors/onthegomap");
        if let Some(path) = output.get_local_path() {
            let size = if path.is_file() {
                format!(" ({})", format::storage(file_utils::size_or_zero(&path), false))
            } else {
                String::new()
            };
            let view = if output.format == crate::archive::tile_archive_config::Format::Pmtiles {
                ". View it on https://pmtiles.io"
            } else {
                ""
            };
            // shown with --quiet too
            tracing::warn!(target: RESULT, "Wrote {}{size}{view}", path.display());
        }
    }

    /// Sets the credits to print at the end of a run, for example for the data sources a profile uses.
    pub fn set_acknowledgments(&mut self, acknowledgments: &str) -> &mut Self {
        self.acknowledgments = Some(acknowledgments.to_string());
        self
    }

    fn disk_space_advice(&self, output: &TileArchiveConfig) -> DiskSpaceAdvice {
        DiskSpaceAdvice {
            sources: self
                .input_paths
                .iter()
                .map(|input| disk_space_advice::Source {
                    id: input.id.clone(),
                    path: input.path.clone(),
                    free_after_reading: input.free_after_reading,
                })
                .collect(),
            tmp_dir: self.tmp_dir.clone(),
            output: output.get_local_path(),
            compress_temp: self.config.compress_temp_storage,
            disk_of: Disk::of,
        }
    }

    fn check_disk_space(
        &self,
        profile: &Arc<dyn Profile>,
        osm_size: u64,
        output: &TileArchiveConfig,
    ) -> anyhow::Result<()> {
        let config = &self.config;
        let advice = self.disk_space_advice(output);
        let read_phase = ResourceUsage::new("reading the sources").how_to_free_disk(advice.read_phase_hint());
        let write_phase = ResourceUsage::new("writing the output").how_to_free_disk(advice.write_phase_hint());
        let node_map_size = OsmReader::estimate_node_location_usage_str(
            &config.node_map_type,
            &config.node_map_storage,
            osm_size,
            &self.tmp_dir,
        )?
        .disk_usage();
        let multipolygon_geometry_size = OsmReader::estimate_multipolygon_geometry_usage_str(
            &config.multipolygon_geometry_storage,
            osm_size,
            &self.tmp_dir,
        )?
        .disk_usage();
        let feature_size = profile.estimate_intermediate_disk_bytes(osm_size);
        let output_size = profile.estimate_output_bytes(osm_size);

        // node locations and multipolygon geometries only needed while reading inputs
        read_phase.add_disk(Some(&self.node_db_path), node_map_size, "temporary node location cache");
        read_phase.add_disk(
            Some(&self.multipolygon_path),
            multipolygon_geometry_size,
            "temporary multipolygon geometry cache",
        );
        // feature db persists across read/write phase
        if !config.features_in_memory {
            read_phase.add_disk(Some(&self.feature_db_path), feature_size, "temporary feature storage");
            write_phase.add_disk(Some(&self.feature_db_path), feature_size, "temporary feature storage");
        }
        // output only needed during write phase
        write_phase.add_disk(output.get_local_path().as_deref(), output_size, "archive output");
        // inputs marked free_<name>_after_read are deleted before the write phase
        for input_path in self.input_paths.iter().filter(|p| p.free_after_reading) {
            write_phase.free_disk(
                &input_path.path,
                file_utils::size_or_zero(&input_path.path),
                &format!("delete {} source after reading", input_path.id),
            );
        }

        read_phase.check_against_limits(config.force, true)?;
        write_phase.check_against_limits(config.force, true)?;
        Ok(())
    }

    fn check_memory(&self, profile: &Arc<dyn Profile>, osm_size: u64) -> anyhow::Result<()> {
        let config = &self.config;
        let check = ResourceUsage::new("reading the sources");
        let node_map_usages = OsmReader::estimate_node_location_usage_str(
            &config.node_map_type,
            &config.node_map_storage,
            osm_size,
            &self.tmp_dir,
        )?;
        // Java passes nodeMapStorage here too
        let multipolygon_geometry_usages =
            OsmReader::estimate_multipolygon_geometry_usage_str(&config.node_map_storage, osm_size, &self.tmp_dir)?;
        let memory_mapped_files = node_map_usages.disk_usage() + multipolygon_geometry_usages.disk_usage();

        check
            .add_all(&node_map_usages)
            .add_all(&multipolygon_geometry_usages)
            .add_memory(profile.estimate_ram_required(osm_size), "temporary profile storage");
        if config.features_in_memory {
            check.add_memory(profile.estimate_intermediate_disk_bytes(osm_size), "features in memory");
        }

        check.check_against_limits(config.force, true)?;

        // check off-heap memory if we can get it
        if let Some(extra_memory) = process_info::get_system_free_memory_bytes() {
            if extra_memory < memory_mapped_files {
                tracing::debug!(
                    "Planetiler will use ~{} memory-mapped files for node locations and multipolygon geometries but the OS only has {} available to cache pages, this may slow the import down. To speed up, run on a machine with more memory.",
                    format::storage(memory_mapped_files, false),
                    format::storage(extra_memory, false)
                );
            } else {
                tracing::debug!(
                    "✓ {} temporary files and {} of free memory for OS to cache them",
                    format::storage(memory_mapped_files, false),
                    format::storage(extra_memory, false)
                );
            }
        }
        Ok(())
    }

    /// Starts downloading every file queued by the sources the profile uses, without waiting for any of them.
    fn start_pending_downloads(&mut self, profile: &Arc<dyn Profile>) -> anyhow::Result<()> {
        let mut by_source: Vec<(String, Vec<(String, PathBuf)>)> = vec![];
        for download in std::mem::take(&mut self.to_download) {
            if !profile.cares_about_source(&download.id) {
                continue;
            }
            let file = (download.url, download.path);
            match by_source.iter_mut().find(|(id, _)| *id == download.id) {
                Some((_, files)) if files.contains(&file) => {}
                Some((_, files)) => files.push(file),
                None => by_source.push((download.id, vec![file])),
            }
        }
        if by_source.is_empty() {
            return Ok(());
        }
        let downloader = shared_downloader(&self.downloader, &self.config);
        for (id, files) in by_source {
            self.downloads.start(&downloader, &id, files)?;
        }
        Ok(())
    }

    /// Opens every source the profile uses, which starts whatever it can do before its turn to be read, except the ones
    /// that fetch while processing if `only_downloads`.
    fn open_sources(&mut self, profile: &Arc<dyn Profile>, only_downloads: bool) -> anyhow::Result<OpenSources> {
        let context = OpenContext {
            config: self.config.clone(),
            profile: profile.clone(),
            stats: self.stats.clone(),
            tmp_dir: self.tmp_dir.clone(),
            downloads: self.downloads.clone(),
        };
        let mut result = OpenSources::default();
        for stage in std::mem::take(&mut self.stages) {
            let Stage { id, details, kind } = stage;
            let StageKind::Source { fetches_while_processing, waits_for_previous, open } = kind else {
                self.stages.push(Stage { id, details, kind });
                continue;
            };
            if !profile.cares_about_source(&id) {
                log_unused(&id);
            } else if !only_downloads || !fetches_while_processing {
                let source = open(&context).map_err(|e| stage_error(&id, e))?;
                // A source that isn't ready yet waits for downloads, which a catalog lookup (Overture) may only start
                // later, so the row looks them up each time.
                if !fetches_while_processing && (self.downloads.contains(&id) || !source.when_ready().is_done()) {
                    let (downloads, id_done, id_total) = (self.downloads.clone(), id.clone(), id.clone());
                    let total = downloads.clone();
                    source.progress().set_download(
                        move || downloads.of(&id_done).iter().map(Download::bytes_downloaded).sum(),
                        move || total.of(&id_total).iter().map(Download::bytes_to_fetch).sum(),
                    );
                }
                result.0.insert(id.clone(), source);
            }
            // keep the place of this source among the stages; it has been opened so there is nothing left to do with
            // `open`
            let open: SourceOpener = Box::new(|_| bail!("source already opened"));
            let kind = StageKind::Source { fetches_while_processing, waits_for_previous, open };
            self.stages.push(Stage { id, details, kind });
        }
        Ok(result)
    }

    /// Reads the sources in `sources` in one shared pipeline, named after the source when there is only one, and empties
    /// it.
    fn process_together(
        &mut self,
        sources: &mut Vec<(String, Arc<dyn SourceReader>)>,
        group: &Arc<FeatureGroup>,
        profile: &Arc<dyn Profile>,
        config: &Arc<PlanetilerConfig>,
    ) -> anyhow::Result<()> {
        if sources.is_empty() {
            return Ok(());
        }
        let stage_name = if let [(name, _)] = sources.as_slice() {
            name.clone()
        } else {
            self.multi_source_stages += 1;
            match self.multi_source_stages {
                1 => "sources".to_string(),
                n => format!("sources-{n}"),
            }
        };
        // show the downloads for later stages too, so every transfer in progress is visible
        let mut other_downloads = BTreeMap::<String, Vec<Download>>::new();
        for download in self.downloads.all() {
            if !sources.iter().any(|(name, _)| name == download.id()) {
                other_downloads.entry(download.id().to_string()).or_default().push(download);
            }
        }
        let other_downloads = other_downloads
            .into_iter()
            .filter(|(_, downloads)| !downloads.iter().all(|d| d.done().is_done()))
            .map(|(id, downloads)| download_progress(&id, downloads))
            .collect();
        let sources = std::mem::take(sources).into_iter().map(|(_, source)| source).collect();
        process_sources(&stage_name, sources, other_downloads, group, config, profile, &self.stats)
            .map_err(|e| stage_error(&stage_name, e))
    }

    fn await_downloads(&self, stage: &str, downloads: Vec<Download>) -> anyhow::Result<()> {
        self.await_sources_and_downloads(stage, &OpenSources::default(), downloads)
    }

    /// Waits for `sources` to be ready and for `downloads` to finish, logging their progress under `stage` meanwhile.
    fn await_sources_and_downloads(
        &self,
        stage: &str,
        sources: &OpenSources,
        downloads: Vec<Download>,
    ) -> anyhow::Result<()> {
        let waiting_for = sources.0.values().map(|s| s.when_ready()).chain(downloads.iter().map(Download::done));
        let done = Done::join_all(waiting_for);
        if !done.is_done() {
            let mut rows: Vec<Arc<SourceProgress>> = sources.0.values().map(|s| s.progress().clone()).collect();
            let mut by_source = BTreeMap::<String, Vec<Download>>::new();
            for download in downloads {
                by_source.entry(download.id().to_string()).or_default().push(download);
            }
            rows.extend(by_source.into_iter().map(|(id, downloads)| download_progress(&id, downloads)));
            let mut loggers = ProgressLoggers::create();
            for row in rows {
                loggers = loggers.new_line().add(move || format!("  {}{}", row.name(), row.render()));
            }
            let loggers = loggers.new_line().add_process_stats();
            let previous = log_util::get_stage();
            log_util::set_stage(stage);
            let result = loggers.await_and_log(&done, self.config.log_interval);
            match previous {
                Some(previous) => log_util::set_stage(&previous),
                None => log_util::clear_stage(),
            }
            return result;
        }
        done.wait()
    }

    /// Makes the map bounds fall back to those of the `.osm.pbf` when none were given.
    fn add_osm_bounds_fallback(&mut self, profile: &Arc<dyn Profile>) -> anyhow::Result<()> {
        let Some(osm_input_file) = self.osm_input_file.clone() else { return Ok(()) };
        if self.config.bounds.lat_lon_opt().is_some() {
            return Ok(());
        }
        let mut new_config = (*self.config).clone();
        if !self.parse_node_bounds
            && let Some(bounds) = self.osm_header_bounds(profile, &osm_input_file)?
        {
            new_config.bounds.add_fallback_provider(&SavedBounds(bounds));
        }
        if new_config.bounds.lat_lon_opt().is_none() {
            // only a scan through the nodes can tell, which needs the whole file
            self.await_osm_download(profile, &osm_input_file)?;
            let node_bounds = OsmNodeBoundsProvider::new(osm_input_file, new_config.clone(), self.stats.clone());
            new_config.bounds.add_fallback_provider(&node_bounds);
        }
        self.config = Arc::new(new_config);
        Ok(())
    }

    /// Returns the bounds in the header of the `.osm.pbf`, without waiting for it if it has to be downloaded.
    fn osm_header_bounds(
        &mut self,
        profile: &Arc<dyn Profile>,
        osm_input_file: &OsmInputFile,
    ) -> anyhow::Result<Option<Envelope>> {
        let downloader = shared_downloader(&self.downloader, &self.config);
        let queued =
            self.to_download.iter_mut().find(|d| d.path == osm_input_file.path() && profile.cares_about_source(&d.id));
        if let Some(download) = queued {
            // The header is in the first few KB of the file, so read just that from the server and let everything that
            // needs the bounds start while the rest downloads. Remember the resolved URL so the download doesn't look
            // up a geofabrik: or aws: shortcut a second time.
            download.url = downloader.resolve(&download.url)?;
            let header = downloader
                .fetch_range(&download.url, ByteRange::new(0, FILE_PREFIX_BYTES))
                .and_then(|response| OsmInputFile::parse_header(&response.bytes));
            match header {
                Ok(header) => return Ok(header.map(|h| h.bounds)),
                Err(e) => {
                    // If the server doesn't support range requests, for example, read the header once the whole file
                    // is here.
                    tracing::debug!("Unable to read the header of {} before downloading it: {e:#}", download.url);
                    self.await_osm_download(profile, osm_input_file)?;
                }
            }
        }
        Ok(osm_input_file.get_lat_lon_bounds())
    }

    fn await_osm_download(&mut self, profile: &Arc<dyn Profile>, osm_input_file: &OsmInputFile) -> anyhow::Result<()> {
        self.start_pending_downloads(profile)?;
        self.await_downloads("osm_bounds", self.osm_downloads(osm_input_file))
    }

    /// Returns the downloads of the `.osm.pbf` file, if it needs downloading.
    fn osm_downloads(&self, osm_input_file: &OsmInputFile) -> Vec<Download> {
        self.downloads.all().into_iter().filter(|d| d.output() == osm_input_file.path()).collect()
    }

    /// Returns the size of the `.osm.pbf` file, which may still be downloading.
    fn osm_size_bytes(&self, osm_input_file: &OsmInputFile) -> anyhow::Result<u64> {
        let mut download_size = 0;
        for download in self.osm_downloads(osm_input_file) {
            download_size += download.wait_for_size()?;
        }
        // an up-to-date file that didn't need downloading after all reports 0
        Ok(if download_size > 0 { download_size } else { osm_input_file.disk_usage_bytes() })
    }

    // a reused feature DB skips reading the sources, so save what else reading them determined next to it
    fn save_source_info(&self, path: &Path, config: &PlanetilerConfig) -> anyhow::Result<()> {
        let bounds = (!config.bounds.is_world()).then(|| {
            let lat_lon = config.bounds.lat_lon();
            [lat_lon.min_x, lat_lon.min_y, lat_lon.max_x, lat_lon.max_y]
        });
        let info = SourceInfo { bounds, metadata: self.source_metadata.lock().clone() };
        std::fs::write(path, serde_json::to_vec(&info)?)
            .with_context(|| format!("Unable to save source info to {}", path.display()))
    }

    fn restore_source_info(&mut self, path: &Path) -> anyhow::Result<()> {
        let info: SourceInfo = serde_json::from_slice(
            &std::fs::read(path).with_context(|| format!("Unable to load source info from {}", path.display()))?,
        )
        .with_context(|| format!("Unable to load source info from {}", path.display()))?;
        self.source_metadata.lock().extend(info.metadata);
        if let Some([min_x, min_y, max_x, max_y]) = info.bounds {
            let mut new_config = (*self.config).clone();
            new_config.bounds.add_fallback_provider(&SavedBounds(Envelope::new(min_x, max_x, min_y, max_y)));
            self.config = Arc::new(new_config);
        }
        Ok(())
    }

    /// Fails with every missing source at once, rather than one per run.
    fn ensure_input_files_exist(&self, profile: &Arc<dyn Profile>) -> anyhow::Result<()> {
        let queued: HashSet<&Path> = self.to_download.iter().map(|d| d.path.as_path()).collect();
        let mut missing: IndexMap<&str, Vec<String>> = IndexMap::new();
        for input_path in &self.input_paths {
            // files that are about to be downloaded don't have to exist yet
            if !profile.cares_about_source(&input_path.id) || queued.contains(input_path.path.as_path()) {
                continue;
            }
            let problem = if !input_path.path.exists() {
                "does not exist"
            } else if !input_path.reads_partial && CachedRangeFile::is_partial(&input_path.path) {
                "is only partially downloaded"
            } else {
                continue;
            };
            missing.entry(&input_path.id).or_default().push(format!("{} {problem}", input_path.path.display()));
        }
        let files: usize = missing.values().map(Vec::len).sum();
        if files == 0 {
            return Ok(());
        }
        let mut lines = vec![];
        for (id, problems) in &missing {
            // don't fill the screen with every file of a source made of many of them
            lines.extend(problems.iter().take(3).map(|problem| format!("{id}: {problem}")));
            if problems.len() > 3 {
                lines.push(format!("{id}: and {} more files", problems.len() - 3));
            }
        }
        let hint = |them: &str| {
            let flag = if self.offline { "--offline" } else { "--download=false" };
            if self.download_mode.enabled() {
                String::new()
            } else {
                format!("\nRun without {flag} to download {them}.")
            }
        };
        if files == 1 {
            bail!("{}{}", lines[0], hint("it"));
        }
        bail!("{files} source files are missing:\n  {}{}", lines.join("\n  "), hint("them"));
    }
}

/// Java's `StringUtils.getCommonPrefix(paths)` with the trailing partial path segment removed.
fn common_parent_prefix(paths: &[PathBuf]) -> String {
    let strings: Vec<String> = paths.iter().map(|p| p.to_string_lossy().to_string()).collect();
    let Some(first) = strings.first() else { return String::new() };
    let mut len = first.len();
    for s in &strings[1..] {
        len = first.bytes().zip(s.bytes()).take(len).take_while(|(a, b)| a == b).count();
    }
    let mut prefix = first[..len].to_string();
    let sep = std::path::MAIN_SEPARATOR;
    if let Some(idx) = prefix.rfind(sep) {
        prefix.truncate(idx);
    }
    prefix
}

/// Returns the shapefiles to read from `input`: the matches of `glob_pattern` in a directory or `.zip` file (a
/// matching `.zip` file inside a directory is searched for `*.shp` files), or `input` itself.
fn find_shapefiles(input: &Path, glob_pattern: &str) -> anyhow::Result<Vec<PathBuf>> {
    if file_utils::has_extension(input, "zip") || input.is_dir() {
        file_utils::walk_path_with_pattern_and_zip(input, glob_pattern, |zip| {
            file_utils::walk_path_with_pattern(zip, "*.shp").unwrap_or_default()
        })
    } else {
        Ok(vec![input.to_path_buf()])
    }
}

/// Returns the shapefiles in `file` named like the files of `urls`, in the order of the URLs.
fn find_shapefiles_matching_urls(
    file: &Path,
    urls: &[String],
    glob_pattern: &str,
    arg_prefix: &str,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut needed: Vec<String> = vec![];
    for url in urls {
        let last = url.rsplit('/').next().unwrap_or(url);
        let file_name = last.strip_suffix(".zip").unwrap_or(last);
        let file_name = if file_name.ends_with(".shp") { file_name.to_string() } else { format!("{file_name}.shp") };
        if !needed.contains(&file_name) {
            needed.push(file_name);
        }
    }
    let mut found: HashMap<String, PathBuf> = HashMap::new();
    for shapefile in find_shapefiles(file, glob_pattern)? {
        let file_name = shapefile.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if needed.contains(&file_name) && found.insert(file_name.clone(), shapefile).is_some() {
            bail!("{} contains more than one {file_name}", file.display());
        }
    }
    let mut result = vec![];
    let mut missing = vec![];
    for file_name in needed {
        match found.remove(&file_name) {
            Some(shapefile) => result.push(shapefile),
            None => missing.push(file_name),
        }
    }
    if !missing.is_empty() {
        bail!(
            "{} is missing {} of the {} shapefiles needed ({}), set {arg_prefix}-path to a directory to download \
             them into, or a .zip file containing them",
            file.display(),
            missing.len(),
            urls.len(),
            missing.join(", ")
        );
    }
    Ok(result)
}

/// `path.resolveSibling(path.getFileName() + "-unzipped")`.
fn unzipped_sibling(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push("-unzipped");
    path.with_file_name(name)
}

fn log_unused(name: &str) {
    log_util::set_stage(name);
    tracing::debug!("Skipping since profile does not use it");
    log_util::clear_stage();
}

/// Returns a source that reads the files listed by `paths` with readers from `factory` once source `name` has been
/// downloaded.
fn file_source<R: SimpleReader + 'static>(
    name: &str,
    paths: impl Fn() -> anyhow::Result<Vec<PathBuf>> + Send + Sync + 'static,
    factory: impl Fn(&Path) -> anyhow::Result<R> + Send + Sync + 'static,
    ctx: &OpenContext,
) -> Arc<dyn SourceReader> {
    let downloaded = ctx.downloads.when_downloaded(name);
    Arc::new(FileSource::new(name, paths, factory, downloaded, ctx.config.bounds.lat_lon()))
}

fn shapefile_source(
    name: &str,
    paths: impl Fn() -> anyhow::Result<Vec<PathBuf>> + Send + Sync + 'static,
    options: ShapefileOptions,
    ctx: &OpenContext,
) -> Arc<dyn SourceReader> {
    let (reader_name, bounds) = (name.to_string(), ctx.config.bounds.clone());
    let factory = move |path: &Path| ShapefileReader::with_options(&reader_name, path, &bounds, &options);
    file_source(name, paths, factory, ctx)
}

/// Reports the current size of a file for progress logging.
struct FileSize(PathBuf);

impl DiskBacked for FileSize {
    fn disk_usage_bytes(&self) -> u64 {
        file_utils::size_or_zero(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_languages() {
        let mut planetiler = Planetiler::create(Arguments::of_pairs([("languages", "default,en")])).unwrap();
        planetiler.set_default_languages(&["jbo", "tlh"]);
        let translations = planetiler.translations();
        assert!(translations.care_about_language("jbo"));
        assert!(translations.care_about_language("tlh"));
        assert!(translations.care_about_language("en"));
        assert!(!translations.care_about_language("fr"));
    }

    #[test]
    fn test_duplicate_stage() {
        let mut planetiler = Planetiler::create(Arguments::of()).unwrap();
        planetiler.add_stage("a", "first", |_| Ok(())).unwrap();
        assert!(planetiler.add_stage("a", "second", |_| Ok(())).is_err());
    }

    #[test]
    fn test_requires_profile_output_and_sources() {
        let mut planetiler = Planetiler::create(Arguments::of()).unwrap();
        assert!(planetiler.run().unwrap_err().to_string().contains("No profile"));
        planetiler.set_profile(crate::profile::NullProfile);
        assert!(planetiler.run().unwrap_err().to_string().contains("No output"));
        planetiler.set_output("/tmp/does-not-matter.mbtiles").unwrap();
        assert!(planetiler.run().unwrap_err().to_string().contains("No sources"));
    }
}
