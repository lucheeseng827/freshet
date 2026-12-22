//! freshet-sql — SQL column-lineage analyzer for the backfill planner.
//!
//! Turns raw SQL into the structure `freshet-core` consumes: each model's
//! `depends_on` (model-level edges) and each output column's `upstream`
//! (column-level edges). This is the SQL-comprehension layer the planner needs to
//! prune backfills at column granularity (overlaps the project's lineage idea #9).
//!
//! ## Safety contract (read this before trusting the output)
//!
//! Backfill correctness is asymmetric: **over-attributing** an upstream column is
//! safe (you rebuild a bit too much), **under-attributing** is a silent data bug
//! (you skip a model that needed rebuilding). So:
//!
//! * `depends_on` — every model the query reads, anywhere in it — is **reliable**
//!   and is what guarantees correctness. A CTE hides a model only where SQL itself
//!   would resolve the name to the CTE: a CTE's own body, and the CTEs before it,
//!   still read the real model (`with orders as (select … from orders)` depends on
//!   `orders`).
//! * A column's `upstream` is everything its value **and its presence** can depend
//!   on — not only the columns its expression names, but every column that decides
//!   *which rows exist*: join keys, `WHERE`, `GROUP BY`, `HAVING`, `QUALIFY`,
//!   `DISTINCT`, and the `ORDER BY` of a `LIMIT`. A filter on `b.flag` changes the
//!   rows of a column that never mentions `b`, so that column lists `b.flag`.
//! * A column also covers the **row set** of every model it reads from: a column
//!   that names none of a joined model's columns still gets one of them (its first),
//!   because a model whose rows changed has all of its columns changed, so any one
//!   of them is enough to carry that change downstream.
//! * A subquery in an expression (scalar, `IN`, `EXISTS`, `ANY`/`ALL`) is analyzed in
//!   its own scope: a name it does not have resolves in the SELECT around it, nearest
//!   first, as a correlated reference does. A value it returns reads what its columns
//!   read, each carrying its rows; `EXISTS` reads what decides its rows, and what its
//!   select list reads when that calls a function, which may be set-returning.
//! * Anything uncertain — an identifier that doesn't resolve, an unqualified name while
//!   an unknown-schema source is in scope, a name of three parts, a table function, a
//!   subquery that cannot be analyzed or a query passed to a function — yields an
//!   **empty** `upstream`. The planner treats empty `upstream` as "this column may
//!   depend on anything this model reads". Uncertainty is never merged away: a union
//!   branch, a CTE column or a row filter that is uncertain makes every column it
//!   feeds uncertain too.
//! * A column whose value or rows call a volatile function — `random()`,
//!   `gen_random_uuid()`, `nextval`, `now()`, `current_date` and the rest of
//!   [`is_volatile_function`]'s list, or a function the project declares volatile
//!   ([`Reading::volatile_functions`]), since SQL alone cannot tell its own are — is
//!   [`volatile`](freshet_core::Column::volatile): every rebuild of its model changes
//!   it, and the planner counts it as changed whenever the model is rebuilt. Analysis
//!   carries such a call where it carries a column, so a CTE's `random() as r` makes
//!   the `r` read from it volatile, and a `where random() < 0.5` every column, while a
//!   sibling column that reads neither stays deterministic. A column whose refs are
//!   not proven is volatile when the query calls one anywhere.
//! * A table that is neither a model nor a declared source is **external**: read,
//!   never a dependency. That is the one place a typo is silent — `from stgg`,
//!   meaning the model `stg`, loses the edge to `stg` and the plan runs the two side
//!   by side — so [`build_project_with`] reports every such table, with the models
//!   and sources within one edit of it, and [`Undeclared::Refuse`] refuses them.
//!
//! ## Scope
//!
//! Handled: SELECT with FROM + JOINs (ON / USING), qualified/unqualified column
//! refs, expressions over columns, `expr AS alias`, `*` and `table.*` (with
//! `EXCLUDE` / `EXCEPT` / `RENAME` / `REPLACE`), CTEs (`WITH`, flattened to real
//! upstreams, with column aliases), derived tables, set operations (merged
//! positionally), aggregation, `DISTINCT [ON]`, windows (inline and named),
//! `ORDER BY … LIMIT`, and subqueries in expressions, correlated or not. Anything
//! else that produces rows — table functions, `UNNEST`, `PIVOT`, `LATERAL VIEW`,
//! recursive CTEs — is analyzed conservatively.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use anyhow::{anyhow, bail, Context, Result};
use freshet_core::{Column, ColumnRef, Materialization, Model, Project};
use sqlparser::ast::{
    Distinct, ExcludeSelectItem, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments,
    GroupByExpr, Ident, JoinConstraint, JoinOperator, ObjectName, OrderByExpr, RenameSelectItem,
    Select, SelectItem, SetExpr, SetOperator, SetQuantifier, Statement, TableAlias, TableFactor,
    TableWithJoins, TopQuantity, Value, Visit, VisitMut, Visitor, VisitorMut,
    WildcardAdditionalOptions, WindowType,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

/// The parsed query [`build_project_taking`] hands over: `sqlparser`'s own type,
/// re-exported so a caller names exactly the version this crate parsed with.
pub use sqlparser::ast::Query;

/// Maps a table/model name to its output column names. Seeded with source
/// (external) tables; grown with each model's derived columns as a project builds.
pub type Catalog = BTreeMap<String, Vec<String>>;

/// The lineage derived for one model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelLineage {
    /// Model-level dependencies (referenced tables that are known models).
    pub depends_on: Vec<String>,
    /// Output columns with their (certain-only) upstream column refs.
    pub columns: Vec<Column>,
}

/// Parse `sql` and derive lineage for a single model.
///
/// * `known_models` — names that count as model dependencies (everything else
///   referenced, e.g. seed sources, is treated as external and excluded from
///   `depends_on`).
/// * `catalog` — known output columns per source/model, for wildcard expansion and
///   unqualified-reference resolution. An empty list declares a table without its
///   columns: they are unknown, exactly as for a table the catalog does not name.
pub fn analyze(
    sql: &str,
    known_models: &BTreeSet<String>,
    catalog: &Catalog,
) -> Result<ModelLineage> {
    analyze_with(sql, known_models, catalog, Folding::AsWritten)
}

/// [`analyze`], with every identifier read as the project's warehouse reads it
/// ([`Folding`]), as [`build_project_taking`] reads them, and the project's own volatile
/// functions declared ([`Reading`]); a [`Folding`] alone declares none. `catalog`'s
/// column names are read as they are given, so a caller folds a source's once
/// ([`Folding::fold_catalog`]); a model's are a folded build's already.
pub fn analyze_with(
    sql: &str,
    known_models: &BTreeSet<String>,
    catalog: &Catalog,
    reading: impl Into<Reading>,
) -> Result<ModelLineage> {
    let reading = reading.into();
    let folding = reading.folding;
    let mut query = parse_single_query(sql)?;
    folding.fold(&mut query);
    // One model: scan on a miss rather than index every name first — callers that
    // analyze model after model (freshet-dbt, the daemon's reparse) would otherwise
    // pay for the whole project on every call.
    lineage_of(
        &query,
        known_models,
        &Fold::scan(folding),
        catalog,
        &Fold::scan(folding),
        &Declared::of(&reading).with_sources(catalog),
    )
}

/// [`analyze`] over a parsed query, with the case-folded name indexes supplied: built
/// once per project by [`build_project`], rather than once per model.
fn lineage_of(
    query: &Query,
    known_models: &BTreeSet<String>,
    models_folded: &Fold,
    catalog: &Catalog,
    catalog_folded: &Fold,
    declared: &Declared,
) -> Result<ModelLineage> {
    let cx = Cx {
        catalog,
        catalog_folded,
        models: known_models,
        models_folded,
        declared,
    };
    let rel = analyze_query(query, &cx, &Locals::new(), None)?;
    let depends_on = referenced_models_in(
        query,
        known_models,
        models_folded,
        declared.schema.as_deref(),
    );
    // Scanned only when a column needs it: one whose refs analysis could not prove.
    let query_volatile =
        rel.cols.iter().any(|c| c.refs.is_none()) && calls_volatile(query, declared);
    Ok(ModelLineage {
        depends_on,
        columns: rel
            .cols
            .into_iter()
            .map(|c| c.into_column(query_volatile))
            .collect(),
    })
}

/// Build a fully-linked [`Project`] from `(name, sql)` pairs and a seed catalog of
/// source-table schemas. Resolves in dependency order so each model's output
/// columns are known before its downstreams are analyzed.
///
/// A table that is neither a model nor a source is planned as external; see
/// [`build_project_with`] to hear about it or refuse it.
pub fn build_project(models: &[(String, String)], sources: &Catalog) -> Result<Project> {
    build(models, sources, None, &Reading::default(), &mut |_, _| {}).map(|built| built.project)
}

/// What [`build_project_with`] does with a table that is neither a model nor a
/// declared source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Undeclared {
    /// Plan it as an external table, read but never a dependency, and report it on
    /// [`Built::undeclared`]. The default, because a project may read tables nobody
    /// declared.
    #[default]
    External,
    /// Refuse the project with [`UndeclaredTables`]: only a declared source is
    /// external. For CI, where a misspelled model must fail the build rather than
    /// become an external table that the plan runs beside the model it meant.
    Refuse,
}

/// A project, the tables its models read that it does not declare, and the
/// functions they call that Freshet does not know.
#[derive(Debug)]
pub struct Built {
    pub project: Project,
    /// Model by model, in the order the models were given.
    pub undeclared: Vec<UndeclaredTable>,
    /// Each call in a select list to a function that is neither built in nor declared
    /// ([`UnknownFunction`]), model by model in the order the models were given.
    /// Reported only when the build looks for undeclared tables, and never refused:
    /// most such functions are a project's own scalar ones.
    pub unknown_functions: Vec<UnknownFunction>,
}

/// A table a model reads that is neither a model nor a declared source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndeclaredTable {
    pub model: String,
    /// As the SQL writes it, qualified or not.
    pub table: String,
    /// The models and sources within one edit of it, ignoring case, closest first
    /// and at most three: what a typo most likely meant. Empty when nothing is.
    pub candidates: Vec<String>,
}

impl std::fmt::Display for UndeclaredTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "model `{}` reads `{}`, which is neither a model nor a declared source",
            self.model, self.table
        )?;
        let quoted: Vec<String> = self.candidates.iter().map(|c| format!("`{c}`")).collect();
        match quoted.as_slice() {
            [] => Ok(()),
            [one] => write!(f, ": did you mean {one}?"),
            [rest @ .., last] => write!(f, ": did you mean {} or {last}?", rest.join(", ")),
        }
    }
}

/// What [`Undeclared::Refuse`] fails with: every undeclared table at once, so one
/// run is enough to fix them all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndeclaredTables(pub Vec<UndeclaredTable>);

impl std::fmt::Display for UndeclaredTables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.as_slice() {
            [one] => write!(f, "{one}")?,
            all => {
                write!(
                    f,
                    "{} tables are neither models nor declared sources:",
                    all.len()
                )?;
                for t in all {
                    write!(f, "\n  {t}")?;
                }
            }
        }
        write!(
            f,
            "\n(a table read on purpose is declared as a source; an empty column list \
             declares it without its columns)"
        )
    }
}

impl std::error::Error for UndeclaredTables {}

/// [`build_project`], also reporting each table that is neither a model nor a
/// declared source, or refusing the project over them ([`Undeclared::Refuse`]).
pub fn build_project_with(
    models: &[(String, String)],
    sources: &Catalog,
    undeclared: Undeclared,
) -> Result<Built> {
    build(
        models,
        sources,
        Some(undeclared),
        &Reading::default(),
        &mut |_, _| {},
    )
}

/// [`build_project_with`], handing each model's parsed query to `take` as soon as
/// the build is done with it, rather than dropping it: for a caller that reads the
/// SQL again as a tree (the AST fingerprint, what a model reads), so it need not
/// parse every model a second time. At 100,000 models that second parse was 2 of
/// the 10 seconds a plan took. `undeclared: None` skips looking for undeclared
/// tables, as [`build_project`] does, and leaves [`Built::undeclared`] and
/// [`Built::unknown_functions`] empty.
///
/// Each query is handed over by value, and right after its own model is analyzed,
/// so `take` decides how long it lives: keeping the trees past the build cost more,
/// in fresh memory for everything allocated after it, than parsing them again did.
/// The query is what `sqlparser`'s generic dialect makes of the model's SQL, with
/// each identifier respelled as `reading`'s folding reads it ([`Folding::fold`]), which
/// is how the whole build reads it: what a model depends on, its columns' names and
/// lineage, and the tables it reads that the project does not declare. `reading` also
/// declares the project's own volatile functions ([`Reading`]); a [`Folding`] alone
/// declares none.
pub fn build_project_taking(
    models: &[(String, String)],
    sources: &Catalog,
    undeclared: Option<Undeclared>,
    reading: impl Into<Reading>,
    mut take: impl FnMut(&str, Query),
) -> Result<Built> {
    build(models, sources, undeclared, &reading.into(), &mut take)
}

/// What [`build_project_with`] reports for some of a project's models: each table
/// they read that is neither one of `models` (every model name in the project) nor a
/// declared source, with the names within one edit of it. For a caller that analyzes
/// part of a project again, as the daemon's incremental reparse does, and checks only
/// the models it parsed. A model's answer depends on nothing but its own SQL, the
/// model names and the sources, so it is the build's answer for that model, in the
/// order `checked` gives. A model that does not parse is an error, as it is to the
/// build.
///
/// `reading` is the project's: how it folds names, and its models' schema
/// ([`Reading::schema`]). A [`Folding`] alone reads as a project that declares no schema.
pub fn undeclared_in(
    checked: &[(&str, &str)],
    models: &BTreeSet<String>,
    sources: &Catalog,
    reading: impl Into<Reading>,
) -> Result<Vec<UndeclaredTable>> {
    let reading = reading.into();
    let folding = reading.folding;
    let declared = Declared::of(&reading).with_sources(sources);
    let mut unread = Vec::new();
    for &(name, sql) in checked {
        let mut q = parse_single_query(sql).with_context(|| format!("parsing model `{name}`"))?;
        folding.fold(&mut q);
        // A few models, so a scan on a miss rather than indexing every name first.
        unread_in(
            name,
            &q,
            models,
            &Fold::scan(folding),
            sources,
            &Fold::scan(folding),
            &declared,
            &mut unread,
        );
    }
    Ok(with_candidates(unread, models, sources))
}

/// What [`build_project_taking`] reports in [`Built::unknown_functions`] for some of a
/// project's models: each call in a select list to a function `reading` neither has
/// built in nor declares. A model's answer depends on its own SQL and the reading
/// alone, so it is the build's answer for that model, in the order `checked` gives.
/// For the daemon's incremental reparse, as [`undeclared_in`] is. A model that does
/// not parse is an error, as it is to the build.
pub fn unknown_functions_in(
    checked: &[(&str, &str)],
    reading: &Reading,
) -> Result<Vec<UnknownFunction>> {
    let declared = Declared::of(reading);
    let mut found = Vec::new();
    for &(name, sql) in checked {
        let mut q = parse_single_query(sql).with_context(|| format!("parsing model `{name}`"))?;
        reading.folding.fold(&mut q);
        unknown_calls_in(name, &q, &declared, &mut found);
    }
    Ok(found)
}

/// Each table `query`, model `name`'s, reads that resolves to neither a model nor a
/// declared source, as `(model, table as written, its last part)`. The one check
/// [`build_project_with`] and [`undeclared_in`] both make.
#[allow(clippy::too_many_arguments)]
fn unread_in<'n>(
    name: &'n str,
    query: &Query,
    known: &BTreeSet<String>,
    models_folded: &Fold,
    sources: &Catalog,
    catalog_folded: &Fold,
    declared: &Declared,
    unread: &mut Vec<(&'n str, String, String)>,
) {
    for table in tables_read(query) {
        let Some(last) = table.0.last() else { continue };
        // A table in another schema is no model, but may be a source declared by its
        // last name or under its schema.
        let declared_source = match declared.elsewhere(&table) {
            true => declared.qualified_source(&table).is_some(),
            false => !models_folded.resolve(known, last).is_empty(),
        };
        if !declared_source && catalog_folded.resolve(sources, last).is_empty() {
            unread.push((name, table.to_string(), last.value.clone()));
        }
    }
}

/// `check: None` skips looking for undeclared tables, which [`build_project`]
/// never reports: its callers, the benchmarks among them, pay nothing for it.
fn build(
    models: &[(String, String)],
    sources: &Catalog,
    check: Option<Undeclared>,
    reading: &Reading,
    take: &mut dyn FnMut(&str, Query),
) -> Result<Built> {
    let folding = reading.folding;
    let declared = Declared::of(reading).with_sources(sources);
    let mut known: BTreeSet<String> = BTreeSet::new();
    for (name, _) in models {
        if !known.insert(name.clone()) {
            bail!("duplicate model name `{name}`");
        }
    }

    let models_folded = Fold::index(&known, folding);
    let mut catalog_folded = Fold::index(sources.keys(), folding);

    // Pass 1: model-level deps only (no catalog needed) → topo order.
    let mut deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut parsed: BTreeMap<String, (Query, &String)> = BTreeMap::new();
    let mut unread: Vec<(&str, String, String)> = Vec::new();
    let mut unknown_functions: Vec<UnknownFunction> = Vec::new();
    for (name, sql) in models {
        let mut q = parse_single_query(sql).with_context(|| format!("parsing model `{name}`"))?;
        folding.fold(&mut q);
        deps.insert(
            name.clone(),
            referenced_models_in(&q, &known, &models_folded, declared.schema.as_deref()),
        );
        if check.is_some() {
            unread_in(
                name,
                &q,
                &known,
                &models_folded,
                sources,
                &catalog_folded,
                &declared,
                &mut unread,
            );
            unknown_calls_in(name, &q, &declared, &mut unknown_functions);
        }
        parsed.insert(name.clone(), (q, sql));
    }
    let undeclared = with_candidates(unread, &known, sources);
    if check == Some(Undeclared::Refuse) && !undeclared.is_empty() {
        return Err(UndeclaredTables(undeclared).into());
    }
    let order = topo_order(&known, &deps)?;

    // Pass 2: analyze in order, growing the catalog with each model's columns.
    let mut catalog: Catalog = sources.clone();
    folding.fold_catalog(&mut catalog);
    let mut built: Vec<Model> = Vec::with_capacity(models.len());
    for name in &order {
        // Removed, not borrowed: each tree is freed (or handed over) as soon as its
        // model is analyzed, so what is allocated next reuses its memory.
        let (query, sql) = parsed.remove(name).expect("the order lists known models");
        let lineage = lineage_of(
            &query,
            &known,
            &models_folded,
            &catalog,
            &catalog_folded,
            &declared,
        )
        .with_context(|| format!("analyzing model `{name}`"))?;
        take(name, query);
        catalog.insert(
            name.clone(),
            lineage.columns.iter().map(|c| c.name.clone()).collect(),
        );
        catalog_folded.insert(name);
        built.push(Model {
            name: name.clone(),
            sql: sql.clone(),
            materialization: Materialization::Table,
            columns: lineage.columns,
            depends_on: lineage.depends_on,
        });
    }
    Ok(Built {
        project: Project::from_models(built),
        undeclared,
        unknown_functions,
    })
}

// ---- identifier folding ----------------------------------------------------

/// How the warehouse a project runs on reads an identifier: which spellings name the
/// same table or column.
///
/// Folding only ever makes two spellings one when that warehouse resolves them to
/// the same name, so it can only stop a rebuild that changed nothing. Anything it is
/// not sure of stays as written, which keeps two spellings apart: a rebuild too
/// many, never one too few. A table read under a name folding respells matches every
/// model or source spelled like it in any case, so no table the name could be is lost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Folding {
    /// Names are compared as written. The default, for a project that does not say
    /// where it runs, and for BigQuery and Databricks: both keep an output column's
    /// name in the case it is written in, and BigQuery a table's.
    #[default]
    AsWritten,
    /// An unquoted name means its lower case, a quoted one is exact: PostgreSQL. And
    /// Redshift, which by default folds a quoted name too; keeping it exact only ever
    /// tells apart two spellings that are one.
    Lower,
    /// An unquoted name means its upper case, a quoted one is exact: Snowflake. Names
    /// are then spelled in upper case, as Snowflake stores them: an output column
    /// `id` is `ID`.
    Upper,
}

impl Folding {
    /// The warehouses whose names [`Folding::of_warehouse`] knows: `--sql`'s.
    pub const WAREHOUSES: [&'static str; 5] = [
        "postgres",
        "redshift",
        "snowflake",
        "bigquery",
        "databricks",
    ];

    /// How the warehouse named `name` (`--sql`'s name for it, which is also its dbt
    /// adapter's) reads identifiers, or `None` for a name this crate does not know.
    pub fn of_warehouse(name: &str) -> Option<Folding> {
        Warehouse::named(name).map(Warehouse::folding)
    }

    /// Respell `ident` as the name this warehouse stores for it, so that two
    /// identifiers it resolves to the same name are spelled alike, and two it tells
    /// apart are not: their values differ. Unquoted when an unquoted spelling means
    /// that name and reads back as it, quoted otherwise: a name no unquoted spelling
    /// reaches (`"Id"` on PostgreSQL, `"id"` on Snowflake), and one whose quotes are
    /// what keep it a name (`"a + b"`, `"null"`, `"current_date"`).
    ///
    /// An identifier with a character outside ASCII is left as written: warehouses
    /// differ on whether such a letter has a case, and which.
    pub fn respell(self, ident: &mut Ident) {
        if self == Folding::AsWritten || !ident.value.is_ascii() {
            return;
        }
        if ident.quote_style.is_none() {
            ident.value = self.fold_str(&ident.value);
        }
        ident.quote_style = if self.unquoted_means(&ident.value) && plain(&ident.value) {
            None
        } else {
            Some('"')
        };
    }

    /// The name a catalog's bare `name` (a source's column in `sources.json`, or in a
    /// dbt project's documentation) means: read as unquoted, as [`Folding::respell`]
    /// spells it. A name that could only be written quoted (`a b`) is kept.
    pub fn column(self, name: &str) -> String {
        if self == Folding::AsWritten || !name.is_ascii() || !plain(name) {
            name.to_string()
        } else {
            self.fold_str(name)
        }
    }

    /// Every column name of `catalog`, as [`Folding::column`] reads it. A catalog of
    /// sources is folded so before a folded query is analyzed against it.
    pub fn fold_catalog(self, catalog: &mut Catalog) {
        if self != Folding::AsWritten {
            for columns in catalog.values_mut() {
                for c in columns.iter_mut() {
                    *c = self.column(c);
                }
            }
        }
    }

    fn fold_str(self, name: &str) -> String {
        match self {
            Folding::AsWritten => name.to_string(),
            Folding::Lower => name.to_ascii_lowercase(),
            Folding::Upper => name.to_ascii_uppercase(),
        }
    }

    /// Whether an unquoted spelling of the stored name `name` means it.
    fn unquoted_means(self, name: &str) -> bool {
        self != Folding::AsWritten && name.is_ascii() && self.fold_str(name) == name
    }

    /// [`Folding::respell`] the identifiers of `query` that name a table, a column, an
    /// alias or a function: what decides what the query reads and what it names its
    /// output. Respelling is idempotent, so folding a folded query changes nothing.
    pub fn fold(self, query: &mut Query) {
        if self != Folding::AsWritten {
            let _ = VisitMut::visit(query, &mut Respell(self));
        }
    }
}

/// A warehouse Freshet reads SQL for: how it reads names ([`Warehouse::folding`]) and
/// which functions it has built in ([`Warehouse::is_builtin_function`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Warehouse {
    Postgres,
    Redshift,
    Snowflake,
    BigQuery,
    Databricks,
}

impl Warehouse {
    /// Every warehouse, in [`Folding::WAREHOUSES`]' order.
    pub const ALL: [Warehouse; 5] = [
        Warehouse::Postgres,
        Warehouse::Redshift,
        Warehouse::Snowflake,
        Warehouse::BigQuery,
        Warehouse::Databricks,
    ];

    /// The warehouse named `name` in any case (`--sql`'s name for it, which is also its
    /// dbt adapter's), or `None` for a name this crate does not know.
    pub fn named(name: &str) -> Option<Warehouse> {
        Warehouse::ALL
            .into_iter()
            .find(|w| w.name().eq_ignore_ascii_case(name))
    }

    /// `--sql`'s name for it: one of [`Folding::WAREHOUSES`].
    pub fn name(self) -> &'static str {
        match self {
            Warehouse::Postgres => "postgres",
            Warehouse::Redshift => "redshift",
            Warehouse::Snowflake => "snowflake",
            Warehouse::BigQuery => "bigquery",
            Warehouse::Databricks => "databricks",
        }
    }

    /// How it reads an identifier.
    pub fn folding(self) -> Folding {
        match self {
            Warehouse::Postgres | Warehouse::Redshift => Folding::Lower,
            Warehouse::Snowflake => Folding::Upper,
            Warehouse::BigQuery | Warehouse::Databricks => Folding::AsWritten,
        }
    }
}

/// How a build reads a project beyond its SQL: how its warehouse reads names and which
/// functions it has built in, and which of the project's own functions are volatile or
/// return rows. Made from a [`Folding`] alone, so a caller with no function to declare
/// passes its folding as before.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    pub folding: Folding,
    /// The warehouse the project runs on, when it says ([`Reading::of_warehouse`]):
    /// which functions are built in. A call in a select list is then to a built-in only
    /// if that warehouse has one of its name, and a call qualified by a schema only if
    /// the schema is where it keeps them ([`UnknownFunction`]). With none, a function
    /// any warehouse Freshet reads has built in counts.
    pub warehouse: Option<Warehouse>,
    /// Functions the project declares volatile, beside [`is_volatile_function`]'s list:
    /// its own, which SQL alone cannot tell from a deterministic one. A column that calls
    /// one is [`volatile`](freshet_core::Column::volatile) as if it called `random()`.
    ///
    /// Each is a name as the SQL calls it, qualified or not (`analytics.random_bucket`,
    /// `"Draw"`). A call matches by its last name, in any case, so a function of that
    /// name in another schema counts too: a rebuild too many, never one too few. A
    /// name that is empty matches nothing.
    pub volatile_functions: BTreeSet<String>,
    /// Functions the project declares set-returning, beside
    /// [`is_set_returning_function`]'s list: its own table functions, which SQL alone
    /// cannot tell from a function of one value. Called in a projection, one makes
    /// rows, so every other column of that SELECT reads what it reads, and the column
    /// proof keeps an edit to it from narrowing to its own column. Names match as
    /// [`Reading::volatile_functions`] do.
    pub set_returning_functions: BTreeSet<String>,
    /// Functions the project declares return one value, beside the warehouses' own
    /// ([`is_builtin_function`]): its scalar and aggregate functions. Declaring one
    /// changes no plan; it says the function returns no rows, so a call to it in a
    /// select list is not [`Built::unknown_functions`]'. Names match as
    /// [`Reading::volatile_functions`] do.
    pub scalar_functions: BTreeSet<String>,
    /// The schema the project's models are built in (`analytics`), when it says. A
    /// table named with a schema (`elsewhere.stg_orders`, `db.elsewhere.stg_orders`)
    /// whose schema is another is then no model, whatever its last name: it resolves
    /// as a source, or as a table outside the project. A name without a schema, and
    /// every name in a project that declares none, resolves by its last name, as a
    /// warehouse's search path may find a model under it. Schemas compare in any case,
    /// so only one that is surely another counts: `Analytics.stg_orders` is still the
    /// model. An empty name declares nothing.
    pub schema: Option<String>,
}

impl Reading {
    /// Names read as `folding` reads them, with no warehouse said and no function
    /// declared.
    pub fn new(folding: Folding) -> Self {
        Reading {
            folding,
            warehouse: None,
            volatile_functions: BTreeSet::new(),
            set_returning_functions: BTreeSet::new(),
            scalar_functions: BTreeSet::new(),
            schema: None,
        }
    }

    /// Names and built-in functions read as `warehouse` reads them
    /// ([`Reading::warehouse`]), with no function declared.
    pub fn of_warehouse(warehouse: Warehouse) -> Self {
        Reading {
            warehouse: Some(warehouse),
            ..Reading::new(warehouse.folding())
        }
    }

    /// The same reading, with `names` declared volatile too
    /// ([`Reading::volatile_functions`]).
    pub fn with_volatile_functions<S: Into<String>>(
        mut self,
        names: impl IntoIterator<Item = S>,
    ) -> Self {
        self.volatile_functions
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// The same reading, with `names` declared set-returning too
    /// ([`Reading::set_returning_functions`]).
    pub fn with_set_returning_functions<S: Into<String>>(
        mut self,
        names: impl IntoIterator<Item = S>,
    ) -> Self {
        self.set_returning_functions
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// The same reading, with `names` declared to return one value too
    /// ([`Reading::scalar_functions`]).
    pub fn with_scalar_functions<S: Into<String>>(
        mut self,
        names: impl IntoIterator<Item = S>,
    ) -> Self {
        self.scalar_functions
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// The same reading, with its models built in `schema` ([`Reading::schema`]).
    pub fn with_schema(mut self, schema: impl Into<String>) -> Self {
        self.schema = Some(schema.into());
        self
    }

    /// Whether `name` names a schema, and one other than the models' (see
    /// [`Reading::schema`]): then it is no model.
    pub fn in_another_schema(&self, name: &ObjectName) -> bool {
        in_another_schema(name, self.schema.as_deref())
    }
}

/// [`Reading::in_another_schema`], for a declared `schema`.
fn in_another_schema(name: &ObjectName, schema: Option<&str>) -> bool {
    let schema = match schema.map(str::trim) {
        Some(schema) if !schema.is_empty() => schema,
        _ => return false,
    };
    match name.0.as_slice() {
        [.., qualifier, _] => qualifier.value.to_lowercase() != schema.to_lowercase(),
        _ => false,
    }
}

impl From<Folding> for Reading {
    fn from(folding: Folding) -> Self {
        Reading::new(folding)
    }
}

impl From<&Reading> for Reading {
    fn from(reading: &Reading) -> Self {
        reading.clone()
    }
}

/// What a call is matched against: each name a [`Reading`] declares, by its last part,
/// lowercased.
#[derive(Default)]
struct Declared {
    /// The project's warehouse ([`Reading::warehouse`]): which functions are built in.
    warehouse: Option<Warehouse>,
    volatile: BTreeSet<String>,
    rows: SetReturning,
    scalar: BTreeSet<String>,
    /// The models' schema ([`Reading::schema`]).
    schema: Option<String>,
    /// The sources declared under a schema (`elsewhere.stg_orders`), by that name in
    /// lower case. Only a table in another schema than the models' is looked up here.
    qualified: BTreeMap<String, String>,
}

impl Declared {
    fn of(reading: &Reading) -> Self {
        Declared {
            warehouse: reading.warehouse,
            volatile: last_names(&reading.volatile_functions),
            rows: SetReturning::of(reading),
            scalar: last_names(&reading.scalar_functions),
            schema: reading.schema.clone(),
            qualified: BTreeMap::new(),
        }
    }

    /// The same, with `sources`' names that carry a schema. Kept only when a schema is
    /// declared, since nothing else looks them up.
    fn with_sources(mut self, sources: &Catalog) -> Self {
        if self.schema.is_some() {
            self.qualified = sources
                .keys()
                .filter(|name| name.contains('.'))
                .map(|name| (name.to_lowercase(), name.clone()))
                .collect();
        }
        self
    }

    /// Whether `name` is in a schema other than the models': [`Reading::schema`].
    fn elsewhere(&self, name: &ObjectName) -> bool {
        in_another_schema(name, self.schema.as_deref())
    }

    /// The source declared as `name`'s schema and last name (`elsewhere.stg_orders`),
    /// compared in any case: a table in another schema may be declared so, where a
    /// model takes its last name.
    fn qualified_source(&self, name: &ObjectName) -> Option<&String> {
        let [.., schema, table] = name.0.as_slice() else {
            return None;
        };
        if self.qualified.is_empty() {
            return None;
        }
        self.qualified
            .get(&format!("{}.{}", schema.value, table.value).to_lowercase())
    }

    /// Whether a function whose last name is `name` is one the project declared
    /// volatile.
    fn volatile(&self, name: &str) -> bool {
        !self.volatile.is_empty() && self.volatile.contains(&name.to_lowercase())
    }

    /// Whether Freshet knows whether a call to `name` returns rows: it is to a built-in
    /// of the project's warehouse ([`is_builtin_call`]), set-returning (built in or
    /// declared, under any schema), Oracle's `DBMS_RANDOM`, or declared scalar.
    /// Declaring it volatile says nothing about its rows.
    fn knows(&self, name: &ObjectName) -> bool {
        let Some(last) = name.0.last() else {
            return true;
        };
        is_builtin_call(name, self.warehouse)
            || self.rows.contains(&last.value)
            || (!self.scalar.is_empty() && self.scalar.contains(&last.value.to_lowercase()))
            || name
                .0
                .iter()
                .any(|part| part.value.eq_ignore_ascii_case("dbms_random"))
    }
}

/// The functions a [`Reading`] counts as set-returning: [`is_set_returning_function`]'s
/// and the project's own ([`Reading::set_returning_functions`]). Made once per reading,
/// since a declared name is read as SQL.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetReturning(BTreeSet<String>);

impl SetReturning {
    pub fn of(reading: &Reading) -> Self {
        SetReturning(last_names(&reading.set_returning_functions))
    }

    /// Whether a function whose last name is `name` (any case) returns rows.
    pub fn contains(&self, name: &str) -> bool {
        is_set_returning_function(name)
            || (!self.0.is_empty() && self.0.contains(&name.to_lowercase()))
    }
}

/// The last part of each name, lowercased ([`last_name`]); an empty one is left out.
fn last_names(names: &BTreeSet<String>) -> BTreeSet<String> {
    names.iter().filter_map(|name| last_name(name)).collect()
}

/// The last part of a function's name as a declaration writes it, lowercased: read as
/// SQL reads a name, so a quoted part keeps a dot it holds; as written when it does not
/// read as one.
fn last_name(name: &str) -> Option<String> {
    let parsed = Parser::new(&GenericDialect {})
        .try_with_sql(name)
        .and_then(|mut p| {
            let object = p.parse_object_name(false)?;
            p.expect_token(&sqlparser::tokenizer::Token::EOF)?;
            Ok(object)
        });
    let last = match parsed {
        Ok(object) => object.0.last().map(|i| i.value.clone()),
        Err(_) => Some(name.trim().to_string()),
    };
    last.filter(|l| !l.is_empty()).map(|l| l.to_lowercase())
}

/// The words that, unquoted, the parser reads as a value or a call rather than a
/// name, and that print as the bare word: a column named one prints only quoted
/// unlike them.
const EXPRESSION_WORDS: [&str; 12] = [
    "TRUE",
    "FALSE",
    "NULL",
    "CURRENT_CATALOG",
    "CURRENT_USER",
    "SESSION_USER",
    "USER",
    "CURRENT_TIMESTAMP",
    "CURRENT_TIME",
    "CURRENT_DATE",
    "LOCALTIME",
    "LOCALTIMESTAMP",
];

/// Whether `name`, unquoted, prints as no other expression: an identifier's
/// characters, and none of [`EXPRESSION_WORDS`].
fn plain(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        && !EXPRESSION_WORDS
            .iter()
            .any(|w| w.eq_ignore_ascii_case(name))
}

/// The walk behind [`Folding::fold`].
struct Respell(Folding);

impl Respell {
    fn name(&self, name: &mut ObjectName) {
        name.0.iter_mut().for_each(|i| self.0.respell(i));
    }

    fn alias(&self, alias: &mut TableAlias) {
        self.0.respell(&mut alias.name);
        alias.columns.iter_mut().for_each(|i| self.0.respell(i));
    }

    /// The columns `* EXCLUDE`, `EXCEPT`, `REPLACE` and `RENAME` name, which are no
    /// expressions for the walk to visit.
    fn wildcard(&self, opts: &mut WildcardAdditionalOptions) {
        match &mut opts.opt_exclude {
            Some(ExcludeSelectItem::Single(i)) => self.0.respell(i),
            Some(ExcludeSelectItem::Multiple(is)) => is.iter_mut().for_each(|i| self.0.respell(i)),
            None => {}
        }
        if let Some(except) = &mut opts.opt_except {
            self.0.respell(&mut except.first_element);
            except
                .additional_elements
                .iter_mut()
                .for_each(|i| self.0.respell(i));
        }
        if let Some(replace) = &mut opts.opt_replace {
            for el in &mut replace.items {
                self.0.respell(&mut el.column_name);
            }
        }
        let renames = match &mut opts.opt_rename {
            Some(RenameSelectItem::Single(r)) => std::slice::from_mut(r),
            Some(RenameSelectItem::Multiple(rs)) => rs.as_mut_slice(),
            None => &mut [],
        };
        for r in renames {
            self.0.respell(&mut r.ident);
            self.0.respell(&mut r.alias);
        }
    }

    /// The SELECTs `body` is made of, but not those of a parenthesized query, which
    /// the walk visits as a query of its own.
    fn selects(&self, body: &mut SetExpr) {
        match body {
            SetExpr::Select(select) => {
                for item in &mut select.projection {
                    match item {
                        SelectItem::ExprWithAlias { alias, .. } => self.0.respell(alias),
                        SelectItem::QualifiedWildcard(name, opts) => {
                            self.name(name);
                            self.wildcard(opts);
                        }
                        SelectItem::Wildcard(opts) => self.wildcard(opts),
                        SelectItem::UnnamedExpr(_) => {}
                    }
                }
                for join in select.from.iter_mut().flat_map(|t| &mut t.joins) {
                    let constraint = match &mut join.join_operator {
                        JoinOperator::Inner(c)
                        | JoinOperator::LeftOuter(c)
                        | JoinOperator::RightOuter(c)
                        | JoinOperator::FullOuter(c)
                        | JoinOperator::LeftSemi(c)
                        | JoinOperator::RightSemi(c)
                        | JoinOperator::LeftAnti(c)
                        | JoinOperator::RightAnti(c) => c,
                        _ => continue,
                    };
                    if let JoinConstraint::Using(columns) = constraint {
                        columns.iter_mut().for_each(|i| self.0.respell(i));
                    }
                }
                for window in &mut select.named_window {
                    self.0.respell(&mut window.0);
                }
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.selects(left);
                self.selects(right);
            }
            _ => {}
        }
    }
}

impl VisitorMut for Respell {
    type Break = ();

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        for cte in query.with.iter_mut().flat_map(|w| &mut w.cte_tables) {
            self.alias(&mut cte.alias);
        }
        self.selects(&mut query.body);
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &mut ObjectName) -> ControlFlow<()> {
        self.name(relation);
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, table_factor: &mut TableFactor) -> ControlFlow<()> {
        let alias = match table_factor {
            TableFactor::Table { alias, .. }
            | TableFactor::Derived { alias, .. }
            | TableFactor::NestedJoin { alias, .. }
            | TableFactor::TableFunction { alias, .. }
            | TableFactor::Function { alias, .. }
            | TableFactor::UNNEST { alias, .. }
            | TableFactor::JsonTable { alias, .. }
            | TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. } => alias,
        };
        if let Some(alias) = alias {
            self.alias(alias);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::Identifier(ident) => self.0.respell(ident),
            Expr::CompoundIdentifier(idents) => idents.iter_mut().for_each(|i| self.0.respell(i)),
            Expr::QualifiedWildcard(name) => self.name(name),
            // `CURRENT_DATE`, `USER` and the like: a word, not a name, in one spelling
            // so no case of it reads as another, nor as a column named like it.
            Expr::Function(f) if matches!(f.args, FunctionArguments::None) => {
                f.name
                    .0
                    .iter_mut()
                    .for_each(|i| i.value.make_ascii_uppercase());
            }
            Expr::Function(f) => {
                self.name(&mut f.name);
                if let Some(WindowType::NamedWindow(window)) = &mut f.over {
                    self.0.respell(window);
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

// ---- parsing helpers -------------------------------------------------------

fn parse_single_query(sql: &str) -> Result<Query> {
    let mut stmts =
        Parser::parse_sql(&GenericDialect {}, sql).map_err(|e| anyhow!("SQL parse error: {e}"))?;
    if stmts.len() != 1 {
        bail!("expected exactly one statement, got {}", stmts.len());
    }
    match stmts.pop().unwrap() {
        Statement::Query(q) => Ok(*q),
        other => bail!("expected a SELECT query, got: {other}"),
    }
}

/// Referenced tables (anywhere in the query) that are known models. Reliable basis
/// for `depends_on`.
///
/// A **top-level** CTE hides a same-named model exactly where SQL resolves the name
/// to the CTE: in the main query, and — unless `WITH RECURSIVE` — only in the CTEs
/// *after* it. Its own body and the CTEs before it read the real model, which is the
/// dbt "import CTE" (`with orders as (select … from orders)`). Getting that wrong is
/// the one error class this planner must never make: the model would carry no edge
/// to `orders`, so a change to `orders` would never rebuild it.
///
/// A qualified name (`analytics.orders`) never resolves to a CTE. We deliberately do
/// **not** exclude *nested* CTE names: a nested CTE named like a real model would
/// otherwise hide that model's dependency in an outer scope. The cost is at-worst
/// over-attribution when a nested CTE shadows a model name (a harmless extra
/// rebuild).
#[cfg(test)]
fn referenced_models(query: &Query, known_models: &BTreeSet<String>) -> Vec<String> {
    referenced_models_in(query, known_models, &Fold::scan(Folding::AsWritten), None)
}

/// The models `query` reads: each table named by a model's name, but one a CTE shadows
/// or, where the project declares its models' `schema`, one in another schema.
fn referenced_models_in(
    query: &Query,
    known_models: &BTreeSet<String>,
    folded: &Fold,
    schema: Option<&str>,
) -> Vec<String> {
    let mut found: BTreeSet<String> = BTreeSet::new();
    let mut visit = |node: &dyn VisitRelations, shadow: &[&Ident]| {
        node.each_relation(&mut |name: &ObjectName| {
            if let [single] = name.0.as_slice() {
                if shadow.iter().any(|cte| same_ident(cte, single)) {
                    return;
                }
            }
            if in_another_schema(name, schema) {
                return;
            }
            if let Some(last) = name.0.last() {
                found.extend(folded.resolve(known_models, last));
            }
        });
    };
    match &query.with {
        None => visit(query, &[]),
        Some(with) => {
            let ctes: Vec<&Ident> = with.cte_tables.iter().map(|c| &c.alias.name).collect();
            for (i, cte) in with.cte_tables.iter().enumerate() {
                let visible = if with.recursive {
                    &ctes[..]
                } else {
                    &ctes[..i]
                };
                visit(&*cte.query, visible);
            }
            let mut rest = query.clone();
            rest.with = None;
            visit(&rest, &ctes[..]);
        }
    }
    found.into_iter().collect()
}

/// Object-safe access to `visit_relations` for the few node types walked above.
trait VisitRelations {
    fn each_relation(&self, f: &mut dyn FnMut(&ObjectName));
}

impl VisitRelations for Query {
    fn each_relation(&self, f: &mut dyn FnMut(&ObjectName)) {
        let _ = sqlparser::ast::visit_relations(self, |name| {
            f(name);
            ControlFlow::<()>::Continue(())
        });
    }
}

/// Two identifiers that SQL resolves to the same name: equal, or equal ignoring case
/// when neither is quoted (unquoted identifiers are case-insensitive).
fn same_ident(a: &Ident, b: &Ident) -> bool {
    a.value == b.value
        || (a.quote_style.is_none()
            && b.quote_style.is_none()
            && a.value.eq_ignore_ascii_case(&b.value))
}

// ---- undeclared tables -----------------------------------------------------

/// Each table `query` reads that SQL resolves to no CTE, once, as written: the
/// names a project must know as a model or a declared source. A table function
/// (`FROM f(…)`) is not a table.
///
/// CTEs are scoped exactly as SQL scopes them: visible to the CTEs after them (to
/// their own body too under `WITH RECURSIVE`), to the main query, and to every
/// query nested inside those. [`referenced_models_in`] can afford to ignore nested
/// CTEs because it may over-attribute; here a CTE taken for a table is a false
/// refusal, and a table taken for a CTE is a typo never reported.
fn tables_read(query: &Query) -> Vec<ObjectName> {
    let mut walk = TablesRead::default();
    let _ = query.visit(&mut walk);
    walk.found
}

#[derive(Default)]
struct TablesRead {
    /// One per query being walked, innermost last.
    scopes: Vec<CteScope>,
    found: Vec<ObjectName>,
}

struct CteScope {
    names: Vec<Ident>,
    /// Each CTE's body, to recognize it when the walk enters it. Compared by
    /// address only, never read through.
    bodies: Vec<*const Query>,
    recursive: bool,
    /// How many of `names` are in scope: all of them, except while walking a CTE
    /// body, which sees only the CTEs before it.
    visible: usize,
}

impl Visitor for TablesRead {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if let Some(outer) = self.scopes.last_mut() {
            if let Some(i) = outer.bodies.iter().position(|b| std::ptr::eq(*b, query)) {
                outer.visible = if outer.recursive {
                    outer.names.len()
                } else {
                    i
                };
            }
        }
        let ctes = query
            .with
            .as_ref()
            .map(|w| &w.cte_tables[..])
            .unwrap_or_default();
        self.scopes.push(CteScope {
            names: ctes.iter().map(|c| c.alias.name.clone()).collect(),
            bodies: ctes.iter().map(|c| &*c.query as *const Query).collect(),
            recursive: query.with.as_ref().is_some_and(|w| w.recursive),
            visible: ctes.len(),
        });
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        self.scopes.pop();
        if let Some(outer) = self.scopes.last_mut() {
            if outer.bodies.iter().any(|b| std::ptr::eq(*b, query)) {
                outer.visible = outer.names.len();
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        let TableFactor::Table {
            name, args: None, ..
        } = factor
        else {
            return ControlFlow::Continue(());
        };
        // Only an unqualified name can be a CTE.
        let cte = match name.0.as_slice() {
            [single] => self
                .scopes
                .iter()
                .any(|s| s.names[..s.visible].iter().any(|n| same_ident(n, single))),
            _ => false,
        };
        if !cte && !self.found.contains(name) {
            self.found.push(name.clone());
        }
        ControlFlow::Continue(())
    }
}

/// Attach to each `(model, table as written, its last part)` the models and sources
/// spelled closest to that last part, computed once per distinct name.
fn with_candidates(
    unread: Vec<(&str, String, String)>,
    models: &BTreeSet<String>,
    sources: &Catalog,
) -> Vec<UndeclaredTable> {
    if unread.is_empty() {
        return Vec::new();
    }
    let index = Spellings::of(models.iter().chain(sources.keys()));
    let mut seen: BTreeMap<String, Vec<String>> = BTreeMap::new();
    unread
        .into_iter()
        .map(|(model, table, last)| {
            let candidates = seen
                .entry(last)
                .or_insert_with_key(|last| index.within_one_edit(last))
                .clone();
            UndeclaredTable {
                model: model.to_string(),
                table,
                candidates,
            }
        })
        .collect()
}

/// Every model and source name, findable by any name one edit away from it.
///
/// One edit (an insertion, a deletion, a substitution or an adjacent swap,
/// ignoring case) is what a typo almost always is, and it can be indexed: two
/// names within one edit share a spelling with at most one character deleted from
/// each. So each name is filed under itself and each of its one-deletions, and a
/// lookup costs the length of the name looked up, not the size of the project.
/// Comparing every undeclared table with every model is quadratic, and a project
/// of 100,000 models reading 2,000 undeclared tables spent over a minute on it.
struct Spellings<'a> {
    names: Vec<(Vec<char>, &'a String)>,
    /// A spelling's hash → the names filed under it. Collisions are harmless: every
    /// hit is checked with [`edits_within`].
    filed: std::collections::HashMap<u64, Vec<u32>>,
}

impl<'a> Spellings<'a> {
    fn of(names: impl Iterator<Item = &'a String>) -> Self {
        let mut index = Spellings {
            names: Vec::new(),
            filed: std::collections::HashMap::new(),
        };
        for name in names.collect::<BTreeSet<_>>() {
            let lower: Vec<char> = name.to_lowercase().chars().collect();
            let at = u32::try_from(index.names.len()).expect("fewer than 2^32 names");
            for key in spellings(&lower) {
                let slot = index.filed.entry(key).or_default();
                if slot.last() != Some(&at) {
                    slot.push(at);
                }
            }
            index.names.push((lower, name));
        }
        index
    }

    /// The names within one edit of `table`, closest first, at most three.
    fn within_one_edit(&self, table: &str) -> Vec<String> {
        let want: Vec<char> = table.to_lowercase().chars().collect();
        let hits: BTreeSet<u32> = spellings(&want)
            .filter_map(|key| self.filed.get(&key))
            .flatten()
            .copied()
            .collect();
        let mut close: Vec<(usize, &String)> = hits
            .into_iter()
            .filter_map(|at| {
                let (lower, name) = &self.names[at as usize];
                Some((edits_within(&want, lower, 1)?, *name))
            })
            .collect();
        close.sort();
        close.truncate(3);
        close.into_iter().map(|(_, n)| n.clone()).collect()
    }
}

/// The hashes of `word` and of each spelling of it with one character deleted.
fn spellings(word: &[char]) -> impl Iterator<Item = u64> + '_ {
    use std::hash::{Hash, Hasher};
    (0..=word.len()).map(move |skip| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for (i, c) in word.iter().enumerate() {
            if i != skip {
                c.hash(&mut h);
            }
        }
        h.finish()
    })
}

/// The edit distance from `a` to `b` — insertions, deletions, substitutions and
/// adjacent swaps — when it is at most `bound`.
///
/// Only the cells within `bound` of the diagonal can stay within `bound`, and once
/// a whole row exceeds it so does every later row: a name far from `a` is given up
/// on in a few characters, which is what makes checking every model affordable.
fn edits_within(a: &[char], b: &[char], bound: usize) -> Option<usize> {
    if a.len().abs_diff(b.len()) > bound {
        return None;
    }
    let over = bound + 1;
    // Rows of the optimal-string-alignment table: two back, one back, this one.
    let mut before = vec![over; b.len() + 1];
    let mut prev: Vec<usize> = (0..=b.len()).map(|j| j.min(over)).collect();
    let mut row = vec![over; b.len() + 1];
    for i in 1..=a.len() {
        row.fill(over);
        row[0] = i.min(over);
        let mut least = row[0];
        for j in i.saturating_sub(bound).max(1)..=(i + bound).min(b.len()) {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut d = (prev[j] + 1).min(row[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(before[j - 2] + 1);
            }
            row[j] = d.min(over);
            least = least.min(row[j]);
        }
        if least > bound {
            return None;
        }
        std::mem::swap(&mut before, &mut prev);
        std::mem::swap(&mut prev, &mut row);
    }
    let d = prev[b.len()];
    (d <= bound).then_some(d)
}

/// A set of names a relation can resolve to: the models, or the catalog's tables.
trait NameSet {
    fn has(&self, name: &str) -> bool;
    fn each(&self) -> Box<dyn Iterator<Item = &String> + '_>;
}

impl NameSet for BTreeSet<String> {
    fn has(&self, name: &str) -> bool {
        self.contains(name)
    }
    fn each(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        Box::new(self.iter())
    }
}

impl<V> NameSet for BTreeMap<String, V> {
    fn has(&self, name: &str) -> bool {
        self.contains_key(name)
    }
    fn each(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        Box::new(self.keys())
    }
}

/// How a name is matched against a set of model or source names, which are spelled
/// as their files and declarations are, not as any warehouse stores them.
struct Fold {
    /// `Some`: an index built once for a whole project ([`build_project`]). `None`:
    /// scan the set, with no set-up, which is right for one model at a time.
    index: Option<Folded>,
    /// How the names being matched were respelled.
    folding: Folding,
}

impl Fold {
    fn index<'a>(names: impl IntoIterator<Item = &'a String>, folding: Folding) -> Self {
        Fold {
            index: Some(Folded::of(names)),
            folding,
        }
    }

    fn scan(folding: Folding) -> Self {
        Fold {
            index: None,
            folding,
        }
    }

    /// Keep an index current as its set grows. A scan reads the set itself.
    fn insert(&mut self, name: &str) {
        if let Some(index) = &mut self.index {
            index.insert(name);
        }
    }

    /// `ident` resolved against `set`. As written: exact first; an unquoted name also
    /// matches case-insensitively. Respelled, a name an unquoted spelling means
    /// matches every name spelled like it in any case, the exact one too: which of
    /// them the warehouse stores under it is the runner's choice, so all of them are
    /// what it may read. An ambiguous match returns every match.
    fn resolve(&self, set: &impl NameSet, ident: &Ident) -> Vec<String> {
        if !self.folding.unquoted_means(&ident.value) {
            if set.has(&ident.value) {
                return vec![ident.value.clone()];
            }
            if ident.quote_style.is_some() {
                return Vec::new();
            }
        }
        match &self.index {
            Some(index) => index.get(&ident.value),
            None => set
                .each()
                .filter(|n| n.eq_ignore_ascii_case(&ident.value))
                .cloned()
                .collect(),
        }
    }
}

/// A case-folded index of names, for resolving unquoted identifiers, since
/// `FROM Orders` reads the model `orders` on every warehouse that folds identifiers.
/// Built once per project, not per model.
#[derive(Default)]
struct Folded(BTreeMap<String, Vec<String>>);

impl Folded {
    fn of<'a>(names: impl IntoIterator<Item = &'a String>) -> Self {
        let mut folded = Folded::default();
        for n in names {
            folded.insert(n);
        }
        folded
    }

    fn insert(&mut self, name: &str) {
        let slot = self.0.entry(name.to_ascii_lowercase()).or_default();
        if !slot.iter().any(|n| n == name) {
            slot.push(name.to_string());
        }
    }

    fn get(&self, name: &str) -> Vec<String> {
        self.0
            .get(&name.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default()
    }
}

// ---- column lineage --------------------------------------------------------

/// What a column's value — or a relation's set of rows — was proven to depend on.
/// `None` is "not proven": the planner must assume it depends on everything the
/// model reads. Merging never shrinks it: anything merged with `None` is `None`.
type Refs = Option<BTreeSet<ColumnRef>>;

fn merge(into: &mut Refs, from: &Refs) {
    match (into.as_mut(), from) {
        (Some(a), Some(b)) => a.extend(b.iter().cloned()),
        _ => *into = None,
    }
}

fn certain() -> Refs {
    Some(BTreeSet::new())
}

/// A column as analysis sees it.
#[derive(Clone, Debug)]
struct LCol {
    name: String,
    refs: Refs,
}

impl LCol {
    /// The column the planner sees: the marker of a volatile call taken out of its
    /// refs and made its [`volatile`](Column::volatile) flag. A column whose refs were
    /// lost to uncertainty lost that marker with them, so it is volatile when
    /// `query_volatile`: the query calls a volatile function anywhere.
    fn into_column(self, query_volatile: bool) -> Column {
        let Some(mut refs) = self.refs else {
            return Column::new(self.name, Vec::new()).with_volatile(query_volatile);
        };
        // The marker names no table and no column, so it sorts first. Taking it off
        // the front leaves an iterator of known length, and `collect` allocates the
        // column's refs once, at their size. A filtered collect grows each vector from
        // four and leaves it over-allocated: that was most of 0.4.0's slowdown at
        // 100,000 models.
        let volatile = refs.first().is_some_and(is_volatile_marker);
        if volatile {
            refs.pop_first();
        }
        Column::new(self.name, refs.into_iter().collect()).with_volatile(volatile)
    }
}

/// What a call to a volatile function reads, among a column's refs: a reference to no
/// model, which analysis carries wherever the call's value or its rows go — through
/// CTEs, derived tables, set operations, subqueries and every row-deciding clause —
/// exactly as it carries a real column. [`LCol::into_column`] takes it out again. No
/// table is named with no characters, so it is never mistaken for one.
fn volatile_marker() -> ColumnRef {
    ColumnRef::new(String::new(), String::new())
}

fn is_volatile_marker(r: &ColumnRef) -> bool {
    r.model.is_empty() && r.column.is_empty()
}

/// A relation analysis produced: a CTE, a derived table, a whole query.
///
/// `rows` is what decides which rows it has. Every column's `refs` covers it — each
/// column holds some ref to every model its rows come from, and every row-deciding
/// ref — so a column read from this relation carries its row set along.
#[derive(Clone, Debug)]
struct Rel {
    cols: Vec<LCol>,
    rows: Refs,
}

impl Rel {
    /// Keep the column names; prove nothing.
    fn uncertain(mut self) -> Self {
        for c in &mut self.cols {
            c.refs = None;
        }
        self.rows = None;
        self
    }

    /// Add refs that decide the rows of the whole relation, so to every column too.
    fn add_row_refs(&mut self, refs: &Refs) {
        merge(&mut self.rows, refs);
        for c in &mut self.cols {
            merge(&mut c.refs, refs);
        }
    }
}

/// The CTEs in scope, innermost last: a nested `WITH` shadows an outer CTE of the
/// same name. Keyed by the declared identifier, quotes included, so a lookup resolves
/// a name exactly as SQL does.
type Locals = Vec<(Ident, Rel)>;

fn local<'l>(locals: &'l Locals, name: &Ident) -> Option<&'l Rel> {
    locals
        .iter()
        .rev()
        .find(|(cte, _)| same_ident(cte, name))
        .map(|(_, rel)| rel)
}

/// What every analysis step needs to look up.
struct Cx<'a> {
    catalog: &'a Catalog,
    catalog_folded: &'a Fold,
    models: &'a BTreeSet<String>,
    models_folded: &'a Fold,
    /// The project's own volatile functions ([`Reading::volatile_functions`]).
    declared: &'a Declared,
}

/// A source visible in a FROM clause, under some alias.
struct Source {
    alias: String,
    kind: SourceKind,
}

enum SourceKind {
    /// A real table/model: refs attribute to `name`. `known` lists its columns when
    /// the catalog has them (enables wildcard + unqualified resolution).
    Real {
        name: String,
        known: Option<Vec<String>>,
    },
    /// A CTE or derived table: its columns already carry resolved real upstreams.
    Local(Rel),
    /// Rows from something whose columns SQL alone does not tell us: a table
    /// function, `UNNEST`, `PIVOT`, a recursive reference. Nothing through it is
    /// proven.
    Opaque,
}

/// Which scope sources a set of refs reached, by index.
type Touched = BTreeSet<usize>;

/// A resolved expression: its refs and the sources they came through.
struct Resolved {
    refs: Refs,
    touched: Touched,
}

impl Resolved {
    fn certain() -> Self {
        Self {
            refs: certain(),
            touched: Touched::new(),
        }
    }

    fn uncertain() -> Self {
        Self {
            refs: None,
            touched: Touched::new(),
        }
    }

    fn add(&mut self, other: &Resolved) {
        merge(&mut self.refs, &other.refs);
        self.touched.extend(other.touched.iter().copied());
    }
}

/// One projection item before row refs are folded in.
struct ProjCol {
    name: String,
    value: Resolved,
}

/// Where an expression's names resolve: its own SELECT's FROM first, then the SELECTs
/// it is nested in, nearest first. A subquery in an expression sees the SELECT around
/// it, so a correlated name (`where b.k = a.k`, `a` outside) resolves there.
struct Scope<'a> {
    sources: &'a [Source],
    /// The SELECT this one is a subquery of, if it is one: what a name this scope does
    /// not have resolves to.
    outer: Option<&'a Scope<'a>>,
    cx: &'a Cx<'a>,
    locals: &'a Locals,
}

/// Analyze a query body (handling WITH, set operations and LIMIT) into a relation.
/// `enclosing` is the scope of the SELECT whose expression holds this query, when
/// it is a subquery there.
fn analyze_query(query: &Query, cx: &Cx, outer: &Locals, enclosing: Option<&Scope>) -> Result<Rel> {
    // Build local scopes from this query's CTEs. Each sees the earlier ones only —
    // a CTE's own name inside its body is the real table of that name.
    let mut locals: Locals = outer.clone();
    if let Some(with) = &query.with {
        let names: Vec<&Ident> = with.cte_tables.iter().map(|c| &c.alias.name).collect();
        for (i, cte) in with.cte_tables.iter().enumerate() {
            let rel = if with.recursive && reads_any(&cte.query, &names[i..]) {
                recursive_cte(&cte.query, &cte.alias, cx, &locals, enclosing)
            } else {
                rename_columns(
                    analyze_query(&cte.query, cx, &locals, enclosing)?,
                    &cte.alias,
                )?
            };
            locals.push((cte.alias.name.clone(), rel));
        }
    }

    // Which rows survive a LIMIT depends on the ORDER BY; without a LIMIT the order
    // changes nothing a table keeps. (DISTINCT ON reads the ORDER BY either way.)
    let limited = query.limit.is_some()
        || query.offset.is_some()
        || query.fetch.is_some()
        || matches!(&*query.body, SetExpr::Select(s) if s.top.is_some());
    let order: &[OrderByExpr] = query
        .order_by
        .as_ref()
        .map(|o| o.exprs.as_slice())
        .unwrap_or(&[]);

    let mut rel = analyze_setexpr(&query.body, cx, &locals, order, limited, enclosing)?;
    // A row count computed from data (`LIMIT (select …)`, `FETCH FIRST (select …)
    // ROWS ONLY`, `TOP (select …)`) or an OFFSET, or ClickHouse's per-group
    // `LIMIT BY`, decides rows in a way the terms above do not describe.
    let top = match &*query.body {
        SetExpr::Select(s) => match s.top.as_ref().and_then(|t| t.quantity.as_ref()) {
            Some(TopQuantity::Expr(e)) => Some(e),
            _ => None,
        },
        _ => None,
    };
    let counts: Vec<RefCollector> = [
        query.limit.as_ref(),
        query.offset.as_ref().map(|o| &o.value),
        query.fetch.as_ref().and_then(|f| f.quantity.as_ref()),
        top,
    ]
    .into_iter()
    .flatten()
    .map(|e| collect(e, cx.declared))
    .collect();
    let computed_limit = counts
        .iter()
        .any(|c| c.uncertain || !c.idents.is_empty() || !c.subqueries.is_empty());
    // `LIMIT floor(random() * 10)` keeps another number of rows on every rebuild.
    if counts.iter().any(|c| c.volatile) {
        rel.add_row_refs(&Some(BTreeSet::from([volatile_marker()])));
    }
    if !query.limit_by.is_empty() || computed_limit {
        rel = rel.uncertain();
    }
    Ok(rel)
}

/// A `WITH RECURSIVE` CTE that reads itself (or a later CTE). Its rows are a
/// fixpoint this analyzer does not compute, so nothing through it is proven; its
/// column names come from its alias list, else from the anchor branch.
fn recursive_cte(
    query: &Query,
    alias: &TableAlias,
    cx: &Cx,
    locals: &Locals,
    enclosing: Option<&Scope>,
) -> Rel {
    let cols = if alias.columns.is_empty() {
        let mut anchor: &SetExpr = &query.body;
        while let SetExpr::SetOperation { left, .. } = anchor {
            anchor = left;
        }
        match anchor {
            SetExpr::Select(select) => analyze_select(select, cx, locals, &[], false, enclosing)
                .map(|r| r.cols)
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    } else {
        alias
            .columns
            .iter()
            .map(|c| LCol {
                name: c.value.clone(),
                refs: None,
            })
            .collect()
    };
    Rel { cols, rows: None }.uncertain()
}

/// Whether `query` reads any of `names` as an unqualified relation.
fn reads_any(query: &Query, names: &[&Ident]) -> bool {
    let mut hit = false;
    query.each_relation(&mut |name: &ObjectName| {
        if let [single] = name.0.as_slice() {
            hit |= names.iter().any(|n| same_ident(n, single));
        }
    });
    hit
}

/// Apply an alias's column list (`cte (a, b) as …`, `(…) as t (a, b)`): renames the
/// first N columns, as SQL does.
fn rename_columns(mut rel: Rel, alias: &TableAlias) -> Result<Rel> {
    if alias.columns.is_empty() {
        return Ok(rel);
    }
    if alias.columns.len() > rel.cols.len() {
        bail!(
            "`{}` has {} column(s) but its alias names {}",
            alias.name.value,
            rel.cols.len(),
            alias.columns.len()
        );
    }
    for (col, name) in rel.cols.iter_mut().zip(&alias.columns) {
        col.name = name.value.clone();
    }
    Ok(rel)
}

fn analyze_setexpr(
    body: &SetExpr,
    cx: &Cx,
    locals: &Locals,
    order: &[OrderByExpr],
    limited: bool,
    enclosing: Option<&Scope>,
) -> Result<Rel> {
    match body {
        SetExpr::Select(select) => analyze_select(select, cx, locals, order, limited, enclosing),
        SetExpr::Query(q) => {
            let mut rel = analyze_query(q, cx, locals, enclosing)?;
            if limited {
                let refs = order_by_outputs(order, &rel.cols);
                rel.add_row_refs(&refs);
            }
            Ok(rel)
        }
        SetExpr::SetOperation {
            op,
            set_quantifier,
            left,
            right,
        } => {
            let l = analyze_setexpr(left, cx, locals, &[], false, enclosing)?;
            let r = analyze_setexpr(right, cx, locals, &[], false, enclosing)?;
            let mut rel = set_operation(*op, *set_quantifier, l, r);
            if limited {
                let refs = order_by_outputs(order, &rel.cols);
                rel.add_row_refs(&refs);
            }
            Ok(rel)
        }
        // VALUES / TABLE / INSERT etc. — no column provenance we can prove. A model
        // with no columns is opaque to the planner, which is the safe reading.
        _ => Ok(Rel {
            cols: Vec::new(),
            rows: None,
        }),
    }
}

/// Merge set-operation branches positionally: output names from the left, refs from
/// both sides. Anything but `UNION ALL` compares whole rows (to deduplicate,
/// intersect or subtract), so there every column decides the rows of every other.
fn set_operation(op: SetOperator, quantifier: SetQuantifier, l: Rel, r: Rel) -> Rel {
    let by_name = matches!(
        quantifier,
        SetQuantifier::ByName | SetQuantifier::AllByName | SetQuantifier::DistinctByName
    );
    if l.cols.len() != r.cols.len() || by_name {
        return l.uncertain();
    }
    let mut rows = l.rows;
    merge(&mut rows, &r.rows);
    let mut cols: Vec<LCol> = l
        .cols
        .into_iter()
        .zip(r.cols)
        .map(|(mut lc, rc)| {
            merge(&mut lc.refs, &rc.refs);
            lc
        })
        .collect();
    let union_all = op == SetOperator::Union && quantifier == SetQuantifier::All;
    if !union_all {
        let mut every = rows.clone();
        for c in &cols {
            merge(&mut every, &c.refs);
        }
        for c in &mut cols {
            merge(&mut c.refs, &every);
        }
        rows = every;
    }
    Rel { cols, rows }
}

/// ORDER BY terms of a LIMIT over a relation's *output*: by name or by position.
/// Anything else cannot be resolved here, so proves nothing.
fn order_by_outputs(order: &[OrderByExpr], cols: &[LCol]) -> Refs {
    let mut refs = certain();
    for o in order {
        let col = match &o.expr {
            Expr::Identifier(id) => cols.iter().find(|c| c.name == id.value),
            Expr::Value(Value::Number(n, _)) => n
                .parse::<usize>()
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| cols.get(i)),
            _ => None,
        };
        // An ORDER BY item that isn't a known output column: uncertain (`None`).
        merge(&mut refs, &col?.refs);
    }
    refs
}

fn analyze_select(
    select: &Select,
    cx: &Cx,
    locals: &Locals,
    order: &[OrderByExpr],
    limited: bool,
    enclosing: Option<&Scope>,
) -> Result<Rel> {
    let mut join_exprs: Vec<RowTerm> = Vec::new();
    let sources = build_scope(select, cx, locals, enclosing, &mut join_exprs)?;
    let scope = Scope {
        sources: &sources,
        outer: enclosing,
        cx,
        locals,
    };

    // 1. What each projected column's *value* reads.
    let mut proj: Vec<ProjCol> = Vec::new();
    // Items that also make rows: `explode(tags)` repeats every other column once per
    // element, so what they read decides the rows of the whole SELECT.
    let mut generators: Vec<usize> = Vec::new();
    for (idx, item) in select.projection.iter().enumerate() {
        if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item {
            if generates_rows(expr, cx.declared) {
                generators.push(proj.len());
            }
        }
        match item {
            SelectItem::UnnamedExpr(expr) => proj.push(ProjCol {
                name: expr_output_name(expr).unwrap_or_else(|| format!("_col{idx}")),
                value: resolve_expr(expr, &scope, None),
            }),
            SelectItem::ExprWithAlias { expr, alias } => proj.push(ProjCol {
                name: alias.value.clone(),
                value: resolve_expr(expr, &scope, None),
            }),
            SelectItem::Wildcard(opts) => {
                let mut cols = Vec::new();
                for (i, src) in sources.iter().enumerate() {
                    cols.extend(expand_source(i, src)?);
                }
                proj.extend(apply_wildcard_options(cols, opts, &scope)?);
            }
            SelectItem::QualifiedWildcard(name, opts) => {
                let q = last_ident(name);
                let (i, src) = sources
                    .iter()
                    .enumerate()
                    .find(|(_, s)| s.alias == q)
                    .ok_or_else(|| anyhow!("`{q}.*` refers to unknown source `{q}`"))?;
                let cols = expand_source(i, src)?;
                proj.extend(apply_wildcard_options(cols, opts, &scope)?);
            }
        }
    }

    // 2. What decides which rows exist.
    let mut rows = Resolved::certain();
    for &i in &generators {
        rows.add(&proj[i].value);
    }
    for term in &join_exprs {
        let r = match term {
            RowTerm::Expr(e) => resolve_expr(e, &scope, None),
            RowTerm::Using(idents) => {
                let mut r = Resolved::certain();
                for id in idents.iter() {
                    r.add(&resolve_path(std::slice::from_ref(&id.value), &scope, None));
                }
                r
            }
            RowTerm::Unknown => Resolved::uncertain(),
        };
        rows.add(&r);
    }
    for e in [&select.selection, &select.prewhere].into_iter().flatten() {
        rows.add(&resolve_expr(e, &scope, Some(&proj[..])));
    }
    match &select.group_by {
        GroupByExpr::Expressions(exprs, _) => {
            for e in exprs {
                rows.add(&resolve_grouping(e, &scope, &proj));
            }
        }
        // GROUP BY ALL groups by every non-aggregate output: over-approximate with all.
        GroupByExpr::All(_) => {
            for p in &proj {
                rows.add(&p.value);
            }
        }
    }
    for e in [&select.having, &select.qualify].into_iter().flatten() {
        rows.add(&resolve_expr(e, &scope, Some(&proj[..])));
    }
    match &select.distinct {
        None => {}
        // Deduplication compares every output column.
        Some(Distinct::Distinct) => {
            for p in &proj {
                rows.add(&p.value);
            }
        }
        // One row per key — which one is the ORDER BY's first.
        Some(Distinct::On(exprs)) => {
            for e in exprs {
                rows.add(&resolve_grouping(e, &scope, &proj));
            }
            for o in order {
                rows.add(&resolve_grouping(&o.expr, &scope, &proj));
            }
        }
    }
    if limited {
        for o in order {
            rows.add(&resolve_grouping(&o.expr, &scope, &proj));
        }
    }
    if select.connect_by.is_some()
        || !select.lateral_views.is_empty()
        || select.value_table_mode.is_some()
    {
        rows = Resolved::uncertain();
    }

    // Named windows are referenced by name from inside projected expressions, so the
    // columns they partition and order by never reach those expressions' refs.
    let mut windows = Resolved::certain();
    for w in &select.named_window {
        let c = collect(w, cx.declared);
        windows.add(&resolve_collected(c, &scope, None));
    }

    // 3. Every column: its value, the row terms, and the row set of each source it
    //    does not already reach.
    let finish = |value: &Resolved| -> Refs {
        let mut refs = value.refs.clone();
        merge(&mut refs, &rows.refs);
        merge(&mut refs, &windows.refs);
        let touched: Touched = value
            .touched
            .union(&rows.touched)
            .chain(windows.touched.iter())
            .copied()
            .collect();
        for (i, src) in sources.iter().enumerate() {
            if !touched.contains(&i) {
                merge(&mut refs, &row_set(src, cx));
            }
        }
        refs
    };
    let rel_rows = finish(&Resolved {
        refs: rows.refs.clone(),
        touched: rows.touched.clone(),
    });
    let cols = proj
        .iter()
        .map(|p| LCol {
            name: p.name.clone(),
            refs: finish(&p.value),
        })
        .collect();
    Ok(Rel {
        cols,
        rows: rel_rows,
    })
}

/// Refs that carry a source's row-set changes. A model whose rows changed has every
/// output column changed, so one of its columns is enough. External sources have
/// no tracked changes; anything whose columns we do not know proves nothing.
fn row_set(src: &Source, cx: &Cx) -> Refs {
    match &src.kind {
        SourceKind::Real { name, known } => {
            if !cx.models.contains(name) {
                return certain();
            }
            match known.as_deref() {
                Some([first, ..]) => Some(BTreeSet::from([ColumnRef::new(
                    name.clone(),
                    first.clone(),
                )])),
                _ => None,
            }
        }
        SourceKind::Local(rel) => rel.rows.clone(),
        SourceKind::Opaque => None,
    }
}

/// Expand `source.*` into one output column per source column, each carrying that
/// column's precise upstream. Errors if a source's columns are unknown (we refuse to
/// silently drop columns).
fn expand_source(idx: usize, src: &Source) -> Result<Vec<ProjCol>> {
    let touched = Touched::from([idx]);
    match &src.kind {
        SourceKind::Real { name, known } => {
            let cols = known.as_ref().ok_or_else(|| {
                anyhow!(
                    "cannot expand `*` over `{}`: its schema is unknown (declare it as a source, \
                     with its columns)",
                    name
                )
            })?;
            Ok(cols
                .iter()
                .map(|c| ProjCol {
                    name: c.clone(),
                    value: Resolved {
                        refs: Some(BTreeSet::from([ColumnRef::new(name.clone(), c.clone())])),
                        touched: touched.clone(),
                    },
                })
                .collect())
        }
        SourceKind::Local(rel) => Ok(rel
            .cols
            .iter()
            .map(|c| ProjCol {
                name: c.name.clone(),
                value: Resolved {
                    refs: c.refs.clone(),
                    touched: touched.clone(),
                },
            })
            .collect()),
        SourceKind::Opaque => bail!(
            "cannot expand `*` over `{}`: its columns cannot be derived from the SQL \
             (a table function, UNNEST or similar) — list them explicitly",
            src.alias
        ),
    }
}

/// `* EXCLUDE (…)`, `* EXCEPT (…)`, `* RENAME (…)`, `* REPLACE (…)`.
fn apply_wildcard_options(
    mut cols: Vec<ProjCol>,
    opts: &WildcardAdditionalOptions,
    scope: &Scope,
) -> Result<Vec<ProjCol>> {
    if opts.opt_ilike.is_some() {
        bail!("`* ILIKE …` is not supported: list the columns explicitly");
    }
    let mut dropped: Vec<&Ident> = Vec::new();
    match &opts.opt_exclude {
        Some(ExcludeSelectItem::Single(id)) => dropped.push(id),
        Some(ExcludeSelectItem::Multiple(ids)) => dropped.extend(ids),
        None => {}
    }
    if let Some(except) = &opts.opt_except {
        dropped.push(&except.first_element);
        dropped.extend(&except.additional_elements);
    }
    cols.retain(|c| !dropped.iter().any(|d| d.value == c.name));
    if let Some(replace) = &opts.opt_replace {
        for el in &replace.items {
            let value = resolve_expr(&el.expr, scope, None);
            match cols.iter_mut().find(|c| c.name == el.column_name.value) {
                Some(c) => c.value = value,
                None => bail!(
                    "`REPLACE` names `{}`, which `*` does not produce",
                    el.column_name.value
                ),
            }
        }
    }
    let renames: Vec<(&Ident, &Ident)> = match &opts.opt_rename {
        Some(RenameSelectItem::Single(r)) => vec![(&r.ident, &r.alias)],
        Some(RenameSelectItem::Multiple(rs)) => rs.iter().map(|r| (&r.ident, &r.alias)).collect(),
        None => Vec::new(),
    };
    for (from, to) in renames {
        if let Some(c) = cols.iter_mut().find(|c| c.name == from.value) {
            c.name = to.value.clone();
        }
    }
    Ok(cols)
}

/// A join's contribution to which rows exist.
enum RowTerm<'q> {
    Expr(&'q Expr),
    Using(&'q [Ident]),
    /// `NATURAL` joins on columns we would have to infer.
    Unknown,
}

fn build_scope<'q>(
    select: &'q Select,
    cx: &Cx,
    locals: &Locals,
    enclosing: Option<&Scope>,
    rows: &mut Vec<RowTerm<'q>>,
) -> Result<Vec<Source>> {
    let mut scope = Vec::new();
    for twj in &select.from {
        add_table_with_joins(twj, cx, locals, enclosing, &mut scope, rows)?;
    }
    Ok(scope)
}

fn add_table_with_joins<'q>(
    twj: &'q TableWithJoins,
    cx: &Cx,
    locals: &Locals,
    enclosing: Option<&Scope>,
    scope: &mut Vec<Source>,
    rows: &mut Vec<RowTerm<'q>>,
) -> Result<()> {
    add_table_factor(&twj.relation, cx, locals, enclosing, scope, rows)?;
    for join in &twj.joins {
        add_table_factor(&join.relation, cx, locals, enclosing, scope, rows)?;
        let constraint = match &join.join_operator {
            JoinOperator::Inner(c)
            | JoinOperator::LeftOuter(c)
            | JoinOperator::RightOuter(c)
            | JoinOperator::FullOuter(c)
            | JoinOperator::LeftSemi(c)
            | JoinOperator::RightSemi(c)
            | JoinOperator::LeftAnti(c)
            | JoinOperator::RightAnti(c) => Some(c),
            JoinOperator::AsOf {
                match_condition,
                constraint,
            } => {
                rows.push(RowTerm::Expr(match_condition));
                Some(constraint)
            }
            JoinOperator::CrossJoin | JoinOperator::CrossApply | JoinOperator::OuterApply => None,
        };
        match constraint {
            Some(JoinConstraint::On(e)) => rows.push(RowTerm::Expr(e)),
            Some(JoinConstraint::Using(ids)) => rows.push(RowTerm::Using(ids)),
            Some(JoinConstraint::Natural) => rows.push(RowTerm::Unknown),
            Some(JoinConstraint::None) | None => {}
        }
    }
    Ok(())
}

fn add_table_factor<'q>(
    tf: &'q TableFactor,
    cx: &Cx,
    locals: &Locals,
    enclosing: Option<&Scope>,
    scope: &mut Vec<Source>,
    rows: &mut Vec<RowTerm<'q>>,
) -> Result<()> {
    match tf {
        TableFactor::Table {
            name, alias, args, ..
        } => {
            let Some(last) = name.0.last() else {
                bail!("empty table name");
            };
            let alias_name = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .unwrap_or_else(|| last.value.clone());
            // A table-valued function call (`FROM f(…)`) is not the table `f`.
            if args.is_some() {
                scope.push(Source {
                    alias: alias_name,
                    kind: SourceKind::Opaque,
                });
                return Ok(());
            }
            // Only an unqualified name can be a CTE.
            let local = match name.0.as_slice() {
                [single] => local(locals, single).cloned(),
                _ => None,
            };
            let kind = match local {
                // Reference to a CTE: import its already-resolved columns.
                Some(rel) => SourceKind::Local(match alias {
                    Some(a) => rename_columns(rel, a)?,
                    None => rel,
                }),
                None => {
                    // In another schema than the models' it is no model: a source, or a
                    // table outside the project, named as written so that no model's
                    // name stands for it.
                    let elsewhere = cx.declared.elsewhere(name);
                    let models = match elsewhere {
                        true => Vec::new(),
                        false => cx.models_folded.resolve(cx.models, last),
                    };
                    let mut tables = cx.catalog_folded.resolve(cx.catalog, last);
                    if elsewhere {
                        tables.retain(|t| !cx.models.contains(t));
                        if let Some(source) = cx.declared.qualified_source(name) {
                            tables = vec![source.clone()];
                        }
                    }
                    // Two models that differ only in case, both matching an unquoted
                    // name: whichever it reads, lineage cannot say.
                    let ambiguous = models.len() > 1 || (models.is_empty() && tables.len() > 1);
                    let name =
                        models.first().or(tables.first()).cloned().unwrap_or_else(
                            || match elsewhere {
                                true => name.to_string(),
                                false => last.value.clone(),
                            },
                        );
                    // An empty list declares a *source* without its columns. A model's
                    // list is the planner's own reading, and an empty one (a VALUES body)
                    // is known to be empty, as it always was.
                    let known = cx
                        .catalog
                        .get(&name)
                        .filter(|cols| !cols.is_empty() || cx.models.contains(&name))
                        .cloned();
                    match (alias, known) {
                        _ if ambiguous => SourceKind::Opaque,
                        // `FROM t AS x (a, b)` renames t's columns: a local view of it.
                        (Some(a), Some(cols)) if !a.columns.is_empty() => {
                            let src = Source {
                                alias: String::new(),
                                kind: SourceKind::Real {
                                    name: name.clone(),
                                    known: Some(cols.clone()),
                                },
                            };
                            let set = row_set(&src, cx);
                            let rel = Rel {
                                cols: cols
                                    .iter()
                                    .map(|c| LCol {
                                        name: c.clone(),
                                        refs: Some(BTreeSet::from([ColumnRef::new(
                                            name.clone(),
                                            c.clone(),
                                        )])),
                                    })
                                    .collect(),
                                rows: set,
                            };
                            SourceKind::Local(rename_columns(rel, a)?)
                        }
                        (Some(a), None) if !a.columns.is_empty() => SourceKind::Opaque,
                        (_, known) => SourceKind::Real { name, known },
                    }
                }
            };
            scope.push(Source {
                alias: alias_name,
                kind,
            });
        }
        TableFactor::Derived {
            lateral,
            subquery,
            alias,
        } => {
            // A LATERAL subquery reads earlier FROM items, which its own scope cannot
            // resolve — so its refs come back unproven, which is the safe answer. It
            // is not given the enclosing SELECTs either: a name it takes from an
            // earlier FROM item could be found there under the same alias, and read as
            // that one. Any other derived table sees them, as SQL lets it.
            let enclosing = if *lateral { None } else { enclosing };
            let rel = analyze_query(subquery, cx, locals, enclosing)?;
            let (alias_name, rel) = match alias {
                Some(a) => (a.name.value.clone(), rename_columns(rel, a)?),
                None => (String::new(), rel),
            };
            scope.push(Source {
                alias: alias_name,
                kind: SourceKind::Local(rel),
            });
        }
        TableFactor::NestedJoin {
            table_with_joins,
            alias,
        } => {
            let start = scope.len();
            add_table_with_joins(table_with_joins, cx, locals, enclosing, scope, rows)?;
            // `(a JOIN b) AS t` hides a and b behind t, whose columns we do not
            // assemble: nothing through it is proven.
            if alias.is_some() {
                for src in &mut scope[start..] {
                    src.kind = SourceKind::Opaque;
                }
            }
        }
        // Table functions, UNNEST, PIVOT, MATCH_RECOGNIZE, JSON_TABLE, …: rows we
        // cannot describe. Model references inside them still reach `depends_on`.
        other => scope.push(Source {
            alias: table_factor_alias(other).unwrap_or_default(),
            kind: SourceKind::Opaque,
        }),
    }
    Ok(())
}

fn table_factor_alias(tf: &TableFactor) -> Option<String> {
    let alias = match tf {
        TableFactor::TableFunction { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::UNNEST { alias, .. }
        | TableFactor::JsonTable { alias, .. }
        | TableFactor::Pivot { alias, .. }
        | TableFactor::Unpivot { alias, .. }
        | TableFactor::MatchRecognize { alias, .. } => alias,
        _ => &None,
    };
    alias.as_ref().map(|a| a.name.value.clone())
}

/// A GROUP BY / ORDER BY / DISTINCT ON term: a position (`GROUP BY 1`) names an
/// output column; anything else resolves like any expression, falling back to output
/// aliases.
fn resolve_grouping(expr: &Expr, scope: &Scope, proj: &[ProjCol]) -> Resolved {
    if let Expr::Value(Value::Number(n, _)) = expr {
        return match n
            .parse::<usize>()
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| proj.get(i))
        {
            Some(p) => Resolved {
                refs: p.value.refs.clone(),
                touched: p.value.touched.clone(),
            },
            None => Resolved::uncertain(),
        };
    }
    resolve_expr(expr, scope, Some(proj))
}

/// Resolve all column refs an expression depends on, honoring the safety contract:
/// returns the precise set, or `None` refs if anything is uncertain. `outputs` lets
/// an unqualified name that no source has fall back to a projected alias (clauses
/// that may name them: GROUP BY, HAVING, QUALIFY, ORDER BY).
fn resolve_expr(expr: &Expr, scope: &Scope, outputs: Option<&[ProjCol]>) -> Resolved {
    resolve_collected(collect(expr, scope.cx.declared), scope, outputs)
}

fn resolve_collected(c: RefCollector, scope: &Scope, outputs: Option<&[ProjCol]>) -> Resolved {
    if c.uncertain {
        return Resolved::uncertain();
    }
    let mut out = Resolved::certain();
    if c.volatile {
        out.refs = Some(BTreeSet::from([volatile_marker()]));
    }
    for path in &c.idents {
        out.add(&resolve_path(path, scope, outputs));
        if out.refs.is_none() {
            return Resolved::uncertain();
        }
    }
    for sub in &c.subqueries {
        // What a subquery reads is no source of this scope's: it touches none of them,
        // so each keeps its row set on the column.
        out.add(&Resolved {
            refs: subquery_refs(sub, scope),
            touched: Touched::new(),
        });
        if out.refs.is_none() {
            return Resolved::uncertain();
        }
    }
    out
}

/// What a subquery in an expression of `scope`'s SELECT reads, analyzed in its own
/// scope with `scope` around it. A value it yields (`(select …)`, `x in (select …)`,
/// `x = any (select …)`) depends on every column it returns, each of which already
/// carries its rows; `exists` depends on its rows alone. A subquery that cannot be
/// analyzed — a `*` over a source of unknown columns, an alias list too long, a body
/// with no columns to read (`VALUES`) — proves nothing.
fn subquery_refs(sub: &Sub, scope: &Scope) -> Refs {
    let (query, rows_only) = match sub {
        Sub::Values(q) => (q, false),
        Sub::Rows(q) => (q, true),
    };
    let Ok(rel) = analyze_query(query, scope.cx, scope.locals, Some(scope)) else {
        return None;
    };
    // `exists` asks only whether rows come back, unless its select list calls a
    // function: a set-returning one this analysis does not know by name makes zero
    // or more rows from what it reads.
    if rows_only && !select_list_calls_a_function(query) {
        return rel.rows;
    }
    if rows_only {
        let mut refs = rel.rows;
        for c in &rel.cols {
            merge(&mut refs, &c.refs);
        }
        return refs;
    }
    if rel.cols.is_empty() {
        return None;
    }
    let mut refs = certain();
    for c in &rel.cols {
        merge(&mut refs, &c.refs);
    }
    refs
}

/// Whether a query's select list may decide how many rows it makes: it calls a
/// function anywhere in it, or the body is not one SELECT whose list can be read.
fn select_list_calls_a_function(query: &Query) -> bool {
    struct Finder;
    impl Visitor for Finder {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(_) => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        }
    }
    let SetExpr::Select(select) = query.body.as_ref() else {
        return true;
    };
    select.projection.iter().any(|item| match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
            expr.visit(&mut Finder).is_break()
        }
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => false,
    })
}

fn collect<'a, V: Visit>(node: &V, declared: &'a Declared) -> RefCollector<'a> {
    let mut collector = RefCollector {
        idents: Vec::new(),
        subqueries: Vec::new(),
        uncertain: false,
        volatile: false,
        declared,
        depth: 0,
        pending: 0,
    };
    let _ = node.visit(&mut collector);
    collector
}

/// Resolve one identifier path (`[col]` or `[.., table, col]`) against the scope.
///
/// A name this SELECT's sources do not have may be a projected alias (where
/// `outputs` allows one) or a column of an enclosing SELECT (in a subquery). When
/// it could be both, or the enclosing one cannot tell, nothing is proven.
fn resolve_path(path: &[String], scope: &Scope, outputs: Option<&[ProjCol]>) -> Resolved {
    match resolve_in(path, scope.sources) {
        Lookup::Found(r) => r,
        Lookup::Uncertain => Resolved::uncertain(),
        Lookup::NotFound => {
            let alias = match (outputs, path) {
                (Some(outs), [name]) => outs.iter().find(|p| &p.name == name),
                _ => None,
            };
            let outer = scope.outer.map(|o| resolve_outer(path, o));
            match (alias, outer) {
                (Some(_), Some(Lookup::Found(_) | Lookup::Uncertain)) => Resolved::uncertain(),
                (Some(p), _) => Resolved {
                    refs: p.value.refs.clone(),
                    touched: p.value.touched.clone(),
                },
                // A source of an enclosing SELECT is none of this scope's: what it
                // touched there is not an index here.
                (None, Some(Lookup::Found(r))) => Resolved {
                    refs: r.refs,
                    touched: Touched::new(),
                },
                _ => Resolved::uncertain(),
            }
        }
    }
}

/// Resolve a name in the enclosing SELECTs, nearest first, as SQL does for a
/// correlated reference. Their output aliases are not visible to a subquery.
fn resolve_outer(path: &[String], scope: &Scope) -> Lookup {
    match resolve_in(path, scope.sources) {
        Lookup::NotFound => match scope.outer {
            Some(up) => resolve_outer(path, up),
            None => Lookup::NotFound,
        },
        found => found,
    }
}

enum Lookup {
    Found(Resolved),
    /// No source has it — the caller may try an output alias, or an enclosing SELECT.
    NotFound,
    /// It may come from somewhere we cannot see into.
    Uncertain,
}

/// Resolve one identifier path against one SELECT's sources.
fn resolve_in(path: &[String], scope: &[Source]) -> Lookup {
    let Some(col) = path.last() else {
        return Lookup::Uncertain;
    };
    // `schema.t.c` names the table `t`, which an alias hides, so it may be a source
    // of an enclosing SELECT where a source here is called `t`; `t.c.f` reads a field.
    // Neither is proven by matching `t` against the aliases here.
    if path.len() > 2 {
        return Lookup::Uncertain;
    }
    // A source of columns this analysis cannot list may hold any name.
    let any_unknown = scope.iter().any(|s| {
        matches!(
            &s.kind,
            SourceKind::Real { known: None, .. } | SourceKind::Opaque
        )
    });
    if path.len() >= 2 {
        let tbl = &path[path.len() - 2];
        let Some((i, src)) = scope.iter().enumerate().find(|(_, s)| &s.alias == tbl) else {
            // No source here is `tbl`. It is an enclosing SELECT's alias, unless it
            // is a column of this one with a field read from it (`s.field`): then
            // nothing here proves which.
            let a_column = scope.iter().any(|s| match &s.kind {
                SourceKind::Real {
                    known: Some(cols), ..
                } => cols.contains(tbl),
                SourceKind::Local(rel) => rel.cols.iter().any(|c| &c.name == tbl),
                _ => false,
            });
            return if any_unknown || a_column {
                Lookup::Uncertain
            } else {
                Lookup::NotFound
            };
        };
        return match &src.kind {
            SourceKind::Real {
                name,
                known: Some(cols),
            } if cols.contains(col) => Lookup::Found(Resolved {
                refs: Some(BTreeSet::from([ColumnRef::new(name.clone(), col.clone())])),
                touched: Touched::from([i]),
            }),
            SourceKind::Local(rel) => match rel.cols.iter().find(|c| &c.name == col) {
                Some(LCol { refs: Some(r), .. }) => Lookup::Found(Resolved {
                    refs: Some(r.clone()),
                    touched: Touched::from([i]),
                }),
                _ => Lookup::Uncertain,
            },
            _ => Lookup::Uncertain,
        };
    }

    // Unqualified: if any in-scope source's columns are unknown, we cannot be sure
    // the column doesn't come from it → conservative.
    if any_unknown {
        return Lookup::Uncertain;
    }
    let mut found = Resolved::certain();
    let mut any = false;
    for (i, src) in scope.iter().enumerate() {
        match &src.kind {
            SourceKind::Real {
                name,
                known: Some(cols),
            } if cols.contains(col) => {
                any = true;
                found.add(&Resolved {
                    refs: Some(BTreeSet::from([ColumnRef::new(name.clone(), col.clone())])),
                    touched: Touched::from([i]),
                });
            }
            SourceKind::Local(rel) => {
                if let Some(c) = rel.cols.iter().find(|c| &c.name == col) {
                    any = true;
                    found.add(&Resolved {
                        refs: c.refs.clone(),
                        touched: Touched::from([i]),
                    });
                }
            }
            _ => {}
        }
    }
    if !any {
        Lookup::NotFound
    } else if found.refs.is_none() {
        Lookup::Uncertain
    } else {
        Lookup::Found(found)
    }
}

/// Set-returning functions: called in a projection, each makes zero or more rows per
/// input row. Names across the warehouses Freshet targets — Postgres/DuckDB/Redshift
/// (`unnest`, `generate_series`, the JSON expanders), Databricks/Spark and Hive
/// (`explode`, `inline`, `stack`), ClickHouse (`arrayJoin`). A user-defined table
/// function called in a projection is not recognized unless the project declares it
/// ([`Reading::set_returning_functions`]); undeclared, its rows go unmodelled.
const SET_RETURNING: &[&str] = &[
    "unnest",
    "generate_series",
    "generate_subscripts",
    "regexp_matches",
    "regexp_split_to_table",
    "string_to_table",
    "json_array_elements",
    "json_array_elements_text",
    "jsonb_array_elements",
    "jsonb_array_elements_text",
    "json_each",
    "json_each_text",
    "jsonb_each",
    "jsonb_each_text",
    "json_object_keys",
    "jsonb_object_keys",
    "json_populate_recordset",
    "jsonb_populate_recordset",
    "json_to_recordset",
    "jsonb_to_recordset",
    "jsonb_path_query",
    "jsonb_path_query_tz",
    // PostgreSQL's text search parsers and its catalog's and server's own: every
    // function `pg_proc` says returns a set is here (the live oracle checks).
    "ts_debug",
    "ts_parse",
    "ts_stat",
    "ts_token_type",
    "aclexplode",
    "txid_snapshot_xip",
    "pg_available_extension_versions",
    "pg_available_extensions",
    "pg_config",
    "pg_cursor",
    "pg_event_trigger_ddl_commands",
    "pg_event_trigger_dropped_objects",
    "pg_extension_update_paths",
    "pg_get_backend_memory_contexts",
    "pg_get_catalog_foreign_keys",
    "pg_get_keywords",
    "pg_get_multixact_members",
    "pg_get_publication_tables",
    "pg_get_replication_slots",
    "pg_get_shmem_allocations",
    "pg_get_wal_resource_managers",
    "pg_hba_file_rules",
    "pg_ident_file_mappings",
    "pg_listening_channels",
    "pg_lock_status",
    "pg_logical_slot_get_binary_changes",
    "pg_logical_slot_get_changes",
    "pg_logical_slot_peek_binary_changes",
    "pg_logical_slot_peek_changes",
    "pg_ls_archive_statusdir",
    "pg_ls_dir",
    "pg_ls_logdir",
    "pg_ls_logicalmapdir",
    "pg_ls_logicalsnapdir",
    "pg_ls_replslotdir",
    "pg_ls_tmpdir",
    "pg_ls_waldir",
    "pg_mcv_list_items",
    "pg_options_to_table",
    "pg_partition_ancestors",
    "pg_partition_tree",
    "pg_prepared_statement",
    "pg_prepared_xact",
    "pg_show_all_file_settings",
    "pg_show_all_settings",
    "pg_show_replication_origin_status",
    "pg_snapshot_xip",
    "pg_stat_get_activity",
    "pg_stat_get_backend_idset",
    "pg_stat_get_io",
    "pg_stat_get_progress_info",
    "pg_stat_get_recovery_prefetch",
    "pg_stat_get_slru",
    "pg_stat_get_subscription",
    "pg_stat_get_wal_senders",
    "pg_tablespace_databases",
    "pg_timezone_abbrevs",
    "pg_timezone_names",
    "explode",
    "explode_outer",
    "posexplode",
    "posexplode_outer",
    "inline",
    "inline_outer",
    "stack",
    "arrayjoin",
];

/// Whether `name` (a function's last identifier, any case) is a set-returning
/// function: called in a projection, it makes zero or more rows per input row.
pub fn is_set_returning_function(name: &str) -> bool {
    SET_RETURNING.contains(&name.to_ascii_lowercase().as_str())
}

/// Aggregate functions. An aggregate in a SELECT without GROUP BY collapses the query
/// to one row, so gaining or losing one is a change to the rows, not to a value.
/// User-defined aggregates are not recognized.
const AGGREGATES: &[&str] = &[
    "count",
    "count_if",
    "sum",
    "avg",
    "min",
    "max",
    "any_value",
    "arbitrary",
    "first",
    "last",
    "array_agg",
    "string_agg",
    "listagg",
    "group_concat",
    "json_agg",
    "jsonb_agg",
    "json_object_agg",
    "jsonb_object_agg",
    "object_agg",
    "collect_list",
    "collect_set",
    "bool_and",
    "bool_or",
    "every",
    "bit_and",
    "bit_or",
    "bit_xor",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "variance",
    "var_pop",
    "var_samp",
    "median",
    "mode",
    "percentile_cont",
    "percentile_disc",
    "approx_count_distinct",
    "approx_distinct",
    "approx_percentile",
    "corr",
    "covar_pop",
    "covar_samp",
    "regr_slope",
    "regr_intercept",
    "hll_count",
    "countif",
    "logical_and",
    "logical_or",
];

/// Whether `name` (a function's last identifier, any case) is a known aggregate.
pub fn is_aggregate_function(name: &str) -> bool {
    AGGREGATES.contains(&name.to_ascii_lowercase().as_str())
}

/// Built-in functions that return one value (scalar, aggregate, window), as lists of
/// whitespace-separated names, `#` to the end of a line a comment. SQL's own syntax
/// the parser reads as calls, which every warehouse has.
const SQL_NAMES: &str = include_str!("functions/sql.names");
/// PostgreSQL's: `pg_proc`'s, which the live oracle checks. The others are from each
/// warehouse's reference.
const POSTGRES_NAMES: &str = include_str!("functions/postgres.names");
/// The functions of PostgreSQL's common extensions, which live in whichever schema an
/// extension was installed in.
const POSTGRES_EXTENSION_NAMES: &str = include_str!("functions/postgres_extensions.names");
/// Redshift's beyond PostgreSQL's.
const REDSHIFT_NAMES: &str = include_str!("functions/redshift.names");
const SNOWFLAKE_NAMES: &str = include_str!("functions/snowflake.names");
const BIGQUERY_NAMES: &str = include_str!("functions/bigquery.names");
const DATABRICKS_NAMES: &str = include_str!("functions/databricks.names");

/// BigQuery's function namespaces: `SAFE.` before any function, and the families
/// called by a dotted name (`NET.HOST`, `HLL_COUNT.MERGE`, `KEYS.NEW_KEYSET`,
/// `AEAD.DECRYPT_STRING`).
const BIGQUERY_NAMESPACES: &[&str] = &["safe", "net", "hll_count", "keys", "aead"];

impl Warehouse {
    /// The lists of its built-in functions that return one value, beside SQL's own:
    /// Redshift has PostgreSQL's and the ones it adds; PostgreSQL its common
    /// extensions'.
    fn lists(self) -> &'static [&'static str] {
        match self {
            Warehouse::Postgres => &[POSTGRES_NAMES, POSTGRES_EXTENSION_NAMES],
            Warehouse::Redshift => &[POSTGRES_NAMES, REDSHIFT_NAMES],
            Warehouse::Snowflake => &[SNOWFLAKE_NAMES],
            Warehouse::BigQuery => &[BIGQUERY_NAMES],
            Warehouse::Databricks => &[DATABRICKS_NAMES],
        }
    }

    /// Whether `name` (a function's last identifier, any case) is a function this
    /// warehouse has built in, or SQL's own syntax for one: in its lists, or in the
    /// set-returning, aggregate and volatile ones, which every warehouse shares since
    /// each is short and spells the warehouses' names alike. A call to any other in a
    /// select list is one Freshet reads as returning one value without knowing it does
    /// ([`UnknownFunction`]).
    pub fn is_builtin_function(self, name: &str) -> bool {
        contains_name(builtin_names(Some(self)), name)
    }

    /// Whether a call qualified by `qualifiers` (every part of its name but the last)
    /// can be to one of its built-ins: whether they name where it keeps them.
    /// PostgreSQL's and Redshift's are in `pg_catalog` (in any database, which can only
    /// be the one connected to), Snowflake's under its `SNOWFLAKE` database
    /// (`SNOWFLAKE.CORTEX.COMPLETE`), which no account can make. Elsewhere the whole name
    /// must be the system's, since a project can name its own schema alike: BigQuery's
    /// are under its namespaces alone ([`BIGQUERY_NAMESPACES`]: `NET.HOST`,
    /// `SAFE.NET.HOST`), where `myproject.net.lower` is a UDF in a dataset named `net`;
    /// Databricks' are in `system.builtin`, where `main.builtin.abs` is a catalog's own
    /// schema. Any other schema is one a project made, and a function in it is the
    /// project's, whatever its name.
    fn keeps_builtins_under(self, qualifiers: &[Ident]) -> bool {
        let is =
            |part: &Ident, names: &[&str]| names.iter().any(|n| part.value.eq_ignore_ascii_case(n));
        match (self, qualifiers) {
            (Warehouse::Postgres | Warehouse::Redshift, [.., schema]) => {
                is(schema, &["pg_catalog"])
            }
            (Warehouse::Snowflake, [database, ..]) => is(database, &["snowflake"]),
            (Warehouse::BigQuery, [_, ..]) => qualifiers.iter().all(|q| is(q, BIGQUERY_NAMESPACES)),
            (Warehouse::Databricks, [catalog, schema]) => {
                is(catalog, &["system"]) && is(schema, &["builtin"])
            }
            _ => false,
        }
    }
}

/// The names `lists` hold, in the lists' syntax.
fn listed(lists: &[&'static str]) -> Vec<&'static str> {
    lists
        .iter()
        .flat_map(|list| {
            list.lines()
                .flat_map(|line| line.split('#').next().unwrap_or("").split_whitespace())
        })
        .collect()
}

/// Every built-in name of `warehouse`, or of every warehouse Freshet reads for `None`,
/// lowercased and sorted: SQL's list, the warehouse's own, and the shared
/// set-returning, aggregate and volatile lists. Made on first use.
fn builtin_names(warehouse: Option<Warehouse>) -> &'static [&'static str] {
    static NAMES: std::sync::OnceLock<Vec<Vec<&'static str>>> = std::sync::OnceLock::new();
    let tables = NAMES.get_or_init(|| {
        let shared = SET_RETURNING
            .iter()
            .chain(AGGREGATES)
            .chain(VOLATILE)
            .chain(VOLATILE_WITH_ARGUMENTS.iter().map(|(n, _)| n))
            .chain(VOLATILE_WORDS)
            .copied();
        let of = |warehouses: &[Warehouse]| {
            let own = warehouses.iter().flat_map(|w| w.lists().iter().copied());
            let mut names = listed(&std::iter::once(SQL_NAMES).chain(own).collect::<Vec<_>>());
            names.extend(shared.clone());
            names.sort_unstable();
            names.dedup();
            names
        };
        std::iter::once(of(&Warehouse::ALL))
            .chain(Warehouse::ALL.iter().map(|w| of(std::slice::from_ref(w))))
            .collect()
    });
    match warehouse {
        None => &tables[0],
        Some(w) => &tables[1 + Warehouse::ALL.iter().position(|a| *a == w).unwrap_or(0)],
    }
}

/// The functions of PostgreSQL's common extensions, lowercased and sorted.
fn extension_names() -> &'static [&'static str] {
    static NAMES: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names = listed(&[POSTGRES_EXTENSION_NAMES]);
        names.sort_unstable();
        names.dedup();
        names
    })
}

/// Whether the sorted, lowercased `names` hold `name` in any case.
fn contains_name(names: &[&str], name: &str) -> bool {
    if name.bytes().any(|b| b.is_ascii_uppercase()) {
        names
            .binary_search(&name.to_ascii_lowercase().as_str())
            .is_ok()
    } else {
        names.binary_search(&name).is_ok()
    }
}

/// Whether `name` (a function's last identifier, any case) is a built-in function of
/// any warehouse Freshet reads (`postgres`, `redshift`, `snowflake`, `bigquery`,
/// `databricks`, and PostgreSQL's common extensions) or SQL's own syntax for one:
/// whether it returns rows ([`is_set_returning_function`]) or one value. What a build
/// that does not say its warehouse counts as built in; [`Warehouse::is_builtin_function`]
/// answers for one warehouse.
pub fn is_builtin_function(name: &str) -> bool {
    contains_name(builtin_names(None), name)
}

/// Whether a call to `name` is to a function `warehouse` has built in, or, for `None`,
/// one of a warehouse Freshet reads. Called by its name alone, it is if the warehouse
/// has one of that name ([`Warehouse::is_builtin_function`]), since an unqualified
/// call finds a built-in first. Called with a schema, it is only if the schema is
/// where the warehouse keeps that function ([`Warehouse::keeps_builtins_under`]):
/// `pg_catalog.lower(x)` is PostgreSQL's, `analytics.lower(x)` the project's own. A
/// function of a PostgreSQL extension is built in under any schema on PostgreSQL,
/// since an extension's functions are in the schema it was installed in.
fn is_builtin_call(name: &ObjectName, warehouse: Option<Warehouse>) -> bool {
    let Some((last, qualifiers)) = name.0.split_last() else {
        return true;
    };
    if qualifiers.is_empty() {
        return contains_name(builtin_names(warehouse), &last.value);
    }
    let under =
        |w: Warehouse| w.keeps_builtins_under(qualifiers) && w.is_builtin_function(&last.value);
    let extension = matches!(warehouse, None | Some(Warehouse::Postgres))
        && contains_name(extension_names(), &last.value);
    extension
        || match warehouse {
            Some(w) => under(w),
            None => Warehouse::ALL.into_iter().any(under),
        }
}

/// A call, in a select list, to a function Freshet does not know: not built in and not
/// one the project declares set-returning or scalar ([`Reading`]). Freshet reads it as
/// returning one value, as a scalar function does. If it returns rows, the rows of its
/// SELECT depend on what it reads, and a plan can leave out a model whose rows it
/// changed.
///
/// Built in means the project's warehouse has it ([`Reading::warehouse`],
/// [`Warehouse::is_builtin_function`]), or any warehouse Freshet reads does when the
/// project does not say which ([`is_builtin_function`]). A call with a schema is to a
/// built-in only when the schema is where the warehouse keeps that function:
/// `pg_catalog.lower(x)` is, `analytics.lower(x)` is the project's own and reported.
///
/// A call that is an aggregate or a window function (`OVER`, `FILTER`, `WITHIN GROUP`,
/// `DISTINCT`), or sits inside one's arguments, is never reported: neither returns
/// rows, nor can a warehouse call one inside the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownFunction {
    pub model: String,
    /// As the SQL calls it, qualified or not.
    pub function: String,
}

impl std::fmt::Display for UnknownFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "model `{}` calls `{}` in a select list, a function Freshet does not know, \
             and reads it as returning one value",
            self.model, self.function
        )
    }
}

/// Each function `query`, model `name`'s, calls in a select list that `declared` does
/// not know, once each, in the order the SQL first calls it.
fn unknown_calls_in(
    name: &str,
    query: &Query,
    declared: &Declared,
    found: &mut Vec<UnknownFunction>,
) {
    /// Visits every query in the model, and each SELECT's list in its body.
    struct Lists<'a> {
        declared: &'a Declared,
        calls: Vec<String>,
    }
    impl Lists<'_> {
        fn body(&mut self, body: &SetExpr) {
            match body {
                SetExpr::Select(select) => {
                    for item in &select.projection {
                        if let SelectItem::UnnamedExpr(expr)
                        | SelectItem::ExprWithAlias { expr, .. } = item
                        {
                            let mut calls = Calls {
                                declared: self.declared,
                                calls: &mut self.calls,
                                depth: 0,
                                aggregates: 0,
                            };
                            let _ = expr.visit(&mut calls);
                        }
                    }
                }
                SetExpr::SetOperation { left, right, .. } => {
                    self.body(left);
                    self.body(right);
                }
                // A parenthesized query is visited as a query of its own.
                _ => {}
            }
        }
    }
    impl Visitor for Lists<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            self.body(&query.body);
            ControlFlow::Continue(())
        }
    }

    /// Visits one select-list item: its calls outside the queries it holds, which are
    /// [`Lists`]'s, and outside an aggregate's arguments.
    struct Calls<'a, 'c> {
        declared: &'a Declared,
        calls: &'c mut Vec<String>,
        depth: usize,
        aggregates: usize,
    }
    fn aggregates(f: &Function) -> bool {
        let distinct =
            matches!(&f.args, FunctionArguments::List(list) if list.duplicate_treatment.is_some());
        f.over.is_some()
            || f.filter.is_some()
            || !f.within_group.is_empty()
            || distinct
            || f.name
                .0
                .last()
                .is_some_and(|n| is_aggregate_function(&n.value))
    }
    impl Visitor for Calls<'_, '_> {
        type Break = ();
        fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.depth += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if let (0, Expr::Function(f)) = (self.depth, expr) {
                if aggregates(f) {
                    self.aggregates += 1;
                } else if self.aggregates == 0 && !self.declared.knows(&f.name) {
                    let written = f.name.to_string();
                    if !self.calls.contains(&written) {
                        self.calls.push(written);
                    }
                }
            }
            ControlFlow::Continue(())
        }
        fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if let (0, Expr::Function(f)) = (self.depth, expr) {
                if aggregates(f) {
                    self.aggregates -= 1;
                }
            }
            ControlFlow::Continue(())
        }
    }

    let mut lists = Lists {
        declared,
        calls: Vec::new(),
    };
    let _ = query.visit(&mut lists);
    found.extend(lists.calls.into_iter().map(|function| UnknownFunction {
        model: name.to_string(),
        function,
    }));
}

/// Volatile functions: called again with the same arguments, they can return another
/// value. Randomness, generated ids and sequences differ on every call; the clock
/// differs on every rebuild. A column that calls one changes whenever its model is
/// rebuilt ([`Column::volatile`]). Each warehouse's spellings are listed, since a name
/// one warehouse lacks is a name it never calls. User-defined functions are not
/// recognized here; a project declares its own ([`Reading::volatile_functions`]).
const VOLATILE: &[&str] = &[
    // Randomness.
    "random",
    "rand",
    "randn",
    "random_normal",
    "rand32",
    "rand64",
    "randcanonical",
    "gen_random_bytes",
    "crypt_gen_random",
    "array_sample",
    "array_shuffle",
    "shuffle",
    // Generated ids and sequences.
    "gen_random_uuid",
    "uuid",
    "uuidv4",
    "uuidv7",
    "uuid_generate_v1",
    "uuid_generate_v1mc",
    "uuid_generate_v4",
    "generate_uuid",
    "generateuuidv4",
    "generateuuidv7",
    "newid",
    "newsequentialid",
    "sys_guid",
    "uuid_short",
    "nextval",
    "currval",
    "lastval",
    "setval",
    "monotonically_increasing_id",
    "seq1",
    "seq2",
    "seq4",
    "seq8",
    // The clock.
    "now",
    "now64",
    "current_timestamp",
    "current_date",
    "current_time",
    "current_datetime",
    "localtime",
    "localtimestamp",
    "clock_timestamp",
    "statement_timestamp",
    "transaction_timestamp",
    "timeofday",
    "get_current_timestamp",
    "sysdate",
    "systimestamp",
    "sysdatetime",
    "sysdatetimeoffset",
    "sysutcdatetime",
    "getdate",
    "getutcdate",
    "utc_timestamp",
    "utc_date",
    "utc_time",
    "curdate",
    "curtime",
    "today",
    "yesterday",
];

/// Volatile only when called with so many arguments: `unix_timestamp()` reads the
/// clock, `unix_timestamp(ts)` converts its argument; `uuid_string()` is random, while
/// `uuid_string(namespace, name)` is a name-based UUID; `age(ts)` is the time since
/// `ts` today, while `age(end, start)` is the time between them.
const VOLATILE_WITH_ARGUMENTS: &[(&str, usize)] =
    &[("unix_timestamp", 0), ("uuid_string", 0), ("age", 1)];

/// Volatile words a warehouse takes without parentheses that the parser reads as a
/// name: Oracle's `SYSDATE` and `SYSTIMESTAMP`. (`CURRENT_TIMESTAMP` and its kind parse
/// as calls.)
const VOLATILE_WORDS: &[&str] = &["sysdate", "systimestamp"];

/// Whether `name` (a function's last identifier, any case) is a volatile function:
/// called again with the same arguments, it can return another value. With no
/// arguments, `unix_timestamp` and `uuid_string` are too.
pub fn is_volatile_function(name: &str) -> bool {
    VOLATILE.contains(&name.to_ascii_lowercase().as_str())
}

/// Whether `f` is a call to a volatile function: [`is_volatile_function`], one the
/// project declared, one of [`VOLATILE_WITH_ARGUMENTS`] with its count, or anything in
/// Oracle's `DBMS_RANDOM`.
fn is_volatile_call(f: &Function, declared: &Declared) -> bool {
    let arguments = match &f.args {
        FunctionArguments::None => Some(0),
        FunctionArguments::List(list) => Some(list.args.len()),
        FunctionArguments::Subquery(_) => None,
    };
    is_volatile_named(&f.name, arguments, declared)
}

/// Whether a call to `name` with `arguments` arguments (`None`: a subquery) is volatile,
/// wherever it is called: in an expression or read as a table.
fn is_volatile_named(name: &ObjectName, arguments: Option<usize>, declared: &Declared) -> bool {
    let Some(last) = name.0.last() else {
        return false;
    };
    is_volatile_function(&last.value)
        || declared.volatile(&last.value)
        || VOLATILE_WITH_ARGUMENTS
            .iter()
            .any(|(n, count)| arguments == Some(*count) && last.value.eq_ignore_ascii_case(n))
        || name
            .0
            .iter()
            .any(|part| part.value.eq_ignore_ascii_case("dbms_random"))
}

/// Whether `expr` itself (not what it holds) calls a volatile function. A bare
/// [`VOLATILE_WORDS`] name counts even when a source has a column of that name: it is
/// still read as one, so its refs are kept, and calling it volatile only rebuilds more.
/// So does a string that reads the clock ([`reads_the_clock`]).
fn is_volatile_expr(expr: &Expr, declared: &Declared) -> bool {
    match expr {
        Expr::Function(f) => is_volatile_call(f, declared),
        Expr::Identifier(id) => {
            id.quote_style.is_none()
                && VOLATILE_WORDS
                    .iter()
                    .any(|w| id.value.eq_ignore_ascii_case(w))
        }
        Expr::Value(value) => string_value(value).is_some_and(reads_the_clock),
        Expr::TypedString { value, .. } => reads_the_clock(value),
        _ => false,
    }
}

/// Words PostgreSQL reads the clock for when it reads a string as a date or time:
/// `'today'::date`, `timestamp 'now'`, `ts >= 'yesterday'`, `'tomorrow 10:00'`. Its
/// other special inputs (`epoch`, `infinity`, `allballs`) are constants.
const CLOCK_WORDS: &[&str] = &["now", "today", "tomorrow", "yesterday"];

/// Whether a string literal holds a [`CLOCK_WORDS`] word, in any case, among other
/// words or alone. SQL alone cannot tell which string a warehouse reads as a date — a
/// comparison with a date column does so silently — so every such string counts, a
/// label `'today'` with the rest: a rebuild too many, never one too few.
fn reads_the_clock(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphabetic())
        .any(|word| CLOCK_WORDS.iter().any(|w| word.eq_ignore_ascii_case(w)))
}

/// The text of a string literal: quoted any way, but not as bytes.
fn string_value(value: &Value) -> Option<&str> {
    match value {
        Value::SingleQuotedString(s)
        | Value::TripleSingleQuotedString(s)
        | Value::TripleDoubleQuotedString(s)
        | Value::EscapedStringLiteral(s)
        | Value::UnicodeStringLiteral(s)
        | Value::NationalStringLiteral(s)
        | Value::DoubleQuotedString(s)
        | Value::SingleQuotedRawStringLiteral(s)
        | Value::DoubleQuotedRawStringLiteral(s)
        | Value::TripleSingleQuotedRawStringLiteral(s)
        | Value::TripleDoubleQuotedRawStringLiteral(s) => Some(s),
        Value::DollarQuotedString(s) => Some(&s.value),
        _ => None,
    }
}

/// Whether anything in `node` — a subquery, a CTE, a table function or its
/// arguments — calls a volatile function.
fn calls_volatile<V: Visit>(node: &V, declared: &Declared) -> bool {
    struct Finder<'a>(&'a Declared);
    impl Visitor for Finder<'_> {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if is_volatile_expr(expr, self.0) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }

        // A function read as a table (`from draw_sample(3)`): its rows are what it
        // returns, so a volatile one returns other rows on every rebuild.
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            let (name, arguments) = match factor {
                TableFactor::Table {
                    name,
                    args: Some(args),
                    ..
                } => (name, args.args.len()),
                TableFactor::Function { name, args, .. } => (name, args.len()),
                _ => return ControlFlow::Continue(()),
            };
            if is_volatile_named(name, Some(arguments), self.0) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }
    node.visit(&mut Finder(declared)).is_break()
}

/// Whether `expr` calls a set-returning function anywhere in it, built in or
/// declared.
fn generates_rows(expr: &Expr, declared: &Declared) -> bool {
    struct Finder<'a>(&'a SetReturning);
    impl Visitor for Finder<'_> {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(f) if f.name.0.last().is_some_and(|n| self.0.contains(&n.value)) => {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    expr.visit(&mut Finder(&declared.rows)).is_break()
}

/// Output name for an unaliased projection item, when it's a plain column ref.
fn expr_output_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Identifier(id) => Some(id.value.clone()),
        Expr::CompoundIdentifier(ids) => ids.last().map(|i| i.value.clone()),
        _ => None,
    }
}

fn last_ident(name: &ObjectName) -> String {
    name.0.last().map(|i| i.value.clone()).unwrap_or_default()
}

/// A subquery an expression holds, analyzed in its own scope ([`subquery_refs`]).
enum Sub {
    /// `(select …)`, `x in (select …)`, `x = any (select …)`: the values it returns.
    Values(Query),
    /// `exists (select …)`: whether it returns rows.
    Rows(Query),
}

/// Visitor collecting identifier paths in an expression, and the subqueries in it,
/// which have scopes of their own. Names inside a subquery are its own to resolve,
/// so they are not collected here. A query anywhere else in an expression (a
/// function's subquery argument) is not analyzed, and forces the conservative
/// fallback.
struct RefCollector<'a> {
    idents: Vec<Vec<String>>,
    subqueries: Vec<Sub>,
    uncertain: bool,
    /// The expression calls a volatile function ([`is_volatile_function`], or one the
    /// project declared) outside its subqueries, which analysis reads in their own scope.
    volatile: bool,
    declared: &'a Declared,
    /// How many queries the visit is inside: names at depth 0 are this expression's.
    depth: usize,
    /// Subqueries recorded whose query the visit has not entered yet.
    pending: usize,
}

impl Visitor for RefCollector<'_> {
    type Break = ();
    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.depth > 0 {
            return ControlFlow::Continue(());
        }
        self.volatile |= is_volatile_expr(expr, self.declared);
        match expr {
            Expr::Identifier(id) => self.idents.push(vec![id.value.clone()]),
            Expr::CompoundIdentifier(ids) => self
                .idents
                .push(ids.iter().map(|i| i.value.clone()).collect()),
            Expr::Subquery(q) | Expr::InSubquery { subquery: q, .. } => {
                self.subqueries.push(Sub::Values((**q).clone()));
                self.pending += 1;
            }
            Expr::Exists { subquery, .. } => {
                self.subqueries.push(Sub::Rows((**subquery).clone()));
                self.pending += 1;
            }
            // A whole row read as one value (`row_to_json(t.*)`, `hash(*)`) holds every
            // column of its relation, and names none of them. A bare relation name
            // (`to_json(t)`) already reads as a column no source has.
            Expr::Wildcard | Expr::QualifiedWildcard(_) => self.uncertain = true,
            Expr::Function(f) if passes_whole_rows(f) => self.uncertain = true,
            _ => {}
        }
        ControlFlow::Continue(())
    }

    // Every query the visit enters at depth 0 is one just recorded, in order; any
    // other (a function's subquery argument) is a scope this does not analyze. Its
    // relations still reach `depends_on`; its columns prove nothing here.
    fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        if self.depth == 0 {
            if self.pending > 0 {
                self.pending -= 1;
            } else {
                self.uncertain = true;
            }
        }
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }
}

/// Whether a call takes whole rows as arguments: any `t.*`, and any `*` but `count(*)`'s,
/// which counts rows and reads no value. Such an argument holds every column of its
/// relation and names none of them.
pub fn passes_whole_rows(f: &Function) -> bool {
    let counts_rows = f
        .name
        .0
        .last()
        .is_some_and(|n| n.value.eq_ignore_ascii_case("count"));
    [&f.parameters, &f.args].into_iter().any(|args| match args {
        FunctionArguments::List(list) => list.args.iter().any(|arg| match arg {
            FunctionArg::Named { arg, .. } | FunctionArg::Unnamed(arg) => match arg {
                FunctionArgExpr::Wildcard => !counts_rows,
                FunctionArgExpr::QualifiedWildcard(_) => true,
                FunctionArgExpr::Expr(_) => false,
            },
        }),
        FunctionArguments::None | FunctionArguments::Subquery(_) => false,
    })
}

// ---- topo sort (on the raw dep map, before a Project exists) ----------------

fn topo_order(
    known: &BTreeSet<String>,
    deps: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<String>> {
    let mut indegree: BTreeMap<&str, usize> = known.iter().map(|k| (k.as_str(), 0)).collect();
    let mut downstream: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (m, ups) in deps {
        for up in ups {
            if known.contains(up) {
                *indegree.get_mut(m.as_str()).unwrap() += 1;
                downstream.entry(up.as_str()).or_default().push(m.as_str());
            }
        }
    }
    let mut queue: Vec<&str> = indegree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(k, _)| *k)
        .collect();
    queue.sort();
    let mut order = Vec::new();
    let mut i = 0;
    while i < queue.len() {
        let n = queue[i];
        i += 1;
        order.push(n.to_string());
        if let Some(ds) = downstream.get(n) {
            for d in ds {
                let e = indegree.get_mut(d).unwrap();
                *e -= 1;
                if *e == 0 {
                    queue.push(d);
                }
            }
        }
    }
    if order.len() == known.len() {
        Ok(order)
    } else {
        bail!(
            "dependency cycle among models: {:?}",
            indegree
                .into_iter()
                .filter(|(_, d)| *d > 0)
                .map(|(k, _)| k)
                .collect::<Vec<_>>()
        )
    }
}

#[cfg(test)]
mod tests;
