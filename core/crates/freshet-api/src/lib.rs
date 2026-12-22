//! freshet-api — the embeddable facade.
//!
//! This is the surface an orchestrator embeds. It owns the *lifecycle* that ties
//! the graph (`freshet-core`) to persisted state (`freshet-state`):
//!
//! ```text
//!   1. fingerprint the current project
//!   2. load the last snapshot from the StateBackend
//!   3. diff -> changed models (narrowed by a ColumnProof, when one is given)
//!   4. column-aware plan -> minimal, topo-ordered backfill
//!   5. (orchestrator runs the plan)
//!   6. commit() the new snapshot  <- only after the run succeeds
//! ```
//!
//! Steps 1–4 are pure and side-effect-free ([`BackfillPlanner::plan`]); committing
//! state (step 6) is explicit ([`BackfillPlanner::commit`]) so a failed run never
//! advances state and the *next* plan still re-backfills the gap.
//!
//! A changed model counts every output column as changed, so every model that reads
//! it rebuilds. The core reads no SQL to do better, so a planner given a
//! [`ColumnProof`] ([`BackfillPlanner::with_column_proof`]) counts only the columns
//! the proof says an edit reaches, and its snapshot keeps the digests (`shapes`) the
//! next plan proves against. The proof may fingerprint the project too, and say which
//! models changed only their fingerprint: a parse sees that a comment is not an edit,
//! and that a model reading a renamed one under its new name is the one built.
//! `freshet-embed`'s `SqlColumnProof` is that proof over real SQL, for an embedder
//! who plans through this facade. Freshet's own CLI, daemon and bindings do not: they
//! call `freshet-embed`'s funnel (`plan_code_change`, and `narrow_renamed` beside
//! `plan_backfill`), which proves against the same column digests without the trait.
//!
//! ## Where dagron fits
//!
//! dagron is "a DAG scheduler, not a runtime" (its `ETL_ARCHITECTURE.md`). This
//! planner is the brain that decides *what the DAG should contain*; dagron decides
//! *what runs when* and runs it. The handoff is a [`BackfillPlan`] — `models` is
//! already topologically ordered, so an orchestrator can map it straight onto a
//! task graph.

use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

pub use freshet_core::{
    avoided_compute_units, estimate_compute_units, estimate_unpruned, plan_backfill,
    plan_backfill_scoped, plan_backfill_scoped_with, BackfillPlan, BackfillReason, BackfillUnit,
    ChangeSpec, Column, ColumnRef, ComputeMode, ComputeUnits, CostBasis, CostEstimate, CostModel,
    IdentityMapper, Materialization, Model, ModelCost, PartitionChange, PartitionMapper, Project,
};
pub use freshet_state::{
    changed_models, fingerprint_project, rekeyed_from_v1, FileStateBackend, Fingerprint,
    MemoryStateBackend, StateBackend, StateSnapshot,
};

/// The embeddable planner: a project plus a state backend, with the cost model
/// (`CostModel`) all cost / budget paths share.
///
/// The cost model is configurable via [`BackfillPlanner::with_cost_model`] so an
/// embedder with its own cost model sees the same numbers in the budget gate as
/// anywhere else it reads them: no drift between the cap and the estimate.
pub struct BackfillPlanner<B: StateBackend> {
    project: Project,
    backend: B,
    cost_model: CostModel,
    column_proof: Option<Box<dyn ColumnProof + Send + Sync>>,
}

/// Which output columns of each redefined model its edit reaches, proven against a
/// digest of the model as it was last built ([`StateSnapshot::shapes`]), and the
/// digests the next snapshot keeps.
///
/// [`BackfillPlanner`] takes one from its embedder
/// ([`BackfillPlanner::with_column_proof`]), since the core reads no SQL to prove it:
/// `freshet-embed`'s `SqlColumnProof` is the one Freshet's own planners use. Without
/// one, a redefined model counts every output column as changed, and the snapshot
/// keeps no digests.
///
/// A proof also chooses the fingerprint ([`ColumnProof::fingerprint`]), which decides
/// which models are redefined at all. The core's own hashes SQL text, so a comment
/// redefines a model; a proof that parses can hash the query instead.
pub trait ColumnProof {
    /// Every model's fingerprint: what decides which models are redefined, and what
    /// the snapshot committed after the plan keeps for the next one to compare with.
    ///
    /// The default is the core's own, [`fingerprint_project`]: SQL text with the
    /// whitespace between its tokens collapsed, the output column names and the
    /// dependencies. A proof
    /// that overrides it must change a model's fingerprint whenever its definition
    /// changes; one it changes when the definition did not, as a new scheme does to
    /// every model, can be named in [`Narrowed::unchanged`] rather than rebuilt.
    /// Switching between fingerprints, by plugging a proof in or taking it out, can
    /// redefine every model once, which rebuilds more but misses nothing.
    fn fingerprint(&self, project: &Project) -> BTreeMap<String, Fingerprint> {
        fingerprint_project(project)
    }

    /// Narrow each of `redefined` (the models of `project` whose fingerprints in
    /// `current`, this proof's [`fingerprint`](Self::fingerprint) of `project`, differ
    /// from `prior`'s or are new) to the output columns its edit can change, and give
    /// every model of `project` the digest the snapshot committed after this plan
    /// keeps.
    ///
    /// The planner trusts the answer, so it must be sound:
    ///
    /// - a column left out of a model's set is one whose values the edit cannot
    ///   change. A redefined model left out of [`Narrowed::columns`] counts every
    ///   column, unless it is in [`Narrowed::unchanged`]; a model that is not
    ///   redefined but is in `columns` is planned too (one that reads a redefined model
    ///   by position, whose columns moved, is one);
    /// - a model in [`Narrowed::unchanged`] is one whose definition is the one `prior`
    ///   recorded, though its fingerprint is not: one written under another scheme, or
    ///   one that reads a renamed model under its new name and is otherwise as it was;
    /// - a redefined model's digest is of its SQL as it is now, never `prior`'s, which
    ///   describes the version the edit replaced and could hide the next edit. A model
    ///   that is not redefined may keep `prior`'s, which describes the version built.
    fn narrow(
        &self,
        project: &Project,
        prior: &StateSnapshot,
        current: &BTreeMap<String, Fingerprint>,
        redefined: &BTreeSet<String>,
    ) -> Narrowed;
}

/// What a [`ColumnProof`] answers for one plan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Narrowed {
    /// Each redefined model's output columns its edit reaches (all of them, when the
    /// proof cannot show fewer), and any other model the plan must seed.
    pub columns: BTreeMap<String, BTreeSet<String>>,
    /// Every model's digest, for [`StateSnapshot::shapes`]. A model whose query the
    /// proof does not read has none, and its next edit counts every column.
    pub shapes: BTreeMap<String, String>,
    /// Redefined models whose definition is the one built, though their fingerprint
    /// moved: not planned (unless they are in `columns` too), and committed under
    /// their new fingerprint.
    pub unchanged: BTreeSet<String>,
}

/// A computed plan together with the snapshot to persist once it has run.
#[derive(Debug)]
pub struct PlanResult {
    pub plan: BackfillPlan,
    /// The snapshot to hand to [`BackfillPlanner::commit`] after a successful run.
    pub next_snapshot: StateSnapshot,
    /// Predicted execution effort in compute units, using the default [`CostModel`].
    /// Useful in both compute modes: under [`ComputeMode::Hosted`] it is what a metering
    /// embedder reads, and under [`ComputeMode::Byo`] it feeds the self-set
    /// [`ProcessingBudget`] and is a "how heavy is this rebuild?" preview. It is a
    /// quantity of work, not a currency amount — see [`ProcessingBudget`].
    pub cost_estimate: CostEstimate,
}

/// A cap on per-plan processing units — **a guardrail a team sets for itself**, not
/// a tier gate.
///
/// * `Unlimited` — the default, and what every deployment gets unless it opts in.
/// * `Capped(n)` — refuse a plan that would cost more than `n`. The use is a CI gate
///   that fails a pull request whose migration would rewrite the warehouse, or a
///   blast-radius ceiling on an automated restatement job. Under
///   [`ComputeMode::Byo`] the compute it protects is the operator's own, which is
///   exactly why it is theirs to set.
///
/// It is deliberately **not** a tier gate. Two reasons it cannot be: under
/// [`ComputeMode::Byo`] it rations compute the customer pays their own warehouse for,
/// so it prices nothing; and this is Apache-2.0, so the arm below is source the
/// operator compiles and can delete.
///
/// This crate prices nothing at all. It emits a [`CostEstimate`] and enforces a cap the
/// caller chose; what a compute unit is worth in money is an embedder's decision.
///
/// Enforced inside [`BackfillPlanner::plan_with_budget`]; bypassed (intentionally)
/// by [`BackfillPlanner::plan`] for back-compat and uncapped operation. Reachable
/// from every embedding surface as `freshet_embed::PlanRequest::budget_millicu`, and
/// from the CLI as `freshet plan --budget N`, which also reports the **headroom**
/// left — a cap you only learn about by hitting it is an outage, not a budget.
#[derive(Clone, Copy, Debug, Default)]
pub enum ProcessingBudget {
    #[default]
    Unlimited,
    Capped(ComputeUnits),
}

/// The plan would consume more compute units than the [`ProcessingBudget`]
/// permits. Carries both numbers so the caller can render an actionable
/// message ("plan would use 4.2 CU, cap is 1.0 CU — upgrade or scope smaller").
#[derive(Clone, Copy, Debug)]
pub struct BudgetExceeded {
    pub estimated: ComputeUnits,
    pub cap: ComputeUnits,
}

impl std::fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "backfill plan would consume {} mCU but processing budget is capped at {} mCU; \
             reduce scope, restate fewer partitions, or raise the budget",
            self.estimated.0, self.cap.0,
        )
    }
}

impl std::error::Error for BudgetExceeded {}

/// The plan that was rejected, without the [`StateSnapshot`] commit token.
///
/// Distinct from [`PlanResult`] on purpose: a [`PlanResult`] carries a
/// `next_snapshot` that is *only valid after a successful run*. Handing one to
/// `commit()` advances fingerprints without actually backfilling, after which
/// the next `plan()` will think there's nothing to do and silently miss
/// rebuilds. Budget rejection is *not* a successful run, so we strip the
/// snapshot here and only surface the parts a UI needs to explain the
/// rejection.
#[derive(Debug)]
pub struct RejectedPlan {
    pub plan: BackfillPlan,
    pub cost_estimate: CostEstimate,
}

/// Returned by [`BackfillPlanner::plan_with_budget`] (and the restatement
/// counterpart) when the cap is hit. Carries the rejected plan + cost so the
/// UI can show *which* models pushed past the cap, but **never** a
/// commit-ready snapshot — see [`RejectedPlan`].
#[derive(Debug)]
pub struct BudgetExceededWithPlan {
    pub error: BudgetExceeded,
    pub plan: RejectedPlan,
}

impl std::fmt::Display for BudgetExceededWithPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}
impl std::error::Error for BudgetExceededWithPlan {}

/// Single source of truth for budget enforcement: both `plan_with_budget` and
/// `plan_restatement_with_budget` go through here so a caller that set a cap
/// cannot sidestep it by switching entrypoints. Returns `Ok(())` when the
/// plan is within budget, `Err(BudgetExceeded)` when it isn't.
fn gate_against_budget(
    _plan: &BackfillPlan,
    cost: &CostEstimate,
    budget: ProcessingBudget,
) -> std::result::Result<(), BudgetExceeded> {
    match budget {
        ProcessingBudget::Unlimited => Ok(()),
        ProcessingBudget::Capped(cap) => {
            if cost.total <= cap {
                Ok(())
            } else {
                Err(BudgetExceeded {
                    estimated: cost.total,
                    cap,
                })
            }
        }
    }
}

impl<B: StateBackend> BackfillPlanner<B> {
    pub fn new(project: Project, backend: B) -> Self {
        Self {
            project,
            backend,
            cost_model: CostModel::default(),
            column_proof: None,
        }
    }

    /// Narrow each redefined model to the columns its edit reaches, as `proof` proves
    /// them, and keep the digests it proves against in the snapshot [`plan`](Self::plan)
    /// hands back. The project is fingerprinted as `proof` does it
    /// ([`ColumnProof::fingerprint`]). A snapshot committed without a proof has no
    /// digests, so the first plan after it counts every column of a redefined model, as
    /// before.
    pub fn with_column_proof(mut self, proof: impl ColumnProof + Send + Sync + 'static) -> Self {
        self.column_proof = Some(Box::new(proof));
        self
    }

    /// Override the cost model used by `plan()` and the budget gate. An embedder
    /// threads its own `CostModel` through here so the budget check and the
    /// embedder's own accounting agree on what a plan costs.
    pub fn with_cost_model(mut self, cost_model: CostModel) -> Self {
        self.cost_model = cost_model;
        self
    }

    pub fn project(&self) -> &Project {
        &self.project
    }

    pub fn cost_model(&self) -> &CostModel {
        &self.cost_model
    }

    /// Single source of truth for cost estimation — used by `plan()` and
    /// `plan_restatement_with_budget` so neither path can drift away from the
    /// configured cost model.
    fn estimate(&self, plan: &BackfillPlan) -> CostEstimate {
        estimate_compute_units(&self.project, plan, &self.cost_model)
    }

    /// Compute the minimal backfill for the project's current state vs. the last
    /// committed snapshot. Pure: touches the backend only to *read*. With a
    /// [`ColumnProof`], the project is fingerprinted as the proof does it, a changed
    /// model counts only the columns it proves, and the snapshot keeps the digests it
    /// hands back.
    pub fn plan(&self) -> Result<PlanResult> {
        let current = match &self.column_proof {
            None => fingerprint_project(&self.project),
            Some(proof) => proof.fingerprint(&self.project),
        };
        let previous = self.backend.load()?;
        let mut changed = changed_models(&previous, &current);
        if self.column_proof.is_none() {
            // A snapshot committed by a release before 0.4.0 holds the core's earlier
            // text fingerprints: a model not redefined since is re-keyed by the commit
            // after this plan, not rebuilt.
            let rekeyed = rekeyed_from_v1(&previous, &self.project, &changed);
            changed.retain(|name| !rekeyed.contains(name));
        }

        // Each changed model counts the whole of its output columns as changed (a
        // definition-level change), unless a column proof narrows it.
        let every = |name: &String| {
            self.project
                .get(name)
                .map(|m| m.output_columns())
                .unwrap_or_default()
        };
        let (changed_cols, shapes) = match &self.column_proof {
            // No shapes: without a proof this planner does not narrow, and a shape
            // kept past a rebuild it ran would describe an older version than the
            // fingerprint beside it, which could hide from a planner that does narrow
            // what that rebuild changed.
            None => (
                changed
                    .iter()
                    .map(|name| (name.clone(), every(name)))
                    .collect(),
                BTreeMap::new(),
            ),
            Some(proof) => {
                let Narrowed {
                    mut columns,
                    mut shapes,
                    unchanged,
                } = proof.narrow(&self.project, &previous, &current, &changed);
                columns.retain(|name, _| self.project.get(name).is_some());
                shapes.retain(|name, _| self.project.get(name).is_some());
                // The proof may only narrow: a changed model it says nothing of counts
                // every column, unless it shows the model is the one built.
                for name in changed.difference(&unchanged) {
                    columns.entry(name.clone()).or_insert_with(|| every(name));
                }
                (columns, shapes)
            }
        };

        let plan = plan_backfill(&self.project, &changed_cols);
        let cost_estimate = self.estimate(&plan);

        let next_snapshot = StateSnapshot {
            fingerprints: current,
            watermarks: previous.watermarks,
            shapes,
        };

        Ok(PlanResult {
            plan,
            next_snapshot,
            cost_estimate,
        })
    }

    /// Plan, then reject the plan if its predicted [`ComputeUnits`] exceed the
    /// [`ProcessingBudget`]. This is the entrypoint a deployment that has opted into
    /// a cap uses: same code, just configured with one.
    ///
    /// Returns `Ok(Err(BudgetExceeded))` to keep the IO/IO-shape (`Result<_>`)
    /// for backend-level failures distinct from budget rejection (the latter is
    /// not an error condition, just a policy outcome). The plan is still
    /// computed before the check so callers can show the user *which* models
    /// they'd have to drop.
    pub fn plan_with_budget(
        &self,
        budget: ProcessingBudget,
    ) -> Result<Result<PlanResult, BudgetExceededWithPlan>> {
        let result = self.plan()?;
        match gate_against_budget(&result.plan, &result.cost_estimate, budget) {
            Ok(()) => Ok(Ok(result)),
            Err(error) => Ok(Err(BudgetExceededWithPlan {
                error,
                plan: RejectedPlan {
                    plan: result.plan,
                    cost_estimate: result.cost_estimate,
                },
            })),
        }
    }

    /// Plan a **data restatement**: rebuild the given partitions of `model` and
    /// propagate the partition-scoped backfill downstream (identity-mapped to
    /// incremental models; non-incremental downstreams fall back to full).
    ///
    /// Unlike [`plan`](Self::plan) this is not driven by a code change, so it does
    /// not read or advance fingerprint state — there is nothing to commit. The
    /// restated partitions are treated as touching *all* of the model's columns
    /// (its data changed); downstream column pruning still applies.
    ///
    /// Naming no partitions is an error: such a plan would rewrite the model while
    /// pricing it as zero partitions.
    pub fn plan_restatement(
        &self,
        model: &str,
        partitions: impl IntoIterator<Item = String>,
    ) -> Result<BackfillPlan> {
        let columns = self
            .project
            .get(model)
            .map(|m| m.output_columns())
            .ok_or_else(|| anyhow::anyhow!("unknown model for restatement: {model}"))?;
        let partitions: std::collections::BTreeSet<String> = partitions.into_iter().collect();
        anyhow::ensure!(
            !partitions.is_empty(),
            "restating `{model}` needs the partitions to rewrite, and none were given"
        );
        let spec = ChangeSpec {
            columns,
            partitions: PartitionChange::Partitions(partitions),
        };
        Ok(plan_backfill_scoped(
            &self.project,
            &BTreeMap::from([(model.to_string(), spec)]),
        ))
    }

    /// Restate, then reject the plan if its predicted [`ComputeUnits`] exceed
    /// the [`ProcessingBudget`]. Same gate as [`plan_with_budget`] — both
    /// entrypoints **must** route through the same helper so a capped embedder
    /// cannot sidestep its own cap by driving rebuilds through restatement
    /// instead of code-change planning.
    pub fn plan_restatement_with_budget(
        &self,
        model: &str,
        partitions: impl IntoIterator<Item = String>,
        budget: ProcessingBudget,
    ) -> Result<std::result::Result<BackfillPlan, BudgetExceededWithPlan>> {
        let plan = self.plan_restatement(model, partitions)?;
        let cost_estimate = self.estimate(&plan);
        match gate_against_budget(&plan, &cost_estimate, budget) {
            Ok(()) => Ok(Ok(plan)),
            Err(error) => Ok(Err(BudgetExceededWithPlan {
                error,
                plan: RejectedPlan {
                    plan,
                    cost_estimate,
                },
            })),
        }
    }

    /// Persist the post-run snapshot. Call only after the plan actually ran.
    pub fn commit(&self, snapshot: &StateSnapshot) -> Result<()> {
        self.backend.save(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ups: &[(&str, &str)]) -> Column {
        Column::new(
            name,
            ups.iter().map(|(m, c)| ColumnRef::new(*m, *c)).collect(),
        )
    }
    fn model(name: &str, sql: &str, deps: &[&str], cols: Vec<Column>) -> Model {
        Model {
            name: name.into(),
            sql: sql.into(),
            materialization: Materialization::Table,
            columns: cols,
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn first_run_backfills_everything_then_nothing() {
        let project = Project::from_models([
            model(
                "raw",
                "select 1 a, 2 b",
                &[],
                vec![col("a", &[]), col("b", &[])],
            ),
            model(
                "stg",
                "select a, b from raw",
                &["raw"],
                vec![col("a", &[("raw", "a")]), col("b", &[("raw", "b")])],
            ),
        ]);
        let planner = BackfillPlanner::new(project, MemoryStateBackend::default());

        // Cold state: everything is "changed".
        let r = planner.plan().unwrap();
        assert_eq!(r.plan.models, vec!["raw".to_string(), "stg".to_string()]);
        planner.commit(&r.next_snapshot).unwrap();

        // No edits since commit -> empty plan.
        let r2 = planner.plan().unwrap();
        assert!(r2.plan.is_empty(), "nothing changed, nothing to backfill");
    }

    #[test]
    fn restatement_scopes_partitions() {
        let incr = |name: &str, deps: &[&str], cols: Vec<Column>| Model {
            materialization: Materialization::Incremental,
            ..model(name, "select 1", deps, cols)
        };
        let project = Project::from_models([
            incr("stg", &[], vec![col("a", &[])]),
            incr("mart", &["stg"], vec![col("a", &[("stg", "a")])]),
        ]);
        let planner = BackfillPlanner::new(project, MemoryStateBackend::default());

        let plan = planner
            .plan_restatement("stg", ["2026-06-01".to_string()])
            .unwrap();
        assert_eq!(
            plan.unit["stg"],
            BackfillUnit::Partitions(vec!["2026-06-01".into()])
        );
        assert_eq!(
            plan.unit["mart"],
            BackfillUnit::Partitions(vec!["2026-06-01".into()])
        );

        // Typo'd model fails fast instead of returning a silent empty plan.
        assert!(planner
            .plan_restatement("nope", ["2026-06-01".to_string()])
            .is_err());
        // So does a restatement of nothing, which would price a rewrite at zero.
        let none = planner
            .plan_restatement("stg", Vec::<String>::new())
            .unwrap_err();
        assert!(none.to_string().contains("none were given"), "{none}");
    }

    #[test]
    fn plan_result_carries_cost_estimate() {
        let project = Project::from_models([
            model("a", "select 1 as x", &[], vec![col("x", &[])]),
            model(
                "b",
                "select x from a",
                &["a"],
                vec![col("x", &[("a", "x")])],
            ),
        ]);
        let planner = BackfillPlanner::new(project, MemoryStateBackend::default());

        // Cold start backfills both Tables -> 2 CU total.
        let r = planner.plan().unwrap();
        assert_eq!(r.cost_estimate.total, ComputeUnits::from_whole(2));
        assert_eq!(r.cost_estimate.per_model.len(), 2);

        planner.commit(&r.next_snapshot).unwrap();

        // No edits -> empty plan -> 0 CU. Planning is not itself work, so re-running
        // `plan()` never consumes budget.
        let r2 = planner.plan().unwrap();
        assert_eq!(r2.cost_estimate.total, ComputeUnits::zero());
    }

    #[test]
    fn unlimited_budget_never_rejects() {
        let project = Project::from_models([model("raw", "select 1 a", &[], vec![col("a", &[])])]);
        let planner = BackfillPlanner::new(project, MemoryStateBackend::default());
        let ok = planner
            .plan_with_budget(ProcessingBudget::Unlimited)
            .unwrap();
        assert!(ok.is_ok(), "Unlimited budget must never reject");
    }

    #[test]
    fn capped_budget_rejects_oversized_plan_but_returns_the_plan() {
        // A tight self-set cap of 1 CU, but cold start would backfill 3 Table
        // models = 3 CU. plan_with_budget must reject AND surface the plan, so
        // the UI can say "you're over by X — these are the models."
        let project = Project::from_models([
            model("a", "select 1 x", &[], vec![col("x", &[])]),
            model(
                "b",
                "select x from a",
                &["a"],
                vec![col("x", &[("a", "x")])],
            ),
            model(
                "c",
                "select x from b",
                &["b"],
                vec![col("x", &[("b", "x")])],
            ),
        ]);
        let planner = BackfillPlanner::new(project, MemoryStateBackend::default());

        let err = planner
            .plan_with_budget(ProcessingBudget::Capped(ComputeUnits::from_whole(1)))
            .unwrap()
            .unwrap_err();
        assert_eq!(err.error.estimated, ComputeUnits::from_whole(3));
        assert_eq!(err.error.cap, ComputeUnits::from_whole(1));
        assert_eq!(
            err.plan.plan.models.len(),
            3,
            "the plan itself is still returned"
        );

        // A higher cap (3 CU) just clears the same plan.
        let ok = planner
            .plan_with_budget(ProcessingBudget::Capped(ComputeUnits::from_whole(3)))
            .unwrap()
            .unwrap();
        assert_eq!(ok.cost_estimate.total, ComputeUnits::from_whole(3));
    }

    #[test]
    fn rejected_plan_has_no_commit_token() {
        // Type-system guarantee: BudgetExceededWithPlan.plan is RejectedPlan,
        // which does not carry a StateSnapshot. A caller cannot accidentally
        // commit a rejected plan's snapshot — there is none to commit.
        //
        // This test is mostly here so the contract is documented and would
        // fail to compile if someone "helpfully" added next_snapshot back.
        let project = Project::from_models([
            model("a", "select 1 x", &[], vec![col("x", &[])]),
            model(
                "b",
                "select x from a",
                &["a"],
                vec![col("x", &[("a", "x")])],
            ),
        ]);
        let planner = BackfillPlanner::new(project, MemoryStateBackend::default());
        let err = planner
            .plan_with_budget(ProcessingBudget::Capped(ComputeUnits::from_whole(1)))
            .unwrap()
            .unwrap_err();
        // RejectedPlan only exposes plan + cost_estimate.
        let _: &BackfillPlan = &err.plan.plan;
        let _: &CostEstimate = &err.plan.cost_estimate;
    }

    #[test]
    fn restatement_honors_budget_cap() {
        // The headline of CodeRabbit's second finding: an embedder that set a cap
        // must not be able to sidestep it by driving rebuilds through restatement
        // instead of plan_with_budget.
        let incr = |name: &str, deps: &[&str], cols: Vec<Column>| Model {
            materialization: Materialization::Incremental,
            ..model(name, "select 1", deps, cols)
        };
        let project = Project::from_models([
            incr("stg", &[], vec![col("a", &[])]),
            incr("mart", &["stg"], vec![col("a", &[("stg", "a")])]),
        ]);
        let planner = BackfillPlanner::new(project, MemoryStateBackend::default());

        // Default CostModel: incremental_partition = 100 mCU. Restating 5
        // partitions of stg propagates to mart -> 10 partitions total -> 1000
        // mCU = 1 CU. Cap of 0.5 CU (500 mCU) must reject.
        let parts: Vec<String> = (1..=5).map(|d| format!("2026-06-0{d}")).collect();
        let err = planner
            .plan_restatement_with_budget(
                "stg",
                parts.clone(),
                ProcessingBudget::Capped(ComputeUnits(500)),
            )
            .unwrap()
            .unwrap_err();
        assert_eq!(err.error.cap, ComputeUnits(500));
        assert!(
            err.error.estimated > ComputeUnits(500),
            "restatement estimate must exceed the cap",
        );
        // The plan itself is still surfaced so the UI can show which partitions
        // pushed past the cap.
        assert!(!err.plan.plan.models.is_empty());

        // A generous cap (5 CU) clears the same restatement.
        let ok = planner
            .plan_restatement_with_budget(
                "stg",
                parts,
                ProcessingBudget::Capped(ComputeUnits::from_whole(5)),
            )
            .unwrap()
            .unwrap();
        assert!(ok.models.contains(&"mart".to_string()));
    }

    #[test]
    fn custom_cost_model_drives_estimate_and_budget_gate() {
        // The injectable seam: a tenant on a custom cost model must see its
        // own pricing in both the cost_estimate AND the budget cap, not the
        // OSS default. Cranking table_full to 10 CU means a single-Table cold
        // start costs 10 CU and is rejected by a 5 CU cap that would have
        // cleared under the default model.
        let project = Project::from_models([model("raw", "select 1 a", &[], vec![col("a", &[])])]);
        let pricey = CostModel {
            table_full: ComputeUnits::from_whole(10),
            ..CostModel::default()
        };
        let planner =
            BackfillPlanner::new(project, MemoryStateBackend::default()).with_cost_model(pricey);

        // Sanity: the configured model is what the planner reports.
        assert_eq!(
            planner.cost_model().table_full,
            ComputeUnits::from_whole(10)
        );

        // Plan reports the inflated cost.
        let r = planner.plan().unwrap();
        assert_eq!(r.cost_estimate.total, ComputeUnits::from_whole(10));

        // A 5 CU cap that would have passed under the default rate (1 CU)
        // must now reject — proving the gate uses the injected model.
        let err = planner
            .plan_with_budget(ProcessingBudget::Capped(ComputeUnits::from_whole(5)))
            .unwrap()
            .unwrap_err();
        assert_eq!(err.error.estimated, ComputeUnits::from_whole(10));
        assert_eq!(err.error.cap, ComputeUnits::from_whole(5));
    }

    #[test]
    fn restatement_with_unlimited_budget_equals_plain_restatement() {
        // Round-trip: an unlimited cap must never alter what plan_restatement
        // would have produced — same models, same units.
        let incr = |name: &str, deps: &[&str], cols: Vec<Column>| Model {
            materialization: Materialization::Incremental,
            ..model(name, "select 1", deps, cols)
        };
        let project = Project::from_models([
            incr("stg", &[], vec![col("a", &[])]),
            incr("mart", &["stg"], vec![col("a", &[("stg", "a")])]),
        ]);
        let planner = BackfillPlanner::new(project, MemoryStateBackend::default());
        let plain = planner.plan_restatement("stg", ["p1".to_string()]).unwrap();
        let gated = planner
            .plan_restatement_with_budget("stg", ["p1".to_string()], ProcessingBudget::Unlimited)
            .unwrap()
            .unwrap();
        assert_eq!(plain.models, gated.models);
        assert_eq!(plain.unit, gated.unit);
    }

    /// A stand-in for a real proof: says which columns an edit reaches, and digests
    /// each model as its SQL.
    struct Fixed(&'static [(&'static str, &'static [&'static str])]);

    impl ColumnProof for Fixed {
        fn narrow(
            &self,
            project: &Project,
            _prior: &StateSnapshot,
            _current: &BTreeMap<String, Fingerprint>,
            _redefined: &BTreeSet<String>,
        ) -> Narrowed {
            let set = |cols: &[&str]| cols.iter().map(|c| c.to_string()).collect();
            Narrowed {
                columns: self
                    .0
                    .iter()
                    .map(|(m, c)| (m.to_string(), set(c)))
                    .collect(),
                shapes: project
                    .names()
                    .map(|n| (n.clone(), project.get(n).unwrap().sql.clone()))
                    .collect(),
                unchanged: BTreeSet::new(),
            }
        }
    }

    /// A stand-in for a proof that reads SQL: fingerprints each model by its SQL with
    /// any `--` comment taken out, and says every redefined model whose SQL is
    /// `prior`'s, so fingerprinted, is unchanged. It proves no column, so an edit
    /// counts every one.
    struct Uncommented;

    impl Uncommented {
        fn of(model: &Model) -> Fingerprint {
            let sql: String = model
                .sql
                .lines()
                .map(|l| l.split("--").next().unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" ");
            let one = Project::from_models([Model {
                sql,
                ..model.clone()
            }]);
            fingerprint_project(&one)[&model.name]
        }
    }

    impl ColumnProof for Uncommented {
        fn fingerprint(&self, project: &Project) -> BTreeMap<String, Fingerprint> {
            project
                .names()
                .map(|n| (n.clone(), Self::of(project.get(n).unwrap())))
                .collect()
        }

        fn narrow(
            &self,
            project: &Project,
            prior: &StateSnapshot,
            _current: &BTreeMap<String, Fingerprint>,
            redefined: &BTreeSet<String>,
        ) -> Narrowed {
            // A fingerprint the core wrote, of the same model: written under another
            // scheme, not edited.
            let text = fingerprint_project(project);
            Narrowed {
                unchanged: redefined
                    .iter()
                    .filter(|n| prior.fingerprints.get(*n) == text.get(*n))
                    .cloned()
                    .collect(),
                ..Narrowed::default()
            }
        }
    }

    /// `stg` (columns a and b) and a model reading each of them, with `stg`'s SQL as
    /// given.
    fn readers_of(stg: &str) -> Project {
        Project::from_models([
            model("stg", stg, &[], vec![col("a", &[]), col("b", &[])]),
            model(
                "reads_a",
                "select a from stg",
                &["stg"],
                vec![col("a", &[("stg", "a")])],
            ),
            model(
                "reads_b",
                "select b from stg",
                &["stg"],
                vec![col("b", &[("stg", "b")])],
            ),
        ])
    }

    fn planned(r: &PlanResult) -> Vec<&str> {
        r.plan.models.iter().map(String::as_str).collect()
    }

    /// A snapshot a release before 0.4.0 committed holds the core's earlier text
    /// fingerprints: a model as it was is re-keyed, not rebuilt, and from the next
    /// commit on, whitespace inside a string is an edit.
    #[test]
    fn a_snapshot_from_before_the_text_scheme_is_rekeyed_and_a_string_keeps_its_spaces() {
        let backend = MemoryStateBackend::default();
        let old = StateSnapshot {
            fingerprints: freshet_state::fingerprint_project_v1(&readers_of(
                "select 'a  b' a, 2 b",
            )),
            ..Default::default()
        };
        backend.save(&old).unwrap();
        let upgraded = BackfillPlanner::new(readers_of("select 'a  b' a,\n  2 b"), &backend)
            .plan()
            .unwrap();
        assert_eq!(planned(&upgraded), Vec::<&str>::new());
        assert_eq!(
            upgraded.next_snapshot.fingerprints,
            fingerprint_project(&readers_of("select 'a  b' a, 2 b"))
        );
        backend.save(&upgraded.next_snapshot).unwrap();

        let edited = BackfillPlanner::new(readers_of("select 'a b' a, 2 b"), &backend)
            .plan()
            .unwrap();
        assert_eq!(planned(&edited), ["stg", "reads_a", "reads_b"]);
    }

    #[test]
    fn a_column_proof_narrows_a_redefined_model_and_its_digests_are_kept() {
        let backend = MemoryStateBackend::default();
        let before = BackfillPlanner::new(readers_of("select 1 a, 2 b"), &backend)
            .with_column_proof(Fixed(&[]));
        let cold = before.plan().unwrap();
        assert_eq!(cold.next_snapshot.shapes.len(), 3, "every model's digest");
        assert_eq!(cold.next_snapshot.shapes["stg"], "select 1 a, 2 b");
        before.commit(&cold.next_snapshot).unwrap();

        // The edit reaches `b` alone: what reads only `a` does not rebuild.
        let after = readers_of("select 1 a, 3 b");
        let narrowed = BackfillPlanner::new(after.clone(), &backend)
            .with_column_proof(Fixed(&[("stg", &["b"])]))
            .plan()
            .unwrap();
        assert_eq!(planned(&narrowed), ["stg", "reads_b"]);
        assert_eq!(narrowed.next_snapshot.shapes["stg"], "select 1 a, 3 b");

        // The same edit without a proof: every column, and a snapshot with no digests.
        let every = BackfillPlanner::new(after, &backend).plan().unwrap();
        assert_eq!(planned(&every), ["stg", "reads_a", "reads_b"]);
        assert!(every.next_snapshot.shapes.is_empty());
    }

    #[test]
    fn a_column_proof_can_only_narrow() {
        let backend = MemoryStateBackend::default();
        let cold = BackfillPlanner::new(readers_of("select 1 a, 2 b"), &backend)
            .plan()
            .unwrap();
        backend.save(&cold.next_snapshot).unwrap();
        let after = readers_of("select 1 a, 3 b");

        // A redefined model the proof says nothing of counts every column.
        let silent = BackfillPlanner::new(after.clone(), &backend)
            .with_column_proof(Fixed(&[]))
            .plan()
            .unwrap();
        assert_eq!(planned(&silent), ["stg", "reads_a", "reads_b"]);

        // A model the proof names besides the redefined ones is planned too (one that
        // reads `stg` by position, say, after its columns moved), and a model the
        // project does not have is not.
        let wider = BackfillPlanner::new(after, &backend)
            .with_column_proof(Fixed(&[
                ("stg", &[]),
                ("reads_a", &["a"]),
                ("gone", &["x"]),
            ]))
            .plan()
            .unwrap();
        assert_eq!(planned(&wider), ["stg", "reads_a"]);
        assert!(!wider.next_snapshot.shapes.contains_key("gone"));
    }

    #[test]
    fn a_column_proof_chooses_the_fingerprint_and_names_what_only_it_moved() {
        let backend = MemoryStateBackend::default();
        let stg = "select 1 a, 2 b -- the first";
        let cold = BackfillPlanner::new(readers_of(stg), &backend)
            .plan()
            .unwrap();
        backend.save(&cold.next_snapshot).unwrap();

        // The core's text fingerprints are not the proof's, but each model is as the
        // state recorded it: re-keyed, nothing planned.
        let upgraded = BackfillPlanner::new(readers_of(stg), &backend)
            .with_column_proof(Uncommented)
            .plan()
            .unwrap();
        assert_eq!(planned(&upgraded), Vec::<&str>::new());
        let project = readers_of(stg);
        assert_eq!(
            upgraded.next_snapshot.fingerprints,
            Uncommented.fingerprint(&project)
        );
        assert_ne!(
            upgraded.next_snapshot.fingerprints,
            fingerprint_project(&project)
        );
        backend.save(&upgraded.next_snapshot).unwrap();

        // Taking the proof out again redefines every model, once: more, never less.
        let back = BackfillPlanner::new(readers_of(stg), &backend)
            .plan()
            .unwrap();
        assert_eq!(planned(&back), ["stg", "reads_a", "reads_b"]);

        // A comment is no edit to the proof's fingerprint; to the core's it is one.
        let commented = readers_of("select 1 a, 2 b -- the second");
        let with = BackfillPlanner::new(commented.clone(), &backend)
            .with_column_proof(Uncommented)
            .plan()
            .unwrap();
        assert_eq!(planned(&with), Vec::<&str>::new());
        let text = MemoryStateBackend::default();
        text.save(&cold.next_snapshot).unwrap();
        let without = BackfillPlanner::new(commented, &text).plan().unwrap();
        assert_eq!(planned(&without), ["stg", "reads_a", "reads_b"]);

        // An edit is one to both, and the proof proves no column of it: every column.
        let edited = BackfillPlanner::new(readers_of("select 1 a, 3 b"), &backend)
            .with_column_proof(Uncommented)
            .plan()
            .unwrap();
        assert_eq!(planned(&edited), ["stg", "reads_a", "reads_b"]);
    }

    #[test]
    fn a_model_named_unchanged_is_planned_only_when_the_proof_names_its_columns_too() {
        /// Says `stg` is unchanged, and names `columns` besides.
        struct Kept(&'static [(&'static str, &'static [&'static str])]);
        impl ColumnProof for Kept {
            fn narrow(
                &self,
                project: &Project,
                prior: &StateSnapshot,
                current: &BTreeMap<String, Fingerprint>,
                redefined: &BTreeSet<String>,
            ) -> Narrowed {
                Narrowed {
                    unchanged: BTreeSet::from(["stg".to_string()]),
                    ..Fixed(self.0).narrow(project, prior, current, redefined)
                }
            }
        }
        let backend = MemoryStateBackend::default();
        let cold = BackfillPlanner::new(readers_of("select 1 a, 2 b"), &backend)
            .plan()
            .unwrap();
        backend.save(&cold.next_snapshot).unwrap();
        let after = readers_of("select 1 a, 3 b");
        let kept = BackfillPlanner::new(after.clone(), &backend)
            .with_column_proof(Kept(&[]))
            .plan()
            .unwrap();
        assert_eq!(planned(&kept), Vec::<&str>::new());
        assert_eq!(
            kept.next_snapshot.fingerprints,
            fingerprint_project(&after),
            "re-keyed"
        );
        let named = BackfillPlanner::new(after, &backend)
            .with_column_proof(Kept(&[("stg", &["b"])]))
            .plan()
            .unwrap();
        assert_eq!(planned(&named), ["stg", "reads_b"]);
    }
}
