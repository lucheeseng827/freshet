//! Which output columns an edit to a model reaches, proven against a digest of the
//! model as it was.
//!
//! A fingerprint says *that* a model changed. The planner then counts every output
//! column of it as changed, so every model that reads it rebuilds, whatever it reads.
//! When the difference between the two versions is confined to individual projection
//! items (`amount_cents / 100` became `amount_cents / 100.0`, a column was added or the
//! columns were reordered, and no filter, join, grouping or other structure moved),
//! only the columns those items flow into changed. [`changed_columns`] proves that or
//! gives up, and giving up means every column: the planner's own default.
//!
//! ## The proof
//!
//! Proven only when the query's *frame* is identical: its skeleton (everything except
//! its comparable projection items, see [`sqlscan::shape`]) and its dependencies. Then
//! no FROM, JOIN, WHERE, GROUP BY, CTE or subquery-in-a-filter moved. The comparable
//! items are matched by where they sit (which SELECT) and their name, not by position:
//!
//! - an item whose expression changed reaches its column;
//! - an item that is new reaches its column, unless the query already mentions its
//!   name elsewhere, where the new column could capture a reference that meant
//!   another one: then the proof gives up;
//! - an item that is gone gives up, for the same reason the other way round: a
//!   reference to its name would now find another column;
//! - items in another order reach nothing by moving, since a SELECT's order is read by
//!   position only where the proof gives up anyway (a column list renaming by
//!   position, `GROUP BY 1`, a set operation, a whole row).
//!
//! Where a `*` decides the output columns, the digest also keeps them, so a column the
//! `*` gained (its source grew) reaches itself, under the same rule as a new item, and
//! one it lost gives up. A change then flows, by name, through every item that
//! mentions it, and an item that reads a whole row (`to_json(r)`) is reached by any
//! change at all. The proof also gives up when a reached name decides rows (a filter,
//! join or grouping), when a whole row is read outside an item, and when the query uses
//! anything whose row semantics the scan does not model. Following by name only
//! over-approximates: an unrelated item that mentions a same-named column counts as
//! reached.
//!
//! ## The digest
//!
//! The proof reads four things of the old version, so that is all a [`digest`] keeps:
//! a hash of its frame; its output column names when a `*` decides them; and, per
//! comparable item, a hash of where it sits and its name and a hash of its expression,
//! in the skeleton's walk order. It is 16 hex digits per value: the frame, how many
//! output names follow, those names, then the items' pairs. Opaque to whatever stores
//! it. Every way a digest can mislead only widens: one that does not decode, from
//! another scheme, or a frame that does not match. Each means every column. A real
//! edit that the hashes fail to see would need two different names or expressions to
//! share a 64-bit hash.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

use freshet_core::Model;
use freshet_sql::Folding;
use sqlparser::ast::Query;

use crate::sqlscan::{self, Item, WHOLE_ROW};

/// Folded into every frame. Bumped whenever what a digest hashes changes, so a digest
/// from another version never matches: that costs one plan with every column, never a
/// wrong one. 2: items matched by where they sit and their name, and the outputs a `*`
/// decides.
const SCHEME: u8 = 2;

const UNPARSED: &str = "its SQL could not be parsed";
const SET_OPERATION: &str = "the query uses a set operation, which Freshet compares as a whole";
const UNREAD: &str = "its last version was recorded in a form this freshet does not read";
const REMOVED: &str = "a column was removed or renamed, and a reference to its old name could now mean another column";

/// What [`changed_columns`] reads of a model's last version: see the module docs.
///
/// `sql` is the model's SQL, its identifiers read as `folding` reads them (the
/// project's warehouse, as its build read them); `model` gives its output columns and
/// dependencies. An error says why no digest can be made, and so why a later edit to
/// this version will count every column as changed.
pub fn digest(sql: &str, model: &Model, folding: Folding) -> Result<String, &'static str> {
    Ok(SqlShape::of_sql(sql, folding)?.digest(model))
}

/// The half of a [`digest`] that depends on the SQL alone, as [`crate::SqlHash`] is
/// of a fingerprint: everything but the model's output columns and dependencies,
/// which [`SqlShape::digest`] adds. A caller that has parsed the query already, or
/// keeps a model's shape while its SQL does not change, makes a digest without
/// parsing.
#[derive(Clone, Debug)]
pub struct SqlShape {
    /// The frame's hash so far: the scheme and the skeleton.
    frame: DefaultHasher,
    /// Whether a `*` decides the output columns, which the digest then keeps.
    star: bool,
    /// Per comparable item: where it sits and its name, and its expression.
    items: Vec<(u64, u64)>,
}

impl SqlShape {
    /// The shape of `query`, the single statement a model's SQL parses to (with its
    /// identifiers folded as the build folded them), or why the proof does not read
    /// it.
    pub fn of_query(query: &Query) -> Result<SqlShape, &'static str> {
        let shape = sqlscan::shape(query).ok_or(SET_OPERATION)?;
        Ok(SqlShape {
            frame: skeleton(&shape.skeleton),
            star: shape.star,
            items: shape.items.iter().map(|i| (key(i), hash_str(&i.expr))).collect(),
        })
    }

    /// The shape of `sql`, its identifiers read as `folding` reads them, or why the
    /// proof does not read it.
    pub fn of_sql(sql: &str, folding: Folding) -> Result<SqlShape, &'static str> {
        SqlShape::of_query(&sqlscan::parse_folded(sql, folding).ok_or(UNPARSED)?)
    }

    /// The digest of `model`, which must have the SQL this is the shape of.
    pub fn digest(&self, model: &Model) -> String {
        let outputs = outputs(self.star, model);
        let mut out = String::with_capacity(16 * (2 + outputs.len() + 2 * self.items.len()));
        push_hex(&mut out, frame(self.frame.clone(), model));
        push_hex(&mut out, outputs.len() as u64);
        for &h in &outputs {
            push_hex(&mut out, h);
        }
        for &(k, e) in &self.items {
            push_hex(&mut out, k);
            push_hex(&mut out, e);
        }
        out
    }
}

/// The output columns of `model` (whose SQL is now `sql`, its identifiers read as
/// `folding` reads them) that an edit since the version `before` digests can reach, or
/// why that cannot be proven. Empty when the edit only moved columns: the model itself
/// still rebuilds, since its columns' order is part of its relation, but no column's
/// values changed.
///
/// A digest made with no folding and an edit read with one compare soundly: folding
/// spells a name the way an unfolded query could, so equal spellings mean equal names
/// whichever side was folded. Declaring a warehouse costs at most one plan in which a
/// respelled model counts every column.
pub fn changed_columns(
    before: &str,
    sql: &str,
    model: &Model,
    folding: Folding,
) -> Result<BTreeSet<String>, &'static str> {
    let then = Digest::decode(before).ok_or(UNREAD)?;
    let query = sqlscan::parse_folded(sql, folding).ok_or(UNPARSED)?;
    // Only the references are read here, so no CTE needs treating as inlined.
    let rows = sqlscan::scan_rows(&query, &BTreeSet::new());
    if rows.opaque.is_some() {
        return Err("the query uses a construct whose row semantics Freshet does not model");
    }
    let now = sqlscan::shape(&query).ok_or(SET_OPERATION)?;
    if then.frame != frame(skeleton(&now.skeleton), model) {
        return Err("the edit changes the query's structure (a FROM, JOIN, WHERE, GROUP BY or CTE) \
                    or its dependencies, not just its columns");
    }
    if now.whole_rows_elsewhere {
        return Err("the query reads a whole row where it decides rows, which every column of it feeds");
    }

    let mut reached: BTreeSet<String> = BTreeSet::new();
    // Names new to the query, ASCII lower case.
    let mut added: BTreeSet<String> = BTreeSet::new();
    // How many times the new items themselves mention each name.
    let mut own: BTreeMap<&str, usize> = BTreeMap::new();

    let was: BTreeMap<u64, u64> = then.items.iter().copied().collect();
    if was.len() != then.items.len() {
        return Err(UNREAD);
    }
    let mut kept = 0;
    for item in &now.items {
        match was.get(&key(item)) {
            Some(&expr) => {
                kept += 1;
                if expr != hash_str(&item.expr) {
                    reached.insert(item.name.clone());
                }
            }
            None => {
                reached.insert(item.name.clone());
                added.insert(item.name.to_ascii_lowercase());
                for m in &item.mentions {
                    *own.entry(m).or_default() += 1;
                }
            }
        }
    }
    if kept != was.len() {
        return Err(REMOVED);
    }
    let mut moved = !then.items.iter().map(|&(k, _)| k).eq(now.items.iter().map(key));

    let outputs = outputs(now.star, model);
    if then.outputs != outputs {
        moved = true;
        let mut left: BTreeMap<u64, usize> = BTreeMap::new();
        for &h in &then.outputs {
            *left.entry(h).or_default() += 1;
        }
        for (column, h) in model.columns.iter().zip(&outputs) {
            match left.get_mut(h).filter(|n| **n > 0) {
                Some(n) => *n -= 1,
                None => {
                    reached.insert(column.name.clone());
                    added.insert(column.name.to_ascii_lowercase());
                }
            }
        }
        if left.values().any(|n| *n > 0) {
            return Err(REMOVED);
        }
    }
    for name in &added {
        let mentioned = now.mentions.get(name).copied().unwrap_or(0);
        if mentioned > own.get(name.as_str()).copied().unwrap_or(0) {
            return Err("a new column takes a name the query already reads, which could now mean the new column");
        }
    }

    if reached.is_empty() && !moved {
        return Err("the edit is outside every column");
    }
    // Something changed or moved, so every item that reads a whole row sees it.
    for (name, mentions) in &now.flows {
        if mentions.contains(WHOLE_ROW) {
            reached.insert(name.clone());
        }
    }
    loop {
        let size = reached.len();
        for (name, mentions) in &now.flows {
            if !reached.contains(name) && mentions.iter().any(|m| reached.contains(m)) {
                reached.insert(name.clone());
            }
        }
        if reached.len() == size {
            break;
        }
    }
    if rows.refs.iter().any(|r| r.path.iter().any(|part| reached.contains(&part.value))) {
        return Err("a changed column feeds a filter, join or grouping, which decides every column's rows");
    }
    let columns: BTreeSet<String> =
        model.columns.iter().filter(|c| reached.contains(&c.name)).map(|c| c.name.clone()).collect();
    if columns.is_empty() && !reached.is_empty() {
        return Err("the edit reaches no output column by name");
    }
    Ok(columns)
}

/// A digest read back: see the module docs.
struct Digest {
    frame: u64,
    outputs: Vec<u64>,
    items: Vec<(u64, u64)>,
}

impl Digest {
    fn decode(digest: &str) -> Option<Digest> {
        if digest.is_empty() || !digest.len().is_multiple_of(16) || !digest.is_ascii() {
            return None;
        }
        let words: Vec<u64> = (0..digest.len())
            .step_by(16)
            .map(|i| u64::from_str_radix(&digest[i..i + 16], 16).ok())
            .collect::<Option<_>>()?;
        let [frame, count, rest @ ..] = words.as_slice() else { return None };
        let count = usize::try_from(*count).ok().filter(|n| *n <= rest.len())?;
        let (outputs, items) = rest.split_at(count);
        if !items.len().is_multiple_of(2) {
            return None;
        }
        Some(Digest {
            frame: *frame,
            outputs: outputs.to_vec(),
            items: items.chunks(2).map(|p| (p[0], p[1])).collect(),
        })
    }
}

/// The frame's start: the scheme and the skeleton.
fn skeleton(skeleton: &str) -> DefaultHasher {
    let mut h = DefaultHasher::new();
    SCHEME.hash(&mut h);
    skeleton.hash(&mut h);
    h
}

/// The frame: the skeleton (`h`, from [`skeleton`]), then the sorted dependencies.
///
/// Each string is hashed as `str` hashes it (its bytes, then `0xff`, which UTF-8
/// never holds), so no two lists can run into each other; and no `usize` is hashed,
/// so a digest is the same on every target, `wasm32` included. It is `DefaultHasher`,
/// as every fingerprint is, so a std that changed it would change both; the golden
/// response (`apps/effortmap-web/test/golden`) pins a digest and fails if it moves.
fn frame(mut h: DefaultHasher, model: &Model) -> u64 {
    let mut deps: Vec<&String> = model.depends_on.iter().collect();
    deps.sort();
    deps.dedup();
    for d in deps {
        d.hash(&mut h);
    }
    h.finish()
}

/// The output column names' hashes, in order, when a `*` decides them; else none,
/// since the skeleton and the items already decide them.
fn outputs(star: bool, model: &Model) -> Vec<u64> {
    if !star {
        return Vec::new();
    }
    model.columns.iter().map(|c| hash_str(&c.name)).collect()
}

/// Where an item sits and its name: its SELECT, which of the items there with its
/// name it is, and the name.
fn key(item: &Item) -> u64 {
    let mut h = DefaultHasher::new();
    h.write_u64(item.select as u64);
    h.write_u64(item.occurrence as u64);
    item.name.hash(&mut h);
    h.finish()
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn push_hex(out: &mut String, v: u64) {
    use std::fmt::Write as _;
    let _ = write!(out, "{v:016x}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use freshet_core::{Column, Materialization};

    /// A project that does not say where it runs, as every test here but the folding
    /// one reads it.
    fn digest(sql: &str, model: &Model) -> Result<String, &'static str> {
        super::digest(sql, model, Folding::AsWritten)
    }

    fn changed_columns(before: &str, sql: &str, model: &Model) -> Result<BTreeSet<String>, &'static str> {
        super::changed_columns(before, sql, model, Folding::AsWritten)
    }

    fn model(cols: &[&str], deps: &[&str]) -> Model {
        Model {
            name: "m".into(),
            sql: String::new(),
            materialization: Materialization::Table,
            columns: cols.iter().map(|c| Column::new(*c, Vec::new())).collect(),
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
        }
    }

    fn changed(prev: &str, cur: &str, cols: &[&str]) -> Result<BTreeSet<String>, &'static str> {
        let m = model(cols, &[]);
        changed_columns(&digest(prev, &m)?, cur, &m)
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    const STG: &str = "with source as (select * from raw), \
                       renamed as (select id as order_id, user_id as customer_id, \
                                   amount_cents / 100 as amount, status from source) \
                       select * from renamed";
    const STG_COLS: [&str; 4] = ["order_id", "customer_id", "amount", "status"];

    #[test]
    fn a_single_expression_edit_changes_only_its_column() {
        let edited = STG.replace("/ 100 as", "/ 100.0 as");
        assert_eq!(changed(STG, &edited, &STG_COLS).unwrap(), set(&["amount"]));
    }

    #[test]
    fn the_change_follows_a_column_through_later_ctes() {
        let prev = "with a as (select id, x * 2 as y from t), b as (select id, y + 1 as z from a) select id, z from b";
        let cur = "with a as (select id, x * 3 as y from t), b as (select id, y + 1 as z from a) select id, z from b";
        assert_eq!(changed(prev, cur, &["id", "z"]).unwrap(), set(&["z"]));
    }

    #[test]
    fn a_filter_edit_changes_every_column() {
        let edited = STG.replace("from source)", "from source where status <> 'test')");
        assert!(changed(STG, &edited, &STG_COLS).is_err());
    }

    #[test]
    fn a_changed_column_that_a_later_filter_reads_changes_every_column() {
        let prev = "with a as (select id, x as flag from t) select id from a where flag";
        let cur = "with a as (select id, not x as flag from t) select id from a where flag";
        assert!(changed(prev, cur, &["id"]).is_err());
    }

    #[test]
    fn a_changed_join_key_changes_every_column() {
        let prev = "with a as (select id, k from t) select a.id, u.v from a join u on a.k = u.k";
        let cur = "with a as (select id, k + 1 as k from t) select a.id, u.v from a join u on a.k = u.k";
        assert!(changed(prev, cur, &["id", "v"]).is_err());
    }

    /// The frame is what the old SQL alone could not tell the proof: the dependencies
    /// the model had then.
    #[test]
    fn dependencies_that_moved_change_every_column() {
        let (prev, cur) = ("select id, a + 1 as b from t", "select id, a + 2 as b from t");
        let then = model(&["id", "b"], &["t"]);
        let d = digest(prev, &then).unwrap();
        assert_eq!(changed_columns(&d, cur, &then).unwrap(), set(&["b"]));
        // `t` became a model since: the rows it gives may be new.
        assert!(changed_columns(&d, cur, &model(&["id", "b"], &["t", "u"])).is_err());
    }

    #[test]
    fn items_in_another_order_change_no_column() {
        assert_eq!(
            changed("select id, a + 1 as b from t", "select a + 1 as b, id from t", &["b", "id"]).unwrap(),
            set(&[])
        );
        let prev = "with c as (select id, x as y from t) select id, y from c";
        let cur = "with c as (select x as y, id from t) select id, y from c";
        assert_eq!(changed(prev, cur, &["id", "y"]).unwrap(), set(&[]));
        // Moved and edited: only the edit reaches a column.
        let cur = "with c as (select x * 2 as y, id from t) select id, y from c";
        assert_eq!(changed(prev, cur, &["id", "y"]).unwrap(), set(&["y"]));
        // An item that decides rows is the query's frame, not one of its items, so moving
        // it alone moves nothing the proof compares: it reaches no column, and the proof
        // gives up rather than call the edit a no-op. Moved and edited, the edit is what
        // reaches a column, as for any other item.
        let prev = "select id, explode(tags) as tag from t";
        assert_eq!(
            changed(prev, "select explode(tags) as tag, id from t", &["tag", "id"]),
            Err("the edit is outside every column")
        );
        assert_eq!(
            changed(prev, "select explode(tags) as tag, id + 1 as id from t", &["tag", "id"]).unwrap(),
            set(&["id"])
        );
    }

    #[test]
    fn an_added_item_changes_only_its_own_column() {
        assert_eq!(
            changed("select id, a from t", "select id, a, a * 2 as d from t", &["id", "a", "d"]).unwrap(),
            set(&["d"])
        );
        // Through a `*`, whose outputs the digest keeps.
        let prev = "with c as (select id, a from t) select * from c";
        let cur = "with c as (select id, a, a * 2 as d from t) select * from c";
        let d = digest(prev, &model(&["id", "a"], &[])).unwrap();
        assert_eq!(changed_columns(&d, cur, &model(&["id", "a", "d"], &[])).unwrap(), set(&["d"]));
    }

    /// Where a new column's name is read already, the reference could now mean it: a
    /// SELECT that names its own aliases (Snowflake, Databricks) or a correlated
    /// subquery would pick it up.
    #[test]
    fn a_new_column_named_as_the_query_reads_changes_every_column() {
        let prev = "select id, amount * 2 as total from t";
        let cur = "select id, cents as amount, amount * 2 as total from t";
        assert!(changed(prev, cur, &["id", "amount", "total"]).is_err());
        let prev = "with c as (select id from t) select id from c where exists (select 1 from u where u.k = flag)";
        let cur =
            "with c as (select id, x as flag from t) select id from c where exists (select 1 from u where u.k = flag)";
        assert!(changed(prev, cur, &["id"]).is_err());
        // Its own expression may name it: `currency` is the input column it passes on.
        assert_eq!(
            changed("select id from t", "select id, currency from t", &["id", "currency"]).unwrap(),
            set(&["currency"])
        );
    }

    #[test]
    fn a_removed_or_renamed_item_changes_every_column() {
        assert!(changed("select id, a, b from t", "select id, a from t", &["id", "a"]).is_err());
        assert!(changed("select id, a from t", "select id, a as c from t", &["id", "c"]).is_err());
    }

    /// A `*` over a model or source decides the outputs from that relation's columns,
    /// with the SQL unchanged.
    #[test]
    fn a_star_that_gained_a_column_changes_only_that_column() {
        let sql = "select * from src";
        let d = digest(sql, &model(&["id", "a"], &["src"])).unwrap();
        let now = |cols: &[&str]| changed_columns(&d, sql, &model(cols, &["src"]));
        assert_eq!(now(&["id", "a", "c"]).unwrap(), set(&["c"]));
        assert_eq!(now(&["a", "id"]).unwrap(), set(&[]), "reordered");
        assert!(now(&["id"]).is_err(), "lost a column");
        assert!(now(&["id", "a"]).is_err(), "nothing moved: the change is not one the proof sees");
        let sql = "select s.*, u.c as uc from src s join u on u.k = s.id where c > 0";
        let d = digest(sql, &model(&["id", "a", "uc"], &["src", "u"])).unwrap();
        assert!(changed_columns(&d, sql, &model(&["id", "a", "c", "uc"], &["src", "u"])).is_err(), "c is read");
    }

    /// Folded as the project's warehouse folds, a respelling is no edit, and a name
    /// that folding keeps apart is a name of its own.
    #[test]
    fn names_are_compared_as_the_warehouse_reads_them() {
        let pg = Folding::Lower;
        let then = model(&["id", "b"], &["t"]);
        let d = super::digest("select id, a + 1 as b from t", &then, pg).unwrap();
        let now = |sql: &str, cols: &[&str]| super::changed_columns(&d, sql, &model(cols, &["t"]), pg);
        assert_eq!(now(r#"SELECT "id", A + 2 AS B FROM T"#, &["id", "b"]).unwrap(), set(&["b"]));
        // A respelling alone is the same digest: no edit for the proof to read.
        assert_eq!(super::digest(r#"select ID, "a" + 1 as "b" from "t""#, &then, pg).unwrap(), d);
        // `"B"` is not `b` to PostgreSQL: the column was renamed.
        assert!(now(r#"select id, a + 1 as "B" from t"#, &["id", "B"]).is_err());
        // Read as written, a respelled name is a renamed one.
        let written = digest("select id, a + 1 as b from t", &then).unwrap();
        assert!(changed_columns(&written, "select ID, a + 2 as b from t", &model(&["ID", "b"], &["t"])).is_err());
        // A digest made before the warehouse was declared still proves a folded edit.
        assert_eq!(super::changed_columns(&written, "select ID, A + 2 AS B from T", &then, pg).unwrap(), set(&["b"]));

        // A quoted name that unquoted would read as an expression stays a name: the
        // column `"a + b"` becoming the sum `a + b` changes `x`.
        let then = model(&["x", "y"], &["t"]);
        let d = super::digest(r#"select "a + b" as x, c as y from t"#, &then, pg).unwrap();
        assert_eq!(
            super::changed_columns(&d, "select a + b as x, c + 1 as y from t", &then, pg).unwrap(),
            set(&["x", "y"])
        );
    }

    /// A whole row holds every column of its relation and names none: any change, a
    /// move included, reaches it.
    #[test]
    fn an_item_that_reads_a_whole_row_is_reached_by_any_change() {
        for j in ["to_json(a)", "row_to_json(a.*)", "(select * from a limit 1)", "hash(*)"] {
            let prev = format!("with a as (select id, x * 2 as y from t) select id, y, {j} as j from a");
            let cur = prev.replace("x * 2", "x * 3");
            assert_eq!(changed(&prev, &cur, &["id", "y", "j"]).unwrap(), set(&["y", "j"]), "{j}");
        }
        let prev = "with a as (select id, y from t) select id, to_json(a) as j from a";
        let cur = "with a as (select y, id from t) select id, to_json(a) as j from a";
        assert_eq!(changed(prev, cur, &["id", "j"]).unwrap(), set(&["j"]));
        // `count(*)` counts rows and reads no value.
        let prev = "with a as (select id, x * 2 as y from t) select id, y, count(*) over () as n from a";
        assert_eq!(changed(prev, &prev.replace("x * 2", "x * 3"), &["id", "y", "n"]).unwrap(), set(&["y"]));
    }

    #[test]
    fn a_whole_row_that_decides_rows_changes_every_column() {
        for filter in ["where a is not null", "where (id, 1) in (select * from a)", "where to_json(a)::text <> ''"] {
            let prev = format!("with a as (select id, x * 2 as y from t) select id, y from a {filter}");
            let cur = prev.replace("x * 2", "x * 3");
            assert!(changed(&prev, &cur, &["id", "y"]).is_err(), "{filter}");
        }
        // `EXISTS` asks only whether there is a row.
        let prev = "with a as (select id, x * 2 as y from t) select id, y from a where exists (select * from u where u.k = a.id)";
        assert_eq!(changed(prev, &prev.replace("x * 2", "x * 3"), &["id", "y"]).unwrap(), set(&["y"]));
    }

    #[test]
    fn a_digest_from_elsewhere_or_damaged_changes_every_column() {
        let m = model(&["id", "b"], &[]);
        let cur = "select id, a + 2 as b from t";
        for bad in ["", "xyz", "0123456789abcdef0", "0123456789abcdeg", "é123456789abcdef"] {
            assert!(changed_columns(bad, cur, &m).is_err(), "{bad:?}");
        }
        // Well formed, but not this model's: its frame matches nothing.
        assert!(changed_columns("0123456789abcdef0000000000000000", cur, &m).is_err());
        // More output names than it holds, or half an item.
        assert!(changed_columns("0123456789abcdef0000000000000009", cur, &m).is_err());
        let good = digest("select id, a + 1 as b from t", &m).unwrap();
        assert!(changed_columns(&good[..good.len() - 16], cur, &m).is_err());
        // An item recorded twice.
        let twice = format!("{good}{}", &good[good.len() - 32..]);
        assert!(changed_columns(&twice, cur, &m).is_err());
    }

    #[test]
    fn a_query_the_proof_does_not_read_has_no_digest() {
        let m = model(&["a"], &[]);
        assert_eq!(digest("select a from t union all select a from u", &m), Err(SET_OPERATION));
        assert_eq!(digest("selec a from t", &m), Err(UNPARSED));
        assert_eq!(digest("select a from t; select a from u", &m), Err(UNPARSED));
    }

    /// A daemon keeps the SQL half across plans and finishes it for the model as it is.
    #[test]
    fn a_shape_kept_from_a_parse_digests_as_the_sql_does() {
        let sql = "select id, a + 1 as b from t";
        let shape = SqlShape::of_query(&sqlscan::parse_query(sql).unwrap()).unwrap();
        for m in [model(&["id", "b"], &["t"]), model(&["id", "c"], &[])] {
            assert_eq!(shape.digest(&m), digest(sql, &m).unwrap());
        }
        assert_ne!(shape.digest(&model(&["id", "b"], &["t"])), shape.digest(&model(&["id", "c"], &[])));
    }

    #[test]
    fn a_digest_is_sixteen_hex_digits_per_value_frame_first() {
        let d = digest("select id, a + 1 as b, count(*) over () as n from t", &model(&["id", "b", "n"], &[])).unwrap();
        assert!(d.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{d}");
        // Frame, no output names (no `*`), and a pair per item.
        assert_eq!(d.len(), 16 * (2 + 2 * 3));
        let decoded = Digest::decode(&d).unwrap();
        assert!(decoded.outputs.is_empty());
        assert_eq!(decoded.items.len(), 3);
        // With a `*`, the output names follow the frame and their count.
        let d = digest("select *, a + 1 as b from t", &model(&["id", "a", "b"], &[])).unwrap();
        assert_eq!(d.len(), 16 * (2 + 3 + 2));
        assert_eq!(&d[16..32], "0000000000000003");
    }
}
