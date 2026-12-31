//! Port of `util/DiskSpaceAdvice.java`: says which disk filled up and what might make the run fit.

use std::io;
use std::path::{Path, PathBuf};

use crate::util::file_utils;

const MOVE_TEMPORARY_FILES: &str = "write temporary files to another disk with --tmpdir=<dir>";
const MOVE_OUTPUT: &str = "write the output to another disk with --output=<file>";

/// A source file a run reads, and whether it gets deleted once read (`--free-<id>-after-read`).
#[derive(Clone, Debug)]
pub struct Source {
    pub id: String,
    pub path: PathBuf,
    pub free_after_reading: bool,
}

/// A disk, with the bytes left on it. Paths on the same disk give the same name.
#[derive(Clone, Debug)]
pub struct Disk {
    pub name: String,
    pub usable_bytes: u64,
}

impl Disk {
    /// Returns the disk that `path` is on, or would be on once created.
    pub fn of(path: &Path) -> Disk {
        match file_utils::get_file_store(path) {
            Ok(store) => Disk { name: store.to_string(), usable_bytes: store.unallocated_space() },
            Err(_) => Disk { name: path.display().to_string(), usable_bytes: u64::MAX },
        }
    }
}

/// The disks that a run writes to.
pub struct DiskSpaceAdvice {
    pub sources: Vec<Source>,
    pub tmp_dir: PathBuf,
    /// The output archive, or `None` if it isn't a local file.
    pub output: Option<PathBuf>,
    pub compress_temp: bool,
    pub disk_of: fn(&Path) -> Disk,
}

impl DiskSpaceAdvice {
    /// What to do when a disk is too small for the temporary files written while reading the sources.
    pub fn read_phase_hint(&self) -> String {
        let mut fixes = vec![MOVE_TEMPORARY_FILES.to_string()];
        fixes.extend(self.disk_saving_options(true, &[]));
        free_disk_hint(&fixes)
    }

    /// What to do when a disk is too small for the temporary files and the output archive as it's being written.
    pub fn write_phase_hint(&self) -> String {
        let mut fixes = vec![MOVE_TEMPORARY_FILES.to_string(), MOVE_OUTPUT.to_string()];
        fixes.extend(self.disk_saving_options(true, &self.sources.iter().collect::<Vec<_>>()));
        free_disk_hint(&fixes)
    }

    /// Returns which disk filled up and how to make the run fit, if that is why it failed with `error`.
    /// `sources_read` says whether all sources were read before it failed, so deleting them once read would have helped.
    pub fn explain_failure(&self, error: &anyhow::Error, sources_read: bool) -> Option<String> {
        if !is_out_of_disk_space(error) {
            return None;
        }
        // The error doesn't say which file it was writing, so name the fullest disk that this run writes to.
        let mut writes: Vec<(&Path, String)> = vec![(&self.tmp_dir, MOVE_TEMPORARY_FILES.to_string())];
        if let Some(output) = &self.output {
            writes.push((output, MOVE_OUTPUT.to_string()));
        }
        let fullest = writes.iter().map(|(path, _)| (self.disk_of)(path)).min_by_key(|disk| disk.usable_bytes)?;
        let on_fullest = |path: &Path| (self.disk_of)(path).name == fullest.name;
        let mut fixes: Vec<String> =
            writes.iter().filter(|(path, _)| on_fullest(path)).map(|(_, fix)| fix.clone()).collect();
        let candidates: Vec<&Source> =
            if sources_read { self.sources.iter().filter(|source| on_fullest(&source.path)).collect() } else { vec![] };
        fixes.extend(self.disk_saving_options(on_fullest(&self.tmp_dir), &candidates));
        Some(format!("Ran out of disk space on {}. {}", fullest.name, free_disk_hint(&fixes)))
    }

    /// The options that would make this run use less disk.
    fn disk_saving_options(&self, for_temporary_files: bool, candidates: &[&Source]) -> Vec<String> {
        let mut result = vec![];
        if for_temporary_files && !self.compress_temp {
            result.push("use --compress-temp for smaller temporary files".to_string());
        }
        if let Some(source) = candidates
            .iter()
            .filter(|source| !source.free_after_reading && source.path.is_file())
            .max_by_key(|source| file_utils::size_or_zero(&source.path))
        {
            result.push(format!(
                "use --free-{}-after-read to delete {} once it's read",
                source.id.replace('_', "-"),
                source.path.display()
            ));
        }
        result
    }
}

/// Returns true if `error` was caused by a full disk.
pub fn is_out_of_disk_space(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
            // some layers (like sqlite) only keep the message
            || cause.to_string().contains("No space left on device")
            || cause.to_string().contains("database or disk is full")
    })
}

fn free_disk_hint(fixes: &[String]) -> String {
    let mut result = "Free up space on that disk".to_string();
    if fixes.is_empty() {
        result.push('.');
    } else {
        result.push_str(", or:");
        for fix in fixes {
            result.push_str("\n  - ");
            result.push_str(fix);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk_of(path: &Path) -> Disk {
        if path.starts_with("/tmp-disk") {
            Disk { name: "tmp".into(), usable_bytes: 10 }
        } else {
            Disk { name: "out".into(), usable_bytes: 1_000 }
        }
    }

    fn advice() -> DiskSpaceAdvice {
        DiskSpaceAdvice {
            sources: vec![],
            tmp_dir: "/tmp-disk/tmp".into(),
            output: Some("/out/a.pmtiles".into()),
            compress_temp: false,
            disk_of,
        }
    }

    #[test]
    fn explains_full_disk() {
        let error = anyhow::Error::from(io::Error::from(io::ErrorKind::StorageFull)).context("writing");
        let message = advice().explain_failure(&error, false).unwrap();
        assert_eq!(
            "Ran out of disk space on tmp. Free up space on that disk, or:\n  \
             - write temporary files to another disk with --tmpdir=<dir>\n  \
             - use --compress-temp for smaller temporary files",
            message
        );
    }

    #[test]
    fn ignores_other_errors() {
        assert_eq!(None, advice().explain_failure(&anyhow::anyhow!("something else"), true));
    }

    #[test]
    fn write_phase_mentions_output() {
        assert!(advice().write_phase_hint().contains("--output=<file>"));
        assert!(!advice().read_phase_hint().contains("--output=<file>"));
    }
}
