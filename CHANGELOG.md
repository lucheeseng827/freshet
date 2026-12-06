# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/) (pre-1.0: minors may change the API).

## [Unreleased]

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
