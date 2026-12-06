"""Record what a model's run cost into ``costs.json``, as ``freshet cost record`` does.

``costs.json`` is the record Freshet prices plans from: ``freshet plan`` prints a
measured estimate beside the rate card, and contract v7's ``cost.measured`` carries it
on the wire. A job that runs a plan knows what each rebuild took, so it can keep the
record itself instead of someone running ``freshet cost record`` by hand. This module
writes the same file by the same rules, once, for every runner: ``freshet-dagster``'s
ops and ``freshet-airflow``'s tasks record through it. Standard library only.

* one file holds one unit, here ``seconds`` of wall-clock time per run;
* a whole rebuild is kept under ``full``; a rebuild of N partitions under ``partition``
  as its cost over N; a rebuild of no partitions records nothing;
* each kind keeps its last :data:`KEEP` runs, oldest first;
* a value is a finite number >= 0.

Runs finish concurrently, often in separate processes, so a record is a locked
read-modify-write: an exclusive lock on a sidecar file (``.costs.json.lock``), then a
temporary file renamed over ``costs.json``, so no run is lost to another and a reader
never sees half a record. ``freshet cost record`` takes the same lock, so a run
recorded by hand is not lost either. The lock is ``flock``'s, so it holds on Linux and
macOS (not reliably on every network filesystem); where Python has no ``fcntl``
(Windows), records are still atomic but concurrent ones can drop each other's runs.
"""

from __future__ import annotations

import contextlib
import json
import math
import os
import pathlib
from typing import Any, Dict, Iterator, Optional, Sequence, Union

try:  # pragma: no cover - present on every POSIX Python
    import fcntl
except ImportError:  # pragma: no cover - Windows
    fcntl = None  # type: ignore[assignment]

__all__ = ["KEEP", "UNIT", "CostsRefused", "check_costs", "record_run"]

#: How many runs of each kind a model keeps: ``freshet_embed::measured::KEEP``.
KEEP = 20

#: The unit an op's run is recorded in.
UNIT = "seconds"

PathLike = Union[str, "os.PathLike[str]"]


class CostsRefused(ValueError):
    """``costs.json`` cannot take a run in seconds: another unit, or not a record."""


def check_costs(path: PathLike) -> None:
    """Refuse, before a job is built, a ``costs.json`` this module could not add to.

    A file that does not exist yet is fine: the first run creates it, in seconds.
    """
    _read(pathlib.Path(path))


def record_run(path: PathLike, model: str, seconds: float, partitions: Optional[Sequence[str]]) -> bool:
    """Record one successful run of ``model`` that took ``seconds``.

    ``partitions`` is the plan's unit: ``None`` for a whole rebuild, else the partitions
    rebuilt. Returns whether anything was recorded: a rebuild of no partitions has no
    per-partition cost to keep. Raises :class:`CostsRefused` for a record in another
    unit, and ``ValueError`` for a value that is not a cost.
    """
    if not _is_cost(seconds):
        raise ValueError(f"a run's cost is a finite number >= 0, not {seconds!r}")
    if partitions is not None and len(partitions) == 0:
        return False
    target = pathlib.Path(path)
    with _locked(target):
        costs = _read(target) or {"unit": UNIT, "models": {}}
        runs = costs["models"].setdefault(model, {})
        kind, value = ("full", float(seconds)) if partitions is None else ("partition", seconds / len(partitions))
        kept = list(runs.get(kind, []))
        kept.append(value)
        runs[kind] = kept[-KEEP:]
        _write(target, costs)
    return True


def _read(path: pathlib.Path) -> Optional[Dict[str, Any]]:
    try:
        text = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return None
    try:
        costs = json.loads(text)
    except ValueError as e:
        raise CostsRefused(f"{path} is not JSON: {e}") from None
    if not isinstance(costs, dict) or not isinstance(costs.get("models", {}), dict):
        raise CostsRefused(f"{path} is not a costs.json record: {{'unit': ..., 'models': {{...}}}}")
    if costs.get("unit") != UNIT:
        raise CostsRefused(
            f"{path} records costs in {costs.get('unit')!r}, not {UNIT!r}: one file holds one unit, "
            "and a run is recorded in seconds. Point record_costs at another file."
        )
    # The shape `freshet` reads (`Costs::check`): each model's runs an object of lists
    # of numbers >= 0. A record edited into anything else is refused by name, before
    # a run is added to it, not met later as a TypeError.
    for model, runs in costs.setdefault("models", {}).items():
        if not isinstance(runs, dict):
            raise CostsRefused(f"{path}: `{model}` is not an object of runs ({{'full': [...], 'partition': [...]}})")
        for kind in ("full", "partition"):
            values = runs.get(kind, [])
            if not isinstance(values, list) or not all(_is_cost(v) for v in values):
                raise CostsRefused(f"{path}: `{model}`'s {kind} runs are not a list of numbers >= 0")
    return costs


def _is_cost(v: Any) -> bool:
    return not isinstance(v, bool) and isinstance(v, (int, float)) and math.isfinite(v) and v >= 0


def _write(path: pathlib.Path, costs: Dict[str, Any]) -> None:
    # One temporary file per writer, so two processes never share one; the rename is
    # what a reader can observe, and it is atomic. Synced before the rename, so a crash
    # leaves the old record or the new one, never an empty file that every later run
    # (and `freshet plan`) would refuse; removed if the write fails.
    tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    try:
        with open(tmp, "w", encoding="utf-8") as f:
            f.write(json.dumps(costs, indent=2) + "\n")
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    except BaseException:
        with contextlib.suppress(FileNotFoundError):
            tmp.unlink()
        raise


@contextlib.contextmanager
def _locked(path: pathlib.Path) -> Iterator[None]:
    path.parent.mkdir(parents=True, exist_ok=True)
    if fcntl is None:  # pragma: no cover - Windows
        yield
        return
    with open(path.with_name(f".{path.name}.lock"), "a+") as lock:
        fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(lock.fileno(), fcntl.LOCK_UN)
