"""Real Dagster: the job's graph, and runs of it in process.

Skips without Dagster. CI installs a pinned release and runs these; they pass on
Dagster 1.13.27.
"""

import json
import pathlib

import pytest

dg = pytest.importorskip("dagster")

from freshet_dagster import RefusedRequest, build_job  # noqa: E402

FIXTURES = pathlib.Path(__file__).resolve().parents[2] / "plan" / "tests" / "fixtures"


def fixture(name):
    return (FIXTURES / name).read_text()


def plan_of(*models):
    return {"models": [{"reason": "directly_changed", "unit": "full_model", "depends_on": [], **m} for m in models]}


def upstream_of(job):
    """Op name -> the op names it waits on, read back from Dagster's own graph."""
    structure = job.graph.dependency_structure
    return {
        node.name: sorted(
            output.node_name
            for outputs in structure.input_to_upstream_outputs_for_node(node.name).values()
            for output in outputs
        )
        for node in job.graph.nodes
    }


def steps(result, kind):
    return [e.step_key for e in result.all_events if e.event_type_value == kind]


def test_the_graph_is_the_plans_edges():
    job = build_job(fixture("captured_v2_fan_in.json"), name="fan_in", command_template="true")
    assert upstream_of(job) == {"dim_customer": [], "stg_orders": [], "mart_revenue": ["dim_customer", "stg_orders"]}
    assert job.tags == {"freshet": "state-plan"}
    assert "3 models rebuild" in job.description


def test_a_run_rebuilds_each_model_once_and_after_what_it_waits_on(tmp_path):
    ran = tmp_path / "ran.txt"
    job = build_job(
        fixture("captured_v3_with_a_widening.json"),
        name="rebuild",
        command_template=f"echo '{{{{ model }}}} {{{{ partitions }}}}' >> {ran}",
    )
    result = job.execute_in_process()
    assert result.success
    lines = ran.read_text().splitlines()
    assert sorted(lines) == ["daily_rollup 2026-06-20", "events 2026-06-20", "user_dim "]
    assert lines[0] == "events 2026-06-20", "both dependents wait on events"


def test_a_failed_command_fails_its_op_and_nothing_downstream_runs(tmp_path):
    ran = tmp_path / "ran.txt"
    plan = plan_of({"name": "stg"}, {"name": "mart", "depends_on": ["stg"]})
    job = build_job(
        plan,
        name="fails",
        command_template=f"echo {{{{ model }}}} >> {ran}; [ {{{{ model }}}} != stg ] || (echo boom >&2; exit 3)",
    )
    result = job.execute_in_process(raise_on_error=False)
    assert not result.success
    assert steps(result, "STEP_FAILURE") == ["stg"]
    assert "mart" not in steps(result, "STEP_START")
    assert ran.read_text().splitlines() == ["stg"]
    failure = result.failure_data_for_node("stg")
    assert failure.user_failure_data.description == "the command for `stg` exited 3"
    assert failure.user_failure_data.metadata["exit code"].value == 3
    assert failure.user_failure_data.metadata["last output"].value == "boom", "what it printed, not what it wrote"


def test_run_receives_the_task_and_the_resources_it_asked_for():
    seen = []

    def run(context, task):
        context.resources.warehouse.append((task.model.name, task.model.sql.statements))

    warehouse = dg.ResourceDefinition.hardcoded_resource(seen)
    job = build_job(
        fixture("handwritten_v4_sql.json"),
        name="by_run",
        run=run,
        required_resource_keys={"warehouse"},
        job_kwargs={"resource_defs": {"warehouse": warehouse}},
    )
    assert job.execute_in_process().success
    assert [name for name, _ in seen][0] == "events"
    assert dict(seen)["events"][0] == "DELETE FROM events WHERE dt IN ('2026-06-20')"
    assert len(seen) == 3


def test_the_warnings_are_logged_at_warning_level_when_the_op_runs():
    instance = dg.DagsterInstance.ephemeral()
    job = build_job(fixture("captured_v3_with_a_widening.json"), name="loud", command_template="true")
    result = job.execute_in_process(instance=instance)
    warned = [
        (e.step_key, e.user_message)
        for e in instance.all_logs(result.run_id)
        if e.level >= 30 and e.step_key is not None
    ]
    assert len(warned) == 1, warned
    assert warned[0][0] == "user_dim"
    assert "widened to a full refresh" in warned[0][1]


def test_a_model_named_like_a_python_keyword_still_builds():
    plan = plan_of({"name": "type"}, {"name": "class", "depends_on": ["type"]}, {"name": "input-x"})
    job = build_job(plan, name="reserved", command_template="true")
    assert upstream_of(job) == {"type_2": [], "class_2": ["type_2"], "input_x": []}
    assert job.execute_in_process().success


def test_job_kwargs_override_the_defaults():
    job = build_job(
        fixture("golden.json"),
        name="custom",
        command_template="true",
        job_kwargs={"tags": {"team": "data"}, "description": "mine"},
    )
    assert job.tags == {"team": "data"}
    assert job.description == "mine"


def test_an_airflow_macro_is_refused_before_dagster_sees_it():
    with pytest.raises(RefusedRequest, match="has no meaning here"):
        build_job(fixture("golden.json"), name="macro", command_template="dbt run -s {{ model }} --vars '{{ ds }}'")


# ── asset materializations and recorded runs ───────────────────────────────────


def materialized(result):
    """(asset key, partition, metadata) for each materialization the run reported."""
    out = []
    for event in result.all_events:
        if event.event_type_value == "ASSET_MATERIALIZATION":
            m = event.event_specific_data.materialization
            out.append((m.asset_key.to_user_string(), m.partition, {k: v.value for k, v in m.metadata.items()}))
    return sorted(out, key=lambda x: (x[0], x[1] or ""))


def test_a_run_materializes_each_model_it_rebuilt_under_the_prefix():
    job = build_job(
        fixture("captured_v3_with_a_widening.json"),
        name="assets",
        command_template="true",
        asset_key_prefix=["warehouse"],
    )
    result = job.execute_in_process()
    assert result.success
    seen = materialized(result)
    assert [(key, partition) for key, partition, _ in seen] == [
        ("warehouse/daily_rollup", "2026-06-20"),
        ("warehouse/events", "2026-06-20"),
        ("warehouse/user_dim", None),
    ]
    for _, _, meta in seen:
        assert meta["freshet/seconds"] >= 0
        assert meta["freshet/reason"] and meta["freshet/unit"]


def test_with_links_each_materialization_and_description_links_the_plan():
    job = build_job(
        fixture("captured_v3_with_a_widening.json"),
        name="linked",
        command_template="true",
        asset_key_prefix=["warehouse"],
        links={"url": "https://review.example.com/#/plans/p7",
               "model_url": "https://review.example.com/#/plans/p7/{model}"},
    )
    assert "[The plan](<https://review.example.com/#/plans/p7>)" in job.description
    result = job.execute_in_process()
    assert result.success
    by_key = {(key, partition): meta for key, partition, meta in materialized(result)}
    assert by_key[("warehouse/user_dim", None)]["freshet/plan"] == "https://review.example.com/#/plans/p7/user_dim"
    events = [m for m in result.all_events if m.event_type_value == "ASSET_MATERIALIZATION"]
    assert all(isinstance(e.event_specific_data.materialization.metadata["freshet/plan"], dg.UrlMetadataValue)
               for e in events), "a link Dagster shows as one"


def test_without_a_prefix_a_run_materializes_nothing():
    result = build_job(fixture("captured_v2_fan_in.json"), name="plain", command_template="true").execute_in_process()
    assert result.success and materialized(result) == []


def test_a_run_records_what_each_rebuild_took_and_a_failed_one_records_nothing(tmp_path):
    costs = tmp_path / "costs.json"
    plan = plan_of({"name": "ok"}, {"name": "slow"}, {"name": "broken", "depends_on": []})
    job = build_job(
        plan,
        name="recorded",
        command_template="case {{ model }} in broken) exit 3;; slow) sleep 0.2;; esac",
        record_costs=costs,
    )
    # The three ops are independent, so the in-process executor runs `ok` and `slow`
    # to completion though `broken` fails: the record holds exactly the two rebuilds.
    result = job.execute_in_process(raise_on_error=False)
    assert not result.success
    record = json.loads(costs.read_text())
    assert record["unit"] == "seconds"
    assert sorted(record["models"]) == ["ok", "slow"], "a failed rebuild is not a cost"
    assert record["models"]["slow"]["full"][0] >= 0.2


def test_a_costs_file_in_another_unit_is_refused_when_the_job_is_built(tmp_path):
    from freshet_dagster import CostsRefused

    costs = tmp_path / "costs.json"
    costs.write_text('{"unit": "credits", "models": {}}')
    with pytest.raises(CostsRefused, match="not 'seconds'"):
        build_job(plan_of({"name": "m"}), name="refused", command_template="true", record_costs=costs)
