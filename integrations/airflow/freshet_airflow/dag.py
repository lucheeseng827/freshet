"""Build an Airflow DAG from a Freshet plan: one task per model, wired from the plan's edges.

This is the Airflow half, and it is thin on purpose. Every decision about the plan
(which task waits for which, what each is called, what its command says) is made in
``freshet-plan``, which imports no orchestrator, and the words a DAG's docs use come
from :mod:`freshet_plan.explain`, as Dagster's do. What is left here is
choosing an operator per task and refusing inputs that would make that choice
ambiguous or unsafe.

That work is split in two. :func:`plan_operators` makes every decision and returns
plain :class:`OperatorSpec` records; :func:`build_dag` only turns those into Airflow
objects. Airflow is imported inside :func:`build_dag`, never at module import, so
``import freshet_airflow`` works, and every refusal below is testable, on a machine
without Airflow.

Two ways to run a model
-----------------------
* ``conn_id``: run the SQL Freshet rendered for the model (contract v4) with
  ``SQLExecuteQueryOperator``, the one generic SQL operator Airflow itself
  consolidated its per-warehouse operators into. The statement list goes to the
  operator whole, so the provider's ``DbApiHook.run`` executes it on one connection,
  in order, and commits once after the last statement.
* ``command_template``: run a shell command per model with ``BashOperator``, the
  same idea as dagron-state's ``command_template``, with the same placeholders.

Exactly one of the two. A plan with no SQL cannot be run through ``conn_id``, and
this module refuses rather than running the models that have SQL and skipping the
ones that do not.
"""

from __future__ import annotations

import json
import os
import re
from dataclasses import dataclass
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple, Union

from freshet_plan import (
    NoCommand,
    PlanInput,
    PlanModel,
    RefusedRequest,
    Sql,
    Task,
    compile_plan,
    misspelled_placeholders,
    warnings_elsewhere,
)
from freshet_plan.costs import check_costs
from freshet_plan.links import LinksInput, PlanLinks
from freshet_plan.explain import count as _count
from freshet_plan.explain import summary as _summary
from freshet_plan.explain import ticked as _ticked
from freshet_plan.explain import unit_words as _unit_words
from freshet_plan.explain import warnings as _warnings
from freshet_plan.explain import why as _why
from freshet_plan.explain import writes_words as _writes_words

from .plan import protect_from_jinja

__all__ = ["OperatorSpec", "plan_operators", "build_dag", "DEFAULT_TAGS"]

#: Tags for the generated DAG unless ``dag_kwargs`` sets its own. ``state-plan`` is
#: dagron-state's default tag; both readers label the runs a plan produces the same way.
DEFAULT_TAGS = ("freshet", "state-plan")

# `jinja_environment_kwargs` keys that change Jinja's syntax. `protect_from_jinja`
# assumes the default delimiters, so a DAG that changes them is refused rather than
# handed values that are no longer protected.
_JINJA_SYNTAX_KEYS = frozenset(
    {
        "block_start_string",
        "block_end_string",
        "variable_start_string",
        "variable_end_string",
        "comment_start_string",
        "comment_end_string",
        "line_statement_prefix",
        "line_comment_prefix",
    }
)

_SQL_PLACEHOLDER_RE = re.compile(r"\{\{ sql \}\}|\{\{sql\}\}")


@dataclass(frozen=True)
class OperatorSpec:
    """Everything needed to construct one Airflow task, decided without Airflow."""

    task_id: str
    #: Task ids this task waits on.
    upstream: Tuple[str, ...]
    #: ``"sql"`` for ``SQLExecuteQueryOperator``, ``"bash"`` for ``BashOperator``.
    kind: str
    #: The planner's facts (:func:`freshet_airflow.plan.task_facts`).
    facts: Mapping[str, Any]
    #: Loud notes for this task: a widened replace op, a non-atomic write. Each is
    #: in the task's doc and logged at WARNING level every time the task runs.
    warnings: Tuple[str, ...]
    doc_md: str
    #: ``kind == "bash"``: the command with this model's placeholders expanded and
    #: protected from Airflow's Jinja pass, which still renders ``{{ ds }}`` and the rest.
    bash_command: Optional[str] = None
    #: ``kind == "sql"``: the connection, and the statements to run on it, in order.
    conn_id: Optional[str] = None
    statements: Tuple[str, ...] = ()
    #: With ``record_costs``: the ``costs.json`` the task records its run in, and the
    #: partitions it rebuilds (``None`` for the whole model), which a run is kept by.
    record_costs: Optional[str] = None
    partitions: Optional[Tuple[str, ...]] = None


def plan_operators(
    plan: PlanInput,
    *,
    command_template: Optional[str] = None,
    conn_id: Optional[str] = None,
    graph: Optional[Mapping[str, Sequence[str]]] = None,
    ordering: str = "derived",
    jinja_environment_kwargs: Optional[Mapping[str, Any]] = None,
    record_costs: Optional[Union[str, "os.PathLike[str]"]] = None,
    links: LinksInput = None,
) -> Tuple[OperatorSpec, ...]:
    """Decide every task of the DAG :func:`build_dag` would build, without Airflow.

    Raises what :func:`freshet_airflow.plan.compile_plan` raises, then
    :class:`~freshet_plan.NoCommand` when nothing would run and
    :class:`~freshet_airflow.plan.RefusedRequest` for an ambiguous or unsafe request.
    """
    return _prepare(
        plan,
        command_template=command_template,
        conn_id=conn_id,
        graph=graph,
        ordering=ordering,
        jinja_environment_kwargs=jinja_environment_kwargs,
        record_costs=record_costs,
        links=PlanLinks.of(links),
    )[1]


def build_dag(
    plan: PlanInput,
    *,
    dag_id: str,
    command_template: Optional[str] = None,
    conn_id: Optional[str] = None,
    graph: Optional[Mapping[str, Sequence[str]]] = None,
    ordering: str = "derived",
    dag_kwargs: Optional[Mapping[str, Any]] = None,
    record_costs: Optional[Union[str, "os.PathLike[str]"]] = None,
    links: LinksInput = None,
) -> Any:
    """Build an Airflow DAG with one task per plan model, wired with ``>>`` from its edges.

    ``plan`` is the planner's JSON (``freshet plan --json``) as text, bytes, a decoded
    mapping, or a parsed :class:`~freshet_airflow.plan.Plan`.

    Pass exactly one of:

    * ``conn_id``: every model must carry contract-v4 ``sql``; each becomes a
      ``SQLExecuteQueryOperator`` running its statements on that connection.
    * ``command_template``: one shell string, run per model by ``BashOperator``, with
      the Freshet placeholders expanded (see :func:`freshet_airflow.plan.render_template`).
      Airflow's own Jinja, ``{{ ds }}`` and the rest, is left for Airflow.

    ``graph`` (model to upstream models) supplies edges for a contract-v1 plan and,
    for any plan, lets the DAG's doc report how much of the project was pruned.
    ``ordering="sequential"`` chains the plan instead of deriving edges.

    ``dag_kwargs`` go to the DAG constructor and override these defaults: no
    schedule (a state plan has no cron; it is triggered), no catchup,
    tags ``freshet`` and ``state-plan``, and a ``doc_md`` explaining the plan. Use its
    ``default_args`` for retries, pools and the like. They cannot override the
    SQL operator's ``autocommit``, ``parameters`` or ``split_statements``: those are
    passed explicitly, and explicit arguments win over ``default_args``.

    ``record_costs`` is a ``costs.json`` to record each successful task's wall-clock
    run into, in seconds, as ``freshet cost record`` would: the record ``freshet plan``
    then prices plans from. A file in another unit is refused here; one that does not
    exist yet is created by the first run. A failed task records nothing, and a task
    whose record fails still succeeds, with a warning.

    ``links`` is where the plan is shown (:class:`freshet_plan.links.PlanLinks`, or
    the file ``freshet submit --links`` wrote): each task's doc then opens with a link
    to its model's place in the plan, and the DAG's with one to the plan.
    """
    dag_kwargs = dict(dag_kwargs or {})
    plan_links = PlanLinks.of(links)
    tasks, specs = _prepare(
        plan,
        command_template=command_template,
        conn_id=conn_id,
        graph=graph,
        ordering=ordering,
        jinja_environment_kwargs=dag_kwargs.get("jinja_environment_kwargs"),
        record_costs=record_costs,
        links=plan_links,
    )
    summary = _summary(tasks, graph)
    defaults: Dict[str, Any] = {
        "schedule": None,
        "catchup": False,
        "tags": list(DEFAULT_TAGS),
        "description": f"Freshet state plan: {summary}",
        "doc_md": _dag_doc(summary, tasks, specs, warnings_elsewhere(plan), plan_links.plan_markdown()),
    }
    dag = _dag_class()(dag_id=dag_id, **{**defaults, **dag_kwargs})

    operators: Dict[str, Any] = {}
    for spec in specs:
        operators[spec.task_id] = _operator(spec, dag)
    for spec in specs:
        for upstream in spec.upstream:
            operators[upstream] >> operators[spec.task_id]
    return dag


# ── deciding ───────────────────────────────────────────────────────────────────


def _prepare(
    plan: PlanInput,
    *,
    command_template: Optional[str],
    conn_id: Optional[str],
    graph: Optional[Mapping[str, Sequence[str]]],
    ordering: str,
    jinja_environment_kwargs: Optional[Mapping[str, Any]],
    record_costs: Optional[Union[str, "os.PathLike[str]"]] = None,
    links: PlanLinks = PlanLinks(),
) -> Tuple[Tuple[Task, ...], Tuple[OperatorSpec, ...]]:
    # The plan's own refusals come first, in dagron-state's order: a failed plan,
    # then an empty one, and only then "you gave me nothing to run it with".
    tasks = compile_plan(plan, graph=graph, ordering=ordering)
    kind = _execution_kind(tasks, command_template, conn_id, jinja_environment_kwargs)
    costs = None
    if record_costs is not None:
        check_costs(record_costs)
        # A string, so the task carries a value every Airflow serializer takes.
        costs = os.fspath(record_costs)
    runs_sql = kind == "sql" or bool(_SQL_PLACEHOLDER_RE.search(command_template or ""))

    specs: List[OperatorSpec] = []
    for task in tasks:
        # The planner's own warnings about this model (contract v8) beside the ones
        # read off it here: in the task's doc and its run's log, and the DAG's doc.
        warnings = (*task.warnings, *_warnings(task.model, runs_sql))
        common: Dict[str, Any] = {
            "task_id": task.task_id,
            "upstream": task.upstream,
            "kind": kind,
            "facts": task.facts,
            "warnings": warnings,
            "doc_md": _task_doc(task, kind, warnings, runs_sql, links.model_markdown(task.model.name)),
            "record_costs": costs,
            "partitions": task.model.partitions,
        }
        if kind == "sql":
            # _execution_kind has already refused a model without sql.
            specs.append(OperatorSpec(**common, conn_id=conn_id, statements=task.model.sql.statements))
        else:
            command = task.render(command_template or "", escape=protect_from_jinja)
            specs.append(OperatorSpec(**common, bash_command=command))
    return tasks, tuple(specs)


def _execution_kind(
    tasks: Sequence[Task],
    command_template: Optional[str],
    conn_id: Optional[str],
    jinja_environment_kwargs: Optional[Mapping[str, Any]],
) -> str:
    if command_template is not None and not isinstance(command_template, str):
        raise TypeError(
            "command_template is one shell string for BashOperator, not "
            f"{type(command_template).__name__}; to reuse a dagron-state argv, pass "
            "shlex.join(argv)"
        )
    has_command = bool(command_template and command_template.strip())
    if not has_command and not conn_id:
        raise NoCommand(
            "command_template (a shell command per model, run by BashOperator) or conn_id "
            "(runs the SQL Freshet rendered for each model, contract v4)"
        )
    if has_command and conn_id:
        raise RefusedRequest(
            "pass command_template or conn_id, not both: conn_id runs the SQL Freshet "
            "rendered and command_template runs your own command, and which of them "
            "writes the table is not something to guess"
        )
    if conn_id:
        _check_sql(tasks)
        return "sql"
    assert command_template is not None
    _check_command(command_template, jinja_environment_kwargs)
    return "bash"


def _check_sql(tasks: Sequence[Task]) -> None:
    missing = [t.model.name for t in tasks if t.model.sql is None]
    if len(missing) == len(tasks):
        raise RefusedRequest(
            "conn_id runs the SQL Freshet rendered for each model, and this plan carries "
            "none: it comes from a producer older than contract v4, or the request did "
            "not ask Freshet to render SQL. Re-plan with SQL rendering on, or pass "
            "command_template to run your own command."
        )
    if missing:
        raise RefusedRequest(
            f"conn_id runs the SQL Freshet rendered for each model, but {_names(missing)} "
            f"{_carry(missing)} none. Running the rest would rebuild part of the plan and "
            "silently skip those; re-plan with SQL rendering on, or pass command_template."
        )
    empty = [t.model.name for t in tasks if t.model.sql is not None and not t.model.sql.statements]
    if empty:
        raise RefusedRequest(
            f"{_names(empty)} {_carry(empty)} an empty SQL statement list. A task that "
            "succeeds without writing anything is how a rebuild gets skipped silently."
        )
    dialects = sorted({t.model.sql.dialect for t in tasks if t.model.sql is not None})
    if len(dialects) > 1:
        raise RefusedRequest(
            f"this plan's SQL is rendered for {len(dialects)} dialects ({', '.join(dialects)}), "
            "and one conn_id speaks one of them"
        )


def _check_command(template: str, jinja_environment_kwargs: Optional[Mapping[str, Any]]) -> None:
    wrong = misspelled_placeholders(template)
    if wrong:
        shown = wrong[0] if len(wrong[0]) <= 60 else wrong[0][:57] + "..."
        raise RefusedRequest(
            f"command_template spells a Freshet placeholder as {shown!r}. Only the "
            "'{{ name }}' and '{{name}}' spellings are expanded (the two dagron-state "
            "reads); any other reaches Airflow's Jinja, where the name is undefined, "
            "and fails when the task runs, after upstream tasks have already written."
        )
    custom = sorted(set(jinja_environment_kwargs or ()) & _JINJA_SYNTAX_KEYS)
    if custom:
        raise RefusedRequest(
            f"dag_kwargs['jinja_environment_kwargs'] changes Jinja's syntax ({', '.join(custom)}). "
            "Values substituted into command_template are protected from Airflow's "
            "Jinja pass assuming the default delimiters, and under a custom syntax "
            "they would not be."
        )


# ── explaining ─────────────────────────────────────────────────────────────────


def _task_doc(task: Task, kind: str, warnings: Sequence[str], runs_sql: bool, link: Optional[str] = None) -> str:
    """A task's ``doc_md``: the link back to the plan, the warnings, then why it
    runs, then the record."""
    model = task.model
    lines = [f"#### Freshet plan: `{model.name}`", ""]
    if link is not None:
        lines += [link, ""]
    for warning in warnings:
        lines += [f"> **WARNING:** {warning}", ""]
    lines += [
        f"- **Why:** {_why(model)}",
        f"- **Unit:** {_unit_words(model)}",
        f"- **Waits on:** {_ticked(task.upstream) or '—'}",
    ]
    if model.replace is not None:
        lines.append(f"- **Writes:** {_writes_words(model.replace)}")
    if model.sql is not None:
        lines.append(f"- **SQL:** {_sql_words(model.sql, kind, runs_sql)}")
    if kind == "sql" and model.sql is not None:
        lines += ["", "```sql", ";\n".join(model.sql.statements), "```"]
    lines += [
        "",
        "Planner facts. The task id is sanitized, so `model` here is the key back to the plan:",
        "",
        "```json",
        json.dumps(task.facts, indent=2, sort_keys=True),
        "```",
    ]
    return "\n".join(lines) + "\n"


def _dag_doc(
    summary: str,
    tasks: Sequence[Task],
    specs: Sequence[OperatorSpec],
    elsewhere: Sequence[str] = (),
    link: Optional[str] = None,
) -> str:
    """The DAG's ``doc_md``: dagron-state's ``explain``, trimmed to what fits a DAG page.

    ``elsewhere`` is the planner's warnings about models no task here rebuilds, which
    only the DAG can say; ``link`` the plan where it is shown."""
    lines = ["### Freshet state plan", "", f"**{summary}**", ""]
    if link is not None:
        lines += [link, ""]
    warnings = [*elsewhere, *(w for spec in specs for w in spec.warnings)]
    if warnings:
        lines.append("> **WARNING: read before triggering.**")
        lines += [f"> - {w}" for w in warnings]
        lines.append("")
    lines += [
        "| Model | Task | Why | Unit | Waits on | Writes |",
        "|---|---|---|---|---|---|",
    ]
    for task in tasks:
        model = task.model
        writes = _writes_words(model.replace) if model.replace is not None else "—"
        if model.replace is not None and model.replace.widened is not None:
            writes = f"**widened:** {writes}"
        lines.append(
            f"| `{model.name}` | `{task.task_id}` | {_why(model)} | {_unit_words(model)} "
            f"| {_ticked(task.upstream) or '—'} | {writes} |"
        )
    return "\n".join(lines) + "\n"


def _sql_words(sql: Sql, kind: str, runs_sql: bool) -> str:
    what = f"{_count(len(sql.statements), 'statement')} in `{sql.dialect}`"
    if kind == "sql":
        how = "run in order on one connection with autocommit off, committed after the last"
        atomic = "the planner marks them atomic" if sql.atomic else "the planner marks them **not atomic**"
        return f"{what}, {how}; {atomic}"
    if runs_sql:
        return f"{what}, rendered by Freshet and passed to this task's command"
    return f"{what}, rendered by Freshet; this task's command does not use them"


def _names(names: Sequence[str]) -> str:
    return f"{_count(len(names), 'model')} ({_ticked(names)})"


def _carry(names: Sequence[str]) -> str:
    return "carries" if len(names) == 1 else "carry"


# ── constructing ───────────────────────────────────────────────────────────────


def _dag_class() -> Any:
    try:
        from airflow.sdk import DAG  # Airflow 3
    except ImportError:
        try:
            from airflow import DAG  # Airflow 2
        except ImportError as e:
            raise ImportError(
                "build_dag needs Apache Airflow where the DAG is parsed (this package's "
                "`airflow` extra installs it). The rest of freshet_airflow works without it."
            ) from e
    return DAG


def _operator(spec: OperatorSpec, dag: Any) -> Any:
    common = {
        "task_id": spec.task_id,
        "doc_md": spec.doc_md,
        "freshet_facts": spec.facts,
        "freshet_warnings": spec.warnings,
        "freshet_record_costs": spec.record_costs,
        "freshet_partitions": spec.partitions,
        "dag": dag,
    }
    if spec.kind == "sql":
        from .operators.sql import FreshetSQLExecuteQueryOperator

        return FreshetSQLExecuteQueryOperator(
            conn_id=spec.conn_id,
            # A list, not one joined string: DbApiHook.run executes a list statement
            # by statement on one connection and one cursor, and never re-splits it.
            sql=list(spec.statements),
            # One transaction around the whole list, committed after the last
            # statement. Explicit, so that default_args cannot turn it on.
            autocommit=False,
            # None, not {}: with no parameters the driver executes each statement
            # verbatim, so a `%` in the SQL is never read as a placeholder.
            parameters=None,
            split_statements=False,
            **common,
        )
    from .operators.bash import FreshetBashOperator

    return FreshetBashOperator(bash_command=spec.bash_command, **common)
