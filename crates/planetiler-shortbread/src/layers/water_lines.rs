//! Port of `layers/WaterLines.java`: the `water_lines` layer (and `water_lines_labels`): rivers, canals, streams,
//! drains and ditches as lines. Rivers and canals use a length-based minimum zoom.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::Feature;
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;
use crate::util::{attrs, geo, z_order, zooms};

pub const LAYER: &str = "water_lines";
pub const LABELS: &str = "water_lines_labels";

named_layer!(WaterLines);

impl FeatureProcessor for WaterLines {
    fn filter(&self) -> Expression {
        expression::and([expression::match_source(OSM_SOURCE), expression::match_field("waterway")])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        // A closed way is still a waterway line: a ring-shaped ditch, moat or canal is only an area when it says so,
        // the same rule Streets applies and the one OpenStreetMap Carto follows.
        if !f.can_be_line() || geo::area_yes_multi_boundary(f) {
            return;
        }
        let kind = f.get_string("waterway").unwrap_or_default();
        let (min_zoom, label_min_zoom) = match kind.as_str() {
            "river" | "canal" => {
                let by_length = i64::from(zooms::zmin_for_length(0.25, geo::world_length(f)));
                // spec: river/canal labels from z12
                (by_length.max(9), by_length.max(12))
            }
            // drain is new in Shortbread 1.1; 1.0 defines no such kind
            "drain" if !self.options.v11 => return,
            "stream" | "drain" | "ditch" => (14, 14),
            _ => return,
        };

        let tunnel = z_order::is_tunnel(f);
        let bridge = z_order::is_bridge(f);
        let sort_key = z_order::layer(f);

        if min_zoom <= 14 {
            let line = features
                .line(LAYER)
                .set_min_zoom(min_zoom as u32)
                .set_max_zoom(14)
                .set_min_pixel_size(0.0)
                .set_attr("kind", kind.as_str())
                .set_sort_key(sort_key);
            set_tunnel_and_bridge(line, tunnel, bridge);
        }

        if f.has_tag("name") && label_min_zoom <= 14 {
            let label = features
                .line(LABELS)
                .set_min_zoom(label_min_zoom as u32)
                .set_max_zoom(14)
                .set_min_pixel_size(0.0)
                .set_attr("kind", kind.as_str())
                .set_sort_key(sort_key);
            set_tunnel_and_bridge(label, tunnel, bridge);
            self.set_names(label, f);
        }
    }
}

/// Writes tunnel and bridge only when true, since the schema's default for both is false.
fn set_tunnel_and_bridge(feature: &mut Feature<'_>, tunnel: bool, bridge: bool) {
    attrs::set_if_true(feature, "tunnel", tunnel, 0);
    attrs::set_if_true(feature, "bridge", bridge, 0);
}

feature_handler!(WaterLines);
