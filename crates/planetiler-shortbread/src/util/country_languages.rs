//! Port of `util/CountryLanguages.java`: a country to default-language spatial lookup, used to infer the language of an
//! unqualified OSM `name` tag from where the feature sits. Built from the Natural Earth `ne_10m_admin_0_countries`
//! polygons, a source read *before* the OSM source so the index is complete before any OSM feature is processed.
//!
//! EXPERIMENT `locale_names` (beyond Shortbread 1.0/1.1). Countries with several languages (CH, BE, LU, CA, ...) are
//! left out to avoid guessing.

use std::sync::atomic::{AtomicBool, Ordering};

use geo_types::Geometry;
use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::{self, FeatureCollector};
use planetiler_core::forwarding_profile::{FeatureProcessor, FinishHandler, Handler};
use planetiler_core::geo::polygon_index::PolygonIndex;
use planetiler_core::profile::FeatureConsumer;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::shortbread::OSM_SOURCE;

/// Natural Earth source name.
pub const SOURCE: &str = "ne_10m_admin_0_countries";

// Language -> the countries (ISO 3166-1 alpha-2) whose unqualified `name` is taken to be in that language. A country is
// listed when Nominatim's settings/country_settings.yaml gives it exactly this one language and, for a non-Latin
// script, its place and street names are mostly written in that script: Bangladesh, Nepal and Myanmar are left out.
// Exceptions, where Nominatim also lists regional or minority languages: BO, ES, FI, IE, IT, NO, NZ, PY, and TW.
pub const COUNTRIES_BY_LANGUAGE: &[(&str, &str)] = &[
    ("ar", "AE BH EG JO KW LY OM QA SA SY YE"),
    ("az", "AZ"),
    ("bg", "BG"),
    ("ca", "AD"),
    ("cs", "CZ"),
    ("da", "DK"),
    ("de", "AT DE LI"),
    ("el", "GR"),
    (
        "en",
        "AG AI AU BB BM BS BZ DM FJ FK FM GB GD GG GH GI GM GS GY IE IM IO JE JM KI KN KY LC LR MS NG NZ SB SH SL SS \
         TC TO TT TV US VC VG ZM",
    ),
    ("es", "AR BO CL CO CR CU DO EC ES GT HN MX NI PA PE PY SV UY VE"),
    ("et", "EE"),
    ("fa", "IR"),
    ("fi", "FI"),
    ("fr", "BF BI BJ CD CG CI FR GA GN MC ML NE SN TG"),
    ("he", "IL"),
    ("hr", "HR"),
    ("hu", "HU"),
    ("hy", "AM"),
    ("id", "ID"),
    ("is", "IS"),
    ("it", "IT SM VA"),
    ("ja", "JP"),
    ("ka", "GE"),
    ("ko", "KP KR"),
    ("lt", "LT"),
    ("lv", "LV"),
    ("mk", "MK"),
    ("ms", "BN MY"),
    ("nl", "NL SR"),
    ("no", "NO"),
    ("pl", "PL"),
    ("pt", "AO BR CV GW MZ PT ST"),
    ("ro", "RO"),
    ("ru", "RU"),
    ("sk", "SK"),
    ("sl", "SI"),
    ("sq", "AL"),
    ("sr", "RS"),
    ("sv", "SE"),
    ("th", "TH"),
    ("tr", "TR"),
    ("uk", "UA"),
    ("vi", "VN"),
    ("zh", "CN TW"),
];

/// The default language of the country with this ISO 3166-1 alpha-2 code.
pub fn language_of(iso: &str) -> Option<&'static str> {
    COUNTRIES_BY_LANGUAGE
        .iter()
        .find(|(_, countries)| countries.split(' ').any(|c| c == iso))
        .map(|(language, _)| *language)
}

// Natural Earth admin_0 ISO field, by preference. *_EH variants fill the "-99" gaps in the plain field.
const ISO_FIELDS: [&str; 4] = ["ISO_A2_EH", "ISO_A2", "iso_a2_eh", "iso_a2"];

pub struct CountryLanguages {
    index: PolygonIndex<&'static str>,
    requested_languages: Vec<String>,
    source_read: AtomicBool,
}

impl CountryLanguages {
    /// `requested_languages` are the `name_<code>` languages this run emits; others are never indexed.
    pub fn new<S: AsRef<str>>(requested_languages: &[S]) -> CountryLanguages {
        CountryLanguages {
            index: PolygonIndex::create(),
            requested_languages: requested_languages.iter().map(|l| l.as_ref().to_string()).collect(),
            source_read: AtomicBool::new(false),
        }
    }

    /// Indexes a country polygon.
    pub fn add_country(&self, f: &dyn SourceFeature) {
        self.source_read.store(true, Ordering::Relaxed);
        let Some(iso) = iso_code(f) else { return };
        let Some(language) = language_of(&iso) else { return };
        if !self.requested_languages.iter().any(|l| l == language) {
            return;
        }
        match f.world_geometry() {
            Ok(geometry) => self.index.put(geometry, language),
            Err(e) => tracing::warn!("Skipping country {iso} with invalid geometry: {e}"),
        }
    }

    /// Whether any feature of the Natural Earth source reached this handler, indexed or not.
    pub fn source_was_read(&self) -> bool {
        self.source_read.load(Ordering::Relaxed)
    }

    /// The default language of the country containing this feature's centroid, or `None` if the feature is outside
    /// every indexed country (or its geometry is unusable).
    pub fn language_at(&self, f: &dyn SourceFeature) -> Option<&'static str> {
        match f.centroid() {
            Ok(Geometry::Point(point)) => self.index.get_only_containing(point),
            _ => None,
        }
    }
}

fn iso_code(f: &dyn SourceFeature) -> Option<String> {
    ISO_FIELDS
        .iter()
        .find_map(|field| f.get_string(field).filter(|v| !v.is_empty() && v != "-99"))
        .map(|v| v.to_uppercase())
}

impl FeatureProcessor for CountryLanguages {
    fn process_feature(&self, f: &dyn SourceFeature, _features: &mut FeatureCollector<'_>) {
        self.add_country(f);
    }

    fn filter(&self) -> Expression {
        expression::match_source(SOURCE)
    }
}

impl FinishHandler for CountryLanguages {
    // This instance only exists when locale_names is on, and `shortbread_main` declares the Natural Earth source before
    // OSM. A profile run by other code might not, and would then emit tiles with every geofenced name silently missing.
    fn finish(&self, source_name: &str, _factory: &feature_collector::Factory, _emit: &mut FeatureConsumer<'_>) {
        if source_name == OSM_SOURCE && !self.source_was_read() {
            tracing::error!(
                "The locale_names experiment is enabled but the '{SOURCE}' source was not read, so no name_<lang> is \
                 filled from name. Declare it before the OSM source, as shortbread_main does, or disable locale_names."
            );
        }
    }
}

impl Handler for CountryLanguages {
    fn as_feature_processor(&self) -> Option<&dyn FeatureProcessor> {
        Some(self)
    }

    fn as_finish_handler(&self) -> Option<&dyn FinishHandler> {
        Some(self)
    }
}
