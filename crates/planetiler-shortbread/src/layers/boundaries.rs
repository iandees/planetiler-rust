//! Port of `layers/Boundaries.java`: the `boundaries` line layer and the `boundary_labels` layer.
//!
//! Boundary lines come only from the member ways of boundary relations: administrative relations with `admin_level` 2
//! or 4, and disputed relations. The relation's admin level / disputed flag is captured in pass 1 and read back on each
//! member way. `boundary_labels` are derived from administrative boundary polygons (admin_level 2 or 4) as an interior
//! label point.

use std::sync::Arc;

use planetiler_core::expression::expression::{self, Expression};
use planetiler_core::feature_collector::FeatureCollector;
use planetiler_core::forwarding_profile::FeatureProcessor;
use planetiler_core::forwarding_profile::OsmRelationPreprocessor;
use planetiler_core::reader::osm::osm_element::Relation;
use planetiler_core::reader::osm::osm_relation_info::OsmRelationInfo;
use planetiler_core::reader::source_feature::SourceFeature;
use planetiler_core::reader::source_feature::SourceFeatureExt;
use planetiler_core::reader::with_tags::WithTags;
use planetiler_core::util::sort_key::SortKey;

use crate::layers::place_labels::LABEL_BUFFER_PIXELS;
use crate::shortbread::OSM_SOURCE;
use crate::util::geo;

pub const LINES: &str = "boundaries";
pub const LABELS: &str = "boundary_labels";

named_layer!(Boundaries);

/// Relation info captured during pass 1: admin level (99 if disputed-only) and whether it is a disputed boundary.
#[derive(Debug)]
pub struct BoundaryRelation {
    id: i64,
    admin_level: i32,
    disputed: bool,
}

impl OsmRelationInfo for BoundaryRelation {
    fn id(&self) -> i64 {
        self.id
    }
}

/// Parses `admin_level` as a plain integer. Stricter than `parse_int_or_null`, which reads the leading number of a
/// value, so a multi-value `2;4` is not taken as 2.
fn parse_admin_level(tag: Option<&str>) -> Option<i32> {
    tag?.parse().ok()
}

impl OsmRelationPreprocessor for Boundaries {
    fn preprocess_osm_relation(&self, relation: &Relation) -> Option<Vec<Arc<dyn OsmRelationInfo>>> {
        if !relation.has_tag_str("type", "boundary") {
            return None;
        }
        let tag = relation.get_string("admin_level");
        let admin_level = parse_admin_level(tag.as_deref());
        let info = match relation.get_string("boundary").as_deref() {
            // Shortbread boundaries are only country (2) and state (4) lines
            Some("administrative") => {
                let level = admin_level.filter(|l| matches!(l, 2 | 4))?;
                BoundaryRelation { id: relation.id, admin_level: level, disputed: false }
            }
            // 1.0 accepts disputed relations with admin_level unset or 2 to 4, 1.1 unset, 2 or 4. A value that is set
            // but not an integer (e.g. `2;4`) matches neither.
            Some("disputed")
                if tag.is_none()
                    || admin_level.is_some_and(|l| match self.options.v11 {
                        true => matches!(l, 2 | 4),
                        false => (2..=4).contains(&l),
                    }) =>
            {
                BoundaryRelation { id: relation.id, admin_level: 99, disputed: true }
            }
            _ => return None,
        };
        Some(vec![Arc::new(info)])
    }
}

impl FeatureProcessor for Boundaries {
    fn filter(&self) -> Expression {
        // member ways are usually untagged, so we cannot filter on tags here
        expression::match_source(OSM_SOURCE)
    }

    fn process_feature(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        self.boundary_label(f, features);

        // boundary lines come from member ways; skip the relation feature itself (it carries a `type` tag)
        if f.has_tag("type") || !f.can_be_line() {
            return;
        }
        // the way's own boundary tags don't count: admin level and the disputed flag come from its parent relations
        let mut min_admin_level = 99;
        let mut disputed = false;
        for member in f.relation_info::<BoundaryRelation>() {
            if member.relation.disputed {
                disputed = true;
            } else {
                min_admin_level = min_admin_level.min(member.relation.admin_level);
            }
        }
        let min_zoom = match min_admin_level {
            2 => 0,
            4 => 7,
            // ways without an administrative parent relation, including disputed-only ones, are not drawn
            _ => return,
        };
        if f.has_tag_str("disputed", "yes") {
            disputed = true;
        }
        let maritime = f.has_tag_str("maritime", "yes") || f.has_tag_str("natural", "coastline");

        features
            .line(LINES)
            .set_min_zoom(min_zoom)
            .set_max_zoom(14)
            .set_min_pixel_size(0.0)
            .set_attr("admin_level", min_admin_level)
            .set_attr("maritime", maritime)
            .set_attr("disputed", disputed);
    }
}

impl Boundaries {
    fn boundary_label(&self, f: &dyn SourceFeature, features: &mut FeatureCollector<'_>) {
        // a label point carries a name: without one it is an unlabelled dot, which is what an unnamed closed member way
        // of a boundary relation would otherwise add
        if !f.can_be_polygon() || !f.has_tag_str("boundary", "administrative") || !f.has_tag("name") {
            return;
        }
        let Some(admin_level @ (2 | 4)) = parse_admin_level(f.get_string("admin_level").as_deref()) else { return };
        // the min-area thresholds and way_area are Web-Mercator-projected (not geodesic), per the spec. It is 0 for a
        // broken multipolygon, so this also guards unbuildable geometries.
        let mercator_m2 = geo::mercator_area_square_meters(f);
        if mercator_m2 <= 0.0 {
            return;
        }
        let area_km2 = mercator_m2 / 1e6;
        let min_zoom = if admin_level == 2 && area_km2 >= 2e6 {
            2
        } else if area_km2 >= 7e5 {
            3
        } else if area_km2 >= 1e5 {
            4
        } else {
            5
        };
        let label = features
            .point_on_surface(LABELS)
            .set_min_zoom(min_zoom)
            .set_max_zoom(14)
            // country and state names are long and often cross tile edges
            .set_buffer_pixels(LABEL_BUFFER_PIXELS)
            .set_attr("admin_level", admin_level)
            // whole hectares (Mercator projection), per the spec, written as an integer
            .set_attr("way_area", (mercator_m2 / 1e4).round() as i64)
            // spec: labels are sorted by way_area in descending order
            .set_sort_key_descending(SortKey::order_by_log_max_levels(mercator_m2, 1.0, 1e15).get());
        self.set_names(label, f);
    }
}

relation_feature_handler!(Boundaries);
