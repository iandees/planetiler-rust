//! Port of `layers/Ferries.java`: the `ferries` layer. Car ferries appear from zoom 10, passenger-only ferries
//! (`motor_vehicle=no`) from zoom 12.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;

pub const LAYER: &str = "ferries";

named_layer!(Ferries);

impl FeatureProcessor for Ferries {
    fn filter(&self) -> Expression {
        expression::and([expression::match_source(OSM_SOURCE), expression::match_any("route", ["ferry"])])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if !f.can_be_line() {
            return;
        }
        let feature = features
            .line(LAYER)
            .set_min_zoom(if f.has_tag_str("motor_vehicle", "no") { 12 } else { 10 })
            .set_max_zoom(14)
            .set_min_pixel_size(0.0)
            .set_attr("kind", "ferry");
        self.set_names(feature, f);
    }
}

feature_handler!(Ferries);
