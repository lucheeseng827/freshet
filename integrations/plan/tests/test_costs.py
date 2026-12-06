"""Recording a run in costs.json, the file `freshet cost record` keeps: freshet_plan.costs,
which every runner (freshet-dagster, freshet-airflow) records through.

The rules are Freshet's (`freshet_embed::measured`): one unit per file, a whole
rebuild under `full`, a scoped one per partition under `partition`, the last 20 runs
of each kind. The record must be the one the CLI reads, so it is read back by the real
`freshet` binary when FRESHET_BIN names one.
"""

import json
import multiprocessing
import os
import pathlib
import subprocess
import sys

import pytest

from freshet_plan.costs import KEEP, CostsRefused, check_costs, record_run


def read(path):
    return json.loads(pathlib.Path(path).read_text())


def test_a_whole_rebuild_and_a_scoped_one_are_kept_as_freshet_keeps_them(tmp_path):
    costs = tmp_path / "costs.json"
    assert record_run(costs, "stg", 12.5, None)
    assert record_run(costs, "events", 9.0, ("d1", "d2", "d3"))
    assert record_run(costs, "stg", 11.5, None)
    assert read(costs) == {
        "unit": "seconds",
        "models": {"stg": {"full": [12.5, 11.5]}, "events": {"partition": [3.0]}},
    }


def test_a_rebuild_of_no_partitions_records_nothing(tmp_path):
    costs = tmp_path / "costs.json"
    assert not record_run(costs, "events", 4.0, ())
    assert not costs.exists()


def test_only_the_last_runs_are_kept(tmp_path):
    costs = tmp_path / "costs.json"
    for v in range(KEEP + 3):
        record_run(costs, "m", float(v), None)
    assert read(costs)["models"]["m"]["full"] == [float(v) for v in range(3, KEEP + 3)]


@pytest.mark.parametrize(
    "record",
    [
        '{"unit": "seconds", "models": {"stg": []}}',
        '{"unit": "seconds", "models": {"stg": {"full": 3}}}',
        '{"unit": "seconds", "models": {"stg": {"partition": [1, -2]}}}',
        '{"unit": "seconds", "models": {"stg": {"full": ["3"]}}}',
    ],
)
def test_a_record_edited_out_of_shape_is_refused_by_name(tmp_path, record):
    costs = tmp_path / "costs.json"
    costs.write_text(record)
    with pytest.raises(CostsRefused, match="`stg`"):
        check_costs(costs)
    with pytest.raises(CostsRefused):
        record_run(costs, "stg", 1.0, None)
    assert costs.read_text() == record, "a refused record writes nothing"


def test_a_write_that_fails_leaves_the_record_and_no_temporary_file(tmp_path, monkeypatch):
    costs = tmp_path / "costs.json"
    record_run(costs, "stg", 1.0, None)
    before = costs.read_text()

    def full_disk(fd):
        raise OSError(28, "No space left on device")

    monkeypatch.setattr(os, "fsync", full_disk)
    with pytest.raises(OSError, match="No space left"):
        record_run(costs, "stg", 2.0, None)
    assert costs.read_text() == before
    assert not list(tmp_path.glob(".costs.json.*.tmp"))


def test_another_unit_or_a_file_that_is_not_a_record_is_refused(tmp_path):
    costs = tmp_path / "costs.json"
    costs.write_text('{"unit": "credits", "models": {"stg": {"full": [2.0]}}}')
    with pytest.raises(CostsRefused, match="records costs in 'credits', not 'seconds'"):
        check_costs(costs)
    with pytest.raises(CostsRefused):
        record_run(costs, "stg", 1.0, None)
    assert read(costs)["models"]["stg"]["full"] == [2.0], "a refused record writes nothing"
    costs.write_text("not json")
    with pytest.raises(CostsRefused, match="is not JSON"):
        check_costs(costs)
    check_costs(tmp_path / "not-yet.json")  # the first run creates it


@pytest.mark.parametrize("value", [-1.0, float("nan"), float("inf"), True, "3"])
def test_a_value_that_is_not_a_cost_is_refused(tmp_path, value):
    with pytest.raises(ValueError, match="finite number >= 0"):
        record_run(tmp_path / "costs.json", "m", value, None)


def _record_many(args):
    path, model, n = args
    for i in range(n):
        record_run(path, model, float(i), None)


def test_ops_recording_at_once_in_separate_processes_lose_no_run(tmp_path):
    # Dagster's default executor runs each op in a process of its own, and Airflow
    # each task.
    costs = str(tmp_path / "costs.json")
    jobs = [(costs, "shared", 5) for _ in range(4)] + [(costs, f"own_{i}", 3) for i in range(4)]
    with multiprocessing.get_context("spawn").Pool(8) as pool:
        pool.map(_record_many, jobs)
    models = read(costs)["models"]
    assert sorted(models["shared"]["full"]) == sorted([0.0, 1.0, 2.0, 3.0, 4.0] * 4), "none lost, none corrupted"
    assert all(models[f"own_{i}"]["full"] == [0.0, 1.0, 2.0] for i in range(4))
    assert not list(tmp_path.glob(".costs.json.*.tmp")), "no temporary file is left behind"


FRESHET_BIN = os.environ.get("FRESHET_BIN")


@pytest.mark.skipif(not FRESHET_BIN, reason="set FRESHET_BIN to a built freshet binary to read the record back")
def test_the_freshet_cli_prices_a_plan_from_the_record(tmp_path):
    project = tmp_path / "models"
    project.mkdir()
    (project / "stg.sql").write_text("select x, y from raw")
    (project / "mart.sql").write_text("select x from stg")
    (project / "sources.json").write_text('{"raw": ["x", "y"]}')
    record_run(project / "costs.json", "stg", 12.0, None)
    out = subprocess.run(
        [FRESHET_BIN, "plan", "--project", str(project), "--state", str(tmp_path / "state.json")],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    assert "measured: 24.0 seconds planned, 50% of it from the models' own runs" in out, out


@pytest.mark.skipif(not FRESHET_BIN, reason="set FRESHET_BIN to a built freshet binary to share the lock with it")
@pytest.mark.skipif(sys.platform == "win32", reason="the shared lock is flock's: Linux and macOS")
def test_freshet_cost_record_waits_for_the_lock_a_runner_holds(tmp_path):
    import fcntl
    import time

    project = tmp_path / "models"
    project.mkdir()
    (project / "stg.sql").write_text("select 1 as x")
    costs = project / "costs.json"
    record_run(costs, "stg", 1.0, None)

    with open(project / ".costs.json.lock", "a+") as lock:
        fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
        cli = subprocess.Popen(
            [FRESHET_BIN, "cost", "record", "--project", str(project), "--model", "stg", "--value", "5"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        time.sleep(0.5)
        assert cli.poll() is None, "the CLI waits while a runner holds the lock"
        # A runner's record, written under the lock the CLI is waiting on.
        record = read(costs)
        record["models"]["stg"]["full"].append(2.0)
        costs.write_text(json.dumps(record))
        fcntl.flock(lock.fileno(), fcntl.LOCK_UN)
    _, err = cli.communicate(timeout=30)
    assert cli.returncode == 0, err
    assert read(costs)["models"]["stg"]["full"] == [1.0, 2.0, 5.0], "neither writer's run was lost"
