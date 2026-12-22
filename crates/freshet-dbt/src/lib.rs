//! freshet-dbt — point Freshet at an existing dbt project and show what it would have
//! pruned.
//!
//! A team already running dbt gets a number about *their* project — "of the models your last
//! run built, this change needed these" — without adopting anything. Nothing here runs
//! dbt, parses Jinja beyond `ref()`/`source()`, or touches a warehouse: it reads the
//! artifacts dbt already wrote.
//!
//! * [`artifacts`] — the slice of `manifest.json` / `run_results.json` Freshet reads,
//!   tolerant of every field it does not.
//! * [`DbtProject`] — a manifest as a planner [`Project`](freshet_core::Project): edges
//!   from the manifest, column lineage from each model's SQL, model-level lineage
//!   wherever that lineage cannot be trusted.
//! * [`explain`] / [`explain_against`] — the comparison: changed models between a
//!   `--state` manifest and the current one, Freshet's plan for them, and that plan set
//!   against the last run and `state:modified+`.
//! * [`Declarations`] — what a `freshet.json` beside `dbt_project.yml` declares about
//!   functions the warehouse has that dbt did not create.
//!
//! ## The one invariant
//!
//! Over-rebuild is safe; under-rebuild is a data bug; so a report that says Freshet
//! would skip a model must be right about that model. Every doubt resolves towards
//! rebuilding — an unreadable model, a relation name two relations share, a filter on a
//! column whose source cannot be traced — and the report says which models that
//! happened to, because each one makes the saving smaller than it might really be.

pub mod artifacts;
mod diff;
mod jinja;
mod project;
mod report;

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use freshet_sql::Reading;
use serde::Deserialize;

pub use artifacts::{Manifest, RunResults};
pub use project::{materialization, DbtModel, DbtProject, Lineage, SqlBasis, UNKNOWN_COLUMNS};
pub use report::{
    explain, explain_declaring, Artifacts, Baseline, ChangedModel, ComparedOn, Comparison, ExplainReport,
    GraphFacts, LastRun, ModelLevel, Reason, Rebuild, REPORT_VERSION,
};

/// What a `freshet.json` beside a dbt project's `dbt_project.yml` declares: functions
/// the warehouse has that the manifest cannot say anything about, created outside dbt
/// (by hand, by a migration, by an extension). Each list is read beside the manifest's
/// own functions (dbt 1.11 and later), as `freshet plan` reads a `project.json`'s: a
/// column calling a volatile one is redrawn whenever its model rebuilds, and the
/// columns beside a call to a set-returning one read what it reads. Names match a call
/// by their last part, in any case.
///
/// The file is not named `project.json`, as `freshet plan`'s is, because other tools
/// put theirs at a project's root (Nx does). Its lists are `project.json`'s; a
/// `warehouse` is refused, since a dbt project's warehouse is the adapter its manifest
/// was compiled for, and so is a field this does not know, so a misspelled list is not
/// silently a project that declares nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Declarations {
    pub volatile_functions: Vec<String>,
    pub set_returning_functions: Vec<String>,
}

/// `freshet.json` as written, before [`Declarations::from_path`] checks it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclarationsFile {
    #[serde(default)]
    warehouse: Option<serde_json::Value>,
    #[serde(default)]
    volatile_functions: Vec<String>,
    #[serde(default)]
    set_returning_functions: Vec<String>,
}

impl Declarations {
    /// The file [`explain_against`] reads beside `dbt_project.yml`.
    pub const FILE: &'static str = "freshet.json";

    /// Read the declarations at `path`; `None` when there is no file. A `warehouse`, an
    /// unknown field or an empty function name is an error.
    pub fn from_path(path: &Path) -> Result<Option<Declarations>> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let file: DeclarationsFile =
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
        if file.warehouse.is_some() {
            bail!(
                "{}: a dbt project's warehouse is the adapter its manifest was compiled for \
                 (metadata.adapter_type), not `warehouse`; remove it",
                path.display()
            );
        }
        let declared = Declarations {
            volatile_functions: file.volatile_functions,
            set_returning_functions: file.set_returning_functions,
        };
        for (field, names) in [
            ("volatile_functions", &declared.volatile_functions),
            ("set_returning_functions", &declared.set_returning_functions),
        ] {
            if names.iter().any(|f| f.trim().is_empty()) {
                bail!("{}: an empty name in `{field}`: each names a function, as the SQL calls it", path.display());
            }
        }
        Ok(Some(declared))
    }

    /// `base` (how the warehouse reads names, and which functions it has built in),
    /// with these functions declared.
    pub(crate) fn reading(&self, base: Reading) -> Reading {
        base.with_volatile_functions(self.volatile_functions.iter().cloned())
            .with_set_returning_functions(self.set_returning_functions.iter().cloned())
    }
}

/// Read a dbt project's artifacts and build the report.
///
/// * `project_dir` — the dbt project root: reads `target/manifest.json` and, when it is
///   there, `target/run_results.json`. A `target` directory itself is accepted too. A
///   `freshet.json` at the root, beside `dbt_project.yml`, declares functions created
///   outside dbt ([`Declarations`]); with a `target` directory, the root is the one it
///   sits in.
/// * `state_dir` — dbt's `--state` convention: a directory holding the `manifest.json`
///   to compare against (production artifacts, the main branch's build). A path to the
///   manifest file itself is accepted too. Without it the report has graph facts and no
///   pruning number.
pub fn explain_against(project_dir: &Path, state_dir: Option<&Path>) -> Result<ExplainReport> {
    let target = target_dir(project_dir)?;
    let manifest_path = target.join("manifest.json");
    let manifest = Manifest::from_path(&manifest_path)?;

    let run_results_path = target.join("run_results.json");
    let run_results = if run_results_path.is_file() { Some(RunResults::from_path(&run_results_path)?) } else { None };

    let state_path = state_dir.map(state_manifest).transpose()?;
    let state = state_path.as_deref().map(Manifest::from_path).transpose()?;

    // `..`, not the parent: a target directory given as `.` has none.
    let root = if target == project_dir { project_dir.join("..") } else { project_dir.to_path_buf() };
    let declarations_path = root.join(Declarations::FILE);
    let declared = Declarations::from_path(&declarations_path)?;

    let artifacts = Artifacts {
        manifest: Some(manifest_path.display().to_string()),
        run_results: run_results.as_ref().map(|_| run_results_path.display().to_string()),
        state_manifest: state_path.as_ref().map(|p| p.display().to_string()),
        declarations: declared.as_ref().map(|_| declarations_path.display().to_string()),
    };
    let declared = declared.unwrap_or_default();
    Ok(explain_declaring(&manifest, state.as_ref(), run_results.as_ref(), artifacts, &declared))
}

/// The directory holding `manifest.json`: `<dir>/target`, or `<dir>` itself when it is
/// already a target directory.
fn target_dir(project_dir: &Path) -> Result<PathBuf> {
    let target = project_dir.join("target");
    if target.join("manifest.json").is_file() {
        return Ok(target);
    }
    if project_dir.join("manifest.json").is_file() {
        return Ok(project_dir.to_path_buf());
    }
    if !project_dir.is_dir() {
        bail!("{} is not a directory (expected the root of a dbt project)", project_dir.display());
    }
    bail!(
        "no dbt manifest at {} — run `dbt parse` or `dbt compile` in {} first \
         (`dbt compile` also lets Freshet read the SQL of models that use Jinja)",
        target.join("manifest.json").display(),
        project_dir.display()
    )
}

fn state_manifest(state: &Path) -> Result<PathBuf> {
    if state.is_file() {
        return Ok(state.to_path_buf());
    }
    let manifest = state.join("manifest.json");
    if manifest.is_file() {
        return Ok(manifest);
    }
    bail!(
        "no manifest.json in --state {} (dbt's --state convention: a directory holding the \
         manifest.json of the run to compare against, e.g. production artifacts)",
        state.display()
    )
}
