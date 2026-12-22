/* The wasm binding, against the golden fixture.
 *
 * `freshet-embed`'s own docstring says every binding — C-ABI, WASM, Python, CLI —
 * marshals through one entry point so that "every surface answers identically (a
 * cross-binding golden test)". This is one half of that test. The other half is
 * `crates/freshet-wasm/tests/golden.rs`, which runs the SAME request through the
 * NATIVE build and asserts the SAME file. If either surface drifts, one of the two
 * fails, and the fixture is the thing they are both pinned to rather than to each
 * other.
 *
 * Regenerate the fixture only when the contract deliberately changes:
 *
 *   node --input-type=module -e "…initSync…; fs.writeFileSync('test/golden/response.json', …)"
 *
 * `node --test test/*.test.mjs` — requires `scripts/build.sh` to have run.
 */

import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { fileURLToPath } from "node:url";

import { initSync, plan } from "../assets/freshet_wasm.js";
import { summary, queueRows } from "../assets/effortmap.js";
import { parseExact, stringifyExact } from "../assets/json.js";

const here = (p) => fileURLToPath(new URL(p, import.meta.url));

// `--target web` fetches the module by URL in a browser; in node we hand it the bytes
// directly with initSync, so one build serves both the page and this test.
const WASM = fs.readFileSync(here("../assets/freshet_wasm_bg.wasm"));
initSync({ module: WASM });

/** `planner.js`, loaded: it refuses a call before its `ready()`. The glue keeps the
 *  instance `initSync` made above, so `ready()` makes no second one. */
async function planner() {
  const mod = await import("../assets/planner.js");
  await mod.ready(WASM);
  return mod;
}

const REQUEST = fs.readFileSync(here("golden/request.json"), "utf8");
const GOLDEN = fs.readFileSync(here("golden/response.json"), "utf8").trim();

test("the wasm binding reproduces the golden response byte for byte", () => {
  // Compared as TEXT, not as parsed JSON, and that is the whole point: fingerprints
  // are u64 and exceed 2^53, so `JSON.parse` rounds them. A parsed comparison rounds
  // both sides identically and passes while the state is being silently corrupted —
  // which is exactly what this test caught the first time it ran.
  assert.equal(plan(REQUEST).trim(), GOLDEN);
});

test("planning is deterministic across calls", () => {
  // Same request twice: the planner is pure, so a second call cannot differ. This
  // would catch state leaking into the module across calls.
  assert.equal(plan(REQUEST), plan(REQUEST));
});

test("the golden plan is the shape the page renders", () => {
  const p = parseExact(plan(REQUEST)); // as the page parses it
  const s = summary(p);
  assert.equal(s.models, 3);
  assert.equal(s.totalCu, 3);
  assert.equal(s.depth, 2, "stg_orders, then the two marts");
  assert.equal(s.width, 2);
  assert.deepEqual(queueRows(p).map((r) => r.target), ["stg_orders", "customer_ltv", "daily_revenue"]);
});

test("a costs.json prices the plan in its unit beside the rate card (contract v7)", async () => {
  const { plan: runPlan } = await planner();
  const request = { ...JSON.parse(REQUEST), costs: { unit: "seconds", models: { stg_orders: { full: [30, 34, 26] } } } };
  const p = runPlan(request).plan;
  assert.equal(p.cost.total_millicu, 3000, "the rate card stays");
  // stg_orders at its median 30 s; the other two at the measured 30 s a CU.
  assert.deepEqual(summary(p).measured, { unit: "seconds", total: 90, share: 1 / 3, perCu: 30, avoided: 0 });
  assert.deepEqual(
    p.cost.measured.per_model.map((m) => [m.model, m.source]),
    [["stg_orders", "measured"], ["customer_ltv", "extrapolated"], ["daily_revenue", "extrapolated"]]
  );
  // A negative run is refused in band, as every planner refusal is.
  const refused = runPlan({ ...request, costs: { unit: "seconds", models: { stg_orders: { full: [-1] } } } }).plan;
  assert.equal(refused.error.code, "plan_error");
});

test("a near miss comes back as a warning on the plan (contract v8)", async () => {
  const { plan: runPlan } = await planner();
  const request = JSON.parse(REQUEST);
  // `customer_ltv` meant `stg_orders`; one edit away, so the planner says so.
  request.models = request.models.map((m) =>
    m.name === "customer_ltv" ? { ...m, sql: "select customer_id, amount from stg_order" } : m
  );
  const p = runPlan(request).plan;
  assert.equal(p.warnings.length, 1);
  assert.deepEqual(
    [p.warnings[0].code, p.warnings[0].model, p.warnings[0].table, p.warnings[0].candidates],
    ["undeclared_table", "customer_ltv", "stg_order", ["stg_orders"]]
  );
  // The golden request has none, and its response is byte for byte what it was.
  assert.equal(runPlan(JSON.parse(REQUEST)).plan.warnings, undefined);
});

test("a restatement fans out to one item per partition", () => {
  const req = { ...JSON.parse(REQUEST), restate: { model: "stg_orders", partitions: ["d1", "d2", "d3"] } };
  const p = JSON.parse(plan(JSON.stringify(req)));
  const stg = queueRows(p).filter((r) => r.model === "stg_orders");
  assert.equal(stg.length, 3);
  assert.deepEqual(stg.map((r) => r.target), ["stg_orders[d1]", "stg_orders[d2]", "stg_orders[d3]"]);
  // The identity mapping carried those partitions into the incremental downstream,
  // but not into `customer_ltv`, which is a table and rebuilds whole.
  assert.equal(queueRows(p).filter((r) => r.model === "daily_revenue").length, 3);
  assert.equal(queueRows(p).filter((r) => r.model === "customer_ltv").length, 1);
});

test("a misspelled model is refused only when strict_refs asks", () => {
  // SHORTFALLS.md §6: `stgg` for `stg` was an external table, so `mart` lost its edge.
  const req = {
    sources: { raw: ["a"] },
    models: [
      { name: "stg", sql: "select a from raw" },
      { name: "mart", sql: "select a from stgg" },
    ],
  };
  const lenient = JSON.parse(plan(JSON.stringify(req)));
  assert.deepEqual(lenient.models.find((m) => m.name === "mart").depends_on, []);

  const strict = JSON.parse(plan(JSON.stringify({ ...req, strict_refs: true })));
  assert.equal(strict.error.code, "undeclared_table");
  assert.match(strict.error.message, /model `mart` reads `stgg`.*did you mean `stg`\?/);
  assert.deepEqual(strict.models, []);
});

test("a malformed request is an error document, not a throw", () => {
  // The funnel's contract: failure is data. A page that has to try/catch around the
  // planner is a page that will forget to somewhere.
  const out = JSON.parse(plan("{not json"));
  assert.equal(out.error.code, "bad_request");
  assert.deepEqual(out.models, []);
});

test("cost and queue stay absent unless asked for", () => {
  const req = JSON.parse(REQUEST);
  delete req.include_cost;
  delete req.include_queue;
  const raw = plan(JSON.stringify(req));
  assert.ok(!raw.includes("cost"), raw);
  assert.ok(!raw.includes("queue"), raw);
});

// ── the u64 fingerprint round-trip ────────────────────────────────────────────

test("the page reads every number in a response exactly", () => {
  // Parsed and written back, a response comes out byte for byte: no value in it — the
  // fingerprints today, whatever u64 the contract adds tomorrow — changed on its way
  // through the page. (Should a float ever reach the wire, serde writes `1.0` where
  // JavaScript writes `1`, and this fails over a difference that loses nothing.)
  const base = JSON.parse(REQUEST);
  const requests = [
    REQUEST,
    JSON.stringify({ ...base, restate: { model: "stg_orders", partitions: ["d1", "d2"] } }),
    JSON.stringify({ ...base, include_cost: false, include_queue: false }),
    JSON.stringify({ ...base, models: [...base.models, { name: "m", sql: "select a from stgg" }], strict_refs: true }),
  ];
  for (const request of requests) {
    const raw = plan(request);
    assert.equal(stringifyExact(parseExact(raw)), raw, request);
  }

  const exact = parseExact(GOLDEN).next_state.fingerprints.stg_orders;
  assert.equal(exact, 4932579965803523667n);
  assert.notEqual(BigInt(JSON.parse(GOLDEN).next_state.fingerprints.stg_orders), exact, "JSON.parse rounds it");
});

test("a fingerprint survives a round-trip through the page exactly", async () => {
  const { plan: runPlan, rawField, withRawField } = await planner();
  const request = JSON.parse(REQUEST);

  const first = runPlan(request);
  assert.ok(first.nextStateRaw, "a code-change plan stages a snapshot");

  // The exact digits, straight off the binding — not via JSON.parse, which rounds
  // anything past 2^53 and would silently corrupt every fingerprint.
  const exact = first.responseText.match(/"stg_orders":(\d+)/)[1];
  assert.ok(BigInt(exact) > BigInt(Number.MAX_SAFE_INTEGER), "the fixture exercises the unsafe range");
  assert.ok(first.nextStateRaw.includes(exact), "the stored state keeps the exact digits");
  assert.equal(first.plan.next_state.fingerprints.stg_orders, BigInt(exact), "and so does the parsed plan");

  // The plan.json the page offers for download carries them too.
  const download = stringifyExact(first.plan, 2);
  assert.ok(download.includes(`"stg_orders": ${exact}`), download);
  assert.deepEqual(parseExact(download), first.plan);

  // Feed it back: nothing changed, so nothing should replan. This is the assertion
  // that fails loudly if state is ever routed through a JS number — a corrupted
  // fingerprint makes every model look edited.
  const second = runPlan(request, first.nextStateRaw);
  assert.deepEqual(second.plan.models, [], "an unchanged project replans to nothing");
});

test("editing one model after a commit replans only it and its dependents", async () => {
  const { plan: runPlan } = await planner();
  const request = JSON.parse(REQUEST);
  const committed = runPlan(request).nextStateRaw;

  const edited = structuredClone(request);
  // An edit to `amount`, which both dependents read. A column neither reads would
  // replan stg_orders alone.
  edited.models[0].sql = "select order_id, customer_id, amount * 100 as amount, order_day from raw_orders";

  const after = runPlan(edited, committed);
  const names = after.plan.models.map((m) => m.name);
  assert.deepEqual(names, ["stg_orders", "customer_ltv", "daily_revenue"]);
  assert.equal(after.plan.models[0].reason, "directly_changed");
  assert.equal(after.plan.models[1].reason.downstream.because_of, "stg_orders");

  const grown = structuredClone(request);
  grown.models[0].sql = "select order_id, customer_id, amount, order_day, discount from raw_orders";
  grown.sources.raw_orders.push("discount");
  assert.deepEqual(runPlan(grown, committed).plan.models.map((m) => m.name), ["stg_orders"]);
});

test("a re-cased project replans to nothing on the warehouse project.json names", async () => {
  const { plan: runPlan } = await planner();
  const request = { ...JSON.parse(REQUEST), warehouse: "postgres" };
  const committed = runPlan(request).nextStateRaw;
  const shouted = structuredClone(request);
  for (const m of shouted.models) m.sql = m.sql.toUpperCase();
  assert.deepEqual(runPlan(shouted, committed).plan.models, []);
  // Said nowhere, names are compared as written: every output name moved.
  const { warehouse, ...unsaid } = shouted;
  assert.equal(warehouse, "postgres");
  assert.equal(runPlan(unsaid, committed).plan.models.length, request.models.length);
});

test("a function project.json declares volatile rebuilds what reads its column", async () => {
  const { plan: runPlan } = await planner();
  const project = (b) => ({
    sources: { raw: ["x", "y"] },
    models: [
      { name: "stg", sql: `select draw(x) as a, y + ${b} as b from raw` },
      { name: "reads_a", sql: "select a from stg" },
      { name: "reads_b", sql: "select b from stg" },
    ],
  });
  const committed = runPlan(project(1)).nextStateRaw;
  const rebuilt = (request) => runPlan(request, committed).plan.models.map((m) => m.name).sort();
  assert.deepEqual(rebuilt(project(2)), ["reads_b", "stg"]);
  assert.deepEqual(rebuilt({ ...project(2), volatile_functions: ["draw"] }), ["reads_a", "reads_b", "stg"]);
});

test("a function project.json declares set-returning decides the rows beside its call", async () => {
  const { plan: runPlan } = await planner();
  const project = (b) => ({
    sources: { raw: ["x", "y"] },
    models: [
      { name: "stg", sql: `select y, spread(x + ${b}) as p from raw` },
      { name: "reads_y", sql: "select y from stg" },
      { name: "reads_p", sql: "select p from stg" },
    ],
  });
  const committed = runPlan(project(1)).nextStateRaw;
  const rebuilt = (request) => runPlan(request, committed).plan.models.map((m) => m.name).sort();
  assert.deepEqual(rebuilt(project(2)), ["reads_p", "stg"]);
  // Declared, the call decides how many rows `y` has, so an edit to it reaches `y` too.
  assert.deepEqual(rebuilt({ ...project(2), set_returning_functions: ["spread"] }), ["reads_p", "reads_y", "stg"]);
});

test("a call to a function the planner does not know is warned of until project.json declares it", async () => {
  const { plan: runPlan } = await planner();
  const request = {
    sources: { raw: ["x"] },
    models: [{ name: "stg", sql: "select x, explode_tags(x) as tag from raw" }],
  };
  const [w] = runPlan(request).plan.warnings;
  assert.equal(w.code, "unknown_function");
  assert.equal(w.model, "stg");
  assert.equal(w.function, "explode_tags");
  assert.match(w.message, /declare it in set_returning_functions/);
  for (const declared of [{ scalar_functions: ["explode_tags"] }, { set_returning_functions: ["explode_tags"] }]) {
    assert.equal(runPlan({ ...request, ...declared }).plan.warnings, undefined, JSON.stringify(declared));
  }
});

test("a table in another schema is no model once project.json names the models' schema", async () => {
  const { plan: runPlan } = await planner();
  const project = (factor) => ({
    sources: { raw: ["x"], "elsewhere.stg": ["x"] },
    models: [
      { name: "stg", sql: `select x * ${factor} as x from raw` },
      { name: "report", sql: "select x from elsewhere.stg" },
    ],
  });
  // Commit the project, double `stg.x`, and plan again: what rebuilds.
  const rebuilt = (settings) => {
    const committed = runPlan({ ...project(1), ...settings }).nextStateRaw;
    return runPlan({ ...project(2), ...settings }, committed).plan.models.map((m) => m.name).sort();
  };
  assert.deepEqual(rebuilt({ schema: "analytics" }), ["stg"]);
  // Unnamed, a table resolves by its last name, as before: `elsewhere.stg` is `stg`.
  assert.deepEqual(rebuilt({}), ["report", "stg"]);
  const { plan: p } = runPlan({ ...project(1), schema: " " });
  assert.equal(p.error.code, "plan_error");
  assert.match(p.error.message, /an empty `schema`/);
});

test("a warehouse the planner does not know is an error naming the ones it does", async () => {
  const { plan: runPlan } = await planner();
  const { plan: p } = runPlan({ ...JSON.parse(REQUEST), warehouse: "oracle" });
  assert.equal(p.error.code, "plan_error");
  assert.match(p.error.message, /unknown warehouse `oracle` \(expected postgres\|redshift\|snowflake/);
});

test("an empty warehouse name is refused, not read as no warehouse", async () => {
  const { plan: runPlan } = await planner();
  const { plan: p } = runPlan({ ...JSON.parse(REQUEST), warehouse: "" });
  assert.equal(p.error.code, "plan_error");
  assert.match(p.error.message, /unknown warehouse `` \(expected postgres/);
});

// ── raw JSON field surgery ────────────────────────────────────────────────────

test("rawField reads a top-level value verbatim", async () => {
  const { rawField } = await import("../assets/planner.js");
  assert.equal(rawField('{"a":1,"b":{"c":2}}', "b"), '{"c":2}');
  assert.equal(rawField('{"a": 18446744073709551615 }', "a"), "18446744073709551615");
  assert.equal(rawField('{"a":"x"}', "a"), '"x"');
  assert.equal(rawField('{"a":[1,2]}', "a"), "[1,2]");
  assert.equal(rawField('{"a":null}', "a"), "null");
  assert.equal(rawField("{}", "a"), null);
});

test("rawField ignores a same-named key that is nested or inside a string", async () => {
  const { rawField } = await import("../assets/planner.js");
  assert.equal(rawField('{"outer":{"k":"deep"},"k":"top"}', "k"), '"top"');
  assert.equal(rawField('{"note":"look at \\"k\\": here","k":1}', "k"), "1");
  assert.equal(rawField('{"a":{"k":9}}', "k"), null, "depth-2 only is not a match");
});

test("rawField survives braces and escapes inside string values", async () => {
  const { rawField } = await import("../assets/planner.js");
  assert.equal(rawField('{"sql":"select \\"}{\\" from t","k":7}', "k"), "7");
});

test("withRawField replaces an existing field and appends a missing one", async () => {
  const { withRawField, rawField } = await import("../assets/planner.js");
  const big = "16899773155021735464";
  assert.equal(rawField(withRawField('{"a":1}', "s", big), "s"), big);
  assert.equal(rawField(withRawField('{"s":2,"a":1}', "s", big), "s"), big);
  assert.equal(rawField(withRawField("{}", "s", big), "s"), big);
  // and the result is still valid JSON
  assert.equal(JSON.parse(withRawField('{"a":1}', "s", "2")).s, 2);
});
