//! Port of `org.maplibre.mlt.converter.encodings.GeometryEncoder`, the space filling curves from
//! `org.maplibre.mlt.converter.geometry` and `TessellationUtils`.

use std::borrow::Cow;

use geo_types::{Coord, Geometry, LineString, Polygon};

use super::earcut;
use super::encoding::{
    DictionaryType, LengthType, LogicalLevelTechnique, LogicalStreamType, OffsetType, PhysicalLevelTechnique,
    PhysicalStreamType, StreamMetadata, put_varint, varint_size, zigzag,
};
use super::fastpfor;
use super::integer_encoder::{encode_int_stream, encode_morton_stream};

/// `GeometryType` ordinals.
pub const POINT: i32 = 0;
pub const LINESTRING: i32 = 1;
pub const POLYGON: i32 = 2;
pub const MULTIPOINT: i32 = 3;
pub const MULTILINESTRING: i32 = 4;
pub const MULTIPOLYGON: i32 = 5;

/// `SpaceFillingCurve.MAX_SUPPORTED_RANGE`: the largest shifted coordinate the curves can encode (16 bits).
const MAX_SUPPORTED_RANGE: i32 = 0xFFFF;

/// `GeometryEncoder.EncodedGeometryColumn` (minus the unused `maxVertexValue`).
pub struct EncodedGeometryColumn {
    pub num_streams: u32,
    pub encoded: Vec<u8>,
}

/// `SpaceFillingCurve` parameters shared by the Hilbert and Z-order curves.
#[derive(Clone, Copy, Debug)]
pub struct CurveParams {
    pub num_bits: u32,
    pub coordinate_shift: i32,
}

impl CurveParams {
    pub fn new(min_vertex_value: i32, max_vertex_value: i32) -> CurveParams {
        let coordinate_shift = if min_vertex_value < 0 { min_vertex_value.wrapping_abs() } else { 0 };
        let tile_extent = max_vertex_value.wrapping_add(coordinate_shift);
        let num_bits = ((tile_extent.wrapping_add(1) as f64).ln() / 2f64.ln()).ceil() as i32;
        CurveParams { num_bits: num_bits as u32, coordinate_shift }
    }

    /// `SpaceFillingCurve.isRangeSupported`.
    pub fn is_range_supported(min_vertex_value: i32, max_vertex_value: i32) -> bool {
        let shift = CurveParams::new(min_vertex_value, max_vertex_value).coordinate_shift;
        max_vertex_value.wrapping_add(shift) <= MAX_SUPPORTED_RANGE
    }

    /// `ZOrderCurve.encode`, for the up to 16 bits of a supported range.
    #[inline]
    pub fn morton(&self, x: i32, y: i32) -> i32 {
        let sx = x.wrapping_add(self.coordinate_shift);
        let sy = y.wrapping_add(self.coordinate_shift);
        // the bits of x and y, interleaved with masks instead of one bit at a time
        let mask = (1u32 << self.num_bits) - 1;
        (interleave(sx as u32 & mask) | (interleave(sy as u32 & mask) << 1)) as i32
    }

    /// `HilbertCurve.encode` (`Hilbert.hilbertXYToIndex`).
    #[inline]
    pub fn hilbert(&self, x: i32, y: i32) -> i32 {
        hilbert_xy_to_index(
            self.num_bits as i32,
            x.wrapping_add(self.coordinate_shift),
            y.wrapping_add(self.coordinate_shift),
        )
    }
}

/// `Hilbert.interleave`.
#[inline]
fn interleave(tx: u32) -> u32 {
    let mut tx = tx;
    tx = (tx | (tx << 8)) & 0x00FF00FF;
    tx = (tx | (tx << 4)) & 0x0F0F0F0F;
    tx = (tx | (tx << 2)) & 0x33333333;
    tx = (tx | (tx << 1)) & 0x55555555;
    tx
}

/// `Hilbert.hilbertXYToIndex` with Java int semantics (shift distances taken mod 32).
pub fn hilbert_xy_to_index(level: i32, x: i32, y: i32) -> i32 {
    let shl = |v: u32, s: i32| v.wrapping_shl(s as u32);
    let shr = |v: u32, s: i32| v.wrapping_shr(s as u32);
    let x = shl(x as u32, 16 - level);
    let y = shl(y as u32, 16 - level);

    let a1 = x ^ y;
    let b1 = 0xFFFF ^ a1;
    let c1 = 0xFFFF ^ (x | y);
    let d1 = x & (y ^ 0xFFFF);

    let mut h_a = a1 | (b1 >> 1);
    let mut h_b = (a1 >> 1) ^ a1;
    let mut h_c = ((c1 >> 1) ^ (b1 & (d1 >> 1))) ^ c1;
    let mut h_d = ((a1 & (c1 >> 1)) ^ (d1 >> 1)) ^ d1;

    let (a2, b2, c2, d2) = (h_a, h_b, h_c, h_d);
    h_a = (a2 & (a2 >> 2)) ^ (b2 & (b2 >> 2));
    h_b = (a2 & (b2 >> 2)) ^ (b2 & ((a2 ^ b2) >> 2));
    h_c ^= (a2 & (c2 >> 2)) ^ (b2 & (d2 >> 2));
    h_d ^= (b2 & (c2 >> 2)) ^ ((a2 ^ b2) & (d2 >> 2));

    let (a3, b3, c3, d3) = (h_a, h_b, h_c, h_d);
    h_a = (a3 & (a3 >> 4)) ^ (b3 & (b3 >> 4));
    h_b = (a3 & (b3 >> 4)) ^ (b3 & ((a3 ^ b3) >> 4));
    h_c ^= (a3 & (c3 >> 4)) ^ (b3 & (d3 >> 4));
    h_d ^= (b3 & (c3 >> 4)) ^ ((a3 ^ b3) & (d3 >> 4));

    let (a4, b4, c4, d4) = (h_a, h_b, h_c, h_d);
    h_c ^= (a4 & (c4 >> 8)) ^ (b4 & (d4 >> 8));
    h_d ^= (b4 & (c4 >> 8)) ^ ((a4 ^ b4) & (d4 >> 8));

    let a = h_c ^ (h_c >> 1);
    let b = h_d ^ (h_d >> 1);

    let i0 = x ^ y;
    let i1 = b | (0xFFFF ^ (i0 | a));

    shr((interleave(i1) << 1) | interleave(i0), 32 - 2 * level) as i32
}

#[derive(Default)]
struct Topology {
    geometry_types: Vec<i32>,
    num_geometries: Vec<i32>,
    num_parts: Vec<i32>,
    num_rings: Vec<i32>,
    vertices: Vec<(i32, i32)>,
    num_triangles: Vec<i32>,
    index_buffer: Vec<i32>,
}

#[inline]
fn vertex(c: &Coord<f64>) -> (i32, i32) {
    (c.x as i32, c.y as i32)
}

impl Topology {
    fn add_line_string(&mut self, contains_polygon: bool, line: &LineString<f64>) {
        // Depending on the max geometry type in the column add to the numRings or numParts stream
        let n = line.0.len() as i32;
        if contains_polygon {
            self.num_rings.push(n);
        } else {
            self.num_parts.push(n);
        }
        self.vertices.extend(line.0.iter().map(vertex));
    }

    /// `flatPolygon`: rings without their closing coordinate.
    fn flat_polygon(&mut self, polygon: &Polygon<f64>) {
        self.num_parts.push(1 + polygon.interiors().len() as i32);
        for ring in std::iter::once(polygon.exterior()).chain(polygon.interiors()) {
            let coords = &ring.0[..ring.0.len().saturating_sub(1)];
            self.vertices.extend(coords.iter().map(vertex));
            self.num_rings.push(coords.len() as i32);
        }
    }

    fn build(geometries: &[&Geometry<f64>], tessellate: bool) -> anyhow::Result<Topology> {
        let contains_polygon = geometries.iter().any(|g| matches!(g, Geometry::Polygon(_) | Geometry::MultiPolygon(_)));
        let mut t = Topology::default();
        for geometry in geometries {
            match geometry {
                Geometry::Point(p) => {
                    t.geometry_types.push(POINT);
                    t.vertices.push(vertex(&p.0));
                }
                Geometry::LineString(line) => {
                    t.geometry_types.push(LINESTRING);
                    t.add_line_string(contains_polygon, line);
                }
                Geometry::Polygon(polygon) => {
                    // Wind the rings before both storing and tessellating them, so the triangles index the vertices
                    // as stored
                    let polygon = wind(polygon);
                    t.geometry_types.push(POLYGON);
                    t.flat_polygon(&polygon);
                    if tessellate {
                        let (indices, _) = tessellate_polygon(&polygon, 0);
                        t.num_triangles.push((indices.len() / 3) as i32);
                        t.index_buffer.extend(indices);
                    }
                }
                Geometry::MultiLineString(lines) => {
                    t.geometry_types.push(MULTILINESTRING);
                    t.num_geometries.push(lines.0.len() as i32);
                    for line in &lines.0 {
                        t.add_line_string(contains_polygon, line);
                    }
                }
                Geometry::MultiPolygon(polygons) => {
                    let polygons: Vec<Cow<Polygon<f64>>> = polygons.0.iter().map(wind).collect();
                    t.geometry_types.push(MULTIPOLYGON);
                    t.num_geometries.push(polygons.len() as i32);
                    for polygon in &polygons {
                        t.flat_polygon(polygon);
                    }
                    if tessellate {
                        // The range of the values of the indices are created per MultiPolygon
                        let mut num_triangles = 0;
                        let mut num_vertices = 0;
                        for polygon in &polygons {
                            let (indices, n) = tessellate_polygon(polygon, num_vertices);
                            num_triangles += indices.len() / 3;
                            t.index_buffer.extend(indices);
                            num_vertices += n;
                        }
                        t.num_triangles.push(num_triangles as i32);
                    }
                }
                Geometry::MultiPoint(points) => {
                    t.geometry_types.push(MULTIPOINT);
                    t.num_geometries.push(points.0.len() as i32);
                    t.vertices.extend(points.0.iter().map(|p| vertex(&p.0)));
                }
                other => anyhow::bail!("Specified geometry type is not (yet) supported: {other:?}"),
            }
        }
        if t.vertices.is_empty() {
            anyhow::bail!("The geometry column contains no vertices");
        }
        Ok(t)
    }
}

/// Sign of the surveyor's formula area of a closed ring, on the truncated coordinates.
fn signed_area_sign(ring: &LineString<f64>) -> i128 {
    ring.0
        .windows(2)
        .map(|w| {
            let (a, b) = (&w[0], &w[1]);
            (i128::from(a.x as i64) * i128::from(b.y as i64)) - (i128::from(b.x as i64) * i128::from(a.y as i64))
        })
        .sum::<i128>()
        .signum()
}

/// `PolygonWinding.wind`: exterior rings get a non-negative area, holes a non-positive one (reversing a closed ring
/// keeps its first vertex).
fn wind(polygon: &Polygon<f64>) -> Cow<'_, Polygon<f64>> {
    let exterior_reversed = signed_area_sign(polygon.exterior()) < 0;
    if !exterior_reversed && polygon.interiors().iter().all(|hole| signed_area_sign(hole) <= 0) {
        return Cow::Borrowed(polygon);
    }
    let reversed = |ring: &LineString<f64>, reverse: bool| {
        let mut coords = ring.0.clone();
        if reverse {
            coords.reverse();
        }
        LineString(coords)
    };
    let exterior = reversed(polygon.exterior(), exterior_reversed);
    let holes = polygon.interiors().iter().map(|hole| reversed(hole, signed_area_sign(hole) > 0)).collect();
    Cow::Owned(Polygon::new(exterior, holes))
}

/// `TessellationUtils.tessellatePolygon`: earcut triangle indices (offset by `index_offset`) and the number of
/// vertices of the polygon (without closing points).
fn tessellate_polygon(polygon: &Polygon<f64>, index_offset: i32) -> (Vec<i32>, i32) {
    let mut coords = Vec::new();
    let mut hole_indices = Vec::new();
    let ring_coords = |ring: &LineString<f64>| -> Vec<Coord<f64>> { ring.0[..ring.0.len().saturating_sub(1)].to_vec() };
    let shell = ring_coords(polygon.exterior());
    let mut num_vertices = polygon.exterior().0.len() as i32 - 1;
    for c in &shell {
        coords.push(c.x);
        coords.push(c.y);
    }
    for hole in polygon.interiors() {
        hole_indices.push(num_vertices);
        num_vertices += hole.0.len() as i32 - 1;
        for c in ring_coords(hole) {
            coords.push(c.x);
            coords.push(c.y);
        }
    }
    let indices = earcut::earcut(&coords, &hole_indices);
    (indices.into_iter().map(|i| i + index_offset).collect(), num_vertices)
}

/// `zigZagDeltaEncodeVertices`.
fn zigzag_delta_encode_vertices(vertices: &[(i32, i32)]) -> Vec<i32> {
    let mut out = Vec::with_capacity(vertices.len() * 2);
    let (mut px, mut py) = (0i32, 0i32);
    for &(x, y) in vertices {
        out.push(zigzag(x.wrapping_sub(px)) as i32);
        out.push(zigzag(y.wrapping_sub(py)) as i32);
        px = x;
        py = y;
    }
    out
}

/// `encodeVertexBuffer`: a stream of componentwise delta encoded vertices. With `fast_pfor`, varints are used instead
/// if they are smaller.
fn encode_vertex_buffer(out: &mut Vec<u8>, values: &[i32], fast_pfor: bool) {
    let header = |out: &mut Vec<u8>, technique: PhysicalLevelTechnique, size: usize| {
        StreamMetadata::new(
            PhysicalStreamType::Data,
            Some(LogicalStreamType::Dictionary(DictionaryType::Vertex)),
            LogicalLevelTechnique::ComponentwiseDelta,
            LogicalLevelTechnique::None,
            technique,
            values.len() as u32,
            size as u32,
        )
        .encode_into(out)
    };
    let varint_size: usize = values.iter().map(|&v| varint_size(v as u32)).sum();
    if fast_pfor {
        let encoded = fastpfor::encode(&values.iter().map(|&v| v as u32).collect::<Vec<_>>());
        if encoded.len() <= varint_size {
            header(out, PhysicalLevelTechnique::FastPfor, encoded.len());
            out.extend_from_slice(&encoded);
            return;
        }
    }
    header(out, PhysicalLevelTechnique::Varint, varint_size);
    for &v in values {
        put_varint(out, v as u32);
    }
}

fn length_stream(out: &mut Vec<u8>, values: &[i32], fast_pfor: bool, length_type: Option<LengthType>) {
    encode_int_stream(
        out,
        values,
        fast_pfor,
        false,
        PhysicalStreamType::Length,
        length_type.map(LogicalStreamType::Length),
    );
}

fn offset_stream(out: &mut Vec<u8>, values: &[i32], fast_pfor: bool, offset_type: OffsetType) {
    encode_int_stream(
        out,
        values,
        fast_pfor,
        false,
        PhysicalStreamType::Offset,
        Some(LogicalStreamType::Offset(offset_type)),
    );
}

/// The curve codes of `vertices`, computed in a separate (vectorizable) loop.
fn curve_codes(vertices: &[(i32, i32)], code: impl Fn(i32, i32) -> i32) -> std::vec::IntoIter<i32> {
    let mut codes = vec![0i32; vertices.len()];
    for (c, &(x, y)) in codes.iter_mut().zip(vertices) {
        *c = code(x, y);
    }
    codes.into_iter()
}

/// `code << 32 | position` with the (signed) code's order preserved.
#[inline]
fn sort_key(code: i32, position: usize) -> u64 {
    (((code ^ i32::MIN) as u32 as u64) << 32) | position as u64
}

/// Sorts keys made by [`sort_key`] in position order (the same order as `keys.sort_unstable()`, since positions
/// are unique): a stable LSD radix sort on the code bits that vary, or a comparison sort for short inputs.
fn sort_keys(keys: &mut Vec<u64>) {
    const MAX_DIGIT_BITS: u32 = 11;
    const MAX_PASSES: usize = 32usize.div_ceil(MAX_DIGIT_BITS as usize);
    if keys.len() < 256 {
        keys.sort_unstable();
        return;
    }
    let (mut min, mut max) = (u32::MAX, 0u32);
    for &k in keys.iter() {
        let code = (k >> 32) as u32;
        min = min.min(code);
        max = max.max(code);
    }
    let bits = 32 - (max - min).leading_zeros();
    if bits == 0 {
        // all codes equal: already in position order
        return;
    }
    let passes = bits.div_ceil(MAX_DIGIT_BITS);
    let digit_bits = bits.div_ceil(passes);
    let mask = (1u32 << digit_bits) - 1;
    // the histograms of all passes in one read
    let mut counts = vec![[0u32; 1 << MAX_DIGIT_BITS]; passes as usize];
    for &k in keys.iter() {
        let code = (k >> 32) as u32 - min;
        for (pass, histogram) in counts.iter_mut().enumerate() {
            histogram[((code >> (pass as u32 * digit_bits)) & mask) as usize] += 1;
        }
    }
    debug_assert!(counts.len() <= MAX_PASSES);
    let mut from = std::mem::take(keys);
    let mut to = vec![0u64; from.len()];
    for (pass, histogram) in counts.iter_mut().enumerate() {
        let shift = pass as u32 * digit_bits;
        let mut sum = 0;
        for c in histogram[..=mask as usize].iter_mut() {
            let count = *c;
            *c = sum;
            sum += count;
        }
        for &k in &from {
            let d = ((((k >> 32) as u32 - min) >> shift) & mask) as usize;
            to[histogram[d] as usize] = k;
            histogram[d] += 1;
        }
        std::mem::swap(&mut from, &mut to);
    }
    *keys = from;
}

/// For sorted `keys` (see [`sort_key`]), calls `f(position, run, end)` for each key with the index and the end
/// (exclusive) of the run of keys with the same code.
fn for_each_run(keys: &[u64], mut f: impl FnMut(usize, usize, usize)) {
    let (mut run, mut start) = (0, 0);
    while start < keys.len() {
        let code = keys[start] >> 32;
        let mut end = start + 1;
        while end < keys.len() && keys[end] >> 32 == code {
            end += 1;
        }
        for &k in &keys[start..end] {
            f((k & 0xFFFF_FFFF) as usize, run, end);
        }
        run += 1;
        start = end;
    }
}

/// `code << 32 | position` of every vertex, sorted (a stable sort by code).
fn sorted_keys(vertices: &[(i32, i32)], code: impl Fn(i32, i32) -> i32) -> Vec<u64> {
    let mut keys: Vec<u64> = Vec::with_capacity(vertices.len());
    keys.extend(curve_codes(vertices, code).enumerate().map(|(i, c)| sort_key(c, i)));
    sort_keys(&mut keys);
    keys
}

/// The offset and vertex streams of the Hilbert sorted vertex dictionary (`addVerticesToDictionary`), or `None` if
/// the vertices don't repeat at least twice on average.
fn hilbert_dictionary(vertices: &[(i32, i32)], curve: CurveParams, fast_pfor: bool) -> Option<Vec<u8>> {
    let keys = sorted_keys(vertices, |x, y| curve.hilbert(x, y));
    let mut offsets = vec![0i32; vertices.len()];
    let mut dictionary = Vec::new();
    for_each_run(&keys, |position, run, _| {
        offsets[position] = run as i32;
        if run == dictionary.len() {
            dictionary.push(vertices[position]);
        }
    });
    // the curve is a bijection over the supported range, so these are the distinct vertices
    if vertices.len() < 2 * dictionary.len() {
        return None;
    }
    let mut out = Vec::new();
    offset_stream(&mut out, &offsets, fast_pfor, OffsetType::Vertex);
    encode_vertex_buffer(&mut out, &zigzag_delta_encode_vertices(&dictionary), fast_pfor);
    Some(out)
}

/// The offset and code streams of the Morton dictionary (`addVerticesToMortonDictionary`, which keeps duplicates).
fn morton_dictionary(vertices: &[(i32, i32)], curve: CurveParams, fast_pfor: bool) -> Vec<u8> {
    let keys = sorted_keys(vertices, |x, y| curve.morton(x, y));
    let codes: Vec<i32> = keys.iter().map(|&k| (k >> 32) as u32 as i32 ^ i32::MIN).collect();
    // each vertex's offset is the last position of its code (Java's index map keeps the last put)
    let mut offsets = vec![0i32; vertices.len()];
    for_each_run(&keys, |position, _, end| offsets[position] = end as i32 - 1);
    let mut out = Vec::new();
    offset_stream(&mut out, &offsets, fast_pfor, OffsetType::Vertex);
    encode_morton_stream(&mut out, &codes, curve.num_bits, curve.coordinate_shift as u32, fast_pfor);
    out
}

/// `GeometryEncoder.encodeGeometryColumn` (without feature sorting: `SortSettings.isSortable` is never set by
/// Planetiler). With `tessellate`, a column of only polygons and multipolygons gets triangle and index streams (and,
/// with `encode_polygon_outlines`, the topology streams).
pub fn encode_geometry_column(
    geometries: &[&Geometry<f64>],
    fast_pfor: bool,
    use_morton_encoding: bool,
    tessellate: bool,
    encode_polygon_outlines: bool,
) -> anyhow::Result<EncodedGeometryColumn> {
    let t = Topology::build(geometries, tessellate)?;
    let mut plain = Vec::new();
    encode_vertex_buffer(&mut plain, &zigzag_delta_encode_vertices(&t.vertices), fast_pfor);

    let mut out = Vec::new();
    length_stream(&mut out, &t.geometry_types, fast_pfor, None);
    let mut num_streams = 1;
    let mut topology_stream = |out: &mut Vec<u8>, values: &[i32], length_type: LengthType| {
        if !values.is_empty() {
            length_stream(out, values, fast_pfor, Some(length_type));
            num_streams += 1;
        }
    };
    // Pre-tessellation is only used if all geometries in the column are Polygons or MultiPolygons
    let pretessellated = tessellate && t.geometry_types.iter().all(|&g| g == POLYGON || g == MULTIPOLYGON);
    if !pretessellated || encode_polygon_outlines {
        topology_stream(&mut out, &t.num_geometries, LengthType::Geometries);
        topology_stream(&mut out, &t.num_parts, LengthType::Parts);
        topology_stream(&mut out, &t.num_rings, LengthType::Rings);
    }
    if pretessellated {
        topology_stream(&mut out, &t.num_triangles, LengthType::Triangles);
        if !t.index_buffer.is_empty() {
            offset_stream(&mut out, &t.index_buffer, fast_pfor, OffsetType::Index);
            num_streams += 1;
        }
        out.extend_from_slice(&plain);
        return Ok(EncodedGeometryColumn { num_streams: num_streams + 1, encoded: out });
    }

    let (mut min, mut max) = (i32::MAX, i32::MIN);
    for &(x, y) in &t.vertices {
        min = min.min(x).min(y);
        max = max.max(x).max(y);
    }
    let (mut dictionary, mut morton) = (None, None);
    if CurveParams::is_range_supported(min, max) {
        let curve = CurveParams::new(min, max);
        dictionary = hilbert_dictionary(&t.vertices, curve, fast_pfor);
        // the Morton dictionary is only tried along with the Hilbert one
        if use_morton_encoding && dictionary.is_some() {
            morton = Some(morton_dictionary(&t.vertices, curve, fast_pfor));
        }
    }
    // A dictionary has to be strictly smaller than both other candidates
    let smaller = |a: &Option<Vec<u8>>, b: &Option<Vec<u8>>| {
        a.as_ref().is_some_and(|a| a.len() < plain.len() && b.as_ref().is_none_or(|b| a.len() < b.len()))
    };
    let chosen = if smaller(&dictionary, &morton) {
        dictionary.as_ref()
    } else if smaller(&morton, &dictionary) {
        morton.as_ref()
    } else {
        None
    };
    out.extend_from_slice(chosen.map_or(&plain[..], |c| c));
    num_streams += if chosen.is_some() { 2 } else { 1 };
    Ok(EncodedGeometryColumn { num_streams, encoded: out })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_keys_matches_sort_unstable() {
        let mut state = 3u64;
        let mut next = move || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) as i32
        };
        for (len, range) in
            [(10, 100), (255, 1 << 20), (256, 7), (300, 1 << 26), (400, 1), (5000, 1000), (70_000, i32::MAX)]
        {
            let codes: Vec<i32> = (0..len).map(|i| if i % 5 == 0 { -next() % range } else { next() % range }).collect();
            let mut keys: Vec<u64> = codes.iter().enumerate().map(|(i, &c)| sort_key(c, i)).collect();
            let mut expected = keys.clone();
            expected.sort_unstable();
            sort_keys(&mut keys);
            assert_eq!(expected, keys);
        }
    }

    #[test]
    fn curve_params() {
        let c = CurveParams::new(0, 4096);
        assert_eq!(13, c.num_bits);
        assert_eq!(0, c.coordinate_shift);
        let c = CurveParams::new(-128, 4223);
        assert_eq!(128, c.coordinate_shift);
        assert_eq!(13, c.num_bits);
        assert_eq!(CurveParams::new(0, 4095).num_bits, 12);
        assert_eq!(CurveParams::new(0, 0).num_bits, 0);
    }

    #[test]
    fn morton_matches_bit_loop() {
        let slow = |c: &CurveParams, x: i32, y: i32| {
            let sx = x.wrapping_add(c.coordinate_shift);
            let sy = y.wrapping_add(c.coordinate_shift);
            let mut code = 0i32;
            for i in 0..c.num_bits {
                let bit = 1i32.wrapping_shl(i);
                code |= (sx & bit).wrapping_shl(i) | (sy & bit).wrapping_shl(i + 1);
            }
            code
        };
        for (min, max) in [(0, 0), (0, 1), (0, 4095), (0, 4096), (-128, 4223), (-1000, 60_000), (0, 65_535)] {
            let c = CurveParams::new(min, max);
            for x in (min..=max).step_by(((max - min) as usize / 300).max(1)) {
                for y in [min, max, (min + max) / 2, x, max - (x - min)] {
                    assert_eq!(slow(&c, x, y), c.morton(x, y), "{min} {max} {x} {y}");
                }
            }
        }
    }

    #[test]
    fn morton() {
        let c = CurveParams::new(0, 3);
        assert_eq!(0, c.morton(0, 0));
        assert_eq!(1, c.morton(1, 0));
        assert_eq!(2, c.morton(0, 1));
        assert_eq!(3, c.morton(1, 1));
        assert_eq!(15, c.morton(3, 3));
    }

    #[test]
    fn hilbert() {
        // level 1 curve: (0,0) -> 0, (0,1) -> 1, (1,1) -> 2, (1,0) -> 3
        assert_eq!(0, hilbert_xy_to_index(1, 0, 0));
        assert_eq!(1, hilbert_xy_to_index(1, 0, 1));
        assert_eq!(2, hilbert_xy_to_index(1, 1, 1));
        assert_eq!(3, hilbert_xy_to_index(1, 1, 0));
    }
}
