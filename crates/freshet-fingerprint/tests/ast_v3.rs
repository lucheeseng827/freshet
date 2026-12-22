//! AstV3 against AstV2: two models share an AstV3 fingerprint exactly when they share
//! an AstV2 one, under every folding.
//!
//! AstV3 writes the tree AstV2 hashes, folded and without redundant parentheses alike,
//! in bytes Freshet spells instead of as `Debug` prints it. If it wrote less than
//! `Debug` does, two models AstV2 tells apart would share a value and an edit would
//! plan nothing; if it wrote more, or normalized less, a model AstV2 keeps would
//! rebuild. So the pool here holds every query this crate and freshet-sql test, every
//! corpus model and every frozen vector, each with variants that change nothing (layout,
//! comments, case, a redundant parenthesis), and the two schemes must partition it alike.
#![cfg(feature = "ast")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use freshet_core::{Column, Materialization, Model};
use freshet_fingerprint::{AstFingerprinter, FingerprintScheme, ModelFingerprint};
use freshet_sql::Folding;
use serde_json::Value;
use sqlparser::ast::Statement;
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

fn model(sql: &str) -> Model {
    Model {
        name: "m".into(),
        sql: sql.into(),
        materialization: Materialization::Table,
        columns: vec![Column::new("a", Vec::new())],
        depends_on: vec!["t".into()],
    }
}

fn strings(file: &str, key: &str, field: Option<&str>) -> Vec<String> {
    let v: Value = serde_json::from_str(file).expect("JSON");
    v[key]
        .as_array()
        .expect("a list")
        .iter()
        .map(|q| match field {
            Some(f) => q[f].as_str().expect("a string").to_string(),
            None => q.as_str().expect("a string").to_string(),
        })
        .collect()
}

/// The fixture's queries, which parse, and every corpus model and frozen vector, some
/// of which do not.
fn pool() -> (Vec<String>, Vec<String>) {
    let fixture = strings(include_str!("queries.json"), "queries", None);
    let mut more = strings(include_str!("frozen/fingerprints.json"), "vectors", Some("sql"));
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus");
    for case in std::fs::read_dir(&corpus).expect("the corpus") {
        let case = case.unwrap().path();
        for side in ["before", "after"] {
            let Ok(files) = std::fs::read_dir(case.join(side)) else { continue };
            for f in files {
                let f = f.unwrap().path();
                if f.extension().is_some_and(|e| e == "sql") {
                    more.push(std::fs::read_to_string(&f).unwrap());
                }
            }
        }
    }
    (fixture, more)
}

/// `sql` and spellings of it that change nothing a parse keeps, or, for the case ones,
/// nothing a folding warehouse reads.
fn variants(sql: &str) -> Vec<String> {
    let mut out = vec![
        sql.to_string(),
        sql.split_whitespace().collect::<Vec<_>>().join("\n    "),
        format!("/* leading */ {sql}\n-- trailing"),
        sql.to_uppercase(),
        sql.to_lowercase(),
    ];
    // A redundant parenthesis around the first item, when it is a plain name.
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

/// Whether `sql` parses into exactly one query, the only statement AstV3 encodes.
fn one_query(sql: &str) -> bool {
    matches!(Parser::parse_sql(&GenericDialect {}, sql).as_deref(), Ok([Statement::Query(_)]))
}

#[test]
fn ast_v3_and_ast_v2_agree_on_which_models_are_the_same() {
    let (fixture, more) = pool();
    // The fixture is the coverage: each of its queries parses, as one query.
    let unparsed: Vec<&String> = fixture.iter().filter(|q| !one_query(q)).collect();
    assert!(unparsed.is_empty(), "fixture queries that are not one query: {unparsed:#?}");

    let all: BTreeSet<String> = fixture.iter().chain(&more).flat_map(|q| variants(q)).collect();
    for folding in [Folding::AsWritten, Folding::Lower, Folding::Upper] {
        let v2 = AstFingerprinter::with_scheme(FingerprintScheme::AstV2).folding(folding);
        let text = AstFingerprinter::with_scheme(FingerprintScheme::TextV2);
        let v3 = AstFingerprinter::with_scheme(FingerprintScheme::AstV3).folding(folding);
        // Each AstV2 value's AstV3 values and the SQL behind them, and the other way.
        let mut by_v2: BTreeMap<u64, BTreeMap<u64, &str>> = BTreeMap::new();
        let mut by_v3: BTreeMap<u64, BTreeMap<u64, &str>> = BTreeMap::new();
        let mut encoded = 0;
        for sql in &all {
            let m = model(sql);
            let (a, b): (ModelFingerprint, ModelFingerprint) = (v2.fingerprint_model(&m), v3.fingerprint_model(&m));
            if a.scheme != FingerprintScheme::AstV2 {
                // Neither parses it: AstV3 is its text.
                assert_eq!(b.scheme, FingerprintScheme::TextV2, "{sql}");
                assert_eq!(b.fingerprint, text.fingerprint_model(&m).fingerprint, "{sql}");
                continue;
            }
            if !one_query(sql) {
                // A statement AstV2 hashes and AstV3 does not encode.
                assert_eq!(b.scheme, FingerprintScheme::TextV2, "{sql}");
                continue;
            }
            if b.scheme == FingerprintScheme::TextV2 {
                // Refused: only a query whose body is DML, or that holds ClickHouse's NESTED.
                let low = sql.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
                assert!(
                    low.contains("insert into") || low.contains("update ") || low.contains("nested("),
                    "a query AstV3 refused: {sql}"
                );
                continue;
            }
            assert_eq!(b.scheme, FingerprintScheme::AstV3, "{sql}");
            encoded += 1;
            by_v2.entry(a.fingerprint).or_default().insert(b.fingerprint, sql);
            by_v3.entry(b.fingerprint).or_default().insert(a.fingerprint, sql);
        }
        let split: Vec<_> = by_v2.values().filter(|v| v.len() > 1).collect();
        assert!(split.is_empty(), "{folding:?}: one AstV2 value, several AstV3 values: {split:#?}");
        let merged: Vec<_> = by_v3.values().filter(|v| v.len() > 1).collect();
        assert!(merged.is_empty(), "{folding:?}: one AstV3 value, several AstV2 values: {merged:#?}");

        // Not vacuous: thousands of queries, and many spelled several ways to one value.
        let shared = encoded - by_v3.len();
        eprintln!("{folding:?}: {encoded} queries encoded, {} values, {shared} sharing another's", by_v3.len());
        assert!(encoded > 2500, "{folding:?}: only {encoded} queries encoded");
        assert!(shared > 1000, "{folding:?}: only {shared} variants shared a value");
    }
}

#[test]
fn a_query_the_encoding_refuses_is_its_text() {
    let v3 = AstFingerprinter::with_scheme(FingerprintScheme::AstV3);
    let text = AstFingerprinter::with_scheme(FingerprintScheme::TextV2);
    const REFUSED: [&str; 3] = [
        // A query whose body is DML would bring every statement into the encoding.
        "with src as (select * from orders) insert into archive select * from src",
        "with src as (select 1 as id) update orders set status = 'x' where id in (select id from src)",
        // ClickHouse's NESTED type brings column definitions.
        "select cast(a as nested(b int, c text)) as n from t",
    ];
    // Not a query at all.
    for sql in REFUSED.into_iter().chain(["create table t (a int)", "select 1; select 2"]) {
        let m = model(sql);
        let got = v3.fingerprint_model(&m);
        assert_eq!(got.scheme, FingerprintScheme::TextV2, "{sql}");
        assert_eq!(got.fingerprint, text.fingerprint_model(&m).fingerprint, "{sql}");
    }
    // Each is a query AstV2 hashes the tree of.
    for sql in REFUSED {
        assert!(one_query(sql), "{sql}");
        let v2 = AstFingerprinter::with_scheme(FingerprintScheme::AstV2);
        assert_eq!(v2.fingerprint_model(&model(sql)).scheme, FingerprintScheme::AstV2, "{sql}");
    }
}

#[test]
fn ast_v3_tells_apart_what_ast_v2_does() {
    let v3 = |sql: &str| AstFingerprinter::with_scheme(FingerprintScheme::AstV3).fingerprint_model(&model(sql));
    let same = |a: &str, b: &str| assert_eq!(v3(a).fingerprint, v3(b).fingerprint, "{a} | {b}");
    let differ = |a: &str, b: &str| assert_ne!(v3(a).fingerprint, v3(b).fingerprint, "{a} | {b}");
    assert_eq!(v3("select a from t").scheme, FingerprintScheme::AstV3);
    same("select a from t", "SELECT   a\nFROM t -- note");
    same("select (a) + 1 from t", "select a + 1 from t");
    same("select ((a)) from t", "select a from t");
    differ("select (a + b) * c from t", "select a + b * c from t");
    differ("select a from t", "select \"a\" from t");
    differ("select 'a b' from t", "select 'a  b' from t");
    differ("select 1 from t", "select 1.0 from t");
    differ("select a from t order by a", "select a from t order by a desc");
    differ("select a, b from t", "select b, a from t");
    // Not AstV2's value: another scheme, under its own tag.
    assert_ne!(
        v3("select a from t").fingerprint,
        AstFingerprinter::with_scheme(FingerprintScheme::AstV2)
            .fingerprint_model(&model("select a from t"))
            .fingerprint
    );
}
