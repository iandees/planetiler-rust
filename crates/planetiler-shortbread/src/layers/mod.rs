//! The layers of the Shortbread schema (Java package `org.versatiles.shortbread.layers`).

/// Implements [`Handler`](planetiler_core::forwarding_profile::Handler) for a layer that only processes features (Java
/// shortbread layers are not `HandlerForLayer`s, so they have no name).
macro_rules! feature_handler {
    ($t:ty) => {
        impl planetiler_core::forwarding_profile::Handler for $t {
            fn as_feature_processor(&self) -> Option<&dyn planetiler_core::forwarding_profile::FeatureProcessor> {
                Some(self)
            }
        }
    };
}

/// Like `feature_handler!` for a layer that also preprocesses OSM relations.
macro_rules! relation_feature_handler {
    ($t:ty) => {
        impl planetiler_core::forwarding_profile::Handler for $t {
            fn as_feature_processor(&self) -> Option<&dyn planetiler_core::forwarding_profile::FeatureProcessor> {
                Some(self)
            }

            fn as_osm_relation_preprocessor(
                &self,
            ) -> Option<&dyn planetiler_core::forwarding_profile::OsmRelationPreprocessor> {
                Some(self)
            }
        }
    };
}

/// Declares a layer struct that holds the options and the optional country index used for names.
macro_rules! named_layer {
    ($(#[$meta:meta])* $t:ident) => {
        $(#[$meta])*
        pub struct $t {
            options: std::sync::Arc<$crate::options::ShortbreadOptions>,
            countries: Option<std::sync::Arc<$crate::util::country_languages::CountryLanguages>>,
        }

        impl $t {
            pub fn new(
                options: std::sync::Arc<$crate::options::ShortbreadOptions>,
                countries: Option<std::sync::Arc<$crate::util::country_languages::CountryLanguages>>,
            ) -> $t {
                $t { options, countries }
            }

            fn set_names(
                &self,
                feature: &mut planetiler_core::feature_collector::Feature<'_>,
                source: &dyn planetiler_core::reader::source_feature::SourceFeature,
            ) {
                $crate::util::names::set_names(feature, source, &self.options.name_keys, self.countries.as_deref());
            }
        }
    };
}

pub mod addresses;
pub mod aerialways;
pub mod boundaries;
pub mod bridges;
pub mod buildings;
pub mod dams;
pub mod ferries;
pub mod land;
pub mod mountain_peaks;
pub mod ocean;
pub mod piers;
pub mod place_labels;
pub mod pois;
pub mod public_transport;
pub mod sites;
pub mod street_labels;
pub mod streets;
pub mod water_lines;
pub mod water_polygons;

pub use addresses::Addresses;
pub use aerialways::Aerialways;
pub use boundaries::Boundaries;
pub use bridges::Bridges;
pub use buildings::Buildings;
pub use dams::Dams;
pub use ferries::Ferries;
pub use land::Land;
pub use mountain_peaks::MountainPeaks;
pub use ocean::Ocean;
pub use piers::Piers;
pub use place_labels::PlaceLabels;
pub use pois::Pois;
pub use public_transport::PublicTransport;
pub use sites::Sites;
pub use street_labels::StreetLabels;
pub use streets::Streets;
pub use water_lines::WaterLines;
pub use water_polygons::WaterPolygons;
