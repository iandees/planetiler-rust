//! Port of `util/Geo.java`: geometry helpers, including the area-vs-line decision. Planetiler's `can_be_polygon` treats
//! any closed way as a potential polygon regardless of the `area` tag, so the OSM area conventions are reproduced here.

use planetiler_core::geo::unit::Area;
use planetiler_core::reader::source_feature::SourceFeature;

/// Tags that force a closed way to be treated as an area: `area=yes`, `type=multipolygon|boundary`, or
/// `area:aeroway=runway|taxiway`.
pub fn area_yes_multi_boundary(f: &dyn SourceFeature) -> bool {
    f.has_tag_str("area", "yes")
        || f.has_tag_any("type", &["multipolygon", "boundary"])
        || f.has_tag_any("area:aeroway", &["runway", "taxiway"])
}

/// Whether a feature should be treated as an area (polygon by default unless tagged `area=no`).
pub fn is_area(f: &dyn SourceFeature) -> bool {
    f.can_be_polygon() && (area_yes_multi_boundary(f) || !f.has_tag_str("area", "no"))
}

/// Feature area as a fraction of the planet (Web-Mercator world units), or 0 on geometry errors.
pub fn world_area(f: &dyn SourceFeature) -> f64 {
    f.area().unwrap_or(0.0)
}

/// Feature length as a fraction of the planet circumference (Web-Mercator world units), or 0 on geometry errors.
pub fn world_length(f: &dyn SourceFeature) -> f64 {
    f.length().unwrap_or(0.0)
}

/// Approximate feature area in square meters.
pub fn area_square_meters(f: &dyn SourceFeature) -> f64 {
    f.area_in(Area::SquareMeter).unwrap_or(0.0)
}

/// Web-Mercator world area: a square whose side is the WGS84 equatorial circumference (in m²).
const MERCATOR_WORLD_AREA_M2: f64 = 40075016.6855785 * 40075016.6855785;

/// Feature area in the *Web-Mercator projection*, in square meters: the unit of Shortbread's `way_area`. Derived from
/// [`world_area`], so it is 0 on geometry errors (e.g. a multipolygon that cannot be assembled).
pub fn mercator_area_square_meters(f: &dyn SourceFeature) -> f64 {
    world_area(f) * MERCATOR_WORLD_AREA_M2
}
