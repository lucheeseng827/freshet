//! The adversarial plan corpus (`corpus/` at the workspace root), through the real
//! binary.
//!
//! Each case commits its `before/` project and plans its `after/` one, exactly as a
//! deployment runs `freshet plan --commit` and then plans the next change, and the plan
//! is judged against the case: every model that must rebuild is in it, and nothing is
//! in it that the case does not record.
//!
//! The second test asks PostgreSQL whether each case's `must` is right: it builds both
//! sides from the case's seed data and compares every model's relation. That one needs
//! a live database:
//!
//! ```sh
//! FRESHET_PG_URL=postgresql://postgres@127.0.0.1:5432/postgres \
//!   cargo test -p freshet-cli --test corpus -- --ignored
//! ```

#[path = "../../../corpus/harness.rs"]
mod harness;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use harness::{Case, Planned};

fn freshet(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_freshet")).args(args).output().unwrap()
}

fn ok(out: Output, what: &str) -> Output {
    assert!(out.status.success(), "{what}: {}", String::from_utf8_lossy(&out.stderr));
    out
}

fn scratch(case: &Case, what: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("freshet-corpus-{what}-{}-{}", case.name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn path(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// Commit `before`, plan `after` against it, as a deployment does.
fn engine_plan(case: &Case, before: &Path, after: &Path, dir: &Path) -> Planned {
    let state = dir.join("state.json");
    ok(
        freshet(&["plan", "--project", path(before), "--state", path(&state), "--commit"]),
        &format!("{}: committing before/", case.name),
    );
    let out = ok(
        freshet(&["plan", "--project", path(after), "--state", path(&state), "--json"]),
        &format!("{}: planning after/", case.name),
    );
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).expect("the plan is JSON");
    let field = |v: &serde_json::Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    Planned {
        models: plan["models"].as_array().unwrap().iter().map(|m| field(m, "name")).collect(),
        warnings: harness::warnings_of(&plan),
    }
}

#[test]
fn the_engine_plans_every_case_with_all_it_must_and_no_more_than_recorded() {
    harness::run("engine", true, |case| {
        let dir = scratch(case, "engine");
        let planned = engine_plan(case, &case.before(), &case.after(), &dir);
        let _ = std::fs::remove_dir_all(&dir);
        planned
    });
}

/// A copy of the project at `from` in `to`, its `project.json` naming the warehouse
/// and the models' schema alone, or gone if it names neither: the project as it would
/// be if it declared no function.
fn undeclared_copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let file = entry.unwrap().path();
        std::fs::copy(&file, to.join(file.file_name().unwrap())).unwrap();
    }
    let side = harness::side(from);
    let mut settings = serde_json::Map::new();
    for (field, value) in [("warehouse", side.warehouse), ("schema", side.schema)] {
        if let Some(value) = value {
            settings.insert(field.into(), value.into());
        }
    }
    let project = to.join("project.json");
    if settings.is_empty() {
        // Nothing left to say: the copied file would still declare its functions.
        let _ = std::fs::remove_file(&project);
    } else {
        std::fs::write(&project, serde_json::Value::Object(settings).to_string()).unwrap();
    }
}

#[test]
fn without_its_declarations_the_engine_warns_of_what_it_no_longer_knows() {
    harness::run_undeclared("engine", |case| {
        let dir = scratch(case, "engine-undeclared");
        let (before, after) = (dir.join("before"), dir.join("after"));
        undeclared_copy(&case.before(), &before);
        undeclared_copy(&case.after(), &after);
        let planned = engine_plan(case, &before, &after, &dir);
        let _ = std::fs::remove_dir_all(&dir);
        planned
    });
}

// ---- the oracle -------------------------------------------------------------------

fn psql(url: &str, script: &str) -> String {
    let mut child = Command::new("psql")
        .args([url, "-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("psql on PATH");
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "psql failed: {}\n--- script ---\n{script}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// Build one side into `schema`: the seed, then every model as a table, upstreams first.
fn build(url: &str, case: &Case, schema: &str, after: bool) -> BTreeSet<String> {
    let project = if after { case.after() } else { case.before() };
    // `freshet graph` lists the models upstreams first.
    let order = ok(freshet(&["graph", "--project", path(&project)]), &format!("{}: graph", case.name));
    let order: Vec<String> = String::from_utf8(order.stdout).unwrap().lines().map(str::to_string).collect();
    let sql: BTreeMap<String, String> = harness::side(&project).models.into_iter().collect();
    let mut script =
        format!("drop schema if exists {schema} cascade;\ncreate schema {schema};\nset search_path = {schema};\n");
    script.push_str(&case.seed(after));
    for model in &order {
        let body =
            sql.get(model).unwrap_or_else(|| panic!("{}: `freshet graph` listed {model:?}, no model", case.name));
        // The `;` on a line of its own: a model may end in a line comment.
        let body = body.trim().trim_end_matches(';');
        script.push_str(&format!("\ncreate table {model} as\n{body}\n;\n"));
    }
    psql(url, &script);
    order.into_iter().collect()
}

/// Every schema in the database.
fn schemas(url: &str) -> BTreeSet<String> {
    psql(url, "select nspname from pg_namespace;").lines().map(str::to_string).collect()
}

/// The models whose relation differs between the two schemas, or exists only after.
fn differing(
    url: &str,
    before: &str,
    after: &str,
    models: &BTreeSet<String>,
    prior: &BTreeSet<String>,
) -> BTreeSet<String> {
    // Columns in order, with their exact types.
    let columns = psql(
        url,
        &format!(
            "select n.nspname || '.' || c.relname || '|' || \
                    string_agg(a.attname || ' ' || format_type(a.atttypid, a.atttypmod), ', ' order by a.attnum) \
             from pg_attribute a join pg_class c on c.oid = a.attrelid join pg_namespace n on n.oid = c.relnamespace \
             where n.nspname in ('{before}', '{after}') and c.relkind = 'r' and a.attnum > 0 and not a.attisdropped \
             group by n.nspname, c.relname;"
        ),
    );
    let shape: BTreeMap<&str, &str> = columns.lines().filter_map(|l| l.split_once('|')).collect();
    let mut changed = BTreeSet::new();
    let mut same_shape = Vec::new();
    for model in models {
        let then = shape.get(format!("{before}.{model}").as_str());
        let now = shape.get(format!("{after}.{model}").as_str());
        if !prior.contains(model) || then != now {
            changed.insert(model.clone());
        } else {
            same_shape.push(model);
        }
    }
    if !same_shape.is_empty() {
        // Rows as a multiset: anything in one and not the other, either way round.
        let probes: Vec<String> = same_shape
            .iter()
            .map(|m| {
                format!(
                    "select '{m}' where exists ((table {before}.{m} except all table {after}.{m}) \
                     union all (table {after}.{m} except all table {before}.{m}))"
                )
            })
            .collect();
        changed.extend(psql(url, &format!("{};", probes.join("\nunion all\n"))).lines().map(str::to_string));
    }
    changed
}

#[test]
#[ignore = "needs a live PostgreSQL (FRESHET_PG_URL) and psql"]
fn postgres_agrees_with_every_case_about_what_must_rebuild() {
    let url = std::env::var("FRESHET_PG_URL").expect("set FRESHET_PG_URL");
    let mut wrong = Vec::new();
    for case in harness::cases() {
        let (before, after) = (format!("corpus_{}_before", case.name), format!("corpus_{}_after", case.name));
        let existing = schemas(&url);
        let prior = build(&url, &case, &before, false);
        let models = build(&url, &case, &after, true);
        let observed = differing(&url, &before, &after, &models, &prior);
        // The case's two schemas, and any its seed made (a table in another schema).
        let made: BTreeSet<String> =
            schemas(&url).difference(&existing).cloned().chain([before.clone(), after.clone()]).collect();
        let drops: Vec<String> = made.iter().map(|s| format!("drop schema if exists \"{s}\" cascade;")).collect();
        psql(&url, &drops.join("\n"));
        let must: BTreeSet<String> = case.must.keys().cloned().collect();
        for model in observed.difference(&must) {
            wrong.push(format!(
                "{}: {model}'s relation differs after the edit, and must does not list it: the case is wrong",
                case.name
            ));
        }
        for model in must.difference(&observed) {
            wrong.push(format!(
                "{}: must lists {model}, and on the seed data its relation does not change: make seed.sql show \
                 it, or drop it from must",
                case.name
            ));
        }
        eprintln!("{:<36} {:?}", case.name, observed);
    }
    assert!(wrong.is_empty(), "the corpus disagrees with PostgreSQL:\n  {}", wrong.join("\n  "));
}
