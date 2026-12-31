//! Port of `ShortbreadIntegrationTest.java`: runs the whole pipeline with the profile over the Monaco extract. Only the
//! `osm` source is wired, so the test needs no network access.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use planetiler_core::config::arguments::Arguments;
use planetiler_core::geo::tile_coord::TileCoord;
use planetiler_core::mbtiles::mbtiles::Mbtiles;
use planetiler_core::planetiler::Planetiler;
use planetiler_core::testing::{ComparableFeature, get_tile_map};
use planetiler_core::value::Value;
use planetiler_shortbread::{OSM_SOURCE, Shortbread};

struct Archive {
    tiles: BTreeMap<TileCoord, Vec<ComparableFeature>>,
    metadata: BTreeMap<String, String>,
}

impl Archive {
    fn features(&self, zoom: u32, layer: &str) -> Vec<&ComparableFeature> {
        self.tiles
            .iter()
            .filter(|(tile, _)| tile.z == zoom)
            .flat_map(|(_, features)| features)
            .filter(|f| f.layer.as_deref() == Some(layer))
            .collect()
    }

    /// The layers listed in the `vector_layers` of the `json` metadata value.
    fn vector_layers(&self) -> Vec<serde_json::Value> {
        let json: serde_json::Value = serde_json::from_str(&self.metadata["json"]).unwrap();
        json["vector_layers"].as_array().unwrap().clone()
    }
}

fn generate(extra_args: &[(&str, &str)]) -> Archive {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shortbread.mbtiles");
    let tmp = dir.path().join("tmp").display().to_string();
    let args = Arguments::of_pairs(extra_args.iter().copied().chain([("tmpdir", tmp.as_str()), ("threads", "4")]));
    let monaco = Path::new(env!("CARGO_MANIFEST_DIR")).join("../planetiler-core/tests/resources/monaco-latest.osm.pbf");
    let mut planetiler = Planetiler::create(args).unwrap();
    planetiler.set_profile_provider(|p| Ok(Arc::new(Shortbread::new(p.config())?)));
    planetiler.add_osm_source(OSM_SOURCE, monaco).unwrap().overwrite_output(&db).unwrap();
    planetiler.run().unwrap();

    let mbtiles = Mbtiles::new_read_only_database(&db).unwrap();
    let tiles = get_tile_map(&mbtiles).unwrap();
    let connection = mbtiles.connection();
    let mut statement = connection.prepare("select name, value from metadata").unwrap();
    let metadata =
        statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
    Archive { tiles, metadata }
}

#[test]
fn generates_monaco_tiles_and_metadata() {
    let archive = generate(&[]);
    assert_eq!("Shortbread", archive.metadata["name"]);
    assert_eq!("1.0", archive.metadata["version"]);
    assert_eq!("0", archive.metadata["minzoom"]);
    assert_eq!("14", archive.metadata["maxzoom"]);
    assert!(archive.tiles.len() >= 10, "expected tiles across zooms, got {}", archive.tiles.len());
    let zooms: BTreeSet<u32> = archive.tiles.keys().map(|t| t.z).collect();
    assert!(zooms.iter().all(|z| *z <= 14) && zooms.contains(&14), "{zooms:?}");

    let layers: BTreeSet<&str> = archive.tiles.values().flatten().filter_map(|f| f.layer.as_deref()).collect();
    for layer in ["buildings", "streets", "land", "pois", "place_labels", "boundaries"] {
        assert!(layers.contains(layer), "missing {layer}, found {layers:?}");
    }

    // every declared layer carries its zoom range; mountain_peaks is only declared with its experiment
    let vector_layers = archive.vector_layers();
    let declared: BTreeSet<&str> = vector_layers.iter().map(|l| l["id"].as_str().unwrap()).collect();
    for layer in ["buildings", "streets", "place_labels", "water_polygons", "addresses"] {
        assert!(declared.contains(layer), "vector_layers is missing {layer}: {declared:?}");
    }
    assert!(!declared.contains("mountain_peaks"));
    assert!(vector_layers.iter().all(|l| l.get("minzoom").is_some() && l.get("maxzoom").is_some()));

    // Monaco's place=city node is also tagged capital=yes, which promotes it from z6 to z4
    let at_z4 = archive.features(4, "place_labels");
    let monaco =
        at_z4.iter().find(|f| f.attrs.get("name").and_then(Value::as_str) == Some("Monaco")).expect("Monaco at z4");
    assert_eq!(Some("capital"), monaco.attrs.get("kind").and_then(Value::as_str));
    assert_eq!(Some(&Value::Int(36371)), monaco.attrs.get("population"));
    let named = |zoom: u32, name: &str| -> bool {
        archive.features(zoom, "place_labels").iter().any(|f| f.attrs.get("name").and_then(Value::as_str) == Some(name))
    };
    assert!(!named(4, "Monte-Carlo"), "a suburb must not appear at z4");
    assert!(named(14, "Monte-Carlo"));
}

#[test]
fn version_11_and_experiments_change_the_output() {
    assert_eq!("1.1", generate(&[("shortbread_version", "1.1")]).metadata["version"]);
    let archive = generate(&[("shortbread_experiments", "3d_buildings")]);
    let layers = archive.vector_layers();
    let buildings = layers.iter().find(|l| l["id"] == "buildings").expect("buildings layer");
    assert!(buildings["fields"].get("height").is_some(), "{buildings}");
}
