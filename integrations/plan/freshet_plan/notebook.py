"""A plan in a notebook: a table Jupyter shows, and rows a DataFrame takes.

A notebook cell whose value is a :class:`~freshet_plan.Plan` shows it as a table, in
plan order: each model, why it is in the plan, how much of it rebuilds, what the
rebuild writes and what it waits for, with the plan's notes under it. The sentences
are :mod:`freshet_plan.explain`'s, so the notebook says what the Airflow DAG and the
Dagster job say.

:func:`rows` is the same plan as data, one plain dict per model, for
``pandas.DataFrame(plan.rows())`` or a filter in plain Python. Nothing here imports
pandas or Jupyter: the package keeps no dependencies.
"""

from __future__ import annotations

import html as _html
import re
from typing import Any, Dict, List

from . import Plan, PlanModel
from .explain import count, unit_words, warnings, why, writes_words

__all__ = ["rows", "html", "COLUMNS"]

#: The keys of every row, in this order.
COLUMNS = (
    "model",
    "reason",
    "because_of",
    "via_columns",
    "changed_columns",
    "owed",
    "unit",
    "partitions",
    "depends_on",
    "writes",
    "widened",
)


def rows(plan: Plan) -> List[Dict[str, Any]]:
    """One dict per model, in plan order, holding only str, bool, None and lists of str.

    ``reason`` is ``"directly_changed"`` or ``"downstream"``; a downstream model names
    the upstream it was attributed to in ``because_of`` and the columns that carried
    the change in ``via_columns``; ``changed_columns`` is every column of the model
    the plan moves, from every change that reaches it, and ``owed`` says the ledger
    owes it partitions (contract v11). ``partitions`` is ``None`` for a whole-model
    rebuild, and ``depends_on`` is ``None`` when the producer predates the field
    (never the same as ``[]``). ``writes`` is the replace strategy, when the plan
    carries one, and ``widened`` says the planner widened it to a full refresh.
    """
    return [_row(m) for m in plan.models]


def _row(m: PlanModel) -> Dict[str, Any]:
    return {
        "model": m.name,
        "reason": m.reason,
        "because_of": m.because_of,
        "via_columns": list(m.via_columns),
        "changed_columns": list(m.changed_columns),
        "owed": m.owed,
        "unit": m.unit,
        "partitions": None if m.partitions is None else list(m.partitions),
        "depends_on": None if m.depends_on is None else list(m.depends_on),
        "writes": None if m.replace is None else m.replace.strategy,
        "widened": m.replace is not None and m.replace.widened is not None,
    }


def html(plan: Plan) -> str:
    """The plan as an HTML table with its notes: what a notebook shows for a plan.

    Every name and message is escaped, so a model called ``<b>`` is shown, not
    rendered. Backticked names in the sentences become ``<code>``.
    """
    if plan.error is not None:
        return _wrap(
            f"<p><strong>The planner refused the request</strong>: "
            f"<code>{_esc(plan.error.code)}</code>: {_text(plan.error.message)}</p>"
        )
    notes = [w.message for w in plan.warnings]
    for m in plan.models:
        notes.extend(warnings(m, runs_sql=False))
    head = (
        f"<strong>{_esc(count(len(plan.models), 'model'))} to rebuild</strong>"
        if plan.models
        else "<strong>Nothing to rebuild</strong>"
    )
    if plan.cold:
        head += " · cold: no committed state to compare with, so every model rebuilds"
    parts = [f"<p>{head}</p>"]
    if plan.models:
        cells = "".join(f"<th>{c}</th>" for c in ("#", "model", "why", "rebuilds", "writes", "waits for"))
        body = "".join(_tr(i, m) for i, m in enumerate(plan.models, 1))
        parts.append(f"<table><thead><tr>{cells}</tr></thead><tbody>{body}</tbody></table>")
    if notes:
        parts.append("<ul>" + "".join(f"<li>{_text(n)}</li>" for n in notes) + "</ul>")
    return _wrap("".join(parts))


def _tr(i: int, m: PlanModel) -> str:
    writes = _text(writes_words(m.replace)) if m.replace is not None else ""
    if m.depends_on is None:
        waits = ""
    else:
        waits = ", ".join(f"<code>{_esc(d)}</code>" for d in m.depends_on) or "nothing"
    cells = (str(i), f"<code>{_esc(m.name)}</code>", _text(why(m)), _esc(unit_words(m)), writes, waits)
    return "<tr>" + "".join(f"<td>{c}</td>" for c in cells) + "</tr>"


def _wrap(inner: str) -> str:
    return f'<div class="freshet-plan">{inner}</div>'


def _esc(s: str) -> str:
    return _html.escape(s, quote=True)


_TICKED = re.compile(r"`([^`]+)`")


def _text(s: str) -> str:
    """Escape a sentence, then show its backticked names as code."""
    return _TICKED.sub(r"<code>\1</code>", _esc(s))
