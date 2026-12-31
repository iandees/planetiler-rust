//! Port of `ShortbreadOptions.java`: which version of the Shortbread schema is produced, which name translations are
//! emitted, and which beyond-spec [`Experiment`]s are enabled.

use std::collections::BTreeSet;

use planetiler_core::config::arguments::Arguments;

use crate::experiment::Experiment;

/// The `--name_languages` entry that stands for [`EXTENDED_LANGUAGES`].
pub const EXTENDED: &str = "extended";

/// The languages behind `--name_languages=extended`: the OpenMapTiles language list without its non-IETF codes
/// (`ja_kana`, `ja_rm`), `tok` and the romanisations (`ja-Latn`, `ja-Hira`, `ko-Latn`), plus the languages with more
/// than about 25,000 `name:<code>` tags on taginfo that OpenMapTiles lacks (`gl`, `mr`, `ms`, `my`, `ne`, `sw`, `uz`).
pub const EXTENDED_LANGUAGES: &[&str] = &[
    "af", "am", "ar", "az", "be", "bg", "bn", "br", "bs", "ca", "co", "cs", "cy", "da", "de", "el", "en", "eo", "es",
    "et", "eu", "fa", "fi", "fr", "fy", "ga", "gd", "gl", "he", "hi", "hr", "hu", "hy", "id", "is", "it", "ja", "ka",
    "kk", "kn", "ko", "ku", "la", "lb", "lt", "lv", "mk", "ml", "mr", "ms", "mt", "my", "ne", "nl", "no", "oc", "pa",
    "pl", "pnb", "pt", "rm", "ro", "ru", "sk", "sl", "sq", "sr", "sr-Latn", "sv", "sw", "ta", "te", "th", "tr", "uk",
    "ur", "uz", "vi", "zh", "zh-Hans", "zh-Hant",
];

/// The output attribute and the OSM tag for one requested language, built once instead of per feature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameKeys {
    pub language: String,
    pub attribute: String,
    pub tag: String,
}

/// Schema-variant options of the Shortbread profile.
#[derive(Clone, Debug, PartialEq)]
pub struct ShortbreadOptions {
    /// Whether to produce Shortbread 1.1 (instead of the default 1.0).
    pub v11: bool,
    /// IETF language codes for the `name_<code>` attributes, sourced from `name:<code>` tags.
    pub languages: Vec<String>,
    /// The enabled beyond-spec experiments (empty = strict spec).
    pub experiments: BTreeSet<Experiment>,
    pub name_keys: Vec<NameKeys>,
}

impl ShortbreadOptions {
    pub fn new(v11: bool, languages: Vec<String>, experiments: BTreeSet<Experiment>) -> ShortbreadOptions {
        let name_keys = languages
            .iter()
            .map(|code| NameKeys {
                language: code.clone(),
                attribute: format!("name_{code}"),
                tag: format!("name:{code}"),
            })
            .collect();
        ShortbreadOptions { v11, languages, experiments, name_keys }
    }

    /// Reads the options, failing on a value the selected schema version rejects.
    pub fn from(args: &Arguments) -> anyhow::Result<ShortbreadOptions> {
        let version = args.get_string("shortbread_version", "Shortbread schema version: 1.0 or 1.1", "1.0");
        let v11 = match version.as_str() {
            "1.0" => false,
            "1.1" => true,
            _ => anyhow::bail!("Unknown shortbread_version '{version}'. Valid values: 1.0, 1.1"),
        };
        // 1.1 allows any IETF codes, defaulting to en/de for continuity; 1.0 fixes the set to en/de
        let requested = args.get_list(
            "name_languages",
            &format!(
                "IETF language codes to emit as name_<code> attributes, or '{EXTENDED}' for {} languages",
                EXTENDED_LANGUAGES.len()
            ),
            &["en", "de"],
        );
        if !v11 && requested.iter().map(String::as_str).collect::<BTreeSet<_>>() != BTreeSet::from(["de", "en"]) {
            anyhow::bail!(
                "Shortbread 1.0 defines only name_en and name_de, so name_languages must be en,de, got '{}'. Use \
                 --shortbread_version=1.1 for other languages.",
                requested.join(",")
            );
        }
        let languages = expand_languages(&requested)?;
        // beyond-spec features are opt-in; default is strict spec (no experiments)
        let experiments =
            Experiment::parse(&args.get_list::<&str>("shortbread_experiments", &Experiment::help(), &[]))?;
        Ok(ShortbreadOptions::new(v11, languages, experiments))
    }

    /// Whether the given beyond-spec experiment is enabled.
    pub fn has(&self, experiment: Experiment) -> bool {
        self.experiments.contains(&experiment)
    }
}

/// An IETF language tag as OSM uses it in `name:<code>` keys: a lower-case primary language, then optional subtags
/// (`[a-z]{2,3}(-[A-Za-z0-9]{2,8})*`).
fn is_language_code(code: &str) -> bool {
    let mut parts = code.split('-');
    let primary = parts.next().unwrap_or_default();
    (2..=3).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_lowercase())
        && parts.all(|p| (2..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Replaces [`EXTENDED`] with [`EXTENDED_LANGUAGES`] and drops repeated codes, keeping the first position. Fails on an
/// entry that is not a language code, so a typo or a `name:*` suffix that is not a language (such as `etymology`)
/// fails at startup instead of emitting an unused attribute.
pub fn expand_languages<S: AsRef<str>>(requested: &[S]) -> anyhow::Result<Vec<String>> {
    let mut languages: Vec<String> = Vec::new();
    for code in requested {
        let code = code.as_ref();
        let expanded: &[&str] = if code.to_lowercase() == EXTENDED {
            EXTENDED_LANGUAGES
        } else if is_language_code(code) {
            std::slice::from_ref(&code)
        } else {
            anyhow::bail!(
                "Invalid name_languages entry '{code}': expected an IETF language code as used in name:<code> tags \
                 (for example en, zh-Hant), or '{EXTENDED}'."
            );
        };
        for language in expanded {
            if !languages.iter().any(|l| l == language) {
                languages.push((*language).to_string());
            }
        }
    }
    Ok(languages)
}
