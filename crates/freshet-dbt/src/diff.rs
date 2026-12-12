//! Which models changed between a `--state` manifest and the current one, and — when it
//! can be proven — which of their columns.
//!
//! ## Changed models
//!
//! Both manifests go through the same project-building path, with the same SQL basis
//! per model (compiled SQL only when *both* sides have it; otherwise both sides read
//! their raw SQL), and each model is fingerprinted with
//! [`freshet_fingerprint::AstFingerprinter`] — SQL + column names + upstream names,
//! exactly what `freshet plan` compares. The SQL is taken with every relation name
//! replaced by the node's unique_id, so a production manifest and a development one
//! do not differ merely because they build into different schemas.
//!
//! A fingerprint only covers a model's own definition, so four more things count as a
//! change, each the way dbt's own `state:modified` counts it: the materialization, the
//! relation it builds (alias / configured schema / database), a macro it calls (or one
//! those call), and a non-model input it reads (a seed's contents, a snapshot, a
//! source's location, a function). New models are changed; removed ones are listed.
//!
//! ## Renamed models
//!
//! A new model that is a removed one under another name — the same fingerprint, the only
//! one either side with it, and nothing else dbt counts as a change between them — is
//! built under its new name, but changes no column of what reads it. A model that reads
//! it under the new name, and is otherwise as it was, did not change at all: its SQL,
//! with the renamed relations read under their old unique_ids and names, fingerprints as
//! it did ([`freshet_fingerprint::follow_renames`] is the same rule for `freshet plan`).
//! A view is the exception, as is a materialized view or a materialization this does not
//! know, since the warehouse may keep its SQL and would go on reading the old relation.
//!
//! A model renamed and edited at once has a fingerprint no removed model has, but a
//! model that reads it can show which one it was: its SQL, with the new model read under
//! the removed one's names, fingerprints as it did. The new model is `renamed from` the
//! removed one, and edited, when its readers show that one removed model, no other new
//! model is shown for it, and the two are built alike from the same inputs with no
//! changed macro. Its edit is then read against the removed model's columns. Its
//! readers follow it under the same rule, and the planner rebuilds those that read what
//! the edit reaches ([`freshet_fingerprint::follow_renames`] again).
//!
//! A column renamed and otherwise as it was ([`columns::reach`], the old names read back
//! from the previous version's columns) reaches nothing, when every model that reads its
//! model can follow it ([`AstFingerprinter::column_followers`]); a reader that only
//! switched to the new name did not change, but under the same exceptions.
//!
//! ## Changed columns
//!
//! The planner core marks *every* output column of a changed model as changed, and
//! with row-level references folded into lineage that is honest but coarse: every
//! downstream that reads the model at all rebuilds. When the only difference between
//! the two versions is inside individual projection expressions — `amount_cents / 100`
//! became `amount_cents / 100.0`, and no filter, join, grouping or other structure
//! moved — only the columns those expressions flow into changed. [`changed_columns`]
//! proves that or gives up; giving up means every column, which is the planner's own
//! default.

use std::collections::{BTreeMap, BTreeSet};

use freshet_core::Model;
use freshet_sql::Reading;
use freshet_fingerprint::{columns, normalize_sql, sqlscan, try_canonical_sql, AstFingerprinter};

use crate::artifacts::Manifest;
use crate::project::{DbtProject, Lineage, SqlBasis};

/// The reason given when only the compiled SQL changed and the source file did not.
pub(crate) const RENDERED_ONLY: &str = "compiled sql only (source unchanged)";

/// A directly-changed model.
#[derive(Clone, Debug)]
pub struct Changed {
    pub model: String,
    /// Why, in the report's words: `new model`, `sql`, `columns`, `materialized: view -> table`, …
    pub because: Vec<String>,
    /// The output columns that changed; `None` means every one.
    pub columns: Option<BTreeSet<String>>,
    /// Why `columns` is `None` for a SQL-only change, when a narrower set was tried.
    pub all_columns_because: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Diff {
    pub changed: Vec<Changed>,
    /// Planner names (as the `--state` manifest had them) of models that are gone.
    pub removed: Vec<String>,
}

pub(crate) fn diff(cur: &DbtProject, prev: &DbtProject, cur_m: &Manifest, prev_m: &Manifest) -> Diff {
    let macros = changed_macros(cur_m, prev_m);
    // Both sides were built reading names alike (`explain`), so either says how. A
    // function either side declares counts for both, which only widens: the proof
    // reads an edit to a call that one side says makes rows as one to every column.
    let reading = cur
        .reading
        .clone()
        .with_volatile_functions(prev.reading.volatile_functions.iter().cloned())
        .with_set_returning_functions(prev.reading.set_returning_functions.iter().cloned());
    let fingerprinter = AstFingerprinter::new().reading(&reading);
    let fingerprint = |m: &Model| fingerprinter.fingerprint_model(m).fingerprint;
    let mut out = Diff::default();
    // Models with a column renamed, until what reads them is known to follow it.
    let mut renamed_columns: BTreeMap<String, columns::Reach> = BTreeMap::new();
    // Each model that reads one whose columns moved by position, and that model.
    let mut by_position: BTreeMap<String, String> = BTreeMap::new();

    for (name, model) in &cur.models {
        let Some(prev_name) = prev.name_of(&model.unique_id) else {
            out.changed.push(Changed {
                model: name.clone(),
                because: vec!["new model".to_string()],
                columns: None,
                all_columns_because: None,
            });
            continue;
        };
        let before = &prev.models[prev_name];
        let (now, then) = (cur.model(name), prev.model(prev_name));

        let mut because = Vec::new();
        if fingerprint(now) != fingerprint(then) {
            if canonical(&now.sql) != canonical(&then.sql) {
                // Compiled SQL can differ with the source file untouched: an incremental
                // model compiles its is_incremental() branch only where its table exists,
                // and a var or the target can change what renders. Still a change — the
                // SQL dbt would run is different — but not one someone made.
                let rendered_only = model.basis == SqlBasis::Compiled && model.source == before.source;
                because.push(if rendered_only { RENDERED_ONLY } else { "sql" }.to_string());
            }
            if column_names(now) != column_names(then) {
                because.push("columns".to_string());
            }
            if sorted(&now.depends_on) != sorted(&then.depends_on) {
                because.push("depends_on".to_string());
            }
            if because.is_empty() {
                because.push("definition".to_string());
            }
        }
        if model.materialized != before.materialized {
            because.push(format!("materialized: {} -> {}", before.materialized, model.materialized));
        }
        if model.relation != before.relation {
            because.push("relation (alias / schema / database)".to_string());
        }
        let hit_macros: BTreeSet<&String> =
            model.macros.iter().chain(&before.macros).filter(|m| macros.contains(*m)).collect();
        if !hit_macros.is_empty() {
            let list: Vec<&str> = hit_macros.into_iter().map(String::as_str).collect();
            because.push(format!("macro {}", list.join(", ")));
        }
        let inputs: BTreeSet<&String> = model.inputs.keys().chain(before.inputs.keys()).collect();
        for input in inputs {
            if model.inputs.get(input) != before.inputs.get(input) {
                because.push(format!("input {input}"));
            }
        }
        if because.is_empty() {
            continue;
        }

        // Narrow to the changed columns only for an edit to the SQL or the columns
        // alone (a `*` over a source that grew) of a model whose lineage is
        // column-level on both sides.
        let (columns, all_columns_because) = if because.iter().all(|b| b == "sql" || b == "columns")
            && model.lineage == Lineage::Columns
            && before.lineage == Lineage::Columns
        {
            match narrow(cur, &reading, name, then, &mut by_position) {
                Ok(r) if r.renamed.is_empty() => (Some(r.columns), None),
                Ok(r) => {
                    renamed_columns.insert(name.clone(), r);
                    (None, Some(RENAMED_COLUMN.to_string()))
                }
                Err(why) => (None, Some(why.to_string())),
            }
        } else {
            (None, None)
        };
        out.changed.push(Changed { model: name.clone(), because, columns, all_columns_because });
    }

    for (name, model) in &prev.models {
        if cur.name_of(&model.unique_id).is_none() {
            out.removed.push(name.clone());
        }
    }
    follow_renames(cur, prev, &macros, &fingerprinter, &reading, &mut by_position, &mut out);
    follow_renamed_columns(cur, prev, &fingerprinter, renamed_columns, &mut out);
    // Columns that moved change what a model reading them by position reads: all of it.
    for (reader, model) in by_position {
        let why = format!("reads `{model}` by position, and its columns moved");
        match out.changed.iter_mut().find(|c| c.model == reader) {
            Some(c) => {
                c.columns = None;
                c.all_columns_because = Some(why);
            }
            None => {
                let at = out.changed.partition_point(|c| c.model < reader);
                let c = Changed { model: reader, because: vec![why], columns: None, all_columns_because: None };
                out.changed.insert(at, c);
            }
        }
    }
    out
}

/// What the edit from `then` to the current model `name` reaches, and each model that
/// reads `name` by position into `by_position` when its columns moved.
fn narrow(
    cur: &DbtProject,
    reading: &Reading,
    name: &str,
    then: &Model,
    by_position: &mut BTreeMap<String, String>,
) -> Result<columns::Reach, &'static str> {
    let now = cur.model(name);
    let r = reach(&then.sql, then, &now.sql, now, reading)?;
    if r.reordered {
        for reader in columns::read_by_position(&cur.project, name, reading) {
            by_position.entry(reader).or_insert_with(|| name.to_string());
        }
    }
    Ok(r)
}

/// Why a model with a column renamed counts every column, while what reads it is not
/// known to follow the rename.
const RENAMED_COLUMN: &str = "a column was renamed, and a model that reads it could still mean its old name";

/// Narrow each model of `renamed` to the columns it reaches when every model that reads it
/// can follow its renamed columns, and take out of `diff.changed` each reader that only
/// follows them: see the module docs.
fn follow_renamed_columns(
    cur: &DbtProject,
    prev: &DbtProject,
    fp: &AstFingerprinter,
    renamed: BTreeMap<String, columns::Reach>,
    diff: &mut Diff,
) {
    if renamed.is_empty() {
        return;
    }
    let stored: BTreeMap<String, u64> = cur
        .models
        .iter()
        .filter_map(|(name, m)| {
            let then = prev.model(prev.name_of(&m.unique_id)?);
            Some((name.clone(), fp.fingerprint_model(then).fingerprint))
        })
        .collect();
    let relations: BTreeMap<String, String> =
        cur.models.iter().map(|(name, m)| (m.unique_id.clone(), name.clone())).collect();
    let changed: BTreeSet<String> = diff.changed.iter().map(|c| c.model.clone()).collect();
    let mut followed: BTreeSet<String> = BTreeSet::new();
    for (model, reach) in renamed {
        let Some(readers) = fp.column_followers(&cur.project, &stored, &model, &reach.renamed, &changed, &relations)
        else {
            continue;
        };
        let Some(c) = diff.changed.iter_mut().find(|c| c.model == model) else { continue };
        c.columns = Some(reach.columns);
        c.all_columns_because = None;
        followed.extend(readers);
    }
    diff.changed.retain(|c| {
        !followed.contains(&c.model)
            || !holds_no_sql(&cur.models[&c.model].materialized)
            || !c.because.iter().all(|b| FINGERPRINTED.contains(&b.as_str()))
    });
}

/// The reasons a fingerprint gives for a change: a model with no other is one a rename
/// can explain.
const FINGERPRINTED: [&str; 5] = ["sql", RENDERED_ONLY, "columns", "depends_on", "definition"];

/// Pair each new model with the removed one it is, under another name, and take out of
/// `diff.changed` every model that only reads one of them under its new name: see the
/// module docs.
fn follow_renames(
    cur: &DbtProject,
    prev: &DbtProject,
    macros: &BTreeSet<String>,
    fp: &AstFingerprinter,
    reading: &Reading,
    by_position: &mut BTreeMap<String, String>,
    diff: &mut Diff,
) {
    let fingerprint = |m: &Model| fp.fingerprint_model(m).fingerprint;
    let added: Vec<String> =
        diff.changed.iter().filter(|c| c.because == ["new model"]).map(|c| c.model.clone()).collect();
    if added.is_empty() || diff.removed.is_empty() {
        return;
    }
    // Apart from their names, what dbt compares: how each is built and what it reads.
    let same_otherwise = |now: &crate::project::DbtModel, then: &crate::project::DbtModel| {
        now.materialized == then.materialized
            && now.inputs == then.inputs
            && !now.macros.iter().chain(&then.macros).any(|m| macros.contains(m))
    };

    // Planner names now -> then, renamed as they were and edited too, and both; and
    // every spelling of a renamed relation in the SQL (its unique_id where the compiled
    // name was rewritten to it, its name where not).
    let mut renamed: BTreeMap<String, String> = BTreeMap::new();
    let mut edited: BTreeMap<String, String> = BTreeMap::new();
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    let mut relations: BTreeMap<String, String> = BTreeMap::new();
    let spell = |relations: &mut BTreeMap<String, String>, new: &String, old: &String| {
        relations.insert(cur.models[new].unique_id.clone(), prev.models[old].unique_id.clone());
        relations.insert(new.clone(), old.clone());
    };
    loop {
        let mut now: BTreeMap<u64, Vec<&String>> = BTreeMap::new();
        for name in added.iter().filter(|n| !names.contains_key(*n)) {
            let model = cur.model(name);
            let f = if model.depends_on.iter().any(|d| names.contains_key(d)) {
                fp.fingerprint_renamed(model, &relations, &names)
            } else {
                Some(fingerprint(model))
            };
            if let Some(f) = f {
                now.entry(f).or_default().push(name);
            }
        }
        let paired: BTreeSet<&String> = names.values().collect();
        let mut then: BTreeMap<u64, Vec<&String>> = BTreeMap::new();
        for name in diff.removed.iter().filter(|n| !paired.contains(n)) {
            then.entry(fingerprint(prev.model(name))).or_default().push(name);
        }
        let found: Vec<(String, String)> = now
            .iter()
            .filter_map(|(f, news)| match (news.as_slice(), then.get(f).map(Vec::as_slice)) {
                ([new], Some([old])) if same_otherwise(&cur.models[*new], &prev.models[*old]) => {
                    Some(((*new).clone(), (*old).clone()))
                }
                _ => None,
            })
            .collect();
        if !found.is_empty() {
            for (new, old) in found {
                spell(&mut relations, &new, &old);
                names.insert(new.clone(), old.clone());
                renamed.insert(new, old);
            }
            continue;
        }

        // A renamed model edited too: a new model that a model reading it shows took a
        // removed one's place, its SQL with the new model read under the old one's
        // names fingerprinting as it did. One removed model shown for the new one, the
        // new one the only one shown for it, and nothing else dbt compares between them.
        let unpaired: BTreeSet<&String> = added.iter().filter(|n| !names.contains_key(*n)).collect();
        let gone: Vec<&String> = diff.removed.iter().filter(|n| !paired.contains(n)).collect();
        if gone.is_empty() {
            break;
        }
        let mut shown: BTreeMap<&String, BTreeSet<&String>> = BTreeMap::new();
        for c in &diff.changed {
            // A reader paired already shows it under the name it had.
            let was = prev.name_of(&cur.models[&c.model].unique_id).or(names.get(&c.model).map(String::as_str));
            let Some(prev_name) = was else { continue };
            let (reader, stored) = (cur.model(&c.model), fingerprint(prev.model(prev_name)));
            for dep in reader.depends_on.iter().filter(|d| unpaired.contains(d)) {
                for &removed in gone.iter().filter(|g| same_otherwise(&cur.models[dep], &prev.models[**g])) {
                    let (mut relations, mut names) = (relations.clone(), names.clone());
                    spell(&mut relations, dep, removed);
                    names.insert(dep.clone(), removed.clone());
                    if fp.fingerprint_renamed(reader, &relations, &names) == Some(stored) {
                        shown.entry(dep).or_default().insert(removed);
                    }
                }
            }
        }
        let mut claims: BTreeMap<&String, usize> = BTreeMap::new();
        for then in shown.values().flatten() {
            *claims.entry(then).or_default() += 1;
        }
        let found: Vec<(String, String)> = shown
            .into_iter()
            .filter_map(|(now, then)| match then.into_iter().collect::<Vec<_>>()[..] {
                [then] if claims[then] == 1 => Some((now.clone(), then.clone())),
                _ => None,
            })
            .collect();
        if found.is_empty() {
            break;
        }
        for (new, old) in found {
            spell(&mut relations, &new, &old);
            names.insert(new.clone(), old.clone());
            edited.insert(new, old);
        }
    }
    if names.is_empty() {
        return;
    }
    // One shown by its readers whose own fingerprint, read under the old names, is the
    // removed one's after all was renamed and not edited: a copy of it read where it
    // was, or a link of a chain found before the link it reads.
    let unedited: Vec<String> = edited
        .iter()
        .filter(|(new, old)| {
            let model = cur.model(new);
            let f = if model.depends_on.iter().any(|d| names.contains_key(d)) {
                fp.fingerprint_renamed(model, &relations, &names)
            } else {
                Some(fingerprint(model))
            };
            f == Some(fingerprint(prev.model(old)))
        })
        .map(|(new, _)| new.clone())
        .collect();
    for new in unedited {
        let old = edited.remove(&new).expect("listed from it");
        renamed.insert(new, old);
    }

    diff.changed.retain_mut(|c| {
        if let Some(old) = renamed.get(&c.model) {
            c.because = vec![format!("renamed from `{old}`")];
            c.columns = Some(BTreeSet::new());
            c.all_columns_because = None;
            return true;
        }
        if let Some(old) = edited.get(&c.model) {
            // Its edit, read against the model it was.
            c.because = vec![format!("renamed from `{old}`, and edited")];
            let lineage =
                cur.models[&c.model].lineage == Lineage::Columns && prev.models[old].lineage == Lineage::Columns;
            (c.columns, c.all_columns_because) = if !lineage {
                (None, None)
            } else {
                match narrow(cur, reading, &c.model, prev.model(old), by_position) {
                    Ok(r) if r.renamed.is_empty() => (Some(r.columns), None),
                    Ok(_) => (None, Some(RENAMED_COLUMN.to_string())),
                    Err(why) => (None, Some(why.to_string())),
                }
            };
            return true;
        }
        let model = &cur.models[&c.model];
        let Some(prev_name) = prev.name_of(&model.unique_id) else { return true };
        let follows = holds_no_sql(&model.materialized)
            && c.because.iter().all(|b| FINGERPRINTED.contains(&b.as_str()))
            && fp.fingerprint_renamed(cur.model(&c.model), &relations, &names)
                == Some(fingerprint(prev.model(prev_name)));
        !follows
    });
}

/// A reader built this way keeps no SQL of its own in the warehouse, so it can go on as
/// it was when what it reads is renamed: a table or an incremental model holds rows, and
/// an ephemeral one is inlined where it is read. A view, a materialized view or a
/// materialization this does not know may keep SQL that names the old relation.
fn holds_no_sql(materialized: &str) -> bool {
    matches!(materialized, "table" | "incremental" | "ephemeral")
}

/// The form fingerprints compare SQL in: AST-canonical when it parses, else with the
/// whitespace between its tokens collapsed — [`AstFingerprinter`]'s own rule.
fn canonical(sql: &str) -> String {
    try_canonical_sql(sql).unwrap_or_else(|| normalize_sql(sql))
}

fn sorted(names: &[String]) -> Vec<&String> {
    let mut v: Vec<&String> = names.iter().collect();
    v.sort();
    v
}

/// Output column names in order: the column shape a fingerprint hashes.
fn column_names(model: &Model) -> Vec<&str> {
    model.columns.iter().map(|c| c.name.as_str()).collect()
}

/// Macros whose definition differs between the manifests, plus every macro that calls
/// one of them (in either manifest), to a fixpoint.
fn changed_macros(cur: &Manifest, prev: &Manifest) -> BTreeSet<String> {
    let all: BTreeSet<&String> = cur.macros.keys().chain(prev.macros.keys()).collect();
    let mut changed: BTreeSet<String> = all
        .iter()
        .filter(|uid| cur.macros.get(**uid).map(|m| &m.macro_sql) != prev.macros.get(**uid).map(|m| &m.macro_sql))
        .map(|uid| (*uid).clone())
        .collect();
    if changed.is_empty() {
        return changed;
    }
    loop {
        let before = changed.len();
        for uid in &all {
            if changed.contains(*uid) {
                continue;
            }
            let mut calls =
                cur.macros.get(*uid).into_iter().chain(prev.macros.get(*uid)).flat_map(|m| &m.depends_on.macros);
            if calls.any(|c| changed.contains(c)) {
                changed.insert((*uid).clone());
            }
        }
        if changed.len() == before {
            return changed;
        }
    }
}

/// The output columns an edit can reach, or why that cannot be proven: the proof
/// `freshet plan` narrows a redefined model with
/// ([`freshet_fingerprint::columns::changed_columns`]), here against the previous
/// manifest's version instead of a digest of it. `prev` and `cur` give each version's
/// output columns and dependencies; `reading` is how both were built reading them.
#[cfg(test)]
pub(crate) fn changed_columns(
    prev_sql: &str,
    prev: &Model,
    cur_sql: &str,
    cur: &Model,
    reading: &Reading,
) -> Result<BTreeSet<String>, &'static str> {
    let before = digest(prev_sql, prev, cur_sql, reading)?;
    columns::changed_columns(&before, cur_sql, cur, reading)
}

/// [`changed_columns`], reading a renamed column as one: its old name is read back from
/// the columns `prev` had.
fn reach(
    prev_sql: &str,
    prev: &Model,
    cur_sql: &str,
    cur: &Model,
    reading: &Reading,
) -> Result<columns::Reach, &'static str> {
    let before = digest(prev_sql, prev, cur_sql, reading)?;
    let names: Vec<&str> = prev.columns.iter().map(|c| c.name.as_str()).collect();
    columns::reach(&before, cur_sql, cur, reading, &names)
}

fn digest(prev_sql: &str, prev: &Model, cur_sql: &str, reading: &Reading) -> Result<String, &'static str> {
    const UNREADABLE: &str = "one version of its SQL could not be parsed";
    if sqlscan::parse_query(prev_sql).is_none() || sqlscan::parse_query(cur_sql).is_none() {
        return Err(UNREADABLE);
    }
    columns::digest(prev_sql, prev, reading)
}

#[cfg(test)]
mod tests {
    use super::*;
    use freshet_core::{Column, Materialization};

    fn model(cols: &[&str]) -> Model {
        Model {
            name: "m".into(),
            sql: String::new(),
            materialization: Materialization::Table,
            columns: cols.iter().map(|c| Column::new(*c, Vec::new())).collect(),
            depends_on: Vec::new(),
        }
    }

    /// One model on both sides, as most of these edits keep its columns.
    fn changed_columns(prev: &str, cur: &str, m: &Model) -> Result<BTreeSet<String>, &'static str> {
        super::changed_columns(prev, m, cur, m, &Reading::default())
    }

    const STG: &str = "with source as (select * from raw), \
                       renamed as (select id as order_id, user_id as customer_id, \
                                   amount_cents / 100 as amount, status from source) \
                       select * from renamed";

    #[test]
    fn a_single_expression_edit_changes_only_its_column() {
        let edited = STG.replace("/ 100 as", "/ 100.0 as");
        let cols = changed_columns(STG, &edited, &model(&["order_id", "customer_id", "amount", "status"])).unwrap();
        assert_eq!(cols, BTreeSet::from(["amount".to_string()]));
    }

    #[test]
    fn the_change_follows_a_column_through_later_ctes() {
        let prev = "with a as (select id, x * 2 as y from t), b as (select id, y + 1 as z from a) select id, z from b";
        let cur = "with a as (select id, x * 3 as y from t), b as (select id, y + 1 as z from a) select id, z from b";
        assert_eq!(changed_columns(prev, cur, &model(&["id", "z"])).unwrap(), BTreeSet::from(["z".to_string()]));
    }

    #[test]
    fn a_filter_edit_changes_every_column() {
        let edited = STG.replace("from source)", "from source where status <> 'test')");
        assert!(changed_columns(STG, &edited, &model(&["order_id", "customer_id", "amount", "status"])).is_err());
    }

    #[test]
    fn a_changed_column_that_a_later_filter_reads_changes_every_column() {
        let prev = "with a as (select id, x as flag from t) select id from a where flag";
        let cur = "with a as (select id, not x as flag from t) select id from a where flag";
        assert!(changed_columns(prev, cur, &model(&["id"])).is_err());
    }

    #[test]
    fn gaining_a_row_generating_function_changes_every_column() {
        let prev = "select id, tags from t";
        let cur = "select id, explode(tags) as tags from t";
        assert!(changed_columns(prev, cur, &model(&["id", "tags"])).is_err());
        // Editing the arguments of one that was already there is still a row change.
        let prev = "select id, unnest(tags) as tag from t";
        let cur = "select id, unnest(tags || extra) as tag from t";
        assert!(changed_columns(prev, cur, &model(&["id", "tag"])).is_err());
    }

    #[test]
    fn an_aggregate_without_group_by_changes_every_column() {
        // One row instead of one per row of t: `one` changes too.
        let prev = "select v, 1 as one from t";
        let cur = "select max(v) as v, 1 as one from t";
        assert!(changed_columns(prev, cur, &model(&["v", "one"])).is_err());
        // Under a GROUP BY, swapping one aggregate for another keeps the rows.
        let prev = "select k, sum(v) as s, count(*) as n from t group by k";
        let cur = "select k, max(v) as s, count(*) as n from t group by k";
        assert_eq!(
            changed_columns(prev, cur, &model(&["k", "s", "n"])).unwrap(),
            BTreeSet::from(["s".to_string()])
        );
        // A windowed aggregate keeps the rows.
        let prev = "select id, v from t";
        let cur = "select id, sum(v) over (partition by id) as v from t";
        assert_eq!(
            changed_columns(prev, cur, &model(&["id", "v"])).unwrap(),
            BTreeSet::from(["v".to_string()])
        );
    }

    /// Each side's columns come from its own model: a `*` over a source that grew
    /// changes only the column it gained, and reordered columns change none.
    #[test]
    fn a_star_over_a_grown_source_changes_only_the_new_column() {
        let sql = "select * from raw";
        let then = model(&["id", "a"]);
        let cols = super::changed_columns(sql, &then, sql, &model(&["id", "a", "c"]), &Reading::default()).unwrap();
        assert_eq!(cols, BTreeSet::from(["c".to_string()]));
        let (was, moved) = ("select id, a from raw", "select a, id from raw");
        let changed = super::changed_columns(was, &then, moved, &model(&["a", "id"]), &Reading::default());
        assert!(changed.unwrap().is_empty());
    }

    #[test]
    fn a_changed_join_key_changes_every_column() {
        let prev = "with a as (select id, k from t) select a.id, u.v from a join u on a.k = u.k";
        let cur = "with a as (select id, k + 1 as k from t) select a.id, u.v from a join u on a.k = u.k";
        assert!(changed_columns(prev, cur, &model(&["id", "v"])).is_err());
    }
}
