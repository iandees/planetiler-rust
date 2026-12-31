//! Port of `ShortbreadMain.java`: generates Shortbread vector tiles with the [`Shortbread`] profile.
//!
//! Input sources:
//! - `osm`: an OpenStreetMap `.osm.pbf` extract (downloaded from Geofabrik by default)
//! - `ocean`: the OSM water polygons as GeoParquet, for the `ocean` layer; only the parts the map bounds need are
//!   downloaded
//! - `ne_10m_admin_0_countries`: Natural Earth country polygons, only with the `locale_names` experiment, declared
//!   *before* the OSM source so the country to language index is complete before any OSM feature is processed

use std::path::Path;
use std::sync::Arc;

use planetiler_core::config::arguments::Arguments;
use planetiler_core::planetiler::Planetiler;

use crate::experiment::Experiment;
use crate::options::ShortbreadOptions;
use crate::shortbread::{OCEAN_SOURCE, OSM_SOURCE, Shortbread};
use crate::util::country_languages;

// The osmdata.openstreetmap.de water polygons converted to GeoParquet by Planetiler's CI (scripts/shp2parquet.py) and
// served with range requests, the same source planetiler-openmaptiles uses.
const OCEAN_URL: &str = "https://planetiler.onthegomap.com/water_polygons.parquet";
// Natural Earth's official CDN. Only the small admin_0 countries shapefile is needed (a few MB).
const NATURAL_EARTH_BASE_URL: &str = "https://naciscdn.org/naturalearth/";

/// Configures a [`Planetiler`] runner like `ShortbreadMain.run` without running it.
pub fn configure(arguments: &Arguments) -> anyhow::Result<Planetiler> {
    let sources_dir = Path::new("data").join("sources");
    let options = ShortbreadOptions::from(arguments)?;

    let mut planetiler = Planetiler::create(arguments.clone())?;
    planetiler.set_profile_provider(|p| Ok(Arc::new(Shortbread::new(p.config())?)));

    // country polygons first: sources are read in the order they are declared
    if options.has(Experiment::LocaleNames) {
        let name = country_languages::SOURCE;
        planetiler.add_shapefile_source_with_url(
            name,
            sources_dir.join(format!("{name}.zip")),
            Some(&format!("{NATURAL_EARTH_BASE_URL}10m/cultural/{name}.zip")),
        )?;
    }

    planetiler
        .add_parquet_source_from_url(OCEAN_SOURCE, sources_dir.join("water_polygons.parquet"), OCEAN_URL)?
        .add_osm_source_for_area(OSM_SOURCE, sources_dir, "monaco")?
        // the same default as Planetiler's other profiles
        .overwrite_output(Path::new("data").join("output.pmtiles"))?;
    Ok(planetiler)
}

/// `ShortbreadMain.run`.
pub fn run(arguments: &Arguments) -> anyhow::Result<()> {
    configure(arguments)?.run()
}

/// `ShortbreadMain.main`.
pub fn main<S: AsRef<str>>(args: &[S]) -> anyhow::Result<()> {
    run(&Arguments::from_args_or_config_file(args)?)
}
