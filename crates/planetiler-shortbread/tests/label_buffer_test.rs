//! Port of `LabelBufferIntegrationTest.java`: runs the whole pipeline over synthetic OSM data with label points just
//! outside a tile and checks that the tile still contains them. Renderers that draw one tile at a time can only draw
//! the part of a label that reaches into a tile if the tile contains the label's point.

mod common;

use planetiler_core::geo::geo_utils;
use planetiler_core::geo::tile_coord::TileCoord;
use planetiler_core::reader::osm::osm_element::{Member, Node, OsmElement, OsmElementType, Relation, Way};
use planetiler_core::tags;
use planetiler_core::testing::{PlanetilerResults, run_with_osm_elements_profile};
use planetiler_core::value::Value;

/// How far west of the tile edge the label points lie, in tile pixels (a 256px tile).
const OFFSET_PIXELS: f64 = 20.0;

fn lon_west_of_tile(x: f64, z: i32) -> f64 {
    geo_utils::get_world_lon((x - OFFSET_PIXELS / 256.0) / 2f64.powi(z))
}

fn middle_lat(y: f64, z: i32) -> f64 {
    geo_utils::get_world_lat((y + 0.5) / 2f64.powi(z))
}

fn elements() -> Vec<OsmElement> {
    // a city west of the west edge of the z13 tile 4352/2730
    let mut city = Node::new(1, middle_lat(2730.0, 13), lon_west_of_tile(4352.0, 13));
    city.tags = tags! {"place" => "city", "name" => "Edge City"};
    let mut elements = vec![OsmElement::Node(city)];

    // a square country whose interior point (its centre) is west of the west edge of the z5 tile 17/10
    let (lon, lat, half) = (lon_west_of_tile(17.0, 5), middle_lat(10.0, 5), 2.0);
    let corners =
        [(lon - half, lat - half), (lon + half, lat - half), (lon + half, lat + half), (lon - half, lat + half)];
    for (i, (lon, lat)) in corners.into_iter().enumerate() {
        elements.push(OsmElement::Node(Node::new(100 + i as i64, lat, lon)));
    }
    let mut ring = Way::new(200);
    ring.nodes = vec![100, 101, 102, 103, 100];
    elements.push(OsmElement::Way(ring));
    elements.push(OsmElement::Relation(Relation::with_tags(
        300,
        tags! {"type" => "boundary", "boundary" => "administrative", "admin_level" => "2", "name" => "Edgeland"},
        vec![Member::new(OsmElementType::Way, 200, "outer")],
    )));
    elements
}

fn assert_label(results: &PlanetilerResults, x: u32, y: u32, z: u32, layer: &str, name: &str) {
    let found = results.tiles.get(&TileCoord::of_xyz(x, y, z)).is_some_and(|features| {
        features
            .iter()
            .any(|f| f.layer.as_deref() == Some(layer) && f.attrs.get("name").and_then(Value::as_str) == Some(name))
    });
    assert!(found, "no {layer} '{name}' in tile {x}/{y}/{z}");
}

#[test]
fn labels_just_outside_a_tile_are_in_that_tile() {
    let results = run_with_osm_elements_profile(&[], elements(), common::profile(&[])).unwrap();
    for x in [4351, 4352] {
        assert_label(&results, x, 2730, 13, "place_labels", "Edge City");
    }
    for x in [16, 17] {
        assert_label(&results, x, 10, 5, "boundary_labels", "Edgeland");
    }
}
