//! Port of `util/Zooms.java`: the lowest zoom level at which a feature reaches the requested on-screen size in tile
//! pixels. Inputs are fractions of the whole planet in Web-Mercator world coordinates.

/// `min_square_pixels` is in tile pixels² of a 256px tile, `world_area` a fraction of the planet.
pub fn zmin_for_area(min_square_pixels: f64, world_area: f64) -> i32 {
    if world_area <= 0.0 {
        return i32::MAX;
    }
    ((min_square_pixels / (65536.0 * world_area)).ln() / (2.0 * std::f64::consts::LN_2)).floor() as i32
}

/// `min_length_pixels` is in tile pixels of a 256px tile, `world_length` a fraction of the planet circumference.
pub fn zmin_for_length(min_length_pixels: f64, world_length: f64) -> i32 {
    if world_length <= 0.0 {
        return i32::MAX;
    }
    ((min_length_pixels / (256.0 * world_length)).ln() / std::f64::consts::LN_2).floor() as i32
}
