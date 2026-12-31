//! Port of `layers/Land.java`: the `land` layer, land use / land cover polygons. The kind and minimum zoom come from a
//! fixed per-value table. Both `landuse=forest` and `natural=wood` map to `kind=forest`.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;
use crate::util::geo;

pub const LAYER: &str = "land";

const LANDUSE_Z10: [&str; 10] = [
    "residential",
    "industrial",
    "commercial",
    "retail",
    "railway",
    "landfill",
    "brownfield",
    "greenfield",
    "farmyard",
    "farmland",
];
const LANDUSE_Z11: [&str; 10] = [
    "grass",
    "meadow",
    "orchard",
    "vineyard",
    "allotments",
    "village_green",
    "recreation_ground",
    "greenhouse_horticulture",
    "plant_nursery",
    "quarry",
];
const NATURAL_Z11: [&str; 6] = ["heath", "scrub", "grassland", "bare_rock", "scree", "shingle"];
const WETLAND_Z11: [&str; 5] = ["swamp", "bog", "string_bog", "wet_meadow", "marsh"];
const LEISURE_Z11: [&str; 5] = ["golf_course", "park", "garden", "playground", "miniature_golf"];

pub struct Land;

impl FeatureProcessor for Land {
    fn filter(&self) -> Expression {
        // match the values the kind table accepts, not the bare keys, so that most tagged areas (and every
        // natural=tree node) are not routed here only to be rejected
        let landuse = LANDUSE_Z10.into_iter().chain(LANDUSE_Z11).chain(["forest", "garages", "cemetery"]);
        let natural = NATURAL_Z11.into_iter().chain(["wood", "sand", "beach"]);
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::or([
                expression::match_any("landuse", landuse),
                expression::match_any("natural", natural),
                expression::match_any("wetland", WETLAND_Z11),
                expression::match_any("leisure", LEISURE_Z11),
                expression::match_any("amenity", ["grave_yard"]),
            ]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if !geo::is_area(f) {
            return;
        }
        let landuse = f.get_string("landuse").unwrap_or_default();
        let natural = f.get_string("natural").unwrap_or_default();
        let wetland = f.get_string("wetland").unwrap_or_default();
        let leisure = f.get_string("leisure").unwrap_or_default();
        let (landuse, natural) = (landuse.as_str(), natural.as_str());
        let (wetland, leisure) = (wetland.as_str(), leisure.as_str());

        let (kind, min_zoom) = if landuse == "forest" || natural == "wood" {
            ("forest", 7)
        } else if LANDUSE_Z10.contains(&landuse) {
            (landuse, 10)
        } else if LANDUSE_Z11.contains(&landuse) {
            (landuse, 11)
        } else if natural == "sand" || natural == "beach" {
            (natural, 10)
        } else if NATURAL_Z11.contains(&natural) {
            (natural, 11)
        } else if WETLAND_Z11.contains(&wetland) {
            (wetland, 11)
        } else if f.has_tag_str("amenity", "grave_yard") {
            ("grave_yard", 13)
        } else if landuse == "garages" {
            ("garages", 10)
        } else if LEISURE_Z11.contains(&leisure) {
            (leisure, 11)
        } else if landuse == "cemetery" {
            ("cemetery", 13)
        } else {
            return;
        };

        features
            .polygon(LAYER)
            .set_min_zoom(min_zoom)
            .set_max_zoom(14)
            .set_min_pixel_size(1.0)
            .set_pixel_tolerance(0.25)
            .set_attr("kind", kind);
    }
}

feature_handler!(Land);
