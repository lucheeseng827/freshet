//! `project.json`'s `schema` through the real binary: once it names the schema the
//! models are built in, a name qualified with another schema is no model, whatever its
//! last identifier, and a source declared under its schema is that table. A project
//! that names none reads such a name as the model, as before; an empty one stops every
//! command that loads the project.
//!
//! How a qualified name resolves is pinned in `freshet-sql`. What is asserted here is
//! the CLI's half: that it reads the file.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn project(case: &str, settings: Option<&str>) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("freshet-schema-{case}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write(&dir, "stg_orders.sql", "select id, amount from raw_orders");
    // Another schema's table that shares the model's name.
    write(&dir, "report.sql", "select id, amount from elsewhere.stg_orders");
    write(&dir, "sources.json", r#"{"raw_orders": ["id", "amount"], "elsewhere.stg_orders": ["id", "amount"]}"#);
    if let Some(settings) = settings {
        write(&dir, "project.json", settings);
    }
    dir
}

fn write(dir: &Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), body).unwrap();
}

fn freshet(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_freshet")).args(args).output().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Commit a plan of the project as it is, double `stg_orders.amount`, and plan again:
/// what rebuilds, and what the plan said on stderr.
fn rebuilt_after_the_edit(dir: &Path) -> (Vec<String>, String) {
    let (d, state) = (dir.to_str().unwrap(), dir.join("state.json"));
    let s = state.to_str().unwrap();
    let committed = freshet(&["plan", "--project", d, "--state", s, "--commit"]);
    assert!(committed.status.success(), "{}", stderr(&committed));
    write(dir, "stg_orders.sql", "select id, amount * 2 as amount from raw_orders");
    let out = freshet(&["plan", "--project", d, "--state", s, "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let models = plan["models"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap().to_string());
    (models.collect(), stderr(&out))
}

#[test]
fn a_name_in_another_schema_is_no_model_once_the_models_schema_is_named() {
    let dir = project("named", Some(r#"{"warehouse": "postgres", "schema": "analytics"}"#));
    let (rebuilt, err) = rebuilt_after_the_edit(&dir);
    assert_eq!(rebuilt, ["stg_orders"]);
    assert!(err.is_empty(), "the source declared under its schema is the table report reads: {err}");
    let _ = std::fs::remove_dir_all(&dir);

    // Named in the models' own schema, in any case, it is the model again.
    let dir = project("own", Some(r#"{"warehouse": "postgres", "schema": "analytics"}"#));
    write(&dir, "report.sql", "select id, amount from ANALYTICS.stg_orders");
    assert_eq!(rebuilt_after_the_edit(&dir).0, ["stg_orders", "report"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_project_that_names_no_schema_reads_the_name_as_the_model() {
    let dir = project("unnamed", Some(r#"{"warehouse": "postgres"}"#));
    assert_eq!(rebuilt_after_the_edit(&dir).0, ["stg_orders", "report"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_schema_stops_every_command_that_loads_the_project() {
    let dir = project("empty", Some(r#"{"schema": " "}"#));
    let d = dir.to_str().unwrap();
    for args in [vec!["plan", "--project", d, "--json"], vec!["graph", "--project", d]] {
        let out = freshet(&args);
        assert!(!out.status.success(), "{args:?}");
        let err = stderr(&out);
        assert!(err.contains("project.json") && err.contains("an empty `schema`"), "{args:?}: {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
