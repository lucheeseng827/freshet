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
//!
//! ## A model renamed and edited at once
//!
//! A model renamed and edited has a fingerprint no removed model has, but what reads it
//! can still say which model it was: a model the state recorded whose tree, with the new
//! model read under the removed one's name, fingerprints as recorded read the removed
//! model where it now reads the new one. When such readers show exactly one removed
//! model for a new one, and the new one is the only model shown for it, the new model
//! *replaced* it ([`Renames::replaced`]). It is built, and the columns it reaches are
//! proven against the shape the removed model was last built with
//! ([`crate::columns::reach`]): whatever reads the new model, under the same rule as a
//! renamed one's readers, reads what the removed model held wherever the edit does not
//! reach. Nothing here depends on calling the pair a rename: the proof compares the new
//! model's query with the one the removed model was built from. So a pair whose new
//! model fingerprints as the removed one after all, read under the old names, is
//! renamed and not edited: a copy of a model read where the original was (which its
//! fingerprint alone could not tell from the other copy), or a link of a chain found
//! before the link it reads. A reader paired already shows what it reads under its own
//! old name. A pair read off two readers that disagree, or a removed model shown for two
//! new ones, is not taken, and each new model counts every column, as any new model does.
//!
//! ## A renamed column
//!
//! A column renamed and otherwise as it was ([`crate::columns::reach`]) is followed the
//! same way, when every model that reads its model can follow it. One that names
//! neither name reads what it read. One that names the new name, and is otherwise as
//! recorded with each renamed column read under its old name, follows it: re-keyed, not
//! rebuilt. The rewrite reads back a column reference only (`amount`, `o.amount`, with
//! `o` a relation, an alias or a CTE in the FROM of the query the reference sits in or
//! of one around it, as SQL scopes names), and the same conditions hold: no old name
//! already in the tree, no new one left after. Every other relation the reader reads (a
//! name no CTE in scope where it is read has) must be a model whose columns are known and
//! include neither name, so that the reference meant the renamed column before and means
//! it now. Any model that reads the renamed one otherwise (it names an old name; it names
//! a new one and is not edited; it reads a whole row or a `*`; it joins NATURALly, on
//! whatever columns its sides share, the renamed one by its old name among them; its
//! query is a set operation; it does not parse) means the rename is not followed, and the
//! model counts every column.

use std::collections::{BTreeMap, BTreeSet};

use freshet_core::{Materialization, Project};
use freshet_state::{Fingerprint, StateSnapshot};

use crate::AstFingerprinter;

/// Models and columns renamed since a state was written, and the models that read them
/// under their new names and are otherwise as the state recorded them: see
/// [`follow_renames`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Renames {
    /// Each renamed model's name now, and the name the state recorded it under. Still
    /// rebuilt, under its new name, but with no column changed.
    pub renamed: BTreeMap<String, String>,
    /// Models that differ from their stored fingerprint only by reading a renamed model
    /// or column under its new name. Unchanged: re-keyed by the next commit, not rebuilt.
    pub followed: BTreeSet<String>,
    /// Each model with a column renamed, and each such column's name now and the name it
    /// had. Still rebuilt, but those columns reach nothing.
    pub columns: BTreeMap<String, BTreeMap<String, String>>,
    /// Each model renamed and edited at once, its name now and the name the state
    /// recorded it under: a new model that took a removed one's place, shown by a model
    /// that reads it, since its own fingerprint is not the removed one's. Rebuilt under
    /// its new name, its edit read against the removed model's shape.
    pub replaced: BTreeMap<String, String>,
}

impl Renames {
    pub fn is_empty(&self) -> bool {
        self.renamed.is_empty() && self.columns.is_empty() && self.replaced.is_empty()
    }

    /// The name the state recorded `model` under, when it was renamed or replaced one.
    pub fn was(&self, model: &str) -> Option<&str> {
        self.renamed.get(model).or_else(|| self.replaced.get(model)).map(String::as_str)
    }
}

/// Find the models and columns renamed since `prior` and the models that follow them,
/// and take the followers out of `changed`, the models a plan would seed.
///
/// `current` is every model's fingerprint under `fp`, and `changed` the models whose
/// fingerprint differs from `prior`'s or that `prior` does not have. A renamed model is a
/// new one whose fingerprint is a removed model's, the only one either side with it; a
/// model that reads a renamed one is compared under the old name too, so a chain of
/// renames (`stg` and the `mart` that reads it, both renamed) is found link by link. A
/// renamed model stays in `changed`: it is built under its new name. So does a model that
/// replaced a removed one, renamed and edited at once, and a model with a renamed column;
/// see the [module docs](crate::renames) for how each is found and when readers follow.
///
/// Finding renamed models costs nothing when no model is new or none was removed. Finding
/// a replaced one costs a fingerprint of each changed model that reads a new one, for each
/// removed model not paired.
/// Finding renamed columns parses each model of `changed` that `prior` has a shape of,
/// and, for one with a column renamed, each model that reads it.
pub fn follow_renames(
    prior: &StateSnapshot,
    project: &Project,
    current: &BTreeMap<String, Fingerprint>,
    changed: &mut BTreeSet<String>,
    fp: &AstFingerprinter,
) -> Renames {
    let mut renames = follow_models(prior, project, current, changed, fp);
    follow_columns(prior, project, changed, fp, &mut renames);
    renames
}

/// The model half of [`follow_renames`].
fn follow_models(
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
    let mut replaced: BTreeMap<String, String> = BTreeMap::new();
    // Both, each new name to the old one: what a model reading them is read back under.
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    loop {
        // Each unpaired new model's fingerprint, the models already paired read under
        // their old names.
        let mut now: BTreeMap<Fingerprint, Vec<&String>> = BTreeMap::new();
        for &name in &added {
            let Some(model) = project.get(name).filter(|_| !names.contains_key(name)) else { continue };
            let fingerprint = if model.depends_on.iter().any(|d| names.contains_key(d)) {
                fp.fingerprint_renamed(model, &names, &names)
            } else {
                current.get(name).copied()
            };
            if let Some(f) = fingerprint {
                now.entry(f).or_default().push(name);
            }
        }
        let paired: BTreeSet<&String> = names.values().collect();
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
        if !found.is_empty() {
            names.extend(found.iter().cloned());
            renamed.extend(found);
            continue;
        }
        // No more renamed as they were: a renamed model edited too is read off the
        // models that read it, and may let more of either be found.
        let found = replacements(prior, project, changed, fp, &added, &removed, &names);
        if found.is_empty() {
            break;
        }
        names.extend(found.iter().map(|(new, old)| (new.clone(), old.clone())));
        replaced.extend(found);
    }
    if names.is_empty() {
        return Renames::default();
    }
    // A model shown by its readers whose own fingerprint, read under the old names, is
    // the removed one's after all was renamed and not edited: a copy of it read where it
    // was, or a link of a chain found before the link it reads.
    let unedited: Vec<String> = replaced
        .iter()
        .filter(|(new, old)| {
            let Some(model) = project.get(new) else { return false };
            let fingerprint = if model.depends_on.iter().any(|d| names.contains_key(d)) {
                fp.fingerprint_renamed(model, &names, &names)
            } else {
                current.get(*new).copied()
            };
            fingerprint.is_some() && fingerprint == prior.fingerprints.get(*old).copied()
        })
        .map(|(new, _)| new.clone())
        .collect();
    for new in unedited {
        let old = replaced.remove(&new).expect("listed from it");
        renamed.insert(new, old);
    }

    let followed: BTreeSet<String> = changed
        .iter()
        .filter(|name| {
            let (Some(stored), Some(model)) = (prior.fingerprints.get(*name), project.get(name)) else {
                return false;
            };
            model.materialization != Materialization::View
                && fp.fingerprint_renamed(model, &names, &names) == Some(*stored)
        })
        .cloned()
        .collect();
    changed.retain(|name| !followed.contains(name));
    Renames { renamed, followed, columns: BTreeMap::new(), replaced }
}

/// Each new model, not yet paired, that took the place of a removed one, also unpaired,
/// in what reads it: a model the state recorded (under its old name, if `names`, the
/// pairs found so far, holds it), its tree with the new model read under the old one's
/// name (and each of `names` under its own), fingerprints as recorded, so it read the
/// old model where it reads the new one. A pair needs one removed model shown for the
/// new one, and the new one the only model shown for it.
///
/// Costs a fingerprint of each model of `changed` that reads an unpaired new one, for
/// each unpaired removed model.
fn replacements(
    prior: &StateSnapshot,
    project: &Project,
    changed: &BTreeSet<String>,
    fp: &AstFingerprinter,
    added: &[&String],
    removed: &[(&String, Fingerprint)],
    names: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let new: BTreeSet<&String> = added.iter().copied().filter(|name| !names.contains_key(*name)).collect();
    let paired: BTreeSet<&String> = names.values().collect();
    let old: Vec<&String> = removed.iter().map(|(name, _)| *name).filter(|name| !paired.contains(name)).collect();
    if new.is_empty() || old.is_empty() {
        return BTreeMap::new();
    }
    // Each new model, and the removed ones a model reading it shows it took the place of.
    // A reader paired already shows it under the name it had.
    let mut shown: BTreeMap<&String, BTreeSet<&String>> = BTreeMap::new();
    for name in changed {
        let stored = prior.fingerprints.get(names.get(name).unwrap_or(name));
        let (Some(stored), Some(reader)) = (stored, project.get(name)) else { continue };
        for dep in reader.depends_on.iter().filter(|d| new.contains(d)) {
            for &then in &old {
                let mut names = names.clone();
                names.insert(dep.clone(), then.clone());
                if fp.fingerprint_renamed(reader, &names, &names) == Some(*stored) {
                    shown.entry(dep).or_default().insert(then);
                }
            }
        }
    }
    let mut claims: BTreeMap<&String, usize> = BTreeMap::new();
    for then in shown.values().flatten() {
        *claims.entry(then).or_default() += 1;
    }
    shown
        .into_iter()
        .filter_map(|(now, then)| match then.into_iter().collect::<Vec<_>>()[..] {
            [then] if claims[then] == 1 => Some((now.clone(), then.clone())),
            _ => None,
        })
        .collect()
}

/// The column half of [`follow_renames`]: each model of `changed` with a column renamed
/// that what reads it can follow, into `renames`, and its followers out of `changed`.
#[cfg(feature = "ast")]
fn follow_columns(
    prior: &StateSnapshot,
    project: &Project,
    changed: &mut BTreeSet<String>,
    fp: &AstFingerprinter,
    renames: &mut Renames,
) {
    let mut followed = BTreeSet::new();
    for name in changed.iter() {
        let (Some(model), Some(then)) = (project.get(name), prior.shapes.get(name)) else { continue };
        let Ok(reach) = crate::columns::reach(then, &model.sql, model, &fp.reading, &[]) else { continue };
        if reach.renamed.is_empty() {
            continue;
        }
        let none = BTreeMap::new();
        if let Some(readers) = fp.column_followers(project, &prior.fingerprints, name, &reach.renamed, changed, &none) {
            followed.extend(readers);
            renames.columns.insert(name.clone(), reach.renamed);
        }
    }
    changed.retain(|name| !followed.contains(name));
    renames.followed.extend(followed);
}

/// Without the `ast` feature there is no shape to read a renamed column in.
#[cfg(not(feature = "ast"))]
fn follow_columns(_: &StateSnapshot, _: &Project, _: &mut BTreeSet<String>, _: &AstFingerprinter, _: &mut Renames) {}

#[cfg(feature = "ast")]
mod rewrite {
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::ops::ControlFlow;

    use freshet_core::{Materialization, Model, Project};
    use freshet_state::Fingerprint;
    use sqlparser::ast::{
        Expr, Ident, Join, JoinConstraint, JoinOperator, ObjectName, Query, SelectItem, SetExpr, Statement,
        TableFactor, Visit, VisitMut, Visitor, VisitorMut,
    };

    use crate::sqlscan::{self, WHOLE_ROW};
    use crate::{finish_with, structural_tree, tree_half, AstFingerprinter, FingerprintScheme};

    /// Whether `tree`, as `{tree:?}` prints it, holds an identifier `name`.
    fn uses(tree: &str, name: &str) -> bool {
        tree.contains(&format!("value: {name:?}"))
    }

    impl AstFingerprinter {
        /// The fingerprint `model` had before the renames: its tree with each relation
        /// `relations` maps (a name now to the name it had) read under its old name,
        /// and each dependency `models` maps named so. Equal to the stored fingerprint
        /// exactly when the model is its stored self, its renamed upstreams aside.
        ///
        /// `None` when it cannot say: the model reads no renamed model, its SQL does not
        /// parse as one query, this is not a tree scheme ([`FingerprintScheme::AstV3`],
        /// [`FingerprintScheme::AstV2`]), or a name does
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
            let tree_scheme = matches!(self.scheme, FingerprintScheme::AstV2 | FingerprintScheme::AstV3);
            if !tree_scheme || !model.depends_on.iter().any(|d| models.contains_key(d)) {
                return None;
            }
            let mut tree = structural_tree(&model.sql)?;
            let Statement::Query(query) = &mut tree else { return None };
            self.reading.folding.fold(query);

            // Each name as written, and as the warehouse reads it unquoted.
            let mut spellings: Vec<(String, String)> = Vec::new();
            for (now, then) in relations {
                spellings.push((now.clone(), then.clone()));
                let folded = (self.reading.folding.column(now), self.reading.folding.column(then));
                if folded.0 != *now {
                    spellings.push(folded);
                }
            }
            let written = format!("{tree:?}");
            if spellings.iter().any(|(_, then)| uses(&written, then)) {
                return None;
            }
            let mut read = Read::default();
            let _ = Visit::visit(&tree, &mut read);
            let _ = VisitMut::visit(&mut tree, &mut Rename { spellings: &spellings, bound: read.endings });
            let rewritten = format!("{tree:?}");
            if spellings.iter().any(|(now, _)| uses(&rewritten, now)) {
                return None;
            }

            let h = tree_half(self.scheme, &tree)?;
            let deps = model.depends_on.iter().map(|d| models.get(d).unwrap_or(d).as_str());
            Some(finish_with(h, model, deps))
        }

        /// The models reading `model` that follow its renamed `columns` (each name now,
        /// and the name it had) to their new names, or `None` when one cannot: see the
        /// [module docs](crate::renames). `stored` is each model's fingerprint as it was
        /// built, `changed` the models a plan would seed, and `relations` names the model
        /// a relation is spelled for, where the SQL spells it otherwise than by name (the
        /// dbt reading spells each by its node's `unique_id`).
        pub fn column_followers(
            &self,
            project: &Project,
            stored: &BTreeMap<String, Fingerprint>,
            model: &str,
            columns: &BTreeMap<String, String>,
            changed: &BTreeSet<String>,
            relations: &BTreeMap<String, String>,
        ) -> Option<BTreeSet<String>> {
            let lower = |name: &String| name.to_ascii_lowercase();
            let mut followers = BTreeSet::new();
            let rows = freshet_sql::SetReturning::of(&self.reading);
            for name in project.downstream_of(model) {
                let reader = project.get(name)?;
                let query = sqlscan::parse_folded(&reader.sql, self.reading.folding)?;
                let shape = sqlscan::shape(&query, &rows)?;
                let whole = shape.flows.iter().any(|(_, names)| names.contains(WHOLE_ROW));
                if shape.star || whole || shape.whole_rows_elsewhere || joins_naturally(&query) {
                    return None;
                }
                if columns.values().any(|then| shape.mentions.contains_key(&lower(then))) {
                    return None;
                }
                if !columns.keys().any(|now| shape.mentions.contains_key(&lower(now))) {
                    continue;
                }
                if !changed.contains(name) {
                    return None;
                }
                if self.follows_columns(project, stored, reader, model, columns, relations) {
                    followers.insert(name.clone());
                }
            }
            Some(followers)
        }

        /// Whether `reader`, each of `model`'s renamed `columns` read under the name it
        /// had, is as `prior` recorded it.
        fn follows_columns(
            &self,
            project: &Project,
            stored: &BTreeMap<String, Fingerprint>,
            reader: &Model,
            model: &str,
            columns: &BTreeMap<String, String>,
            relations: &BTreeMap<String, String>,
        ) -> bool {
            let Some(stored) = stored.get(&reader.name) else { return false };
            let tree_scheme = matches!(self.scheme, FingerprintScheme::AstV2 | FingerprintScheme::AstV3);
            if !tree_scheme || reader.materialization == Materialization::View {
                return false;
            }
            let Some(mut tree) = structural_tree(&reader.sql) else { return false };
            let Statement::Query(query) = &mut tree else { return false };
            self.reading.folding.fold(query);
            let mut scopes = Scopes::default();
            let _ = Visit::visit(&tree, &mut scopes);
            let named = |name: &str| columns.iter().any(|(now, then)| name == now || name == then);
            let of = |table: &str| relations.get(table).map_or(table, String::as_str).to_string();
            for table in scopes.tables.iter().filter(|t| of(t) != model) {
                match project.get(&of(table)) {
                    Some(other) if !other.columns.is_empty() && !other.columns.iter().any(|c| named(&c.name)) => {}
                    _ => return false,
                }
            }

            let spellings: Vec<(String, String)> = columns.iter().map(|(n, o)| (n.clone(), o.clone())).collect();
            if spellings.iter().any(|(_, then)| uses(&format!("{tree:?}"), then)) {
                return false;
            }
            let mut rename = RenameColumns { spellings: &spellings, scopes: &scopes.of, stack: Vec::new() };
            let _ = VisitMut::visit(&mut tree, &mut rename);
            if spellings.iter().any(|(now, _)| uses(&format!("{tree:?}"), now)) {
                return false;
            }
            let Some(h) = tree_half(self.scheme, &tree) else { return false };
            finish_with(h, reader, reader.depends_on.iter().map(String::as_str)) == *stored
        }
    }

    /// The relations a query reads, by every name a qualifier may give them.
    #[derive(Default)]
    struct Read {
        /// Every ending of every relation name it reads (`analytics.stg` gives
        /// `analytics.stg` and `stg`).
        endings: BTreeSet<Vec<String>>,
    }

    impl Visitor for Read {
        type Break = ();

        fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
            let parts: Vec<String> = relation.0.iter().map(|i| i.value.clone()).collect();
            for start in 0..parts.len() {
                self.endings.insert(parts[start..].to_vec());
            }
            ControlFlow::Continue(())
        }
    }

    /// What a query can name where it sits: the CTEs it sees, and what a column may be
    /// qualified by (an alias, else every ending of a relation's name) in its FROM or the
    /// FROM of a query around it.
    #[derive(Clone, Debug, Default)]
    struct Scope {
        ctes: BTreeSet<String>,
        qualifiers: BTreeSet<Vec<String>>,
    }

    /// Each query's [`Scope`], as SQL scopes names, and the relations a tree reads that
    /// are not CTEs. A CTE's body and a table derived in a FROM see the CTEs before them
    /// and no FROM around them (short of LATERAL, they cannot); a set operation's
    /// branches give no qualifier. Either way a qualifier left unread keeps its column's
    /// new name, and the rewrite gives up.
    #[derive(Default)]
    struct Scopes {
        /// By each query's address: the rewrite visits the same tree, which stays put.
        of: HashMap<*const Query, Scope>,
        /// Where a query yet to be visited starts other than from the one around it.
        apart: HashMap<*const Query, Scope>,
        stack: Vec<Scope>,
        /// The last part of every relation read under a name no CTE in scope has.
        tables: BTreeSet<String>,
    }

    impl Scopes {
        /// Give `scope` what `factor` names in a FROM, and a table derived in it `apart`.
        fn bind(&mut self, factor: &TableFactor, scope: &mut Scope, apart: &Scope) {
            match factor {
                TableFactor::Derived { subquery, .. } => {
                    self.apart.insert(&**subquery as *const Query, apart.clone());
                }
                TableFactor::NestedJoin { table_with_joins, alias } => {
                    // An alias hides the names inside: bind those into a scope let go.
                    let mut inside = Scope::default();
                    let into = if alias.is_some() { &mut inside } else { &mut *scope };
                    for join in &table_with_joins.joins {
                        self.bind(&join.relation, into, apart);
                    }
                    self.bind(&table_with_joins.relation, into, apart);
                }
                TableFactor::Table { name, alias: None, .. } => {
                    let parts: Vec<String> = name.0.iter().map(|i| i.value.clone()).collect();
                    scope.qualifiers.extend((0..parts.len()).map(|start| parts[start..].to_vec()));
                }
                _ => {}
            }
            scope.qualifiers.extend(sqlscan::alias_of(factor).map(|a| vec![a.name.value.clone()]));
        }
    }

    impl Visitor for Scopes {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            let key = query as *const Query;
            let mut scope = self.apart.remove(&key).unwrap_or_else(|| self.stack.last().cloned().unwrap_or_default());
            for cte in query.with.iter().flat_map(|w| &w.cte_tables) {
                let body = Scope { ctes: scope.ctes.clone(), qualifiers: BTreeSet::new() };
                self.apart.insert(&*cte.query as *const Query, body);
                scope.ctes.insert(cte.alias.name.value.clone());
            }
            if let SetExpr::Select(select) = &*query.body {
                let apart = Scope { ctes: scope.ctes.clone(), qualifiers: BTreeSet::new() };
                for from in &select.from {
                    for factor in std::iter::once(&from.relation).chain(from.joins.iter().map(|j| &j.relation)) {
                        self.bind(factor, &mut scope, &apart);
                    }
                }
            }
            self.of.insert(key, scope.clone());
            self.stack.push(scope);
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.stack.pop();
            ControlFlow::Continue(())
        }

        fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
            let in_scope = |name: &Ident| self.stack.last().is_some_and(|s| s.ctes.contains(&name.value));
            if !matches!(relation.0.as_slice(), [one] if in_scope(one)) {
                self.tables.extend(relation.0.last().map(|i| i.value.clone()));
            }
            ControlFlow::Continue(())
        }
    }

    /// Whether `query` joins anything NATURALly: on every column its two sides name
    /// alike, which a renamed column joins or leaves though the query names neither name.
    fn joins_naturally(query: &Query) -> bool {
        fn natural(joins: &[Join]) -> bool {
            joins.iter().any(|join| match &join.join_operator {
                JoinOperator::Inner(c)
                | JoinOperator::LeftOuter(c)
                | JoinOperator::RightOuter(c)
                | JoinOperator::FullOuter(c)
                | JoinOperator::LeftSemi(c)
                | JoinOperator::RightSemi(c)
                | JoinOperator::LeftAnti(c)
                | JoinOperator::RightAnti(c)
                | JoinOperator::AsOf { constraint: c, .. } => matches!(c, JoinConstraint::Natural),
                JoinOperator::CrossJoin | JoinOperator::CrossApply | JoinOperator::OuterApply => false,
            })
        }
        fn body(set: &SetExpr) -> bool {
            match set {
                SetExpr::Select(select) => select.from.iter().any(|from| natural(&from.joins)),
                SetExpr::SetOperation { left, right, .. } => body(left) || body(right),
                _ => false,
            }
        }
        struct Natural(bool);
        impl Visitor for Natural {
            type Break = ();
            fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
                self.0 |= body(&query.body);
                ControlFlow::Continue(())
            }
            fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
                if let TableFactor::NestedJoin { table_with_joins, .. } = factor {
                    self.0 |= natural(&table_with_joins.joins);
                }
                ControlFlow::Continue(())
            }
        }
        let mut found = Natural(false);
        let _ = query.visit(&mut found);
        found.0
    }

    /// Reads each column named `now` under `then`: a bare reference, or one qualified by
    /// a name the [`Scope`] of the query it sits in binds. Anything else is left as written.
    struct RenameColumns<'a> {
        spellings: &'a [(String, String)],
        /// [`Scopes::of`], as written before the rewrite.
        scopes: &'a HashMap<*const Query, Scope>,
        /// The scopes of the queries the visit is in.
        stack: Vec<Option<&'a Scope>>,
    }

    impl RenameColumns<'_> {
        fn ident(&self, ident: &mut Ident) {
            if let Some((_, then)) = self.spellings.iter().find(|(now, _)| *now == ident.value) {
                ident.value = then.clone();
            }
        }
    }

    impl<'a> VisitorMut for RenameColumns<'a> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
            self.stack.push(self.scopes.get(&(&*query as *const Query)));
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<()> {
            self.stack.pop();
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            match expr {
                Expr::Identifier(ident) => self.ident(ident),
                Expr::CompoundIdentifier(parts) => {
                    if let Some((column, qualifier)) = parts.split_last_mut() {
                        let qualifier: Vec<String> = qualifier.iter().map(|i| i.value.clone()).collect();
                        if self.stack.last().copied().flatten().is_some_and(|s| s.qualifiers.contains(&qualifier)) {
                            self.ident(column);
                        }
                    }
                }
                _ => {}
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

    /// Two copies share the old model's fingerprint, so it alone cannot pair either; the
    /// model reading one of them shows which, and that copy is the old model renamed.
    #[test]
    fn a_model_copied_under_two_names_is_the_copy_its_readers_read() {
        let then = before(&[("mart", "select amount as x from stg")]);
        let now = Project::from_models([
            model("stg_a", STG, &["id", "amount"], &["raw"]),
            model("stg_b", STG, &["id", "amount"], &["raw"]),
            model("mart", "select amount as x from stg_a", &["x"], &["stg_a"]),
        ]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames.renamed, BTreeMap::from([("stg_a".to_string(), "stg".to_string())]));
        assert!(renames.replaced.is_empty());
        assert_eq!(renames.followed, names(&["mart"]));
        assert_eq!(changed, names(&["stg_a", "stg_b"]));

        // Read where it was by one model and its copy by another: no telling which it is.
        let then = before(&[("mart", "select amount as x from stg"), ("ids", "select id as x from stg")]);
        let now = Project::from_models([
            model("stg_a", STG, &["id", "amount"], &["raw"]),
            model("stg_b", STG, &["id", "amount"], &["raw"]),
            model("mart", "select amount as x from stg_a", &["x"], &["stg_a"]),
            model("ids", "select id as x from stg_b", &["x"], &["stg_b"]),
        ]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames, Renames::default());
        assert_eq!(changed, names(&["stg_a", "stg_b", "mart", "ids"]));
    }

    const EDITED: &str = "select id, amount * 2 as amount from raw";

    /// Renamed and edited, a model's own fingerprint matches no removed one; what reads
    /// it shows which one it replaced, and follows it unless it is a view.
    #[test]
    fn a_model_renamed_and_edited_is_shown_by_what_reads_it() {
        let then = before(&[("mart", "select amount as x from stg"), ("ids", "select id as x from stg")]);
        let mut now = after(&[("mart", "select amount as x from stg_lines"), ("ids", "select id as x from stg_lines")]);
        let mut stg = now.get("stg_lines").unwrap().clone();
        stg.sql = EDITED.into();
        now = Project::from_models([stg.clone(), now.get("mart").unwrap().clone(), now.get("ids").unwrap().clone()]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert!(renames.renamed.is_empty());
        assert_eq!(renames.replaced, BTreeMap::from([("stg_lines".to_string(), "stg".to_string())]));
        assert_eq!(renames.was("stg_lines"), Some("stg"));
        assert_eq!(renames.followed, names(&["mart", "ids"]));
        assert_eq!(changed, names(&["stg_lines"]), "the readers follow; what reaches them is the planner's");

        // A view shows the pair as well as any reader, and is made again all the same.
        let mut v = now.get("ids").unwrap().clone();
        v.materialization = Materialization::View;
        let now = Project::from_models([stg, now.get("mart").unwrap().clone(), v]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames.replaced.len(), 1);
        assert_eq!(renames.followed, names(&["mart"]));
        assert_eq!(changed, names(&["stg_lines", "ids"]));
    }

    /// A pair is taken only when what reads the new model agrees on one removed model,
    /// and no other new model is shown for that one.
    #[test]
    fn a_replacement_its_readers_disagree_on_is_not_taken() {
        // Two removed models, both read now through one new model.
        let then = Project::from_models([
            model("stg", STG, &["id", "amount"], &["raw"]),
            model("stg_old", "select id, amount from raw where id > 0", &["id", "amount"], &["raw"]),
            model("mart", "select amount as x from stg", &["x"], &["stg"]),
            model("ids", "select id as x from stg_old", &["x"], &["stg_old"]),
        ]);
        let now = Project::from_models([
            model("stg_lines", EDITED, &["id", "amount"], &["raw"]),
            model("mart", "select amount as x from stg_lines", &["x"], &["stg_lines"]),
            model("ids", "select id as x from stg_lines", &["x"], &["stg_lines"]),
        ]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames, Renames::default());
        assert_eq!(changed, names(&["stg_lines", "mart", "ids"]));

        // One removed model, read now through two new ones.
        let then = before(&[("mart", "select amount as x from stg"), ("ids", "select id as x from stg")]);
        let now = Project::from_models([
            model("stg_a", EDITED, &["id", "amount"], &["raw"]),
            model("stg_b", "select id, amount * 3 as amount from raw", &["id", "amount"], &["raw"]),
            model("mart", "select amount as x from stg_a", &["x"], &["stg_a"]),
            model("ids", "select id as x from stg_b", &["x"], &["stg_b"]),
        ]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames, Renames::default());
        assert_eq!(changed, names(&["stg_a", "stg_b", "mart", "ids"]));
    }

    /// An edited link at the head of a chain of renames: the renamed link reading it is
    /// found first, by its own reader, and then shows the edited one; once both are
    /// paired, the renamed link is seen to be its old self.
    #[test]
    fn a_chain_of_renames_with_an_edited_link_is_found_link_by_link() {
        let then = Project::from_models([
            model("stg", STG, &["id", "amount"], &["raw"]),
            model("mart", "select amount from stg", &["amount"], &["stg"]),
            model("report", "select amount as x from mart", &["x"], &["mart"]),
        ]);
        let now = Project::from_models([
            model("stg_lines", EDITED, &["id", "amount"], &["raw"]),
            model("mart_lines", "select amount from stg_lines", &["amount"], &["stg_lines"]),
            model("report", "select amount as x from mart_lines", &["x"], &["mart_lines"]),
        ]);
        let (renames, changed) = follow(&then, &now, AstFingerprinter::new());
        assert_eq!(renames.renamed, BTreeMap::from([("mart_lines".to_string(), "mart".to_string())]));
        assert_eq!(renames.replaced, BTreeMap::from([("stg_lines".to_string(), "stg".to_string())]));
        assert_eq!(renames.followed, names(&["report"]));
        assert_eq!(changed, names(&["stg_lines", "mart_lines"]));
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

    /// Commit `then` with its shapes, and follow the renames into `now`.
    fn follow_columns(then: &Project, now: &Project) -> (Renames, BTreeSet<String>) {
        let fp = AstFingerprinter::new();
        let shapes = then
            .names()
            .filter_map(|name| {
                let m = then.get(name).unwrap();
                crate::columns::digest(&m.sql, m, &freshet_sql::Reading::default()).ok().map(|d| (name.clone(), d))
            })
            .collect();
        let prior = StateSnapshot { fingerprints: fp.fingerprint_project(then), shapes, ..Default::default() };
        let current = fp.fingerprint_project(now);
        let mut changed: BTreeSet<String> = current
            .iter()
            .filter(|(name, f)| prior.fingerprints.get(*name) != Some(f))
            .map(|(name, _)| name.clone())
            .collect();
        let renames = follow_renames(&prior, now, &current, &mut changed, &fp);
        (renames, changed)
    }

    const ORDERS: &str = "select id, amount_cents, status from raw";
    const RENAMED: &str = "select id, amount_cents as amount, status from raw";

    /// `stg` with `ORDERS` or `RENAMED` (and its columns), what reads it, and `others`.
    fn orders(stg: &str, readers: &[(&str, &str, &[&str])], others: &[Model]) -> Project {
        let cols: &[&str] = if stg == ORDERS { &["id", "amount_cents", "status"] } else { &["id", "amount", "status"] };
        let mut models = vec![model("stg", stg, cols, &["raw"])];
        models.extend(readers.iter().map(|(name, sql, deps)| model(name, sql, &["x"], deps)));
        models.extend(others.iter().cloned());
        Project::from_models(models)
    }

    /// A column renamed reaches nothing: a reader that names neither name reads what it
    /// read, and one that only switched to the new name, however it qualifies it, is
    /// re-keyed.
    #[test]
    fn a_renamed_column_is_followed_by_what_reads_it() {
        let then = orders(
            ORDERS,
            &[
                ("revenue", "select sum(amount_cents) as x from stg", &["stg"]),
                ("aliased", "select sum(s.amount_cents) as x from stg s", &["stg"]),
                ("in_a_cte", "with t as (select amount_cents from stg) select sum(amount_cents) as x from t", &["stg"]),
                ("statuses", "select status as x from stg", &["stg"]),
            ],
            &[],
        );
        let now = orders(
            RENAMED,
            &[
                ("revenue", "select sum(amount) as x from stg", &["stg"]),
                ("aliased", "select sum(s.amount) as x from stg s", &["stg"]),
                ("in_a_cte", "with t as (select amount from stg) select sum(amount) as x from t", &["stg"]),
                ("statuses", "select status as x from stg", &["stg"]),
            ],
            &[],
        );
        let (renames, changed) = follow_columns(&then, &now);
        let renamed = BTreeMap::from([("amount".to_string(), "amount_cents".to_string())]);
        assert_eq!(renames.columns, BTreeMap::from([("stg".to_string(), renamed)]));
        assert_eq!(renames.followed, names(&["revenue", "aliased", "in_a_cte"]));
        assert_eq!(changed, names(&["stg"]));
        assert!(renames.renamed.is_empty());
    }

    /// A reader that reads the renamed column in a way the rewrite cannot vouch for is
    /// not followed, and rebuilds as edited; the rename still holds for the rest.
    #[test]
    fn a_reader_that_cannot_follow_a_renamed_column_rebuilds() {
        let lines = model("lines", "select id, amount from raw_lines", &["id", "amount"], &[]);
        let both = model("u", "select id, amount_cents, amount from raw_u", &["id", "amount_cents", "amount"], &[]);
        let others = [lines.clone(), both];
        let cases: [(&str, &str, &[&str]); 5] = [
            // It joins a relation whose columns are not known.
            (
                "select sum(amount_cents) as x from stg join raw using (id)",
                "select sum(amount) as x from stg join raw using (id)",
                &["stg"],
            ),
            // It joins a model with a column named as the new one.
            (
                "select sum(amount_cents) as x from stg join lines using (id)",
                "select sum(amount) as x from stg join lines using (id)",
                &["stg", "lines"],
            ),
            // The new name is a struct field, not the column.
            ("select sum(payload.amount_cents) as x from stg", "select sum(payload.amount) as x from stg", &["stg"]),
            // A CTE in a nested query does not hide the model of its name outside it.
            (
                "select sum(s.amount_cents + u.amount_cents) as x from stg s join u on s.id = u.id \
                 where exists (with u as (select 1 as k) select k from u)",
                "select sum(s.amount + u.amount) as x from stg s join u on s.id = u.id \
                 where exists (with u as (select 1 as k) select k from u)",
                &["stg", "u"],
            ),
            // An alias in a nested query does not reach out of it: there, `payload` is a
            // struct column.
            (
                "select sum(payload.amount_cents) as x from stg where exists (select 1 from stg payload)",
                "select sum(payload.amount) as x from stg where exists (select 1 from stg payload)",
                &["stg"],
            ),
        ];
        for (was, is, deps) in cases {
            let then = orders(ORDERS, &[("r", was, deps)], &others);
            let now = orders(RENAMED, &[("r", is, deps)], &others);
            let (renames, changed) = follow_columns(&then, &now);
            assert_eq!(renames.columns.len(), 1, "{is}");
            assert!(renames.followed.is_empty(), "{is}");
            assert_eq!(changed, names(&["stg", "r"]), "{is}");
        }

        // Its own output is named after the column, so its output changed.
        let then = orders(ORDERS, &[], &[model("r", "select amount_cents from stg", &["amount_cents"], &["stg"])]);
        let now = orders(RENAMED, &[], &[model("r", "select amount from stg", &["amount"], &["stg"])]);
        let (renames, changed) = follow_columns(&then, &now);
        assert_eq!(renames.columns.len(), 1);
        assert_eq!(changed, names(&["stg", "r"]));

        // A view keeps its SQL, so it is made again.
        let then = orders(ORDERS, &[("v", "select sum(amount_cents) as x from stg", &["stg"])], &[]);
        let mut now = orders(RENAMED, &[("v", "select sum(amount) as x from stg", &["stg"])], &[]);
        let mut v = now.get("v").unwrap().clone();
        v.materialization = Materialization::View;
        now = Project::from_models([now.get("stg").unwrap().clone(), v]);
        let (renames, changed) = follow_columns(&then, &now);
        assert_eq!(renames.columns.len(), 1);
        assert_eq!(changed, names(&["stg", "v"]));
    }

    /// A model that reads the renamed one in a way that could still mean the old column
    /// keeps the rename from being followed at all: the model counts every column.
    #[test]
    fn a_reader_that_could_read_the_old_column_keeps_the_rename_from_being_followed() {
        let lines = model("lines", "select id, amount from raw_lines", &["id", "amount"], &[]);
        let cases: [(&str, &str, &[&str]); 5] = [
            // It still names the old name.
            ("select amount_cents as x from stg", "select amount_cents as x from stg", &["stg"]),
            // It names the new name and is unchanged: `amount` meant something else.
            (
                "select max(id) as x from stg where 0 = (select count(amount) from raw)",
                "select max(id) as x from stg where 0 = (select count(amount) from raw)",
                &["stg"],
            ),
            // It reads a whole row.
            ("select to_json(stg) as x from stg", "select to_json(stg) as x from stg", &["stg"]),
            ("select * from stg", "select * from stg", &["stg"]),
            // It joins on whatever columns both sides have: `amount` too, once renamed.
            (
                "select max(id) as x from stg natural join lines",
                "select max(id) as x from stg natural join lines",
                &["stg", "lines"],
            ),
        ];
        for (was, is, deps) in cases {
            let revenue = |sql| ("revenue", sql, &["stg"] as &[&str]);
            let then = orders(
                ORDERS,
                &[("r", was, deps), revenue("select sum(amount_cents) as x from stg")],
                std::slice::from_ref(&lines),
            );
            let now = orders(
                RENAMED,
                &[("r", is, deps), revenue("select sum(amount) as x from stg")],
                std::slice::from_ref(&lines),
            );
            let (renames, changed) = follow_columns(&then, &now);
            assert!(renames.columns.is_empty(), "{is}");
            assert!(renames.followed.is_empty(), "{is}");
            assert!(changed.contains("stg") && changed.contains("revenue"), "{is}: {changed:?}");
        }
    }
}
