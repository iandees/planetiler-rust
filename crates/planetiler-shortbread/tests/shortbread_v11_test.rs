//! Port of `ShortbreadV11Test.java`: the Shortbread 1.1 deltas, and that the 1.0 default is unaffected by them.

mod common;

use common::*;
use planetiler_core::profile::Profile;
use planetiler_core::reader::osm::osm_element::Relation;
use planetiler_core::tags;
use planetiler_core::value::{Tags, Value};
use planetiler_shortbread::Shortbread;

fn v10() -> Shortbread {
    profile(&[])
}

fn v11() -> Shortbread {
    profile(&[("shortbread_version", "1.1")])
}

fn disputed(admin_level: Option<&str>) -> Relation {
    let mut tags = tags! {"type" => "boundary", "boundary" => "disputed"};
    if let Some(level) = admin_level {
        tags.insert("admin_level".into(), level.into());
    }
    Relation::with_tags(1, tags, vec![])
}

#[test]
fn disputed_relation_with_admin_level_3_only_in_10() {
    assert!(v10().preprocess_osm_relation(&disputed(Some("3"))).is_some());
    assert!(v11().preprocess_osm_relation(&disputed(Some("3"))).is_none());
}

#[test]
fn disputed_relation_admin_levels_in_both_versions() {
    for profile in [v10(), v11()] {
        for level in [None, Some("2"), Some("4")] {
            assert!(profile.preprocess_osm_relation(&disputed(level)).is_some(), "{level:?}");
        }
        for level in ["5", "2;4"] {
            assert!(profile.preprocess_osm_relation(&disputed(Some(level))).is_none(), "{level}");
        }
    }
}

#[test]
fn fuel_and_park_are_pois_only_in_11() {
    for (key, value) in [("amenity", "fuel"), ("leisure", "park")] {
        let feature = point(tags! {key => value, "name" => "Name"});
        assert!(!has_layer(&process(&v10(), &feature), "pois"));
        assert_eq!(Some(value), only(&process(&v11(), &feature), "pois").str(key));
    }
}

#[test]
fn drain_is_only_in_the_output_in_11() {
    let feature = line(tags! {"waterway" => "drain"});
    assert!(!has_layer(&process(&v10(), &feature), "water_lines"));
    assert_eq!(14, only(&process(&v11(), &feature), "water_lines").min_zoom);
}

#[test]
fn configurable_name_languages() {
    let french = profile(&[("shortbread_version", "1.1"), ("name_languages", "en,de,fr")]);
    let feature = point(tags! {"place" => "city", "name" => "City", "name:fr" => "Ville"});
    assert_eq!(None, only(&process(&v10(), &feature), "place_labels").attr("name_fr"));
    let features = process(&french, &feature);
    let place = only(&features, "place_labels");
    assert_eq!(Some("Ville"), place.str("name_fr"));
    assert_eq!(Some("City"), place.str("name"));
    assert_eq!(None, place.attr("name_en"));
}

#[test]
fn playground_and_dog_park_change_key_in_11() {
    for value in ["playground", "dog_park"] {
        let amenity = point(tags! {"amenity" => value});
        assert_eq!(Some(value), only(&process(&v10(), &amenity), "pois").str("amenity"));
        assert!(!has_layer(&process(&v11(), &amenity), "pois"));

        let leisure = point(tags! {"leisure" => value});
        assert_eq!(Some(value), only(&process(&v11(), &leisure), "pois").str("leisure"));
        assert!(!has_layer(&process(&v10(), &leisure), "pois"));
    }
}

fn street(profile: &Shortbread, tags: Tags, zoom: u32) -> Tags {
    only(&process(profile, &line(tags)), "streets").attrs_at(zoom).clone()
}

fn get<'a>(tags: &'a Tags, key: &str) -> Option<&'a str> {
    tags.get(key).and_then(Value::as_str)
}

#[test]
fn access_attributes_are_mapped_and_available_from_zoom_13_in_11() {
    let tags = tags! {"highway" => "residential", "motorcar" => "destination", "bicycle" => "designated",
    "foot" => "yes", "horse" => "private"};

    assert_eq!(None, get(&street(&v10(), tags.clone(), 13), "bicycle"));
    let z14 = street(&v10(), tags.clone(), 14);
    assert_eq!(Some("designated"), get(&z14, "bicycle"));
    assert_eq!(Some("private"), get(&z14, "horse"));
    assert_eq!(None, get(&z14, "motorcar"));
    assert_eq!(None, get(&z14, "foot"));

    let z13 = street(&v11(), tags.clone(), 13);
    assert_eq!(Some("limited"), get(&z13, "motorcar"));
    assert_eq!(Some("yes"), get(&z13, "bicycle"));
    assert_eq!(Some("yes"), get(&z13, "foot"));
    assert_eq!(Some("no"), get(&z13, "horse"));
    assert_eq!(None, get(&street(&v11(), tags, 12), "bicycle"));
}

#[test]
fn access_falls_back_along_the_tag_chain_in_11() {
    let access = street(&v11(), tags! {"highway" => "track", "access" => "permissive"}, 13);
    for attribute in ["motorcar", "bicycle", "foot", "horse"] {
        assert_eq!(Some("yes"), get(&access, attribute));
    }

    let mixed = street(
        &v11(),
        tags! {"highway" => "track", "access" => "yes", "vehicle" => "no", "motor_vehicle" => "forestry"},
        13,
    );
    assert_eq!(Some("limited"), get(&mixed, "motorcar"));
    assert_eq!(Some("no"), get(&mixed, "bicycle"));
    assert_eq!(Some("yes"), get(&mixed, "foot"));

    let exotic = street(&v11(), tags! {"highway" => "track", "bicycle" => "unknown_value", "access" => "private"}, 13);
    assert_eq!(Some("no"), get(&exotic, "bicycle"));
}

#[test]
fn access_is_absent_without_tags_and_on_railways_in_11() {
    let plain = street(&v11(), tags! {"highway" => "residential"}, 13);
    let rail = street(&v11(), tags! {"railway" => "rail", "access" => "private"}, 13);
    for attribute in ["motorcar", "bicycle", "foot", "horse"] {
        assert_eq!(None, get(&plain, attribute), "{attribute} without access tags");
        assert_eq!(None, get(&rail, attribute), "{attribute} on railways");
    }
}

#[test]
fn metadata_reports_version() {
    assert_eq!(Some("1.0".to_string()), v10().version());
    assert_eq!(Some("1.1".to_string()), v11().version());
    assert_eq!("Shortbread", v10().name());
}
