//! Port of `util/ShortbreadUtilTest.java` and `util/CountryLanguagesTest.java` (`MergeLinesTest` and
//! `MergePolygonsTest` are next to the code).

use std::collections::BTreeMap;

use planetiler_core::geo::test_utils::{new_point, new_polygon};
use planetiler_core::reader::simple_feature::SimpleFeature;
use planetiler_core::tags;
use planetiler_core::value::Tags;
use planetiler_shortbread::options::EXTENDED_LANGUAGES;
use planetiler_shortbread::util::country_languages::{COUNTRIES_BY_LANGUAGE, CountryLanguages, SOURCE, language_of};
use planetiler_shortbread::util::{poi, z_order, zooms};

fn point(tags: Tags) -> SimpleFeature {
    SimpleFeature::create(new_point(0.0, 0.0), tags, None::<&str>, None::<&str>, 0)
}

#[test]
fn zmin_decreases_with_size() {
    assert!(zooms::zmin_for_area(0.1, 1e-3) < zooms::zmin_for_area(0.1, 1e-9));
    assert!(zooms::zmin_for_length(0.25, 1e-2) < zooms::zmin_for_length(0.25, 1e-7));
}

#[test]
fn z_order_booleans() {
    assert!(z_order::is_tunnel(&point(tags! {"tunnel" => "yes"})));
    assert!(z_order::is_tunnel(&point(tags! {"tunnel" => "building_passage"})));
    assert!(z_order::is_tunnel(&point(tags! {"covered" => "yes"})));
    assert!(!z_order::is_tunnel(&point(tags! {"tunnel" => "culvert"})));
    assert!(!z_order::is_tunnel(&point(tags! {"tunnel" => "no"})));
    assert!(z_order::is_bridge(&point(tags! {"bridge" => "viaduct"})));
    assert!(!z_order::is_bridge(&point(tags! {"bridge" => "no"})));
    assert!(z_order::is_oneway(&point(tags! {"oneway" => "-1"})));
    assert!(z_order::is_reverse_oneway(&point(tags! {"oneway" => "-1"})));
    assert!(!z_order::is_reverse_oneway(&point(tags! {"oneway" => "yes"})));
    assert_eq!(7, z_order::layer(&point(tags! {"layer" => "9"})));
    assert_eq!(0, z_order::layer(&point(tags! {})));
}

#[test]
fn z_order_ranks_bridges_above_tunnels() {
    let order = |tags| z_order::z_order(&point(tags), false, false);
    let bridge = order(tags! {"highway" => "motorway", "bridge" => "yes"});
    let plain = order(tags! {"highway" => "motorway"});
    let tunnel = order(tags! {"highway" => "motorway", "tunnel" => "yes"});
    assert!(bridge > plain);
    assert!(plain > tunnel);
}

#[test]
fn poi_matching() {
    let matches = |tags, v11| poi::matches(&point(tags), v11);
    assert!(matches(tags! {"amenity" => "bank"}, false));
    assert!(!matches(tags! {"amenity" => "not_a_real_amenity"}, false));
    assert!(matches(tags! {"office" => "diplomatic"}, false));
    assert!(!matches(tags! {"office" => "company"}, false));
    assert!(matches(tags! {"man_made" => "lighthouse"}, false));
    assert!(!matches(tags! {"building" => "yes"}, false));
    assert!(matches(tags! {"amenity" => "food_court"}, false));
    assert!(!matches(tags! {"amenity" => "foot_court"}, false));

    assert!(matches(tags! {"amenity" => "playground"}, false));
    assert!(!matches(tags! {"leisure" => "playground"}, false));
    assert!(matches(tags! {"leisure" => "playground"}, true));
    assert!(matches(tags! {"amenity" => "fuel"}, true));
    assert!(!matches(tags! {"amenity" => "fuel"}, false));
}

fn country(iso_field: &str, iso: &str) -> SimpleFeature {
    // a generous lon/lat box around Germany
    let germany = new_polygon(&[6.0, 47.0, 15.0, 47.0, 15.0, 55.0, 6.0, 55.0, 6.0, 47.0]);
    SimpleFeature::create(germany, tags! {iso_field => iso}, SOURCE, None::<&str>, 1)
}

fn at(lon: f64, lat: f64) -> SimpleFeature {
    SimpleFeature::create(new_point(lon, lat), tags! {}, "osm", None::<&str>, 2)
}

fn indexed(languages: &[&str], countries_to_add: &[(&str, &str)]) -> CountryLanguages {
    let countries = CountryLanguages::new(languages);
    for (field, iso) in countries_to_add {
        countries.add_country(&country(field, iso));
    }
    countries
}

#[test]
fn maps_country_to_language_and_queries_points() {
    let countries = indexed(&["en", "de"], &[("ISO_A2", "DE")]);
    assert_eq!(Some("de"), countries.language_at(&at(10.0, 51.0)));
    assert_eq!(None, countries.language_at(&at(2.0, 48.0)));
}

#[test]
fn ignores_languages_not_requested() {
    assert_eq!(None, indexed(&["en"], &[("ISO_A2", "DE")]).language_at(&at(10.0, 51.0)));
}

#[test]
fn ignores_unknown_or_missing_iso() {
    let countries = indexed(&["en", "de"], &[("ISO_A2", "-99"), ("ISO_A2", "CH")]);
    assert_eq!(None, countries.language_at(&at(10.0, 51.0)));
}

#[test]
fn notes_when_the_country_source_was_never_read() {
    assert!(!CountryLanguages::new(&["de"]).source_was_read());
}

#[test]
fn counts_the_source_as_read_without_an_indexed_country() {
    let countries = indexed(&["de"], &[("ISO_A2", "IL"), ("ISO_A2", "EE")]);
    assert!(countries.source_was_read());
    assert_eq!(None, countries.language_at(&at(10.0, 51.0)));
}

#[test]
fn counts_the_source_as_read_when_countries_were_indexed() {
    assert!(indexed(&["de"], &[("ISO_A2", "DE")]).source_was_read());
}

#[test]
fn maps_arabic_speaking_countries() {
    assert_eq!(Some("ar"), indexed(&["en", "ar"], &[("ISO_A2", "SA")]).language_at(&at(10.0, 51.0)));
}

fn country_table() -> BTreeMap<&'static str, &'static str> {
    let mut table = BTreeMap::new();
    for (language, countries) in COUNTRIES_BY_LANGUAGE {
        for iso in countries.split(' ') {
            assert_eq!(None, table.insert(iso, *language), "{iso} is listed twice");
        }
    }
    table
}

#[test]
fn every_country_language_is_in_the_extended_list() {
    for (iso, language) in country_table() {
        assert!(EXTENDED_LANGUAGES.contains(&language), "{iso} maps to {language}");
        assert_eq!(Some(language), language_of(iso));
    }
}

#[test]
fn country_table_is_documented() {
    // rows of the table in docs/extensions.md: | `<lang>` | <ISO>, <ISO>, ... |
    let mut documented = BTreeMap::new();
    for line in include_str!("../docs/extensions.md").lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        let [_, language, countries, _] = cells[..] else { continue };
        let Some(language) = language.strip_prefix('`').and_then(|l| l.strip_suffix('`')) else { continue };
        if (2..=3).contains(&language.len()) {
            documented.extend(countries.split(", ").map(|iso| (iso, language)));
        }
    }
    assert_eq!(country_table(), documented);
}

#[test]
fn reads_lower_case_and_eh_iso_fields() {
    assert_eq!(Some("de"), indexed(&["de"], &[("iso_a2_eh", "de")]).language_at(&at(10.0, 51.0)));
}
