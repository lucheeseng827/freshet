//! Plan quality across lineage densities: of the models a column edit could reach
//! through `depends_on`, how many Freshet's column lineage rebuilds, and how many it
//! must.
//!
//! Speed is measured elsewhere; this measures the answer. It needs no timer and no
//! quiet machine, so it is exact and runs as an ordinary test. Three counts per edit:
//!
//! * **closure** — the edited model and everything downstream of it: what a planner
//!   without column lineage rebuilds (dbt's `state:modified+`).
//! * **truth** — the models whose output actually changes, from the generator's own
//!   [`ModelWiring`]: a column changes when the column it selects changed, and every
//!   column of a join changes when a join key (`c0`) did. Nothing here reads the SQL,
//!   so the planner's lineage is checked against something it did not derive.
//! * **planned** — what [`freshet_core::plan_backfill`] rebuilds for the edit, over
//!   the project `freshet_sql::build_project` derived from the SQL.
//!
//! `planned` must contain `truth` — a model missed is a model left stale, the one
//! error the planner exists not to make — and every model it adds beyond `truth` is
//! rebuild work the lineage could not rule out. Freshet over-approximates on purpose
//! in one place: a column covers its source's row set through the source's first
//! column, so an edit to `c0` reaches every reader, even one that selects nothing
//! derived from it. The `key` rows show what that costs.
//!
//! Every generated model reading every column of one parent — the topology the speed
//! comparisons use — is the sweep's last `fan_in = 1` point: there, a column edit
//! reaches nearly the whole closure, and column lineage has little to prune.
//!
//! The subquery points ([`subquery_points`]) give every later model one more model of
//! the previous layer to read only inside a subquery ([`crate::SubRead`]), and count a
//! fourth number:
//!
//! * **conservative** — what the plan is when a subquery proves nothing: every column
//!   it feeds (all of a model it filters, the one column of a scalar subquery) gets an
//!   empty `upstream`, "may read anything this model reads". That is what
//!   `freshet-sql` made of every subquery before it read them in their own scope, so
//!   `conservative − planned` is what that saves.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use freshet_core::{Model, Project};

use crate::export::downstream_closure;
use crate::{generate_wired, GenSpec, ModelWiring, SubKind};

/// The topology every sweep point varies the density of: 1,024 models.
pub fn sweep_topology() -> GenSpec {
    GenSpec { layers: 16, width: 64, cols: 8, seed: 0x5151_5151, ..GenSpec::default() }
}

/// The `(fan_in, reads)` points swept: one, two and four parents, and from one column
/// of each up to all a model can select.
pub fn sweep_points() -> Vec<(usize, usize)> {
    let cols = sweep_topology().cols;
    [1, 2, 4]
        .into_iter()
        .flat_map(|fan_in| [1, 2, 4, 8].into_iter().filter(move |r| r * fan_in <= cols).map(move |r| (fan_in, r)))
        .collect()
}

/// The `(fan_in, reads)` points swept again with a subquery read in every later model:
/// one, two and four parents, two columns of each, and one parent read whole.
pub fn subquery_points() -> Vec<(usize, usize)> {
    vec![(1, 2), (1, 8), (2, 2), (4, 2)]
}

/// How many layer-0 models each point edits, one at a time; the counts are summed.
pub const EDITS_PER_POINT: usize = 8;

/// Which column of an edited layer-0 model changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditKind {
    /// `c0`: the column every join is keyed on, and the one Freshet's row-set rule
    /// carries into every reader.
    Key,
    /// The last column: a plain value, which decides no row anywhere.
    Value,
}

impl EditKind {
    fn column(self, cols: usize) -> usize {
        match self {
            EditKind::Key => 0,
            EditKind::Value => cols - 1,
        }
    }
}

/// One density point and one kind of edit, summed over [`EDITS_PER_POINT`] edits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepPoint {
    pub fan_in: usize,
    pub reads: usize,
    pub edit: EditKind,
    pub closure: usize,
    pub truth: usize,
    pub planned: usize,
    /// Models in `truth` the plan left out. Anything but zero is a wrong plan.
    pub missed: usize,
    /// Whether every later model also reads a model inside a subquery.
    #[serde(default, skip_serializing_if = "is_false")]
    pub subqueries: bool,
    /// At a subquery point, what was planned with every column a subquery feeds
    /// unproven (the module docs' **conservative**).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conservative: Option<usize>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// The committed sweep: `results/quality-sweep.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sweep {
    pub topology: GenSpec,
    pub edits_per_point: usize,
    pub points: Vec<SweepPoint>,
}

/// Run every point of the sweep.
pub fn sweep() -> Result<Sweep> {
    let base = sweep_topology();
    let mut points = Vec::new();
    for (fan_in, reads) in sweep_points() {
        let spec = GenSpec { fan_in, reads: Some(reads), ..base };
        points.extend(measure(&spec, EDITS_PER_POINT)?);
    }
    for (fan_in, reads) in subquery_points() {
        let spec = GenSpec { fan_in, reads: Some(reads), subqueries: true, ..base };
        points.extend(measure(&spec, EDITS_PER_POINT)?);
    }
    Ok(Sweep { topology: base, edits_per_point: EDITS_PER_POINT, points })
}

/// Both kinds of edit at one density, over the first `edits` layer-0 models.
pub fn measure(spec: &GenSpec, edits: usize) -> Result<Vec<SweepPoint>> {
    let (g, wiring) = generate_wired(spec);
    let project = freshet_sql::build_project(&g.models, &g.sources).context("the generated project does not build")?;
    let unproven = spec.subqueries.then(|| conservative(&project, &wiring));
    let (fan_in, reads) = spec.density();
    let cols = spec.cols.max(1);
    let mut out = Vec::new();
    for edit in [EditKind::Key, EditKind::Value] {
        let column = edit.column(cols);
        let mut point = SweepPoint {
            fan_in,
            reads,
            edit,
            closure: 0,
            truth: 0,
            planned: 0,
            missed: 0,
            subqueries: spec.subqueries,
            conservative: unproven.as_ref().map(|_| 0),
        };
        for i in 0..edits.min(spec.width.max(1)) {
            let model = format!("m_0_{i}");
            let truth = truth(&wiring, &model, column);
            let changed = BTreeMap::from([(model.clone(), BTreeSet::from([format!("c{column}")]))]);
            let planned: BTreeSet<String> = freshet_core::plan_backfill(&project, &changed).models.into_iter().collect();
            let closure = downstream_closure(&project, &model);
            ensure!(planned.is_subset(&closure), "{model}: the plan reaches outside the model's own closure");
            point.closure += closure.len();
            point.truth += truth.len();
            point.planned += planned.len();
            point.missed += truth.difference(&planned).count();
            if let (Some(unproven), Some(sum)) = (&unproven, &mut point.conservative) {
                let before: BTreeSet<String> =
                    freshet_core::plan_backfill(unproven, &changed).models.into_iter().collect();
                ensure!(planned.is_subset(&before), "{model}: proving a subquery added a model to the plan");
                *sum += before.len();
            }
        }
        out.push(point);
    }
    Ok(out)
}

/// `project` as a lineage that proves nothing about a subquery derives it: every
/// column of a model a subquery filters, and a scalar subquery's own column, read
/// anything the model reads (an empty `upstream`). Its `depends_on` keeps the model
/// the subquery reads, as `freshet-sql` always found it.
pub fn conservative(project: &Project, wiring: &[ModelWiring]) -> Project {
    let models = wiring.iter().filter_map(|w| project.get(&w.name)).map(|m| {
        let mut m: Model = m.clone();
        let w = wiring.iter().find(|w| w.name == m.name).expect("every model is wired");
        if let Some(sub) = &w.sub {
            for (j, col) in m.columns.iter_mut().enumerate() {
                if sub.kind.filters() || sub.kind == (SubKind::Scalar { output: j }) {
                    col.upstream.clear();
                }
            }
        }
        m
    });
    Project::from_models(models.collect::<Vec<_>>())
}

/// The models whose output changes when `column` of `model` changes, from the
/// wiring alone: a value change reaches the columns that select it, and a change to a
/// join key changes which rows a join makes, so every column of that join.
///
/// A subquery is decided by the first parent's `c0` and the subquery model's `c0` and
/// filtered column: when one of them changes, a filter (`IN`, `EXISTS`) changes every
/// column, and a scalar subquery its own.
pub fn truth(wiring: &[ModelWiring], model: &str, column: usize) -> BTreeSet<String> {
    let mut changed: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::from([(model, BTreeSet::from([column]))]);
    // Generation order is topological: every parent comes before its readers.
    for w in wiring {
        if w.name == model || w.parents.is_empty() {
            continue;
        }
        let of = |p: usize| changed.get(w.parents[p].as_str());
        let sub_decided = w.sub.as_ref().filter(|s| {
            of(0).is_some_and(|c| c.contains(&0))
                || changed.get(s.model.as_str()).is_some_and(|c| c.contains(&0) || c.contains(&s.column))
        });
        let joined = w.parents.len() > 1 && (0..w.parents.len()).any(|p| of(p).is_some_and(|c| c.contains(&0)));
        let rows_changed = joined || sub_decided.is_some_and(|s| s.kind.filters());
        let columns: BTreeSet<usize> = (0..w.columns.len())
            .filter(|&j| {
                let (p, c) = w.columns[j];
                rows_changed
                    || of(p).is_some_and(|set| set.contains(&c))
                    || sub_decided.is_some_and(|s| s.kind == SubKind::Scalar { output: j })
            })
            .collect();
        if !columns.is_empty() {
            changed.insert(&w.name, columns);
        }
    }
    changed.into_keys().map(str::to_string).collect()
}

/// The sweep as Markdown, for BENCHMARKS.md: printed from the committed file by
/// code, never transcribed.
pub fn table(s: &Sweep) -> String {
    let t = &s.topology;
    let mut out = format!(
        "{} models ({} layers × {}, {} columns, seed {:#x}); each row sums {} edits, one layer-0 model at a time.\n\n",
        t.model_count(),
        t.layers,
        t.width,
        t.cols,
        t.seed,
        s.edits_per_point
    );
    out.push_str("| parents | columns read per parent | edited column | closure | changed (truth) | planned | planned / closure | truth / planned | missed |\n");
    out.push_str("|--:|--:|---|--:|--:|--:|--:|--:|--:|\n");
    for p in s.points.iter().filter(|p| !p.subqueries) {
        let edit = edit_label(p.edit);
        out.push_str(&format!(
            "| {} | {} | {edit} | {} | {} | {} | {} | {} | {} |\n",
            p.fan_in,
            p.reads,
            p.closure,
            p.truth,
            p.planned,
            ratio(p.planned, p.closure),
            ratio(p.truth, p.planned),
            p.missed
        ));
    }
    if s.points.iter().any(|p| p.subqueries) {
        out.push_str(
            "\nThe same topology with every later model also reading one more model of the previous layer, \
             only inside a subquery (`IN`, `EXISTS` and a correlated scalar column, in turn); **conservative** \
             is the plan when a subquery proves nothing.\n\n",
        );
        out.push_str(
            "| parents | columns read per parent | edited column | closure | changed (truth) | conservative \
             | planned | planned / conservative | truth / planned | missed |\n",
        );
        out.push_str("|--:|--:|---|--:|--:|--:|--:|--:|--:|--:|\n");
        for p in s.points.iter().filter(|p| p.subqueries) {
            let before = p.conservative.unwrap_or(p.planned);
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                p.fan_in,
                p.reads,
                edit_label(p.edit),
                p.closure,
                p.truth,
                before,
                p.planned,
                ratio(p.planned, before),
                ratio(p.truth, p.planned),
                p.missed
            ));
        }
    }
    out
}

fn edit_label(edit: EditKind) -> &'static str {
    match edit {
        EditKind::Key => "`c0` (key)",
        EditKind::Value => "last (value)",
    }
}

fn ratio(a: usize, b: usize) -> String {
    if b == 0 {
        "—".into()
    } else {
        format!("{:.2}", a as f64 / b as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wired(name: &str, parents: &[&str], columns: &[(usize, usize)]) -> ModelWiring {
        ModelWiring {
            name: name.into(),
            parents: parents.iter().map(|p| p.to_string()).collect(),
            columns: columns.to_vec(),
            sub: None,
        }
    }

    #[test]
    fn a_subquery_decides_by_the_correlation_key_and_the_column_it_filters() {
        use crate::SubRead;
        let with = |name: &str, kind, columns: &[(usize, usize)]| ModelWiring {
            sub: Some(SubRead { model: "f".into(), kind, column: 2 }),
            ..wired(name, &["a"], columns)
        };
        let wiring = [
            wired("a", &[], &[(0, 0), (0, 1), (0, 2)]),
            wired("f", &[], &[(0, 0), (0, 1), (0, 2)]),
            // Filtered by `f`: any column of `f` that decides it changes all of it.
            with("i", SubKind::In, &[(0, 1), (0, 1), (0, 1)]),
            with("x", SubKind::Exists, &[(0, 1), (0, 1), (0, 1)]),
            // c2 is the scalar subquery: (0, 0), what it correlates on.
            with("s", SubKind::Scalar { output: 2 }, &[(0, 1), (0, 1), (0, 0)]),
            // Reads s.c1 only: a change to `f` reaches s.c2, not this.
            wired("t", &["s"], &[(0, 1), (0, 1), (0, 1)]),
        ];
        let names = |s: BTreeSet<String>| s.into_iter().collect::<Vec<_>>();
        assert_eq!(names(truth(&wiring, "f", 1)), ["f"], "f.c1 decides nothing");
        assert_eq!(names(truth(&wiring, "f", 2)), ["f", "i", "s", "x"]);
        assert_eq!(names(truth(&wiring, "f", 0)), ["f", "i", "s", "x"]);
        // a.c0 is what each subquery is matched on; a.c1 is selected.
        assert_eq!(names(truth(&wiring, "a", 0)), ["a", "i", "s", "x"]);
        assert_eq!(names(truth(&wiring, "a", 1)), ["a", "i", "s", "t", "x"]);
    }

    #[test]
    fn the_truth_follows_values_and_join_keys_and_nothing_else() {
        let wiring = [
            wired("a", &[], &[(0, 0), (0, 1), (0, 2)]),
            wired("x", &[], &[(0, 0), (0, 1), (0, 2)]),
            // Selects a.c2 only: a value edit to a.c1 does not reach it.
            wired("b", &["a"], &[(0, 2), (0, 2), (0, 2)]),
            // Selects a.c1.
            wired("c", &["a"], &[(0, 1), (0, 0), (0, 0)]),
            // Joins a and x on c0, selecting only x's columns: a key edit to `a`
            // changes its rows all the same.
            wired("d", &["a", "x"], &[(1, 1), (1, 2), (1, 0)]),
            // Reads c's c1 (a.c0): reached by a key edit, through c, by value.
            wired("e", &["c"], &[(0, 1), (0, 1), (0, 1)]),
        ];
        let names = |s: BTreeSet<String>| s.into_iter().collect::<Vec<_>>();
        assert_eq!(names(truth(&wiring, "a", 1)), ["a", "c"]);
        assert_eq!(names(truth(&wiring, "a", 2)), ["a", "b"]);
        assert_eq!(names(truth(&wiring, "a", 0)), ["a", "c", "d", "e"]);
    }

    /// Pins the committed `results/quality-sweep.json` to the code. A plan that
    /// misses a model fails as unsound; one that grew fails as a regression; one that
    /// shrank fails too, so the published numbers are regenerated rather than left to
    /// understate the planner.
    #[test]
    fn the_committed_quality_sweep_is_what_the_planner_does_today() {
        let fresh = sweep().unwrap();
        for p in &fresh.points {
            assert_eq!(
                p.missed, 0,
                "UNSOUND: {} parents, {} columns each, {:?} edit: the plan leaves out {} models the edit changes",
                p.fan_in, p.reads, p.edit, p.missed
            );
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../results/quality-sweep.json");
        let regenerate = "regenerate it: cargo run -p freshet-bench --bin freshet-bench-quality > results/quality-sweep.json";
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}; {regenerate}", path.display()));
        let committed: Sweep = serde_json::from_str(&raw).unwrap();
        assert_eq!(committed.topology.model_count(), fresh.topology.model_count(), "{regenerate}");
        assert_eq!(committed.points.len(), fresh.points.len(), "the grid changed; {regenerate}");
        for (was, now) in committed.points.iter().zip(&fresh.points) {
            assert_eq!((was.fan_in, was.reads, was.edit), (now.fan_in, now.reads, now.edit), "{regenerate}");
            assert!(
                now.planned <= was.planned,
                "REGRESSION: {} parents, {} columns each, {:?} edit: {} models planned, {} before ({} needed)",
                now.fan_in, now.reads, now.edit, now.planned, was.planned, now.truth
            );
            assert_eq!(was, now, "the plan improved, or the generator changed; {regenerate}");
        }
    }
}
