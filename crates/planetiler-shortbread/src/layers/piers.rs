//! Port of `layers/Piers.java`: the `pier_lines` and `pier_polygons` layers from `man_made=pier|breakwater|groyne`.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;
use crate::util::geo;

pub const LINES: &str = "pier_lines";
pub const POLYGONS: &str = "pier_polygons";

pub struct Piers;

impl FeatureProcessor for Piers {
    fn filter(&self) -> Expression {
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::match_any("man_made", ["pier", "breakwater", "groyne"]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        let kind = f.get_string("man_made");
        let feature = if geo::is_area(f) {
            features.polygon(POLYGONS)
        } else if f.can_be_line() {
            features.line(LINES)
        } else {
            return;
        };
        feature.set_min_zoom(12).set_max_zoom(14).set_min_pixel_size(0.0).set_attr("kind", kind);
    }
}

feature_handler!(Piers);
