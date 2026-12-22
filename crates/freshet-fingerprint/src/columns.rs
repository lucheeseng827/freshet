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
//!   reference to its name would now find another column; unless it is *renamed*, see
//!   below;
//! - items in another order reach nothing by moving, since a SELECT's order is read by
//!   position only where the proof gives up anyway (`GROUP BY 1`, a set operation, a
//!   whole row) or names the items by it (a column list, below). What reads the model by
//!   position is told its columns moved ([`Reach::reordered`]); and where the body's
//!   SELECT keeps an item in the skeleton (`explode(tags) as tag`, or a column its
//!   GROUP BY names) beside one it compares, it is told so on every edit, since moving
//!   the compared item past the kept one shows in neither.
//!
//! Where a `*` decides the output columns, the digest also keeps them, so a column the
//! `*` gained (its source grew) reaches itself, under the same rule as a new item, and
//! one it lost gives up. A change then flows, by name, through every item that
//! mentions it, and an item that reads a whole row (`to_json(r)`) is reached by any
//! change at all. The proof also gives up when a reached name decides rows (a filter,
//! join or grouping, or what an item that makes rows reads: `explode(tags)` gives each
//! row as many rows as `tags` holds), when a whole row is read outside an item, and when
//! the query uses anything whose row semantics the scan does not model. Following by name only
//! over-approximates: an unrelated item that mentions a same-named column counts as
//! reached.
//!
//! ## A column list
//!
//! A column list over a CTE or a derived table (`from (…) as t(id, a, b)`) renames the
//! items of the SELECT under it by position, as freshet-sql's lineage reads it: what
//! reads `t` sees the list's names. So the proof names each such item by the list, and
//! an edit to the third item reaches `b`; two items swapped under the list change the
//! values of both names. The SELECT's own clauses name its items as they name
//! themselves, so each item flows under both names: one reached reaches the other, and
//! a GROUP BY naming it decides rows as without the list. A list is read only where
//! it maps by position: over one SELECT, with no `*`, and no longer than its items (a
//! shorter one renames the first). Any other list, and one over a table, is a
//! construct the proof does not model.
//!
//! ## A renamed column
//!
//! A gone item whose expression one new item in the same SELECT has, under a name the
//! digest's key for it reads back to, is that item renamed: its values are as they were,
//! so it reaches nothing, and [`reach`] says it was renamed. The old name is read back
//! from what the new item passes on (`amount_cents as amount` was `amount_cents`), from
//! the names the digest keeps (below), or from names a caller knows the model's columns
//! had. A rename is only read in a query
//! with one value-producing SELECT and no `*`, whose items are its output: the new name
//! must be an output column, the old one must not be, and the query may name the new one
//! nowhere else, nor the old one, unless the item is that input column, unqualified (a
//! reference to it elsewhere then reads the column, as it did; `p.a` may be a struct
//! field, and a reference to `a` could find the output column). Whether what reads the model can
//! follow the rename is for the caller to say: [`changed_columns`] gives up on one.
//!
//! ## The digest
//!
//! The proof reads five things of the old version, so that is all a [`digest`] keeps:
//! a hash of its frame (marked where a column list names an item, see [`POSITIONAL`]);
//! its output column names when a `*` decides them; per comparable item, a hash of where
//! it sits and its name and a hash of its expression, in the skeleton's walk order; and,
//! where a rename can be read, the names it cannot read back from the query that
//! replaces it: each item's whose name is not the column it passes on (`a + 1 as b`,
//! `a as b`). It is 16 hex digits per value: the frame, how many output names follow,
//! those names, then the items' pairs; then `#` and, for each kept name, its length in
//! bytes, `:` and the name (`…#1:b1:n`, or `…#` with none). Opaque to whatever stores
//! it. A digest written before 0.5 has no `#`: it reads as one that keeps no names,
//! and [`keeps_names`] tells a caller to make it again rather than carry it. A release
//! before 0.5 reads one written since as one it cannot decode. Every way a digest can mislead only widens: one
//! that does not decode, from another scheme, or a frame that does not match. Each means
//! every column, and a kept name is only ever a candidate an item's key must match. A real
//! edit that the hashes fail to see would need two different names or expressions to
//! share a 64-bit hash.

use std::collections::{BTreeMap, BTreeSet};

use freshet_core::{Model, Project};
use freshet_sql::{Reading, SetReturning};
use freshet_state::FingerprintHasher;
use sqlparser::ast::Query;

use crate::sqlscan::{self, Item, WHOLE_ROW};

/// Folded into every frame. Bumped whenever what a digest hashes changes, so a digest
/// from another version never matches: that costs one plan with every column, never a
/// wrong one. 2: items matched by where they sit and their name, and the outputs a `*`
/// decides.
const SCHEME: u8 = 2;

/// Hashed into the frame, before the skeleton, of a query in which a column list over a
/// CTE or a derived table names an item otherwise than it names itself
/// ([`sqlscan::Shape::positional`]). Releases before 0.5 named such an item by its own
/// name, so a digest they made could pair an item with one the list now names alike;
/// this never matches one. A skeleton is a query's text, so it is never this string, and
/// every string is hashed with an end no text has: no other frame starts as this one
/// does. A query no list renames hashes as it did, so its digests from before still read.
const POSITIONAL: &str = "items named by a column list";

const UNPARSED: &str = "its SQL could not be parsed";
const SET_OPERATION: &str = "the query uses a set operation, which Freshet compares as a whole";
const UNREAD: &str = "its last version was recorded in a form this freshet does not read";
const REMOVED: &str = "a column was removed or renamed, and a reference to its old name could now mean another column";

/// What [`changed_columns`] reads of a model's last version: see the module docs.
///
/// `sql` is the model's SQL, read as `reading` reads it (as the project's build read
/// it: its warehouse's reading of identifiers, and the functions it declares
/// set-returning); `model` gives its output columns and dependencies. An error says
/// why no digest can be made, and so why a later edit to this version will count every
/// column as changed.
pub fn digest(sql: &str, model: &Model, reading: &Reading) -> Result<String, &'static str> {
    Ok(SqlShape::of_sql(sql, reading)?.digest(model))
}

/// The half of a [`digest`] that depends on the SQL alone, as [`crate::SqlHash`] is
/// of a fingerprint: everything but the model's output columns and dependencies,
/// which [`SqlShape::digest`] adds. A caller that has parsed the query already, or
/// keeps a model's shape while its SQL does not change, makes a digest without
/// parsing.
#[derive(Clone, Debug)]
pub struct SqlShape {
    /// The frame's hash so far: the scheme and the skeleton.
    frame: FingerprintHasher,
    /// Whether a `*` decides the output columns, which the digest then keeps.
    star: bool,
    /// Per comparable item: where it sits and its name, and its expression.
    items: Vec<(u64, u64)>,
    /// The names a rename could not be read back from: see the module docs.
    names: Vec<String>,
}

impl SqlShape {
    /// The shape of `query`, the single statement a model's SQL parses to (with its
    /// identifiers folded as the build folded them), or why the proof does not read
    /// it. `rows` are the functions that make rows, as the build's reading has them
    /// ([`SetReturning::of`]).
    pub fn of_query(query: &Query, rows: &SetReturning) -> Result<SqlShape, &'static str> {
        let shape = sqlscan::shape(query, rows).ok_or(SET_OPERATION)?;
        // Where a rename can be read ([`renames`]): an item that passes on a column under
        // its own name is read back from the item that replaces it.
        let reads_renames = shape.selects == 1 && !shape.star;
        let mut names: Vec<String> = Vec::new();
        for item in shape.items.iter().filter(|_| reads_renames) {
            if item.passes.as_deref() != Some(item.name.as_str()) && !names.contains(&item.name) {
                names.push(item.name.clone());
            }
        }
        Ok(SqlShape {
            frame: skeleton(&shape),
            star: shape.star,
            items: shape.items.iter().map(|i| (key(i), hash_str(&i.expr))).collect(),
            names,
        })
    }

    /// The shape of `sql`, read as `reading` reads it, or why the proof does not read
    /// it.
    pub fn of_sql(sql: &str, reading: &Reading) -> Result<SqlShape, &'static str> {
        let query = sqlscan::parse_folded(sql, reading.folding).ok_or(UNPARSED)?;
        SqlShape::of_query(&query, &SetReturning::of(reading))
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
        out.push('#');
        for name in &self.names {
            use std::fmt::Write as _;
            let _ = write!(out, "{}:{name}", name.len());
        }
        out
    }
}

/// Whether `digest` was written by a release that keeps its items' names (0.5 and
/// later), whatever it keeps. One written before is still read, as a digest that keeps
/// none, but a caller that carries an unchanged model's shape forward should make it
/// again instead, once: a state planned over an older one is then the state planned
/// afresh.
pub fn keeps_names(digest: &str) -> bool {
    digest.contains('#')
}

/// The output columns of `model` (whose SQL is now `sql`, read as `reading` reads it)
/// that an edit since the version `before` digests can reach, or
/// why that cannot be proven. Empty when the edit only moved columns: the model itself
/// still rebuilds, since its columns' order is part of its relation, but no column's
/// values changed. A model that reads it by position reads other columns all the same:
/// [`reach`] says when columns moved, and [`read_by_position`] whether anything cares.
///
/// A digest made with no folding and an edit read with one compare soundly: folding
/// spells a name the way an unfolded query could, so equal spellings mean equal names
/// whichever side was folded. Declaring a warehouse costs at most one plan in which a
/// respelled model counts every column. So does declaring a function set-returning, or
/// no longer: an item that calls it moves into the skeleton or out of it, so the
/// frames differ and every column counts.
pub fn changed_columns(
    before: &str,
    sql: &str,
    model: &Model,
    reading: &Reading,
) -> Result<BTreeSet<String>, &'static str> {
    let reach = reach(before, sql, model, reading, &[])?;
    if !reach.renamed.is_empty() {
        return Err(REMOVED);
    }
    Ok(reach.columns)
}

/// What an edit reaches: see [`reach`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    /// The output columns whose values the edit can change.
    pub columns: BTreeSet<String>,
    /// Output columns the edit only renamed: each one's name now, and the name it had.
    /// Their values are as they were, so they are not in `columns`, but whatever named
    /// one by its old name no longer reads it.
    pub renamed: BTreeMap<String, String>,
    /// Columns kept (or renamed) may be at other positions: in another order, or after
    /// a new column; or, where the body's SELECT keeps an item in the skeleton beside
    /// one it compares, wherever the edit put them, which the digest cannot tell. Their
    /// values are as they were, so they are not in `columns`, but a model that reads
    /// this one by position ([`read_by_position`]) now reads other columns where it
    /// read them.
    pub reordered: bool,
}

/// The models that read `model` in `project` and could read its columns by position,
/// so that moving them changes what they read: each gives a relation a column list
/// (`from stg as s(x, y)`), selects a `*`, reads a whole row (a `*` in a subquery that
/// is compared or returns a value, `(a, b) in (select * from stg)`, is one; what
/// `EXISTS` asks of is not), or has a query the scan does not read (a set operation, or
/// SQL that does not parse). Each is read as `reading` reads it.
pub fn read_by_position(project: &Project, model: &str, reading: &Reading) -> BTreeSet<String> {
    use sqlparser::ast::{TableFactor, Visit, Visitor};
    use std::ops::ControlFlow;

    struct ColumnLists(bool);
    impl Visitor for ColumnLists {
        type Break = ();
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            self.0 |= sqlscan::alias_of(factor).is_some_and(|a| !a.columns.is_empty());
            ControlFlow::Continue(())
        }
    }

    let rows = SetReturning::of(reading);
    let by_position = |name: &String| {
        let Some(query) = project.get(name).and_then(|m| sqlscan::parse_folded(&m.sql, reading.folding)) else {
            return true;
        };
        let Some(shape) = sqlscan::shape(&query, &rows) else { return true };
        let mut lists = ColumnLists(false);
        let _ = query.visit(&mut lists);
        lists.0
            || shape.star
            || shape.whole_rows_elsewhere
            || shape.flows.iter().any(|(_, names)| names.contains(WHOLE_ROW))
    };
    project.downstream_of(model).filter(|name| by_position(name)).cloned().collect()
}

/// [`changed_columns`], reading a renamed column as one (see the module docs) rather
/// than giving up on it. `names` are names the model's output columns may have had,
/// besides what its items pass on and the names `before` keeps: the columns of its last
/// version, when the caller knows them.
pub fn reach(before: &str, sql: &str, model: &Model, reading: &Reading, names: &[&str]) -> Result<Reach, &'static str> {
    let then = Digest::decode(before).ok_or(UNREAD)?;
    let query = sqlscan::parse_folded(sql, reading.folding).ok_or(UNPARSED)?;
    // Only the references are read here, so no CTE needs treating as inlined.
    let rows = sqlscan::scan_rows_for_proof(&query);
    if rows.opaque.is_some() {
        return Err("the query uses a construct whose row semantics Freshet does not model");
    }
    let now = sqlscan::shape(&query, &SetReturning::of(reading)).ok_or(SET_OPERATION)?;
    if then.frame != frame(skeleton(&now), model) {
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
    let mut fresh: Vec<&Item> = Vec::new();
    for item in &now.items {
        match was.get(&key(item)) {
            Some(&expr) => {
                kept += 1;
                if expr != hash_str(&item.expr) {
                    reached.insert(item.name.clone());
                }
            }
            None => fresh.push(item),
        }
    }
    let names: Vec<&str> = names.iter().copied().chain(then.names.iter().map(String::as_str)).collect();
    let (renamed, paired) =
        if kept == was.len() { Default::default() } else { renames(&then, &now, &fresh, model, &names)? };
    for item in fresh {
        if !renamed.contains_key(&item.name) {
            reached.insert(item.name.clone());
        }
        added.insert(item.name.to_ascii_lowercase());
        for m in &item.mentions {
            *own.entry(m).or_default() += 1;
        }
    }
    let mut moved = !then.items.iter().map(|&(k, _)| k).eq(now.items.iter().map(key));
    // Each item now as `then` had it, a renamed one under the key it had; `None` if new.
    let had: Vec<Option<u64>> = now
        .items
        .iter()
        .map(key)
        .map(|k| if was.contains_key(&k) { Some(k) } else { paired.get(&k).copied() })
        .collect();
    // A new item followed in its SELECT by one that was there (kept, renamed, or left in
    // the skeleton) moves that one along, as kept items in another order move.
    let ahead = now.items.iter().zip(&had).enumerate().any(|(i, (item, was))| {
        let new_after =
            now.items[i + 1..].iter().zip(&had[i + 1..]).filter(|(l, w)| w.is_none() && l.select == item.select);
        was.is_none() && item.after > new_after.count()
    });
    let mut reordered = ahead || !then.items.iter().map(|&(k, _)| k).eq(had.iter().flatten().copied());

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
        // Kept columns stay where they were only if new ones all come after them.
        reordered |= !outputs.starts_with(&then.outputs);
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
    if now.makes_rows_from.iter().any(|name| name == WHOLE_ROW || reached.contains(name)) {
        return Err("a changed column feeds a function that makes rows, which decides every column's rows");
    }
    // A compared item moved past a kept one moves the columns, and the digest keeps no
    // position, so the kept item's neighbours may sit anywhere now.
    reordered |= now.kept_beside;
    let columns: BTreeSet<String> =
        model.columns.iter().filter(|c| reached.contains(&c.name)).map(|c| c.name.clone()).collect();
    if columns.is_empty() && !reached.is_empty() {
        return Err("the edit reaches no output column by name");
    }
    Ok(Reach { columns, renamed, reordered })
}

/// Each item of `then` that `now` no longer has, read as one of the `fresh` items
/// renamed (its name now, and the name it had; and its key now, and the key it had),
/// or [`REMOVED`] when one cannot be: see the module docs.
#[allow(clippy::type_complexity)]
fn renames(
    then: &Digest,
    now: &sqlscan::Shape,
    fresh: &[&Item],
    model: &Model,
    names: &[&str],
) -> Result<(BTreeMap<String, String>, BTreeMap<u64, u64>), &'static str> {
    if now.selects != 1 || now.star {
        return Err(REMOVED);
    }
    let keys: BTreeSet<u64> = now.items.iter().map(key).collect();
    let outputs: BTreeSet<&str> = model.columns.iter().map(|c| c.name.as_str()).collect();
    let mut renamed: BTreeMap<String, String> = BTreeMap::new();
    let mut paired: BTreeMap<u64, u64> = BTreeMap::new();
    for &(gone, expr) in then.items.iter().filter(|(k, _)| !keys.contains(k)) {
        // Each new item it could be, by its index in `fresh`, and the name it had.
        let mut found: BTreeSet<(usize, &str)> = BTreeSet::new();
        for (i, item) in fresh.iter().enumerate().filter(|(_, item)| hash_str(&item.expr) == expr) {
            for name in item.passes.iter().map(String::as_str).chain(names.iter().copied()) {
                if (0..then.items.len()).any(|occurrence| key_of(item.select, occurrence, name) == gone) {
                    found.insert((i, name));
                }
            }
        }
        let [(i, old)] = found.into_iter().collect::<Vec<_>>()[..] else { return Err(REMOVED) };
        let (item, new) = (fresh[i], fresh[i].name.as_str());
        let lower = old.to_ascii_lowercase();
        // Only an item that is the old column, unqualified, reads what a reference to it
        // elsewhere reads; `payload.amount_cents` may be a struct field, and was the output
        // column a reference could find before.
        let named_elsewhere = item.expr != old
            && now.mentions.get(&lower).copied().unwrap_or(0) > item.mentions.iter().filter(|m| **m == lower).count();
        if new == old
            || !outputs.contains(new)
            || outputs.contains(old)
            || named_elsewhere
            || renamed.insert(new.to_string(), old.to_string()).is_some()
        {
            return Err(REMOVED);
        }
        paired.insert(key(item), gone);
    }
    Ok((renamed, paired))
}

/// A digest read back: see the module docs.
struct Digest {
    frame: u64,
    outputs: Vec<u64>,
    items: Vec<(u64, u64)>,
    names: Vec<String>,
}

impl Digest {
    fn decode(digest: &str) -> Option<Digest> {
        let (digest, mut rest) = digest.split_once('#').unwrap_or((digest, ""));
        let mut names = Vec::new();
        while !rest.is_empty() {
            let (len, tail) = rest.split_once(':')?;
            if len.is_empty() || !len.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let len: usize = len.parse().ok()?;
            let name = tail.get(..len).filter(|n| !n.is_empty())?;
            names.push(name.to_string());
            rest = &tail[len..];
        }
        if !rest.is_empty() || digest.is_empty() || !digest.len().is_multiple_of(16) || !digest.is_ascii() {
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
            names,
        })
    }
}

/// The frame's start: the scheme, [`POSITIONAL`] where a column list names items, and
/// the skeleton.
fn skeleton(shape: &sqlscan::Shape) -> FingerprintHasher {
    let mut h = FingerprintHasher::new();
    h.write_u8(SCHEME);
    if shape.positional {
        h.write_str(POSITIONAL);
    }
    h.write_str(&shape.skeleton);
    h
}

/// The frame: the skeleton (`h`, from [`skeleton`]), then the sorted dependencies.
///
/// Each string is its bytes, then `0xff`, which UTF-8 never holds, so no two lists
/// can run into each other; and no `usize` is hashed, so a digest is the same on every
/// target, `wasm32` included. It is a [`FingerprintHasher`] hash, as every fingerprint
/// is, and as frozen: `tests/frozen` pins digests, and so does the golden response
/// (`apps/effortmap-web/test/golden`), which the `wasm32` build is checked against.
fn frame(mut h: FingerprintHasher, model: &Model) -> u64 {
    let mut deps: Vec<&String> = model.depends_on.iter().collect();
    deps.sort();
    deps.dedup();
    for d in deps {
        h.write_str(d);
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
    key_of(item.select, item.occurrence, &item.name)
}

fn key_of(select: usize, occurrence: usize, name: &str) -> u64 {
    let mut h = FingerprintHasher::new();
    h.write_u64(select as u64);
    h.write_u64(occurrence as u64);
    h.write_str(name);
    h.finish()
}

fn hash_str(s: &str) -> u64 {
    let mut h = FingerprintHasher::new();
    h.write_str(s);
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
    use freshet_sql::Folding;

    /// A project that does not say where it runs and declares no function, as every
    /// test here but the folding and declaring ones reads it.
    fn digest(sql: &str, model: &Model) -> Result<String, &'static str> {
        super::digest(sql, model, &Reading::default())
    }

    fn changed_columns(before: &str, sql: &str, model: &Model) -> Result<BTreeSet<String>, &'static str> {
        super::changed_columns(before, sql, model, &Reading::default())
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

    /// A function the project declares set-returning makes rows, as `explode` does: an
    /// edit to the item that calls it is no edit to one column. Undeclared, the proof
    /// reads it as a function of one value.
    #[test]
    fn an_item_calling_a_declared_set_returning_function_decides_rows() {
        let m = model(&["id", "d"], &["t"]);
        let declared = &Reading::default().with_set_returning_functions(["analytics.draw_rows"]);
        let prev = "select id, analytics.draw_rows(x) as d from t";
        let cur = "select id, analytics.draw_rows(x + 1) as d from t";
        let none = &Reading::default();
        let undeclared = super::changed_columns(&super::digest(prev, &m, none).unwrap(), cur, &m, none);
        assert_eq!(undeclared.unwrap(), set(&["d"]));
        let d = super::digest(prev, &m, declared).unwrap();
        assert!(super::changed_columns(&d, cur, &m, declared).is_err(), "every column repeats per row of d");
        // Inside another call, in any case.
        let nested = "select id, coalesce(DRAW_ROWS(x), 0) as d from t";
        let d = super::digest(nested, &m, declared).unwrap();
        assert!(super::changed_columns(&d, &nested.replace("0)", "1)"), &m, declared).is_err());
        // An edit to another item still reaches that item alone.
        let d = super::digest(prev, &m, declared).unwrap();
        let other = "select id + 1 as id, analytics.draw_rows(x) as d from t";
        assert_eq!(super::changed_columns(&d, other, &m, declared).unwrap(), set(&["id"]));
        // Declaring it moves the item into the frame: a digest from before counts every
        // column, and so does one from after once it is no longer declared.
        let before = super::digest(prev, &m, none).unwrap();
        assert!(super::changed_columns(&before, other, &m, declared).is_err());
        let after = super::digest(prev, &m, declared).unwrap();
        assert!(super::changed_columns(&after, other, &m, none).is_err());
    }

    /// An item that makes rows gives each input row as many as its argument holds, so
    /// a change to what it reads changes how many rows every column has, though the
    /// item's own text is as it was.
    #[test]
    fn a_change_to_what_an_item_that_makes_rows_reads_changes_every_column() {
        let m = model(&["id", "d"], &["raw"]);
        let declared = &Reading::default().with_set_returning_functions(["analytics.draw_rows"]);
        let prev = "with c as (select id, n + 1 as k from raw) select id, analytics.draw_rows(k) as d from c";
        let d = super::digest(prev, &m, declared).unwrap();
        let cur = prev.replace("n + 1", "n + 2");
        assert_eq!(
            super::changed_columns(&d, &cur, &m, declared),
            Err("a changed column feeds a function that makes rows, which decides every column's rows")
        );
        // A built-in one, the same.
        let prev = "with c as (select id, tags as k from raw) select id, explode(k) as d from c";
        let cur = prev.replace("tags as k", "other as k");
        assert!(changed(prev, &cur, &["id", "d"]).is_err());
        // An edit it does not read reaches its own column.
        let prev = "with c as (select id, n + 1 as k, tags from raw) select id, k, explode(tags) as d from c";
        let cur = prev.replace("n + 1", "n + 2");
        assert_eq!(changed(prev, &cur, &["id", "k", "d"]).unwrap(), set(&["k"]));
    }

    /// The digest keeps where each compared item sits among the compared ones, not among
    /// those the skeleton keeps: moving one past a kept item shows in neither, so what
    /// reads the model by position is told its columns may have moved.
    #[test]
    fn a_column_that_may_have_moved_past_a_kept_one_reads_as_reordered() {
        let declared = &Reading::default().with_set_returning_functions(["analytics.draw_rows"]);
        let reach_of = |prev: &str, prev_cols: &[&str], cur: &str, cols: &[&str], reading: &Reading| {
            let before = super::digest(prev, &model(prev_cols, &[]), reading).unwrap();
            reach(&before, cur, &model(cols, &[]), reading, &[]).unwrap()
        };
        for (prev, prev_cols, cur, cols, reading, edited) in [
            (
                "select id, analytics.draw_rows(n) as d from raw",
                &["id", "d"],
                "select analytics.draw_rows(n) as d, id + 1 as id from raw",
                &["d", "id"],
                declared,
                "id",
            ),
            (
                "select k, sum(x) as total from raw group by k",
                &["k", "total"],
                "select sum(x * 2) as total, k from raw group by k",
                &["total", "k"],
                &Reading::default(),
                "total",
            ),
            (
                "select id, k from raw where k > 0",
                &["id", "k"],
                "select k, id + 1 as id from raw where k > 0",
                &["k", "id"],
                &Reading::default(),
                "id",
            ),
        ] {
            let r = reach_of(prev, prev_cols, cur, cols, reading);
            assert_eq!((r.columns, r.reordered), (set(&[edited]), true), "{cur}");
        }
        // Where the body's SELECT compares every item, an edit in place moves nothing.
        let (prev, cur) = ("select id, a + 1 as b from t", "select id, a + 2 as b from t");
        let r = reach_of(prev, &["id", "b"], cur, &["id", "b"], &Reading::default());
        assert_eq!((r.columns, r.reordered), (set(&["b"]), false));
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

    /// [`reach`] of `prev` edited to `cur`, `cols` the output columns of both and `names`
    /// what the caller knows the columns were called.
    fn reached(
        prev: &str,
        prev_cols: &[&str],
        cur: &str,
        cols: &[&str],
        names: &[&str],
    ) -> Result<Reach, &'static str> {
        let before = digest(prev, &model(prev_cols, &[]))?;
        reach(&before, cur, &model(cols, &[]), &Reading::default(), names)
    }

    fn renamed(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(now, then)| (now.to_string(), then.to_string())).collect()
    }

    /// A column passed on under another name holds what it held: renamed, reaching
    /// nothing. Its old name is read back from what it passes on, wherever it sits and
    /// however it is qualified; a reference to the input column elsewhere still reads it.
    #[test]
    fn a_column_passed_on_under_a_new_name_is_renamed() {
        let r =
            reached("select id, a, b from t", &["id", "a", "b"], "select id, a as c, b from t", &["id", "c", "b"], &[]);
        assert_eq!(r.unwrap(), Reach { columns: set(&[]), renamed: renamed(&[("c", "a")]), reordered: false });

        let (prev, cur) = ("select t.id, t.a, b + 1 as b from t", "select t.id, t.a as c, b + 1 as b from t");
        let r = reached(prev, &["id", "a", "b"], cur, &["id", "c", "b"], &[]).unwrap();
        assert_eq!(r.renamed, renamed(&[("c", "a")]));

        // Renamed and another column edited: that one is reached.
        let r = reached(
            "select id, a, b from t",
            &["id", "a", "b"],
            "select id, a as c, b * 2 as b from t",
            &["id", "c", "b"],
            &[],
        );
        assert_eq!(r.unwrap(), Reach { columns: set(&["b"]), renamed: renamed(&[("c", "a")]), reordered: false });

        // The input column read elsewhere is the input column still.
        let r = reached(
            "select id, a, a * 2 as d from t",
            &["id", "a", "d"],
            "select id, a as c, a * 2 as d from t",
            &["id", "c", "d"],
            &[],
        );
        assert_eq!(r.unwrap().renamed, renamed(&[("c", "a")]));

        // Not a rename where the proof cannot read one, so changed_columns gives up.
        assert!(changed("select id, a from t", "select id, a as c from t", &["id", "c"]).is_err());
    }

    /// Columns kept in another order reach nothing, but say they moved, as do columns
    /// a new one came before; one renamed in place, or added after them, moves none.
    #[test]
    fn columns_in_another_order_say_so() {
        let cols = ["id", "a", "b"];
        let r = reached("select id, a, b from t", &cols, "select id, b, a from t", &["id", "b", "a"], &[]).unwrap();
        assert_eq!((r.columns, r.reordered), (set(&[]), true));
        let r =
            reached("select id, a, b from t", &cols, "select b, a as c, id from t", &["b", "c", "id"], &[]).unwrap();
        assert_eq!((r.renamed.len(), r.reordered), (1, true));
        let r =
            reached("select id, a, b from t", &cols, "select id, a as c, b from t", &["id", "c", "b"], &[]).unwrap();
        assert!(!r.reordered, "renamed in place");
        let r =
            reached("select id, a, b from t", &cols, "select id, a, b, c from t", &["id", "a", "b", "c"], &[]).unwrap();
        assert_eq!((r.columns, r.reordered), (set(&["c"]), false));
        let r =
            reached("select id, a, b from t", &cols, "select id, c, a, b from t", &["id", "c", "a", "b"], &[]).unwrap();
        assert_eq!((r.columns, r.reordered), (set(&["c"]), true), "a and b moved along");
        // Only an item the skeleton keeps (`id`, grouped on) comes after the new one.
        let was = "select count(*) as n, id from t group by id";
        let r = reached(
            was,
            &["n", "id"],
            "select count(*) as n, max(x) as c, id from t group by id",
            &["n", "c", "id"],
            &[],
        );
        assert!(r.unwrap().reordered, "id moved along");
        // A `*` whose columns came in another order, or gained one ahead of them.
        let r = reached("select * from src", &["a", "b"], "select * from src", &["b", "a"], &[]).unwrap();
        assert!(r.reordered);
        let r = reached("select * from src", &["a", "b"], "select * from src", &["c", "a", "b"], &[]).unwrap();
        assert_eq!((r.columns, r.reordered), (set(&["c"]), true));
        let r = reached("select * from src", &["a", "b"], "select * from src", &["a", "b", "c"], &[]).unwrap();
        assert_eq!((r.columns, r.reordered), (set(&["c"]), false));
    }

    /// What reads a model by position, and so reads other columns when they move.
    #[test]
    fn what_reads_a_model_by_position() {
        let reader = |name: &str, sql: &str| Model { name: name.into(), sql: sql.into(), ..model(&["x"], &["stg"]) };
        let project = Project::from_models([
            Model { name: "stg".into(), sql: "select a, b from t".into(), ..model(&["a", "b"], &[]) },
            reader("by_name", "select b as x from stg"),
            reader("listed", "select y as x from stg as s(z, y)"),
            reader("star", "select * from stg"),
            reader("whole", "select to_json(s) as x from stg s"),
            reader("union", "select a as x from stg union all select b from stg"),
            reader("filtered", "select a as x from stg where exists (select * from stg)"),
            reader("in_row", "select a as x from stg where (a, b) in (select * from stg)"),
            reader("scalar", "select (select * from stg where a = 1) as x"),
            reader("deeper", "select a as x from stg where exists (select 1 from (select * from stg) d)"),
        ]);
        let found = read_by_position(&project, "stg", &Reading::default());
        assert_eq!(found, set(&["listed", "star", "whole", "union", "in_row", "scalar", "deeper"]));
    }

    /// A computed column renamed keeps its expression, but its old name is nowhere in the
    /// query: the digest keeps it, and so may a caller that knows the columns it had.
    #[test]
    fn a_computed_column_renamed_is_read_back_from_the_names_it_had() {
        let (prev, cur) = ("select id, a + 1 as b from t", "select id, a + 1 as c from t");
        let was = Reach { columns: set(&[]), renamed: renamed(&[("c", "b")]), reordered: false };
        assert_eq!(reached(prev, &["id", "b"], cur, &["id", "c"], &[]).unwrap(), was);
        // A digest from before 0.5 kept no names: only the caller's read it back.
        let before = digest(prev, &model(&["id", "b"], &[])).unwrap();
        let (before, kept) = before.split_at(before.find('#').unwrap());
        assert_eq!(kept, "#1:b");
        assert!(keeps_names(kept) && !keeps_names(before));
        let then = |names: &[&str]| reach(before, cur, &model(&["id", "c"], &[]), &Reading::default(), names);
        assert_eq!(then(&[]), Err(REMOVED));
        assert_eq!(then(&["id", "b"]).unwrap(), was);
        // Renamed again, from a passed-on column's alias, and in another case.
        let r = reached("select id, a as b from t", &["id", "b"], "select id, a as c from t", &["id", "c"], &[]);
        assert_eq!(r.unwrap(), was);
        // A later item that read the old name read the column, which is gone.
        let (prev, cur) = ("select id, a + 1 as b, b * 2 as d from t", "select id, a + 1 as c, b * 2 as d from t");
        assert!(reached(prev, &["id", "b", "d"], cur, &["id", "c", "d"], &["id", "b", "d"]).is_err());
    }

    /// Each condition the module docs give for reading a rename.
    #[test]
    fn a_rename_the_proof_cannot_read_gives_up() {
        let cases: [(&str, &[&str], &str, &[&str]); 7] = [
            // The expression changed too: a removed column and a new one.
            ("select id, a from t", &["id", "a"], "select id, a + 1 as c from t", &["id", "c"]),
            // The new name is read elsewhere, and could now mean the new column.
            ("select id, a from t where c > 0", &["id", "a"], "select id, a as c from t where c > 0", &["id", "c"]),
            (
                "select id, a, c + 1 as d from t",
                &["id", "a", "d"],
                "select id, a as c, c + 1 as d from t",
                &["id", "c", "d"],
            ),
            // The old name is read elsewhere, and the item passes it on qualified.
            (
                "select id, p.a, a + 1 as d from t p",
                &["id", "a", "d"],
                "select id, p.a as c, a + 1 as d from t p",
                &["id", "c", "d"],
            ),
            // Two new items it could be.
            ("select id, a from t", &["id", "a"], "select id, a as c, a as e from t", &["id", "c", "e"]),
            // In a CTE, whose columns the outer query reads by name.
            (
                "with s as (select id, a from t) select id, a from s",
                &["id", "a"],
                "with s as (select id, a as c from t) select id, c as a from s",
                &["id", "a"],
            ),
            // Under a `*`, whose columns the digest keeps.
            ("select *, a from t", &["id", "a"], "select *, a as c from t", &["id", "c"]),
        ];
        for (prev, prev_cols, cur, cols) in cases {
            assert!(reached(prev, prev_cols, cur, cols, &[]).is_err(), "{cur}");
        }
    }

    /// A column list over a derived table or a CTE renames the items under it by
    /// position, so an edit to one reaches the list's name for it, and moving one moves
    /// which name it has.
    #[test]
    fn a_column_list_names_the_items_under_it_by_position() {
        let cols = ["id", "a", "b"];
        let prev = "select * from (select id, customer_id, amount_cents from raw) as t(id, a, b)";
        let cur = prev.replace("amount_cents from", "amount_cents * 2 from");
        assert_eq!(changed(prev, &cur, &cols).unwrap(), set(&["b"]));
        // Read by name outside it: `t.b`.
        let prev = "select t.id, t.a, t.b from (select id, customer_id, amount_cents from raw) as t(id, a, b)";
        let cur = prev.replace("amount_cents from", "amount_cents * 2 from");
        assert_eq!(changed(prev, &cur, &cols).unwrap(), set(&["b"]));
        // Two items swapped under the list swap the values of two columns.
        let cur = prev.replace("customer_id, amount_cents", "amount_cents, customer_id");
        assert_eq!(changed(prev, &cur, &cols).unwrap(), set(&["a", "b"]));
        // A list shorter than the items names the first; the rest keep their names.
        let prev = "select * from (select id, customer_id, amount_cents from raw) as t(id, a)";
        let cur = prev.replace("amount_cents from", "amount_cents * 2 as amount_cents from");
        assert_eq!(changed(prev, &cur, &["id", "a", "amount_cents"]).unwrap(), set(&["amount_cents"]));
        // A CTE's, the same.
        let prev = "with c (id, x) as (select id, amount from raw) select id, x from c";
        let cur = prev.replace("amount from", "amount * 2 from");
        assert_eq!(changed(prev, &cur, &["id", "x"]).unwrap(), set(&["x"]));
    }

    /// Under a list, a SELECT's own clauses still name its items by their own names: an
    /// edit reaching an item its GROUP BY names reaches every column's rows. A list the
    /// text cannot map, over a `*`, is not read at all.
    #[test]
    fn a_column_list_leaves_what_decides_rows_as_it_was() {
        let prev = "with c as (select id, k + 1 as x from raw) \
                    select * from (select x as a, count(*) as n from c group by a) as s(p, q)";
        let cur = prev.replace("k + 1", "k + 2");
        assert_eq!(
            changed(prev, &cur, &["p", "q"]),
            Err("a changed column feeds a filter, join or grouping, which decides every column's rows")
        );
        // Outside it, a filter on the list's name.
        let prev = "select t.id from (select id, amount from raw) as t(id, b) where t.b > 0";
        let cur = prev.replace("amount from", "amount * 2 from");
        assert!(changed(prev, &cur, &["id"]).is_err());
        // A lateral alias read under its own name follows the item it names.
        let prev = "select * from (select id, amount as a, a + 1 as c from raw) as t(id, x, y)";
        let cur = prev.replace("amount as a", "amount * 2 as a");
        assert_eq!(changed(prev, &cur, &["id", "x", "y"]).unwrap(), set(&["x", "y"]));
        let prev = "select * from (select * from raw) as t(id, b)";
        assert_eq!(
            changed(prev, "select * from (select *, 1 as one from raw) as t(id, b)", &["id", "b", "amount", "one"]),
            Err("the query uses a construct whose row semantics Freshet does not model")
        );
    }

    /// A release before 0.5 named an item under a list by its own name. Its digest could
    /// pair an item with the one the list now names alike: `b` was `y` under `t(b, a)`,
    /// and its own name `b` had `y`, so a `b` named by the list that now has `y` would
    /// read as unchanged where it moved. Such a digest's frame never matches.
    #[test]
    fn a_digest_that_named_items_under_a_list_by_their_own_names_never_matches() {
        let m = model(&["b", "a"], &["s"]);
        let prev = "select * from (select x as a, y as b from s) as t(b, a)";
        let cur = "select * from (select y as a, y as b from s) as t(b, a)";
        let rows = SetReturning::default();
        let listed = sqlscan::shape(&sqlscan::parse_query(prev).unwrap(), &rows).unwrap();
        assert!(listed.positional);
        let own = sqlscan::shape(&sqlscan::parse_query(&prev.replace(" as t(b, a)", " as t")).unwrap(), &rows);
        let old = SqlShape {
            frame: {
                let mut h = FingerprintHasher::new();
                h.write_u8(SCHEME);
                h.write_str(&listed.skeleton);
                h
            },
            star: listed.star,
            items: own.unwrap().items.iter().map(|i| (key(i), hash_str(&i.expr))).collect(),
            names: Vec::new(),
        };
        assert_eq!(
            super::changed_columns(&old.digest(&m), cur, &m, &Reading::default()).unwrap_err(),
            "the edit changes the query's structure (a FROM, JOIN, WHERE, GROUP BY or CTE) \
             or its dependencies, not just its columns"
        );
        // Read with the list, `b` moved. `a` is reached too: following by name only
        // over-approximates, and the item the list names `b` is `a` to its own SELECT.
        let now = super::changed_columns(&digest(prev, &m).unwrap(), cur, &m, &Reading::default());
        assert_eq!(now.unwrap(), set(&["a", "b"]));
        // A list that names every item as it names itself changes no frame.
        let plain = "select * from (select id, a from s) as t(id, a)";
        assert!(!sqlscan::shape(&sqlscan::parse_query(plain).unwrap(), &rows).unwrap().positional);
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
        let pg = &Reading::new(Folding::Lower);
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
        let shape = SqlShape::of_query(&sqlscan::parse_query(sql).unwrap(), &SetReturning::default()).unwrap();
        for m in [model(&["id", "b"], &["t"]), model(&["id", "c"], &[])] {
            assert_eq!(shape.digest(&m), digest(sql, &m).unwrap());
        }
        assert_ne!(shape.digest(&model(&["id", "b"], &["t"])), shape.digest(&model(&["id", "c"], &[])));
    }

    #[test]
    fn a_digest_is_sixteen_hex_digits_per_value_frame_first() {
        let d = digest("select id, a + 1 as b, count(*) over () as n from t", &model(&["id", "b", "n"], &[])).unwrap();
        // The names a rename could not be read back from follow: `id` passes itself on.
        let (d, names) = d.split_at(d.find('#').unwrap());
        assert_eq!(names, "#1:b1:n");
        assert!(d.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{d}");
        // Frame, no output names (no `*`), and a pair per item.
        assert_eq!(d.len(), 16 * (2 + 2 * 3));
        let decoded = Digest::decode(d).unwrap();
        assert!(decoded.outputs.is_empty());
        assert_eq!(decoded.items.len(), 3);
        // With a `*`, the output names follow the frame and their count.
        let d = digest("select *, a + 1 as b from t", &model(&["id", "a", "b"], &[])).unwrap();
        assert_eq!(d.len(), 16 * (2 + 3 + 2) + 1);
        assert_eq!(&d[16..32], "0000000000000003");
        // Where no rename is read, under a `*` or in a CTE, no names; and none where
        // every item passes on its own column. The `#` says the digest is 0.5's all
        // the same.
        assert!(d.ends_with('#') && keeps_names(&d) && Digest::decode(&d).unwrap().names.is_empty(), "{d}");
        let cte = "with c as (select id, a + 1 as b from t) select id, b from c";
        assert!(digest(cte, &model(&["id", "b"], &[])).unwrap().ends_with('#'));
        assert!(digest("select id, a from t", &model(&["id", "a"], &[])).unwrap().ends_with('#'));
    }

    /// A name is its length in bytes and its text, so any name, quoted, reads back as it
    /// was; a tail that is not names as they are written does not decode.
    #[test]
    fn the_names_a_digest_keeps_read_back_whatever_they_hold() {
        let sql = r#"select id, a + 1 as "x#2:y", a * 2 as "montant_€" from t"#;
        let m = model(&["id", "x#2:y", "montant_€"], &[]);
        let d = digest(sql, &m).unwrap();
        assert!(d.ends_with("#5:x#2:y11:montant_€"), "{d}");
        assert_eq!(Digest::decode(&d).unwrap().names, ["x#2:y", "montant_€"]);
        let cur = r#"select id, a + 1 as "x#2:y", a * 2 as amount from t"#;
        let now = model(&["id", "x#2:y", "amount"], &[]);
        let r = reach(&d, cur, &now, &Reading::default(), &[]).unwrap();
        assert_eq!(r.renamed, renamed(&[("amount", "montant_€")]));
        let hex = &d[..d.find('#').unwrap()];
        let bad_tails =
            ["#1", "#1:", "#:b", "#x:b", "#0:", "#2:b", "#1:bc", "#1:b#", "#1:b1", "#+1:b", "x", "#2:€", "##"];
        for tail in bad_tails {
            let bad = format!("{hex}{tail}");
            assert!(Digest::decode(&bad).is_none(), "{tail}");
            assert_eq!(super::changed_columns(&bad, cur, &now, &Reading::default()), Err(UNREAD), "{tail}");
        }
        for good in ["", "#", "#1:b", "#1:b1:n"] {
            assert!(Digest::decode(&format!("{hex}{good}")).is_some(), "{good}");
        }
    }
}
