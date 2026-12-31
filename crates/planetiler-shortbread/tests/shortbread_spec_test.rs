//! Port of `ShortbreadSpecTest.java`: runs the example-based specification in `shortbread.spec.yml` against the profile.

mod common;

use std::path::Path;

use planetiler_core::validator::base_schema_validator::assert_valid;
use planetiler_core::validator::schema_specification::SchemaSpecification;

#[test]
fn spec_examples() {
    let spec = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/resources/shortbread.spec.yml");
    assert_valid(&common::profile(&[]), &SchemaSpecification::load(&spec).unwrap());
}
