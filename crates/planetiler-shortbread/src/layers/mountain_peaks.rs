//! Port of `layers/MountainPeaks.java`. EXPERIMENT `mountain_peaks`: the `mountain_peaks` point layer, which Shortbread
//! 1.0/1.1 does not have (see shortbread-docs #137).
//!
//! Follows OpenStreetMap Carto: peaks, volcanoes, saddles and mountain passes mapped as nodes, at the map scale where
//! Carto draws them (z10 for peaks and volcanoes, z14 for saddles and passes). `ele` is only emitted when the tag is a
//! plain number of meters, rounded to whole meters, and higher peaks come first.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;

pub const LAYER: &str = "mountain_peaks";

const NATURAL_KINDS: [&str; 3] = ["peak", "volcano", "saddle"];

named_layer!(MountainPeaks);

/// The elevation in whole meters, or `None` unless the tag is a plain number (`-?\d{1,4}(\.\d+)?`), rounded half away
/// from zero like PostgreSQL's `ROUND` in OpenStreetMap Carto.
fn elevation(value: &str) -> Option<i32> {
    let (negative, digits) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let (integer, fraction) = match digits.split_once('.') {
        Some((integer, fraction)) => (integer, Some(fraction)),
        None => (digits, None),
    };
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if integer.len() > 4 || !all_digits(integer) || fraction.is_some_and(|f| !all_digits(f)) {
        return None;
    }
    let round_up = fraction.is_some_and(|f| f.as_bytes()[0] >= b'5');
    let magnitude = integer.parse::<i32>().ok()? + i32::from(round_up);
    Some(if negative { -magnitude } else { magnitude })
}

impl FeatureProcessor for MountainPeaks {
    fn filter(&self) -> Expression {
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::or([
                expression::match_any("natural", NATURAL_KINDS),
                expression::match_any("mountain_pass", ["yes"]),
            ]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        if !f.is_point() {
            return;
        }
        // natural first, as Carto gives natural=saddle priority over mountain_pass=yes on the same node
        let natural = f.get_string("natural");
        let kind = natural.as_deref().filter(|n| NATURAL_KINDS.contains(n)).unwrap_or("mountain_pass");
        let ele = f.get_string("ele").and_then(|v| elevation(&v));
        let feature = features
            .point(LAYER)
            .set_min_zoom(if matches!(kind, "peak" | "volcano") { 10 } else { 14 })
            .set_max_zoom(14)
            .set_attr("kind", kind)
            // higher first; peaks without a usable elevation last
            .set_sort_key_descending(ele.map_or(0, |e| e.clamp(-1_000, 9_999) + 1_001));
        if let Some(ele) = ele {
            feature.set_attr("ele", ele);
        }
        self.set_names(feature, f);
    }
}

feature_handler!(MountainPeaks);
