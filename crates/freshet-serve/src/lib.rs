//! freshet-serve — the long-running planner daemon (core).
//!
//! A planner brain is cheap to call but a project is expensive to parse, so an
//! editor/CI loop wants the graph kept **warm** and only the *changed* models
//! reparsed. This crate holds an `Arc<Project>` in a cache and exposes an in-process
//! [`ProjectCache::handle`] (and [`ProjectCache::handle_json`]) request loop. The
//! default lane is **serde-only and transport-free**; the `http` feature adds an
//! axum daemon ([`http`]) over that same funnel, so the in-process and networked
//! lanes cannot answer differently. With a token, that daemon answers `/rpc` only
//! for a request that carries it ([`http::TOKEN_ENV`]). The `watch` feature reloads
//! a project from disk when its files change ([`watch`]). There is no gRPC transport,
//! by decision: HTTP and JSON are the funnel every binding shares, and nothing that
//! consumes the planner asked for another.
//!
//! ## Incremental reparse
//!
//! A [`Request::Reload`] carries the whole project but re-analyzes only the models
//! whose SQL changed plus their downstream closure, in topological order, and carries
//! every other model's lineage over from the previous reload. Wherever it cannot show
//! that the result is exactly what a full `build_project` would produce, it runs the
//! full build instead: on the first load, when the model names or the sources changed,
//! when a changed model does not parse or the edit made a cycle, and when a model that
//! reads a model outside its `depends_on` could see the edit. Over-rebuilding is safe
//! and an incremental project that differs from a full build is an under-rebuild, so
//! the fallback wins every doubt; a differential test (random projects, random edits,
//! each reload checked against a from-scratch build) is what gates the path.
//! Materialization hints and the incremental config never need a reparse — they are
//! re-applied or stored. [`Response::Reloaded`] reports how many models were reparsed,
//! and whether (and why) the full build ran.
//!
//! ## Strict refs
//!
//! Every reload finds the tables a model reads that are neither a model nor a declared
//! source, as the CLI's `--strict-refs` does; the incremental path finds them for the
//! models it reparses and keeps every other model's (they depend only on its SQL, the
//! model names and the sources, which that path holds fixed). A strict reload — the
//! request's `strict_refs`, or every reload under [`ProjectCache::with_strict_refs`] —
//! refuses them with the strict build's own message and leaves the last good project
//! serving; a lenient one plans them as external and names the near misses in
//! [`Response::Reloaded`]'s `warnings`. The differential test checks the list against
//! a from-scratch build after every reload.
//!
//! ## The plan -> commit handoff (correct across the request boundary)
//!
//! The planner core's discipline is "state advances only after a successful run". Across a
//! daemon that means: [`Request::Plan`] stages the post-run snapshot under a **token**
//! stamped with the project **revision**; the client runs the plan, then sends
//! [`Request::Commit`] with that token. If the project changed in between (its
//! revision moved), the token is **stale** and rejected — the client must re-plan.
//! This prevents a lost update where a plan computed against an old graph commits over
//! a newer one.
//!
//! The revision names the state plans are computed from — the project and the
//! incremental config — not the request that delivered it. A reload that changes
//! neither, such as an editor saving a file it did not edit, keeps the revision, so it
//! does not throw away a plan that is still exactly right.
//!
//! Staged plans are bounded twice: at most [`MAX_STAGED_PLANS`] at a time, oldest
//! evicted first, and none kept past a TTL ([`DEFAULT_STAGED_PLAN_TTL`] unless
//! [`ProjectCache::with_staged_plan_ttl`] says otherwise). A commit of an evicted token
//! is told it was evicted and why, which is a different answer from stale. The TTL
//! reads an injectable [`Clock`], so its tests advance time rather than sleep.

mod reparse;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use freshet_core::{plan_backfill, CostModel, Materialization, Project};
use freshet_embed::{attach_measured, measured::Costs, to_wire_with_estimate, undeclared_warnings, PlanResponse, WireWarning};
use freshet_fingerprint::columns::SqlShape;
use freshet_fingerprint::{sqlscan, AstFingerprinter, SqlHash};
use freshet_incremental::IncrementalConfig;
use freshet_sql::{Catalog, Folding, Reading, SetReturning};
use freshet_state::{changed_models, MemoryStateBackend, StateSnapshot};
use serde::{Deserialize, Serialize};

use reparse::Built;

/// A request to the daemon.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Replace the project. Only the models whose SQL changed, and their downstream
    /// closure, are re-analyzed; the crate docs say when the full build runs instead.
    Reload {
        models: Vec<(String, String)>,
        #[serde(default)]
        sources: Catalog,
        #[serde(default)]
        materializations: BTreeMap<String, String>,
        /// Per-model incremental declarations; only the `replace` half is read
        /// (the daemon plans through `plan_backfill`, not `plan_incremental`).
        /// Defaulted, so a pre-v3 caller's `Reload` is unchanged.
        #[serde(default)]
        incremental: IncrementalConfig,
        /// Refuse the project if a model reads a table that is neither a model nor a
        /// declared source, as `--strict-refs` does for the CLI and `strict_refs` for a
        /// plan request. The refusal is an error naming each table and the names one
        /// edit from it, and the last good project keeps serving. Off by default, as
        /// it is everywhere; a daemon started with `--strict-refs`
        /// ([`ProjectCache::with_strict_refs`]) refuses whatever this says.
        #[serde(default)]
        strict_refs: bool,
        /// What the team's runs of each model cost, `costs.json`'s shape (contract v7).
        /// Held with the project, like `incremental`: a plan or restatement that asks
        /// for `include_cost` then carries `cost.measured`, the effort map in the
        /// team's own unit. Replaced by every reload, so a reload without it drops
        /// them. A record with no unit or a negative run refuses the reload, and the
        /// last good project keeps serving.
        #[serde(default)]
        costs: Option<Costs>,
        /// The warehouse the project runs on (`postgres`, `snowflake`, …), as
        /// `project.json` names it: names are then compared as it reads them, as
        /// `freshet_embed::PlanRequest::warehouse` says. Replaced by every reload, so a
        /// reload without it compares names as written. An unknown name refuses the
        /// reload, and the last good project keeps serving.
        #[serde(default)]
        warehouse: Option<String>,
        /// The project's own volatile functions, as `project.json` declares them
        /// (`freshet_embed::PlanRequest::volatile_functions`): what reads a column
        /// calling one rebuilds whenever its model does. Replaced by every reload, so a
        /// reload without them declares none. An empty name refuses the reload, and the
        /// last good project keeps serving.
        #[serde(default)]
        volatile_functions: Vec<String>,
        /// The project's own set-returning functions, as `project.json` declares them
        /// (`freshet_embed::PlanRequest::set_returning_functions`): the columns beside a
        /// call to one read what it reads. Replaced by every reload, like
        /// `volatile_functions`, and refused for an empty name the same way.
        #[serde(default)]
        set_returning_functions: Vec<String>,
    },
    /// Plan code changes vs. committed state; returns a commit token.
    ///
    /// The two estimate flags mirror `freshet_embed::PlanRequest` and default to
    /// `false` for the same reason: a caller that does not ask gets the response it
    /// got before the fields existed. `{"op":"plan"}` remains a complete request.
    Plan {
        #[serde(default)]
        include_cost: bool,
        #[serde(default)]
        include_queue: bool,
    },
    /// Plan a data restatement (no token — does not advance fingerprint state).
    Restate {
        model: String,
        partitions: Vec<String>,
        #[serde(default)]
        include_cost: bool,
        #[serde(default)]
        include_queue: bool,
    },
    /// Topological model order.
    Graph,
    /// Persist a previously-staged snapshot. Rejected if the project moved on.
    Commit { token: u64 },
}

/// A response from the daemon.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response {
    /// Boxed: the plan is by far the largest variant, and a response is built once per
    /// request, so the indirection costs nothing that shows. Serialized identically.
    Plan { revision: u64, token: Option<u64>, plan: Box<PlanResponse> },
    Graph { revision: u64, order: Vec<String> },
    /// The fields after `models` arrived with incremental reparse. They are additive:
    /// a consumer that reads only `revision` and `models` reads what it always did.
    Reloaded {
        revision: u64,
        models: usize,
        /// Models this reload analyzed: all of them on a full rebuild, the changed ones
        /// plus their downstream closure otherwise, and none when no SQL changed.
        reparsed: usize,
        /// Whether the full `build_project` ran rather than the incremental reparse.
        full_rebuild: bool,
        /// Why it did; present only when `full_rebuild` is.
        #[serde(skip_serializing_if = "Option::is_none")]
        full_rebuild_reason: Option<String>,
        /// Each table a model reads that is neither a model nor a declared source but is
        /// one edit from one, which is most likely a typo planned as an external table:
        /// the warning the CLI prints without `--strict-refs`. Present only when there
        /// is one; a strict reload refuses them instead.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
        /// Whether this reload refused undeclared tables: the request's `strict_refs`,
        /// or every reload under `--strict-refs`. Always present, so a client that asked
        /// can see it was honoured — a daemon older than the field accepts the request
        /// and ignores it, and its answer has no `strict_refs` to show.
        strict_refs: bool,
        /// The warehouse whose names this reload reads, in lower case, as the request
        /// named it; absent when it named none. A client that names one checks it is
        /// here: a daemon older than the field ignores it and compares names as written.
        #[serde(skip_serializing_if = "Option::is_none")]
        warehouse: Option<String>,
        /// The functions this reload reads as volatile, as the request declared them;
        /// absent when it declared none. A client that declares some checks they are
        /// here: a daemon older than the field ignores them and reads every column that
        /// calls one as deterministic, which leaves its readers stale.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        volatile_functions: Vec<String>,
        /// The functions this reload reads as set-returning, as the request declared
        /// them; absent when it declared none. A client that declares some checks they
        /// are here: a daemon older than the field ignores them and reads a column beside
        /// a call to one as if the call made one row, which leaves its readers stale.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        set_returning_functions: Vec<String>,
    },
    Committed { revision: u64 },
    Error { message: String },
}

/// Upper bound on un-committed staged plans retained per daemon (memory backstop).
pub const MAX_STAGED_PLANS: usize = 64;

/// How long a staged plan waits for its commit before it is evicted.
///
/// Long on purpose. A plan is staged when it is computed and committed after it has
/// *run*, and a backfill can run for hours; evicting it first leaves the client unable
/// to record work it has already done, and its next plan proposes the same rebuild
/// again. Memory is what [`MAX_STAGED_PLANS`] bounds. The TTL only clears out plans
/// nobody is coming back for.
pub const DEFAULT_STAGED_PLAN_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// How many evicted tokens are remembered, so that a late commit hears "evicted" rather
/// than "unknown". Bounded like everything a long-running daemon accumulates; past it,
/// the oldest get the "unknown or already-committed" answer.
const MAX_EVICTION_RECORDS: usize = 1024;

/// Where the daemon reads "now" when it ages staged plans.
///
/// A trait so that a test, this crate's or an embedder's, can move time forward
/// explicitly: a TTL test that sleeps is slow or flaky, and usually both.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// The monotonic system clock, which is what [`ProjectCache::new`] uses.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

struct StagedPlan {
    revision: u64,
    snapshot: StateSnapshot,
    staged_at: Instant,
}

/// Why a staged plan was dropped before its commit arrived.
#[derive(Clone, Copy, Debug)]
enum Eviction {
    /// It outlived the staged-plan TTL.
    Expired,
    /// [`MAX_STAGED_PLANS`] newer plans pushed it out.
    Capacity,
}

struct CacheState {
    project: Arc<Project>,
    /// Held across plans, like the project itself: replace declarations belong to
    /// the project, so a caller should not have to resend them on every `plan`.
    incremental: IncrementalConfig,
    /// The team's recorded run costs, held with the project for the same reason.
    /// They price the effort map and nothing else: no plan depends on them, so they
    /// never move the revision.
    costs: Option<Costs>,
    /// The project's near misses, which every plan and restatement of it carries as
    /// contract v8's `warnings`: what the reload that installed it reported.
    warnings: Vec<WireWarning>,
    /// Last committed state (fingerprints + watermarks).
    snapshot: StateSnapshot,
    /// Bumped whenever the project or the incremental config changes; stamps staged
    /// plans for the stale-guard.
    revision: u64,
    staged: BTreeMap<u64, StagedPlan>,
    /// Tokens evicted before their commit arrived, so the commit can say so.
    evicted: BTreeMap<u64, Eviction>,
    next_token: u64,
    /// What `project` was built from, for the next reload to reparse against. `None`
    /// until the first successful reload.
    built: Option<Arc<Built>>,
    /// The SQL halves of each model's fingerprint and shape, beside the SQL they came
    /// from ([`fingerprints`]): seeded by a full reload from the trees it parsed
    /// anyway, topped up by a plan for a model whose SQL it has not seen.
    sql_halves: BTreeMap<String, SqlHalves>,
}

impl CacheState {
    fn evict(&mut self, token: u64, why: Eviction) {
        if self.staged.remove(&token).is_some() {
            self.evicted.insert(token, why);
            while self.evicted.len() > MAX_EVICTION_RECORDS {
                self.evicted.pop_first();
            }
        }
    }

    /// Evict every staged plan at least `ttl` old. A scan rather than a pop from the
    /// front, so it stays correct for a clock that is not monotonic; there are at most
    /// [`MAX_STAGED_PLANS`] entries to look at.
    fn evict_expired(&mut self, now: Instant, ttl: Duration) {
        let expired: Vec<u64> = self
            .staged
            .iter()
            .filter(|(_, plan)| now.saturating_duration_since(plan.staged_at) >= ttl)
            .map(|(&token, _)| token)
            .collect();
        for token in expired {
            self.evict(token, Eviction::Expired);
        }
    }
}

/// What a reload builds on, read under one lock acquisition so the three agree.
struct ReloadBase {
    built: Option<Arc<Built>>,
    project: Arc<Project>,
    incremental: IncrementalConfig,
}

/// The warm project cache + request loop.
pub struct ProjectCache {
    inner: RwLock<CacheState>,
    clock: Arc<dyn Clock>,
    staged_plan_ttl: Duration,
    /// Refuse every reload over an undeclared table, whatever the request says.
    strict_refs: bool,
}

impl Default for ProjectCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectCache {
    /// A cache on the system clock with the [`DEFAULT_STAGED_PLAN_TTL`].
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock))
    }

    /// A cache that ages staged plans by `clock`.
    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: RwLock::new(CacheState {
                project: Arc::new(Project::default()),
                incremental: IncrementalConfig::default(),
                costs: None,
                warnings: Vec::new(),
                snapshot: StateSnapshot::default(),
                revision: 0,
                staged: BTreeMap::new(),
                evicted: BTreeMap::new(),
                next_token: 0,
                built: None,
                sql_halves: BTreeMap::new(),
            }),
            clock,
            staged_plan_ttl: DEFAULT_STAGED_PLAN_TTL,
            strict_refs: false,
        }
    }

    /// Evict a staged plan once it is `ttl` old instead of [`DEFAULT_STAGED_PLAN_TTL`].
    pub fn with_staged_plan_ttl(mut self, ttl: Duration) -> Self {
        self.staged_plan_ttl = ttl;
        self
    }

    /// Refuse every reload whose project reads a table that is neither a model nor a
    /// declared source (`freshet-serve --strict-refs`), whatever the request says: for
    /// a daemon in CI, where a typo must fail rather than be planned as an external
    /// table, and where `--watch`'s reloads carry no flag of their own.
    pub fn with_strict_refs(mut self, strict: bool) -> Self {
        self.strict_refs = strict;
        self
    }

    /// Dispatch one request.
    pub fn handle(&self, req: Request) -> Response {
        match req {
            Request::Reload {
                models,
                sources,
                materializations,
                incremental,
                strict_refs,
                costs,
                warehouse,
                volatile_functions,
                set_returning_functions,
            } => {
                let strict_refs = strict_refs || self.strict_refs;
                let reading = match freshet_embed::reading_of(
                    warehouse.as_deref(),
                    &volatile_functions,
                    &set_returning_functions,
                ) {
                    Ok(reading) => reading,
                    Err(e) => return Response::Error { message: format!("{e:#}") },
                };
                let mut answer =
                    self.reload(models, sources, materializations, incremental, strict_refs, costs, &reading);
                if let Response::Reloaded {
                    warehouse: applied,
                    volatile_functions: volatile,
                    set_returning_functions: set_returning,
                    ..
                } = &mut answer
                {
                    *applied = warehouse.map(|w| w.to_ascii_lowercase());
                    *volatile = volatile_functions;
                    *set_returning = set_returning_functions;
                }
                answer
            }
            Request::Plan { include_cost, include_queue } => self.plan(include_cost, include_queue),
            Request::Restate { model, partitions, include_cost, include_queue } => {
                self.restate(&model, partitions, include_cost, include_queue)
            }
            Request::Graph => self.graph(),
            Request::Commit { token } => self.commit(token),
        }
    }

    /// Transport-agnostic JSON dispatch: what the HTTP layer calls, and what an
    /// embedder with its own transport calls.
    pub fn handle_json(&self, input: &str) -> String {
        let resp = match serde_json::from_str::<Request>(input) {
            Ok(req) => self.handle(req),
            Err(e) => Response::Error { message: format!("bad request: {e}") },
        };
        serde_json::to_string(&resp).unwrap_or_else(|_| r#"{"status":"error","message":"serialize failed"}"#.to_string())
    }

    /// Current project revision (for tests / observability).
    pub fn revision(&self) -> u64 {
        self.inner.read().unwrap().revision
    }

    // --- handlers ---

    #[allow(clippy::too_many_arguments)] // one per `reload` field
    fn reload(
        &self,
        models: Vec<(String, String)>,
        sources: Catalog,
        materializations: BTreeMap<String, String>,
        incremental: IncrementalConfig,
        strict_refs: bool,
        costs: Option<Costs>,
        reading: &Reading,
    ) -> Response {
        let hints = match parse_materializations(materializations) {
            Ok(h) => h,
            Err(e) => return Response::Error { message: e },
        };
        if let Some(Err(e)) = costs.as_ref().map(Costs::check) {
            return Response::Error { message: format!("{e:#}") };
        }
        // Reparse against a snapshot, outside the lock, so plans keep being answered
        // meanwhile; the write lock in `install` covers the swap and little else.
        let base = self.reload_base();
        let outcome = match reparse::reload(base.built.as_deref(), &models, &sources, &hints, reading) {
            Ok(outcome) => outcome,
            Err(e) => return Response::Error { message: format!("build_project: {e}") },
        };
        let undeclared = outcome.built.undeclared_in_order(&models);
        if strict_refs && !undeclared.is_empty() {
            // Worded as the strict build words it, and refused before the swap, so the
            // last good project keeps serving, as it does after any failed reload.
            let refusal = freshet_sql::UndeclaredTables(undeclared);
            return Response::Error { message: format!("build_project: {refusal}") };
        }
        // Worded once, in freshet-embed, for the reload's answer and for every plan.
        let warnings = undeclared_warnings(&undeclared);
        self.install(&base, outcome, incremental, costs, warnings, strict_refs)
    }

    fn reload_base(&self) -> ReloadBase {
        let st = self.inner.read().unwrap();
        ReloadBase {
            built: st.built.clone(),
            project: st.project.clone(),
            incremental: st.incremental.clone(),
        }
    }

    /// Swap in a reparsed project, moving the revision if plans could now differ.
    fn install(
        &self,
        base: &ReloadBase,
        outcome: reparse::Outcome,
        incremental: IncrementalConfig,
        costs: Option<Costs>,
        warnings: Vec<WireWarning>,
        strict_refs: bool,
    ) -> Response {
        let project = outcome.built.project.clone();
        let folding = outcome.built.folding;
        let rows = outcome.built.rows.clone();
        // Which items the column proof compares moves with the declared set-returning
        // functions, so a plan staged under others is stale.
        let read_alike =
            |built: &Option<Arc<Built>>| folding_of_build(built) == folding && *rows_of_build(built) == *rows;
        let changed =
            plan_state_differs(&base.project, &base.incremental, &project, &incremental) || !read_alike(&base.built);

        let mut st = self.inner.write().unwrap();
        // Another reload may have landed while this one parsed. The revision has to
        // describe the change from the state being *replaced*: compared only with the
        // snapshot, a plan staged against that other reload's project would survive this
        // one replacing it. So compare again, against what is there now.
        let changed = if same_build(&st.built, &base.built) {
            changed
        } else {
            plan_state_differs(&st.project, &st.incremental, &project, &incremental) || !read_alike(&st.built)
        };
        // Keyed by the SQL they were hashed from and how its names were read, so a hash
        // from any reload is exact for any project — this one, or one another reload
        // swaps in after it.
        for (name, (hash, shape)) in outcome.sql_halves {
            if let Some(m) = project.get(&name) {
                st.sql_halves.insert(name, SqlHalves { sql: m.sql.clone(), folding, rows: rows.clone(), hash, shape });
            }
        }
        st.project = project;
        st.built = Some(Arc::new(outcome.built));
        st.incremental = incremental;
        st.costs = costs;
        st.warnings = warnings.clone();
        if changed {
            st.revision += 1;
        }
        // Staged plans stay: a token from an earlier revision is rejected as *stale* by
        // the revision stamp in `commit`, which is a different answer from an unknown
        // or evicted one. The size cap and the TTL are what retire them.
        Response::Reloaded {
            revision: st.revision,
            models: st.project.len(),
            reparsed: outcome.reparsed,
            full_rebuild: outcome.full_rebuild.is_some(),
            full_rebuild_reason: outcome.full_rebuild.map(|why| why.reason().to_string()),
            warnings: warnings.into_iter().map(|w| w.message).collect(),
            strict_refs,
            warehouse: None,
            volatile_functions: Vec::new(),
            set_returning_functions: Vec::new(),
        }
    }

    fn plan(&self, include_cost: bool, include_queue: bool) -> Response {
        let mut guard = self.inner.write().unwrap();
        let st = &mut *guard;
        // v2 AST-canonical fingerprints (drop-in for freshet_state::fingerprint_project),
        // parsing only SQL the cache has not hashed before.
        let reading = st.built.as_ref().map_or_else(Reading::default, |b| b.reading());
        let folding = reading.folding;
        let rows = rows_of_build(&st.built);
        let current = fingerprints(&st.project, &mut st.sql_halves, folding, &rows);
        let mut changed = changed_models(&st.snapshot, &current);
        // A renamed model is built under its new name, and a model that reads it there
        // and is otherwise as it was is not redefined: `freshet plan`'s rule.
        let fp = AstFingerprinter::new().reading(&reading);
        let renames = freshet_fingerprint::follow_renames(&st.snapshot, &st.project, &current, &mut changed, &fp);

        // A redefined model seeds only the columns its edit can reach, proven against
        // the shape the snapshot recorded when it was last built: `freshet plan`'s rule.
        // Every shape to write comes from the cache `fingerprints` just filled.
        let narrowed =
            freshet_embed::narrow_renamed(&st.project, &st.snapshot, &changed, &renames, &reading, |name, model| {
                let halves = st.sql_halves.get(name).filter(|h| h.made_from(&model.sql, folding, &rows))?;
                halves.shape.as_ref().map(|shape| shape.digest(model))
            });
        let plan = plan_backfill(&st.project, &narrowed.columns);

        let next = StateSnapshot {
            fingerprints: current,
            watermarks: st.snapshot.watermarks.clone(),
            shapes: narrowed.shapes,
        };
        let revision = st.revision;
        let token = st.next_token;
        st.next_token += 1;
        // Bounded retention: stale (un-committed) plans are kept so the revision
        // stale-guard can distinguish them from unknown tokens, but a long-running
        // daemon must not accumulate them forever. Expired plans go first; then, if
        // the cap is still reached, oldest-first (lowest token).
        let now = self.clock.now();
        st.evict_expired(now, self.staged_plan_ttl);
        while st.staged.len() >= MAX_STAGED_PLANS {
            let Some(oldest) = st.staged.keys().next().copied() else { break };
            st.evict(oldest, Eviction::Capacity);
        }
        st.staged.insert(token, StagedPlan { revision, snapshot: next, staged_at: now });

        let mut wire = to_wire_with_estimate(
            &st.project,
            &plan,
            &st.incremental,
            &CostModel::default(),
            include_cost,
            include_queue,
        );
        // Contract v6: planned against no committed fingerprints — a daemon that has
        // never had a plan committed, or was started with an empty snapshot.
        wire.cold = st.snapshot.fingerprints.is_empty();
        // Contract v7: the effort map in the team's unit, when it records its runs.
        if let Some(costs) = &st.costs {
            attach_measured(&mut wire, &st.project, &plan, costs);
        }
        // Contract v8: the near misses the project was reloaded with.
        wire.warnings = st.warnings.clone();
        Response::Plan { revision, token: Some(token), plan: Box::new(wire) }
    }

    fn restate(
        &self,
        model: &str,
        partitions: Vec<String>,
        include_cost: bool,
        include_queue: bool,
    ) -> Response {
        // Both, under one lock acquisition. A restatement rebuilds DATA, so the replace
        // declarations describing how that data is written matter to it at least as much as
        // to a code-change plan — and `plan` a few lines up honours them. Passing the
        // default here instead (which is what this did) sent a restatement consumer a
        // response with no `replace` op and nothing saying why.
        let (project, incremental, costs, warnings) = {
            let st = self.inner.read().unwrap();
            (st.project.clone(), st.incremental.clone(), st.costs.clone(), st.warnings.clone())
        };
        let planner = freshet_api::BackfillPlanner::new((*project).clone(), MemoryStateBackend::default());
        match planner.plan_restatement(model, partitions) {
            Ok(plan) => {
                let mut wire = to_wire_with_estimate(
                    planner.project(),
                    &plan,
                    &incremental,
                    &CostModel::default(),
                    include_cost,
                    include_queue,
                );
                if let Some(costs) = &costs {
                    attach_measured(&mut wire, planner.project(), &plan, costs);
                }
                wire.warnings = warnings;
                Response::Plan { revision: self.revision(), token: None, plan: Box::new(wire) }
            }
            Err(e) => Response::Error { message: e.to_string() },
        }
    }

    fn graph(&self) -> Response {
        let st = self.inner.read().unwrap();
        match st.project.topo_order() {
            Ok(order) => Response::Graph { revision: st.revision, order },
            Err(cycle) => Response::Error { message: format!("dependency cycle: {}", cycle.join(", ")) },
        }
    }

    fn commit(&self, token: u64) -> Response {
        let mut st = self.inner.write().unwrap();
        // Expire first: a plan past its TTL is not committable whether or not a sweep
        // has reached it yet.
        st.evict_expired(self.clock.now(), self.staged_plan_ttl);
        match st.staged.remove(&token) {
            None => {
                let message = match st.evicted.get(&token) {
                    Some(Eviction::Expired) => format!(
                        "expired plan: token {token} waited longer than the {} staged-plan TTL \
                         for its commit and was evicted; re-plan",
                        human_duration(self.staged_plan_ttl)
                    ),
                    Some(Eviction::Capacity) => format!(
                        "evicted plan: token {token} was dropped to keep at most \
                         {MAX_STAGED_PLANS} uncommitted plans staged; re-plan"
                    ),
                    None => format!("unknown or already-committed token {token}"),
                };
                Response::Error { message }
            }
            Some(sp) if sp.revision != st.revision => {
                Response::Error { message: "stale plan: project changed since plan; re-plan".to_string() }
            }
            Some(sp) => {
                st.snapshot = sp.snapshot;
                Response::Committed { revision: st.revision }
            }
        }
    }
}

/// What a plan reads of a model's SQL alone, kept beside the SQL it came from and how
/// it was read ([`fingerprints`]): its fingerprint's SQL half, and its shape's
/// (`freshet_fingerprint::columns`), if the column proof reads its query.
struct SqlHalves {
    sql: String,
    folding: Folding,
    /// The functions that made rows when the shape was made.
    rows: Arc<SetReturning>,
    hash: SqlHash,
    shape: Option<SqlShape>,
}

impl SqlHalves {
    /// Both halves from one parse of `sql`, its names read as `folding` reads them and
    /// `rows` the functions that make rows: what a full reload keeps from the tree it
    /// parsed anyway, made here for a model whose SQL that reload did not see.
    fn of(sql: &str, fp: &AstFingerprinter, folding: Folding, rows: &Arc<SetReturning>) -> SqlHalves {
        let (hash, shape) = match sqlscan::parse_folded(sql, folding) {
            Some(query) => {
                let shape = SqlShape::of_query(&query, rows).ok();
                (SqlHash::of_query(query), shape)
            }
            None => (fp.hash_sql(sql), None),
        };
        SqlHalves { sql: sql.to_string(), folding, rows: rows.clone(), hash, shape }
    }

    /// Whether these are the halves of `sql` read so.
    fn made_from(&self, sql: &str, folding: Folding, rows: &Arc<SetReturning>) -> bool {
        self.sql == sql && self.folding == folding && (Arc::ptr_eq(&self.rows, rows) || self.rows == *rows)
    }
}

/// How the names of `built` were read; as written before the first reload.
fn folding_of_build(built: &Option<Arc<Built>>) -> Folding {
    built.as_ref().map_or(Folding::AsWritten, |b| b.folding)
}

/// The functions that made rows in `built`; the built-in ones alone before the first
/// reload.
fn rows_of_build(built: &Option<Arc<Built>>) -> Arc<SetReturning> {
    built.as_ref().map_or_else(Arc::default, |b| b.rows.clone())
}

/// Each model's AST fingerprint — exactly `AstFingerprinter::new().folding(folding)
/// .fingerprint_project` — parsing only a model whose SQL `cache` holds no halves for,
/// read as `folding` reads it.
///
/// Exact by construction rather than by invalidation: a model's SQL halves are a
/// function of its SQL text alone, so a cached half is used only beside the very text
/// it was made from, and the rest of the fingerprint — the column names and
/// dependencies, which a reload can change without touching a model's SQL — is hashed
/// from the model as it is now, every time. Without the cache, a plan parsed every
/// model: 3.3 s of a replan at 100,000 models, under the write lock.
fn fingerprints(
    project: &Project,
    cache: &mut BTreeMap<String, SqlHalves>,
    folding: Folding,
    rows: &Arc<SetReturning>,
) -> BTreeMap<String, u64> {
    let fp = AstFingerprinter::new().folding(folding);
    cache.retain(|name, _| project.get(name).is_some());
    let mut out = BTreeMap::new();
    for name in project.names() {
        let model = project.get(name).expect("names() yields known models");
        let halves = match cache.get_mut(name) {
            Some(halves) if halves.made_from(&model.sql, folding, rows) => halves,
            Some(stale) => {
                *stale = SqlHalves::of(&model.sql, &fp, folding, rows);
                stale
            }
            None => cache.entry(name.clone()).or_insert_with(|| SqlHalves::of(&model.sql, &fp, folding, rows)),
        };
        out.insert(name.clone(), halves.hash.finish(model).fingerprint);
    }
    out
}

/// Whether a plan computed from one state could differ from one computed from the
/// other: the project (every field of every model) and the incremental config are
/// everything `plan` and `restate` read.
fn plan_state_differs(
    project_a: &Project,
    incremental_a: &IncrementalConfig,
    project_b: &Project,
    incremental_b: &IncrementalConfig,
) -> bool {
    !reparse::same_project(project_a, project_b) || !same_incremental(incremental_a, incremental_b)
}

/// `IncrementalConfig` has no `PartialEq`, so compare what it serializes to. Everything
/// in it arrived through a request, i.e. through serde, so serde sees every field that
/// can differ. Failing to serialize reads as "changed": a needless revision bump costs a
/// client a re-plan, and a missed one lets a stale plan commit.
fn same_incremental(a: &IncrementalConfig, b: &IncrementalConfig) -> bool {
    match (serde_json::to_value(a), serde_json::to_value(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Whether two reloads built on the same previous build. Each successful reload makes a
/// new `Arc`, so pointer identity is "no reload landed in between".
fn same_build(a: &Option<Arc<Built>>, b: &Option<Arc<Built>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

/// `24h`, `90m`, `45s`: what an operator configured, in the units they would have used.
fn human_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs == 0 || d.subsec_nanos() != 0 {
        format!("{d:?}")
    } else if secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

fn parse_materializations(raw: BTreeMap<String, String>) -> Result<BTreeMap<String, Materialization>, String> {
    let mut out = BTreeMap::new();
    for (name, s) in raw {
        let mat = match s.to_ascii_lowercase().as_str() {
            "table" => Materialization::Table,
            "view" => Materialization::View,
            "incremental" => Materialization::Incremental,
            other => return Err(format!("model {name}: unknown materialization `{other}`")),
        };
        out.insert(name, mat);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// The HTTP transport
// ---------------------------------------------------------------------------

/// An axum daemon over [`ProjectCache`].
///
/// **This layer holds no planning logic and no request vocabulary of its own.**
/// There is one route that does work, `POST /rpc`, and its whole body is
/// [`ProjectCache::handle_json`] — the same funnel the in-process lane calls. A
/// REST surface with a route per operation would be friendlier to `curl` and would
/// be a second copy of [`Request`] to keep in sync; this repository already carries
/// one deliberate mirror of a planner contract (`dagron-state`), and it is guarded
/// by a golden fixture precisely because duplication is expensive. One funnel needs
/// no guard.
///
/// # Binding, and what it means
///
/// There is **no authentication here**, exactly as in `dagpane-serve`,
/// and for the same reason: the thing being served is a developer tool. So the
/// default bind is loopback, and [`warn_if_exposed`] prints a warning on any other
/// address rather than silently accepting it. A planner daemon reachable from a
/// network is a daemon anyone on that network can hand arbitrary SQL to parse and
/// can read every model's source from.
/// A project as files on disk: what `freshet-serve --project` loads at startup, and
/// what `--watch` loads again when they change.
#[derive(Clone, Debug)]
pub struct ProjectFiles {
    /// The `.sql` models, non-recursively; each file's stem is the model name.
    pub dir: std::path::PathBuf,
    /// Source-table schemas, `sources.json`'s shape.
    pub sources: Option<std::path::PathBuf>,
    /// Materialization hints, `materializations.json`'s shape.
    pub materializations: Option<std::path::PathBuf>,
    /// Per-model incremental declarations, `incremental.json`'s shape.
    pub incremental: Option<std::path::PathBuf>,
    /// What the team's runs cost, `costs.json`'s shape (`freshet cost record`).
    pub costs: Option<std::path::PathBuf>,
}

impl ProjectFiles {
    /// Read the files into the [`Request::Reload`] a client would send for them.
    pub fn reload_request(&self) -> anyhow::Result<Request> {
        fn json<T: serde::de::DeserializeOwned + Default>(path: &Option<std::path::PathBuf>) -> anyhow::Result<T> {
            let Some(path) = path else { return Ok(T::default()) };
            let text = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
            serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("parsing {}: {e}", path.display()))
        }
        let settings: freshet_embed::ProjectSettings = match self.settings() {
            path if path.exists() => json(&Some(path))?,
            _ => Default::default(),
        };
        Ok(Request::Reload {
            models: read_models(&self.dir)?,
            sources: json(&self.sources)?,
            materializations: json(&self.materializations)?,
            incremental: json(&self.incremental)?,
            // The daemon's own `--strict-refs` decides for files on disk.
            strict_refs: false,
            // A record nobody has written yet is no record, as it is for `freshet plan`:
            // a daemon can be started before the first `freshet cost record`, and a
            // `--watch` reads the file when it appears (and drops it if it goes).
            costs: match &self.costs {
                Some(path) if path.exists() => Some(json(&Some(path.clone()))?),
                _ => None,
            },
            // Beside the models, as the CLI reads it: no file is no warehouse, and no
            // function declared volatile or set-returning.
            warehouse: settings.warehouse,
            volatile_functions: settings.volatile_functions,
            set_returning_functions: settings.set_returning_functions,
        })
    }

    /// `project.json` in [`dir`](Self::dir): what the project says about itself, the
    /// warehouse it runs on and its own volatile functions
    /// ([`freshet_embed::ProjectSettings`]).
    pub fn settings(&self) -> std::path::PathBuf {
        self.dir.join("project.json")
    }
}

/// Read `*.sql` from `dir`, non-recursively, as `(model name, SQL)` pairs.
///
/// Non-recursive on purpose: nested directories in dbt-shaped projects carry meaning
/// (staging/marts/…) that this daemon has no model for, and flattening them would
/// silently collide two models named `orders.sql` in different folders. A project
/// laid out that way should be described by a `reload` request, which names each
/// model explicitly.
fn read_models(dir: &std::path::Path) -> anyhow::Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| anyhow::anyhow!("reading project directory {}: {e}", dir.display()))?;
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("sql") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            anyhow::bail!("model file name is not valid UTF-8: {}", path.display());
        };
        out.push((name.to_string(), std::fs::read_to_string(&path)?));
    }
    if out.is_empty() {
        anyhow::bail!("no .sql files in {}", dir.display());
    }
    // Deterministic order: `read_dir` yields in filesystem order, which differs
    // between machines, and the project's model order reaches the plan's output.
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Reload the project from disk when its files change (`freshet-serve --watch`).
///
/// A watched reload is a [`Request::Reload`] like any other, so it keeps every
/// guarantee a client's has: it reparses only what changed, a failed one (SQL caught
/// mid-edit) leaves the previous project serving, and the revision moves only when
/// what plans read moved, so a token staged before an edit that changed nothing a plan
/// reads still commits. What an operator opts into with `--watch` is that an edit to a
/// model *is* a reload: a plan staged before it can no longer commit, because the
/// project it was computed from is gone — the stale-plan guard working, not a hazard.
#[cfg(feature = "watch")]
pub mod watch {
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::Duration;

    use notify::{EventKind, RecursiveMode, Watcher};

    use super::{ProjectCache, ProjectFiles, Response};

    /// How long the files must be quiet before a reload: an editor's save is several
    /// events, and a checkout is thousands.
    pub const QUIET: Duration = Duration::from_millis(250);

    /// A running watch. Dropping it stops watching.
    pub struct Watching {
        _watcher: notify::RecommendedWatcher,
    }

    /// Watch `files` and reload `cache` from them each time they change and then stay
    /// quiet for `quiet`, telling `report` how each reload went.
    pub fn start(
        cache: Arc<ProjectCache>,
        files: ProjectFiles,
        quiet: Duration,
        report: impl Fn(&Response) + Send + 'static,
    ) -> anyhow::Result<Watching> {
        let dir = canonical(&files.dir)?;
        let configs: Vec<PathBuf> = [&files.sources, &files.materializations, &files.incremental, &files.costs]
            .into_iter()
            .flatten()
            .map(|p| canonical(p))
            .collect::<anyhow::Result<_>>()?;
        let wanted = {
            let (dir, configs) = (dir.clone(), configs.clone());
            // In `dir`, which is watched anyway; written, removed or not there yet.
            let settings = dir.join("project.json");
            move |path: &Path| {
                (path.parent() == Some(dir.as_path()) && path.extension().is_some_and(|e| e == "sql"))
                    || path == settings
                    || configs.iter().any(|c| c == path)
            }
        };
        let (tx, rx) = mpsc::channel::<()>();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            if event.paths.iter().any(|p| wanted(p)) {
                let _ = tx.send(());
            }
        })?;
        // Directories, not files: an editor that saves by renaming a new file over the
        // old one would leave a watch on the old file's inode watching nothing.
        let mut watched: Vec<PathBuf> = vec![dir];
        for c in &configs {
            if let Some(parent) = c.parent() {
                if !watched.iter().any(|w| w == parent) {
                    watched.push(parent.to_path_buf());
                }
            }
        }
        for w in &watched {
            watcher.watch(w, RecursiveMode::NonRecursive)?;
        }
        std::thread::spawn(move || {
            // Ends when the watcher, and the sender inside it, is dropped.
            while rx.recv().is_ok() {
                while rx.recv_timeout(quiet).is_ok() {}
                let response = match files.reload_request() {
                    Ok(request) => cache.handle(request),
                    Err(e) => Response::Error { message: format!("{e:#}") },
                };
                report(&response);
            }
        });
        Ok(Watching { _watcher: watcher })
    }

    /// `path`, canonical. One that does not exist yet (a `--costs` file before the
    /// first run is recorded) is its directory's canonical path joined with its name,
    /// so the event that creates it is still recognised.
    fn canonical(path: &Path) -> anyhow::Result<PathBuf> {
        let missing = |e: std::io::Error| anyhow::anyhow!("watching {}: {e}", path.display());
        match (path.canonicalize(), path.parent(), path.file_name()) {
            (Ok(p), _, _) => Ok(p),
            (Err(_), Some(parent), Some(name)) if !path.exists() => {
                let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
                Ok(parent.canonicalize().map_err(missing)?.join(name))
            }
            (Err(e), _, _) => Err(missing(e)),
        }
    }
}

#[cfg(feature = "http")]
pub mod http {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::extract::{DefaultBodyLimit, State};
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::Router;

    use super::{ProjectCache, Response};

    /// The environment variable holding the bearer token `/rpc` requires.
    ///
    /// An environment variable, not a flag, so the token is not in the process's
    /// arguments for anyone on the host to read — the CLI's hosted-state token,
    /// `FRESHET_STATE_TOKEN`, is passed the same way.
    pub const TOKEN_ENV: &str = "FRESHET_SERVE_TOKEN";

    #[derive(Clone)]
    struct AppState {
        cache: Arc<ProjectCache>,
        /// `Some`: every `/rpc` request must carry `Authorization: Bearer <token>`.
        token: Option<Arc<[u8]>>,
    }

    /// Largest request body accepted, in bytes.
    ///
    /// A plan request carries the SQL text of *every* model in the project, so axum's
    /// 2 MiB default is the wrong shape — a few thousand models is an ordinary dbt
    /// repository and would be rejected as malformed. 32 MiB is chosen to be far
    /// above any real project and far below "a client can exhaust the daemon's
    /// memory by describing one".
    pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

    /// The router, with no authentication, for a caller that wants to nest it behind
    /// its own or drive it in a test.
    pub fn router(cache: Arc<ProjectCache>) -> Router {
        router_with(cache, None)
    }

    /// The router; with a `token`, `/rpc` answers only requests that carry it as
    /// `Authorization: Bearer <token>`, and anything else gets a 401.
    ///
    /// `/healthz` stays open: a liveness probe has no token to send, and all it can
    /// learn is the project's revision number. Every route that reads a model or
    /// takes one is `/rpc`.
    pub fn router_with(cache: Arc<ProjectCache>, token: Option<String>) -> Router {
        let token = token.map(|t| Arc::from(t.into_bytes()));
        Router::new()
            .route("/rpc", post(rpc))
            .route("/healthz", get(healthz))
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .with_state(AppState { cache, token })
    }

    /// Bind `addr` and serve until SIGINT / SIGTERM, requiring `token` on `/rpc` when
    /// there is one.
    pub async fn serve(cache: Arc<ProjectCache>, addr: SocketAddr, token: Option<String>) -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        serve_on_with(cache, listener, token).await
    }

    /// Serve on a listener the caller already bound.
    ///
    /// This exists for tests, and the reason is worth stating because the obvious
    /// alternative is racy: binding port 0 to discover a free port and then dropping
    /// the listener so the server can rebind leaves a window in which the OS can hand
    /// that port to somebody else. Handing the bound listener over closes it. Same
    /// shape as `dagpane_serve::serve_on`.
    pub async fn serve_on(
        cache: Arc<ProjectCache>,
        listener: tokio::net::TcpListener,
    ) -> std::io::Result<()> {
        serve_on_with(cache, listener, None).await
    }

    /// [`serve_on`], requiring `token` on `/rpc` when there is one.
    pub async fn serve_on_with(
        cache: Arc<ProjectCache>,
        listener: tokio::net::TcpListener,
        token: Option<String>,
    ) -> std::io::Result<()> {
        axum::serve(listener, router_with(cache, token))
            .with_graceful_shutdown(shutdown())
            .await
    }

    /// Print a warning when the daemon is bound anywhere but loopback without a token,
    /// and a note when it is bound there with one.
    ///
    /// Returns whether it warned, so a caller (and a test) can assert on the
    /// decision rather than on stderr.
    pub fn warn_if_exposed(addr: SocketAddr, authenticated: bool) -> bool {
        if addr.ip().is_loopback() {
            return false;
        }
        if authenticated {
            eprintln!(
                "note: binding {addr}, which is not loopback; /rpc requires the bearer token. \
                 It is plain HTTP, so the token crosses the network in clear text: terminate \
                 TLS in front of the daemon."
            );
            return false;
        }
        eprintln!(
            "warning: binding {addr}, which is not loopback, with no token. Anyone who can \
             reach this address can read every model's SQL and submit arbitrary SQL for it \
             to parse. Set {TOKEN_ENV} to require a bearer token, put it behind something \
             that authenticates, or bind 127.0.0.1."
        );
        true
    }

    /// Whether `headers` carry `Authorization: Bearer <token>`. The comparison takes
    /// the same time wherever the given token first differs, so timing it reveals
    /// nothing but its length.
    fn authorized(headers: &HeaderMap, token: &[u8]) -> bool {
        let Some(given) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
        else {
            return false;
        };
        given.len() == token.len() && given.iter().zip(token).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
    }

    async fn shutdown() {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let term = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut s) => {
                    s.recv().await;
                }
                // No handler is not a reason to refuse to shut down on ctrl-c.
                Err(_) => std::future::pending::<()>().await,
            }
        };
        #[cfg(not(unix))]
        let term = std::future::pending::<()>();

        tokio::select! {
            _ = ctrl_c => {}
            _ = term => {}
        }
    }

    /// The whole transport: bytes in, [`ProjectCache::handle_json`], bytes out.
    ///
    /// Always 200 with a JSON body, including for a malformed request — the funnel's
    /// contract is that a failure is an `{"status":"error"}` document, not a status
    /// code, so that every binding reads errors the same way whether it reached the
    /// planner over HTTP, the C-ABI, or a direct call. The one exception is a body
    /// that is not UTF-8, which never reaches the funnel.
    ///
    /// # Why the funnel runs on the blocking pool
    ///
    /// [`ProjectCache::handle_json`] is synchronous and *slow on purpose*: a `reload`
    /// can parse every model on the calling thread (a full rebuild), and a `plan` holds
    /// the cache's `std::sync::RwLock` **write** guard across fingerprinting, backfill
    /// planning and wire conversion. Awaiting nothing, it would run to completion on the Tokio worker
    /// that picked up the request — pinning one of a small, fixed set of threads for the
    /// whole parse, and parking every other request behind it, `healthz` included, since
    /// reading the revision needs that same lock. `spawn_blocking` puts it on the pool
    /// that exists for exactly this, where a thread sitting on a lock costs nothing the
    /// runtime needs back.
    async fn rpc(State(app): State<AppState>, request: axum::extract::Request) -> axum::response::Response {
        let (parts, body) = request.into_parts();
        // The one answer that is not the funnel's: a request without the token never
        // reaches it, so it is a transport refusal, with a status code, and a body in
        // the funnel's error shape so a client still has something to parse. It is
        // given before a byte of the body is read, so a caller without the token
        // cannot make the daemon buffer `MAX_BODY_BYTES` just to be told no.
        if let Some(token) = &app.token {
            if !authorized(&parts.headers, token) {
                let message = format!("unauthorized: send Authorization: Bearer <the {TOKEN_ENV} token>");
                let body = serde_json::to_string(&Response::Error { message })
                    .unwrap_or_else(|_| r#"{"status":"error","message":"unauthorized"}"#.to_string());
                return (
                    StatusCode::UNAUTHORIZED,
                    [(header::CONTENT_TYPE, "application/json"), (header::WWW_AUTHENTICATE, "Bearer")],
                    body,
                )
                    .into_response();
            }
        }
        let body = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
            Ok(body) => body,
            Err(e) => {
                let message = format!("request body not read (the limit is {MAX_BODY_BYTES} bytes): {e}");
                let body = serde_json::to_string(&Response::Error { message })
                    .unwrap_or_else(|_| r#"{"status":"error","message":"request body not read"}"#.to_string());
                return (StatusCode::PAYLOAD_TOO_LARGE, [(header::CONTENT_TYPE, "application/json")], body)
                    .into_response();
            }
        };
        let cache = app.cache;
        // `spawn_blocking` wants a `'static` closure, so the request has to be owned
        // rather than borrowed out of `body`. That costs nothing over the old
        // `str::from_utf8`: `Bytes -> Vec<u8>` hands the buffer over when this is the
        // only handle to it, and `String::from_utf8` validates it in place. Its `Display`
        // is `Utf8Error`'s, so the message below is byte-identical to the old one.
        let json = match String::from_utf8(body.into()) {
            Ok(req) => match tokio::task::spawn_blocking(move || cache.handle_json(&req)).await {
                Ok(json) => json,
                // The funnel itself never returns `Err`, so this is the blocking task
                // having panicked. Answering in the funnel's own error shape keeps the
                // "a failure is a document" contract true even for the one failure the
                // funnel cannot express; letting the panic escape would hand the client
                // a bodyless 500 it has no parser for.
                Err(e) => join_failed(&e),
            },
            Err(e) => format!(
                r#"{{"status":"error","message":"request body is not valid UTF-8: {e}"}}"#
            ),
        };
        ([(header::CONTENT_TYPE, "application/json")], json).into_response()
    }

    async fn healthz(State(app): State<AppState>) -> impl IntoResponse {
        let cache = app.cache;
        // Cheap as it looks, `revision()` takes the read lock, so it blocks for as long
        // as whatever holds the write guard — a `plan` fingerprinting the project, say.
        // On a worker thread that turns the liveness probe into a second stalled
        // request; on the blocking pool it is just a slow one.
        match tokio::task::spawn_blocking(move || cache.revision()).await {
            Ok(revision) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                format!(r#"{{"status":"ok","revision":{revision}}}"#),
            ),
            // Reading a `u64` panics only if the lock is poisoned, i.e. some earlier
            // request died holding it and the cache is now unusable. That is precisely
            // what a health check exists to report, so it is the one place in this
            // transport that answers with a non-200 — with a body, so the client learns
            // why and not merely that.
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "application/json")],
                join_failed(&e),
            ),
        }
    }

    /// Render a panicked blocking task as the funnel's error document.
    ///
    /// Built through `serde_json` rather than `format!` because `JoinError`'s `Display`
    /// embeds the panic message with `{:?}` quoting — pasting that between quotes by
    /// hand produces a document the client cannot parse, which is the worst possible
    /// answer to "something went wrong".
    fn join_failed(e: &tokio::task::JoinError) -> String {
        let resp = Response::Error { message: format!("planner task failed: {e}") };
        serde_json::to_string(&resp)
            .unwrap_or_else(|_| r#"{"status":"error","message":"planner task failed"}"#.to_string())
    }
}

/// The one property of the HTTP layer that `tests/http.rs` cannot see.
///
/// That suite asserts the transport is a faithful pipe, one request at a time, on a
/// runtime with as many workers as the machine has cores — where a handler that blocks
/// its worker still looks perfectly healthy. Whether the funnel runs *off* the worker
/// threads is only observable when workers are scarce and two requests overlap, which
/// needs reach into `ProjectCache`'s lock and so has to live in-crate.
#[cfg(all(test, feature = "http"))]
mod http_concurrency_tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::mpsc;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve `cache` on its own thread, on a runtime with exactly **one** worker.
    ///
    /// One worker is the whole experiment: it makes "this handler occupied a worker
    /// thread" mean "this handler occupied *the* worker thread", so the stall is
    /// deterministic instead of a race you have to be unlucky to catch.
    fn serve_single_worker(cache: Arc<ProjectCache>) -> SocketAddr {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                let _ = http::serve_on(cache, listener).await;
            });
        });
        rx.recv().unwrap()
    }

    /// `GET /healthz`, same `Connection: close` trick as `post_rpc`.
    async fn get_healthz(addr: SocketAddr) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head =
            format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// `Connection: close` makes the body "everything until EOF", same trick as
    /// `tests/http.rs` — no chunked decoding, no HTTP client dependency.
    async fn post_rpc(addr: SocketAddr, body: &'static [u8]) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    // Holding the cache's write guard across awaits is the test: it stands in for a
    // reparse that holds it, and the daemon under test runs on its own runtime, so
    // only the requests it serves wait on it. Nothing writes through it either.
    #[allow(clippy::await_holding_lock, clippy::readonly_write_lock)]
    async fn a_request_waiting_on_the_cache_does_not_stall_the_daemon() {
        let cache = Arc::new(ProjectCache::new());
        let addr = serve_single_worker(cache.clone());

        // Stand in for a reparse: hold the write guard `reload` and `plan` hold, for as
        // long as this test needs rather than as long as a parse happens to take.
        let guard = cache.inner.write().unwrap();

        let blocked = tokio::spawn(post_rpc(addr, br#"{"op":"graph"}"#));
        // Long enough for it to be connected, dispatched, and parked on the read lock.
        tokio::time::sleep(Duration::from_millis(100)).await;

        // This request never reaches the cache — it dies on UTF-8 validation — so it can
        // only be answered if the server's single worker is still free to accept it.
        // With the funnel running inline it was not: the graph request owned that thread
        // and this connection sat unaccepted until the lock came free.
        let quick = tokio::time::timeout(Duration::from_secs(5), post_rpc(addr, b"\xff"))
            .await
            .expect("daemon answered nothing while one request waited on the cache lock");
        assert!(quick.contains("not valid UTF-8"), "{quick}");

        drop(guard);
        let done = tokio::time::timeout(Duration::from_secs(5), blocked).await.unwrap().unwrap();
        assert!(done.contains(r#""status":"graph""#), "{done}");
    }

    /// The same claim for `healthz`, which needs its own test rather than sharing `rpc`'s.
    ///
    /// `healthz` reads `revision()`, and that read waits on the write guard `reload` and
    /// `plan` hold — so a health check parked inline blocks the worker exactly as an RPC
    /// does, and a liveness probe that hangs while the daemon is merely busy is worse than
    /// one that reports slowly. Reverting only the `healthz` half of the offload leaves the
    /// test above green, which is what makes this one necessary and not a duplicate.
    #[tokio::test]
    // Holding the cache's write guard across awaits is the test: it stands in for a
    // reparse that holds it, and the daemon under test runs on its own runtime, so
    // only the requests it serves wait on it. Nothing writes through it either.
    #[allow(clippy::await_holding_lock, clippy::readonly_write_lock)]
    async fn a_health_check_waiting_on_the_cache_does_not_stall_the_daemon() {
        let cache = Arc::new(ProjectCache::new());
        let addr = serve_single_worker(cache.clone());

        let guard = cache.inner.write().unwrap();

        let blocked = tokio::spawn(get_healthz(addr));
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Dies on UTF-8 validation, so it never touches the cache: it can only be answered
        // if the single worker is still free while the health check waits on the lock.
        let quick = tokio::time::timeout(Duration::from_secs(5), post_rpc(addr, b"\xff"))
            .await
            .expect("daemon answered nothing while a health check waited on the cache lock");
        assert!(quick.contains("not valid UTF-8"), "{quick}");

        drop(guard);
        let done = tokio::time::timeout(Duration::from_secs(5), blocked).await.unwrap().unwrap();
        assert!(done.contains(r#""status":"ok""#), "{done}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    use freshet_core::ColumnRef;
    use freshet_embed::build_project_with_hints;
    use serde_json::json;

    use reparse::FullRebuild;

    fn reload(cache: &ProjectCache) -> Response {
        cache.handle(Request::Reload {
            models: vec![
                ("stg".into(), "select a from raw".into()),
                ("mart".into(), "select a from stg".into()),
            ],
            sources: Catalog::from([("raw".to_string(), vec!["a".to_string()])]),
            materializations: BTreeMap::new(),
            incremental: Default::default(),
            strict_refs: false,
            costs: None,
            warehouse: None,
            volatile_functions: Vec::new(),
            set_returning_functions: Vec::new(),
        })
    }

    /// `stg` feeds both marts; `other` stands apart from all three.
    const CHAIN: &[(&str, &str)] = &[
        ("stg", "select a, b from raw"),
        ("mart_a", "select a from stg"),
        ("mart_b", "select b from stg"),
        ("other", "select a from raw"),
    ];

    fn raw() -> Catalog {
        Catalog::from([("raw".to_string(), vec!["a".to_string(), "b".to_string()])])
    }

    fn owned(models: &[(&str, &str)]) -> Vec<(String, String)> {
        models.iter().map(|(name, sql)| (name.to_string(), sql.to_string())).collect()
    }

    /// `models`, with `name`'s SQL replaced.
    fn edit<'a>(models: &[(&'a str, &'a str)], name: &str, sql: &'a str) -> Vec<(&'a str, &'a str)> {
        models.iter().map(|&(n, s)| (n, if n == name { sql } else { s })).collect()
    }

    fn load(cache: &ProjectCache, models: &[(&str, &str)]) -> Response {
        load_with(cache, models, raw(), BTreeMap::new(), IncrementalConfig::default())
    }

    fn load_with(
        cache: &ProjectCache,
        models: &[(&str, &str)],
        sources: Catalog,
        materializations: BTreeMap<String, String>,
        incremental: IncrementalConfig,
    ) -> Response {
        cache.handle(Request::Reload {
            models: owned(models),
            sources,
            materializations,
            incremental,
            strict_refs: false,
            costs: None,
            warehouse: None,
            volatile_functions: Vec::new(),
            set_returning_functions: Vec::new(),
        })
    }

    /// The report a successful reload carries; `full_rebuild` is the reason, if any.
    #[derive(Debug)]
    struct Reloaded {
        revision: u64,
        reparsed: usize,
        full_rebuild: Option<String>,
    }

    fn reloaded(response: Response) -> Reloaded {
        match response {
            Response::Reloaded { revision, reparsed, full_rebuild, full_rebuild_reason, .. } => {
                assert_eq!(full_rebuild, full_rebuild_reason.is_some(), "a reason exactly when full");
                Reloaded { revision, reparsed, full_rebuild: full_rebuild_reason }
            }
            other => panic!("expected Reloaded, got {other:?}"),
        }
    }

    fn plan_token(cache: &ProjectCache) -> u64 {
        match cache.handle(Request::Plan { include_cost: false, include_queue: false }) {
            Response::Plan { token: Some(t), .. } => t,
            other => panic!("expected Plan, got {other:?}"),
        }
    }

    fn commit_error(cache: &ProjectCache, token: u64) -> String {
        match cache.handle(Request::Commit { token }) {
            Response::Error { message } => message,
            other => panic!("expected the commit of token {token} to fail, got {other:?}"),
        }
    }

    fn project(cache: &ProjectCache) -> Arc<Project> {
        cache.inner.read().unwrap().project.clone()
    }

    /// The daemon holds exactly what a from-scratch build makes of `models`.
    fn assert_full_build(cache: &ProjectCache, models: &[(&str, &str)]) {
        let full = build_project_with_hints(&owned(models), &raw(), &BTreeMap::new()).unwrap();
        assert!(reparse::same_project(&project(cache), &full), "differs from a full build");
    }

    #[test]
    fn reload_then_plan_then_commit() {
        let cache = ProjectCache::new();
        assert!(matches!(reload(&cache), Response::Reloaded { models: 2, .. }));

        // Cold plan: both models, plus a commit token.
        let token = match cache.handle(Request::Plan { include_cost: false, include_queue: false }) {
            Response::Plan { token: Some(t), plan, .. } => {
                assert_eq!(plan.models.len(), 2);
                t
            }
            other => panic!("expected Plan, got {other:?}"),
        };

        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));

        // Nothing changed since commit -> empty plan.
        match cache.handle(Request::Plan { include_cost: false, include_queue: false }) {
            Response::Plan { plan, .. } => assert!(plan.models.is_empty()),
            other => panic!("expected empty Plan, got {other:?}"),
        }
    }

    fn planned(cache: &ProjectCache) -> (u64, BTreeSet<String>) {
        match cache.handle(Request::Plan { include_cost: false, include_queue: false }) {
            Response::Plan { token: Some(t), plan, .. } => (t, plan.models.iter().map(|m| m.name.clone()).collect()),
            other => panic!("expected Plan, got {other:?}"),
        }
    }

    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// The daemon narrows a redefined model as `freshet plan` does, against the shapes
    /// its last commit kept, and writes the shapes `freshet plan` would: made from the
    /// trees a full reload parsed, or by a plan for what an incremental one reparsed.
    #[test]
    fn an_expression_edit_rebuilds_only_what_reads_its_column() {
        let models =
            [("stg", "select a, b + 1 as b from raw"), ("reads_a", "select a from stg"), ("reads_b", "select b from stg")];
        let shapes_as_the_cli_writes = |cache: &ProjectCache| {
            let project = project(cache);
            let all = project.names().cloned().collect();
            freshet_embed::narrow(&project, &StateSnapshot::default(), &all, &Reading::default()).shapes
        };
        let committed = |cache: &ProjectCache| cache.inner.read().unwrap().snapshot.clone();
        let cache = ProjectCache::new();
        load(&cache, &models);
        let (token, cold) = planned(&cache);
        assert_eq!(cold, names(&["stg", "reads_a", "reads_b"]));
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
        assert_eq!(committed(&cache).shapes.len(), 3);
        assert_eq!(committed(&cache).shapes, shapes_as_the_cli_writes(&cache));

        let edited = edit(&models, "stg", "select a, b + 2 as b from raw");
        assert_eq!(reloaded(load(&cache, &edited)).full_rebuild, None);
        let (token, plan) = planned(&cache);
        assert_eq!(plan, names(&["stg", "reads_b"]));
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
        assert_eq!(committed(&cache).shapes, shapes_as_the_cli_writes(&cache));

        load(&cache, &edit(&models, "stg", "select a, b + 2 as b from raw where a > 0"));
        assert_eq!(planned(&cache).1, names(&["stg", "reads_a", "reads_b"]), "a filter reaches every column");
    }

    /// A renamed model is built alone, as `freshet plan` builds it: what reads it under
    /// its new name is re-keyed by the commit, except a view, which the warehouse made
    /// from SQL that names the old one.
    #[test]
    fn a_renamed_model_is_built_alone_and_a_view_that_reads_it_made_again() {
        let models =
            [("stg", "select a, b from raw"), ("reads_a", "select a from stg"), ("reads_b", "select b from stg")];
        let renamed = [
            ("stg_lines", "select a, b from raw"),
            ("reads_a", "select a from stg_lines"),
            ("reads_b", "select b from stg_lines"),
        ];
        let view = BTreeMap::from([("reads_b".to_string(), "view".to_string())]);
        let cache = ProjectCache::new();
        load_with(&cache, &models, raw(), view.clone(), IncrementalConfig::default());
        let (token, _) = planned(&cache);
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));

        load_with(&cache, &renamed, raw(), view, IncrementalConfig::default());
        let (token, plan) = planned(&cache);
        assert_eq!(plan, names(&["stg_lines", "reads_b"]));
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
        assert!(planned(&cache).1.is_empty(), "re-keyed by the commit");

        let cache = ProjectCache::new();
        load(&cache, &models);
        let (token, _) = planned(&cache);
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
        load(&cache, &renamed);
        assert_eq!(planned(&cache).1, names(&["stg_lines"]));
    }

    /// A model renamed and edited is read as `freshet plan` reads it: built, reaching what
    /// its edit does against the shape the snapshot kept under its old name.
    #[test]
    fn a_model_renamed_and_edited_rebuilds_what_its_edit_reaches() {
        let models = [
            ("stg", "select a, b from raw"),
            ("reads_a", "select a from stg"),
            ("reads_b", "select b from stg"),
        ];
        let renamed = [
            ("stg_lines", "select a, b * 2 as b from raw"),
            ("reads_a", "select a from stg_lines"),
            ("reads_b", "select b from stg_lines"),
        ];
        let cache = ProjectCache::new();
        load(&cache, &models);
        let (token, _) = planned(&cache);
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
        load(&cache, &renamed);
        let (token, plan) = planned(&cache);
        assert_eq!(plan, names(&["stg_lines", "reads_b"]));
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
        assert!(planned(&cache).1.is_empty(), "re-keyed by the commit");
    }

    /// A renamed column is followed as `freshet plan` follows it: its model is built, and
    /// what only switched to the new name is re-keyed by the commit.
    #[test]
    fn a_renamed_column_rebuilds_its_model_alone() {
        let models = [
            ("stg", "select a, b from raw"),
            ("sums_a", "select sum(a) as t from stg"),
            ("reads_b", "select b from stg"),
        ];
        let renamed = [
            ("stg", "select a as a2, b from raw"),
            ("sums_a", "select sum(a2) as t from stg"),
            ("reads_b", "select b from stg"),
        ];
        let cache = ProjectCache::new();
        load(&cache, &models);
        let (token, _) = planned(&cache);
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
        load(&cache, &renamed);
        let (token, plan) = planned(&cache);
        assert_eq!(plan, names(&["stg"]));
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
        assert!(planned(&cache).1.is_empty(), "re-keyed by the commit");
    }

    /// The halves a plan makes from its own parse are the ones `freshet plan` makes, for
    /// any SQL: a state either commits plans the same through the other.
    #[test]
    fn halves_a_plan_makes_fingerprint_and_shape_as_the_cli_does() {
        for folding in [Folding::AsWritten, Folding::Lower, Folding::Upper] {
            let fp = AstFingerprinter::new().folding(folding);
            for sql in [
                "select a from raw",
                "-- the rows\nSELECT (A)\n  FROM \"RAW\"",
                "select a from raw union all select a from raw_too",
                "insert into t select a from raw",
                "select a from raw; select a from raw",
                "selec a frm raw",
            ] {
                let model = freshet_core::Model {
                    name: "m".into(),
                    sql: sql.into(),
                    materialization: Materialization::Table,
                    columns: vec![freshet_core::Column::new("a", Vec::new())],
                    depends_on: Vec::new(),
                };
                let halves = SqlHalves::of(sql, &fp, folding, &Arc::default());
                assert_eq!(halves.hash.finish(&model), fp.fingerprint_model(&model), "{sql} {folding:?}");
                assert_eq!(
                    halves.shape.map(|s| s.digest(&model)),
                    freshet_fingerprint::columns::digest(sql, &model, &Reading::new(folding)).ok(),
                    "{sql} {folding:?}"
                );
            }
        }
    }

    #[test]
    fn a_reload_that_changes_the_project_leaves_earlier_tokens_stale() {
        let cache = ProjectCache::new();
        reload(&cache);
        let token = plan_token(&cache);
        cache.handle(Request::Reload {
            models: vec![
                ("stg".into(), "select a from raw".into()),
                ("mart".into(), "select a as x from stg".into()),
            ],
            sources: Catalog::from([("raw".to_string(), vec!["a".to_string()])]),
            materializations: BTreeMap::new(),
            incremental: Default::default(),
            strict_refs: false,
            costs: None,
            warehouse: None,
            volatile_functions: Vec::new(),
            set_returning_functions: Vec::new(),
        });
        let message = commit_error(&cache, token);
        assert!(message.starts_with("stale plan"), "{message}");
        assert!(!message.contains("expired") && !message.contains("evicted"), "{message}");
    }

    #[test]
    fn an_identical_reload_keeps_the_revision_and_the_outstanding_tokens() {
        let cache = ProjectCache::new();
        let first = reloaded(reload(&cache));
        let token = plan_token(&cache);

        let again = reloaded(reload(&cache));
        assert_eq!(again.revision, first.revision, "nothing a plan reads changed");
        assert_eq!((again.reparsed, again.full_rebuild), (0, None));
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
    }

    #[test]
    fn an_edit_reparses_the_edited_model_and_its_downstream_closure_and_nothing_else() {
        let cache = ProjectCache::new();
        let first = reloaded(load(&cache, CHAIN));
        assert_eq!(first.full_rebuild.as_deref(), Some(FullRebuild::FirstLoad.reason()));
        assert_eq!(first.reparsed, 4);

        // Nothing reads `mart_a`, so its edit reaches no one else.
        let leaf = edit(CHAIN, "mart_a", "select a as x from stg");
        let r = reloaded(load(&cache, &leaf));
        assert_eq!((r.reparsed, r.full_rebuild, r.revision), (1, None, first.revision + 1));
        assert_full_build(&cache, &leaf);

        // Both marts read `stg`, and `mart_b` reads the column this drops; `other`
        // reads neither.
        let root = edit(&leaf, "stg", "select a from raw");
        let r = reloaded(load(&cache, &root));
        assert_eq!((r.reparsed, r.full_rebuild), (3, None));
        let mart_b = project(&cache).get("mart_b").unwrap().clone();
        assert!(mart_b.columns[0].upstream.is_empty(), "`stg.b` is gone, so is `mart_b.b`'s lineage");
        assert_full_build(&cache, &root);
    }

    #[test]
    fn a_materialization_or_config_change_moves_the_revision_without_a_reparse() {
        let cache = ProjectCache::new();
        let first = reloaded(load(&cache, CHAIN));

        let view = BTreeMap::from([("mart_a".to_string(), "view".to_string())]);
        let r = reloaded(load_with(&cache, CHAIN, raw(), view, IncrementalConfig::default()));
        assert_eq!((r.reparsed, r.full_rebuild, r.revision), (0, None, first.revision + 1));
        assert_eq!(project(&cache).get("mart_a").unwrap().materialization, Materialization::View);

        // The same hint spelled in capitals is the same project.
        let shouted = BTreeMap::from([("mart_a".to_string(), "VIEW".to_string())]);
        let same = reloaded(load_with(&cache, CHAIN, raw(), shouted.clone(), IncrementalConfig::default()));
        assert_eq!(same.revision, r.revision);

        let config: IncrementalConfig =
            serde_json::from_value(json!({"models": {"mart_a": {"edges": {"stg": {"window": 3}}}}})).unwrap();
        let c = reloaded(load_with(&cache, CHAIN, raw(), shouted, config));
        assert_eq!((c.reparsed, c.full_rebuild, c.revision), (0, None, r.revision + 1));
    }

    #[test]
    fn a_sources_change_rebuilds_in_full_and_moves_the_revision_only_if_lineage_did() {
        let cache = ProjectCache::new();
        let first = reloaded(load(&cache, CHAIN));
        let token = plan_token(&cache);

        // Any model may read any source, so the full build runs. None reads this one,
        // though: the project comes out identical and the plan staged before it stands.
        let mut unread = raw();
        unread.insert("unread".to_string(), vec!["z".to_string()]);
        let r = reloaded(load_with(&cache, CHAIN, unread, BTreeMap::new(), IncrementalConfig::default()));
        assert_eq!(r.full_rebuild.as_deref(), Some(FullRebuild::SourcesChanged.reason()));
        assert_eq!(r.revision, first.revision);
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));

        // Dropping a column `stg` reads does move lineage.
        let narrow = Catalog::from([("raw".to_string(), vec!["a".to_string()])]);
        let r = reloaded(load_with(&cache, CHAIN, narrow, BTreeMap::new(), IncrementalConfig::default()));
        assert_eq!(r.full_rebuild.as_deref(), Some(FullRebuild::SourcesChanged.reason()));
        assert_eq!(r.revision, first.revision + 1);
    }

    #[test]
    fn adding_or_removing_a_model_rebuilds_in_full() {
        let cache = ProjectCache::new();
        reloaded(load(&cache, CHAIN));

        let mut grown = CHAIN.to_vec();
        grown.push(("extra", "select a from other"));
        let r = reloaded(load(&cache, &grown));
        assert_eq!(r.full_rebuild.as_deref(), Some(FullRebuild::ModelSetChanged.reason()));
        assert_eq!(r.reparsed, 5);

        let r = reloaded(load(&cache, CHAIN));
        assert_eq!(r.full_rebuild.as_deref(), Some(FullRebuild::ModelSetChanged.reason()));
    }

    /// The dbt import CTE: `z_mart` reads `orders` through a CTE of the same name. That
    /// is an ordinary edge, so an edit to `orders` reparses `z_mart` incrementally.
    #[test]
    fn an_import_cte_is_an_edge_and_reloads_incrementally() {
        let models = [
            ("orders", "select a, b from raw"),
            ("z_mart", "with orders as (select a from orders) select a from orders"),
            ("other", "select b from raw"),
        ];
        let cache = ProjectCache::new();
        reloaded(load(&cache, &models));
        let z_mart = project(&cache).get("z_mart").unwrap().clone();
        assert_eq!(z_mart.depends_on, vec!["orders".to_string()], "the CTE body reads the model");
        assert_eq!(z_mart.columns[0].upstream, vec![ColumnRef::new("orders", "a")]);

        // Renaming `orders.a` reaches `z_mart` through the edge.
        let renamed = edit(&models, "orders", "select a as x, b from raw");
        let r = reloaded(load(&cache, &renamed));
        assert_eq!((r.reparsed, r.full_rebuild), (2, None));
        assert!(project(&cache).get("z_mart").unwrap().columns[0].upstream.is_empty());
        assert_full_build(&cache, &renamed);
    }

    /// A CTE that takes a model's name without reading it: the engine's scan of the text
    /// cannot tell that from a read outside `depends_on`, so an edit that could reach it
    /// costs a full rebuild — never a wrong incremental one.
    #[test]
    fn a_cte_shadowing_a_model_forces_a_full_rebuild_when_an_edit_could_reach_it() {
        let models = [
            ("orders", "select a, b from raw"),
            ("z_mart", "with orders as (select a from raw) select a from orders"),
            ("other", "select b from raw"),
        ];
        let cache = ProjectCache::new();
        reloaded(load(&cache, &models));
        assert!(project(&cache).get("z_mart").unwrap().depends_on.is_empty(), "it reads only raw");

        let renamed = edit(&models, "orders", "select a as x, b from raw");
        let r = reloaded(load(&cache, &renamed));
        assert_eq!(r.full_rebuild.as_deref(), Some(FullRebuild::ReadsOutsideDependsOn.reason()));
        assert_full_build(&cache, &renamed);

        // An edit it cannot see stays incremental.
        let elsewhere = edit(&renamed, "other", "select b as y from raw");
        let r = reloaded(load(&cache, &elsewhere));
        assert_eq!((r.reparsed, r.full_rebuild), (1, None));
        assert_full_build(&cache, &elsewhere);
    }

    #[test]
    fn a_reload_that_fails_leaves_the_project_and_its_revision_alone() {
        let cache = ProjectCache::new();
        let first = reloaded(load(&cache, CHAIN));
        match load(&cache, &edit(CHAIN, "mart_b", "selec b from stg")) {
            Response::Error { message } => assert!(message.starts_with("build_project:"), "{message}"),
            other => panic!("expected a build error, got {other:?}"),
        }
        assert_eq!(cache.revision(), first.revision);
        assert_full_build(&cache, CHAIN);

        // The failure left no build behind, so going back is an identical reload.
        let back = reloaded(load(&cache, CHAIN));
        assert_eq!((back.revision, back.reparsed, back.full_rebuild), (first.revision, 0, None));
    }

    // --- strict refs ---

    /// `mart_a` reads `stgg`, one edit from the model `stg`: the typo `--strict-refs`
    /// exists to catch, and an edit that keeps every model name, so it reloads
    /// incrementally.
    const TYPO: (&str, &str) = ("mart_a", "select a from stgg");

    fn strict_load(cache: &ProjectCache, models: &[(&str, &str)]) -> Response {
        cache.handle(Request::Reload {
            models: owned(models),
            sources: raw(),
            materializations: BTreeMap::new(),
            incremental: IncrementalConfig::default(),
            strict_refs: true,
            costs: None,
            warehouse: None,
            volatile_functions: Vec::new(),
            set_returning_functions: Vec::new(),
        })
    }

    fn refusal(response: Response) -> String {
        match response {
            Response::Error { message } => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_strict_reload_refuses_a_typo_as_the_strict_build_words_it_and_keeps_serving() {
        let cache = ProjectCache::new();
        let first = reloaded(strict_load(&cache, CHAIN));
        let token = plan_token(&cache);

        let typo = edit(CHAIN, TYPO.0, TYPO.1);
        let message = refusal(strict_load(&cache, &typo));
        let strict =
            freshet_sql::build_project_with(&owned(&typo), &raw(), freshet_sql::Undeclared::Refuse).unwrap_err();
        assert_eq!(message, format!("build_project: {strict}"));
        assert!(
            message.contains(
                "model `mart_a` reads `stgg`, which is neither a model nor a declared source: did you mean `stg`?"
            ),
            "{message}"
        );

        // The last good project serves on: the same revision, and a plan staged
        // against it still commits.
        assert_eq!(cache.revision(), first.revision);
        assert_full_build(&cache, CHAIN);
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
    }

    #[test]
    fn the_same_typo_reloads_leniently_with_a_warning_and_a_later_strict_reload_refuses_it() {
        let cache = ProjectCache::new();
        reloaded(load(&cache, CHAIN));
        let typo = edit(CHAIN, TYPO.0, TYPO.1);

        // Lenient: planned as an external table, as it always was, and said so. The
        // edit kept the names, so it is found incrementally, without a full build.
        let body = serde_json::to_value(load(&cache, &typo)).unwrap();
        assert_eq!(body["status"], "reloaded", "{body}");
        assert_eq!(body["full_rebuild"], false, "{body}");
        let warnings = body["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "{body}");
        assert!(
            warnings[0].as_str().unwrap().starts_with(
                "model `mart_a` reads `stgg`, which is neither a model nor a declared source: did you mean `stg`? It is"
            ),
            "{body}"
        );
        assert!(project(&cache).get("mart_a").unwrap().depends_on.is_empty(), "the hazard itself");

        // Contract v8: every plan and restatement of this project says so too, as a
        // structured warning, for a client that reads plans rather than reloads.
        let planned = |req: Request| match cache.handle(req) {
            Response::Plan { plan, .. } => plan.warnings,
            other => panic!("{other:?}"),
        };
        let restate = || Request::Restate {
            model: "stg".into(),
            partitions: vec!["p1".into()],
            include_cost: false,
            include_queue: false,
        };
        for warnings in [planned(Request::Plan { include_cost: false, include_queue: false }), planned(restate())] {
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert_eq!((warnings[0].code.as_str(), warnings[0].model.as_str()), ("undeclared_table", "mart_a"));
            assert_eq!((warnings[0].table.as_str(), warnings[0].candidates.as_slice()), ("stgg", ["stg".to_string()].as_slice()));
        }

        // An identical reload asking for strict refs refuses it, with nothing parsed.
        let message = refusal(strict_load(&cache, &typo));
        assert!(message.contains("did you mean `stg`?"), "{message}");

        // Fixed, it loads strictly, and no warning is left. The answer says it was
        // strict, as the lenient one said it was not.
        let body = serde_json::to_value(strict_load(&cache, CHAIN)).unwrap();
        assert_eq!(body["status"], "reloaded", "{body}");
        assert!(body.get("warnings").is_none(), "absent when there are none: {body}");
        assert_eq!(body["strict_refs"], true, "{body}");
        assert!(planned(Request::Plan { include_cost: false, include_queue: false }).is_empty(), "fixed, plans warn of nothing");
        assert_eq!(serde_json::to_value(load(&cache, CHAIN)).unwrap()["strict_refs"], false);
    }

    #[test]
    fn a_table_one_edit_from_nothing_is_external_without_a_warning_but_strict_refuses_it() {
        let cache = ProjectCache::new();
        let far = edit(CHAIN, "other", "select a from nowhere_near_any_model");
        let body = serde_json::to_value(load(&cache, &far)).unwrap();
        assert_eq!(body["status"], "reloaded", "{body}");
        assert!(body.get("warnings").is_none(), "only a near miss warns: {body}");
        let message = refusal(strict_load(&cache, &far));
        assert!(message.contains("reads `nowhere_near_any_model`"), "{message}");
    }

    #[test]
    fn a_daemon_started_strict_refuses_a_reload_that_does_not_ask() {
        let cache = ProjectCache::new().with_strict_refs(true);
        reloaded(load(&cache, CHAIN));
        // `load` sends `strict_refs: false`, as `--watch`'s reloads from disk do.
        let message = refusal(load(&cache, &edit(CHAIN, TYPO.0, TYPO.1)));
        assert!(message.contains("did you mean `stg`?"), "{message}");
        assert_full_build(&cache, CHAIN);
        // A declared source is not undeclared: declaring the table is the way to read it.
        let mut sources = raw();
        sources.insert("stgg".to_string(), vec!["a".to_string()]);
        let declared = load_with(&cache, &edit(CHAIN, TYPO.0, TYPO.1), sources, BTreeMap::new(), Default::default());
        // Strict because the daemon is, though the request did not ask, and it says so.
        assert!(matches!(declared, Response::Reloaded { strict_refs: true, .. }), "{declared:?}");
    }

    #[test]
    fn strict_refs_is_optional_on_the_wire() {
        let cache = ProjectCache::new();
        let body =
            r#"{"op":"reload","models":[["stg","select a from rawx"]],"sources":{"raw":["a"]},"strict_refs":true}"#;
        let out: serde_json::Value = serde_json::from_str(&cache.handle_json(body)).unwrap();
        assert_eq!(out["status"], "error", "{out}");
        assert!(out["message"].as_str().unwrap().contains("did you mean `raw`?"), "{out}");
        let lenient = body.replace(r#","strict_refs":true"#, "");
        let out: serde_json::Value = serde_json::from_str(&cache.handle_json(&lenient)).unwrap();
        assert_eq!(out["status"], "reloaded", "{out}");
        assert_eq!(out["warnings"].as_array().map(Vec::len), Some(1), "{out}");
    }

    #[test]
    fn a_dependency_cycle_is_reported_by_the_full_build() {
        let cache = ProjectCache::new();
        reloaded(load(&cache, CHAIN));
        match load(&cache, &edit(CHAIN, "stg", "select a, b from mart_a")) {
            Response::Error { message } => assert!(message.contains("dependency cycle"), "{message}"),
            other => panic!("expected a cycle error, got {other:?}"),
        }
    }

    /// A reload naming the warehouse reads names as it does: a re-cased project is no
    /// edit on PostgreSQL, and needs no full rebuild. Changing the warehouse does.
    #[test]
    fn a_re_cased_project_is_no_edit_on_the_warehouse_a_reload_names() {
        let cache = ProjectCache::new();
        let reload = |models: Vec<(String, String)>, warehouse: Option<&str>| {
            cache.handle(Request::Reload {
                models,
                sources: raw(),
                materializations: BTreeMap::new(),
                incremental: IncrementalConfig::default(),
                strict_refs: false,
                costs: None,
                warehouse: warehouse.map(str::to_string),
                volatile_functions: Vec::new(),
                set_returning_functions: Vec::new(),
            })
        };
        let shouted: Vec<(String, String)> = owned(CHAIN).into_iter().map(|(n, s)| (n, s.to_uppercase())).collect();
        // The answer says which warehouse it read names as, so a client can tell this
        // daemon from one that ignored the field.
        let first = reload(owned(CHAIN), Some("Postgres"));
        assert!(matches!(&first, Response::Reloaded { warehouse: Some(w), .. } if w == "postgres"), "{first:?}");
        let (token, _) = planned(&cache);
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));

        let recased = reloaded(reload(shouted.clone(), Some("postgres")));
        assert_eq!(recased.full_rebuild, None);
        assert_eq!(planned(&cache).1, names(&[]), "nothing was edited");

        let unsaid = reload(shouted.clone(), None);
        assert!(matches!(&unsaid, Response::Reloaded { warehouse: None, .. }), "{unsaid:?}");
        let unsaid = reloaded(unsaid);
        assert!(unsaid.full_rebuild.as_deref().is_some_and(|why| why.contains("warehouse")), "{unsaid:?}");
        assert_eq!(unsaid.revision, recased.revision + 1, "output names moved, so plans may differ");
        assert_eq!(planned(&cache).1.len(), CHAIN.len(), "as written, every output name moved");

        let refused = reload(shouted, Some("oracle"));
        assert!(
            matches!(&refused, Response::Error { message } if message.starts_with("unknown warehouse `oracle`")),
            "{refused:?}"
        );
        assert_eq!(cache.revision(), unsaid.revision, "a refused reload keeps the revision");
    }

    /// A reload declaring the project's own volatile functions rebuilds what reads a
    /// column calling one with its model, as `freshet plan` does with `project.json`;
    /// declaring others takes the full path, since they decide which columns are
    /// volatile.
    #[test]
    fn a_reload_declaring_a_volatile_function_rebuilds_what_reads_its_column() {
        let cache = ProjectCache::new();
        let reload = |stg_b: &str, declared: &[&str]| {
            const READERS: &[(&str, &str)] =
                &[("stg", ""), ("reads_a", "select a from stg"), ("reads_b", "select b from stg")];
            cache.handle(Request::Reload {
                models: owned(&edit(READERS, "stg", stg_b)),
                sources: raw(),
                materializations: BTreeMap::new(),
                incremental: IncrementalConfig::default(),
                strict_refs: false,
                costs: None,
                warehouse: None,
                volatile_functions: declared.iter().map(|d| d.to_string()).collect(),
                set_returning_functions: Vec::new(),
            })
        };
        const BASE: &str = "select analytics.draw(a) as a, b + 1 as b from raw";
        const EDITED: &str = "select analytics.draw(a) as a, b + 2 as b from raw";
        // The answer names what it declared, so a client can tell this daemon read them.
        let first = reload(BASE, &["analytics.draw"]);
        let declared = vec!["analytics.draw".to_string()];
        assert!(matches!(&first, Response::Reloaded { volatile_functions: d, .. } if *d == declared), "{first:?}");
        let (token, _) = planned(&cache);
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));

        let edited = reloaded(reload(EDITED, &["analytics.draw"]));
        assert_eq!(edited.full_rebuild, None);
        assert_eq!(planned(&cache).1, names(&["stg", "reads_a", "reads_b"]));

        let unsaid = reload(EDITED, &[]);
        assert!(matches!(&unsaid, Response::Reloaded { volatile_functions: d, .. } if d.is_empty()), "{unsaid:?}");
        let undeclared = reloaded(unsaid);
        assert!(undeclared.full_rebuild.as_deref().is_some_and(|why| why.contains("volatile")), "{undeclared:?}");
        assert_eq!(planned(&cache).1, names(&["stg", "reads_b"]), "undeclared, `draw` reads as deterministic");

        let refused = reload(EDITED, &[""]);
        let empty = "an empty name in `volatile_functions`";
        assert!(matches!(&refused, Response::Error { message } if message.starts_with(empty)), "{refused:?}");
    }

    /// `project.json`'s volatile functions reach the reload a watched or started daemon
    /// makes from the files on disk.
    #[test]
    fn the_files_reload_with_project_json_s_volatile_functions() {
        let dir = std::env::temp_dir().join(format!("freshet-serve-volatile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stg.sql"), "select draw(1) as a").unwrap();
        std::fs::write(dir.join("project.json"), r#"{"warehouse":"postgres","volatile_functions":["draw"]}"#).unwrap();
        let files =
            ProjectFiles { dir: dir.clone(), sources: None, materializations: None, incremental: None, costs: None };
        let request = files.reload_request();
        std::fs::remove_dir_all(&dir).unwrap();
        match request.unwrap() {
            Request::Reload { warehouse, volatile_functions, .. } => {
                assert_eq!(warehouse.as_deref(), Some("postgres"));
                assert_eq!(volatile_functions, ["draw"]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_reload_racing_another_is_measured_against_what_it_replaces() {
        let cache = ProjectCache::new();
        reloaded(load(&cache, CHAIN));

        // Reload A snapshots the project and reparses it unchanged: on its own, an
        // identical reload, which would keep the revision...
        let base = cache.reload_base();
        let outcome =
            reparse::reload(base.built.as_deref(), &owned(CHAIN), &raw(), &BTreeMap::new(), &Reading::default())
                .unwrap();

        // ...but reload B lands first with an edit, and a plan is staged against it.
        let b = reloaded(load(&cache, &edit(CHAIN, "mart_a", "select a as x from stg")));
        let token = plan_token(&cache);

        // A replaces B's project with a different one, so B's plan has gone stale.
        let a = reloaded(cache.install(&base, outcome, IncrementalConfig::default(), None, Vec::new(), false));
        assert_eq!(a.revision, b.revision + 1);
        assert!(commit_error(&cache, token).starts_with("stale plan"));
    }

    #[test]
    fn graph_is_topologically_ordered() {
        let cache = ProjectCache::new();
        reload(&cache);
        match cache.handle(Request::Graph) {
            Response::Graph { order, .. } => {
                let pos = |n: &str| order.iter().position(|m| m == n).unwrap();
                assert!(pos("stg") < pos("mart"));
            }
            other => panic!("expected Graph, got {other:?}"),
        }
    }

    #[test]
    fn the_reloaded_response_adds_its_report_to_the_fields_it_always_had() {
        let cache = ProjectCache::new();
        let body = r#"{"op":"reload","models":[["stg","select a from raw"]],"sources":{"raw":["a"]}}"#;
        let first: serde_json::Value = serde_json::from_str(&cache.handle_json(body)).unwrap();
        assert_eq!(first["status"], "reloaded");
        assert_eq!(first["revision"], 1);
        assert_eq!(first["models"], 1);
        assert_eq!(first["reparsed"], 1);
        assert_eq!(first["full_rebuild"], true);
        assert!(first["full_rebuild_reason"].as_str().unwrap().starts_with("first load"), "{first}");

        let again: serde_json::Value = serde_json::from_str(&cache.handle_json(body)).unwrap();
        assert_eq!(again["revision"], 1);
        assert_eq!(again["reparsed"], 0);
        assert_eq!(again["full_rebuild"], false);
        assert!(again.get("full_rebuild_reason").is_none(), "absent, not null: {again}");
    }

    // --- staged-plan eviction ---

    /// A clock that moves only when told to.
    struct ManualClock {
        start: Instant,
        elapsed: Mutex<Duration>,
    }

    impl ManualClock {
        fn new() -> Arc<Self> {
            Arc::new(Self { start: Instant::now(), elapsed: Mutex::new(Duration::ZERO) })
        }

        fn advance(&self, by: Duration) {
            *self.elapsed.lock().unwrap() += by;
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> Instant {
            self.start + *self.elapsed.lock().unwrap()
        }
    }

    const MINUTE: Duration = Duration::from_secs(60);

    /// A loaded cache on `clock`, with a one-minute staged-plan TTL.
    fn cache_on(clock: &Arc<ManualClock>) -> ProjectCache {
        let cache = ProjectCache::with_clock(clock.clone()).with_staged_plan_ttl(MINUTE);
        reload(&cache);
        cache
    }

    #[test]
    fn a_plan_can_be_committed_until_its_ttl_runs_out() {
        let clock = ManualClock::new();
        let cache = cache_on(&clock);
        let token = plan_token(&cache);
        clock.advance(MINUTE - Duration::from_secs(1));
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));
    }

    #[test]
    fn a_plan_past_its_ttl_is_evicted_and_its_commit_says_expired_not_stale() {
        let clock = ManualClock::new();
        let cache = cache_on(&clock);
        let token = plan_token(&cache);
        clock.advance(MINUTE);

        let message = commit_error(&cache, token);
        assert!(message.starts_with("expired plan"), "{message}");
        assert!(message.contains("the 1m staged-plan TTL"), "names the TTL: {message}");
        assert!(!message.contains("stale"), "{message}");
        // Still the answer on a retry: evicted is not the same as committed.
        assert_eq!(commit_error(&cache, token), message);
    }

    #[test]
    fn a_plan_pushed_out_by_the_size_cap_is_reported_as_evicted() {
        let cache = ProjectCache::new();
        reload(&cache);
        let oldest = plan_token(&cache);
        let newest = (0..MAX_STAGED_PLANS).map(|_| plan_token(&cache)).last().unwrap();

        let message = commit_error(&cache, oldest);
        assert!(message.starts_with("evicted plan"), "{message}");
        assert!(!message.contains("stale"), "{message}");
        assert!(matches!(cache.handle(Request::Commit { token: newest }), Response::Committed { .. }));
    }

    #[test]
    fn a_token_that_was_never_issued_is_unknown() {
        let cache = ProjectCache::new();
        reload(&cache);
        assert!(commit_error(&cache, 7).starts_with("unknown"));
    }

    // --- measured cost (contract v7) -------------------------------------------

    fn reload_costs(cache: &ProjectCache, costs: Option<Costs>) -> Response {
        cache.handle(Request::Reload {
            models: owned(CHAIN),
            sources: raw(),
            materializations: BTreeMap::new(),
            incremental: IncrementalConfig::default(),
            strict_refs: false,
            costs,
            warehouse: None,
            volatile_functions: Vec::new(),
            set_returning_functions: Vec::new(),
        })
    }

    fn costs(json: serde_json::Value) -> Costs {
        serde_json::from_value(json).unwrap()
    }

    fn priced(response: Response) -> Option<freshet_embed::WireMeasured> {
        match response {
            Response::Plan { plan, .. } => plan.cost.and_then(|c| c.measured),
            other => panic!("expected a plan, got {other:?}"),
        }
    }

    #[test]
    fn a_plan_that_asks_for_cost_is_priced_from_the_recorded_runs() {
        let cache = ProjectCache::new();
        let recorded = costs(json!({"unit": "seconds", "models": {"stg": {"full": [6.0]}, "other": {"full": [2.0]}}}));
        assert!(matches!(reload_costs(&cache, Some(recorded)), Response::Reloaded { .. }));

        let m = priced(cache.handle(Request::Plan { include_cost: true, include_queue: false })).expect("measured");
        // Cold, so all four models: stg and other measured, the marts at the median
        // rate of 6 and 2 seconds a CU, 4.
        assert_eq!((m.unit.as_str(), m.per_cu, m.total, m.measured), ("seconds", 4.0, 16.0, 8.0));
        // Unasked, the plan is what it was.
        assert!(priced(cache.handle(Request::Plan { include_cost: false, include_queue: false })).is_none());

        let restated = cache.handle(Request::Restate {
            model: "stg".into(),
            partitions: vec!["p1".into()],
            include_cost: true,
            include_queue: false,
        });
        let m = priced(restated).expect("a restatement is priced the same way");
        assert_eq!(m.per_model.iter().map(|x| x.model.as_str()).collect::<Vec<_>>(), ["stg", "mart_a", "mart_b"]);
    }

    #[test]
    fn new_costs_leave_a_staged_plan_committable_and_a_bad_record_is_refused() {
        let cache = ProjectCache::new();
        assert!(matches!(reload_costs(&cache, None), Response::Reloaded { .. }));
        let (revision, token) = match cache.handle(Request::Plan { include_cost: true, include_queue: false }) {
            Response::Plan { revision, token: Some(t), plan } => {
                assert!(plan.cost.unwrap().measured.is_none(), "no costs, no measured estimate");
                (revision, t)
            }
            other => panic!("{other:?}"),
        };
        // Costs price plans; they change none, so the staged plan stays committable.
        let recorded = costs(json!({"unit": "credits", "models": {"stg": {"full": [3.0]}}}));
        match reload_costs(&cache, Some(recorded.clone())) {
            Response::Reloaded { revision: r, .. } => assert_eq!(r, revision),
            other => panic!("{other:?}"),
        }
        assert!(matches!(cache.handle(Request::Commit { token }), Response::Committed { .. }));

        // A negative run refuses the reload, and the last good costs keep pricing.
        let bad = costs(json!({"unit": "credits", "models": {"stg": {"full": [-3.0]}}}));
        match reload_costs(&cache, Some(bad)) {
            Response::Error { message } => assert!(message.contains("`stg` has a full run that cost -3"), "{message}"),
            other => panic!("{other:?}"),
        }
        let restate = || Request::Restate {
            model: "stg".into(),
            partitions: vec!["p1".into()],
            include_cost: true,
            include_queue: false,
        };
        assert_eq!(priced(cache.handle(restate())).expect("still priced").unit, "credits");

        // A reload replaces the project's files, costs included: without them, none.
        assert!(matches!(reload_costs(&cache, None), Response::Reloaded { .. }));
        assert!(priced(cache.handle(restate())).is_none());
    }
}
