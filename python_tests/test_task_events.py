"""Check details of the events Task writes log that the captured scenarios leave out.

They cover the name an event uses while its record is renamed, the length of a
day in event text, and the marks on the events of a TaskTemplate's own Tasks. Every expected value was observed on the reference server.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import pytest

from scripts.capture_shotgun_queries import march, set_site_preference
from vanilla_site import admin_site, events_after, latest_event, link


@pytest.fixture
def site() -> Iterator[Any]:
    """Start the bundled site with an administrator."""
    with admin_site() as opened:
        yield opened


def changes(site: Any, record: dict[str, Any], write: Any) -> list[dict[str, Any]]:
    """Run a write and return the events it logs on one record."""
    before = latest_event(site.client)
    write()
    return [event for event in events_after(site.client, before) if event["entity"] and link(event["entity"]) == link(record)]


def test_events_before_a_rename_use_the_old_name(site):
    """Name a record in each event as it was called when that field was set."""
    task = site.client.create("Task", {"project": site.project, "content": "old"})
    events = changes(site, task, lambda: site.client.update("Task", task["id"], {
        "sg_description": "first", "content": "new", "sg_status_list": "ip",
    }))
    texts = {event["attribute_name"]: event["description"] for event in events}
    assert texts["sg_description"].endswith("on Task old")
    assert texts["content"].endswith("on Task new")
    assert texts["sg_status_list"].endswith("on Task new")


def test_event_text_uses_the_sites_day_length(site):
    """Describe a duration in days of the site's ``hours_per_day``."""
    set_site_preference(site.client, "hours_per_day", 10)
    task = site.client.create("Task", {"project": site.project, "content": "t", "start_date": march(4), "duration": 600})
    events = changes(site, task, lambda: site.client.update("Task", task["id"], {"duration": 1200}))
    text = next(event["description"] for event in events if event["attribute_name"] == "duration")
    assert '"1 day" to "2 days"' in text


def test_events_of_template_tasks_are_marked(site):
    """Mark changes to a TaskTemplate's own Task as a draft's and a template's, but not those to its copies."""
    template = site.client.create("TaskTemplate", {"code": "template", "entity_type": "Shot"})
    original = site.client.create("Task", {"content": "copied", "task_template": template})
    shot = site.client.create("Shot", {"project": site.project, "code": "s", "task_template": template})
    copy = site.client.find_one("Task", [["entity", "is", shot]])
    for task, mark in ((original, True), (copy, None)):
        events = changes(site, task, lambda: site.client.update("Task", task["id"], {"sg_description": "x"}))
        assert [(event["meta"].get("draft"), event["meta"].get("template")) for event in events] == [(mark, mark)]
