//! Port of `layers/Dams.java`: the `dam_lines` and `dam_polygons` layers from `waterway=dam`.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;
use crate::util::geo;

pub const LINES: &str = "dam_lines";
pub const POLYGONS: &str = "dam_polygons";

pub struct Dams;

impl FeatureProcessor for Dams {
    fn filter(&self) -> Expression {
        expression::and([expression::match_source(OSM_SOURCE), expression::match_any("waterway", ["dam"])])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        let feature = if geo::is_area(f) {
            features.polygon(POLYGONS)
        } else if f.can_be_line() {
            features.line(LINES)
        } else {
            return;
        };
        feature.set_min_zoom(12).set_max_zoom(14).set_min_pixel_size(0.0).set_attr("kind", "dam");
    }
}

feature_handler!(Dams);
