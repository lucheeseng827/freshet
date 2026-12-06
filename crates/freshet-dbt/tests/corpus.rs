//! The adversarial plan corpus (`corpus/` at the workspace root), through `freshet
//! explain`'s reading of a dbt project: the path that narrows a change to the columns it
//! touched.
//!
//! Each side of a case becomes a manifest — one `table` model per `*.sql`, its
//! compiled SQL the file as written, one source per `sources.json` entry — and the
//! after manifest is explained against the before one, as `freshet explain --state`
//! does. Whatever it rebuilds is the plan judged.
//!
//! dbt writes a model's `depends_on` from its `ref()` and `source()` calls; here it is
//! what freshet-sql reads from the SQL. So this exercises the adapter's own half —
//! what counts as changed, which columns a change reaches — over the edges the engine
//! would draw.

#[path = "../../../corpus/harness.rs"]
mod harness;

use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};

use freshet_dbt::{explain, Artifacts, Manifest};
use freshet_sql::{build_project_taking, Folding, Undeclared};
use serde_json::{json, Map, Value};

const PKG: &str = "corpus";

/// Stands in for dbt's file checksum: it moves when the SQL does, and only then.
fn digest(sql: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    sql.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn manifest(case: &str, side: &harness::Side) -> Manifest {
    // The warehouse is the adapter's, and it reads the names `depends_on` is made of.
    let folding = side.warehouse.as_deref().and_then(Folding::of_warehouse).unwrap_or_default();
    let built = build_project_taking(&side.models, &side.sources, Some(Undeclared::External), folding, |_, _| {})
        .unwrap_or_else(|e| panic!("{case}: {e:#}"));
    let source_id = |table: &str| format!("source.{PKG}.raw.{table}");
    let mut nodes = Map::new();
    for (name, sql) in &side.models {
        let model = built.project.get(name).expect("every model is built");
        let reads_sources: BTreeSet<&str> = model
            .columns
            .iter()
            .flat_map(|c| &c.upstream)
            .map(|r| r.model.as_str())
            .filter(|m| side.sources.contains_key(*m))
            .collect();
        let depends_on: Vec<String> = model
            .depends_on
            .iter()
            .map(|m| format!("model.{PKG}.{m}"))
            .chain(reads_sources.into_iter().map(source_id))
            .collect();
        let uid = format!("model.{PKG}.{name}");
        nodes.insert(
            uid.clone(),
            json!({
                "unique_id": uid, "resource_type": "model", "name": name, "package_name": PKG,
                "alias": name, "database": "db", "schema": "s",
                "relation_name": format!("\"db\".\"s\".\"{name}\""),
                "raw_code": sql, "compiled_code": sql, "language": "sql",
                "config": {"materialized": "table"},
                "depends_on": {"macros": [], "nodes": depends_on},
                "columns": {},
                "checksum": {"name": "sha256", "checksum": digest(sql)},
            }),
        );
    }
    let mut sources = Map::new();
    for (table, columns) in &side.sources {
        let cols: Map<String, Value> = columns.iter().map(|c| (c.clone(), json!({ "name": c }))).collect();
        sources.insert(
            source_id(table),
            json!({
                "unique_id": source_id(table), "resource_type": "source", "name": table, "source_name": "raw",
                "package_name": PKG, "identifier": table, "database": "db", "schema": "raw",
                "relation_name": format!("\"db\".\"raw\".\"{table}\""), "columns": cols,
            }),
        );
    }
    serde_json::from_value(json!({
        "metadata": {
            "dbt_schema_version": "https://schemas.getdbt.com/dbt/manifest/v12.json",
            "adapter_type": side.warehouse,
        },
        "nodes": nodes, "sources": sources, "macros": {},
    }))
    .expect("a manifest")
}

#[test]
fn explain_plans_every_case_with_all_it_must_and_no_more_than_recorded() {
    harness::run("dbt", false, |case| {
        let before = manifest(&case.name, &harness::side(&case.before()));
        let after = manifest(&case.name, &harness::side(&case.after()));
        let report = explain(&after, Some(&before), None, Artifacts::default());
        let comparison = report.comparison.expect("a baseline manifest gives a comparison");
        harness::Planned {
            models: comparison.freshet.iter().map(|r| r.model.clone()).collect(),
            warnings: BTreeSet::new(),
        }
    });
}
