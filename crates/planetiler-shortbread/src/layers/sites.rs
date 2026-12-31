//! Port of `layers/Sites.java`: the `sites` layer (zoom 14), university/hospital/prison/parking grounds, sports
//! centres, construction sites and military danger areas.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;
use crate::util::geo;

pub const LAYER: &str = "sites";

const AMENITY: [&str; 7] = ["university", "hospital", "prison", "parking", "bicycle_parking", "school", "college"];

pub struct Sites;

impl FeatureProcessor for Sites {
    fn filter(&self) -> Expression {
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::or([
                expression::match_any("amenity", AMENITY),
                expression::match_any("leisure", ["sports_centre"]),
                expression::match_any("military", ["danger_area"]),
                expression::match_any("landuse", ["construction"]),
            ]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if !geo::is_area(f) {
            return;
        }
        let amenity = f.get_string("amenity").unwrap_or_default();
        let kind = if AMENITY.contains(&amenity.as_str()) {
            amenity.as_str()
        } else if f.has_tag_str("leisure", "sports_centre") {
            "sports_centre"
        } else if f.has_tag_str("landuse", "construction") {
            "construction"
        } else if f.has_tag_str("military", "danger_area") {
            "danger_area"
        } else {
            return;
        };

        features.polygon(LAYER).set_zoom_range(14, 14).set_min_pixel_size(0.0).set_attr("kind", kind);
    }
}

feature_handler!(Sites);
