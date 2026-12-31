//! Port of `layers/Pois.java`: the `pois` layer (zoom 14). Each accepted OSM key keeps its own attribute holding the
//! whitelisted value, plus conditional extras, the name fields and the address. Empty values are omitted.

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;
use crate::util::{attrs, geo, poi};

pub const LAYER: &str = "pois";

named_layer!(Pois);

impl FeatureProcessor for Pois {
    fn filter(&self) -> Expression {
        // Match the whitelisted values, not the bare keys. The values that 1.1 moved between keys, and the 1.1-only
        // additions, are listed under both keys, because the filter is built once while the handler picks the key per
        // version.
        let amenity = poi::AMENITY.iter().chain(poi::MOVED_TO_LEISURE).chain(&["fuel"]);
        let leisure = poi::LEISURE.iter().chain(poi::MOVED_TO_LEISURE).chain(&["park"]);
        let any = |key, values: &[&str]| expression::match_any(key, values.iter().copied());
        expression::and([
            expression::match_source(OSM_SOURCE),
            expression::or([
                expression::match_any("amenity", amenity.copied()),
                any("shop", poi::SHOP),
                any("tourism", poi::TOURISM),
                any("man_made", poi::MAN_MADE),
                any("historic", poi::HISTORIC),
                expression::match_any("leisure", leisure.copied()),
                any("emergency", poi::EMERGENCY),
                any("highway", poi::HIGHWAY),
                any("office", poi::OFFICE),
            ]),
        ])
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        let v11 = self.options.v11;
        let mut amenity = poi::accepted(f, "amenity", poi::AMENITY);
        let shop = poi::accepted(f, "shop", poi::SHOP);
        let tourism = poi::accepted(f, "tourism", poi::TOURISM);
        let man_made = poi::accepted(f, "man_made", poi::MAN_MADE);
        let historic = poi::accepted(f, "historic", poi::HISTORIC);
        let mut leisure = poi::accepted(f, "leisure", poi::LEISURE);
        // playground / dog_park: an amenity in 1.0, a leisure value in 1.1
        if let Some(moved) = poi::moved_to_leisure(f, v11) {
            let target = if v11 { &mut leisure } else { &mut amenity };
            target.get_or_insert(moved);
        }
        // Shortbread 1.1 additions
        if v11 {
            if amenity.is_none() && f.has_tag_str("amenity", "fuel") {
                amenity = Some("fuel".to_string());
            }
            if leisure.is_none() && f.has_tag_str("leisure", "park") {
                leisure = Some("park".to_string());
            }
        }
        let emergency = poi::accepted(f, "emergency", poi::EMERGENCY);
        let highway = poi::accepted(f, "highway", poi::HIGHWAY);
        let office = poi::accepted(f, "office", poi::OFFICE);

        let values = [
            ("amenity", &amenity),
            ("shop", &shop),
            ("tourism", &tourism),
            ("man_made", &man_made),
            ("historic", &historic),
            ("leisure", &leisure),
            ("emergency", &emergency),
            ("highway", &highway),
            ("office", &office),
        ];
        if values.iter().all(|(_, value)| value.is_none()) {
            return;
        }

        let feature = if f.is_point() {
            features.point(LAYER)
        } else if geo::is_area(f) {
            features.point_on_surface(LAYER)
        } else {
            return;
        };
        feature.set_zoom_range(14, 14);

        for (key, value) in values {
            attrs::set_if_present(feature, key, value.as_deref());
        }

        let amenity = amenity.as_deref().unwrap_or_default();
        if poi::CATERING.contains(&amenity) {
            attrs::set_if_present(feature, "cuisine", f.get_string("cuisine"));
        }
        if leisure.as_deref().is_some_and(|l| poi::SPORT.contains(&l)) {
            attrs::set_if_present(feature, "sport", f.get_string("sport"));
        }
        if amenity == "vending_machine" {
            attrs::set_if_present(feature, "vending", f.get_string("vending"));
        }
        if tourism.as_deref() == Some("information") {
            attrs::set_if_present(feature, "information", f.get_string("information"));
        }
        if man_made.as_deref() == Some("tower") {
            attrs::set_if_present(feature, "tower:type", f.get_string("tower:type"));
        }
        if amenity == "recycling" {
            for key in ["recycling:glass_bottles", "recycling:paper", "recycling:clothes", "recycling:scrap_metal"] {
                attrs::set_if_yes(feature, f, key);
            }
        }
        if amenity == "bank" {
            attrs::set_if_yes(feature, f, "atm");
        }
        if amenity == "place_of_worship" {
            attrs::set_if_present(feature, "religion", f.get_string("religion"));
            attrs::set_if_present(feature, "denomination", f.get_string("denomination"));
        }

        self.set_names(feature, f);
        attrs::set_if_present(feature, "housename", f.get_string("addr:housename"));
        attrs::set_if_present(feature, "housenumber", f.get_string("addr:housenumber"));
    }
}

feature_handler!(Pois);
