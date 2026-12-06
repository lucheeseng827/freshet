//! `project.json`'s warehouse through the real binary: a project that names it plans
//! a re-cased model as no edit, one that does not compares names as written, and a
//! warehouse or field the CLI does not know stops every command that loads a project.
//!
//! How each warehouse reads a name is pinned in `freshet-sql`, and the plans it gives
//! in `freshet-embed`. What is asserted here is the CLI's half: that it reads the file.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn project(case: &str, settings: Option<&str>) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("freshet-warehouse-{case}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write(&dir, "stg.sql", "select id, amount from raw_orders");
    write(&dir, "mart.sql", "select amount from stg");
    write(&dir, "sources.json", r#"{"raw_orders": ["id", "amount"]}"#);
    if let Some(settings) = settings {
        write(&dir, "project.json", settings);
    }
    dir
}

/// The same project, every name in upper case: the same models on PostgreSQL.
fn shout(dir: &Path) {
    write(dir, "stg.sql", "SELECT ID, AMOUNT FROM RAW_ORDERS");
    write(dir, "mart.sql", "SELECT AMOUNT FROM STG");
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

/// Commit a plan of the project as it is, re-case it, and plan again: what rebuilds.
fn rebuilt_after_re_casing(dir: &Path) -> Vec<String> {
    let (d, state) = (dir.to_str().unwrap(), dir.join("state.json"));
    let s = state.to_str().unwrap();
    let committed = freshet(&["plan", "--project", d, "--state", s, "--commit"]);
    assert!(committed.status.success(), "{}", stderr(&committed));
    shout(dir);
    let out = freshet(&["plan", "--project", d, "--state", s, "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    plan["models"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap().to_string()).collect()
}

#[test]
fn a_re_cased_project_rebuilds_nothing_on_the_warehouse_it_names() {
    let dir = project("postgres", Some(r#"{"warehouse": "postgres"}"#));
    assert_eq!(rebuilt_after_re_casing(&dir), Vec::<String>::new());
}

#[test]
fn without_project_json_names_are_compared_as_written() {
    let dir = project("unsaid", None);
    assert_eq!(rebuilt_after_re_casing(&dir), ["stg", "mart"]);
}

#[test]
fn fingerprints_read_names_as_the_warehouse_does() {
    let dir = project("fingerprint", Some(r#"{"warehouse": "postgres"}"#));
    let d = dir.to_str().unwrap();
    let before = freshet(&["fingerprint", "--project", d]);
    assert!(before.status.success(), "{}", stderr(&before));
    shout(&dir);
    let after = freshet(&["fingerprint", "--project", d]);
    assert_eq!(String::from_utf8_lossy(&after.stdout), String::from_utf8_lossy(&before.stdout));
}

#[test]
fn an_unknown_warehouse_or_field_stops_every_command_that_loads_the_project() {
    for (case, settings, said) in [
        ("unknown", r#"{"warehouse": "oracle"}"#, "unknown warehouse `oracle` (expected postgres|redshift|"),
        ("misspelled", r#"{"warehose": "postgres"}"#, "unknown field `warehose`"),
    ] {
        let dir = project(case, Some(settings));
        let d = dir.to_str().unwrap();
        let state = dir.join("state.json");
        for args in [
            vec!["plan", "--project", d, "--state", state.to_str().unwrap()],
            vec!["graph", "--project", d],
            vec!["fingerprint", "--project", d],
        ] {
            let out = freshet(&args);
            assert!(!out.status.success(), "{args:?} accepted {settings}");
            let err = stderr(&out);
            assert!(err.contains(said) && err.contains("project.json"), "{args:?}: {err}");
        }
    }
}
