//! Calls to a function Freshet does not know, through the real binary: named on stderr
//! and on the plan (contract v12) by every command that loads a project, never refused
//! by `--strict-refs`, and silenced by declaring the function in `project.json`.
//!
//! Which calls count, and the built-in lists, are pinned in `freshet-sql`; the wording
//! in `freshet-embed`. What is asserted here is the CLI's half.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn project(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("freshet-unknown-fn-{case}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write(&dir, "stg.sql", "select a, upper(b) as b from raw");
    // A project's own function: Freshet cannot tell whether it returns rows.
    write(&dir, "mart.sql", "select a, explode_tags(b) as tag from stg");
    write(&dir, "sources.json", r#"{"raw": ["a", "b"]}"#);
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

const NAMED: &str = "model `mart` calls `explode_tags` in a select list, a function Freshet does not know";

#[test]
fn an_unknown_function_is_warned_about_on_stderr_and_the_plan_and_strict_refs_plans_it() {
    let dir = project("warn");
    let (d, state) = (dir.to_str().unwrap(), dir.join("state.json"));
    let s = state.to_str().unwrap();
    for strict in [false, true] {
        let mut args = vec!["plan", "--project", d, "--state", s, "--json"];
        if strict {
            args.push("--strict-refs");
        }
        let out = freshet(&args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        let err = stderr(&out);
        assert!(err.contains(&format!("warning: {NAMED}")), "{err}");
        assert!(err.contains("declare it in set_returning_functions"), "{err}");
        assert!(!err.contains("`upper`"), "a built-in function is known: {err}");
        let plan: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
        let warnings = plan["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "{plan}");
        assert_eq!(warnings[0]["code"], "unknown_function");
        let (model, function) = (warnings[0]["model"].as_str(), warnings[0]["function"].as_str());
        assert_eq!((model, function), (Some("mart"), Some("explode_tags")));
        assert_eq!(
            (warnings[0]["table"].as_str(), warnings[0]["candidates"].as_array().map(Vec::len)),
            (Some(""), Some(0))
        );
    }
    let out = freshet(&["graph", "--project", d]);
    assert!(stderr(&out).contains(NAMED), "graph loads the project too: {}", stderr(&out));
}

#[test]
fn declaring_the_function_either_way_silences_it() {
    for (case, declared) in [
        ("scalar", r#"{"scalar_functions": ["explode_tags"]}"#),
        ("rows", r#"{"set_returning_functions": ["explode_tags"]}"#),
    ] {
        let dir = project(case);
        write(&dir, "project.json", declared);
        let (d, state) = (dir.to_str().unwrap(), dir.join("state.json"));
        let out = freshet(&["plan", "--project", d, "--state", state.to_str().unwrap(), "--json"]);
        assert!(out.status.success(), "{case}: {}", stderr(&out));
        assert!(stderr(&out).is_empty(), "{case}: {}", stderr(&out));
        let plan: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
        assert!(plan.get("warnings").is_none(), "{case}: {plan}");
    }
}

#[test]
fn an_empty_scalar_function_name_is_refused() {
    let dir = project("empty");
    write(&dir, "project.json", r#"{"scalar_functions": [" "]}"#);
    let out = freshet(&["graph", "--project", dir.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("scalar_functions"), "{}", stderr(&out));
}
