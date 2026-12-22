//! `--watch` on a real directory: an edit is a reload, a broken edit keeps the
//! previous project serving, a file the project does not read reloads nothing, and
//! dropping the watch stops it. `project.json` is the project's too.

#![cfg(feature = "watch")]

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use freshet_serve::{watch, ProjectCache, ProjectFiles, Request, Response};

fn dir(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("freshet-watch-{case}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), body).unwrap();
}

/// A loaded cache over `dir`, and a watch on it reporting each reload to the channel.
fn watched(dir: &Path) -> (Arc<ProjectCache>, mpsc::Receiver<Response>, watch::Watching) {
    write(dir, "sources.json", r#"{"raw": ["a", "b"]}"#);
    write(dir, "stg.sql", "select a, b from raw");
    write(dir, "mart.sql", "select a from stg");
    let files = ProjectFiles {
        dir: dir.to_path_buf(),
        sources: Some(dir.join("sources.json")),
        materializations: None,
        incremental: None,
        costs: None,
    };
    let cache = Arc::new(ProjectCache::new());
    assert!(matches!(cache.handle(files.reload_request().unwrap()), Response::Reloaded { .. }));
    let (tx, rx) = mpsc::channel();
    let watching = watch::start(cache.clone(), files, Duration::from_millis(50), move |r| {
        let _ = tx.send(r.clone());
    })
    .unwrap();
    (cache, rx, watching)
}

fn next(rx: &mpsc::Receiver<Response>) -> Response {
    rx.recv_timeout(Duration::from_secs(10)).expect("a reload within 10 s of the edit")
}

fn graph(cache: &ProjectCache) -> Vec<String> {
    match cache.handle(Request::Graph) {
        Response::Graph { order, .. } => order,
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_edit_is_a_reload_and_a_broken_one_keeps_the_previous_project() {
    let d = dir("edit");
    let (cache, rx, _watching) = watched(&d);
    let before = cache.revision();

    write(&d, "mart.sql", "select a, b as bb from stg");
    match next(&rx) {
        Response::Reloaded { reparsed, full_rebuild, .. } => {
            assert_eq!((reparsed, full_rebuild), (1, false), "only the edited model is reparsed");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(cache.revision(), before + 1);

    // Caught mid-edit: the reload fails, and the last good project keeps serving.
    write(&d, "mart.sql", "selec a from");
    assert!(matches!(next(&rx), Response::Error { .. }));
    assert_eq!(cache.revision(), before + 1);
    assert_eq!(graph(&cache), ["stg", "mart"]);

    // A new model and a changed source file are reloads too.
    write(&d, "mart.sql", "select a from stg");
    write(&d, "extra.sql", "select b from raw");
    assert!(matches!(next(&rx), Response::Reloaded { .. }));
    while rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
    assert!(graph(&cache).contains(&"extra".to_string()));
    write(&d, "sources.json", r#"{"raw": ["a", "b", "c"]}"#);
    assert!(matches!(next(&rx), Response::Reloaded { full_rebuild: true, .. }));
}

#[test]
fn a_file_the_project_does_not_read_reloads_nothing_and_dropping_the_watch_stops_it() {
    let d = dir("quiet");
    let (cache, rx, watching) = watched(&d);
    let before = cache.revision();
    write(&d, "notes.txt", "not a model");
    assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "a .txt file is not the project");

    drop(watching);
    write(&d, "mart.sql", "select b from stg");
    assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "no watch, no reload");
    assert_eq!(cache.revision(), before);
}

/// Whether a plan that asks for cost comes back priced in the team's unit.
fn priced(cache: &ProjectCache) -> Option<String> {
    match cache.handle(Request::Plan { include_cost: true, include_queue: false }) {
        Response::Plan { plan, .. } => plan.cost.and_then(|c| c.measured).map(|m| m.unit),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_costs_file_written_after_startup_prices_the_next_plan_and_its_removal_drops_it() {
    let d = dir("costs");
    write(&d, "stg.sql", "select a from raw");
    let files = ProjectFiles {
        dir: d.clone(),
        sources: None,
        materializations: None,
        incremental: None,
        // Nobody has run `freshet cost record` yet: not an error, no record.
        costs: Some(d.join("costs.json")),
    };
    let cache = Arc::new(ProjectCache::new());
    assert!(matches!(cache.handle(files.reload_request().unwrap()), Response::Reloaded { .. }));
    assert_eq!(priced(&cache), None);
    let (tx, rx) = mpsc::channel();
    let _watching = watch::start(cache.clone(), files, Duration::from_millis(50), move |r| {
        let _ = tx.send(r.clone());
    })
    .unwrap();

    write(&d, "costs.json", r#"{"unit": "seconds", "models": {"stg": {"full": [4.0]}}}"#);
    assert!(matches!(next(&rx), Response::Reloaded { .. }));
    assert_eq!(priced(&cache).as_deref(), Some("seconds"));

    std::fs::remove_file(d.join("costs.json")).unwrap();
    assert!(matches!(next(&rx), Response::Reloaded { .. }));
    assert_eq!(priced(&cache), None, "a record that is gone prices nothing");
}

/// The models a plan rebuilds, committed so the next plan is against them.
fn plan_and_commit(cache: &ProjectCache) -> Vec<String> {
    let Response::Plan { token: Some(token), plan, .. } =
        cache.handle(Request::Plan { include_cost: false, include_queue: false })
    else {
        panic!("a plan stages a token");
    };
    assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
    plan.models.iter().map(|m| m.name.clone()).collect()
}

#[test]
fn project_json_names_the_warehouse_and_is_watched() {
    let d = dir("warehouse");
    let (cache, rx, _watching) = watched(&d);
    write(&d, "project.json", r#"{"warehouse": "postgres"}"#);
    match next(&rx) {
        Response::Reloaded { full_rebuild_reason: Some(why), .. } => assert!(why.contains("warehouse"), "{why}"),
        other => panic!("{other:?}"),
    }
    plan_and_commit(&cache);

    // Re-cased: the same model on PostgreSQL, so nothing to rebuild.
    write(&d, "mart.sql", "SELECT A FROM STG");
    assert!(matches!(next(&rx), Response::Reloaded { full_rebuild: false, .. }));
    assert_eq!(plan_and_commit(&cache), Vec::<String>::new());

    // A warehouse the daemon does not know refuses the reload, and the last good
    // project keeps serving.
    let before = cache.revision();
    write(&d, "project.json", r#"{"warehouse": "oracle"}"#);
    match next(&rx) {
        Response::Error { message } => assert!(message.contains("unknown warehouse `oracle`"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(cache.revision(), before);
}

/// `project.json`'s volatile functions are watched too: declaring one reloads with it,
/// as a full rebuild, and the answer names it back.
#[test]
fn project_json_s_volatile_functions_are_watched() {
    let d = dir("volatile");
    let (_cache, rx, _watching) = watched(&d);
    write(&d, "project.json", r#"{"volatile_functions": ["draw"]}"#);
    match next(&rx) {
        Response::Reloaded { full_rebuild_reason: Some(why), volatile_functions, .. } => {
            assert!(why.contains("volatile"), "{why}");
            assert_eq!(volatile_functions, ["draw"]);
        }
        other => panic!("{other:?}"),
    }
}

/// So are its set-returning functions: declaring one changes what the columns beside a
/// call read, so it reloads as a full rebuild, and the answer names it back.
#[test]
fn project_json_s_set_returning_functions_are_watched() {
    let d = dir("set-returning");
    let (_cache, rx, _watching) = watched(&d);
    write(&d, "project.json", r#"{"set_returning_functions": ["spread"]}"#);
    match next(&rx) {
        Response::Reloaded { full_rebuild_reason: Some(why), set_returning_functions, .. } => {
            assert!(why.contains("set-returning"), "{why}");
            assert_eq!(set_returning_functions, ["spread"]);
        }
        other => panic!("{other:?}"),
    }
}

/// And its scalar functions: declaring one changes which calls are warned of, so it
/// reloads as a full rebuild, and the answer names it back.
#[test]
fn project_json_s_scalar_functions_are_watched() {
    let d = dir("scalar");
    let (_cache, rx, _watching) = watched(&d);
    write(&d, "project.json", r#"{"scalar_functions": ["fiscal_quarter"]}"#);
    match next(&rx) {
        Response::Reloaded { full_rebuild_reason: Some(why), scalar_functions, .. } => {
            assert!(why.contains("scalar"), "{why}");
            assert_eq!(scalar_functions, ["fiscal_quarter"]);
        }
        other => panic!("{other:?}"),
    }
}

/// And the models' schema: naming it decides which tables are models, so it reloads as
/// a full rebuild, and the answer names it back.
#[test]
fn project_json_s_schema_is_watched() {
    let d = dir("schema");
    let (_cache, rx, _watching) = watched(&d);
    write(&d, "project.json", r#"{"schema": "analytics"}"#);
    match next(&rx) {
        Response::Reloaded { full_rebuild_reason: Some(why), schema, .. } => {
            assert!(why.contains("schema"), "{why}");
            assert_eq!(schema.as_deref(), Some("analytics"));
        }
        other => panic!("{other:?}"),
    }
}

/// One update of a folder laid out as the kubelet mounts a ConfigMap: `files` written
/// to a new hidden directory, `..data` swapped to it, a link for each file in the
/// folder (`stg.sql -> ..data/stg.sql`), and the previous hidden directory removed.
/// The links the daemon reads stay the same paths through every update.
#[cfg(unix)]
fn configmap_update(dir: &Path, generation: u32, files: &[(&str, &str)]) {
    let hidden = format!("..2026_12_16_00_00_0{generation}.000000001");
    std::fs::create_dir(dir.join(&hidden)).unwrap();
    for (name, body) in files {
        write(&dir.join(&hidden), name, body);
    }
    std::os::unix::fs::symlink(&hidden, dir.join("..data_tmp")).unwrap();
    std::fs::rename(dir.join("..data_tmp"), dir.join("..data")).unwrap();
    for (name, _) in files {
        let link = dir.join(name);
        if std::fs::symlink_metadata(&link).is_err() {
            std::os::unix::fs::symlink(Path::new("..data").join(name), &link).unwrap();
        }
    }
    if generation > 1 {
        std::fs::remove_dir_all(dir.join(format!("..2026_12_16_00_00_0{}.000000001", generation - 1))).unwrap();
    }
}

/// A mounted ConfigMap's update is a reload, the first and every one after it, whether
/// or not its config files are named on the command line: the daemon wakes on the
/// `..data` swap, and reads each config file through the link it was given.
#[cfg(unix)]
#[test]
fn every_update_of_a_mounted_configmap_is_a_reload() {
    for with_configs in [false, true] {
        let d = dir(if with_configs { "configmap-configs" } else { "configmap" });
        let sources = |cols: &str| format!(r#"{{"raw": [{cols}]}}"#);
        configmap_update(&d, 1, &[("stg.sql", "select a, b from raw"), ("sources.json", &sources(r#""a", "b""#))]);
        let files = ProjectFiles {
            dir: d.clone(),
            sources: with_configs.then(|| d.join("sources.json")),
            materializations: None,
            incremental: None,
            costs: None,
        };
        let cache = Arc::new(ProjectCache::new());
        assert!(matches!(cache.handle(files.reload_request().unwrap()), Response::Reloaded { .. }));
        let (tx, rx) = mpsc::channel();
        let _watching = watch::start(cache.clone(), files, Duration::from_millis(50), move |r| {
            let _ = tx.send(r.clone());
        })
        .unwrap();
        let before = cache.revision();

        configmap_update(&d, 2, &[("stg.sql", "select a from raw"), ("sources.json", &sources(r#""a", "b""#))]);
        assert!(matches!(next(&rx), Response::Reloaded { .. }), "the first update");
        assert_eq!(cache.revision(), before + 1);

        let update = [("stg.sql", "select a from raw"), ("mart.sql", "select a from stg")];
        configmap_update(&d, 3, &[update[0], update[1], ("sources.json", &sources(r#""a", "b", "c""#))]);
        let reloaded = next(&rx);
        assert!(matches!(reloaded, Response::Reloaded { .. }), "the next update: {reloaded:?}");
        while rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
        assert_eq!(graph(&cache), ["stg", "mart"], "with configs named: {with_configs}");
    }
}
