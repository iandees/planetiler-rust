//! Port of `check/MvtRingDecoder.java`: decodes the geometry of a vector tile feature, and fails on anything that the
//! [vector tile spec](https://github.com/mapbox/vector-tile-spec/tree/master/2.1#43-geometry-encoding) does not
//! allow.
//!
//! [`VectorGeometry`](crate::vector_tile::VectorGeometry) also decodes geometries, but it tolerates many malformed
//! ones that this needs to report.

use geo_types::{Coord, LineString};

use crate::proto::vector_tile::tile::{Feature, GeomType};
use crate::vector_tile::zig_zag_decode;

const MOVE_TO: u32 = 1;
const LINE_TO: u32 = 2;
const CLOSE_PATH: u32 = 7;

type DecodeResult<T> = Result<T, String>;

/// Returns the rings of `feature` in the order they are stored, or nothing if it is not a polygon. Fails if its
/// geometry is malformed.
pub(super) fn decode(feature: &Feature) -> DecodeResult<Vec<LineString<f64>>> {
    let mut decoder = Decoder { commands: &feature.geometry, position: 0, x: 0, y: 0 };
    let mut rings = Vec::new();
    match feature.r#type() {
        GeomType::Point => {
            let count = decoder.read_command(MOVE_TO)?;
            decoder.read_points(count, &mut Vec::new())?;
            require(!decoder.has_next(), "more commands after the points")?;
        }
        GeomType::Linestring => loop {
            decoder.read_line()?;
            if !decoder.has_next() {
                break;
            }
        },
        GeomType::Polygon => loop {
            rings.push(decoder.read_ring()?);
            if !decoder.has_next() {
                break;
            }
        },
        GeomType::Unknown => return Err("unknown geometry type".to_string()),
    }
    Ok(rings)
}

fn require(condition: bool, problem: &str) -> DecodeResult<()> {
    if condition { Ok(()) } else { Err(problem.to_string()) }
}

struct Decoder<'a> {
    commands: &'a [u32],
    position: usize,
    x: i32,
    y: i32,
}

impl Decoder<'_> {
    fn read_ring(&mut self) -> DecodeResult<LineString<f64>> {
        let mut coords = self.read_line()?;
        require(coords.len() >= 3, "ring with less than 3 points")?;
        require(self.read_command(CLOSE_PATH)? == 1, "more than one ClosePath in a row")?;
        coords.push(coords[0]);
        Ok(LineString::new(coords))
    }

    fn read_line(&mut self) -> DecodeResult<Vec<Coord<f64>>> {
        require(self.read_command(MOVE_TO)? == 1, "more than one MoveTo in a row")?;
        let mut coords = Vec::new();
        self.read_points(1, &mut coords)?;
        let count = self.read_command(LINE_TO)?;
        self.read_points(count, &mut coords)?;
        Ok(coords)
    }

    fn read_points(&mut self, count: u32, coords: &mut Vec<Coord<f64>>) -> DecodeResult<()> {
        require(count as usize <= (self.commands.len() - self.position) / 2, "ends too early")?;
        coords.reserve(count as usize);
        for _ in 0..count {
            self.x = self.x.wrapping_add(zig_zag_decode(self.commands[self.position] as i32));
            self.y = self.y.wrapping_add(zig_zag_decode(self.commands[self.position + 1] as i32));
            self.position += 2;
            coords.push(Coord { x: f64::from(self.x), y: f64::from(self.y) });
        }
        Ok(())
    }

    fn read_command(&mut self, expected: u32) -> DecodeResult<u32> {
        require(self.has_next(), "ends too early")?;
        let command_and_count = self.commands[self.position];
        self.position += 1;
        let (command, count) = (command_and_count & 0x7, command_and_count >> 3);
        if command != expected || count == 0 {
            return Err(format!("expected command {expected} but got {command} x{count}"));
        }
        Ok(count)
    }

    fn has_next(&self) -> bool {
        self.position < self.commands.len()
    }
}
