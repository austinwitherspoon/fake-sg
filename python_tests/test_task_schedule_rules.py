"""Replay the captured Task scheduling rules against fake-sg.

``capture_task_schedule_rules`` runs named scenarios covering how split Tasks
are checked and resized, which changes move the Tasks that follow, how
calendars and assignees lay Tasks out again, what each fault says, and which
events the steps log. This test runs the same scenarios on the bundled empty
site and compares every step with what the real server did.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import pytest
from shotgun_api3 import Fault

from scripts.capture_shotgun_queries import capture_task_schedule_rules, march, schedule_rule_scenarios, schedule_segments
from vanilla_site import admin_site, events_after, latest_event

SCENARIOS = list(schedule_rule_scenarios())


def by_scenario(steps: list[dict[str, Any]]) -> dict[str, list[dict[str, Any]]]:
    """Group recorded steps by the scenario named in their labels."""
    grouped: dict[str, list[dict[str, Any]]] = {}
    for step in steps:
        grouped.setdefault(step["label"].split(": ")[0].rsplit(" ", 1)[0], []).append(step)
    return grouped


@pytest.fixture(scope="module")
def replayed() -> Iterator[dict[str, list[dict[str, Any]]]]:
    """Run every scenario once on an in-memory server."""
    with admin_site() as site:
        yield by_scenario(capture_task_schedule_rules(site.client, []))


@pytest.mark.parametrize("name", SCENARIOS)
def test_schedule_rule_reference_cases(snapshot, replayed, name):
    """Match every captured step of one scenario."""
    expected = by_scenario(snapshot["task_schedule_rules"])[name]
    actual = replayed[name]
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        for part in ("outcome", "message", "result", "tasks", "events"):
            assert observed.get(part) == reference.get(part), (reference["label"], part)


def test_dependency_needing_a_working_day_that_never_comes():
    """Refuse a link the real server would search forever to place, and change nothing."""
    with admin_site() as site:
        client = site.client
        for weekday in range(7):
            client.create("WorkDayRule", {
                "user": site.user, "day_of_week": weekday, "working": False, "precedence": 1,
            })
        first = client.create("Task", {
            "project": site.project, "content": "first", "start_date": "2030-03-04", "duration": 480,
        })
        second = client.create("Task", {
            "project": site.project, "content": "second", "start_date": "2030-03-04", "duration": 480,
            "task_assignees": [site.user],
        })
        with pytest.raises(Fault, match="outside the supported date range"):
            client.create("TaskDependency", {"task": second, "dependent_task": first})
        assert client.find("TaskDependency", [["task", "is", second]]) == []



def scheduled(client: Any, tasks: list[dict[str, Any]], retired: bool = False) -> list[list[Any]]:
    """Return the start and due dates of the Tasks that are active, or those that are retired."""
    rows = client.find(
        "Task", [["id", "in", [task["id"] for task in tasks]]], ["start_date", "due_date"], retired_only=retired,
    )
    return [[row["start_date"], row["due_date"]] for row in sorted(rows, key=lambda row: row["id"])]


@pytest.mark.parametrize("parent", ["Shot", "TaskTemplate"])
def test_deleting_a_parent_takes_people_off_its_tasks(parent):
    """Lay the Tasks of a deleted record out without their people, moving followers but logging only outside ones."""
    with admin_site() as site:
        client = site.client
        client.work_schedule_update(march(5), False, "synthetic", user=site.user)
        if parent == "Shot":
            owner = client.create("Shot", {"project": site.project, "code": "s"})
            owned: dict[str, Any] = {"project": site.project, "entity": owner}
        else:
            owner = client.create("TaskTemplate", {"code": "t", "entity_type": "Shot"})
            owned = {"task_template": owner}
        first = client.create("Task", {
            **owned, "content": "first", "start_date": march(4), "due_date": march(6), "task_assignees": [site.user],
        })
        inside = client.create("Task", {**owned, "content": "inside", "duration": 960, "upstream_tasks": [first]})
        outside = client.create("Task", {
            "project": site.project, "content": "outside", "duration": 480, "upstream_tasks": [first],
        })
        assert scheduled(client, [first, inside, outside]) == [
            [march(4), march(6)], [march(7), march(8)], [march(7), march(7)],
        ]
        before = latest_event(client)
        assert client.delete(owner["type"], owner["id"])
        assert scheduled(client, [first, inside], retired=True) == [[march(4), march(5)], [march(6), march(7)]]
        assert scheduled(client, [outside]) == [[march(6), march(6)]]
        moved = {event["entity"]["id"] for event in events_after(client, before) if event["attribute_name"] == "due_date"}
        assert moved == {outside["id"]}
        client.revive(owner["type"], owner["id"])
        assert scheduled(client, [first, inside]) == [[march(4), march(5)], [march(6), march(7)]]


def test_deleting_a_parent_that_breaks_a_split():
    """Refuse to delete a Shot when a split Task's segments would touch without its people."""
    with admin_site() as site:
        client = site.client
        client.work_schedule_update(march(9), True, "synthetic", user=site.user)
        shot = client.create("Shot", {"project": site.project, "code": "s"})
        task = client.create("Task", {
            "project": site.project, "entity": shot, "content": "t", "task_assignees": [site.user],
            "splits": schedule_segments((9, 9), (11, 12)),
        })
        with pytest.raises(Fault, match=rf"Delete failed for \[Shot with id={shot['id']}\]: The start date in split segment 2"):
            client.delete("Shot", shot["id"])
        assert scheduled(client, [task]) == [[march(9), march(12)]]
