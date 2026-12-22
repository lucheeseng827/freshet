//! The plan contract and the files a project keeps, frozen: every field each can
//! carry and its type, recorded in a lock that only a new version may grow.
//!
//! `planner-embed` (a plan request and its response), `freshet-move` (a rendered
//! move) and the files kept beside a project (`state.json`, `costs.json`,
//! `project.json`) are read by programs that do not ship with this build:
//! dagron-state, the Python and browser bindings, an older or a newer Freshet. Each
//! one's shape is recorded in `tests/contract/<name>-<n>.lock`, one line per JSON
//! path: its type, or, where an enum or a constant decides the value, the value.
//!
//! The test builds a value of every type with every field filled, by struct literals
//! with no `..`, so a field added to a type fails to compile here until it is filled
//! in; and lists each enum's variants through [`every!`], whose `match` has no
//! wildcard, so a variant added fails to compile until it is listed. The value's
//! shape must then be the newest lock's, and every lock must hold each line of the
//! one before it: a version may add a field or a variant, never remove, rename or
//! retype one. For the two contracts, the newest lock is the version the crate
//! speaks (`WIRE_CONTRACT_VERSION`, `MOVE_CONTRACT_VERSION`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use freshet_embed::measured::{Costs, ModelRuns};
use freshet_embed::*;
use freshet_incremental::{
    EdgePolicy, Grain, IncrementalConfig, ModelPartitionConfig, PartitionType, ReplaceSpec, ReplaceStrategy,
};
use freshet_state::StateSnapshot;
use serde_json::Value;

/// A string whose content is free: the lock records its type, `string`. Any other
/// string in a value here is an enum's or a constant's, and the lock records it.
const FREE: &str = "@";

fn free() -> String {
    FREE.to_string()
}

/// A map of one entry per value, under keys the lock records as `{}`.
fn keyed<T>(values: impl IntoIterator<Item = T>) -> BTreeMap<String, T> {
    values.into_iter().enumerate().map(|(i, v)| (format!("{FREE}{i}"), v)).collect()
}

/// Every variant of an enum: one `pattern => value` pair each, matched with no
/// wildcard, so a variant that is not listed fails to compile.
macro_rules! every {
    ($ty:ty: $($pat:pat => $make:expr),+ $(,)?) => {{
        fn exhaustive(v: &$ty) {
            match v {
                $($pat => {})+
            }
        }
        let all: Vec<$ty> = vec![$($make),+];
        all.iter().for_each(exhaustive);
        all
    }};
}

/// The `i`th value of `all`, round and round: lists of different lengths spread
/// over one list of models, so that each variant appears at least once.
fn pick<T: Clone>(all: &[T], i: usize) -> T {
    all[i % all.len()].clone()
}

// ---------------------------------------------------------------------------
// planner-embed: the request and the response
// ---------------------------------------------------------------------------

fn state() -> StateSnapshot {
    StateSnapshot { fingerprints: keyed([1]), watermarks: keyed([free()]), shapes: keyed([free()]) }
}

fn costs() -> Costs {
    Costs { unit: free(), models: keyed([ModelRuns { full: vec![1.5], partition: vec![1.5] }]) }
}

fn request() -> PlanRequest {
    let grains = every!(Grain:
        Grain::Hour => Grain::Hour,
        Grain::Day => Grain::Day,
        Grain::Week => Grain::Week,
        Grain::Month => Grain::Month,
        Grain::Integer { .. } => Grain::Integer { step: 1 },
    );
    let strategies = every!(ReplaceStrategy:
        ReplaceStrategy::InsertOverwrite => ReplaceStrategy::InsertOverwrite,
        ReplaceStrategy::DeleteInsert => ReplaceStrategy::DeleteInsert,
        ReplaceStrategy::Merge => ReplaceStrategy::Merge,
        ReplaceStrategy::ReplaceWhere => ReplaceStrategy::ReplaceWhere,
        ReplaceStrategy::FullRefresh => ReplaceStrategy::FullRefresh,
    );
    let types = every!(PartitionType:
        PartitionType::String => PartitionType::String,
        PartitionType::Date => PartitionType::Date,
        PartitionType::Int => PartitionType::Int,
    );
    let n = grains.len().max(strategies.len()).max(types.len());
    let models = (0..n).map(|i| ModelPartitionConfig {
        grain: Some(pick(&grains, i)),
        edges: keyed([EdgePolicy { window: 1 }]),
        replace: Some(ReplaceSpec {
            strategy: Some(pick(&strategies, i)),
            partition_column: Some(free()),
            unique_key: vec![free()],
            partition_type: Some(pick(&types, i)),
        }),
    });
    PlanRequest {
        models: vec![WireModel { name: free(), sql: free(), materialization: Some(free()) }],
        sources: keyed([vec![free()]]),
        prior_state: Some(state()),
        restate: Some(Restate { model: free(), partitions: vec![free()] }),
        include_cost: true,
        include_queue: true,
        incremental: IncrementalConfig { models: keyed(models) },
        budget_millicu: Some(1),
        render: Some(RenderRequest { dialect: free(), schema: Some(free()), recreate: vec![free()] }),
        strict_refs: true,
        costs: Some(costs()),
        warehouse: Some(free()),
        schema: Some(free()),
        volatile_functions: vec![free()],
        set_returning_functions: vec![free()],
        scalar_functions: vec![free()],
    }
}

fn project() -> ProjectSettings {
    ProjectSettings {
        warehouse: Some(free()),
        schema: Some(free()),
        volatile_functions: vec![free()],
        set_returning_functions: vec![free()],
        scalar_functions: vec![free()],
    }
}

fn response() -> PlanResponse {
    let reasons = every!(WireReason:
        WireReason::DirectlyChanged => WireReason::DirectlyChanged,
        WireReason::Downstream { .. } => WireReason::Downstream { because_of: free(), via_columns: vec![free()] },
    );
    let units = every!(WireUnit:
        WireUnit::FullModel => WireUnit::FullModel,
        WireUnit::Partitions(_) => WireUnit::Partitions(vec![free()]),
    );
    let strategies = every!(WireReplaceStrategy:
        WireReplaceStrategy::InsertOverwrite => WireReplaceStrategy::InsertOverwrite,
        WireReplaceStrategy::DeleteInsert => WireReplaceStrategy::DeleteInsert,
        WireReplaceStrategy::Merge => WireReplaceStrategy::Merge,
        WireReplaceStrategy::ReplaceWhere => WireReplaceStrategy::ReplaceWhere,
        WireReplaceStrategy::FullRefresh => WireReplaceStrategy::FullRefresh,
    );
    let targets = every!(WireReplaceTarget:
        WireReplaceTarget::Whole => WireReplaceTarget::Whole,
        WireReplaceTarget::Partitions(_) => WireReplaceTarget::Partitions(vec![free()]),
    );
    let widenings = every!(WireWidening:
        WireWidening::NotIncremental { .. } => WireWidening::NotIncremental { materialization: free() },
        WireWidening::WholeModelInPlan => WireWidening::WholeModelInPlan,
        WireWidening::NoPartitionColumn { .. } =>
            WireWidening::NoPartitionColumn { declared: WireReplaceStrategy::InsertOverwrite },
        WireWidening::NoUniqueKey => WireWidening::NoUniqueKey,
    );
    // `declared` carries a strategy: one widening per strategy, so each is recorded there.
    let widenings: Vec<WireWidening> = widenings
        .into_iter()
        .flat_map(|w| match w {
            WireWidening::NoPartitionColumn { .. } => {
                strategies.iter().map(|&declared| WireWidening::NoPartitionColumn { declared }).collect()
            }
            other => vec![other],
        })
        .collect();
    let bases = every!(WireCostBasis:
        WireCostBasis::TableFull => WireCostBasis::TableFull,
        WireCostBasis::ViewFull => WireCostBasis::ViewFull,
        WireCostBasis::IncrementalFull => WireCostBasis::IncrementalFull,
        WireCostBasis::IncrementalPartitions { .. } => WireCostBasis::IncrementalPartitions { count: 1 },
        WireCostBasis::UnknownModel => WireCostBasis::UnknownModel,
    );
    let sources = every!(WireMeasuredSource:
        WireMeasuredSource::Measured => WireMeasuredSource::Measured,
        WireMeasuredSource::Extrapolated => WireMeasuredSource::Extrapolated,
    );
    let n = [reasons.len(), units.len(), strategies.len(), targets.len(), widenings.len()].into_iter().max().unwrap();
    let models = (0..n)
        .map(|i| WirePlanModel {
            name: free(),
            reason: pick(&reasons, i),
            unit: pick(&units, i),
            depends_on: vec![free()],
            replace: Some(WireReplace {
                strategy: pick(&strategies, i),
                partition_column: Some(free()),
                unique_key: vec![free()],
                target: pick(&targets, i),
                widened: Some(pick(&widenings, i)),
            }),
            sql: Some(WireSql { dialect: free(), statements: vec![free()], atomic: true }),
            changed_columns: vec![free()],
            owed: true,
        })
        .collect();
    PlanResponse {
        models,
        next_state: Some(state()),
        error: Some(WireError { code: free(), message: free() }),
        cost: Some(WireCost {
            total_millicu: 1,
            per_model: bases
                .iter()
                .map(|basis| WireModelCost { model: free(), millicu: 1, basis: basis.clone() })
                .collect(),
            unpruned_millicu: 1,
            measured: Some(WireMeasured {
                unit: free(),
                total: 1.5,
                measured: 1.5,
                per_cu: 1.5,
                unpruned: 1.5,
                avoided: 1.5,
                per_model: sources
                    .iter()
                    .map(|&source| WireModelMeasured { model: free(), value: 1.5, source })
                    .collect(),
            }),
        }),
        queue: Some(WireQueue {
            items: vec![WireWorkItem {
                seq: 1,
                model: free(),
                partition: Some(free()),
                depends_on: vec![free()],
                millicu: 1,
                wave: 1,
            }],
            waves: vec![vec![1]],
        }),
        headroom: Some(WireHeadroom { cap_millicu: 1, used_millicu: 1, remaining_millicu: 1, exceeded: true }),
        cold: true,
        // Every kind's fields at once: `undeclared_table`'s table and candidates, and
        // `unknown_function`'s function (left out when empty).
        warnings: vec![WireWarning {
            code: free(),
            message: free(),
            model: free(),
            table: free(),
            candidates: vec![free()],
            function: free(),
        }],
    }
}

// ---------------------------------------------------------------------------
// freshet-move: a rendered move
// ---------------------------------------------------------------------------

fn rendered_move() -> WireMove {
    let step = || WireStep { engine: FREE, statements: vec![free()], atomic: true };
    // `partition`, `schema` and `predicate` are written even when there is none, so
    // one unit has each and one does not: the lock records that `null` is an answer.
    let unit = |partition: Option<WirePartition>, schema: Option<String>, predicate: Option<String>| WireMoveUnit {
        model: free(),
        partition,
        location: free(),
        unload: step(),
        load: step(),
        parity: WireParity {
            source: WireParitySide {
                engine: FREE,
                schema: schema.clone(),
                table: free(),
                relation: free(),
                predicate: predicate.clone(),
            },
            target: WireParitySide { engine: FREE, schema, table: free(), relation: free(), predicate },
        },
    };
    WireMove {
        // The one field whose value is the version: recorded as a string, so the next
        // version's lock can hold this line. That the crate speaks the newest lock's
        // version is `check`'s first assertion.
        contract: FREE,
        from: free(),
        to: free(),
        stage: free(),
        units: vec![
            unit(Some(WirePartition { column: free(), key: free(), partition_type: FREE }), Some(free()), Some(free())),
            unit(None, None, None),
        ],
        not_moved: vec![WireNotMoved { model: free(), reason: free() }],
    }
}

// ---------------------------------------------------------------------------
// Shapes and locks
// ---------------------------------------------------------------------------

/// One line per path in `v`: its type, or the value an enum or a constant gave it.
fn shape(path: &str, v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Null => {
            out.insert(format!("{path} null"));
        }
        Value::Bool(_) => {
            out.insert(format!("{path} boolean"));
        }
        Value::Number(n) => {
            out.insert(format!("{path} {}", if n.is_f64() { "number" } else { "integer" }));
        }
        Value::String(s) if s == FREE => {
            out.insert(format!("{path} string"));
        }
        Value::String(s) => {
            out.insert(format!("{path} {s:?}"));
        }
        Value::Array(items) => {
            assert!(!items.is_empty(), "`{path}` is an empty list, which records nothing of its items");
            for item in items {
                shape(&format!("{path}[]"), item, out);
            }
        }
        Value::Object(map) if map.is_empty() => {
            out.insert(format!("{path} object"));
        }
        Value::Object(map) => {
            for (key, item) in map {
                let step = if key.starts_with(FREE) { "{}".to_string() } else { format!(".{key}") };
                shape(&format!("{path}{step}"), item, out);
            }
        }
    }
}

fn shape_of(root: &str, value: &impl serde::Serialize) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    shape(root, &serde_json::to_value(value).expect("serializes"), &mut out);
    out
}

/// The locks of `family`, oldest first: `(n, lines)` for each `<family>-<n>.lock`.
fn locks(family: &str) -> Vec<(u32, BTreeSet<String>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/contract");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("tests/contract exists") {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Some(n) = name.strip_prefix(&format!("{family}-")).and_then(|r| r.strip_suffix(".lock")) else { continue };
        let Ok(n) = n.parse::<u32>() else { continue };
        let text = std::fs::read_to_string(dir.join(&name)).unwrap();
        let lines = text.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect();
        found.push((n, lines));
    }
    found.sort_by_key(|(n, _)| *n);
    found
}

/// The version a contract string names: `planner-embed/8` is 8.
fn version_of(contract: &str) -> u32 {
    contract.rsplit('/').next().and_then(|n| n.parse().ok()).expect("a contract names its version after `/`")
}

/// `shape` is the newest lock of `family`, which is version `speaks` when given, and
/// each lock holds every line of the one before it.
fn check(family: &str, speaks: Option<u32>, shape: &BTreeSet<String>) {
    let locks = locks(family);
    let render = |lines: &BTreeSet<String>| lines.iter().map(|l| format!("{l}\n")).collect::<String>();
    let Some((newest, locked)) = locks.last() else {
        panic!("no tests/contract/{family}-<n>.lock; what this build writes:\n{}", render(shape));
    };
    if let Some(speaks) = speaks {
        assert_eq!(
            *newest, speaks,
            "the crate speaks {family}/{speaks}, and the newest lock is {family}-{newest}.lock: a new version \
             adds its own lock, holding every line of the one before"
        );
    }
    if locked != shape {
        let gone: Vec<_> = locked.difference(shape).collect();
        let new: Vec<_> = shape.difference(locked).collect();
        panic!(
            "{family}-{newest}.lock no longer matches what this build writes.\n\
             gone: {gone:#?}\nnew: {new:#?}\n\
             A frozen shape changes only as a new version: bump it, add {family}-{}.lock with every line \
             of {family}-{newest}.lock and the new ones, and update the consumers in the same commit. A \
             version never removes, renames or retypes a field.\n\nwhat this build writes:\n{}",
            newest + 1,
            render(shape)
        );
    }
    for pair in locks.windows(2) {
        let ((older, before), (newer, after)) = (&pair[0], &pair[1]);
        let dropped: Vec<_> = before.difference(after).collect();
        assert!(dropped.is_empty(), "{family}-{newer}.lock drops lines {family}-{older}.lock has: {dropped:#?}");
    }
}

#[test]
fn the_plan_contract_is_its_lock() {
    let mut shape = shape_of("request", &request());
    shape.extend(shape_of("response", &response()));
    check("planner-embed", Some(version_of(WIRE_CONTRACT_VERSION)), &shape);
}

#[test]
fn the_move_contract_is_its_lock() {
    check("freshet-move", Some(version_of(MOVE_CONTRACT_VERSION)), &shape_of("move", &rendered_move()));
}

#[test]
fn the_project_files_are_their_locks() {
    check("state", None, &shape_of("state", &state()));
    check("costs", None, &shape_of("costs", &costs()));
    check("project", None, &shape_of("project", &project()));
}

/// What the request's lock records is what [`PlanRequest`] reads: written out, read
/// back and written again, it is the same, so no field is written in a form the
/// reader would refuse or drop. And so for the files.
#[test]
fn what_is_recorded_is_what_is_read() {
    fn round_trip<T: serde::Serialize + serde::de::DeserializeOwned>(what: &str, value: &T) {
        let written = serde_json::to_value(value).unwrap();
        let read: T =
            serde_json::from_value(written.clone()).unwrap_or_else(|e| panic!("{what} does not read back: {e}"));
        assert_eq!(serde_json::to_value(&read).unwrap(), written, "{what} reads back as something else");
    }
    round_trip("the request", &request());
    round_trip("state.json", &state());
    round_trip("costs.json", &costs());
    round_trip("project.json", &project());
}
