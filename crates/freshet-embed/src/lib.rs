//! freshet-embed — the one pure-Rust funnel every binding marshals through.
//!
//! C-ABI ([`freshet-ffi`]), WASM ([`freshet-wasm`]), and Python ([`freshet-py`]) all
//! call into a SINGLE entry point here: JSON request in, stable JSON
//! [`PlanResponse`] out. This guarantees every surface answers identically (a
//! cross-binding golden test), and confines all `unsafe`/FFI to the thin binding
//! shims. In-process callers (CLI, daemon) use the typed [`plan`] instead and skip
//! the JSON hop.
//!
//! ## Why the wire DTOs live here, not upstream
//!
//! The planner core's `freshet-core` types ([`BackfillPlan`], [`BackfillReason`],
//! [`BackfillUnit`], …) deliberately derive only `Clone`/`Debug`/`Eq` — **not**
//! `serde`. That keeps the brain dependency-light, but it means you cannot
//! `serde_json::to_string` a `BackfillPlan` directly. So freshet-embed **owns the
//! frozen wire contract**: it mirrors those enums as [`WireReason`]/[`WireUnit`] and
//! converts via [`to_wire`] using an **exhaustive, no-wildcard** match — so the day
//! freshet-core adds a `BackfillReason` variant, this crate fails to *compile* until the
//! wire contract is updated, rather than silently dropping it.

pub mod measured;

use std::collections::{BTreeMap, BTreeSet};

use freshet_api::{
    estimate_compute_units, estimate_unpruned, BackfillPlan, BackfillReason, BackfillUnit, ChangeSpec, CostBasis, CostEstimate,
    CostModel, Materialization, ModelCost, PartitionChange,
};
use freshet_core::{Model, Project};
use freshet_fingerprint::{AstFingerprinter, Renames, TreeHashes};
use freshet_incremental::{Grain, IncrementalConfig, PartitionDomain};
use freshet_sql::{
    build_project, build_project_taking, Catalog, Folding, Reading, Undeclared, UndeclaredTable, UndeclaredTables,
    UnknownFunction, Warehouse,
};
use freshet_state::{StateBackend, StateSnapshot};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Wire contract (the FROZEN request/response shape)
// ---------------------------------------------------------------------------

/// The wire contract revision this crate speaks, for consumers that mirror the DTOs
/// instead of linking them (dagron-state keeps the same string as its
/// `WIRE_CONTRACT_VERSION`). Every revision is additive:
///
/// * **1** — the plan: models, reasons, units, estimate.
/// * **2** — `depends_on`, the plan-restricted edge set.
/// * **3** — `replace`, what each rebuild does to the relation.
/// * **4** — `sql`, the statements that perform it, when a dialect was asked for.
/// * **5** — `cost.unpruned_millicu`, the baseline the rebuild work avoided is
///   measured against.
/// * **6** — `cold`, on a plan made with no committed state to diff against.
/// * **7** — `costs` on the request, and `cost.measured`: the effort map priced in
///   the team's own unit from the runs it records.
/// * **8** — `warnings`: what the planner wants read before the plan runs, today a
///   table one edit from a model or source, planned as external.
/// * **9** — `volatile_functions` on the request: the project's own functions whose
///   result changes on every call, so what reads a column calling one rebuilds with it.
/// * **10** — `set_returning_functions` on the request: the project's own functions
///   that return rows, so a column beside a call to one reads what the call reads.
/// * **11** — `changed_columns` on each planned model, every column the plan moves
///   (the reason names one cause); and `owed`, on a model the plan rebuilds because
///   the state's ledger says an unsettled restatement owes it partitions.
/// * **12** — `scalar_functions` on the request: the project's own functions that
///   return one value. And a warning of a second kind, `unknown_function`, with a
///   `function` field: a call in a select list to a function neither built in nor
///   declared, read as returning one value.
///
/// Bump it with any field or variant change, in the same commit as the consumers'
/// golden fixtures.
pub const WIRE_CONTRACT_VERSION: &str = "planner-embed/12";

/// A request to plan a backfill. `models` + `sources` describe the project; the
/// caller passes prior state IN (stateless bindings have nowhere to persist it).
///
/// `Serialize` too, so the contract's freeze test (`tests/contract.rs`) can write the
/// request out and read it back: what it records is what this type reads.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PlanRequest {
    #[serde(default)]
    pub models: Vec<WireModel>,
    /// Source-table schemas for wildcard expansion / unqualified-ref resolution.
    #[serde(default)]
    pub sources: BTreeMap<String, Vec<String>>,
    /// The last committed snapshot (fingerprints + watermarks). Omit for a cold plan.
    #[serde(default)]
    pub prior_state: Option<StateSnapshot>,
    /// If present, plan a *data restatement* of these partitions instead of a
    /// code-change plan (does not read or advance fingerprint state).
    #[serde(default)]
    pub restate: Option<Restate>,
    /// Attach the effort map ([`WireCost`]) to the response.
    ///
    /// Opt-in, and default-`false` on purpose. `dagron-state` mirrors this contract
    /// rather than importing it (its `crates/` tree is published to a repo where the
    /// planner's source does not exist), so its half is guarded by a golden fixture
    /// and a version constant instead of by the compiler. A caller that does not ask
    /// for cost gets a response byte-identical to the one it got before this field
    /// existed, which is what keeps that duplication honest.
    #[serde(default)]
    pub include_cost: bool,
    /// Attach the executable queue ([`WireQueue`]) to the response.
    ///
    /// Separate from `include_cost` because it is the expensive half: a plan scoped
    /// to N partitions expands to N items per model, and a caller that only wants a
    /// total should not pay for the expansion.
    #[serde(default)]
    pub include_queue: bool,
    /// Per-model incremental declarations: `replace` resolves each model's write,
    /// and `grain` / `edges` drive partition propagation through
    /// `freshet_incremental::plan_incremental`. Omit it and every model resolves to no
    /// replace op and identity propagation, which is the pre-v3 behaviour exactly.
    ///
    /// This lives on the request rather than being CLI-only so every binding —
    /// FFI, WASM, Python — can produce a v3 plan. A contract only one producer
    /// can satisfy is not a contract.
    #[serde(default)]
    pub incremental: IncrementalConfig,
    /// Cap this plan at N **milliCU**, the self-hosted processing budget.
    ///
    /// This is the wire half of `freshet_api::ProcessingBudget`, which existed as a
    /// library type with no way to reach it: before this field, the processing cap
    /// described in the planner core's architecture notes was
    /// documented but unreachable through any shipped binary or binding — the cap
    /// could only be set by a Rust caller constructing a `BackfillPlanner` itself.
    /// Putting it on the request rather than in the CLI means every producer can
    /// set it, for the same reason `incremental` lives here.
    ///
    /// `None` is `ProcessingBudget::Unlimited` and is the default, so an existing
    /// caller's response is byte-identical to the one it got before this field
    /// existed. Milli-units, not whole CU, because the wire carries exact integers
    /// (see [`WireCost`]) — a fractional cap would be the one place a rounding
    /// decision could silently change whether a plan is admitted.
    #[serde(default)]
    pub budget_millicu: Option<u64>,
    /// Render each planned model's write as SQL in this dialect — contract v4.
    ///
    /// Opt-in like `include_cost`, for the same reason: a caller that does not ask
    /// gets the bytes it got before the field existed, which is what keeps the
    /// mirrored consumers (`dagron-state`, the Airflow package) honest. Asking is
    /// all-or-nothing: if any model cannot be rendered the response is an
    /// `error` with code `render_error` naming every such model, never SQL for some
    /// of them — running part of a plan rebuilds downstreams over stale upstreams.
    #[serde(default)]
    pub render: Option<RenderRequest>,
    /// Refuse a table that is neither a model nor one of `sources`, rather than
    /// plan it as an external table. A misspelled model (`from stgg` for `stg`) is
    /// otherwise external: the model loses its edge and runs beside the one it reads.
    ///
    /// Opt-in like `include_cost`, because a project may read tables it never
    /// declares; a caller that does not ask gets the bytes it got before the field
    /// existed. The refusal is an `error` with code `undeclared_table` naming every
    /// such table and the models and sources within one edit of it. `[]` in
    /// `sources` declares a table without its columns.
    #[serde(default)]
    pub strict_refs: bool,
    /// What the team's runs of each model cost, in its own unit: `costs.json`'s shape
    /// ([`measured::Costs`]) — contract v7. With `include_cost`, the effort map then
    /// carries `cost.measured`, the plan priced from those runs beside the rate card.
    ///
    /// Opt-in twice over, so a caller that sends neither gets the bytes it got before
    /// the field existed: without `include_cost` there is no effort map to price, and
    /// with no run recorded there is nothing measured to price it from, so neither
    /// adds `measured`. A record with no unit or a negative run is a `plan_error`.
    #[serde(default)]
    pub costs: Option<measured::Costs>,
    /// The warehouse the project runs on, as `project.json` names it
    /// ([`ProjectSettings`]): `postgres` | `redshift` | `snowflake` | `bigquery` |
    /// `databricks`. The plan then compares names as that warehouse reads them, so
    /// `select ID from T` and `select id from t` are one definition on PostgreSQL and
    /// re-casing a model rebuilds nothing; a quoted name it keeps exact.
    ///
    /// Opt-in like `include_cost`: a caller that does not say compares names as
    /// written, the bytes it got before the field existed. An unknown name is a
    /// `plan_error`, never a guess, since a wrong folding would merge two names the
    /// warehouse tells apart. Independent of `render.dialect`, which says what to write
    /// rather than how to read.
    #[serde(default)]
    pub warehouse: Option<String>,
    /// The project's own volatile functions (contract v9): functions whose result can
    /// change on every call, like `random()`, which SQL alone cannot tell from a
    /// deterministic one. A rebuild of a model draws a column calling one again, so what
    /// reads that column rebuilds with it, as for the built-in ones Freshet knows
    /// (`random`, `gen_random_uuid`, `now`, …; `freshet_sql::is_volatile_function`).
    ///
    /// Each is a name as the SQL calls it, qualified or not (`analytics.random_bucket`).
    /// A call matches by its last name, in any case, so a function of that name in
    /// another schema counts too: a rebuild too many, never one too few. A caller that
    /// sends none plans as before the field existed. An empty name is a `plan_error`,
    /// since it would declare nothing.
    #[serde(default)]
    pub volatile_functions: Vec<String>,
    /// The project's own set-returning functions (contract v10): table functions a
    /// model calls in its select list, which SQL alone cannot tell from a function of
    /// one value, as `unnest(tags)` and `generate_series(1, n)` return rows. A call to
    /// one makes rows, so every other column of that SELECT repeats once per row it
    /// returns, and what reads any of them rebuilds when what the call reads changes;
    /// an edit to the call itself reaches every column. Freshet knows the built-in ones
    /// (`freshet_sql::is_set_returning_function`).
    ///
    /// Names match as `volatile_functions` do, and a caller that sends none plans as
    /// before the field existed. A function that is volatile too is named in both. An
    /// empty name is a `plan_error`.
    #[serde(default)]
    pub set_returning_functions: Vec<String>,
    /// The project's own functions that return one value (contract v12): its scalar
    /// and aggregate functions. Declaring one changes no plan. It says the function
    /// returns no rows, so a call to it in a select list is not an `unknown_function`
    /// warning ([`PlanResponse::warnings`]). The `warehouse`'s own are known
    /// (`freshet_sql::Warehouse::is_builtin_function`; every warehouse's when it names
    /// none), called by name or under the schema where it keeps them.
    ///
    /// Names match as `volatile_functions` do, and a caller that sends none plans as
    /// before the field existed. A volatile function is named here too: being volatile
    /// says nothing of its rows. An empty name is a `plan_error`.
    #[serde(default)]
    pub scalar_functions: Vec<String>,
    /// The schema the project's models are built in (contract v12), as the warehouse
    /// names it (`analytics`). A table named with another schema
    /// (`elsewhere.stg_orders`) is then no model, whatever its last name: a source, if
    /// `sources` declares it by its last name or under its schema
    /// (`"elsewhere.stg_orders"`), or else a table outside the project, which a lenient
    /// plan warns of (`undeclared_table`) and `strict_refs` refuses. Schemas compare in
    /// any case. Without one, and for a name without a schema, a table resolves by its
    /// last name, as a search path may find a model under it: a caller that sends none
    /// plans as before the field existed. An empty name is a `plan_error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

/// What a project says about itself in `project.json`, beside its models.
///
/// The warehouse it runs on, which decides how its names are read
/// ([`PlanRequest::warehouse`]), its own volatile, set-returning and scalar functions
/// ([`PlanRequest::volatile_functions`], [`PlanRequest::set_returning_functions`],
/// [`PlanRequest::scalar_functions`]), and the schema its models are built in
/// ([`PlanRequest::schema`]).
/// The CLI and the daemon read it from
/// `--project`'s directory, beside the models, and the browser from the folder it is
/// given. A field this does not know is refused rather than ignored, so a misspelled
/// `warehouse` is not silently a project that compares names as written.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warehouse: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volatile_functions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub set_returning_functions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scalar_functions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

impl ProjectSettings {
    /// How this project's warehouse reads names: [`folding_of`] its `warehouse`.
    pub fn folding(&self) -> anyhow::Result<Folding> {
        folding_of(self.warehouse.as_deref())
    }

    /// How a build reads this project: [`reading_of`] its warehouse, the functions it
    /// declares and its models' schema.
    pub fn reading(&self) -> anyhow::Result<Reading> {
        reading_of(
            self.warehouse.as_deref(),
            &self.volatile_functions,
            &self.set_returning_functions,
            &self.scalar_functions,
            self.schema.as_deref(),
        )
    }
}

/// How a build reads a project on `warehouse` (how it reads names and which functions it
/// has built in, [`Reading::of_warehouse`]; as written, and every warehouse's built-ins,
/// when there is none) that declares `volatile_functions`, `set_returning_functions` and
/// `scalar_functions` its own, and builds its models in `schema`
/// ([`PlanRequest::schema`]). An empty name is an error: it would declare nothing.
pub fn reading_of(
    warehouse: Option<&str>,
    volatile_functions: &[String],
    set_returning_functions: &[String],
    scalar_functions: &[String],
    schema: Option<&str>,
) -> anyhow::Result<Reading> {
    let lists = [
        ("volatile_functions", volatile_functions),
        ("set_returning_functions", set_returning_functions),
        ("scalar_functions", scalar_functions),
    ];
    for (field, names) in lists {
        if names.iter().any(|f| f.trim().is_empty()) {
            anyhow::bail!("an empty name in `{field}`: each names a function, as the SQL calls it");
        }
    }
    let reading = match warehouse {
        None => Reading::new(Folding::AsWritten),
        Some(name) => Reading::of_warehouse(warehouse_named(name)?),
    };
    let reading = reading
        .with_volatile_functions(volatile_functions.iter().cloned())
        .with_set_returning_functions(set_returning_functions.iter().cloned())
        .with_scalar_functions(scalar_functions.iter().cloned());
    match schema {
        None => Ok(reading),
        Some(schema) if schema.trim().is_empty() => {
            anyhow::bail!("an empty `schema`: it names the schema the models are built in, as the warehouse names it")
        }
        Some(schema) => Ok(reading.with_schema(schema)),
    }
}

/// How the warehouse named `warehouse` reads names; as written when there is none.
/// An unknown name is an error naming the ones known, never a guess.
pub fn folding_of(warehouse: Option<&str>) -> anyhow::Result<Folding> {
    warehouse.map_or(Ok(Folding::AsWritten), |name| warehouse_named(name).map(Warehouse::folding))
}

/// The warehouse named `name`, in any case; an unknown name is an error naming the
/// ones known.
fn warehouse_named(name: &str) -> anyhow::Result<Warehouse> {
    Warehouse::named(name)
        .ok_or_else(|| anyhow::anyhow!("unknown warehouse `{name}` (expected {})", Folding::WAREHOUSES.join("|")))
}

/// What `PlanRequest::render` asks for.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RenderRequest {
    /// `postgres` | `snowflake` | `bigquery` | `databricks` | `redshift`.
    pub dialect: String,
    /// Qualify target relations with this schema (`analytics`, `proj.analytics`).
    #[serde(default)]
    pub schema: Option<String>,
    /// Models to recreate from their SQL even though their definition did not
    /// change — the escape hatch for a relation someone altered by hand. The models
    /// whose definition *did* change are recreated without being named here.
    #[serde(default)]
    pub recreate: Vec<String>,
}

/// One model definition on the wire.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WireModel {
    pub name: String,
    pub sql: String,
    /// `table` | `view` | `incremental`. Defaults to `table` (freshet-core's default).
    /// This is the minimal TODO-5 "materialization hint" — without it, a
    /// `build_project`-derived project is all `Table` and nothing is
    /// partition-scopable.
    #[serde(default)]
    pub materialization: Option<String>,
}

/// A data restatement request.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Restate {
    pub model: String,
    pub partitions: Vec<String>,
}

/// The stable response: the minimal, topologically-ordered plan.
#[derive(Clone, Debug, Serialize)]
pub struct PlanResponse {
    pub models: Vec<WirePlanModel>,
    /// The snapshot to persist AFTER a successful run (code-change plans only;
    /// `None` for restatements). Stateless callers store this themselves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_state: Option<StateSnapshot>,
    /// Present iff planning failed; `models` is then empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
    /// The effort map, when `PlanRequest::include_cost` asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<WireCost>,
    /// The executable queue, when `PlanRequest::include_queue` asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<WireQueue>,
    /// Budget headroom, present iff `PlanRequest::budget_millicu` set a cap.
    ///
    /// Not folded into `cost`: a capped deployment must be able to enforce its cap
    /// without also asking for the effort map, and `cost` is opt-in. They are
    /// computed from the same `estimate_compute_units` call when both are asked
    /// for, so they can never disagree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom: Option<WireHeadroom>,
    /// The plan was made with no committed state to diff against: a **cold plan**
    /// (contract v6). Nothing says any model was built before, so every model is
    /// `directly_changed` — the plan rebuilds the project, not a change to it.
    ///
    /// Said by the planner because only the planner knows it: from outside, a cold
    /// plan and a change that really touched every model look the same. A consumer
    /// that gates rebuilds (dagron-state's `auto_approve`) holds a cold plan for a
    /// person by this, rather than by its size.
    ///
    /// Serialized only when true, so a warm plan's JSON is what it was under v5.
    /// Never set on a restatement, which reads no state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cold: bool,
    /// What the planner wants read before this plan runs (contract v8). Two kinds:
    ///
    /// * `undeclared_table`: a table a model reads that is neither a model nor a
    ///   declared source but is one edit from one, most likely a typo. It was planned
    ///   as an external table, so the model that misspelled it lost its edge and runs
    ///   beside the model it meant. `strict_refs` refuses such a table instead.
    /// * `unknown_function` (contract v12): a model calls, in a select list, a
    ///   function that is neither built in nor declared. It was read as returning one
    ///   value. If it returns rows, the plan can leave out a model whose rows it
    ///   changed; declared in `set_returning_functions`, it plans what it does, and
    ///   declared in `scalar_functions`, the warning goes. `strict_refs` does not
    ///   refuse it, since a project's own scalar functions are common.
    ///
    /// Written only when there is one, so a plan without is what it was under v7.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<WireWarning>,
}

/// One of [`PlanResponse::warnings`].
///
/// `code` says which kind; `message` is the sentence to show a person, the one the
/// CLI prints; `model` is the model it is about. `table` and `candidates` are
/// `undeclared_table`'s: the table as the model's SQL writes it, and the models and
/// sources within one edit of it, closest first. `function` is `unknown_function`'s:
/// the function as the SQL calls it, and left out of every other kind. `table` and
/// `candidates` are written for every kind, empty where a kind has none, because a
/// reader of contracts v8 to v11 requires them; a reader may take them as optional.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireWarning {
    pub code: String,
    pub message: String,
    pub model: String,
    #[serde(default)]
    pub table: String,
    #[serde(default)]
    pub candidates: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub function: String,
}

/// The plan's warnings from a build's undeclared tables: each one a single edit from
/// a model or source, which is most likely a typo. A table nothing is close to is read
/// on purpose, and says nothing.
pub fn undeclared_warnings(undeclared: &[UndeclaredTable]) -> Vec<WireWarning> {
    undeclared
        .iter()
        .filter(|t| !t.candidates.is_empty())
        .map(|t| WireWarning {
            code: "undeclared_table".into(),
            message: format!("{t} It is planned as an external table; strict_refs (--strict-refs) refuses it."),
            model: t.model.clone(),
            table: t.table.clone(),
            candidates: t.candidates.clone(),
            ..WireWarning::default()
        })
        .collect()
}

/// The plan's warnings from a build's calls to functions Freshet does not know: each
/// read as returning one value, which a declaration confirms or corrects.
pub fn unknown_function_warnings(unknown: &[UnknownFunction]) -> Vec<WireWarning> {
    unknown
        .iter()
        .map(|u| WireWarning {
            code: "unknown_function".into(),
            message: format!(
                "{u}. If it returns rows, declare it in set_returning_functions, or the plan \
                 can leave out a model whose rows it changes; if it returns one value, \
                 declare it in scalar_functions."
            ),
            model: u.model.clone(),
            function: u.function.clone(),
            ..WireWarning::default()
        })
        .collect()
}

/// One model in the plan: why it rebuilds, at what granularity, and what it must
/// wait for.
#[derive(Clone, Debug, Serialize)]
pub struct WirePlanModel {
    pub name: String,
    pub reason: WireReason,
    pub unit: WireUnit,
    /// Upstream models **this plan also rebuilds** that must finish first.
    ///
    /// This is the plan's dependency edge set, not its attribution. `reason`
    /// answers *why* a model is here and names a single cause; that is a
    /// human-facing explanation, and using it as an execution edge is wrong:
    /// a model downstream of both `a` and `b` is blamed on only one of them, so
    /// an orchestrator built from `because_of` alone can start it before the
    /// other finishes.
    ///
    /// Restricted to models in [`PlanResponse::models`] on purpose. A dependency
    /// the plan does not rebuild needs no waiting, so this list is directly
    /// usable as a task's `depends_on` with no filtering and no access to the
    /// wider project. Sorted and deduplicated, and — because the plan is
    /// topologically ordered — every entry appears earlier in `models` than the
    /// model that names it.
    ///
    /// **Always serialized, including when empty.** An absent field means the
    /// producer predates this field (contract v1) and the consumer must fall
    /// back; an empty array means "this model waits for nothing", which is a
    /// different and authoritative answer.
    pub depends_on: Vec<String>,
    /// What this rebuild does to the target relation — contract v3.
    ///
    /// Present only for a model whose project declares a replace strategy. See
    /// [`freshet_incremental::replace`] for the vocabulary and for why an
    /// undeclared model gets no default.
    ///
    /// **Unlike [`Self::depends_on`], absence here is not a version signal**, and
    /// deliberately so. A v2 producer omits the field because it cannot produce
    /// one; a v3 producer omits it because this model declared nothing. Those
    /// read differently but they mean the same thing to a consumer — *no
    /// replace-specific behaviour applies* — so there is nothing for a version
    /// check to change. The v2 case needed the distinction because "no edges"
    /// and "I don't know my edges" demand opposite handling; this one does not,
    /// and inventing a `null`-versus-absent dance to express a difference that
    /// changes no behaviour would be ceremony, not safety.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace: Option<WireReplace>,
    /// The SQL that performs this model's rebuild — contract v4.
    ///
    /// Present iff the request asked for a dialect (`PlanRequest::render`), and then
    /// present on **every** model: a partially rendered plan is refused upstream
    /// rather than shipped. Like `replace`, absence is not a version signal — it
    /// means the caller did not ask.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql: Option<WireSql>,
    /// Every column of this model the plan moves — contract v11. `reason` names one
    /// cause, the first the planner met; a model two changes reach is moved by both,
    /// and this is the union, with the volatile columns any rebuild redraws. For a
    /// model that changed itself, the columns its edit changes (all of them, unless
    /// the column proof narrowed the edit). Empty for a model with no known columns.
    ///
    /// **Always serialized, including when empty**, like `depends_on`: absent means
    /// the producer predates the field, and a reader that needs the set plans one
    /// change at a time.
    pub changed_columns: Vec<String>,
    /// The state's ledger says an earlier restatement owes this model partitions it
    /// has not settled, and the plan rebuilds them — contract v11. Such a model is a
    /// seed of the plan, as an edited one is; it is `directly_changed` only where no
    /// upstream the plan also rebuilds reaches it. Absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owed: bool,
}

/// Wire mirror of [`freshet_render::RenderedSql`].
#[derive(Clone, Debug, Serialize)]
pub struct WireSql {
    /// The dialect it was rendered for, echoed so the SQL explains itself.
    pub dialect: String,
    /// Run **in order, on one session**; none carries a trailing `;`.
    pub statements: Vec<String>,
    /// Whether the statements are all-or-nothing when run that way. `false` means a
    /// failure part-way can leave the relation half-written — show it to a human.
    pub atomic: bool,
}

/// Wire mirror of [`freshet_incremental::ReplaceOp`].
///
/// Mirrored rather than re-exported, like every other DTO here: the contract is
/// frozen and the upstream type is not, so a refactor across the seam must be a
/// compile error in [`wire_replace`] rather than a silent reshaping of the wire.
#[derive(Clone, Debug, Serialize)]
pub struct WireReplace {
    pub strategy: WireReplaceStrategy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition_column: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unique_key: Vec<String>,
    pub target: WireReplaceTarget,
    /// Present when the declared strategy could not be honoured and this op was
    /// widened to a full refresh. A consumer that shows a human anything should
    /// show this: it is the difference between rewriting two partitions and
    /// rewriting the table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub widened: Option<WireWidening>,
}

/// Wire mirror of [`freshet_incremental::ReplaceStrategy`].
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WireReplaceStrategy {
    InsertOverwrite,
    DeleteInsert,
    Merge,
    ReplaceWhere,
    FullRefresh,
}

/// Wire mirror of [`freshet_incremental::ReplaceTarget`].
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WireReplaceTarget {
    Whole,
    Partitions(Vec<String>),
}

/// Wire mirror of [`freshet_incremental::Widening`].
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case", tag = "widened_because")]
pub enum WireWidening {
    NotIncremental { materialization: String },
    WholeModelInPlan,
    NoPartitionColumn { declared: WireReplaceStrategy },
    NoUniqueKey,
}

/// Wire mirror of [`freshet_core::BackfillReason`].
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WireReason {
    DirectlyChanged,
    Downstream { because_of: String, via_columns: Vec<String> },
}

/// Wire mirror of [`freshet_core::BackfillUnit`].
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WireUnit {
    FullModel,
    Partitions(Vec<String>),
}

/// A structured planning error.
#[derive(Clone, Debug, Serialize)]
pub struct WireError {
    pub code: String,
    pub message: String,
}

// --- the exhaustive, no-wildcard conversions (adding an upstream variant breaks
//     compilation here on purpose) ---

fn wire_reason(r: &BackfillReason) -> WireReason {
    match r {
        BackfillReason::DirectlyChanged => WireReason::DirectlyChanged,
        BackfillReason::Downstream { because_of, via_columns } => WireReason::Downstream {
            because_of: because_of.clone(),
            via_columns: via_columns.clone(),
        },
    }
}

fn wire_unit(u: &BackfillUnit) -> WireUnit {
    match u {
        BackfillUnit::FullModel => WireUnit::FullModel,
        BackfillUnit::Partitions(ps) => WireUnit::Partitions(ps.clone()),
    }
}

/// Convert a [`BackfillPlan`] into the wire response (without `next_state`/`error`).
///
/// Takes the `project` as well as the plan because the plan alone does not carry
/// the dependency graph — only a single-cause attribution per model. Deriving
/// execution edges from that attribution is the defect this signature exists to
/// close; see [`WirePlanModel::depends_on`].
///
/// `cfg` supplies the per-model replace declarations. Pass
/// [`IncrementalConfig::default()`] when the caller has none: resolution then
/// yields nothing for every model, which is the correct answer — an undeclared
/// project gets no replace ops rather than guessed ones.
pub fn to_wire(plan: &BackfillPlan, project: &Project, cfg: &IncrementalConfig) -> PlanResponse {
    // The plan's own membership. Edges are filtered through this so the emitted
    // list is complete on its own terms: everything a consumer must wait for, and
    // nothing it would have to look up elsewhere.
    let in_plan: BTreeSet<&str> = plan.models.iter().map(String::as_str).collect();
    let mut replace_ops = freshet_incremental::replace::resolve_plan(project, cfg, plan);

    let models = plan
        .models
        .iter()
        .map(|name| {
            let reason = plan
                .reasons
                .get(name)
                .map(wire_reason)
                // A selected model always has a reason; if not, label conservatively.
                .unwrap_or(WireReason::DirectlyChanged);
            let unit = plan.unit.get(name).map(wire_unit).unwrap_or(WireUnit::FullModel);
            let depends_on = plan_edges(project, name, &in_plan);
            let replace = replace_ops.remove(name).map(wire_replace);
            let changed_columns = plan.columns.get(name).map(|c| c.iter().cloned().collect()).unwrap_or_default();
            WirePlanModel {
                name: name.clone(),
                reason,
                unit,
                depends_on,
                replace,
                sql: None,
                changed_columns,
                owed: false,
            }
        })
        .collect();
    PlanResponse {
        models,
        next_state: None,
        error: None,
        cost: None,
        queue: None,
        headroom: None,
        cold: false,
        warnings: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// The effort map, and the queue it implies
// ---------------------------------------------------------------------------

/// Wire mirror of [`freshet_core::CostEstimate`] — the effort map.
///
/// The unit is the planner's own: **milliCU**, where `1_000` mCU is one whole
/// compute unit and one whole CU is defined upstream as "one full rebuild of one
/// `Table` model". This is a prediction read off a rate card ([`CostModel`]), not a
/// measurement: there is no benchmark behind it and no figure here is denominated
/// in seconds. A surface that renders it says CU.
///
/// Only the exact integer crosses the wire. The whole-CU figure a UI wants to print
/// is `total_millicu / 1_000`, derived at the edge rather than carried here, so the
/// contract has one number per fact.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WireCost {
    /// Exact total in milliCU. Integer, so sums and comparisons stay exact.
    pub total_millicu: u64,
    pub per_model: Vec<WireModelCost>,
    /// What the same change would cost without pruning: every model the directly
    /// changed ones reach downstream, them included, rebuilt whole (dbt's
    /// `--full-refresh -s changed+`). Contract v5. `unpruned_millicu - total_millicu`,
    /// floored at zero, is the rebuild work avoided — the product's north-star
    /// metric; see [`freshet_api::avoided_compute_units`]. Absent from a v4 producer.
    #[serde(default)]
    pub unpruned_millicu: u64,
    /// The same plan priced in the team's own unit, from the runs it records:
    /// present when the request carried `costs` with at least one run. Contract v7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured: Option<WireMeasured>,
}

/// Wire mirror of [`measured::MeasuredEstimate`]: a plan priced from what the team's
/// own runs cost, in the unit it records them in (`seconds`, `credits`, …).
///
/// A measurement where [`WireCost`] is a rate card, and labelled as one: every figure
/// says how much of it was measured, because an estimate that is mostly extrapolated
/// is a rate card with a different label. The values are floats in the team's unit,
/// exactly as `costs.json` holds them and the estimate computed them; Freshet never
/// converts between units.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireMeasured {
    pub unit: String,
    /// The whole plan.
    pub total: f64,
    /// How much of `total` came from the planned models' own runs; the rest is
    /// extrapolated at `per_cu`.
    pub measured: f64,
    /// The project's measured rate per whole CU, which a model with no runs of its
    /// own is priced at, times the CU the rate card gives it.
    pub per_cu: f64,
    /// Rebuilding every model downstream of the change whole, priced the same way:
    /// `cost.unpruned_millicu` in the team's unit.
    pub unpruned: f64,
    /// `unpruned - total`, floored at zero: the rebuild work the plan avoids, in the
    /// team's unit. Carried rather than derived at each edge, as `remaining_millicu`
    /// is, because the floor is a decision.
    pub avoided: f64,
    /// Each planned model's figure, in plan order, and where it came from.
    pub per_model: Vec<WireModelMeasured>,
}

/// One planned model's figure in [`WireMeasured`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireModelMeasured {
    pub model: String,
    pub value: f64,
    pub source: WireMeasuredSource,
}

/// Where a model's measured figure came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireMeasuredSource {
    /// The median of the model's own recorded runs.
    Measured,
    /// The project's measured rate per CU, times the model's CU on the rate card.
    Extrapolated,
}

/// Convert a [`measured::MeasuredEstimate`] into its wire form.
pub fn wire_measured(e: &measured::MeasuredEstimate) -> WireMeasured {
    WireMeasured {
        unit: e.unit.clone(),
        total: e.total,
        measured: e.measured,
        per_cu: e.per_cu,
        unpruned: e.unpruned,
        avoided: e.avoided(),
        per_model: e
            .per_model
            .iter()
            .map(|m| WireModelMeasured {
                model: m.model.clone(),
                value: m.value,
                // Exhaustive, no wildcard, as for every enum this contract mirrors.
                source: match m.source {
                    measured::Source::Measured => WireMeasuredSource::Measured,
                    measured::Source::Extrapolated => WireMeasuredSource::Extrapolated,
                },
            })
            .collect(),
    }
}

/// Price the effort map on `resp` from the team's recorded runs — contract v7.
///
/// Sets `cost.measured` when the response carries an effort map and `costs` records
/// at least one run of a model in `project`; leaves the response as it was otherwise.
/// Every producer that has a `costs.json` to hand (the funnel, `freshet submit`,
/// `freshet-serve`) prices it through this one function.
///
/// Only a finite estimate is attached. Runs recorded near `f64::MAX` can sum past it,
/// and JSON has no infinity: serde writes it as `null`, which no consumer of the
/// contract can read as a number. Such an estimate is left out, as one with no run
/// recorded is, and the rate card stands.
pub fn attach_measured(resp: &mut PlanResponse, project: &Project, plan: &BackfillPlan, costs: &measured::Costs) {
    if let Some(cost) = resp.cost.as_mut() {
        cost.measured = measured::estimate(project, plan, costs).as_ref().map(wire_measured).filter(is_finite);
    }
}

fn is_finite(m: &WireMeasured) -> bool {
    [m.total, m.measured, m.per_cu, m.unpruned, m.avoided].iter().all(|v| v.is_finite())
        && m.per_model.iter().all(|x| x.value.is_finite())
}

/// How much of a self-hosted processing budget this plan would spend.
///
/// The point of carrying this rather than only a pass/fail is that a cap discovered
/// by hitting it is not a budget, it is an outage. An operator on a capped build can
/// watch `remaining_millicu` fall across a week of ordinary plans and act before a
/// Monday-morning schema change is the thing that finds the ceiling.
///
/// `remaining_millicu` is the one derived number this contract carries on purpose —
/// elsewhere the rule is one number per fact, and a UI derives whole CU from milli.
/// The difference is that "remaining" has a semantic choice inside it: it **saturates
/// at zero** rather than going negative. Deciding that once here beats each of five
/// bindings picking a convention, and a negative headroom is not a quantity anyone
/// acts on — `exceeded` is the fact they act on.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WireHeadroom {
    /// The cap that was asked for, echoed so the response explains itself without
    /// the reader having to hold the request alongside it.
    pub cap_millicu: u64,
    /// What this plan is estimated to cost — the same number `cost.total_millicu`
    /// carries when `include_cost` was also set.
    pub used_millicu: u64,
    /// `cap - used`, saturating at zero. Zero means *no headroom left*, which is
    /// true both exactly at the cap and past it; `exceeded` separates those.
    pub remaining_millicu: u64,
    /// Did this plan breach the cap?
    ///
    /// Authoritative rather than derived: it is the gate's own answer, and
    /// `freshet_api::gate_against_budget` admits a plan exactly *at* the cap
    /// (`used <= cap`). An edge recomputing `used > cap` would be a second place
    /// for that boundary to be decided, and the two could drift.
    pub exceeded: bool,
}

impl WireHeadroom {
    /// Build a headroom view from a cap and an estimate, keeping the admit boundary
    /// in one place.
    fn new(cap_millicu: u64, used_millicu: u64) -> Self {
        Self {
            cap_millicu,
            used_millicu,
            remaining_millicu: cap_millicu.saturating_sub(used_millicu),
            // `<=`, matching `freshet_api::gate_against_budget`: a plan that lands
            // exactly on the cap is admitted, not rejected.
            exceeded: used_millicu > cap_millicu,
        }
    }
}

/// What one model contributes to the total, and on what grounds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireModelCost {
    pub model: String,
    pub millicu: u64,
    pub basis: WireCostBasis,
}

/// Wire mirror of [`freshet_core::CostBasis`] — the dimension the rate card charged.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireCostBasis {
    TableFull,
    ViewFull,
    IncrementalFull,
    IncrementalPartitions { count: usize },
    /// The plan named a model the project no longer knows about. Billed zero
    /// upstream rather than crashing the estimator; mirrored rather than dropped so
    /// a UI can show the row instead of silently losing it.
    UnknownModel,
}

/// One unit of executable work — the granularity a runner actually picks up.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireWorkItem {
    /// Position in the emission order. Dependency-safe: every item this one waits on
    /// has a strictly lower `seq`.
    pub seq: usize,
    pub model: String,
    /// `None` for a whole-model rebuild; `Some(p)` for one partition of one model.
    /// This is where a plan is *broken down*: a partition-scoped `Incremental` model
    /// with N affected partitions emits N items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition: Option<String>,
    /// Models that must finish before this item may start. Model-level, not
    /// item-level — see [`to_queue`] for why.
    pub depends_on: Vec<String>,
    /// This item's share of its model's cost, in milliCU. The shares of one model sum
    /// to exactly that model's total, so a per-partition column and a per-model total
    /// rendered side by side cannot disagree.
    pub millicu: u64,
    /// The concurrency wave this item belongs to: the model's longest-path depth
    /// within the plan. Every item in a wave may run at the same time.
    pub wave: usize,
}

/// The plan as an executable queue: what to run, in what order, at what width.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WireQueue {
    pub items: Vec<WireWorkItem>,
    /// `waves[i]` holds the `seq` of every item runnable in wave `i`. The number of
    /// waves is the plan's critical-path depth; the widest wave is the most
    /// parallelism the plan can use.
    pub waves: Vec<Vec<usize>>,
}

fn wire_cost_basis(b: &CostBasis) -> WireCostBasis {
    // Exhaustive, no wildcard — the same discipline as `wire_reason`/`wire_unit`
    // above. A new upstream `CostBasis` variant must break this build rather than
    // quietly serialize as something else.
    match b {
        CostBasis::TableFull => WireCostBasis::TableFull,
        CostBasis::ViewFull => WireCostBasis::ViewFull,
        CostBasis::IncrementalFull => WireCostBasis::IncrementalFull,
        CostBasis::IncrementalPartitions { count } => {
            WireCostBasis::IncrementalPartitions { count: *count }
        }
        CostBasis::UnknownModel => WireCostBasis::UnknownModel,
    }
}

/// Convert a [`CostEstimate`] into its wire form.
pub fn wire_cost(est: &CostEstimate, unpruned: &CostEstimate) -> WireCost {
    WireCost {
        unpruned_millicu: unpruned.total.0,
        total_millicu: est.total.0,
        per_model: est
            .per_model
            .iter()
            .map(|m: &ModelCost| WireModelCost {
                model: m.model.clone(),
                millicu: m.units.0,
                basis: wire_cost_basis(&m.basis),
            })
            .collect(),
        measured: None,
    }
}

/// Project a plan into the queue a runner would execute.
///
/// **Dependencies are model-level, deliberately.** An item for model `M` waits on
/// every in-plan upstream of `M`, not on the matching partition of that upstream.
/// Partition-to-partition edges would be sound only under the identity mapping
/// [`freshet_core::plan_backfill_scoped`] uses today; `freshet-incremental`
/// introduces lookback windows and non-aligned grains, under which partition `p` of
/// `M` reads *several* partitions of its upstream. A model-level barrier stays
/// correct under both, and the price of that conservatism is width inside a wave —
/// never a wrong result. Narrowing it is a change to make when the mapping is known,
/// not one to assume.
pub fn to_queue(project: &Project, plan: &BackfillPlan, cost: &CostEstimate) -> WireQueue {
    let in_plan: BTreeSet<&str> = plan.models.iter().map(String::as_str).collect();
    let by_model: BTreeMap<&str, u64> =
        cost.per_model.iter().map(|m| (m.model.as_str(), m.units.0)).collect();

    // Longest-path depth over in-plan edges. `plan.models` is topologically ordered,
    // so a single forward pass settles every depth.
    let mut depth: BTreeMap<&str, usize> = BTreeMap::new();
    for name in &plan.models {
        let d = upstreams_in_plan(project, name, &in_plan)
            .iter()
            .map(|u| depth.get(u.as_str()).copied().unwrap_or(0) + 1)
            .max()
            .unwrap_or(0);
        depth.insert(name.as_str(), d);
    }

    let mut items: Vec<WireWorkItem> = Vec::new();
    for name in &plan.models {
        let depends_on = upstreams_in_plan(project, name, &in_plan);
        let wave = depth.get(name.as_str()).copied().unwrap_or(0);
        let total = by_model.get(name.as_str()).copied().unwrap_or(0);
        // A whole-model rebuild is one item; a partition-scoped one is one item per
        // partition. An empty partition list means the plan scoped the model to
        // nothing, which is still one no-op item rather than a silently dropped model.
        let partitions: Vec<Option<String>> = match plan.unit.get(name) {
            Some(BackfillUnit::Partitions(ps)) if !ps.is_empty() => {
                ps.iter().map(|p| Some(p.clone())).collect()
            }
            _ => vec![None],
        };
        let shares = split_millicu(total, partitions.len());
        for (partition, millicu) in partitions.into_iter().zip(shares) {
            items.push(WireWorkItem {
                seq: items.len(),
                model: name.clone(),
                partition,
                depends_on: depends_on.clone(),
                millicu,
                wave,
            });
        }
    }

    let mut waves: Vec<Vec<usize>> = Vec::new();
    for item in &items {
        if waves.len() <= item.wave {
            waves.resize(item.wave + 1, Vec::new());
        }
        waves[item.wave].push(item.seq);
    }
    WireQueue { items, waves }
}

/// The models `name` selects from that are themselves in the plan. An upstream that
/// is *not* in the plan needs no barrier: the planner already decided it does not
/// rebuild, so it is available before the plan starts.
fn upstreams_in_plan(project: &Project, name: &str, in_plan: &BTreeSet<&str>) -> Vec<String> {
    project
        .get(name)
        .map(|m| m.depends_on.iter().filter(|u| in_plan.contains(u.as_str())).cloned().collect())
        .unwrap_or_default()
}

/// Split `total` into `n` shares summing to exactly `total`, remainder to the
/// earliest items.
///
/// Exactness is the point. A UI shows per-partition costs beside a per-model total,
/// and a column that does not add up reads as a bug in the planner rather than as
/// rounding.
fn split_millicu(total: u64, n: usize) -> Vec<u64> {
    if n == 0 {
        return Vec::new();
    }
    let n64 = n as u64;
    let (base, rem) = (total / n64, total % n64);
    (0..n64).map(|i| base + u64::from(i < rem)).collect()
}

/// [`to_wire`] plus the effort map and, when asked, the queue it implies.
///
/// Both are opt-in and both are computed from one [`estimate_compute_units`] call,
/// so the totals in `cost` and the shares in `queue` come from the same arithmetic.
pub fn to_wire_with_estimate(
    project: &Project,
    plan: &BackfillPlan,
    cfg: &IncrementalConfig,
    cost_model: &CostModel,
    include_cost: bool,
    include_queue: bool,
) -> PlanResponse {
    to_wire_with_estimate_and_budget(project, plan, cfg, cost_model, include_cost, include_queue, None)
}

/// [`to_wire_with_estimate`] plus the processing-budget gate.
///
/// A `budget_millicu` forces the estimate even when neither `include_cost` nor
/// `include_queue` asked for it. That is not an oversight: you cannot enforce a cap
/// without pricing the plan, so asking for a budget is asking to pay for the
/// estimate. It is the cheap half — `estimate_compute_units` walks the plan, while
/// the queue expansion is what costs per partition.
pub fn to_wire_with_estimate_and_budget(
    project: &Project,
    plan: &BackfillPlan,
    cfg: &IncrementalConfig,
    cost_model: &CostModel,
    include_cost: bool,
    include_queue: bool,
    budget_millicu: Option<u64>,
) -> PlanResponse {
    let mut resp = to_wire(plan, project, cfg);
    if !include_cost && !include_queue && budget_millicu.is_none() {
        return resp;
    }
    let est = estimate_compute_units(project, plan, cost_model);
    if include_queue {
        resp.queue = Some(to_queue(project, plan, &est));
    }
    if include_cost {
        resp.cost = Some(wire_cost(&est, &estimate_unpruned(project, plan, cost_model)));
    }
    if let Some(cap) = budget_millicu {
        resp.headroom = Some(WireHeadroom::new(cap, est.total.0));
    }
    resp
}

/// Attach each model's rendered SQL to a wire response — contract v4.
///
/// Renders through [`freshet_render::render_plan`], so the replace ops behind the
/// SQL are resolved exactly as the response's own `replace` fields were. All or
/// nothing: on failure `resp` is left untouched and the error names every model that
/// could not be rendered.
pub fn attach_sql(
    resp: &mut PlanResponse,
    project: &Project,
    plan: &BackfillPlan,
    cfg: &IncrementalConfig,
    opts: &freshet_render::RenderOptions,
) -> Result<(), freshet_render::RenderErrors> {
    let mut rendered = freshet_render::render_plan(project, plan, cfg, opts)?;
    for m in &mut resp.models {
        m.sql = rendered.remove(&m.name).map(|r| WireSql {
            dialect: r.dialect.as_str().to_string(),
            statements: r.statements,
            atomic: r.atomic,
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The move contract (a document of its own, beside the plan contract)
// ---------------------------------------------------------------------------

/// The move contract revision. A document of its own rather than a field on the
/// plan, so a plan consumer is never asked to understand a move. dagron-state keeps
/// the same string as its `MOVE_CONTRACT_VERSION`.
///
/// * **1** — units of unload, load and parity, from `freshet move`.
pub const MOVE_CONTRACT_VERSION: &str = "freshet-move/1";

/// A rendered move, for dagron to run: every unit's unload, load and parity check.
#[derive(Clone, Debug, Serialize)]
pub struct WireMove {
    pub contract: &'static str,
    pub from: String,
    pub to: String,
    /// The stage's root. Every unit's `location` is directly under it.
    pub stage: String,
    pub units: Vec<WireMoveUnit>,
    /// Models the plan names that are not moved, and why (views).
    pub not_moved: Vec<WireNotMoved>,
}

/// One copy. The three steps run in order: `unload`, `load`, then the parity check
/// on `parity`'s two sides. Units are independent of one another.
#[derive(Clone, Debug, Serialize)]
pub struct WireMoveUnit {
    pub model: String,
    /// `None` moves the whole relation. Always serialized: `null` is an answer.
    pub partition: Option<WirePartition>,
    pub location: String,
    pub unload: WireStep,
    pub load: WireStep,
    pub parity: WireParity,
}

#[derive(Clone, Debug, Serialize)]
pub struct WirePartition {
    pub column: String,
    pub key: String,
    /// `string`, `date` or `int`, as in `incremental.json`.
    pub partition_type: &'static str,
}

/// Statements one task runs, in order, on one session.
#[derive(Clone, Debug, Serialize)]
pub struct WireStep {
    /// The `SQL_ENGINE` that runs them: the dialect, or `duckdb` on a Postgres side.
    pub engine: &'static str,
    /// None carries a trailing `;`.
    pub statements: Vec<String>,
    pub atomic: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct WireParity {
    pub source: WireParitySide,
    pub target: WireParitySide,
}

/// What `dagron-step-sql parity` compares on one side: its `PARITY_*_ENGINE`,
/// `…_SCHEMA`, `…_TABLE`, `…_RELATION` and `…_WHERE`.
#[derive(Clone, Debug, Serialize)]
pub struct WireParitySide {
    pub engine: &'static str,
    pub schema: Option<String>,
    pub table: String,
    pub relation: String,
    pub predicate: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct WireNotMoved {
    pub model: String,
    pub reason: String,
}

/// The wire form of a rendered move.
pub fn wire_move(m: &freshet_render::migrate::RenderedMove, opts: &freshet_render::migrate::MoveOptions) -> WireMove {
    use freshet_incremental::PartitionType;
    use freshet_render::migrate::{ParitySide, StepSql};
    let step = |s: &StepSql| WireStep { engine: s.engine, statements: s.statements.clone(), atomic: s.atomic };
    let side = |s: &ParitySide| WireParitySide {
        engine: s.engine,
        schema: s.schema.clone(),
        table: s.table.clone(),
        relation: s.relation.clone(),
        predicate: s.predicate.clone(),
    };
    WireMove {
        contract: MOVE_CONTRACT_VERSION,
        from: opts.from.as_str().to_string(),
        to: opts.to.as_str().to_string(),
        stage: opts.stage.root.clone(),
        units: m
            .units
            .iter()
            .map(|u| WireMoveUnit {
                model: u.model.clone(),
                partition: u.partition.as_ref().map(|p| WirePartition {
                    column: p.column.clone(),
                    key: p.key.clone(),
                    partition_type: match p.partition_type {
                        PartitionType::String => "string",
                        PartitionType::Date => "date",
                        PartitionType::Int => "int",
                    },
                }),
                location: u.location.clone(),
                unload: step(&u.unload),
                load: step(&u.load),
                parity: WireParity { source: side(&u.source), target: side(&u.target) },
            })
            .collect(),
        not_moved: m.not_moved.iter().map(|n| WireNotMoved { model: n.model.clone(), reason: n.reason.clone() }).collect(),
    }
}

/// A code-change plan against committed state, and what committing it writes.
#[derive(Clone, Debug)]
pub struct CodeChangePlan {
    pub plan: BackfillPlan,
    /// Models whose own definition changed since `prior` — new or edited. These, and
    /// only these, are what a renderer recreates rather than writes into
    /// (`freshet_render::RenderOptions::recreate`). Not the same set as the plan's
    /// `DirectlyChanged` models: a restatement a crash interrupted is recovered from
    /// the ledger as a direct change too, and its definition did not move.
    pub redefined: BTreeSet<String>,
    /// The snapshot to commit once the plan has run successfully: the new
    /// fingerprints, and the ledger settled for everything the plan rebuilt.
    pub next_state: StateSnapshot,
    /// Models renamed since `prior`, each built under its new name with no column
    /// changed (or, renamed and edited, with the columns its edit reaches), and the
    /// models that follow them: those are not in `redefined`, since only the name they
    /// read moved ([`freshet_fingerprint::follow_renames`]).
    pub renames: Renames,
    /// Models the plan rebuilds because `prior`'s ledger says an unsettled restatement
    /// (or a run that died) owes them partitions — whether or not they also changed.
    /// [`mark_owed`] puts this on the wire.
    pub owed: BTreeSet<String>,
}

/// Mark each model of `resp` that `owed` names as owed (contract v11).
pub fn mark_owed(resp: &mut PlanResponse, owed: &BTreeSet<String>) {
    for m in &mut resp.models {
        m.owed = owed.contains(&m.name);
    }
}

/// Name an upstream cause for each model in `owed_only`: models the plan rebuilds only
/// because the ledger owes them partitions.
///
/// The ledger's re-plan seeds each owed model, so the planner calls every one of them
/// directly changed, though the restatement that recorded the debt had planned all
/// but its first as downstream of it. Where an upstream the plan also rebuilds reaches
/// one, its reason says so again, through the columns that upstream moves: the first
/// such upstream in the plan's order, by the planner's own rule
/// ([`freshet_core::columns_reached`]). One that nothing in the plan reaches stays
/// directly changed. Only the reason moves: what is rebuilt, and how much, does not.
fn attribute_owed(project: &Project, plan: &mut BackfillPlan, owed_only: &BTreeSet<String>) {
    for name in owed_only {
        if !matches!(plan.reasons.get(name), Some(BackfillReason::DirectlyChanged)) {
            continue;
        }
        let Some(model) = project.get(name) else { continue };
        let cause = plan.models.iter().filter(|u| model.depends_on.contains(u)).find_map(|u| {
            let via = freshet_core::columns_reached(project, u, plan.columns.get(u)?, name)?;
            Some((u.clone(), via))
        });
        if let Some((because_of, via)) = cause {
            plan.reasons
                .insert(
                    name.clone(),
                    BackfillReason::Downstream { because_of, via_columns: via.into_iter().collect() },
                );
        }
    }
}

/// What a redefined model's edit reaches, and the shapes a plan's state carries on:
/// each redefined model's output columns that
/// `freshet_fingerprint::columns::changed_columns` proves against its shape in the
/// prior state (every one, when it has none or the proof gives up), and every model's
/// shape, the prior one for a model that was not redefined. The core facade's own type,
/// so that [`SqlColumnProof`] hands [`narrow_renamed`]'s answer to it as it is. Its
/// `unchanged` is [`SqlColumnProof`]'s alone: [`narrow`], [`narrow_with`] and
/// [`narrow_renamed`] leave it empty, since their callers take what is unchanged out of
/// `redefined` first ([`freshet_fingerprint::reconcile_from`],
/// [`freshet_fingerprint::follow_renames`]).
pub use freshet_api::Narrowed;

/// Narrow each of `redefined` to the columns its edit reaches, and carry the shapes
/// on. The CLI, the funnel and the daemon all narrow through this, so they plan alike.
///
/// A shape is made only where none can be carried, which after the first plan with a
/// state is the redefined models alone: each one costs a parse of its SQL. The first
/// plan over a state written before 0.5 makes every model's once, since a shape then
/// kept no names ([`freshet_fingerprint::columns::keeps_names`]). Each model
/// is read as `reading` reads it, which must be how the project was built: its names
/// as its warehouse folds them, and the functions it declares set-returning as ones
/// that make rows.
pub fn narrow(project: &Project, prior: &StateSnapshot, redefined: &BTreeSet<String>, reading: &Reading) -> Narrowed {
    narrow_with(project, prior, redefined, reading, |_, model| {
        freshet_fingerprint::columns::digest(&model.sql, model, reading).ok()
    })
}

/// The column proof as the core facade takes it
/// ([`freshet_api::BackfillPlanner::with_column_proof`]), reading each model as
/// `reading` does, which must be how the project was built. An embedder of the facade
/// then plans a code edit as [`plan_code_change`] does for the CLI, the daemon and this
/// funnel, and commits the state the next plan proves against:
///
/// - each model's fingerprint is [`AstFingerprinter`]'s, so a comment, a keyword's case
///   or a redundant parenthesis redefines nothing;
/// - a fingerprint written under another scheme, the core's text one among them, is
///   re-keyed where the model is as it was ([`freshet_fingerprint::reconcile_from`]),
///   so plugging the proof into a facade that ran without it rebuilds nothing;
/// - a renamed model or column is followed ([`freshet_fingerprint::follow_renames`]):
///   the renamed model is built and reaches no column, and a model that reads it under
///   its new name and is otherwise as it was is unchanged;
/// - each redefined model counts the columns its edit reaches ([`narrow_renamed`]).
///
/// The facade has no parse of the project to hand over, so each plan parses every
/// model to fingerprint it, where the funnel finishes the hashes its build made.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SqlColumnProof {
    pub reading: Reading,
}

impl freshet_api::ColumnProof for SqlColumnProof {
    fn fingerprint(&self, project: &Project) -> BTreeMap<String, u64> {
        AstFingerprinter::new().reading(&self.reading).fingerprint_project(project)
    }

    fn narrow(
        &self,
        project: &Project,
        prior: &StateSnapshot,
        current: &BTreeMap<String, u64>,
        redefined: &BTreeSet<String>,
    ) -> Narrowed {
        let fp = AstFingerprinter::new().reading(&self.reading);
        let mut changed = freshet_fingerprint::reconcile_from(prior, project, &fp, current.clone()).changed;
        let renames = freshet_fingerprint::follow_renames(prior, project, current, &mut changed, &fp);
        let mut narrowed = narrow_renamed(project, prior, &changed, &renames, &self.reading, |_, model| {
            freshet_fingerprint::columns::digest(&model.sql, model, &self.reading).ok()
        });
        narrowed.unchanged = redefined.difference(&changed).cloned().collect();
        narrowed
    }
}

/// [`narrow`], taking each shape it has to make from `shape_of(name, model)`: for a
/// caller that keeps every model's
/// [`SqlShape`](freshet_fingerprint::columns::SqlShape) across plans, as the daemon
/// does, so that no plan parses. `shape_of` must answer what
/// [`freshet_fingerprint::columns::digest`] would under `reading`.
pub fn narrow_with(
    project: &Project,
    prior: &StateSnapshot,
    redefined: &BTreeSet<String>,
    reading: &Reading,
    shape_of: impl FnMut(&str, &Model) -> Option<String>,
) -> Narrowed {
    narrow_renamed(project, prior, redefined, &Renames::default(), reading, shape_of)
}

/// [`narrow_with`], once [`freshet_fingerprint::follow_renames`] has found `renames`
/// and taken the models that follow them out of `redefined`. A renamed model is its old
/// self under a new name: it is built, but reaches no column of what reads it. So is a
/// renamed column, of a model whose readers follow it. A model renamed and edited at
/// once is built, and reaches the columns its edit does, proven against the shape it was
/// built with under its old name. A model that follows any of these gets a new shape,
/// since the one it had names the old one.
pub fn narrow_renamed(
    project: &Project,
    prior: &StateSnapshot,
    redefined: &BTreeSet<String>,
    renames: &Renames,
    reading: &Reading,
    mut shape_of: impl FnMut(&str, &Model) -> Option<String>,
) -> Narrowed {
    let mut out = Narrowed::default();
    // Models that read a redefined one by position, whose columns moved.
    let mut by_position: BTreeSet<String> = BTreeSet::new();
    for name in project.names() {
        let model = project.get(name).expect("names() yields known models");
        let edited = redefined.contains(name);
        // A shape written before 0.5 keeps no names: made again, once, so a state planned
        // over an older one is the state planned afresh.
        let carried = if edited || renames.followed.contains(name) {
            None
        } else {
            prior.shapes.get(name).filter(|shape| freshet_fingerprint::columns::keeps_names(shape))
        };
        match carried {
            Some(shape) => {
                out.shapes.insert(name.clone(), shape.clone());
            }
            None => {
                if let Some(shape) = shape_of(name, model) {
                    out.shapes.insert(name.clone(), shape);
                }
            }
        }
        if edited {
            use freshet_fingerprint::columns::{reach, read_by_position, Reach};
            // A renamed column is proven only where what reads it follows it.
            let proven = if renames.renamed.contains_key(name) {
                Some(Reach::default())
            } else {
                // A model renamed and edited is read against the shape it had then.
                let then = prior.shapes.get(renames.was(name).unwrap_or(name));
                then.and_then(|then| reach(then, &model.sql, model, reading, &[]).ok())
                    .filter(|r| r.renamed.is_empty() || renames.columns.contains_key(name))
            };
            if proven.as_ref().is_some_and(|r| r.reordered) {
                by_position.extend(read_by_position(project, name, reading));
            }
            out.columns.insert(name.clone(), proven.map_or_else(|| model.output_columns(), |r| r.columns));
        }
    }
    // Columns that moved change what a model reading them by position reads: all of it.
    for name in by_position {
        let columns = project.get(&name).expect("a reader is a model").output_columns();
        out.columns.insert(name, columns);
    }
    out
}

/// Plan the code changes between `prior` and the project's `current` fingerprints,
/// plus whatever the ledger says a crashed restatement still owes.
///
/// The seeds are every redefined model, with the columns its edit reaches
/// ([`narrow`]; all of them unless that is proven fewer), and every owed partition
/// ([`freshet_incremental::recover_gaps`], with all of its model's columns);
/// propagation is [`freshet_incremental::plan_incremental`], so declared grains and
/// windows apply. With no ledger, no grains or windows and no rename, this is what
/// freshet-api's `BackfillPlanner::plan` plans for the same redefined models when it is
/// given a [`SqlColumnProof`], or given none and `prior` has no shapes.
///
/// `current` and `redefined` are passed in rather than computed because each caller
/// fingerprints from the parse its project's build already made. The funnel and the
/// CLI both fingerprint AST-canonically and forgive a scheme upgrade
/// (`freshet_fingerprint::reconcile_from`). `reading` is how the project's build read
/// it, as its fingerprints did: its warehouse's reading of names, and the functions it
/// declares.
///
/// A model renamed since `prior` is built under its new name, and a model that reads it
/// under that name and is otherwise as it was is not redefined
/// ([`freshet_fingerprint::follow_renames`]), so a rename rebuilds the renamed model
/// alone. So does a renamed column, when every model that reads its model follows it.
/// A model renamed and edited at once is read the same way when a model reading it shows
/// which model it was, and rebuilds what its edit reaches.
pub fn plan_code_change(
    project: &Project,
    prior: &StateSnapshot,
    current: BTreeMap<String, u64>,
    mut redefined: BTreeSet<String>,
    cfg: &IncrementalConfig,
    reading: &Reading,
) -> CodeChangePlan {
    let fp = AstFingerprinter::new().reading(reading);
    let renames = freshet_fingerprint::follow_renames(prior, project, &current, &mut redefined, &fp);
    let narrowed = narrow_renamed(project, prior, &redefined, &renames, reading, |_, model| {
        freshet_fingerprint::columns::digest(&model.sql, model, reading).ok()
    });
    let mut seed: BTreeMap<String, ChangeSpec> = narrowed
        .columns
        .into_iter()
        .map(|(name, columns)| (name, ChangeSpec { columns, partitions: PartitionChange::Full }))
        .collect();
    let edited: BTreeSet<String> = seed.keys().cloned().collect();
    let owed = freshet_incremental::recover_gaps(project, prior, freshet_incremental::DEFAULT_PARTITION_CAP, &mut seed);
    let mut plan = freshet_incremental::plan_incremental(project, cfg, &seed, Grain::Day);
    attribute_owed(project, &mut plan, &owed.difference(&edited).cloned().collect());
    let mut next_state =
        StateSnapshot { fingerprints: current, watermarks: prior.watermarks.clone(), shapes: narrowed.shapes };
    freshet_incremental::record_built(&mut next_state, cfg, Grain::Day, &plan);
    CodeChangePlan { plan, redefined, next_state, renames, owed }
}

/// Plan a data restatement of `partitions` of `model`, honouring declared grains and
/// lookback windows. The restated model's data changed, so every column is seeded.
///
/// Refused, rather than planned, when it names no partitions (a plan that rewrites the
/// model whole but prices it as zero partitions) or when the model declares a grain and
/// a key is not a key of that grain (`2026-13-45`, or a range `freshet move` would
/// expand but this would plan as one literal key): a bad key recorded as owed in the
/// ledger would be re-planned on every run until someone settled it by hand.
pub fn plan_restatement(
    project: &Project,
    cfg: &IncrementalConfig,
    model: &str,
    partitions: impl IntoIterator<Item = String>,
) -> anyhow::Result<BackfillPlan> {
    let columns = project
        .get(model)
        .map(|m| m.output_columns())
        .ok_or_else(|| anyhow::anyhow!("unknown model for restatement: {model}"))?;
    let partitions: BTreeSet<String> = partitions.into_iter().collect();
    anyhow::ensure!(
        !partitions.is_empty(),
        "restating `{model}` needs the partitions to rewrite, and none were given"
    );
    if let Some(grain) = cfg.grain(model) {
        let domain = freshet_incremental::CalendarDomain::new(grain);
        let bad: Vec<&str> =
            partitions.iter().filter(|p| domain.ordinal(p).is_none()).map(String::as_str).collect();
        anyhow::ensure!(
            bad.is_empty(),
            "`{model}` is partitioned by {}, and {} not one of its keys ({}): {}",
            grain_name(grain),
            if bad.len() == 1 { "this is" } else { "these are" },
            key_shape(grain),
            bad.join(", ")
        );
    }
    let seed = BTreeMap::from([(
        model.to_string(),
        ChangeSpec { columns, partitions: PartitionChange::Partitions(partitions) },
    )]);
    Ok(freshet_incremental::plan_incremental(project, cfg, &seed, Grain::Day))
}

/// A grain as `incremental.json` spells it.
fn grain_name(grain: Grain) -> String {
    match grain {
        Grain::Hour => "Hour".into(),
        Grain::Day => "Day".into(),
        Grain::Week => "Week".into(),
        Grain::Month => "Month".into(),
        Grain::Integer { step } => format!("Integer {{ step: {step} }}"),
    }
}

/// What a key of `grain` looks like, for a refusal to show.
fn key_shape(grain: Grain) -> String {
    match grain {
        Grain::Hour => "YYYY-MM-DDTHH".into(),
        Grain::Day => "YYYY-MM-DD".into(),
        Grain::Week => "YYYY-Www".into(),
        Grain::Month => "YYYY-MM".into(),
        Grain::Integer { step } => format!("an integer, bucketed by {step}"),
    }
}

/// Mirror a resolved replace op onto the wire.
///
/// Every match here is exhaustive with no wildcard arm, which is the whole point
/// of mirroring rather than re-exporting: a new strategy or widening reason
/// upstream fails to compile here instead of vanishing from the contract.
fn wire_replace(op: freshet_incremental::ReplaceOp) -> WireReplace {
    WireReplace {
        strategy: wire_replace_strategy(op.strategy),
        partition_column: op.partition_column,
        unique_key: op.unique_key,
        target: match op.target {
            freshet_incremental::ReplaceTarget::Whole => WireReplaceTarget::Whole,
            freshet_incremental::ReplaceTarget::Partitions(ps) => WireReplaceTarget::Partitions(ps),
        },
        widened: op.widened.map(|w| match w {
            freshet_incremental::Widening::NotIncremental { materialization } => {
                WireWidening::NotIncremental { materialization }
            }
            freshet_incremental::Widening::WholeModelInPlan => WireWidening::WholeModelInPlan,
            freshet_incremental::Widening::NoPartitionColumn { declared } => {
                WireWidening::NoPartitionColumn { declared: wire_replace_strategy(declared) }
            }
            freshet_incremental::Widening::NoUniqueKey => WireWidening::NoUniqueKey,
        }),
    }
}

fn wire_replace_strategy(s: freshet_incremental::ReplaceStrategy) -> WireReplaceStrategy {
    use freshet_incremental::ReplaceStrategy as S;
    match s {
        S::InsertOverwrite => WireReplaceStrategy::InsertOverwrite,
        S::DeleteInsert => WireReplaceStrategy::DeleteInsert,
        S::Merge => WireReplaceStrategy::Merge,
        S::ReplaceWhere => WireReplaceStrategy::ReplaceWhere,
        S::FullRefresh => WireReplaceStrategy::FullRefresh,
    }
}

/// One model's upstream dependencies, narrowed to those the plan rebuilds.
///
/// A model absent from the project yields no edges rather than an error: the plan
/// is authoritative about what runs, and a missing definition is the project
/// builder's problem, not a reason to emit a half-formed graph.
fn plan_edges(project: &Project, model: &str, in_plan: &BTreeSet<&str>) -> Vec<String> {
    let Some(m) = project.get(model) else {
        return Vec::new();
    };
    let mut edges: Vec<String> = m
        .depends_on
        .iter()
        .filter(|d| in_plan.contains(d.as_str()))
        .cloned()
        .collect();
    // SQL can select the same upstream twice; the wire carries a set.
    edges.sort();
    edges.dedup();
    edges
}

// ---------------------------------------------------------------------------
// The funnel
// ---------------------------------------------------------------------------

/// Typed entrypoint for in-process callers (CLI/daemon).
pub fn plan(req: PlanRequest) -> anyhow::Result<PlanResponse> {
    if let Some(costs) = &req.costs {
        costs.check()?;
    }
    let reading = reading_of(
        req.warehouse.as_deref(),
        &req.volatile_functions,
        &req.set_returning_functions,
        &req.scalar_functions,
        req.schema.as_deref(),
    )?;
    let pairs: Vec<(String, String)> = req.models.iter().map(|m| (m.name.clone(), m.sql.clone())).collect();
    let hints = materialization_hints(&req.models)?;
    // Built with the undeclared check either way: strict refuses an undeclared table,
    // and lenient plans it as external, as it always did, and reports a near miss on
    // the plan (contract v8). A code-change plan keeps each model's parse, hashed, for
    // its fingerprint; a restatement reads no fingerprints, so it keeps nothing.
    let mut trees = TreeHashes::default();
    let restating = req.restate.is_some();
    let built = build_project_taking(
        &pairs,
        &req.sources,
        Some(if req.strict_refs { Undeclared::Refuse } else { Undeclared::External }),
        &reading,
        |name, query| {
            if !restating {
                trees.take(name, query)
            }
        },
    )?;
    let mut warnings = undeclared_warnings(&built.undeclared);
    warnings.extend(unknown_function_warnings(&built.unknown_functions));
    let project = with_hints(built.project, &hints);

    // A restatement deliberately returns no snapshot: it rebuilds data, so it must not
    // advance the fingerprints that say which *code* has been built.
    // Cold: a code-change plan with no fingerprints to diff against — no prior state,
    // or an empty one. A restatement reads no state, so it is never cold.
    let cold = req.restate.is_none() && !matches!(&req.prior_state, Some(s) if !s.fingerprints.is_empty());
    let (plan, next_state, redefined, owed) = if let Some(r) = &req.restate {
        let plan = plan_restatement(&project, &req.incremental, &r.model, r.partitions.clone())?;
        (plan, None, BTreeSet::new(), BTreeSet::new())
    } else {
        // Fingerprinted as the CLI and the daemon do, from the parse: a comment, a
        // re-indent or a keyword's case is not an edit, so nothing rebuilds for one,
        // and a state is the same state whichever of them wrote it. A fingerprint from
        // an older scheme — this funnel's own before it parsed, or freshet-api's — that
        // still matches its model is re-keyed, not rebuilt.
        let prior = req.prior_state.clone().unwrap_or_default();
        let fp = AstFingerprinter::new().reading(&reading);
        let current = fp.report_hashed(&project, trees).into_state_map();
        let r = freshet_fingerprint::reconcile_from(&prior, &project, &fp, current);
        let c = plan_code_change(&project, &prior, r.current, r.changed, &req.incremental, &reading);
        (c.plan, Some(c.next_state), c.redefined, c.owed)
    };

    let mut resp = to_wire_with_estimate_and_budget(
        &project,
        &plan,
        &req.incremental,
        &CostModel::default(),
        req.include_cost,
        req.include_queue,
        req.budget_millicu,
    );
    mark_owed(&mut resp, &owed);

    // A plan over budget keeps its `models` — the caller has to see *what* pushed it
    // over to scope it down — but must never keep the commit token.
    //
    // This mirrors `freshet_api::BudgetExceededWithPlan`, which strips the snapshot
    // for the same reason: `next_state` is only valid after a rebuild has actually
    // succeeded. Handing one back for a plan that was *refused* would let a caller
    // commit fingerprints saying "all built" over models nothing ever ran — the
    // silent under-rebuild this planner exists to prevent, arriving through the
    // quota gate of all places.
    //
    // Note this is not reported as `error`. The contract's rule is that `error` is
    // present iff `models` is empty, and a rejected plan is a well-formed answer
    // about real work, not a planning failure. `headroom.exceeded` is the signal,
    // and it is on the response whether or not the caller asked for `cost`.
    let over_budget = resp.headroom.as_ref().is_some_and(|h| h.exceeded);
    resp.next_state = if over_budget { None } else { next_state };
    resp.cold = cold;
    resp.warnings = warnings;
    // Contract v7: the effort map in the team's own unit, when it records its runs.
    if let Some(costs) = &req.costs {
        attach_measured(&mut resp, &project, &plan, costs);
    }

    // Contract v4. A refused plan gets no SQL, for the reason it gets no commit
    // token: the models stay visible so the caller can scope the change down, but
    // nothing on the response should be runnable as-is.
    if let (Some(render), false) = (&req.render, over_budget) {
        let dialect: freshet_render::Dialect = match render.dialect.parse() {
            Ok(d) => d,
            Err(e) => return Ok(err_response("render_error", &e.to_string())),
        };
        let mut opts = freshet_render::RenderOptions::new(dialect);
        opts.schema = render.schema.clone();
        // Empty for a restatement: it rewrites data, never definitions.
        opts.recreate = redefined;
        opts.recreate.extend(render.recreate.iter().cloned());
        if let Err(e) = attach_sql(&mut resp, &project, &plan, &req.incremental, &opts) {
            return Ok(err_response("render_error", &e.to_string()));
        }
    }
    Ok(resp)
}

/// JSON-in/JSON-out wrapper — the lingua franca every binding carries. ALWAYS returns
/// a JSON [`PlanResponse`] (errors are an `error` field, never a thrown panic).
pub fn plan_from_json(input: &str) -> String {
    let resp = match serde_json::from_str::<PlanRequest>(input) {
        Ok(req) => match plan(req) {
            Ok(r) => r,
            // `{:#}` walks anyhow's context chain; `to_string()` prints only the
            // outermost frame. That difference is the whole error message for a user:
            // a bad statement reported "parsing model `m`" and stopped, when the
            // parser underneath had said exactly what was wrong and where.
            Err(e) => {
                let code = if e.downcast_ref::<UndeclaredTables>().is_some() { "undeclared_table" } else { "plan_error" };
                err_response(code, &format!("{e:#}"))
            }
        },
        Err(e) => err_response("bad_request", &e.to_string()),
    };
    serde_json::to_string(&resp).unwrap_or_else(|_| {
        r#"{"models":[],"error":{"code":"serialize_error","message":"response serialization failed"}}"#.to_string()
    })
}

/// Build a project from SQL, then apply materialization hints by cloning + overriding
/// each model (freshet-core's `Model` fields are public and `Clone`). This is the
/// minimal mechanism that makes partition scoping reachable for `build_project`-derived
/// projects — without it everything defaults to `Table` and the incremental machinery
/// never engages (the planner core's TODO 5).
pub fn build_project_with_hints(
    models: &[(String, String)],
    sources: &Catalog,
    hints: &BTreeMap<String, Materialization>,
) -> anyhow::Result<Project> {
    Ok(with_hints(build_project(models, sources)?, hints))
}

/// `base` with each hinted model's materialization overridden.
pub fn with_hints(base: Project, hints: &BTreeMap<String, Materialization>) -> Project {
    if hints.is_empty() {
        return base;
    }
    let rebuilt: Vec<Model> = base
        .names()
        .map(|n| {
            let mut m = base.get(n).expect("names() yields known models").clone();
            if let Some(&mat) = hints.get(n) {
                m.materialization = mat;
            }
            m
        })
        .collect();
    Project::from_models(rebuilt)
}

fn materialization_hints(models: &[WireModel]) -> anyhow::Result<BTreeMap<String, Materialization>> {
    let mut out = BTreeMap::new();
    for m in models {
        if let Some(s) = &m.materialization {
            out.insert(m.name.clone(), parse_materialization(s)?);
        }
    }
    Ok(out)
}

fn parse_materialization(s: &str) -> anyhow::Result<Materialization> {
    match s.to_ascii_lowercase().as_str() {
        "table" => Ok(Materialization::Table),
        "view" => Ok(Materialization::View),
        "incremental" => Ok(Materialization::Incremental),
        other => anyhow::bail!("unknown materialization `{other}` (expected table|view|incremental)"),
    }
}

fn err_response(code: &str, message: &str) -> PlanResponse {
    PlanResponse {
        models: vec![],
        next_state: None,
        error: Some(WireError { code: code.to_string(), message: message.to_string() }),
        cost: None,
        queue: None,
        // No headroom on a planning failure: there is no plan to have priced, so a
        // cap has nothing to say about it. `error` and `headroom` are never both set.
        headroom: None,
        cold: false,
        warnings: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// A tiny StateBackend that just holds an injected snapshot.
// ---------------------------------------------------------------------------

/// In-memory backend seeded with a caller-supplied snapshot. Used by stateless
/// bindings (WASM/FFI) that pass prior state IN and read `next_state` back OUT —
/// freshet-state's `MemoryStateBackend` has no public "with snapshot" constructor, so we
/// define this 6-line one. Implements BOTH trait methods (the object-safe
/// [`StateBackend`] requires `save` too; here it just overwrites).
pub struct SnapshotBackend {
    snap: std::sync::Mutex<StateSnapshot>,
}

impl SnapshotBackend {
    pub fn new(snap: StateSnapshot) -> Self {
        Self { snap: std::sync::Mutex::new(snap) }
    }
}

impl StateBackend for SnapshotBackend {
    fn load(&self) -> anyhow::Result<StateSnapshot> {
        let guard = self.snap.lock().map_err(|e| anyhow::anyhow!("snapshot mutex poisoned: {e}"))?;
        Ok(guard.clone())
    }
    fn save(&self, snapshot: &StateSnapshot) -> anyhow::Result<()> {
        let mut guard = self.snap.lock().map_err(|e| anyhow::anyhow!("snapshot mutex poisoned: {e}"))?;
        *guard = snapshot.clone();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(json: &str) -> PlanResponse {
        let s = plan_from_json(json);
        serde_json::from_str::<serde_json::Value>(&s).unwrap();
        plan(serde_json::from_str(json).unwrap()).unwrap()
    }

    #[test]
    fn cold_plan_backfills_everything_in_topo_order() {
        let resp = req(r#"{
            "sources": { "raw": ["a", "b"] },
            "models": [
                {"name": "stg",    "sql": "select a, b from raw"},
                {"name": "mart_a", "sql": "select a as x from stg"}
            ]
        }"#);
        let names: Vec<&str> = resp.models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["stg", "mart_a"], "topo order, both cold");
        assert!(resp.next_state.is_some(), "code-change plan returns a snapshot to commit");
        assert!(resp.cold, "no prior state: the plan says it is cold");
    }

    /// Contract v6. `cold` is on the wire only for a code-change plan made with no
    /// fingerprints to diff against, so a warm plan's JSON is what it was under v5.
    #[test]
    fn a_plan_says_it_is_cold_only_when_it_had_no_state() {
        let project = r#""sources": { "raw": ["a"] },
            "models": [{"name": "stg", "sql": "select a from raw"}, {"name": "mart", "sql": "select a from stg"}]"#;
        let json = |extra: &str| -> serde_json::Value {
            serde_json::from_str(&plan_from_json(&format!("{{ {project}{extra} }}"))).unwrap()
        };

        let cold = json("");
        assert_eq!(cold["cold"], true, "{cold}");
        let empty = json(r#", "prior_state": {"fingerprints": {}}"#);
        assert_eq!(empty["cold"], true, "an empty snapshot holds nothing to diff against: {empty}");

        // Warm: plan against the state the cold plan would commit, after one change.
        let state = cold["next_state"].to_string();
        let warm: serde_json::Value = serde_json::from_str(&plan_from_json(&format!(
            r#"{{ "sources": {{ "raw": ["a", "b"] }},
                 "models": [{{"name": "stg", "sql": "select a, b from raw"}}, {{"name": "mart", "sql": "select a from stg"}}],
                 "prior_state": {state} }}"#
        )))
        .unwrap();
        assert!(warm.get("cold").is_none(), "a warm plan has no `cold` key at all: {warm}");
        assert_eq!(warm["models"][0]["name"], "stg");

        let restated = json(r#", "restate": {"model": "stg", "partitions": ["2026-06-20"]}"#);
        assert!(restated.get("cold").is_none(), "a restatement reads no state: {restated}");
    }

    // ---- fingerprints -------------------------------------------------------------

    const STG: &str = "select a, b from raw where b > 0";

    /// A request over `raw(a, b)`, `stg` (its SQL given) and `mart`, which reads it.
    fn over(stg: &str, prior: Option<&StateSnapshot>) -> PlanRequest {
        let mut r: PlanRequest = serde_json::from_value(serde_json::json!({
            "sources": { "raw": ["a", "b"] },
            "models": [{"name": "stg", "sql": stg}, {"name": "mart", "sql": "select a from stg"}],
        }))
        .unwrap();
        r.prior_state = prior.cloned();
        r
    }

    fn planned(resp: &PlanResponse) -> Vec<&str> {
        resp.models.iter().map(|m| m.name.as_str()).collect()
    }

    #[test]
    fn a_cosmetic_edit_rebuilds_nothing_and_a_real_one_still_does() {
        let state = plan(over(STG, None)).unwrap().next_state.unwrap();
        let cosmetic = "-- the staged rows\nSELECT a,\n       b\n  FROM raw\n WHERE (b > 0)";
        assert!(planned(&plan(over(cosmetic, Some(&state))).unwrap()).is_empty(), "{cosmetic}");
        // The parse erases layout, comments, keyword case and parentheses; never a value.
        let real = plan(over("select a, b from raw where b > 1", Some(&state))).unwrap();
        assert_eq!(planned(&real), ["stg", "mart"]);
    }

    /// Every state this funnel committed before it parsed holds freshet-state's text
    /// fingerprints, as releases before 0.4.0 wrote them or as it writes them now.
    /// Planning against one rebuilds nothing that has not changed: the models are
    /// re-keyed, and the state to commit is the one the CLI would write.
    #[test]
    fn a_state_from_the_text_scheme_is_re_keyed_not_rebuilt() {
        let pairs = |stg: &str| vec![("stg".to_string(), stg.to_string()), ("mart".into(), "select a from stg".into())];
        let sources: Catalog = [("raw".to_string(), vec!["a".to_string(), "b".to_string()])].into();
        let project = build_project(&pairs(STG), &sources).unwrap();
        let (v1, now) = (freshet_state::fingerprint_project_v1(&project), freshet_state::fingerprint_project(&project));
        for fingerprints in [v1, now] {
            let text = StateSnapshot { fingerprints, ..Default::default() };

            let resp = plan(over(STG, Some(&text))).unwrap();
            assert!(planned(&resp).is_empty(), "an unchanged project under an older scheme rebuilds nothing");
            let rekeyed = resp.next_state.unwrap().fingerprints;
            assert_eq!(rekeyed, AstFingerprinter::new().fingerprint_project(&project), "the CLI's fingerprints");
            assert_ne!(rekeyed, text.fingerprints, "re-keyed, so the next plan compares like with like");

            // A real edit since that text state is still an edit.
            assert_eq!(planned(&plan(over("select a, b from raw", Some(&text))).unwrap()), ["stg", "mart"]);
        }
    }

    /// `stg`, its SQL given, over `raw(a, b)`, and a mart for each of its columns.
    fn split(stg: &str, prior: Option<&StateSnapshot>) -> PlanRequest {
        let mut r: PlanRequest = serde_json::from_value(serde_json::json!({
            "sources": { "raw": ["a", "b"] },
            "models": [
                {"name": "stg", "sql": stg},
                {"name": "reads_a", "sql": "select a from stg"},
                {"name": "reads_b", "sql": "select b from stg"},
            ],
        }))
        .unwrap();
        r.prior_state = prior.cloned();
        r
    }

    fn rebuilt(resp: &PlanResponse) -> BTreeSet<&str> {
        resp.models.iter().map(|m| m.name.as_str()).collect()
    }

    #[test]
    fn an_expression_edit_rebuilds_only_what_reads_its_column() {
        const BASE: &str = "select a, b + 1 as b from raw";
        let state = plan(split(BASE, None)).unwrap().next_state.unwrap();
        assert_eq!(state.shapes.keys().collect::<Vec<_>>(), ["reads_a", "reads_b", "stg"]);

        let edited = plan(split("select a, b + 2 as b from raw", Some(&state))).unwrap();
        assert_eq!(rebuilt(&edited), BTreeSet::from(["stg", "reads_b"]));
        // The edited model's shape is its new version's; every other is carried on.
        let next = edited.next_state.unwrap();
        assert_ne!(next.shapes["stg"], state.shapes["stg"]);
        assert_eq!(next.shapes["reads_a"], state.shapes["reads_a"]);
        let cold = plan(split("select a, b + 2 as b from raw", None)).unwrap().next_state.unwrap();
        assert_eq!(next.shapes["stg"], cold.shapes["stg"]);

        // What decides the rows reaches every column.
        let filtered = plan(split("select a, b + 1 as b from raw where a > 0", Some(&state))).unwrap();
        assert_eq!(rebuilt(&filtered), BTreeSet::from(["stg", "reads_a", "reads_b"]));
    }

    /// A state written before shapes existed, or by a writer that keeps none, plans
    /// exactly as it did: every column of a redefined model. Its next state has them.
    #[test]
    fn a_state_without_shapes_plans_every_column_and_then_has_them() {
        let mut state = plan(split("select a, b + 1 as b from raw", None)).unwrap().next_state.unwrap();
        state.shapes.clear();
        let edited = plan(split("select a, b + 2 as b from raw", Some(&state))).unwrap();
        assert_eq!(rebuilt(&edited), BTreeSet::from(["stg", "reads_a", "reads_b"]));
        let next = edited.next_state.unwrap();
        assert_eq!(next.shapes.len(), 3);
        let again = plan(split("select a, b + 3 as b from raw", Some(&next))).unwrap();
        assert_eq!(rebuilt(&again), BTreeSet::from(["stg", "reads_b"]));

        // A shape that does not fit the model (another version's, or damaged) widens.
        let mut stale = next.clone();
        stale.shapes.insert("stg".into(), "0123456789abcdef".into());
        let wide = plan(split("select a, b + 3 as b from raw", Some(&stale))).unwrap();
        assert_eq!(rebuilt(&wide), BTreeSet::from(["stg", "reads_a", "reads_b"]));
    }

    /// A shape written before 0.5 ends without the names (`#…`). The first plan over
    /// such a state makes every unchanged model's shape again, so what it commits is
    /// what a plan over a 0.5 state commits, and an edit still narrows against it.
    #[test]
    fn a_shape_written_before_0_5_is_made_again_once() {
        let fresh = plan(split("select a, b + 1 as b from raw", None)).unwrap().next_state.unwrap();
        assert!(fresh.shapes.values().all(|shape| shape.contains('#')), "{:?}", fresh.shapes);
        let mut older = fresh.clone();
        for shape in older.shapes.values_mut() {
            shape.truncate(shape.find('#').unwrap());
        }
        let unchanged = plan(split("select a, b + 1 as b from raw", Some(&older))).unwrap();
        assert!(unchanged.models.is_empty());
        assert_eq!(unchanged.next_state.unwrap().shapes, fresh.shapes);

        let edited = plan(split("select a, b + 2 as b from raw", Some(&older))).unwrap();
        assert_eq!(rebuilt(&edited), BTreeSet::from(["stg", "reads_b"]));
        let over_fresh = plan(split("select a, b + 2 as b from raw", Some(&fresh))).unwrap();
        assert_eq!(edited.next_state.unwrap().shapes, over_fresh.next_state.unwrap().shapes);
    }

    /// The core facade, given [`SqlColumnProof`], narrows as this funnel does, and its
    /// snapshot keeps the shapes the funnel's does.
    #[test]
    fn the_core_facade_narrows_with_the_sql_column_proof() {
        use freshet_api::{BackfillPlanner, MemoryStateBackend};
        let project = |stg: &str| {
            let r = split(stg, None);
            let pairs: Vec<(String, String)> = r.models.iter().map(|m| (m.name.clone(), m.sql.clone())).collect();
            build_project(&pairs, &r.sources).unwrap()
        };
        let backend = MemoryStateBackend::default();
        let proof = SqlColumnProof::default();
        let facade = |stg: &str| BackfillPlanner::new(project(stg), &backend).with_column_proof(proof.clone());
        let cold = facade("select a, b + 1 as b from raw").plan().unwrap();
        let funnel = plan(split("select a, b + 1 as b from raw", None)).unwrap().next_state.unwrap();
        assert_eq!(cold.next_snapshot.shapes, funnel.shapes);
        facade("select a, b + 1 as b from raw").commit(&cold.next_snapshot).unwrap();

        let edited = facade("select a, b + 2 as b from raw").plan().unwrap();
        assert_eq!(edited.plan.models, ["stg", "reads_b"]);
        let through_funnel = plan(split("select a, b + 2 as b from raw", Some(&funnel))).unwrap();
        assert_eq!(edited.next_snapshot.shapes, through_funnel.next_state.unwrap().shapes);
    }

    /// Through the facade, [`SqlColumnProof`] fingerprints as the funnel does: plugged
    /// into a facade that ran without it, it rebuilds nothing; a comment or a keyword's
    /// case redefines nothing; and a renamed model is built alone, what reads it under
    /// its new name re-keyed.
    #[test]
    fn the_core_facade_with_the_sql_column_proof_re_keys_and_follows_a_rename() {
        use freshet_api::{BackfillPlanner, MemoryStateBackend};
        const BASE: &str = "select a, b + 1 as b from raw";
        let build = |r: &PlanRequest| {
            let pairs: Vec<(String, String)> = r.models.iter().map(|m| (m.name.clone(), m.sql.clone())).collect();
            build_project(&pairs, &r.sources).unwrap()
        };
        let backend = MemoryStateBackend::default();
        let proof = SqlColumnProof::default();
        let facade = |r: &PlanRequest| BackfillPlanner::new(build(r), &backend).with_column_proof(proof.clone());

        // Text fingerprints, as a facade without the proof commits them.
        let without = BackfillPlanner::new(build(&split(BASE, None)), &backend);
        without.commit(&without.plan().unwrap().next_snapshot).unwrap();
        let upgraded = facade(&split(BASE, None)).plan().unwrap();
        assert!(upgraded.plan.models.is_empty(), "re-keyed, not rebuilt: {:?}", upgraded.plan.models);
        let funnel = plan(split(BASE, None)).unwrap().next_state.unwrap();
        assert_eq!(upgraded.next_snapshot.fingerprints, funnel.fingerprints, "the funnel's fingerprints");
        facade(&split(BASE, None)).commit(&upgraded.next_snapshot).unwrap();

        let respelled = facade(&split("SELECT a, b + 1 AS b FROM raw -- tidied", None)).plan().unwrap();
        assert!(respelled.plan.models.is_empty(), "{:?}", respelled.plan.models);

        let mut renamed = split(BASE, None);
        renamed.models[0].name = "staged".into();
        renamed.models[1].sql = "select a from staged".into();
        renamed.models[2].sql = "select b from staged".into();
        assert_eq!(facade(&renamed).plan().unwrap().plan.models, ["staged"]);
        renamed.prior_state = Some(funnel);
        assert_eq!(rebuilt(&plan(renamed).unwrap()), BTreeSet::from(["staged"]));
    }

    /// `a` is drawn from `random()`. The proof narrows an edit to `b` to `b` alone, yet
    /// `stg` is rebuilt, which redraws `a`: so `reads_a` is rebuilt too, through the
    /// funnel and through the facade's proof alike.
    #[test]
    fn a_narrowed_edit_still_rebuilds_what_reads_a_volatile_column() {
        use freshet_api::{BackfillPlanner, MemoryStateBackend};
        const BASE: &str = "select random() as a, b + 1 as b from raw";
        const EDITED: &str = "select random() as a, b + 2 as b from raw";
        let state = plan(split(BASE, None)).unwrap().next_state.unwrap();
        let edited = plan(split(EDITED, Some(&state))).unwrap();
        assert_eq!(rebuilt(&edited), BTreeSet::from(["stg", "reads_a", "reads_b"]));

        let project = |stg: &str| {
            let r = split(stg, None);
            let pairs: Vec<(String, String)> = r.models.iter().map(|m| (m.name.clone(), m.sql.clone())).collect();
            build_project(&pairs, &r.sources).unwrap()
        };
        let backend = MemoryStateBackend::default();
        let proof = SqlColumnProof::default();
        let facade = |stg: &str| BackfillPlanner::new(project(stg), &backend).with_column_proof(proof.clone());
        let cold = facade(BASE).plan().unwrap();
        facade(BASE).commit(&cold.next_snapshot).unwrap();
        assert_eq!(facade(EDITED).plan().unwrap().plan.models, ["stg", "reads_a", "reads_b"]);
        // Only a rebuild redraws it: an edit to a reader leaves `stg` alone.
        let reads_b = |r: &mut PlanRequest| r.models[2].sql = "select b * 2 as b from stg".to_string();
        let mut request = split(BASE, Some(&state));
        reads_b(&mut request);
        assert_eq!(rebuilt(&plan(request).unwrap()), BTreeSet::from(["reads_b"]));
    }

    /// A function of the project's own reads as deterministic until the request
    /// declares it volatile; then what reads its column rebuilds with the model.
    #[test]
    fn a_declared_volatile_function_rebuilds_what_reads_its_column() {
        const BASE: &str = "select analytics.draw(a) as a, b + 1 as b from raw";
        const EDITED: &str = "select analytics.draw(a) as a, b + 2 as b from raw";
        let declaring = |stg: &str, prior: Option<&StateSnapshot>, names: &[&str]| {
            let mut r = split(stg, prior);
            r.volatile_functions = names.iter().map(|n| n.to_string()).collect();
            r
        };
        let state = plan(split(BASE, None)).unwrap().next_state.unwrap();
        assert_eq!(rebuilt(&plan(split(EDITED, Some(&state))).unwrap()), BTreeSet::from(["stg", "reads_b"]));
        let edited = plan(declaring(EDITED, Some(&state), &["ANALYTICS.DRAW"])).unwrap();
        assert_eq!(rebuilt(&edited), BTreeSet::from(["stg", "reads_a", "reads_b"]));
        // Declaring a function rebuilds nothing by itself: no data changed.
        assert!(rebuilt(&plan(declaring(BASE, Some(&state), &["draw"])).unwrap()).is_empty());

        let v: serde_json::Value = serde_json::from_str(&plan_from_json(
            r#"{"volatile_functions":["draw"," "],"models":[{"name":"m","sql":"select 1 as x"}]}"#,
        ))
        .unwrap();
        assert_eq!(v["error"]["code"], "plan_error");
        assert_eq!(
            v["error"]["message"],
            "an empty name in `volatile_functions`: each names a function, as the SQL calls it"
        );
    }


    /// A partition a crashed restatement still owes is owed in every column, so a
    /// narrowed edit to the same model does not narrow what the ledger recovers.
    #[test]
    fn what_the_ledger_owes_is_every_column_even_beside_a_narrowed_edit() {
        let mut state = plan(split("select a, b + 1 as b from raw", None)).unwrap().next_state.unwrap();
        let mut wm = freshet_incremental::Watermark::new(Grain::Day);
        wm.mark_pending(&BTreeSet::from(["2026-06-20".to_string()]));
        freshet_incremental::write_watermark(&mut state, "stg", &wm);
        let edited = plan(split("select a, b + 2 as b from raw", Some(&state))).unwrap();
        assert_eq!(rebuilt(&edited), BTreeSet::from(["stg", "reads_a", "reads_b"]));
        let m = edited.models.iter().find(|m| m.name == "stg").unwrap();
        assert!(m.owed && m.changed_columns == ["a", "b"], "owed in every column: {m:?}");
        assert!(edited.models.iter().filter(|m| m.name != "stg").all(|m| !m.owed), "its readers are reached, not owed");
    }

    /// Two changes that reach one model: its reason names the first, and its
    /// `changed_columns` (contract v11) every column either moves.
    #[test]
    fn changed_columns_are_every_column_the_plan_moves_in_a_model() {
        let req = |orders: &str, customers: &str, prior: Option<&StateSnapshot>| {
            let mut r: PlanRequest = serde_json::from_value(serde_json::json!({
                "sources": { "raw_orders": ["customer_id", "amount"], "raw_customers": ["customer_id", "region"] },
                "models": [
                    {"name": "orders", "sql": orders},
                    {"name": "customers", "sql": customers},
                    {"name": "ltv", "sql": "select customer_id, sum(amount) as ltv from orders group by customer_id"},
                    {"name": "features", "sql": "select l.customer_id, l.ltv, c.region \
                        from ltv l join customers c on l.customer_id = c.customer_id"},
                ],
            }))
            .unwrap();
            r.prior_state = prior.cloned();
            r
        };
        let (o, c) = ("select customer_id, amount from raw_orders", "select customer_id, region from raw_customers");
        let state = plan(req(o, c, None)).unwrap().next_state.unwrap();
        let both = plan(req(
            "select customer_id, amount * 100 as amount from raw_orders",
            "select customer_id, upper(region) as region from raw_customers",
            Some(&state),
        ))
        .unwrap();
        let model = |n: &str| both.models.iter().find(|m| m.name == n).unwrap();
        assert_eq!(model("orders").changed_columns, ["amount"], "a directly changed model names its own");
        assert_eq!(model("customers").changed_columns, ["region"]);
        assert_eq!(model("ltv").changed_columns, ["ltv"]);
        assert_eq!(model("features").changed_columns, ["ltv", "region"], "both changes");
        let WireReason::Downstream { via_columns, .. } = &model("features").reason else { panic!("downstream") };
        assert_eq!(via_columns.len(), 1, "the reason names one cause: {via_columns:?}");
        assert!(both.models.iter().all(|m| !m.owed), "no ledger, nothing owed");
    }

    /// A model whose query the proof does not read keeps no shape, so an edit to it
    /// counts every column, as before.
    #[test]
    fn a_set_operation_keeps_no_shape_and_rebuilds_every_column() {
        let union = |n: u8| format!("select a, b + {n} as b from raw union all select a, b from raw");
        let state = plan(split(&union(1), None)).unwrap().next_state.unwrap();
        assert!(!state.shapes.contains_key("stg"));
        let edited = plan(split(&union(2), Some(&state))).unwrap();
        assert_eq!(rebuilt(&edited), BTreeSet::from(["stg", "reads_a", "reads_b"]));
    }

    /// [`split`] after `stg` is renamed `stg_lines`, its readers reading the new name,
    /// `reads_b` materialized as `reads_b_as`.
    fn renamed(stg: &str, reads_b_as: &str, prior: Option<&StateSnapshot>) -> PlanRequest {
        let mut r: PlanRequest = serde_json::from_value(serde_json::json!({
            "sources": { "raw": ["a", "b"] },
            "models": [
                {"name": "stg_lines", "sql": stg},
                {"name": "reads_a", "sql": "select a from stg_lines"},
                {"name": "reads_b", "sql": "select b from stg_lines", "materialization": reads_b_as},
            ],
        }))
        .unwrap();
        r.prior_state = prior.cloned();
        r
    }

    /// A renamed model is built under its new name and nothing else is: what reads it
    /// there is re-keyed. The next state is the one a cold plan of the renamed project
    /// writes, shapes included, so the next edit narrows as ever.
    #[test]
    fn a_renamed_model_is_built_alone_and_its_readers_are_re_keyed() {
        const BASE: &str = "select a, b + 1 as b from raw";
        let state = plan(split(BASE, None)).unwrap().next_state.unwrap();
        let resp = plan(renamed(BASE, "table", Some(&state))).unwrap();
        assert_eq!(rebuilt(&resp), BTreeSet::from(["stg_lines"]));
        let next = resp.next_state.unwrap();
        let cold = plan(renamed(BASE, "table", None)).unwrap().next_state.unwrap();
        assert_eq!(next.fingerprints, cold.fingerprints, "re-keyed under the new names");
        assert_eq!(next.shapes, cold.shapes, "a reader's shape names the model it reads now");

        let edited = plan(renamed("select a, b + 2 as b from raw", "table", Some(&next))).unwrap();
        assert_eq!(rebuilt(&edited), BTreeSet::from(["stg_lines", "reads_b"]));

        // Renamed and edited at once, read against the shape it had under its old name.
        let both = plan(renamed("select a, b + 2 as b from raw", "table", Some(&state))).unwrap();
        assert_eq!(rebuilt(&both), BTreeSet::from(["stg_lines", "reads_b"]));
    }

    /// The warehouse keeps a view's SQL, which reads the old name until the view is made
    /// again, so a view is never carried through a rename.
    #[test]
    fn a_view_that_reads_a_renamed_model_is_made_again() {
        const BASE: &str = "select a, b + 1 as b from raw";
        let state = plan(split(BASE, None)).unwrap().next_state.unwrap();
        let resp = plan(renamed(BASE, "view", Some(&state))).unwrap();
        assert_eq!(rebuilt(&resp), BTreeSet::from(["stg_lines", "reads_b"]));
    }

    /// What [`plan_code_change`] says it did: the rename it followed, and the models it
    /// still counts as redefined, which leave out those that only follow it.
    #[test]
    fn a_code_change_plan_names_the_renames_it_followed() {
        let sources: Catalog = [("raw".to_string(), vec!["a".to_string(), "b".to_string()])].into();
        let model = |name: &str, sql: &str| (name.to_string(), sql.to_string());
        let before = build_project(&[model("stg", "select a from raw"), model("mart", "select a from stg")], &sources);
        let after = build_project(
            &[model("stg_lines", "select a from raw"), model("mart", "select a from stg_lines")],
            &sources,
        );
        let fp = AstFingerprinter::new();
        let prior = StateSnapshot { fingerprints: fp.fingerprint_project(&before.unwrap()), ..Default::default() };
        let after = after.unwrap();
        let current = fp.fingerprint_project(&after);
        let redefined: BTreeSet<String> =
            current.iter().filter(|(n, f)| prior.fingerprints.get(*n) != Some(f)).map(|(n, _)| n.clone()).collect();
        assert_eq!(redefined, BTreeSet::from(["mart".to_string(), "stg_lines".to_string()]));

        let reading = Reading::default();
        let c = plan_code_change(&after, &prior, current, redefined, &IncrementalConfig::default(), &reading);
        assert_eq!(c.renames.renamed, BTreeMap::from([("stg_lines".to_string(), "stg".to_string())]));
        assert_eq!(c.renames.followed, BTreeSet::from(["mart".to_string()]));
        assert_eq!(c.redefined, BTreeSet::from(["stg_lines".to_string()]));
        assert_eq!(c.plan.models, ["stg_lines"]);
    }

    /// `stg`, named `stg` and computing `b` as `b`, and what reads it; `a_view` is a view.
    fn named(stg: &str, b: &str, prior: Option<&StateSnapshot>) -> PlanRequest {
        let mut r: PlanRequest = serde_json::from_value(serde_json::json!({
            "sources": { "raw": ["a", "b"] },
            "models": [
                {"name": stg, "sql": format!("select a, {b} as b from raw")},
                {"name": "sums_a", "sql": format!("select sum(a) as total from {stg}")},
                {"name": "reads_b", "sql": format!("select b from {stg}")},
                {"name": "a_view", "sql": format!("select a as x from {stg}"), "materialization": "view"},
            ],
        }))
        .unwrap();
        r.prior_state = prior.cloned();
        r
    }

    /// A model renamed and edited at once is shown by what reads it to be the removed
    /// one: it is built, and reaches what its edit does, against the shape it had then.
    /// What reads only columns the edit left alone is re-keyed, unless it is a view.
    #[test]
    fn a_model_renamed_and_edited_rebuilds_what_its_edit_reaches() {
        let state = plan(named("stg", "b + 1", None)).unwrap().next_state.unwrap();
        let resp = plan(named("stg_lines", "b + 2", Some(&state))).unwrap();
        assert_eq!(rebuilt(&resp), BTreeSet::from(["stg_lines", "reads_b", "a_view"]));
        let next = resp.next_state.unwrap();
        let cold = plan(named("stg_lines", "b + 2", None)).unwrap().next_state.unwrap();
        assert_eq!(next.fingerprints, cold.fingerprints, "re-keyed under the new names");
        assert_eq!(next.shapes, cold.shapes, "each shape is of the version planned");
        assert!(rebuilt(&plan(named("stg_lines", "b + 2", Some(&next))).unwrap()).is_empty());

        // With no shape of the old model there is nothing to read the edit against.
        let unshaped = StateSnapshot { shapes: BTreeMap::new(), ..state };
        let resp = plan(named("stg_lines", "b + 2", Some(&unshaped))).unwrap();
        assert_eq!(rebuilt(&resp), BTreeSet::from(["stg_lines", "sums_a", "reads_b", "a_view"]));
    }

    /// A column renamed in a model renamed and edited is not followed: what reads it was
    /// recorded reading the removed model, so every column of the new one counts.
    #[test]
    fn a_column_renamed_in_a_model_renamed_and_edited_counts_every_column() {
        let state = plan(named("stg", "b", None)).unwrap().next_state.unwrap();
        let mut request = named("stg_lines", "b", Some(&state));
        request.models[0].sql = "select a as a2, b as b from raw".into();
        request.models[1].sql = "select sum(a2) as total from stg_lines".into();
        request.models[3].sql = "select a2 as x from stg_lines".into();
        let resp = plan(request).unwrap();
        assert_eq!(rebuilt(&resp), BTreeSet::from(["stg_lines", "sums_a", "reads_b", "a_view"]));
        // reads_b follows the pair, so it is rebuilt for what stg_lines changed: all of it.
        let reads_b = &resp.models.iter().find(|m| m.name == "reads_b").unwrap().reason;
        let downstream = match reads_b {
            WireReason::Downstream { because_of, via_columns } => because_of == "stg_lines" && via_columns == &["b"],
            WireReason::DirectlyChanged => false,
        };
        assert!(downstream, "{reads_b:?}");
    }

    /// `stg` passing `a` on as `a_as`, and its readers reading it so; `a_view` is a view.
    fn with_column(a_as: &str, prior: Option<&StateSnapshot>) -> PlanRequest {
        let stg = format!("select a as {a_as}, b + 1 as b from raw");
        let mut r: PlanRequest = serde_json::from_value(serde_json::json!({
            "sources": { "raw": ["a", "b"] },
            "models": [
                {"name": "stg", "sql": stg},
                {"name": "sums_a", "sql": format!("select sum({a_as}) as total from stg")},
                {"name": "reads_b", "sql": "select b from stg"},
                {"name": "a_view", "sql": format!("select {a_as} as x from stg"), "materialization": "view"},
            ],
        }))
        .unwrap();
        r.prior_state = prior.cloned();
        r
    }

    /// A column renamed and otherwise as it was reaches nothing: the model is built, what
    /// reads neither name is not, and what only switched to the new name is re-keyed,
    /// unless it is a view, which the warehouse made from SQL that names the old one.
    #[test]
    fn a_renamed_column_rebuilds_its_model_and_the_views_that_name_it() {
        let state = plan(with_column("a", None)).unwrap().next_state.unwrap();
        let resp = plan(with_column("a_renamed", Some(&state))).unwrap();
        assert_eq!(rebuilt(&resp), BTreeSet::from(["stg", "a_view"]));
        let next = resp.next_state.unwrap();
        let cold = plan(with_column("a_renamed", None)).unwrap().next_state.unwrap();
        assert_eq!(next.fingerprints, cold.fingerprints, "re-keyed under the new names");
        assert_eq!(next.shapes, cold.shapes, "each shape is of the version planned");
        assert!(rebuilt(&plan(with_column("a_renamed", Some(&next))).unwrap()).is_empty());
    }

    /// A restatement that died owes its partitions in the ledger of every model it was
    /// planned to rebuild: the restated model and each of its readers. So when the
    /// restated model is renamed before the next plan, a reader that follows the rename
    /// still repays what it owes under its own name, and the renamed model is built whole.
    #[test]
    fn a_reader_of_a_renamed_model_still_repays_a_restatement_that_died() {
        let sources: Catalog = [("raw".to_string(), vec!["a".to_string()])].into();
        let model = |name: &str, sql: &str| (name.to_string(), sql.to_string());
        let before = build_project(&[model("stg", "select a from raw"), model("mart", "select a from stg")], &sources)
            .unwrap();
        let after = build_project(
            &[model("stg_lines", "select a from raw"), model("mart", "select a from stg_lines")],
            &sources,
        )
        .unwrap();
        let (fp, cfg) = (AstFingerprinter::new(), IncrementalConfig::default());
        let mut prior = StateSnapshot { fingerprints: fp.fingerprint_project(&before), ..Default::default() };
        let restated = plan_restatement(&before, &cfg, "stg", ["2026-06-20".to_string()]).unwrap();
        freshet_incremental::record_pending(&mut prior, &cfg, Grain::Day, &restated);
        assert_eq!(prior.watermarks.keys().collect::<Vec<_>>(), ["mart", "stg"]);

        let current = fp.fingerprint_project(&after);
        let redefined = BTreeSet::from(["mart".to_string(), "stg_lines".to_string()]);
        let c = plan_code_change(&after, &prior, current.clone(), redefined, &cfg, &Reading::default());
        assert_eq!(c.renames.followed, BTreeSet::from(["mart".to_string()]));
        assert_eq!(c.plan.models, ["stg_lines", "mart"], "mart repays its own ledger");

        // Settled: the next plan owes nothing.
        let again = plan_code_change(&after, &c.next_state, current, BTreeSet::new(), &cfg, &Reading::default());
        assert!(again.plan.models.is_empty(), "{:?}", again.plan.models);
    }

    /// A restatement names what it rewrites, in keys of the model's own grain. Before,
    /// no partitions planned the model whole at zero cost, and `2026-13-45` (or a range
    /// `freshet move` would expand) was planned, and owed, as one literal key.
    #[test]
    fn a_restatement_is_refused_without_partitions_or_with_keys_off_its_grain() {
        let sources: Catalog = [("raw".to_string(), vec!["dt".to_string()])].into();
        let model = |name: &str, sql: &str| (name.to_string(), sql.to_string());
        let project =
            build_project(&[model("stg", "select dt from raw"), model("mart", "select dt from stg")], &sources)
                .unwrap();
        let cfg: IncrementalConfig = serde_json::from_str(r#"{"models": {"stg": {"grain": "Day"}}}"#).unwrap();
        let restate = |keys: &[&str]| plan_restatement(&project, &cfg, "stg", keys.iter().map(|k| k.to_string()));

        let none = restate(&[]).unwrap_err().to_string();
        assert!(none.contains("none were given"), "{none}");
        for bad in ["2026-13-45", "2026-12-01..2026-12-07", "2026-02-30"] {
            let e = restate(&["2026-06-20", bad]).unwrap_err().to_string();
            assert!(e.contains("partitioned by Day") && e.contains("YYYY-MM-DD") && e.ends_with(bad), "{e}");
        }
        assert_eq!(restate(&["2026-06-20"]).unwrap().models, ["stg", "mart"]);

        // A model with no grain takes any key: `eu`, `p1` and the like are partitions too.
        let mart = plan_restatement(&project, &cfg, "mart", ["eu".to_string()]).unwrap();
        assert_eq!(mart.models, ["mart"]);
        // And an integer grain says what its keys look like.
        let ints: IncrementalConfig =
            serde_json::from_str(r#"{"models": {"stg": {"grain": {"Integer": {"step": 1000}}}}}"#).unwrap();
        let e = plan_restatement(&project, &ints, "stg", ["p1".to_string()]).unwrap_err().to_string();
        assert!(e.contains("Integer { step: 1000 }") && e.contains("bucketed by 1000"), "{e}");
    }

    #[test]
    fn restatement_with_incremental_hint_scopes_partitions() {
        let resp = req(r#"{
            "sources": { "raw": ["a"] },
            "models": [
                {"name": "stg",  "sql": "select a from raw",  "materialization": "incremental"},
                {"name": "mart", "sql": "select a from stg",  "materialization": "incremental"}
            ],
            "restate": {"model": "stg", "partitions": ["2026-06-20"]}
        }"#);
        // The hint made stg+mart Incremental, so the restatement stays partition-scoped.
        let mart = resp.models.iter().find(|m| m.name == "mart").expect("mart in plan");
        match &mart.unit {
            WireUnit::Partitions(ps) => assert_eq!(ps, &vec!["2026-06-20".to_string()]),
            WireUnit::FullModel => panic!("incremental downstream should stay partition-scoped"),
        }
        assert!(resp.next_state.is_none(), "restatement does not advance fingerprint state");
    }

    #[test]
    fn bad_json_returns_structured_error_not_panic() {
        let s = plan_from_json("{not valid json");
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error"]["code"], "bad_request");
        assert!(v["models"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_parse_failure_says_what_was_wrong_and_where() {
        // The context chain, not just its outermost frame. Before this the whole
        // message a user got for a typo was "parsing model `m`", which names the model
        // and nothing else — useless in a browser where there is no CLI to re-run.
        let s = plan_from_json(r#"{"models":[{"name":"m","sql":"selct a from raw"}]}"#);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        let message = v["error"]["message"].as_str().unwrap();
        assert!(message.contains("parsing model `m`"), "{message}");
        assert!(
            message.len() > "parsing model `m`".len(),
            "the parser's own diagnosis must survive to the wire, got: {message}"
        );
    }

    #[test]
    fn a_misspelled_model_is_refused_only_when_asked() {
        const STGG: &str = r#""sources":{"raw":["a"]},"models":[
            {"name":"stg","sql":"select a from raw"},
            {"name":"mart","sql":"select a from stgg"}]"#;
        // Unasked, it is an external table, exactly as before the field existed.
        let lenient = req(&format!("{{{STGG}}}"));
        let mart = lenient.models.iter().find(|m| m.name == "mart").unwrap();
        assert!(mart.depends_on.is_empty());

        let s = plan_from_json(&format!(r#"{{{STGG},"strict_refs":true}}"#));
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error"]["code"], "undeclared_table", "{s}");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(message.contains("model `mart` reads `stgg`"), "{message}");
        assert!(message.contains("did you mean `stg`?"), "{message}");
        assert!(v["models"].as_array().unwrap().is_empty());
    }

    #[test]
    fn strict_refs_accepts_a_source_declared_without_columns_and_keeps_hints() {
        let resp = req(r#"{"strict_refs":true,"sources":{"raw":[]},
            "models":[
                {"name":"stg","sql":"select a from raw","materialization":"incremental"},
                {"name":"mart","sql":"select a from stg","materialization":"incremental"}],
            "restate":{"model":"stg","partitions":["2026-06-20"]}}"#);
        // Partition-scoped only if the hints reached the strictly built project.
        let mart = resp.models.iter().find(|m| m.name == "mart").expect("mart in plan");
        assert!(matches!(&mart.unit, WireUnit::Partitions(ps) if ps == &["2026-06-20"]), "{:?}", mart.unit);
    }

    // --- warnings (contract v8) ------------------------------------------

    #[test]
    fn a_near_miss_is_planned_as_external_and_warned_about_on_the_plan() {
        let json = r#"{"sources":{"raw":["a"]},"models":[
            {"name":"stg","sql":"select a from raw"},
            {"name":"mart","sql":"select a from stgg"}]}"#;
        let resp = req(json);
        assert_eq!(
            resp.warnings,
            [WireWarning {
                code: "undeclared_table".into(),
                message: "model `mart` reads `stgg`, which is neither a model nor a declared source: did you \
                          mean `stg`? It is planned as an external table; strict_refs (--strict-refs) refuses it."
                    .into(),
                model: "mart".into(),
                table: "stgg".into(),
                candidates: vec!["stg".into()],
                function: String::new(),
            }]
        );
        // Planned as before: external, so `mart` lost its edge to `stg`.
        let mart = resp.models.iter().find(|m| m.name == "mart").unwrap();
        assert!(mart.depends_on.is_empty(), "{:?}", mart.depends_on);
        let wire: serde_json::Value = serde_json::from_str(&plan_from_json(json)).unwrap();
        assert_eq!(wire["warnings"][0]["candidates"], serde_json::json!(["stg"]));
    }

    /// A table read on purpose is close to nothing: no warning, and the plan's bytes
    /// are what v7 wrote.
    #[test]
    fn a_table_read_on_purpose_warns_of_nothing() {
        let json = r#"{"models":[{"name":"m","sql":"select a from audit_log"}]}"#;
        assert!(req(json).warnings.is_empty());
        assert!(!plan_from_json(json).contains("warnings"));
        assert!(!plan_from_json(TWO_TABLES).contains("warnings"));
    }

    /// A call in a select list to a function Freshet does not know is planned as one
    /// returning one value, and warned of with the function's name, until a
    /// declaration says which it is.
    #[test]
    fn an_unknown_function_is_warned_of_until_it_is_declared() {
        let models = r#""sources":{"raw":["a","b"]},"models":[
            {"name":"stg","sql":"select a, b from raw"},
            {"name":"mart","sql":"select a, analytics.draw_rows(b) as d from stg"},
            {"name":"reads_a","sql":"select a from mart"}]"#;
        let plan = |extra: &str| req(&format!("{{{models}{extra}}}"));
        let undeclared = plan("");
        assert_eq!(
            undeclared.warnings,
            [WireWarning {
                code: "unknown_function".into(),
                message: "model `mart` calls `analytics.draw_rows` in a select list, a function Freshet does \
                          not know, and reads it as returning one value. If it returns rows, declare it in \
                          set_returning_functions, or the plan can leave out a model whose rows it changes; if \
                          it returns one value, declare it in scalar_functions."
                    .into(),
                model: "mart".into(),
                function: "analytics.draw_rows".into(),
                ..WireWarning::default()
            }]
        );
        let wire: serde_json::Value = serde_json::from_str(&plan_from_json(&format!("{{{models}}}"))).unwrap();
        let warning = &wire["warnings"][0];
        assert_eq!(warning["function"], "analytics.draw_rows");
        // Written empty, so a reader of v8 to v11, which requires both, reads it too.
        assert_eq!((&warning["table"], &warning["candidates"]), (&serde_json::json!(""), &serde_json::json!([])));
        // Strict refs refuses tables, not functions.
        assert_eq!(plan(r#","strict_refs":true"#).warnings.len(), 1);
        // Declared scalar: no warning, and the same plan.
        let scalar = plan(r#","scalar_functions":["DRAW_ROWS"]"#);
        assert!(scalar.warnings.is_empty());
        // Declared set-returning: no warning (what it plans is freshet-sql's to test).
        assert!(plan(r#","set_returning_functions":["draw_rows"]"#).warnings.is_empty());
        // An empty name declares nothing, and says so.
        let v: serde_json::Value =
            serde_json::from_str(&plan_from_json(&format!(r#"{{{models},"scalar_functions":[" "]}}"#))).unwrap();
        assert!(v["error"]["message"].as_str().unwrap().contains("`scalar_functions`"), "{v}");
    }

    #[test]
    fn strict_refs_refuses_what_a_lenient_plan_warns_of() {
        let json = r#"{"strict_refs":true,"sources":{"raw":["a"]},"models":[
            {"name":"stg","sql":"select a from raw"},
            {"name":"mart","sql":"select a from stgg"}]}"#;
        let v: serde_json::Value = serde_json::from_str(&plan_from_json(json)).unwrap();
        assert_eq!(v["error"]["code"], "undeclared_table");
        assert!(v.get("warnings").is_none(), "an error carries no warnings");
    }

    // --- the warehouse ------------------------------------------------------

    /// `models`, with `warehouse` when given and `prior_state` when given.
    fn on(warehouse: Option<&str>, models: &[(&str, &str)], prior: Option<&StateSnapshot>) -> PlanResponse {
        let mut v = serde_json::json!({
            "sources": {"raw_orders": ["id", "amount"]},
            "models": models.iter().map(|(n, s)| serde_json::json!({"name": n, "sql": s})).collect::<Vec<_>>(),
        });
        if let Some(w) = warehouse {
            v["warehouse"] = w.into();
        }
        if let Some(p) = prior {
            v["prior_state"] = serde_json::to_value(p).unwrap();
        }
        req(&v.to_string())
    }

    const LOWER: [(&str, &str); 2] =
        [("stg", "select id, amount from raw_orders"), ("mart", "select amount from stg")];
    const SHOUTED: [(&str, &str); 2] =
        [("stg", "SELECT ID, \"amount\" FROM RAW_ORDERS"), ("mart", "select AMOUNT from STG")];

    #[test]
    fn re_casing_a_project_rebuilds_nothing_where_its_warehouse_folds_names() {
        for warehouse in ["postgres", "POSTGRES", "redshift"] {
            let cold = on(Some(warehouse), &LOWER, None);
            let state = cold.next_state.clone().unwrap();
            assert!(rebuilt(&on(Some(warehouse), &SHOUTED, Some(&state))).is_empty(), "{warehouse}");
        }
        // Snowflake folds up, so a quoted lower-case name is not the column `amount`.
        let state = on(Some("snowflake"), &LOWER, None).next_state.unwrap();
        assert_eq!(rebuilt(&on(Some("snowflake"), &SHOUTED, Some(&state))), BTreeSet::from(["stg", "mart"]));
        // Said nowhere, names are compared as written, as before the field existed.
        let state = on(None, &LOWER, None).next_state.unwrap();
        assert_eq!(rebuilt(&on(None, &SHOUTED, Some(&state))), BTreeSet::from(["stg", "mart"]));
    }

    /// A project that declares its warehouse for the first time keeps its state where
    /// folding leaves a model's output names alone: a model that names its tables in
    /// another case is re-keyed, not rebuilt. One whose output names it respells is a
    /// model with new columns, rebuilt once, with what reads them.
    #[test]
    fn declaring_the_warehouse_rebuilds_only_what_it_renames() {
        let tables = [("stg", "select id, amount from RAW_ORDERS"), ("mart", "select amount from STG")];
        let state = on(None, &tables, None).next_state.unwrap();
        let declared = on(Some("postgres"), &tables, Some(&state));
        assert!(rebuilt(&declared).is_empty());
        assert_ne!(declared.next_state.unwrap().fingerprints, state.fingerprints, "re-keyed, folded");

        let state = on(None, &SHOUTED, None).next_state.unwrap();
        let declared = on(Some("postgres"), &SHOUTED, Some(&state));
        assert_eq!(rebuilt(&declared), BTreeSet::from(["stg", "mart"]), "`ID` is now `id`");
        let state = declared.next_state.unwrap();
        assert!(rebuilt(&on(Some("postgres"), &SHOUTED, Some(&state))).is_empty());
    }

    #[test]
    fn an_unknown_warehouse_is_a_plan_error_naming_the_known_ones() {
        let v: serde_json::Value = serde_json::from_str(&plan_from_json(
            r#"{"warehouse":"oracle","models":[{"name":"m","sql":"select 1 as x"}]}"#,
        ))
        .unwrap();
        assert_eq!(v["error"]["code"], "plan_error");
        assert_eq!(
            v["error"]["message"],
            "unknown warehouse `oracle` (expected postgres|redshift|snowflake|bigquery|databricks)"
        );
    }

    #[test]
    fn project_settings_refuse_a_field_they_do_not_know() {
        let settings: ProjectSettings = serde_json::from_str(r#"{"warehouse":"snowflake"}"#).unwrap();
        assert_eq!(settings.folding().unwrap(), Folding::Upper);
        assert_eq!(ProjectSettings::default().folding().unwrap(), Folding::AsWritten);
        assert!(serde_json::from_str::<ProjectSettings>(r#"{"warehous":"snowflake"}"#).is_err());
        let declared: ProjectSettings =
            serde_json::from_str(r#"{"warehouse":"postgres","volatile_functions":["analytics.draw"]}"#).unwrap();
        let reading = declared.reading().unwrap();
        assert_eq!(reading.folding, Folding::Lower);
        assert_eq!(reading.volatile_functions, BTreeSet::from(["analytics.draw".to_string()]));
        // The warehouse it names, in any case, says which functions are built in; none
        // named, every warehouse's are.
        assert_eq!(reading.warehouse, Some(Warehouse::Postgres));
        assert_eq!(reading_of(Some("BigQuery"), &[], &[], &[], None).unwrap().warehouse, Some(Warehouse::BigQuery));
        assert_eq!(ProjectSettings::default().reading().unwrap().warehouse, None);
        // Nothing declared writes nothing: a file from before the field reads the same.
        assert_eq!(serde_json::to_string(&settings).unwrap(), r#"{"warehouse":"snowflake"}"#);
    }

    #[test]
    fn unknown_materialization_is_a_clean_error() {
        let s = plan_from_json(r#"{"models":[{"name":"m","sql":"select 1 as x","materialization":"matview"}]}"#);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error"]["code"], "plan_error");
    }

    // --- the effort map -------------------------------------------------

    const TWO_TABLES: &str = r#"{
        "sources": { "raw": ["a", "b"] },
        "models": [
            {"name": "stg",    "sql": "select a, b from raw"},
            {"name": "mart_a", "sql": "select a as x from stg"}
        ]
    }"#;

    /// The guarantee `dagron-state` is entitled to: it mirrors this contract rather
    /// than importing it, so a caller that never asked for cost must see exactly the
    /// bytes it saw before the field existed.
    #[test]
    fn cost_and_queue_are_absent_unless_asked_for() {
        let json = plan_from_json(TWO_TABLES);
        assert!(!json.contains("cost"), "cost must not appear unasked: {json}");
        assert!(!json.contains("queue"), "queue must not appear unasked: {json}");

        let resp = req(TWO_TABLES);
        assert!(resp.cost.is_none());
        assert!(resp.queue.is_none());
    }

    #[test]
    fn the_total_is_the_sum_of_the_per_model_costs() {
        let json = TWO_TABLES.replace("\"models\"", "\"include_cost\": true, \"models\"");
        let cost = req(&json).cost.expect("asked for cost");
        let summed: u64 = cost.per_model.iter().map(|m| m.millicu).sum();
        assert_eq!(cost.total_millicu, summed);
        // Two Table models on the default rate card: one whole CU each.
        assert_eq!(cost.total_millicu, 2_000);
        assert!(cost.per_model.iter().all(|m| matches!(m.basis, WireCostBasis::TableFull)));
    }

    #[test]
    fn a_view_is_charged_as_a_view_not_as_a_table() {
        let json = r#"{
            "include_cost": true,
            "sources": { "raw": ["a"] },
            "models": [
                {"name": "stg", "sql": "select a from raw", "materialization": "view"}
            ]
        }"#;
        let cost = req(json).cost.expect("asked for cost");
        assert_eq!(cost.total_millicu, 50, "a view is definition-only");
        assert!(matches!(cost.per_model[0].basis, WireCostBasis::ViewFull));
    }

    // --- measured cost (contract v7) -------------------------------------

    /// stg's runs recorded at a median of 12 seconds; mart_a has none of its own.
    const COSTS: &str = r#""costs": {"unit": "seconds", "models": {"stg": {"full": [10.0, 12.0, 100.0]}}}"#;

    #[test]
    fn the_effort_map_is_priced_from_the_runs_the_team_records() {
        let json = TWO_TABLES.replace("\"models\"", &format!("\"include_cost\": true, {COSTS}, \"models\""));
        let m = req(&json).cost.expect("asked for cost").measured.expect("a run is recorded");
        // The rate per CU is stg's 12 seconds over its one CU, which prices mart_a's CU.
        assert_eq!((m.unit.as_str(), m.per_cu), ("seconds", 12.0));
        assert_eq!(
            m.per_model,
            [
                WireModelMeasured { model: "stg".into(), value: 12.0, source: WireMeasuredSource::Measured },
                WireModelMeasured { model: "mart_a".into(), value: 12.0, source: WireMeasuredSource::Extrapolated },
            ]
        );
        assert_eq!((m.total, m.measured, m.unpruned, m.avoided), (24.0, 12.0, 24.0, 0.0));
        let wire: serde_json::Value = serde_json::from_str(&plan_from_json(&json)).unwrap();
        assert_eq!(wire["cost"]["measured"]["per_model"][1]["source"], "extrapolated");
    }

    /// Opt-in twice over: costs without the effort map, or the effort map with no run
    /// recorded, is the bytes a caller got before the field existed.
    #[test]
    fn measured_is_absent_without_the_effort_map_or_without_a_run() {
        let unasked = TWO_TABLES.replace("\"models\"", &format!("{COSTS}, \"models\""));
        assert_eq!(plan_from_json(&unasked), plan_from_json(TWO_TABLES));

        let with_cost = TWO_TABLES.replace("\"models\"", "\"include_cost\": true, \"models\"");
        let no_runs = with_cost.replace("\"models\"", r#""costs": {"unit": "s", "models": {}}, "models""#);
        let other_project =
            with_cost.replace("\"models\"", r#""costs": {"unit": "s", "models": {"gone": {"full": [3.0]}}}, "models""#);
        for json in [&no_runs, &other_project] {
            assert_eq!(plan_from_json(json), plan_from_json(&with_cost));
            assert!(!plan_from_json(json).contains("measured"));
        }
    }

    /// JSON has no infinity: an estimate that overflows would be written as `null`,
    /// which no consumer can read, so it is left out and the rate card stands.
    #[test]
    fn an_estimate_that_overflows_is_left_out_rather_than_written_as_null() {
        let json = TWO_TABLES.replace(
            "\"models\"",
            r#""include_cost": true, "costs": {"unit": "s", "models": {"stg": {"full": [1e308]}}}, "models""#,
        );
        let wire = plan_from_json(&json);
        assert!(!wire.contains("null") && !wire.contains("measured"), "{wire}");
        assert_eq!(req(&json).cost.expect("asked for cost").total_millicu, 2_000);
    }

    #[test]
    fn a_record_with_a_negative_run_is_a_plan_error() {
        let json = TWO_TABLES.replace(
            "\"models\"",
            r#""include_cost": true, "costs": {"unit": "s", "models": {"stg": {"full": [-1.0]}}}, "models""#,
        );
        let v: serde_json::Value = serde_json::from_str(&plan_from_json(&json)).unwrap();
        assert_eq!(v["error"]["code"], "plan_error");
        assert!(v["error"]["message"].as_str().unwrap().contains("`stg` has a full run that cost -1"), "{v}");
    }

    // --- the queue ------------------------------------------------------

    /// Three partitions of one model is three items — this is the "how is the data
    /// broken down?" answer, and it has to be per-partition to be worth previewing.
    #[test]
    fn a_partition_scoped_model_expands_to_one_item_per_partition() {
        let json = r#"{
            "include_cost": true,
            "include_queue": true,
            "sources": { "raw": ["a"] },
            "models": [
                {"name": "stg",  "sql": "select a from raw", "materialization": "incremental"},
                {"name": "mart", "sql": "select a from stg", "materialization": "incremental"}
            ],
            "restate": {"model": "stg", "partitions": ["2026-06-20", "2026-06-21", "2026-06-22"]}
        }"#;
        let queue = req(json).queue.expect("asked for queue");

        let stg: Vec<_> = queue.items.iter().filter(|i| i.model == "stg").collect();
        assert_eq!(stg.len(), 3, "three partitions, three items");
        let mut days: Vec<&str> = stg.iter().filter_map(|i| i.partition.as_deref()).collect();
        days.sort_unstable();
        assert_eq!(days, ["2026-06-20", "2026-06-21", "2026-06-22"]);

        // The identity mapping carried the same three partitions downstream.
        assert_eq!(queue.items.iter().filter(|i| i.model == "mart").count(), 3);
    }

    /// The invariant that lets a UI print a per-partition column beside a per-model
    /// total: the shares add up exactly, never approximately.
    #[test]
    fn the_items_of_a_model_sum_to_that_models_cost() {
        let json = r#"{
            "include_cost": true,
            "include_queue": true,
            "sources": { "raw": ["a"] },
            "models": [
                {"name": "stg",  "sql": "select a from raw", "materialization": "incremental"},
                {"name": "mart", "sql": "select a from stg", "materialization": "incremental"}
            ],
            "restate": {"model": "stg", "partitions": ["p1", "p2", "p3"]}
        }"#;
        let resp = req(json);
        let (cost, queue) = (resp.cost.unwrap(), resp.queue.unwrap());

        for per_model in &cost.per_model {
            let from_items: u64 = queue
                .items
                .iter()
                .filter(|i| i.model == per_model.model)
                .map(|i| i.millicu)
                .sum();
            assert_eq!(
                from_items, per_model.millicu,
                "queue shares for `{}` must sum to its plan cost",
                per_model.model
            );
        }
        let all_items: u64 = queue.items.iter().map(|i| i.millicu).sum();
        assert_eq!(all_items, cost.total_millicu);
    }

    /// `seq` is a promise: a runner draining the queue in order never starts work
    /// whose inputs have not been rebuilt.
    #[test]
    fn every_item_is_emitted_after_everything_it_waits_on() {
        let json = r#"{
            "include_queue": true,
            "sources": { "raw": ["a", "b"] },
            "models": [
                {"name": "stg",   "sql": "select a, b from raw"},
                {"name": "mid",   "sql": "select a from stg"},
                {"name": "leaf",  "sql": "select a from mid"}
            ]
        }"#;
        let queue = req(json).queue.expect("asked for queue");
        let last_seq_of = |model: &str| {
            queue.items.iter().filter(|i| i.model == model).map(|i| i.seq).max().unwrap()
        };
        for item in &queue.items {
            for up in &item.depends_on {
                assert!(
                    last_seq_of(up) < item.seq,
                    "`{}` (seq {}) must follow all of `{up}`",
                    item.model,
                    item.seq
                );
            }
        }
        // A three-model chain is three waves of one.
        assert_eq!(queue.waves.len(), 3, "critical path is the chain length");
        assert!(queue.waves.iter().all(|w| w.len() == 1));
    }

    /// Independent models share a wave — the plan's usable parallelism, which is the
    /// number a platform team reads the preview for.
    #[test]
    fn independent_models_share_a_wave() {
        let json = r#"{
            "include_queue": true,
            "sources": { "raw": ["a", "b"] },
            "models": [
                {"name": "stg",     "sql": "select a, b from raw"},
                {"name": "mart_a",  "sql": "select a as x from stg"},
                {"name": "mart_b",  "sql": "select b as y from stg"}
            ]
        }"#;
        let queue = req(json).queue.expect("asked for queue");
        assert_eq!(queue.waves.len(), 2, "stg, then both marts");
        assert_eq!(queue.waves[0].len(), 1, "stg alone");
        assert_eq!(queue.waves[1].len(), 2, "the two marts are independent");
    }

    /// An upstream the planner did *not* select needs no barrier: it is already built.
    #[test]
    fn a_dependency_outside_the_plan_is_not_waited_on() {
        let json = r#"{
            "include_queue": true,
            "sources": { "raw": ["a"] },
            "models": [
                {"name": "stg",  "sql": "select a from raw", "materialization": "incremental"},
                {"name": "mart", "sql": "select a from stg", "materialization": "incremental"}
            ],
            "restate": {"model": "mart", "partitions": ["p1"]}
        }"#;
        let queue = req(json).queue.expect("asked for queue");
        assert_eq!(queue.items.len(), 1, "restating a leaf plans only that leaf");
        assert_eq!(queue.items[0].model, "mart");
        assert!(
            queue.items[0].depends_on.is_empty(),
            "stg is not in the plan, so nothing waits on it"
        );
    }

    #[test]
    fn shares_are_exact_when_the_cost_does_not_divide_evenly() {
        assert_eq!(split_millicu(10, 3), vec![4, 3, 3], "remainder goes to the earliest");
        assert_eq!(split_millicu(10, 3).iter().sum::<u64>(), 10);
        assert_eq!(split_millicu(9, 3), vec![3, 3, 3]);
        assert_eq!(split_millicu(0, 4), vec![0, 0, 0, 0]);
        assert!(split_millicu(5, 0).is_empty(), "no items, no shares, no divide by zero");
    }

    fn edges_of<'a>(resp: &'a PlanResponse, model: &str) -> &'a [String] {
        &resp.models.iter().find(|m| m.name == model).expect("model in plan").depends_on
    }

    #[test]
    fn a_fan_in_carries_both_parents_where_the_reason_names_one() {
        // The defect this field exists to close. `mart` selects from BOTH `a` and
        // `b`; its `reason` can only blame one of them, so an orchestrator built
        // from the attribution alone would start `mart` before the other parent
        // finished. `depends_on` carries the real edge set.
        let resp = req(r#"{
            "sources": { "raw": ["x", "y"] },
            "models": [
                {"name": "a",    "sql": "select x from raw"},
                {"name": "b",    "sql": "select y from raw"},
                {"name": "mart", "sql": "select a.x, b.y from a join b on a.x = b.y"}
            ]
        }"#);

        assert_eq!(edges_of(&resp, "mart"), ["a".to_string(), "b".to_string()]);
        assert!(edges_of(&resp, "a").is_empty(), "a roots the graph");
        assert!(edges_of(&resp, "b").is_empty(), "b roots the graph");

        // And the attribution really does name only one of the two, which is why
        // the edge set had to be carried separately.
        let mart = resp.models.iter().find(|m| m.name == "mart").unwrap();
        if let WireReason::Downstream { because_of, .. } = &mart.reason {
            assert!(
                ["a", "b"].contains(&because_of.as_str()),
                "attribution names a single parent, not the set"
            );
        }
    }

    #[test]
    fn edges_never_point_outside_the_plan() {
        // `stg` is unchanged, so only `mart` rebuilds. `mart` depends on `stg`, but
        // nothing is waiting for a model that is not running — emitting that edge
        // would make the list unusable as a task's depends_on without filtering.
        let cold = req(r#"{
            "sources": { "raw": ["a"] },
            "models": [
                {"name": "stg",  "sql": "select a from raw"},
                {"name": "mart", "sql": "select a from stg"}
            ]
        }"#);
        let state = serde_json::to_string(&cold.next_state.unwrap()).unwrap();

        // Replan with stg untouched and mart's SQL changed.
        let resp = req(&format!(
            r#"{{
                "sources": {{ "raw": ["a"] }},
                "models": [
                    {{"name": "stg",  "sql": "select a from raw"}},
                    {{"name": "mart", "sql": "select a, a as a2 from stg"}}
                ],
                "prior_state": {state}
            }}"#
        ));

        let names: Vec<&str> = resp.models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["mart"], "only the changed model rebuilds");
        assert!(
            edges_of(&resp, "mart").is_empty(),
            "stg is not in the plan, so mart waits for nothing: {:?}",
            edges_of(&resp, "mart")
        );
    }

    #[test]
    fn every_edge_appears_earlier_in_the_plan_than_its_dependent() {
        // The invariant a consumer relies on to build a DAG in one pass. It holds
        // because the plan is topologically ordered and edges are plan-restricted.
        let resp = req(r#"{
            "sources": { "raw": ["x", "y"] },
            "models": [
                {"name": "a",    "sql": "select x from raw"},
                {"name": "b",    "sql": "select x from a"},
                {"name": "c",    "sql": "select y from raw"},
                {"name": "mart", "sql": "select b.x, c.y from b join c on b.x = c.y"}
            ]
        }"#);

        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for m in &resp.models {
            for dep in &m.depends_on {
                assert!(
                    seen.contains(dep.as_str()),
                    "{} depends on {}, which has not appeared yet",
                    m.name,
                    dep
                );
            }
            seen.insert(m.name.as_str());
        }
        assert_eq!(edges_of(&resp, "mart"), ["b".to_string(), "c".to_string()]);
    }

    #[test]
    fn depends_on_is_serialized_even_when_empty() {
        // Presence is the version signal: an absent field means a v1 producer and
        // the consumer must fall back; `[]` is an authoritative "waits for nothing".
        let s = plan_from_json(r#"{"sources":{"raw":["a"]},"models":[{"name":"m","sql":"select a from raw"}]}"#);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(
            v["models"][0]["depends_on"],
            serde_json::json!([]),
            "empty must be present, not skipped: {s}"
        );
    }

    /// One plan, one edge set.
    ///
    /// `WirePlanModel::depends_on` and the queue's `WireWorkItem::depends_on` describe the
    /// same graph by two different routes — `plan_edges`, which sorts and deduplicates, and
    /// `upstreams_in_plan`, which does neither — so a consumer building a DAG from either
    /// must get the same answer. They agree today only because their shared input already
    /// is a set: `referenced_models` upstream collects into a `BTreeSet`, so a model's
    /// `depends_on` arrives sorted and unique and both routes are no-ops over it.
    ///
    /// That is an invariant held in another module, by an implementation detail, with
    /// nothing on this side asserting it. This test is that assertion. It fails the day
    /// `referenced_models` returns declaration order instead, which would otherwise ship as
    /// one response contradicting itself.
    #[test]
    fn the_models_and_the_queue_report_the_same_edges() {
        // The fixture needs BOTH properties at once, and getting one without the other makes
        // the test quietly useless.
        //
        // Multiple partitions, so `to_queue` emits several items per model and a comparison
        // that folds them together is caught. AND a model with two in-plan upstreams whose
        // declaration order (`zebra`, `alpha`) differs from sorted order, so a route that
        // stopped normalising is caught. Restating a shared root rather than one branch is
        // what keeps `alpha` in the plan; restate `zebra` directly and `mart` is left with a
        // single upstream, where reversing the list is a no-op and the ordering half of this
        // test silently stops asserting anything.
        let resp = req(r#"{
            "include_queue": true,
            "sources": { "raw": ["id", "x"] },
            "models": [
                {"name": "base",  "sql": "select id, x from raw", "materialization": "incremental"},
                {"name": "zebra", "sql": "select id, x from base", "materialization": "incremental"},
                {"name": "alpha", "sql": "select id, x from base", "materialization": "incremental"},
                {"name": "mart",  "sql": "select z.id, a.x from zebra z join alpha a on z.id = a.id", "materialization": "incremental"}
            ],
            "restate": {"model": "base", "partitions": ["p1", "p2", "p3"]}
        }"#);
        // Guard the fixture itself: both properties must actually hold, or the assertions
        // below pass without exercising what they were written for.
        let q = resp.queue.as_ref().expect("asked for queue");
        assert!(
            q.items.iter().filter(|i| i.model == "mart").count() > 1,
            "fixture must emit several items per model, or the folding case is untested"
        );
        assert_eq!(
            resp.models.iter().find(|m| m.name == "mart").expect("mart in plan").depends_on,
            ["alpha".to_string(), "zebra".to_string()],
            "fixture must give `mart` two in-plan upstreams in non-declaration order"
        );
        let queue = resp.queue.as_ref().expect("asked for queue");
        for m in &resp.models {
            // Per item, not concatenated across them. A partition-scoped model emits one
            // item per partition and each carries the model's whole edge list, so folding
            // them together compares `[zebra, zebra, zebra]` against `[zebra]` and fails on
            // a perfectly correct plan. Comparing them as sets would fix that and throw away
            // the ordering, which is the half this test exists for; comparing each item
            // against the model keeps both.
            let items: Vec<_> = queue.items.iter().filter(|i| i.model == m.name).collect();
            assert!(!items.is_empty(), "`{}` is in the plan but not the queue", m.name);
            for item in items {
                assert_eq!(
                    item.depends_on, m.depends_on,
                    "`{}` (seq {}) has one edge set in the queue and another on the models",
                    m.name, item.seq
                );
            }
        }
    }

    /// Two `table` models, cold: 1 CU each by the default `CostModel`, so 2000 mCU.
    /// Every budget test below is anchored on that so the numbers are checkable by
    /// hand rather than by re-running the estimator.
    const TWO_COLD_TABLES: &str = r#"{
        "sources": { "raw": ["a", "b"] },
        "models": [
            {"name": "stg",    "sql": "select a, b from raw"},
            {"name": "mart_a", "sql": "select a as x from stg"}
        ]
    }"#;

    fn with_budget(millicu: u64) -> PlanResponse {
        let mut v: serde_json::Value = serde_json::from_str(TWO_COLD_TABLES).unwrap();
        v["budget_millicu"] = serde_json::json!(millicu);
        req(&serde_json::to_string(&v).unwrap())
    }

    #[test]
    fn no_budget_means_no_headroom_field_at_all() {
        let resp = req(TWO_COLD_TABLES);
        assert!(resp.headroom.is_none(), "an uncapped plan must not grow a headroom key");
        let json = serde_json::to_string(&resp).unwrap();
        assert!(
            !json.contains("headroom"),
            "the response must stay byte-identical to the pre-budget contract: {json}"
        );
    }

    #[test]
    fn a_plan_inside_budget_reports_what_is_left_and_still_commits() {
        let resp = with_budget(5_000);
        let h = resp.headroom.expect("a budget was set");
        assert_eq!(h.cap_millicu, 5_000);
        assert_eq!(h.used_millicu, 2_000, "two cold table models at 1 CU each");
        assert_eq!(h.remaining_millicu, 3_000);
        assert!(!h.exceeded);
        assert!(
            resp.next_state.is_some(),
            "an admitted plan keeps its commit token — the budget changed nothing about it"
        );
    }

    /// The load-bearing one. A refused plan must keep its models (so the caller can
    /// see what to scope down) and must lose `next_state` — committing a snapshot for
    /// a plan that never ran is the silent under-rebuild this planner exists to stop,
    /// and the quota gate must not be the thing that introduces it.
    #[test]
    fn a_plan_over_budget_keeps_its_models_but_never_the_commit_token() {
        let resp = with_budget(1_500);
        let h = resp.headroom.clone().expect("a budget was set");
        assert!(h.exceeded);
        assert_eq!(h.used_millicu, 2_000);
        assert_eq!(h.remaining_millicu, 0, "headroom saturates at zero, never negative");

        assert_eq!(resp.models.len(), 2, "the caller has to see what pushed it over");
        assert!(
            resp.next_state.is_none(),
            "a refused plan must not carry a commit-ready snapshot"
        );
        assert!(
            resp.error.is_none(),
            "over budget is a well-formed answer about real work, not a planning \
             failure — and `error` is present iff `models` is empty"
        );
    }

    #[test]
    fn a_plan_exactly_on_the_cap_is_admitted() {
        // `freshet_api::gate_against_budget` admits `used <= cap`. Pinned here
        // because an off-by-one on the boundary is invisible until the day a plan
        // lands exactly on it.
        let h = with_budget(2_000).headroom.expect("a budget was set");
        assert!(!h.exceeded, "used == cap is inside the budget");
        assert_eq!(h.remaining_millicu, 0, "no headroom left, but not over");
        assert!(
            with_budget(2_000).next_state.is_some(),
            "admitted at the boundary means the commit token survives"
        );
    }

    #[test]
    fn a_zero_budget_admits_nothing_that_costs_anything() {
        let resp = with_budget(0);
        let h = resp.headroom.expect("a budget was set");
        assert!(h.exceeded, "a 0 CU cap refuses a 2 CU plan");
        assert!(resp.next_state.is_none());
    }

    #[test]
    fn headroom_and_cost_agree_when_both_are_asked_for() {
        // They are computed from one `estimate_compute_units` call; this pins that
        // they cannot drift into two answers for the same question.
        let mut v: serde_json::Value = serde_json::from_str(TWO_COLD_TABLES).unwrap();
        v["budget_millicu"] = serde_json::json!(10_000);
        v["include_cost"] = serde_json::json!(true);
        let resp = req(&serde_json::to_string(&v).unwrap());
        let h = resp.headroom.expect("a budget was set");
        let c = resp.cost.expect("cost was asked for");
        assert_eq!(h.used_millicu, c.total_millicu);
    }

    #[test]
    fn a_budget_alone_is_enough_to_gate_without_asking_for_cost() {
        // A capped deployment must be able to enforce its cap without paying for the
        // effort map. If the gate only ran under `include_cost`, the cap would be
        // bypassable by omitting a flag.
        let resp = with_budget(1_000);
        assert!(resp.cost.is_none(), "cost was not asked for");
        assert!(resp.queue.is_none(), "nor the queue");
        assert!(resp.headroom.is_some_and(|h| h.exceeded), "but the cap still bound");
    }

    #[test]
    fn a_restatement_is_budgeted_too() {
        // Restatements are the expensive shape — the one most likely to blow a cap —
        // and they carry no snapshot in the first place, so the gate has to be
        // visible through `headroom` rather than through a stripped `next_state`.
        let resp = req(r#"{
            "sources": { "raw": ["a"] },
            "models": [
                {"name": "stg",  "sql": "select a from raw",  "materialization": "incremental"},
                {"name": "mart", "sql": "select a from stg",  "materialization": "incremental"}
            ],
            "restate": {"model": "stg", "partitions": ["2026-06-20"]},
            "budget_millicu": 1
        }"#);
        assert!(
            resp.headroom.is_some_and(|h| h.exceeded),
            "a 1 mCU cap must refuse a restatement that costs more"
        );
    }

    // --- contract v4: rendered SQL ------------------------------------------

    fn sql_of<'a>(resp: &'a PlanResponse, model: &str) -> &'a WireSql {
        resp.models.iter().find(|m| m.name == model).and_then(|m| m.sql.as_ref()).expect("sql rendered")
    }

    #[test]
    fn sql_is_absent_unless_a_dialect_is_asked_for() {
        let json = plan_from_json(TWO_TABLES);
        assert!(!json.contains("\"sql\""), "no key without the ask, so v3 consumers see v3 bytes: {json}");
    }

    #[test]
    fn a_cold_plan_renders_every_model_in_create_form() {
        let json = TWO_TABLES.replace("\"models\"", r#""render": {"dialect": "postgres"}, "models""#);
        let resp = req(&json);
        for m in &resp.models {
            let sql = m.sql.as_ref().expect("every model, when asked");
            assert_eq!(sql.dialect, "postgres");
            assert!(sql.statements.iter().any(|s| s.starts_with(&format!("CREATE TABLE {}", m.name))), "{:?}", sql);
        }
    }

    #[test]
    fn only_the_redefined_model_is_recreated_and_its_downstream_keeps_its_relation() {
        let cold = req(TWO_TABLES);
        let state = serde_json::to_string(&cold.next_state.unwrap()).unwrap();
        let resp = req(&format!(
            r#"{{
                "render": {{"dialect": "snowflake"}},
                "sources": {{ "raw": ["a", "b"] }},
                "models": [
                    {{"name": "stg",    "sql": "select a, b from raw where a > 0"}},
                    {{"name": "mart_a", "sql": "select a as x from stg"}}
                ],
                "prior_state": {state}
            }}"#
        ));
        assert_eq!(sql_of(&resp, "stg").statements, ["CREATE OR REPLACE TABLE stg COPY GRANTS AS\nselect a, b from raw where a > 0"]);
        assert!(
            sql_of(&resp, "mart_a").statements[0].starts_with("INSERT OVERWRITE INTO mart_a (x)"),
            "mart_a's SQL did not change, so neither did its columns: replace rows, keep the table"
        );
    }

    #[test]
    fn a_restatement_renders_partition_scoped_writes_and_recreates_nothing() {
        let resp = req(r#"{
            "render": {"dialect": "postgres"},
            "sources": { "raw": ["dt", "a"] },
            "models": [
                {"name": "stg",  "sql": "select dt, a from raw", "materialization": "incremental"}
            ],
            "incremental": {"models": {"stg": {"replace": {"strategy": "insert_overwrite", "partition_column": "dt", "partition_type": "date"}}}},
            "restate": {"model": "stg", "partitions": ["2026-06-20"]}
        }"#);
        let sql = sql_of(&resp, "stg");
        assert!(sql.statements[0].contains("DELETE FROM stg WHERE dt IN (DATE '2026-06-20')"), "{:?}", sql.statements);
        assert!(!sql.statements.iter().any(|s| s.contains("DROP")), "a restatement rewrites data, never definitions");
        assert!(sql.atomic);
    }

    #[test]
    fn an_unrenderable_plan_is_an_error_naming_every_model_and_carries_no_models() {
        // Two undeclared incrementals, restated: neither can be written partition-wise.
        let s = plan_from_json(r#"{
            "render": {"dialect": "bigquery"},
            "sources": { "raw": ["a"] },
            "models": [
                {"name": "stg",  "sql": "select a from raw", "materialization": "incremental"},
                {"name": "mart", "sql": "select a from stg", "materialization": "incremental"}
            ],
            "restate": {"model": "stg", "partitions": ["p1"]}
        }"#);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error"]["code"], "render_error");
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.contains("`stg`") && msg.contains("`mart`"), "{msg}");
        assert!(v["models"].as_array().unwrap().is_empty(), "error iff no models — never SQL for half a plan");
    }

    #[test]
    fn an_unknown_dialect_is_a_render_error_listing_the_known_ones() {
        let s = plan_from_json(&TWO_TABLES.replace("\"models\"", r#""render": {"dialect": "oracle"}, "models""#));
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["error"]["code"], "render_error");
        assert!(v["error"]["message"].as_str().unwrap().contains("postgres, snowflake, bigquery, databricks"));
    }

    #[test]
    fn a_plan_refused_by_its_budget_carries_no_runnable_sql() {
        let mut v: serde_json::Value = serde_json::from_str(TWO_COLD_TABLES).unwrap();
        v["budget_millicu"] = serde_json::json!(1_000);
        v["render"] = serde_json::json!({"dialect": "postgres"});
        let resp = req(&serde_json::to_string(&v).unwrap());
        assert!(resp.headroom.as_ref().is_some_and(|h| h.exceeded));
        assert!(resp.models.iter().all(|m| m.sql.is_none()), "refused means nothing on it is runnable as-is");
    }

    #[test]
    fn an_explicit_recreate_forces_the_create_form_on_an_unchanged_model() {
        let cold = req(TWO_TABLES);
        let state = serde_json::to_string(&cold.next_state.unwrap()).unwrap();
        // Edit stg so mart_a is in the plan as a downstream, then ask to recreate it anyway.
        let resp = req(&format!(
            r#"{{
                "render": {{"dialect": "bigquery", "recreate": ["mart_a"]}},
                "sources": {{ "raw": ["a", "b"] }},
                "models": [
                    {{"name": "stg",    "sql": "select a, b from raw where a > 1"}},
                    {{"name": "mart_a", "sql": "select a as x from stg"}}
                ],
                "prior_state": {state}
            }}"#
        ));
        assert_eq!(sql_of(&resp, "mart_a").statements, ["CREATE OR REPLACE TABLE mart_a AS\nselect a as x from stg"]);
    }

    // --- M1: grains, windows and the ledger through the funnel -----------------

    #[test]
    fn a_restatement_honours_declared_windows() {
        let resp = req(r#"{
            "sources": { "raw": ["dt", "a"] },
            "models": [
                {"name": "stg",     "sql": "select dt, a from raw", "materialization": "incremental"},
                {"name": "rolling", "sql": "select dt, a from stg", "materialization": "incremental"}
            ],
            "incremental": {"models": {"rolling": {"grain": "Day", "edges": {"stg": {"window": 3}}}}},
            "restate": {"model": "stg", "partitions": ["2026-06-20"]}
        }"#);
        let rolling = resp.models.iter().find(|m| m.name == "rolling").unwrap();
        match &rolling.unit {
            WireUnit::Partitions(ps) => assert_eq!(ps, &["2026-06-20", "2026-06-21", "2026-06-22"]),
            WireUnit::FullModel => panic!("a 3-day window over one day is three days, not the table"),
        }
    }

    #[test]
    fn a_code_change_plan_recovers_what_the_ledger_owes_and_settles_it() {
        let cold = req(r#"{"sources": {"raw": ["dt", "a"]}, "models": [
            {"name": "stg", "sql": "select dt, a from raw", "materialization": "incremental"}]}"#);
        let mut state = cold.next_state.unwrap();
        let mut wm = freshet_incremental::Watermark::new(Grain::Day);
        wm.mark_pending(&BTreeSet::from(["2026-06-20".to_string()]));
        freshet_incremental::write_watermark(&mut state, "stg", &wm);

        // Nothing in the project changed; the owed partition alone makes the plan.
        let resp = req(&format!(
            r#"{{
                "render": {{"dialect": "postgres"}},
                "sources": {{"raw": ["dt", "a"]}},
                "models": [{{"name": "stg", "sql": "select dt, a from raw", "materialization": "incremental"}}],
                "incremental": {{"models": {{"stg": {{"replace": {{"strategy": "insert_overwrite", "partition_column": "dt"}}}}}}}},
                "prior_state": {}
            }}"#,
            serde_json::to_string(&state).unwrap()
        ));
        let stg = resp.models.iter().find(|m| m.name == "stg").expect("the owed partition is planned");
        assert!(matches!(&stg.unit, WireUnit::Partitions(ps) if ps == &["2026-06-20"]));
        let sql = stg.sql.as_ref().unwrap();
        assert!(
            !sql.statements.iter().any(|s| s.contains("DROP")),
            "a recovered restatement is written partition-wise — its definition did not change: {:?}",
            sql.statements
        );
        let settled = resp.next_state.unwrap();
        assert_eq!(freshet_incremental::read_watermark(&settled, "stg").unwrap().owed(100), None, "committing settles it");
    }

    #[test]
    fn a_restatement_also_carries_edges() {
        let resp = req(r#"{
            "sources": { "raw": ["a"] },
            "models": [
                {"name": "stg",  "sql": "select a from raw",  "materialization": "incremental"},
                {"name": "mart", "sql": "select a from stg",  "materialization": "incremental"}
            ],
            "restate": {"model": "stg", "partitions": ["2026-06-20"]}
        }"#);
        assert_eq!(edges_of(&resp, "mart"), ["stg".to_string()], "restatements need ordering too");
    }
}
