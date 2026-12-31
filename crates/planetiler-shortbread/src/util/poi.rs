//! Port of `util/Poi.java`: whitelists of OSM key/value pairs accepted into the `pois` layer, shared with the
//! `addresses` layer (a feature that qualifies as a POI is not also emitted to `addresses`).

use planetiler_core::reader::source_feature::SourceFeature;

#[rustfmt::skip]
pub const AMENITY: &[&str] = &[
    "police", "fire_station", "post_box", "post_office", "telephone", "library", "townhall", "courthouse", "prison",
    "embassy", "community_centre", "nursing_home", "arts_centre", "grave_yard", "marketplace", "recycling",
    "university", "school", "college", "public_building", "pharmacy", "hospital", "clinic", "doctors", "dentist",
    "veterinary", "theatre", "nightclub", "cinema", "restaurant", "fast_food", "cafe", "pub", "bar", "food_court",
    "biergarten", "shelter", "car_rental", "car_wash", "car_sharing", "bicycle_rental", "vending_machine", "bank",
    "atm", "toilets", "bench", "drinking_water", "fountain", "hunting_stand", "waste_basket", "place_of_worship",
];

#[rustfmt::skip]
pub const SHOP: &[&str] = &[
    "supermarket", "bakery", "kiosk", "mall", "department_store", "general", "convenience", "clothes", "florist",
    "chemist", "books", "butcher", "shoes", "alcohol", "beverages", "optician", "jewelry", "gift", "sports",
    "stationery", "outdoor", "mobile_phone", "toys", "newsagent", "greengrocer", "beauty", "video", "car", "bicycle",
    "doityourself", "hardware", "furniture", "computer", "garden_centre", "hairdresser", "travel_agency", "laundry",
    "dry_cleaning",
];

#[rustfmt::skip]
pub const TOURISM: &[&str] = &[
    "hotel", "motel", "artwork", "bed_and_breakfast", "guest_house", "hostel", "chalet", "camp_site", "alpine_hut",
    "caravan_site", "information", "picnic_site", "viewpoint", "zoo", "theme_park",
];

#[rustfmt::skip]
pub const MAN_MADE: &[&str] = &[
    "surveillance", "tower", "windmill", "lighthouse", "wastewater_plant", "water_well", "watermill", "water_works",
];

#[rustfmt::skip]
pub const HISTORIC: &[&str] = &[
    "monument", "memorial", "castle", "ruins", "archaeological_site", "wayside_cross", "wayside_shrine", "battlefield",
    "fort",
];

pub const LEISURE: &[&str] =
    &["sports_centre", "pitch", "swimming_pool", "water_park", "golf_course", "stadium", "ice_rink"];

/// Values 1.1 moved from `amenity` to `leisure`: read from `amenity` in 1.0 and from `leisure` in 1.1.
pub const MOVED_TO_LEISURE: &[&str] = &["playground", "dog_park"];

pub const EMERGENCY: &[&str] = &["phone", "fire_hydrant", "defibrillator"];

pub const HIGHWAY: &[&str] = &["emergency_access_point"];

pub const OFFICE: &[&str] = &["diplomatic"];

/// Amenity values that also carry a `cuisine` attribute.
pub const CATERING: &[&str] = &["restaurant", "fast_food", "pub", "bar", "cafe"];

/// Leisure values that also carry a `sport` attribute.
pub const SPORT: &[&str] = &["pitch", "sports_centre"];

/// The value of the `key` tag if it is in `set`.
pub fn accepted(f: &dyn SourceFeature, key: &str, set: &[&str]) -> Option<String> {
    f.get_string(key).filter(|value| set.contains(&value.as_str()))
}

/// Whether the feature is a POI. With `v11`, the Shortbread 1.1 additions (`amenity=fuel` and `leisure=park`) are also
/// accepted, and `playground`/`dog_park` are read from `leisure` rather than `amenity`.
pub fn matches(f: &dyn SourceFeature, v11: bool) -> bool {
    [
        ("amenity", AMENITY),
        ("shop", SHOP),
        ("tourism", TOURISM),
        ("man_made", MAN_MADE),
        ("historic", HISTORIC),
        ("leisure", LEISURE),
        ("emergency", EMERGENCY),
        ("highway", HIGHWAY),
        ("office", OFFICE),
    ]
    .into_iter()
    .any(|(key, set)| accepted(f, key, set).is_some())
        || moved_to_leisure(f, v11).is_some()
        || (v11 && (f.has_tag_str("amenity", "fuel") || f.has_tag_str("leisure", "park")))
}

/// `playground` / `dog_park` when the feature carries it under the key the schema version uses.
pub fn moved_to_leisure(f: &dyn SourceFeature, v11: bool) -> Option<String> {
    accepted(f, if v11 { "leisure" } else { "amenity" }, MOVED_TO_LEISURE)
}
