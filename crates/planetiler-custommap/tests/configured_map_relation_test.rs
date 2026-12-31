//! Port of `ConfiguredMapRelationTest.java`: generates a map for Monaco from a schema with `__in_relation__` filters.

use std::path::Path;

use planetiler_core::archive::readable_tile_archive::ReadableTileArchive;
use planetiler_core::geo::geo_utils::{get_world_x, get_world_y};
use planetiler_core::mbtiles::mbtiles::Mbtiles;
use planetiler_core::tags;
use planetiler_core::util::gzip::gunzip;
use planetiler_core::value::Tags;
use planetiler_core::vector_tile;
use planetiler_custommap::configured_map_main;

/// Asserts that the z14 tile containing `(lon, lat)` has a feature in `layer` with `attrs`.
#[track_caller]
fn assert_feature_in_tile(mbtiles: &Mbtiles, layer: &str, attrs: Tags, lon: f64, lat: f64) {
    let tiles = f64::from(1u32 << 14);
    let (x, y) = ((get_world_x(lon) * tiles) as u32, (get_world_y(lat) * tiles) as u32);
    let mut found = Vec::new();
    for tile in mbtiles.get_all_tiles().unwrap() {
        let tile = tile.unwrap();
        if (tile.coord.x, tile.coord.y, tile.coord.z) != (x, y, 14) {
            continue;
        }
        for feature in vector_tile::decode(&gunzip(&tile.bytes).unwrap()).unwrap() {
            if feature.layer == layer {
                if attrs.iter().all(|(k, v)| feature.tags.get(k) == Some(v)) {
                    return;
                }
                found.push(feature.tags);
            }
        }
    }
    panic!("no {layer} feature with {attrs:?} in 14/{x}/{y}, found {found:?}");
}

#[test]
fn test_relations_in_monaco() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("output.mbtiles");
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema = manifest.join("tests/resources/validSchema/in_relation.yml");
    let osm = manifest.join("../planetiler-core/tests/resources/monaco-latest.osm.pbf");
    configured_map_main::main(&[
        "generate-custom".to_string(),
        format!("--schema={}", schema.display()),
        format!("--osm_path={}", osm.display()),
        format!("--tmp={}", dir.path().display()),
        format!("--output={}", db_path.display()),
    ])
    .unwrap();
    let mbtiles = Mbtiles::new_read_only_database(&db_path).unwrap();

    // way 503434403 is in bus routes 1, 2 and N, ordered by relation ID
    assert_feature_in_tile(&mbtiles, "bus_routes", tags! {"refs" => "1;2;N"}, 7.425452, 43.731573);
    // node 2185515252 is a stop of 6 routes
    let stop = tags! {"name" => "Place d'Armes (Port)", "refs" => "1;2;4;6;3;N"};
    assert_feature_in_tile(&mbtiles, "bus_stops", stop, 7.4203828, 43.7322344);
}
