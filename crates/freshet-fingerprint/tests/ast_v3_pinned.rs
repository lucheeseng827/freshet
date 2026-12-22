//! AstV3 over the pool, as 0.5 writes it: the proof that a parser upgrade moved nothing.
//!
//! `tests/frozen/ast_v3_pool.json` holds every base query `tests/ast_v3.rs` builds its pool
//! from: the fixture's queries, the frozen vectors and the corpus models, as they stood
//! when the file was written (it does not read them again). For each it holds which of
//! the query's spellings (`variants` below) encode under AstV3, and, under each folding,
//! one digest of those spellings' AstV3 values in order. 0.6 moves `sqlparser` and can no
//! longer compare with 0.52's tree, so this test, unchanged, is what says the upgrade
//! moved no value (`docs/RELEASE-0.6.md`, item 0).
//!
//! The file never changes, but to add queries: a query that encodes under AstV3 must
//! keep its value. A spelling that did not encode (one 0.52 did not parse, or one the
//! encoding refuses) is left out, since a later parser may parse it: its state holds a
//! text value, which `reconcile` re-keys. `variants` is frozen with the file, apart
//! from `tests/ast_v3.rs`'s copy, which is free to change.
#![cfg(feature = "ast")]

use std::collections::BTreeSet;
use std::path::Path;

use freshet_core::{Column, Materialization, Model};
use freshet_fingerprint::{AstFingerprinter, FingerprintScheme};
use freshet_sql::Folding;
use freshet_state::FingerprintHasher;
use serde_json::{json, Value};

const PINNED: &str = "tests/frozen/ast_v3_pool.json";

/// How many spellings the file pins under each folding, a spelling two base queries share
/// counted for each. It only ever grows: a smaller number means a pinned query was lost.
const SPELLINGS: usize = 3591;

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

/// Which of `sql`'s spellings encode under AstV3, as a mask: bit `i` for spelling `i`.
fn encoded(spellings: &[String]) -> u64 {
    let v3 = AstFingerprinter::with_scheme(FingerprintScheme::AstV3);
    spellings
        .iter()
        .enumerate()
        .filter(|(_, s)| v3.fingerprint_model(&model(s)).scheme == FingerprintScheme::AstV3)
        .fold(0, |mask, (i, _)| mask | 1 << i)
}

/// The digest of the spellings in `mask`, under `folding`: their AstV3 values in order.
/// Panics on a spelling in `mask` that no longer encodes.
fn digest(spellings: &[String], mask: u64, folding: Folding) -> String {
    let v3 = AstFingerprinter::with_scheme(FingerprintScheme::AstV3).folding(folding);
    let mut h = FingerprintHasher::new();
    for (i, s) in spellings.iter().enumerate().filter(|(i, _)| mask & 1 << i != 0) {
        let got = v3.fingerprint_model(&model(s));
        assert_eq!(got.scheme, FingerprintScheme::AstV3, "spelling {i} no longer encodes ({folding:?}): {s}");
        h.write_u64(got.fingerprint);
    }
    format!("{:016x}", h.finish())
}

#[test]
fn every_pinned_query_keeps_its_ast_v3_value() {
    let file: Value = serde_json::from_str(include_str!("frozen/ast_v3_pool.json")).expect("JSON");
    let queries = file["queries"].as_array().expect("a list of queries");
    let mut pinned = 0;
    for q in queries {
        let sql = q["sql"].as_str().expect("a query has its SQL");
        let mask = q["encoded"].as_u64().expect("a query has its mask");
        let spellings = variants(sql);
        assert!(mask < 1 << spellings.len(), "a mask past the spellings: {sql}");
        pinned += mask.count_ones() as usize;
        for folding in FOLDINGS {
            let want = q[format!("{folding:?}")].as_str().expect("a digest per folding");
            assert_eq!(digest(&spellings, mask, folding), want, "{folding:?}, a value moved: {sql}");
        }
    }
    assert_eq!(pinned, SPELLINGS, "the file pins {pinned} spellings; it only ever grows");
}

/// Add the pool's queries the file does not hold yet, as this build writes them. A
/// query already pinned is kept as the file has it, never rewritten, so this cannot
/// repin a value that moved: the test above says which. Run it with
/// `FRESHET_PIN_AST_V3=1 cargo test -p freshet-fingerprint --test ast_v3_pinned -- --ignored`.
/// Without the variable it writes nothing, so `--include-ignored` leaves the file alone.
#[test]
#[ignore = "adds the pool's new queries to tests/frozen/ast_v3_pool.json"]
fn pin_the_pool() {
    if std::env::var("FRESHET_PIN_AST_V3").as_deref() != Ok("1") {
        eprintln!("FRESHET_PIN_AST_V3 is not 1: nothing written");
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
        let mask = encoded(&spellings);
        if mask == 0 {
            continue;
        }
        let mut q = json!({"sql": sql, "encoded": mask});
        for folding in FOLDINGS {
            q[format!("{folding:?}")] = json!(digest(&spellings, mask, folding));
        }
        queries.insert(sql, q);
        added += 1;
    }
    let pinned: u32 = queries.values().map(|q| q["encoded"].as_u64().unwrap().count_ones()).sum();
    // A query a line, so an addition reads as one.
    let what = "AstV3 over the pool of tests/ast_v3.rs, as Freshet 0.5 writes it: for each base query, the \
                spellings (tests/ast_v3_pinned.rs, variants) that encode, as a mask, and under each folding \
                one digest of their AstV3 values in order. Never changes; tests/ast_v3_pinned.rs says how \
                to add to it.";
    let lines: Vec<String> = queries.values().map(|q| serde_json::to_string(q).unwrap()).collect();
    let file = format!(
        "{{\n\"what\": {},\n\"spellings\": {pinned},\n\"queries\": [\n{}\n]}}\n",
        serde_json::to_string(what).unwrap(),
        lines.join(",\n")
    );
    std::fs::write(dir.join(PINNED), file).unwrap();
    eprintln!("added {added} queries; the file pins {pinned} spellings of {} queries", queries.len());
}
