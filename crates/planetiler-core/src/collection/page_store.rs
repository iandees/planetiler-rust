//! Port of `collection/PageStore.java` (with `PageStoreInMemory` and `PageStoreMmap`): numbered pages of bytes that
//! many threads write once, then read as slices.
//!
//! Pages may arrive in any order and have any size. Callers reserve page numbers themselves, so they can refer to a
//! page before it is stored. Java's `direct` storage keeps pages outside the JVM heap, which in Rust is the same as
//! `ram`.

use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use memmap2::Mmap;
use parking_lot::Mutex;

use super::append_store_mmap::map_read_only;
use super::storage::{Storage, StorageParams};
use crate::util::file_utils::write_fully;

/// Where pages are written.
pub(crate) enum PageStore {
    Ram {
        pages: Mutex<Vec<Option<Box<[u8]>>>>,
        bytes: AtomicU64,
    },
    /// One file with the pages back to back in the order [`PageStore::put`] stored them, not by page number, so writers
    /// never wait for each other. `locations` lists each page's offset and length by page number.
    Mmap {
        path: PathBuf,
        madvise: bool,
        file: File,
        locations: Mutex<Vec<Option<(u64, usize)>>>,
        size: AtomicU64,
    },
}

/// Every stored page, indexed by page number, for reading.
pub(crate) enum Pages {
    Ram(Vec<Option<Box<[u8]>>>),
    Mmap { map: Option<Mmap>, locations: Vec<Option<(u64, usize)>> },
}

impl Pages {
    /// Returns page `number`, which must have been stored.
    #[inline]
    pub(crate) fn get(&self, number: usize) -> &[u8] {
        match self {
            Pages::Ram(pages) => pages[number].as_deref().expect("page was stored"),
            Pages::Mmap { map, locations } => {
                let (offset, length) = locations[number].expect("page was stored");
                &map.as_ref().expect("file has pages")[offset as usize..offset as usize + length]
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Pages::Ram(pages) => pages.len(),
            Pages::Mmap { locations, .. } => locations.len(),
        }
    }
}

fn set<T>(slots: &mut Vec<Option<T>>, index: usize, value: T) {
    if slots.len() <= index {
        slots.resize_with(index + 1, || None);
    }
    slots[index] = Some(value);
}

impl PageStore {
    /// Returns a new store that keeps pages in `storage`.
    pub(crate) fn create(storage: Storage, params: &StorageParams) -> anyhow::Result<PageStore> {
        Ok(match storage {
            Storage::Ram | Storage::Direct => {
                PageStore::Ram { pages: Mutex::new(Vec::new()), bytes: AtomicU64::new(0) }
            }
            Storage::Mmap => {
                let path = params.path.clone();
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)
                    .with_context(|| format!("Unable to open {path:?}"))?;
                PageStore::Mmap {
                    path,
                    madvise: params.madvise,
                    file,
                    locations: Mutex::new(Vec::new()),
                    size: AtomicU64::new(0),
                }
            }
        })
    }

    /// Stores a copy of `page` as page `number`. Thread safe. Each page number may be stored once, and only before
    /// [`PageStore::finish`].
    pub(crate) fn put(&self, number: usize, page: &[u8]) -> anyhow::Result<()> {
        match self {
            PageStore::Ram { pages, bytes } => {
                let copy: Box<[u8]> = page.into();
                set(&mut pages.lock(), number, copy);
                bytes.fetch_add(page.len() as u64, Ordering::Relaxed);
            }
            PageStore::Mmap { path, file, locations, size, .. } => {
                let offset = {
                    let mut locations = locations.lock();
                    let offset = size.fetch_add(page.len() as u64, Ordering::Relaxed);
                    set(&mut locations, number, (offset, page.len()));
                    offset
                };
                // positional writes are thread safe, so threads write their pages in parallel outside the lock
                write_fully(file, page, offset).with_context(|| format!("Unable to write {path:?}"))?;
            }
        }
        Ok(())
    }

    /// Returns every stored page. Call once after all [`PageStore::put`] calls finished.
    pub(crate) fn finish(&self) -> std::io::Result<Pages> {
        Ok(match self {
            PageStore::Ram { pages, .. } => Pages::Ram(std::mem::take(&mut *pages.lock())),
            PageStore::Mmap { file, locations, madvise, .. } => {
                Pages::Mmap { map: map_read_only(file, *madvise)?, locations: std::mem::take(&mut *locations.lock()) }
            }
        })
    }

    pub(crate) fn disk_usage_bytes(&self) -> u64 {
        match self {
            PageStore::Ram { .. } => 0,
            PageStore::Mmap { size, .. } => size.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn estimate_memory_usage_bytes(&self) -> u64 {
        match self {
            PageStore::Ram { bytes, .. } => bytes.load(Ordering::Relaxed),
            PageStore::Mmap { .. } => 0,
        }
    }
}

impl Drop for PageStore {
    fn drop(&mut self) {
        if let PageStore::Mmap { path, .. } = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_out_of_order_then_read() {
        let dir = tempfile::tempdir().unwrap();
        for storage in Storage::VALUES {
            let path = dir.path().join(storage.id()).join("pages");
            let store = PageStore::create(storage, &StorageParams::new(&path, true)).unwrap();
            store.put(2, &[1, 2, 3]).unwrap();
            store.put(0, &[4]).unwrap();
            let pages = store.finish().unwrap();
            assert_eq!(3, pages.len());
            assert_eq!(&[1, 2, 3], pages.get(2));
            assert_eq!(&[4], pages.get(0));
            if storage == Storage::Mmap {
                assert_eq!(4, store.disk_usage_bytes());
                assert!(path.exists());
            } else {
                assert_eq!(4, store.estimate_memory_usage_bytes());
            }
            drop(pages);
            drop(store);
            assert!(!path.exists());
        }
    }

    #[test]
    fn empty() {
        let dir = tempfile::tempdir().unwrap();
        for storage in Storage::VALUES {
            let store = PageStore::create(storage, &StorageParams::new(dir.path().join(storage.id()), false)).unwrap();
            assert_eq!(0, store.finish().unwrap().len());
        }
    }
}
