//! Port of `check/TileFindings.java`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use parking_lot::Mutex;

use crate::geo::geo_utils::{get_world_lat, get_world_lon};
use crate::geo::tile_coord::TileCoord;

const EXTENT: f64 = 4096.0;

/// Problems that [`check`](super::check) found in tiles: how many of each [`Category`], and a few examples to look at.
///
/// The examples kept are the ones at the lowest zooms, no matter which order threads add them in.
pub struct TileFindings {
    max_examples: usize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    counts: BTreeMap<Category, u64>,
    /// Keyed by problem and layer.
    examples: BTreeMap<(&'static str, String), BTreeSet<Finding>>,
    total: u64,
}

impl TileFindings {
    /// Creates an empty collection that keeps up to `max_examples` of each problem in each layer.
    pub(super) fn new(max_examples: usize) -> TileFindings {
        TileFindings { max_examples, state: Mutex::default() }
    }

    pub(super) fn add(&self, finding: Finding) {
        let mut state = self.state.lock();
        state.total += 1;
        let category = Category { problem: finding.problem, layer: finding.layer.clone(), zoom: finding.tile.z };
        *state.counts.entry(category).or_default() += 1;
        let kept = state.examples.entry((finding.problem, finding.layer.clone())).or_default();
        kept.insert(finding);
        if kept.len() > self.max_examples {
            kept.pop_last();
        }
    }

    /// Total number of findings.
    pub fn total(&self) -> u64 {
        self.state.lock().total
    }

    /// Number of findings of each category.
    pub fn counts(&self) -> BTreeMap<Category, u64> {
        self.state.lock().counts.clone()
    }

    /// The examples that were kept, grouped by problem and layer.
    pub fn examples(&self) -> Vec<Finding> {
        self.state.lock().examples.values().flatten().cloned().collect()
    }
}

fn describe(f: &mut fmt::Formatter<'_>, problem: &str, layer: &str) -> fmt::Result {
    if layer.is_empty() { f.write_str(problem) } else { write!(f, "{problem} in {layer}") }
}

/// What is wrong, in which layer (empty if it is the whole tile) and at which zoom.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Category {
    pub problem: &'static str,
    pub layer: String,
    pub zoom: u32,
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        describe(f, self.problem, &self.layer)?;
        write!(f, " z{}", self.zoom)
    }
}

/// A problem at `x, y` in tile coordinates of `tile`.
#[derive(Clone, Debug)]
pub struct Finding {
    pub problem: &'static str,
    pub layer: String,
    pub tile: TileCoord,
    pub x: f64,
    pub y: f64,
    pub detail: String,
}

impl Ord for Finding {
    fn cmp(&self, other: &Self) -> Ordering {
        self.tile
            .cmp(&other.tile)
            .then_with(|| self.problem.cmp(other.problem))
            .then_with(|| self.layer.cmp(&other.layer))
            .then_with(|| self.x.total_cmp(&other.x))
            .then_with(|| self.y.total_cmp(&other.y))
            .then_with(|| self.detail.cmp(&other.detail))
    }
}

impl PartialOrd for Finding {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Finding {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Finding {}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let TileCoord { x, y, z, .. } = self.tile;
        let tiles_across_world = f64::from(1u32 << z);
        describe(f, self.problem, &self.layer)?;
        write!(
            f,
            " {z}/{x}/{y} at {:.6},{:.6}: {}",
            get_world_lat((f64::from(y) + self.y / EXTENT) / tiles_across_world),
            get_world_lon((f64::from(x) + self.x / EXTENT) / tiles_across_world),
            self.detail
        )
    }
}
