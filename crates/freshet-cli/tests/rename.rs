//! A renamed model or column through the real binary: `freshet plan` builds its model
//! alone (a model renamed and edited, with what its edit reaches), says so, and the
//! commit re-keys what reads it, so the next plan is empty.
//!
//! Which renames are followed, and which readers, is pinned in `freshet-fingerprint`,
//! and the plans in `freshet-embed`. What is asserted here is the CLI's half: the notes
//! it prints, and the state it commits.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("freshet-rename-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write(&dir, "stg.sql", "select id, amount from raw_orders");
    write(&dir, "mart.sql", "select sum(amount) as total from stg");
    write(&dir, "ids.sql", "select id from stg");
    write(&dir, "sources.json", r#"{"raw_orders": ["id", "amount"]}"#);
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

fn planned(out: &Output) -> Vec<String> {
    assert!(out.status.success(), "{}", stderr(out));
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    plan["models"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap().to_string()).collect()
}

#[test]
fn a_renamed_model_is_built_alone_and_the_commit_re_keys_its_readers() {
    let dir = project("model");
    let (d, state) = (dir.to_str().unwrap(), dir.join("state.json"));
    let s = state.to_str().unwrap();
    let committed = freshet(&["plan", "--project", d, "--state", s, "--commit"]);
    assert!(committed.status.success(), "{}", stderr(&committed));

    std::fs::remove_file(dir.join("stg.sql")).unwrap();
    write(&dir, "stg_lines.sql", "select id, amount from raw_orders");
    write(&dir, "mart.sql", "select sum(amount) as total from stg_lines");
    write(&dir, "ids.sql", "select id from stg_lines");
    let out = freshet(&["plan", "--project", d, "--state", s, "--json"]);
    assert_eq!(planned(&out), ["stg_lines"]);
    let said = stderr(&out);
    assert!(said.contains("note: `stg` is now `stg_lines`: built under its new name"), "{said}");
    assert!(said.contains("note: 2 model(s) read a renamed model or column under its new name"), "{said}");

    let committed = freshet(&["plan", "--project", d, "--state", s, "--commit"]);
    assert!(committed.status.success(), "{}", stderr(&committed));
    let again = freshet(&["plan", "--project", d, "--state", s, "--json"]);
    assert_eq!(planned(&again), Vec::<String>::new(), "re-keyed by the commit");
    assert!(!stderr(&again).contains("renamed"), "{}", stderr(&again));
}

#[test]
fn a_renamed_column_rebuilds_its_model_alone_and_the_commit_re_keys_its_readers() {
    let dir = project("column");
    let (d, state) = (dir.to_str().unwrap(), dir.join("state.json"));
    let s = state.to_str().unwrap();
    let committed = freshet(&["plan", "--project", d, "--state", s, "--commit"]);
    assert!(committed.status.success(), "{}", stderr(&committed));

    write(&dir, "stg.sql", "select id, amount as amount_cents from raw_orders");
    write(&dir, "mart.sql", "select sum(amount_cents) as total from stg");
    let out = freshet(&["plan", "--project", d, "--state", s, "--json"]);
    assert_eq!(planned(&out), ["stg"]);
    let said = stderr(&out);
    assert!(said.contains("note: `stg`.`amount` is now `amount_cents`: a renamed column"), "{said}");
    assert!(said.contains("note: 1 model(s) read a renamed model or column under its new name"), "{said}");

    let committed = freshet(&["plan", "--project", d, "--state", s, "--commit"]);
    assert!(committed.status.success(), "{}", stderr(&committed));
    let again = freshet(&["plan", "--project", d, "--state", s, "--json"]);
    assert_eq!(planned(&again), Vec::<String>::new(), "re-keyed by the commit");
}

#[test]
fn a_model_renamed_and_edited_rebuilds_what_its_edit_reaches() {
    let dir = project("edited");
    let (d, state) = (dir.to_str().unwrap(), dir.join("state.json"));
    let s = state.to_str().unwrap();
    let committed = freshet(&["plan", "--project", d, "--state", s, "--commit"]);
    assert!(committed.status.success(), "{}", stderr(&committed));

    std::fs::remove_file(dir.join("stg.sql")).unwrap();
    write(&dir, "stg_lines.sql", "select id, amount * 2 as amount from raw_orders");
    write(&dir, "mart.sql", "select sum(amount) as total from stg_lines");
    write(&dir, "ids.sql", "select id from stg_lines");
    let out = freshet(&["plan", "--project", d, "--state", s, "--json"]);
    assert_eq!(planned(&out), ["stg_lines", "mart"], "ids reads only what the edit left alone");
    let said = stderr(&out);
    assert!(said.contains("note: `stg` is now `stg_lines`, and edited: built under its new name"), "{said}");
    assert!(said.contains("note: 2 model(s) read a renamed model or column under its new name"), "{said}");

    let committed = freshet(&["plan", "--project", d, "--state", s, "--commit"]);
    assert!(committed.status.success(), "{}", stderr(&committed));
    let again = freshet(&["plan", "--project", d, "--state", s, "--json"]);
    assert_eq!(planned(&again), Vec::<String>::new(), "re-keyed by the commit");
}
