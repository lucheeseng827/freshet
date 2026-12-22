//! The adversarial plan corpus: what a case says, and the verdict on a planner's plan.
//!
//! Every planner's corpus test includes this file (`#[path]`), so there is one reading
//! of a case and one verdict whichever planner produced the plan. See `README.md` next
//! to it for what a case is and how to add one.
//!
//! A case's plan is judged against two lists:
//!
//! * `must` — the models whose relation differs after the edit (new rows, columns,
//!   column order or types, or a relation that did not exist). Leaving one out is the
//!   unforgivable error: the warehouse keeps a wrong table and nothing says so.
//! * `over.<planner>` — the models that planner rebuilds today without needing to, each
//!   with the reason it cannot tell. Recorded so that a plan growing is caught as a
//!   regression and a plan shrinking is written down, never silently accepted.
//!
//! So a planner's plan must be exactly `must` plus its `over`, and every way it is not
//! is named: UNSOUND (a `must` model left out), GREW (a model nothing explains),
//! IMPROVED (an `over` model no longer planned: delete it from the case), and, for a
//! planner that reports them, WARNINGS.

#![allow(dead_code)] // each planner's test uses the part it needs

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The planners a case can record an `over` for.
pub const PLANNERS: [&str; 3] = ["engine", "funnel", "dbt"];

pub struct Case {
    pub name: String,
    pub dir: PathBuf,
    /// One line: what the edit is.
    pub edit: String,
    /// Model -> why it must rebuild.
    pub must: BTreeMap<String, String>,
    /// Planner -> model -> why that planner rebuilds it anyway.
    pub over: BTreeMap<String, BTreeMap<String, String>>,
    /// `code model subject` of each warning the after-plan carries.
    pub warnings: BTreeSet<String>,
    /// What the after-plan does once the functions `project.json` declares are left
    /// out of both sides, for a case that declares some.
    pub without_declarations: Option<WithoutDeclarations>,
}

/// A case planned with neither side's function declarations, by the planners that
/// report warnings: what it warns of, and which `must` models it leaves out because of
/// what it no longer knows. The record of what a declaration is for.
pub struct WithoutDeclarations {
    /// `code model subject` of each warning.
    pub warnings: BTreeSet<String>,
    /// Model -> why the plan leaves it out, though it must rebuild.
    pub leaves_out: BTreeMap<String, String>,
}

impl Case {
    pub fn before(&self) -> PathBuf {
        self.dir.join("before")
    }

    pub fn after(&self) -> PathBuf {
        self.dir.join("after")
    }

    /// The oracle's data for one side: `seed.after.sql` for the after side when the
    /// edit changes a source's schema, `seed.sql` otherwise.
    pub fn seed(&self, after: bool) -> String {
        let own = self.dir.join("seed.after.sql");
        let path = if after && own.is_file() { own } else { self.dir.join("seed.sql") };
        read(&path)
    }
}

/// One side of a case, as a project: its models (sorted by name), its sources, and
/// the warehouse, the models' schema and the functions its `project.json` names.
pub struct Side {
    pub models: Vec<(String, String)>,
    pub sources: BTreeMap<String, Vec<String>>,
    pub warehouse: Option<String>,
    pub schema: Option<String>,
    pub volatile_functions: Vec<String>,
    pub set_returning_functions: Vec<String>,
    pub scalar_functions: Vec<String>,
}

impl Side {
    /// This side with no function declared, as a project that does not say.
    pub fn undeclared(mut self) -> Side {
        self.volatile_functions.clear();
        self.set_returning_functions.clear();
        self.scalar_functions.clear();
        self
    }

    /// Whether `project.json` declares any function.
    pub fn declares_functions(&self) -> bool {
        !(self.volatile_functions.is_empty()
            && self.set_returning_functions.is_empty()
            && self.scalar_functions.is_empty())
    }
}

/// What a planner planned for the after side.
#[derive(Default)]
pub struct Planned {
    pub models: BTreeSet<String>,
    pub warnings: BTreeSet<String>,
}

/// The workspace's `corpus/`, from any crate under its `crates/`.
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

fn reasons(value: &Value, what: &str) -> BTreeMap<String, String> {
    let Some(map) = value.as_object() else { panic!("{what} is not an object") };
    map.iter()
        .map(|(model, why)| match why.as_str() {
            Some(why) if !why.trim().is_empty() => (model.clone(), why.to_string()),
            _ => panic!("{what}.{model} needs a reason, as a non-empty string"),
        })
        .collect()
}

/// Every case, by name. A malformed case panics, naming what is wrong with it.
pub fn cases() -> Vec<Case> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root())
        .expect("reading the corpus")
        .map(|e| e.expect("a corpus entry").path())
        .filter(|p| p.join("case.json").is_file())
        .collect();
    dirs.sort();
    assert!(!dirs.is_empty(), "no case under {}", root().display());
    dirs.into_iter().map(|dir| case(&dir)).collect()
}

fn case(dir: &Path) -> Case {
    let name = dir.file_name().unwrap().to_string_lossy().into_owned();
    // It names the oracle's schemas, `corpus_<name>_after` among them: an unquoted
    // identifier, and PostgreSQL cuts one at 63 bytes.
    assert!(
        (1..=40).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "{name}: a case's name is lower-case letters, digits and `_`, at most 40 of them"
    );
    let spec: Value =
        serde_json::from_str(&read(&dir.join("case.json"))).unwrap_or_else(|e| panic!("{name}/case.json: {e}"));
    let edit = spec["edit"].as_str().unwrap_or_else(|| panic!("{name}: `edit` says what the edit is")).to_string();
    let must = reasons(&spec["must"], &format!("{name}: must"));
    let mut over = BTreeMap::new();
    if let Some(by_planner) = spec.get("over") {
        for (planner, models) in by_planner.as_object().unwrap_or_else(|| panic!("{name}: over is not an object")) {
            assert!(PLANNERS.contains(&planner.as_str()), "{name}: over.{planner}: the planners are {PLANNERS:?}");
            let models = reasons(models, &format!("{name}: over.{planner}"));
            for model in models.keys() {
                assert!(!must.contains_key(model), "{name}: {model} is in must and in over.{planner}");
            }
            over.insert(planner.clone(), models);
        }
    }
    let warnings_in = |list: Option<&Value>, what: &str| match list {
        None => BTreeSet::new(),
        Some(list) => list
            .as_array()
            .unwrap_or_else(|| panic!("{name}: {what} is a list"))
            .iter()
            .map(|w| w.as_str().unwrap_or_else(|| panic!("{name}: a warning is `code model subject`")).to_string())
            .collect(),
    };
    let warnings = warnings_in(spec.get("warnings"), "warnings");
    for side in ["before", "after"] {
        assert!(dir.join(side).is_dir(), "{name}: no {side}/ project");
    }
    assert!(dir.join("seed.sql").is_file(), "{name}: no seed.sql for the oracle");
    let declares = side(&dir.join("before")).declares_functions() || side(&dir.join("after")).declares_functions();
    let without_declarations = spec.get("without_declarations").map(|w| {
        assert!(declares, "{name}: without_declarations, but project.json declares no function");
        let what = format!("{name}: without_declarations.leaves_out");
        let leaves_out = w.get("leaves_out").map(|l| reasons(l, &what)).unwrap_or_default();
        for model in leaves_out.keys() {
            assert!(must.contains_key(model), "{what}.{model}: a model it leaves out is one that must rebuild");
        }
        WithoutDeclarations { warnings: warnings_in(w.get("warnings"), "without_declarations.warnings"), leaves_out }
    });
    Case { name, dir: dir.to_path_buf(), edit, must, over, warnings, without_declarations }
}

/// A side's models (`*.sql`, named by file stem), `sources.json` and `project.json`.
pub fn side(dir: &Path) -> Side {
    let mut models: Vec<(String, String)> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
        .map(|e| e.expect("a project entry").path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("sql"))
        .map(|p| (p.file_stem().unwrap().to_string_lossy().into_owned(), read(&p)))
        .collect();
    models.sort();
    let sources_path = dir.join("sources.json");
    let sources = if sources_path.is_file() {
        serde_json::from_str(&read(&sources_path)).unwrap_or_else(|e| panic!("{}: {e}", sources_path.display()))
    } else {
        BTreeMap::new()
    };
    let settings_path = dir.join("project.json");
    let settings: Value = if settings_path.is_file() {
        serde_json::from_str(&read(&settings_path)).unwrap_or_else(|e| panic!("{}: {e}", settings_path.display()))
    } else {
        Value::Null
    };
    let functions = |field: &str| -> Vec<String> {
        settings[field].as_array().into_iter().flatten().map(|f| f.as_str().expect("a function name").into()).collect()
    };
    Side {
        models,
        sources,
        warehouse: settings["warehouse"].as_str().map(str::to_string),
        schema: settings["schema"].as_str().map(str::to_string),
        volatile_functions: functions("volatile_functions"),
        set_returning_functions: functions("set_returning_functions"),
        scalar_functions: functions("scalar_functions"),
    }
}

/// `code model subject`, the form a case lists its warnings in: the subject is an
/// `undeclared_table`'s table, an `unknown_function`'s function.
pub fn warning(code: &str, model: &str, subject: &str) -> String {
    format!("{code} {model} {subject}")
}

/// A plan's warnings, as a case lists them, from the wire's `warnings`.
pub fn warnings_of(plan: &Value) -> BTreeSet<String> {
    let field = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    plan["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| {
            let subject = if field(w, "table").is_empty() { field(w, "function") } else { field(w, "table") };
            warning(&field(w, "code"), &field(w, "model"), &subject)
        })
        .collect()
}

/// What is wrong with `planned`, a plan of `case` with no function declared; empty
/// when nothing is, or when the case records nothing for it.
pub fn judge_undeclared(case: &Case, planner: &str, planned: &Planned) -> Vec<String> {
    let Some(without) = &case.without_declarations else { return Vec::new() };
    let mut wrong = Vec::new();
    let left_out: BTreeSet<&String> = case.must.keys().filter(|m| !planned.models.contains(*m)).collect();
    let recorded: BTreeSet<&String> = without.leaves_out.keys().collect();
    if left_out != recorded {
        wrong.push(format!(
            "UNDECLARED {planner} {}: with no function declared, the plan leaves out {left_out:?}; the case \
             records {recorded:?}",
            case.name
        ));
    }
    if planned.warnings != without.warnings {
        wrong.push(format!(
            "UNDECLARED {planner} {}: with no function declared, the plan warns {:?}; the case lists {:?}",
            case.name, planned.warnings, without.warnings
        ));
    }
    wrong
}

/// Plan every case that records `without_declarations` with `plan`, given the case
/// and whether to leave its declarations out, and judge it. Fails with every problem.
pub fn run_undeclared(planner: &str, mut plan: impl FnMut(&Case) -> Planned) {
    let mut wrong = Vec::new();
    let mut checked = 0;
    for case in cases().into_iter().filter(|c| c.without_declarations.is_some()) {
        checked += 1;
        wrong.extend(judge_undeclared(&case, planner, &plan(&case)));
    }
    assert!(checked > 0, "no case records without_declarations");
    assert!(wrong.is_empty(), "the {planner} corpus without declarations failed:\n  {}", wrong.join("\n  "));
}

/// What is wrong with `planned` for `case`, one line per problem; empty when nothing is.
pub fn judge(case: &Case, planner: &str, planned: &Planned, warnings: bool) -> Vec<String> {
    let none = BTreeMap::new();
    let over = case.over.get(planner).unwrap_or(&none);
    let mut wrong = Vec::new();
    for (model, why) in &case.must {
        if !planned.models.contains(model) {
            wrong.push(format!("UNSOUND {planner} {}: {model} is not rebuilt, and must be: {why}", case.name));
        }
    }
    // A plan that misses a model is no improvement on whatever else it left out.
    let unsound = !wrong.is_empty();
    for model in &planned.models {
        if !case.must.contains_key(model) && !over.contains_key(model) {
            wrong.push(format!(
                "GREW {planner} {}: {model} is rebuilt and nothing in the case says why. If the planner \
                 should, add it to over.{planner} with the reason",
                case.name
            ));
        }
    }
    for model in over.keys() {
        if !unsound && !planned.models.contains(model) {
            wrong.push(format!(
                "IMPROVED {planner} {}: {model} is no longer rebuilt. Delete it from over.{planner}, so a \
                 plan that grows back is caught",
                case.name
            ));
        }
    }
    if warnings && planned.warnings != case.warnings {
        wrong.push(format!(
            "WARNINGS {planner} {}: the plan warns {:?}; the case lists {:?}",
            case.name, planned.warnings, case.warnings
        ));
    }
    wrong
}

/// Plan every case with `plan` and judge it. Prints one line per case — what must
/// rebuild and what else the planner rebuilds — then fails with every problem at once.
pub fn run(planner: &str, warnings: bool, mut plan: impl FnMut(&Case) -> Planned) {
    let mut wrong = Vec::new();
    let mut table = String::new();
    let (mut needed, mut extra) = (0, 0);
    for case in cases() {
        let planned = plan(&case);
        let over: Vec<&String> = planned.models.iter().filter(|m| !case.must.contains_key(*m)).collect();
        needed += case.must.len();
        extra += over.len();
        let _ = writeln!(table, "{:<36} must {:>2}  over {:>2}  {:?}", case.name, case.must.len(), over.len(), over);
        wrong.extend(judge(&case, planner, &planned, warnings));
    }
    eprintln!("{planner}: {needed} rebuilds needed, {extra} more planned\n{table}");
    assert!(wrong.is_empty(), "the {planner} corpus failed:\n  {}", wrong.join("\n  "));
}
