//! Port of `ShortbreadProfileTest.java`. Most tests run the profile with all beyond-spec experiments enabled; the
//! strict-spec defaults are covered by `experiments_are_off_by_default`.

mod common;

use std::sync::Arc;

use common::*;
use geo::{Contains, Intersects};
use geo_types::Geometry;
use planetiler_core::geo::geo_utils;
use planetiler_core::geo::test_utils::{new_line_string, new_point, new_polygon};
use planetiler_core::profile::Profile;
use planetiler_core::reader::osm::osm_element::Relation;
use planetiler_core::reader::osm::osm_relation_info::{OsmRelationInfo, RelationMember};
use planetiler_core::reader::simple_feature::SimpleFeature;
use planetiler_core::reader::source_feature::SourceFeature;
use planetiler_core::tags;
use planetiler_core::value::{Tags, Value};
use planetiler_shortbread::util::country_languages;
use planetiler_shortbread::{OSM_SOURCE, Shortbread};

fn all() -> Shortbread {
    profile(&[("shortbread_experiments", "all")])
}

fn run(feature: SimpleFeature) -> Vec<Out> {
    process(&all(), &feature)
}

fn strict(feature: SimpleFeature) -> Vec<Out> {
    process(&profile(&[]), &feature)
}

fn closed_way(tags: Tags, relations: Vec<RelationMember<dyn OsmRelationInfo>>) -> SimpleFeature {
    let ring = new_line_string(&[0.0, 0.0, 0.5, 0.0, 0.5, 0.5, 0.0, 0.0]);
    SimpleFeature::create_fake_osm_feature(ring, tags, OSM_SOURCE, None::<&str>, 1, relations, None)
}

#[test]
fn lake_becomes_water_polygon_with_label() {
    let features = run(square(tags! {"natural" => "water", "name" => "Lake Test"}));
    assert_eq!(Some("water"), only(&features, "water_polygons").str("kind"));
    let label = only(&features, "water_polygons_labels");
    assert_eq!(Some("water"), label.str("kind"));
    assert_eq!(Some("Lake Test"), label.str("name"));
}

#[test]
fn water_polygon_label_follows_polygon_zoom() {
    let features = run(square(tags! {"natural" => "water", "name" => "Lake Test"}));
    let polygon = only(&features, "water_polygons");
    let label = only(&features, "water_polygons_labels");
    assert_eq!(polygon.min_zoom, label.min_zoom);
    assert!(label.min_zoom < 14);
}

#[test]
fn water_label_point_falls_inside_concave_polygon() {
    // a U-shaped lake whose centroid lands in the notch between the prongs, outside the polygon
    let polygon =
        new_polygon(&[0.0, 0.0, 3.0, 0.0, 3.0, 3.0, 2.0, 3.0, 2.0, 1.0, 1.0, 1.0, 1.0, 3.0, 0.0, 3.0, 0.0, 0.0]);
    assert!(!polygon.contains(&geo::Centroid::centroid(&polygon).unwrap()));
    let features = run(osm(polygon.clone(), tags! {"natural" => "water", "name" => "U Lake"}));
    let label = only(&features, "water_polygons_labels");
    let lat_lon = geo_utils::world_to_lat_lon_coords(&label.geometry);
    assert!(Geometry::from(polygon).intersects(&lat_lon), "label must lie inside the polygon, got {lat_lon:?}");
}

#[test]
fn river_becomes_water_line() {
    let features = run(line(tags! {"waterway" => "river"}));
    let river = only(&features, "water_lines");
    assert_eq!(Some("river"), river.str("kind"));
    assert_eq!(None, river.attr("tunnel")); // the schema default false is not written
}

#[test]
fn closed_waterway_ring_stays_a_line() {
    for kind in ["ditch", "canal"] {
        let features = run(closed_way(tags! {"waterway" => kind}, vec![]));
        assert_eq!(Some(kind), only(&features, "water_lines").str("kind"));
        assert!(!has_layer(&features, "water_polygons"), "a closed {kind} must not become a water polygon");
    }
}

#[test]
fn canal_tagged_as_area_becomes_polygon() {
    let features = run(closed_way(tags! {"waterway" => "canal", "area" => "yes"}, vec![]));
    assert_eq!(Some("canal"), only(&features, "water_polygons").str("kind"));
    assert!(!has_layer(&features, "water_lines"));
}

#[test]
fn culvert_is_not_a_tunnel() {
    let features = run(line(tags! {"waterway" => "stream", "tunnel" => "culvert"}));
    assert_eq!(None, only(&features, "water_lines").attr("tunnel"));
}

#[test]
fn tunnelled_water_area_is_skipped() {
    let features = run(closed_way(
        tags! {"natural" => "water", "water" => "canal", "tunnel" => "yes", "location" => "underground",
        "layer" => "-2", "name" => "Voûte Richard Lenoir"},
        vec![],
    ));
    assert!(!has_layer(&features, "water_polygons"));
    assert!(!has_layer(&features, "water_polygons_labels"));

    let culvert = run(closed_way(tags! {"natural" => "water", "tunnel" => "culvert"}, vec![]));
    assert_eq!(Some("water"), only(&culvert, "water_polygons").str("kind"));
}

#[test]
fn water_polygon_appears_when_it_covers_a_pixel() {
    let features = run(square_of(0.01, tags! {"natural" => "water", "name" => "Small Lake"}));
    let polygon = only(&features, "water_polygons");
    assert_eq!(7, polygon.min_zoom);
    assert_eq!(7, only(&features, "water_polygons_labels").min_zoom);
}

#[test]
fn tiny_water_polygon_survives_at_max_zoom() {
    let features = run(square_of(0.00001, tags! {"natural" => "water"}));
    assert_eq!(14, only(&features, "water_polygons").min_zoom);
}

#[test]
fn boolean_attributes_are_only_written_when_true() {
    let features = run(line(tags! {"highway" => "residential"}));
    for key in ["link", "rail", "tunnel", "bridge", "oneway", "oneway_reverse"] {
        assert_eq!(None, only(&features, "streets").attr(key), "streets has {key}");
    }
    let features = run(line(tags! {"highway" => "motorway_link", "bridge" => "yes", "oneway" => "yes"}));
    let bridge = only(&features, "streets");
    for key in ["bridge", "link", "oneway"] {
        assert_eq!(Some(true), bridge.bool(key));
    }
    assert_eq!(None, bridge.attr("tunnel"));
    assert_eq!(Some(true), only(&run(line(tags! {"railway" => "rail"})), "streets").bool("rail"));

    let features = run(square(tags! {"highway" => "pedestrian", "area" => "yes"}));
    for key in ["rail", "tunnel", "bridge"] {
        assert_eq!(None, only(&features, "street_polygons").attr(key), "street_polygons has {key}");
    }

    let features = run(line(tags! {"waterway" => "canal", "tunnel" => "yes"}));
    let canal = only(&features, "water_lines");
    assert_eq!(Some(true), canal.bool("tunnel"));
    assert_eq!(None, canal.attr("bridge"));

    let features = run(point(tags! {"amenity" => "recycling", "recycling:paper" => "yes"}));
    let recycling = only(&features, "pois");
    assert_eq!(Some(true), recycling.bool("recycling:paper"));
    assert_eq!(None, recycling.attr("recycling:clothes"));
}

#[test]
fn building() {
    let features = run(square(tags! {"building" => "yes"}));
    let building = only(&features, "buildings");
    assert_eq!(Some(1), building.int("dummy"));
    assert_eq!(14, building.min_zoom);
    assert_eq!(None, building.attr("height"));
    assert_eq!(None, building.attr("min_height"));
}

#[test]
fn min_height_needs_a_height_above_it() {
    let features = run(square(tags! {"building" => "yes", "min_height" => "3"}));
    let only_min = only(&features, "buildings");
    assert_eq!(None, only_min.attr("height"));
    assert_eq!(None, only_min.attr("min_height"));

    let features = run(square(tags! {"building" => "yes", "height" => "5", "min_height" => "10"}));
    let inverted = only(&features, "buildings");
    assert_eq!(Some(5), inverted.int("height"));
    assert_eq!(None, inverted.attr("min_height"));
}

#[test]
fn building_part_with_only_min_level_is_skipped() {
    let features = run(square(tags! {"building:part" => "yes", "building:min_level" => "3"}));
    assert!(!has_layer(&features, "buildings"));
}

#[test]
fn building_height_from_levels() {
    let features = run(square(tags! {"building" => "yes", "building:levels" => "4"}));
    let building = only(&features, "buildings");
    assert_eq!(Some(15), building.int("height")); // ceil(4 * 3.66)
    assert_eq!(None, building.attr("min_height"));
}

#[test]
fn building_explicit_height_and_min_height() {
    let features = run(square(tags! {"building" => "yes", "height" => "12.5", "min_height" => "3"}));
    let building = only(&features, "buildings");
    assert_eq!(Some(13), building.int("height"));
    assert_eq!(Some(3), building.int("min_height"));
}

#[test]
fn pier_polygon_min_zoom() {
    let features = run(square(tags! {"man_made" => "pier"}));
    let pier = only(&features, "pier_polygons");
    assert_eq!(Some("pier"), pier.str("kind"));
    assert_eq!(12, pier.min_zoom);
}

#[test]
fn street_min_zooms() {
    assert_eq!(6, only(&run(line(tags! {"highway" => "trunk"})), "streets").min_zoom);
    assert_eq!(13, only(&run(line(tags! {"highway" => "service"})), "streets").min_zoom);
}

#[test]
fn building_no_is_skipped() {
    assert!(!has_layer(&run(square(tags! {"building" => "no"})), "buildings"));
}

#[test]
fn building_part_with_height_emitted() {
    let features = run(square(tags! {"building:part" => "yes", "building:levels" => "10"}));
    let part = only(&features, "buildings");
    assert_eq!(Some(1), part.int("dummy"));
    assert_eq!(Some(37), part.int("height"));
    assert_eq!(Some(true), part.bool("part"));
}

#[test]
fn bare_building_part_without_height_is_skipped() {
    assert!(!has_layer(&run(square(tags! {"building:part" => "yes"})), "buildings"));
}

#[test]
fn building_part_no_is_skipped() {
    assert!(!has_layer(&run(square(tags! {"building:part" => "no", "height" => "10"})), "buildings"));
}

#[test]
fn building_outline_of_relation_is_hidden_3d() {
    let profile = all();
    let relation = Relation::with_tags(1, tags! {"type" => "building"}, vec![]);
    let info = profile.preprocess_osm_relation(&relation).unwrap().remove(0);
    let polygon = new_polygon(&[0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 0.0]);
    let way = SimpleFeature::create_fake_osm_feature(
        polygon,
        tags! {"building" => "yes"},
        OSM_SOURCE,
        None::<&str>,
        2,
        vec![RelationMember::new("outline", info)],
        None,
    );
    let features = process(&profile, &way);
    let building = only(&features, "buildings");
    assert_eq!(Some(true), building.bool("hide_3d"));
    assert_eq!(None, building.attr("part"));
}

#[test]
fn standalone_building_has_no_hide_3d_and_no_part_marker() {
    let features = run(square(tags! {"building" => "yes"}));
    let building = only(&features, "buildings");
    assert_eq!(None, building.attr("hide_3d"));
    assert_eq!(None, building.attr("part"));
}

#[test]
fn resource_estimates_scale_with_input() {
    let profile = all();
    let planet = 80_000_000_000;
    let output = profile.estimate_output_bytes(planet);
    let intermediate = profile.estimate_intermediate_disk_bytes(planet);
    let ram = profile.estimate_ram_required(planet);
    assert!(output > 0 && intermediate > 0 && ram > 0);
    assert!(intermediate > planet);
    assert!(intermediate > output);
    assert!(output < planet);
    assert!(ram < planet / 2);
}

#[test]
fn experiments_are_off_by_default() {
    let features = strict(square(tags! {"building" => "yes", "building:levels" => "5"}));
    let building = only(&features, "buildings");
    assert_eq!(Some(1), building.int("dummy"));
    assert_eq!(None, building.attr("height"));

    assert!(!has_layer(&strict(square(tags! {"building:part" => "yes", "height" => "10"})), "buildings"));

    let features = strict(square(tags! {"man_made" => "bridge", "name" => "Tower Bridge"}));
    assert_eq!(None, only(&features, "bridges").attr("name"));

    let features = strict(point(tags! {"addr:housenumber" => "5", "addr:unit" => "B"}));
    let address = only(&features, "addresses");
    assert_eq!(Some("5"), address.str("housenumber"));
    assert_eq!(None, address.attr("unit"));

    assert!(!has_layer(&strict(square(tags! {"place" => "island", "name" => "Big Isle"})), "place_labels"));

    let features = strict(osm(new_point(10.0, 51.0), tags! {"place" => "town", "name" => "Köln"}));
    let town = only(&features, "place_labels");
    assert_eq!(Some("Köln"), town.str("name"));
    assert_eq!(None, town.attr("name_de"), "locale_names is off, so name must not be copied into name_de");
}

#[test]
fn forest_land() {
    assert_eq!(Some("forest"), only(&run(square(tags! {"natural" => "wood"})), "land").str("kind"));
}

#[test]
fn land_garages_min_zoom() {
    let features = run(square(tags! {"landuse" => "garages"}));
    let land = only(&features, "land");
    assert_eq!(Some("garages"), land.str("kind"));
    assert_eq!(10, land.min_zoom);
}

#[test]
fn sites_uses_corrected_sports_centre_spelling() {
    let features = run(square(tags! {"leisure" => "sports_centre"}));
    assert_eq!(Some("sports_centre"), only(&features, "sites").str("kind"));
}

#[test]
fn dam_polygon() {
    assert_eq!(Some("dam"), only(&run(square(tags! {"waterway" => "dam"})), "dam_polygons").str("kind"));
}

#[test]
fn bank_poi_has_no_atm_flag_and_suppresses_address() {
    let features = run(point(tags! {"amenity" => "bank", "name" => "Bank", "addr:housenumber" => "5"}));
    let poi = only(&features, "pois");
    assert_eq!(Some("bank"), poi.str("amenity"));
    assert_eq!(None, poi.attr("atm"));
    assert!(!has_layer(&features, "addresses"));
}

#[test]
fn office_poi_uses_office_whitelist() {
    assert_eq!(Some("diplomatic"), only(&run(point(tags! {"office" => "diplomatic"})), "pois").str("office"));
}

#[test]
fn plain_address_node() {
    let features = run(point(tags! {"addr:housenumber" => "5"}));
    let address = only(&features, "addresses");
    assert_eq!(Some("5"), address.str("housenumber"));
    assert_eq!(None, address.attr("housename"));
    assert_eq!(None, address.attr("unit"));
}

#[test]
fn address_unit_and_block() {
    let features = run(point(tags! {"addr:housenumber" => "5", "addr:unit" => "A", "addr:block" => "12"}));
    let address = only(&features, "addresses");
    assert_eq!(Some("5"), address.str("housenumber"));
    assert_eq!(Some("A"), address.str("unit"));
    assert_eq!(Some("12"), address.str("block"));
}

#[test]
fn bridge_with_name() {
    let features = run(square(tags! {"man_made" => "bridge", "name" => "Tower Bridge"}));
    let bridge = only(&features, "bridges");
    assert_eq!(Some("bridge"), bridge.str("kind"));
    assert_eq!(Some("Tower Bridge"), bridge.str("name"));
}

#[test]
fn motorway_street_with_attribute_tiers() {
    let features = run(line(tags! {"highway" => "motorway", "surface" => "asphalt", "oneway" => "yes"}));
    let street = only(&features, "streets");
    assert_eq!(5, street.min_zoom);
    assert_eq!(Some(&Value::str("motorway")), street.attrs_at(5).get("kind"));
    assert_eq!(None, street.attrs_at(5).get("surface"));
    assert_eq!(None, street.attrs_at(5).get("oneway"));
    assert_eq!(Some(&Value::str("asphalt")), street.attrs_at(11).get("surface"));
    assert_eq!(None, street.attrs_at(11).get("tunnel"));
    assert_eq!(None, street.attrs_at(11).get("oneway"));
    assert_eq!(Some(&Value::Bool(true)), street.attrs_at(14).get("oneway"));
}

#[test]
fn railway_street() {
    let features = run(line(tags! {"railway" => "rail"}));
    let street = only(&features, "streets");
    assert_eq!(Some("rail"), street.str("kind"));
    assert_eq!(Some(true), street.bool("rail"));
}

#[test]
fn early_attributes_arrive_with_the_feature() {
    let features = run(line(tags! {"highway" => "motorway_link", "surface" => "asphalt", "bridge" => "yes"}));
    let link = only(&features, "streets");
    assert_eq!(Some(&Value::Bool(true)), link.attrs_at(5).get("link"));
    assert_eq!(None, link.attrs_at(10).get("surface"));
    assert_eq!(None, link.attrs_at(10).get("bridge"));

    let features = run(line(tags! {"railway" => "rail", "service" => "siding"}));
    let siding = only(&features, "streets");
    assert_eq!(10, siding.min_zoom);
    assert_eq!(Some(&Value::str("siding")), siding.attrs_at(10).get("service"));

    let features = run(line(tags! {"highway" => "motorway", "service" => "driveway"}));
    let motorway = only(&features, "streets");
    assert_eq!(5, motorway.min_zoom);
    assert_eq!(None, motorway.attrs_at(9).get("service"));
    assert_eq!(Some(&Value::str("driveway")), motorway.attrs_at(10).get("service"));

    let features = run(line(tags! {"highway" => "path", "bicycle" => "designated", "horse" => "no"}));
    let path = only(&features, "streets");
    assert_eq!(Some(&Value::str("designated")), path.attrs_at(13).get("bicycle"));
    assert_eq!(Some(&Value::str("no")), path.attrs_at(13).get("horse"));
}

#[test]
fn spec_attribute_zooms_without_early_attributes() {
    let features = strict(line(tags! {"highway" => "motorway_link"}));
    let link = only(&features, "streets");
    assert_eq!(None, link.attrs_at(10).get("link"));
    assert_eq!(Some(&Value::Bool(true)), link.attrs_at(11).get("link"));

    let features = strict(line(tags! {"railway" => "rail", "service" => "siding"}));
    let siding = only(&features, "streets");
    assert_eq!(None, siding.attrs_at(10).get("service"));
    assert_eq!(Some(&Value::str("siding")), siding.attrs_at(11).get("service"));

    let features = strict(line(tags! {"highway" => "path", "bicycle" => "designated"}));
    let path = only(&features, "streets");
    assert_eq!(None, path.attrs_at(13).get("bicycle"));
    assert_eq!(Some(&Value::str("designated")), path.attrs_at(14).get("bicycle"));
}

#[test]
fn street_label_with_ref_grid() {
    let features = run(line(tags! {"highway" => "motorway", "ref" => "A1;A2;A3"}));
    let label = only(&features, "street_labels");
    assert_eq!(Some("motorway"), label.str("kind"));
    assert_eq!(Some("A1\nA2\nA3"), label.str("ref"));
    assert_eq!(Some(3), label.int("ref_rows"));
    assert_eq!(Some(2), label.int("ref_cols"));
}

#[test]
fn street_label_ref_skips_empty_segments() {
    let features = run(line(tags! {"highway" => "motorway", "ref" => "A1;;B22"}));
    let label = only(&features, "street_labels");
    assert_eq!(Some("A1\nB22"), label.str("ref"));
    assert_eq!(Some(2), label.int("ref_rows"));
    assert_eq!(Some(3), label.int("ref_cols"));
}

#[test]
fn railway_line_gets_label() {
    let features = run(line(tags! {"railway" => "rail", "name" => "Main Line"}));
    let label = only(&features, "street_labels");
    assert_eq!(Some("rail"), label.str("kind"));
    assert_eq!(Some("Main Line"), label.str("name"));
    assert_eq!(10, label.min_zoom);
}

fn streets(features: &[Out]) -> Vec<&Out> {
    features.iter().filter(|f| f.layer == "streets").collect()
}

#[test]
fn way_that_is_both_road_and_railway_emits_both() {
    let features = run(line(tags! {"highway" => "service", "railway" => "tram"}));
    let streets = streets(&features);
    assert_eq!(vec![Some("service"), Some("tram")], streets.iter().map(|s| s.str("kind")).collect::<Vec<_>>());
    assert_eq!(13, streets[0].min_zoom);
    assert_eq!(None, streets[0].attr("rail"));
    assert_eq!(10, streets[1].min_zoom);
    assert_eq!(Some(true), streets[1].bool("rail"));
}

#[test]
fn unknown_highway_value_still_emits_its_railway() {
    let features = run(line(tags! {"highway" => "construction", "railway" => "rail"}));
    assert_eq!(vec![Some("rail")], streets(&features).iter().map(|s| s.str("kind")).collect::<Vec<_>>());
}

#[test]
fn dual_tagged_way_gets_only_one_label() {
    let features = run(line(tags! {"highway" => "service", "railway" => "tram", "name" => "Bahnhofstraße"}));
    let label = only(&features, "street_labels");
    assert_eq!(Some("service"), label.str("kind"));
    assert_eq!(Some("Bahnhofstraße"), label.str("name"));
}

#[test]
fn aeroways_get_labels() {
    let features = run(line(tags! {"aeroway" => "runway", "ref" => "07/25"}));
    let runway = only(&features, "street_labels");
    assert_eq!(Some("runway"), runway.str("kind"));
    assert_eq!(Some("07/25"), runway.str("ref"));
    assert_eq!(11, runway.min_zoom);

    let features = run(line(tags! {"aeroway" => "taxiway", "name" => "November"}));
    let taxiway = only(&features, "street_labels");
    assert_eq!(Some("taxiway"), taxiway.str("kind"));
    assert_eq!(13, taxiway.min_zoom);
}

#[test]
fn narrow_gauge_sorts_with_the_railways() {
    let sort_key = |tags| only(&run(line(tags)), "streets").sort_key;
    let narrow_gauge = sort_key(tags! {"railway" => "narrow_gauge"});
    assert!(narrow_gauge > sort_key(tags! {"highway" => "footway"}));
    assert_eq!(sort_key(tags! {"railway" => "rail"}), narrow_gauge);
}

#[test]
fn unnamed_admin_polygon_gets_no_label() {
    let features = run(square(tags! {"boundary" => "administrative", "admin_level" => "2"}));
    assert!(!has_layer(&features, "boundary_labels"));
}

#[test]
fn motorway_junction_point() {
    let features = run(point(tags! {"highway" => "motorway_junction", "ref" => "12", "name" => "Exit"}));
    let junction = only(&features, "street_labels_points");
    assert_eq!(Some("motorway_junction"), junction.str("kind"));
    assert_eq!(Some("12"), junction.str("ref"));
}

#[test]
fn aerialway_lines() {
    for (value, kind) in [("gondola", "gondola"), ("rope_tow", "rope-tow"), ("goods", "goods")] {
        let features = run(line(tags! {"aerialway" => value}));
        assert_eq!(Some(kind), only(&features, "aerialways").str("kind"));
    }
}

#[test]
fn mountain_peak_with_elevation() {
    let features = run(point(tags! {"natural" => "peak", "name" => "Dom", "ele" => "4545.4"}));
    let peak = only(&features, "mountain_peaks");
    assert_eq!(Some("peak"), peak.str("kind"));
    assert_eq!(Some("Dom"), peak.str("name"));
    assert_eq!(Some(4545), peak.int("ele"));
    assert_eq!(10, peak.min_zoom);
}

#[test]
fn volcano_and_saddle_kinds_and_zooms() {
    for (natural, min_zoom) in [("volcano", 10), ("saddle", 14)] {
        let features = run(point(tags! {"natural" => natural}));
        let feature = only(&features, "mountain_peaks");
        assert_eq!(Some(natural), feature.str("kind"));
        assert_eq!(min_zoom, feature.min_zoom);
    }
}

#[test]
fn mountain_pass_kind_and_zoom() {
    let features = run(point(tags! {"mountain_pass" => "yes", "name" => "Furkapass", "ele" => "2429"}));
    let pass = only(&features, "mountain_peaks");
    assert_eq!(Some("mountain_pass"), pass.str("kind"));
    assert_eq!(Some(2429), pass.int("ele"));
    assert_eq!(14, pass.min_zoom);

    let features = run(point(tags! {"natural" => "saddle", "mountain_pass" => "yes"}));
    assert_eq!(Some("saddle"), only(&features, "mountain_peaks").str("kind"));
    assert!(!has_layer(&run(point(tags! {"mountain_pass" => "no"})), "mountain_peaks"));
}

#[test]
fn peak_elevation_only_from_plain_numbers() {
    for ele in ["4545 m", "14911'", "4545;4546", "12345", "", "1.", ".5", "-"] {
        let features = run(point(tags! {"natural" => "peak", "ele" => ele}));
        assert_eq!(None, only(&features, "mountain_peaks").attr("ele"), "ele={ele}");
    }
    let features = run(point(tags! {"natural" => "peak", "ele" => "-2.5"}));
    assert_eq!(Some(-3), only(&features, "mountain_peaks").int("ele"));
}

#[test]
fn higher_peaks_come_first() {
    let sort_key = |tags| only(&run(point(tags)), "mountain_peaks").sort_key;
    let high = sort_key(tags! {"natural" => "peak", "ele" => "4000"});
    let low = sort_key(tags! {"natural" => "peak", "ele" => "1000"});
    let unknown = sort_key(tags! {"natural" => "peak"});
    assert!(high < low);
    assert!(low < unknown);
}

#[test]
fn mountain_peaks_only_from_nodes_and_only_with_the_experiment() {
    assert!(!has_layer(&run(square(tags! {"natural" => "peak"})), "mountain_peaks"));
    assert!(!has_layer(&strict(point(tags! {"natural" => "peak", "ele" => "4000"})), "mountain_peaks"));
}

#[test]
fn ferry_line() {
    let features = run(line(tags! {"route" => "ferry", "name" => "Ferry"}));
    let ferry = only(&features, "ferries");
    assert_eq!(Some("ferry"), ferry.str("kind"));
    assert_eq!(10, ferry.min_zoom);
}

#[test]
fn public_transport_kinds_and_zooms() {
    for (key, value, kind, min_zoom) in [
        ("railway", "station", "station", 13),
        ("railway", "halt", "halt", 13),
        ("railway", "tram_stop", "tram_stop", 14),
        ("highway", "bus_stop", "bus_stop", 14),
        ("amenity", "bus_station", "bus_station", 13),
        ("amenity", "ferry_terminal", "ferry_terminal", 12),
        ("aerialway", "station", "aerialway_station", 13),
        ("aeroway", "aerodrome", "aerodrome", 11),
        ("aeroway", "helipad", "helipad", 13),
    ] {
        let features = run(point(tags! {key => value, "name" => "Stop"}));
        let stop = only(&features, "public_transport");
        assert_eq!(Some(kind), stop.str("kind"));
        assert_eq!(min_zoom, stop.min_zoom, "{key}={value}");
    }
}

#[test]
fn pier_kinds_as_line_and_polygon() {
    for kind in ["pier", "breakwater", "groyne"] {
        for (features, layer) in [
            (run(line(tags! {"man_made" => kind})), "pier_lines"),
            (run(square(tags! {"man_made" => kind})), "pier_polygons"),
        ] {
            let pier = only(&features, layer);
            assert_eq!(Some(kind), pier.str("kind"));
            assert_eq!(12, pier.min_zoom);
        }
    }
}

#[test]
fn site_kinds() {
    for (key, value) in [
        ("amenity", "university"),
        ("amenity", "hospital"),
        ("amenity", "prison"),
        ("amenity", "parking"),
        ("amenity", "bicycle_parking"),
        ("amenity", "school"),
        ("amenity", "college"),
        ("leisure", "sports_centre"),
        ("landuse", "construction"),
        ("military", "danger_area"),
    ] {
        let features = run(square(tags! {key => value}));
        let site = only(&features, "sites");
        assert_eq!(Some(value), site.str("kind"));
        assert_eq!(14, site.min_zoom);
    }
}

#[test]
fn land_kinds_and_zooms() {
    for (key, value, kind, min_zoom) in [
        ("landuse", "forest", "forest", 7),
        ("natural", "wood", "forest", 7),
        ("landuse", "residential", "residential", 10),
        ("landuse", "farmland", "farmland", 10),
        ("landuse", "quarry", "quarry", 11),
        ("landuse", "meadow", "meadow", 11),
        ("natural", "sand", "sand", 10),
        ("natural", "beach", "beach", 10),
        ("natural", "heath", "heath", 11),
        ("natural", "scree", "scree", 11),
        ("leisure", "park", "park", 11),
        ("leisure", "golf_course", "golf_course", 11),
        ("landuse", "garages", "garages", 10),
        ("landuse", "cemetery", "cemetery", 13),
        ("amenity", "grave_yard", "grave_yard", 13),
    ] {
        let features = run(square(tags! {key => value}));
        let land = only(&features, "land");
        assert_eq!(Some(kind), land.str("kind"));
        assert_eq!(min_zoom, land.min_zoom, "{key}={value}");
    }
}

#[test]
fn minor_rail_kinds_enter_at_zoom_10() {
    for railway in ["light_rail", "tram", "subway", "funicular", "monorail"] {
        let features = run(line(tags! {"railway" => railway}));
        let street = only(&features, "streets");
        assert_eq!(Some(railway), street.str("kind"));
        assert_eq!(10, street.min_zoom);
        assert_eq!(Some(true), street.bool("rail"));
    }
}

/// Runs a `type=boundary` relation through pass 1 and returns the info its member ways carry.
fn boundary_relation(
    profile: &Shortbread,
    id: i64,
    boundary: &str,
    admin_level: Option<&str>,
) -> Arc<dyn OsmRelationInfo> {
    let mut tags = tags! {"type" => "boundary", "boundary" => boundary};
    if let Some(level) = admin_level {
        tags.insert("admin_level".into(), level.into());
    }
    let mut infos = profile.preprocess_osm_relation(&Relation::with_tags(id, tags, vec![])).unwrap();
    assert_eq!(1, infos.len());
    infos.remove(0)
}

/// Processes a way that is a member of the given `(boundary, admin_level)` relations.
fn member_way(tags: Tags, relations: &[(&str, Option<&str>)]) -> Vec<Out> {
    let profile = all();
    let members = relations
        .iter()
        .enumerate()
        .map(|(i, (boundary, level))| {
            RelationMember::new("outer", boundary_relation(&profile, i as i64 + 1, boundary, *level))
        })
        .collect();
    let way = SimpleFeature::create_fake_osm_feature(
        new_line_string(&[0.0, 0.0, 1.0, 1.0]),
        tags,
        OSM_SOURCE,
        None::<&str>,
        100,
        members,
        None,
    );
    process(&profile, &way)
}

#[test]
fn boundary_line_from_member_way() {
    let features = member_way(tags! {}, &[("administrative", Some("2"))]);
    let boundary = only(&features, "boundaries");
    assert_eq!(Some(2), boundary.int("admin_level"));
    assert_eq!(0, boundary.min_zoom);
    assert_eq!(Some(false), boundary.bool("maritime"));
    assert_eq!(Some(false), boundary.bool("disputed"));
}

#[test]
fn state_boundary_from_member_way() {
    let features = member_way(tags! {}, &[("administrative", Some("4"))]);
    let boundary = only(&features, "boundaries");
    assert_eq!(Some(4), boundary.int("admin_level"));
    assert_eq!(7, boundary.min_zoom);
}

#[test]
fn boundary_is_maritime_from_way_tags() {
    for tags in [tags! {"maritime" => "yes"}, tags! {"natural" => "coastline"}] {
        let features = member_way(tags, &[("administrative", Some("2"))]);
        assert_eq!(Some(true), only(&features, "boundaries").bool("maritime"));
    }
}

#[test]
fn boundary_takes_lowest_admin_level_of_its_relations() {
    let features = member_way(tags! {}, &[("administrative", Some("4")), ("administrative", Some("2"))]);
    let boundary = only(&features, "boundaries");
    assert_eq!(Some(2), boundary.int("admin_level"));
    assert_eq!(0, boundary.min_zoom);
}

#[test]
fn directly_tagged_way_is_not_a_boundary_line() {
    let features = run(line(tags! {"boundary" => "administrative", "admin_level" => "2"}));
    assert!(!has_layer(&features, "boundaries"));
}

#[test]
fn administrative_relation_outside_levels_2_and_4_is_dropped() {
    for level in ["3", "5", "2;4"] {
        let tags = tags! {"type" => "boundary", "boundary" => "administrative", "admin_level" => level};
        assert!(all().preprocess_osm_relation(&Relation::with_tags(1, tags, vec![])).is_none(), "{level}");
    }
}

#[test]
fn disputed_from_disputed_relation() {
    let features = member_way(tags! {}, &[("administrative", Some("2")), ("disputed", None)]);
    let boundary = only(&features, "boundaries");
    assert_eq!(Some(true), boundary.bool("disputed"));
    assert_eq!(Some(2), boundary.int("admin_level"));
}

#[test]
fn disputed_from_disputed_yes_on_way() {
    let features = member_way(tags! {"disputed" => "yes"}, &[("administrative", Some("2"))]);
    assert_eq!(Some(true), only(&features, "boundaries").bool("disputed"));
}

#[test]
fn boundary_disputed_tag_on_way_is_not_disputed() {
    let features = member_way(tags! {"boundary" => "disputed"}, &[("administrative", Some("2"))]);
    assert_eq!(Some(false), only(&features, "boundaries").bool("disputed"));
}

#[test]
fn disputed_only_way_is_not_drawn() {
    assert!(!has_layer(&member_way(tags! {}, &[("disputed", None)]), "boundaries"));
}

fn admin(name: &str) -> Tags {
    tags! {"boundary" => "administrative", "admin_level" => "2", "name" => name}
}

#[test]
fn boundary_labels_sort_by_way_area_descending() {
    let big = run(square_of(10.0, admin("Big")));
    let small = run(square(admin("Small")));
    assert!(only(&big, "boundary_labels").sort_key < only(&small, "boundary_labels").sort_key);
}

#[test]
fn boundary_label_from_admin_polygon() {
    let features = run(square(admin("Country")));
    let label = only(&features, "boundary_labels");
    assert_eq!(Some(2), label.int("admin_level"));
    assert_eq!(Some("Country"), label.str("name"));
}

#[test]
fn boundary_label_uses_mercator_area() {
    // about 71,000 km² geodesic at latitude 55 (would be z5), but 2.2e5 km² in Web-Mercator (z4)
    let polygon = new_polygon(&[0.0, 55.0, 10.0, 55.0, 10.0, 56.0, 0.0, 56.0, 0.0, 55.0]);
    assert_eq!(4, only(&run(osm(polygon, admin("Highland"))), "boundary_labels").min_zoom);
}

#[test]
fn place_label_city_with_default_population() {
    let features = run(point(tags! {"place" => "city", "name" => "Metropolis"}));
    let place = only(&features, "place_labels");
    assert_eq!(Some("city"), place.str("kind"));
    assert_eq!(6, place.min_zoom);
    assert_eq!(Some(100_000), place.int("population"));
}

#[test]
fn place_label_capital() {
    let features =
        run(point(tags! {"place" => "city", "capital" => "yes", "name" => "Capital City", "population" => "2000000"}));
    let place = only(&features, "place_labels");
    assert_eq!(Some("capital"), place.str("kind"));
    assert_eq!(4, place.min_zoom);
    assert_eq!(Some(2_000_000), place.int("population"));
}

#[test]
fn island_polygon_gets_area_ranked_label() {
    let features = run(square(tags! {"place" => "island", "name" => "Big Isle"}));
    let label = only(&features, "place_labels");
    assert_eq!(Some("island"), label.str("kind"));
    assert_eq!(Some("Big Isle"), label.str("name"));
    assert_eq!(8, label.min_zoom);
}

#[test]
fn island_point_still_labeled() {
    let features = run(point(tags! {"place" => "island", "name" => "Isle"}));
    let label = only(&features, "place_labels");
    assert_eq!(Some("island"), label.str("kind"));
    assert_eq!(10, label.min_zoom);
}

#[test]
fn place_labels_rank_by_population() {
    let sort_key = |population| {
        let tags = tags! {"place" => "city", "name" => "City", "population" => population};
        only(&run(point(tags)), "place_labels").sort_key
    };
    assert!(sort_key("5000000") < sort_key("20000"));
}

#[test]
fn boundary_label_buffer_covers_labels_crossing_tile_edges() {
    let features = run(square_of(10.0, admin("Country")));
    let label = only(&features, "boundary_labels");
    for z in label.min_zoom..=14 {
        assert_eq!(40.0, label.buffer[z as usize], "buffer at z{z}");
    }
}

#[test]
fn place_label_buffer_keeps_grid_buffer_and_covers_labels_above() {
    let features = run(point(tags! {"place" => "city", "name" => "Metropolis"}));
    let place = only(&features, "place_labels");
    for z in place.min_zoom as usize..=14 {
        assert_eq!(if z <= 12 { 64.0 } else { 40.0 }, place.buffer[z], "buffer at z{z}");
        assert!(place.buffer[z] >= place.label_grid_size[z], "buffer below label grid size at z{z}");
    }
}

#[test]
fn island_label_buffer_covers_labels_crossing_tile_edges() {
    let features = run(square(tags! {"place" => "island", "name" => "Big Isle"}));
    let label = only(&features, "place_labels");
    for z in label.min_zoom..=14 {
        assert_eq!(40.0, label.buffer[z as usize], "buffer at z{z}");
    }
}

#[test]
fn name_translations_without_fallback() {
    let features = run(point(tags! {"amenity" => "bank", "name" => "Bank", "name:de" => "Bankhaus"}));
    let poi = only(&features, "pois");
    assert_eq!(Some("Bank"), poi.str("name"));
    assert_eq!(Some("Bankhaus"), poi.str("name_de"));
    assert_eq!(None, poi.attr("name_en"));
}

#[test]
fn multi_value_name_is_emitted_as_tagged() {
    let features =
        run(point(tags! {"amenity" => "bank", "name" => "Mole Lake;Dewe'igan-madwewe", "name:de" => "Köln;Cologne"}));
    let poi = only(&features, "pois");
    assert_eq!(Some("Mole Lake;Dewe'igan-madwewe"), poi.str("name"));
    assert_eq!(Some("Köln;Cologne"), poi.str("name_de"));
}

/// Processes `tags` at (`lon`, `lat`) after indexing a box around Germany.
fn near_germany(lon: f64, lat: f64, tags: Tags) -> Vec<Out> {
    let profile = all();
    let germany = new_polygon(&[6.0, 47.0, 15.0, 47.0, 15.0, 55.0, 6.0, 55.0, 6.0, 47.0]);
    let country: &dyn SourceFeature =
        &SimpleFeature::create(germany, tags! {"ISO_A2" => "DE"}, country_languages::SOURCE, None::<&str>, 1);
    process(&profile, country);
    process(&profile, &osm(new_point(lon, lat), tags))
}

#[test]
fn name_de_fallback_inside_germany() {
    let features = near_germany(10.0, 51.0, tags! {"amenity" => "bank", "name" => "Sparkasse"});
    let poi = only(&features, "pois");
    assert_eq!(Some("Sparkasse"), poi.str("name"));
    assert_eq!(Some("Sparkasse"), poi.str("name_de"));
}

#[test]
fn no_name_de_fallback_outside_indexed_countries() {
    let features = near_germany(2.0, 48.0, tags! {"amenity" => "bank", "name" => "Banque"});
    let poi = only(&features, "pois");
    assert_eq!(Some("Banque"), poi.str("name"));
    assert_eq!(None, poi.attr("name_de"));
}

#[test]
fn explicit_name_de_not_overwritten_by_fallback() {
    let features = near_germany(
        10.0,
        51.0,
        tags! {"amenity" => "bank", "name" => "Bank am Dom",
        "name:de" => "Dombank"},
    );
    assert_eq!(Some("Dombank"), only(&features, "pois").str("name_de"));
}
