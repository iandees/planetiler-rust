//! Port of `reader/ShapefileReader.java`: reads features from the geometries contained in an ESRI shapefile.
//!
//! Java delegates to GeoTools' `ShapefileDataStore`. This is a self-contained streaming reader for the `.shp`
//! (geometries) and `.dbf` (attributes) files, plus `.prj` (coordinate reference system) and `.cpg` (attribute
//! charset). Inputs can be a `.shp` file on disk, a path inside a `.zip` file (as returned by
//! [`walk_path_with_pattern`](crate::util::file_utils::walk_path_with_pattern), for example
//! `water-polygons.zip/water-polygons/water_polygons.shp`), or a `.zip` file containing a single shapefile. Zip entries
//! are streamed without being extracted.
//!
//! Records are read sequentially by one thread and decoded/reprojected in parallel by a pool of decode threads, then
//! emitted to the consumer in file order.
//!
//! Point shapefiles produce `Point`s, multipoint shapefiles `MultiPoint`s, polyline shapefiles `MultiLineString`s and
//! polygon shapefiles `MultiPolygon`s, assembling polygon rings with
//! [`shapefile_polygon_handler`](crate::reader::shapefile_polygon_handler) (clockwise rings are shells,
//! counter-clockwise rings are holes assigned to the smallest shell that contains them).
//!
//! DBF attributes map to: `C` -> trimmed string (null if it starts with a null byte), `N` without decimals -> integer,
//! `N`/`F` with decimals or values that don't fit an integer -> double, `L` -> boolean, `D` -> `YYYY-MM-DD` string and
//! `@`/`T` -> ISO 8601 string (Java uses `java.util.Date`), `I`/`+` -> integer, `O` -> double, `B` -> null, anything
//! else -> string. Blank numbers and dates and invalid dates are null.
//!
//! See the [ESRI Shapefile Specification](https://www.esri.com/content/dam/esrisites/sitecore-archive/Files/Pdfs/library/whitepapers/pdfs/shapefile.pdf).

use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufReader, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{NaiveDate, NaiveTime, SecondsFormat};
use geo_types::{Coord, Geometry, LineString, MultiLineString, MultiPoint, Point, Polygon};
use tracing::warn;

use crate::config::bounds::Bounds;
use crate::geo::crs::{Crs, MathTransform, decode_crs, find_math_transform};
use crate::geo::envelope::Envelope;
use crate::reader::dbf_charset::Charset;
use crate::reader::shapefile_options::ShapefileOptions;
use crate::reader::shapefile_polygon_handler;
use crate::reader::simple_reader::{
    FeatureSink, ReaderFeature, SimpleReader, default_decode_threads, inverse_transform_envelope,
};
use crate::util::file_utils;
use crate::util::zip_entry_reader::{self, ZipEntryReader};
use crate::value::{Tags, Value};

/// Where the shapefile components live.
#[derive(Clone, Debug)]
enum Input {
    Disk { shp: PathBuf, dbf: Option<PathBuf> },
    Zip { zip: PathBuf, shp: String, dbf: Option<String> },
}

/// A column in a dbf file.
#[derive(Clone, Debug)]
struct DbfField {
    name: String,
    kind: u8,
    offset: usize,
    length: usize,
    decimals: u8,
}

#[derive(Clone, Debug, Default)]
struct DbfHeader {
    header_length: usize,
    record_length: usize,
    records: usize,
    fields: Vec<DbfField>,
}

/// Reads features from an ESRI shapefile.
pub struct ShapefileReader {
    source_name: String,
    layer: std::sync::Arc<str>,
    input: Input,
    transform: Option<MathTransform>,
    /// Only include records whose bounding box intersects this envelope (in the source CRS).
    source_filter: Option<Envelope>,
    charset: Charset,
    dbf: DbfHeader,
    decode_threads: usize,
    /// Leave out attributes with an empty string value.
    empty_strings_as_null: bool,
    /// Feature IDs start counting from this offset, see [`SimpleReader::set_feature_id_offset`].
    id_offset: i64,
    /// Records that passed `source_filter`, kept by [`SimpleReader::feature_count`] so that
    /// [`SimpleReader::read_features`] does not have to read (and inflate) the whole file again.
    filtered: Mutex<Option<Vec<RawBatch>>>,
}

/// Keep at most this many bytes of filtered records between counting and reading.
const MAX_CACHED_BYTES: usize = 512 << 20;

impl ShapefileReader {
    /// Opens the shapefile at `input`, reading all features. `source_projection` overrides the CRS from the `.prj`
    /// file.
    pub fn new(source_projection: Option<&str>, source_name: &str, input: &Path) -> Result<ShapefileReader> {
        Self::with_bounds(source_projection, source_name, input, &Bounds::world())
    }

    /// Opens the shapefile at `input`, only reading features whose bounding box intersects `bounds`.
    pub fn with_bounds(
        source_projection: Option<&str>,
        source_name: &str,
        input: &Path,
        bounds: &Bounds,
    ) -> Result<ShapefileReader> {
        let options = ShapefileOptions::default().with_projection(source_projection);
        Self::with_options(source_name, input, bounds, &options)
    }

    /// Opens the shapefile at `input`, only reading features whose bounding box intersects `bounds`, with the
    /// projection override and attribute changes from `options` (`options.glob_pattern` only applies to
    /// [`Planetiler::add_shapefile_source_with_options`](crate::planetiler::Planetiler), not here).
    pub fn with_options(
        source_name: &str,
        input: &Path,
        bounds: &Bounds,
        options: &ShapefileOptions,
    ) -> Result<ShapefileReader> {
        let source_projection = options.projection.as_deref();
        let input_desc = resolve_input(input)?;
        let layer = match &input_desc {
            Input::Disk { shp, .. } => file_name(shp),
            Input::Zip { shp, .. } => shp.rsplit('/').next().unwrap_or(shp).to_string(),
        };
        let layer = strip_suffix_ignore_case(&layer, ".shp").to_string();

        let prj = read_sibling(&input_desc, "prj")?.map(|b| String::from_utf8_lossy(&b).into_owned());
        let cpg = read_sibling(&input_desc, "cpg")?.map(|b| String::from_utf8_lossy(&b).into_owned());
        let charset = match options.charset.as_deref() {
            Some(name) => Charset::for_name(name).with_context(|| format!("Unknown charset \"{name}\""))?,
            None => cpg.as_deref().and_then(|cpg| Charset::from_cpg(cpg, input)).unwrap_or(Charset::LATIN1),
        };

        let source_crs = match prj.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(wkt) => match Crs::parse_wkt(wkt) {
                Ok(crs) => Some(crs),
                Err(e) if source_projection.is_some() => {
                    warn!("Failed to parse projection from {} ({e}), using {source_projection:?}", file_name(input));
                    None
                }
                Err(e) => return Err(e).context(format!("Bad reference system in {}", input.display())),
            },
            None => None,
        };
        let source_crs = match source_projection {
            Some(proj) => decode_crs(proj, source_crs.as_ref()).context("Bad reference system")?,
            None => source_crs.unwrap_or_else(|| {
                warn!("No .prj file found for {}, assuming EPSG:4326", input.display());
                Crs::wgs84()
            }),
        };
        let transform = find_math_transform(&source_crs, &Crs::wgs84(), None);
        let source_filter = if bounds.is_world() {
            None
        } else if transform.is_identity() {
            Some(bounds.lat_lon())
        } else {
            inverse_transform_envelope(&transform, &bounds.lat_lon())
        };
        let transform = if transform.is_identity() { None } else { Some(transform) };

        let mut dbf = read_dbf_header(&input_desc, charset)?;
        if options.lowercase_attribute_names {
            for field in &mut dbf.fields {
                field.name = field.name.to_lowercase();
            }
        }
        Ok(ShapefileReader {
            source_name: source_name.to_string(),
            layer: layer.into(),
            input: input_desc,
            transform,
            source_filter,
            charset,
            dbf,
            decode_threads: default_decode_threads(),
            empty_strings_as_null: options.empty_strings_as_null,
            id_offset: 0,
            filtered: Mutex::new(None),
        })
    }

    /// Sets the number of threads used to decode geometries and attributes.
    pub fn with_decode_threads(mut self, threads: usize) -> Self {
        self.decode_threads = threads.max(1);
        self
    }

    /// Name of the layer features are emitted to (the `.shp` file name without extension).
    pub fn layer(&self) -> &str {
        &self.layer
    }

    /// Opens the `.shp` and `.dbf` streams and invokes `f` with them.
    fn with_streams<T>(&self, f: impl FnOnce(&mut dyn Read, Option<&mut dyn Read>) -> Result<T>) -> Result<T> {
        const BUF: usize = 1 << 20;
        match &self.input {
            Input::Disk { shp, dbf } => {
                let mut shp = BufReader::with_capacity(BUF, std::fs::File::open(shp)?);
                match dbf {
                    Some(dbf) => {
                        let mut dbf = BufReader::with_capacity(BUF, std::fs::File::open(dbf)?);
                        f(&mut shp, Some(&mut dbf))
                    }
                    None => f(&mut shp, None),
                }
            }
            Input::Zip { zip, shp, dbf } => {
                // the .shp entry is usually the large one: inflate it on a background thread
                let mut shp = zip_entry_reader::open_with_read_ahead(zip, shp)?;
                match dbf {
                    Some(dbf) => {
                        let mut dbf = BufReader::with_capacity(BUF, ZipEntryReader::open(zip, dbf)?);
                        f(&mut shp, Some(&mut dbf))
                    }
                    None => f(&mut shp, None),
                }
            }
        }
    }

    /// Reads raw records sequentially, sending batches of records that pass the filters to `emit`. Returns `false` from
    /// `emit` to stop reading.
    fn scan(&self, emit: &mut dyn FnMut(RawBatch) -> bool) -> Result<()> {
        const BATCH_BYTES: usize = 4 << 20;
        const BATCH_RECORDS: usize = 4096;
        let record_length = self.dbf.record_length;
        let header_length = self.dbf.header_length;
        let dbf_records = self.dbf.records;
        let warned_multipatch = AtomicBool::new(false);
        self.with_streams(|shp, dbf| {
            let mut header = [0u8; 100];
            shp.read_exact(&mut header).context("reading shapefile header")?;
            if i32::from_be_bytes(header[0..4].try_into().unwrap()) != 9994 {
                bail!("Not a shapefile: bad file code");
            }
            // the header holds the file size in 16-bit words
            let file_bytes = 2 * u64::from(u32::from_be_bytes(header[24..28].try_into().unwrap()));
            let mut position = header.len() as u64;
            let mut dbf = dbf;
            if let Some(dbf) = dbf.as_deref_mut() {
                io::copy(&mut dbf.take(header_length as u64), &mut io::sink())?;
            }
            let mut id = 0i64;
            let mut seq = 0usize;
            let mut batch = RawBatch::new(seq);
            let mut record_count = 0usize;
            while position < file_bytes {
                let mut record_header = [0u8; 8];
                let read = read_fully(shp, &mut record_header)?;
                if read < record_header.len() {
                    self.warn_truncated(position + read as u64);
                    break;
                }
                let content_length = i32::from_be_bytes(record_header[4..8].try_into().unwrap());
                if content_length < 0 {
                    bail!("Invalid shapefile record length {content_length}");
                }
                let content_length = content_length as usize * 2;
                let shp_start = batch.shp.len();
                batch.shp.resize(shp_start + content_length, 0);
                let read = read_fully(shp, &mut batch.shp[shp_start..]).context("reading shapefile record")?;
                position += record_header.len() as u64 + read as u64;
                if read < content_length {
                    self.warn_truncated(position);
                    batch.shp.truncate(shp_start);
                    break;
                }
                record_count += 1;
                let dbf_start = batch.dbf.len();
                if let Some(dbf) = dbf.as_deref_mut() {
                    batch.dbf.resize(dbf_start + record_length, 0);
                    // read the .shp and .dbf in lockstep so a record that can't be decoded later never shifts the
                    // attributes of the records after it
                    if record_count > dbf_records
                        || read_fully(dbf, &mut batch.dbf[dbf_start..])? < record_length
                        || batch.dbf[dbf_start] == 0x1A
                    {
                        bail!(
                            ".dbf file for {} has fewer records than the .shp file (ended after {} records)",
                            self.layer,
                            record_count - 1
                        );
                    }
                }
                let shp_range = shp_start..batch.shp.len();
                let dbf_range = dbf_start..batch.dbf.len();
                let deleted = batch.dbf.get(dbf_start) == Some(&b'*');
                let content = &batch.shp[shp_range.clone()];
                let shape_type =
                    if content.len() >= 4 { i32::from_le_bytes(content[0..4].try_into().unwrap()) } else { 0 };
                let include = !deleted
                    && shape_type != 0
                    && if shape_type == 31 {
                        if !warned_multipatch.swap(true, Ordering::Relaxed) {
                            warn!("MultiPatch shapes are not supported, skipping them in {}", self.layer);
                        }
                        false
                    } else {
                        match &self.source_filter {
                            // a record too short to have a bounding box is left for decoding to report
                            Some(filter) => record_envelope(shape_type, content).is_none_or(|e| e.intersects(filter)),
                            None => true,
                        }
                    };
                if include {
                    id += 1;
                    batch.records.push(RawRecord { id, number: record_count, shp: shp_range, dbf: dbf_range });
                } else {
                    batch.shp.truncate(shp_start);
                    batch.dbf.truncate(dbf_start);
                }
                if batch.shp.len() >= BATCH_BYTES || batch.records.len() >= BATCH_RECORDS {
                    seq += 1;
                    let full = std::mem::replace(&mut batch, RawBatch::new(seq));
                    if !emit(full) {
                        return Ok(());
                    }
                }
            }
            if !batch.records.is_empty() {
                emit(batch);
            }
            Ok(())
        })
    }

    fn decode_batch(&self, batch: &RawBatch) -> Result<Vec<ReaderFeature>> {
        let mut result = Vec::with_capacity(batch.records.len());
        for record in &batch.records {
            let content = &batch.shp[record.shp.clone()];
            let geometry = match decode_shape(content, self.transform.as_ref()) {
                Ok(Some(geometry)) => geometry,
                Ok(None) => continue,
                // a broken record in the input (including one that can't be reprojected) isn't fatal
                Err(e) => {
                    warn!(
                        "Skipping record {} of {} with a geometry that can't be read: {e:#}",
                        record.number, self.layer
                    );
                    continue;
                }
            };
            let tags = self.decode_attributes(&batch.dbf[record.dbf.clone()]);
            result.push(ReaderFeature {
                geometry,
                tags,
                source_layer: Some(self.layer.clone()),
                id: self.id_offset + record.id,
            });
        }
        Ok(result)
    }

    fn warn_truncated(&self, position: u64) {
        warn!("Stopping at byte {position} of {} since the file ends in the middle of a record", self.layer);
    }

    fn decode_attributes(&self, record: &[u8]) -> Tags {
        let mut tags = crate::value::tags_with_capacity(self.dbf.fields.len());
        for field in &self.dbf.fields {
            let value = record
                .get(field.offset..field.offset + field.length)
                .map_or(Value::Null, |bytes| decode_dbf_value(field, bytes, self.charset));
            if self.empty_strings_as_null && matches!(&value, Value::String(s) if s.is_empty()) {
                continue;
            }
            tags.insert(field.name.clone(), value);
        }
        tags
    }
}

impl SimpleReader for ShapefileReader {
    fn source_name(&self) -> &str {
        &self.source_name
    }

    fn set_feature_id_offset(&mut self, id_offset: i64) {
        self.id_offset = id_offset;
    }

    fn feature_count(&self) -> Result<u64> {
        if self.source_filter.is_none() {
            // the .shx only has record headers, the .dbf can have a different number of records
            if let Some(shx) = read_sibling(&self.input, "shx")? {
                return Ok((shx.len().saturating_sub(100) / 8) as u64);
            }
        }
        let mut count = 0;
        let mut bytes = 0;
        let mut batches = Some(vec![]);
        self.scan(&mut |batch| {
            count += batch.records.len() as u64;
            bytes += batch.shp.len() + batch.dbf.len();
            if bytes > MAX_CACHED_BYTES {
                batches = None;
            }
            if let Some(batches) = &mut batches {
                batches.push(batch);
            }
            true
        })?;
        *self.filtered.lock() = batches;
        Ok(count)
    }

    fn read_features(&self, next: &mut FeatureSink<'_>) -> Result<()> {
        let threads = self.decode_threads;
        // records kept by feature_count, or else read them from the file
        let cached = self.filtered.lock().take();
        let produce = |emit: &mut dyn FnMut(RawBatch) -> bool| -> Result<()> {
            match cached {
                Some(batches) => {
                    for batch in batches {
                        if !emit(batch) {
                            break;
                        }
                    }
                    Ok(())
                }
                None => self.scan(emit),
            }
        };
        if threads <= 1 {
            let mut error = None;
            produce(&mut |batch| match self.decode_batch(&batch) {
                Ok(features) => {
                    for feature in features {
                        if let Err(e) = next(feature) {
                            error = Some(e);
                            return false;
                        }
                    }
                    true
                }
                Err(e) => {
                    error = Some(e);
                    false
                }
            })?;
            return error.map_or(Ok(()), Err);
        }

        std::thread::scope(|scope| -> Result<()> {
            let (raw_tx, raw_rx) = crossbeam_channel::bounded::<RawBatch>(threads * 2);
            let (decoded_tx, decoded_rx) =
                crossbeam_channel::bounded::<(usize, Result<Vec<ReaderFeature>>)>(threads * 2);
            let reader = scope.spawn(move || produce(&mut |batch| raw_tx.send(batch).is_ok()));
            for _ in 0..threads {
                let raw_rx = raw_rx.clone();
                let decoded_tx = decoded_tx.clone();
                scope.spawn(move || {
                    for batch in raw_rx {
                        let result = self.decode_batch(&batch);
                        if decoded_tx.send((batch.seq, result)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(raw_rx);
            drop(decoded_tx);
            let result = emit_in_order(decoded_rx, next);
            let read_result = reader.join().map_err(|_| anyhow!("shapefile reader thread panicked"))?;
            result.and(read_result)
        })
    }
}

/// Receives `(sequence, batch)` pairs in any order and emits batches to `next` in sequence order. Dropping the
/// receiver on error stops the producers.
pub(crate) fn emit_in_order(
    rx: crossbeam_channel::Receiver<(usize, Result<Vec<ReaderFeature>>)>,
    next: &mut FeatureSink<'_>,
) -> Result<()> {
    let mut pending: BTreeMap<usize, Vec<ReaderFeature>> = BTreeMap::new();
    let mut expected = 0usize;
    for (seq, batch) in rx {
        pending.insert(seq, batch?);
        while let Some(features) = pending.remove(&expected) {
            for feature in features {
                next(feature)?;
            }
            expected += 1;
        }
    }
    for (_, features) in pending {
        for feature in features {
            next(feature)?;
        }
    }
    Ok(())
}

struct RawRecord {
    /// Feature id, counting only the records that were kept.
    id: i64,
    /// 1-based record number in the `.shp` file.
    number: usize,
    shp: Range<usize>,
    dbf: Range<usize>,
}

struct RawBatch {
    seq: usize,
    shp: Vec<u8>,
    dbf: Vec<u8>,
    records: Vec<RawRecord>,
}

impl RawBatch {
    fn new(seq: usize) -> RawBatch {
        RawBatch { seq, shp: Vec::new(), dbf: Vec::new(), records: Vec::new() }
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn strip_suffix_ignore_case<'a>(s: &'a str, suffix: &str) -> &'a str {
    if s.len() >= suffix.len() && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix) {
        &s[..s.len() - suffix.len()]
    } else {
        s
    }
}

fn open_zip(zip: &Path) -> Result<zip::ZipArchive<BufReader<std::fs::File>>> {
    let file = std::fs::File::open(zip).with_context(|| format!("opening {}", zip.display()))?;
    Ok(zip::ZipArchive::new(BufReader::new(file))?)
}

/// Figure out where the `.shp` and `.dbf` files are for `input`.
fn resolve_input(input: &Path) -> Result<Input> {
    if file_utils::has_extension(input, "zip") && input.is_file() {
        let entries = file_utils::list_zip_entries(input)?;
        let shp = entries
            .iter()
            .find(|e| e.to_ascii_lowercase().ends_with(".shp"))
            .ok_or_else(|| anyhow!("No .shp file found inside {}", input.display()))?
            .clone();
        let dbf = find_zip_sibling(&entries, &shp, "dbf");
        return Ok(Input::Zip { zip: input.to_path_buf(), shp, dbf });
    }
    if let Some((zip, entry)) = file_utils::split_zip_path(input) {
        let entries = file_utils::list_zip_entries(&zip)?;
        let entry = entry.trim_start_matches('/').to_string();
        if !entries.contains(&entry) {
            bail!("{entry} not found in {}", zip.display());
        }
        let dbf = find_zip_sibling(&entries, &entry, "dbf");
        return Ok(Input::Zip { zip, shp: entry, dbf });
    }
    if !input.is_file() {
        bail!("Shapefile not found: {}", input.display());
    }
    let dbf = find_disk_sibling(input, "dbf");
    Ok(Input::Disk { shp: input.to_path_buf(), dbf })
}

fn find_zip_sibling(entries: &[String], shp: &str, extension: &str) -> Option<String> {
    let stem = &shp[..shp.len() - 4];
    entries
        .iter()
        .find(|e| {
            e.len() == shp.len()
                && e.starts_with(stem)
                && e[stem.len()..].eq_ignore_ascii_case(&format!(".{extension}"))
        })
        .cloned()
}

fn find_disk_sibling(shp: &Path, extension: &str) -> Option<PathBuf> {
    [extension.to_ascii_lowercase(), extension.to_ascii_uppercase()]
        .into_iter()
        .map(|ext| shp.with_extension(ext))
        .find(|p| p.is_file())
}

/// Reads a small sibling file (`.prj`, `.cpg`, `.shx`) fully, if it exists.
fn read_sibling(input: &Input, extension: &str) -> Result<Option<Vec<u8>>> {
    match input {
        Input::Disk { shp, .. } => match find_disk_sibling(shp, extension) {
            Some(path) => Ok(Some(std::fs::read(path)?)),
            None => Ok(None),
        },
        Input::Zip { zip, shp, .. } => {
            let entries = file_utils::list_zip_entries(zip)?;
            match find_zip_sibling(&entries, shp, extension) {
                Some(entry) => Ok(Some(file_utils::read_zip_entry(zip, &entry)?)),
                None => Ok(None),
            }
        }
    }
}

fn read_dbf_header(input: &Input, charset: Charset) -> Result<DbfHeader> {
    fn parse(reader: &mut dyn Read, charset: Charset) -> Result<DbfHeader> {
        let mut header = [0u8; 32];
        reader.read_exact(&mut header).context("reading dbf header")?;
        let records = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let header_length = u16::from_le_bytes(header[8..10].try_into().unwrap()) as usize;
        let record_length = u16::from_le_bytes(header[10..12].try_into().unwrap()) as usize;
        let mut rest = vec![0u8; header_length.saturating_sub(32)];
        reader.read_exact(&mut rest).context("reading dbf field descriptors")?;
        let mut fields = vec![];
        let mut names = HashSet::new();
        let mut offset = 1; // deletion flag
        for descriptor in rest.as_chunks::<32>().0 {
            if descriptor[0] == 0x0D {
                break;
            }
            let name_end = descriptor[..11].iter().position(|&b| b == 0).unwrap_or(11);
            let base = java_trim(&charset.decode(&descriptor[..name_end])).to_string();
            let kind = descriptor[11].to_ascii_uppercase();
            let length = descriptor[16] as usize;
            let decimals = descriptor[17];
            // a field without bytes in the records never has a value, so leave it out
            if length == 0 {
                continue;
            }
            // when names conflict, append the first number that makes it unique (like GeoTools)
            let mut name = base.clone();
            let mut n = 1;
            while !names.insert(name.clone()) {
                name = format!("{base}{n}");
                n += 1;
            }
            fields.push(DbfField { name, kind, offset, length, decimals });
            offset += length;
        }
        Ok(DbfHeader { header_length, record_length, records, fields })
    }
    match input {
        Input::Disk { dbf: Some(dbf), .. } => parse(&mut BufReader::new(std::fs::File::open(dbf)?), charset),
        Input::Zip { zip, dbf: Some(dbf), .. } => {
            let mut archive = open_zip(zip)?;
            let mut entry = archive.by_name(dbf)?;
            parse(&mut entry, charset)
        }
        _ => Ok(DbfHeader::default()),
    }
}

/// Fills `buf` from `reader`, returning how many bytes were read: less than `buf.len()` only at the end of the file.
fn read_fully(reader: &mut dyn Read, buf: &mut [u8]) -> Result<usize> {
    let mut read = 0;
    while read < buf.len() {
        match reader.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(read)
}

/// Java's `String.trim()`: removes leading and trailing characters up to U+0020.
fn java_trim(s: &str) -> &str {
    s.trim_matches(|c| c <= ' ')
}

/// Converts the value of a dbf field like upstream's `DbfReader`.
fn decode_dbf_value(field: &DbfField, bytes: &[u8], charset: Charset) -> Value {
    // numbers and dates are ASCII whatever the charset is
    let ascii = || std::str::from_utf8(bytes).ok().map(java_trim);
    match field.kind {
        b'C' => {
            if bytes.first() == Some(&0) {
                Value::Null
            } else {
                Value::str(java_trim(&charset.decode(bytes)))
            }
        }
        b'N' | b'F' => {
            // blank or overflowed (******) numbers have no value
            let Some(s) = ascii().filter(|s| !s.is_empty() && !s.starts_with('*')) else { return Value::Null };
            if field.kind == b'N'
                && field.decimals == 0
                && let Ok(i) = s.parse::<i64>()
            {
                return Value::Int(i);
            }
            s.parse::<f64>().map_or(Value::Null, Value::Double)
        }
        b'L' => match bytes.first() {
            Some(b'T' | b't' | b'Y' | b'y') => Value::Bool(true),
            Some(b'F' | b'f' | b'N' | b'n') => Value::Bool(false),
            _ => Value::Null,
        },
        b'D' => ascii().and_then(parse_date).map_or(Value::Null, Value::str),
        b'@' | b'T' => parse_timestamp(bytes).map_or(Value::Null, Value::str),
        b'I' | b'+' => bytes.try_into().map_or(Value::Null, |b| Value::Int(i64::from(i32::from_le_bytes(b)))),
        b'O' => bytes.try_into().map_or(Value::Null, |b| Value::Double(f64::from_le_bytes(b))),
        // a memo block number in dBase, a double in FoxPro
        b'B' => Value::Null,
        _ => Value::str(java_trim(&charset.decode(bytes))),
    }
}

/// `YYYYMMDD` as `YYYY-MM-DD`, or `None` for blank, zero and invalid dates.
fn parse_date(s: &str) -> Option<String> {
    if s.len() != 8 || s == "00000000" || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(s[0..4].parse().ok()?, s[4..6].parse().ok()?, s[6..8].parse().ok()?)?;
    Some(date.format("%Y-%m-%d").to_string())
}

/// A FoxPro `DateTime` or dBase 7 timestamp (the Julian day number, then the milliseconds since midnight UTC) in ISO
/// 8601 format.
fn parse_timestamp(bytes: &[u8]) -> Option<String> {
    /// Julian day number of 0000-12-31, day 0 of the common era.
    const JULIAN_DAY_OF_CE: i32 = 1_721_425;
    if bytes.len() != 8 {
        return None;
    }
    let julian_day = i32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let millis = u32::try_from(i32::from_le_bytes(bytes[4..8].try_into().unwrap())).ok()?;
    if julian_day <= 0 || millis >= 86_400_000 {
        return None;
    }
    let date = NaiveDate::from_num_days_from_ce_opt(julian_day.checked_sub(JULIAN_DAY_OF_CE)?)?;
    let time = NaiveTime::from_num_seconds_from_midnight_opt(millis / 1000, millis % 1000 * 1_000_000)?;
    Some(date.and_time(time).and_utc().to_rfc3339_opts(SecondsFormat::AutoSi, true))
}

/// Bounding box of a record from its header, without decoding the geometry.
fn record_envelope(shape_type: i32, content: &[u8]) -> Option<Envelope> {
    let f = |i: usize| content.get(i..i + 8).map(|b| f64::from_le_bytes(b.try_into().unwrap()));
    match shape_type {
        1 | 11 | 21 => Some(Envelope::of_point(f(4)?, f(12)?)),
        _ => Some(Envelope::new(f(4)?, f(20)?, f(12)?, f(28)?)),
    }
}

/// Little-endian cursor over a shapefile record.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn i32(&mut self) -> Result<i32> {
        let b = self.data.get(self.pos..self.pos + 4).ok_or_else(|| anyhow!("truncated shapefile record"))?;
        self.pos += 4;
        Ok(i32::from_le_bytes(b.try_into().unwrap()))
    }

    fn count(&mut self) -> Result<usize> {
        let n = self.i32()?;
        if n < 0 {
            bail!("negative count in shapefile record");
        }
        Ok(n as usize)
    }

    fn skip(&mut self, n: usize) {
        self.pos += n;
    }

    fn coords(&mut self, n: usize, transform: Option<&MathTransform>) -> Result<Vec<Coord<f64>>> {
        let bytes = self.data.get(self.pos..self.pos + n * 16).ok_or_else(|| anyhow!("truncated shapefile record"))?;
        self.pos += n * 16;
        let mut result = Vec::with_capacity(n);
        for chunk in bytes.as_chunks::<16>().0 {
            let x = f64::from_le_bytes(chunk[0..8].try_into().unwrap());
            let y = f64::from_le_bytes(chunk[8..16].try_into().unwrap());
            result.push(Coord { x, y });
        }
        if let Some(t) = transform {
            for c in &mut result {
                *c = t.transform(*c)?;
            }
        }
        Ok(result)
    }
}

/// Decode a shapefile record (starting with the shape type) into a lat/lon geometry, or `None` for null shapes.
fn decode_shape(content: &[u8], transform: Option<&MathTransform>) -> Result<Option<Geometry<f64>>> {
    let mut cursor = Cursor { data: content, pos: 0 };
    let shape_type = cursor.i32()?;
    Ok(Some(match shape_type {
        0 => return Ok(None),
        1 | 11 | 21 => {
            let c = cursor.coords(1, transform)?;
            Geometry::Point(Point(c[0]))
        }
        8 | 18 | 28 => {
            cursor.skip(32);
            let n = cursor.count()?;
            Geometry::MultiPoint(MultiPoint(cursor.coords(n, transform)?.into_iter().map(Point).collect()))
        }
        3 | 13 | 23 | 5 | 15 | 25 => {
            cursor.skip(32);
            let num_parts = cursor.count()?;
            let num_points = cursor.count()?;
            let mut parts = Vec::with_capacity(num_parts);
            for _ in 0..num_parts {
                parts.push(cursor.count()?);
            }
            let is_polygon = matches!(shape_type, 5 | 15 | 25);
            // rings are classified as shells or holes by their orientation in the shapefile's own coordinate system,
            // before reprojecting
            let coords = cursor.coords(num_points, if is_polygon { None } else { transform })?;
            let mut rings: Vec<Vec<Coord<f64>>> = Vec::with_capacity(num_parts);
            let mut coords = coords.into_iter();
            for i in 0..num_parts {
                let start = parts[i].min(num_points);
                let end = parts.get(i + 1).copied().unwrap_or(num_points).clamp(start, num_points);
                let mut ring: Vec<Coord<f64>> = coords.by_ref().take(end - start).collect();
                // a part needs 2 points to be a line, so repeat a lone point
                if !is_polygon && ring.len() == 1 {
                    ring.push(ring[0]);
                }
                rings.push(ring);
            }
            if !is_polygon {
                Geometry::MultiLineString(MultiLineString(rings.into_iter().map(LineString).collect()))
            } else {
                // e.g. the polygons with 1 ring and no points in Geofabrik extracts (planetiler #1568)
                let mut polygons = shapefile_polygon_handler::read_polygon(rings)
                    .ok_or_else(|| anyhow!("Polygon record has no ring with at least 4 points"))?;
                if let Some(t) = transform {
                    polygons.0 = polygons
                        .0
                        .into_iter()
                        .map(|polygon| {
                            let (exterior, interiors) = polygon.into_inner();
                            Ok(Polygon::new(
                                transform_ring(exterior, t)?,
                                interiors.into_iter().map(|ring| transform_ring(ring, t)).collect::<Result<_>>()?,
                            ))
                        })
                        .collect::<Result<_>>()?;
                }
                Geometry::MultiPolygon(polygons)
            }
        }
        other => bail!("Unsupported shape type {other}"),
    }))
}

fn transform_ring(mut ring: LineString<f64>, transform: &MathTransform) -> Result<LineString<f64>> {
    for c in &mut ring.0 {
        *c = transform.transform(*c)?;
    }
    Ok(ring)
}

/// Entry points that run a profile on shapefiles (Java's static `ShapefileReader.processWithProjection`).
impl ShapefileReader {
    /// Renders map features for all elements from the shapefiles at `source_paths` (`.shp` files, paths inside zip
    /// files, or zip files containing one shapefile) based on the mapping logic defined in `profile`, writing them
    /// to `writer`.
    ///
    /// `source_projection` overrides the CRS from the `.prj` file (e.g. `EPSG:3857`). Only features whose bounding
    /// box intersects `config.bounds` are read.
    pub fn process_with_projection(
        source_projection: Option<&str>,
        source_name: &str,
        source_paths: Vec<PathBuf>,
        writer: &std::sync::Arc<crate::collection::feature_group::FeatureGroup>,
        config: &std::sync::Arc<crate::config::planetiler_config::PlanetilerConfig>,
        profile: &std::sync::Arc<dyn crate::profile::Profile>,
        stats: crate::stats::stats::StatsRef,
    ) -> Result<()> {
        let options = ShapefileOptions::default().with_projection(source_projection);
        Self::process_with_options(source_name, source_paths, &options, writer, config, profile, stats)
    }

    /// Like [`ShapefileReader::process_with_projection`] with all of the `options` (Java's static
    /// `ShapefileReader.process(sourceName, sourcePaths, options, ...)`).
    pub fn process_with_options(
        source_name: &str,
        source_paths: Vec<PathBuf>,
        options: &ShapefileOptions,
        writer: &std::sync::Arc<crate::collection::feature_group::FeatureGroup>,
        config: &std::sync::Arc<crate::config::planetiler_config::PlanetilerConfig>,
        profile: &std::sync::Arc<dyn crate::profile::Profile>,
        stats: crate::stats::stats::StatsRef,
    ) -> Result<()> {
        let options = options.clone();
        let name = source_name.to_string();
        let bounds = config.bounds.clone();
        crate::reader::source_feature_processor::process_files(
            source_name,
            source_paths,
            move |path: &Path| ShapefileReader::with_options(&name, path, &bounds, &options),
            writer,
            config,
            profile,
            stats,
        )
    }

    /// [`ShapefileReader::process_with_projection`] using the projection from each shapefile's `.prj` file.
    pub fn process(
        source_name: &str,
        source_paths: Vec<PathBuf>,
        writer: &std::sync::Arc<crate::collection::feature_group::FeatureGroup>,
        config: &std::sync::Arc<crate::config::planetiler_config::PlanetilerConfig>,
        profile: &std::sync::Arc<dyn crate::profile::Profile>,
        stats: crate::stats::stats::StatsRef,
    ) -> Result<()> {
        Self::process_with_projection(None, source_name, source_paths, writer, config, profile, stats)
    }
}

#[cfg(test)]
mod tests {
    use geo::Centroid;

    use super::*;

    const ENV_CENTER: (f64, f64) = (-77.12911152370515, 38.79930767201779);
    const NUM_IN_ENV: usize = 18;

    fn env() -> Envelope {
        let mut env = Envelope::of_point(ENV_CENTER.0, ENV_CENTER.1);
        env.expand_by(0.1);
        env
    }

    fn resource(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/resources").join(name)
    }

    fn centroid(features: &[ReaderFeature]) -> Coord<f64> {
        let gc = geo_types::GeometryCollection(features.iter().map(|f| f.geometry.clone()).collect());
        gc.centroid().unwrap().0
    }

    fn test_read_shapefile(path: &Path) {
        let reader = ShapefileReader::new(None, "test", path).unwrap();
        for i in 1..=2 {
            assert_eq!(86, reader.feature_count().unwrap());
            let features = reader.read_all().unwrap();
            let mut names = vec![];
            for f in &features {
                assert!(matches!(f.get_tag("name"), Some(Value::String(_))));
                assert_eq!(Some("stations"), f.source_layer.as_deref());
                names.push(f.get_tag("name").unwrap().to_string_lossy().to_string());
            }
            let env = env();
            assert_eq!(
                NUM_IN_ENV,
                features
                    .iter()
                    .filter(|f| match &f.geometry {
                        Geometry::Point(p) => env.contains_point(p.x(), p.y()),
                        _ => false,
                    })
                    .count()
            );
            assert_eq!(86, features.len());
            assert!(names.contains(&"Van Dörn Street".to_string()));
            let c = centroid(&features);
            assert!((c.x - -77.0297995).abs() < 1e-5, "iter {i}");
            assert!((c.y - 38.9119684).abs() < 1e-5, "iter {i}");
            let ids: Vec<i64> = features.iter().map(|f| f.id).collect();
            assert_eq!((1..=86).collect::<Vec<_>>(), ids);
        }
    }

    #[test]
    fn read_shapefile_in_zip() {
        test_read_shapefile(&resource("shapefile.zip").join("shapefile").join("stations.shp"));
        test_read_shapefile(&resource("shapefile.zip"));
    }

    #[test]
    fn read_shapefile_unzipped() {
        let dir = tempfile::tempdir().unwrap();
        file_utils::unzip_file(&resource("shapefile.zip"), dir.path()).unwrap();
        test_read_shapefile(&dir.path().join("shapefile").join("stations.shp"));
    }

    #[test]
    fn read_shapefile_single_thread() {
        let reader = ShapefileReader::new(None, "test", &resource("shapefile.zip")).unwrap().with_decode_threads(1);
        assert_eq!(86, reader.read_all().unwrap().len());
    }

    #[test]
    fn read_shapefile_with_bounding_box() {
        let dir = tempfile::tempdir().unwrap();
        file_utils::unzip_file(&resource("shapefile.zip"), dir.path()).unwrap();
        let path = dir.path().join("shapefile").join("stations.shp");
        let reader = ShapefileReader::with_bounds(None, "test", &path, &Bounds::new(Some(env()))).unwrap();
        for i in 1..=2 {
            assert_eq!(NUM_IN_ENV as u64, reader.feature_count().unwrap());
            let features = reader.read_all().unwrap();
            for f in &features {
                assert!(matches!(f.get_tag("name"), Some(Value::String(_))));
                assert_eq!(Some("stations"), f.source_layer.as_deref());
            }
            assert_eq!(NUM_IN_ENV, features.len());
            let c = centroid(&features);
            assert!((c.x - -77.0934256).abs() < 1e-5, "iter {i}");
            assert!((c.y - 38.8509022).abs() < 1e-5, "iter {i}");
        }
        // records cached by feature_count are consumed by the first read; later reads scan the file again
        assert_eq!(NUM_IN_ENV, reader.read_all().unwrap().len());
        let zipped = ShapefileReader::with_bounds(None, "test", &resource("shapefile.zip"), &Bounds::new(Some(env())))
            .unwrap()
            .with_decode_threads(1);
        assert_eq!(NUM_IN_ENV as u64, zipped.feature_count().unwrap());
        assert_eq!(NUM_IN_ENV, zipped.read_all().unwrap().len());
        assert_eq!(NUM_IN_ENV, zipped.read_all().unwrap().len());
    }

    #[test]
    fn read_shapefile_with_transverse_mercator_projection() {
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("test.shp");
        {
            let table = shapefile::dbase::TableWriterBuilder::new().add_numeric_field(
                shapefile::dbase::FieldName::try_from("value").unwrap(),
                10,
                0,
            );
            let mut writer = shapefile::Writer::from_path(&shp_path, table).unwrap();
            let mut record = shapefile::dbase::Record::default();
            record.insert("value".to_string(), shapefile::dbase::FieldValue::Numeric(Some(3.0)));
            writer.write_shape_and_record(&shapefile::Point::new(1.0, 2.0), &record).unwrap();
        }
        std::fs::write(
            dir.path().join("test.prj"),
            r#"PROJCS["SWEREF99_TM",GEOGCS["GCS_SWEREF99",DATUM["D_SWEREF99",SPHEROID["GRS_1980",6378137.0,298.257222101]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["False_Easting",500000.0],PARAMETER["False_Northing",0.0],PARAMETER["Central_Meridian",15.0],PARAMETER["Scale_Factor",0.9996],PARAMETER["Latitude_Of_Origin",0.0],UNIT["Meter",1.0]]"#,
        )
        .unwrap();
        let reader = ShapefileReader::new(None, "test", &shp_path).unwrap();
        assert_eq!(1, reader.feature_count().unwrap());
        let features = reader.read_all().unwrap();
        assert_eq!(1, features.len());
        let c = features[0].geometry.centroid().unwrap();
        assert!((c.x() - 10.5113).abs() < 1e-4, "{c:?}");
        assert!(c.y().abs() < 1e-4, "{c:?}");
        assert_eq!(Some(&Value::Int(3)), features[0].get_tag("value"));
        assert_eq!(Some("test"), features[0].source_layer.as_deref());
    }

    /// Writes a one-point shapefile with a `.prj` file (if given) and returns the lon/lat of the point.
    fn read_projected_point(prj: Option<&str>, projection: Option<&str>, x: f64, y: f64) -> (f64, f64) {
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("test.shp");
        {
            let table = shapefile::dbase::TableWriterBuilder::new().add_numeric_field(
                shapefile::dbase::FieldName::try_from("value").unwrap(),
                10,
                0,
            );
            let mut writer = shapefile::Writer::from_path(&shp_path, table).unwrap();
            let mut record = shapefile::dbase::Record::default();
            record.insert("value".to_string(), shapefile::dbase::FieldValue::Numeric(Some(3.0)));
            writer.write_shape_and_record(&shapefile::Point::new(x, y), &record).unwrap();
        }
        if let Some(prj) = prj {
            let wkt = std::fs::read_to_string(resource(&format!("crs/{prj}"))).unwrap();
            std::fs::write(dir.path().join("test.prj"), wkt).unwrap();
        }
        let features = ShapefileReader::new(projection, "test", &shp_path).unwrap().read_all().unwrap();
        let Geometry::Point(p) = features[0].geometry else { panic!("{:?}", features[0].geometry) };
        (p.x(), p.y())
    }

    #[test]
    fn read_shapefiles_in_other_projections() {
        // expected values from GeoTools (tests/resources/crs/reference.tsv)
        for (prj, projection, x, y, lon, lat) in [
            // ESRI .prj without datum shift: GeoTools' lenient mode
            (Some("british_national_grid_esri.prj"), None, 530000.0, 180000.0, -0.1267476799461731, 51.504165373443854),
            (Some("british_national_grid_gdal.prj"), None, 530000.0, 180000.0, -0.12835394047969878, 51.50399086639797),
            (Some("ny_long_island_ftus_esri.prj"), None, 988000.0, 200000.0, -73.98647263351127, 40.71562970237177),
            (Some("ch1903plus_lv95_esri.prj"), None, 2683000.0, 1248000.0, 8.538819038189189, 47.37956715628123),
            (Some("nsidc_north_esri.prj"), None, 1000000.0, -1000000.0, 0.0, 76.99881553168265),
            (Some("utm33n_wkt2.prj"), None, 400000.0, 6000000.0, 13.469298743645592, 54.138373317779724),
            // source projection overrides the .prj, axis order from the .prj (east/north)
            (
                Some("british_national_grid_esri.prj"),
                Some("EPSG:27700"),
                530000.0,
                180000.0,
                -0.12835394047969878,
                51.50399086639797,
            ),
            // no .prj: EPSG axis order (EPSG:3035 is northing first)
            (None, Some("EPSG:3035"), 3200000.0, 4300000.0, 9.694837258790292, 51.909730859622414),
            (None, Some("EPSG:3035:lon_first"), 4300000.0, 3200000.0, 9.694837258790292, 51.909730859622414),
            (None, Some("EPSG:2056"), 2600000.0, 1200000.0, 7.438631861421635, 46.95108281346148),
        ] {
            let (actual_lon, actual_lat) = read_projected_point(prj, projection, x, y);
            assert!(
                (actual_lon - lon).abs() < 1e-6 && (actual_lat - lat).abs() < 1e-6,
                "{prj:?} {projection:?}: {actual_lon},{actual_lat} expected {lon},{lat}"
            );
        }
    }

    #[test]
    fn read_shapefile_with_unsupported_projection() {
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("test.shp");
        {
            let table = shapefile::dbase::TableWriterBuilder::new();
            let mut writer = shapefile::Writer::from_path(&shp_path, table).unwrap();
            writer
                .write_shape_and_record(&shapefile::Point::new(1.0, 2.0), &shapefile::dbase::Record::default())
                .unwrap();
        }
        std::fs::write(
            dir.path().join("test.prj"),
            r#"PROJCS["World_Van_der_Grinten_I",GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],PROJECTION["Van_der_Grinten_I"],PARAMETER["False_Easting",0.0],PARAMETER["False_Northing",0.0],PARAMETER["Central_Meridian",0.0],UNIT["Meter",1.0]]"#,
        )
        .unwrap();
        let err = format!("{:#}", ShapefileReader::new(None, "test", &shp_path).err().unwrap());
        assert!(err.contains("unsupported projection \"Van_der_Grinten_I\""), "{err}");
        // an explicit projection is used instead
        assert!(ShapefileReader::new(Some("EPSG:4326"), "test", &shp_path).is_ok());
    }

    /// Writes polygons with `value` 1 to `count` in order, the i-th covering (i, i) to (i + 0.5, i + 0.5).
    fn write_polygons(shp_path: &Path, count: usize) {
        let table = shapefile::dbase::TableWriterBuilder::new().add_numeric_field(
            shapefile::dbase::FieldName::try_from("value").unwrap(),
            10,
            0,
        );
        let mut writer = shapefile::Writer::from_path(shp_path, table).unwrap();
        for i in 1..=count {
            let (min, max) = (i as f64, i as f64 + 0.5);
            let polygon = shapefile::Polygon::new(shapefile::PolygonRing::Outer(vec![
                shapefile::Point::new(min, min),
                shapefile::Point::new(min, max),
                shapefile::Point::new(max, max),
                shapefile::Point::new(max, min),
                shapefile::Point::new(min, min),
            ]));
            let mut record = shapefile::dbase::Record::default();
            record.insert("value".to_string(), shapefile::dbase::FieldValue::Numeric(Some(i as f64)));
            writer.write_shape_and_record(&polygon, &record).unwrap();
        }
    }

    fn assert_rectangle(feature: &ReaderFeature, value: i64) {
        assert_eq!(Some(&Value::Int(value)), feature.get_tag("value"));
        let v = value as f64;
        let env = crate::geo::envelope::Envelope::of_geometry(&feature.geometry);
        assert_eq!((v, v + 0.5, v, v + 0.5), (env.min_x, env.max_x, env.min_y, env.max_y));
    }

    #[test]
    fn skips_record_with_geometry_that_cant_be_read() {
        for with_bounds in [false, true] {
            // write 3 polygons with value 1, 2 and 3, then set the second one's point count to 0 like the polygons
            // with 1 ring and no points in Geofabrik extracts (planetiler #1568)
            let dir = tempfile::tempdir().unwrap();
            let shp_path = dir.path().join("test.shp");
            write_polygons(&shp_path, 3);
            let mut shp = std::fs::read(&shp_path).unwrap();
            // records start after the 100-byte header with an 8-byte header holding their length in 16-bit words
            let first_length = i32::from_be_bytes(shp[104..108].try_into().unwrap()) as usize * 2;
            let second_record = 100 + 8 + first_length;
            // the point count follows the shape type, bounding box and part count
            let at = second_record + 8 + 40;
            shp[at..at + 4].copy_from_slice(&0i32.to_le_bytes());
            std::fs::write(&shp_path, shp).unwrap();

            let bounds =
                if with_bounds { Bounds::new(Some(Envelope::new(0.0, 10.0, 0.0, 10.0))) } else { Bounds::world() };
            let reader = ShapefileReader::with_bounds(None, "test", &shp_path, &bounds).unwrap();
            assert_eq!(3, reader.feature_count().unwrap());
            let features = reader.read_all().unwrap();
            assert_eq!(2, features.len());
            assert_rectangle(&features[0], 1);
            assert_rectangle(&features[1], 3);
        }
    }

    #[test]
    fn fails_when_dbf_has_fewer_records_than_shp() {
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("test.shp");
        write_polygons(&shp_path, 3);
        write_polygons(&dir.path().join("other.shp"), 2);
        std::fs::copy(dir.path().join("other.dbf"), dir.path().join("test.dbf")).unwrap();
        let reader = ShapefileReader::new(None, "test", &shp_path).unwrap();
        assert!(reader.read_all().is_err());
    }

    #[test]
    fn ignores_extra_dbf_records() {
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("test.shp");
        write_polygons(&shp_path, 3);
        write_polygons(&dir.path().join("other.shp"), 4);
        std::fs::copy(dir.path().join("other.dbf"), dir.path().join("test.dbf")).unwrap();
        let reader = ShapefileReader::new(None, "test", &shp_path).unwrap();
        assert_eq!(3, reader.feature_count().unwrap());
        let features = reader.read_all().unwrap();
        assert_eq!(3, features.len());
        for (i, feature) in features.iter().enumerate() {
            assert_rectangle(feature, i as i64 + 1);
        }
    }

    /// Writes a `.dbf` file with `(name, type, length, decimals)` fields and records given as bytes, each starting
    /// with its deletion flag.
    fn write_dbf(path: &Path, fields: &[(&str, u8, u8, u8)], records: &[Vec<u8>]) {
        let header_length = 32 + 32 * fields.len() + 1;
        let record_length = 1 + fields.iter().map(|f| usize::from(f.2)).sum::<usize>();
        let mut dbf = vec![0u8; 32];
        dbf[0] = 3;
        dbf[4..8].copy_from_slice(&(records.len() as u32).to_le_bytes());
        dbf[8..10].copy_from_slice(&(header_length as u16).to_le_bytes());
        dbf[10..12].copy_from_slice(&(record_length as u16).to_le_bytes());
        for &(name, kind, length, decimals) in fields {
            let mut descriptor = [0u8; 32];
            descriptor[..name.len()].copy_from_slice(name.as_bytes());
            descriptor[11] = kind;
            descriptor[16] = length;
            descriptor[17] = decimals;
            dbf.extend(descriptor);
        }
        dbf.push(0x0D);
        for record in records {
            assert_eq!(record_length, record.len());
            dbf.extend(record);
        }
        std::fs::write(path, dbf).unwrap();
    }

    /// Writes one point per record and reads the features back with the `.dbf` fields and records.
    fn read_dbf(fields: &[(&str, u8, u8, u8)], records: &[Vec<u8>]) -> Vec<Tags> {
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("test.shp");
        write_points(&shp_path, records.len());
        write_dbf(&dir.path().join("test.dbf"), fields, records);
        let features = ShapefileReader::new(None, "test", &shp_path).unwrap().read_all().unwrap();
        features.into_iter().map(|f| f.tags).collect()
    }

    fn write_points(shp_path: &Path, count: usize) {
        let table = shapefile::dbase::TableWriterBuilder::new();
        let mut writer = shapefile::Writer::from_path(shp_path, table).unwrap();
        for i in 1..=count {
            let point = shapefile::Point::new(i as f64, i as f64);
            writer.write_shape_and_record(&point, &shapefile::dbase::Record::default()).unwrap();
        }
    }

    #[test]
    fn reads_dbf_field_types() {
        let fields = [
            ("TEXT", b'C', 6, 0),
            ("SMALL", b'N', 3, 0),
            ("BIG", b'N', 12, 0),
            ("DECIMAL", b'N', 6, 2),
            ("FLOAT", b'F', 8, 3),
            ("FLAG", b'L', 1, 0),
            ("DAY", b'D', 8, 0),
            ("EMPTY", b'C', 0, 0),
            ("STAMP", b'@', 8, 0),
            ("DATETIME", b'T', 8, 0),
            ("INT", b'I', 4, 0),
            ("DOUBLE", b'O', 8, 0),
            ("BINARY", b'B', 8, 0),
            ("OTHER", b'M', 4, 0),
        ];
        // 2024-02-29 is Julian day 2460370, then milliseconds since midnight
        let stamp = [2_460_370i32.to_le_bytes(), 45_296_789i32.to_le_bytes()].concat();
        let first = [
            b" ab\tc\0\0 12123456789012  1.25   3.500T20240229".as_slice(),
            &stamp,
            &stamp,
            &(-7i32).to_le_bytes(),
            &1.5f64.to_le_bytes(),
            &[1; 8],
            b" 12 ",
        ]
        .concat();
        let second =
            [b"       ***            ******        ?20240230".as_slice(), &[b' '; 8], &[0; 28], b"    "].concat();
        let tags = read_dbf(&fields, &[first, second]);
        assert_eq!(
            crate::tags! {
                "TEXT" => "ab\tc", "SMALL" => 12, "BIG" => 123_456_789_012i64, "DECIMAL" => 1.25, "FLOAT" => 3.5,
                "FLAG" => true, "DAY" => "2024-02-29", "STAMP" => "2024-02-29T12:34:56.789Z",
                "DATETIME" => "2024-02-29T12:34:56.789Z", "INT" => -7, "DOUBLE" => 1.5, "BINARY" => Value::Null,
                "OTHER" => "12"
            },
            tags[0]
        );
        assert_eq!(Some(&Value::str("")), tags[1].get("TEXT"));
        for name in ["SMALL", "BIG", "DECIMAL", "FLOAT", "FLAG", "DAY", "STAMP", "DATETIME", "BINARY"] {
            assert_eq!(Some(&Value::Null), tags[1].get(name), "{name}");
        }
    }

    #[test]
    fn dbf_edge_cases() {
        // text starting with a null byte, and numbers that don't fit the field type
        let fields = [("TEXT", b'C', 3, 0), ("SMALL", b'N', 4, 0)];
        let tags = read_dbf(&fields, &[b" \0xy 1.5".to_vec(), b"  a  1e2".to_vec()]);
        assert_eq!(crate::tags! {"TEXT" => Value::Null, "SMALL" => 1.5}, tags[0]);
        assert_eq!(crate::tags! {"TEXT" => "a", "SMALL" => 100.0}, tags[1]);
        // repeated names get numbers
        let fields = [("NAME", b'C', 1, 0), ("NAME", b'C', 1, 0), ("NAME1", b'C', 1, 0)];
        let tags = read_dbf(&fields, &[b" abc".to_vec()]);
        assert_eq!(vec!["NAME", "NAME1", "NAME11"], tags[0].keys().collect::<Vec<_>>());
    }

    #[test]
    fn cpg_and_charset_option() {
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("test.shp");
        write_points(&shp_path, 1);
        write_dbf(&dir.path().join("test.dbf"), &[("name", b'C', 2, 0)], &[" é".as_bytes().to_vec()]);
        let read = |cpg: &str, charset: Option<&str>| {
            std::fs::write(dir.path().join("test.cpg"), cpg).unwrap();
            let options = ShapefileOptions::default().with_charset(charset);
            let reader = ShapefileReader::with_options("test", &shp_path, &Bounds::world(), &options).unwrap();
            reader.read_all().unwrap()[0].get_tag("name").unwrap().to_string_lossy().to_string()
        };
        for (cpg, expected) in [
            ("UTF-8", "é"),
            ("UTF-8\nsecond line", "é"),
            ("65001", "é"),
            ("utf8", "é"),
            ("1252", "Ã©"),
            ("windows-1251", "Г©"),
            // DOS code pages
            ("852", "├ę"),
            ("CP437", "├⌐"),
            ("ISO-8859-1", "Ã©"),
            ("unknown-charset", "Ã©"),
            ("", "Ã©"),
        ] {
            assert_eq!(expected, read(cpg, None), "{cpg}");
            assert_eq!("é", read(cpg, Some("UTF-8")), "{cpg}");
        }
        let options = ShapefileOptions::default().with_charset(Some("unknown-charset"));
        assert!(ShapefileReader::with_options("test", &shp_path, &Bounds::world(), &options).is_err());
    }

    #[test]
    fn stops_at_truncated_record() {
        for cut in [10, 8 + 128 - 4] {
            let dir = tempfile::tempdir().unwrap();
            let shp_path = dir.path().join("test.shp");
            write_polygons(&shp_path, 3);
            let shp = std::fs::read(&shp_path).unwrap();
            // cut in the middle of the last record's content, then in the middle of its header
            std::fs::write(&shp_path, &shp[..shp.len() - cut]).unwrap();
            let features = ShapefileReader::new(None, "test", &shp_path).unwrap().read_all().unwrap();
            assert_eq!(2, features.len());
            assert_rectangle(&features[1], 2);
        }
    }

    #[test]
    fn skips_deleted_records() {
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("test.shp");
        write_polygons(&shp_path, 3);
        let mut dbf = std::fs::read(dir.path().join("test.dbf")).unwrap();
        let header_length = usize::from(u16::from_le_bytes([dbf[8], dbf[9]]));
        dbf[header_length] = b'*';
        std::fs::write(dir.path().join("test.dbf"), dbf).unwrap();
        let features = ShapefileReader::new(None, "test", &shp_path).unwrap().read_all().unwrap();
        assert_eq!(2, features.len());
        assert_rectangle(&features[0], 2);
        assert_rectangle(&features[1], 3);
    }

    #[test]
    fn attribute_options() {
        for with_options in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let shp_path = dir.path().join("test.shp");
            {
                let table = shapefile::dbase::TableWriterBuilder::new()
                    .add_character_field(shapefile::dbase::FieldName::try_from("NAME").unwrap(), 10)
                    .add_numeric_field(shapefile::dbase::FieldName::try_from("Rank").unwrap(), 10, 0);
                let mut writer = shapefile::Writer::from_path(&shp_path, table).unwrap();
                for (i, (x, name)) in [(1.0, "a"), (3.0, "")].into_iter().enumerate() {
                    let mut record = shapefile::dbase::Record::default();
                    record.insert("NAME".to_string(), shapefile::dbase::FieldValue::Character(Some(name.into())));
                    record.insert("Rank".to_string(), shapefile::dbase::FieldValue::Numeric(Some(i as f64 + 1.0)));
                    writer.write_shape_and_record(&shapefile::Point::new(x, x + 1.0), &record).unwrap();
                }
            }
            let options = if with_options {
                ShapefileOptions::default().with_lowercase_attribute_names(true).with_empty_strings_as_null(true)
            } else {
                ShapefileOptions::default()
            };
            let reader = ShapefileReader::with_options("test", &shp_path, &Bounds::world(), &options).unwrap();
            let features = reader.read_all().unwrap();
            assert_eq!(2, features.len());
            if with_options {
                assert_eq!(crate::tags! {"name" => "a", "rank" => 1}, features[0].tags);
                assert_eq!(crate::tags! {"rank" => 2}, features[1].tags);
            } else {
                assert_eq!(crate::tags! {"NAME" => "a", "Rank" => 1}, features[0].tags);
                assert_eq!(crate::tags! {"NAME" => "", "Rank" => 2}, features[1].tags);
            }
        }
    }

    #[test]
    fn feature_id_offset() {
        let mut reader = ShapefileReader::new(None, "test", &resource("shapefile.zip")).unwrap();
        reader.set_feature_id_offset(100);
        let ids: Vec<i64> = reader.read_all().unwrap().iter().map(|f| f.id).collect();
        assert_eq!((101..=186).collect::<Vec<_>>(), ids);
    }

    #[test]
    fn reprojected_polygons_keep_holes() {
        // rings are classified as shells and holes in the shapefile's own coordinate system
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("polys.shp");
        {
            let table = shapefile::dbase::TableWriterBuilder::new();
            let mut writer = shapefile::Writer::from_path(&shp_path, table).unwrap();
            let ring = |a: f64, b: f64| {
                vec![
                    shapefile::Point::new(a, a),
                    shapefile::Point::new(a, b),
                    shapefile::Point::new(b, b),
                    shapefile::Point::new(b, a),
                    shapefile::Point::new(a, a),
                ]
            };
            let hole: Vec<_> = ring(1000.0, 2000.0).into_iter().rev().collect();
            let polygon = shapefile::Polygon::with_rings(vec![
                shapefile::PolygonRing::Outer(ring(0.0, 10000.0)),
                shapefile::PolygonRing::Inner(hole),
            ]);
            writer.write_shape_and_record(&polygon, &shapefile::dbase::Record::default()).unwrap();
        }
        let reader = ShapefileReader::new(Some("EPSG:3857"), "test", &shp_path).unwrap();
        let features = reader.read_all().unwrap();
        let Geometry::MultiPolygon(mp) = &features[0].geometry else { panic!("{:?}", features[0].geometry) };
        assert_eq!(1, mp.0.len());
        assert_eq!(1, mp.0[0].interiors().len());
        assert!(mp.0[0].exterior().0.iter().all(|c| c.x.abs() < 1.0 && c.y.abs() < 1.0));
    }

    #[test]
    fn read_polygons_and_lines() {
        let dir = tempfile::tempdir().unwrap();
        let shp_path = dir.path().join("polys.shp");
        {
            let table = shapefile::dbase::TableWriterBuilder::new()
                .add_character_field(shapefile::dbase::FieldName::try_from("name").unwrap(), 20);
            let mut writer = shapefile::Writer::from_path(&shp_path, table).unwrap();
            let mut record = shapefile::dbase::Record::default();
            record.insert("name".to_string(), shapefile::dbase::FieldValue::Character(Some("a".into())));
            // shell clockwise + hole counter-clockwise
            let shell = vec![
                shapefile::Point::new(0.0, 0.0),
                shapefile::Point::new(0.0, 10.0),
                shapefile::Point::new(10.0, 10.0),
                shapefile::Point::new(10.0, 0.0),
                shapefile::Point::new(0.0, 0.0),
            ];
            let hole = vec![
                shapefile::Point::new(1.0, 1.0),
                shapefile::Point::new(2.0, 1.0),
                shapefile::Point::new(2.0, 2.0),
                shapefile::Point::new(1.0, 2.0),
                shapefile::Point::new(1.0, 1.0),
            ];
            let shell2: Vec<_> = shell.iter().map(|p| shapefile::Point::new(p.x + 20.0, p.y)).collect();
            let polygon = shapefile::Polygon::with_rings(vec![
                shapefile::PolygonRing::Outer(shell),
                shapefile::PolygonRing::Outer(shell2),
                shapefile::PolygonRing::Inner(hole),
            ]);
            writer.write_shape_and_record(&polygon, &record).unwrap();
        }
        let reader = ShapefileReader::new(None, "test", &shp_path).unwrap();
        let features = reader.read_all().unwrap();
        assert_eq!(1, features.len());
        let Geometry::MultiPolygon(mp) = &features[0].geometry else { panic!("{:?}", features[0].geometry) };
        assert_eq!(2, mp.0.len());
        assert_eq!(1, mp.0[0].interiors().len());
        assert_eq!(0, mp.0[1].interiors().len());
        assert_eq!(Some(&Value::str("a")), features[0].get_tag("name"));
    }
}

#[cfg(test)]
mod process_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::reader::source_feature_processor::test_support::*;

    #[test]
    fn process_shapefile_with_profile() {
        let zip = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/resources/shapefile.zip");
        for (write_threads, proj) in [(false, None), (true, Some("EPSG:4326"))] {
            let profile = Arc::new(CollectingProfile::default());
            let output = run_with_group(config(write_threads), profile.clone(), |group, config, profile, stats| {
                ShapefileReader::process_with_projection(
                    proj,
                    "shapefile",
                    vec![zip.clone()],
                    group,
                    config,
                    profile,
                    stats,
                )
            });
            profile.assert_saw("shapefile", &[("stations", 86)]);
            assert_eq!(86, output.len());
            assert!(output.iter().all(|(_, layer, _)| layer == "stations"));
            assert_eq!(vec!["shapefile"], *profile.finished.lock());
        }
    }
}
