//! freshet-state — incremental state for the backfill planner.
//!
//! dbt Core's killer weakness is that it has *no state*: every change risks a full
//! rebuild because nothing remembers what each model looked like last time. This
//! crate is the missing memory.
//!
//! Two pieces:
//!
//! 1. **Fingerprints.** A content hash per model over its **own definition only**
//!    (SQL with the whitespace between its tokens collapsed, column names,
//!    dependency names) — deliberately *not* a Merkle roll-up of upstream hashes;
//!    see [`fingerprint_project`]. Comparing the current fingerprints to the last
//!    persisted ones tells you exactly which models were directly edited — without
//!    diffing the whole project.
//!
//! 2. **[`StateBackend`].** Where fingerprints (and, later, materialized-partition
//!    watermarks) are persisted between runs. The OSS [`FileStateBackend`] writes
//!    JSON to local disk; an embedder can keep state anywhere else by implementing
//!    the trait. Hosted state (`freshet-state-server`) is not a `StateBackend`: it
//!    stores this crate's [`StateSnapshot`] behind compare-and-swap commits and a
//!    history, which a load-and-save trait cannot express, and `freshet --state URL`
//!    and `freshet-serve --state URL` reach it through that crate's `client` module.
//!
//! A fingerprint is a frozen format: [`hash`] spells out the hash and every byte a
//! value contributes, so neither moves with the compiler that built Freshet or the
//! target it runs on. [`fingerprint_project`] hashes only a model's text, so its
//! fingerprints are the same from every build; a caller that hashes more answers for
//! what it feeds in. What it hashes changes only as a new scheme: releases before
//! 0.4.0 wrote [`fingerprint_project_v1`]'s, which [`rekeyed_from_v1`] recognises.

pub mod hash;
pub mod text;

pub use hash::FingerprintHasher;
pub use text::normalize_sql;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use freshet_core::{Model, Project};
use serde::{Deserialize, Serialize};

/// A content fingerprint of a single model's own definition (see
/// [`fingerprint_project`] for exactly what participates): a [`FingerprintHasher`]
/// hash, whose algorithm and encoding no toolchain or target changes.
pub type Fingerprint = u64;

/// The persisted snapshot of a project's state as of the last successful run.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateSnapshot {
    /// model name -> own-definition fingerprint (SQL + column shape + declared
    /// dependency names — not a roll-up of upstream fingerprints; see
    /// [`fingerprint_project`]).
    pub fingerprints: BTreeMap<String, Fingerprint>,
    /// Optional opaque watermark per model (e.g. last materialized partition).
    /// Reserved for partition-scoped backfill; unused in v0.
    #[serde(default)]
    pub watermarks: BTreeMap<String, String>,
    /// Optional opaque digest per model of its query's shape, as it was built: what a
    /// later plan proves an edit against, to count as changed only the columns the edit
    /// reaches rather than all of them. Written and read by freshet-fingerprint's
    /// `columns`; a model without one counts every column as changed when it is
    /// redefined. A writer that changes a model's fingerprint must replace its shape or
    /// drop it: a shape older than the fingerprint beside it could hide an edit. Left
    /// out when empty, so a snapshot without any serializes exactly as one did before
    /// this field existed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shapes: BTreeMap<String, String>,
}

/// The text scheme's tag, hashed first, so that no text fingerprint is ever one
/// [`fingerprint_project_v1`] wrote, untagged, for another definition.
/// freshet-fingerprint's `FingerprintScheme::TextV2` is this scheme, under this tag.
pub const TEXT_SCHEME: u8 = 3;

/// Fingerprint each model by its **own definition only** — its SQL as
/// [`normalize_sql`] writes it (whitespace between tokens collapsed, quoted text and
/// comments as written), column shape, and the names of its declared dependencies,
/// after the [`TEXT_SCHEME`] tag. Deliberately *not* a
/// Merkle roll-up of upstream fingerprints: state's job is to detect which models
/// were *directly* edited; computing the downstream blast radius (column-aware) is
/// [`freshet_core::plan_backfill`]'s job. Rolling upstream hashes in here would
/// mark every transitive downstream as "changed" and defeat column-level pruning.
pub fn fingerprint_project(project: &Project) -> BTreeMap<String, Fingerprint> {
    fingerprint_each(project, fingerprint_model)
}

/// One model's [`fingerprint_project`] fingerprint.
pub fn fingerprint_model(model: &Model) -> Fingerprint {
    let mut hasher = FingerprintHasher::new();
    hasher.write_u8(TEXT_SCHEME);
    hasher.write_str(&normalize_sql(&model.sql));
    finish(hasher, model)
}

/// The fingerprints releases before 0.4.0 wrote: no tag, and every run of whitespace
/// collapsed, inside quoted text too, so `'a  b'` and `'a b'` were one definition.
/// Kept only to recognise what those releases committed ([`rekeyed_from_v1`]).
pub fn fingerprint_project_v1(project: &Project) -> BTreeMap<String, Fingerprint> {
    fingerprint_each(project, fingerprint_model_v1)
}

/// One model's [`fingerprint_project_v1`] fingerprint: it reads that model alone.
pub fn fingerprint_model_v1(model: &Model) -> Fingerprint {
    let mut hasher = FingerprintHasher::new();
    hasher.write_str(&model.sql.split_whitespace().collect::<Vec<_>>().join(" "));
    finish(hasher, model)
}

fn fingerprint_each(
    project: &Project,
    fingerprint: impl Fn(&Model) -> Fingerprint,
) -> BTreeMap<String, Fingerprint> {
    let mut out: BTreeMap<String, Fingerprint> = BTreeMap::new();
    for name in project.names() {
        let model = project.get(name).expect("names() only yields known models");
        out.insert(name.clone(), fingerprint(model));
    }
    out
}

/// The half of a fingerprint after the SQL.
fn finish(mut hasher: FingerprintHasher, model: &Model) -> Fingerprint {
    // Column shape participates: adding/removing/renaming a column is a change
    // even if the SQL text barely moved.
    for c in &model.columns {
        hasher.write_str(&c.name);
    }
    // The set of upstreams (names only) — re-pointing a dependency is a change.
    let mut deps: Vec<&String> = model.depends_on.iter().collect();
    deps.sort();
    for up in deps {
        hasher.write_str(up);
    }
    hasher.finish()
}

/// Of `changed`, the models whose fingerprint in `previous` is the one
/// [`fingerprint_project_v1`] gives the model as it is now: committed by a release
/// before 0.4.0, and not redefined since, so re-keyed by the next commit rather than
/// rebuilt. That scheme read whitespace inside quoted text as cosmetic, so an edit
/// made before the upgrade that changed only such whitespace is missed by this one
/// plan, as that release would have missed it; once a commit writes the current
/// scheme, it is not.
pub fn rekeyed_from_v1(
    previous: &StateSnapshot,
    project: &Project,
    changed: &BTreeSet<String>,
) -> BTreeSet<String> {
    changed
        .iter()
        .filter(|name| {
            let stored = previous.fingerprints.get(*name);
            stored.is_some() && project.get(name).map(fingerprint_model_v1).as_ref() == stored
        })
        .cloned()
        .collect()
}

/// Models whose own-definition fingerprint differs from (or is absent in)
/// `previous`. These are the inputs to [`freshet_core::plan_backfill`].
pub fn changed_models(
    previous: &StateSnapshot,
    current: &BTreeMap<String, Fingerprint>,
) -> BTreeSet<String> {
    let mut changed = BTreeSet::new();
    for (name, fp) in current {
        match previous.fingerprints.get(name) {
            Some(prev) if prev == fp => {}
            _ => {
                changed.insert(name.clone());
            }
        }
    }
    changed
}

/// Where planner state is persisted between runs. Object-safe so callers can hold
/// a `Box<dyn StateBackend>` and swap the local backend for the hosted one.
pub trait StateBackend {
    /// Load the last persisted snapshot (an empty snapshot if none yet).
    fn load(&self) -> Result<StateSnapshot>;
    /// Persist a snapshot, replacing any previous one. Called *after* a backfill
    /// run succeeds, so the next run diffs against reality.
    fn save(&self, snapshot: &StateSnapshot) -> Result<()>;
}

/// Blanket impl so a shared `&backend` is itself a `StateBackend` — lets several
/// planners reuse one backend without moving or wrapping it in `Arc`.
impl<B: StateBackend + ?Sized> StateBackend for &B {
    fn load(&self) -> Result<StateSnapshot> {
        (**self).load()
    }
    fn save(&self, snapshot: &StateSnapshot) -> Result<()> {
        (**self).save(snapshot)
    }
}

/// OSS local backend: a single JSON file on disk.
pub struct FileStateBackend {
    path: PathBuf,
}

impl FileStateBackend {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }
}

impl StateBackend for FileStateBackend {
    fn load(&self) -> Result<StateSnapshot> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing state file {}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(StateSnapshot::default()),
            Err(e) => Err(e).with_context(|| format!("reading state file {}", self.path.display())),
        }
    }

    fn save(&self, snapshot: &StateSnapshot) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating state dir {}", parent.display()))?;
            }
        }
        let bytes = serde_json::to_vec_pretty(snapshot).context("serializing state")?;
        // Write-then-rename so a crash mid-write can never leave a half-written
        // (invalid-JSON) state file that would block the next planning run. The
        // temp name is unique per save (pid + process-local counter) so concurrent
        // saves through a shared backend never collide on one temp path; rename is
        // atomic, so a reader sees either the old or the complete new file.
        use std::sync::atomic::{AtomicU64, Ordering};
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .path
            .with_extension(format!("tmp.{}.{}", std::process::id(), seq));
        std::fs::write(&tmp, bytes)
            .with_context(|| format!("writing temp state file {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("replacing state file {}", self.path.display()))
    }
}

/// In-memory backend for tests and ephemeral planning.
#[derive(Default)]
pub struct MemoryStateBackend {
    inner: std::sync::Mutex<StateSnapshot>,
}

impl StateBackend for MemoryStateBackend {
    fn load(&self) -> Result<StateSnapshot> {
        Ok(self.inner.lock().unwrap().clone())
    }
    fn save(&self, snapshot: &StateSnapshot) -> Result<()> {
        *self.inner.lock().unwrap() = snapshot.clone();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freshet_core::{Column, ColumnRef, Materialization, Model};

    fn model(name: &str, sql: &str, deps: &[&str]) -> Model {
        Model {
            name: name.into(),
            sql: sql.into(),
            materialization: Materialization::Table,
            columns: vec![Column::new(
                "x",
                deps.iter().map(|d| ColumnRef::new(*d, "x")).collect(),
            )],
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn fingerprint_detects_only_direct_edits() {
        let v1 = Project::from_models([
            model("a", "select 1 as x", &[]),
            model("b", "select x from a", &["a"]),
        ]);
        let snap = StateSnapshot {
            fingerprints: fingerprint_project(&v1),
            ..Default::default()
        };

        // Edit only `a`'s SQL. `a`'s fingerprint changes; `b`'s own definition did
        // NOT, so `b` is not "changed" at the state level — propagating to `b` is
        // freshet-core's column-aware job, not the fingerprint's.
        let v2 = Project::from_models([
            model("a", "select 2 as x", &[]),
            model("b", "select x from a", &["a"]),
        ]);
        let changed = changed_models(&snap, &fingerprint_project(&v2));
        assert!(changed.contains("a"));
        assert!(
            !changed.contains("b"),
            "downstream impact is the planner's job, not state's"
        );
    }

    #[test]
    fn whitespace_only_change_is_not_a_change() {
        let v1 = Project::from_models([model("a", "select 1 as x", &[])]);
        let v2 = Project::from_models([model("a", "select   1   as x\n", &[])]);
        let fp1 = fingerprint_project(&v1);
        let fp2 = fingerprint_project(&v2);
        assert_eq!(fp1.get("a"), fp2.get("a"));
    }

    /// Whitespace inside a string is part of its value: `'a  b'` is not `'a b'`.
    #[test]
    fn whitespace_inside_a_string_is_a_change() {
        let two = Project::from_models([model("a", "select 'a  b' as x", &[])]);
        let one = Project::from_models([model("a", "select 'a b' as x", &[])]);
        assert_ne!(
            fingerprint_project(&two)["a"],
            fingerprint_project(&one)["a"]
        );
        // The scheme releases before 0.4.0 wrote read them as one definition.
        assert_eq!(
            fingerprint_project_v1(&two)["a"],
            fingerprint_project_v1(&one)["a"]
        );
    }

    /// A snapshot committed before the text scheme: a model not redefined since is
    /// re-keyed, and an edited or new one is still changed.
    #[test]
    fn a_snapshot_from_before_the_text_scheme_is_rekeyed_not_rebuilt() {
        let then = Project::from_models([
            model("a", "select 1 as x", &[]),
            model("b", "select x  from a", &["a"]),
        ]);
        let snap = StateSnapshot {
            fingerprints: fingerprint_project_v1(&then),
            ..Default::default()
        };
        let now = Project::from_models([
            model("a", "select 2 as x", &[]),
            model("b", "select x from a", &["a"]),
            model("c", "select x from b", &["b"]),
        ]);
        let changed = changed_models(&snap, &fingerprint_project(&now));
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(changed, names(&["a", "b", "c"]), "every fingerprint moved");
        assert_eq!(rekeyed_from_v1(&snap, &now, &changed), names(&["b"]));
        // A snapshot already under the text scheme re-keys nothing.
        let current = StateSnapshot {
            fingerprints: fingerprint_project(&then),
            ..Default::default()
        };
        let changed = changed_models(&current, &fingerprint_project(&now));
        assert_eq!(changed, names(&["a", "c"]));
        assert!(rekeyed_from_v1(&current, &now, &changed).is_empty());
    }

    #[test]
    fn file_backend_roundtrips() {
        let dir = std::env::temp_dir().join(format!("planner_state_test_{}", std::process::id()));
        let path = dir.join("state.json");
        let be = FileStateBackend::new(&path);
        assert_eq!(be.load().unwrap(), StateSnapshot::default());
        let mut snap = StateSnapshot::default();
        snap.fingerprints.insert("a".into(), 42);
        be.save(&snap).unwrap();
        assert_eq!(be.load().unwrap(), snap);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `shapes` is optional both ways: a state written before it existed reads, and a
    /// state without any is written exactly as one was then.
    #[test]
    fn shapes_are_optional_and_absent_when_empty() {
        let old = r#"{"fingerprints":{"a":42},"watermarks":{}}"#;
        let snap: StateSnapshot = serde_json::from_str(old).unwrap();
        assert!(snap.shapes.is_empty());
        assert_eq!(serde_json::to_string(&snap).unwrap(), old);

        let mut with = snap.clone();
        with.shapes.insert("a".into(), "0123456789abcdef".into());
        let text = serde_json::to_string(&with).unwrap();
        assert_eq!(
            text,
            r#"{"fingerprints":{"a":42},"watermarks":{},"shapes":{"a":"0123456789abcdef"}}"#
        );
        assert_eq!(serde_json::from_str::<StateSnapshot>(&text).unwrap(), with);
    }
}
