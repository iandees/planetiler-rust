//! Port of `util/MergeLines.java`: a layer post-processor that merges connected line segments sharing identical
//! attributes, so that short fragments do not survive as separate features at low zoom.
//!
//! Connected lines are joined at every zoom, but geometry is only *dropped* below `maxzoom`: those tiles are the base
//! for overzooming. Merged lines are still simplified there, with `tolerance_at_max_zoom`: joining two lines turns
//! their endpoints into interior vertices, which simplifying again with the same tolerance can remove.
//!
//! Below `maxzoom`, merged lines, stubs and loops under half a tile pixel are dropped and the result is simplified
//! with a coarser 0.1 px tolerance.

use planetiler_core::feature_merge;
use planetiler_core::forwarding_profile::{Handler, LayerPostProcessor};
use planetiler_core::geo::geometry_exception::GeometryResult;
use planetiler_core::vector_tile::Feature;

pub struct MergeLines {
    layer: &'static str,
    tolerance_at_max_zoom: f64,
    maxzoom: u32,
}

impl MergeLines {
    /// `tolerance_at_max_zoom` is in tile pixels.
    pub fn new(layer: &'static str, tolerance_at_max_zoom: f64, maxzoom: u32) -> MergeLines {
        MergeLines { layer, tolerance_at_max_zoom, maxzoom }
    }
}

impl LayerPostProcessor for MergeLines {
    fn post_process(&self, zoom: u32, items: &mut Vec<Feature>) -> GeometryResult<()> {
        let (min_length, tolerance) = if zoom >= self.maxzoom { (0.0, self.tolerance_at_max_zoom) } else { (0.5, 0.1) };
        *items = feature_merge::merge_line_strings(std::mem::take(items), min_length, tolerance, 4.0);
        Ok(())
    }
}

impl Handler for MergeLines {
    fn name(&self) -> Option<&str> {
        Some(self.layer)
    }

    fn as_layer_post_processor(&self) -> Option<&dyn LayerPostProcessor> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use geo::CoordsIter;
    use planetiler_core::geo::test_utils::new_line_string;
    use planetiler_core::tags;
    use planetiler_core::vector_tile::encode_geometry;

    use super::*;

    const MAX_ZOOM: u32 = 14;
    // Planetiler's own max-zoom tolerance: 1/16 tile pixel, one unit of the 4096-unit tile grid
    const TOLERANCE_AT_MAX_ZOOM: f64 = 256.0 / 4096.0;

    fn feature(id: i64, coords: &[f64]) -> Feature {
        Feature::new("streets", id, encode_geometry(&new_line_string(coords).into()), tags! {"kind" => "residential"})
    }

    fn merge(zoom: u32, mut items: Vec<Feature>) -> Vec<Feature> {
        MergeLines::new("streets", TOLERANCE_AT_MAX_ZOOM, MAX_ZOOM).post_process(zoom, &mut items).unwrap();
        items
    }

    fn point_count(feature: &Feature) -> usize {
        feature.geometry.decode().unwrap().coords_count()
    }

    // a third of a tile pixel, below the half-pixel minimum length
    #[test]
    fn drops_short_lines_below_max_zoom() {
        assert!(merge(MAX_ZOOM - 1, vec![feature(1, &[0.0, 0.0, 0.3, 0.0])]).is_empty());
    }

    #[test]
    fn keeps_short_lines_at_max_zoom() {
        assert_eq!(1, merge(MAX_ZOOM, vec![feature(1, &[0.0, 0.0, 0.3, 0.0])]).len());
    }

    #[test]
    fn merges_connected_lines_at_every_zoom() {
        let items = vec![feature(1, &[0.0, 0.0, 10.0, 0.0]), feature(2, &[10.0, 0.0, 20.0, 0.0])];
        assert_eq!(1, merge(MAX_ZOOM - 1, items.clone()).len());
        assert_eq!(1, merge(MAX_ZOOM, items).len());
    }

    #[test]
    fn drops_redundant_points_at_every_zoom() {
        let collinear = feature(1, &[0.0, 0.0, 10.0, 0.0, 20.0, 0.0]);
        assert_eq!(2, point_count(&merge(MAX_ZOOM - 1, vec![collinear.clone()])[0]));
        assert_eq!(2, point_count(&merge(MAX_ZOOM, vec![collinear])[0]));
    }

    #[test]
    fn keeps_real_detail_at_max_zoom() {
        let bent = feature(1, &[0.0, 0.0, 10.0, 0.25, 20.0, 0.0]);
        assert_eq!(3, point_count(&merge(MAX_ZOOM, vec![bent])[0]));
    }
}
