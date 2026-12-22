"""``freshet_plan.notebook``: a plan as a table Jupyter shows, and as rows a DataFrame takes."""

import json
from pathlib import Path

import pytest

from freshet_plan import Plan, PlanFailure, PlanModel, parse_plan
from freshet_plan.notebook import COLUMNS, html, rows

FIXTURES = Path(__file__).parent / "fixtures"


def fixture(name):
    return parse_plan((FIXTURES / name).read_text())


def test_rows_are_the_plan_in_order_as_plain_data():
    plan = fixture("captured_from_planner_cli.json")
    assert plan.rows() == rows(plan) == [
        {
            "model": "stg_orders",
            "reason": "directly_changed",
            "because_of": None,
            "via_columns": [],
            "changed_columns": [],  # a v1 producer predates the field
            "owed": False,
            "unit": "full_model",
            "partitions": None,
            "depends_on": None,
            "writes": None,
            "widened": False,
        },
        {
            "model": "mart_revenue",
            "reason": "downstream",
            "because_of": "stg_orders",
            "via_columns": ["amount", "order_id"],
            "changed_columns": [],
            "owed": False,
            "unit": "full_model",
            "partitions": None,
            "depends_on": None,
            "writes": None,
            "widened": False,
        },
    ]
    # Every row has every key, in COLUMNS' order, and survives JSON.
    assert all(tuple(r) == COLUMNS for r in plan.rows())
    assert json.loads(json.dumps(plan.rows())) == plan.rows()


def test_rows_carry_partitions_edges_and_writes():
    by_name = {r["model"]: r for r in fixture("captured_v3_with_a_widening.json").rows()}
    events = by_name["events"]
    assert events["unit"] == "partitions"
    assert events["partitions"] == ["2026-06-20"]
    assert events["depends_on"] == []  # a v2+ root: waits for nothing, not "unknown"
    assert events["writes"] == "insert_overwrite"
    assert events["widened"] is False
    assert by_name["daily_rollup"]["depends_on"] == ["events"]
    assert any(r["widened"] for r in by_name.values())


def test_a_dataframe_takes_the_rows():
    pd = pytest.importorskip("pandas")
    df = pd.DataFrame(fixture("captured_from_planner_cli.json").rows())
    assert list(df.columns) == list(COLUMNS)
    assert df.loc[df.because_of == "stg_orders", "model"].tolist() == ["mart_revenue"]


def test_the_table_says_why_how_much_and_what_each_model_waits_for():
    plan = fixture("captured_v3_with_a_widening.json")
    out = plan._repr_html_()
    assert out == html(plan)
    assert out.startswith('<div class="freshet-plan">') and out.endswith("</div>")
    assert f"<strong>{len(plan.models)} models to rebuild</strong>" in out
    assert "<th>why</th>" in out and "<th>waits for</th>" in out
    assert "<td><code>events</code></td><td>directly changed</td><td>1 partition</td>" in out
    assert "downstream of <code>events</code> via <code>dt</code>" in out
    assert "<code>insert_overwrite</code> over 1 partition on <code>dt</code>" in out
    assert "<td>nothing</td>" in out  # events waits for nothing
    # The widening is said under the table, in explain's words.
    assert "was widened to a full refresh of the whole relation" in out


def test_an_owed_replan_says_what_it_owes_and_every_column_it_moves():
    # Contract v11, captured from `freshet plan --json` after `freshet restate --state`
    # whose run died: the chain the restatement planned, each model marked owed.
    plan = fixture("captured_v11_owed_replan.json")
    by_name = {r["model"]: r for r in plan.rows()}
    assert by_name["events"]["owed"] is True and by_name["rolling"]["owed"] is True
    assert by_name["rolling"]["because_of"] == "events"
    assert by_name["rolling"]["changed_columns"] == ["dt", "n"]
    out = plan._repr_html_()
    assert "<td>directly changed; owed: an unsettled restatement</td>" in out
    assert "downstream of <code>events</code> via <code>dt</code>, <code>n</code>; owed: an unsettled restatement" in out


def test_a_cold_plan_and_its_warnings_are_said():
    out = fixture("captured_v8_warned_plan.json")._repr_html_()
    assert "cold: no committed state to compare with, so every model rebuilds" in out
    assert "<li>model <code>daily</code> reads <code>eventz</code>" in out
    assert "did you mean <code>events</code>?" in out


def test_names_and_messages_are_escaped():
    plan = Plan(
        models=(PlanModel(name="<img src=x onerror=alert(1)>", because_of='a"b', via_columns=("<c>",)),),
    )
    out = plan._repr_html_()
    assert "<img" not in out
    assert "&lt;img src=x onerror=alert(1)&gt;" in out
    assert "a&quot;b" in out and "&lt;c&gt;" in out


def test_a_refusal_and_an_empty_plan():
    refused = Plan(error=PlanFailure(code="undeclared_table", message="model `x` reads `y` <z>"))
    out = refused._repr_html_()
    assert "The planner refused the request" in out
    assert "<code>undeclared_table</code>" in out
    assert "model <code>x</code> reads <code>y</code> &lt;z&gt;" in out
    assert refused.rows() == []
    empty = Plan()
    assert "<strong>Nothing to rebuild</strong>" in empty._repr_html_()
    assert "<table>" not in empty._repr_html_()
    assert empty.rows() == []
