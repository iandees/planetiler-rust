//! Port of `InRelation.java` and `MatchedRelation.java`: the `__in_relation__` filter and the relations it matched.

use std::any::Any;
use std::fmt;
use std::sync::Arc;

use planetiler_core::expression::expression::{CustomExpression, Expression, ExpressionInput, MatchKeys};
use planetiler_core::expression::simplifiable::Simplifiable;
use planetiler_core::reader::osm::osm_relation_info::{OsmRelationInfo, RelationMember};
use planetiler_core::reader::source_feature::SourceFeatureExt;
use planetiler_core::value::Tags;

use crate::contexts::{Root, ScriptContext, uses_relation_role};
use crate::expression::BooleanExpressionScript;

/// The pseudo tag of a `__in_relation__` filter that matches the element's role in the relation.
pub const ROLE_KEY: &str = "role";

/// A boolean expression parsed from an `__in_relation__` filter that matches OSM elements that are members of a
/// relation where [`InRelation::member_test`] matches the relation's tags and the element's `role` in it.
///
/// Cheap to clone. Clones are the same filter, which is how a [`MatchedRelation`] records the filters it matched.
#[derive(Clone)]
pub struct InRelation(Arc<Tests>);

struct Tests {
    member_test: Expression,
    relation_test: Expression,
}

impl fmt::Debug for InRelation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InRelation({})", self.0.member_test)
    }
}

impl PartialEq for InRelation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.member_test == other.0.member_test
    }
}

impl InRelation {
    /// Returns a filter that matches memberships where `test` matches.
    pub fn of(test: Expression) -> InRelation {
        // Simplify up front so equal filters stay equal when the expression around them gets simplified.
        let member_test = test.simplify();
        // the filter that decides which relations we need to keep ignores anything that can't be known until a member
        // is matched
        let relation_test = member_test
            .ignore(&|e| match e {
                Expression::MatchAny(any) => any.field.as_deref() == Some(ROLE_KEY),
                Expression::MatchField(field) => &**field == ROLE_KEY,
                Expression::Custom(custom) => custom
                    .as_any()
                    .downcast_ref::<BooleanExpressionScript>()
                    .is_some_and(|script| uses_relation_role(script.expression_text())),
                _ => false,
            })
            .simplify();
        InRelation(Arc::new(Tests { member_test, relation_test }))
    }

    /// Test on a relation context that has the membership's role.
    pub fn member_test(&self) -> &Expression {
        &self.0.member_test
    }

    /// [`InRelation::member_test`] with every role test (including scripts that read it) assumed to match, so that
    /// pass 1 can tell which relations may be needed before roles are known.
    pub fn relation_test(&self) -> &Expression {
        &self.0.relation_test
    }

    /// Returns true if `member` is a membership that matches this filter.
    pub fn accepts(&self, member: &RelationMember<MatchedRelation>, root: &Root) -> bool {
        let relation = member.relation();
        relation.filters.iter().any(|filter| Arc::ptr_eq(&filter.0, &self.0))
            && self.member_test().evaluate(&root.create_relation_context(
                relation.id,
                &relation.tags,
                Some(&member.role),
            ))
    }
}

impl CustomExpression for InRelation {
    fn evaluate(&self, input: &dyn ExpressionInput, _match_keys: Option<&mut MatchKeys>) -> bool {
        let Some(context) = ScriptContext::from_input(input) else {
            return false;
        };
        context.feature().and_then(|f| f.source_feature()).is_some_and(|feature| {
            feature.relation_info::<MatchedRelation>().iter().any(|member| self.accepts(member, context.root()))
        })
    }

    fn generate_java_code(&self) -> Option<String> {
        Some(format!("inRelation({})", self.0.member_test))
    }

    fn dyn_eq(&self, other: &dyn CustomExpression) -> bool {
        other.as_any().downcast_ref::<InRelation>() == Some(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// An OSM relation that matched one or more `__in_relation__` filters, stored from pass 1 so that expressions on its
/// members can test and use it in pass 2.
#[derive(Debug)]
pub struct MatchedRelation {
    pub id: i64,
    /// The relation tags that expressions read, see [`crate::relation_tag_usage`].
    pub tags: Arc<Tags>,
    /// The `__in_relation__` filters that this relation matched.
    pub filters: Box<[InRelation]>,
}

impl OsmRelationInfo for MatchedRelation {
    fn id(&self) -> i64 {
        self.id
    }

    fn estimate_memory_usage_bytes(&self) -> u64 {
        let tags: usize = self.tags.iter().map(|(k, v)| 80 + k.len() + v.as_str().map_or(0, str::len)).sum();
        (64 + self.filters.len() * size_of::<InRelation>() + tags) as u64
    }
}
