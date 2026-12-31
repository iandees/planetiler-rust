//! Port of `ScriptEnvironment.java`: type definitions for the environment that a script expression runs in.
//!
//! Java stores a list of CEL variable declarations and the input context class; here the declarations are implied by
//! the [`ContextKind`] (each kind declares the variables of its parents too) and the [`Root`] (which declares `args`
//! and `args.<name>` for every argument).

use std::fmt;

use crate::contexts::{ContextKind, FEATURE_RELATIONS, Root};

/// The variables available to an expression, and the kind of context it expects as input.
#[derive(Clone)]
pub struct ScriptEnvironment {
    kind: ContextKind,
    root: Root,
    /// False for the post-match and attribute environments of features that can't have `feature.relations`.
    with_relations: bool,
}

impl PartialEq for ScriptEnvironment {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.root == other.root && self.with_relations == other.with_relations
    }
}

impl fmt::Debug for ScriptEnvironment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ScriptEnvironment[{:?}]", self.kind)
    }
}

impl ScriptEnvironment {
    pub fn new(kind: ContextKind, root: Root) -> ScriptEnvironment {
        ScriptEnvironment { kind, root, with_relations: true }
    }

    /// The kind of context this environment's expressions take as input.
    pub fn kind(&self) -> ContextKind {
        self.kind
    }

    pub fn root(&self) -> &Root {
        &self.root
    }

    /// Returns a copy of this environment for a new input kind.
    pub fn for_input(&self, kind: ContextKind) -> ScriptEnvironment {
        ScriptEnvironment { kind, root: self.root.clone(), with_relations: self.with_relations }
    }

    /// Returns a copy of this environment that doesn't declare `feature.relations`, so scripts of features that can't
    /// have relations fail to parse instead of always seeing an empty list.
    pub fn without_relations(mut self) -> ScriptEnvironment {
        self.with_relations = false;
        self
    }

    /// Returns true if this environment declares `variable`.
    pub fn contains_variable(&self, variable: &str) -> bool {
        if variable == FEATURE_RELATIONS {
            return self.with_relations && self.kind >= ContextKind::FeaturePostMatch;
        }
        self.root.declares(variable) || self.kind.has_feature_variable(variable)
    }
}
