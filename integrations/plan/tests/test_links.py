"""``freshet_plan.links``: what a runner links each task to, read from ``freshet submit --links``."""

import json

import pytest

from freshet_plan.links import LinkRefused, PlanLinks, is_link, markdown_link

PLAN = "https://review.example.com/#/plans/p7"
MODEL = "https://review.example.com/#/plans/p7/{model}"


def test_a_model_links_to_its_place_in_the_plan_else_to_the_plan(tmp_path):
    path = tmp_path / "links.json"
    path.write_text(json.dumps({"url": PLAN, "model_url": MODEL}))
    links = PlanLinks.read(path)
    assert links == PlanLinks(url=PLAN, model_url=MODEL)
    assert bool(links)
    # The name goes in percent-encoded: a dotted, schema-qualified name, or one
    # with a slash, stays one segment.
    assert links.model("analytics.stg orders/x") == "https://review.example.com/#/plans/p7/analytics.stg%20orders%2Fx"

    only_plan = PlanLinks.read({"url": PLAN, "model_url": None, "run_id": "p7"})
    assert only_plan.model("stg") == PLAN


def test_a_file_of_nulls_links_nothing(tmp_path):
    path = tmp_path / "links.json"
    path.write_text('{"url": null, "model_url": null}\n')
    links = PlanLinks.read(path)
    assert not links
    assert links.model("stg") is None


def test_what_is_no_link_is_refused(tmp_path):
    with pytest.raises(LinkRefused, match="not an http"):
        PlanLinks(url="javascript:alert(1)")
    with pytest.raises(LinkRefused, match="no `{model}`"):
        PlanLinks(model_url=PLAN)
    bad = tmp_path / "bad.json"
    bad.write_text("not json")
    with pytest.raises(LinkRefused, match="not JSON"):
        PlanLinks.read(bad)
    bad.write_text("[]")
    with pytest.raises(LinkRefused, match="an object"):
        PlanLinks.read(bad)
    with pytest.raises(FileNotFoundError):
        PlanLinks.read(tmp_path / "missing.json")


@pytest.mark.parametrize("good", ["https://a.example/x", "HTTP://a.example", MODEL])
def test_a_link_is_an_http_url(good):
    assert is_link(good)


@pytest.mark.parametrize(
    "bad",
    ["", "https://", "ftp://a.example", "//a.example", "javascript:alert(1)", "https://a.example/ x",
     "https://a.example/\n", "https://a.example/<b>", 'https://a.example/"', "https://a.example/`", None, 7],
)
def test_what_would_end_a_link_early_is_no_link(bad):
    assert not is_link(bad)


def test_a_markdown_link_keeps_parentheses_inside_it():
    assert markdown_link("the plan", "https://a.example/p(1)") == "[the plan](<https://a.example/p(1)>)"
    with pytest.raises(LinkRefused):
        markdown_link("x", "https://a.example/<b>")
