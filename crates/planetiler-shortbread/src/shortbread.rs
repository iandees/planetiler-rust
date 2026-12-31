//! Port of `Shortbread.java`: a profile that implements the [Shortbread](https://shortbread-tiles.org/) vector tile
//! schema, versions 1.0 (default) and 1.1; see [`ShortbreadOptions`] for the version, name languages and beyond-spec
//! [`Experiment`]s.
//!
//! Each output layer is implemented by a handler in [`crate::layers`], registered here and wired together by
//! [`ForwardingProfile`].

use std::sync::Arc;

use planetiler_core::config::planetiler_config::PlanetilerConfig;
use planetiler_core::expression::expression::PartialInput;
use planetiler_core::feature_collector::{self, FeatureCollector};
use planetiler_core::forwarding_profile::ForwardingProfile;
use planetiler_core::geo::geometry_exception::GeometryResult;
use planetiler_core::profile::{FeatureConsumer, OSM_ATTRIBUTION, Profile};
use planetiler_core::reader::osm::osm_element::Relation;
use planetiler_core::reader::osm::osm_relation_info::OsmRelationInfo;
use planetiler_core::reader::source_feature::SourceFeature;
use planetiler_core::vector_tile;

use crate::experiment::Experiment;
use crate::layers::*;
use crate::options::ShortbreadOptions;
use crate::util::country_languages::CountryLanguages;
use crate::util::merge_lines::MergeLines;
use crate::util::merge_polygons::MergePolygons;

/// OSM input source name.
pub const OSM_SOURCE: &str = "osm";
/// Input source name of the OSM water (ocean) polygons.
pub const OCEAN_SOURCE: &str = "ocean";

/// The Shortbread profile.
pub struct Shortbread {
    forwarding: ForwardingProfile,
    options: Arc<ShortbreadOptions>,
}

impl Shortbread {
    /// Creates the profile, reading its options from the arguments of `config`.
    pub fn new(config: &PlanetilerConfig) -> anyhow::Result<Shortbread> {
        let options = Arc::new(ShortbreadOptions::from(&config.arguments)?);
        let mut profile = ForwardingProfile::with_config(config);

        // country -> default-language spatial index (Natural Earth admin_0, wired before OSM in `shortbread_main`),
        // used to geofence the `name` -> `name_<lang>` fallback. Only built when the locale-names experiment is
        // enabled; otherwise the layers get `None` and emit names from tags only (strict spec).
        let countries = options.has(Experiment::LocaleNames).then(|| {
            let countries = Arc::new(CountryLanguages::new(&options.languages));
            profile.register_handler(countries.clone());
            countries
        });
        let names = || (options.clone(), countries.clone());

        // water
        profile.register_handler(Arc::new(Ocean));
        let (o, c) = names();
        profile.register_handler(Arc::new(WaterPolygons::new(o, c)));
        let (o, c) = names();
        profile.register_handler(Arc::new(WaterLines::new(o, c)));
        profile.register_handler(Arc::new(Dams));
        profile.register_handler(Arc::new(Piers));
        let (o, c) = names();
        profile.register_handler(Arc::new(Bridges::new(o, c)));

        // land use / sites / buildings / addresses / pois
        profile.register_handler(Arc::new(Land));
        profile.register_handler(Arc::new(Sites));
        profile.register_handler(Arc::new(Buildings::new(options.clone())));
        profile.register_handler(Arc::new(Addresses::new(options.clone())));
        let (o, c) = names();
        profile.register_handler(Arc::new(Pois::new(o, c)));

        // streets and transport
        let (o, c) = names();
        profile.register_handler(Arc::new(Streets::new(o, c)));
        let (o, c) = names();
        profile.register_handler(Arc::new(StreetLabels::new(o, c)));
        profile.register_handler(Arc::new(Aerialways));
        let (o, c) = names();
        profile.register_handler(Arc::new(Ferries::new(o, c)));
        let (o, c) = names();
        profile.register_handler(Arc::new(PublicTransport::new(o, c)));

        // boundaries and places
        let (o, c) = names();
        profile.register_handler(Arc::new(Boundaries::new(o, c)));
        let (o, c) = names();
        profile.register_handler(Arc::new(PlaceLabels::new(o, c)));
        // EXPERIMENT: a layer beyond the schema, so it is only registered (and only appears in the metadata) when
        // enabled
        if options.has(Experiment::MountainPeaks) {
            let (o, c) = names();
            profile.register_handler(Arc::new(MountainPeaks::new(o, c)));
        }

        // The maximum rendering zoom is the base for overzooming, so its tiles keep the detail a client can zoom into:
        // nothing there is dropped for being short, and both thresholds fall back to the ones Planetiler itself uses
        // at the maximum zoom: simplify_tolerance_at_max_zoom for lines, and min_feature_size_at_max_zoom (a length)
        // squared into an area for polygons, instead of a whole square tile pixel.
        let maxzoom = config.maxzoom_for_rendering;
        let tolerance = config.simplify_tolerance_at_max_zoom;
        let min_area = config.min_feature_size_at_max_zoom * config.min_feature_size_at_max_zoom;

        // line layers whose connected segments are joined per tile
        for layer in [
            water_lines::LAYER,
            water_lines::LABELS,
            dams::LINES,
            streets::STREETS,
            street_labels::LABELS,
            boundaries::LINES,
        ] {
            profile.register_handler(Arc::new(MergeLines::new(layer, tolerance, maxzoom)));
        }
        // coalesce adjacent same-kind area polygons to shrink dense overview tiles
        profile.register_handler(Arc::new(MergePolygons::new(land::LAYER, 1.0, min_area, maxzoom)));
        // union the split OSM ocean polygons per tile and drop sub-pixel slivers: at low zoom (z0-3) those slivers
        // would otherwise be simplified into degenerate (line) geometry, which fails the schema's "ocean must be
        // polygon" rule
        profile.register_handler(Arc::new(MergePolygons::new(ocean::LAYER_NAME, 1.0, min_area, maxzoom)));

        Ok(Shortbread { forwarding: profile, options })
    }
}

impl Profile for Shortbread {
    fn process_feature(&self, source_feature: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        self.forwarding.process_feature(source_feature, features)
    }

    fn preprocess_osm_relation(&self, relation: &Relation) -> Option<Vec<Arc<dyn OsmRelationInfo>>> {
        self.forwarding.preprocess_osm_relation(relation)
    }

    fn release(&self) {
        self.forwarding.release()
    }

    fn post_process_layer_features(
        &self,
        layer: &str,
        zoom: u32,
        items: &mut Vec<vector_tile::Feature>,
    ) -> GeometryResult<()> {
        self.forwarding.post_process_layer_features(layer, zoom, items)
    }

    fn finish(
        &self,
        source_name: &str,
        feature_collectors: &feature_collector::Factory,
        next: &mut FeatureConsumer<'_>,
    ) {
        self.forwarding.finish(source_name, feature_collectors, next)
    }

    fn cares_about_source(&self, name: &str) -> bool {
        self.forwarding.cares_about_source(name)
    }

    fn cares_about(&self, input: &PartialInput) -> bool {
        self.forwarding.cares_about(input)
    }

    fn name(&self) -> String {
        "Shortbread".to_string()
    }

    fn description(&self) -> Option<String> {
        Some(
            "A basic, lean, general-purpose vector tile schema for OpenStreetMap data. See https://shortbread-tiles.org/"
                .to_string(),
        )
    }

    fn attribution(&self) -> Option<String> {
        Some(OSM_ATTRIBUTION.to_string())
    }

    fn version(&self) -> Option<String> {
        Some(if self.options.v11 { "1.1" } else { "1.0" }.to_string())
    }

    // Pre-flight resource estimates so Planetiler can warn about insufficient disk/RAM before a long planet build.
    // Upstream measured the output ratio on a Java Shortbread planet run; intermediate disk and RAM have no measured
    // figure yet, so they reuse OpenMapTiles' planet-measured ratios as a conservative upper bound.

    fn estimate_intermediate_disk_bytes(&self, osm_file_size: u64) -> u64 {
        osm_file_size.saturating_mul(200) / 60
    }

    fn estimate_output_bytes(&self, osm_file_size: u64) -> u64 {
        osm_file_size.saturating_mul(66) / 88
    }

    fn estimate_ram_required(&self, osm_file_size: u64) -> u64 {
        osm_file_size.saturating_mul(20) / 67
    }
}
