//! freshet-fingerprint — AST-canonical fingerprinting for the v2 planner.
//!
//! The planner core's [`freshet_state::fingerprint_project`] hashes each model's own
//! definition: **SQL text with the whitespace between its tokens collapsed** +
//! column-name shape + sorted dependency names. That is correct and cheap, but a purely *textual* normalization
//! re-fingerprints a model on cosmetic edits (re-indentation, a comment, lower- vs
//! upper-case keywords, a redundant paren), triggering a needless rebuild.
//!
//! This crate closes the planner core's TODO 6: it canonicalizes the SQL by **parsing it and
//! re-`Display`ing the AST** (via the same `sqlparser` freshet-sql pins), so two
//! cosmetically-different-but-semantically-identical definitions hash the same, while
//! any real change still flips the hash.
//!
//! ## Drop-in, state-compatible
//!
//! [`AstFingerprinter::fingerprint_project`] has the **same signature and return type**
//! as freshet-state's free function (`BTreeMap<String, Fingerprint>` where
//! `Fingerprint == u64`), so swapping the call site is the whole integration. The
//! on-disk [`StateSnapshot`](freshet_state::StateSnapshot) JSON shape is unchanged.
//!
//! ## Safety: only erase *provably inert* differences
//!
//! Under-detection (two genuinely different models sharing a `u64`) is a **silent data
//! bug** — the planner would skip a needed rebuild. So canonicalization erases ONLY
//! what is provably inert — whitespace, comments, keyword case, trailing semicolons,
//! and (from [`FingerprintScheme::AstV2`]) redundant parentheses — and **preserves**
//! identifier case/quoting, projection / `GROUP BY` / `ORDER BY` order, commutative
//! operand order, literals, grouping, and the `FROM`/`JOIN` graph. No operand
//! reordering, no identifier folding. SQL that fails to parse — or isn't a single
//! statement — falls back to the [`FingerprintScheme::TextV2`] path, which is
//! byte-for-byte freshet-state's fingerprint.
//!
//! ## AstV2: the tree, not its spelling
//!
//! [`FingerprintScheme::AstV1`] hashes the re-`Display`ed AST. That erases layout but
//! not parentheses: `sqlparser` keeps a redundant `(a)` as an `Expr::Nested` node and
//! prints it back, so wrapping a column in parens rebuilt the model. AstV2 hashes the
//! AST's *structure* (its `Debug` form, which `sqlparser` 0.52 gives no positions to)
//! with every `Nested` node replaced by its contents. That is exactly right, not merely
//! convenient: once parsed, grouping is encoded by the tree's shape — `(a+b)*c` and
//! `a+(b*c)` are different trees — so a parenthesis node carries no information of its
//! own. Stripping it from the *printed* text would be wrong (`a + b * c` would then be
//! the spelling of both), which is why AstV2 hashes the tree.
//!
//! ## AstV3: the same tree, in bytes Freshet spells
//!
//! AstV2's one input Freshet does not spell is `Debug`'s output, and from `sqlparser`
//! 0.53 that output holds each identifier's position. [`FingerprintScheme::AstV3`]
//! writes the same tree, folded and without redundant parentheses, in an encoding of
//! this crate's own (`encode`): each enum value its variant's name as text, then its
//! fields; lists length-prefixed; strings ending in `0xff`. Two queries share an AstV3
//! value exactly when they share an AstV2 one (`tests/ast_v3.rs`), and the names are
//! the encoding's, so a parser release that renames or repositions moves no value. It
//! is the default from 0.5. [`reconcile`] re-keys the AstV2 values 0.4 committed, trying
//! AstV2 under the project's folding first, so the first plan after the upgrade parses
//! each model once more and rebuilds nothing.
//!
//! ## Upgrading costs nothing: reconcile, don't rebuild
//!
//! A new scheme changes every fingerprint, which read naively is "every model
//! changed". [`reconcile`] instead checks a stored fingerprint that does not match
//! against what each *older* scheme would produce for the model today: a match means
//! the definition is unchanged and only the spelling of its hash moved, so the model
//! is re-keyed, not rebuilt. A genuine edit matches under no scheme. The only cost of
//! trying several schemes is a cross-scheme hash collision, which the scheme tag in
//! each preimage makes a 2⁻⁶⁴ event.
//!
//! A [`FingerprintScheme`] tag is folded into the hash preimage *first*, so a `Text`
//! hash and an `AstV1` hash of the same bytes can never collide — which is also what
//! makes [`reconcile`]'s comparison across schemes safe to do at all.
//!
//! ## Frozen
//!
//! Every value this crate writes is a [`FingerprintHasher`] hash over bytes it spells
//! itself, so neither the hash nor the encoding moves with the compiler that built
//! Freshet or the target it runs on. `tests/frozen` pins each scheme's values and the
//! shape digest's: a vector never changes, and what a fingerprint hashes changes only
//! as a new scheme, which [`reconcile`] re-keys. One input is not Freshet's own, so
//! [`FingerprintScheme::AstV2`], which is now only read to re-key, is watched rather
//! than guaranteed: it hashes
//! `sqlparser`'s tree as its derived `Debug` prints it, with `sqlparser` pinned to one
//! release, and Rust does not promise to keep that output. The vectors catch a parser
//! or a compiler that prints one of their trees differently, on the builds that run
//! them; a change to a tree they do not hold would pass them.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(feature = "ast")]
pub mod columns;
#[cfg(feature = "ast")]
mod encode;
pub mod renames;
#[cfg(feature = "ast")]
pub mod sqlscan;

pub use freshet_state::normalize_sql;
pub use renames::{follow_renames, Renames};

use freshet_core::{Model, Project};
use freshet_state::{Fingerprint, FingerprintHasher, StateSnapshot}; // Fingerprint == u64; reused, never redefined.

/// Which algorithm produced a given model's fingerprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FingerprintScheme {
    /// SQL text with every run of whitespace collapsed, inside quoted text too, so
    /// `'a  b'` and `'a b'` hash alike: what the AST schemes fell back to before 0.4.0
    /// for SQL that fails to parse (or isn't a single statement), with
    /// `freshet_state::fingerprint_project_v1`'s normalization. Kept to recognise
    /// those fingerprints; nothing writes it now.
    Text = 0,
    /// AST-canonical: hash of the re-`Display`ed `sqlparser` AST. Erases layout,
    /// comments and keyword case; keeps redundant parentheses.
    AstV1 = 1,
    /// AST-structural: hash of the parsed tree with redundant parentheses removed, as
    /// its derived `Debug` prints it. What Freshet wrote from 0.2 to 0.4; [`reconcile`]
    /// re-keys it to [`FingerprintScheme::AstV3`]. See the crate docs for why this is the
    /// tree and not its text.
    AstV2 = 2,
    /// SQL text with only the whitespace between its tokens collapsed
    /// ([`normalize_sql`]): quoted text and comments are kept as written. What
    /// [`AstFingerprinter::new`] falls back to for SQL that fails to parse, and
    /// byte for byte `freshet_state::fingerprint_project`, whose tag it shares.
    TextV2 = 3,
    /// AST-encoded: the parsed query, folded and without redundant parentheses as
    /// AstV2's, written in bytes this crate spells rather than as `Debug` prints it
    /// (`encode`'s module docs). The default from 0.5. Two queries share an AstV3 value
    /// exactly when they share an AstV2 one, and the value holds across parser releases
    /// that print the tree differently. SQL that does not parse into one query, or holds
    /// a construct the encoding refuses, falls back to [`FingerprintScheme::TextV2`].
    AstV3 = 4,
}

// The core's text fingerprint and this crate's TextV2 are one scheme, under one tag.
const _: () = assert!(FingerprintScheme::TextV2 as u8 == freshet_state::TEXT_SCHEME);

/// A model's fingerprint plus the scheme that produced it. Only `fingerprint` ever
/// reaches the state file; `scheme` drives the one-time reconcile and observability
/// ("how many models are still on the text fallback?").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelFingerprint {
    pub fingerprint: Fingerprint,
    pub scheme: FingerprintScheme,
}

/// Result of fingerprinting a whole project. Never escapes into the state format —
/// [`into_state_map`](Self::into_state_map) yields exactly the
/// `BTreeMap<String, Fingerprint>` the state layer expects.
#[derive(Clone, Debug, Default)]
pub struct AstFingerprintReport {
    pub per_model: BTreeMap<String, ModelFingerprint>,
}

impl AstFingerprintReport {
    /// The drop-in value for `freshet_state::fingerprint_project`'s return: scheme
    /// tags dropped, only the `u64`s remain.
    pub fn into_state_map(self) -> BTreeMap<String, Fingerprint> {
        self.per_model.into_iter().map(|(k, v)| (k, v.fingerprint)).collect()
    }

    /// Models that fell back to a text scheme (parser rejected their SQL) — for a
    /// CLI `--explain` / daemon metric. Empty in the happy path.
    pub fn text_fallbacks(&self) -> impl Iterator<Item = &String> {
        self.per_model
            .iter()
            .filter(|(_, v)| matches!(v.scheme, FingerprintScheme::Text | FingerprintScheme::TextV2))
            .map(|(k, _)| k)
    }
}

/// Stateless AST-canonical fingerprinter.
#[derive(Clone, Debug)]
pub struct AstFingerprinter {
    scheme: FingerprintScheme,
    /// The text scheme an AST scheme hashes SQL it cannot parse under.
    fallback: FingerprintScheme,
    /// How the build read the project. Its folding is how the project's warehouse
    /// reads identifiers: the AST schemes hash the tree with each respelled so
    /// ([`freshet_sql::Folding::fold`]), as the build reads it. The functions it
    /// declares reach no fingerprint; the column proof reads them where [`reconcile`]
    /// pairs a rename.
    #[cfg(feature = "ast")]
    reading: freshet_sql::Reading,
}

impl Default for AstFingerprinter {
    fn default() -> Self {
        Self::new()
    }
}

impl AstFingerprinter {
    /// The current scheme, [`FingerprintScheme::AstV3`], falling back to
    /// [`FingerprintScheme::TextV2`] for SQL that does not parse into one query.
    pub fn new() -> Self {
        Self::with_scheme(FingerprintScheme::AstV3)
    }

    /// A fingerprinter for one specific scheme as releases before 0.4.0 wrote it —
    /// what [`reconcile`] uses to ask "what would the old scheme have said?". The text
    /// schemes never parse; `AstV1` and `AstV2` fall back to `Text` for SQL that does
    /// not parse, as they did then, and `AstV3`, which came later, to `TextV2`.
    /// [`new`](Self::new) is what Freshet writes now.
    pub fn with_scheme(scheme: FingerprintScheme) -> Self {
        Self {
            scheme,
            // AstV3 came after the text fallback moved to TextV2, so it never had another.
            fallback: match scheme {
                FingerprintScheme::AstV3 => FingerprintScheme::TextV2,
                _ => FingerprintScheme::Text,
            },
            #[cfg(feature = "ast")]
            reading: freshet_sql::Reading::default(),
        }
    }

    /// This fingerprinter, hashing each identifier as `folding` reads it: under
    /// PostgreSQL's, `select ID from T` and `select "id" from t` are one definition.
    ///
    /// Only the tree schemes fold ([`FingerprintScheme::AstV2`] and
    /// [`FingerprintScheme::AstV3`]), and each keeps its tag. That is sound:
    /// folding spells every name the way an unfolded query could have spelled it, so
    /// a folded tree equal to a stored unfolded one means the same thing. A project
    /// written in the case its warehouse stores names in (lower on PostgreSQL, upper on
    /// Snowflake) keeps every fingerprint when it declares that warehouse, and a model
    /// whose spelling folding changes is re-keyed by [`reconcile`], not rebuilt, unless
    /// folding respells its output names: then it has new columns.
    #[cfg(feature = "ast")]
    pub fn folding(mut self, folding: freshet_sql::Folding) -> Self {
        self.reading.folding = folding;
        self
    }

    /// This fingerprinter, reading the project as its build did: hashing each
    /// identifier as `reading`'s folding reads it ([`AstFingerprinter::folding`]), and
    /// giving the column proof the functions `reading` declares where [`reconcile`]
    /// pairs a rename. A fingerprint is the same whatever functions are declared.
    #[cfg(feature = "ast")]
    pub fn reading(self, reading: &freshet_sql::Reading) -> Self {
        Self { reading: reading.clone(), ..self }
    }

    /// Whether this fingerprinter folds names, so that its fingerprint of a model
    /// can differ from the one the same scheme wrote before the project declared its
    /// warehouse.
    fn folds(&self) -> bool {
        #[cfg(feature = "ast")]
        return self.reading.folding != freshet_sql::Folding::AsWritten;
        #[cfg(not(feature = "ast"))]
        return false;
    }

    pub fn scheme(&self) -> FingerprintScheme {
        self.scheme
    }

    /// Drop-in replacement for `freshet_state::fingerprint_project`: same signature,
    /// same return type.
    pub fn fingerprint_project(&self, project: &Project) -> BTreeMap<String, Fingerprint> {
        self.report(project).into_state_map()
    }

    /// Like [`fingerprint_project`](Self::fingerprint_project) but keeps per-model
    /// scheme tags.
    pub fn report(&self, project: &Project) -> AstFingerprintReport {
        let mut per_model = BTreeMap::new();
        for name in project.names() {
            let m = project.get(name).expect("names() yields known models");
            per_model.insert(name.clone(), self.fingerprint_model(m));
        }
        AstFingerprintReport { per_model }
    }

    /// [`report`](Self::report), finishing the tree halves [`TreeHashes`] already
    /// hashed from the planner core's parse instead of parsing each model again. A
    /// model with no tree hash, and every model under a scheme other than
    /// [`FingerprintScheme::AstV3`], is fingerprinted as usual.
    ///
    /// The fingerprints are byte for byte [`report`](Self::report)'s, provided each
    /// tree was the one `sqlparser`'s generic dialect makes of that model's own `sql`,
    /// folded as this fingerprinter folds — which `freshet_sql::build_project_taking`
    /// hands over, by construction, when given the same folding.
    #[cfg(feature = "ast")]
    pub fn report_hashed(&self, project: &Project, mut trees: TreeHashes) -> AstFingerprintReport {
        let mut per_model = BTreeMap::new();
        for name in project.names() {
            let m = project.get(name).expect("names() yields known models");
            let fp = match trees.0.remove(name) {
                Some(h) if self.scheme == FingerprintScheme::AstV3 => h.finish(m),
                _ => self.fingerprint_model(m),
            };
            per_model.insert(name.clone(), fp);
        }
        AstFingerprintReport { per_model }
    }

    /// Fingerprint one model. Preserves freshet-state's own-definition-only semantics —
    /// folds the canonical SQL form + column-name shape + sorted dep names. ONLY the
    /// SQL sub-step changes (AST-canonical, with a text fallback). The scheme byte is
    /// hashed FIRST so a `Text` and an `AstV1` hash of the same bytes never collide.
    pub fn fingerprint_model(&self, model: &Model) -> ModelFingerprint {
        self.hash_sql(&model.sql).finish(model)
    }

    /// The half of a fingerprint `sql` decides, under this fingerprinter's scheme:
    /// the parse, for the AST schemes. [`SqlHash::finish`] adds the rest.
    pub fn hash_sql(&self, sql: &str) -> SqlHash {
        let mut h = FingerprintHasher::new();
        let scheme = match self.scheme {
            FingerprintScheme::AstV3 => match self.encode_query(sql) {
                Some(encoded) => {
                    h = encoded;
                    FingerprintScheme::AstV3
                }
                None => text_preimage(self.fallback, sql, &mut h),
            },
            FingerprintScheme::AstV2 if self.hash_structure(sql, &mut h) => FingerprintScheme::AstV2,
            // Byte-for-byte the preimage this crate's default wrote before AstV2
            // existed — which is what lets `reconcile` recognise those state files.
            FingerprintScheme::AstV1 => match try_canonical_sql(sql) {
                Some(c) => {
                    h.write_u8(FingerprintScheme::AstV1 as u8);
                    h.write_str(&c);
                    FingerprintScheme::AstV1
                }
                None => text_preimage(self.fallback, sql, &mut h),
            },
            // AstV2 over SQL that did not parse (`hash_structure` wrote nothing).
            FingerprintScheme::AstV2 => text_preimage(self.fallback, sql, &mut h),
            text => text_preimage(text, sql, &mut h),
        };
        SqlHash { state: h, scheme }
    }
}

/// The half of a model's fingerprint its SQL decides: the SQL hashed under one
/// scheme — for the AST schemes, the expensive half, a parse — waiting for the rest,
/// the model's column names and dependencies, which are cheap.
///
/// A function of the SQL text alone, so a caller that keeps a model's SQL across plans
/// (the daemon) can keep this beside it and never parse that SQL again: finishing it
/// against the model as it is now is exactly [`AstFingerprinter::fingerprint_model`],
/// whatever its columns or dependencies have become since.
#[derive(Clone, Debug)]
pub struct SqlHash {
    state: FingerprintHasher,
    scheme: FingerprintScheme,
}

impl SqlHash {
    /// The fingerprint of `model`, which must have the SQL this was hashed from.
    pub fn finish(&self, model: &Model) -> ModelFingerprint {
        ModelFingerprint { fingerprint: finish(self.state.clone(), model), scheme: self.scheme }
    }

    /// The scheme the SQL was hashed under: a text scheme for SQL that an AST scheme
    /// could not parse.
    pub fn scheme(&self) -> FingerprintScheme {
        self.scheme
    }

    /// The [`FingerprintScheme::AstV3`] half of a query already parsed, by value: the
    /// single statement its model's SQL parses to, folded, as
    /// `freshet_sql::build_project_taking` hands it over. `None` when it holds a
    /// construct the encoding refuses: [`AstFingerprinter::hash_sql`] of its SQL then
    /// falls back to the text, as the fingerprint does.
    #[cfg(feature = "ast")]
    pub fn of_query(query: sqlparser::ast::Query) -> Option<SqlHash> {
        Some(SqlHash { state: encode_tree(&query)?, scheme: FingerprintScheme::AstV3 })
    }
}

/// The half of a fingerprint after the SQL: the column shape and the dependencies.
fn finish(h: FingerprintHasher, model: &Model) -> Fingerprint {
    finish_with(h, model, model.depends_on.iter().map(String::as_str))
}

/// [`finish`], with the dependencies named `deps` rather than as the model names them.
fn finish_with<'a>(
    mut h: FingerprintHasher,
    model: &Model,
    deps: impl Iterator<Item = &'a str>,
) -> Fingerprint {
    // Column shape participates: add/remove/rename a column is a change.
    for c in &model.columns {
        h.write_str(&c.name);
    }
    // The set of upstream names (sorted) — re-pointing a dependency is a change.
    let mut deps: Vec<&str> = deps.collect();
    deps.sort();
    for up in deps {
        h.write_str(up);
    }
    h.finish()
}

/// The tree half of each model's [`FingerprintScheme::AstV3`] fingerprint, hashed
/// from a tree the caller already parsed — the planner core's, handed over by
/// `freshet_sql::build_project_taking` — and finished by
/// [`AstFingerprinter::report_hashed`].
///
/// It keeps a hasher's state per model, not the tree. The tree is hashed and freed the
/// moment it is handed over: keeping 100,000 trees alive until the plan cost more, in
/// fresh memory for everything allocated after them, than parsing them again did.
#[cfg(feature = "ast")]
#[derive(Default)]
pub struct TreeHashes(BTreeMap<String, SqlHash>);

#[cfg(feature = "ast")]
impl TreeHashes {
    /// Hash `query`, the single statement `name`'s SQL parses to. A query the encoding
    /// refuses is left out, and [`AstFingerprinter::report_hashed`] hashes its SQL.
    pub fn take(&mut self, name: &str, query: sqlparser::ast::Query) {
        if let Some(hash) = SqlHash::of_query(query) {
            self.0.insert(name.to_string(), hash);
        }
    }

    /// Each model's SQL half, for a caller that keeps them across plans.
    pub fn into_map(self) -> BTreeMap<String, SqlHash> {
        self.0
    }
}

/// Committed fingerprints compared with the project today — see [`reconcile`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Every model's fingerprint under the fingerprinter's scheme: what a commit writes.
    pub current: BTreeMap<String, Fingerprint>,
    /// Models whose definition changed, and new ones: what a plan seeds.
    pub changed: BTreeSet<String>,
    /// Models whose stored fingerprint was written by another scheme and still
    /// matches the model under that scheme. Unchanged — re-keyed by the next commit,
    /// not rebuilt.
    pub rekeyed: BTreeSet<String>,
}

/// Compare `prior` with the project, forgiving a change of fingerprint *scheme*.
///
/// A stored fingerprint that matches today's under the current scheme is unchanged,
/// as always. One that does not is checked against the other schemes a state file
/// can hold — this crate's `AstV3`, `AstV2` (falling back to `Text`), `AstV1`, `Text`
/// and `TextV2`, which is freshet-state's text fingerprint, and the untagged one
/// freshet-state wrote before 0.4.0 — each computed for the model as it is **today**.
/// `AstV2` is tried first as 0.4 wrote it, under the project's folding, so the first
/// plan after an upgrade from 0.4 parses each model once more, and no more.
/// A match under any of them means the definition has not moved since the
/// fingerprint was written; only its spelling did. A real edit matches under none,
/// provided the old scheme could see it: the text schemes before 0.4.0 read
/// whitespace inside quoted text as cosmetic, so a model last committed under one of
/// them is re-keyed even if only such whitespace changed since. The commit after
/// writes the current scheme, which does not miss it.
///
/// A fingerprinter that folds names also checks its own scheme without folding, so a
/// project that declares its warehouse re-keys a model it wrote in another case rather
/// than rebuilding it: the definition as written has not moved either. Only where its
/// output names stand, though: the fingerprint hashes them as the build made them,
/// which is folded now, so a model whose output names folding respells is rebuilt once.
///
/// This is what turns a scheme upgrade from "every model rebuilds once" into "every
/// model is re-keyed once". Only mismatching models pay for the older schemes, so a
/// steady-state plan costs exactly what it did.
pub fn reconcile(prior: &StateSnapshot, project: &Project, fp: &AstFingerprinter) -> Reconciled {
    reconcile_from(prior, project, fp, fp.fingerprint_project(project))
}

/// [`reconcile`], with today's fingerprints under `fp`'s scheme already computed —
/// by [`AstFingerprinter::report_hashed`], say, from a parse the caller already had.
/// Only a model whose stored fingerprint does not match is fingerprinted again, under
/// the older schemes, which is rare: a scheme upgrade, or a real edit.
pub fn reconcile_from(
    prior: &StateSnapshot,
    project: &Project,
    fp: &AstFingerprinter,
    current: BTreeMap<String, Fingerprint>,
) -> Reconciled {
    let mut changed = BTreeSet::new();
    let mut rekeyed = BTreeSet::new();
    // Each fingerprinter whose value a state file can hold for a model that has not
    // changed, the likeliest first: AstV2 as 0.4 wrote it, under the project's folding,
    // which every unchanged model of a state 0.4 committed matches. Then each scheme as
    // written, without folding, which also re-keys a project that declared its warehouse
    // since.
    let mut others: Vec<AstFingerprinter> = Vec::new();
    #[cfg(feature = "ast")]
    if fp.folds() && fp.scheme() != FingerprintScheme::AstV2 {
        others.push(AstFingerprinter::with_scheme(FingerprintScheme::AstV2).reading(&fp.reading));
    }
    others.extend(
        [
            FingerprintScheme::AstV2,
            FingerprintScheme::AstV3,
            FingerprintScheme::AstV1,
            FingerprintScheme::Text,
            FingerprintScheme::TextV2,
        ]
        .into_iter()
        .filter(|s| *s != fp.scheme() || fp.folds())
        .map(AstFingerprinter::with_scheme),
    );

    for (name, now) in &current {
        let Some(stored) = prior.fingerprints.get(name) else {
            changed.insert(name.clone());
            continue;
        };
        if stored == now {
            continue;
        }
        let model = project.get(name).expect("current is fingerprinted from this project");
        let same_under_another_scheme = others.iter().any(|f| f.fingerprint_model(model).fingerprint == *stored)
            || freshet_state::fingerprint_model_v1(model) == *stored;
        if same_under_another_scheme {
            rekeyed.insert(name.clone());
        } else {
            changed.insert(name.clone());
        }
    }
    Reconciled { current, changed, rekeyed }
}

/// Hash a text scheme's preimage: its tag, then the SQL as it normalizes it.
fn text_preimage(scheme: FingerprintScheme, sql: &str, h: &mut FingerprintHasher) -> FingerprintScheme {
    debug_assert!(matches!(scheme, FingerprintScheme::Text | FingerprintScheme::TextV2));
    h.write_u8(scheme as u8);
    if scheme == FingerprintScheme::TextV2 {
        h.write_str(&normalize_sql(sql));
    } else {
        h.write_str(&normalize_sql_fallback(sql));
    }
    scheme
}

impl AstFingerprinter {
    /// AstV2: parse, fold, strip redundant parentheses, and stream the tree's
    /// structure into `h`. Returns `false` — having written nothing — when the SQL
    /// does not parse into exactly one statement, so the caller can fall back.
    #[cfg(feature = "ast")]
    fn hash_structure(&self, sql: &str, h: &mut FingerprintHasher) -> bool {
        let Some(mut tree) = structural_tree(sql) else { return false };
        if let sqlparser::ast::Statement::Query(query) = &mut tree {
            self.reading.folding.fold(query);
        }
        hash_tree(&tree, h);
        true
    }

    #[cfg(not(feature = "ast"))]
    fn hash_structure(&self, _sql: &str, _h: &mut FingerprintHasher) -> bool {
        false
    }

    /// AstV3: parse, fold, and write the query's tree in this crate's encoding, under
    /// AstV3's tag. `None` when the SQL is not exactly one query, or holds a construct
    /// the encoding refuses: the caller falls back to the text, which misses no edit.
    #[cfg(feature = "ast")]
    fn encode_query(&self, sql: &str) -> Option<FingerprintHasher> {
        use sqlparser::dialect::GenericDialect;
        use sqlparser::parser::Parser;
        let mut stmts = Parser::parse_sql(&GenericDialect {}, sql).ok()?;
        let (Some(sqlparser::ast::Statement::Query(mut query)), None) = (stmts.pop(), stmts.pop()) else {
            return None;
        };
        self.reading.folding.fold(&mut query);
        encode_tree(&query)
    }

    #[cfg(not(feature = "ast"))]
    fn encode_query(&self, _sql: &str) -> Option<FingerprintHasher> {
        None
    }
}

/// A folded query's [`FingerprintScheme::AstV3`] tree half: its tag, then the tree in
/// this crate's encoding. `None` when it holds a construct the encoding refuses.
#[cfg(feature = "ast")]
pub(crate) fn encode_tree(query: &sqlparser::ast::Query) -> Option<FingerprintHasher> {
    let mut h = FingerprintHasher::new();
    h.write_u8(FingerprintScheme::AstV3 as u8);
    encode::encode_query(query, &mut h).ok()?;
    Some(h)
}

/// The tree half of `tree`, a model's single statement (rewritten, as [`renames`]
/// rewrites one), under `scheme`: AstV2's or AstV3's. `None` under another scheme, or
/// when AstV3's encoding refuses it.
#[cfg(feature = "ast")]
pub(crate) fn tree_half(scheme: FingerprintScheme, tree: &sqlparser::ast::Statement) -> Option<FingerprintHasher> {
    match (scheme, tree) {
        (FingerprintScheme::AstV2, _) => {
            let mut h = FingerprintHasher::new();
            hash_tree(tree, &mut h);
            Some(h)
        }
        (FingerprintScheme::AstV3, sqlparser::ast::Statement::Query(query)) => encode_tree(query),
        _ => None,
    }
}

/// Stream a parenthesis-free tree's structure into `h`, tagged as AstV2.
#[cfg(feature = "ast")]
fn hash_tree(tree: &sqlparser::ast::Statement, h: &mut FingerprintHasher) {
    use std::fmt::Write as _;

    /// Feeds formatted output straight into the hasher: a large model's Debug form is
    /// several times its SQL, and there is no reason to allocate it just to hash it.
    struct Feed<'a>(&'a mut FingerprintHasher);
    impl std::fmt::Write for Feed<'_> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0.write_bytes(s.as_bytes());
            Ok(())
        }
    }
    h.write_u8(FingerprintScheme::AstV2 as u8);
    let _ = write!(Feed(h), "{tree:?}");
    // Terminate the stream as `write_str` terminates a string, so what follows
    // (column names) can never be read as part of the tree. UTF-8 never holds 0xff.
    h.write_u8(0xff);
}

/// The single statement `sql` parses to, with every redundant parenthesis removed —
/// the tree AstV2 hashes. `None` when it is not exactly one statement.
#[cfg(feature = "ast")]
pub fn structural_tree(sql: &str) -> Option<sqlparser::ast::Statement> {
    use sqlparser::dialect::GenericDialect;
    use sqlparser::parser::Parser;
    let mut stmts = Parser::parse_sql(&GenericDialect {}, sql).ok()?;
    if stmts.len() != 1 {
        return None;
    }
    let mut tree = stmts.pop()?;
    strip_nested(&mut tree);
    Some(tree)
}

/// Remove every redundant parenthesis from `tree`, in place.
#[cfg(feature = "ast")]
fn strip_nested(tree: &mut sqlparser::ast::Statement) {
    use sqlparser::ast::{visit_expressions_mut, Expr, Value};
    let _ = visit_expressions_mut(tree, |e| {
        // A loop, for `((a))`. Replacing the node with its contents loses nothing: the
        // tree's shape already says what the parentheses grouped.
        while let Expr::Nested(inner) = e {
            let unwrapped = std::mem::replace(inner.as_mut(), Expr::Value(Value::Null));
            *e = unwrapped;
        }
        std::ops::ControlFlow::<()>::Continue(())
    });
}

/// Canonicalize SQL by parsing and re-`Display`ing the AST. Returns `None` (forcing
/// the Text fallback) when the SQL fails to parse or is not exactly one statement.
#[cfg(feature = "ast")]
pub fn try_canonical_sql(sql: &str) -> Option<String> {
    use sqlparser::dialect::GenericDialect;
    use sqlparser::parser::Parser;
    let stmts = Parser::parse_sql(&GenericDialect {}, sql).ok()?;
    if stmts.len() != 1 {
        return None; // multi-statement / empty: conservative fallback.
    }
    Some(stmts[0].to_string())
}

/// Without the `ast` feature there is no SQL engine: every model uses the Text scheme,
/// i.e. exactly freshet-state's behaviour.
#[cfg(not(feature = "ast"))]
pub fn try_canonical_sql(_sql: &str) -> Option<String> {
    None
}

/// The [`FingerprintScheme::Text`] normalization, byte for byte freshet-state's before
/// 0.4.0: every run of whitespace collapsed, inside quoted text too, and trimmed.
/// [`normalize_sql`] is the one that keeps quoted text as written.
pub fn normalize_sql_fallback(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use freshet_core::{Column, ColumnRef, Materialization, Model};

    fn model(name: &str, sql: &str) -> Model {
        Model {
            name: name.into(),
            sql: sql.into(),
            materialization: Materialization::Table,
            columns: vec![Column::new("a", vec![ColumnRef::new("t", "a")])],
            depends_on: vec!["t".to_string()],
        }
    }

    fn fp(sql: &str) -> ModelFingerprint {
        AstFingerprinter::new().fingerprint_model(&model("m", sql))
    }

    #[test]
    fn text_fallback_matches_module57_normalization() {
        assert_eq!(normalize_sql_fallback("select   1   as x\n"), "select 1 as x");
    }

    #[cfg(feature = "ast")]
    #[test]
    fn cosmetic_rewrites_collide() {
        // whitespace, newline, keyword case, and a trailing comment are all inert.
        let a = fp("select a from t");
        let b = fp("SELECT   a\nFROM t");
        let c = fp("select a from t -- a trailing comment\n");
        assert_eq!(a.scheme, FingerprintScheme::AstV3, "the default scheme");
        assert_eq!(a.fingerprint, b.fingerprint, "keyword-case/whitespace are inert");
        assert_eq!(a.fingerprint, c.fingerprint, "comments are inert");
    }

    #[cfg(feature = "ast")]
    #[test]
    fn semantic_edits_differ() {
        assert_ne!(fp("select a from t").fingerprint, fp("select b from t").fingerprint);
        assert_ne!(fp("select a from t").fingerprint, fp("select a from u").fingerprint);
    }

    fn v2(sql: &str) -> u64 {
        AstFingerprinter::with_scheme(FingerprintScheme::AstV2).fingerprint_model(&model("m", sql)).fingerprint
    }

    fn v1(sql: &str) -> u64 {
        AstFingerprinter::with_scheme(FingerprintScheme::AstV1).fingerprint_model(&model("m", sql)).fingerprint
    }

    /// Fingerprinting from the planner core's parse is fingerprinting from scratch,
    /// under every scheme: the parse is the same call on the same text, and this is
    /// the check that it stays so. The corpus covers what the tree rewrite touches
    /// (parentheses), what a parser could keep or drop (comments, case, quoting), and
    /// the shapes a project's models take.
    #[cfg(feature = "ast")]
    #[test]
    fn fingerprinting_the_core_parse_is_fingerprinting_from_scratch() {
        let sources: freshet_sql::Catalog = [("raw".to_string(), vec!["a".into(), "b".into(), "k".into()])].into();
        let models: Vec<(String, String)> = [
            ("stg", "select a, b, k from raw"),
            ("parens", "select ((a + b)) * (k) as s, (a) from stg where ((a > 1) and (b < 2))"),
            ("spelled", "SELECT   a,\n  b -- the columns\nFROM stg /* the table */ WHERE a > 1;"),
            ("quoted", "select \"a\" as \"A\", b as B from stg"),
            ("cte", "with t as (select a, k from stg), u as (select k from t) select t.a from t join u using (k)"),
            ("agg", "select k, sum(a) as total, count(distinct b) as n from stg group by k having sum(a) > 0"),
            ("win", "select k, row_number() over (partition by k order by a desc) as rn from stg"),
            ("sets", "select a from stg union all select b from stg"),
            ("sub", "select a from stg where k in (select k from parens) and exists (select 1 from cte)"),
            ("cases", "select case when a > 1 then 'x' else 'y' end as c, cast(b as varchar) as d from stg"),
            ("ordered", "select a, b from stg order by a nulls last, b limit 10"),
        ]
        .into_iter()
        .map(|(n, sql)| (n.to_string(), sql.to_string()))
        .collect();
        let built = |keep: &dyn Fn(&str) -> bool, folding: freshet_sql::Folding| {
            let mut trees = TreeHashes::default();
            let mut nested = false;
            let refuse = Some(freshet_sql::Undeclared::Refuse);
            let b = freshet_sql::build_project_taking(&models, &sources, refuse, folding, |name, q| {
                nested |= format!("{q:?}").contains("Nested");
                if keep(name) {
                    trees.take(name, q);
                }
            })
            .unwrap();
            (b.project, trees, nested)
        };
        use freshet_sql::Folding;
        for folding in [Folding::AsWritten, Folding::Lower, Folding::Upper] {
            for scheme in
                [FingerprintScheme::AstV2, FingerprintScheme::AstV1, FingerprintScheme::Text, FingerprintScheme::TextV2]
            {
                let fp = AstFingerprinter::with_scheme(scheme).folding(folding);
                let (project, trees, nested) = built(&|_| true, folding);
                assert!(nested, "the parentheses really were in the trees handed over");
                assert_eq!(trees.0.len(), models.len());
                let from_scratch = fp.report(&project).per_model;
                assert_eq!(fp.report_hashed(&project, trees).per_model, from_scratch, "{scheme:?} {folding:?}");
                // A model the caller has no tree hash for is parsed as usual.
                let (project, partial, _) = built(&|name| name != "parens", folding);
                let one = fp.report_hashed(&project, partial).per_model;
                assert_eq!(one, from_scratch, "{scheme:?} {folding:?}, one parsed here");
            }
        }
    }

    /// Under a warehouse's folding, spellings it reads as one name are one definition;
    /// spellings it reads as two are two. Read as written, every spelling is its own.
    #[cfg(feature = "ast")]
    #[test]
    fn a_respelled_name_is_no_edit_where_the_warehouse_folds_it() {
        use freshet_sql::Folding;
        let sources = std::collections::BTreeMap::from([("raw".to_string(), vec!["id".to_string(), "a".to_string()])]);
        let fingerprint = |sql: &str, folding: Folding| {
            let models = [("m".to_string(), sql.to_string())];
            let b = freshet_sql::build_project_taking(&models, &sources, None, folding, |_, _| {}).unwrap();
            AstFingerprinter::new().folding(folding).fingerprint_model(b.project.get("m").unwrap()).fingerprint
        };
        let base = "select id, a as total from raw";
        for (folding, same, other) in [
            (Folding::Lower, r#"SELECT "id", A AS Total FROM RAW"#, r#"select id, a as "Total" from raw"#),
            (Folding::Upper, r#"SELECT "ID", A AS Total FROM RAW"#, r#"select "id", a as total from raw"#),
        ] {
            assert_eq!(fingerprint(same, folding), fingerprint(base, folding), "{folding:?}");
            assert_ne!(fingerprint(other, folding), fingerprint(base, folding), "{folding:?}");
            assert_ne!(fingerprint(same, Folding::AsWritten), fingerprint(base, Folding::AsWritten));
        }
        // A project written in lower case keeps its fingerprints when it says it runs on
        // PostgreSQL. On Snowflake its names are the upper case Snowflake stores.
        assert_eq!(fingerprint(base, Folding::Lower), fingerprint(base, Folding::AsWritten));
        assert_ne!(fingerprint(base, Folding::Upper), fingerprint(base, Folding::AsWritten));
    }

    /// The SQL half is a function of the SQL alone: kept from one version of a model
    /// and finished against another with the same SQL but other columns and
    /// dependencies, it gives that version's fingerprint exactly — which is what lets
    /// the daemon keep it across reloads.
    #[test]
    fn a_kept_sql_hash_finishes_to_the_fingerprint_of_the_model_as_it_is_now() {
        let then = model("m", "select (a) from t");
        let mut now = then.clone();
        now.columns.push(Column::new("b", vec![ColumnRef::new("u", "b")]));
        now.depends_on = vec!["u".into(), "t".into()];
        use FingerprintScheme::{AstV1, AstV2, Text, TextV2};
        for scheme in [AstV2, AstV1, Text, TextV2] {
            let fp = AstFingerprinter::with_scheme(scheme);
            let kept = fp.hash_sql(&then.sql);
            assert_eq!(kept.finish(&then), fp.fingerprint_model(&then), "{scheme:?}");
            assert_eq!(kept.finish(&now), fp.fingerprint_model(&now), "{scheme:?}");
            assert_ne!(kept.finish(&now), kept.finish(&then), "{scheme:?}: columns and deps still count");
        }
        // SQL an AST scheme cannot parse is kept under the text scheme it fell back to.
        assert_eq!(AstFingerprinter::new().hash_sql("selec 1").scheme(), FingerprintScheme::TextV2);
    }

    /// The M2 exit criterion, cosmetic half: every edit here is inert, so every
    /// spelling must hash like the first.
    #[cfg(feature = "ast")]
    #[test]
    fn cosmetic_edits_never_change_an_astv2_fingerprint() {
        let groups: &[&[&str]] = &[
            &[
                "select a, b from t where a > 1",
                "SELECT a, b FROM t WHERE a > 1",
                "select a,\n       b\n  from t\n where a > 1;",
                "select a, b -- the columns\nfrom t /* the table */ where a > 1",
            ],
            &[
                "select a + b as s from t",
                "select (a + b) as s from t",
                "select ((a + b)) as s from t",
                "select ((a) + (b)) as s from t",
            ],
            &[
                "select a from t where (x = 1) and (y = 2)",
                "select a from t where ((x = 1) and (y = 2))",
                "select a from t where x = 1 and y = 2",
            ],
        ];
        for group in groups {
            let first = v2(group[0]);
            for sql in &group[1..] {
                assert_eq!(v2(sql), first, "cosmetic: {sql:?} vs {:?}", group[0]);
            }
        }
    }

    /// The semantic half: every pair differs in meaning, so every pair must differ.
    #[cfg(feature = "ast")]
    #[test]
    fn semantic_edits_always_change_an_astv2_fingerprint() {
        let pairs: &[(&str, &str, &str)] = &[
            ("select (a + b) * c as v from t", "select a + (b * c) as v from t", "grouping"),
            ("select a - (b - c) as v from t", "select a - b - c as v from t", "associativity"),
            ("select a, b from t", "select b, a from t", "projection order"),
            ("select a + b as v from t", "select b + a as v from t", "operand order (kept: not provably inert)"),
            ("select a from t where x = 1", "select a from t where x = 2", "literal"),
            ("select a from t", "select A from t", "identifier case (kept: not inert in every dialect)"),
            ("select a from t", "select \"a\" from t", "identifier quoting"),
            ("select a from t order by a", "select a from t order by a desc", "sort direction"),
            ("select a from t", "select distinct a from t", "distinct"),
            ("select a from t union select a from u", "select a from t union all select a from u", "set quantifier"),
            ("select a from t where not (x and y)", "select a from t where not x and y", "negation scope"),
        ];
        for (a, b, why) in pairs {
            assert_ne!(v2(a), v2(b), "{why}: {a:?} vs {b:?}");
        }
    }

    #[cfg(feature = "ast")]
    #[test]
    fn astv1_keeps_redundant_parens_which_is_what_astv2_fixes() {
        assert_ne!(v1("select (a) from t"), v1("select a from t"), "AstV1 hashes the printed text, parens and all");
        assert_eq!(v2("select (a) from t"), v2("select a from t"));
    }

    #[cfg(feature = "ast")]
    #[test]
    fn the_scheme_tag_keeps_schemes_apart_on_identical_sql() {
        let sql = "select a from t";
        let text = AstFingerprinter::with_scheme(FingerprintScheme::Text).fingerprint_model(&model("m", sql)).fingerprint;
        let text_v2 =
            AstFingerprinter::with_scheme(FingerprintScheme::TextV2).fingerprint_model(&model("m", sql)).fingerprint;
        let all = BTreeSet::from([v1(sql), v2(sql), text, text_v2]);
        assert_eq!(all.len(), 4, "every scheme hashes the same SQL differently");
    }

    #[cfg(feature = "ast")]
    #[test]
    fn the_default_fingerprinter_is_astv3_and_falls_back_to_text_v2() {
        assert_eq!(AstFingerprinter::new().scheme(), FingerprintScheme::AstV3);
        assert_eq!(fp("select a from t").scheme, FingerprintScheme::AstV3);
        assert_eq!(fp(")) nope ((").scheme, FingerprintScheme::TextV2);
        // A statement that is not a query parses, and is its text.
        assert_eq!(fp("create table t (a int)").scheme, FingerprintScheme::TextV2);
        let broken = model("m", ")) nope ((");
        assert_eq!(
            fp(")) nope ((").fingerprint,
            AstFingerprinter::with_scheme(FingerprintScheme::TextV2).fingerprint_model(&broken).fingerprint,
            "an unparseable model hashes the same under every scheme — its text is all there is"
        );
        assert_eq!(fp(")) nope ((").fingerprint, freshet_state::fingerprint_model(&broken), "the core's own");
        // Before 0.4.0 the fallback was Text, which read `'a  b'` as `'a b'`.
        assert_ne!(fp(")) 'a  b' ((").fingerprint, fp(")) 'a b' ((").fingerprint);
        let old = AstFingerprinter::with_scheme(FingerprintScheme::AstV2);
        assert_eq!(old.fingerprint_model(&broken).scheme, FingerprintScheme::Text);
        assert_eq!(
            old.fingerprint_model(&model("m", ")) 'a  b' ((")),
            old.fingerprint_model(&model("m", ")) 'a b' (("))
        );
    }

    /// Pinned: the tree AstV2 hashes for a small statement. `sqlparser` is pinned
    /// exactly (`=0.52.0`) because its `Debug` form *is* this scheme; if a bump changes
    /// this string, that bump is a scheme bump (AstV3 + reconcile), not a routine update.
    #[cfg(feature = "ast")]
    #[test]
    fn the_astv2_tree_of_a_small_statement_is_pinned() {
        let tree = format!("{:?}", structural_tree("select (a) from t").unwrap());
        assert!(tree.starts_with("Query(Query { with: None, body: Select(Select { distinct: None, top: None,"), "{tree}");
        assert!(tree.contains("projection: [UnnamedExpr(Identifier(Ident { value: \"a\", quote_style: None }))]"), "{tree}");
        assert!(!tree.contains("Nested"), "parentheses are gone from the tree: {tree}");
    }

    fn state_with(fps: BTreeMap<String, u64>) -> StateSnapshot {
        StateSnapshot { fingerprints: fps, ..Default::default() }
    }

    #[test]
    fn a_state_written_by_freshet_state_is_re_keyed_not_rebuilt() {
        let project = Project::from_models([model("a", "select a from t"), model("b", "select b from t")]);
        let both = BTreeSet::from(["a".to_string(), "b".to_string()]);
        // Without a parser the default is the core's own scheme: nothing to re-key.
        let now = if cfg!(feature = "ast") { both.clone() } else { BTreeSet::new() };
        for (written_by, rekeyed) in [
            (freshet_state::fingerprint_project_v1(&project), both.clone()),
            (freshet_state::fingerprint_project(&project), now),
        ] {
            let r = reconcile(&state_with(written_by), &project, &AstFingerprinter::new());
            assert!(r.changed.is_empty(), "nothing was edited: {:?}", r.changed);
            assert_eq!(r.rekeyed, rekeyed);
            let written = AstFingerprinter::new().fingerprint_project(&project);
            assert_eq!(r.current, written, "the commit writes the new scheme");
        }
    }

    #[test]
    fn a_state_written_by_the_previous_default_is_re_keyed_not_rebuilt() {
        let project = Project::from_models([model("a", "select a from t"), model("broken", "%%% not sql")]);
        let prior = state_with(AstFingerprinter::with_scheme(FingerprintScheme::AstV1).fingerprint_project(&project));
        let r = reconcile(&prior, &project, &AstFingerprinter::new());
        assert!(r.changed.is_empty(), "{:?}", r.changed);
    }

    #[test]
    fn a_real_edit_is_changed_under_every_scheme() {
        let before = Project::from_models([model("a", "select a from t"), model("b", "select b from t")]);
        let after = Project::from_models([model("a", "select a from t where a > 0"), model("b", "select b from t")]);
        for written_by in [
            freshet_state::fingerprint_project_v1(&before),
            freshet_state::fingerprint_project(&before),
            AstFingerprinter::with_scheme(FingerprintScheme::AstV1).fingerprint_project(&before),
            AstFingerprinter::with_scheme(FingerprintScheme::AstV2).fingerprint_project(&before),
            AstFingerprinter::new().fingerprint_project(&before),
        ] {
            let r = reconcile(&state_with(written_by), &after, &AstFingerprinter::new());
            assert_eq!(r.changed, BTreeSet::from(["a".to_string()]));
            assert!(!r.rekeyed.contains("a"), "an edited model is never forgiven as a re-key");
        }
    }

    /// What a release before 0.4.0 committed — the core's untagged text, or AstV2
    /// falling back to Text — is re-keyed, not rebuilt; once committed under TextV2,
    /// whitespace inside a string is an edit.
    #[test]
    fn a_state_from_before_text_v2_is_rekeyed() {
        let then = Project::from_models([model("parsed", "select a from t"), model("broken", ")) 'a  b' ((")]);
        for written_by in [
            freshet_state::fingerprint_project_v1(&then),
            AstFingerprinter::with_scheme(FingerprintScheme::AstV2).fingerprint_project(&then),
        ] {
            let r = reconcile(&state_with(written_by), &then, &AstFingerprinter::new());
            assert!(r.changed.is_empty(), "{:?}", r.changed);
            assert!(r.rekeyed.contains("broken"));
        }
        let now = Project::from_models([model("parsed", "select a from t"), model("broken", ")) 'a b' ((")]);
        let committed = state_with(AstFingerprinter::new().fingerprint_project(&then));
        let r = reconcile(&committed, &now, &AstFingerprinter::new());
        assert_eq!(r.changed, BTreeSet::from(["broken".to_string()]));
    }

    #[cfg(feature = "ast")]
    #[test]
    fn declaring_a_warehouse_re_keys_a_model_written_in_another_case() {
        let before = Project::from_models([model("a", "select ID from T"), model("b", "select b from t")]);
        let after = Project::from_models([model("a", "select ID from T where ID > 0"), model("b", "select b from t")]);
        let postgres = AstFingerprinter::new().folding(freshet_sql::Folding::Lower);
        let prior = state_with(AstFingerprinter::new().fingerprint_project(&before));
        let r = reconcile(&prior, &before, &postgres);
        assert!(r.changed.is_empty(), "nothing was edited: {:?}", r.changed);
        assert_eq!(r.rekeyed, BTreeSet::from(["a".to_string()]), "b reads alike folded or not");
        assert_eq!(r.current, postgres.fingerprint_project(&before), "the commit writes the folded fingerprints");
        let r = reconcile(&prior, &after, &postgres);
        assert_eq!(r.changed, BTreeSet::from(["a".to_string()]), "an edit is still an edit");
    }

    /// What 0.4 committed — AstV2 under the project's folding, falling back to TextV2 —
    /// is re-keyed under AstV3, not rebuilt, whatever the warehouse; an edit is still one.
    #[cfg(feature = "ast")]
    #[test]
    fn a_state_0_4_committed_is_re_keyed_under_every_folding() {
        use freshet_sql::Folding;
        let models = [
            model("a", "select ID from T"),
            model("quoted", "select \"Id\", b from t"),
            model("parens", "select (a) + 1 from t"),
            model("broken", "%%% not sql"),
            // AstV2 hashes its tree; AstV3 refuses it and is its text.
            model("dml", "with s as (select 1 as a) insert into t select a from s"),
        ];
        let then = Project::from_models(models.clone());
        let mut edited = models.to_vec();
        edited[0] = model("a", "select ID from T where ID > 0");
        let edited = Project::from_models(edited);
        for folding in [Folding::AsWritten, Folding::Lower, Folding::Upper] {
            let reading = freshet_sql::Reading::new(folding);
            let v04 =
                AstFingerprinter { scheme: FingerprintScheme::AstV2, fallback: FingerprintScheme::TextV2, reading };
            let prior = state_with(v04.fingerprint_project(&then));
            let now = AstFingerprinter::new().folding(folding);
            let r = reconcile(&prior, &then, &now);
            assert!(r.changed.is_empty(), "{folding:?}: nothing was edited: {:?}", r.changed);
            let parsed = ["a", "dml", "parens", "quoted"].map(String::from);
            assert_eq!(r.rekeyed, BTreeSet::from(parsed), "{folding:?}: the text one keeps its value");
            assert_eq!(r.current, now.fingerprint_project(&then), "{folding:?}: the commit writes AstV3");
            let r = reconcile(&prior, &edited, &now);
            assert_eq!(r.changed, BTreeSet::from(["a".to_string()]), "{folding:?}: an edit is still an edit");
        }
    }

    #[test]
    fn a_new_model_is_changed_and_a_matching_one_is_neither() {
        let project = Project::from_models([model("a", "select a from t"), model("new", "select n from t")]);
        let mut fps = AstFingerprinter::new().fingerprint_project(&project);
        fps.remove("new");
        let r = reconcile(&state_with(fps), &project, &AstFingerprinter::new());
        assert_eq!(r.changed, BTreeSet::from(["new".to_string()]));
        assert!(r.rekeyed.is_empty());
    }

    #[test]
    fn unparseable_sql_falls_back_to_text_without_panicking() {
        let f = fp(")) not valid sql ((");
        assert_eq!(f.scheme, FingerprintScheme::TextV2);
    }

    #[test]
    fn report_lists_text_fallbacks() {
        let project = Project::from_models([
            model("ok", "select a from t"),
            model("broken", "%%% not sql %%%"),
        ]);
        let report = AstFingerprinter::new().report(&project);
        let fb: Vec<&String> = report.text_fallbacks().collect();
        // Without the `ast` feature there is no parser, so every model is a fallback —
        // which is the lean build working as documented, not a failure to report.
        if cfg!(feature = "ast") {
            assert_eq!(fb, vec![&"broken".to_string()]);
        } else {
            assert_eq!(fb, vec![&"broken".to_string(), &"ok".to_string()]);
        }
        // into_state_map yields exactly the BTreeMap<String,u64> the state layer wants.
        assert_eq!(report.into_state_map().len(), 2);
    }
}
