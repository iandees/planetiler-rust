//! Port of `layers/Addresses.java`: the `addresses` layer (zoom 14), house numbers/names from `addr:housenumber` /
//! `addr:housename`. A feature that already qualifies for the `pois` layer is not also emitted here.

use std::sync::Arc;

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::experiment::Experiment;
use crate::options::ShortbreadOptions;
use crate::shortbread::OSM_SOURCE;
use crate::util::{attrs, geo, poi};

pub const LAYER: &str = "addresses";

pub struct Addresses {
    options: Arc<ShortbreadOptions>,
}

impl Addresses {
    pub fn new(options: Arc<ShortbreadOptions>) -> Addresses {
        Addresses { options }
    }
}

impl FeatureProcessor for Addresses {
    fn filter(&self) -> Expression {
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::or([expression::match_field("addr:housename"), expression::match_field("addr:housenumber")]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if poi::matches(f, self.options.v11) {
            return;
        }
        let feature = if f.is_point() {
            features.point(LAYER)
        } else if geo::is_area(f) {
            features.point_on_surface(LAYER)
        } else {
            return;
        };
        feature
            .set_zoom_range(14, 14)
            // Cap address density to keep dense-city tiles lean: at most 8 per 8px grid cell, so the base output is
            // not strictly "all addresses at z14". Buffer >= grid keeps the cap consistent across tile edges.
            .set_buffer_pixels(8.0)
            .set_point_label_grid_size_and_limit(14, 8.0, 8);
        attrs::set_if_present(feature, "housename", f.get_string("addr:housename"));
        attrs::set_if_present(feature, "housenumber", f.get_string("addr:housenumber"));
        // EXPERIMENT (beyond Shortbread, which defines only housename/housenumber): emit unit/block when present
        if self.options.has(Experiment::AddressDetails) {
            attrs::set_if_present(feature, "unit", f.get_string("addr:unit"));
            attrs::set_if_present(feature, "block", f.get_string("addr:block"));
        }
    }
}

feature_handler!(Addresses);
