//! Port of `util/ZOrder.java`: boolean tag helpers and the draw-order computation. The z-order is used as a sort key:
//! features are written to a tile in ascending order, so a higher value is drawn on top.

use planetiler_core::reader::source_feature::SourceFeature;
use planetiler_core::util::parse;

const Z_STEP: i32 = 14;

fn string(f: &dyn SourceFeature, key: &str) -> String {
    f.get_string(key).unwrap_or_default()
}

/// `tunnel=yes|building_passage` or `covered=yes`, as the schema defines it (so culverts are not tunnels).
pub fn is_tunnel(f: &dyn SourceFeature) -> bool {
    matches!(string(f, "tunnel").as_str(), "yes" | "building_passage") || string(f, "covered") == "yes"
}

pub fn is_bridge(f: &dyn SourceFeature) -> bool {
    matches!(
        string(f, "bridge").as_str(),
        "yes" | "viaduct" | "boardwalk" | "cantilever" | "covered" | "low_water_crossing" | "movable" | "trestle"
    )
}

pub fn is_oneway(f: &dyn SourceFeature) -> bool {
    matches!(string(f, "oneway").as_str(), "yes" | "1" | "true" | "-1")
}

pub fn is_reverse_oneway(f: &dyn SourceFeature) -> bool {
    string(f, "oneway") == "-1"
}

/// Numeric `layer` tag clamped to [-7, 7], defaulting to 0.
pub fn layer(f: &dyn SourceFeature) -> i32 {
    f.get_tag("layer").and_then(parse::parse_int_or_null).map_or(0, |layer| layer.clamp(-7, 7))
}

/// The integer draw order: a bridge raises it, a tunnel lowers it, the `layer` tag scales it, and a per-class rank is
/// added on top.
pub fn z_order(f: &dyn SourceFeature, is_rail: bool, ignore_bridge: bool) -> i32 {
    let mut z = 0;
    if !ignore_bridge && is_bridge(f) {
        z += Z_STEP;
    } else if is_tunnel(f) {
        z -= Z_STEP;
    }
    z + layer(f) * Z_STEP + class_rank(f, is_rail)
}

fn class_rank(f: &dyn SourceFeature, is_rail: bool) -> i32 {
    if is_rail {
        match string(f, "railway").as_str() {
            // Carto sorts every railway above all roads and treats narrow_gauge like rail, demoting only the
            // spur/siding/yard variants
            "rail" | "narrow_gauge" => return if f.has_tag("service") { 12 } else { 13 },
            "subway" | "light_rail" | "tram" | "funicular" | "monorail" => return 11,
            _ => {}
        }
    }
    match string(f, "highway").as_str() {
        "motorway" => 10,
        "trunk" => 9,
        "primary" => 8,
        "secondary" => 7,
        "tertiary" => 6,
        "unclassified" | "residential" | "road" | "motorway_link" | "trunk_link" | "primary_link"
        | "secondary_link" | "tertiary_link" | "busway" | "bus_guideway" => 5,
        "living_street" | "pedestrian" => 4,
        "service" => 3,
        "footway" | "bridleway" | "cycleway" | "path" | "track" => 2,
        "steps" | "platform" => 1,
        _ => 0,
    }
}
