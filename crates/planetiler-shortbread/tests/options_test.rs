//! Port of `ShortbreadOptionsTest.java` and `ExperimentTest.java`.

use std::collections::BTreeSet;

use planetiler_core::config::arguments::Arguments;
use planetiler_shortbread::options::{EXTENDED_LANGUAGES, NameKeys, expand_languages};
use planetiler_shortbread::{Experiment, ShortbreadOptions};

fn try_options(args: &[(&str, &str)]) -> anyhow::Result<ShortbreadOptions> {
    ShortbreadOptions::from(&Arguments::of_pairs(args.iter().copied()))
}

fn options(args: &[(&str, &str)]) -> ShortbreadOptions {
    try_options(args).unwrap()
}

#[test]
fn defaults_to_10_with_english_and_german() {
    let options = options(&[]);
    assert!(!options.v11);
    assert_eq!(vec!["en", "de"], options.languages);
    assert!(options.experiments.is_empty());
}

#[test]
fn accepts_both_versions() {
    assert!(!options(&[("shortbread_version", "1.0")]).v11);
    assert!(options(&[("shortbread_version", "1.1")]).v11);
}

#[test]
fn unknown_version_fails() {
    for version in ["1.2", "1.10", "2", "latest"] {
        assert!(try_options(&[("shortbread_version", version)]).is_err(), "{version}");
    }
}

#[test]
fn version_10_accepts_only_english_and_german() {
    assert_eq!(vec!["de", "en"], options(&[("name_languages", "de,en")]).languages);
    for languages in ["en,de,fr", "fr", "en"] {
        assert!(try_options(&[("name_languages", languages)]).is_err(), "{languages}");
    }
}

#[test]
fn version_11_accepts_any_languages() {
    let options = options(&[("shortbread_version", "1.1"), ("name_languages", "en,fr,ko-Latn")]);
    assert_eq!(vec!["en", "fr", "ko-Latn"], options.languages);
}

#[test]
fn extended_list_is_valid_and_unique() {
    assert_eq!(81, EXTENDED_LANGUAGES.len());
    assert_eq!(81, EXTENDED_LANGUAGES.iter().collect::<BTreeSet<_>>().len());
    assert!(EXTENDED_LANGUAGES.contains(&"en") && EXTENDED_LANGUAGES.contains(&"de"));
    assert_eq!(EXTENDED_LANGUAGES.to_vec(), expand_languages(EXTENDED_LANGUAGES).unwrap());
}

#[test]
fn extended_list_is_documented() {
    // the code block right after the README's "### Names" heading lists the languages
    let readme = include_str!("../README.md");
    let block = readme.split_once("\n### Names").expect("### Names section").1.split("```").nth(1).unwrap();
    assert_eq!(EXTENDED_LANGUAGES.to_vec(), block.split_whitespace().collect::<Vec<_>>());
}

#[test]
fn version_11_expands_extended() {
    let options = options(&[("shortbread_version", "1.1"), ("name_languages", "extended")]);
    assert_eq!(EXTENDED_LANGUAGES.to_vec(), options.languages);
    assert_eq!(81, options.name_keys.len());
    let zh = EXTENDED_LANGUAGES.iter().position(|l| *l == "zh-Hant").unwrap();
    assert_eq!(
        NameKeys { language: "zh-Hant".into(), attribute: "name_zh-Hant".into(), tag: "name:zh-Hant".into() },
        options.name_keys[zh]
    );
}

#[test]
fn extended_combines_with_other_codes_without_repeats() {
    let languages = options(&[("shortbread_version", "1.1"), ("name_languages", "en,Extended,eo,tok")]).languages;
    assert_eq!("en", languages[0]);
    assert_eq!("tok", languages[languages.len() - 1]);
    assert_eq!(EXTENDED_LANGUAGES.len() + 1, languages.len());
    assert_eq!(languages.len(), languages.iter().collect::<BTreeSet<_>>().len());
}

#[test]
fn invalid_language_codes_fail() {
    for code in ["EN", "e", "english", "etymology", "name:en", "ja_kana", "zh-", "en de"] {
        let languages = format!("en,{code}");
        let args = [("shortbread_version", "1.1"), ("name_languages", languages.as_str())];
        assert!(try_options(&args).is_err(), "{languages}");
    }
}

#[test]
fn version_10_rejects_extended() {
    let error = try_options(&[("name_languages", "extended")]).unwrap_err();
    assert!(error.to_string().contains("'extended'"), "{error}");
}

fn parse(tokens: &[&str]) -> BTreeSet<Experiment> {
    Experiment::parse(tokens).unwrap()
}

#[test]
fn none_and_empty_yield_no_experiments() {
    assert!(parse(&[]).is_empty());
    assert!(parse(&["none"]).is_empty());
}

#[test]
fn all_enables_everything() {
    assert_eq!(BTreeSet::from(Experiment::ALL), parse(&["all"]));
}

#[test]
fn old_building_tokens_enable_3d_buildings() {
    let buildings = BTreeSet::from([Experiment::Buildings3d]);
    assert_eq!(buildings, parse(&["building_heights"]));
    assert_eq!(buildings, parse(&["Building_Parts"]));
    assert_eq!(buildings, parse(&["3d_buildings", "building_parts"]));
}

#[test]
fn help_lists_only_current_tokens() {
    let help = Experiment::help();
    assert!(help.contains("3d_buildings"));
    assert!(!help.contains("building_heights"));
    assert!(!help.contains("building_parts"));
}

#[test]
fn parses_subset_case_insensitively() {
    assert_eq!(
        BTreeSet::from([Experiment::LocaleNames, Experiment::BridgeNames]),
        parse(&["Locale_Names", " bridge_names "])
    );
}

#[test]
fn unknown_token_fails() {
    assert!(Experiment::parse(&["teleporter"]).is_err());
}

#[test]
fn every_token_is_documented() {
    let docs = include_str!("../docs/extensions.md");
    for experiment in Experiment::ALL {
        let heading = format!("## `{}`", experiment.token());
        assert!(docs.lines().any(|l| l == heading), "docs/extensions.md has no section {heading}");
    }
}
