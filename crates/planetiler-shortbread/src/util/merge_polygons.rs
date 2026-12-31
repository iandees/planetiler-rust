//! Port of `util/MergePolygons.java`: a layer post-processor that merges overlapping/touching polygons sharing
//! identical attributes and drops merged polygons smaller than `min_area` square tile pixels (`min_area_at_max_zoom`
//! at `maxzoom`, where clients overzoom into the tile).
//!
//! It also drops any non-polygonal feature first, at every zoom: a thin polygon can snap to a degenerate ring that is
//! typed as a linestring, which would break a polygon-only layer such as `ocean`.

use planetiler_core::feature_merge;
use planetiler_core::forwarding_profile::{Handler, LayerPostProcessor};
use planetiler_core::geo::geometry_exception::GeometryResult;
use planetiler_core::geo::geometry_type::GeometryType;
use planetiler_core::vector_tile::Feature;

pub struct MergePolygons {
    layer: &'static str,
    min_area: f64,
    min_area_at_max_zoom: f64,
    maxzoom: u32,
}

impl MergePolygons {
    pub fn new(layer: &'static str, min_area: f64, min_area_at_max_zoom: f64, maxzoom: u32) -> MergePolygons {
        MergePolygons { layer, min_area, min_area_at_max_zoom, maxzoom }
    }
}

impl LayerPostProcessor for MergePolygons {
    fn post_process(&self, zoom: u32, items: &mut Vec<Feature>) -> GeometryResult<()> {
        let polygons = items.iter().filter(|f| f.geometry.geom_type() == GeometryType::Polygon).cloned().collect();
        let min_area = if zoom >= self.maxzoom { self.min_area_at_max_zoom } else { self.min_area };
        *items = feature_merge::merge_overlapping_polygons(polygons, min_area)?;
        Ok(())
    }
}

impl Handler for MergePolygons {
    fn name(&self) -> Option<&str> {
        Some(self.layer)
    }

    fn as_layer_post_processor(&self) -> Option<&dyn LayerPostProcessor> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use planetiler_core::geo::test_utils::{new_line_string, new_polygon};
    use planetiler_core::value::Tags;
    use planetiler_core::vector_tile::encode_geometry;

    use super::*;

    const MAX_ZOOM: u32 = 14;
    // Planetiler's own max-zoom threshold: a 1/16 tile pixel length, squared into an area
    const MIN_AREA_AT_MAX_ZOOM: f64 = (256.0 / 4096.0) * (256.0 / 4096.0);

    fn square(size: f64) -> Feature {
        let polygon = new_polygon(&[0.0, 0.0, size, 0.0, size, size, 0.0, size, 0.0, 0.0]);
        Feature::new("ocean", 1, encode_geometry(&polygon.into()), Tags::default())
    }

    fn line() -> Feature {
        let line = new_line_string(&[0.0, 0.0, 100.0, 100.0]);
        Feature::new("ocean", 2, encode_geometry(&line.into()), Tags::default())
    }

    fn merge(zoom: u32, mut items: Vec<Feature>) -> Vec<Feature> {
        MergePolygons::new("ocean", 1.0, MIN_AREA_AT_MAX_ZOOM, MAX_ZOOM).post_process(zoom, &mut items).unwrap();
        items
    }

    #[test]
    fn drops_non_polygonal_features() {
        for zoom in [0, MAX_ZOOM] {
            let result = merge(zoom, vec![square(100.0), line()]);
            assert_eq!(1, result.len());
            assert_eq!(GeometryType::Polygon, result[0].geometry.geom_type());
        }
    }

    #[test]
    fn drops_sub_pixel_polygons_below_max_zoom() {
        assert!(merge(MAX_ZOOM - 1, vec![square(0.5)]).is_empty());
    }

    #[test]
    fn keeps_sub_pixel_polygons_at_max_zoom() {
        assert_eq!(1, merge(MAX_ZOOM, vec![square(0.5)]).len());
    }
}
