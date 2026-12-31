//! Port of `util/Attrs.java`: writes an output attribute only when it carries information.
//!
//! Shortbread gives most attributes a default (an empty string, or `false` for the booleans), and a value equal to the
//! default is left out rather than written, so tiles do not carry it on every feature.

use planetiler_core::feature_collector::Feature;
use planetiler_core::reader::source_feature::SourceFeature;

/// Writes `value` unless it is missing or empty.
pub fn set_if_present(feature: &mut Feature<'_>, key: &str, value: Option<impl AsRef<str>>) {
    if let Some(value) = value.as_ref().map(AsRef::as_ref).filter(|v| !v.is_empty()) {
        feature.set_attr(key, value);
    }
}

/// Writes `value` from `minzoom` upwards, unless it is missing or empty.
pub fn set_if_present_from(feature: &mut Feature<'_>, key: &str, value: Option<impl AsRef<str>>, minzoom: u32) {
    if let Some(value) = value.as_ref().map(AsRef::as_ref).filter(|v| !v.is_empty()) {
        feature.set_attr_with_minzoom(key, value, minzoom);
    }
}

/// Writes a boolean attribute only when it is true, since the schema's default for these is false.
pub fn set_if_true(feature: &mut Feature<'_>, key: &str, value: bool, minzoom: u32) {
    if value {
        feature.set_attr_with_minzoom(key, true, minzoom);
    }
}

/// Writes `key` as `true` when the source feature carries it as `yes`.
pub fn set_if_yes(feature: &mut Feature<'_>, source: &dyn SourceFeature, key: &str) {
    if source.has_tag_str(key, "yes") {
        feature.set_attr(key, true);
    }
}
