//! The parts of Java's `TestUtils` the tests use: runs the profile on one source feature and snapshots the output.
#![allow(dead_code)]

use geo_types::Geometry;
use planetiler_core::config::arguments::Arguments;
use planetiler_core::config::planetiler_config::PlanetilerConfig;
use planetiler_core::feature_collector::Factory;
use planetiler_core::geo::test_utils::{new_line_string, new_point, new_polygon};
use planetiler_core::profile::Profile;
use planetiler_core::reader::simple_feature::SimpleFeature;
use planetiler_core::reader::source_feature::SourceFeature;
use planetiler_core::stats::stats::in_memory;
use planetiler_core::value::{Tags, Value};
use planetiler_shortbread::{OSM_SOURCE, Shortbread};

/// An output feature, with the zoom-dependent values at z0 to z14.
pub struct Out {
    pub layer: String,
    pub min_zoom: u32,
    pub sort_key: i32,
    pub geometry: Geometry<f64>,
    attrs: Vec<Tags>,
    pub buffer: Vec<f64>,
    pub label_grid_size: Vec<f64>,
}

impl Out {
    pub fn attrs_at(&self, zoom: u32) -> &Tags {
        &self.attrs[zoom as usize]
    }

    /// The attribute at z14.
    pub fn attr(&self, key: &str) -> Option<&Value> {
        self.attrs[14].get(key)
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        self.attr(key).and_then(Value::as_str)
    }

    pub fn int(&self, key: &str) -> Option<i64> {
        match self.attr(key) {
            Some(Value::Int(i)) => Some(*i),
            None => None,
            other => panic!("{key} is not an integer: {other:?}"),
        }
    }

    pub fn bool(&self, key: &str) -> Option<bool> {
        match self.attr(key) {
            Some(Value::Bool(b)) => Some(*b),
            None => None,
            other => panic!("{key} is not a boolean: {other:?}"),
        }
    }
}

pub fn config(args: &[(&str, &str)]) -> PlanetilerConfig {
    PlanetilerConfig::from(&Arguments::of_pairs(args.iter().copied())).unwrap()
}

pub fn profile(args: &[(&str, &str)]) -> Shortbread {
    Shortbread::new(&config(args)).unwrap()
}

pub fn process(profile: &Shortbread, feature: &dyn SourceFeature) -> Vec<Out> {
    let factory = Factory::new(PlanetilerConfig::defaults(), in_memory());
    let mut collector = factory.get(feature);
    profile.process_feature(feature, &mut collector);
    collector
        .iter()
        .map(|f| Out {
            layer: f.get_layer().to_string(),
            min_zoom: f.get_min_zoom(),
            sort_key: f.get_sort_key(),
            geometry: f.get_geometry().clone(),
            attrs: (0..=14).map(|z| (**f.get_attrs_at_zoom(z)).clone()).collect(),
            buffer: (0..=14).map(|z| f.get_buffer_pixels_at_zoom(z)).collect(),
            label_grid_size: (0..=14).map(|z| f.get_point_label_grid_pixel_size_at_zoom(z)).collect(),
        })
        .collect()
}

pub fn osm(geometry: impl Into<Geometry<f64>>, tags: Tags) -> SimpleFeature {
    SimpleFeature::create(geometry, tags, OSM_SOURCE, None::<&str>, 1)
}

pub fn point(tags: Tags) -> SimpleFeature {
    osm(new_point(0.0, 0.0), tags)
}

pub fn line(tags: Tags) -> SimpleFeature {
    osm(new_line_string(&[0.0, 0.0, 1.0, 1.0]), tags)
}

/// A square with corners at (0, 0) and (size, size) in degrees.
pub fn square_of(size: f64, tags: Tags) -> SimpleFeature {
    osm(new_polygon(&[0.0, 0.0, size, 0.0, size, size, 0.0, size, 0.0, 0.0]), tags)
}

pub fn square(tags: Tags) -> SimpleFeature {
    square_of(1.0, tags)
}

pub fn has_layer(features: &[Out], layer: &str) -> bool {
    features.iter().any(|f| f.layer == layer)
}

pub fn only<'a>(features: &'a [Out], layer: &str) -> &'a Out {
    let matches: Vec<&Out> = features.iter().filter(|f| f.layer == layer).collect();
    assert_eq!(
        1,
        matches.len(),
        "expected exactly one {layer} feature in {:?}",
        features.iter().map(|f| &f.layer).collect::<Vec<_>>()
    );
    matches[0]
}
