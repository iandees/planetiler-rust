//! Ports of the `PlanetilerTests` cases that drive the [`Planetiler`] orchestrator end-to-end
//! (`testPlanetilerRunner*`, `testPlanetilerMemoryCheck*`, `testReuseFeatureDb`).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use planetiler_core::archive::readable_tile_archive::ReadableTileArchive;

use planetiler_core::archive::tile_compression::TileCompression;
use planetiler_core::archive::tile_format::TileFormat;
use planetiler_core::config::arguments::Arguments;
use planetiler_core::config::bounds::BoundsProvider;
use planetiler_core::config::planetiler_config::PlanetilerConfig;
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::files::readable_files_archive::ReadableFilesArchive;
use planetiler_core::geo::envelope::Envelope;
use planetiler_core::geo::tile_coord::TileCoord;
use planetiler_core::mbtiles::mbtiles::Mbtiles;
use planetiler_core::planetiler::Planetiler;
use planetiler_core::pmtiles::readable_pmtiles::ReadablePmtiles;
use planetiler_core::profile::Profile;
use planetiler_core::reader::osm::osm_input_file::OsmInputFile;
use planetiler_core::reader::remote::cached_range_file::CachedRangeFile;
use planetiler_core::reader::source_feature::SourceFeature;
use planetiler_core::testing::in_memory_stream_archive::InMemoryStreamArchive;
use planetiler_core::testing::stub_downloader::StubDownloader;
use planetiler_core::testing::{
    ComparableFeature, assert_passes_archive_check, get_tile_map_with_compression, get_tile_map_with_format,
};
use planetiler_core::util::gzip::gunzip;
use planetiler_core::util::overture_stac::OvertureStac;
use planetiler_core::value::Value;

fn resource(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/resources").join(name)
}

/// The profile used by `testPlanetilerRunner`.
struct BuildingsAndPlaces;

impl Profile for BuildingsAndPlaces {
    fn process_feature(&self, source: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if source.can_be_polygon() && source.has_tag_str("building", "yes") {
            features.polygon("building").set_zoom_range(0, 14).set_min_pixel_size(1.0);
        } else if source.is_point() && source.has_tag("place") {
            features.point("place").set_zoom_range(0, 14).inherit_attr_from_source("name");
        }
    }
}

fn split_args(args: &str) -> Vec<String> {
    args.split_whitespace().map(str::to_string).collect()
}

type TileMap = BTreeMap<TileCoord, Vec<ComparableFeature>>;

fn read_tiles(
    format: &str,
    output: &Path,
    compression: TileCompression,
    tile_format: TileFormat,
) -> (TileMap, Option<indexmap::IndexMap<String, String>>) {
    let archive: Box<dyn ReadableTileArchive> = match format {
        "mbtiles" => Box::new(Mbtiles::new_read_only_database(output).unwrap()),
        "pmtiles" => Box::new(ReadablePmtiles::new_read_from_file(output).unwrap()),
        "files" => Box::new(ReadableFilesArchive::new_reader(output, &Arguments::of()).unwrap()),
        "csv" => Box::new(InMemoryStreamArchive::from_csv(output, ",").unwrap()),
        "tsv" => Box::new(InMemoryStreamArchive::from_csv(output, "\t").unwrap()),
        "json" => Box::new(InMemoryStreamArchive::from_json(output).unwrap()),
        "proto" | "pbf" => Box::new(InMemoryStreamArchive::from_protobuf(output).unwrap()),
        other => panic!("unsupported {other}"),
    };
    let metadata_is_required = matches!(format, "mbtiles" | "pmtiles");
    if metadata_is_required {
        assert_passes_archive_check(archive.as_ref());
    }
    let tiles = get_tile_map_with_format(archive.as_ref(), compression, tile_format).unwrap();
    let metadata = archive.metadata().unwrap().map(|m| m.to_map());
    (tiles, metadata)
}

/// `testPlanetilerRunner`.
fn run_osm(args: &str) {
    let temp = tempfile::tempdir().unwrap();
    let temp_dir = temp.path();
    let mut all_args = vec![format!("--tmpdir={}", temp_dir.join("data").display())];
    all_args.extend(split_args(args));
    // the test's own options are read from the same arguments, so that they don't count as unknown
    let arguments = Arguments::from_args(&all_args);
    let original_osm = resource(&arguments.get_string("osm-test-path", "osm-test-path", "monaco-latest.osm.pbf"));
    let temp_osm = temp_dir.join("monaco-temp.osm.pbf");
    std::fs::copy(original_osm, &temp_osm).unwrap();
    let compression =
        if args.contains("tile-compression=none") { TileCompression::None } else { TileCompression::Gzip };
    let tile_format = if args.contains("tile-format=mlt") { TileFormat::Mlt } else { TileFormat::Mvt };
    let format = arguments.get_string("output-format", "", "mbtiles");
    let (output_path, output_uri) = if format == "files" {
        let p = temp_dir.join("output");
        let uri = format!("{}?format=files", p.display());
        (p, uri)
    } else {
        let p = temp_dir.join(format!("output.{format}"));
        (p.clone(), p.display().to_string())
    };

    let mut planetiler = Planetiler::create(arguments).unwrap();
    planetiler
        .set_profile(BuildingsAndPlaces)
        .add_osm_source("osm", &temp_osm)
        .unwrap()
        .add_natural_earth_source("ne", resource("natural_earth_vector.sqlite.zip"), None)
        .unwrap()
        .add_shapefile_source("shapefile", resource("shapefile.zip"))
        .unwrap()
        .add_geopackage_source(None, "geopackage", resource("geopackage.gpkg.zip"), None)
        .unwrap()
        .add_geojson_source("geojson", resource("featurecollection.geojson"), None)
        .unwrap()
        .set_output(&output_uri)
        .unwrap();
    planetiler.run().unwrap();

    if args.contains("free-osm-after-read") {
        assert!(!temp_osm.exists());
    }

    let (tiles, metadata) = read_tiles(&format, &output_path, compression, tile_format);
    let mut features = 0;
    let mut features_with_ids = 0;
    let mut monaco_points = 0;
    for tile in tiles.values() {
        for feature in tile {
            planetiler_core::geo::test_utils::validate_geometry(feature.geometry.geom());
            features += 1;
            if feature.attrs.get("name") == Some(&Value::str("Monaco")) {
                monaco_points += 1;
            }
            if feature.id.is_some_and(|id| id != 0) {
                features_with_ids += 1;
            }
        }
    }
    assert_eq!(30, monaco_points, "monaco points");
    let expected_features = if args.contains("max-point-buffer=1") { 2311 } else { 2313 };
    assert_eq!(22, tiles.len(), "num tiles");
    assert_eq!(expected_features, features, "num features");
    let expected_ids = if args.contains("exclude-ids") { 0 } else { expected_features };
    assert_eq!(expected_ids, features_with_ids);

    // like Java: mbtiles and pmtiles must have metadata, other formats are checked when they have it
    if matches!(format.as_str(), "mbtiles" | "pmtiles") {
        assert!(metadata.is_some(), "{format} metadata");
    }
    if let Some(metadata) = metadata {
        let expected_format = match tile_format {
            TileFormat::Mlt => "application/vnd.maplibre-tile",
            TileFormat::Mvt | TileFormat::Unknown => "pbf",
        };
        assert_eq!(Some(expected_format), metadata.get("format").map(String::as_str));
        assert_eq!(
            Some(planetiler_core::util::build_info::BuildInfo::get().version.as_deref().unwrap()),
            metadata.get("planetiler:version").map(String::as_str),
            "{metadata:?}"
        );
        assert_eq!(
            Some("2021-04-21T20:21:46Z"),
            metadata.get("planetiler:osm:osmosisreplicationtime").map(String::as_str)
        );
        assert_eq!(Some("2947"), metadata.get("planetiler:osm:osmosisreplicationseq").map(String::as_str));
        assert_eq!(
            Some("http://download.geofabrik.de/europe/monaco-updates"),
            metadata.get("planetiler:osm:osmosisreplicationurl").map(String::as_str)
        );
    }

    let mut layerstats = output_path.as_os_str().to_owned();
    layerstats.push(".layerstats.tsv.gz");
    let layerstats = PathBuf::from(layerstats);
    if args.contains("--output-layerstats") {
        let data = gunzip(&std::fs::read(&layerstats).unwrap()).unwrap();
        let text = String::from_utf8(data).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            "z\tx\ty\thilbert\tarchived_tile_bytes\tlayer\tlayer_bytes\tlayer_features\tlayer_geometries\tlayer_attr_bytes\tlayer_attr_keys\tlayer_attr_values",
            lines[0]
        );
        assert_eq!(33, lines.len());
        for line in &lines[1..] {
            let cols: Vec<&str> = line.split('\t').collect();
            let (z, x, y): (u32, u32, u32) =
                (cols[0].parse().unwrap(), cols[1].parse().unwrap(), cols[2].parse().unwrap());
            let hilbert: i64 = cols[3].parse().unwrap();
            assert_eq!(hilbert, TileCoord::of_xyz(x, y, z).hilbert_encoded() as i64);
            assert!(z <= 14);
        }

        // ensure tilestats standalone executable produces same output
        let standalone = temp_dir.join("layerstats2.tsv.gz");
        planetiler_core::util::tile_size_stats::main(&[
            format!("--input={}", output_path.display()),
            format!("--output={}", standalone.display()),
        ])
        .unwrap();
        let standalone = String::from_utf8(gunzip(&std::fs::read(&standalone).unwrap()).unwrap()).unwrap();
        assert_eq!(text, standalone);
    } else {
        assert!(!layerstats.exists());
    }
}

#[test]
fn test_planetiler_runner_default() {
    run_osm("");
}

#[test]
fn test_planetiler_runner_threads() {
    run_osm("--write-threads=2 --process-threads=2 --feature-read-threads=2 --threads=4");
}

#[test]
fn test_planetiler_runner_free_osm_after_read() {
    run_osm("--free-osm-after-read");
}

#[test]
fn test_planetiler_runner_compress_temp() {
    run_osm("--compress-temp");
}

#[test]
fn test_planetiler_runner_parse_node_bounds() {
    run_osm("--osm-parse-node-bounds");
}

#[test]
fn test_planetiler_runner_mlt() {
    run_osm("--tile-format=mlt");
}

#[test]
fn test_planetiler_runner_mlt_all_options() {
    run_osm(
        "--tile-format=mlt --mlt-fastpfor --mlt-fsst --mlt-reorder-features --mlt-shared-dict --exclude-ids \
         --mlt-tessellate-polygons --mlt-polygon-outline",
    );
}

#[test]
fn test_planetiler_runner_pmtiles_mlt() {
    run_osm("--output-format=pmtiles --tile-format=mlt");
}

#[test]
fn test_planetiler_runner_files_mlt() {
    run_osm("--output-format=files --tile-format=mlt");
}

#[test]
fn test_planetiler_runner_exclude_ids() {
    run_osm("--exclude-ids");
}

#[test]
fn test_planetiler_runner_pmtiles() {
    run_osm("--output-format=pmtiles");
}

#[test]
fn test_planetiler_runner_csv() {
    run_osm("--output-format=csv");
}

#[test]
fn test_planetiler_runner_tsv() {
    run_osm("--output-format=tsv");
}

#[test]
fn test_planetiler_runner_proto() {
    run_osm("--output-format=proto");
}

#[test]
fn test_planetiler_runner_pbf() {
    run_osm("--output-format=pbf");
}

#[test]
fn test_planetiler_runner_pbf_mlt() {
    run_osm("--output-format=pbf --tile-format=mlt");
}

#[test]
fn test_planetiler_runner_json() {
    run_osm("--output-format=json");
}

#[test]
fn test_planetiler_runner_files() {
    run_osm("--output-format=files");
}

#[test]
fn test_planetiler_runner_no_compression() {
    run_osm("--tile-compression=none");
}

#[test]
fn test_planetiler_runner_gzip() {
    run_osm("--tile-compression=gzip");
}

#[test]
fn test_planetiler_runner_layerstats() {
    run_osm("--output-layerstats");
}

#[test]
fn test_planetiler_runner_max_point_buffer() {
    run_osm("--max-point-buffer=1");
}

#[test]
fn test_planetiler_runner_lz4() {
    run_osm("--osm-test-path=monaco-latest.lz4.osm.pbf");
}

#[test]
fn test_planetiler_runner_parallel_tmp_io() {
    run_osm("--parallel-tmp-io");
}

/// A profile that estimates huge resource requirements.
struct HugeEstimates {
    disk: bool,
    output: bool,
    ram: bool,
}

impl Profile for HugeEstimates {
    fn process_feature(&self, _source: &dyn SourceFeature, _features: &mut FeatureCollector<'_>) {}

    fn estimate_intermediate_disk_bytes(&self, _osm_file_size: u64) -> u64 {
        if self.disk { i64::MAX as u64 / 10 } else { 0 }
    }

    fn estimate_output_bytes(&self, _osm_file_size: u64) -> u64 {
        if self.output { i64::MAX as u64 / 10 } else { 0 }
    }

    fn estimate_ram_required(&self, _osm_file_size: u64) -> u64 {
        if self.ram { i64::MAX as u64 / 10 } else { 0 }
    }
}

/// `runWithProfile`.
fn run_with_profile(temp_dir: &Path, profile: HugeEstimates, force: bool) -> anyhow::Result<()> {
    let mut planetiler = Planetiler::create(Arguments::of_pairs([
        ("tmpdir", temp_dir.display().to_string()),
        ("force", force.to_string()),
    ]))?;
    planetiler
        .set_profile(profile)
        .add_osm_source("osm", resource("monaco-latest.osm.pbf"))?
        .add_natural_earth_source("ne", resource("natural_earth_vector.sqlite.zip"), None)?
        .add_shapefile_source("shapefile", resource("shapefile.zip"))?
        .add_geopackage_source(None, "geopackage", resource("geopackage.gpkg.zip"), None)?
        .set_output(temp_dir.join("output.mbtiles"))?;
    planetiler.run()
}

#[test]
fn test_planetiler_memory_check() {
    let temp = tempfile::tempdir().unwrap();
    assert!(run_with_profile(temp.path(), HugeEstimates { disk: true, output: false, ram: false }, false).is_err());
    assert!(run_with_profile(temp.path(), HugeEstimates { disk: false, output: true, ram: false }, false).is_err());
    assert!(run_with_profile(temp.path(), HugeEstimates { disk: false, output: false, ram: true }, false).is_err());
}

#[test]
fn test_planetiler_memory_check_force() {
    let temp = tempfile::tempdir().unwrap();
    run_with_profile(temp.path(), HugeEstimates { disk: true, output: false, ram: false }, true).unwrap();
    run_with_profile(temp.path(), HugeEstimates { disk: false, output: true, ram: false }, true).unwrap();
    run_with_profile(temp.path(), HugeEstimates { disk: false, output: false, ram: true }, true).unwrap();
}

#[test]
fn test_output_exists_without_force_fails() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("output.mbtiles");
    std::fs::write(&output, b"").unwrap();
    let mut planetiler =
        Planetiler::create(Arguments::of_pairs([("tmpdir", temp.path().join("data").display().to_string())])).unwrap();
    planetiler.set_profile(BuildingsAndPlaces).add_osm_source("osm", resource("monaco-latest.osm.pbf")).unwrap();
    planetiler.set_output(&output).unwrap();
    let err = planetiler.run().unwrap_err().to_string();
    assert!(err.contains("already exists"), "{err}");
}

/// A profile built from a closure.
struct FnProfile<F: Fn(&dyn SourceFeature, &mut FeatureCollector<'_>) + Send + Sync>(F);

impl<F: Fn(&dyn SourceFeature, &mut FeatureCollector<'_>) + Send + Sync> Profile for FnProfile<F> {
    fn process_feature(&self, source: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        (self.0)(source, features)
    }
}

fn mbtiles_tiles(path: &Path) -> BTreeMap<TileCoord, Vec<ComparableFeature>> {
    let db = Mbtiles::new_read_only_database(path).unwrap();
    assert_passes_archive_check(&db);
    get_tile_map_with_compression(&db, TileCompression::Gzip).unwrap()
}

fn tmpdir_arg(dir: &Path) -> String {
    format!("--tmpdir={}", dir.join("data").display())
}

fn str_attr(feature: &ComparableFeature, key: &str) -> String {
    feature.attrs.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_string()
}

#[test]
fn test_planetiler_runner_shapefile() {
    let temp = tempfile::tempdir().unwrap();
    let mbtiles = temp.path().join("output.mbtiles");
    let resource_dir = resource("");
    let mut planetiler = Planetiler::create(Arguments::from_args(&[tmpdir_arg(temp.path())])).unwrap();
    planetiler
        .set_profile(FnProfile(|source, features| {
            features
                .point("stations")
                .set_zoom_range(0, 14)
                .set_attr("source", source.source().map(|s| s.to_string()).unwrap_or_default())
                .set_attr("layer", source.source_layer().map(|s| s.to_string()).unwrap_or_default());
        }))
        // Match *.shp within [shapefile.zip, shapefile-copy.zip]
        .add_shapefile_glob_source(None, "shapefile-glob", &resource_dir, "shape*.zip", None)
        .unwrap()
        // Match *.shp within shapefile.zip
        .add_shapefile_glob_source(None, "shapefile-glob-zip", resource_dir.join("shapefile.zip"), "*.shp", None)
        .unwrap()
        .add_shapefile_source("shapefile", resource_dir.join("shapefile.zip"))
        .unwrap()
        .set_output(&mbtiles)
        .unwrap();
    planetiler.run().unwrap();

    let (mut file_count, mut glob_count, mut glob_zip_count) = (0, 0, 0);
    for tile in mbtiles_tiles(&mbtiles).values() {
        for feature in tile {
            assert_eq!("stations", str_attr(feature, "layer"));
            match str_attr(feature, "source").as_str() {
                "shapefile" => file_count += 1,
                "shapefile-glob" => glob_count += 1,
                "shapefile-glob-zip" => glob_zip_count += 1,
                _ => {}
            }
        }
    }
    assert!(file_count > 0);
    assert_eq!(file_count, glob_zip_count);
    assert_eq!(2 * file_count, glob_count);
}

fn run_geopackage(args: &str) {
    let temp = tempfile::tempdir().unwrap();
    let mbtiles = temp.path().join("output.mbtiles");
    let mut all_args = split_args(args);
    all_args.push(tmpdir_arg(temp.path()));
    let arguments = Arguments::from_args(&all_args);
    let input_file = arguments.get_string("input-file", "", "geopackage.gpkg.zip");
    let mut planetiler = Planetiler::create(arguments).unwrap();
    planetiler
        .set_profile(FnProfile(|source, features| {
            let name = source.get_string("name");
            features.point("stations").set_zoom_range(0, 14).set_attr("name", name);
        }))
        .add_geopackage_source(None, "geopackage", resource(&input_file), None)
        .unwrap()
        .set_output(&mbtiles)
        .unwrap();
    planetiler.run().unwrap();

    let mut names = std::collections::HashSet::new();
    let mut count = 0;
    for tile in mbtiles_tiles(&mbtiles).values() {
        for feature in tile {
            count += 1;
            names.insert(str_attr(feature, "name"));
        }
    }
    assert!(count > 0);
    assert_eq!(86, names.len());
    assert!(names.contains("Van Dörn Street"));
}

#[test]
fn test_planetiler_runner_geopackage() {
    run_geopackage("");
}

#[test]
fn test_planetiler_runner_geopackage_threads() {
    run_geopackage("--write-threads=2 --process-threads=2 --feature-read-threads=2 --threads=4");
}

#[test]
fn test_planetiler_runner_geopackage_unzipped() {
    run_geopackage("--input-file=geopackage.gpkg");
}

fn buildings_profile() -> impl Profile {
    FnProfile(|source, features| {
        let id = source.get_string("id");
        features.polygon("buildings").set_zoom_range(0, 14).set_min_pixel_size(0.0).set_attr("id", id);
    })
}

fn check_boston(mbtiles: &Path) {
    let tiles = mbtiles_tiles(mbtiles);
    for z in (11..=14).rev() {
        let coord = TileCoord::around_lng_lat(-71.07448, 42.35626, z);
        assert!(tiles.contains_key(&coord), "contain {coord:?}");
    }
    let mut ids = std::collections::HashSet::new();
    let mut count = 0;
    for tile in tiles.values() {
        for feature in tile {
            count += 1;
            ids.insert(str_attr(feature, "id"));
        }
    }
    assert!(count > 0);
    assert_eq!(3, ids.len());
}

fn run_parquet(args: &str) {
    let temp = tempfile::tempdir().unwrap();
    let mbtiles = temp.path().join("output.mbtiles");
    let mut all_args = split_args(args);
    all_args.push(tmpdir_arg(temp.path()));
    let mut planetiler = Planetiler::create(Arguments::from_args(&all_args)).unwrap();
    planetiler
        .set_profile(buildings_profile())
        .add_parquet_source("parquet", vec![resource("parquet").join("boston.parquet")], false, None, None)
        .unwrap()
        .set_output(&mbtiles)
        .unwrap();
    planetiler.run().unwrap();
    check_boston(&mbtiles);
}

#[test]
fn test_planetiler_runner_parquet() {
    run_parquet("");
}

#[test]
fn test_planetiler_runner_parquet_threads() {
    run_parquet("--write-threads=2 --process-threads=2 --feature-read-threads=2 --threads=4");
}

#[test]
fn test_planetiler_runner_overture_source() {
    let temp = tempfile::tempdir().unwrap();
    let mbtiles = temp.path().join("output.mbtiles");
    let overture_dir = temp.path().join("overture-buildings");
    let dest = overture_dir.join("theme=buildings").join("type=building").join("part-00000.parquet");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::copy(resource("parquet").join("boston.parquet"), &dest).unwrap();
    let mut planetiler = Planetiler::create(Arguments::from_args(&[
        tmpdir_arg(temp.path()),
        format!("overture-buildings_path={}", overture_dir.display()),
    ]))
    .unwrap();
    planetiler
        .set_profile(buildings_profile())
        .add_overture_source("overture-buildings", "buildings", "building", &overture_dir)
        .unwrap()
        .set_output(&mbtiles)
        .unwrap();
    planetiler.run().unwrap();
    assert!(mbtiles_tiles(&mbtiles).values().map(Vec::len).sum::<usize>() > 0);
}

fn source_points_profile() -> impl Profile {
    FnProfile(|source, features| {
        features
            .point("points")
            .set_zoom_range(0, 14)
            .set_attr("source", source.source().map(|s| s.to_string()).unwrap_or_default());
    })
}

#[test]
fn test_reuse_feature_db() {
    let temp = tempfile::tempdir().unwrap();
    let mbtiles = temp.path().join("output.mbtiles");
    let mbtiles2 = temp.path().join("output2.mbtiles");
    let tmp_data = temp.path().join("data");
    let tmpdir = format!("--tmpdir={}", tmp_data.display());

    // first run: build feature DB and tiles
    let mut planetiler =
        Planetiler::create(Arguments::from_args(&[tmpdir.clone(), "--reuse_featuredb=true".into()])).unwrap();
    planetiler
        .set_profile(source_points_profile())
        .add_geojson_source("geojson", resource("featurecollection.geojson"), None)
        .unwrap()
        .set_output(&mbtiles)
        .unwrap();
    planetiler.run().unwrap();

    // second run: reuse feature DB, write to a different output
    let missing_source = tmp_data.join("missing.geojson");
    let mut planetiler =
        Planetiler::create(Arguments::from_args(&[tmpdir, "--reuse_featuredb=true".into(), "--force=true".into()]))
            .unwrap();
    planetiler
        .set_profile(source_points_profile())
        .add_geojson_source("geojson", &missing_source, None)
        .unwrap()
        .set_output(&mbtiles2)
        .unwrap();
    planetiler.run().unwrap();

    let tiles1 = mbtiles_tiles(&mbtiles);
    assert!(!tiles1.is_empty());
    assert_eq!(tiles1, mbtiles_tiles(&mbtiles2));
    assert_eq!(std::fs::read(&mbtiles).unwrap(), std::fs::read(&mbtiles2).unwrap());
}

/// Reusing the feature DB takes the map bounds and OSM header metadata of the run that wrote it, without reading the
/// `.osm.pbf` again.
#[test]
fn test_reuse_feature_db_with_osm_source() {
    let temp = tempfile::tempdir().unwrap();
    let tmp_data = temp.path().join("data");
    let tmpdir = format!("--tmpdir={}", tmp_data.display());
    let run = |osm: PathBuf, output: &Path| {
        let mut planetiler = Planetiler::create(Arguments::from_args(&[
            tmpdir.clone(),
            "--reuse_featuredb=true".into(),
            "--force=true".into(),
        ]))
        .unwrap();
        planetiler
            .set_profile(FnProfile(|source, features| {
                if source.is_point() && source.has_tag("name") {
                    features.point("points").set_zoom_range(0, 14).set_attr("name", source.get_tag("name").unwrap());
                }
            }))
            .add_osm_source("osm", osm)
            .unwrap()
            .set_output(output)
            .unwrap();
        planetiler.run().unwrap();
    };
    let first = temp.path().join("output.mbtiles");
    let second = temp.path().join("output2.mbtiles");
    run(resource("monaco-latest.osm.pbf"), &first);
    run(tmp_data.join("missing.osm.pbf"), &second);

    assert!(!mbtiles_tiles(&first).is_empty());
    let db = Mbtiles::new_read_only_database(&second).unwrap();
    let metadata = db.metadata_table().get_all();
    assert!(metadata.contains_key("planetiler:osm:osmosisreplicationseq"), "{metadata:?}");
    assert!(metadata.contains_key("bounds"), "{metadata:?}");
    assert_eq!(std::fs::read(&first).unwrap(), std::fs::read(&second).unwrap());
}

fn recording_overture_stac(lookups: Arc<Mutex<Vec<Envelope>>>) -> OvertureStac {
    OvertureStac::with_lookup(Arc::new(move |_catalog, _theme, _type, bounds| {
        lookups.lock().push(bounds.lat_lon());
        Ok(vec![])
    }))
}

fn stub_downloader() -> StubDownloader {
    StubDownloader::new(PlanetilerConfig::defaults())
}

fn buildings_with_id_profile() -> impl Profile {
    FnProfile(|source, features| {
        features
            .polygon("buildings")
            .set_zoom_range(0, 14)
            .set_min_pixel_size(0.0)
            .set_attr("id", source.get_string("id").unwrap_or_default());
    })
}

#[test]
fn test_planetiler_runner_remote_parquet() {
    for mode in ["streaming", "cached"] {
        let temp = tempfile::tempdir().unwrap();
        let boston = resource("parquet/boston.parquet");
        let url = "http://host/boston.parquet";
        let downloader = stub_downloader();
        downloader.put(url, &std::fs::read(&boston).unwrap());
        // feature ids come from the file's path, so the local run reads the same path the remote one would cache to
        let path = temp.path().join("sources").join("boston.parquet");
        let remote_output = temp.path().join("remote.mbtiles");
        let local_output = temp.path().join("local.mbtiles");
        let tmpdir = format!("--tmpdir={}", temp.path().join("data").display());

        let mut planetiler =
            Planetiler::create(Arguments::from_args(&[tmpdir.clone(), format!("--download={mode}")])).unwrap();
        planetiler
            .set_downloader(downloader.downloader())
            .set_profile(buildings_with_id_profile())
            .add_parquet_source_from_url("parquet", &path, url)
            .unwrap()
            .set_output(&remote_output)
            .unwrap();
        planetiler.run().unwrap();
        assert!(!downloader.requests().is_empty());
        assert_eq!(mode == "cached", path.exists(), "cached keeps a local copy, streaming doesn't");

        if !path.exists() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::copy(&boston, &path).unwrap();
        }
        let mut planetiler = Planetiler::create(Arguments::from_args(&[tmpdir])).unwrap();
        planetiler
            .set_profile(buildings_with_id_profile())
            .add_parquet_source("parquet", vec![path.clone()], false, None, None)
            .unwrap()
            .set_output(&local_output)
            .unwrap();
        planetiler.run().unwrap();

        let tiles = mbtiles_tiles(&local_output);
        assert!(!tiles.is_empty());
        assert_eq!(tiles, mbtiles_tiles(&remote_output), "{mode}");
    }
}

#[test]
fn test_overture_files_listed_for_bounds_from_osm_file() {
    for (mode, download_osm, ranges) in [
        ("full", false, true),
        ("cached", false, true),
        ("streaming", false, true),
        ("full", true, true),
        ("cached", true, true),
        ("streaming", true, true),
        // the bounds come from the header of the downloaded file when the server can't send just the start of it
        ("full", true, false),
        ("streaming", true, false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let local_osm = resource("monaco-latest.osm.pbf");
        let osm_path =
            if download_osm { temp.path().join("sources").join("monaco.osm.pbf") } else { local_osm.clone() };
        let osm_url = "http://host/monaco.osm.pbf";
        let lookups = Arc::new(Mutex::new(vec![]));
        let downloader = stub_downloader();
        downloader.put(osm_url, &std::fs::read(&local_osm).unwrap());
        if !ranges {
            downloader.ignore_ranges();
        }

        let mut planetiler = Planetiler::create(Arguments::from_args(&[
            format!("--tmpdir={}", temp.path().join("data").display()),
            format!("--download={mode}"),
        ]))
        .unwrap();
        planetiler
            .set_downloader(downloader.downloader())
            .set_overture_stac(recording_overture_stac(lookups.clone()))
            .set_profile(planetiler_core::profile::NullProfile)
            .add_osm_source_with_url("osm", &osm_path, Some(osm_url))
            .unwrap()
            .add_overture_source("overture-buildings", "buildings", "building", temp.path().join("overture"))
            .unwrap()
            .set_output(temp.path().join("output.mbtiles"))
            .unwrap();
        planetiler.run().unwrap();

        let lookups = lookups.lock();
        assert_eq!(1, lookups.len(), "{mode} {download_osm}");
        let osm_bounds = OsmInputFile::new(&local_osm, false).get_lat_lon_bounds().unwrap();
        assert_eq!(osm_bounds, lookups[0], "{mode} {download_osm}");
    }
}

/// Copies `source` to `dest` with the files a partial `CachedRangeFile` leaves next to it.
fn mark_as_partial_download(source: &Path, dest: &Path) {
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::copy(source, dest).unwrap();
    let length = std::fs::metadata(dest).unwrap().len();
    std::fs::write(CachedRangeFile::meta_path(dest), format!("{{\"length\":{length}}}")).unwrap();
    std::fs::write(CachedRangeFile::ranges_path(dest), format!("0 {length}\n")).unwrap();
}

#[test]
fn test_partially_downloaded_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let parquet = temp.path().join("sources").join("boston.parquet");
    mark_as_partial_download(&resource("parquet/boston.parquet"), &parquet);
    let osm = temp.path().join("sources").join("monaco.osm.pbf");
    mark_as_partial_download(&resource("monaco-latest.osm.pbf"), &osm);
    let tmpdir = format!("--tmpdir={}", temp.path().join("data").display());

    // parquet sources read the ranges a cached run fetched, without asking to download
    let mut planetiler = Planetiler::create(Arguments::from_args(std::slice::from_ref(&tmpdir))).unwrap();
    planetiler
        .set_profile(FnProfile(|_source, features| {
            features.polygon("buildings");
        }))
        .add_parquet_source_from_url("parquet", &parquet, "http://host/boston.parquet")
        .unwrap()
        .set_output(temp.path().join("parquet.mbtiles"))
        .unwrap();
    planetiler.run().unwrap();

    // other sources can only be read complete
    let mut planetiler = Planetiler::create(Arguments::from_args(&[tmpdir, "--download=false".to_string()])).unwrap();
    planetiler
        .set_profile(planetiler_core::profile::NullProfile)
        .add_osm_source_with_url("osm", &osm, Some("http://host/monaco.osm.pbf"))
        .unwrap()
        .set_output(temp.path().join("osm.mbtiles"))
        .unwrap();
    let error = planetiler.run().unwrap_err();
    let message = error.to_string();
    assert!(message.contains("only partially downloaded"), "{error:#}");
    assert!(message.contains("Run without --download=false"), "{error:#}");
}

#[test]
fn test_reuse_feature_db_with_osm_and_overture_sources() {
    for mode in ["full", "streaming"] {
        let temp = tempfile::tempdir().unwrap();
        let tmp_data = temp.path().join("data");
        let lookups = Arc::new(Mutex::new(vec![]));
        let osm_path = resource("monaco-latest.osm.pbf");
        let run = |osm: PathBuf, output: &str| {
            let path = temp.path().join(output);
            let mut planetiler = Planetiler::create(Arguments::from_args(&[
                format!("--tmpdir={}", tmp_data.display()),
                "--reuse_featuredb=true".into(),
                "--force=true".into(),
                format!("--download={mode}"),
            ]))
            .unwrap();
            planetiler
                .set_overture_stac(recording_overture_stac(lookups.clone()))
                .set_profile(FnProfile(|source, features| {
                    if source.is_point() && source.has_tag("name") {
                        features
                            .point("points")
                            .set_zoom_range(0, 14)
                            .set_attr("name", source.get_tag("name").unwrap());
                    }
                }))
                .add_osm_source("osm", osm)
                .unwrap()
                .add_overture_source("overture-buildings", "buildings", "building", temp.path().join("overture"))
                .unwrap()
                .set_output(&path)
                .unwrap();
            planetiler.run().unwrap();
            path
        };

        let first = run(osm_path.clone(), "output.mbtiles");
        // the reuse run gets the bounds and OSM header metadata of the first run without the .osm.pbf
        let second = run(tmp_data.join("missing.osm.pbf"), "output2.mbtiles");

        // only full downloads list files when reusing the feature DB, since the range mode stages don't run
        let lookups = lookups.lock();
        assert_eq!(if mode == "full" { 2 } else { 1 }, lookups.len(), "{mode}");
        let osm_bounds = OsmInputFile::new(&osm_path, false).get_lat_lon_bounds().unwrap();
        assert!(lookups.iter().all(|bounds| *bounds == osm_bounds), "{lookups:?}");
        assert!(!mbtiles_tiles(&first).is_empty());
        let db = Mbtiles::new_read_only_database(&first).unwrap();
        assert!(db.metadata_table().get_all().contains_key("planetiler:osm:osmosisreplicationseq"));
        assert_eq!(std::fs::read(&first).unwrap(), std::fs::read(&second).unwrap(), "{mode}");
    }
}

/// A source that is not parquet gets an error that says where to download the parquet file from.
#[test]
fn test_parquet_source_overridden_with_other_file() {
    for override_url in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let zip = resource("water-polygons-split-3857.zip");
        let override_arg = if override_url {
            "--water-url=http://host/water.zip".to_string()
        } else {
            format!("--water-path={}", zip.display())
        };
        let downloader = stub_downloader();
        downloader.put("http://host/water.zip", &std::fs::read(&zip).unwrap());
        let mut planetiler = Planetiler::create(Arguments::from_args(&[
            format!("--tmpdir={}", temp.path().join("data").display()),
            "--download".into(),
            override_arg,
        ]))
        .unwrap();
        planetiler
            .set_downloader(downloader.downloader())
            .set_profile(planetiler_core::profile::NullProfile)
            .add_parquet_source_from_url("water", temp.path().join("water.parquet"), "http://host/water.parquet")
            .unwrap()
            .set_output(temp.path().join("output.mbtiles"))
            .unwrap();
        let error = planetiler.run().unwrap_err();
        let expected = if override_url { "http://host/water.zip".to_string() } else { zip.display().to_string() };
        assert_eq!(
            format!("{expected} is not a valid parquet file, download it from http://host/water.parquet"),
            error.root_cause().to_string()
        );
    }
}

/// Runs a profile that collects the IDs of all features from a `shapes` multi-URL shapefile source.
fn run_shapefile_multi_url_source(
    temp: &Path,
    shapes: PathBuf,
    urls: &[&str],
    extra_args: &[String],
    downloader: Option<&StubDownloader>,
) -> anyhow::Result<std::collections::BTreeSet<i64>> {
    let ids = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let collected = ids.clone();
    let mut args = vec![tmpdir_arg(temp)];
    args.extend(extra_args.iter().cloned());
    let mut planetiler = Planetiler::create(Arguments::from_args(&args))?;
    if let Some(downloader) = downloader {
        planetiler.set_downloader(downloader.downloader());
    }
    planetiler
        .set_profile(FnProfile(move |source, _features| {
            collected.lock().unwrap().insert(source.id());
        }))
        .add_shapefile_multi_url_source(
            "shapes",
            shapes,
            urls,
            planetiler_core::reader::shapefile_options::ShapefileOptions::default()
                .with_lowercase_attribute_names(true),
        )?
        .set_output(temp.join("output.mbtiles"))?;
    planetiler.run()?;
    let ids = ids.lock().unwrap().clone();
    Ok(ids)
}

#[test]
fn test_shapefile_source_from_several_urls() {
    let temp = tempfile::tempdir().unwrap();
    let shapes = temp.path().join("shapes");
    let urls = ["http://host/a/one.zip", "http://host/b/two.zip"];
    let zip = std::fs::read(resource("shapefile.zip")).unwrap();
    let downloader = stub_downloader();
    for url in urls {
        downloader.put(url, &zip);
    }
    let ids = run_shapefile_multi_url_source(
        temp.path(),
        shapes.clone(),
        &urls,
        &["--download".to_string()],
        Some(&downloader),
    )
    .unwrap();
    assert!(shapes.join("one.zip").exists());
    assert!(shapes.join("two.zip").exists());
    // each zip holds the same 86 stations, and the second file's ids start after the first file's
    assert_eq!(2 * 86, ids.len());
}

#[test]
fn test_shapefile_source_from_several_urls_rejects_single_url_argument() {
    let temp = tempfile::tempdir().unwrap();
    let error = run_shapefile_multi_url_source(
        temp.path(),
        temp.path().join("shapes"),
        &["http://host/a/one.zip", "http://host/b/two.zip"],
        &["--shapes-url=http://host/all.sqlite.zip".to_string()],
        None,
    )
    .unwrap_err();
    assert_eq!(
        "--shapes-url is not supported since shapes reads 2 files, set --shapes-urls (comma separated) or \
         --shapes-path to a .zip file containing all the shapefiles instead",
        error.to_string()
    );
}

#[test]
fn test_shapefile_source_from_several_urls_reads_named_shapefiles_from_one_zip() {
    // natural_earth_shapefiles.zip is laid out like Natural Earth's package, with all 22 tables OpenMapTiles reads in
    // subdirectories, and only the 2 named like the URLs get read: 1 ocean polygon and 8 urban areas
    let temp = tempfile::tempdir().unwrap();
    let zip = resource("natural_earth_shapefiles.zip");
    let ids = run_shapefile_multi_url_source(
        temp.path(),
        temp.path().join("shapes"),
        &[
            "https://naciscdn.org/naturalearth/10m/physical/ne_10m_ocean.zip",
            "https://naciscdn.org/naturalearth/50m/cultural/ne_50m_urban_areas.zip",
        ],
        &[format!("--shapes-path={}", zip.display())],
        None,
    )
    .unwrap();
    assert_eq!(1 + 8, ids.len());
}

/// A copy of natural_earth_shapefiles.zip with more copies of the ocean shapefile in `tools/`, like Natural Earth's full
/// package has (upstream issue #1743).
fn natural_earth_zip_with_ocean_copies_in_tools(dir: &Path) -> PathBuf {
    let path = dir.join("natural_earth_vector.zip");
    std::fs::copy(resource("natural_earth_shapefiles.zip"), &path).unwrap();
    let original = std::fs::File::open(resource("natural_earth_shapefiles.zip")).unwrap();
    let mut archive = zip::ZipArchive::new(original).unwrap();
    let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let mut writer = zip::ZipWriter::new_append(file).unwrap();
    for copy_dir in ["tools/a", "tools/b"] {
        for extension in ["shp", "shx", "dbf", "prj", "cpg"] {
            let mut content = vec![];
            archive
                .by_name(&format!("10m_physical/ne_10m_ocean.{extension}"))
                .unwrap()
                .read_to_end(&mut content)
                .unwrap();
            writer
                .start_file(format!("{copy_dir}/ne_10m_ocean.{extension}"), zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(&content).unwrap();
        }
    }
    writer.finish().unwrap();
    path
}

#[test]
fn test_shapefile_source_from_several_urls_ignores_duplicates_of_shapefiles_it_does_not_read() {
    let temp = tempfile::tempdir().unwrap();
    let zip = natural_earth_zip_with_ocean_copies_in_tools(temp.path());
    let ids = run_shapefile_multi_url_source(
        temp.path(),
        temp.path().join("shapes"),
        &["https://naciscdn.org/naturalearth/50m/cultural/ne_50m_urban_areas.zip"],
        &[format!("--shapes-path={}", zip.display())],
        None,
    )
    .unwrap();
    assert_eq!(8, ids.len());
}

#[test]
fn test_shapefile_source_from_several_urls_fails_on_duplicates_of_shapefiles_it_reads() {
    let temp = tempfile::tempdir().unwrap();
    let zip = natural_earth_zip_with_ocean_copies_in_tools(temp.path());
    let error = run_shapefile_multi_url_source(
        temp.path(),
        temp.path().join("shapes"),
        &["https://naciscdn.org/naturalearth/10m/physical/ne_10m_ocean.zip"],
        &[format!("--shapes-path={}", zip.display())],
        None,
    )
    .unwrap_err();
    assert_eq!(format!("{} contains more than one ne_10m_ocean.shp", zip.display()), error.to_string());
}

#[test]
fn test_shapefile_source_from_several_urls_fails_on_zip_without_those_shapefiles() {
    let temp = tempfile::tempdir().unwrap();
    let zip = resource("natural_earth_shapefiles.zip");
    let error = run_shapefile_multi_url_source(
        temp.path(),
        temp.path().join("shapes"),
        &[
            "https://naciscdn.org/naturalearth/10m/physical/ne_10m_ocean.zip",
            "https://naciscdn.org/naturalearth/10m/physical/ne_10m_rivers_lake_centerlines.zip",
            "https://naciscdn.org/naturalearth/10m/cultural/ne_10m_roads.zip",
        ],
        &[format!("--shapes-path={}", zip.display())],
        None,
    )
    .unwrap_err();
    assert_eq!(
        format!(
            "{} is missing 2 of the 3 shapefiles needed (ne_10m_rivers_lake_centerlines.shp, ne_10m_roads.shp), set \
             --shapes-path to a directory to download them into, or a .zip file containing them",
            zip.display()
        ),
        error.to_string()
    );
}

/// Files that `run_sources_from_every_reader` reads: the path under `sources` (also the URL under `http://host/`) and
/// the test resource it is a copy of.
const SOURCE_FILES: &[(&str, &str)] = &[
    ("shapefile.zip", "shapefile.zip"),
    ("featurecollection.geojson", "featurecollection.geojson"),
    ("monaco.osm.pbf", "monaco-latest.osm.pbf"),
    ("geopackage.gpkg.zip", "geopackage.gpkg.zip"),
    ("boston.parquet", "parquet/boston.parquet"),
    ("overture/theme=buildings/type=building/boston.parquet", "parquet/boston.parquet"),
];

/// Runs a source of each type, with OSM in between so there are two groups of sources read together.
fn run_sources_from_every_reader(temp: &Path, output: &str, together: bool, args: &[&str]) -> PathBuf {
    let sources = temp.join("sources");
    let downloader = stub_downloader();
    for (name, file) in SOURCE_FILES {
        downloader.put(&format!("http://host/{name}"), &std::fs::read(resource(file)).unwrap());
    }
    let mut all_args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    // the parquet files are around Boston, far from Monaco
    all_args.extend([tmpdir_arg(temp), "--bounds=world".to_string()]);
    let path = temp.join(output);
    let mut planetiler = Planetiler::create(Arguments::from_args(&all_args)).unwrap();
    if together {
        planetiler.read_sources_together();
    }
    let overture = OvertureStac::with_lookup(Arc::new(|_catalog, _theme, _type, _bounds| {
        Ok(vec!["http://host/overture/theme=buildings/type=building/boston.parquet".to_string()])
    }));
    let url = |name: &str| format!("http://host/{name}");
    planetiler
        .set_downloader(downloader.downloader())
        .set_overture_stac(overture)
        .set_profile(FnProfile(|source, features| {
            let name = source.source().map(|s| s.to_string()).unwrap_or_default();
            if name != "osm" || source.has_tag("name") {
                features.centroid("features").set_zoom_range(14, 14).set_attr("source", name);
            }
        }))
        .add_shapefile_source_with_url("shapefile", sources.join("shapefile.zip"), Some(&url("shapefile.zip")))
        .unwrap()
        .add_geojson_source(
            "geojson",
            sources.join("featurecollection.geojson"),
            Some(&url("featurecollection.geojson")),
        )
        .unwrap()
        .add_osm_source_with_url("osm", sources.join("monaco.osm.pbf"), Some(&url("monaco.osm.pbf")))
        .unwrap()
        .add_geopackage_source(
            None,
            "geopackage",
            sources.join("geopackage.gpkg.zip"),
            Some(&url("geopackage.gpkg.zip")),
        )
        .unwrap()
        .add_parquet_source_from_url("parquet", sources.join("boston.parquet"), &url("boston.parquet"))
        .unwrap()
        .add_overture_source("overture", "buildings", "building", sources.join("overture"))
        .unwrap()
        .set_output(&path)
        .unwrap();
    planetiler.run().unwrap();
    path
}

#[test]
fn test_sources_read_together_while_downloading_give_same_output() {
    for mode in ["full", "cached", "streaming"] {
        let temp = tempfile::tempdir().unwrap();
        let download = format!("--download={mode}");
        let actual = run_sources_from_every_reader(temp.path(), "actual.mbtiles", true, &[&download]);
        // the way each source used to get read, one at a time from local files
        let sources = temp.path().join("sources");
        std::fs::remove_dir_all(&sources).unwrap();
        for (name, file) in SOURCE_FILES {
            std::fs::create_dir_all(sources.join(name).parent().unwrap()).unwrap();
            std::fs::copy(resource(file), sources.join(name)).unwrap();
        }
        let expected = run_sources_from_every_reader(temp.path(), "expected.mbtiles", false, &[]);

        let tiles = mbtiles_tiles(&expected);
        let read: std::collections::BTreeSet<String> =
            tiles.values().flatten().map(|feature| str_attr(feature, "source")).collect();
        let all = ["geojson", "geopackage", "osm", "overture", "parquet", "shapefile"];
        assert_eq!(all.map(String::from).to_vec(), read.into_iter().collect::<Vec<_>>(), "{mode}");
        assert_eq!(tiles, mbtiles_tiles(&actual), "{mode}");
    }
}

/// Records when features of each source are processed and when each source is finished.
struct EventProfile(Arc<Mutex<Vec<String>>>);

impl Profile for EventProfile {
    fn process_feature(&self, source: &dyn SourceFeature, _features: &mut FeatureCollector<'_>) {
        self.0.lock().push(format!("process {}", source.source().unwrap_or_default()));
    }

    fn finish(
        &self,
        source_name: &str,
        _factory: &planetiler_core::feature_collector::Factory,
        _next: &mut planetiler_core::profile::FeatureConsumer<'_>,
    ) {
        self.0.lock().push(format!("finish {source_name}"));
    }
}

#[test]
fn test_read_sources_together_and_wait_for_previous_sources() {
    for (together, wait, sequential) in
        [(false, false, false), (true, false, false), (true, true, false), (true, false, true)]
    {
        let temp = tempfile::tempdir().unwrap();
        let events = Arc::new(Mutex::new(vec![]));
        let geojson = resource("featurecollection.geojson");
        let mut args = vec![tmpdir_arg(temp.path())];
        if sequential {
            args.push("--read-sources-sequentially".to_string());
        }
        let mut planetiler = Planetiler::create(Arguments::from_args(&args)).unwrap();
        planetiler.set_profile(EventProfile(events.clone())).add_geojson_source("a", &geojson, None).unwrap();
        if together {
            planetiler.read_sources_together();
        }
        if wait {
            planetiler.wait_for_previous_sources();
        }
        planetiler
            .add_geojson_source("b", &geojson, None)
            .unwrap()
            .set_output(temp.path().join("output.mbtiles"))
            .unwrap();
        planetiler.run().unwrap();

        let events = events.lock();
        let position = |event: &str| events.iter().position(|e| e == event).unwrap();
        let last_b = events.iter().rposition(|e| e == "process b").unwrap();
        if together && !wait && !sequential {
            // read together with b, so a finishes after b has been processed
            assert!(position("finish a") > last_b, "{events:?}");
        } else {
            assert!(position("finish a") < position("process b"), "{events:?}");
        }
    }
}

#[test]
fn test_explicit_osm_path_does_not_get_default_area_downloaded_into_it() {
    let temp = tempfile::tempdir().unwrap();
    let downloader = stub_downloader();
    let typo = temp.path().join("typo.osm.pbf");
    let mut planetiler = Planetiler::create(Arguments::from_args(&[
        tmpdir_arg(temp.path()),
        "--download".to_string(),
        format!("--osm-path={}", typo.display()),
    ]))
    .unwrap();
    planetiler.set_downloader(downloader.downloader()).set_profile(planetiler_core::profile::NullProfile);

    let error =
        planetiler.add_osm_source_for_area("osm", temp.path().join("sources"), "monaco").err().expect("should fail");

    let expected = format!("{} does not exist. Set --area or --osm-url", typo.display());
    assert!(error.to_string().contains(&expected), "{error:#}");
    assert!(downloader.requests().is_empty());
}

#[test]
fn test_explicit_osm_path_can_be_downloaded_into_with_explicit_source() {
    for arg in ["--area=monaco", "--osm-url=http://host/monaco.osm.pbf"] {
        let temp = tempfile::tempdir().unwrap();
        let mut planetiler = Planetiler::create(Arguments::from_args(&[
            tmpdir_arg(temp.path()),
            "--download".to_string(),
            format!("--osm-path={}", temp.path().join("custom.osm.pbf").display()),
            arg.to_string(),
        ]))
        .unwrap();
        planetiler.set_profile(planetiler_core::profile::NullProfile);

        planetiler.add_osm_source_for_area("osm", temp.path().join("sources"), "monaco").unwrap();
    }
}

#[test]
fn test_osm_source_for_area() {
    let temp = tempfile::tempdir().unwrap();
    let downloader = stub_downloader();
    let url = "http://host/monaco.osm.pbf";
    downloader.put(url, &std::fs::read(resource("monaco-latest.osm.pbf")).unwrap());
    let mut planetiler = Planetiler::create(Arguments::from_args(&[
        tmpdir_arg(temp.path()),
        "--download".to_string(),
        "--area=rhode island".to_string(),
        format!("--osm-url={url}"),
    ]))
    .unwrap();
    planetiler
        .set_downloader(downloader.downloader())
        .set_profile(planetiler_core::profile::NullProfile)
        .add_osm_source_for_area("osm", temp.path().join("sources"), "monaco")
        .unwrap()
        .set_output(temp.path().join("output.mbtiles"))
        .unwrap();

    planetiler.run().unwrap();

    assert!(temp.path().join("sources").join("rhode_island.osm.pbf").exists());
}
