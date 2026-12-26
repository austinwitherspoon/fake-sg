"""Check how REST writes schedule Tasks, which differs from JSON-RPC.

REST sets a Task's schedule fields one at a time in the request's order, takes
numbers and checkboxes as text, and can wrap links with the mode to apply them
with. A batch converts text like Ruby instead of refusing it. Every expected
answer was observed on the reference server.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import pytest

from scripts.capture_shotgun_queries import march, schedule_segments
from scripts.shotgun_rest_client import RestShotgun
from vanilla_site import admin_site

SCHEDULE = ("start_date", "due_date", "duration", "pinned")
FIRST = {"start_date": march(4), "due_date": march(5)}


@pytest.fixture(scope="module")
def site() -> Iterator[Any]:
    """Start the bundled site and add a REST client for its administrator."""
    with admin_site() as opened:
        opened.rest = RestShotgun(opened.server.url, login=opened.client.config.user_login, password="not-checked")
        yield opened


def make(site: Any, **fields: Any) -> dict[str, Any]:
    """Create a Task over JSON-RPC and return its link."""
    task = site.client.create("Task", {"project": site.project, "content": "t", **fields})
    return {"type": "Task", "id": task["id"]}


def schedule(site: Any, task: dict[str, Any]) -> list[Any]:
    """Return a Task's start, due date, duration, and pin."""
    row = site.client.find_one("Task", [["id", "is", task["id"]]], list(SCHEDULE))
    return [row[field] for field in SCHEDULE]


def send(site: Any, method: str, path: str, body: Any) -> tuple[int, Any]:
    """Send a REST request; return its status with its data, or its first error's explanation."""
    response = site.rest.raw(method, path, json_body=body)
    answer = response.json()
    if "errors" not in answer:
        return response.status, answer["data"]
    error = answer["errors"][0]
    return response.status, error.get("detail") or error["title"]


UPDATES = {
    "duration then due date": {"duration": 480, "due_date": march(8)},
    "due date then duration": {"due_date": march(8), "duration": 480},
    "start, due date, then duration": {"start_date": march(6), "due_date": march(12), "duration": 480},
    "text for a duration": {"duration": "1440"},
    "text for a checkbox": {"milestone": "true"},
}
UPDATED = {
    "duration then due date": [200, march(4), march(8), 2400, False],
    "due date then duration": [200, march(4), march(4), 480, False],
    "start, due date, then duration": [200, march(6), march(6), 480, False],
    "text for a duration": [200, march(4), march(6), 1440, False],
    "text for a checkbox": [200, march(5), march(5), 0, False],
}


@pytest.mark.parametrize("name", UPDATES)
def test_update_sets_fields_in_order(site, name):
    """Apply each schedule field of an update to what the earlier ones left."""
    task = make(site, **FIRST)
    status, _ = send(site, "PUT", f"entity/tasks/{task['id']}", UPDATES[name])
    assert [status, *schedule(site, task)] == UPDATED[name]


REFUSED = {
    "words for a duration": {"duration": "long"},
    "words for a checkbox": {"milestone": "yes"},
    "an unknown link mode": {"task_assignees": {"multi_entity_update_mode": "swap", "value": []}},
}
FAULTS = {
    "words for a duration": (400, "Invalid data for 'duration' data type"),
    "words for a checkbox": (400, "Invalid data for 'checkbox' data type"),
    "an unknown link mode": (
        400,
        "API update() invalid/missing string 'multi_entity_update_mode':\n"
        '{"multi_entity_update_mode" => "swap", "value" => []}',
    ),
}


@pytest.mark.parametrize("name", REFUSED)
def test_update_refuses_other_text(site, name):
    """Refuse text that isn't a number, a checkbox value, or a link mode, and change nothing."""
    task = make(site, **FIRST)
    before = schedule(site, task)
    assert send(site, "PUT", f"entity/tasks/{task['id']}", REFUSED[name]) == FAULTS[name]
    assert schedule(site, task) == before


MODES = [
    [200, march(6), march(6), 480, False],
    [200, march(12), march(12), 480, False],
    [200, march(6), march(6), 480, False],
    [200, march(6), march(6), 480, False],
]


def test_update_link_modes(site):
    """Add and remove upstream Tasks with REST's link modes, moving the Task each time."""
    first, later, task = make(site, **FIRST), make(site, start_date=march(11), duration=480), make(site, duration=480)
    seen = []
    for mode, links in (("set", [first]), ("add", [later]), ("remove", [later]), ("set", [])):
        status, _ = send(site, "PUT", f"entity/tasks/{task['id']}", {
            "upstream_tasks": {"multi_entity_update_mode": mode, "value": links},
        })
        seen.append([status, *schedule(site, task)])
    assert seen == MODES


CREATES = {
    "dates before a link": lambda up: {"start_date": march(4), "duration": 960, "upstream_tasks": [up]},
    "a link before dates": lambda up: {"upstream_tasks": [up], "start_date": march(4), "duration": 960},
    "unpinned after a start": lambda up: {"upstream_tasks": [up], "start_date": march(12), "duration": 480, "pinned": False},
    "splits then a due date": lambda up: {"splits": schedule_segments((4, 5), (7, 8)), "due_date": march(12)},
}
CREATED = {
    "dates before a link": [201, march(4), march(5), 960, False],
    "a link before dates": [201, march(4), march(5), 960, True],
    "unpinned after a start": [201, march(6), march(6), 480, False],
    "splits then a due date": [201, march(4), march(12), 2880, False],
}


@pytest.mark.parametrize("name", CREATES)
def test_create_sets_fields_in_order(site, name):
    """Schedule a new Task from its links and dates in the request's order."""
    body = {"project": site.project, "content": "t", **CREATES[name](make(site, **FIRST))}
    status, created = send(site, "POST", "entity/tasks", body)
    assert [status, *schedule(site, {"type": "Task", "id": created["id"]})] == CREATED[name]


BATCHED = [
    [200, None, march(4), march(5), 960, False],
    [200, None, march(4), march(4), 1, False],
    [200, None, march(4), march(5), 960, False],
    [200, None, march(4), march(5), 960, False],
    [400, "Update failed for [Task.duration]: Value is not legal.", march(4), march(5), 960, False],
]


def test_batch_converts_text_like_ruby(site):
    """Keep a number's leading digits, and set only a milestone's flag when it is spelled as text."""
    seen = []
    for fields in ({"duration": "960"}, {"duration": "1e3"}, {"milestone": "yes"}, {"milestone": "true"}, {"duration": "long"}):
        task = make(site, **FIRST)
        status, answer = send(site, "POST", "entity/_batch", {"requests": [
            {"request_type": "update", "entity": "Task", "record_id": task["id"], "data": fields},
        ]})
        seen.append([status, answer if status >= 400 else None, *schedule(site, task)])
    assert seen == BATCHED


@pytest.mark.parametrize(("value", "checked"), [
    ("true", True), ("TRUE", True), ("True", False), ("t", True), ("T", True), ("1", True), (1, True), ("on", True),
    ("ON", True), ("yes", False), ("y", False), ("0", False), (0, False), (2, False), (" true", False), (1.5, False),
])
def test_batch_checkbox_spellings(site, value, checked):
    """Read exactly the spellings of true that the reference does."""
    task = make(site)
    status, _ = send(site, "POST", "entity/_batch", {"requests": [
        {"request_type": "update", "entity": "Task", "record_id": task["id"], "data": {"implicit": value}},
    ]})
    assert (status, site.client.find_one("Task", [["id", "is", task["id"]]], ["implicit"])["implicit"]) == (200, checked)


SEGMENTS = schedule_segments((4, 5), (7, 8))


@pytest.mark.parametrize(("edit", "dates", "splits"), [
    ({"duration": 480}, [march(4), march(8), 1920], SEGMENTS),
    ({"splits": None}, [march(4), march(8), 1920], SEGMENTS),
    ({"start_date": march(12)}, [march(12), march(12), 0], SEGMENTS),
    ({"due_date": march(12)}, [march(12), march(12), 0], SEGMENTS),
    ({"milestone": True}, [march(8), march(8), 0], None),
    ({"milestone": False}, [march(4), march(8), 1920], SEGMENTS),
])
def test_editing_a_milestone_that_kept_its_dates(site, edit, dates, splits):
    """Collapse such a milestone's dates only for a new date or another ``milestone: true``."""
    task = make(site, splits=SEGMENTS)
    send(site, "POST", "entity/_batch", {"requests": [
        {"request_type": "update", "entity": "Task", "record_id": task["id"], "data": {"milestone": "true"}},
    ]})
    site.client.update("Task", task["id"], edit)
    row = site.client.find_one("Task", [["id", "is", task["id"]]], [*SCHEDULE, "splits"])
    assert ([row[field] for field in SCHEDULE[:3]], row["splits"]) == (dates, splits)


def test_duration_of_a_milestone_without_one(site):
    """Refuse a duration for a milestone whose flag was set before it had any."""
    status, message = send(site, "POST", "entity/_batch", {"requests": [
        {"request_type": "create", "entity": "Task", "data": {
            "project": site.project, "content": "t", "milestone": "true", "duration": 960,
        }},
    ]})
    assert (status, message) == (
        400, "Invalid field value, update failed [5 - Update failed for [Task.duration]: Value is not legal.]",
    )
