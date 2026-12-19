"""Replay the captured TaskTemplate application cases against fake-sg.

``capture_task_template_mutations`` records how setting an entity's
``task_template`` creates the template's Tasks on it (copied fields, custom
fields, schedules, notes, thumbnails, and dependencies), how setting it again
after a change refreshes those copies, switching templates, applying over
existing Tasks, batch writes, faults, and the event log of an application.
These tests run the same capture on a fresh fake-sg server through JSON-RPC
and REST and compare every step with the reference captures, then check a few
behaviors the capture leaves implicit.
"""

from __future__ import annotations

import fake_sg
import pytest
from shotgun_api3 import Fault

from scripts.capture_shotgun_queries import capture_task_template_mutations
from scripts.shotgun_rest_client import RestShotgun


def comparable(step: dict) -> dict:
    """Keep a step's outcome and, for REST faults, the response status and error code."""
    kept = {key: step[key] for key in ("label", "outcome", "result", "message") if key in step}
    if step["outcome"] == "error" and step.get("rest_exchanges"):
        error = step["rest_exchanges"][-1]["response"]["body"]["errors"][0]
        kept["rest_error"] = (error["status"], error["code"], error["source"], error["detail"])
    return kept


def assert_steps_match(actual: list[dict], expected: list[dict]) -> None:
    """Compare captured steps one by one, naming the first that differs."""
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert comparable(observed) == comparable(reference), reference["label"]


def test_task_template_reference_cases(snapshot):
    """Match every captured JSON-RPC TaskTemplate step on the bundled empty site."""
    with fake_sg.start_server(in_memory=True) as server:
        actual = capture_task_template_mutations(server.sg(), [])
    assert_steps_match(actual, snapshot["task_template_mutations"])


def test_task_template_rest_reference_cases(rest_snapshot):
    """Match every captured REST TaskTemplate step, including fault titles and codes."""
    with fake_sg.start_server(in_memory=True) as server:
        client = RestShotgun(server.url, login="fake-sg", password="fake-sg")
        actual = capture_task_template_mutations(client, [], setup_client=server.sg())
    assert_steps_match(actual, rest_snapshot["task_template_mutations"])


@pytest.fixture
def sg():
    """Start an empty site with a Project and return its JSON-RPC client."""
    with fake_sg.start_server(in_memory=True) as server:
        client = server.sg()
        client.project = client.create("Project", {"name": "templates"})
        yield client


def test_template_tasks_are_read_in_id_order_and_copied_once(sg):
    """Copy each active template Task once, in template order, ignoring other templates."""
    template = sg.create("TaskTemplate", {"code": "ordered"})
    other = sg.create("TaskTemplate", {"code": "other"})
    sources = [sg.create("Task", {"task_template": template, "content": name}) for name in "cab"]
    sg.create("Task", {"task_template": other, "content": "elsewhere"})
    shot = sg.create("Shot", {"project": sg.project, "code": "ordered", "task_template": template})
    copies = sg.find("Task", [["entity", "is", shot]], ["content", "template_task"],
                     order=[{"field_name": "id", "direction": "asc"}])
    assert [copy["content"] for copy in copies] == ["c", "a", "b"]
    assert [copy["template_task"]["id"] for copy in copies] == [source["id"] for source in sources]
    sg.update("Shot", shot["id"], {"task_template": other})
    sg.update("Shot", shot["id"], {"task_template": template})
    assert len(sg.find("Task", [["entity", "is", shot]])) == 4


def test_step_identifiers_and_short_name_default(sg):
    """Name Steps like the reference so Task step links carry a name.

    A Step without a code gets ``New Step <id>``, its code is copied into
    ``cached_display_name`` (the name links show), ``short_name`` defaults to
    ``stp``, and neither may be set empty.
    """
    unnamed = sg.create("Step", {"entity_type": "Shot"}, ["code", "short_name", "cached_display_name"])
    assert unnamed["code"] == unnamed["cached_display_name"] == f"New Step {unnamed['id']}"
    assert unnamed["short_name"] == "stp"
    step = sg.create("Step", {"entity_type": "Shot", "code": "anim", "short_name": "an"})
    task = sg.create("Task", {"project": sg.project, "content": "t", "step": step}, ["step"])
    assert task["step"]["name"] == "anim"
    for value in (None, "", "  "):
        with pytest.raises(Fault, match=r"Update failed for \[Step.code\]: Cannot set identifier field to empty\. \(Step\)"):
            sg.update("Step", step["id"], {"code": value})
        with pytest.raises(Fault, match=r"Update failed for \[Step.short_name\]: Cannot set short_name field to empty\. \(Step\)"):
            sg.update("Step", step["id"], {"short_name": value})
        with pytest.raises(Fault, match=r"Create failed for \[Step\]: Cannot set short_name field to empty\. \(Step\)"):
            sg.create("Step", {"entity_type": "Shot", "code": "z", "short_name": value})
