//! Port of `layers/StreetLabels.java`: the `street_labels` line layer and the `street_labels_points` layer
//! (`highway=motorway_junction` nodes).
//!
//! This carries named/ref'd highways *and* railways. The `ref` tag is split on `;` into a multi-line string, with
//! `ref_rows`/`ref_cols` giving the shield grid dimensions.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;
use crate::util::{attrs, geo, z_order};

pub const LABELS: &str = "street_labels";
pub const POINTS: &str = "street_labels_points";

// railways labelled in street_labels (z10+ per the spec), matching the rail kinds in the streets layer
const RAILWAY_LABELS: [&str; 7] = ["rail", "narrow_gauge", "light_rail", "tram", "subway", "funicular", "monorail"];

/// Every `highway` value this layer emits: the kinds [`label_min_zoom`] gives a zoom to, plus `motorway_junction`.
const LABELLED_HIGHWAYS: [&str; 23] = [
    "motorway",
    "trunk",
    "primary",
    "secondary",
    "tertiary",
    "motorway_link",
    "trunk_link",
    "primary_link",
    "secondary_link",
    "tertiary_link",
    "unclassified",
    "residential",
    "busway",
    "bus_guideway",
    "living_street",
    "pedestrian",
    "track",
    "service",
    "footway",
    "steps",
    "path",
    "cycleway",
    "motorway_junction",
];

named_layer!(StreetLabels);

fn label_min_zoom(highway: &str) -> Option<u32> {
    match highway {
        "motorway" => Some(10),
        "trunk" | "primary" => Some(12),
        "secondary" | "tertiary" => Some(13),
        "motorway_link" | "trunk_link" | "primary_link" | "secondary_link" => Some(13),
        "tertiary_link" | "unclassified" | "residential" | "busway" | "bus_guideway" | "living_street"
        | "pedestrian" | "track" | "service" | "footway" | "steps" | "path" | "cycleway" => Some(14),
        _ => None,
    }
}

impl FeatureProcessor for StreetLabels {
    fn filter(&self) -> Expression {
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::or([
                expression::match_any("highway", LABELLED_HIGHWAYS),
                expression::match_any("railway", RAILWAY_LABELS),
                expression::match_any("aeroway", ["runway", "taxiway"]),
            ]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        let highway = f.get_string("highway").unwrap_or_default();
        let highway = highway.as_str();

        if f.is_point() {
            if highway == "motorway_junction" {
                let feature = features.point(POINTS).set_zoom_range(12, 14).set_attr("kind", highway);
                attrs::set_if_present(feature, "ref", f.get_string("ref"));
                self.set_names(feature, f);
            }
            return;
        }

        if !f.can_be_line() || geo::area_yes_multi_boundary(f) {
            return;
        }

        let railway = f.get_string("railway").unwrap_or_default();
        let aeroway = f.get_string("aeroway").unwrap_or_default();
        // Unlike the streets layer, a way that is both a road and a railway gets only one label: it has one name, and
        // two label features would draw it twice. A highway value the schema does not label falls through to the other
        // tags.
        let (kind, min_zoom, rail) = if let Some(min_zoom) = label_min_zoom(highway) {
            (highway, min_zoom, false)
        } else if RAILWAY_LABELS.contains(&railway.as_str()) {
            (railway.as_str(), 10, true)
        } else if aeroway == "runway" {
            (aeroway.as_str(), 11, false)
        } else if aeroway == "taxiway" {
            (aeroway.as_str(), 13, false)
        } else {
            return;
        };

        let reference = f.get_string("ref").unwrap_or_default();
        let refs: Vec<&str> = reference.split(';').filter(|r| !r.is_empty()).collect();
        if !f.has_tag("name") && refs.is_empty() {
            return;
        }

        let feature = features
            .line(LABELS)
            .set_min_zoom(min_zoom)
            .set_max_zoom(14)
            .set_min_pixel_size(0.0)
            .set_sort_key(z_order::z_order(f, rail, true))
            .set_attr("kind", kind)
            .set_attr("tunnel", z_order::is_tunnel(f));
        if !refs.is_empty() {
            feature.set_attr("ref", refs.join("\n"));
            feature.set_attr("ref_rows", refs.len() as i64);
            // in UTF-16 code units, like Java's String.length
            feature.set_attr("ref_cols", refs.iter().map(|r| r.encode_utf16().count()).max().unwrap_or(0) as i64);
        }
        self.set_names(feature, f);
    }
}

feature_handler!(StreetLabels);
