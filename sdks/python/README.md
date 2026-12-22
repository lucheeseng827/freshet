# planner — Python SDK

Ask the backfill planner three questions from Python, without a Rust toolchain:

1. **What does this change rebuild?** — the minimal, column-pruned, topologically
   ordered set of models.
2. **What will it cost?** — the effort map: a predicted total in compute units, with
   a per-model breakdown and the rate-card basis for each.
3. **How do I run it?** — the queue: one work item per model, or per *partition* for a
   partition-scoped rebuild, with barriers and concurrency waves.

Standard library only (`json` + `urllib`). One module, no dependencies.

## Run the daemon

The planner is Rust and stays Rust; this talks to it over HTTP.

```sh
cargo build --release -p freshet-serve --features http     # once
freshet-serve --project ./models --sources sources.json --port 8788
```

`--project` is a directory of `.sql` files, one model per file (non-recursive).
`--sources` is a JSON map giving the columns of tables the project selects from but
does not define — without it those columns cannot be resolved and the planner falls
back to assuming they changed. `--materializations` marks models `incremental`, which
is what makes partition scoping reachable at all.

`freshet-serve` binds loopback by default; bound anywhere else without a token, it
prints a warning saying what that means. Started with `FRESHET_SERVE_TOKEN`, it answers
`/rpc` only with `Authorization: Bearer <token>`. `Client(..., token=...)` sends it on
every request; with no `token`, the client reads `FRESHET_SERVE_TOKEN` from its own
environment, as a pod given the daemon's Secret has it (`token=""` sends none). That
token goes to whatever `base_url` the client is given: a process that holds the
variable and points a `Client` at some other daemon sends it there too, so pass that
daemon's own token, or `token=""`. The token is never printed, and the daemon speaks
plain HTTP: put TLS in front of it when the token crosses a network.

## Use it

```python
from freshet_sdk import Client, load_project

api = Client("http://127.0.0.1:8788")
api.reload(load_project("./models"), sources={"raw_orders": ["id", "amount", "day"]})

plan = api.plan(include_cost=True, include_queue=True)
print(f"{len(plan.models)} models, {plan.total_cu:.1f} CU")

for m in plan.cost.heaviest(5):
    print(f"  {m.model:<20} {m.cu:>6.2f} CU   {m.basis_name}")

for i, wave in enumerate(plan.queue.wave_items()):
    print(f"wave {i}: " + ", ".join(f"{it.label} ({it.cu:.2f} CU)" for it in wave))

# Only after the plan has actually run.
api.commit(plan.token)
```

A data restatement instead of a code change:

```python
plan = api.restate("events", ["2026-09-01", "2026-09-02"], include_queue=True)
for item in plan.queue.items:
    print(item.seq, item.label, f"{item.cu:.2f} CU")
```

## What the numbers mean

**One CU is one full rebuild of one `table` model.** That is a definition, not a
measurement — the figure is a prediction read off a rate card
(`freshet_core::CostModel`), there is no benchmark behind it, and nothing here is
denominated in seconds. Print CU.

`millicu` is the exact integer the planner computed: compare, sum and store that.
`cu` is `millicu / 1000` for display and is the only lossy number in the SDK. The
integer scale exists so a `view` (50 mCU) does not round to zero.

The per-item shares of one model sum to exactly that model's total, so a per-partition
column and a per-model total shown side by side always add up.

**A measured estimate, when the team records what runs cost.** Give the daemon the
`costs.json` that `freshet cost record` keeps (`freshet-serve --costs`, or `costs=` on
`reload`) and `plan.cost.measured` prices the same plan in the team's own unit:
seconds, credits, whatever the record is in. Each model with runs of its own is priced
at their median, and the rest at the project's measured rate per CU. `measured_share`
says how much of the total was measured rather than extrapolated. It sits beside the
CU figures, never in place of them, and is `None` with no run recorded.

```python
api.reload(load_project("./models"), sources=sources, costs=load_costs("./models"))
m = api.plan().cost.measured
if m:
    print(f"{m.total:.1f} {m.unit}, {m.measured_share:.0%} measured, {m.avoided:.1f} {m.unit} avoided")
```

## Two things the SDK will not let you do quietly

**`commit()` after a plan that did not run.** Committing advances the fingerprints
that record which code has been built. Do it without running the plan and the next
`plan()` sees nothing to do — the rebuild is skipped silently, which is the failure
mode this whole system exists to avoid. The daemon also rejects a token whose project
was reparsed in between, so a lost update is an error rather than a wrong answer.

**`commit()` on a restatement.** It returns no token, and asking for one raises. A
restatement rebuilds *data*; advancing *code* fingerprints from it would claim work
that never happened.

## Errors

`freshet-serve` answers HTTP 200 even for planner failures and reports them in the
document, so that every binding — HTTP, C-ABI, WASM, in-process — reads errors the
same way. The SDK raises `PlannerError` from the body. `PlannerError.status` is the
HTTP status for a genuine transport failure and `0` when the planner itself refused.

In CI, reload with `strict_refs=True` (or start the daemon with `--strict-refs`): a
model reading a table that is neither a model nor in `sources` is then a
`PlannerError` naming the models and sources one edit from it, instead of an external
table that quietly cost a misspelled model its edge. Without it, each such table one
edit from a model or source is raised as an `UndeclaredTableWarning`. A daemon too old
to know `strict_refs` would ignore it, so the SDK checks the answer confirms it and
raises `PlannerError` if not.

```python
api.reload(load_project("./models"), sources=sources, strict_refs=True)
```

Every plan of a project with such a near miss carries it too, as `plan.warnings`
(contract v8): a `PlanWarning` with the `model`, the `table` it read and the
`candidates` it was one edit from, so code that only reads plans hears about it.

## What `project.json` declares

`reload` takes what a project's `project.json` says (docs/CONFIG.md), and a `load_*`
helper reads each field from the project's directory, `None` or `[]` when it is absent:

```python
from freshet_sdk import (
    load_scalar_functions, load_schema, load_set_returning_functions,
    load_volatile_functions, load_warehouse,
)

d = "./models"
api.reload(
    load_project(d),
    sources=sources,
    warehouse=load_warehouse(d),                  # how names compare: "postgres", …
    schema=load_schema(d),                        # the schema the models are built in
    volatile_functions=load_volatile_functions(d),
    set_returning_functions=load_set_returning_functions(d),
    scalar_functions=load_scalar_functions(d),
)
```

With `schema`, a name qualified with another schema (`elsewhere.stg_orders`) is no
model, though one is named `stg_orders`. A call in a select list to a function the
planner neither has built in nor was told about is read as returning one value, and
raised as an `UnknownFunctionWarning` (contract v12), and every plan carries it as a
`PlanWarning` whose `function` names it: declare it in `set_returning_functions` if it
returns rows, or in `scalar_functions` if it does not. `strict_refs` does not refuse
it. A daemon too old to know `schema` would ignore it, so the SDK raises `PlannerError`
when the answer does not confirm it.

## The other route

`freshet-py` is a pyo3 wheel around the same JSON funnel: no server, no socket, in
process. Use that for a one-shot script; use this when the project is big enough that
keeping it parsed and warm between calls is worth a daemon.

## Tests

```sh
python -m unittest -v
```

49 tests, standard library only. The client tests run against a threaded
`http.server` fake that records each request, so they exercise real URL, method and
body construction rather than mocks. The canned bodies are the shapes `freshet-serve`
really emits — `crates/freshet-serve/tests/http.rs` asserts the same shapes off a real
socket from the Rust side.
