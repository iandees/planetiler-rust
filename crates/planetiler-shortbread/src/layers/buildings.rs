//! Port of `layers/Buildings.java`: the `buildings` layer, building footprints (and 3D building parts) at zoom 14: any
//! closed way/relation with a `building` tag other than `building=no`. The schema carries a constant `dummy=1`.
//!
//! EXPERIMENT `3d_buildings` (see shortbread-docs #77):
//! - `height` when tagged: `height`/`building:height`, else `building:levels` (or `levels`) × 3.66 m, as OpenMapTiles
//!   derives it. `min_height` likewise, only emitted with a `height` it stays below. Values of 3660 m or more are
//!   dropped.
//! - `building:part` polygons that have a height, marked `part=true` so a 2D style can leave them out.
//! - `hide_3d=true` on the `outline` member of a `type=building` relation.

use std::sync::Arc;

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::Feature;
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::forwarding_profile::OsmRelationPreprocessor;
use planetiler_core::reader::osm::osm_element::Relation;
use planetiler_core::reader::osm::osm_relation_info::OsmRelationInfo;
use planetiler_core::reader::source_feature::SourceFeature;
use planetiler_core::reader::source_feature::SourceFeatureExt;
use planetiler_core::reader::with_tags::WithTags;
use planetiler_core::util::parse;

use crate::experiment::Experiment;
use crate::options::ShortbreadOptions;
use crate::shortbread::OSM_SOURCE;

pub const LAYER_NAME: &str = "buildings";
const METERS_PER_LEVEL: f64 = 3.66;
const MAX_HEIGHT: f64 = 3660.0;

/// Marks the ways/relations of a `type=building` relation, so the `outline` member can be found.
#[derive(Debug)]
pub struct BuildingRelation(i64);

impl OsmRelationInfo for BuildingRelation {
    fn id(&self) -> i64 {
        self.0
    }
}

pub struct Buildings {
    options: Arc<ShortbreadOptions>,
}

impl Buildings {
    pub fn new(options: Arc<ShortbreadOptions>) -> Buildings {
        Buildings { options }
    }
}

impl OsmRelationPreprocessor for Buildings {
    fn preprocess_osm_relation(&self, relation: &Relation) -> Option<Vec<Arc<dyn OsmRelationInfo>>> {
        // hide_3d is the only consumer, so without the experiment this would keep a record per building relation in
        // memory and never read it
        if self.options.has(Experiment::Buildings3d) && relation.has_tag_str("type", "building") {
            Some(vec![Arc::new(BuildingRelation(relation.id))])
        } else {
            None
        }
    }
}

impl FeatureProcessor for Buildings {
    fn filter(&self) -> Expression {
        let building = expression::match_field("building");
        // only look at building:part features when the 3D buildings experiment is on
        let keys = if self.options.has(Experiment::Buildings3d) {
            expression::or([building, expression::match_field("building:part")])
        } else {
            building
        };
        expression::and([expression::match_source(OSM_SOURCE), keys])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if !f.can_be_polygon() {
            return;
        }
        let buildings_3d = self.options.has(Experiment::Buildings3d);
        if is_building_value(f.get_string("building")) {
            let output = emit(features);
            if buildings_3d {
                if let Some(height) = height(f) {
                    add_heights(f, output, height);
                }
                // outline of a type=building relation: keep the 2D footprint but tell the renderer not to extrude it
                if f.relation_info::<BuildingRelation>().iter().any(|m| m.role() == "outline") {
                    output.set_attr("hide_3d", true);
                }
            }
        } else if buildings_3d
            && is_building_value(f.get_string("building:part"))
            // only parts with a height are 3D-relevant; the marker lets a 2D style skip them
            && let Some(height) = height(f)
        {
            add_heights(f, emit(features).set_attr("part", true), height);
        }
    }
}

fn emit<'c, 'a>(features: &'c mut FeatureCollector<'a>) -> &'c mut Feature<'a> {
    features.polygon(LAYER_NAME).set_zoom_range(14, 14).set_min_pixel_size(0.0).set_attr("dummy", 1)
}

fn is_building_value(value: Option<String>) -> bool {
    value.is_some_and(|v| !matches!(v.as_str(), "" | "no" | "none"))
}

fn non_empty(f: &dyn SourceFeature, key: &str) -> Option<String> {
    f.get_string(key).filter(|v| !v.is_empty())
}

fn number(f: &dyn SourceFeature, key: &str) -> Option<f64> {
    non_empty(f, key).and_then(|v| parse::parse_double_or_null_str(&v))
}

/// The tagged height in meters, from a height tag or else the number of levels.
fn height(f: &dyn SourceFeature) -> Option<f64> {
    non_empty(f, "height")
        .or_else(|| non_empty(f, "building:height"))
        .and_then(|v| parse::meters_str(&v))
        .or_else(|| number(f, "building:levels").or_else(|| number(f, "levels")).map(|l| l * METERS_PER_LEVEL))
}

fn add_heights(f: &dyn SourceFeature, output: &mut Feature<'_>, height: f64) {
    let min_height =
        non_empty(f, "min_height").or_else(|| non_empty(f, "building:min_height")).and_then(|v| parse::meters_str(&v));
    let min_levels = number(f, "building:min_level").or_else(|| number(f, "min_level"));

    let render_height = height.ceil();
    let render_min_height = min_height.or_else(|| min_levels.map(|l| l * METERS_PER_LEVEL)).unwrap_or(0.0).floor();
    if render_height >= MAX_HEIGHT || render_min_height >= MAX_HEIGHT {
        return; // implausible height, likely a tagging error
    }
    output.set_attr("height", render_height as i64);
    if render_min_height > 0.0 && render_min_height < render_height {
        output.set_attr("min_height", render_min_height as i64);
    }
}

relation_feature_handler!(Buildings);
