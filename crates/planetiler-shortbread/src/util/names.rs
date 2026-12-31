//! Port of `util/Names.java`: sets the Shortbread name attributes from their OSM tags, `name` from `name` and one
//! `name_<code>` from `name:<code>` per requested language, each only when the tag is present. Values are emitted as
//! tagged, including `;` separated lists.
//!
//! EXPERIMENT `locale_names`: when a [`CountryLanguages`] index is supplied, a feature's unqualified `name` is also
//! copied into `name_<lang>` when the feature lies in a country whose default language is `<lang>`.

use planetiler_core::feature_collector::Feature;
use planetiler_core::reader::source_feature::SourceFeature;

use crate::options::NameKeys;
use crate::util::attrs;
use crate::util::country_languages::CountryLanguages;

pub fn set_names(
    feature: &mut Feature<'_>,
    source: &dyn SourceFeature,
    languages: &[NameKeys],
    countries: Option<&CountryLanguages>,
) {
    let name = source.get_string("name");
    attrs::set_if_present(feature, "name", name.as_deref());
    for keys in languages {
        attrs::set_if_present(feature, &keys.attribute, source.get_string(&keys.tag));
    }
    if let (Some(countries), Some(name)) = (countries, name.filter(|n| !n.is_empty()))
        && let Some(language) = countries.language_at(source)
        // only fill the translated field if it is requested, and still empty (not already set from name:<lang>)
        && let Some(keys) = languages.iter().find(|keys| keys.language == language)
        && source.get_string(&keys.tag).is_none_or(|v| v.is_empty())
    {
        feature.set_attr(keys.attribute.as_str(), name);
    }
}
