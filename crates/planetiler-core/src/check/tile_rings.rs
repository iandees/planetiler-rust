//! Port of `check/TileRings.java`: utilities for looking at the rings of a vector tile polygon the way a renderer
//! does.

use geo_types::{LineString, Polygon};

/// Returns the rings of `polygons` in the order they are stored in the tile.
pub(super) fn rings_of(polygons: &[Polygon<f64>]) -> Vec<LineString<f64>> {
    polygons.iter().flat_map(|p| std::iter::once(p.exterior()).chain(p.interiors())).cloned().collect()
}

/// Returns the area of the closed `ring` in tile coordinates (y down): positive for exterior rings and negative for
/// holes in the vector tile spec.
pub(super) fn signed_area(ring: &LineString<f64>) -> f64 {
    let Some(&origin) = ring.0.first() else { return 0.0 };
    let twice: f64 = ring
        .0
        .windows(2)
        .map(|w| (w[0].x - origin.x) * (w[1].y - origin.y) - (w[1].x - origin.x) * (w[0].y - origin.y))
        .sum();
    twice / 2.0
}

/// Groups `rings` into polygons the way MapLibre does: the first ring with a non-zero area decides which winding
/// order is exterior, and rings with zero area are dropped.
pub(super) fn group_into_polygons(rings: &[LineString<f64>]) -> Vec<Polygon<f64>> {
    let mut polygons: Vec<(LineString<f64>, Vec<LineString<f64>>)> = Vec::new();
    let mut exterior_is_positive = None;
    for ring in rings {
        let area = signed_area(ring);
        if area == 0.0 {
            continue;
        }
        if (area > 0.0) == *exterior_is_positive.get_or_insert(area > 0.0) {
            polygons.push((ring.clone(), Vec::new()));
        } else if let Some((_, holes)) = polygons.last_mut() {
            holes.push(ring.clone());
        }
    }
    polygons.into_iter().map(|(shell, holes)| Polygon::new(shell, holes)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring(coords: &[(f64, f64)]) -> LineString<f64> {
        coords.to_vec().into()
    }

    #[test]
    fn test_group_into_polygons_like_map_libre() {
        let no_area = ring(&[(0.0, 0.0), (1.0, 1.0), (2.0, 2.0), (0.0, 0.0)]);
        let exterior = ring(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)]);
        let hole = ring(&[(2.0, 2.0), (2.0, 4.0), (4.0, 4.0), (4.0, 2.0), (2.0, 2.0)]);
        assert_eq!([100.0, -4.0, 0.0], [signed_area(&exterior), signed_area(&hole), signed_area(&no_area).abs()]);

        let rings = [no_area.clone(), exterior.clone(), hole.clone(), no_area, exterior.clone()];
        let polygons = group_into_polygons(&rings);
        assert_eq!(vec![exterior.clone(), hole.clone(), exterior.clone()], rings_of(&polygons));
        assert_eq!(2, polygons.len());

        // the first ring decides which winding is exterior
        assert_eq!(2, group_into_polygons(&[hole.clone(), exterior, hole]).len());
    }
}
