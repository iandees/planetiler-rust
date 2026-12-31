//! Port of `layers/Streets.java`: the `streets` line layer plus the `street_polygons` / `streets_polygons_labels` area
//! layers.
//!
//! The schema makes a street's attributes available in tiers, each from its own zoom: `kind`/`rail` from the feature's
//! minimum zoom, the mid-tier attributes from z11, and `oneway(_reverse)` from z14. Access attributes follow the schema
//! version: raw `bicycle`/`horse` from z14 in 1.0, normalized `motorcar`/`bicycle`/`foot`/`horse` from z13 in 1.1.
//! Boolean attributes default to `false` in the schema, so they are only written when true.
//!
//! EXPERIMENT `early_attributes` (shortbread-docs #184): `link` and `service` are emitted from the feature's own minimum
//! zoom instead of z11, and in 1.0 `bicycle`/`horse` from z13.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::experiment::Experiment;
use crate::shortbread::OSM_SOURCE;
use crate::util::{access, attrs, geo, z_order};

pub const STREETS: &str = "streets";
pub const POLYGONS: &str = "street_polygons";
pub const POLYGON_LABELS: &str = "streets_polygons_labels";

const MED_TIER_MINZOOM: u32 = 11;
const FULL_TIER_MINZOOM: u32 = 14;
// with early_attributes: 1.0 bicycle/horse from the zoom where paths enter the layer
const EARLY_ACCESS_MINZOOM: u32 = 13;
// with early_attributes: the earliest zoom the proposal allows for `service`, where service railways enter the layer
const EARLY_SERVICE_MINZOOM: u32 = 10;

named_layer!(Streets);

/// A `kind` value together with the minimum zoom the schema gives it.
type Kind<'a> = Option<(&'a str, u32)>;

fn highway_kind(highway: &str) -> Kind<'_> {
    match highway {
        "motorway" | "motorway_link" => Some(("motorway", 5)),
        "trunk" | "trunk_link" => Some(("trunk", 6)),
        "primary" | "primary_link" => Some(("primary", 8)),
        "secondary" | "secondary_link" => Some(("secondary", 9)),
        "tertiary" | "tertiary_link" => Some(("tertiary", 10)),
        "unclassified" | "residential" | "bus_guideway" | "busway" => Some((highway, 12)),
        "living_street" | "pedestrian" | "track" | "service" | "footway" | "steps" | "path" | "cycleway" => {
            Some((highway, 13))
        }
        _ => None,
    }
}

fn railway_kind<'a>(railway: &'a str, service: &str) -> Kind<'a> {
    match railway {
        // spec: rail and narrow_gauge from z8, or z10 when the way carries a service tag (siding, spur, yard)
        "rail" | "narrow_gauge" => Some((railway, if service.is_empty() { 8 } else { 10 })),
        "light_rail" | "tram" | "subway" | "funicular" | "monorail" => Some((railway, 10)),
        _ => None,
    }
}

fn aeroway_kind(aeroway: &str) -> Kind<'_> {
    match aeroway {
        "runway" => Some(("runway", 11)),
        "taxiway" => Some(("taxiway", 13)),
        _ => None,
    }
}

impl FeatureProcessor for Streets {
    fn filter(&self) -> Expression {
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::or([
                expression::match_field("highway"),
                expression::match_field("railway"),
                expression::match_field("aeroway"),
                expression::match_field("area:aeroway"),
            ]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        let area_linear = geo::area_yes_multi_boundary(f);
        if !area_linear && f.can_be_line() && (f.has_tag("highway") || f.has_tag("railway") || f.has_tag("aeroway")) {
            self.process_street(f, features);
        }
        if area_linear && geo::is_area(f) && (f.has_tag("highway") || f.has_tag("area:aeroway")) {
            self.process_street_polygon(f, features);
        }
    }
}

impl Streets {
    fn process_street(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        let tag = |key| f.get_string(key).unwrap_or_default();
        let (highway, railway, aeroway, service) = (tag("highway"), tag("railway"), tag("aeroway"), tag("service"));

        // A way can carry several of these tags at once (a tram embedded in a service road is both a street and a
        // railway), but the schema gives each feature a single `kind`. OpenStreetMap Carto draws such a way twice, so
        // emit one feature per identity rather than letting one win.
        self.emit_street(f, features, highway_kind(&highway), true, false);
        self.emit_street(f, features, railway_kind(&railway, &service), false, true);
        self.emit_street(f, features, aeroway_kind(&aeroway), false, false);
    }

    /// Emits one `streets` feature for a single identity of the way. Only the road identity (`is_highway`) carries
    /// `link` and the access attributes: those describe the road, not a railway sharing its geometry.
    fn emit_street(
        &self,
        f: &dyn SourceFeature,
        features: &mut FeatureCollector<'_>,
        kind: Kind<'_>,
        is_highway: bool,
        rail: bool,
    ) {
        let Some((kind, min_zoom)) = kind else { return };
        let service = f.get_string("service");
        let link = is_highway
            && matches!(
                f.get_string("highway").as_deref(),
                Some("motorway_link" | "trunk_link" | "primary_link" | "secondary_link" | "tertiary_link")
            );
        let oneway = !rail && z_order::is_oneway(f);
        let oneway_reverse = !rail && z_order::is_reverse_oneway(f);
        let early = self.options.has(Experiment::EarlyAttributes);
        // link and service identify the feature: with early_attributes they arrive with it rather than at z11
        let identifying_min_zoom = if early { min_zoom.min(MED_TIER_MINZOOM) } else { MED_TIER_MINZOOM };
        // `service` is floored at z10, the zoom the proposal specifies: a motorway carrying a service tag would
        // otherwise expose it from z5
        let service_min_zoom =
            if early { min_zoom.clamp(EARLY_SERVICE_MINZOOM, MED_TIER_MINZOOM) } else { MED_TIER_MINZOOM };

        let feature = features
            .line(STREETS)
            .set_min_zoom(min_zoom)
            .set_max_zoom(14)
            .set_min_pixel_size(0.0)
            .set_sort_key(z_order::z_order(f, rail, false))
            .set_attr("kind", kind);
        attrs::set_if_true(feature, "rail", rail, min_zoom);

        // mid tier (z11+)
        attrs::set_if_true(feature, "link", link, identifying_min_zoom);
        attrs::set_if_true(feature, "tunnel", z_order::is_tunnel(f), MED_TIER_MINZOOM);
        attrs::set_if_true(feature, "bridge", z_order::is_bridge(f), MED_TIER_MINZOOM);
        // the schema defines surface as the raw value of the OSM tag
        attrs::set_if_present_from(feature, "surface", f.get_string("surface"), MED_TIER_MINZOOM);
        attrs::set_if_present_from(feature, "tracktype", f.get_string("tracktype"), MED_TIER_MINZOOM);
        attrs::set_if_present_from(feature, "service", service, service_min_zoom);

        // full tier (z14)
        attrs::set_if_true(feature, "oneway", oneway, FULL_TIER_MINZOOM);
        attrs::set_if_true(feature, "oneway_reverse", oneway_reverse, FULL_TIER_MINZOOM);

        if !is_highway {
            return;
        }
        if self.options.v11 {
            // 1.1: motorcar/bicycle/foot/horse, normalized to yes/limited/no, from z13
            for (attribute, chain) in access::ATTRIBUTES {
                attrs::set_if_present_from(feature, attribute, access::of(f, chain), access::MINZOOM);
            }
        } else {
            // 1.0: the raw bicycle/horse tag values, from z14 (z13 with early_attributes)
            let min_zoom = if early { EARLY_ACCESS_MINZOOM } else { FULL_TIER_MINZOOM };
            attrs::set_if_present_from(feature, "bicycle", f.get_string("bicycle"), min_zoom);
            attrs::set_if_present_from(feature, "horse", f.get_string("horse"), min_zoom);
        }
    }

    fn process_street_polygon(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        let highway = f.get_string("highway").unwrap_or_default();
        let area_aeroway = f.get_string("area:aeroway").unwrap_or_default();
        let (kind, min_zoom) = match (highway.as_str(), area_aeroway.as_str()) {
            (kind @ ("pedestrian" | "service"), _) => (kind, 14),
            (_, kind @ "runway") => (kind, 11),
            (_, kind @ "taxiway") => (kind, 13),
            _ => return,
        };

        // rail is always false here, the schema default, so it is not written
        let feature = features
            .polygon(POLYGONS)
            .set_min_zoom(min_zoom)
            .set_max_zoom(14)
            .set_min_pixel_size(0.0)
            .set_sort_key(z_order::z_order(f, false, false))
            .set_attr("kind", kind);
        attrs::set_if_true(feature, "tunnel", z_order::is_tunnel(f), min_zoom);
        attrs::set_if_true(feature, "bridge", z_order::is_bridge(f), min_zoom);
        attrs::set_if_present(feature, "surface", f.get_string("surface"));
        attrs::set_if_present(feature, "service", f.get_string("service"));

        // only named polygons get a label
        if f.has_tag("name") {
            let label = features.point_on_surface(POLYGON_LABELS).set_zoom_range(14, 14).set_attr("kind", kind);
            self.set_names(label, f);
        }
    }
}

feature_handler!(Streets);
