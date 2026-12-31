//! Port of `OpenMapTilesMain.java`: main entrypoint for generating a map using the OpenMapTiles schema.
//!
//! [`configure`] sets up a [`Planetiler`] runner like `OpenMapTilesMain.run` (default languages, wikidata translations
//! file, input sources with their default paths/URLs, output) and [`run`] runs it; [`create_profile`] builds the
//! profile once the runner has created translations/config/stats.

use std::path::Path;
use std::sync::Arc;

use planetiler_core::config::arguments::Arguments;
use planetiler_core::config::planetiler_config::PlanetilerConfig;
use planetiler_core::planetiler::Planetiler;
use planetiler_core::reader::shapefile_options::ShapefileOptions;
use planetiler_core::stats::stats::StatsRef;
use planetiler_core::util::translations::Translations;

use crate::generated::open_map_tiles_schema;
use crate::open_map_tiles_profile::{
    LAKE_CENTERLINE_SOURCE, NATURAL_EARTH_SOURCE, NATURAL_EARTH_TABLES, OSM_SOURCE, OpenMapTilesProfile,
    WATER_POLYGON_SOURCE,
};

/// Acknowledgments logged after a successful run.
pub const ACKNOWLEDGMENTS: &str = "Acknowledgments
Generated vector tiles are produced work of OpenStreetMap data.
Such tiles are reusable under CC-BY license granted by OpenMapTiles team:
- https://github.com/openmaptiles/openmaptiles/#license
Maps made with these vector tiles must display a visible credit:
- © OpenMapTiles © OpenStreetMap contributors
Thanks to all free, open source software developers and Open Data Contributors!
";

/// Creates the profile (Java defers this with `setProfile(OpenMapTilesProfile::new)` because it depends on data from
/// the runner).
pub fn create_profile(
    translations: Arc<Translations>,
    config: Arc<PlanetilerConfig>,
    stats: StatsRef,
) -> OpenMapTilesProfile {
    OpenMapTilesProfile::new(translations, config, stats)
}

/// Configures a [`Planetiler`] runner like `OpenMapTilesMain.run` without running it (useful for tests and the CLI).
pub fn configure(arguments: &Arguments) -> anyhow::Result<Planetiler> {
    let data_dir = Path::new("data");
    let sources_dir = arguments.file("download_dir", "download directory", data_dir.join("sources"));
    // use --area=... argument, AREA=... env var or area=... in config to set the region of the world to use
    // will be ignored if osm_path or osm_url are set
    let area = arguments.get_string(
        "area",
        "name of the extract to download if osm_url/osm_path not specified (i.e. 'monaco' 'rhode island' 'australia' or 'planet')",
        "monaco",
    );
    let osm_file_name = osm_file_name(&area);
    let osm_url =
        if area.eq_ignore_ascii_case("planet") { "aws:latest".to_string() } else { format!("geofabrik:{area}") };

    let natural_earth_urls: Vec<String> =
        NATURAL_EARTH_TABLES.iter().map(|table| format!("https://naciscdn.org/naturalearth/{table}.zip")).collect();

    let mut planetiler = Planetiler::create(arguments.clone())?;
    planetiler
        .set_default_languages(open_map_tiles_schema::LANGUAGES)
        .fetch_wikidata_name_translations(sources_dir.join("wikidata_names.json"))?
        // defer creation of the profile because it depends on data from the runner
        .set_profile_provider(|p| {
            let translations = p.translations();
            Ok(Arc::new(create_profile(translations, p.config().clone(), p.stats().clone())))
        })
        // read small sources together in a shared pool of workers before OSM starts
        .read_sources_together()
        // override any of these with arguments: --osm_path=... or --osm_url=...
        // or OSM_PATH=... OSM_URL=... environmental argument
        // or osm_path=... osm_url=... in a config file
        //
        // Only the bytes needed for the bounds get downloaded from these geoparquet sources,
        // converted by https://github.com/onthegomap/planetiler/blob/main/scripts/shp2parquet.py
        // Upstream: https://github.com/acalcutt/osm-lakelines
        .add_parquet_source_from_url(
            LAKE_CENTERLINE_SOURCE,
            sources_dir.join("lake_centerline.parquet"),
            "https://planetiler.onthegomap.com/lake_centerline.parquet",
        )?
        // Upstream: https://osmdata.openstreetmap.de/data/water-polygons.html
        .add_parquet_source_from_url(
            WATER_POLYGON_SOURCE,
            sources_dir.join("water_polygons.parquet"),
            "https://planetiler.onthegomap.com/water_polygons.parquet",
        )?
        // Upstream: https://www.naturalearthdata.com/downloads/
        // --natural_earth_path can also point to the full zip file containing every table, downloaded manually from
        // https://naciscdn.org/naturalearth/packages/natural_earth_vector.zip
        .add_shapefile_multi_url_source(
            NATURAL_EARTH_SOURCE,
            sources_dir.join("natural_earth"),
            &natural_earth_urls,
            // match natural earth sqlite attribute names/values
            ShapefileOptions::default().with_lowercase_attribute_names(true).with_empty_strings_as_null(true),
        )?
        .add_osm_source_with_url(OSM_SOURCE, sources_dir.join(osm_file_name), Some(&osm_url))?
        // override with --mbtiles=... argument or MBTILES=... env var or mbtiles=... in a config file
        .set_output_with_argument("mbtiles", data_dir.join("output.mbtiles"))?;
    Ok(planetiler)
}

/// The file name for the extract of `area`, with every run of characters that aren't letters replaced by one `_`.
fn osm_file_name(area: &str) -> String {
    let mut name = String::new();
    for c in area.chars() {
        if c.is_ascii_alphabetic() {
            name.push(c);
        } else if !name.ends_with('_') {
            name.push('_');
        }
    }
    format!("{name}.osm.pbf")
}

/// `OpenMapTilesMain.run`.
pub fn run(arguments: &Arguments) -> anyhow::Result<()> {
    configure(arguments)?.run()?;
    tracing::info!("{ACKNOWLEDGMENTS}");
    Ok(())
}

/// `OpenMapTilesMain.main`.
pub fn main<S: AsRef<str>>(args: &[S]) -> anyhow::Result<()> {
    run(&Arguments::from_args_or_config_file(args)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_area_file_name() {
        assert_eq!("rhode_island.osm.pbf", osm_file_name("rhode island"));
        assert_eq!("monaco.osm.pbf", osm_file_name("monaco"));
    }
}
