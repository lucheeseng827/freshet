//! The column proof's shapes over the pool, as 0.5 writes them: with `ast_v3_pinned.rs`,
//! the proof that a parser upgrade moved nothing a state stores.
//!
//! A state stores a digest of each model's shape (`columns::digest`). It hashes the query
//! as `sqlparser` prints it, its comparable items taken out, and each item as printed. 0.6
//! moves `sqlparser`, which prints otherwise, so 0.6 must print the shapes as 0.52 did
//! (`docs/RELEASE-0.6.md`, item 0b and decision 5). `tests/frozen/shape_pool.json` holds
//! the base queries `tests/ast_v3.rs` builds its pool from, as they stood when the file
//! was written: the fixture's queries, the frozen vectors and the corpus models. For each
//! it holds which of the query's spellings (`variants` below) have a shape, and, under
//! each folding, one digest of their shape digests in order. This test, unchanged, says
//! whether the upgrade moved one.
//!
//! A shape is written two ways: from the SQL, as the CLI, dbt and the embedding facade
//! write it, and from the tree the build hands over (`SqlShape::of_query`), as the daemon
//! writes it. Each pinned spelling's two digests must agree, under each folding.
//!
//! The file never changes, but to add queries: a spelling with a shape must keep its
//! digest. A spelling with none (one 0.52 did not parse, or one the proof does not read,
//! such as a set operation) is left out, since a later release may read it: its state
//! holds no shape, which costs one plan with every column, never a wrong one. `variants`
//! is frozen with the file, as `ast_v3_pinned.rs`'s copy is.
#![cfg(feature = "ast")]

use std::collections::BTreeSet;
use std::path::Path;

use freshet_core::{Column, Materialization, Model};
use freshet_fingerprint::columns::{self, SqlShape};
use freshet_fingerprint::sqlscan;
use freshet_sql::{Folding, Reading, SetReturning};
use freshet_state::FingerprintHasher;
use serde_json::{json, Value};

const PINNED: &str = "tests/frozen/shape_pool.json";

/// How many spellings the file pins under each folding, a spelling two base queries share
/// counted for each. It only ever grows: a smaller number means a pinned query was lost.
const SPELLINGS: usize = 3476;

const FOLDINGS: [Folding; 3] = [Folding::AsWritten, Folding::Lower, Folding::Upper];

fn model(sql: &str) -> Model {
    Model {
        name: "m".into(),
        sql: sql.into(),
        materialization: Materialization::Table,
        columns: vec![Column::new("a", Vec::new())],
        depends_on: vec!["t".into()],
    }
}

/// A query's spellings, as the file was written with them: frozen.
fn variants(sql: &str) -> Vec<String> {
    let mut out = vec![
        sql.to_string(),
        sql.split_whitespace().collect::<Vec<_>>().join("\n    "),
        format!("/* leading */ {sql}\n-- trailing"),
        sql.to_uppercase(),
        sql.to_lowercase(),
    ];
    let lower = sql.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("select ") {
        let len = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.')).unwrap_or(rest.len());
        let word = &sql[7..7 + len];
        if len > 0 && !["distinct", "all", "top"].contains(&&rest[..len]) {
            out.push(format!("select ({word}){}", &sql[7 + len..]));
        }
    }
    out
}

/// `sql`'s shape digest under `folding`, as a state stores it, or why it has none. The
/// digest written from the SQL and the one written from the build's tree must agree.
fn shape(sql: &str, folding: Folding) -> Result<String, &'static str> {
    let reading = Reading::new(folding);
    let m = model(sql);
    let from_sql = columns::digest(sql, &m, &reading);
    let from_tree = sqlscan::parse_folded(sql, folding)
        .ok_or("unparsed")
        .and_then(|q| SqlShape::of_query(&q, &SetReturning::of(&reading)))
        .map(|s| s.digest(&m));
    if let (Ok(a), Ok(b)) = (&from_sql, &from_tree) {
        assert_eq!(a, b, "{folding:?}, the SQL's shape and the tree's differ: {sql}");
    }
    assert_eq!(from_sql.is_ok(), from_tree.is_ok(), "{folding:?}, one path shapes and the other not: {sql}");
    from_sql
}

/// Which of `sql`'s spellings have a shape, as a mask: bit `i` for spelling `i`.
fn shaped(spellings: &[String]) -> u64 {
    spellings
        .iter()
        .enumerate()
        .filter(|(_, s)| shape(s, Folding::AsWritten).is_ok())
        .fold(0, |mask, (i, _)| mask | 1 << i)
}

/// The digest of the spellings in `mask`, under `folding`: their shape digests in order.
/// Panics on a spelling in `mask` that has no shape now.
fn digest(spellings: &[String], mask: u64, folding: Folding) -> String {
    let mut h = FingerprintHasher::new();
    for (i, s) in spellings.iter().enumerate().filter(|(i, _)| mask & 1 << i != 0) {
        match shape(s, folding) {
            Ok(d) => h.write_str(&d),
            Err(why) => panic!("spelling {i} has no shape now ({folding:?}, {why}): {s}"),
        }
    }
    format!("{:016x}", h.finish())
}

#[test]
fn every_pinned_query_keeps_its_shape() {
    let file: Value = serde_json::from_str(include_str!("frozen/shape_pool.json")).expect("JSON");
    let queries = file["queries"].as_array().expect("a list of queries");
    let mut pinned = 0;
    for q in queries {
        let sql = q["sql"].as_str().expect("a query has its SQL");
        let mask = q["shaped"].as_u64().expect("a query has its mask");
        let spellings = variants(sql);
        assert!(mask < 1 << spellings.len(), "a mask past the spellings: {sql}");
        pinned += mask.count_ones() as usize;
        for folding in FOLDINGS {
            let want = q[format!("{folding:?}")].as_str().expect("a digest per folding");
            assert_eq!(digest(&spellings, mask, folding), want, "{folding:?}, a shape moved: {sql}");
        }
    }
    assert_eq!(pinned, SPELLINGS, "the file pins {pinned} spellings; it only ever grows");
}

/// Add the pool's queries the file does not hold yet, as this build writes them. A
/// query already pinned is kept as the file has it, never rewritten, so this cannot
/// repin a shape that moved: the test above says which. Run it with
/// `FRESHET_PIN_SHAPES=1 cargo test -p freshet-fingerprint --test shapes_pinned -- --ignored`.
/// Without the variable it writes nothing, so `--include-ignored` leaves the file alone.
#[test]
#[ignore = "adds the pool's new queries to tests/frozen/shape_pool.json"]
fn pin_the_pool() {
    if std::env::var("FRESHET_PIN_SHAPES").as_deref() != Ok("1") {
        eprintln!("FRESHET_PIN_SHAPES is not 1: nothing written");
        return;
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    // What the file holds now, kept as it is.
    let mut queries: std::collections::BTreeMap<String, Value> = std::fs::read_to_string(dir.join(PINNED))
        .ok()
        .and_then(|f| serde_json::from_str::<Value>(&f).ok())
        .and_then(|f| f["queries"].as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .map(|q| (q["sql"].as_str().expect("a query has its SQL").to_string(), q))
        .collect();
    let strings = |file: &str, key: &str, field: Option<&str>| -> Vec<String> {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(file)).unwrap()).unwrap();
        v[key].as_array().unwrap().iter().map(|q| field.map_or(q, |f| &q[f]).as_str().unwrap().to_string()).collect()
    };
    let mut base: BTreeSet<String> = strings("tests/queries.json", "queries", None).into_iter().collect();
    base.extend(strings("tests/frozen/fingerprints.json", "vectors", Some("sql")));
    for case in std::fs::read_dir(dir.join("../../corpus")).unwrap() {
        let case = case.unwrap().path();
        for side in ["before", "after"] {
            let Ok(files) = std::fs::read_dir(case.join(side)) else { continue };
            for f in files {
                let f = f.unwrap().path();
                if f.extension().is_some_and(|e| e == "sql") {
                    base.insert(std::fs::read_to_string(&f).unwrap());
                }
            }
        }
    }
    let mut added = 0;
    let fresh: Vec<String> = base.into_iter().filter(|sql| !queries.contains_key(sql)).collect();
    for sql in fresh {
        let spellings = variants(&sql);
        let mask = shaped(&spellings);
        if mask == 0 {
            continue;
        }
        let mut q = json!({"sql": sql, "shaped": mask});
        for folding in FOLDINGS {
            q[format!("{folding:?}")] = json!(digest(&spellings, mask, folding));
        }
        queries.insert(sql, q);
        added += 1;
    }
    let pinned: u32 = queries.values().map(|q| q["shaped"].as_u64().unwrap().count_ones()).sum();
    // A query a line, so an addition reads as one.
    let what = "The column proof's shapes over the pool of tests/ast_v3.rs, as Freshet 0.5 writes them: for \
                each base query, the spellings (tests/shapes_pinned.rs, variants) that have a shape, as a \
                mask, and under each folding one digest of their shape digests in order. Never changes; \
                tests/shapes_pinned.rs says how to add to it.";
    let lines: Vec<String> = queries.values().map(|q| serde_json::to_string(q).unwrap()).collect();
    let file = format!(
        "{{\n\"what\": {},\n\"spellings\": {pinned},\n\"queries\": [\n{}\n]}}\n",
        serde_json::to_string(what).unwrap(),
        lines.join(",\n")
    );
    std::fs::write(dir.join(PINNED), file).unwrap();
    eprintln!("added {added} queries; the file pins {pinned} spellings of {} queries", queries.len());
}
