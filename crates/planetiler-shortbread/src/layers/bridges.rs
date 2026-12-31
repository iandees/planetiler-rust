//! Port of `layers/Bridges.java`: the `bridges` layer (zoom 12), bridge outlines from `man_made=bridge` areas.
//!
//! EXPERIMENT `bridge_names` (Shortbread has no bridge name, see shortbread-docs #141): also emits `name` /
//! `name_<code>`.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::experiment::Experiment;
use crate::shortbread::OSM_SOURCE;
use crate::util::geo;

pub const LAYER: &str = "bridges";

named_layer!(Bridges);

impl FeatureProcessor for Bridges {
    fn filter(&self) -> Expression {
        expression::and([expression::match_source(OSM_SOURCE), expression::match_any("man_made", ["bridge"])])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if geo::is_area(f) {
            let feature = features
                .polygon(LAYER)
                .set_min_zoom(12)
                .set_max_zoom(14)
                .set_min_pixel_size(0.0)
                .set_attr("kind", "bridge");
            if self.options.has(Experiment::BridgeNames) {
                self.set_names(feature, f);
            }
        }
    }
}

feature_handler!(Bridges);
