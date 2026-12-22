"""planner Python SDK — ask the backfill planner what a change rebuilds and what it costs.

Standard library only (``json`` + ``urllib``), one module, no dependencies — the same
shape as dagron's ``dagron.py`` SDK.

The planner is Rust and stays Rust. This talks to ``freshet-serve`` over HTTP, so a
Python caller never builds, links or installs a Rust toolchain::

    freshet-serve --project ./models --sources sources.json --port 8788

    from freshet_sdk import Client, load_project

    api = Client("http://127.0.0.1:8788")
    api.reload(load_project("./models"), sources={"raw_orders": ["id", "amount"]})

    plan = api.plan(include_cost=True, include_queue=True)
    print(f"{len(plan.models)} models, {plan.total_cu:.1f} CU")
    for item in plan.queue.items:
        print(item.seq, item.label, f"{item.cu:.2f} CU")

    api.commit(plan.token)      # only after the plan has actually run

There is a second, in-process route: ``freshet-py`` is a pyo3 wheel wrapping the same
JSON funnel, with no server and no socket. Use it when the caller is a one-shot script;
use this when the project is large enough that keeping it parsed and warm between calls
is worth a daemon.

## On the unit

Cost is reported in the planner's own unit, where **1 CU is one full rebuild of one
``table`` model**. It is a prediction read off a rate card, not a measurement: there is
no benchmark behind it, and nothing here is denominated in seconds. Anything this SDK
prints says CU, and so should anything built on it.

``millicu`` is the exact integer the planner computed and the one to compare, sum or
store. ``cu`` is that divided by 1000 for display, and is the only lossy number here.
"""

from __future__ import annotations

import collections.abc
import json
import os
import urllib.error
import urllib.parse
import urllib.request
import warnings
from dataclasses import dataclass, field
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple

__all__ = [
    "Client",
    "PlannerError",
    "UndeclaredTableWarning",
    "UnknownFunctionWarning",
    "Plan",
    "PlanModel",
    "CostEstimate",
    "ModelCost",
    "MeasuredCost",
    "MeasuredModel",
    "PlanWarning",
    "Queue",
    "WorkItem",
    "load_project",
    "load_costs",
    "load_warehouse",
    "load_schema",
    "load_volatile_functions",
    "load_set_returning_functions",
    "load_scalar_functions",
    "MILLICU_PER_CU",
    "__version__",
]
__version__ = "0.5.0"

#: The planner stores cost as an integer in thousandths of a compute unit, so that
#: sums and comparisons stay exact and a `view` (50 mCU) is not rounded to zero.
MILLICU_PER_CU = 1000


class UndeclaredTableWarning(UserWarning):
    """A model reads a table one edit from a model or source that is neither.

    Most likely a typo, planned as an external table, so the model loses its edge to
    the model it meant. ``reload(..., strict_refs=True)`` refuses it instead.
    """


class UnknownFunctionWarning(UserWarning):
    """A model calls, in a select list, a function the planner neither has built in
    nor was told about (contract v12).

    It is read as returning one value. If it returns rows, the plan can leave out a
    model whose rows it changes: declare it in ``set_returning_functions``. If it
    returns one value, declare it in ``scalar_functions`` and the warning goes.
    ``strict_refs`` does not refuse it.
    """


#: How the daemon words an unknown function in a reload's answer, which carries each
#: warning as its sentence alone (freshet-embed's ``unknown_function_warnings``).
_UNKNOWN_FUNCTION = "in a select list, a function Freshet does not know"


class PlannerError(Exception):
    """The planner refused a request, or the daemon could not be reached.

    ``freshet-serve`` answers every request with HTTP 200 and reports failure *in the
    document* (``{"status": "error", "message": ...}``), so that every binding — HTTP,
    C-ABI, WASM, in-process — reads errors the same way. This exception is therefore
    raised from the body, not from the status line; ``status`` is 0 for a transport
    failure that never reached the planner.
    """

    def __init__(self, message: str, status: int = 0) -> None:
        super().__init__(message)
        self.message = message
        self.status = status


# ── the plan, as the wire describes it ────────────────────────────────────────


@dataclass(frozen=True)
class PlanModel:
    """One model the planner selected, and why."""

    name: str
    #: ``"directly_changed"``, or ``{"downstream": {"because_of": ..., "via_columns": [...]}}``.
    reason: Any
    #: ``"full_model"``, or ``{"partitions": [...]}``.
    unit: Any

    @property
    def partitions(self) -> Optional[List[str]]:
        """The partitions this model rebuilds, or ``None`` for a whole-model rebuild."""
        if isinstance(self.unit, Mapping) and "partitions" in self.unit:
            return list(self.unit["partitions"])
        return None

    @property
    def because_of(self) -> Optional[str]:
        """The upstream model this one was attributed to, or ``None`` if it changed itself."""
        if isinstance(self.reason, Mapping) and "downstream" in self.reason:
            return self.reason["downstream"].get("because_of")
        return None

    @property
    def via_columns(self) -> List[str]:
        """The changed columns that pulled this model in. Empty if it changed itself."""
        if isinstance(self.reason, Mapping) and "downstream" in self.reason:
            return list(self.reason["downstream"].get("via_columns", []))
        return []

    @property
    def directly_changed(self) -> bool:
        return self.reason == "directly_changed"

    @classmethod
    def from_wire(cls, d: Mapping[str, Any]) -> "PlanModel":
        return cls(name=d["name"], reason=d["reason"], unit=d["unit"])


@dataclass(frozen=True)
class ModelCost:
    """What one model contributes to the plan's cost, and on what grounds."""

    model: str
    millicu: int
    #: ``table_full`` | ``view_full`` | ``incremental_full`` |
    #: ``{"incremental_partitions": {"count": n}}`` | ``unknown_model``.
    basis: Any

    @property
    def cu(self) -> float:
        return self.millicu / MILLICU_PER_CU

    @property
    def basis_name(self) -> str:
        """The basis as a bare string, flattening the one variant that carries data."""
        if isinstance(self.basis, Mapping):
            return next(iter(self.basis))
        return str(self.basis)

    @property
    def partition_count(self) -> Optional[int]:
        """How many partitions were charged for, when that is the basis."""
        if isinstance(self.basis, Mapping):
            inner = self.basis.get("incremental_partitions")
            if isinstance(inner, Mapping):
                return inner.get("count")
        return None

    @classmethod
    def from_wire(cls, d: Mapping[str, Any]) -> "ModelCost":
        return cls(model=d["model"], millicu=int(d["millicu"]), basis=d["basis"])


@dataclass(frozen=True)
class MeasuredModel:
    """One planned model's measured figure, and where it came from."""

    model: str
    value: float
    #: ``measured`` (the median of its own recorded runs) or ``extrapolated`` (the
    #: project's measured rate per CU, times its CU on the rate card).
    source: str

    @classmethod
    def from_wire(cls, d: Mapping[str, Any]) -> "MeasuredModel":
        return cls(model=d["model"], value=float(d["value"]), source=d["source"])


@dataclass(frozen=True)
class MeasuredCost:
    """The effort map priced in the team's own unit, from the runs ``freshet cost
    record`` keeps in ``costs.json`` (contract v7). A measurement beside the rate
    card, never instead of it: ``measured`` says how much of ``total`` came from the
    models' own runs, and the rest is extrapolated at ``per_cu``."""

    unit: str
    total: float
    measured: float
    per_cu: float
    unpruned: float
    #: ``unpruned - total``, never below zero, as the daemon computed it.
    avoided: float
    per_model: List[MeasuredModel] = field(default_factory=list)

    @property
    def measured_share(self) -> float:
        """How much of ``total`` was measured rather than extrapolated, 0 to 1."""
        return self.measured / self.total if self.total > 0 else 1.0

    @classmethod
    def from_wire(cls, d: Mapping[str, Any]) -> "MeasuredCost":
        return cls(
            unit=d["unit"],
            total=float(d["total"]),
            measured=float(d["measured"]),
            per_cu=float(d["per_cu"]),
            unpruned=float(d["unpruned"]),
            avoided=float(d["avoided"]),
            per_model=[MeasuredModel.from_wire(m) for m in d.get("per_model", [])],
        )


@dataclass(frozen=True)
class CostEstimate:
    """The effort map: a predicted total, and the per-model breakdown behind it."""

    total_millicu: int
    per_model: List[ModelCost] = field(default_factory=list)
    #: What the same change would cost without pruning — every model downstream of
    #: the changed ones, rebuilt whole (contract v5; 0 from an older daemon).
    unpruned_millicu: int = 0
    #: The same plan in the team's own unit, when the daemon was given its recorded
    #: run costs (``freshet-serve --costs``, or ``reload(..., costs=...)``) and at
    #: least one run is recorded. ``None`` otherwise, and from a daemon older than v7.
    measured: Optional[MeasuredCost] = None

    @property
    def total_cu(self) -> float:
        return self.total_millicu / MILLICU_PER_CU

    @property
    def avoided_millicu(self) -> int:
        """Rebuild work the plan avoids: the unpruned baseline minus the plan, never
        below zero. Freshet's north-star metric."""
        return max(0, self.unpruned_millicu - self.total_millicu)

    def heaviest(self, n: int = 5) -> List[ModelCost]:
        """The `n` costliest models, descending. Ties break by name, so the order is stable."""
        return sorted(self.per_model, key=lambda m: (-m.millicu, m.model))[:n]

    @classmethod
    def from_wire(cls, d: Mapping[str, Any]) -> "CostEstimate":
        return cls(
            total_millicu=int(d["total_millicu"]),
            per_model=[ModelCost.from_wire(m) for m in d.get("per_model", [])],
            unpruned_millicu=int(d.get("unpruned_millicu", 0)),
            measured=MeasuredCost.from_wire(d["measured"]) if d.get("measured") is not None else None,
        )


@dataclass(frozen=True)
class WorkItem:
    """One unit of executable work: a model, at a granularity, with its barriers."""

    seq: int
    model: str
    #: The partition this item rebuilds, or ``None`` for a whole-model rebuild.
    partition: Optional[str]
    #: Models that must finish before this item may start.
    depends_on: List[str]
    millicu: int
    #: Items sharing a wave may run concurrently.
    wave: int

    @property
    def cu(self) -> float:
        return self.millicu / MILLICU_PER_CU

    @property
    def label(self) -> str:
        """``model`` or ``model[partition]`` — what to print in a queue listing."""
        return self.model if self.partition is None else f"{self.model}[{self.partition}]"

    @classmethod
    def from_wire(cls, d: Mapping[str, Any]) -> "WorkItem":
        return cls(
            seq=int(d["seq"]),
            model=d["model"],
            partition=d.get("partition"),
            depends_on=list(d.get("depends_on", [])),
            millicu=int(d["millicu"]),
            wave=int(d["wave"]),
        )


@dataclass(frozen=True)
class Queue:
    """The plan as an executable queue: what to run, in what order, at what width."""

    items: List[WorkItem] = field(default_factory=list)
    #: ``waves[i]`` holds the ``seq`` of every item runnable in wave ``i``.
    waves: List[List[int]] = field(default_factory=list)

    @property
    def depth(self) -> int:
        """The critical path: how many waves deep the plan is."""
        return len(self.waves)

    @property
    def width(self) -> int:
        """The widest wave — the most parallelism this plan can use."""
        return max((len(w) for w in self.waves), default=0)

    @property
    def total_millicu(self) -> int:
        return sum(i.millicu for i in self.items)

    def wave_items(self) -> List[List[WorkItem]]:
        """The queue grouped into waves, as items rather than indices.

        This is the shape a runner wants: submit a wave, wait for it, submit the next.
        Draining ``items`` in ``seq`` order is always correct too, just serial.
        """
        by_seq = {i.seq: i for i in self.items}
        return [[by_seq[s] for s in wave] for wave in self.waves]

    @classmethod
    def from_wire(cls, d: Mapping[str, Any]) -> "Queue":
        return cls(
            items=[WorkItem.from_wire(i) for i in d.get("items", [])],
            waves=[list(w) for w in d.get("waves", [])],
        )


@dataclass(frozen=True)
class PlanWarning:
    """What the planner wants read before a plan runs (contract v8). ``message`` is
    the sentence to show; ``code`` says which kind:

    * ``undeclared_table``: a table ``model`` reads that is one edit from one of
      ``candidates``, planned as external, so ``model`` lost its edge;
    * ``unknown_function`` (contract v12): ``model`` calls ``function`` in a select
      list, a function the planner does not know (:class:`UnknownFunctionWarning`).

    A field a kind does not have is empty."""

    code: str
    message: str
    model: str
    table: str = ""
    candidates: List[str] = field(default_factory=list)
    function: str = ""

    @classmethod
    def from_wire(cls, d: Mapping[str, Any]) -> "PlanWarning":
        return cls(
            code=d["code"],
            message=d["message"],
            model=d["model"],
            table=d.get("table", ""),
            candidates=list(d.get("candidates", [])),
            function=d.get("function", ""),
        )


@dataclass(frozen=True)
class Plan:
    """A planner answer: what to rebuild, optionally what it costs and how to run it."""

    models: List[PlanModel]
    revision: int
    #: Hand back to :meth:`Client.commit` **after** the plan has actually run. ``None``
    #: for a restatement, which rebuilds data and so must not advance code fingerprints.
    token: Optional[int] = None
    #: Present only when ``include_cost`` asked for it.
    cost: Optional[CostEstimate] = None
    #: Present only when ``include_queue`` asked for it.
    queue: Optional[Queue] = None
    #: The snapshot to persist, carried opaquely.
    next_state: Optional[Any] = None
    #: Planned with no committed state to diff against (contract v6): every model is
    #: rebuilt because nothing says it was built before. Worth a person's look before
    #: it runs; commit after it has, and later plans rebuild only what changed.
    cold: bool = False
    #: What the planner wants read before this plan runs (contract v8): each table one
    #: edit from a model or source, planned as external. Empty from a daemon older than
    #: v8, and when there is none.
    warnings: List[PlanWarning] = field(default_factory=list)

    def __bool__(self) -> bool:
        """A plan is truthy when it has work in it, so ``if not plan:`` reads right."""
        return bool(self.models)

    @property
    def total_cu(self) -> float:
        """Predicted cost in whole CU. Raises if cost was not requested."""
        if self.cost is None:
            raise PlannerError("no cost in this plan — pass include_cost=True to plan()")
        return self.cost.total_cu

    @classmethod
    def from_wire(cls, body: Mapping[str, Any]) -> "Plan":
        plan = body.get("plan", {})
        cost = plan.get("cost")
        queue = plan.get("queue")
        return cls(
            models=[PlanModel.from_wire(m) for m in plan.get("models", [])],
            revision=int(body.get("revision", 0)),
            token=body.get("token"),
            cost=CostEstimate.from_wire(cost) if cost is not None else None,
            queue=Queue.from_wire(queue) if queue is not None else None,
            next_state=plan.get("next_state"),
            cold=bool(plan.get("cold", False)),
            warnings=[PlanWarning.from_wire(w) for w in plan.get("warnings", [])],
        )


# ── the client ────────────────────────────────────────────────────────────────


class Client:
    """A thin, typed wrapper over ``freshet-serve``.

    Every method is one ``POST /rpc``. The daemon has a single funnel by design — one
    endpoint that dispatches the ``op`` — so this class holds the ergonomics and the
    server holds no request vocabulary it has to keep in sync with a REST surface.
    """

    #: The environment variable ``freshet-serve`` reads its token from, and this
    #: client too when it is given none.
    TOKEN_ENV = "FRESHET_SERVE_TOKEN"

    def __init__(
        self,
        base_url: str = "http://127.0.0.1:8788",
        timeout: float = 30.0,
        token: Optional[str] = None,
    ) -> None:
        """``token`` is the daemon's ``FRESHET_SERVE_TOKEN``: with it, every request
        carries ``Authorization: Bearer <token>``, which a daemon that has a token
        requires on ``/rpc`` (it answers 401 without). ``None`` reads the same variable
        from this process's environment, as a pod given the daemon's Secret has it; an
        empty string sends none. Either way it goes to ``base_url``, whatever that is:
        a client for some other daemon, in a process that holds the variable, should be
        given that daemon's token or ``""``.
        """
        scheme = urllib.parse.urlparse(base_url).scheme
        if scheme not in ("http", "https"):
            raise ValueError("base_url must use http or https")
        self.base_url = base_url.rstrip("/")
        self.timeout = timeout
        # Kept off `repr` and every error message: a token is a password.
        self._token = (os.environ.get(self.TOKEN_ENV) if token is None else token) or None

    # --- operations ---

    def reload(
        self,
        models: Mapping[str, str],
        sources: Optional[Mapping[str, Sequence[str]]] = None,
        materializations: Optional[Mapping[str, str]] = None,
        strict_refs: bool = False,
        costs: Optional[Mapping[str, Any]] = None,
        warehouse: Optional[str] = None,
        volatile_functions: Optional[Sequence[str]] = None,
        set_returning_functions: Optional[Sequence[str]] = None,
        scalar_functions: Optional[Sequence[str]] = None,
        schema: Optional[str] = None,
    ) -> int:
        """Replace the daemon's project. Returns the new revision.

        ``models`` maps model name to SQL text; :func:`load_project` builds one from a
        directory. ``sources`` gives the columns of tables the project selects from but
        does not define — without them the planner cannot resolve those columns and
        falls back to assuming they changed. ``materializations`` marks models
        ``table`` (the default), ``view`` or ``incremental``; only ``incremental``
        models are partition-scopable, so a project with no hints plans every rebuild
        as a whole model.

        The revision moves only when the reload changes something a plan depends on
        — the models' SQL, lineage, materializations or incremental config. Then any
        outstanding commit token becomes stale; an identical reload keeps the
        revision, so a token staged before it can still be committed.

        ``strict_refs`` refuses a project that reads a table which is neither a model
        nor in ``sources``: :class:`PlannerError` names each one and the models and
        sources one edit from it, and the daemon keeps serving its previous project.
        Without it such a table is planned as external, and one a single edit from a
        model or source is raised as an :class:`UndeclaredTableWarning`; a call in a
        select list to a function the planner does not know, as an
        :class:`UnknownFunctionWarning`, which ``strict_refs`` never refuses. A daemon
        started with ``--strict-refs`` refuses either way. A daemon older than the
        field would accept it and plan leniently, so its answer is checked: one that
        does not confirm ``strict_refs`` raises :class:`PlannerError` rather than pass
        a CI run that was never strict. The field is sent only when set, so a lenient
        reload works against any daemon.

        ``costs`` is the team's record of what its runs cost, ``costs.json`` as
        ``freshet cost record`` keeps it (:func:`load_costs` reads it). The daemon holds
        it with the project, and each plan or restatement that asks for cost then
        carries :attr:`CostEstimate.measured`. Every reload replaces it, so a reload
        without it drops it. A record with no unit or a negative run is refused with a
        :class:`PlannerError`. Sent only when given.

        ``warehouse`` is the warehouse the project runs on (``postgres``, ``redshift``,
        ``snowflake``, ``bigquery``, ``databricks``), as ``project.json`` names it
        (:func:`load_warehouse` reads it). Names are then compared as it reads them, so
        re-casing a model on PostgreSQL rebuilds nothing. Every reload replaces it, and
        an unknown name is refused with a :class:`PlannerError`. Sent only when given.
        A daemon older than the field would ignore it and compare names as written,
        which can miss a table read under another spelling (``"STG"`` for the model
        ``stg`` on Snowflake), so its answer is checked: one that does not name the
        warehouse back raises :class:`PlannerError`. That daemon has replaced its
        project all the same, reading names as written.

        ``volatile_functions`` names the project's own functions that can return another
        value when called again, as ``project.json`` declares them
        (:func:`load_volatile_functions` reads it): a column that calls one is redrawn
        whenever its model rebuilds, so what reads it rebuilds too. A name matches a call
        by its last part, in any case. Every reload replaces them, and an empty name is
        refused with a :class:`PlannerError`. Sent only when there is one. A daemon older
        than the field would ignore them and leave such readers stale, so its answer is
        checked: one that does not name them back raises :class:`PlannerError`.

        ``set_returning_functions`` names the project's own functions that return rows,
        as ``project.json`` declares them (:func:`load_set_returning_functions` reads
        it): called in a select list, one decides how many rows its model has, so the
        columns beside it read what it reads. Matched, replaced, refused, sent and
        checked as ``volatile_functions`` are.

        ``scalar_functions`` names the project's own functions that return one value, as
        ``project.json`` declares them (:func:`load_scalar_functions` reads it): a call
        to one is then not raised as an :class:`UnknownFunctionWarning`. Matched,
        replaced, refused, sent and checked as ``volatile_functions`` are.

        ``schema`` names the schema the models are built in, as ``project.json`` names
        it (:func:`load_schema` reads it). A table named with another schema
        (``elsewhere.orders``) is then that schema's table, not the model ``orders``,
        and ``sources`` can declare it under its schema (``"elsewhere.orders"``).
        Schemas compare without case. Without it a table resolves by its last name, as
        before. Every reload replaces it, and an empty one is refused with a
        :class:`PlannerError`. Sent only when given. A daemon older than the field
        would ignore it and read such a table as the model, which only over-plans, but
        its answer is checked all the same: one that does not name the schema back
        raises :class:`PlannerError`.
        """
        payload: Dict[str, Any] = {
            "op": "reload",
            # The daemon takes ordered pairs, not a map: a project's model order
            # reaches the plan's output, and dict order is not a contract.
            "models": sorted(models.items()),
            "sources": _source_columns(sources),
            "materializations": dict(materializations or {}),
        }
        if strict_refs:
            payload["strict_refs"] = True
        if costs is not None:
            payload["costs"] = dict(costs)
        if warehouse is not None:
            payload["warehouse"] = warehouse
        declared = _function_names(volatile_functions, "volatile_functions")
        if declared:
            payload["volatile_functions"] = declared
        returning_rows = _function_names(set_returning_functions, "set_returning_functions")
        if returning_rows:
            payload["set_returning_functions"] = returning_rows
        scalar = _function_names(scalar_functions, "scalar_functions")
        if scalar:
            payload["scalar_functions"] = scalar
        if schema is not None:
            if not isinstance(schema, str):
                raise ValueError(f"schema must be a string, not {type(schema).__name__}")
            payload["schema"] = schema
        body = self._rpc(payload)
        if strict_refs and body.get("strict_refs") is not True:
            # Fail closed: a daemon that ignored the field reloaded leniently, and a
            # typo it planned as an external table would pass unseen.
            raise PlannerError(
                "the daemon did not confirm strict_refs, so it reloaded without refusing "
                "undeclared tables: upgrade freshet-serve, or start it with --strict-refs"
            )
        if warehouse is not None and body.get("warehouse") != warehouse.lower():
            # Fail closed, as for strict_refs: names read as written are not the
            # names the caller asked for, and a plan against them can miss a table.
            raise PlannerError(
                f"the daemon did not confirm warehouse {warehouse!r}, so it reads names as "
                "written: upgrade freshet-serve"
            )
        if declared and body.get("volatile_functions") != declared:
            # Fail closed: a column calling one would read as deterministic, and what
            # reads it would keep the old draws.
            raise PlannerError(
                f"the daemon did not confirm volatile_functions {declared!r}, so it reads "
                "every column calling them as deterministic: upgrade freshet-serve"
            )
        if returning_rows and body.get("set_returning_functions") != returning_rows:
            # Fail closed: the columns beside a call would not read what it reads, and
            # an edit to that would leave them stale.
            raise PlannerError(
                f"the daemon did not confirm set_returning_functions {returning_rows!r}, so "
                "it reads a call to them as one value: upgrade freshet-serve"
            )
        if scalar and body.get("scalar_functions") != scalar:
            # Fail closed, as for the others: the reload is a different reading from
            # the one asked for, though only its warnings differ.
            raise PlannerError(
                f"the daemon did not confirm scalar_functions {scalar!r}, so it warns of "
                "each call to them: upgrade freshet-serve"
            )
        if schema is not None and body.get("schema") != schema:
            # Fail closed, as for the others: the reload reads every table by its last
            # name, a different reading from the one asked for.
            raise PlannerError(
                f"the daemon did not confirm schema {schema!r}, so it reads a table in "
                "another schema as the model of its name: upgrade freshet-serve"
            )
        for warning in body.get("warnings") or []:
            text = str(warning)
            kind = UnknownFunctionWarning if _UNKNOWN_FUNCTION in text else UndeclaredTableWarning
            warnings.warn(text, kind, stacklevel=2)
        return int(body["revision"])

    def plan(self, include_cost: bool = True, include_queue: bool = False) -> Plan:
        """Plan the code changes since the last commit.

        Both flags default the way a caller most often wants rather than the way the
        wire does: the wire defaults them off so that a client which never heard of
        cost gets unchanged bytes, but anyone reaching for this SDK is asking the
        cost question. ``include_queue`` stays off because it is the expensive half —
        a plan scoped to N partitions expands to N items per model.
        """
        return Plan.from_wire(
            self._rpc({"op": "plan", "include_cost": include_cost, "include_queue": include_queue})
        )

    def restate(
        self,
        model: str,
        partitions: Sequence[str],
        include_cost: bool = True,
        include_queue: bool = False,
    ) -> Plan:
        """Plan a *data* restatement of ``partitions`` of ``model``.

        Distinct from :meth:`plan`, which answers "what did the code change break?".
        This answers "I need this data rebuilt", and deliberately returns no commit
        token: rebuilding data must not advance the fingerprints that record which
        *code* has been built.
        """
        return Plan.from_wire(
            self._rpc(
                {
                    "op": "restate",
                    "model": model,
                    "partitions": list(partitions),
                    "include_cost": include_cost,
                    "include_queue": include_queue,
                }
            )
        )

    def graph(self) -> List[str]:
        """The project's models in topological order."""
        return list(self._rpc({"op": "graph"})["order"])

    def commit(self, token: Optional[int]) -> int:
        """Persist the snapshot staged by :meth:`plan`. Returns the revision.

        Call this **only after the plan has actually run**. Committing a plan that did
        not run advances the fingerprints anyway, after which the next :meth:`plan`
        sees nothing to do and the rebuild is silently skipped.

        The daemon rejects a token whose project was reparsed in between, so a lost
        update across the request boundary is an error rather than a wrong answer.
        """
        if token is None:
            raise PlannerError("no commit token — a restatement does not produce one")
        return int(self._rpc({"op": "commit", "token": token})["revision"])

    def health(self) -> Dict[str, Any]:
        """Liveness, and the project revision the daemon is currently holding."""
        return self._get("/healthz")

    # --- transport ---

    def _rpc(self, payload: Mapping[str, Any]) -> Dict[str, Any]:
        body = self._post("/rpc", payload)
        if body.get("status") == "error":
            raise PlannerError(body.get("message", "planner reported an error"))
        return body

    def _post(self, path: str, payload: Mapping[str, Any]) -> Dict[str, Any]:
        data = json.dumps(payload).encode("utf-8")
        req = urllib.request.Request(
            self.base_url + path,
            data=data,
            method="POST",
            headers={"Content-Type": "application/json", **self._auth()},
        )
        return self._send(req)

    def _get(self, path: str) -> Dict[str, Any]:
        return self._send(urllib.request.Request(self.base_url + path, method="GET", headers=self._auth()))

    def _auth(self) -> Dict[str, str]:
        return {"Authorization": f"Bearer {self._token}"} if self._token else {}

    def _send(self, req: urllib.request.Request) -> Dict[str, Any]:
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:  # noqa: S310
                raw = resp.read().decode("utf-8")
        except urllib.error.HTTPError as e:
            raise PlannerError(
                f"planner returned HTTP {e.code}: {e.read().decode('utf-8', 'replace')[:500]}",
                status=e.code,
            ) from None
        except urllib.error.URLError as e:
            raise PlannerError(f"could not reach {req.full_url}: {e.reason}") from None
        except OSError as e:
            # Where a timeout surfaces depends on which layer gave up: urllib wraps the
            # connect leg in URLError, but the response leg — `getresponse()` and the
            # `read()` above — is outside that wrapping, so a slow daemon raises a bare
            # `TimeoutError` (a plain OSError) straight through the two clauses above.
            # Callers are written against PlannerError alone, so an unwrapped timeout
            # takes the whole app down instead of showing "the planner is not
            # answering". This clause must stay *last*: HTTPError and URLError are both
            # OSError subclasses and would otherwise be swallowed here, losing the
            # status code and the error document with it.
            raise PlannerError(f"could not reach {req.full_url}: {e}") from None
        try:
            return json.loads(raw)
        except json.JSONDecodeError as e:
            raise PlannerError(f"planner returned a non-JSON body: {e}") from None


# ── helpers ───────────────────────────────────────────────────────────────────


def _function_names(names: Optional[Sequence[str]], field: str) -> List[str]:
    """Normalise a list of declared functions (``field``) to names, refusing a bare
    string.

    ``list("draw")`` is ``["d", "r", "a", "w"]``: the daemon would name that list back,
    the check would pass, and ``draw`` would stay undeclared, leaving what reads it
    stale. So a string is refused, as :func:`_source_columns` refuses one.
    """
    if names is None:
        return []
    if isinstance(names, str) or not isinstance(names, collections.abc.Sequence):
        raise ValueError(f"{field} must be a list of function names, not {type(names).__name__}")
    out = list(names)
    for name in out:
        if not isinstance(name, str):
            raise ValueError(f"{field} must hold function-name strings, found {type(name).__name__}")
    return out


def _source_columns(sources: Optional[Mapping[str, Sequence[str]]]) -> Dict[str, List[str]]:
    """Normalise ``sources`` to ``{table: [column, ...]}``, refusing a bare string.

    ``list("id")`` is ``["i", "d"]``, so ``{"raw": "id"}`` — the obvious slip for a
    single-column source — would ship two columns that exist nowhere. Nothing downstream
    catches it: the planner resolves against the columns it was handed, finds neither,
    and answers with a plan built on a source it has the wrong shape for. That is a
    wrong answer delivered confidently, which is worse than a refusal, so the string is
    rejected here rather than iterated.
    """
    out: Dict[str, List[str]] = {}
    for table, columns in (sources or {}).items():
        if isinstance(columns, str) or not isinstance(columns, collections.abc.Sequence):
            raise ValueError(
                f"sources[{table!r}] must be a list of column names, "
                f"not {type(columns).__name__}"
            )
        names = list(columns)
        for name in names:
            if not isinstance(name, str):
                raise ValueError(
                    f"sources[{table!r}] must hold column-name strings, "
                    f"found {type(name).__name__}"
                )
        out[table] = names
    return out


def load_costs(directory: str) -> Optional[Dict[str, Any]]:
    """Read ``costs.json`` from ``directory`` for :meth:`Client.reload`, or ``None``
    when the team keeps no record of what its runs cost."""
    path = os.path.join(directory, "costs.json")
    if not os.path.isfile(path):
        return None
    with open(path, "r", encoding="utf-8") as fh:
        return json.load(fh)


#: The fields ``project.json`` has; the CLI and the daemon refuse any other.
_PROJECT_FIELDS = ("warehouse", "schema", "volatile_functions", "set_returning_functions", "scalar_functions")


def _load_project_settings(directory: str) -> Tuple[str, Dict[str, Any]]:
    """``project.json`` in ``directory`` and its path, ``{}`` when there is no file."""
    path = os.path.join(directory, "project.json")
    if not os.path.isfile(path):
        return path, {}
    with open(path, "r", encoding="utf-8") as fh:
        settings = json.load(fh)
    if not isinstance(settings, dict):
        raise ValueError(f"{path} must hold an object, not {type(settings).__name__}")
    unknown = sorted(set(settings) - set(_PROJECT_FIELDS))
    if unknown:
        expected = ", ".join(repr(f) for f in _PROJECT_FIELDS)
        raise ValueError(f"{path}: unknown field {unknown[0]!r}, expected one of {expected}")
    return path, settings


def load_warehouse(directory: str) -> Optional[str]:
    """Read the warehouse ``project.json`` in ``directory`` names, for
    :meth:`Client.reload`, or ``None`` when it names none or there is no file.

    A field the file should not have is refused, as the CLI and the daemon refuse it:
    a misspelled ``warehouse`` would otherwise compare names as written, unnoticed.
    """
    path, settings = _load_project_settings(directory)
    warehouse = settings.get("warehouse")
    if warehouse is not None and not isinstance(warehouse, str):
        raise ValueError(f"{path}: warehouse must be a string, not {type(warehouse).__name__}")
    return warehouse


def load_schema(directory: str) -> Optional[str]:
    """Read the schema ``project.json`` in ``directory`` names the models' schema, for
    :meth:`Client.reload`, or ``None`` when it names none or there is no file.

    Refused as :func:`load_warehouse` refuses: a field the file should not have, or a
    schema that is not a string or is empty.
    """
    path, settings = _load_project_settings(directory)
    schema = settings.get("schema")
    if schema is not None and not isinstance(schema, str):
        raise ValueError(f"{path}: schema must be a string, not {type(schema).__name__}")
    if schema is not None and not schema.strip():
        raise ValueError(f"{path}: an empty schema")
    return schema


def _load_function_names(directory: str, field: str) -> List[str]:
    """The functions ``project.json`` in ``directory`` lists under ``field``."""
    path, settings = _load_project_settings(directory)
    declared = settings.get(field, [])
    if not isinstance(declared, list) or not all(isinstance(f, str) for f in declared):
        raise ValueError(f"{path}: {field} must be a list of function names")
    if any(not f.strip() for f in declared):
        raise ValueError(f"{path}: an empty name in {field}")
    return list(declared)


def load_volatile_functions(directory: str) -> List[str]:
    """Read the functions ``project.json`` in ``directory`` declares volatile, for
    :meth:`Client.reload`: ``[]`` when it declares none or there is no file.

    Refused as :func:`load_warehouse` refuses: a field the file should not have, a list
    that is not of strings, or an empty name.
    """
    return _load_function_names(directory, "volatile_functions")


def load_set_returning_functions(directory: str) -> List[str]:
    """Read the functions ``project.json`` in ``directory`` declares set-returning, for
    :meth:`Client.reload`: ``[]`` when it declares none or there is no file. Refused as
    :func:`load_volatile_functions` refuses."""
    return _load_function_names(directory, "set_returning_functions")


def load_scalar_functions(directory: str) -> List[str]:
    """Read the functions ``project.json`` in ``directory`` declares scalar, for
    :meth:`Client.reload`: ``[]`` when it declares none or there is no file. Refused as
    :func:`load_volatile_functions` refuses."""
    return _load_function_names(directory, "scalar_functions")


def load_project(directory: str) -> Dict[str, str]:
    """Read ``*.sql`` from ``directory`` into a ``{model_name: sql}`` map.

    Non-recursive, matching ``freshet-serve --project``. Nested directories in
    dbt-shaped projects carry meaning this has no model for, and flattening them would
    silently collide two models named ``orders.sql`` in different folders. A project
    laid out that way should build the map itself and name each model explicitly.
    """
    models: Dict[str, str] = {}
    for entry in sorted(os.listdir(directory)):
        if not entry.endswith(".sql"):
            continue
        path = os.path.join(directory, entry)
        if not os.path.isfile(path):
            continue
        with open(path, "r", encoding="utf-8") as fh:
            models[entry[: -len(".sql")]] = fh.read()
    if not models:
        raise ValueError(f"no .sql files in {directory}")
    return models
