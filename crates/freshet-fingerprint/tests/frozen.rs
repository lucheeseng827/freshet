//! The fingerprint formats, frozen: each scheme's value for a fixed set of models.
//!
//! A `state.json` holds fingerprints and shape digests that a later Freshet, built by
//! a later compiler, compares against. Every value here was written by Freshet before
//! the formats were frozen, so a fingerprint that moves would make every model whose
//! value moved look edited: a whole project rebuilt by an upgrade. A vector never
//! changes. What a fingerprint hashes changes only as a new scheme, with values of
//! its own beside these, and `reconcile` re-keys the old ones (`docs/API.md`, "Frozen
//! formats"): `text_v2` is one, the scheme of the core's fingerprint and of AstV2's
//! fallback from 0.4.0, and `core` and `ast_v2` keep what releases before it wrote.
//!
//! A shape digest's hashed words are frozen the same way. From 0.5 a digest ends in `#`
//! and the names the proof reads a rename back from (`columns`, "The digest"): text,
//! not a hash, and not in a shape written before, which reads as it did without them.
//! They are pinned beside the hashed words, as `shape_names`, so the words stay as
//! written.
//!
//! The vectors also cover what Freshet does not spell itself: `AstV2` hashes
//! `sqlparser`'s tree as Rust's derived `Debug` prints it, so a parser or compiler
//! that printed one of these trees differently fails here before it reaches a release.
//! `AstV3` writes the same tree in bytes Freshet spells (`src/encode.rs`), so its
//! values move only if that file does, or if a parser release parses one of these
//! queries into a different tree.
#![cfg(feature = "ast")]

use std::collections::BTreeMap;

use freshet_core::{Column, Materialization, Model, Project};
use freshet_fingerprint::{columns, AstFingerprinter, FingerprintScheme};
use freshet_sql::{Folding, Reading};
use serde_json::{json, Value};

const VECTORS: &str = include_str!("frozen/fingerprints.json");

fn model(v: &Value) -> Model {
    let strings = |key: &str| -> Vec<String> {
        v[key]
            .as_array()
            .unwrap_or_else(|| panic!("`{key}` is a list"))
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect()
    };
    Model {
        name: v["name"].as_str().expect("a vector has a name").to_string(),
        sql: v["sql"].as_str().expect("a vector has its SQL").to_string(),
        materialization: Materialization::Table,
        columns: strings("columns").into_iter().map(|name| Column::new(name, Vec::new())).collect(),
        depends_on: strings("depends_on"),
    }
}

/// Every frozen value of `m`, as the file records it.
fn actual(m: &Model) -> Value {
    let fp = |f: AstFingerprinter| f.fingerprint_model(m).fingerprint;
    // AstV2 as releases before 0.4.0 wrote it: falling back to Text.
    let ast_v2 = || AstFingerprinter::with_scheme(FingerprintScheme::AstV2);
    // AstV3, falling back to TextV2.
    let ast_v3 = || AstFingerprinter::with_scheme(FingerprintScheme::AstV3);
    let core = freshet_state::fingerprint_project_v1(&Project::from_models([m.clone()]))[&m.name];
    let text_v2 = fp(AstFingerprinter::with_scheme(FingerprintScheme::TextV2));
    // What Freshet writes now: the core's text is TextV2, and the default is AstV3
    // falling back to it.
    assert_eq!(freshet_state::fingerprint_model(m), text_v2, "{}", m.name);
    let encoded = AstFingerprinter::new().fingerprint_model(m).scheme == FingerprintScheme::AstV3;
    for folding in [Folding::AsWritten, Folding::Lower, Folding::Upper] {
        let now = fp(AstFingerprinter::new().folding(folding));
        assert_eq!(now, if encoded { fp(ast_v3().folding(folding)) } else { text_v2 }, "{} {folding:?}", m.name);
    }
    let digest = |folding| match columns::digest(&m.sql, m, &Reading::new(folding)) {
        Ok(d) => d,
        Err(why) => format!("unshaped: {why}"),
    };
    // The hashed words, and the names after them.
    let shape = |folding| {
        let d = digest(folding);
        let words = d.find('#').unwrap_or(d.len());
        d[..words].to_string()
    };
    let names = |folding| {
        let d = digest(folding);
        d[d.find('#').unwrap_or(d.len())..].to_string()
    };
    // The functions a project declares reach no fingerprint.
    let declaring = Reading::new(Folding::Lower)
        .with_volatile_functions(["draw"])
        .with_set_returning_functions(["draw_rows"]);
    assert_eq!(
        fp(AstFingerprinter::new().reading(&declaring)),
        fp(AstFingerprinter::new().folding(Folding::Lower)),
        "{}",
        m.name
    );
    json!({
        "fingerprints": {
            "text": fp(AstFingerprinter::with_scheme(FingerprintScheme::Text)),
            "ast_v1": fp(AstFingerprinter::with_scheme(FingerprintScheme::AstV1)),
            "ast_v2": fp(ast_v2()),
            "ast_v2_lower": fp(ast_v2().folding(Folding::Lower)),
            "ast_v2_upper": fp(ast_v2().folding(Folding::Upper)),
            "ast_v3": fp(ast_v3()),
            "ast_v3_lower": fp(ast_v3().folding(Folding::Lower)),
            "ast_v3_upper": fp(ast_v3().folding(Folding::Upper)),
            "core": core,
            "text_v2": text_v2,
        },
        "shapes": { "as_written": shape(Folding::AsWritten), "lower": shape(Folding::Lower) },
        "shape_names": { "as_written": names(Folding::AsWritten), "lower": names(Folding::Lower) },
    })
}

#[test]
fn every_frozen_fingerprint_and_shape_holds() {
    let file: Value = serde_json::from_str(VECTORS).expect("the vectors are JSON");
    let vectors = file["vectors"].as_array().expect("`vectors` is a list");
    let mut moved = Vec::new();
    let mut now = Vec::new();
    for v in vectors {
        let m = model(v);
        let got = actual(&m);
        for part in ["fingerprints", "shapes", "shape_names"] {
            if v[part] != got[part] {
                moved.push(format!("{} ({part})", m.name));
            }
        }
        let mut entry = v.clone();
        entry["fingerprints"] = got["fingerprints"].clone();
        entry["shapes"] = got["shapes"].clone();
        entry["shape_names"] = got["shape_names"].clone();
        now.push(entry);
    }
    assert!(
        moved.is_empty(),
        "frozen fingerprint vectors moved: {moved:?}.\n\
         A state.json written before this change would have these models rebuilt. A \
         vector never changes: hash what you need under a new scheme, with vectors of \
         its own, and let `reconcile` re-key the old values (docs/API.md, \"Frozen \
         formats\").\n\nwhat this build computes:\n{}",
        serde_json::to_string_pretty(&json!({ "vectors": now })).unwrap()
    );
}

/// The vectors reach every path a value can take: each scheme over SQL that parses
/// and over SQL that falls back to the text, a query AstV2 hashes and AstV3 refuses,
/// and both answers of the shape digest.
#[test]
fn the_vectors_cover_every_path() {
    let file: Value = serde_json::from_str(VECTORS).expect("the vectors are JSON");
    let vectors = file["vectors"].as_array().expect("`vectors` is a list");
    let mut seen: BTreeMap<&str, bool> = BTreeMap::new();
    for v in vectors {
        let f = &v["fingerprints"];
        let parsed = f["ast_v2"] != f["text"];
        *seen.entry(if parsed { "parsed" } else { "fallback" }).or_default() = true;
        if f["ast_v2_lower"] != f["ast_v2"] {
            seen.insert("folded", true);
        }
        if f["ast_v3"] != f["text_v2"] {
            seen.insert("encoded", true);
        } else if parsed {
            seen.insert("refused", true);
        }
        let shaped = !v["shapes"]["as_written"].as_str().unwrap_or("unshaped").starts_with("unshaped");
        seen.insert(if shaped { "shaped" } else { "unshaped" }, true);
    }
    for path in ["parsed", "fallback", "folded", "encoded", "refused", "shaped", "unshaped"] {
        assert!(seen.contains_key(path), "no vector takes the `{path}` path");
    }
}
