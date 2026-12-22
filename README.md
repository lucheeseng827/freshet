<img src="docs/images/freshet-logo.svg" alt="" width="72">

# Freshet

**What must rebuild after this change?** Freshet reads a directory of SQL models and
answers at model and partition level. It follows lineage to every model a change reaches,
names the columns that carry it, narrows incremental models to the partitions that moved,
and prices the plan. It never runs a query: your orchestrator does that.

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/lucheeseng827/freshet?sort=semver)](https://github.com/lucheeseng827/freshet/releases)

**Status: released.** The current release is **0.5.0**, with its notes on the
[release page](https://github.com/lucheeseng827/freshet/releases) and in
[`CHANGELOG.md`](CHANGELOG.md). Every release from 0.3.1 on is on crates.io, PyPI and
Docker Hub ([Install](#install)); 0.3.0 and earlier build from their tagged source.

Get started at **[freshet.mancube.net/docs](https://freshet.mancube.net/docs/)**.

- **Standalone.** No dbt, no warehouse connection. A CLI, a daemon, and bindings for C,
  Python and WebAssembly, all speaking one frozen JSON contract.
- **Cosmetic edits never rebuild.** Models are fingerprinted by their syntax tree, not
  their text.
- **Widens, never narrows.** When a partition-scoped write can't be honoured, the plan
  widens it to a full refresh and says why.
- **Fast.** On a generated project of 10,240 models, the one-model-edit plan took
  1.039 s, against 80.322 s for `dbt ls` (dbt-core), 12.865 s for dbt v2 and 486.657 s
  for SQLMesh, with every tool selecting the same 80 models. One machine's medians,
  commit and host recorded: [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

## New in 0.5.0

A fingerprint Freshet writes itself, and fewer rebuilds after an edit. The full list,
and what to know before upgrading, is in [`CHANGELOG.md`](CHANGELOG.md): nothing
rebuilds on the upgrade from 0.4, and a plan committed under 0.5 is what lets 0.6 read
your state.

- **Fingerprints in Freshet's own bytes.** A model's fingerprint hashes its parsed
  query in an encoding Freshet writes (`AstV3`), not the parser's debug output, so
  upgrading the parser cannot make every model look edited. Its values over every
  query the tests use are pinned by a test.
- **A plan names a function Freshet does not know.** A call in a select list to a
  function that is neither a built-in of the project's warehouse nor declared is a
  warning (`unknown_function`). Declare it in `set_returning_functions` if it returns
  rows, or in the new `scalar_functions` if it returns one value.
- **`project.json` can name the models' schema.** With `"schema": "analytics"`,
  `elsewhere.stg_orders` is another schema's table, not the model `stg_orders`.
- **Fewer over-rebuilds.** The column proof reads a derived table's column list and a
  computed column under a new name. On the [adversarial corpus](corpus/README.md), 37
  edits whose right plans PostgreSQL confirms, every planner plans 70 models for the
  66 that must rebuild, and none leaves one out.
- **The daemon on hosted state.** `freshet-serve --state URL` starts from and commits
  to a `freshet-state-server` state, by compare-and-swap, so a restarted daemon plans
  warm and never writes over another writer's commit.
- **Each planned model names every column the plan moves** (`changed_columns`), and in
  a notebook a `freshet-plan` `Plan` shows itself as a table.

## Install

Each release from 0.3.1 on is published by this repository's release workflow, built from
the tagged source:

```sh
cargo install --locked freshet-cli                          # the `freshet` binary
cargo install --locked freshet-serve --features http,watch  # the daemon
cargo install --locked freshet-state-server                 # hosted state you run yourself
docker run --rm -v "$PWD:/work" mancube/freshet plan --project models --state state.json
pip install freshet-planner   # the planner in-process from Python: prebuilt wheels, no Rust needed
pip install freshet-sdk freshet-plan freshet-airflow freshet-dagster freshet-translate
```

The image, `mancube/freshet` for linux/amd64 and linux/arm64, holds `freshet`,
`freshet-serve` and `freshet-state-server` with its console. It is signed, with build
provenance: [SECURITY.md](SECURITY.md#verifying-a-release) gives the check. The libraries
are on crates.io too: `freshet-core`, `-sql`, `-state` and `-api` (the planner core),
and `freshet-incremental`, `-fingerprint`, `-render`, `-embed` and `-dbt`.

0.3.0 and earlier build from a checkout of their release tag:

```sh
git clone --branch v0.3.0 https://github.com/lucheeseng827/freshet && cd freshet
cargo install --locked --path crates/freshet-cli    # the `freshet` binary
cargo install --locked --path crates/freshet-serve --features http,watch   # the daemon
docker build -t freshet .                           # the CLI, daemon and state server on scratch
pip install ./crates/freshet-py                     # Python bindings, freshet-planner (needs a Rust toolchain)
pip install ./sdks/python ./integrations/plan ./integrations/airflow   # daemon client, plan reader, Airflow adapter
pip install ./integrations/dagster ./integrations/translate            # Dagster adapter, SQL translation for a move
```

## Try it

```sh
mkdir -p models
echo 'select a, b from raw'   > models/stg.sql
echo 'select a as x from stg' > models/mart_a.sql
echo 'select b as y from stg' > models/mart_b.sql
echo '{"raw":["a","b"]}'                            > models/sources.json
echo '{"stg":"incremental","mart_a":"incremental"}' > models/materializations.json

freshet plan --project models --state state.json --commit
```

```text
cold plan: state.json holds no committed state, so every model rebuilds — commit after it has run, and later plans rebuild only what changed
backfill plan (3 model(s), topological order):
  stg                      full                         (directly changed)
  mart_a                   full                         (directly changed)
  mart_b                   full                         (directly changed)
rebuild work: 3.000 CU planned, 0.000 CU (0%) avoided — rebuilding everything downstream of the change whole would be 3.000 CU
committed state -> state.json
```

Plan again and nothing rebuilds (`nothing to backfill — state is up to date.`).
Restate one day of `stg`, and the plan follows lineage: `mart_a` reads `stg` through
`x` and is incremental, so it replaces the same partition; `mart_b` is a table, so it
widens to a full refresh.

```text
$ freshet restate --project models --model stg --partitions 2026-06-20
backfill plan (3 model(s), topological order):
  stg                      partitions[2026-06-20]       (directly changed)
  mart_a                   partitions[2026-06-20]       (downstream of stg via [x])
  mart_b                   full                         (downstream of stg via [y])
rebuild work: 1.200 CU planned, 1.800 CU (60%) avoided — rebuilding everything downstream of the change whole would be 3.000 CU
```

Add `--json` for the wire `PlanResponse` every binding returns, and `--sql postgres`
(or `snowflake`, `bigquery`, `databricks`, `redshift`) for the statements a runner
executes. One CU is one full rebuild of one table model; a partition is 0.1.

| `--sql` | checked by |
|---|---|
| `postgres` | live: CI runs the statements on PostgreSQL and checks the rows they leave |
| `redshift` | live on PostgreSQL: the statements use only forms the two share |
| `snowflake`, `bigquery`, `databricks` | parse-only: the parser's dialect for each reads every statement, but for a few vendor forms it does not implement, which the test lists; no warehouse of theirs has run them yet |

## What else is here

| | |
|---|---|
| `freshet explain --against <dbt project>` | Reads a dbt project's `target/` and reports what Freshet would have pruned from its last run. |
| `freshet submit` | Posts the plan to a consumer of the wire contract, such as dagron, which compiles it into a run. Never commits state. |
| `freshet move --from <dialect> --to <dialect>` | Renders a move to another warehouse, partition by partition: each unit's unload to Parquet, its load on the other side, and a parity check. Executes nothing; dagron runs it. |
| `freshet plan --budget N` | Caps a plan at N compute units and reports the headroom left; over budget it exits non-zero and commits nothing. |
| `freshet-serve` | Keeps the parsed project warm over HTTP; a replan on 10,240 models is 30–37 ms. Binds loopback; `FRESHET_SERVE_TOKEN` requires a bearer token, and `--watch` reloads as files change. |
| `freshet-state-server` | Hosted state you run yourself: one directory, a state per project, compare-and-swap commits and a commit history. |
| `freshet-planner` | The planner in-process from Python (`import freshet_planner`). |
| `freshet-sdk` | A standard-library-only client for `freshet-serve` (`import freshet_sdk`). |
| `freshet-airflow` | Turns a plan into an Airflow DAG with one task per model, wired from the plan's own edges. |
| `freshet-dagster` | Turns a plan into a Dagster job with one op per model, by the same rules (`freshet-plan`). |
| `freshet-translate` | Translates a project's SQL to another warehouse with sqlglot, and has Freshet name the models the translation changed in substance. |
| [`deploy/`](deploy/README.md) | Kubernetes manifests for the state server, the warm planner and a Job that plans each change, with Argo CD and Flux objects to deploy them from Git. |
| `apps/effortmap-web` | The planner compiled to WebAssembly behind a static page: what will this PR rebuild, with no server. |

## State a team can share

`--state state.json` is a file you commit, which is last-writer-wins when two CI jobs
plan at once. Run `freshet-state-server` and point `--state` at it instead, and every
commit is a compare-and-swap: if another commit landed first, nothing is written and
`freshet` exits `3` so you re-plan.

```sh
FRESHET_STATE_SERVER_TOKEN=<secret> freshet-state-server --dir /var/lib/freshet --host 0.0.0.0
FRESHET_STATE_TOKEN=<secret> freshet plan --project models --state https://state.example.com/v1/analytics --commit
freshet history --state https://state.example.com/v1/analytics      # every commit, and what it changed
```

The protocol is three calls ([docs/API.md](docs/API.md)), so any server that speaks
it works too.

The [console](#the-console) shows every state and commit in a browser.

## The console

The Freshet console is a web page that `freshet-state-server` serves at `/console/`. It
shows every state the server keeps, each commit with the models it rebuilt and the
partitions it moved, and the exact snapshot every plan reads. **It only reads.** Commits
still come from `freshet plan --commit`, so a state has one write path whether or not
anyone has the page open.

```sh
export FRESHET_STATE_SERVER_TOKEN="$(openssl rand -hex 32)"       # commits (CI)
export FRESHET_STATE_SERVER_READ_TOKEN="$(openssl rand -hex 32)"  # reads (the console)
freshet-state-server --dir /var/lib/freshet-state --console apps/freshet-console
# console at http://127.0.0.1:8790/console/: paste the read token to sign in
```

The `mancube/freshet` image has it on already. `?demo` runs it on sample data with no
server, which is what these screenshots show; select one to see it full size.

| Overview: one state's version, the commits this week, the latest commits with the models each rebuilt, and the commands that reach it from CI, a dbt project or a notebook |
|---|
| [![The console's Overview of the analytics state at version 34: 11 commits this week, 28 models, 6 partition ledgers, the latest commits and a Connect panel](docs/images/console-overview.webp)](docs/images/console-overview.webp) |

| Every state: one per project, with its version, last commit and model count | History: every commit kept, newest first, with the models it rebuilt and the command that made it |
|---|---|
| [![Every state: analytics, marketing and scratch, each with its version, last commit and models](docs/images/console-states.webp)](docs/images/console-states.webp) | [![History of analytics: commits 34 to 30, each naming the models it rebuilt or the partitions it moved](docs/images/console-history.webp)](docs/images/console-history.webp) |

| A past version: any kept version opens to its snapshot, with the models that commit moved highlighted | Snapshot: what every plan reads now, filterable, and downloadable as the exact `state.json` |
|---|---|
| [![Version 33 opened from History: its 28 models with fingerprints, the two it moved highlighted, and Download as state.json](docs/images/console-version.webp)](docs/images/console-version.webp) | [![Snapshot of analytics at version 34: a filter box and each model's fingerprint and partition ledger](docs/images/console-snapshot.webp)](docs/images/console-snapshot.webp) |

**What it reads.** The console is plain ES modules with no build step, and it calls four
`GET` routes of the state server, the same API `freshet --state https://…` speaks
([docs/API.md](docs/API.md#2a-hosted-state--what-freshet---state-https-speaks)):

| Route | Answer |
|---|---|
| `/v1/` | every state: `{"states": [{"name", "version", "committed_at", "models"}], "access"}` |
| `/v1/{name}/current` | the version and snapshot every plan reads now |
| `/v1/{name}/history?limit=&before=` | the commits kept, newest first, with what each moved, a page at a time |
| `/v1/{name}/versions/{v}` | one kept version and its snapshot, or `404` once retention (`--keep`) dropped it |

A commit is `POST /v1/{name}/commit` with the commit token and the version the plan was
computed against. If another commit landed first, the server answers `409`, nothing is
written and `freshet` exits `3`. The console never sends one.

- **Tokens.** `FRESHET_STATE_SERVER_READ_TOKEN` reads everything the console shows, and is
  the right one for a browser. The page keeps it per tab unless you tick *Stay signed in
  on this device*.
- **Same origin, strict CSP.** Nothing in the page is inline, and every string from the
  server is escaped.
- **Exact fingerprints.** A fingerprint is a full 64-bit integer, which a JavaScript
  number would round. The console keeps it exact, shows it as the 16-digit hex
  `freshet fingerprint` prints, and writes it back as the same integer in the downloaded
  `state.json`.

More is in [apps/freshet-console](apps/freshet-console/README.md): every page, the
keyboard shortcuts and the configuration.

## Layout

```
core/         the planner core: freshet-core, freshet-sql, freshet-state, freshet-api
crates/       freshet-incremental, -fingerprint, -render, -embed, -dbt, -cli, -serve,
              -state-server, -ffi, -wasm, -py, -bench
sdks/python   freshet-sdk          integrations/plan      freshet-plan (the reader both adapters use)
                                   integrations/airflow   freshet-airflow
                                   integrations/dagster   freshet-dagster
                                   integrations/translate freshet-translate
apps/         freshet-console (the state server's web page); effort map (Streamlit,
              and a WebAssembly page)
deploy/       Kubernetes manifests, and Argo CD and Flux objects
docs/         CONFIG, API, OPERATIONS, BENCHMARKS
```

Build from source:

```sh
(cd core && cargo test --workspace --locked)
cargo build --release --locked -p freshet-cli    # target/release/freshet
```

## Docs

- [docs/CONFIG.md](docs/CONFIG.md): every flag, input file and exit code
- [docs/API.md](docs/API.md): the wire contract, the daemon API, hosted state, bindings,
  and the frozen formats
- [docs/OPERATIONS.md](docs/OPERATIONS.md): state and commit discipline, troubleshooting
- [deploy/README.md](deploy/README.md): Freshet on Kubernetes
- [docs/BENCHMARKS.md](docs/BENCHMARKS.md): the measurements and how to reproduce them

## License

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE). Contributions welcome: see
[CONTRIBUTING.md](CONTRIBUTING.md); report vulnerabilities privately per
[SECURITY.md](SECURITY.md).
