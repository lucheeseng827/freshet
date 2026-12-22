# freshet-plan: read a Freshet plan the way dagron reads it

Freshet answers one question: *given this SQL change, what is the minimal set of
models to rebuild?* The answer crosses every boundary as the same JSON, the
`PlanResponse` on a frozen wire contract. This package reads it in Python, with the
standard library only, by the rules dagron's `dagron-state` reads it by. It is what
the orchestrator adapters build on:

| Package | Turns a plan into |
|---|---|
| [`freshet-airflow`](../airflow) | an Airflow DAG, one task per model |
| [`freshet-dagster`](../dagster) | a Dagster job, one op per model |

Each one decides nothing of its own about the plan. Which task waits for which,
what each is called, what its command says and why it runs all come from here, so
the answers are the same in every orchestrator and are tested once.

```python
from freshet_plan import compile_plan
from freshet_plan.explain import summary, why

tasks = compile_plan(open("plan.json").read())
print(summary(tasks))
for task in tasks:
    print(task.task_id, "waits on", task.upstream, "-", why(task.model))
    print("  ", task.render("dbt run --select {{ model }} --vars 'p: {{ partitions }}'"))
```

## What is in it

* **`parse_plan`**: the contract, v1 to v8, strict about what it defines (a missing
  field or an unknown variant is a `ContractViolation`) and blind to what it does not
  (an unknown field is ignored), as serde is.
* **`compile_plan`**: tasks with ids and edges. The edges come from the plan's own
  `depends_on`, else a `graph` you pass, else the single-cause `because_of`, and only
  to models earlier in the plan, so a stale graph cannot make a cycle. Task ids are
  dagron-state's: `[A-Za-z0-9_-]`, collisions suffixed `_2`. Each task carries the
  planner's warnings about its model (`Task.warnings`, contract v8);
  `warnings_elsewhere` gives the ones about models the plan does not rebuild, which no
  task can say.
* **`task_facts`**: the planner's facts about a model, kept with its task.
* **`render_template`**: the placeholders `{{ model }}`, `{{ unit }}`,
  `{{ partitions }}`, `{{ replace }}`, `{{ partition_column }}`, `{{ unique_key }}`,
  `{{ sql }}` and `{{ dialect }}`, in the two spellings dagron-state expands, in one
  pass. `misspelled_placeholders` and `unknown_placeholders` find what it would not
  expand, for an adapter to refuse.
* **`freshet_plan.explain`**: the plan in words. The headline (with a pruning
  percentage only when the project size is known), why each model is in the plan,
  what each one writes, and the warnings that must not be missed: a replace op the
  planner widened to a full refresh, and a non-atomic write.
* **`freshet_plan.costs`**: a run recorded in `costs.json`, the record `freshet plan`
  prices plans from, by `freshet cost record`'s rules: `record_run(path, model,
  seconds, partitions)`. Each record is a read-modify-write under an exclusive `flock`
  on `.costs.json.lock` (the lock `freshet cost record` takes too), written to a
  synced temporary file renamed over the record, so runs that finish at once lose
  none of each other's. `freshet-dagster`'s ops and `freshet-airflow`'s tasks record
  through it (`record_costs=`).
* **`freshet_plan.links`**: where the plan is shown, for linking each task back to it.
  `PlanLinks.read(path)` takes the file `freshet submit --links` writes (`{"url",
  "model_url"}`, either `null`); `PlanLinks.model(name)` is a model's place in the
  plan (`model_url` with the name put in percent-encoded, else `url`), and
  `plan_markdown()` / `model_markdown(name)` the lines a runner's descriptions open
  with, as `[label](<url>)`. A value that is not an absolute `http`/`https` URL, has
  anything in it that would end a link early (whitespace, a control character, `<`,
  `>`, `"`, a backtick), or is a `model_url` without `{model}`, is a `LinkRefused`:
  the rule `freshet submit` and dagron-state take links by. `freshet-airflow` and
  `freshet-dagster` take it as `links=`.

* **In a notebook**: a cell whose value is a `Plan` shows it as a table (`Plan._repr_html_`):
  each model in plan order, why it is in the plan, how much of it rebuilds, what it
  writes and what it waits for, with a cold plan, the planner's warnings and any
  widened write said under it, in `explain`'s words. `Plan.rows()` is the same plan
  as data, one dict per model (`model`, `reason`, `because_of`, `via_columns`,
  `unit`, `partitions`, `depends_on`, `writes`, `widened`), for
  `pandas.DataFrame(plan.rows())`. Neither imports pandas or Jupyter.

  ```python
  from freshet_planner import plan_dict
  from freshet_plan import parse_plan

  plan = parse_plan(plan_dict(request))
  plan                      # a table, in Jupyter
  [r["model"] for r in plan.rows() if r["because_of"] == "stg_customers"]
  ```

`next_state` rides along opaquely on `parse_plan(...).next_state`. Committing it
after a successful run belongs to whatever owns the state file.

## Tests

```sh
pip install -e '.[test]'
pytest
```

The fixtures in `tests/fixtures/` other than `handwritten_v4_sql.json` are
byte-for-byte copies of dagron-state's, and a test fails if they drift
(`FRESHET_DAGRON_DIR` = a dagron checkout). Do not edit one to make a test pass: if a
contract test fails, the contract moved. One suite asks the real dagron-state binary
for the same names, edges, commands and facts:

```sh
cargo build --manifest-path "$DAGRON/Cargo.toml" -p dagron-state --no-default-features --bin dagron-state
pip install pyyaml
FRESHET_DAGRON_STATE_BIN="$DAGRON/target/debug/dagron-state" pytest tests/test_dagron_state_agreement.py
```

Freshet's CI runs both.
