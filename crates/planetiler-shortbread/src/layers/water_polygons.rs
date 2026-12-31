//! Port of `layers/WaterPolygons.java`: the `water_polygons` layer (and the interior label points of
//! `water_polygons_labels`): lakes, reservoirs, rivers, docks, canals and glaciers. The minimum zoom scales with the
//! polygon's on-screen area.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;
use planetiler_core::util::sort_key::SortKey;

use crate::shortbread::OSM_SOURCE;
use crate::util::{geo, z_order, zooms};

pub const LAYER: &str = "water_polygons";
pub const LABELS: &str = "water_polygons_labels";

named_layer!(WaterPolygons);

impl FeatureProcessor for WaterPolygons {
    fn filter(&self) -> Expression {
        // match the values the handler accepts: `match_field("natural")` would pull in every natural=tree node
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::or([
                expression::match_any("waterway", ["riverbank", "dock", "canal"]),
                expression::match_any("natural", ["water", "glacier"]),
                expression::match_any("landuse", ["reservoir", "basin"]),
            ]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        // water running underground is not drawn: the layer has no tunnel attribute a style could filter on
        if z_order::is_tunnel(f) || !geo::is_area(f) {
            return;
        }
        let tag = |key| f.get_string(key).unwrap_or_default();
        let (waterway, natural) = (tag("waterway"), tag("natural"));
        let (water, landuse) = (tag("water"), tag("landuse"));
        let is_river = (natural == "water" && water == "river") || waterway == "riverbank";

        let world_area = geo::world_area(f);
        if world_area <= 0.0 {
            // geometry that could not be assembled (e.g. a broken multipolygon): nothing to draw
            return;
        }
        // The polygon is rendered with a minimum pixel size of 1, so it only appears once it covers a square tile
        // pixel. Deriving the minimum zoom from that same threshold keeps water_polygons_labels in step with it.
        let by_area = i64::from(zooms::zmin_for_area(1.0, world_area));
        let (kind, min_zoom) = if landuse == "reservoir" || landuse == "basin" {
            (landuse.as_str(), by_area.max(4))
        } else if is_river {
            ("river", by_area.max(4))
        } else if natural == "water" || natural == "glacier" {
            (natural.as_str(), by_area.max(4))
        } else if waterway == "dock" || (waterway == "canal" && geo::area_yes_multi_boundary(f)) {
            // a closed `waterway=canal` way is a line unless it is explicitly tagged as an area
            (waterway.as_str(), by_area.max(10))
        } else {
            return;
        };

        // a water body that only reaches a full pixel beyond z14 still belongs in the maximum-zoom tile
        let min_zoom = min_zoom.min(14) as u32;
        let way_area = geo::mercator_area_square_meters(f); // spec: way_area is in m² (Mercator projection)
        let sort_key = SortKey::order_by_log_max_levels(way_area.max(1.0), 1.0, 1e14).get();
        // whole m², written as an integer: smaller than a double in the tile
        let way_area_m2 = way_area.round() as i64;

        features
            .polygon(LAYER)
            .set_min_zoom(min_zoom)
            .set_max_zoom(14)
            .set_min_pixel_size(1.0)
            .set_pixel_tolerance(0.25)
            .set_attr("kind", kind)
            .set_attr("way_area", way_area_m2)
            .set_sort_key_descending(sort_key);

        if f.has_tag("name") {
            let label = features
                .point_on_surface(LABELS)
                // spec: water_polygons_labels follows its polygon's (area-based) availability, not z14 only
                .set_min_zoom(min_zoom)
                .set_max_zoom(14)
                .set_attr("kind", kind)
                .set_attr("way_area", way_area_m2)
                .set_sort_key_descending(sort_key)
                // thin dense low/mid-zoom water labels: keep the largest per 64px grid cell; z12+ is left unthinned.
                // The buffer stays wide at every zoom, unlike place_labels: the interior point of a water body on the
                // edge of an extract can fall outside the tiles being written.
                .set_buffer_pixels(64.0)
                .set_point_label_grid_size_and_limit(11, 64.0, 1);
            self.set_names(label, f);
        }
    }
}

feature_handler!(WaterPolygons);
