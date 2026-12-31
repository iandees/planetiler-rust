//! Port of `layers/Aerialways.java`: the `aerialways` layer (zoom 12): cable cars, gondolas, lifts and tows.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;

pub const LAYER: &str = "aerialways";

const KINDS: [&str; 9] =
    ["cable_car", "gondola", "goods", "chair_lift", "drag_lift", "t-bar", "j-bar", "platter", "rope_tow"];

pub struct Aerialways;

impl FeatureProcessor for Aerialways {
    fn filter(&self) -> Expression {
        expression::and([expression::match_source(OSM_SOURCE), expression::match_any("aerialway", KINDS)])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if !f.can_be_line() {
            return;
        }
        // OSM tags rope tows as `rope_tow`, but the schema spells the kind with a hyphen, like `t-bar` and `j-bar`
        let kind = f.get_string("aerialway").map(|k| if k == "rope_tow" { "rope-tow".to_string() } else { k });
        features.line(LAYER).set_min_zoom(12).set_max_zoom(14).set_min_pixel_size(0.0).set_attr("kind", kind);
    }
}

feature_handler!(Aerialways);
