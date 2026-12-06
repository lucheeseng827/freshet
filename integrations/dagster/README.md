# freshet-dagster: run a Freshet state plan as a Dagster job

Freshet decides the minimal set of SQL models a change requires rebuilding and says
so as JSON on a frozen wire contract. This package turns that JSON into a Dagster job
with one op per model, wired from the plan's own edges. It reads the plan through
[`freshet-plan`](../plan), as [`freshet-airflow`](../airflow) does, so a plan gets the
same edges, placeholders, facts and explanations in Dagster, Airflow and dagron.

## Use it

```sh
freshet plan --project ./models --state .planner/state.json --json > plan.json
```

```python
# definitions.py
from pathlib import Path

import dagster as dg
from freshet_dagster import build_job

job = build_job(
    Path(__file__).with_name("plan.json").read_text(),
    name="freshet_state_plan",
    command_template="dbt run --select {{ model }}",
)
defs = dg.Definitions(jobs=[job])
```

To run the SQL Freshet rendered (contract v4) on a connection of your own, pass `run`
instead of a command. It is called as `run(context, task)` for each model:

```python
def run_sql(context, task):
    with context.resources.warehouse.get_connection() as conn:  # your resource
        with conn.cursor() as cur:
            for statement in task.model.sql.statements:  # in order, on one connection
                cur.execute(statement)
        conn.commit()

job = build_job(
    plan_json,
    name="freshet_state_plan",
    run=run_sql,
    required_resource_keys={"warehouse"},
    job_kwargs={"resource_defs": {"warehouse": warehouse}},
)
```

Install it beside your Dagster:

```sh
pip install freshet-dagster              # into the environment your code location runs in
pip install 'freshet-dagster[dagster]'   # a fresh environment, Dagster included
```

The package depends only on `freshet-plan`, which is standard library only. A Dagster
deployment pins `dagster` and its sibling packages to one release together, and a
dependency on `dagster` here would invite pip to move it without them.

## What you get

* **One op per model**, with a `Nothing` input per op it waits on and a `Nothing`
  output. The edges order the ops and carry no data: a rebuild's result is in the
  warehouse, not in an IO manager.
* **The command** (`command_template=`) runs under `bash -c`, as Airflow's
  `BashOperator` runs it, after the model's placeholders are expanded. Its stdout and
  stderr are logged line by line as they are printed. A non-zero exit fails the op
  with the exit code and the last 20 lines as metadata, and nothing downstream runs.
* **Facts and warnings.** Since contract v8 the planner's own warnings about a model
  (a table it reads one edit from a model or source, planned as external) are the
  op's first warnings; one about a model this plan does not rebuild has no op, so the
  job's description says it. Each op logs the planner's facts about its model when it
  runs and, at WARNING level, anything the plan made loud: a replace op the planner
  widened to a full refresh, and a non-atomic write when the op runs the SQL. Each
  op's description says why it runs, what it writes and what it waits on. The job's
  description is the plan's headline and a table of every model. The words are
  `freshet_plan.explain`'s, the same as in an Airflow DAG's docs.
* **Tags.** The job is tagged `freshet: state-plan`. Each op carries
  `freshet/model` (the real name), `freshet/reason`, `freshet/unit` and, from contract
  v3, `freshet/replace`.

`job_kwargs` goes to `GraphDefinition.to_job` and overrides the description and tags;
put `resource_defs`, `executor_def`, `op_retry_policy` or `config` in it. `graph=` and
`ordering="sequential"` are `freshet_plan.compile_plan`'s.

## Assets, and what each rebuild took

Two opt-in arguments report what a run did:

```python
job = build_job(
    plan_json,
    name="freshet_state_plan",
    command_template="dbt run --select {{ model }}",
    asset_key_prefix=["warehouse"],          # [] for the model's name alone
    record_costs="models/costs.json",        # beside the project's sources.json
)
```

* **`asset_key_prefix`**: each op that succeeds reports an `AssetMaterialization`
  keyed by the prefix and the model's real name, so the asset catalog shows when each
  table was last rebuilt and why. A whole rebuild is one materialization. A
  partition-scoped one reports one per partition, with the plan's partition key, and
  a rebuild of no partitions reports none. Each carries `freshet/reason`,
  `freshet/unit`, `freshet/writes` (from contract v3) and `freshet/seconds`. Off by
  default, so a job beside software-defined assets of your own never claims their keys.
* **`record_costs`**: each op that succeeds records its wall-clock time into
  `costs.json`, in seconds. This is the record `freshet cost record` keeps, so the next
  `freshet plan` prints a measured estimate beside the rate card, and `freshet submit`,
  the daemon and the browser page price from it too (contract v7). It follows Freshet's
  rules: a whole rebuild under `full`, a scoped one as its time over its partitions
  under `partition`, and the last 20 runs of each. A file in another unit is refused
  when the job is built; one that does not exist yet is created by the first run. Ops
  record under a lock, so ones running at once in separate processes lose none of each
  other's runs, nor any recorded by hand with `freshet cost record`, which takes the
  same lock. The lock is a `.costs.json.lock` file beside it, which stays: ignore it
  in version control. It is `fcntl`'s, so it holds on Linux and macOS but not reliably
  on every network filesystem; without `fcntl` (Windows), records stay atomic but can
  overwrite each other. Each record is synced before it replaces the file, so a crash
  leaves the old record or the new one. A failed op records nothing. An op whose record
  fails (the file changed unit, a full disk) still succeeds, with a warning, because the
  model was rebuilt. The record is `freshet_plan.costs`, which `freshet-airflow` records
  through too.

## Links back to the plan (`links`)

```python
job = build_job(plan_json, name="freshet_state_plan",
                command_template="dbt run --select {{ model }}",
                links="links.json")              # what `freshet submit --links` wrote
```

Where the plan is shown (the file, a `freshet_plan.links.PlanLinks`, or a mapping):
each op's description then opens with a link to its model's place in the plan, the
job's with one to the plan, and, with `asset_key_prefix`, each materialization
carries it as `freshet/plan`, so the asset catalog links every rebuild back to the
plan that asked for it. A consumer that named no `model_url` gets each op linked to
the plan's page; one that named neither, no links. A link that is not an
`http`/`https` URL is refused when the job is built.

## Op names

Dagster accepts `[A-Za-z0-9_]` in a name and reserves Python's keywords and a few
words of its own (`input`, `type`, `config`, …). A name it accepts as it is never
changes. Any other has each disallowed character turned into `_` and, when that is
taken or reserved, a suffix `_2`, `_3`, … until free. So `analytics.stg` becomes
`analytics_stg`, and a model called `type` gets an op called `type_2`. The real name
is in the op's `freshet/model` tag and its facts.

## Placeholders, and why nothing else in braces is allowed

The placeholders are freshet-plan's: `{{ model }}`, `{{ unit }}`, `{{ partitions }}`,
`{{ replace }}`, `{{ partition_column }}`, `{{ unique_key }}`, `{{ sql }}` and
`{{ dialect }}`, each spelled `{{ name }}` or `{{name}}`.

Airflow renders a command with Jinja after Freshet has, so `{{ ds }}` means
something in an Airflow command. Dagster renders nothing afterwards, so anything else
in `{{ }}` would reach the shell as written. `build_job` refuses it, a misspelling
such as `{{model }}` included, rather than let a command fail or do something else
at run time. A run's own values (a date, a target) come from its environment or its
config.

## Refusals

| Raised | When |
|---|---|
| `PlannerFailed` | the plan carries `error` |
| `EmptyPlan` | the plan has no models: nothing to rebuild |
| `NoCommand` | neither `command_template` nor `run` |
| `RefusedRequest` | both of them; a placeholder Freshet would not expand |
| `ContractViolation` | a payload the contract does not define |
| `TypeError` | `command_template` that is not a string, `run` that is not callable |

The first three, and their order, are dagron-state's.

## What it does not do

* **Commit `next_state`.** It rides along on `parse_plan(...).next_state`. The
  planner's rule is that it is committed only after the plan ran successfully.
* **Software-defined assets.** A state plan is a set of rebuilds to run once, so it
  becomes a job, not assets. With `asset_key_prefix` it reports materializations for
  the tables it rebuilt, but it defines no assets and does not read the catalog.
* **Partitions.** A model's partitions reach its command through
  `{{ partitions }}`. They are not mapped onto a Dagster `PartitionsDefinition`,
  which is the job's, not one model's.

## Tests

```sh
pip install -e ../plan -e '.[test]'   # freshet-plan from beside it, until it is on PyPI
pytest                    # the decisions need no Dagster; the Dagster tests skip without it
```

With Dagster installed, `tests/test_dagster.py` builds real jobs and runs them in
process: the graph's edges, a run in dependency order, a failed command stopping
everything downstream, `run` with a resource, the warnings in the run's log, reserved
names, `job_kwargs`, materializations under a prefix, and the runs recorded in
`costs.json` (a failed op recording nothing). It passes on Dagster 1.13.27, which
Freshet's CI pins. `tests/test_costs.py` needs no Dagster. It covers the record's
rules, and processes recording at once losing nothing. With `FRESHET_BIN` naming a
built `freshet`, it also has the CLI price a plan from what was recorded.
