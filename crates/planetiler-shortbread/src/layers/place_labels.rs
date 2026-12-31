//! Port of `layers/PlaceLabels.java`: the `place_labels` layer (zoom 4+). Each place type has a fixed minimum zoom and
//! a default population used when the `population` tag is missing; `capital=yes` / `capital=4` promote the kind to
//! `capital` / `state_capital` at zoom 4. Population drives the label priority.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;
use planetiler_core::util::parse;
use planetiler_core::util::sort_key::SortKey;
use planetiler_core::util::zoom_function::ZoomFunction;

use crate::experiment::Experiment;
use crate::shortbread::OSM_SOURCE;
use crate::util::geo;

pub const LAYER: &str = "place_labels";

/// Buffer of label points, in tile pixels (a 256px tile), so that a label crossing a tile edge has its point in every
/// tile it reaches, for renderers that draw one tile at a time. 40px covers half of the widest label (MapLibre wraps at
/// 10em) at font sizes up to 16px.
pub const LABEL_BUFFER_PIXELS: f64 = 40.0;

named_layer!(PlaceLabels);

impl FeatureProcessor for PlaceLabels {
    fn filter(&self) -> Expression {
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::match_any(
                "place",
                [
                    "city",
                    "town",
                    "village",
                    "hamlet",
                    "suburb",
                    "quarter",
                    "neighbourhood",
                    "isolated_dwelling",
                    "farm",
                    "island",
                    "locality",
                ],
            ),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if !f.has_tag("name") {
            return;
        }
        let place = f.get_string("place").unwrap_or_default();
        let place = place.as_str();
        // islands mapped as polygons (the common case for real islands) get an area-ranked label point
        if place == "island" && !f.is_point() && geo::is_area(f) {
            if self.options.has(Experiment::IslandLabels) {
                self.process_island_area(f, features);
            }
            return;
        }
        if !f.is_point() {
            return;
        }
        let (mut min_zoom, default_population) = match place {
            "city" => (6, 100_000),
            "town" => (7, 5_000),
            "village" => (10, 100),
            "hamlet" => (10, 50),
            "suburb" => (10, 1_000),
            "quarter" => (10, 500),
            "neighbourhood" => (10, 100),
            "isolated_dwelling" | "farm" => (10, 5),
            "locality" | "island" => (10, 0),
            _ => return,
        };

        let mut kind = place;
        if matches!(place, "city" | "town" | "village" | "hamlet") {
            if f.has_tag_str("capital", "yes") {
                min_zoom = 4;
                kind = "capital";
            } else if f.has_tag_str("capital", "4") {
                min_zoom = 4;
                kind = "state_capital";
            }
        }

        let population = f.get_tag("population").and_then(parse::parse_long_or_null).unwrap_or(default_population);

        let feature = features
            .point(LAYER)
            .set_min_zoom(min_zoom)
            .set_max_zoom(14)
            .set_attr("kind", kind)
            .set_attr("population", population)
            .set_sort_key_descending(SortKey::order_by_log_max_levels(population.max(1) as f64, 1.0, 1e9).get())
            // thin dense low/mid-zoom place labels: keep the most populous per 64px grid cell, like OpenMapTiles. z13+
            // is left unthinned. Where the grid runs, the buffer must be at least the grid size, so that adjacent tiles
            // keep the same places; above it, LABEL_BUFFER_PIXELS is enough
            .set_buffer_pixels(LABEL_BUFFER_PIXELS)
            .set_buffer_pixel_overrides(Some(ZoomFunction::max_zoom(12, 64.0)))
            .set_point_label_grid_size_and_limit(12, 64.0, 2);
        self.set_names(feature, f);
    }
}

impl PlaceLabels {
    fn process_island_area(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if geo::world_area(f) <= 0.0 {
            return; // broken/degenerate polygon: no usable label point
        }
        let area_m2 = geo::area_square_meters(f);
        // big islands appear earlier, mirroring the OpenMapTiles place/island area ranks
        let min_zoom = if area_m2 >= 160_000_000.0 {
            8
        } else if area_m2 >= 40_000_000.0 {
            9
        } else {
            10
        };
        let label = features
            .point_on_surface(LAYER)
            .set_min_zoom(min_zoom)
            .set_max_zoom(14)
            .set_buffer_pixels(LABEL_BUFFER_PIXELS)
            .set_attr("kind", "island")
            .set_attr("population", 0_i64)
            .set_sort_key_descending(SortKey::order_by_log_max_levels(area_m2.max(1.0), 1.0, 1e14).get());
        self.set_names(label, f);
    }
}

feature_handler!(PlaceLabels);
