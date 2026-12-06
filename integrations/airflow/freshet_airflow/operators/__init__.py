"""The Airflow operators a Freshet plan becomes: the stock ones, plus the planner's record.

Nothing in this ``__init__`` imports Airflow. The operator classes live in
:mod:`.bash` and :mod:`.sql`, and each imports only the provider it needs, so a DAG
that only runs commands never needs the common-sql provider installed, and a DAG
that only runs SQL never touches BashOperator.

Both are thin subclasses, and ``isinstance`` against the stock operator holds for
each. They add one thing: when the task runs, it logs the planner's facts and, at
WARNING level, any note the plan made loud (a widened replace op, a non-atomic
write). A DAG's docs describe the DAG; the task log is the record of one run, and
that is where dagron-state's "the run history says what it meant to do to the
table" has to land in Airflow. A subclass does it without taking over
``on_execute_callback``, which belongs to the DAG's author.

With ``record_costs``, each also times its own ``execute`` and, when it returns,
records the run in ``costs.json`` through :mod:`freshet_plan.costs`, the rules
``freshet cost record`` and ``freshet-dagster`` follow. ``on_success_callback`` would
have timed the task from outside, and belongs to the DAG's author too.
"""

from __future__ import annotations

import json
import time
from typing import Any, Callable, Iterable, Mapping, Optional, Sequence


class FreshetTaskMixin:
    """Carries a plan model's facts and warnings, logs them when the task runs, and
    records what a successful run took when asked to."""

    freshet_facts: Mapping[str, Any]
    freshet_warnings: tuple
    freshet_record_costs: Optional[str]
    freshet_partitions: Optional[tuple]

    def _init_freshet(
        self,
        facts: Optional[Mapping[str, Any]],
        warnings: Iterable[str],
        record_costs: Optional[str] = None,
        partitions: Optional[Sequence[str]] = None,
    ) -> None:
        self.freshet_facts = dict(facts or {})
        self.freshet_warnings = tuple(warnings)
        self.freshet_record_costs = record_costs
        self.freshet_partitions = None if partitions is None else tuple(partitions)

    def _run_freshet(self, execute: Callable[[], Any]) -> Any:
        """Run ``execute`` after announcing the plan's record, and record the run's
        wall-clock time if it returns. A failed run raises before anything is recorded,
        and a record that fails warns: the model was rebuilt, and the record is not the
        rebuild."""
        self._announce_freshet()
        started = time.monotonic()
        result = execute()
        if self.freshet_record_costs:
            self._record_freshet(time.monotonic() - started)
        return result

    def _record_freshet(self, seconds: float) -> None:
        log = self.log  # type: ignore[attr-defined]
        model = str(self.freshet_facts.get("model") or self.task_id)  # type: ignore[attr-defined]
        path = self.freshet_record_costs
        try:
            from freshet_plan.costs import record_run

            if record_run(path, model, seconds, self.freshet_partitions):
                log.info(f"recorded `{model}`'s run, {seconds:.3f} seconds, in {path}")
        except Exception as e:  # noqa: BLE001 - the rebuild succeeded; the record is extra
            log.warning(f"`{model}` was rebuilt, but its run was not recorded in {path}: {type(e).__name__}: {e}")

    def _announce_freshet(self) -> None:
        # Preformatted rather than passed as logging args: Airflow 3's task logger is
        # structlog-backed, and a message with no args is logged verbatim everywhere.
        log = self.log  # type: ignore[attr-defined]
        log.info("Freshet plan facts: " + json.dumps(self.freshet_facts, sort_keys=True))
        for warning in self.freshet_warnings:
            log.warning("FRESHET WARNING: " + warning)
