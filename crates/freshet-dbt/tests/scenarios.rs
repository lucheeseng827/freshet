//! One scenario per rule, each on a manifest small enough to read in the test.
//!
//! Compiled SQL here names relations the way dbt renders them for Postgres:
//! `"db"."s"."<alias>"` for models and seeds, `"raw"."<source>"."<table>"` for sources.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use freshet_core::{plan_backfill, ColumnRef};
use freshet_dbt::{
    explain, explain_against, Artifacts, DbtProject, ExplainReport, Lineage, Manifest, RunResults, SqlBasis,
};
use serde_json::{json, Map, Value};

const PKG: &str = "pkg";

fn uid(model: &str) -> String {
    format!("model.{PKG}.{model}")
}

/// A model node: a `table` whose compiled SQL is `sql`.
#[derive(Clone)]
struct M(Value);

impl M {
    fn new(name: &str, sql: &str) -> Self {
        M(json!({
            "unique_id": uid(name), "resource_type": "model", "name": name, "package_name": PKG,
            "alias": name, "database": "db", "schema": "s",
            "relation_name": format!("\"db\".\"s\".\"{name}\""),
            "raw_code": sql, "compiled_code": sql, "language": "sql",
            "config": {"materialized": "table"},
            "depends_on": {"macros": [], "nodes": []},
            "columns": {},
            "checksum": {"name": "sha256", "checksum": name},
        }))
    }
    fn reads(mut self, nodes: &[&str]) -> Self {
        self.0["depends_on"]["nodes"] = json!(nodes);
        self
    }
    fn set(mut self, key: &str, value: Value) -> Self {
        self.0[key] = value;
        self
    }
    fn materialized(mut self, materialized: &str) -> Self {
        self.0["config"]["materialized"] = json!(materialized);
        self
    }
    fn raw_only(mut self, raw: &str) -> Self {
        self.0["raw_code"] = json!(raw);
        self.0.as_object_mut().unwrap().remove("compiled_code");
        self
    }
    fn calls(mut self, macros: &[&str]) -> Self {
        self.0["depends_on"]["macros"] = json!(macros);
        self
    }
}

#[derive(Clone, Default)]
struct Dbt {
    nodes: Map<String, Value>,
    sources: Map<String, Value>,
    macros: Map<String, Value>,
    /// User-defined functions (dbt 1.11 and later), as `dbt compile` writes them.
    functions: Map<String, Value>,
    /// `metadata.adapter_type`: the warehouse the manifest was compiled for.
    adapter: Option<&'static str>,
}

impl Dbt {
    fn model(mut self, m: M) -> Self {
        self.nodes.insert(m.0["unique_id"].as_str().unwrap().to_string(), m.0);
        self
    }
    fn source(mut self, source: &str, table: &str, columns: &[&str]) -> Self {
        let id = format!("source.{PKG}.{source}.{table}");
        let cols: Map<String, Value> = columns.iter().map(|c| (c.to_string(), json!({ "name": c }))).collect();
        self.sources.insert(
            id.clone(),
            json!({
                "unique_id": id, "resource_type": "source", "name": table, "source_name": source,
                "package_name": PKG, "identifier": table, "database": "raw", "schema": source,
                "relation_name": format!("\"raw\".\"{source}\".\"{table}\""), "columns": cols,
            }),
        );
        self
    }
    fn seed(mut self, name: &str, contents: &str, columns: &[&str]) -> Self {
        let id = format!("seed.{PKG}.{name}");
        let cols: Map<String, Value> = columns.iter().map(|c| (c.to_string(), json!({ "name": c }))).collect();
        self.nodes.insert(
            id.clone(),
            json!({
                "unique_id": id, "resource_type": "seed", "name": name, "package_name": PKG, "alias": name,
                "relation_name": format!("\"db\".\"s\".\"{name}\""), "raw_code": "",
                "checksum": {"name": "sha256", "checksum": contents}, "columns": cols,
            }),
        );
        self
    }
    fn macro_def(mut self, id: &str, sql: &str, calls: &[&str]) -> Self {
        self.macros.insert(id.to_string(), json!({"macro_sql": sql, "depends_on": {"macros": calls}}));
        self
    }
    /// A scalar SQL function, its `volatility` as the project configures it: a node as
    /// dbt 1.11.17 writes one into `manifest.json`'s `functions`.
    fn function(mut self, name: &str, volatility: Option<&str>) -> Self {
        let id = format!("function.{PKG}.{name}");
        self.functions.insert(
            id.clone(),
            json!({
                "unique_id": id, "resource_type": "function", "name": name, "package_name": PKG,
                "alias": name, "database": "db", "schema": "s", "relation_name": null, "language": "sql",
                "raw_code": "n * 2", "config": {"volatility": volatility, "type": "scalar"},
                "depends_on": {"macros": [], "nodes": []},
                "checksum": {"name": "sha256", "checksum": name},
            }),
        );
        self
    }
    /// [`Dbt::function`], its `type` (`scalar`, `aggregate` or `table`) as the project
    /// configures it.
    fn function_of_type(self, name: &str, volatility: Option<&str>, ty: &str) -> Self {
        let mut dbt = self.function(name, volatility);
        dbt.functions[&format!("function.{PKG}.{name}")]["config"]["type"] = json!(ty);
        dbt
    }
    fn on(mut self, adapter: &'static str) -> Self {
        self.adapter = Some(adapter);
        self
    }
    fn manifest_json(&self) -> Value {
        json!({
            "metadata": {
                "dbt_schema_version": "https://schemas.getdbt.com/dbt/manifest/v12.json",
                "adapter_type": self.adapter,
            },
            "nodes": self.nodes, "sources": self.sources, "macros": self.macros,
            "functions": self.functions,
        })
    }
    fn manifest(&self) -> Manifest {
        serde_json::from_value(self.manifest_json()).expect("a manifest")
    }
    fn project(&self) -> DbtProject {
        DbtProject::build(&self.manifest())
    }
}

fn plan(p: &DbtProject, model: &str, columns: &[&str]) -> Vec<String> {
    let changed = BTreeMap::from([(model.to_string(), columns.iter().map(|c| c.to_string()).collect::<BTreeSet<_>>())]);
    plan_backfill(&p.project, &changed).models
}

fn compare(before: &Dbt, after: &Dbt) -> ExplainReport {
    explain(&after.manifest(), Some(&before.manifest()), None, Artifacts::default())
}

fn model_level_reason(p: &DbtProject, model: &str) -> String {
    match &p.models[model].lineage {
        Lineage::ModelLevel { reason } => reason.clone(),
        Lineage::Columns => panic!("{model} kept column-level lineage"),
    }
}

// ------------------------------------------------------------------ lineage --

#[test]
fn two_relations_sharing_a_name_leave_their_readers_on_model_level_lineage() {
    // Same alias, different schemas: compiled SQL's last identifier cannot tell them apart.
    let dbt = Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(
            M::new("orders_eu", "select id, amount from \"raw\".\"app\".\"orders\"")
                .reads(&["source.pkg.app.orders"])
                .set("alias", json!("orders"))
                .set("relation_name", json!("\"db\".\"eu\".\"orders\"")),
        )
        .model(
            M::new("orders_us", "select id, amount from \"raw\".\"app\".\"orders\"")
                .reads(&["source.pkg.app.orders"])
                .set("alias", json!("orders"))
                .set("relation_name", json!("\"db\".\"us\".\"orders\"")),
        )
        .model(M::new("report", "select id, amount from \"db\".\"eu\".\"orders\"").reads(&[&uid("orders_eu")]));
    let p = dbt.project();
    assert!(model_level_reason(&p, "report").contains("`orders`"));
    assert!(plan(&p, "orders_eu", &["amount"]).contains(&"report".to_string()));
}

#[test]
fn a_qualified_name_reads_as_dbt_drew_the_edges() {
    // dbt draws a model's edges from its ref() and source() calls, so a table named as
    // written, `elsewhere.stg_orders`, is no edge whatever its last name: the dbt
    // reading needs no models' schema. And a model compiled SQL names by another
    // schema, as `--defer` names one it takes from production, is still that model.
    let dbt = Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(
            M::new("stg_orders", "select id, amount from \"raw\".\"app\".\"orders\"").reads(&["source.pkg.app.orders"]),
        )
        .model(M::new("report", "select id, amount from elsewhere.stg_orders"))
        .model(
            M::new("deferred", "select id, amount from \"prod\".\"analytics\".\"stg_orders\"")
                .reads(&[&uid("stg_orders")]),
        );
    assert_eq!(plan(&dbt.project(), "stg_orders", &["amount"]), ["stg_orders", "deferred"]);
}

#[test]
fn an_ephemeral_model_dbt_inlined_as_a_cte_still_carries_its_changes_to_its_reader() {
    let flags_sql = "select id, kind = 'x' as is_x from \"raw\".\"app\".\"events\"";
    let dbt = Dbt::default()
        .source("app", "events", &["id", "kind"])
        .model(
            M::new("flags", flags_sql)
                .reads(&["source.pkg.app.events"])
                .materialized("ephemeral")
                .set("relation_name", Value::Null),
        )
        .model(
            M::new(
                "counts",
                &format!(
                    "with __dbt__cte__flags as ({flags_sql}) \
                     select count(id) as n from __dbt__cte__flags where is_x"
                ),
            )
            .reads(&[&uid("flags")]),
        );
    let p = dbt.project();
    assert!(plan(&p, "flags", &["id"]).contains(&"counts".to_string()), "a change to flags.id was not carried");
    // `id` traces through the inlined CTE to the source, past `flags` itself, so every
    // column of the ephemeral model is counted against the reader.
    assert_eq!(p.models["counts"].lineage, Lineage::Columns);
    let n = &p.project.get("counts").unwrap().columns[0];
    assert!(n.upstream.contains(&ColumnRef::new("flags", "id")), "{:?}", n.upstream);
}

#[test]
fn raw_sql_whose_only_jinja_is_ref_and_source_is_analyzed_without_compiled_sql() {
    let dbt = Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(
            M::new("stg", "")
                .raw_only("select id, amount from {{ source('app', 'orders') }}")
                .reads(&["source.pkg.app.orders"]),
        )
        .model(
            M::new("mart", "")
                .raw_only("select s.amount * 2 as doubled from {{ ref('stg') }} s")
                .reads(&[&uid("stg")]),
        );
    let p = dbt.project();
    assert_eq!(p.models["mart"].basis, SqlBasis::Raw);
    assert_eq!(p.models["mart"].lineage, Lineage::Columns);
    assert_eq!(p.project.get("mart").unwrap().columns[0].upstream, vec![ColumnRef::new("stg", "amount")]);
}

#[test]
fn a_ref_with_arguments_beyond_the_name_is_not_rewritten_and_the_model_falls_back() {
    let dbt = Dbt::default()
        .model(M::new("stg", "select 1 as id"))
        .model(M::new("mart", "").raw_only("select id from {{ ref('stg', v=2) }}").reads(&[&uid("stg")]));
    let p = dbt.project();
    assert!(model_level_reason(&p, "mart").contains("Jinja"));
    // No documented columns: one placeholder, never none.
    let cols: Vec<&str> = p.project.get("mart").unwrap().columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(cols, vec![freshet_dbt::UNKNOWN_COLUMNS]);
    assert!(plan(&p, "stg", &["id"]).contains(&"mart".to_string()));
}

#[test]
fn a_join_on_a_column_a_cte_renamed_is_not_traced_by_name() {
    // `o.customer_id` is stg's `user_id`; by name it would look like customers' column,
    // and a change to stg.user_id — which re-pairs every order with a customer — would
    // reach neither projected column.
    let dbt = Dbt::default()
        .model(M::new("stg", "select 1 as id, 2 as user_id"))
        .model(M::new("customers", "select 2 as customer_id, 'x' as name"))
        .model(
            M::new(
                "mart",
                "with o as (select id, user_id as customer_id from \"db\".\"s\".\"stg\") \
                 select o.id, c.name from o join \"db\".\"s\".\"customers\" c on o.customer_id = c.customer_id",
            )
            .reads(&[&uid("stg"), &uid("customers")]),
        );
    let p = dbt.project();
    assert!(plan(&p, "stg", &["user_id"]).contains(&"mart".to_string()), "the join key's change was not carried");
    assert!(model_level_reason(&p, "mart").contains("customer_id"));
}

#[test]
fn a_column_with_unknown_lineage_passes_every_change_on_to_its_readers() {
    // d.m reads `u.c`, a column u's derived schema does not have, so its lineage cannot
    // be proven; e reads only d.m. Changing u.a also hits d.x, whose lineage is known —
    // and a planner told only "x is known, m is unknown" reports just x as changed,
    // leaving e behind.
    let dbt = Dbt::default()
        .model(M::new("u", "select 1 as a, 2 as b"))
        .model(M::new("d", "select u.a as x, u.c as m from \"db\".\"s\".\"u\" u").reads(&[&uid("u")]))
        .model(M::new("e", "select m from \"db\".\"s\".\"d\"").reads(&[&uid("d")]));
    let p = dbt.project();
    assert_eq!(p.models["d"].lineage, Lineage::Columns, "x keeps its precise lineage");
    assert!(plan(&p, "u", &["a"]).contains(&"e".to_string()));
    assert!(plan(&p, "u", &["b"]).contains(&"e".to_string()));
}

#[test]
fn a_cross_join_is_model_level_because_every_row_depends_on_both_sides() {
    let dbt = Dbt::default()
        .model(M::new("a", "select 1 as x"))
        .model(M::new("b", "select 2 as y"))
        .model(
            M::new("ab", "select a.x from \"db\".\"s\".\"a\" a cross join \"db\".\"s\".\"b\" b")
                .reads(&[&uid("a"), &uid("b")]),
        );
    let p = dbt.project();
    assert!(model_level_reason(&p, "ab").contains("CROSS JOIN"));
    assert!(plan(&p, "b", &["y"]).contains(&"ab".to_string()));
}

#[test]
fn a_python_model_falls_back_to_model_level_lineage() {
    let dbt = Dbt::default()
        .model(M::new("stg", "select 1 as id"))
        .model(
            M::new("scored", "def model(dbt, session): return dbt.ref('stg')")
                .set("language", json!("python"))
                .reads(&[&uid("stg")]),
        );
    let p = dbt.project();
    assert!(model_level_reason(&p, "scored").contains("python"));
}

#[test]
fn a_model_that_reads_only_sources_keeps_column_lineage_even_when_they_are_undocumented() {
    let dbt = Dbt::default()
        .source("app", "orders", &[])
        .model(M::new("stg", "select id, amount from \"raw\".\"app\".\"orders\"").reads(&["source.pkg.app.orders"]));
    assert_eq!(dbt.project().models["stg"].lineage, Lineage::Columns);
}

#[test]
fn versions_of_one_model_get_their_own_planner_names() {
    let dbt = Dbt::default()
        .model(M::new("dim", "select 1 as id").set("unique_id", json!("model.pkg.dim.v1")).set("version", json!(1)))
        .model(M::new("dim", "select 1 as id").set("unique_id", json!("model.pkg.dim.v2")).set("version", json!("2")));
    let names: Vec<String> = dbt.project().models.into_keys().collect();
    assert_eq!(names, vec!["dim.v1", "dim.v2"]);
}

// ------------------------------------------------------------ what changed --

fn stg_and_marts(stg_sql: &str) -> Dbt {
    Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(M::new("stg", stg_sql).reads(&["source.pkg.app.orders"]))
        .model(M::new("mart_ids", "select id from \"db\".\"s\".\"stg\"").reads(&[&uid("stg")]))
        .model(M::new("mart_amounts", "select sum(amount) as total from \"db\".\"s\".\"stg\"").reads(&[&uid("stg")]))
}

fn rebuilt(r: &ExplainReport) -> Vec<String> {
    r.comparison.as_ref().unwrap().freshet.iter().map(|x| x.model.clone()).collect()
}

#[test]
fn an_edit_to_one_expression_rebuilds_only_what_reads_that_column() {
    let before = stg_and_marts("select id, amount from \"raw\".\"app\".\"orders\"");
    let after = stg_and_marts("select id, amount * 100 as amount from \"raw\".\"app\".\"orders\"");
    let r = compare(&before, &after);
    assert_eq!(r.comparison.as_ref().unwrap().changed[0].columns, Some(vec!["amount".to_string()]));
    assert_eq!(rebuilt(&r), vec!["stg", "mart_amounts"]);
}

#[test]
fn an_edit_to_one_expression_still_redraws_a_volatile_column_of_its_model() {
    let draws = |stg_sql: &str| {
        stg_and_marts(stg_sql)
            .model(M::new("mart_draws", "select draw from \"db\".\"s\".\"stg\"").reads(&[&uid("stg")]))
    };
    let before = draws("select id, amount, random() as draw from \"raw\".\"app\".\"orders\"");
    let after = draws("select id, amount * 100 as amount, random() as draw from \"raw\".\"app\".\"orders\"");
    let r = compare(&before, &after);
    assert_eq!(r.comparison.as_ref().unwrap().changed[0].columns, Some(vec!["amount".to_string()]));
    assert_eq!(rebuilt(&r), vec!["stg", "mart_amounts", "mart_draws"]);
}

/// A dbt function is volatile unless it says it is `deterministic`: compiled SQL calls
/// it by its relation name, and an edit to another column of the model still redraws
/// the column that calls it, so what reads that column rebuilds too.
#[test]
fn a_function_dbt_does_not_call_deterministic_redraws_the_column_calling_it() {
    let rebuilt_by_an_edit = |volatility: Option<&str>| {
        let stg = |amount: &str| {
            let sql = format!(
                "select id, {amount} as amount, \"db\".\"s\".\"bucket\"(id) as bucket from \"raw\".\"app\".\"orders\""
            );
            let draws = M::new("mart_buckets", "select bucket from \"db\".\"s\".\"stg\"").reads(&[&uid("stg")]);
            stg_and_marts(&sql).function("bucket", volatility).model(draws)
        };
        rebuilt(&compare(&stg("amount"), &stg("amount * 100")))
    };
    let with_buckets = ["stg", "mart_amounts", "mart_buckets"];
    assert_eq!(rebuilt_by_an_edit(Some("non-deterministic")), with_buckets);
    assert_eq!(rebuilt_by_an_edit(Some("stable")), with_buckets);
    assert_eq!(rebuilt_by_an_edit(None), with_buckets, "unsaid, it may be volatile, as PostgreSQL's default is");
    assert_eq!(rebuilt_by_an_edit(Some("deterministic")), ["stg", "mart_amounts"]);
}

#[test]
fn model_level_lineage_keeps_which_columns_are_volatile() {
    let dbt = Dbt::default()
        .model(M::new("a", "select 1 as x"))
        .model(M::new("b", "select 2 as y"))
        .model(
            M::new("ab", "select a.x, now() as loaded_at from \"db\".\"s\".\"a\" a cross join \"db\".\"s\".\"b\" b")
                .reads(&[&uid("a"), &uid("b")]),
        );
    let p = dbt.project();
    assert!(model_level_reason(&p, "ab").contains("CROSS JOIN"));
    let volatile: Vec<&str> = p.project.get("ab").unwrap().volatile_columns().collect();
    assert_eq!(volatile, ["loaded_at"]);
}

/// `stg` (`id`, `amount`) and its marts, then `parts`, calling `spread(amount)` beside
/// `id`, and `part_ids`, reading only `parts.id`.
fn spreading(stg_amount: &str, call: &str) -> Dbt {
    stg_and_marts(&format!("select id, {stg_amount} as amount from \"raw\".\"app\".\"orders\""))
        .model(M::new("parts", &format!("select id, {call} as part from \"db\".\"s\".\"stg\"")).reads(&[&uid("stg")]))
        .model(M::new("part_ids", "select id from \"db\".\"s\".\"parts\"").reads(&[&uid("parts")]))
}

const SPREAD: &str = "\"db\".\"s\".\"spread\"(amount)";

/// A dbt function whose `type` is `table` returns rows: called in a select list, it
/// decides how many rows the model has, so the columns beside it read what it reads,
/// and an edit to the call is an edit to every column of its model.
#[test]
fn a_table_function_of_the_project_decides_the_rows_of_the_columns_beside_it() {
    let rebuilt_by = |ty: &str, before: (&str, &str), after: (&str, &str)| {
        let side = |(amount, call)| spreading(amount, call).function_of_type("spread", Some("deterministic"), ty);
        rebuilt(&compare(&side(before), &side(after)))
    };
    let an_edit_to_what_it_reads = (("amount", SPREAD), ("amount * 100", SPREAD));
    let (before, after) = an_edit_to_what_it_reads;
    assert_eq!(rebuilt_by("scalar", before, after), ["stg", "mart_amounts", "parts"]);
    assert_eq!(rebuilt_by("table", before, after), ["stg", "mart_amounts", "parts", "part_ids"]);
    let an_edit_to_the_call = ("amount", "\"db\".\"s\".\"spread\"(amount + 1)");
    assert_eq!(rebuilt_by("scalar", before, an_edit_to_the_call), ["parts"]);
    assert_eq!(rebuilt_by("TABLE", before, an_edit_to_the_call), ["parts", "part_ids"]);
}

/// A dbt project on disk, for [`explain_against`]: `target/manifest.json` from `now`,
/// `state/manifest.json` from `then`, and `freshet.json` beside them when `declared`
/// is some. Removed when dropped.
struct OnDisk(PathBuf);

impl OnDisk {
    fn new(test: &str, then: &Dbt, now: &Dbt, declared: Option<&str>) -> Self {
        let root = std::env::temp_dir().join(format!("freshet-dbt-scenarios-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dir, dbt) in [("target", now), ("state", then)] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("manifest.json"), dbt.manifest_json().to_string()).unwrap();
        }
        if let Some(declared) = declared {
            std::fs::write(root.join("freshet.json"), declared).unwrap();
        }
        OnDisk(root)
    }
    fn explain(&self, dir: &Path) -> anyhow::Result<ExplainReport> {
        explain_against(dir, Some(&self.0.join("state")))
    }
}

impl Drop for OnDisk {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A function created outside dbt (by a migration, an extension) is not in the
/// manifest: a `freshet.json` beside `dbt_project.yml` declares it, read from the
/// project's root or its `target` directory alike.
#[test]
fn a_freshet_json_declares_the_functions_dbt_did_not_create() {
    let (then, now) = (spreading("amount", SPREAD), spreading("amount * 100", SPREAD));
    let undeclared = OnDisk::new("undeclared", &then, &now, None);
    let r = undeclared.explain(&undeclared.0).unwrap();
    assert_eq!(rebuilt(&r), ["stg", "mart_amounts", "parts"]);
    assert_eq!(r.artifacts.declarations, None);

    let declared = OnDisk::new("declared", &then, &now, Some(r#"{"set_returning_functions": ["Spread"]}"#));
    for dir in [declared.0.clone(), declared.0.join("target")] {
        let r = declared.explain(&dir).unwrap();
        assert_eq!(rebuilt(&r), ["stg", "mart_amounts", "parts", "part_ids"], "{}", dir.display());
        let path = r.artifacts.declarations.as_deref().expect("the report names the file it read");
        let same = |p: &Path| std::fs::canonicalize(p).unwrap();
        assert_eq!(same(Path::new(path)), same(&declared.0.join("freshet.json")));
        assert!(r.render_text().contains(&format!("functions declared outside dbt: {path}")));
    }

    // A volatile one: the column calling it is redrawn whenever its model rebuilds.
    let bucketing = |amount: &str| {
        let sql =
            format!("select id, {amount} as amount, \"db\".\"s\".\"bucket\"(id) as b from \"raw\".\"app\".\"orders\"");
        stg_and_marts(&sql).model(M::new("mart_b", "select b from \"db\".\"s\".\"stg\"").reads(&[&uid("stg")]))
    };
    let (then, now) = (bucketing("amount"), bucketing("amount * 100"));
    for (declared, expected) in [
        (None, &["stg", "mart_amounts"][..]),
        (Some(r#"{"volatile_functions": ["analytics.bucket"]}"#), &["stg", "mart_amounts", "mart_b"][..]),
    ] {
        let disk = OnDisk::new("volatile", &then, &now, declared);
        assert_eq!(rebuilt(&disk.explain(&disk.0).unwrap()), expected, "{declared:?}");
    }
}

/// `freshet.json` is read strictly: a misspelled list would otherwise be a project that
/// declares nothing, and a dbt project's warehouse is its manifest's adapter.
#[test]
fn a_freshet_json_with_a_warehouse_an_unknown_field_or_an_empty_name_is_refused() {
    let dbt = stg_and_marts("select id, amount from \"raw\".\"app\".\"orders\"");
    for (test, declared, says) in [
        ("warehouse", r#"{"warehouse": "postgres"}"#, "metadata.adapter_type"),
        ("misspelled", r#"{"volatile_function": ["f"]}"#, "unknown field `volatile_function`"),
        ("empty", r#"{"set_returning_functions": [" "]}"#, "an empty name in `set_returning_functions`"),
        ("not_json", "volatile_functions: [f]", "parsing"),
    ] {
        let disk = OnDisk::new(test, &dbt, &dbt, Some(declared));
        let err = format!("{:#}", disk.explain(&disk.0).unwrap_err());
        assert!(err.contains(says) && err.contains("freshet.json"), "{test}: {err}");
    }
}

/// The adapter is the warehouse, and decides how names are read: on Postgres, a model
/// re-cased is the model it was; an edit in it is narrowed by the names it means.
#[test]
fn a_re_cased_model_is_no_change_where_its_adapter_folds_names() {
    let lower = "select id, amount from \"raw\".\"app\".\"orders\"";
    let shouted = "SELECT ID, AMOUNT FROM \"raw\".\"app\".\"orders\"";
    for adapter in ["postgres", "snowflake"] {
        let r = compare(&stg_and_marts(lower).on(adapter), &stg_and_marts(shouted).on(adapter));
        assert_eq!(rebuilt(&r), Vec::<String>::new(), "{adapter}");
    }
    let edited = "SELECT ID, AMOUNT * 100 AS AMOUNT FROM \"raw\".\"app\".\"orders\"";
    let r = compare(&stg_and_marts(lower).on("postgres"), &stg_and_marts(edited).on("postgres"));
    assert_eq!(r.comparison.as_ref().unwrap().changed[0].columns, Some(vec!["amount".to_string()]));
    assert_eq!(rebuilt(&r), vec!["stg", "mart_amounts"]);
    // As written: without an adapter, on one Freshet does not know, or on two.
    for (before, after) in [(None, None), (Some("duckdb"), Some("duckdb")), (Some("postgres"), Some("snowflake"))] {
        let side = |sql, adapter: Option<&'static str>| match adapter {
            Some(a) => stg_and_marts(sql).on(a),
            None => stg_and_marts(sql),
        };
        let r = compare(&side(lower, before), &side(shouted, after));
        assert_eq!(rebuilt(&r), vec!["stg", "mart_amounts", "mart_ids"], "{before:?} -> {after:?}");
    }
}

#[test]
fn an_edit_to_a_filter_changes_every_column_so_every_reader_rebuilds() {
    let before = stg_and_marts("select id, amount from \"raw\".\"app\".\"orders\"");
    let after = stg_and_marts("select id, amount from \"raw\".\"app\".\"orders\" where amount > 0");
    let r = compare(&before, &after);
    let stg = &r.comparison.as_ref().unwrap().changed[0];
    assert_eq!(stg.columns, None);
    assert!(stg.all_columns_because.as_deref().unwrap().contains("structure"));
    assert_eq!(rebuilt(&r), vec!["stg", "mart_amounts", "mart_ids"]);
}

#[test]
fn a_changed_seed_changes_every_model_that_reads_it() {
    let with_seed = |contents: &str| {
        Dbt::default()
            .seed("fx", contents, &["ccy", "rate"])
            .model(M::new("rates", "select ccy, rate * 2 as doubled from \"db\".\"s\".\"fx\"").reads(&["seed.pkg.fx"]))
    };
    let r = compare(&with_seed("aaa"), &with_seed("bbb"));
    let changed = &r.comparison.as_ref().unwrap().changed;
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].because, vec!["input seed.pkg.fx"]);
}

#[test]
fn a_changed_macro_changes_every_model_that_calls_it_even_through_another_macro() {
    let with_macro = |body: &str| {
        Dbt::default()
            .macro_def("macro.pkg.cents", body, &[])
            .macro_def("macro.pkg.money", "{{ cents(x) }}", &["macro.pkg.cents"])
            .model(M::new("priced", "select 1 as price").calls(&["macro.pkg.money"]))
            .model(M::new("plain", "select 1 as id"))
    };
    let r = compare(&with_macro("x / 100"), &with_macro("x / 100.0"));
    let changed = &r.comparison.as_ref().unwrap().changed;
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].model, "priced");
    assert_eq!(changed[0].because, vec!["macro macro.pkg.money"]);
}

#[test]
fn a_materialization_change_is_a_change() {
    let with = |m: &str| Dbt::default().model(M::new("t", "select 1 as id").materialized(m));
    let r = compare(&with("view"), &with("table"));
    assert_eq!(r.comparison.as_ref().unwrap().changed[0].because, vec!["materialized: view -> table"]);
}

/// `stg_and_marts`, its staging model named `stg` with the SQL `stg_sql`, and
/// `mart_ids` materialized as `ids_as`.
fn renamed(stg: &str, stg_sql: &str, ids_as: &str) -> Dbt {
    let from = format!("\"db\".\"s\".\"{stg}\"");
    Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(M::new(stg, stg_sql).reads(&["source.pkg.app.orders"]))
        .model(M::new("mart_ids", &format!("select id from {from}")).reads(&[&uid(stg)]).materialized(ids_as))
        .model(M::new("mart_amounts", &format!("select sum(amount) as total from {from}")).reads(&[&uid(stg)]))
}

/// A model renamed and otherwise left as it was is built under its new name and
/// reaches no column of what reads it. A reader that names it there and is otherwise
/// as it was is not built again, unless the warehouse may keep its SQL, which names the
/// old relation: a view, a materialized view, a materialization Freshet does not know.
#[test]
fn a_renamed_model_is_built_alone_and_its_readers_follow_unless_they_are_views() {
    const STG: &str = "select id, amount from \"raw\".\"app\".\"orders\"";
    let r = compare(&renamed("stg", STG, "table"), &renamed("stg_lines", STG, "table"));
    let c = r.comparison.as_ref().unwrap();
    assert_eq!(rebuilt(&r), vec!["stg_lines"]);
    assert_eq!(c.changed.len(), 1, "{:?}", c.changed);
    assert_eq!(c.changed[0].because, vec!["renamed from `stg`"]);
    assert_eq!(c.changed[0].columns, Some(Vec::new()));
    assert_eq!(c.removed, vec!["stg"]);

    let r = compare(&renamed("stg", STG, "incremental"), &renamed("stg_lines", STG, "incremental"));
    assert_eq!(rebuilt(&r), vec!["stg_lines"]);
    for kept in ["view", "materialized_view", "dynamic_table"] {
        let r = compare(&renamed("stg", STG, kept), &renamed("stg_lines", STG, kept));
        assert_eq!(rebuilt(&r), vec!["stg_lines", "mart_ids"], "{kept}");
    }
}

/// A model renamed and edited at once: what reads it shows which model it was, and the
/// edit is read against that one, so a reader of only what the edit left alone follows,
/// unless it is a view. Built some other way than the model it replaced, it is a new
/// model, which changes every column.
#[test]
fn a_model_renamed_and_edited_reaches_what_its_edit_does() {
    const STG: &str = "select id, amount from \"raw\".\"app\".\"orders\"";
    let edited = "select id, amount * 100 as amount from \"raw\".\"app\".\"orders\"";
    let r = compare(&renamed("stg", STG, "table"), &renamed("stg_lines", edited, "table"));
    assert_eq!(rebuilt(&r), vec!["stg_lines", "mart_amounts"]);
    let stg = r.comparison.as_ref().unwrap().changed.iter().find(|c| c.model == "stg_lines").unwrap();
    assert_eq!(stg.because, vec!["renamed from `stg`, and edited"]);
    assert_eq!(stg.columns, Some(vec!["amount".to_string()]));

    let r = compare(&renamed("stg", STG, "view"), &renamed("stg_lines", edited, "view"));
    assert_eq!(rebuilt(&r), vec!["stg_lines", "mart_amounts", "mart_ids"]);
    let stg = r.comparison.as_ref().unwrap().changed.iter().find(|c| c.model == "stg_lines").unwrap();
    assert_eq!(stg.because, vec!["renamed from `stg`, and edited"]);

    let as_view = Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(M::new("stg_lines", edited).reads(&["source.pkg.app.orders"]).materialized("view"))
        .model(M::new("mart_ids", "select id from \"db\".\"s\".\"stg_lines\"").reads(&[&uid("stg_lines")]))
        .model(
            M::new("mart_amounts", "select sum(amount) as total from \"db\".\"s\".\"stg_lines\"")
                .reads(&[&uid("stg_lines")]),
        );
    let r = compare(&renamed("stg", STG, "table"), &as_view);
    assert_eq!(rebuilt(&r), vec!["stg_lines", "mart_amounts", "mart_ids"]);
    let stg = r.comparison.as_ref().unwrap().changed.iter().find(|c| c.model == "stg_lines").unwrap();
    assert_eq!(stg.because, vec!["new model"]);
}

/// A chain `stg` → `mart` → `report` under the names given, `stg` computing `id` as `id`.
fn chain(stg: &str, mart: &str, id: &str) -> Dbt {
    let read = |name: &str| format!("\"db\".\"s\".\"{name}\"");
    let stg_sql = format!("select {id} as id, amount from \"raw\".\"app\".\"orders\"");
    Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(M::new(stg, &stg_sql).reads(&["source.pkg.app.orders"]))
        .model(M::new(mart, &format!("select amount from {}", read(stg))).reads(&[&uid(stg)]))
        .model(M::new("report", &format!("select amount as x from {}", read(mart))).reads(&[&uid(mart)]))
}

/// Read by what reads them, a copy is its model renamed, and an edited link at the head
/// of a chain of renames is found through the renamed link that reads it.
#[test]
fn a_copy_and_a_chain_with_an_edited_link_are_read_by_what_reads_them() {
    const STG: &str = "select id, amount from \"raw\".\"app\".\"orders\"";
    let copies = Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(M::new("stg_a", STG).reads(&["source.pkg.app.orders"]))
        .model(M::new("stg_b", STG).reads(&["source.pkg.app.orders"]))
        .model(M::new("mart_ids", "select id from \"db\".\"s\".\"stg_a\"").reads(&[&uid("stg_a")]))
        .model(
            M::new("mart_amounts", "select sum(amount) as total from \"db\".\"s\".\"stg_a\"")
                .reads(&[&uid("stg_a")]),
        );
    let r = compare(&renamed("stg", STG, "table"), &copies);
    assert_eq!(rebuilt(&r), vec!["stg_a", "stg_b"]);
    let stg = r.comparison.as_ref().unwrap().changed.iter().find(|c| c.model == "stg_a").unwrap();
    assert_eq!(stg.because, vec!["renamed from `stg`"]);

    let r = compare(&chain("stg", "mart", "id"), &chain("stg_lines", "mart_lines", "id + 0"));
    assert_eq!(rebuilt(&r), vec!["stg_lines", "mart_lines"], "report reads only what the edit left alone");
    let changed = &r.comparison.as_ref().unwrap().changed;
    let because = |m: &str| changed.iter().find(|c| c.model == m).unwrap().because.clone();
    assert_eq!(because("stg_lines"), vec!["renamed from `stg`, and edited"]);
    assert_eq!(because("mart_lines"), vec!["renamed from `mart`"]);
}

/// A pair is taken only when what reads the new model agrees on one removed model, and
/// no other new model is shown for that one.
#[test]
fn a_replacement_its_readers_disagree_on_is_not_taken() {
    const STG: &str = "select id, amount from \"raw\".\"app\".\"orders\"";
    const EDITED: &str = "select id, amount * 100 as amount from \"raw\".\"app\".\"orders\"";
    let stg = |name: &str, sql: &str| M::new(name, sql).reads(&["source.pkg.app.orders"]);
    let reader = |name: &str, column: &str, of: &str| {
        M::new(name, &format!("select {column} as x from \"db\".\"s\".\"{of}\"")).reads(&[&uid(of)])
    };
    let sorted = |mut models: Vec<String>| {
        models.sort();
        models
    };
    let because = |r: &ExplainReport, m: &str| {
        r.comparison.as_ref().unwrap().changed.iter().find(|c| c.model == m).unwrap().because.clone()
    };

    // Two removed models, both read now through one new model.
    let then = Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(stg("stg", STG))
        .model(stg("stg_old", "select id, amount from \"raw\".\"app\".\"orders\" where id > 0"))
        .model(reader("mart", "amount", "stg"))
        .model(reader("ids", "id", "stg_old"));
    let now = Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(stg("stg_lines", EDITED))
        .model(reader("mart", "amount", "stg_lines"))
        .model(reader("ids", "id", "stg_lines"));
    let r = compare(&then, &now);
    assert_eq!(sorted(rebuilt(&r)), ["ids", "mart", "stg_lines"]);
    assert_eq!(because(&r, "stg_lines"), vec!["new model"]);

    // One removed model, read now through two new ones.
    let then = Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(stg("stg", STG))
        .model(reader("mart", "amount", "stg"))
        .model(reader("ids", "id", "stg"));
    let now = Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(stg("stg_a", EDITED))
        .model(stg("stg_b", "select id, amount * 3 as amount from \"raw\".\"app\".\"orders\""))
        .model(reader("mart", "amount", "stg_a"))
        .model(reader("ids", "id", "stg_b"));
    let r = compare(&then, &now);
    assert_eq!(sorted(rebuilt(&r)), ["ids", "mart", "stg_a", "stg_b"]);
    assert_eq!(because(&r, "stg_a"), vec!["new model"]);
    assert_eq!(because(&r, "stg_b"), vec!["new model"]);
}

/// `stg` as `stg_sql`, `mart_amounts` summing its column `amount` and materialized as
/// `amounts_as`, and `mart_ids`.
fn summing(stg_sql: &str, amount: &str, amounts_as: &str) -> Dbt {
    let sum = format!("select sum({amount}) as total from \"db\".\"s\".\"stg\"");
    Dbt::default()
        .source("app", "orders", &["id", "amount"])
        .model(M::new("stg", stg_sql).reads(&["source.pkg.app.orders"]))
        .model(M::new("mart_ids", "select id from \"db\".\"s\".\"stg\"").reads(&[&uid("stg")]))
        .model(M::new("mart_amounts", &sum).reads(&[&uid("stg")]).materialized(amounts_as))
}

/// A column renamed and otherwise as it was reaches nothing: its model is built, and a
/// reader that only switched to the new name is not, unless the warehouse may keep its
/// SQL. The old name is read back from the columns the model had, so a computed column
/// renamed is read as one too.
#[test]
fn a_renamed_column_reaches_nothing_and_its_readers_follow_unless_they_are_views() {
    const PASSED: &str = "select id, amount from \"raw\".\"app\".\"orders\"";
    const PASSED_AS: &str = "select id, amount as amount_usd from \"raw\".\"app\".\"orders\"";
    let r = compare(&summing(PASSED, "amount", "table"), &summing(PASSED_AS, "amount_usd", "table"));
    assert_eq!(rebuilt(&r), vec!["stg"]);
    let c = r.comparison.as_ref().unwrap();
    assert_eq!(c.changed.len(), 1, "{:?}", c.changed);
    assert_eq!(c.changed[0].columns, Some(Vec::new()));

    const COMPUTED: &str = "select id, amount * 100 as cents from \"raw\".\"app\".\"orders\"";
    const COMPUTED_AS: &str = "select id, amount * 100 as amount_cents from \"raw\".\"app\".\"orders\"";
    let r = compare(&summing(COMPUTED, "cents", "table"), &summing(COMPUTED_AS, "amount_cents", "table"));
    assert_eq!(rebuilt(&r), vec!["stg"]);

    for kept in ["view", "materialized_view"] {
        let r = compare(&summing(PASSED, "amount", kept), &summing(PASSED_AS, "amount_usd", kept));
        assert_eq!(rebuilt(&r), vec!["stg", "mart_amounts"], "{kept}");
    }

    // A reader still naming the old name reads nothing now: every column counts.
    let r = compare(&summing(PASSED, "amount", "table"), &summing(PASSED_AS, "amount", "table"));
    assert_eq!(rebuilt(&r), vec!["stg", "mart_amounts", "mart_ids"]);
}

#[test]
fn an_ephemeral_model_is_never_counted_as_a_rebuild() {
    let with = |expr: &str| {
        let flags = format!("select id, {expr} as is_x from \"raw\".\"app\".\"events\"");
        Dbt::default()
            .source("app", "events", &["id", "kind"])
            .model(
                M::new("flags", &flags)
                    .reads(&["source.pkg.app.events"])
                    .materialized("ephemeral")
                    .set("relation_name", Value::Null),
            )
            .model(
                M::new("counts", &format!("with __dbt__cte__flags as ({flags}) select count(id) as n from __dbt__cte__flags"))
                    .reads(&[&uid("flags")]),
            ) // a reader, so a change to the ephemeral model has somewhere to go
    };
    let r = compare(&with("kind = 'x'"), &with("kind = 'y'"));
    assert_eq!(r.graph.ephemeral, 1);
    assert_eq!(rebuilt(&r), vec!["counts"], "the ephemeral model changed, but only its reader is built");
}

// ------------------------------------------------------------ the artifacts --

#[test]
fn run_results_written_by_a_compile_are_not_a_run() {
    let dbt = Dbt::default().model(M::new("t", "select 1 as id"));
    let run_results: RunResults = serde_json::from_value(json!({
        "args": {"which": "compile"},
        "results": [{"unique_id": uid("t"), "status": "success"}],
    }))
    .unwrap();
    let r = explain(&dbt.manifest(), Some(&dbt.manifest()), Some(&run_results), Artifacts::default());
    assert_eq!((r.last_run.source.as_str(), r.last_run.command.as_deref()), ("every_model", Some("compile")));
    assert!(r.notes.iter().any(|n| n.contains("`dbt compile`")));
}

#[test]
fn a_skipped_model_is_not_counted_as_built() {
    let dbt = Dbt::default().model(M::new("a", "select 1 as id")).model(M::new("b", "select 1 as id"));
    let run_results: RunResults = serde_json::from_value(json!({
        "args": {"which": "run"},
        "results": [
            {"unique_id": uid("a"), "status": "success"},
            {"unique_id": uid("b"), "status": "skipped"},
            {"unique_id": uid("gone"), "status": "success"},
        ],
    }))
    .unwrap();
    let r = explain(&dbt.manifest(), None, Some(&run_results), Artifacts::default());
    assert_eq!((r.last_run.models, r.last_run.not_in_manifest), (1, 1));
}

#[test]
fn fields_the_reader_does_not_know_and_nulls_where_dbt_allows_them_are_ignored() {
    let manifest = Manifest::from_slice(
        br#"{
            "metadata": {"dbt_schema_version": "https://schemas.getdbt.com/dbt/manifest/v99.json", "shiny": true},
            "nodes": {
                "model.pkg.t": {
                    "unique_id": "model.pkg.t", "resource_type": "model", "name": "t", "package_name": "pkg",
                    "alias": null, "database": null, "schema": "s", "relation_name": null,
                    "raw_code": "select 1 as id", "compiled_code": null, "language": "sql",
                    "config": {"materialized": "table", "some_future_knob": [1, 2]},
                    "depends_on": {"macros": [], "nodes": []}, "columns": null, "version": null,
                    "a_field_from_dbt_2": {"nested": true}
                }
            },
            "sources": {}, "macros": {}, "semantic_models": {"whatever": {}}
        }"#,
    )
    .unwrap();
    let p = DbtProject::build(&manifest);
    assert_eq!(p.models["t"].basis, SqlBasis::Raw);
    assert_eq!(p.models["t"].lineage, Lineage::Columns);
}
