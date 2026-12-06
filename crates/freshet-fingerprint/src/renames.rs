//! A renamed model, and the models that follow it to its new name.
//!
//! A fingerprint covers a model's own definition, not its name, so a model renamed and
//! otherwise untouched has the fingerprint the state recorded under its old name. The
//! models that read it are another matter: their SQL names it anew, which their own
//! fingerprints see as an edit, and so, through the column proof, would everything they
//! feed. [`follow_renames`] pairs each new model with the removed one it is, and finds
//! each reader whose definition, read with the renamed models under their old names, is
//! the one the state recorded: unchanged, re-keyed by the next commit, not rebuilt.
//!
//! The renamed model itself still rebuilds, since its relation is new to the warehouse,
//! but it holds what the old one held, so it reaches no column of what reads it.
//!
//! ## Why reading a name back is sound
//!
//! [`AstFingerprinter::fingerprint_renamed`] rewrites a reader's tree, every new name
//! back to the old one, and compares the result with the stored fingerprint. A match
//! says the reader as it is now is the stored one with each old name replaced by its
//! new one — a renaming, provided it is one-to-one and touches only relations:
//!
//! - the reader must not already use an old name anywhere in its tree, or two names
//!   would read back as one;
//! - after the rewrite no new name may be left anywhere in it, so every use was a
//!   relation's name or a qualifier (`stg.amount`, `stg.*`), never a column, an alias, a
//!   CTE or a function named the same. A qualifier is read back only as a relation: a
//!   bare one (`stg.amount`) or the end of a name the query reads (`analytics.stg.amount`
//!   reading `analytics.stg`), at the part just before the column, so a schema or a
//!   struct field named the same (`payload.stg.amount`) is left, and counts as an edit;
//! - a pair is a rename only when exactly one new model has a removed model's
//!   fingerprint and exactly one removed model has it.
//!
//! A model that is a view rebuilds all the same: the warehouse keeps a view's SQL, and
//! one left as it was would go on reading the old relation.

use std::collections::{BTreeMap, BTreeSet};

use freshet_core::{Materialization, Project};
use freshet_state::{Fingerprint, StateSnapshot};

use crate::AstFingerprinter;

/// Models renamed since a state was written, and the models that read them under their
/// new names and are otherwise as the state recorded them: see [`follow_renames`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Renames {
    /// Each renamed model's name now, and the name the state recorded it under. Still
    /// rebuilt, under its new name, but with no column changed.
    pub renamed: BTreeMap<String, String>,
    /// Models that differ from their stored fingerprint only by reading a renamed model
    /// under its new name. Unchanged: re-keyed by the next commit, not rebuilt.
    pub followed: BTreeSet<String>,
}

impl Renames {
    pub fn is_empty(&self) -> bool {
        self.renamed.is_empty()
    }
}

/// Find the models renamed since `prior` and the models that follow them, and take the
/// followers out of `changed`, the models a plan would seed.
///
/// `current` is every model's fingerprint under `fp`, and `changed` the models whose
/// fingerprint differs from `prior`'s or that `prior` does not have. A renamed model is a
/// new one whose fingerprint is a removed model's, the only one either side with it; a
/// model that reads a renamed one is compared under the old name too, so a chain of
/// renames (`stg` and the `mart` that reads it, both renamed) is found link by link. A
/// renamed model stays in `changed`: it is built under its new name.
///
/// Costs nothing when no model is new or none was removed, which is every plan that
/// renames nothing.
pub fn follow_renames(
    prior: &StateSnapshot,
    project: &Project,
    current: &BTreeMap<String, Fingerprint>,
    changed: &mut BTreeSet<String>,
    fp: &AstFingerprinter,
) -> Renames {
    let added: Vec<&String> = changed.iter().filter(|name| !prior.fingerprints.contains_key(*name)).collect();
    if added.is_empty() {
        return Renames::default();
    }
    let removed: Vec<(&String, Fingerprint)> =
        prior.fingerprints.iter().filter(|(name, _)| !current.contains_key(*name)).map(|(n, f)| (n, *f)).collect();
    if removed.is_empty() {
        return Renames::default();
    }

    let mut renamed: BTreeMap<String, String> = BTreeMap::new();
    loop {
        // Each unpaired new model's fingerprint, the models already found renamed read
        // under their old names.
        let mut now: BTreeMap<Fingerprint, Vec<&String>> = BTreeMap::new();
        for &name in &added {
            let Some(model) = project.get(name).filter(|_| !renamed.contains_key(name)) else { continue };
            let fingerprint = if model.depends_on.iter().any(|d| renamed.contains_key(d)) {
                fp.fingerprint_renamed(model, &renamed, &renamed)
            } else {
                current.get(name).copied()
            };
            if let Some(f) = fingerprint {
                now.entry(f).or_default().push(name);
            }
        }
        let paired: BTreeSet<&String> = renamed.values().collect();
        let mut then: BTreeMap<Fingerprint, Vec<&String>> = BTreeMap::new();
        for (name, f) in &removed {
            if !paired.contains(name) {
                then.entry(*f).or_default().push(name);
            }
        }
        let found: Vec<(String, String)> = now
            .iter()
            .filter_map(|(f, news)| match (news.as_slice(), then.get(f).map(Vec::as_slice)) {
                ([new], Some([old])) => Some(((*new).clone(), (*old).clone())),
                _ => None,
            })
            .collect();
        if found.is_empty() {
            break;
        }
        renamed.extend(found);
    }
    if renamed.is_empty() {
        return Renames::default();
    }

    let followed: BTreeSet<String> = changed
        .iter()
        .filter(|name| {
            let (Some(stored), Some(model)) = (prior.fingerprints.get(*name), project.get(name)) else {
                return false;
            };
            model.materialization != Materialization::View
                && fp.fingerprint_renamed(model, &renamed, &renamed) == Some(*stored)
        })
        .cloned()
        .collect();
    changed.retain(|name| !followed.contains(name));
    Renames { renamed, followed }
}

#[cfg(feature = "ast")]
mod rewrite {
    use std::collections::BTreeMap;
    use std::ops::ControlFlow;

    use freshet_core::Model;
    use freshet_state::Fingerprint;
    use std::collections::BTreeSet;

    use sqlparser::ast::{
        Expr, Ident, ObjectName, Query, SelectItem, SetExpr, Statement, Visit, VisitMut, Visitor, VisitorMut,
    };

    use crate::{finish_with, hash_tree, structural_tree, AstFingerprinter, FingerprintScheme};

    impl AstFingerprinter {
        /// The fingerprint `model` had before the renames: its tree with each relation
        /// `relations` maps (a name now to the name it had) read under its old name,
        /// and each dependency `models` maps named so. Equal to the stored fingerprint
        /// exactly when the model is its stored self, its renamed upstreams aside.
        ///
        /// `None` when it cannot say: the model reads no renamed model, its SQL does not
        /// parse as one query, this is not [`FingerprintScheme::AstV2`], or a name does
        /// not read back as a renaming (see the [module docs](crate::renames)).
        ///
        /// The two maps differ only where the SQL spells a relation other than by its
        /// model's name, as the dbt reading does with each node's `unique_id`.
        pub fn fingerprint_renamed(
            &self,
            model: &Model,
            relations: &BTreeMap<String, String>,
            models: &BTreeMap<String, String>,
        ) -> Option<Fingerprint> {
            if self.scheme != FingerprintScheme::AstV2 || !model.depends_on.iter().any(|d| models.contains_key(d)) {
                return None;
            }
            let mut tree = structural_tree(&model.sql)?;
            let Statement::Query(query) = &mut tree else { return None };
            self.folding.fold(query);

            // Each name as written, and as the warehouse reads it unquoted.
            let mut spellings: Vec<(String, String)> = Vec::new();
            for (now, then) in relations {
                spellings.push((now.clone(), then.clone()));
                let folded = (self.folding.column(now), self.folding.column(then));
                if folded.0 != *now {
                    spellings.push(folded);
                }
            }
            let uses = |tree: &str, name: &str| tree.contains(&format!("value: {name:?}"));
            let written = format!("{tree:?}");
            if spellings.iter().any(|(_, then)| uses(&written, then)) {
                return None;
            }
            let mut read = Read::default();
            let _ = Visit::visit(&tree, &mut read);
            let _ = VisitMut::visit(&mut tree, &mut Rename { spellings: &spellings, bound: read.0 });
            let rewritten = format!("{tree:?}");
            if spellings.iter().any(|(now, _)| uses(&rewritten, now)) {
                return None;
            }

            let mut h = std::collections::hash_map::DefaultHasher::new();
            hash_tree(&tree, &mut h);
            let deps = model.depends_on.iter().map(|d| models.get(d).unwrap_or(d).as_str());
            Some(finish_with(h, model, deps))
        }
    }

    /// Every ending of every relation name the query reads (`analytics.stg` gives
    /// `analytics.stg` and `stg`): what a qualifier may name it by.
    #[derive(Default)]
    struct Read(BTreeSet<Vec<String>>);

    impl Visitor for Read {
        type Break = ();

        fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
            let parts: Vec<String> = relation.0.iter().map(|i| i.value.clone()).collect();
            for start in 0..parts.len() {
                self.0.insert(parts[start..].to_vec());
            }
            ControlFlow::Continue(())
        }
    }

    /// Reads each relation named `now` under `then`: a table's name (its last part, as
    /// a reference resolves), a column's qualifier, and a `rel.*`.
    struct Rename<'a> {
        spellings: &'a [(String, String)],
        /// [`Read`]'s endings, as written before the rewrite.
        bound: BTreeSet<Vec<String>>,
    }

    impl Rename<'_> {
        fn ident(&self, ident: &mut Ident) {
            if let Some((_, then)) = self.spellings.iter().find(|(now, _)| *now == ident.value) {
                ident.value = then.clone();
            }
        }

        /// A qualifier names a relation by its last part, when it is that part alone or
        /// the end of a name the query reads. Anything else (a schema, a struct field)
        /// is left as written.
        fn qualifier(&self, parts: &mut [Ident]) {
            let bound =
                parts.len() == 1 || self.bound.contains(&parts.iter().map(|i| i.value.clone()).collect::<Vec<_>>());
            if let (true, Some(last)) = (bound, parts.last_mut()) {
                self.ident(last);
            }
        }

        fn qualifiers(&self, name: &mut ObjectName) {
            self.qualifier(&mut name.0);
        }

        fn selects(&self, body: &mut SetExpr) {
            match body {
                SetExpr::Select(select) => {
                    for item in &mut select.projection {
                        if let SelectItem::QualifiedWildcard(name, _) = item {
                            self.qualifiers(name);
                        }
                    }
                }
                SetExpr::SetOperation { left, right, .. } => {
                    self.selects(left);
                    self.selects(right);
                }
                _ => {}
            }
        }
    }

    impl VisitorMut for Rename<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
            self.selects(&mut query.body);
            ControlFlow::Continue(())
        }

        fn pre_visit_relation(&mut self, relation: &mut ObjectName) -> ControlFlow<()> {
            if let Some(last) = relation.0.last_mut() {
                self.ident(last);
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            match expr {
                Expr::CompoundIdentifier(parts) => {
                    let column = parts.len().saturating_sub(1);
                    self.qualifier(&mut parts[..column]);
                }
                Expr::QualifiedWildcard(name) => self.qualifiers(name),
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
}

#[cfg(not(feature = "ast"))]
impl AstFingerprinter {
    /// Without the `ast` feature there is no tree to read a name back in: never a match.
    pub fn fingerprint_renamed(
        &self,
        _model: &freshet_core::Model,
        _relations: &BTreeMap<String, String>,
        _models: &BTreeMap<String, String>,
    ) -> Option<Fingerprint> {
        None
    }
}

#[cfg(all(test, feature = "ast"))]
mod tests {
    use super::*;
    use freshet_core::{Column, Model};

    /// A model reading `deps`, with output columns `cols`.
    fn model(name: &str, sql: &str, cols: &[&str], deps: &[&str]) -> Model {
        Model {
            name: name.into(),
            sql: sql.into(),
            materialization: Materialization::Table,
            columns: cols.iter().map(|c| Column::new(*c, Vec::new())).collect(),
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
        }
    }

    const STG: &str = "select id, amount from raw";

    /// `stg` and what reads it, before the rename.
    fn before(readers: &[(&str, &str)]) -> Project {
        let mut models = vec![model("stg", STG, &["id", "amount"], &["raw"])];
        models.extend(readers.iter().map(|(name, sql)| model(name, sql, &["x"], &["stg"])));
        Project::from_models(models)
    }

    /// The same project, `stg` renamed `stg_lines` and each reader rewritten as given.
    fn after(readers: &[(&str, &str)]) -> Project {
        let mut models = vec![model("stg_lines", STG, &["id", "amount"], &["raw"])];
        models.extend(readers.iter().map(|(name, sql)| model(name, sql, &["x"], &["stg_lines"])));
        Project::from_models(models)
    }

    /// Commit `then`, and follow the renames into `now`: the renames, and what is left to seed.
    fn follow(then: &Project, now: &Project, fp: AstFingerprinter) -> (Renames, BTreeSet<String>) {
        let prior = StateSnapshot { fingerprints: fp.fingerprint_project(then), ..Default::default() };
        let current = fp.fingerprint_project(now);
        let mut changed: BTreeSet<String> = current
            .iter()
            .filter(|(name, f)| prior.fingerprints.get(*name) != Some(f))
            .map(|(name, _)| name.clone())
            .collect();
        let renames = follow_renames(&prior, now, &current, &mut changed, &fp);
        (renames, changed)
    }

    fn names(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_renamed_model_is_built_and_its_readers_follow_it() {
        let then = before(&[
            ("mart", "select amount as x from stg"),
            ("qualified", "select stg.amount as x from stg"),
            ("star", "select stg.* from stg where stg.id > 0"),
            ("quoted", r#"select amount as x from "stg""#),
            ("schema", "select amount as x from analytics.stg"),
            ("schema_qualified", "select analytics.stg.amount as x from analytics.stg"),
        ]);
        let now = after(&[
            ("mart", "select amount as x from stg_lines"),
            ("qualified", "select stg_lines.amount as x from stg_lines"),
            ("star", "select stg_lines.* from stg_lines where stg_lines.id > 0"),
            ("quoted", r#"select amount as x from "stg_lines""#),
            ("schema", "select amount as x from analytics.stg_lines"),
            ("schema_qualified", "select analytics.stg_lines.amount as x from analytics.stg_lines"),
        ]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames.renamed, BTreeMap::from([("stg_lines".to_string(), "stg".to_string())]));
        assert_eq!(renames.followed, names(&["mart", "qualified", "star", "quoted", "schema", "schema_qualified"]));
        assert_eq!(changed, names(&["stg_lines"]), "only the renamed model is built");
    }

    #[test]
    fn a_reader_edited_besides_the_rename_is_changed() {
        let then = before(&[("mart", "select amount as x from stg")]);
        let now = after(&[("mart", "select amount * 2 as x from stg_lines")]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames.renamed.len(), 1);
        assert!(renames.followed.is_empty());
        assert_eq!(changed, names(&["stg_lines", "mart"]));
    }

    /// The warehouse keeps a view's SQL: one left as it was reads the old relation.
    #[test]
    fn a_view_that_reads_a_renamed_model_is_made_again() {
        let then = before(&[("v", "select amount as x from stg")]);
        let mut now = after(&[("v", "select amount as x from stg_lines")]);
        let mut v = now.get("v").unwrap().clone();
        v.materialization = Materialization::View;
        now = Project::from_models([now.get("stg_lines").unwrap().clone(), v]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert!(renames.followed.is_empty());
        assert_eq!(changed, names(&["stg_lines", "v"]));
    }

    /// Each condition the module docs give for reading a name back.
    #[test]
    fn a_name_that_does_not_read_back_as_a_renaming_is_an_edit() {
        let cases = [
            // The old name is in use already: an alias would read back as the relation.
            ("select s.amount as stg from stg s", "select s.amount as stg from stg_lines s"),
            // The new name as a column, not a relation: left behind by the rewrite.
            ("select stg.stg as x from stg", "select stg_lines.stg_lines as x from stg_lines"),
            // A whole row, read by the relation's bare name.
            ("select stg as x from stg", "select stg_lines as x from stg_lines"),
            // A struct field named like the model: not a relation the query reads.
            ("select payload.stg.amount as x from stg", "select payload.stg_lines.amount as x from stg_lines"),
            // A schema named like the model.
            ("select amount as x from stg.stg", "select amount as x from stg_lines.stg_lines"),
            // A CTE named like the new model.
            (
                "with stg as (select * from stg) select amount as x from stg",
                "with stg_lines as (select * from stg_lines) select amount as x from stg_lines",
            ),
        ];
        for (was, is) in cases {
            let (renames, changed) = follow(&before(&[("r", was)]), &after(&[("r", is)]), AstFingerprinter::new());
            assert_eq!(renames.renamed.len(), 1, "{is}");
            assert!(renames.followed.is_empty(), "{is}");
            assert_eq!(changed, names(&["stg_lines", "r"]), "{is}");
        }
    }

    #[test]
    fn a_model_copied_under_two_names_is_no_rename() {
        let then = before(&[("mart", "select amount as x from stg")]);
        let now = Project::from_models([
            model("stg_a", STG, &["id", "amount"], &["raw"]),
            model("stg_b", STG, &["id", "amount"], &["raw"]),
            model("mart", "select amount as x from stg_a", &["x"], &["stg_a"]),
        ]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames, Renames::default());
        assert_eq!(changed, names(&["stg_a", "stg_b", "mart"]));
    }

    #[test]
    fn a_chain_of_renames_is_found_link_by_link() {
        let then = Project::from_models([
            model("stg", STG, &["id", "amount"], &["raw"]),
            model("mart", "select amount from stg", &["amount"], &["stg"]),
            model("report", "select amount as x from mart", &["x"], &["mart"]),
        ]);
        let now = Project::from_models([
            model("stg_lines", STG, &["id", "amount"], &["raw"]),
            model("mart_lines", "select amount from stg_lines", &["amount"], &["stg_lines"]),
            model("report", "select amount as x from mart_lines", &["x"], &["mart_lines"]),
        ]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(
            renames.renamed,
            BTreeMap::from([
                ("mart_lines".to_string(), "mart".to_string()),
                ("stg_lines".to_string(), "stg".to_string()),
            ])
        );
        assert_eq!(renames.followed, names(&["report"]));
        assert_eq!(changed, names(&["stg_lines", "mart_lines"]));
    }

    /// Under PostgreSQL's folding a reference in another case names the same model.
    #[test]
    fn a_reader_follows_in_whatever_case_the_warehouse_reads_alike() {
        let then = before(&[("mart", "select amount as x from stg")]);
        let now = after(&[("mart", "SELECT AMOUNT AS X FROM STG_LINES")]);
        let postgres = AstFingerprinter::new().folding(freshet_sql::Folding::Lower);
        let (renames, changed) = follow(&then, &now, postgres);
        assert_eq!(renames.followed, names(&["mart"]));
        assert_eq!(changed, names(&["stg_lines"]));
        // Compared as written, `STG_LINES` is not how `stg` was spelled.
        let (renames, _) = follow(&then, &now, AstFingerprinter::new());
        assert!(renames.followed.is_empty());
    }

    #[test]
    fn a_plan_that_renames_nothing_is_untouched() {
        let then = before(&[("mart", "select amount as x from stg")]);
        let now = before(&[("mart", "select amount + 1 as x from stg"), ("new", "select id as x from stg")]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames, Renames::default());
        assert_eq!(changed, names(&["mart", "new"]));
    }

    /// The dbt reading spells a relation by its node's `unique_id`, not its model's name.
    #[test]
    fn relations_and_dependencies_can_be_renamed_apart() {
        let was = model("mart", r#"select amount as x from "model.p.stg""#, &["x"], &["stg"]);
        let is = model("mart", r#"select amount as x from "model.p.stg_lines""#, &["x"], &["stg_lines"]);
        let fp = AstFingerprinter::new();
        let relations = BTreeMap::from([("model.p.stg_lines".to_string(), "model.p.stg".to_string())]);
        let models = BTreeMap::from([("stg_lines".to_string(), "stg".to_string())]);
        let stored = Some(fp.fingerprint_model(&was).fingerprint);
        assert_eq!(fp.fingerprint_renamed(&is, &relations, &models), stored);
        assert_ne!(fp.fingerprint_renamed(&is, &models, &models), stored, "the SQL names no relation `stg_lines`");
    }
}
