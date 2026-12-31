//! Port of `layers/Ocean.java`: the `ocean` layer, from the pre-assembled OSM water polygons published at
//! osmdata.openstreetmap.de (the `ocean` source). The schema defines no attributes on this layer.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OCEAN_SOURCE;

pub const LAYER_NAME: &str = "ocean";

pub struct Ocean;

impl FeatureProcessor for Ocean {
    fn filter(&self) -> Expression {
        expression::match_source(OCEAN_SOURCE)
    }

    fn process_feature(&self, _f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        // keep the full ocean coverage at every zoom, do not drop small slivers between tiles
        features.polygon(LAYER_NAME).set_zoom_range(0, 14).set_min_pixel_size(0.0);
    }
}

feature_handler!(Ocean);
