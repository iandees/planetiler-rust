//! Port of `util/Access.java`: the Shortbread 1.1 access attributes (`motorcar`, `bicycle`, `foot`, `horse`) of the
//! `streets` layer.
//!
//! Each attribute takes the value of the first tag in its priority chain whose value is one of the recognized access
//! values, normalized to `yes` / `limited` / `no`. Unrecognized values are ignored, so a more specific tag with an
//! exotic value falls through to the next tag in the chain. Shortbread 1.0 has no such mapping.

use planetiler_core::reader::source_feature::SourceFeature;

/// Zoom from which Shortbread 1.1 makes the access attributes available.
pub const MINZOOM: u32 = 13;

/// Output attribute name and the OSM tags consulted for it, most specific first, in the order the schema lists them.
pub const ATTRIBUTES: [(&str, &[&str]); 4] = [
    ("motorcar", &["motorcar", "motor_vehicle", "vehicle", "access"]),
    ("bicycle", &["bicycle", "vehicle", "access"]),
    ("foot", &["foot", "access"]),
    ("horse", &["horse", "access"]),
];

fn normalize(value: &str) -> Option<&'static str> {
    match value {
        "yes" | "designated" | "permissive" => Some("yes"),
        "customers" | "destination" | "agricultural" | "forestry" | "delivery" | "discouraged" | "permit" => {
            Some("limited")
        }
        "dismount" | "military" | "private" | "no" => Some("no"),
        _ => None,
    }
}

/// The normalized access value from the first tag in `chain` that carries a recognized one.
pub fn of(feature: &dyn SourceFeature, chain: &[&str]) -> Option<&'static str> {
    chain.iter().find_map(|tag| feature.get_string(tag).and_then(|value| normalize(&value)))
}
