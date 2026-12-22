# The adversarial plan corpus

Edits whose right plan is known, run through every planner Freshet ships. A plan
that leaves out a model that must rebuild fails the build, and so does a plan that
grows.

Each case is one edit to a small project, chosen because a planner could get it
wrong: a misspelled reference, a renamed model or column, reordered columns, a
widened type, `select *` taking a new column, a CTE named like a model, an
identifier quoted or in another case, a comment, a whole row read as one value, a
model read only inside a subquery, a column a set-returning call reads, a column
moved past a grouping key, whitespace inside a string. Each says which models the
edit really changes,
and PostgreSQL checks that it says right.

## A case

```
<case>/
  case.json        the edit, what must rebuild and why, what each planner rebuilds besides
  before/          the project before the edit: one model per *.sql, sources.json, and
                   project.json, which names the warehouse: postgres, the oracle's
  after/           the project after it
  seed.sql         rows for the tables the models read, for the oracle
  seed.after.sql   optional: the after side's rows, when the edit changes a source's columns
```

`before/` and `after/` are ordinary projects. `diff -r before after` is the edit, and
this is the engine's plan for it:

```sh
freshet plan --project before --state /tmp/s.json --commit
freshet plan --project after --state /tmp/s.json
```

`case.json`:

```json
{
  "edit": "stg_orders divides by 10 instead of 100 in a CTE, and its own WHERE, unedited, filters on the result",
  "must": {
    "stg_orders": "order 2's amount is 30 now, over 5, so the WHERE keeps it: its rows change",
    "order_status": "it gains order 2",
    "revenue": "it sums amount"
  },
  "over": {
    "engine": {
      "customers_with_orders": "amount feeds stg_orders' own WHERE, which decides its rows, so every column of stg_orders counts as changed, and customers_with_orders reads it"
    }
  }
}
```

- **`must`**: every model whose relation differs after the edit, each with the
  reason. A relation differs when its rows, its column names, their order or their
  types do, or when it did not exist before. Nothing else is in it: a model whose SQL
  changed but whose relation is the same (it reads a renamed upstream, it gained a
  comment) is not.
- **`over.<planner>`**: the models that planner rebuilds although they do not
  change, each with the reason it cannot tell. It is the record of what is left to
  improve, and what makes a plan that grows visible.
- **`warnings`**: the after plan's warnings, as `code model subject`, the subject an
  `undeclared_table`'s table or an `unknown_function`'s function, checked for the
  planners that report them. Left out when there are none.
- **`without_declarations`**: for a case whose `project.json` declares functions,
  what the after plan does when neither side declares them: its `warnings`, and
  `leaves_out`, each `must` model it then misses, with the reason. Checked for the
  planners that report warnings. It is the record of what a declaration is for: the
  warning names the call, and declaring it is what plans what must rebuild.

## The planners

| planner | test | how a case runs |
|---|---|---|
| `engine` | `crates/freshet-cli/tests/corpus.rs` | the `freshet` binary: `plan --commit` on `before/`, then `plan --json` on `after/` against that state, which narrows a redefined model to the columns its edit reaches with the shapes `before/`'s commit kept. The daemon fingerprints and narrows the same way. |
| `funnel` | `crates/freshet-embed/tests/corpus.rs` | the JSON funnel the C ABI, WASM and Python bindings call: `before/` planned cold, `after/` against the `next_state` it returned, with `project.json`'s warehouse, schema and functions on each request. |
| `dbt` | `crates/freshet-dbt/tests/corpus.rs` | `freshet explain`'s reading of a dbt project, from a manifest built for each side, with `project.json`'s warehouse as its adapter and its schema on each model node: the same column proof, against the previous manifest's SQL instead of a state's shapes. Each model's `depends_on` is freshet-sql's reading of its SQL, with the models' schema, where dbt's would come from its `ref()` calls, which never name a table in another schema. |

## The verdicts

A planner's plan must be its case's `must` plus its `over`, exactly:

- **UNSOUND**: a `must` model is not planned, so the warehouse would keep a wrong
  table. Fix the planner, never the case.
- **GREW**: a model is planned that the case does not explain. A regression, unless
  the planner was changed to plan it on purpose; then record it under `over` with
  the reason.
- **IMPROVED**: an `over` model is no longer planned. Delete it from `over`, so the
  plan cannot grow back unnoticed.
- **WARNINGS**: the plan warns differently from the case's list.

Every problem in every case is reported at once. Each planner also prints one line
per case: how many models must rebuild, and which others it plans.

## The oracle

`must` is checked, not trusted. With a live PostgreSQL, a test builds each side
from the case's seed rows, every model as a table, upstreams first, and compares
every model's relation: its columns in order with their exact types, then its rows
as a multiset. The models that differ, or exist only after, must be the case's
`must` exactly. So a seed has to show every change the case claims: rows on which an
edit makes no difference prove nothing about it.

```sh
FRESHET_PG_URL=postgresql://postgres@127.0.0.1:5432/postgres \
  cargo test -p freshet-cli --test corpus -- --ignored
```

It needs `psql` on `PATH`. Each case builds into two schemas of its own, and drops
them after, with any other schema its seed made.

Truth is PostgreSQL's: an unquoted identifier folds to lower case, and a quoted one
is exact. So every case says it runs on PostgreSQL, in each side's `project.json`,
and the planners read names as it does. One case does not, `warehouse_not_declared`,
to keep what a project that does not say costs: its names are compared as written.
A case whose answer would differ on another warehouse says so in its reasons.

## Adding a case

1. Copy the nearest case, and edit `before/` and `after/` until `diff -r` shows the
   one edit. Keep their `project.json`: the oracle is PostgreSQL.
2. Write `seed.sql` rows on which the edit changes what it should.
3. Write `must` from the edit alone, then run the oracle. If it disagrees, the case
   is wrong, not PostgreSQL.
4. Run the three planners' tests. A `GREW` is a model the planner cannot tell is
   unchanged: record it under that planner's `over`, with the reason. An `UNSOUND`
   is a planner bug.
5. Regenerate `results/corpus-column-diff.json` (below), which counts every case:
   `FRESHET_WRITE_RESULTS=1 cargo test -p freshet-embed --test corpus column_proof`.

The three planners' tests run with every `cargo test --workspace`; the oracle runs
wherever `FRESHET_PG_URL` is set.

## What the column proof saves

The funnel's corpus test also plans each edit a second way: against `before/`'s
state with its `shapes` taken away, so that every column of a redefined model counts
as changed. That is the plan without the column proof. Per case, the proof may only
take models out of it, and never one in `must`. Over the corpus, the median plan and
the total must be smaller with the proof than without it. The counts are pinned in
`results/corpus-column-diff.json`, and
[BENCHMARKS.md](../docs/BENCHMARKS.md#after-a-code-edit-what-the-column-proof-saves)
prints them: the median edit plans 2 models with the proof and 3 without, and the
rebuilds beyond what changes fall from 35 to 4.

A third test plans each edit through the core's own facade, `freshet-api`'s
`BackfillPlanner`, given the funnel's proof (`SqlColumnProof`) and not, each against
the state that planner committed, under the same rules; its counts are pinned in
`results/corpus-column-diff-facade.json`. With the proof it must plan exactly what the
funnel plans. Without it, it fingerprints SQL text, follows no rename and counts every
column of a redefined model, so it plans more, never less than `must`.

## What it does not cover

One code edit per case, planned whole. Partition scoping, lookback windows,
restatements and the ledger's recovery have their own tests (`freshet-incremental`,
`freshet-embed`), and lineage over random projects has its own live-PostgreSQL
oracle (freshet-sql's `tests/pg_oracle.rs`).
