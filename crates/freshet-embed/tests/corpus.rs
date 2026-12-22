//! The adversarial plan corpus (`corpus/` at the workspace root), through the JSON
//! funnel every binding (C ABI, WASM, Python) marshals through.
//!
//! The funnel is stateless: the caller passes the prior snapshot in and keeps the
//! `next_state` it gets back. So each case plans `before/` cold, keeps its
//! `next_state`, and plans `after/` against it, the way a binding's caller does.

#[path = "../../../corpus/harness.rs"]
mod harness;

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

fn request(project: &harness::Side, prior: Option<&Value>) -> String {
    let models: Vec<Value> = project.models.iter().map(|(name, sql)| json!({ "name": name, "sql": sql })).collect();
    let mut req = json!({ "models": models, "sources": project.sources });
    if let Some(warehouse) = &project.warehouse {
        req["warehouse"] = json!(warehouse);
    }
    if let Some(schema) = &project.schema {
        req["schema"] = json!(schema);
    }
    for (field, declared) in [
        ("volatile_functions", &project.volatile_functions),
        ("set_returning_functions", &project.set_returning_functions),
        ("scalar_functions", &project.scalar_functions),
    ] {
        if !declared.is_empty() {
            req[field] = json!(declared);
        }
    }
    if let Some(prior) = prior {
        req["prior_state"] = prior.clone();
    }
    req.to_string()
}

fn plan(case: &str, req: &str) -> Value {
    let resp: Value = serde_json::from_str(&freshet_embed::plan_from_json(req)).expect("the funnel answers JSON");
    assert!(resp.get("error").is_none(), "{case}: {}", resp["error"]);
    resp
}

/// Plan `before` cold, keep its `next_state`, plan `after` against it.
fn funnel_plan(case: &str, before: &harness::Side, after: &harness::Side) -> harness::Planned {
    let before = plan(case, &request(before, None));
    let prior = before.get("next_state").expect("a code-change plan carries next_state");
    let after = plan(case, &request(after, Some(prior)));
    let field = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    harness::Planned {
        models: after["models"].as_array().unwrap().iter().map(|m| field(m, "name")).collect(),
        warnings: harness::warnings_of(&after),
    }
}

#[test]
fn the_funnel_plans_every_case_with_all_it_must_and_no_more_than_recorded() {
    harness::run("funnel", true, |case| {
        funnel_plan(&case.name, &harness::side(&case.before()), &harness::side(&case.after()))
    });
}

#[test]
fn without_its_declarations_the_funnel_warns_of_what_it_no_longer_knows() {
    harness::run_undeclared("funnel", |case| {
        let (before, after) = (harness::side(&case.before()), harness::side(&case.after()));
        funnel_plan(&case.name, &before.undeclared(), &after.undeclared())
    });
}

/// One case's plan after its edit, with the column proof and without it.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct ColumnDiffCase {
    case: String,
    /// Models in the `after/` project.
    models: usize,
    /// Models whose relation differs: the case's `must`.
    must: usize,
    /// Planned against `before/`'s state with its shapes taken away, so every column of
    /// a redefined model counts as changed.
    without: usize,
    /// Planned against `before/`'s state as it is, which the column proof reads.
    with: usize,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Counts<T> {
    must: T,
    without: T,
    with: T,
}

/// `results/corpus-column-diff.json`: the core plan's Year 1 exit gate, measured.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct ColumnDiff {
    planner: String,
    median: Counts<f64>,
    total: Counts<usize>,
    cases: Vec<ColumnDiffCase>,
}

fn median(mut v: Vec<usize>) -> f64 {
    v.sort_unstable();
    let n = v.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        v[n / 2] as f64
    } else {
        (v[n / 2 - 1] + v[n / 2]) as f64 / 2.0
    }
}

impl ColumnDiff {
    fn of(planner: &str, cases: Vec<ColumnDiffCase>) -> Self {
        let col = |f: fn(&ColumnDiffCase) -> usize| cases.iter().map(f).collect::<Vec<_>>();
        let (must, without, with) = (col(|c| c.must), col(|c| c.without), col(|c| c.with));
        Self {
            planner: planner.into(),
            median: Counts { must: median(must.clone()), without: median(without.clone()), with: median(with.clone()) },
            total: Counts { must: must.iter().sum(), without: without.iter().sum(), with: with.iter().sum() },
            cases,
        }
    }

    /// The tables `corpus/README.md` and `docs/BENCHMARKS.md` publish.
    fn table(&self) -> String {
        let mut out = format!(
            "| {} cases | must rebuild | planned without the column proof | planned with it |\n|---|--:|--:|--:|\n",
            self.cases.len()
        );
        let (m, t) = (&self.median, &self.total);
        out += &format!("| median per edit | {} | {} | {} |\n", m.must, m.without, m.with);
        out += &format!("| total | {} | {} | {} |\n\n", t.must, t.without, t.with);
        out += "| case | models | must rebuild | without the column proof | with it |\n|---|--:|--:|--:|--:|\n";
        for c in self.cases.iter().filter(|c| c.with != c.without) {
            out += &format!("| `{}` | {} | {} | {} | {} |\n", c.case, c.models, c.must, c.without, c.with);
        }
        out
    }
}

/// The core plan's Year 1 exit gate: on the corpus, the plan after a code edit is smaller
/// with the column proof than with every column of a redefined model counted as changed,
/// which is what a state without shapes leaves the same planner to do.
///
/// Each case plans its edit twice against `before/`'s state: as it is, and with its
/// shapes taken away. The proof may only take models out, never one that must rebuild.
/// The counts are pinned in `results/corpus-column-diff.json`, so the published numbers
/// are what the planner does: a new case, or a plan that changes, fails this until the
/// file is regenerated (`FRESHET_WRITE_RESULTS=1`).
#[test]
fn the_column_proof_shrinks_the_plan_after_a_code_edit() {
    let names = |v: &Value| -> BTreeSet<String> {
        v["models"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap_or_default().to_string()).collect()
    };
    let mut cases = Vec::new();
    let mut wrong = Vec::new();
    for case in harness::cases() {
        let before = plan(&case.name, &request(&harness::side(&case.before()), None));
        let prior = before.get("next_state").expect("a code-change plan carries next_state");
        let mut unshaped = prior.clone();
        unshaped.as_object_mut().expect("a state is an object").remove("shapes");
        let after = harness::side(&case.after());
        let with = names(&plan(&case.name, &request(&after, Some(prior))));
        let without = names(&plan(&case.name, &request(&after, Some(&unshaped))));
        if !with.is_subset(&without) {
            wrong.push(format!("{}: the column proof added {:?}", case.name, with.difference(&without)));
        }
        // Checked here as well as by the soundness test above, so that regenerating the
        // file with only this test run can never pin a plan that misses a model.
        for (how, planned) in [("without", &without), ("with", &with)] {
            let unplanned: Vec<&String> = case.must.keys().filter(|m| !planned.contains(*m)).collect();
            if !unplanned.is_empty() {
                wrong.push(format!("UNSOUND {}: {how} the column proof, {unplanned:?} is not planned", case.name));
            }
        }
        cases.push(ColumnDiffCase {
            case: case.name.clone(),
            models: after.models.len(),
            must: case.must.len(),
            without: without.len(),
            with: with.len(),
        });
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let fresh = ColumnDiff::of("funnel", cases);
    eprintln!("{}", fresh.table());
    assert!(
        fresh.median.with < fresh.median.without && fresh.total.with < fresh.total.without,
        "the exit gate: the column proof no longer shrinks the plan after a code edit\n{}",
        fresh.table()
    );
    pin(&fresh, "corpus-column-diff.json");
}

/// Compare `fresh` with the counts committed in `results/<file>`, case by case, or write
/// them there when `FRESHET_WRITE_RESULTS` is set.
fn pin(fresh: &ColumnDiff, file: &str) {
    let path = harness::root().join("../results").join(file);
    let regenerate = "regenerate it: FRESHET_WRITE_RESULTS=1 cargo test -p freshet-embed --test corpus column_proof";
    if std::env::var_os("FRESHET_WRITE_RESULTS").is_some() {
        let json = serde_json::to_string_pretty(&fresh).unwrap() + "\n";
        std::fs::write(&path, json).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}; {regenerate}", path.display()));
    let committed: ColumnDiff = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    for now in &fresh.cases {
        match committed.cases.iter().find(|c| c.case == now.case) {
            None => panic!("{}: a case the file does not have; {regenerate}", now.case),
            Some(was) => assert_eq!(was, now, "{}: the plans changed; {regenerate}", now.case),
        }
    }
    assert_eq!(&committed, fresh, "{regenerate}");
}

/// The core's own facade, `freshet_api::BackfillPlanner`, plans each case's edit with
/// this crate's column proof plugged in (`freshet_embed::SqlColumnProof`) and without
/// it, each against the snapshot it committed for `before/`. With the proof it
/// fingerprints, re-keys, follows renames and narrows as the funnel does, so it plans
/// exactly the funnel's models; without it, it fingerprints SQL text and counts every
/// column of a redefined model. Neither may leave out a model that must rebuild, and
/// the proof may only take models out. The counts are pinned in
/// `results/corpus-column-diff-facade.json`.
#[test]
fn the_core_facade_narrows_with_the_column_proof_plugged_in() {
    use freshet_api::{BackfillPlanner, MemoryStateBackend, StateBackend};
    use freshet_embed::SqlColumnProof;

    // Built as the funnel builds a lenient request, names read as the side's warehouse
    // reads them.
    let build = |case: &str, side: &harness::Side| {
        let reading = freshet_embed::reading_of(
            side.warehouse.as_deref(),
            &side.volatile_functions,
            &side.set_returning_functions,
            &side.scalar_functions,
            side.schema.as_deref(),
        )
        .expect("a known warehouse, named functions and a schema that names one");
        let undeclared = Some(freshet_sql::Undeclared::External);
        let built = freshet_sql::build_project_taking(&side.models, &side.sources, undeclared, &reading, |_, _| {});
        (built.unwrap_or_else(|e| panic!("{case}: {e}")).project, SqlColumnProof { reading })
    };
    let names = |r: freshet_api::PlanResult| -> BTreeSet<String> { r.plan.models.into_iter().collect() };
    let mut cases = Vec::new();
    let mut wrong = Vec::new();
    for case in harness::cases() {
        let (proven, text) = (MemoryStateBackend::default(), MemoryStateBackend::default());
        let (before, proof) = build(&case.name, &harness::side(&case.before()));
        let cold = BackfillPlanner::new(before.clone(), &proven).with_column_proof(proof).plan().unwrap();
        proven.save(&cold.next_snapshot).unwrap();
        text.save(&BackfillPlanner::new(before, &text).plan().unwrap().next_snapshot).unwrap();
        let (after, proof) = build(&case.name, &harness::side(&case.after()));
        let models = after.names().count();
        let with = names(BackfillPlanner::new(after.clone(), &proven).with_column_proof(proof).plan().unwrap());
        let without = names(BackfillPlanner::new(after, &text).plan().unwrap());
        if !with.is_subset(&without) {
            wrong.push(format!("{}: the column proof added {:?}", case.name, with.difference(&without)));
        }
        // The funnel, planning the same edit against the state it committed itself.
        let funnel = {
            let before = plan(&case.name, &request(&harness::side(&case.before()), None));
            let after = plan(&case.name, &request(&harness::side(&case.after()), Some(&before["next_state"])));
            let name = |m: &Value| m["name"].as_str().unwrap_or_default().to_string();
            after["models"].as_array().unwrap().iter().map(name).collect::<BTreeSet<String>>()
        };
        if with != funnel {
            wrong.push(format!("{}: the facade with the proof plans {with:?}, the funnel {funnel:?}", case.name));
        }
        for (how, planned) in [("without", &without), ("with", &with)] {
            let unplanned: Vec<&String> = case.must.keys().filter(|m| !planned.contains(*m)).collect();
            if !unplanned.is_empty() {
                wrong.push(format!("UNSOUND {}: {how} the column proof, {unplanned:?} is not planned", case.name));
            }
        }
        cases.push(ColumnDiffCase {
            case: case.name.clone(),
            models,
            must: case.must.len(),
            without: without.len(),
            with: with.len(),
        });
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let fresh = ColumnDiff::of("facade", cases);
    eprintln!("{}", fresh.table());
    assert!(
        fresh.median.with < fresh.median.without && fresh.total.with < fresh.total.without,
        "the column proof no longer shrinks the facade's plans after a code edit\n{}",
        fresh.table()
    );
    pin(&fresh, "corpus-column-diff-facade.json");
}
