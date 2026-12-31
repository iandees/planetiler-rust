//! Port of `check/CheckArchiveTest.java`.

use std::collections::BTreeMap;

use geo_types::Geometry;

use super::*;
use crate::archive::tile_archive_metadata::{TileArchiveMetadataJson, VectorLayer};
use crate::archive::tile_encoding_result::TileEncodingResult;
use crate::geo::geometry_type::GeometryType;
use crate::geo::wkt::read_wkt;
use crate::util::gzip::gzip;
use crate::value::Tags;
use crate::vector_tile::{self, VectorGeometry, VectorTile};

const SQUARE: &str = "POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))";
const BOWTIE: &str = "POLYGON((0 0, 4 0, 0 4, 2 4, 0 0))";

fn geometry(wkt: &str) -> Geometry<f64> {
    read_wkt(wkt).unwrap()
}

fn mvt_geometry(layer: &str, geometry: VectorGeometry) -> Vec<u8> {
    let mut tile = VectorTile::new();
    tile.add_layer_features(layer, &[vector_tile::Feature::new(layer, 1, geometry, Tags::default())]);
    tile.encode()
}

fn mvt(layer: &str, wkt: &str) -> Vec<u8> {
    mvt_geometry(layer, vector_tile::encode_geometry(&geometry(wkt)))
}

fn mlt(layer: &str, wkt: &str) -> Vec<u8> {
    let mut tile = VectorTile::new();
    tile.add_layer_features(
        layer,
        &[vector_tile::Feature::new(layer, 1, vector_tile::encode_geometry(&geometry(wkt)), Tags::default())],
    );
    tile.encode_mlt(true, &Default::default()).unwrap()
}

fn tile(hilbert_id: u64, bytes: &[u8]) -> TileEncodingResult {
    TileEncodingResult::new(TileCoord::hilbert_decode(hilbert_id), gzip(bytes).unwrap(), None)
}

/// Checks an archive with metadata that says it has a water layer at z0-1.
fn check_tiles_in(file_name: &str, format: &str, tiles: Vec<TileEncodingResult>) -> CheckResult {
    let dir = tempfile::tempdir().unwrap();
    let config = PlanetilerConfig::from(&Arguments::of_pairs([("maxzoom", "1"), ("tile_format", format)])).unwrap();
    let output = TileArchiveConfig::from(&dir.path().join(file_name).to_string_lossy()).unwrap();
    let mut archive = tile_archives::new_writer(&output, &config).unwrap();
    archive.initialize().unwrap();
    {
        let mut writer = archive.new_tile_writer().unwrap();
        for tile in tiles {
            writer.write(tile).unwrap();
        }
        writer.close().unwrap();
    }
    let layer = VectorLayer { minzoom: Some(0), maxzoom: Some(1), ..VectorLayer::new("water", BTreeMap::new()) };
    let metadata = TileArchiveMetadata {
        format: TileFormat::from_id(format).ok(),
        minzoom: Some(0),
        maxzoom: Some(1),
        json: Some(TileArchiveMetadataJson::new(vec![layer])),
        tile_compression: Some(TileCompression::Gzip),
        ..Default::default()
    };
    archive.finish(&metadata).unwrap();
    archive.close().unwrap();
    drop(archive);
    check(&output, &config, 1).unwrap()
}

fn assert_finds(expected: &[&str], tiles: Vec<TileEncodingResult>) {
    let result = check_tiles_in("archive.pmtiles", "mvt", tiles);
    let mut problems = result.archive_problems.clone();
    problems.extend(result.findings.counts().keys().map(ToString::to_string));
    assert_eq!(expected, problems);
    assert_eq!(expected.is_empty(), result.ok());
}

#[test]
fn test_formats() {
    for (file_name, format) in
        [("archive.pmtiles", "mvt"), ("archive.mbtiles", "mvt"), ("archive.pmtiles", "mlt"), ("archive.mbtiles", "mlt")]
    {
        let encode = if format == "mlt" { mlt } else { mvt };
        let (good, bad) = (encode("water", SQUARE), encode("water", BOWTIE));
        let result = check_tiles_in(file_name, format, vec![tile(0, &good), tile(1, &bad), tile(2, &[1, 2, 3])]);
        assert_eq!(Vec::<String>::new(), result.archive_problems, "{file_name} {format}");
        let counts: Vec<(String, u64)> =
            result.findings.counts().into_iter().map(|(c, n)| (c.to_string(), n)).collect();
        assert_eq!(
            vec![("invalid polygon in water z1".to_string(), 1), ("tile does not decode z1".to_string(), 1)],
            counts,
            "{file_name} {format}"
        );
        assert_eq!(3, result.tiles);
        assert_eq!(2, result.polygons);
    }
}

#[test]
fn test_valid_geometry() {
    for wkt in [
        SQUARE,
        "POLYGON((0 0, 9 0, 9 9, 0 9, 0 0), (2 2, 2 4, 4 4, 4 2, 2 2))",
        // parts may overlap
        "MULTIPOLYGON(((0 0, 2 0, 2 2, 0 2, 0 0)), ((1 1, 3 1, 3 3, 1 3, 1 1)))",
        "LINESTRING(0 0, 1 1)",
        "MULTIPOINT(0 0, 1 1)",
    ] {
        assert_finds(&[], vec![tile(0, &mvt("water", wkt))]);
    }
}

#[test]
fn test_bad_polygon() {
    for (problem, wkt) in [
        ("invalid polygon", BOWTIE),
        ("polygon starts with a hole", "POLYGON((0 0, 0 2, 2 2, 2 0, 0 0))"),
        ("ring with no area", "POLYGON((0 0, 1 1, 2 2, 0 0))"),
    ] {
        assert_finds(&[&format!("{problem} in water z0")], vec![tile(0, &mvt("water", wkt))]);
    }
}

#[test]
fn test_bad_geometry() {
    use GeometryType::{Line, Point, Polygon, Unknown};
    for (geom_type, commands) in [
        (Point, "9 1"),                     // ends too early
        (Point, "9 1 1 9 1 1"),             // more commands after the points
        (Line, "9 4 4"),                    // no LineTo
        (Line, "17 4 4 4 4 10 0 16"),       // MoveTo with 2 points
        (Line, "9 4 4 18 0 16"),            // ends too early
        (Line, "9 4 4 2"),                  // LineTo with no points
        (Line, "9 4 4 10 0 16 15"),         // ClosePath in a line
        (Polygon, "9 0 0 18 20 0 0 20"),    // no ClosePath
        (Polygon, "9 0 0 10 20 0 15"),      // 2 points
        (Polygon, "9 0 0 18 20 0 0 20 23"), // 2 ClosePaths
        (Polygon, "12 0 0"),                // unknown command
        (Unknown, "9 1 1"),
    ] {
        let commands: Vec<i32> = commands.split(' ').map(|c| c.parse().unwrap()).collect();
        let bytes = mvt_geometry("water", VectorGeometry::new(commands, geom_type, 0));
        assert_finds(&["geometry does not decode in water z0"], vec![tile(0, &bytes)]);
    }
}

#[test]
fn test_repeated_layer() {
    // concatenated protobuf messages merge their repeated fields
    let water = mvt("water", SQUARE).repeat(2);
    assert_finds(&["layer name used twice in water z0"], vec![tile(0, &water)]);
}

#[test]
fn test_metadata_doesnt_match_tiles() {
    let bytes = [mvt("water", SQUARE), mvt("land", SQUARE)].concat();
    assert_finds(
        &[
            "metadata says the archive is at z0-1, but its tiles are at z2-2",
            "layer land is missing from vector_layers",
            "vector_layers says water is at z0-1, but its tiles are at z2-2",
        ],
        vec![tile(5, &bytes)],
    );
}

#[test]
fn test_not_clustered() {
    let result = check_tiles_in(
        "archive.pmtiles",
        "mvt",
        vec![tile(1, &mvt("water", SQUARE)), tile(0, &mvt("water", "POINT(0 0)"))],
    );
    assert!(result.archive_problems.contains(&"header says the archive is not clustered".to_string()));
}

#[test]
fn test_keeps_lowest_zoom_example() {
    let bad = mvt("water", BOWTIE);
    let result = check_tiles_in("archive.mbtiles", "mvt", vec![tile(3, &bad), tile(0, &bad), tile(2, &bad)]);
    let examples = result.findings.examples();
    assert_eq!(1, examples.len());
    assert!(examples[0].to_string().starts_with("invalid polygon in water 0/0/0 at "), "{}", examples[0]);
}
