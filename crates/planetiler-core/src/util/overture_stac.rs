//! Port of `util/OvertureStac.java`: queries the [Overture STAC catalog](https://stac.overturemaps.org/) to find the
//! parquet file URLs for a theme/type, keeping only files whose bbox intersects the requested bounds.
//!
//! This avoids downloading the full Overture dataset when only a small area is needed. The URLs can be passed straight
//! to [`Downloader`](crate::util::downloader::Downloader).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config::bounds::Bounds;
use crate::geo::envelope::Envelope;
use crate::util::downloader::Downloader;
use crate::util::file_utils;

pub const DEFAULT_CATALOG_URL: &str = "https://stac.overturemaps.org/catalog.json";

#[derive(Clone, Debug, Default, Deserialize)]
pub struct StacLink {
    #[serde(default)]
    pub rel: Option<String>,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub latest: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct StacCatalog {
    #[serde(default)]
    pub latest: Option<String>,
    #[serde(default)]
    pub links: Vec<StacLink>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct StacCollection {
    #[serde(default)]
    pub links: Vec<StacLink>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct StacAsset {
    #[serde(default)]
    pub href: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct StacItem {
    #[serde(default)]
    pub bbox: Option<Vec<f64>>,
    #[serde(default)]
    pub assets: BTreeMap<String, StacAsset>,
}

/// A parquet file in an Overture release.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParquetFile {
    /// Where to read the file from.
    pub url: String,
    /// `[min_lon, min_lat, max_lon, max_lat]` of the features in the file, or `None` if the catalog doesn't say.
    #[serde(default)]
    pub bbox: Option<Vec<f64>>,
}

impl ParquetFile {
    /// Returns true if the file may have features in `lat_lon_bounds`.
    pub fn intersects(&self, lat_lon_bounds: &Envelope) -> bool {
        match &self.bbox {
            Some(b) if b.len() >= 4 => lat_lon_bounds.intersects(&Envelope::new(b[0], b[2], b[1], b[3])),
            // no bbox: include conservatively
            _ => true,
        }
    }
}

/// The list of files in a release, saved so reruns don't have to look it up again.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedList {
    catalog_url: String,
    theme: String,
    #[serde(rename = "type")]
    type_: String,
    files: Vec<ParquetFile>,
}

/// Lists the parquet files for a catalog URL, theme, type and bounds in place of walking the catalog.
pub type Lookup = Arc<dyn Fn(&str, &str, &str, &Bounds) -> anyhow::Result<Vec<String>> + Send + Sync>;

/// Client for the Overture STAC catalog.
pub struct OvertureStac {
    downloader: Option<Downloader>,
    lookup: Option<Lookup>,
}

impl OvertureStac {
    /// Creates a client that fetches catalogs through `downloader`.
    pub fn new(downloader: Downloader) -> OvertureStac {
        OvertureStac { downloader: Some(downloader), lookup: None }
    }

    /// Creates a client that lists files with `lookup` instead of walking the catalog (for tests to simulate it).
    pub fn with_lookup(lookup: Lookup) -> OvertureStac {
        OvertureStac { downloader: None, lookup: Some(lookup) }
    }

    fn fetch<T: DeserializeOwned>(&self, url: &str) -> anyhow::Result<T> {
        let Some(downloader) = &self.downloader else {
            bail!("no catalog to fetch {url} from");
        };
        let json = downloader.fetch_string(url).with_context(|| format!("Failed to fetch STAC URL: {url}"))?;
        serde_json::from_str(&json).with_context(|| format!("Failed to parse STAC URL: {url}"))
    }

    /// Returns HTTPS URLs of parquet files for `theme`/`type` in the latest Overture release whose STAC item bbox
    /// intersects `bounds`.
    pub fn get_parquet_urls(&self, theme: &str, type_: &str, bounds: &Bounds) -> anyhow::Result<Vec<String>> {
        self.get_parquet_urls_from(DEFAULT_CATALOG_URL, theme, type_, bounds)
    }

    /// Same as [`OvertureStac::get_parquet_urls`] starting from a custom root catalog URL.
    pub fn get_parquet_urls_from(
        &self,
        catalog_url: &str,
        theme: &str,
        type_: &str,
        bounds: &Bounds,
    ) -> anyhow::Result<Vec<String>> {
        if let Some(lookup) = &self.lookup {
            return lookup(catalog_url, theme, type_, bounds);
        }
        Ok(in_bounds(self.list_parquet_files(catalog_url, theme, type_)?, theme, type_, bounds))
    }

    /// Like [`OvertureStac::get_parquet_urls_from`], but saves the list of every file in the release for
    /// `theme`/`type` in `saved_list` and filters it from there in later lookups with the same catalog, theme and type
    /// (for any bounds) unless `refresh`, so reruns need no requests.
    pub fn get_parquet_urls_saved(
        &self,
        catalog_url: &str,
        theme: &str,
        type_: &str,
        bounds: &Bounds,
        saved_list: &Path,
        refresh: bool,
    ) -> anyhow::Result<Vec<String>> {
        if let Some(lookup) = &self.lookup {
            return lookup(catalog_url, theme, type_, bounds);
        }
        if !refresh && saved_list.exists() {
            let saved = std::fs::read(saved_list)
                .map_err(anyhow::Error::from)
                .and_then(|json| Ok(serde_json::from_slice::<SavedList>(&json)?));
            match saved {
                Ok(saved) if saved.catalog_url == catalog_url && saved.theme == theme && saved.type_ == type_ => {
                    // Overture removes old releases after a while, so say how to move to the latest one.
                    tracing::info!(
                        "Using the list of {theme}/{type_} files an earlier run saved in {}, run with \
                         --refresh-sources to look up the latest Overture release",
                        saved_list.display()
                    );
                    return Ok(in_bounds(saved.files, theme, type_, bounds));
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("Ignoring unreadable {}: {e:#}", saved_list.display()),
            }
        }
        let saved = SavedList {
            catalog_url: catalog_url.to_string(),
            theme: theme.to_string(),
            type_: type_.to_string(),
            files: self.list_parquet_files(catalog_url, theme, type_)?,
        };
        file_utils::create_parent_directories(&[saved_list])?;
        std::fs::write(saved_list, serde_json::to_vec(&saved)?)
            .with_context(|| format!("Unable to save {}", saved_list.display()))?;
        Ok(in_bounds(saved.files, theme, type_, bounds))
    }

    /// Returns every parquet file for `theme`/`type` in the latest Overture release of the STAC catalog at
    /// `catalog_url`, in catalog order.
    pub fn list_parquet_files(&self, catalog_url: &str, theme: &str, type_: &str) -> anyhow::Result<Vec<ParquetFile>> {
        tracing::info!("Fetching Overture STAC catalog from {catalog_url}");
        let catalog: StacCatalog = self.fetch(catalog_url)?;
        let latest_catalog_url = resolve_latest_catalog_url(&catalog, catalog_url)?;
        tracing::info!("Using Overture release catalog: {latest_catalog_url}");
        let release_catalog: StacCatalog = self.fetch(&latest_catalog_url)?;

        let Some(theme_catalog_url) = resolve_child_url(&release_catalog, &latest_catalog_url, theme) else {
            bail!("Overture theme '{theme}' not found in catalog {latest_catalog_url}");
        };
        let theme_catalog: StacCatalog = self.fetch(&theme_catalog_url)?;

        let Some(collection_url) = resolve_child_url(&theme_catalog, &theme_catalog_url, type_) else {
            bail!("Overture type '{type_}' not found in theme '{theme}' catalog {theme_catalog_url}");
        };
        let collection: StacCollection = self.fetch(&collection_url)?;

        let item_urls: Vec<String> = collection
            .links
            .iter()
            .filter(|l| l.rel.as_deref() == Some("item"))
            .map(|l| resolve_url(&collection_url, l.href.as_deref().unwrap_or("")))
            .collect();

        let results: Vec<anyhow::Result<Option<ParquetFile>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = item_urls
                .iter()
                .map(|item_url| {
                    scope.spawn(move || -> anyhow::Result<Option<ParquetFile>> {
                        let item: StacItem = self.fetch(item_url)?;
                        // Prefer AWS, fall back to Azure.
                        let url = get_asset_href(&item, "aws").or_else(|| get_asset_href(&item, "azure"));
                        if url.is_none() {
                            tracing::warn!("No parquet asset found in STAC item {item_url}");
                        }
                        Ok(url.map(|url| ParquetFile { url, bbox: item.bbox }))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("STAC fetch thread panicked"))))
                .collect()
        });
        let mut files = vec![];
        for result in results {
            files.extend(result?);
        }
        Ok(files)
    }
}

/// Returns the URLs of the `files` that may have features in `bounds`.
fn in_bounds(files: Vec<ParquetFile>, theme: &str, type_: &str, bounds: &Bounds) -> Vec<String> {
    let lat_lon_bounds = (!bounds.is_world()).then(|| bounds.lat_lon());
    let urls: Vec<String> = files
        .into_iter()
        .filter(|file| lat_lon_bounds.as_ref().is_none_or(|b| file.intersects(b)))
        .map(|file| file.url)
        .collect();
    tracing::info!("Found {} parquet files for theme={theme} type={type_} within bounds", urls.len());
    urls
}

/// Returns the URL of the latest release catalog linked from the root `catalog`.
pub fn resolve_latest_catalog_url(catalog: &StacCatalog, base_url: &str) -> anyhow::Result<String> {
    for link in &catalog.links {
        if link.rel.as_deref() == Some("child") && link.latest {
            return Ok(resolve_url(base_url, link.href.as_deref().unwrap_or("")));
        }
    }
    if let Some(latest) = &catalog.latest {
        return Ok(resolve_url(base_url, &format!("./{latest}/catalog.json")));
    }
    bail!("Could not find latest Overture release in catalog {base_url}")
}

/// Returns the URL of the child link whose title or first href path segment matches `name` (case-insensitive).
pub fn resolve_child_url(catalog: &StacCatalog, base_url: &str, name: &str) -> Option<String> {
    for link in &catalog.links {
        if link.rel.as_deref() != Some("child") {
            continue;
        }
        let href = link.href.as_deref().unwrap_or("");
        let title = link.title.as_deref().unwrap_or("");
        if name.eq_ignore_ascii_case(title) || name.eq_ignore_ascii_case(href_segment(href)) {
            return Some(resolve_url(base_url, href));
        }
    }
    None
}

/// Returns the first meaningful path segment from a relative href like `"./buildings/catalog.json"`.
fn href_segment(href: &str) -> &str {
    let stripped = href.strip_prefix("./").unwrap_or(href);
    stripped.split('/').next().unwrap_or(stripped)
}

fn get_asset_href(item: &StacItem, key: &str) -> Option<String> {
    item.assets.get(key).and_then(|a| a.href.clone()).filter(|h| !h.trim().is_empty())
}

/// Resolves `href` relative to `base` like `java.net.URI.resolve`.
pub fn resolve_url(base: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    let scheme_end = base.find("://").map_or(0, |i| i + 3);
    let host_end = base[scheme_end..].find('/').map_or(base.len(), |i| i + scheme_end);
    let origin = &base[..host_end];
    let base_path = &base[host_end..];
    let mut segments: Vec<&str> = if href.starts_with('/') {
        vec![]
    } else {
        let dir = base_path.rfind('/').map_or("", |i| &base_path[..i]);
        dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    let parts: Vec<&str> = href.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        match *part {
            "" | "." if i + 1 < parts.len() => {}
            "." => {}
            ".." => {
                segments.pop();
            }
            p => segments.push(p),
        }
    }
    let trailing = if href.ends_with('/') || href.ends_with("/.") || href.ends_with("/..") { "/" } else { "" };
    format!("{origin}/{}{trailing}", segments.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::planetiler_config::PlanetilerConfig;
    use crate::testing::stub_downloader::StubDownloader;

    /// An `OvertureStac` that fetches the JSON in `stubs` from a stub server instead of making real HTTP requests.
    fn stub_stac(stubs: &[(&str, &str)]) -> OvertureStac {
        let downloader = StubDownloader::new(PlanetilerConfig::defaults());
        for (url, json) in stubs {
            downloader.put(url, json.as_bytes());
        }
        OvertureStac::new(downloader.downloader())
    }

    fn parse<T: DeserializeOwned>(json: &str) -> T {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn latest_link_by_flag() {
        let catalog: StacCatalog = parse(
            r#"{"links": [
              {"rel": "child", "href": "./2026-01-01.0/catalog.json"},
              {"rel": "child", "href": "./2026-02-18.0/catalog.json", "latest": true}
            ]}"#,
        );
        assert_eq!(
            "https://stac.overturemaps.org/2026-02-18.0/catalog.json",
            resolve_latest_catalog_url(&catalog, "https://stac.overturemaps.org/catalog.json").unwrap()
        );
    }

    #[test]
    fn latest_fallback_to_top_level_field() {
        let catalog: StacCatalog = parse(
            r#"{"latest": "2026-02-18.0", "links": [
              {"rel": "child", "href": "./2026-01-01.0/catalog.json"},
              {"rel": "child", "href": "./2026-02-18.0/catalog.json"}
            ]}"#,
        );
        assert_eq!(
            "https://stac.overturemaps.org/2026-02-18.0/catalog.json",
            resolve_latest_catalog_url(&catalog, "https://stac.overturemaps.org/catalog.json").unwrap()
        );
    }

    #[test]
    fn latest_not_found() {
        let catalog: StacCatalog = parse(r#"{ "links": [{"rel": "root", "href": "./catalog.json"}] }"#);
        assert!(resolve_latest_catalog_url(&catalog, "https://stac.overturemaps.org/catalog.json").is_err());
    }

    #[test]
    fn resolve_child_by_title() {
        let catalog: StacCatalog = parse(
            r#"{"links": [
              {"rel": "child", "href": "./buildings/catalog.json", "title": "buildings"},
              {"rel": "child", "href": "./places/catalog.json", "title": "places"}
            ]}"#,
        );
        assert_eq!(
            Some("https://stac.overturemaps.org/2026-02-18.0/buildings/catalog.json".to_string()),
            resolve_child_url(&catalog, "https://stac.overturemaps.org/2026-02-18.0/catalog.json", "buildings")
        );
    }

    #[test]
    fn resolve_child_by_href_segment() {
        let catalog: StacCatalog = parse(
            r#"{"links": [
              {"rel": "child", "href": "./transportation/catalog.json"},
              {"rel": "child", "href": "./base/catalog.json"}
            ]}"#,
        );
        assert_eq!(
            Some("https://stac.overturemaps.org/2026-02-18.0/transportation/catalog.json".to_string()),
            resolve_child_url(&catalog, "https://stac.overturemaps.org/2026-02-18.0/catalog.json", "transportation")
        );
    }

    #[test]
    fn resolve_child_not_found() {
        let catalog: StacCatalog =
            parse(r#"{ "links": [{"rel": "child", "href": "./buildings/catalog.json", "title": "buildings"}] }"#);
        assert_eq!(
            None,
            resolve_child_url(&catalog, "https://stac.overturemaps.org/2026-02-18.0/catalog.json", "places")
        );
    }

    #[test]
    fn bbox_intersects() {
        let monaco = Envelope::new(7.3, 7.5, 43.7, 43.8);
        let file = |bbox| ParquetFile { url: "https://host/a.parquet".into(), bbox };
        assert!(!file(Some(vec![-179.9, -84.3, -2.8, -22.5])).intersects(&monaco));
        assert!(file(Some(vec![-10.0, 35.0, 30.0, 70.0])).intersects(&monaco));
        assert!(file(None).intersects(&monaco));
    }

    #[test]
    fn reuses_saved_list_for_any_bounds() {
        let (boston_item, monaco_item) = (format!("{ITEM_BASE}boston.json"), format!("{ITEM_BASE}monaco.json"));
        let stubs = [
            CATALOG,
            RELEASE,
            THEME,
            (
                COLLECTION_URL,
                r#"{"links": [{"rel": "item", "href": "./boston.json"}, {"rel": "item", "href": "./monaco.json"}]}"#,
            ),
            (
                &boston_item,
                r#"{"bbox": [-72, 42, -71, 43], "assets": {"aws": {"href": "https://host/boston.parquet"}}}"#,
            ),
            (&monaco_item, r#"{"bbox": [7, 43, 8, 44], "assets": {"aws": {"href": "https://host/monaco.parquet"}}}"#),
        ];
        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path().join("type=building").join("stac-lookup.json");
        let boston = Bounds::new(Some(Envelope::new(-71.1, -71.0, 42.3, 42.4)));
        let monaco = Bounds::new(Some(Envelope::new(7.3, 7.5, 43.7, 43.8)));
        let catalog_url = CATALOG.0;
        let lookup = |stac: &OvertureStac, bounds: &Bounds, refresh: bool| {
            stac.get_parquet_urls_saved(catalog_url, "buildings", "building", bounds, &saved, refresh)
        };

        assert_eq!(vec!["https://host/boston.parquet"], lookup(&stub_stac(&stubs), &boston, false).unwrap());
        // a server with nothing on it: the saved list answers without requests
        let offline = stub_stac(&[]);
        assert_eq!(vec!["https://host/monaco.parquet"], lookup(&offline, &monaco, false).unwrap());
        assert_eq!(2, lookup(&offline, &Bounds::world(), false).unwrap().len());
        assert!(lookup(&offline, &monaco, true).is_err());
        assert!(
            offline.get_parquet_urls_saved("https://other", "buildings", "building", &monaco, &saved, false).is_err()
        );
    }

    #[test]
    fn urls() {
        assert_eq!(
            "https://other.example.com/foo.json",
            resolve_url("https://stac.overturemaps.org/catalog.json", "https://other.example.com/foo.json")
        );
        assert_eq!(
            "https://stac.overturemaps.org/2026-02-18.0/catalog.json",
            resolve_url("https://stac.overturemaps.org/catalog.json", "./2026-02-18.0/catalog.json")
        );
        assert_eq!(
            "https://stac.overturemaps.org/2026-02-18.0/buildings/catalog.json",
            resolve_url("https://stac.overturemaps.org/2026-02-18.0/catalog.json", "./buildings/catalog.json")
        );
        assert_eq!("https://a/x/c.json", resolve_url("https://a/x/y/z.json", "../c.json"));
        assert_eq!("https://a/c.json", resolve_url("https://a/x/y/z.json", "/c.json"));
    }

    const CATALOG: (&str, &str) = (
        "https://stac.example.com/catalog.json",
        r#"{"latest": "2026-02-18.0", "links": [
          {"rel": "child", "href": "./2026-02-18.0/catalog.json", "latest": true}
        ]}"#,
    );
    const RELEASE: (&str, &str) = (
        "https://stac.example.com/2026-02-18.0/catalog.json",
        r#"{"links": [{"rel": "child", "href": "./buildings/catalog.json", "title": "buildings"}]}"#,
    );
    const THEME: (&str, &str) = (
        "https://stac.example.com/2026-02-18.0/buildings/catalog.json",
        r#"{"links": [{"rel": "child", "href": "./building/collection.json", "title": "building"}]}"#,
    );
    const COLLECTION_URL: &str = "https://stac.example.com/2026-02-18.0/buildings/building/collection.json";
    const ITEM_BASE: &str = "https://stac.example.com/2026-02-18.0/buildings/building/";

    #[test]
    fn get_parquet_urls_filters_by_bbox() {
        let west = format!("{ITEM_BASE}item-west.json");
        let europe = format!("{ITEM_BASE}item-europe.json");
        let stac = stub_stac(&[
            CATALOG,
            RELEASE,
            THEME,
            (
                COLLECTION_URL,
                r#"{"links": [{"rel": "item", "href": "./item-west.json"}, {"rel": "item", "href": "./item-europe.json"}]}"#,
            ),
            (
                &west,
                r#"{"bbox": [-179.9, -84.3, -2.8, -22.5], "assets": {"aws": {"href": "https://s3.example.com/part-west.parquet"}}}"#,
            ),
            (
                &europe,
                r#"{"bbox": [-10.0, 35.0, 30.0, 70.0], "assets": {"aws": {"href": "https://s3.example.com/part-europe.parquet"}}}"#,
            ),
        ]);
        let monaco = Bounds::new(Some(Envelope::new(7.3, 7.5, 43.7, 43.8)));
        let result = stac
            .get_parquet_urls_from("https://stac.example.com/catalog.json", "buildings", "building", &monaco)
            .unwrap();
        assert_eq!(vec!["https://s3.example.com/part-europe.parquet"], result);
    }

    #[test]
    fn get_parquet_urls_world_bounds_includes_all() {
        let a = format!("{ITEM_BASE}item-a.json");
        let b = format!("{ITEM_BASE}item-b.json");
        let stac = stub_stac(&[
            CATALOG,
            RELEASE,
            THEME,
            (
                COLLECTION_URL,
                r#"{"links": [{"rel": "item", "href": "./item-a.json"}, {"rel": "item", "href": "./item-b.json"}]}"#,
            ),
            (
                &a,
                r#"{"bbox": [-179.9, -84.3, -2.8, -22.5], "assets": {"aws": {"href": "https://s3.example.com/part-a.parquet"}}}"#,
            ),
            (
                &b,
                r#"{"bbox": [-10.0, 35.0, 30.0, 70.0], "assets": {"aws": {"href": "https://s3.example.com/part-b.parquet"}}}"#,
            ),
        ]);
        let result = stac
            .get_parquet_urls_from("https://stac.example.com/catalog.json", "buildings", "building", &Bounds::world())
            .unwrap();
        assert_eq!(vec!["https://s3.example.com/part-a.parquet", "https://s3.example.com/part-b.parquet"], result);
    }

    #[test]
    fn get_parquet_urls_falls_back_to_azure() {
        let item = format!("{ITEM_BASE}item-azure.json");
        let stac = stub_stac(&[
            CATALOG,
            RELEASE,
            THEME,
            (COLLECTION_URL, r#"{"links": [{"rel": "item", "href": "./item-azure.json"}]}"#),
            (
                &item,
                r#"{"bbox": [-10.0, 35.0, 30.0, 70.0], "assets": {"azure": {"href": "https://azure.example.com/part-a.parquet"}}}"#,
            ),
        ]);
        let result = stac
            .get_parquet_urls_from("https://stac.example.com/catalog.json", "buildings", "building", &Bounds::world())
            .unwrap();
        assert_eq!(vec!["https://azure.example.com/part-a.parquet"], result);
    }

    #[test]
    fn get_parquet_urls_skips_item_with_no_asset() {
        let item = format!("{ITEM_BASE}item-no-asset.json");
        let stac = stub_stac(&[
            CATALOG,
            RELEASE,
            THEME,
            (COLLECTION_URL, r#"{"links": [{"rel": "item", "href": "./item-no-asset.json"}]}"#),
            (&item, r#"{"bbox": [-10.0, 35.0, 30.0, 70.0], "assets": {}}"#),
        ]);
        let result = stac
            .get_parquet_urls_from("https://stac.example.com/catalog.json", "buildings", "building", &Bounds::world())
            .unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn unknown_theme_or_type_fails() {
        let stac = stub_stac(&[CATALOG, RELEASE]);
        assert!(
            stac.get_parquet_urls_from(
                "https://stac.example.com/catalog.json",
                "nonexistent",
                "building",
                &Bounds::world()
            )
            .is_err()
        );
        let stac = stub_stac(&[CATALOG, RELEASE, THEME]);
        assert!(
            stac.get_parquet_urls_from(
                "https://stac.example.com/catalog.json",
                "buildings",
                "nonexistent",
                &Bounds::world()
            )
            .is_err()
        );
    }
}
