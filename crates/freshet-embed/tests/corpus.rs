//! The adversarial plan corpus (`corpus/` at the workspace root), through the JSON
//! funnel every binding (C ABI, WASM, Python) marshals through.
//!
//! The funnel is stateless: the caller passes the prior snapshot in and keeps the
//! `next_state` it gets back. So each case plans `before/` cold, keeps its
//! `next_state`, and plans `after/` against it, the way a binding's caller does.

#[path = "../../../corpus/harness.rs"]
mod harness;

use serde_json::{json, Value};

fn request(project: &harness::Side, prior: Option<&Value>) -> String {
    let models: Vec<Value> = project.models.iter().map(|(name, sql)| json!({ "name": name, "sql": sql })).collect();
    let mut req = json!({ "models": models, "sources": project.sources });
    if let Some(warehouse) = &project.warehouse {
        req["warehouse"] = json!(warehouse);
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

#[test]
fn the_funnel_plans_every_case_with_all_it_must_and_no_more_than_recorded() {
    harness::run("funnel", true, |case| {
        let before = plan(&case.name, &request(&harness::side(&case.before()), None));
        let prior = before.get("next_state").expect("a code-change plan carries next_state");
        let after = plan(&case.name, &request(&harness::side(&case.after()), Some(prior)));
        let field = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
        harness::Planned {
            models: after["models"].as_array().unwrap().iter().map(|m| field(m, "name")).collect(),
            warnings: after["warnings"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|w| harness::warning(&field(w, "code"), &field(w, "model"), &field(w, "table")))
                .collect(),
        }
    });
}
