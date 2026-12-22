//! Edges of the command line the web series ran into on 0.4.1: a reader that leaves
//! early, a flag that needs another, and a restatement that names nothing or names a
//! key its model cannot have.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

fn project(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("freshet-edges-{case}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write(&dir, "events.sql", "select dt, n from raw_events");
    write(&dir, "rolling.sql", "select dt, n from events");
    write(&dir, "sources.json", r#"{"raw_events": ["dt", "n"]}"#);
    write(&dir, "materializations.json", r#"{"events": "incremental", "rolling": "incremental"}"#);
    write(
        &dir,
        "incremental.json",
        r#"{"models": {"events": {"grain": "Day"}, "rolling": {"grain": "Day", "edges": {"events": {"window": 2}}}}}"#,
    );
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

/// `freshet plan | head` on 0.4.1 panicked on the write after `head` left (exit 101,
/// four runs in five). It now ends the way `cat` does: quietly, by SIGPIPE.
#[cfg(unix)]
#[test]
fn a_reader_that_leaves_early_ends_the_plan_quietly() {
    use std::os::unix::process::ExitStatusExt;
    let dir = project("pipe");
    let state = dir.join("state.json");
    for _ in 0..5 {
        let mut child = Command::new(env!("CARGO_BIN_EXE_freshet"))
            .args(["plan", "--project", dir.to_str().unwrap(), "--state", state.to_str().unwrap()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The reader goes before the plan is printed.
        drop(child.stdout.take());
        let mut err = String::new();
        child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
        let status = child.wait().unwrap();
        assert!(!err.contains("panicked"), "{err}");
        assert_ne!(status.code(), Some(101), "{err}");
        // Either the plan was all written before the pipe closed (exit 0) or the write
        // after it met SIGPIPE.
        assert!(status.success() || status.signal() == Some(libc_sigpipe()), "{status:?}: {err}");
    }
}

#[cfg(unix)]
fn libc_sigpipe() -> i32 {
    13
}

#[test]
fn recreate_and_schema_say_they_need_sql() {
    let help = String::from_utf8_lossy(&freshet(&["plan", "--help"]).stdout).into_owned();
    let flags: Vec<&str> = help
        .split("\n\n")
        .filter(|f| f.trim_start().starts_with("--recreate") || f.trim_start().starts_with("--schema"))
        .collect();
    assert_eq!(flags.len(), 2, "{help}");
    assert!(flags.iter().all(|f| f.contains("Needs `--sql`")), "{flags:?}");

    let dir = project("recreate");
    let out = freshet(&["plan", "--project", dir.to_str().unwrap(), "--recreate", "events"]);
    assert_eq!(out.status.code(), Some(2), "a usage error: {}", stderr(&out));
    assert!(stderr(&out).contains("--sql"), "{}", stderr(&out));
}

/// With no partitions, 0.4.1 planned every model whole and priced the incremental
/// ones at zero (`2.000 CU planned, 3.000 CU (60%) avoided` on the shop).
#[test]
fn a_restatement_names_its_partitions() {
    let dir = project("none");
    let out = freshet(&["restate", "--project", dir.to_str().unwrap(), "--model", "events"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("--partitions"), "{}", stderr(&out));
}

/// A key the model's grain cannot have is refused, with or without `--sql`, and is
/// never recorded as owed; a range is every day in it, as `freshet move` reads it.
#[test]
fn a_restatement_takes_ranges_and_refuses_keys_off_its_grain() {
    let dir = project("keys");
    let state = dir.join("state.json");
    let (p, st) = (dir.to_str().unwrap(), state.to_str().unwrap());
    for bad in ["2026-13-45", "2026-02-30", "2026-12-07..2026-12-01"] {
        let out = freshet(&["restate", "--project", p, "--model", "events", "--partitions", bad, "--state", st]);
        assert_eq!(out.status.code(), Some(1), "{bad}: {}", stderr(&out));
        assert!(!state.exists(), "{bad}: nothing recorded as owed");
    }
    let off = freshet(&["restate", "--project", p, "--model", "events", "--partitions", "2026-13-45"]);
    assert!(stderr(&off).contains("partitioned by Day") && stderr(&off).contains("2026-13-45"), "{}", stderr(&off));

    let week = "2026-12-01..2026-12-03";
    let out = freshet(&["restate", "--project", p, "--model", "events", "--partitions", week, "--json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    let models = plan["models"].as_array().unwrap();
    let unit = |model: &str| models.iter().find(|m| m["name"] == model).unwrap()["unit"].clone();
    assert_eq!(unit("events"), serde_json::json!({"partitions": ["2026-12-01", "2026-12-02", "2026-12-03"]}));
    // The two-day window carries the last day one further.
    let days = serde_json::json!({"partitions": ["2026-12-01", "2026-12-02", "2026-12-03", "2026-12-04"]});
    assert_eq!(unit("rolling"), days);
}
