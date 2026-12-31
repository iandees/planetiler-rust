//! Port of `layers/PublicTransport.java`: the `public_transport` layer (zoom 11+), stations, stops, terminals, airports
//! and aerialway stations, as points or area centroids, with a minimum zoom per kind.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;
use crate::util::{attrs, geo};

pub const LAYER: &str = "public_transport";

named_layer!(PublicTransport);

impl FeatureProcessor for PublicTransport {
    fn filter(&self) -> Expression {
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::or([
                expression::match_any("railway", ["station", "halt", "tram_stop"]),
                expression::match_any("highway", ["bus_stop"]),
                expression::match_any("amenity", ["bus_station", "ferry_terminal"]),
                expression::match_any("aeroway", ["aerodrome", "helipad"]),
                expression::match_any("aerialway", ["station"]),
            ]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        let tag = |key| f.get_string(key).unwrap_or_default();
        let (railway, highway, amenity) = (tag("railway"), tag("highway"), tag("amenity"));
        let (aerialway, aeroway) = (tag("aerialway"), tag("aeroway"));

        let (kind, min_zoom) = match (railway.as_str(), highway.as_str(), amenity.as_str()) {
            (kind @ ("station" | "halt"), _, _) => (kind, 13),
            (kind @ "tram_stop", _, _) => (kind, 14),
            (_, kind @ "bus_stop", _) => (kind, 14),
            (_, _, kind @ "bus_station") => (kind, 13),
            (_, _, kind @ "ferry_terminal") => (kind, 12),
            _ if aerialway == "station" => ("aerialway_station", 13),
            _ if aeroway == "aerodrome" => ("aerodrome", 11),
            _ if aeroway == "helipad" => ("helipad", 13),
            _ => return,
        };

        let feature = if f.is_point() {
            features.point(LAYER)
        } else if geo::is_area(f) {
            features.point_on_surface(LAYER)
        } else {
            return;
        };
        feature.set_min_zoom(min_zoom).set_max_zoom(14).set_attr("kind", kind);
        attrs::set_if_present(feature, "iata", f.get_string("iata"));
        self.set_names(feature, f);
    }
}

feature_handler!(PublicTransport);
