//! Port of `RelationTagUsage.java`: the relation tags that a schema's expressions read, so OSM processing can keep
//! only the relation tags that are needed in memory.
//!
//! Every relation tag map in a script (`relation.tags`, `r.tags`, ...) must be read right where it appears with a
//! constant key, like `r.tags.name`, `r.tags["name:en"]` or `has(r.tags.ref)`. Any other use, like `size(r.tags)`,
//! `r.tags[key]` or `r.tags.get("ref")`, keeps every tag.

use std::collections::HashSet;

use cel::Env;
use cel::common::ast::{CallExpr, EntryExpr, Expr, IdedExpr, LiteralValue, operators};
use planetiler_core::expression::expression::Expression;
use planetiler_core::value::Tags;

use crate::contexts::{FEATURE_RELATIONS, RELATION_TAGS};
use crate::expression::script_environment::ScriptEnvironment;
use crate::in_relation::InRelation;

const LOOP_MACROS: &[&str] = &["all", "exists", "exists_one", "existsOne", "filter", "map", "sortBy"];
/// Functions that can keep some tags of a relation without needing the full set of tags (sort/distinct need all).
const PICK_RELATIONS: &[&str] = &["filter", "sortBy", "reverse", "slice"];
const PICK_RELATION: &[&str] = &["first", "last"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `feature.relations`, or some of them like `feature.relations.filter(...)`
    Relations,
    /// a loop variable over relations, `relations[i]` or `relations.first()`
    Relation,
    /// `x.tags` for anything except `feature.tags`: `relation.tags`, `r.tags`, `feature.relations[0].tags`, ...
    Tags,
    Other,
}

/// The relation tags that expressions may read.
#[derive(Debug, Default)]
pub struct RelationTagUsage {
    keys: HashSet<String>,
    relation_variables: HashSet<String>,
    all_keys: bool,
}

impl RelationTagUsage {
    /// Records the relation tags that the tag filters of `filter` test.
    pub fn add_filter(&mut self, filter: &InRelation) {
        filter.member_test().visit(&mut |e| match e {
            Expression::MatchAny(any) => self.keys.extend(any.field.as_deref().map(str::to_string)),
            Expression::MatchField(field) => {
                self.keys.insert(field.to_string());
            }
            // scripts get recorded when they are parsed, and nothing else reads relation tags
            _ => {}
        });
    }

    /// Returns the entries of `tags` that expressions may read, which is all of them when that isn't known.
    pub fn keep_used(&self, tags: &Tags) -> Tags {
        if self.all_keys {
            tags.clone()
        } else {
            tags.iter().filter(|(k, _)| self.keys.contains(k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
        }
    }

    /// Records the relation tags that `script` reads, if `environment` gives it access to relations.
    pub fn add_script(&mut self, script: &str, environment: &ScriptEnvironment) {
        if !environment.contains_variable(FEATURE_RELATIONS) && !environment.contains_variable(RELATION_TAGS) {
            return;
        }
        // Without macros, has(r.tags.x) stays a call on r.tags.x instead of expanding into a presence test.
        match Env::default().parser().parse(script) {
            Ok(expr) => {
                self.relation_variables.clear();
                self.visit(&expr, None);
            }
            Err(_) => self.all_keys = true,
        }
    }

    // Every field name and string constant in the script counts as a key, which keeps a few extra tags but never
    // misses one, so only the places that could hand out a whole relation or tag map need to be checked.
    fn visit(&mut self, expr: &IdedExpr, parent: Option<&IdedExpr>) {
        let kind = self.kind_of(expr);
        if kind != Kind::Other && !parent.is_some_and(|parent| reads_part_of(kind, expr, parent)) {
            self.all_keys = true;
        }
        match &expr.expr {
            Expr::Literal(LiteralValue::String(s)) => {
                self.keys.insert(s.inner().to_string());
            }
            Expr::Literal(_) | Expr::Ident(_) => {}
            Expr::Select(select) => {
                self.keys.insert(select.field.clone());
                self.visit(&select.operand, Some(expr));
            }
            Expr::Call(call) => {
                let mut args = &call.args[..];
                if let Some(target) = &call.target {
                    self.visit(target, Some(expr));
                    if LOOP_MACROS.contains(&call.func_name.as_str())
                        && self.kind_of(target) == Kind::Relations
                        && args.len() > 1
                        && let Expr::Ident(name) = &args[0].expr
                    {
                        // The loop variable is a declaration, not a use. Shadowing names only makes kind_of match too
                        // much.
                        self.relation_variables.insert(name.clone());
                        args = &args[1..];
                    }
                }
                for arg in args {
                    self.visit(arg, Some(expr));
                }
            }
            Expr::List(list) => {
                for element in &list.elements {
                    self.visit(element, Some(expr));
                }
            }
            Expr::Map(map) => {
                for entry in &map.entries {
                    if let EntryExpr::MapEntry(entry) = &entry.expr {
                        self.visit(&entry.key, Some(expr));
                        self.visit(&entry.value, Some(expr));
                    } else {
                        self.all_keys = true;
                    }
                }
            }
            // not produced by configs, so don't guess what they read
            _ => self.all_keys = true,
        }
    }

    fn kind_of(&self, expr: &IdedExpr) -> Kind {
        match &expr.expr {
            Expr::Ident(name) if self.relation_variables.contains(name) => Kind::Relation,
            Expr::Select(select) => {
                let on_feature = matches!(&select.operand.expr, Expr::Ident(name) if name == "feature");
                match select.field.as_str() {
                    "relations" if on_feature => Kind::Relations,
                    "tags" if !on_feature => Kind::Tags,
                    _ => Kind::Other,
                }
            }
            Expr::Call(CallExpr { func_name, target: Some(target), .. }) if self.kind_of(target) == Kind::Relations => {
                if PICK_RELATIONS.contains(&func_name.as_str()) {
                    Kind::Relations
                } else if PICK_RELATION.contains(&func_name.as_str()) {
                    Kind::Relation
                } else {
                    Kind::Other
                }
            }
            Expr::Call(call)
                if call.func_name == operators::INDEX
                    && call.args.first().is_some_and(|a| self.kind_of(a) == Kind::Relations) =>
            {
                Kind::Relation
            }
            _ => Kind::Other,
        }
    }
}

/// True for `x.field`, `relations.map(r, ...)`, `relations.first()`, `relations.size()`, `size(relations)`,
/// `relations[i]` or `tags["key"]`, where `parent` only reads part of `expr`.
fn reads_part_of(kind: Kind, expr: &IdedExpr, parent: &IdedExpr) -> bool {
    let call = match &parent.expr {
        Expr::Select(_) => return true,
        Expr::Call(call) => call,
        _ => return false,
    };
    let function = call.func_name.as_str();
    if call.target.as_deref().is_some_and(|target| std::ptr::eq(target, expr)) {
        return kind == Kind::Relations
            && (function == "size"
                || LOOP_MACROS.contains(&function)
                || PICK_RELATIONS.contains(&function)
                || PICK_RELATION.contains(&function));
    }
    if !call.args.first().is_some_and(|first| std::ptr::eq(first, expr)) {
        return false;
    }
    match kind {
        Kind::Relations => function == "size" || function == operators::INDEX,
        Kind::Tags => {
            function == operators::INDEX
                && matches!(call.args.get(1).map(|a| &a.expr), Some(Expr::Literal(LiteralValue::String(_))))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use planetiler_core::expression::expression::{and, match_any, match_field, not};
    use planetiler_core::tags;

    use super::*;
    use crate::contexts::{ContextKind, Root};

    // "other" is never read by any test case
    fn all_tags() -> Tags {
        tags! {"a" => "1", "b" => "2", "name" => "n", "name:en" => "e", "ref" => "r", "other" => "o"}
    }

    /// `needed_keys` is a space-separated list of keys that must be kept, or `*` for all of them.
    #[track_caller]
    fn assert_keeps(usage: &RelationTagUsage, needed_keys: &str, what: &str) {
        let tags = all_tags();
        let kept = usage.keep_used(&tags);
        if needed_keys == "*" {
            assert_eq!(tags, kept, "{what}");
        } else {
            for key in needed_keys.split_whitespace() {
                assert_eq!(tags.get(key), kept.get(key), "{what}: {key}");
            }
            assert!(!kept.contains_key("other"), "{what}: {kept:?}");
        }
    }

    #[track_caller]
    fn assert_script_keeps(script: &str, environment: &ScriptEnvironment, needed_keys: &str) {
        let mut usage = RelationTagUsage::default();
        usage.add_script(script, environment);
        assert_keeps(&usage, needed_keys, script);
    }

    #[test]
    fn test_post_match_script() {
        for (script, needed_keys) in [
            ("feature.relations.map(r, r.tags.name).join(';')", "name"),
            ("feature.relations.map(r, has(r.tags.name), r.tags.name)", "name"),
            ("feature.relations.map(relation, relation.tags.a)", "a"),
            ("feature.relations.filter(r, r.role == 'stop').map(r, r.tags.ref)", "ref"),
            ("feature.relations.map(r, feature.relations.map(s, s.tags.a + r.tags.b))", "a b"),
            ("min(feature.relations.map(r, has(r.tags.a), int(r.tags.a)))", "a"),
            ("feature.relations[0].tags.name", "name"),
            ("feature.relations[size(feature.relations) - 1].tags.ref", "ref"),
            ("feature.relations[int(feature.relations[0].tags.a)].tags.b", "a b"),
            ("size(feature.relations) > 0 ? feature.relations[0].tags.name : feature.tags.name", "name"),
            ("{'k': feature.relations[0].tags.a, feature.relations[0].tags.b: 1}", "a b"),
            ("[feature.relations[0].tags.a, feature.relations[0].tags['ref']]", "a ref"),
            ("feature.relations.map(r, string(r.id) + r.role)", ""),
            ("size(feature.relations) > 0", ""),
            ("feature.tags.name + feature.tags[feature.tags.key]", ""),
            ("feature.relations.map(r, r.tags.a + feature.tags[feature.tags.key])", "a"),
            ("feature.relations.map(r, r.tags['name:en'])", "name:en"),
            ("feature.relations.filter(r, r.role == 'stop').map(s, s.tags.a)", "a"),
            ("feature.relations.filter(r, has(r.tags.a))[0].tags.b", "a b"),
            ("size(feature.relations.filter(r, r.tags.a == '1')) + feature.relations.size()", "a"),
            ("feature.relations.sortBy(r, r.tags.name).map(r, r.tags.ref)", "name ref"),
            ("feature.relations.first().tags.name", "name"),
            ("feature.relations.last().tags['name:en']", "name:en"),
            ("feature.relations.reverse()[0].tags.a", "a"),
            ("feature.relations.slice(0, 2).map(r, r.tags.b)", "b"),
            ("feature.relations.filter(r, has(r.tags.a)).sortBy(r, r.tags.name).first().tags.ref", "a name ref"),
            ("size(feature.relations.reverse())", ""),
            ("feature.relations.filter(r, r.tags.has('a'))", "*"),
            ("feature.relations.map(r, r.tags.get('b'))", "*"),
            ("feature.relations.filter(r, 'a' in r.tags)", "*"),
            ("feature.relations.map(r, r.tags[r.role])", "*"),
            ("feature.relations.map(r, r.tags['name:' + r.role])", "*"),
            ("feature.relations.map(r, r.tags)", "*"),
            ("feature.relations.map(r, r.tags).map(t, t.a)", "*"),
            ("feature.relations.map(r, size(r.tags))", "*"),
            ("feature.relations.map(r, r.tags.size())", "*"),
            ("feature.relations.map(r, r.tags.exists(k, k == 'a'))", "*"),
            ("feature.relations.map(r, r.tags.map(k, k))", "*"),
            ("feature.relations.map(r, r.tags == {'a': '1'})", "*"),
            ("feature.relations.map(r, r.tags.has(r.role))", "*"),
            ("feature.relations.map(r, r.tags.get(feature.tags.key))", "*"),
            ("feature.relations.map(r, feature.tags.key in r.tags)", "*"),
            ("feature.relations.map(r, r['tags'].a)", "*"),
            ("feature.relations[0]['tags']['a']", "*"),
            ("[feature.relations[0].tags][0].a", "*"),
            ("(true ? feature.relations[0].tags : {}).a", "*"),
            ("coalesce(feature.relations[0].tags, {}).a", "*"),
            ("feature.relations", "*"),
            ("feature.relations[0]", "*"),
            ("feature.relations.filter(r, r.role == 'stop')", "*"),
            ("feature.relations + []", "*"),
            ("(true ? feature.relations : []).map(r, r.tags.a)", "*"),
            ("[feature.relations][0][0].tags.a", "*"),
            ("feature.relations.map(r, r)", "*"),
            ("feature.relations.map(r, [r][0].tags.a)", "*"),
            ("feature.relations.map(r, r.map(k, r[k]))", "*"),
            ("feature.relations.map(r, r['ta' + 'gs'])", "*"),
            ("feature.relations.map(r, r['ta' + 'gs'][feature.tags.key])", "*"),
            ("feature.relations.exists(r, r == feature.relations[0])", "*"),
            ("feature.relations.map(r, feature.tags.map(k, r))", "*"),
            ("feature.relations.filter(r, true).map(s, s)", "*"),
            ("feature.relations.sortBy(r, r)", "*"),
            ("feature.relations.sortBy(r, r.tags.name)", "*"),
            ("feature.relations.sort().map(r, r.tags.a)", "*"),
            ("feature.relations.distinct().map(r, r.tags.a)", "*"),
            ("feature.relations.first()", "*"),
            ("coalesce(feature.relations.last(), {}).tags.a", "*"),
            ("feature.relations.reverse()", "*"),
            ("feature.relations.slice(0, 1).map(r, r)", "*"),
        ] {
            assert_script_keeps(script, &Root::empty().feature_post_match_description(), needed_keys);
        }
    }

    #[test]
    fn test_relation_script() {
        let environment = Root::empty().description().for_input(ContextKind::ProcessRelation);
        for (script, needed_keys) in [
            ("relation.tags.a == 'x' && relation.id > 2 && relation.role == 'stop'", "a"),
            ("has(relation.tags.name) || relation.tags['ref'] == '1'", "name ref"),
            ("relation.tags.size() > 1", "*"),
            ("relation.tags[relation.role] == '1'", "*"),
            ("relation.tags.has('a')", "*"),
            ("relation.tags.exists(k, k == 'a')", "*"),
        ] {
            assert_script_keeps(script, &environment, needed_keys);
        }
    }

    #[test]
    fn test_ignores_scripts_without_relations() {
        // with feature.relations undeclared, a script can't read relation tags, even when it looks like it does
        let environment = Root::empty().feature_post_match_description().without_relations();
        assert_script_keeps("x.tags[feature.tags.key]", &environment, "");
    }

    #[test]
    fn test_filters() {
        let mut usage = RelationTagUsage::default();
        usage.add_filter(&InRelation::of(and([
            match_any("a", ["1"]),
            not(match_field("b")),
            match_any("role", ["stop"]),
        ])));
        assert_keeps(&usage, "a b", "filters");
    }

    #[test]
    fn test_combines_filters_and_scripts() {
        let mut usage = RelationTagUsage::default();
        let environment = Root::empty().feature_post_match_description();
        usage.add_filter(&InRelation::of(match_any("a", ["1"])));
        usage.add_script("feature.relations.map(r, r.tags.name)", &environment);
        assert_keeps(&usage, "a name", "combined");

        usage.add_script("feature.relations.map(r, r.tags)", &environment);
        assert_keeps(&usage, "*", "combined");
    }

    #[test]
    fn test_keeps_nothing_when_nothing_is_read() {
        assert!(RelationTagUsage::default().keep_used(&all_tags()).is_empty());
    }
}
