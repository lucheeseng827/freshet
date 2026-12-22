# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/) (pre-1.0: minors may change the API).

## [Unreleased]

### Added
- **Kubernetes manifests (`deploy/`).** The state server, the warm planner and a Job that
  plans each change, on the 0.5.0 image pinned by digest, built with kustomize, and the
  Argo CD and Flux objects that deploy them from Git. No token is in a manifest, and every
  pod meets the `restricted` Pod Security Standard.

### Fixed
- **A failed plan shows in Argo CD.** The plan Job was a `PostSync` hook, and Argo CD could
  read the previous Job's success as the new one's, so a model with a typo was reported as
  a good sync. It is now an ordinary Job that Argo CD recreates on each change, and a
  failed plan turns the application `Degraded`. If you copied `plan-job.yaml`, take the
  new annotations and alert on the application's health.
- **One command deploys every change.** A second `kubectl apply -k` failed, because a Job
  cannot change in place; `kubectl apply --force -k` recreates it.

## [0.5.0] — 2026-12-21

A fingerprint Freshet writes itself, and fewer rebuilds after an edit. A model's
fingerprint now hashes its parsed query in bytes Freshet spells (`AstV3`), not the
parser's debug text, so the parser can be upgraded in 0.6 without a model looking
edited. A plan names a function Freshet does not know, `project.json` can name the
models' schema, the column proof reads column lists and renamed computed columns, and
the daemon plans from and commits to hosted state. On the adversarial corpus, now 37
edits whose right plans PostgreSQL confirms, every planner rebuilds 4 models beyond the
66 that must (0.4: 8, and 6 for the dbt reading), and none leaves one out. A
one-model edit at 100,000 models plans 13% faster than on 0.4.1 and 15% faster than
on 0.3.1, on one host (5.43 s against 6.22 s, and 5.02 s against 5.89 s; medians of
ten, in rotated rounds).

**Upgrading from 0.4.** Nothing rebuilds because of the upgrade. The first plan over a
state 0.4 committed re-keys each model's fingerprint and makes its column shape again,
which takes longer that once (9.3 s at 100,000 models, where a steady plan takes
4.6 s), and committing it writes the bytes a fresh commit writes. That was checked
from 0.4.1, 0.4.0 and 0.3.1, on a generated project of 100,000 models and on each of
the corpus's projects the older release can read. **Commit a plan under 0.5 before
moving to 0.6**, even one that rebuilds nothing: 0.6 upgrades the parser and cannot
compute the fingerprints 0.4 wrote, so a state last committed by 0.4 rebuilds every
model once there. Going back to 0.4 rebuilds every parsed model once, since 0.4
cannot compute `AstV3`. A `planner-embed/10` or `/11` request is a valid `/12`
request, since every revision only adds. `freshet-airflow` and `freshet-dagster` 0.5
need `freshet-plan` 0.5, so upgrade the Python packages together. Rust embedders:
`freshet_sql::undeclared_in`, `freshet_embed::reading_of` and
`freshet_core::BackfillPlan` changed, and the hosted-state client moved into
`freshet-state-server` (Changed, below).

### Added
- **The plan names a function Freshet does not know (`planner-embed/12`).** Freshet
  reads a call in a select list as returning one value unless it knows otherwise. If
  the function in fact returns rows, every other column of that select reads what it
  reads, and a plan could leave out a model those rows change. A call to a function
  that is neither a built-in of the project's warehouse (PostgreSQL's own, checked
  against `pg_proc` by the oracle, and its common extensions; Redshift's with
  PostgreSQL's; Snowflake's; BigQuery's; Databricks') nor declared is now a warning:
  `code: "unknown_function"`, naming it in the new `function` field (its `table` is
  empty and its `candidates` are `[]`). Another warehouse's built-in counts for
  nothing (`split(x, ',')` on PostgreSQL is the project's own), and one called with a
  schema counts only where its warehouse keeps it (`pg_catalog.lower`, BigQuery's
  `SAFE.` and `NET.`): `analytics.lower(x)` is the project's own, whatever its name. A
  project that names no warehouse counts every warehouse's. Redshift's spatial
  functions, Databricks' `ST_` functions and `iff`, and Snowflake's
  `REGEXP_EXTRACT_ALL` and `ST_ASBINARY` are in their warehouses' lists. Declare it in
  `set_returning_functions` if it returns rows, or in the new `scalar_functions`
  (`project.json`, the wire, the daemon's reload) if it returns one value, and the
  warning goes. `--strict-refs` does not refuse it: a project's own scalar function is
  common. Every command that loads a project prints it, and so do the daemon, the
  bindings, `freshet-plan` (`PlanWarning.function`) and the Python SDK
  (`UnknownFunctionWarning`, its own class); dagron-state holds the plan for a person,
  as it holds any warning. The corpus case `rows_made_by_a_project_function` plans
  with the warning, and declared, plans what PostgreSQL confirms.
- **`project.json` can name the models' schema (`schema`, `planner-embed/12`).** A
  table resolved by its last name, so `elsewhere.stg_orders`, another schema's table,
  read as the model `stg_orders`, and its reader rebuilt with it. Once `project.json`
  says `"schema": "analytics"`, a name qualified with another schema is no model, and
  `sources.json` can declare it under its schema (`"elsewhere.stg_orders": […]`).
  Schemas compare in any case, so only a schema that is surely another counts. A name
  without a schema, and every name in a project that names none, resolves as before.
  An empty `schema` is refused. The wire, the daemon's reload (and its answer, which
  names it back), `--watch`, the browser app and the Python SDK (`reload(schema=…)`,
  `load_schema`) carry it. The dbt reading needs none: dbt draws a model's edges from
  its `ref()` calls, so a table named as written was never an edge.
- **The column proof reads a derived table's or a CTE's column list.** In `from (select
  …) as m(a, b)` the list names the items under it by position, as lineage already
  read it; the proof now does too, so an edit to one of those items narrows to its own
  column.
- **The column proof reads a computed column renamed.** `shapes` now keeps, beside
  each item's expression digest, the names an item has where it is not a plain column
  passed through. A column whose expression is unchanged under a new name reads as
  renamed, and what reads it follows it, where before every column of the model
  counted as changed. The engine and the funnel now plan `computed_column_renamed` as
  dbt does.
- **A plan shows itself in a notebook.** In `freshet-plan`, a Jupyter cell whose value
  is a `Plan` (`parse_plan(plan_dict(request))`) shows a table: each model in plan
  order, why it is in the plan, how much of it rebuilds, what it writes and what it
  waits for, with a cold plan, the planner's warnings and any widened write said under
  it, in `freshet_plan.explain`'s words. Every name and message is escaped. `Plan.rows()`
  is the same plan as one plain dict per model, for `pandas.DataFrame(plan.rows())`.
  The package still depends on nothing.
- **`freshet-serve --state URL`: the daemon starts from and commits to hosted state.**
  Point it at a `freshet-state-server` state, the URL `freshet --state` takes, with the
  token in `FRESHET_STATE_TOKEN`, and a restarted, rescheduled or rolled-out daemon
  plans warm. Before each plan it asks the state's version, and plans against another
  writer's commit when there is one. A `commit` lands only if the state is still at the
  version its plan was computed against, and is otherwise refused (`state moved: …;
  re-plan`), never written over the other writer's. A commit the server could not be
  reached for stays staged for a retry; one with nothing new to write writes nothing.
  The `committed` answer carries `state_version`, and the revision its plan was checked
  against, also when a reload landed while the store was writing. Library users get the same through
  `ProjectCache::with_store` and the `StateStore` trait; the `hosted` feature (on with
  `http`) implements it.
- **Each model names every column the plan moves (`planner-embed/11`).** A model's
  reason names one cause, so with two changes reaching `customer_features` its reason
  named `region` and not `ltv`. Each planned model now carries `changed_columns`, the
  union from every change that reaches it (what changed in a model that changed
  itself), and `owed: true` when the partition ledger owes it partitions. Additive:
  readers of `/10` ignore both. `freshet-plan` reads them into `PlanModel`, its rows and
  its notebook table; `freshet_core::columns_reached` is the rule the planner walks.
- **The Python SDK sends the daemon's bearer token.** `freshet_sdk.Client(base_url,
  token=…)`, or `FRESHET_SERVE_TOKEN` in the environment, adds `Authorization: Bearer
  …` to every request, so the SDK reaches a daemon started with a token (which
  `deploy/kubernetes/serve` always is). The token goes to whatever `base_url` the
  client is given; pass `token=""` for a daemon that should not receive it.
- **`freshet-serve --port 0` takes a free port and names it** on its startup line; the
  daemon now binds before it announces.

### Changed
- **Fingerprints hash the parsed query in bytes Freshet spells (`AstV3`).** Until now
  the fingerprint of a model's SQL hashed `sqlparser`'s tree as Rust's derived `Debug`
  prints it (`AstV2`). Neither Freshet nor the parser promises to keep that output, and
  from `sqlparser` 0.53 it holds every identifier's position in the SQL, so upgrading
  the parser would have made every model look edited. `AstV3` writes the same tree,
  folded and without redundant parentheses, in an encoding of Freshet's own: each enum
  value is its variant's name as text, then its fields; lists carry their length;
  strings end in `0xff`. Two models share an `AstV3` value exactly when they shared an
  `AstV2` one, which a test holds over every query the planner's tests use, every
  corpus model and their cosmetic variants, under every folding. A query whose body is
  DML, or that holds ClickHouse's `NESTED` type, is fingerprinted as its text
  (`TextV2`), which rebuilds it on any edit. **Upgrading rebuilds nothing:** the first
  plan over a state 0.4 committed re-keys each model (about 1.9 s more at 100,000
  models, until a plan is committed), and the commit writes `AstV3`; the daemon
  re-keys as `freshet plan` does. Upgrade through 0.5, and commit a plan under it even
  when it rebuilds nothing: 0.6 moves the parser and cannot compute `AstV2`. Such a
  plan changes fingerprints, so `freshet submit --with-next-state` sends it, with 0
  models, to a consumer that approves each commit. A model renamed in the same plan as
  the upgrade is rebuilt once, as a new model is. Hashing the tree is about twice as fast, and the
  one-model edit at 100,000 models plans 7–13% faster than 0.4.1 on the same host, in
  two runs. `AstV3`'s
  values over every query the tests use are pinned: 3,591 spellings of 644 queries,
  under every folding ([API.md §2b](docs/API.md#2b-frozen-formats)). So are the column
  proof's shape digests over the same queries: 3,476 spellings of 624. The parser
  upgrade in 0.6 must leave every one as it is.
- **The corpus's over-rebuilds: 4 for the CLI, the bindings and the facade, and 4 for
  dbt** (from 8 and 6), none missed. With the corpus's new case it plans 70 models
  where 66 must rebuild, under every planner.
- **A shape digest ends in names**: after the hashed words, `#`, then each name as
  its length, `:` and the name (`#7:dollars`, or `#` alone). 0.5 reads a 0.4 state's
  digests as before, and the first plan after upgrading makes each unchanged model's
  shape again, one parse per model, so the state it commits is the one a fresh plan
  commits. 0.4.x reads every 0.5 digest as one it cannot decode, and narrows nothing
  for that model: it plans more after a downgrade, never less. A shape read under a
  column list also hashes a word that says so, so the first edit after upgrading to
  a model with one counts its every column, as an edit to a model with no shape does.
  No fingerprint moves: upgrading rebuilds nothing.
- `freshet_sql::undeclared_in` takes the project's reading (a `Folding` still
  converts), so it reads the models' schema; `freshet_embed::reading_of` takes the
  schema as a fifth argument.
- **`freshet restate` needs `--partitions`.** Without it the command is a usage error
  (exit 2); before, it planned each incremental model's partitions as none and priced a
  rewrite of the whole relation at 0 CU. `freshet-embed`'s and `freshet-api`'s
  `plan_restatement` refuse an empty list too. `a..b` is every day from `a` to `b`, as
  for `freshet move`, and a model that declares a grain takes only keys of it, with or
  without `--sql`: `2026-13-45` is refused rather than recorded as owed.
- **The hosted-state client lives in `freshet-state-server`** (feature `client`, with
  no server and no async runtime), and `freshet-cli` and `freshet-serve` both speak
  through it. The server is that crate's default feature `server`. `freshet-cli` and
  `freshet-serve` no longer depend on `freshet-api`, which neither used.
- `freshet_core::BackfillPlan` gains `columns`, each planned model's moved columns; a
  plan built by hand adds `..Default::default()`.

### Fixed
- **An owed restatement keeps its reasons on the next plan.** `freshet restate --state`
  printed the chain (`downstream of stg_orders via [order_day,orders,revenue]`); the
  next `freshet plan`, re-planning it from the ledger, printed `(directly changed)` for
  every model. It now plans the owed model as directly changed with the restated
  columns and its readers by the planner's own rule, so they keep their chain, and says
  `(owed: an unsettled restatement)`, or `; owed` beside an edit.
- **The daemon's restatements carry a declared window forward.** `freshet-serve`
  restated through `freshet-api`'s identity mapping, so restating a day rebuilt a
  3-day reader for that day alone, where the CLI rebuilt the three. It now plans as
  the CLI does.
- **`freshet-serve --watch` follows a mounted ConfigMap's update.** The kubelet writes
  the new files to a hidden directory and swaps the folder's `..data` link, so no
  watched path changed and the daemon kept the old project. The watch now wakes on that
  swap and reads each file through its link.
- **A closed pipe ends the CLI quietly.** `freshet plan … | head` exited 101 with a
  panic once `head` had gone; it now ends as a Unix tool does.
- `freshet plan --help` says `--recreate` and `--schema` need `--sql`.
- The CI guide's `freshet-ci.sh` re-plans the newest `main` after another commit
  landed. It re-planned the job's own checkout, which, when that commit came from a
  later merge, rebuilt the older SQL and committed it, undoing the merge.
- `freshet-api`'s and `freshet-state`'s crate docs no longer say the CLI plans through
  `SqlColumnProof`, or that `freshet-state-server` is a `StateBackend`.

## [0.4.1] — 2026-12-15

A plan of a large project is as fast as 0.3.1's again. Nothing else changes: plans,
committed state and every frozen format are byte for byte as 0.4.0's.

**Upgrading from 0.4.0.** Nothing rebuilds because of the upgrade. A `state.json` that
0.4.0 committed plans as "nothing to backfill", and committing it again writes the
bytes a fresh commit writes. That was checked on a generated project of 100,000 models
and on each of the corpus's 36 projects. The Python packages need no change together:
`freshet-airflow` and `freshet-dagster` 0.4 accept `freshet-plan` 0.4.1.

### Fixed
- **A plan of a large project is as fast as 0.3.1's again.** 0.4.0's slowdown was
  not the work of marking volatile columns but how each column's references were
  stored afterwards. They were collected through a filter, so every column's vector
  grew from four and kept the spare room, and at 100,000 models the allocator's extra
  work made a plan 22–31% slower than 0.3.1's, depending on the host. The references
  are collected at their size again. The CLI also leaves the loaded project to the OS
  when it exits, instead of freeing it one allocation at a time. On one host, in
  rotated rounds, a one-model edit at 100,000 models plans in 5.58 s, where 0.4.0
  took 7.76 s and 0.3.1 5.95 s (medians of twenty). Plans and committed state are
  byte for byte as 0.4.0's, and the plan-quality sweep is unchanged.

## [0.4.0] — 2026-12-12

Fewer rebuilds after a code edit, and none missed. The column proof narrows an edited
model in the core's facade as it does in the CLI, a subquery is read in its own scope,
a rebuild that redraws a volatile column rebuilds what reads it, and a project
declares the functions only it knows. Every format another program reads is frozen.
On the adversarial corpus, 36 edits whose right plans PostgreSQL confirms, the CLI
and the bindings rebuild 70 models where 62 must (the dbt reading 68), and no planner
leaves one out.

**Upgrading from 0.3.** Nothing rebuilds because of the upgrade: a `state.json` that
0.3 committed is read as it is, and a fingerprint written under an older scheme is
re-keyed. A 0.3 plan request is a valid `planner-embed/10` request, since every
revision only adds. `freshet-airflow` and `freshet-dagster` 0.4 need `freshet-plan`
0.4, so upgrade the Python packages together. Rust embedders: `freshet_core::Column`
has a new field, and the column proof takes a `freshet_sql::Reading` (Changed, below).

### Added
- **The formats are frozen.** What another program reads from Freshet, and what a later
  Freshet reads from an earlier one, now changes only as a new version, and a version
  only adds. That covers the plan contract (from `planner-embed/8`; this release
  speaks `/10`), the move contract (`freshet-move/1`), `state.json`, `costs.json` and
  `project.json`. Each has a lock,
  one line per JSON path with its type, that a test checks the code against. A new
  field or enum variant fails to compile until the test records it. The newest lock
  must be the version the crate speaks, and each lock must keep every line of the one
  before. See [API.md §2b](docs/API.md#2b-frozen-formats).
- **A fingerprint is Freshet's own hash, whatever compiler built it.** Fingerprints and
  shape digests were `std`'s `DefaultHasher` over `std`'s own encoding of each value,
  and Rust leaves both free to change between releases. A toolchain upgrade could
  then have made every model in a committed `state.json` look edited, and rebuilt the
  project. They are now SipHash-1-3, keyed with zeros, over bytes Freshet spells
  itself: a string's UTF-8 bytes and then `0xff`, an integer's little-endian bytes.
  That is the hash `DefaultHasher` ran, so no fingerprint already written moved.
  Fifteen models' fingerprints under every scheme, and their shape digests, are
  pinned by a test. One input is still not Freshet's: the `AstV2` fingerprint hashes
  the parsed tree as Rust's derived `Debug` prints it, which the pinned vectors watch
  but cannot guarantee. Embedders: `freshet_state::FingerprintHasher`. `PlanRequest`,
  `RenderRequest`, `WireModel` and `Restate` now derive `Serialize`.
- **What the column proof saves after a code edit is measured on the corpus.** Each
  corpus case's edit is planned twice, against the state before it as it is and with
  its `shapes` taken away, so that every column of a redefined model counts as
  changed. The median edit plans 2 models with the proof and 3 without, and over the
  36 cases the rebuilds beyond what changes fall from 36 to 8. The counts are pinned in
  `results/corpus-column-diff.json`, and a test fails if the proof adds a model, or if
  the median or the total stops falling
  ([BENCHMARKS.md](docs/BENCHMARKS.md#after-a-code-edit-what-the-column-proof-saves)).
- **The core's facade plans a code edit as the funnel does.** `freshet-api`'s
  `BackfillPlanner` counted every column of a changed model, wrote no shapes,
  fingerprinted SQL text and followed no rename, so an embedder of the core got the
  column proof, the parsed fingerprint and rename following only through
  `freshet-embed`'s funnel. It now takes a proof (`with_column_proof`), which
  fingerprints the project (`ColumnProof::fingerprint`, the core's text fingerprint
  unless the proof overrides it), counts only the columns it says an edit reaches,
  and names the redefined models whose definition did not move
  (`Narrowed::unchanged`), which are committed re-keyed and not planned. The facade
  only lets a proof narrow: a redefined model the proof says nothing of counts every
  column. The proof the CLI, the daemon and the bindings use is
  `freshet_embed::SqlColumnProof { reading }`: it fingerprints each parsed query,
  re-keys a fingerprint written under another scheme (so plugging it into a facade
  that ran without it rebuilds nothing), and follows renamed models and columns.
  `freshet_embed::Narrowed` is now `freshet_api::Narrowed`, re-exported. On the
  corpus, the facade with the proof plans 70 models, exactly the funnel's in every
  case, where it plans 113 without, for 62 that must rebuild, and misses none
  (`results/corpus-column-diff-facade.json`). Each plan with the proof parses every
  model, and taking the proof out again redefines every model once.
- **A project declares its own volatile functions.** The planner knows the
  warehouses' own (`random()`, `now()`, `gen_random_uuid()`, …), not a function the
  project wrote, which it read as deterministic: a model reading
  `analytics.draw_sample(id) as bucket` kept the old draws whenever its model rebuilt
  for another column. `project.json` now names them, `{"volatile_functions":
  ["analytics.draw_sample"]}`, and a column calling one is volatile as a column
  calling `random()` is, in its value, in what decides its rows, or read as a table
  (`from analytics.sample_rows(10)`). A name matches a call by its last part, in any
  case, which can mark more than meant but never less. Declaring one rebuilds nothing
  by itself. A dbt project declares nothing: the manifest's `functions` (dbt 1.11 and
  later) are read, each volatile unless its `volatility` is `deterministic`, so an
  unset one counts, as PostgreSQL's and Snowflake's default is volatile. A function
  created outside dbt is not in the manifest, and is not known. The plan contract is
  now `planner-embed/9`: a request's `volatile_functions`, its response unchanged, and
  `project.json`'s lock is version 2. The daemon's `reload` takes the list and names
  it back, and reads it from `project.json` for `--project` and `--watch`; the Python
  SDK's `reload(..., volatile_functions=...)` refuses a daemon that does not name it
  back, and `load_volatile_functions` reads it; the browser page reads it from the
  `project.json` it is given
  ([API.md](docs/API.md#contract-v9--volatile_functions)). Embedders:
  `freshet_sql::Reading` is a `Folding` and the declared functions;
  `analyze_with` and `build_project_taking` take `impl Into<Reading>`, so a `Folding`
  still works. `freshet_embed::PlanRequest`, `ProjectSettings`,
  `freshet_serve::Request::Reload` and `Response::Reloaded` each have a
  `volatile_functions` field, `freshet_embed::reading_of` builds the reading, and
  `freshet_dbt::Manifest::volatile_functions` lists a manifest's.
- **A project declares its own set-returning functions.** Called in a select list, a
  function that returns rows decides how many rows its model has: `select order_id,
  explode_items(items) as item from orders` repeats `order_id` once per item. The
  planner knows the warehouses' own (`unnest`, `generate_series`, `explode`, …), so
  the columns beside a call to one read what it reads. One the project wrote reads,
  in SQL, as a function of one value, so an edit to `items` upstream rebuilt what
  reads `item` and left what reads `order_id` stale, and an edit to the call was
  narrowed to `item` alone. `project.json` now names them, `{"set_returning_functions":
  ["analytics.explode_items"]}`, matched as `volatile_functions` are, and the column
  proof counts every column of a model whose call to one is edited. Declaring one
  rebuilds nothing by itself; the next edit to a model calling one counts every column
  of it, once. In a dbt project, a manifest function whose `type` is `table` counts.
  The plan contract is now `planner-embed/10`: a request's `set_returning_functions`,
  its response unchanged, and `project.json`'s lock is version 3. Every reader of
  `volatile_functions` reads it too: the CLI, the daemon's `reload` (which names it
  back, and rebuilds its whole project when it changes) and `--project`/`--watch`, the
  Python SDK (`reload(..., set_returning_functions=...)`,
  `load_set_returning_functions`) and the browser page
  ([API.md](docs/API.md#contract-v10--set_returning_functions)).
- **A dbt project declares the functions dbt did not create.** `freshet explain
  --against` reads a `freshet.json` beside `dbt_project.yml`, with `project.json`'s
  two lists, `volatile_functions` and `set_returning_functions`, for functions a
  migration or an extension created, which the manifest cannot list. It is not named
  `project.json` because other tools keep one at a project's root (Nx does). A
  `warehouse` in it is refused, since a dbt project's warehouse is the adapter its
  manifest was compiled for, and so is any other field or an empty name. The report
  names the file it read (`artifacts.declarations`). Embedders:
  `freshet_dbt::Declarations`, `explain_declaring` and `DbtProject::build_declaring`.

### Changed
- **`freshet-airflow` and `freshet-dagster` require `freshet-plan` 0.4.** They pinned
  `freshet-plan>=0.3,<0.4`, which 0.4.0 would not satisfy; they now pin
  `>=0.4,<0.5`.
- **A plan of a large project takes about a fifth longer.** Marking volatile columns
  carries a marker through every query's analysis. On one host, a one-model edit at
  100,000 models plans in 6.86 s, where 0.3.1 took 5.62 s (medians of five), most of
  it in loading the project. The scheduled gate's run took 6.37 s against its 10 s
  budget ([BENCHMARKS.md](docs/BENCHMARKS.md#the-scheduled-gate)).
- **Embedders: the column proof and the fingerprinter take a `freshet_sql::Reading`.**
  What the proof reads depends on the functions a project declares set-returning, so
  `freshet_embed::SqlColumnProof` is `{ reading }`, not `{ folding }` (a `Folding`
  converts with `.into()`), and `narrow`, `narrow_with`, `narrow_renamed` and
  `plan_code_change` take `&Reading`. `AstFingerprinter::reading` sets the whole
  reading, which makes the fingerprinter `Clone`, not `Copy`; a fingerprint still
  depends on the folding alone. `freshet_fingerprint::columns` and `sqlscan::shape`
  take the reading, or its `freshet_sql::SetReturning`.
- **A model that reads another only inside a subquery rebuilds when what the subquery
  reads changes, not on any change to it.** A column computed with a scalar, `IN` or
  `EXISTS` subquery, or in a query filtered by one, was assumed to read everything its
  model reads. A subquery is now analyzed in its own scope: a name it does not have
  resolves in the query around it (a correlated subquery), a value it returns reads
  what its columns read, and `EXISTS` reads what decides its rows (and what its select
  list reads, when that calls a function that may return a set). `where id in (select
  customer_id from stg_orders where status = 'paid')` no longer rebuilds when
  `stg_orders` changes only its `amount`. A subquery that cannot be proven stays
  conservative: a `*` over a source of unknown columns, a name neither it nor the query
  around it has, a name of three parts (`schema.table.column`), a reference out of a
  `LATERAL` subquery, a subquery passed to a function. Checked against PostgreSQL by
  the lineage oracle, which now also generates correlated scalar, count and
  `[NOT] EXISTS` subqueries: over its 26,136 three-model chains, rebuilds beyond the
  models that changed fell from 25,999 to 23,018, with none missed. The plan-quality
  sweep ([BENCHMARKS.md](docs/BENCHMARKS.md#plan-quality-across-lineage-densities))
  now generates `IN`, `EXISTS` and correlated scalar reads too, and reports the plan
  against the conservative one, which reads such columns as 0.3.1 did: that is the
  whole closure on those projects, and this plans only the models that change,
  19–37% of it for an edited value.

### Fixed
- **Whitespace inside a string is part of its value.** The core's fingerprint, and the
  one Freshet falls back to for SQL that does not parse, collapsed every run of
  whitespace, inside quoted text too. Fixing `where status <> 'partly  refunded'` to
  `'partly refunded'` changed no fingerprint, so nothing rebuilt, though the filter
  now drops a row. A line break after a `--` comment counted as a space too, though
  the comment ends at it. Both fingerprints now collapse only the whitespace between
  tokens:
  - quoted text and comments are kept as written;
  - a line break is kept where it ends a comment, or where it separates two strings
    (PostgreSQL joins those into one);
  - from anything dialects read differently, the rest of the SQL is kept as written:
    `$$`, a backslash or a doubled quote inside quotes, backticks, brackets, a
    comment inside a comment.

  A new oracle has PostgreSQL run 500 generated queries both as written and as
  normalized, and gets the same answer for every one. The normalization releases
  before 0.4.0 used changes what some of them mean, and the oracle checks that it
  does. The scheme is new (`TextV2`, tag 3), with frozen vectors of its own.
  Fingerprints that an earlier release committed are re-keyed, not rebuilt, by the
  core's facade (`freshet_state::rekeyed_from_v1`) and by `reconcile`. Re-keying
  reads a stored value under the scheme that wrote it, so the first plan after
  upgrading still misses an edit made before the upgrade that changed only whitespace
  inside a string, as that release would have.

  Models that parse were never affected: `AstV2` hashes the parsed tree, which keeps
  a string as written. That covers every model the CLI, the daemon and the bindings
  plan. The facade without a proof, and `freshet explain`'s dbt reasons, were
  affected. The new corpus case `whitespace_inside_a_string` fails the facade without
  a proof under the old normalization. Embedders get
  `freshet_state::{normalize_sql, fingerprint_model, fingerprint_project_v1,
  rekeyed_from_v1, TEXT_SCHEME}` and `FingerprintScheme::TextV2`.
- **A string the warehouse reads as the clock is volatile.** PostgreSQL reads `'now'`,
  `'today'`, `'tomorrow'` and `'yesterday'` as the time it is when a string becomes a
  date or a timestamp, so `'today'::date`, `timestamp 'now'` and `where day >=
  'yesterday'` change from one run to the next as `now()` does, and a model reading
  one was read as constant. Any string holding one of those words, alone or beside a
  time (`'tomorrow 10:00'`), now counts as calling the clock. SQL alone cannot tell
  which strings a warehouse reads as a date, so a label `'today'` counts too: a
  rebuild too many, never one too few. `'epoch'`, `'infinity'` and `'allballs'` are
  constants. The lineage oracle asks PostgreSQL which of its special date inputs read
  the clock, and fails on any the planner reads otherwise.
- **A rebuild that redraws a volatile column rebuilds what reads it.** A column that
  calls `random()`, `gen_random_uuid()`, `nextval`, `now()`, `current_date` or another
  volatile function changes every time its model is rebuilt, whatever made it rebuild.
  The planner counted only the columns a change reached: `y + random() as c` reads
  `y`, so a change to `x` alone rebuilt the model, redrew `c`, and left a model that
  reads only `c` on the old draws. The column proof made it easier to reach: an edit
  proven to change `b` in `select random() as a, b + 1 as b` skipped every reader of
  `a`. `freshet-sql` now marks such a column `volatile`, whether the call is in its
  value or in what decides its rows, and carries the call through CTEs, derived
  tables, set operations and subqueries as it carries a column. Every model a plan
  rebuilds counts its volatile columns as changed, and so the columns it reads from a
  view's volatile ones, since a view stores nothing and the rebuild draws again (a
  table reading a view's `now() - created_at as age`). The clock counts too, so a
  `current_timestamp as loaded_at` rebuilds its readers whenever its model rebuilds.
  The lineage oracle now generates `random()` columns and `random()` row filters,
  drawn once per build and redrawn only for the models the plan rebuilds: without the
  planner's rule it finds 600 stale readers over its 32,760 chains, and with it none.
  Embedders: `freshet_core::Column` has a `volatile` field, so a `Column { .. }`
  literal names it (`Column::new` is unchanged and `with_volatile` sets it), and
  `Model::volatile_columns` lists them; `freshet_sql::is_volatile_function` is the
  list of names. It is checked against PostgreSQL: every function `pg_proc` marks
  volatile is in it, or is not a value a column could hold (the server's state, large
  objects, maintenance), so `currval`, `lastval`, `setval`, `array_sample` and
  `array_shuffle` joined it, with `uuidv4`, `uuidv7`, Spark's `shuffle` and
  `monotonically_increasing_id`, and `age(ts)` with one argument, which is the time
  since `ts` today. A project's own functions are declared (Added, above).
- **An edit to what a set-returning call reads rebuilds every column beside it.** The
  column proof keeps a call such as `explode(tags) as tag` in a model's frame, so an
  edit to the call counted every column, but an edit to what it reads further up the
  query did not: in `with c as (select id, other as tags from raw) select id,
  explode(tags) as tag from c`, the new `tags` changes how many rows every column
  has, and the proof counted `tag` alone, leaving what reads `id` stale. It now gives
  up when a changed column feeds a call that makes rows, built in or declared.
- **A column moved past one the column proof keeps in place counts as moved.** The
  proof matches a model's projection items by name and keeps some in its frame: a
  call that makes rows, an aggregate with no GROUP BY, a column the query's own filter
  or grouping names. Moving a matched item past a kept one (`select customer_id,
  sum(x) as total … group by customer_id` to `select sum(x) as total, customer_id …`)
  showed in neither, so a model naming the columns by position (`from revenue as
  r(customer, cents)`) read other columns and was not rebuilt. Where the query's own
  SELECT keeps such an item beside a matched one, every proven edit now counts the
  columns as moved, so what reads the model by position rebuilds. The shape digest is
  unchanged. Two corpus cases cover both, checked against PostgreSQL
  (`rows_made_from_a_changed_column`, `column_moved_past_a_grouping_key`).
- **`scripts/compare.sh` counts a cold plan's models.** With no state file,
  `freshet plan` prints a note before the plan (`cold plan: … every model
  rebuilds`), and the script read only the output's first line. So every run since
  the note appeared reported the "plan vs no prior state" row as `MISMATCH
  (expected N): ? models in plan`, and `freshet-bench-manifest --gate` failed its
  answers rule on that row. The plan itself was right: every model, as expected. The
  script now reads the plan's own line wherever it falls.

## [0.3.1] — 2026-12-06

### Added
- **Releases are published to crates.io, PyPI and Docker Hub.** The release workflow
  (`.github/workflows/release.yml`) starts when a release is published here and
  builds everything from the tagged source. It publishes the twelve library and binary
  crates (the core first), the five Python packages and the `freshet-planner` wheels
  (abi3, CPython 3.8+: Linux x86_64 and aarch64, macOS, Windows), and the image
  `mancube/freshet` for linux/amd64 and linux/arm64. The image is signed keylessly,
  with build provenance ([SECURITY.md](SECURITY.md#verifying-a-release)). Each
  wheel and each platform's image is run on its own platform before anything is
  published, and nothing reaches crates.io or PyPI until every build has passed. A
  pre-release pushes its image under its version only.
- **A model renamed and edited rebuilds what its edit reaches.** A new model whose
  fingerprint no removed model has can still be one renamed and edited at once: a model
  that reads it, read with it under a removed model's name, fingerprints as the state
  recorded, so it read the removed model where it reads the new one. When what reads a
  new model shows one removed model, and no other new model is shown for that one (in
  a dbt project, the two also built alike, from the same inputs, with no changed
  macro), the new model is built and its edit is read against the shape the removed
  model was built with: only the columns the edit reaches count as changed. Its
  readers follow it as they follow a renamed model, so what reads only what the edit
  left alone is not rebuilt. A model copied under two names and read where it was is
  that model renamed. A state with no shape of the removed model, readers that
  disagree, and a removed model shown for two new ones count every column of the new
  model, as before. `freshet plan` notes each one, and `freshet explain` gives it the
  reason ``renamed from `stg`, and edited``. Embedders: `Renames::was`, and
  `Renames::replaced`, a new public field, so a struct literal of `Renames` must name
  it. Each planner plans 1 needless rebuild fewer: the corpus's
  `model_renamed_and_edited` is now planned exactly.
- **A renamed column reaches nothing.** A column passed on under a new name
  (`amount_cents` became `amount_cents as amount`), its expression the same, in a
  query with one SELECT and no `*`, is a renamed column, not a removed one and a new
  one. Its model still rebuilds, but no column of it counts as changed for the rename,
  and a model that reads it is not rebuilt: one that names neither name reads what it
  read, and one that only switched to the new name (and reads no other relation with
  either name or with columns Freshet does not know) is re-keyed, as a renamed model's
  readers are. A view that names it is made again, as is, in a dbt project, a
  materialized view or a materialization Freshet does not know. When a model that reads
  it still names the old name, names the new one without having changed, reads a
  whole row or a `*`, or joins NATURALly (on every column its sides share, so on the
  renamed one by its old name), every column counts, as before. `freshet explain` reads
  back a renamed computed column too (`amount_cents / 100.0 as amount_usd`, from
  `as amount`), from the columns the model had; `freshet plan`, the JSON funnel and
  `freshet-serve` read back only a name the new item passes on. `freshet plan` notes each renamed
  column. Embedders: `Renames::columns`, `freshet_fingerprint::columns::{reach,
  Reach}`, `AstFingerprinter::column_followers`, and `sqlscan::Item::{passes, after}`
  and `Shape::selects`; these are new public fields, so a struct literal of `Renames`,
  `sqlscan::Item` or `sqlscan::Shape` must name them. Each planner plans 2 needless
  rebuilds fewer, and a new corpus case holds a renamed computed column.

### Fixed
- **The README's install of the daemon installs it.** `cargo install --path
  crates/freshet-serve` built the library and installed nothing: the binary needs the
  `http` feature. The command now passes `--features http,watch`.
- **A model that reads columns by position rebuilds when they move.** A reorder, or a
  column added ahead of others, reached no column for the ones it moved, so a model that
  names them by position (a column list, `from stg_orders as o(order_id, customer,
  cents, state)`; a `*`; a whole row) was not rebuilt though it now read other columns.
  It is, in every planner; appending a column still moves nothing. Two corpus cases hold
  it: `reordered_columns_read_by_position` and `column_inserted_read_by_position`.

## [0.3.0] — 2026-12-05

### Added
- **A renamed model rebuilds alone.** A model renamed and otherwise as it was (its
  query, its columns and what it reads all the same, under a name no model had) is
  built under its new name, and a model that reads it there and is otherwise as it
  was is not built again: `freshet plan`, the JSON funnel and `freshet-serve` re-key it
  in the state they commit, and `freshet explain` leaves it out of a dbt project's
  plan. A chain of renames is followed link by link. A view that reads a renamed model
  is made again, since the warehouse keeps its SQL, which names the old relation (in a
  dbt project, so is a materialized view, or a materialization Freshet does not know);
  so is a reader that names the old model too, or names the new one other than as a
  table it reads (a schema or a struct field named the same counts as an edit). A model copied under two names, or renamed and edited at once, is a
  new model, as before. `freshet plan` notes each rename and how many models it
  re-keyed; `freshet explain` gives the renamed model the reason `renamed from` and no
  changed column. Embedders: `CodeChangePlan::renames`,
  `freshet_embed::narrow_renamed`, `freshet_fingerprint::{follow_renames, Renames}`
  and `AstFingerprinter::fingerprint_renamed`. Each planner plans 2 needless rebuilds
  fewer, and two new corpus cases hold a chain of renames and a rename with an edit.
- **Names are read as the warehouse reads them.** A project can say which warehouse
  it runs on: `project.json`'s `{"warehouse": "postgres"}` (or `redshift`, `snowflake`,
  `bigquery`, `databricks`) for `freshet` and `freshet-serve --project`, the plan
  request's and the daemon reload's `warehouse`, and for `freshet explain` the dbt
  manifest's `metadata.adapter_type`. The fingerprint, the column proof and lineage then
  compare names as that warehouse does: PostgreSQL and Redshift fold an unquoted name to
  lower case and Snowflake to upper, so re-casing a model, or quoting a name exactly as
  the warehouse stores it, rebuilds nothing, and a quoted name that keeps another case
  stays a different name. A folded name reads every model and source spelled like it
  in any case. Without a warehouse every name is compared as written, as before.
  Declaring one rebuilds once only the models whose output names it respells, and
  what reads them: on PostgreSQL and Redshift those that write one in upper case
  (`select ID` makes `id`), and on Snowflake, which stores names in upper case, those
  that write one in lower case. The daemon's reload that changes it is a full rebuild,
  its `reloaded` answer names the warehouse it read, and `--watch` reloads when
  `project.json` changes. An unknown warehouse is an error naming the known ones (a
  `plan_error` on the wire), and `project.json` refuses a field it does not know. The
  Python SDK takes `reload(..., warehouse=)`, refuses a daemon whose answer does not
  name it back, and reads `project.json` with `load_warehouse`; the browser page reads
  it from the folder. Every corpus case now runs on PostgreSQL, the oracle's
  warehouse: each planner plans 6 fewer needless rebuilds, and a new case keeps a
  project that names no warehouse planning as before.
- **An adversarial plan corpus** (`corpus/`): 29 edits whose right plan is known,
  chosen because a planner could get them wrong: misspelled, quoted and upper-cased
  references, a renamed model (alone, in a chain, and edited too) and a renamed column,
  reordered columns, widened types,
  `select *` taking a new column, CTEs named like a model, comments, whole rows read as
  one value, a project that names no warehouse. `cargo test` runs every case through
  `freshet plan`, the JSON funnel the bindings call and `freshet explain`'s reading of
  a dbt project. A plan that leaves out a model that must rebuild fails; so does one
  that grows past what the case records, and one that shrinks until the record is
  updated. Each case's must-rebuild list is checked against PostgreSQL, which builds
  both sides from the case's rows (`cargo test -p freshet-cli --test corpus --
  --ignored`, with `FRESHET_PG_URL`). No planner leaves out a model; what each rebuilds
  needlessly is recorded in the cases.
- **A task links back to the plan.** A consumer that keeps plans may say where it
  shows one in its reply to `freshet submit` (`url`, and `model_url` with `{model}`
  for one model's place in it). `submit` prints `plan: <url>`, and `--links FILE`
  writes both for the orchestrator, `null` where none was named: removed when `submit`
  starts, written on every submit that succeeds. A value that is no `http`/`https`
  link is said on stderr and never written. `freshet_plan.links.PlanLinks` reads the
  file; `freshet-airflow`'s `build_dag(..., links=)` opens each task's `doc_md` with a
  link to its model and the DAG's with one to the plan, and `freshet-dagster`'s
  `build_job(..., links=)` does the same for each op's description and the job's, and
  puts it on each materialization as `freshet/plan`.
- **The plan warns of a near miss: contract `planner-embed/8`.** A plan carries
  `warnings`: each table a model reads that is one edit from a model or source, planned
  as external because nothing declared it (`code`, the CLI's `message`, the `model`,
  the `table` and its `candidates`). Written only when there is one, so other plans are
  the bytes v7 wrote. Set by every binding, `freshet plan --json`, `submit`, `restate
  --json` and `freshet-serve`'s plans and restatements. `freshet-plan` reads it as
  `Plan.warnings` and gives each `Task` its model's, which `freshet-dagster` and
  `freshet-airflow` say with their own warnings; `warnings_elsewhere(plan)` is the rest,
  about models the plan does not rebuild, which the job's description and the DAG's
  doc say. The Python SDK reads `Plan.warnings`, and the browser page shows them above
  the plan.
- **freshet-airflow records what each run took.** `build_dag(..., record_costs=path)`:
  each task that succeeds records its wall-clock time in `costs.json`, in seconds, by
  `freshet cost record`'s rules, as `freshet-dagster`'s ops do. The task times its own
  `execute`, leaving the DAG's callbacks to its author. A failed task records nothing;
  a record that fails warns and leaves the task a success.
- `freshet_plan.costs`: the `costs.json` record, written once for every runner. It
  was `freshet_dagster.costs`, which still re-exports it.
- `freshet cost record` takes the lock the runners take (`.costs.json.lock`), so a run
  recorded by hand and one a job records at the same moment both stay.
- **freshet-dagster reports what a run did.** `build_job(..., asset_key_prefix=[...])`
  reports an `AssetMaterialization` for each model an op rebuilt, under the prefix and
  the model's name: one per partition for a scoped rebuild, with why Freshet rebuilt it,
  what the write did and how long it took. `build_job(..., record_costs=path)` records
  each successful op's wall-clock time in `costs.json`, in seconds, as `freshet cost
  record` would, so the next plan is priced from runs nobody had to record by hand.
  Ops record under a lock on Linux and macOS and lose none of each other's runs there;
  on Windows, with no lock, each record stays atomic but concurrent ops can overwrite
  each other's runs. Both are off by default.
- **Measured cost on the wire: contract `planner-embed/7`.** A plan request takes
  `costs`, the `costs.json` that `freshet cost record` keeps. With `include_cost`, the
  effort map then carries `cost.measured`: the plan priced in the team's own unit
  beside the rate card, each model at the median of its own runs or extrapolated at
  the project's measured rate per CU, with how much was measured and the work avoided
  in that unit. Without `costs`, without `include_cost`, or with no run recorded, the
  response is the bytes it was under v6. Every binding over the funnel has it: the C
  ABI, WebAssembly and the wheel.
- `freshet submit` prices the plan it sends from the project's `costs.json`, so a
  consumer that meters plans reads what one is likely to cost as well as its CU.
- `freshet-serve --costs <FILE>`, and `costs` on a `reload` request: the daemon holds
  the record with the project, and every `plan` and `restate` that asks for cost is
  priced from it. `--watch` reloads when it changes, so a run just recorded prices
  the next plan. Costs never move the revision, since no plan depends on them. The
  Python SDK takes `reload(..., costs=load_costs(dir))` and reads
  `CostEstimate.measured`.
- The browser planner page reads `costs.json` from the chosen folder, sends it, and
  shows the measured cost and the work avoided in the team's unit beside the CU
  figures, with how much came from recorded runs. The module is about 6 KB larger,
  gzipped.
- **A panic in the browser is reported, and the planner restarted.** `freshet-wasm`
  installs a panic hook when it starts: the panic's location and message go to
  `console.error` and are thrown as a JS `Error`, rather than the bare
  `RuntimeError: unreachable` a WebAssembly abort ends in. The effort-map page treats
  every throw out of the module as the end of that instance, replaces it in place
  (wasm-bindgen's `__wbg_reset_state`, from the module it compiled once), and shows
  the panic in place of the plan. Nothing is lost, since the planner keeps no state
  between calls; a replacement that fails says so and is tried again on the next
  plan. The module gains `panic_for_test`, for tests only, which the page's restart
  test calls. About 0.9 KB more, gzipped.
- **The daemon refuses unknown references too.** `freshet-serve --strict-refs`, and
  `strict_refs` on a `reload` request, refuse a project that reads a table which is
  neither a model nor a declared source, as `freshet --strict-refs` does, with the
  same message naming the models and sources one edit from it. The daemon-wide flag
  covers `--project`'s and `--watch`'s reloads and no request relaxes it. A refused
  reload leaves the last good project serving, at the same revision. The check runs
  on the incremental path as well: only the models a reload reparses are checked, and
  every other model keeps the answer it had, so a strict reload after a lenient one
  reparses nothing to refuse.
- Without strict refs, a reload carries `warnings`: each table one edit from a model
  or source, still planned as external. `freshet-serve` prints them, and the Python
  SDK raises them as `UndeclaredTableWarning`. `Client.reload(..., strict_refs=True)`
  turns the refusal on, raising `PlannerError`.
- `freshet_sql::undeclared_in`: the build's undeclared-table answer for some of a
  project's models, which the daemon's incremental path uses.
- Every `reloaded` answer carries `strict_refs`, whether that reload refused undeclared
  tables, so a client can tell a daemon that honoured the flag from one too old to
  know it. The Python SDK's `reload(..., strict_refs=True)` raises `PlannerError` on
  an answer that does not confirm it, rather than pass a run that was never strict.

### Changed
- **An edit to one column rebuilds what reads that column, not everything reading the
  model.** `freshet plan`, `freshet-serve` and the bindings counted every output column
  of a redefined model as changed. A plan's state now keeps each model's `shapes`, a
  digest of its query as built (16 hex digits for the query's frame, 16 for a count, 16
  per output column where a `*` decides them, and 32 per projection item, in every CTE
  too), and the next plan proves an edit against it with the column diff `freshet
  explain` uses for dbt projects. Columns are matched by name: when the edit changes,
  adds or reorders projection items, or a `select *` gains a column, and no changed
  column feeds a filter, join or grouping, only the columns it reaches count as changed,
  and a reorder reaches none. A filter, a join, a grouping, a CTE, a column removed or
  renamed, a new column named as something the query already reads, and a set operation
  still count every column. `freshet explain` narrows an edit that changed a dbt model's
  columns too, not only its SQL. Of the corpus's 41 needed rebuilds, each planner now
  plans 13 more, where the CLI and the funnel planned 30: what is left is a renamed
  column or model, an identifier's case or quotes, a derived table's column list and a
  table resolved by its last identifier, which the proof gives up on. A state without
  shapes, written before or by `freshet-api`, plans as it did, and the state to commit
  has them. `freshet-serve` makes them from the trees its reloads parse, so a replan
  still parses only what it has not seen. The proof is `freshet_fingerprint::columns`,
  and `freshet_embed::narrow` plans with it. **Upgrade a state server first:** a
  `freshet-state-server` from before refuses a commit carrying `shapes` (422), and a
  freshet from before refuses a hosted state carrying them. An older freshet reading a
  state file this one wrote plans as before and drops the shapes when it commits.
- **The bindings ignore cosmetic edits, as the CLI does.** The JSON funnel the C ABI,
  WebAssembly and Python bindings call fingerprinted each model's whitespace-normalized
  text, so a comment, a re-indent or a keyword's case rebuilt the model and everything
  reading it. It now fingerprints the syntax tree, from the parse it already makes,
  exactly as `freshet plan` and `freshet-serve` do: `next_state` is the state they
  would write, and a state any of them committed plans the same through any other. A
  `prior_state` written before, by the funnel or by `freshet-api`, costs no rebuild: a
  model it still matches is re-keyed, and the `next_state` to commit carries the new
  fingerprints. The corpus records it: the funnel plans 30 needless rebuilds, as the
  CLI does, where it planned 36. A state committed by this release and planned by an
  older binding, or by `freshet-api`'s `BackfillPlanner`, rebuilds every model once.
- The near-miss warning has one wording everywhere, the plan's: `… It is planned as
  an external table; strict_refs (--strict-refs) refuses it.` The CLI printed `…;
  --strict-refs refuses it.` and `freshet-serve`'s reload `…; strict_refs (or
  --strict-refs) refuses it.` before.
- `freshet-airflow` and `freshet-dagster` require `freshet-plan` 0.2.1, the first with
  `freshet_plan.costs`. `freshet-cli` declares Rust 1.89 as its floor, for the
  standard library's file lock.
- For Rust embedders of `freshet-serve`: `Request::Reload` has a `strict_refs` field
  and `Response::Reloaded` has `warnings` and `strict_refs`, so code that builds the
  first or destructures the second without `..` needs them added. The JSON on the
  wire only gained fields.
- For Rust embedders, contract v7 adds fields to structs built by name:
  `freshet_embed::PlanRequest::costs`, `WireCost::measured`, and in `freshet-serve`
  `Request::Reload::costs` and `ProjectFiles::costs`.
- A `costs.json` with no unit or a negative run is an error for `plan`, `restate` and
  `submit`, naming the file, rather than an estimate priced from it.
- For Rust embedders, the warehouse adds `freshet_embed::PlanRequest::warehouse` and
  `freshet-serve`'s `Request::Reload::warehouse` and `Response::Reloaded::warehouse`,
  and a `Folding` argument to `freshet_embed::narrow` and `narrow_with`,
  `freshet_fingerprint::columns::digest` and `changed_columns`, and `freshet-sql`'s
  `build_project_taking` and `undeclared_in`; `Folding::AsWritten` is the behavior
  before. A caller of `freshet-sql`'s `analyze_with` folds its sources' catalog first,
  with `Folding::fold_catalog`, as `build` does. The JSON on the wire only gained
  fields, and the contract stays `planner-embed/8`.

### Fixed
- **A whole row read as one value is a read of every column.** A model that passes a
  relation's whole row to a function (`row_to_json(stg.*)`, `hash(*)`) did not rebuild
  when one of that relation's columns changed: lineage read the call as naming no
  column. It now depends on every column of it, as `to_json(stg)` already did. Within
  one query, the column proof counts a column computed from a whole row
  (`to_jsonb(cte)`, a `*` subquery inside an expression) as reached by any change to
  the query, and gives up when a whole row decides rows. Two corpus cases hold both.

## [0.2.0] — 2026-11-21

### Added
- `--with-next-state` on `freshet plan --json` and `freshet submit`: the plan carries
  `next_state`, the exact snapshot `plan --commit` writes once it has run (left out of
  a plan over its `--budget`). For a consumer that reviews plans before they run and
  holds the commit it later receives to the plan it approved. Opt-in: a plan without
  the flag is what it was.
- **A cold plan says so: wire contract `planner-embed/6`.** A code-change plan made
  with no committed state to diff against — no `prior_state`, a state file or hosted
  state with no commits yet, or a snapshot with no fingerprints — carries
  `"cold": true`. Every model is `directly_changed` in such a plan, and only the
  planner can tell that apart from a change that really touched every model, so it
  says it: dagron-state holds a cold plan for a reviewer by name. The key is written
  only when true, so a warm plan's JSON is what it was under v5; a restatement is
  never cold. Set by `freshet_embed::plan` (and every binding over it),
  `freshet plan`, `freshet submit` and `freshet-serve`; `freshet plan` without
  `--json` prints a line saying the plan is cold. The C ABI, the wheel, the Python
  SDK's `Plan.cold` and `freshet_plan`'s `Plan.cold` follow.
- `freshet move --from <dialect> --to <dialect>`: a move to another warehouse,
  partition by partition. Each unit's unload (through the source's own export, or
  DuckDB for Postgres), its load on the other side in one transaction, and a parity
  check of both sides, as a `freshet-move/1` document for dagron to run. Executes
  nothing.
- `freshet-translate` (`integrations/translate`): translates a project's SQL to
  another warehouse with sqlglot, writes it as a project for the new side, and has
  Freshet's planner name the models the translation changed in substance and the
  models that read them. Hand-written overrides for what sqlglot cannot translate.
- `--strict-refs` on every command, and `strict_refs` on the wire request: a table
  that is neither a model nor declared in `sources.json` is an error naming the
  models and sources one edit from it (`did you mean `stg`?`), never an external
  table that silently cost a misspelled model its edge. Wire code
  `undeclared_table`, only when asked. Meant for CI.
- `freshet-serve`: `FRESHET_SERVE_TOKEN` makes `POST /rpc` require
  `Authorization: Bearer <token>` (a 401 otherwise; `/healthz` stays open), and
  `--watch` reloads the project from disk when its files change (the `watch`
  feature, in the image). No gRPC transport, by decision.
- `freshet cost record`: what a model's runs cost, in the team's own unit, kept in
  `costs.json` beside the project and never sent anywhere. With it, `plan` and
  `restate` print a measured estimate beside the rate card (each model at its own
  runs' median, the rest extrapolated at the measured rate per CU, the measured share
  stated) and the rebuild work avoided in that unit. `--json` is unchanged.
- `freshet history --state https://…`: hosted state's commits, newest first, each
  with what it changed and removed and the ledgers it moved, and the committer's
  context; `--limit`, `--json`. A state file keeps no history, and says so.
- `freshet-state-server`: hosted state a team runs itself. One directory holds a state
  per project (`--state https://<host>/v1/<name>`), each commit lands by
  compare-and-swap, and every commit is kept with the server's diff of what it changed,
  the newest `--keep` (100) of them. `FRESHET_STATE_SERVER_TOKEN` may commit;
  `FRESHET_STATE_SERVER_READ_TOKEN` may only read. A crash loses at most the commit in
  flight. In the image.
- The Freshet console (`apps/freshet-console`): a web page for a state server's states.
  Every state, each one's commits as a ledger of what each moved, and any kept
  version's snapshot, filterable and downloadable as the exact `state.json` (u64
  fingerprints shown as hex, written back digit for digit). Read-only; it signs in
  with either server token and says when a read-only one would do. Light and dark,
  a focus mode, a ⌘K palette and `g` shortcuts. `?demo` runs it on sample data.
  No build step and no npm.
- `freshet-state-server --console <dir>` (`FRESHET_STATE_SERVER_CONSOLE`) serves it at
  `/console/` under a strict content security policy; on in the image. Two reads for
  it: `GET /v1/` lists every state and what the caller's token may do, and
  `GET /v1/<name>/versions/<v>` returns a kept commit with its snapshot. `--port 0`
  takes a free port and the startup line names it.
- `freshet history --before <version>`: the next page of history, as the previous one
  names it. Refused against a server that does not page.
- `freshet-dagster` (`integrations/dagster`): a Freshet state plan as a Dagster job,
  one op per model wired from the plan's own edges. Each op runs a command under
  `bash -c` with Freshet's placeholders expanded, or your `run(context, task)`, for
  example to run the plan's rendered SQL on a connection a resource holds. Ops log
  the planner's facts and its warnings. Anything else in `{{ }}` is refused, since
  Dagster renders nothing afterwards.
- `freshet-plan` (`integrations/plan`): the plan reader `freshet-airflow` had, as a
  package of its own (standard library only), and the explanations both adapters
  give (the headline, why each model runs, what it writes, the warnings), worded
  once in `freshet_plan.explain`.
- The browser planner page re-reads a chosen folder and plans it with one click, in
  browsers that keep a folder handle (Chromium). Elsewhere it says, beside the folder
  button, that a folder is read once per pick and nothing is written back.

### Changed
- Without `--strict-refs`, a table one edit from a model or source is warned about on
  stderr. It is still planned as external, as before.
- `[]` in `sources.json` declares a table without its columns. `*` over it is now
  refused, as over any table whose columns are unknown, instead of expanding to no
  columns at all.
- `freshet plan` no longer parses every model twice: the AST fingerprint hashes the
  tree the build already parsed. A one-model edit at 100,000 models plans in 8.6 s
  on a 2.1 GHz host, from 10.0 s. Fingerprints are unchanged, so committed state
  still matches.
- `freshet-serve` keeps each model's fingerprint half beside its SQL, so a replan
  parses only SQL it has not seen: 0.39 s at 100,000 models, from 3.5 s.
- The README installs from a checkout of the release tag. Nothing is published to
  crates.io, PyPI or Docker Hub yet, which 0.1.0's README wrongly implied.
- `freshet-airflow` and `freshet-dagster` require `freshet-plan` 0.2.
- `freshet-airflow` depends on `freshet-plan`, and `freshet_airflow.plan`
  re-exports it under the names it had. Nothing else changes for a DAG.

### Fixed
- The browser planner page parses the planner's response without rounding any
  integer: one past 2^53 arrives as an exact `BigInt` (`assets/json.js`), so a u64
  the wire carries, fingerprints today or a field added later, is never silently
  changed in the page. The downloaded `plan.json` keeps the exact digits. The wire
  format is unchanged.

## [0.1.0] — first public release

### Added
- `freshet` CLI: `plan`, `restate`, `fingerprint`, `graph`, `explain --against <dbt
  project>`, `submit`. State in a local `state.json`, or hosted state over HTTPS with
  compare-and-swap commits (exit code 3 when another commit landed first).
- Column-level lineage from SQL, AST-canonical fingerprints (cosmetic edits never
  rebuild), and partition scoping for incremental models: lookback windows,
  non-aligned grains, watermarks, and an interval ledger of owed partitions.
- Replace strategies (`insert_overwrite`, `delete_insert`, `merge`, `replace_where`,
  `full_refresh`) and `--sql <dialect>` rendering for postgres, snowflake, bigquery,
  databricks and redshift. A declaration that cannot be honoured widens to a full
  refresh and says why.
- `--budget N` caps a plan at N compute units and reports the headroom left.
- `freshet-serve`: a daemon that keeps the parsed project warm and reparses only
  what changed, with a revision-stamped plan → commit handoff.
- Bindings over one frozen JSON wire contract (`planner-embed/5`): C ABI
  (`freshet-ffi`), WebAssembly (`freshet-wasm`), Python (`freshet-planner`).
- `freshet-sdk` (stdlib-only Python client for the daemon) and `freshet-airflow`
  (a plan as an Airflow DAG, one task per model).
- A reproducible comparison against dbt-core, dbt v2 and SQLMesh on one generated
  topology (`scripts/compare.sh`, results in `results/`, write-up in
  `docs/BENCHMARKS.md`).
