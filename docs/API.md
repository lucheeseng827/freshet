# Freshet API reference

The public entry points, as built. The daemon core is an in-process request
loop, which `freshet-serve`'s `http` feature also serves over HTTP (§1); hosted
state is an HTTP protocol that `freshet-state-server` implements (§2a); the
bindings are function calls; and what they all read and write is frozen (§2b).
Every plan funnels through one pure-Rust entry
point (`freshet_embed::plan_from_json`), so every surface answers identically.
Source of truth: [`freshet-serve/src/lib.rs`](../crates/freshet-serve/src/lib.rs)
(`Request`/`Response`), [`freshet-embed/src/lib.rs`](../crates/freshet-embed/src/lib.rs)
(the wire contract), and the three binding crates. All JSON examples below are
captured from real runs.

## 1. `freshet-serve` — the daemon core (in-process)

```rust
use freshet_serve::{ProjectCache, Request, Response};

let cache = ProjectCache::new();
let resp: Response = cache.handle(Request::Plan);     // typed
let json: String  = cache.handle_json(r#"{"op":"plan"}"#); // JSON (the future transport lane)
```

`handle_json` is the transport-agnostic dispatch; the `freshet-serve` binary
(`http` feature) exposes exactly it as `POST /rpc`, one request object per call,
plus `GET /healthz` — flags in [CONFIG.md](./CONFIG.md#freshet-serve-the-daemon).
Requests are tagged with `"op"`, responses with `"status"` (both `snake_case`).

### Requests → responses

| `op` | Request fields | Success response |
|---|---|---|
| `reload` | `models: [[name, sql], …]`, `sources?: {table: [cols]}`, `materializations?: {model: "table"\|"view"\|"incremental"}`, `incremental?: {models: {model: {replace: {…}}}}`, `strict_refs?: bool`, `costs?: {unit, models}`, `warehouse?: "postgres"\|…`, `volatile_functions?: [name]`, `set_returning_functions?: [name]`, `scalar_functions?: [name]`, `schema?: "analytics"` | `{"status":"reloaded","revision":<n>,"models":<count>,"reparsed":<k>,"full_rebuild":<bool>,"full_rebuild_reason"?:"…","warnings"?:["…"],"strict_refs":<bool>,"warehouse"?:"…","volatile_functions"?:["…"],"set_returning_functions"?:["…"],"scalar_functions"?:["…"],"schema"?:"…"}` — reparses only the edited models and their downstream closure (a full rebuild when that could differ from one, with the reason). The revision moves only when something that affects plans changed, so an identical reload keeps outstanding tokens committable. `strict_refs` refuses a project that reads a table which is neither a model nor a declared source, as `freshet --strict-refs` does; without it such a table is planned as external, and `warnings` names each one a single edit from a model or source, and each call in a select list to a function the planner does not know (contract v12), which `strict_refs` never refuses. `warehouse` is the plan request's: names are compared as that warehouse reads them, a change of it is a full rebuild (`full_rebuild_reason` says so), and an unknown one is an `error` that keeps the last good project serving; the answer names the warehouse it read, in lower case, and leaves the field out when the reload named none. `volatile_functions` is the plan request's too: a change of the list is a full rebuild, an empty name is an `error`, and the answer names back the list it read, as sent, and leaves the field out when the reload declared none; `set_returning_functions` and `scalar_functions` the same. `schema` is the plan request's too: a change of it is a full rebuild, an empty one is an `error`, and the answer names it back as sent, and leaves the field out when the reload named none. `--project` and `--watch` read them from `project.json`. |
| `plan` | `include_cost?`, `include_queue?` | `{"status":"plan","revision":<n>,"token":<t>,"plan":{…}}` — plan vs the committed state; stages the post-run snapshot under `token`. With `include_cost` and the project's `costs`, the effort map carries `cost.measured` (contract v7). |
| `restate` | `model`, `partitions: [keys]`, `include_cost?`, `include_queue?` | `{"status":"plan","revision":<n>,"token":null,"plan":{…}}` — **no token**: restatement never advances fingerprint state. It plans what `freshet restate` plans: declared grains map the partitions across models and each edge's `window` carries them forward. `partitions` must be non-empty and, for a model with a declared grain, keys of that grain (`2026-06-20` for `Day`); otherwise `{"status":"error"}` names the model, and any keys it refused. With `include_cost` and the project's `costs`, the effort map carries `cost.measured` (contract v7). |
| `graph` | — | `{"status":"graph","revision":<n>,"order":[models…]}` (topological). |
| `commit` | `token` | `{"status":"committed","revision":<n>,"state_version"?:<v>}` — the staged snapshot becomes the committed state. On a daemon started with `--state`, it is written to hosted state first, and only if that state is still at the version the plan was computed against; `state_version` is the version it landed as (or already held, when there was nothing new to write), and is absent without `--state`. The store is written outside the daemon's lock, so a reload can land while it writes. The commit still lands and counts as made before that reload: `revision` is the plan's, and the next plan compares the reloaded project with what was committed. |

Errors are `{"status":"error","message":"…"}` (bad JSON/op, unknown
materialization, dependency cycle, a table refused by `strict_refs`, or the token
failures below). A `reload` that fails leaves the previous project serving, at the
same revision.

Under `strict_refs` (on the request, or for every reload when the daemon was started
with `--strict-refs`, which no request relaxes), the refusal names every such table at
once, with the names one edit from each, worded as the CLI's:

```text
build_project: model `mart` reads `stgg`, which is neither a model nor a declared source: did you mean `stg`?
(a table read on purpose is declared as a source; an empty column list declares it without its columns)
```

The check runs on the incremental path too: a reload that keeps every model name and
the sources checks only the models it reparses, and keeps the others' answers, which
cannot have moved. A strict reload after a lenient one reparses nothing to refuse.

Every `reloaded` answer says whether it was strict (`"strict_refs":true|false`). A
daemon older than the field accepts `strict_refs` and ignores it, so a client that asks
should check the answer says `true`; the Python SDK refuses one that does not.
A daemon older than `warehouse` ignores it too, and compares names as written: a
client that names one should check the answer's `warehouse` is that name in lower
case; the Python SDK refuses one that is not. One older than `volatile_functions`
ignores them and reads every column calling one as deterministic: a client that
declares some should check the answer names the same list back, as the SDK does,
and the same for `set_returning_functions`, which an older daemon ignores by reading
a call to one as one value, and for `scalar_functions`, which it drops without a
word: a daemon that old has no `unknown_function` warning either (both are contract
v12), so only its answer, which does not name the list back, shows it. One older than
`schema` ignores it and reads a table named with
another schema as the model of its name, which plans more, never less; the SDK
refuses an answer that does not name it back all the same.

`incremental` is held with the project rather than resent on every `plan`:
replace declarations describe the models, so they belong to whatever `reload`
last established. Only the `replace` half is read — `grain` and `edges` drive
`plan_incremental`, which the daemon does not call. Omit it and every plan comes
back exactly as it did before contract v3.

### The revision-stamped plan → commit token contract

The planner core's discipline — *state advances only after a successful run* — carried
across a request boundary:

1. `plan` computes the plan **and stages the post-run snapshot** under a fresh
   `token`, stamped with the current project `revision`. Nothing is committed.
2. The embedder runs the plan (its orchestrator's job, outside the daemon).
3. `commit {token}` promotes that staged snapshot — **iff** the project
   revision has not moved since the plan.

Failure modes (exact strings):

- Reparsed in between (a `reload` that changed the project or the incremental
  config bumped the revision) →
  `{"status":"error","message":"stale plan: project changed since plan; re-plan"}`.
  The client must re-plan; this prevents a plan computed against an old graph
  committing over a newer one. A `reload` that changes neither — an editor
  re-saving a file it did not edit — keeps the revision and every outstanding token.
- Staged longer than the TTL (`DEFAULT_STAGED_PLAN_TTL`, 24 h; an embedder sets
  its own with `ProjectCache::with_staged_plan_ttl`) →
  `{"status":"error","message":"expired plan: token <t> waited longer than the 24h staged-plan TTL for its commit and was evicted; re-plan"}`.
- Pushed out by newer plans: at most **64** are staged (`MAX_STAGED_PLANS`),
  oldest evicted first →
  `{"status":"error","message":"evicted plan: token <t> was dropped to keep at most 64 uncommitted plans staged; re-plan"}`.
- Never staged, already committed, or evicted so long ago that its eviction
  record is gone (the daemon remembers the last 1,024 evictions) →
  `{"status":"error","message":"unknown or already-committed token <t>"}`.
- With `--state`, another writer committed to hosted state after the plan was
  computed → `{"status":"error","message":"state moved: plan <t> was computed against
  state version <a>, and another writer has since committed version <b>; re-plan"}`.
  The next plan is computed against that writer's state.
- With `--state`, the state server could not be reached or refused the commit (a
  read-only token) → an error that names the cause and says the plan **is still
  staged**: retry the commit. A retry of a commit that did land, its answer lost, is
  refused as moved; re-plan then. A plan whose state cannot be read is an error that
  says nothing was planned.

Captured session:

```text
> {"op":"reload","models":[["stg","select a from raw"],["mart","select a from stg"]],"sources":{"raw":["a"]}}
{"status":"reloaded","revision":1,"models":2,"reparsed":2,"full_rebuild":true,"full_rebuild_reason":"first load"}
> {"op":"plan"}
{"status":"plan","revision":1,"token":0,"plan":{"models":[{"name":"stg","reason":"directly_changed","unit":"full_model","depends_on":[]},{"name":"mart","reason":"directly_changed","unit":"full_model","depends_on":["stg"]}]}}
> {"op":"commit","token":0}
{"status":"committed","revision":1}
> {"op":"plan"}
{"status":"plan","revision":1,"token":1,"plan":{"models":[]}}
```

## 2. `freshet-embed` — the JSON funnel (the frozen wire contract)

Rust callers: `plan(PlanRequest) -> anyhow::Result<PlanResponse>` (typed, no
JSON hop). Bindings: `plan_from_json(&str) -> String`, which **always** returns
a JSON `PlanResponse` — errors come back as an `error` field, never a panic.

**Request** (`PlanRequest`): `models: [{name, sql, materialization?}]`,
`sources?: {table: [cols]}`, `prior_state?: StateSnapshot` (omit for a cold
plan), `restate?: {model, partitions}` (plan a data restatement instead of a
code-change plan), `incremental?` (the `incremental.json` document: grains,
edge windows, replace declarations), `render?: {dialect, schema?, recreate?}`
(attach SQL — contract v4), `include_cost?` / `include_queue?` (the effort map and
the executable queue), `budget_millicu?` (a processing cap), `strict_refs?` (refuse a
table that is neither a model nor one of `sources`, instead of planning it as an
external table; `[]` in `sources` declares a table without its columns), `costs?`
(`costs.json`: what the team's runs cost, which prices the effort map in its unit;
contract v7), `warehouse?` (`project.json`'s: `postgres`, `redshift`, `snowflake`,
`bigquery` or `databricks`, case-insensitive; names are then compared as that
warehouse reads them, so on PostgreSQL `select ID from Orders` is the same model as
`select id from orders` and re-casing a model rebuilds nothing, while a quoted name
stays exact. Without it names are compared as written, as before. It is independent of
`render.dialect`, and an unknown name is a `plan_error` listing the known ones; a
planner older than the field ignores it and compares names as written),
`volatile_functions?` (`project.json`'s: the project's own functions that can return
another value when called again; contract v9, below), `set_returning_functions?`
(`project.json`'s: the project's own functions that return rows; contract v10, below),
`scalar_functions?` (`project.json`'s: the project's own functions that return one
value) and `schema?` (`project.json`'s: the schema the models are built in), both
contract v12, below.


**Response** (`PlanResponse`): `models: [{name, reason, unit, depends_on, changed_columns, owed?}]` in
topological order; `next_state` (the snapshot to persist **after** a successful run —
stateless callers store it and pass it back as `prior_state` next time; absent
for restatements. Its fingerprints are the ones `freshet plan` and `freshet-serve`
write, taken from each model's syntax tree, so a comment, a re-indent, a keyword's case
or a redundant parenthesis rebuilds nothing, and a state any of them committed plans
the same through any other. A `prior_state` fingerprinted by an older scheme, as this
funnel's were before 2026-12-02 and as `freshet-api`'s still are, is re-keyed for each
model it still matches rather than rebuilt. It also carries `shapes`, a digest of each
model's query as built, opaque: 16 hex digits for the query's frame and 16 for a
count, that many for the output columns where a `*` decides them, and 32 per
projection item (in every CTE too), then, since 0.5, `#` and the names of the items
that are not a column passed on under its own name, each as its length in bytes, `:`
and the name (`#7:dollars`, or `#` alone). A digest 0.4.x writes has no `#`: 0.5
reads it as before, and makes it again for a model the plan leaves unchanged, so the
state is the one a fresh plan writes; 0.4.x reads a 0.5 digest as a shape that does
not fit, and counts every column. A derived table's or a CTE's column list (`from (…) as m(a, b)`) names the
items under it by position, as lineage reads it. The next plan proves an edit to a model against
its shape, matching columns by name: when the edit changes, adds or reorders
projection items, or a `*` gains a column, and no changed column feeds a filter, join
or grouping, it counts as changed only the columns the edit reaches (none for a
reorder, though a model reading the moved columns by position is planned whole), so a
model reading the others is not rebuilt. Any other edit (a column
removed among them, or renamed where the rename is not followed, below), a model with no shape (a set operation, or a
`prior_state` written before 2026-12-03) and a shape from another scheme or that does
not fit count every column, as before. A model renamed since `prior_state` and
otherwise as it was is planned alone, under its new name, and a model that reads it
there and is otherwise as it was is re-keyed in `next_state` rather than planned; a
view is planned, since the warehouse keeps its SQL. A column under a new name, its
expression the same, passed on (`amount_cents as amount`) or computed (`amount_cents /
100 as dollars`, read from the names the shape keeps), is followed the same way when
every model reading its model joins nothing NATURALly and either names neither name or
only switched to the new one: the model is planned with no column changed, and a reader
that only switched is re-keyed. A model renamed and edited at once is planned with the
columns its edit reaches, proven against the shape `prior_state` kept under its old name,
when a model reading it, read with it under the old name, is as `prior_state` recorded
it: what reads it follows it as a renamed model's readers do. Carry `shapes` with the
rest: a `next_state` that loses them plans the next edit to each model in full);
`error?: {code, message}` with codes `bad_request`
(unparseable request), `plan_error` (planning failed, e.g. unknown
materialization or model), `render_error` (`render` asked for SQL the renderer
refused, or an unknown dialect), `undeclared_table` (`strict_refs` refused a table,
named with the models and sources one edit from it — ``model `mart` reads `stgg`, which
is neither a model nor a declared source: did you mean `stg`?``; only ever returned when
asked for), `serialize_error`, and — from the C ABI only — `ffi_error`. `reason` is `"directly_changed"` or
`{"downstream":{"because_of","via_columns"}}`; `unit` is `"full_model"` or
`{"partitions":[…]}`.

`depends_on` (contract **v2**) is the model's upstream dependencies **narrowed to
models this plan also rebuilds** — the execution edge set, ready to use as a task's
`depends_on` with no filtering and no access to the wider project. It is separate
from `reason` on purpose: `reason` explains *why* a model is here and names a single
cause, so a model downstream of both `a` and `b` is blamed on one of them. Ordering a
run from attributions is under-constrained; ordering it from `depends_on` is exact.

It is **always present, including as `[]`**. An absent field means a v1 producer and
the consumer must fall back; `[]` is an authoritative "waits for nothing". Because
the plan is topologically ordered and edges are plan-restricted, every entry appears
earlier in `models` than the model naming it — so a consumer can build the DAG in one
pass.

```text
in : {"sources":{"raw":["a"]},"models":[{"name":"stg","sql":"select a from raw","materialization":"incremental"}]}
out: {"models":[{"name":"stg","reason":"directly_changed","unit":"full_model","depends_on":[],"changed_columns":["a"]}],"next_state":{"fingerprints":{"stg":7775248026630997488},"watermarks":{},"shapes":{"stg":"cc4cf4bfff5fec170000000000000000e81f9d049d551f2d719b50b9a4f0e9f3#"}},"cold":true}
```

The wire DTOs live *here* (not in the planner core) because `freshet-core`'s types are
deliberately serde-free; the `to_wire` conversion is an exhaustive no-wildcard
match, so an upstream enum change is a compile error, never a silently dropped
field.

**What is frozen is `PlanResponse`, not anything wrapped around it.** `freshet
submit` posts this exact object under a `plan` key, alongside a `graph` and an
opaque `options` blob — but that envelope belongs to whoever consumes the plan, not
to Freshet, and the CLI forwards everything outside `plan` and `graph` without
interpreting it. Do not read the envelope's shape as part of this contract: a
second consumer may wrap the same `PlanResponse` differently, which is the point of
freezing the payload rather than the request. The `plan` `submit` posts carries its
effort map (`cost`, as `include_cost` would ask for): the plan's own CU estimate at
the default rate card, which a consumer that runs plans on compute it supplies may
meter. A consumer that does not mirror `cost` ignores it — `dagron-state` does.
Against hosted state (`--state https://…`, §2a) the envelope also carries
`expected_version`: the hosted version the plan was computed against (`null` before
the first commit), so a consumer that holds plans for review can refuse one planned
against state that has since moved. A state file has no versions, and the key is
left out.

`next_state` is left out of the CLI's plans unless asked for: `freshet plan --json
--with-next-state` and `freshet submit --with-next-state` carry it, the exact snapshot
`plan --commit` writes once the plan has run (never for a plan over its `--budget`).
It is for a consumer that reviews plans before they run and holds the commit it later
receives to the plan it approved: the same snapshot, against the same version.

The consumer's reply is its own too. `submit` reads `run_id`, and, where the consumer
says where it shows the plan, `url` and `model_url` (`{model}` standing for a model's
name): it prints the first and writes both for the orchestrator with `--links`
([CONFIG.md](CONFIG.md#where-the-plan-is-shown)). Neither is part of this contract.

### Contract v3 — `replace`

Each model may carry what its rebuild does to the target relation:

```jsonc
{
  "name": "events",
  "reason": "directly_changed",
  "unit": { "partitions": ["2026-06-20"] },
  "depends_on": [],
  "replace": {
    "strategy": "insert_overwrite",     // | delete_insert | merge | replace_where | full_refresh
    "partition_column": "dt",           // omitted when the strategy needs none
    "unique_key": ["id"],               // omitted when empty
    "target": { "partitions": ["2026-06-20"] },   // or "whole"
    "widened": {                        // omitted when the declaration was honoured
      "widened_because": "not_incremental",
      "materialization": "table"
    }
  }
}
```

Two things to read carefully:

* **Absence is not a version signal here**, unlike `depends_on`. A v2 producer
  omits `replace` because it cannot produce one; a v3 producer omits it because
  the model declared no strategy. Both mean *apply no replace-specific behaviour*,
  so there is nothing for a consumer to branch on and no `null`-versus-absent
  dance to perform. `depends_on` needed that distinction because "waits for
  nothing" and "cannot tell you" demand opposite handling; this does not.
* **`widened` is the field that matters operationally.** It means the planner
  could not honour the declaration and escalated to a full refresh of the whole
  relation — the difference between rewriting two partitions and rewriting the
  table. A consumer that shows a human anything should show this.

Declarations come in on the request half, so every binding can produce a v3 plan:

```jsonc
{
  "models": [ … ],
  "incremental": {
    "models": {
      "events": { "replace": { "strategy": "insert_overwrite", "partition_column": "dt" } }
    }
  }
}
```

All of `incremental` is applied: `replace` for the op above, and `grain` and
`edges` through `freshet-incremental` — a restatement's partitions map across grains
and widen forward through each edge's window, exactly as `freshet restate` does.

### Contract v4 — `sql`

With `render: {"dialect": "postgres"}` (or `snowflake`, `bigquery`, `databricks`,
`redshift`), every model carries the statements that perform its rebuild:

```jsonc
"sql": {
  "dialect": "postgres",
  "statements": ["WITH freshet_deleted AS (\n  DELETE FROM events WHERE dt IN (DATE '2026-06-20')\n)\nINSERT INTO events (dt, user_id, n)\n…"],
  "atomic": true
}
```

Statements run **in order, on one session**, and carry no trailing `;`. Rendering
is all-or-nothing: a plan with a model the renderer refuses comes back as a
`render_error` naming every such model, never as a plan with some SQL missing. The
dialect rules and per-dialect forms: [CONFIG.md](./CONFIG.md#sql-rendering---sql).

### Contract v5 — `cost.unpruned_millicu`

The effort map (`include_cost`) gains the baseline pruning is measured against:
what the same change would cost if every model downstream of the changed ones were
rebuilt whole. `unpruned_millicu - total_millicu`, floored at zero, is the rebuild
work the plan avoids — Freshet's north-star metric. `freshet plan` prints it as its
last line; the Python SDK exposes it as `CostEstimate.avoided_millicu`.

### Contract v6 — `cold`

`"cold": true` on a code-change plan made with no committed state to diff against:
no `prior_state`, a state file or hosted state with no commits yet, or a snapshot
with no fingerprints. Nothing says any model was built before, so every model is
`directly_changed` and the plan rebuilds the project rather than a change to it.
Only the planner knows this — from outside, a cold plan and a change that really
touched every model look the same — so it says so, and a consumer that gates
rebuilds can hold a cold plan for a person by name rather than by its size
(dagron-state's `auto_approve` does).

The key is written only when true, so a warm plan's JSON is byte-for-byte what it was
under v5. A restatement reads no state and is never cold. A fingerprint-scheme
upgrade is not cold either: the CLI re-keys the models it finds unchanged instead of
rebuilding them. `freshet plan`, `freshet submit`, `freshet-serve` and every binding
over `freshet_embed::plan` set it; `freshet plan` without `--json` prints a line
saying the plan is cold and why.

### Contract v7 — `costs` and `cost.measured`

The request takes `costs`: the `costs.json` that `freshet cost record` keeps, what the
team's runs of each model cost in whatever unit it records them in:

```json
{"unit": "seconds", "models": {"stg_orders": {"full": [12.4, 11.8], "partition": [0.8]}}}
```

With `include_cost`, the effort map then carries `measured`, the same plan priced in
that unit beside the rate card:

```json
"cost": {
  "total_millicu": 2000, "per_model": [ … ], "unpruned_millicu": 2000,
  "measured": {
    "unit": "seconds", "total": 80.0, "measured": 40.0, "per_cu": 40.0,
    "unpruned": 80.0, "avoided": 0.0,
    "per_model": [
      {"model": "events", "value": 40.0, "source": "measured"},
      {"model": "daily", "value": 40.0, "source": "extrapolated"}
    ]
  }
}
```

A model with runs of its own is priced at their median (`source: "measured"`): a whole
rebuild, or the per-partition median times the partitions planned. One without is
priced at `per_cu`, the project's measured rate per CU (the median over every measured
model), times the CU the rate card gives it (`"extrapolated"`). `measured` is how much
of `total` came from models' own runs, so a figure that is mostly extrapolated says
so. `unpruned` prices the v5 baseline the same way, and `avoided` is `unpruned -
total` floored at zero: the rebuild work the plan avoids, in the team's unit. The
values are floats in that unit, as `costs.json` holds them; nothing converts between
units. They are always finite: JSON has no infinity, so an estimate that overflows (runs
recorded near the largest float) is left out rather than written as `null`.

Opt-in twice over, so a caller that sends neither gets the bytes it got under v6:
`costs` without `include_cost` adds nothing (there is no effort map to price), and
neither does a record with no run of a model in the project. A record with no unit or
a negative run is a `plan_error`. `freshet submit` prices the plan it sends from the
project's `costs.json`; `freshet-serve` holds `costs` from a `reload` (or
`--costs`, a file that may not exist yet) with the project and prices every `plan`
and `restate` that asks for cost. Costs never move the daemon's revision: no plan depends on them. `freshet plan
--json` carries no effort map, so it carries no measured estimate either; `freshet
plan` without it prints the measured line it always has.

### Contract v8 — `warnings`

A plan carries `warnings`: what the planner wants read before it runs. Today one kind,
`undeclared_table`:

```json
"warnings": [{
  "code": "undeclared_table",
  "message": "model `daily` reads `eventz`, which is neither a model nor a declared source: did you mean `events`? It is planned as an external table; strict_refs (--strict-refs) refuses it.",
  "model": "daily", "table": "eventz", "candidates": ["events"]
}]
```

A table a model reads that is neither a model nor a declared source, but one edit from
one (`candidates`, closest first), is most likely a typo. Without `strict_refs` it is
planned as an external table, as it always was, so the model that misspelled it lost
its edge and runs beside the model it meant. The plan now says so. A table close to
nothing is read on purpose, and says nothing. `message` is the sentence the CLI prints;
`model`, `table` and `candidates` are for a reader that acts on it. The key is written
only when there is a warning, so a plan without one is byte for byte what v7 wrote, and
an `error` response carries none. With `strict_refs` such a table is refused instead
(`undeclared_table`, §2), so a strict plan never warns of one.

Every producer sets it: `freshet_embed::plan` and every binding over it, `freshet plan
--json`, `freshet submit` and `freshet restate --json`, and `freshet-serve`, whose plans
and restatements carry the warnings of the reload that installed the project (the
reload's own `warnings` are the same sentences). A warning is about the project, not
only the models a plan rebuilds. `freshet-plan` reads it as `Plan.warnings` and hands
each `Task` its own model's, which `freshet-dagster` and `freshet-airflow` say as loudly
as their own warnings, and `warnings_elsewhere` the rest, which the job's description
and the DAG's doc say; the Python SDK reads it as `Plan.warnings`; the browser page
shows it above the plan. dagron-state holds a plan with one for a person whatever the
target's `auto_approve`, and its explanation says each before the table.

### Contract v9 — `volatile_functions`

A request can name the project's own functions that can return another value when
called again, as `project.json` declares them:

```json
{"warehouse": "postgres", "volatile_functions": ["analytics.draw_sample", "next_ticket"]}
```

The planner knows the warehouses' own (`random()`, `gen_random_uuid()`, `nextval`,
`now()`, …): a column that calls one is redrawn whenever its model rebuilds, so what
reads it rebuilds too, even when nothing it reads changed. A function the project
wrote itself it cannot see into, and read it as deterministic, so a model reading
`analytics.draw_sample(id) as bucket` kept the old draws when its model rebuilt for
another column. Declared, such a function is volatile where its value goes, as the
built-in ones are: in a column's value, in what decides the model's rows, and read as
a table (`from analytics.sample_rows(10)`). A name matches a call by its last part,
in any case, so `analytics.draw_sample` and `DRAW_SAMPLE` match a call to
`"analytics"."draw_sample"(…)` and to `draw_sample(…)` in another schema. That can
mark more than the function meant, which rebuilds more; it never marks less. An empty
name is a `plan_error`.

Declaring a function changes no model, so it rebuilds nothing by itself: the next
plan that rebuilds a model calling it rebuilds what reads that column. The response
is v8's; a planner older than the field ignores it, and plans as before.

Every producer reads it: each `freshet` command that reads a project directory, from
its `project.json`; `freshet-serve`'s `reload` (§1) and its `--project`/`--watch`
files; the browser page, from the `project.json` it is given; and the Python SDK's
`load_volatile_functions`.
A dbt project's manifest `functions` (dbt 1.11 and later) are read, and each is
volatile unless its `config.volatility` is `deterministic`, matched by name and by
alias. A function created outside dbt is not in the manifest: a `freshet.json` beside
`dbt_project.yml` declares it (contract v10, below).

### Contract v10 — `set_returning_functions`

A request can name the project's own functions that return rows, as `project.json`
declares them:

```json
{"warehouse": "postgres", "set_returning_functions": ["analytics.explode_items"]}
```

Called in a select list, a function that returns rows decides how many rows its model
has: `select order_id, explode_items(items) as item from orders` repeats `order_id`
once per item, so `order_id` reads `items` too, and an edit to the call is an edit to
every column of the model, not to `item` alone. The planner knows the warehouses' own
(`unnest`, `generate_series`, `jsonb_array_elements`, `explode`, …). One the project
wrote itself reads, in SQL, like a function of one value, so its sibling columns did
not read its inputs, and an edit to `items` upstream left what reads `order_id`
stale. Declared, it is read as the built-in ones are, in a select list at any depth
(`coalesce(explode_items(items), 0)`) and in a CTE. Names match as
`volatile_functions` do: by the last part, in any case; an empty name is a
`plan_error`.

Declaring one changes no model, so it rebuilds nothing by itself. It changes how a
model calling it in its select list is read, so the next edit to that model counts
every column of it as changed once, whether the edit is to the call or not, since its
stored shape was read without the declaration; it never counts fewer. The response
is v8's; a planner older than the field ignores it, and plans as before.

Every producer that reads `volatile_functions` reads it too: each `freshet` command
that reads a project directory, `freshet-serve`'s `reload` (which names the list
back) and its `--project`/`--watch` files (a changed list is a full rebuild of the
daemon's project), the browser page, and the Python SDK's
`load_set_returning_functions`. In a dbt project, a function whose `config.type` is
`table` returns rows. `freshet explain --against` also reads a `freshet.json` beside
`dbt_project.yml`, for the functions dbt did not create:

```json
{"volatile_functions": ["analytics.draw_sample"], "set_returning_functions": ["analytics.explode_items"]}
```

It is not `project.json` because other tools keep one at a project's root (Nx does).
It has `project.json`'s two lists and nothing else: a `warehouse` is refused, since a
dbt project's warehouse is the adapter its manifest was compiled for, and so is any
other field or an empty name. The report's `artifacts.declarations` names the file
it read.

### Contract v11 — `changed_columns` and `owed`

Each model of a plan says every column of it the plan moves, and whether the ledger
owes it:

```json
{"name": "customer_features", "reason": {"downstream": {"because_of": "stg_customers", "via_columns": ["region"]}},
 "unit": "full_model", "depends_on": ["customer_ltv", "stg_customers"], "changed_columns": ["ltv", "region"]}
```

`reason` names one cause, the first upstream to reach the model, and `via_columns`
that cause's columns. With `amount` and `region` changed together, `customer_features`
is downstream of `stg_customers` via `region`, though `ltv` moves too, through
`customer_ltv`. `changed_columns` is the whole set, from every change that reaches the
model: what the planner itself carries on to the models that read it. A directly
changed model names its own changed columns, after the column proof narrowed the edit
(every column of a new model, a restated one or a cold plan's). It is always written,
and empty for a model with no known columns: an external table, or a plan built by
hand.

`owed` is written, `true`, on a model the plan rebuilds because the ledger owes it
partitions: a restatement recorded with `--state` and not yet settled, or a run that
died. It is absent on every other model. The re-plan of an owed restatement also names
the chain the restatement planned: a model the ledger alone puts in the plan is
downstream of the first upstream in the plan whose moved columns reach it, by the
planner's own rule, as `freshet restate` printed it; one that nothing in the plan
reaches (the restated model itself) is `directly_changed`. Only the reason moves: what
is rebuilt, and how much, does not. A model both edited and owed is `directly_changed`
and `owed`. `freshet plan` says it to a person: `(owed: an unsettled restatement)` for
a model the ledger alone puts in the plan, and `; owed` after any other reason.

A request is v10's. A consumer older than the fields ignores them: dagron-state does
not mirror either, so a v11 plan compiles and explains as a v10 one did.
`freshet_plan.PlanModel` carries both (`()` and `False` from an older producer), and
so do its notebook rows; its sentences add `; owed: an unsettled restatement`.

### Contract v12 — `unknown_function`, `scalar_functions` and `schema`

The planner reads a call in a select list as returning one value unless it knows
otherwise. If the function in fact returns rows, it decides how many rows its model
has, every other column of that select reads what it reads, and a plan can leave out a
model those rows change. Freshet cannot tell such a function from one of one value, so
it names each call to a function it does not know, a second kind of warning:

```json
"warnings": [{
  "code": "unknown_function",
  "message": "model `tags` calls `explode_tags` in a select list, a function Freshet does not know, and reads it as returning one value. If it returns rows, declare it in set_returning_functions, or the plan can leave out a model whose rows it changes; if it returns one value, declare it in scalar_functions.",
  "model": "tags", "function": "explode_tags", "table": "", "candidates": []
}]
```

A function the planner knows is a built-in of the request's `warehouse`, SQL's own
syntax for one, or one the request declares: `volatile_functions`,
`set_returning_functions`, or the new `scalar_functions`, the project's own functions
that return one value. Declaring one changes no plan; it only says so, and the warning
goes. A declared name matches a call by its last part, in any case, as for
`volatile_functions`. The built-ins are that warehouse's alone (PostgreSQL's, checked
against `pg_proc`, and its common extensions; Redshift's with PostgreSQL's; Snowflake's;
BigQuery's; Databricks'), so `split(x, ',')` on PostgreSQL is warned of though BigQuery
has a `split`; a request naming no warehouse counts every one's. A call with a schema is
a built-in only where the warehouse keeps them (`pg_catalog.lower`, BigQuery's
`SAFE.SUBSTR` and `NET.HOST`, `SNOWFLAKE.CORTEX.COMPLETE`, Databricks'
`system.builtin.abs`): `analytics.lower(x)` is the project's own and warned of. A
PostgreSQL extension's function counts under any schema, where it was installed.
`function` is the name as the SQL calls it, once per model; for
this kind `table` is empty and `candidates` is `[]`, so a v8 reader keeps reading the
keys it knows. `strict_refs` does not refuse it, since a project's own scalar function
is common. Every producer that sets `undeclared_table` sets this, the daemon's reload
among them; `freshet-plan` reads `PlanWarning.function`, the Python SDK raises
`UnknownFunctionWarning`, and dagron-state holds the plan for a person, as for any
warning.

`schema` names the schema the project's models are built in:

```json
{"warehouse": "postgres", "schema": "analytics"}
```

A table resolves by its last name, so without it `elsewhere.stg_orders`, another
schema's table, reads as the model `stg_orders`, and its reader rebuilds with it. With
it, a name qualified with another schema (`elsewhere.stg_orders`,
`db.elsewhere.stg_orders`) is no model, whatever its last name: it is the source
`sources` declares under its schema (`"elsewhere.stg_orders": ["id", "amount_cents"]`),
or a table outside the project. Schemas compare in any case, so only one that is surely
another counts: `ANALYTICS.stg_orders` is still the model. A name without a schema
resolves as before, as a warehouse's search path may find a model under it. An empty
`schema` is a `plan_error`. A planner older than the field ignores it and reads such a
table as the model, which plans more, never less. The dbt reading needs none: dbt
draws each model's edges from its `ref()` calls, so a table named as written was never
an edge.

`freshet_embed::WIRE_CONTRACT_VERSION` names the revision (`"planner-embed/12"`); the
C ABI (`planner_contract_version()`), the wheel (`freshet_planner.WIRE_CONTRACT_VERSION`),
dagron-state and freshet-airflow all stamp the same string.

## 2a. Hosted state — what `freshet --state https://…` speaks

The CLI's second socket (after `submit`): state kept by a server instead of a file,
versioned, and committed by compare-and-swap. `freshet-state-server` serves it at
`https://<host>/v1/<name>`, one state per name; any server implementing these calls
works. `<url>` is what `--state` names, in full, and every call carries
`Authorization: Bearer $FRESHET_STATE_TOKEN`.

| Call | Request | Success | Other answers freshet reads |
|---|---|---|---|
| `GET <url>/current` | — | `200 {"version": int\|null, "snapshot": StateSnapshot}` | any non-`200`: an error carrying the server's `error` text |
| `POST <url>/commit` | `{"expected_version": int\|null, "snapshot": StateSnapshot, "summary": {...}}` | `200 {"version": N}` | `409 {"error", "expected", "found"}` → exit **3**; anything else → exit 1 |
| `GET <url>/history?limit=N[&before=V]` | — | `200 {"commits": [{"version", "committed_at", "summary"}], "limit": N, "next_before": V\|null}` | any non-`200`: an error carrying the server's `error` text |

`StateSnapshot` is the exact document a state file holds —
`{"fingerprints": {model: u64}, "watermarks": {model: string}, "shapes": {model:
string}}`, `shapes` left out when empty — so nothing is converted on the way:
`version` is the server's commit counter (`null` until the first commit), and
`expected_version` is the version the plan being committed was computed against. A
reply whose snapshot carries a field this freshet cannot keep is refused rather than
planned against, and `freshet-state-server` refuses a commit whose snapshot it could
not store whole (422). Both were true of `shapes` before the release that writes them
(2026-12-03): an older server refuses a commit carrying them, and an older freshet a
state that carries them. Upgrade the server, then every freshet that plans against it.

History is newest first. Each commit's `summary` is the server's own diff against
the commit before (`changed`: models whose fingerprint is new or different,
`removed`, `watermarks_changed`: models whose ledger moved) with the committer's
`summary` under `context`. `next_before` is the `before` for the next page, `null`
when the server keeps nothing older; a server that omits it does not page, and
`freshet history --before` refuses it. `freshet-state-server` caps a page at 100.

`freshet-state-server` answers two more reads, for its console (`apps/freshet-console`).
The CLI needs neither, so a server without them still serves `freshet`:

| Call | Success | Other answers |
|---|---|---|
| `GET /v1/` | `200 {"states": [{"name", "version", "committed_at", "models"}], "access": "open"\|"read"\|"commit"}`: every state with a commit, by name, and what the caller's token may do | `401` without a token the server accepts |
| `GET <url>/versions/{v}` | `200 {"version", "committed_at", "summary", "snapshot"}`: a kept commit and its snapshot | `404` for a version that never landed or that retention (`--keep`) dropped; `400` for a `v` that is not a positive integer |

Flags, exit codes and the lossless-mapping details:
[CONFIG.md](./CONFIG.md#state-a-file-or-hosted-state).

## 2b. Frozen formats

What another program reads from Freshet, and what a later Freshet reads from an
earlier one, is frozen. It changes only as a new version, and a version adds; it never
removes, renames or retypes.

| Format | Version | Held by |
|---|---|---|
| The plan request and response (§2) | `planner-embed/12` | `crates/freshet-embed/tests/contract/planner-embed-12.lock` |
| A rendered move (`freshet move --json`) | `freshet-move/1` | `…/contract/freshet-move-1.lock` |
| `state.json`, and hosted state's `snapshot` (§2a) | 1 | `…/contract/state-1.lock` |
| `costs.json` | 1 | `…/contract/costs-1.lock` |
| `project.json` | 4 | `…/contract/project-4.lock` |
| The fingerprints and shape digests in `state.json` | scheme `AstV3` since 0.5 (`AstV2` before, re-keyed), falling back to `TextV2`; digest scheme 2, ending in its items' names since 0.5 | `crates/freshet-fingerprint/tests/frozen/fingerprints.json`, `AstV3` over every test query in `…/frozen/ast_v3_pool.json`, and the shape digests over the same queries in `…/frozen/shape_pool.json` |

**Shapes.** A lock holds one line per JSON path: its type (`string`, `integer`,
`number`, `boolean`, `null`), or the value an enum or a constant gives it
(`response.models[].unit "full_model"`). `[]` stands for a list's items and `{}` for
a map's values. `crates/freshet-embed/tests/contract.rs` builds a value of every type
with every field filled. It uses struct literals with no `..`, and lists every enum's
variants through a `match` with no wildcard, so a new field or variant fails to
compile until it is recorded. The test then checks three things:

- the value's shape is the newest lock's;
- the newest plan and move locks are the versions the crate speaks;
- every lock keeps each line of the one before.

A lock records what can appear, not what must: when a field may be absent is said
where it is documented, above. To change a shape, bump the version and add the next
lock, holding every line of the last. In the same commit, update every consumer that
mirrors the shape: dagron-state, `freshet-plan` and the browser page.

**Fingerprints.** Each is a 64-bit SipHash-1-3 keyed with zeros, over bytes Freshet
spells itself (`freshet_state::FingerprintHasher`). A string is its UTF-8 bytes and
then `0xff`; an integer is its little-endian bytes at its stated width. Neither the
algorithm nor the encoding is the standard library's, which Rust leaves free to
change between releases, so neither moves with the compiler that built Freshet or
the target it runs on (the browser's planner is `wasm32`). The hash is the one
`std`'s `DefaultHasher` ran when the formats were frozen, so no fingerprint already
written moved.

`fingerprints.json` pins sixteen models' values:

- each scheme's fingerprint: `Text`, `AstV1`, `AstV2` and `AstV3` as written and
  folded both ways, and the planner core's own as releases before 0.4.0 wrote it;
- `TextV2`, which is the planner core's fingerprint and the one `AstV2` falls back to
  from 0.4.0 for SQL that does not parse (before 0.4.0 it fell back to `Text`);
- the shape digest, as written and folded.

`TextV2` was the first new scheme: `Text` and the core's own fingerprint before
0.4.0 collapsed whitespace inside quoted text, so `'a  b'` and `'a b'` hashed alike.
Its values were added beside the others, which did not move.

A vector never changes. What a fingerprint hashes changes only as a new scheme, with
vectors of its own, and the planner re-keys a model under the old scheme rather than
rebuild it (§2's `next_state`).

One input is not Freshet's, so the `AstV2` fingerprint is watched rather than
guaranteed. It hashes the parsed tree as `sqlparser` (pinned to 0.52.0) prints it
through Rust's derived `Debug`, whose output Rust does not promise to keep. The other
schemes, the core's fingerprint and the shape digests hash only text that Freshet or
the pinned parser writes. The vectors catch a parser or a compiler that prints one
of their sixteen trees differently, on the builds that run them: CI runs them on
every change, on the current stable Rust. A change that touches only a tree they do
not hold would pass them.

`AstV3` is the fix, and is what Freshet writes from 0.5. It hashes the same tree,
folded and without redundant parentheses as `AstV2`'s, but writes it in an encoding
Freshet spells (`crates/freshet-fingerprint/src/encode.rs`):

- each enum value is its variant's name, written as text, then its fields;
- each struct is its fields in order;
- each list is prefixed by its length, each option by a byte;
- each string ends in `0xff`.

Two queries share an `AstV3` value exactly when they share an `AstV2` one: a test
holds that over every query the planner's tests use, every corpus model and their
cosmetic variants, under every folding. The names are this encoding's, so a parser
release that renames a variant, or prints identifiers' positions, moves no value.
A release that adds a field or a variant does not compile until the encoding says
how to write it. A query holding DML, or ClickHouse's `NESTED` type, falls back to
`TextV2`.

`ast_v3_pool.json` pins `AstV3` far wider than the sixteen vectors:
- it holds 644 queries, every one the tests above use, as they stood for 0.5;
- for each, it marks which of its cosmetic spellings encode, 3,591 in all;
- under each folding, it holds one digest of those spellings' values.

`tests/ast_v3_pinned.rs` recomputes them. A parser upgrade must leave every one as it
is, and the test says which query moved, under which folding. Spellings that do not
encode are left out: a later parser may parse one, and its state holds a `TextV2`
value, which the planner re-keys.

`shape_pool.json` pins the shape digests over the same queries, 624 of which have a
shape:
- for each, it marks which spellings have one, 3,476 in all;
- under each folding, it holds one digest of those spellings' shape digests.

A shape digest hashes the query as the parser prints it, with the items the proof
compares taken out. So a parser upgrade must print them as this release does.
`tests/shapes_pinned.rs` recomputes them, and says which query moved. It also checks
that a shape made from the SQL and one made from the build's parsed tree, as the
daemon makes it, agree. A spelling with no shape (a set operation) is left out: its
state holds none.

A state 0.4 committed holds `AstV2` values. The first plan after the upgrade checks
each model's stored value against `AstV2` under the project's folding, as 0.4 wrote
it, and re-keys every model that matches: nothing rebuilds. `freshet plan` and the
daemon (`freshet-serve`) do this alike. Only the commit writes `AstV3`: until a plan
is committed, each plan parses each model once more, about 1.9 s at 100,000 models.
A state still holding `AstV2` values when 0.6 upgrades the parser cannot be re-keyed,
since 0.6 cannot compute `AstV2`. So upgrade through 0.5, and commit a plan under it
(`freshet plan --state … --commit`, or the daemon's `commit`) even when the plan
rebuilds nothing. A consumer that holds each commit that changes a fingerprint to a
plan it approved holds this one too: `freshet submit --with-next-state` sends it the
plan, of 0 models, to approve.

The way back costs a rebuild. 0.4 cannot compute `AstV3`, so once 0.5 has committed
a state, a 0.4 plan over it recognises no stored value and plans every parsed model
as changed (checked with 0.4.1's CLI). Move every client of one state to 0.5
together, above all every CI job that plans against one hosted state URL: a job
still on 0.4 rebuilds everything the first time it plans after a 0.5 commit, and so
does a rollback to 0.4.

## 3. The language bindings (marshalling-only)

All three route through `plan_from_json`; none contains planning logic.

### C ABI — `freshet-ffi` (always built; `cargo build -p freshet-ffi --release`)

```c
#include "planner.h"                                 // crates/freshet-ffi/include, generated by cbindgen
uint32_t    planner_abi_version(void);               // 1; bumped on any breaking change
const char *planner_contract_version(void);          // "planner-embed/12"; static, never free it
char       *planner_plan(const char *request_json);  // JSON in, JSON out
void        planner_string_free(char *ptr);          // the ONLY way to free the result
```

Contract: Rust allocates, Rust frees (`planner_string_free`, never libc
`free`); every entry is `catch_unwind`-wrapped so a panic becomes
`{"models":[],"error":{"code":"ffi_error",…}}`, not an unwind into C; a null or
non-UTF-8 request yields the same structured error; `planner_string_free(NULL)`
is a no-op. Targets Go/C++/C#/JNI hosts. `tests/c/run.sh` compiles a C harness
against the header and runs the golden request plus NULL, non-UTF-8 and malformed
requests and 200 alloc/free round trips under AddressSanitizer + LeakSanitizer +
UBSan (and `--valgrind`); CI also checks the header against the source.

### WASM — `freshet-wasm` (glue behind `--features wasm`; build with `wasm-pack build --features wasm`)

```js
import { plan } from "freshet-wasm";
const resp = JSON.parse(plan(JSON.stringify({
  models: [{ name: "stg", sql: "select a from raw" }],
  sources: { raw: ["a"] },
})));
```

Stateless: pass `prior_state` in, store `next_state` yourself. With the feature
off the crate is a plain Rust re-export of the same `plan` function (used for
native tests).

Refusals come back in the response, as everywhere. A panic cannot: WebAssembly does
not unwind, so it would end in a bare `RuntimeError: unreachable`. The module installs
a panic hook when it starts, which writes the panic's location and message to
`console.error` and throws them as a JS `Error` in its place:

```text
the planner panicked at crates/freshet-wasm/src/lib.rs:<line>:<col>:
<the panic's message>
```

The instance that threw is done for, since it stopped mid-call and a second panic in
it is a bare trap again. Make a fresh one from the same compiled module before
calling it again. Since the planner keeps no state between calls, this loses nothing.
Glue generated with wasm-bindgen's `--experimental-reset-state-function` (as
`apps/effortmap-web/scripts/build.sh` does) exports `__wbg_reset_state()`, which
replaces the instance in place, synchronously, and drops the old one with its memory.
The effort-map page's `planner.js` calls it for every throw out of the module.

`panic_for_test()` panics on purpose, so a test can show the above end to end. It is
for tests only: nothing should call it otherwise. It ships in the module rather than
in a test build, so the page's tests exercise the artifact that is served.

`JSON.parse` is fine for reading a plan, but not for `next_state`. Its fingerprints
are u64s past 2^53, which `JSON.parse` rounds without an error, and a rounded state
makes every model look edited. Carry `next_state` as text, or parse with something
that keeps large integers exact. `apps/effortmap-web` does both: `planner.js` cuts
`next_state` out of the response as text, and `json.js` parses the rest with any
integer past 2^53 as a `BigInt`.

### Python — `freshet-py` (glue behind `--features extension-module`; build with `maturin build --features extension-module`, abi3-py38 wheel)

```python
import json, freshet_planner
resp = freshet_planner.plan_dict({"models": [{"name": "stg", "sql": "select a from raw"}],
                             "sources": {"raw": ["a"]}})          # dict in, dict out
# or the string core: freshet_planner.plan(json.dumps(request)) -> str
try:
    freshet_planner.plan_dict({"models": [{"name": "m", "sql": "selec 1"}]})
except freshet_planner.PlannerError as e:     # .code ("plan_error"), .message, .response
    ...
```

`plan` returns the wire response verbatim, errors included, so it answers exactly
as every other binding does; `plan_dict` raises `PlannerError` instead of returning
a dict with an `error` key. One `abi3` wheel (`maturin build`, from
`crates/freshet-py`) covers CPython 3.8+ and is tested on 3.8 and 3.13.

## 4. Not built (do not look for it)

No gRPC server, by decision (2026-10-27): HTTP and JSON are the funnel every
binding shares, and nothing that consumes the planner asked for another transport.
(`freshet-serve` ships the HTTP transport and binary behind its `http` feature, a
bearer token through `FRESHET_SERVE_TOKEN`, and `--watch` behind `watch` — see
[CONFIG.md](./CONFIG.md).) The daemon plans code changes and restatements but does
not render SQL; use the CLI or the funnel (`render`) for that.
