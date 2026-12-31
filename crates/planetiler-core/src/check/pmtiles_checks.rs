//! Port of `check/PmtilesChecks.java`: checks that a pmtiles archive is clustered and minimal: tile contents are
//! stored in the order that tiles first use them with no gaps, consecutive identical tiles share a directory entry,
//! and the header matches what is in the archive.

use crate::pmtiles::pmtiles::{Entry, Header};

#[derive(Default)]
pub(super) struct PmtilesChecks {
    /// Each kind of problem found, in the order they were first found.
    problems: Vec<String>,
    num_tiles: u64,
    num_entries: u64,
    num_contents: u64,
    end_of_contents: u64,
    last: Option<Entry>,
}

impl PmtilesChecks {
    fn add(&mut self, problem: &str) {
        if !self.problems.iter().any(|p| p == problem) {
            self.problems.push(problem.to_string());
        }
    }

    /// Checks the next directory entry in the archive.
    pub(super) fn accept(&mut self, entry: &Entry) {
        self.num_tiles += u64::from(entry.run_length);
        self.num_entries += 1;
        if let Some(last) = &self.last {
            let end_of_last_run = last.tile_id + u64::from(last.run_length);
            if entry.tile_id < end_of_last_run {
                self.add("directory entries are out of order or overlap");
            } else if entry.tile_id == end_of_last_run && entry.offset == last.offset {
                self.add("consecutive identical tiles have separate directory entries");
            }
        }
        self.last = Some(*entry);

        let end = entry.offset + u64::from(entry.length);
        if entry.offset >= self.end_of_contents {
            if entry.offset > self.end_of_contents {
                self.add("tile contents have gaps or are not stored in tile order");
            }
            self.num_contents += 1;
            self.end_of_contents = end;
        } else if end > self.end_of_contents {
            self.add("tile contents overlap");
        }
    }

    /// Returns a description of each kind of problem found, after all entries were accepted.
    pub(super) fn finish(mut self, header: &Header) -> Vec<String> {
        if !header.clustered {
            self.add("header says the archive is not clustered");
        }
        for (name, expected, actual) in [
            ("tiles", header.num_addressed_tiles, self.num_tiles),
            ("directory entries", header.num_tile_entries, self.num_entries),
            ("tile contents", header.num_tile_contents, self.num_contents),
            ("bytes of tile contents", header.tile_data_length, self.end_of_contents),
        ] {
            if expected != actual {
                self.problems.push(format!("header says there are {expected} {name} but found {actual}"));
            }
        }
        self.problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pmtiles::pmtiles::{Compression, TileType};

    fn assert_finds(problem: &str, first: &Entry, second: Entry) {
        let mut checks = PmtilesChecks::default();
        checks.accept(first);
        checks.accept(&second);
        let header = Header {
            spec_version: 3,
            root_dir_offset: 0,
            root_dir_length: 0,
            json_metadata_offset: 0,
            json_metadata_length: 0,
            leaf_directories_offset: 0,
            leaf_directories_length: 0,
            tile_data_offset: 0,
            tile_data_length: 20,
            num_addressed_tiles: 2,
            num_tile_entries: 2,
            num_tile_contents: 2,
            clustered: true,
            internal_compression: Compression::Gzip,
            tile_compression: Compression::Gzip,
            tile_type: TileType::Mvt,
            min_zoom: 0,
            max_zoom: 14,
            min_lon_e7: 0,
            min_lat_e7: 0,
            max_lon_e7: 0,
            max_lat_e7: 0,
            center_zoom: 0,
            center_lon_e7: 0,
            center_lat_e7: 0,
        };
        let mut problems = checks.finish(&header);
        problems.retain(|found| problem.starts_with("header") || !found.starts_with("header"));
        assert_eq!(vec![problem], problems);
    }

    #[test]
    fn test_bad_entries() {
        let entry = |tile_id, offset, length, run_length| Entry { tile_id, offset, length, run_length };
        let first = entry(0, 0, 10, 1);
        assert_finds("header says there are 2 tiles but found 3", &first, entry(1, 10, 10, 2));
        assert_finds("directory entries are out of order or overlap", &first, entry(0, 10, 10, 1));
        assert_finds("consecutive identical tiles have separate directory entries", &first, entry(1, 0, 10, 1));
        assert_finds("tile contents have gaps or are not stored in tile order", &first, entry(1, 11, 10, 1));
        assert_finds("tile contents overlap", &first, entry(1, 5, 10, 1));
    }
}
