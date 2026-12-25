"""Check how Phase dates, results, and events follow the order of the fields sent.

Phases exist only while the Project Timeline preference is on. Expected results
were recorded on a real site.
"""

from urllib.parse import urlencode
from urllib.request import Request

import pytest
from shotgun_api3 import ShotgunError

from vanilla_site import admin_site, events_after, latest_event, link
from web_session import web_open

DATES = ["start_date", "end_date", "milestone"]


@pytest.fixture(scope="module")
def site():
    """Share a site with Phases turned on."""
    with admin_site() as site:
        preferences = urlencode({"pref_type": "site", "project_timeline_app_active": "yes"}).encode()
        web_open(Request(f"{site.server.url}/preferences/update_prefs", preferences), site.client).close()
        yield site


def create(site, **fields):
    """Create a Phase from fields in the given order and return its stored dates."""
    phase = site.client.create("Phase", {"project": site.project, "code": "phase", **fields})
    return phase["id"], stored(site, phase["id"])


def stored(site, phase_id):
    """Return a Phase's stored start and end dates."""
    phase = site.client.find_one("Phase", [["id", "is", phase_id]], DATES)
    return phase["start_date"], phase["end_date"]


def changes(site, action):
    """Return the field, old value, and new value of each change a request logs."""
    start = latest_event(site.client)
    action()
    return [
        (event["attribute_name"], event["meta"]["old_value"], event["meta"]["new_value"])
        for event in events_after(site.client, start)
        if event["event_type"] == "Shotgun_Phase_Change" and event["attribute_name"] in DATES
    ]


def test_milestone_creates_follow_field_order(site):
    """Let the last date set on a milestone win, and need an end date before it."""
    early, late = "2026-01-02", "2026-01-05"
    assert create(site, end_date=late, milestone=True, start_date=early)[1] == (early, early)
    assert create(site, start_date=early, end_date=late, milestone=True)[1] == (late, late)
    assert create(site, milestone=True, start_date=early)[1] == (early, early)
    assert create(site, start_date=early, end_date=late)[1] == (early, late)
    for fields, problem in (
        ({"start_date": early, "milestone": True}, "end_date is required."),
        ({"end_date": early}, "start_date is required."),
        ({"start_date": late, "end_date": early}, "start_date must be before end_date."),
    ):
        with pytest.raises(ShotgunError, match=f"Invalid properties for new Phase: {problem}"):
            create(site, **fields)


def test_updates_return_the_dates_sent(site):
    """Return the dates sent, store the dragged ones, and log each step."""
    client = site.client
    phase_id, _ = create(site, start_date="2026-01-05", end_date="2026-01-10")
    results = []
    sent = {"start_date": "2026-01-20", "end_date": "2026-01-02"}
    logged = changes(site, lambda: results.append(client.update("Phase", phase_id, sent)))
    assert {field: results[0][field] for field in sent} == sent
    assert stored(site, phase_id) == ("2026-01-02", "2026-01-02")
    assert logged == [
        ("start_date", "2026-01-05", "2026-01-20"), ("end_date", "2026-01-10", "2026-01-20"),
        ("end_date", "2026-01-20", "2026-01-02"), ("start_date", "2026-01-20", "2026-01-02"),
    ]


def test_milestone_events(site):
    """Log a milestone's other date before the date that was sent."""
    client, day = site.client, "2026-01-02"
    ids = []
    assert changes(site, lambda: ids.append(create(site, milestone=True, start_date=day)[0])) == [
        ("milestone", None, True), ("end_date", None, day), ("start_date", None, day),
    ]
    assert changes(site, lambda: client.update("Phase", ids[0], {"start_date": "2026-01-03"})) == [
        ("end_date", day, "2026-01-03"), ("start_date", day, "2026-01-03"),
    ]


def test_removed_phases_keep_their_names_in_events(site):
    """Name the Phases a Project lets go of, then destroy them."""
    client = site.client
    project = link(client.create("Project", {"name": "Phased"}))
    dates = {"start_date": "2026-01-05", "end_date": "2026-01-10"}
    phases = [client.create("Phase", {"project": project, "code": code, **dates}) for code in ("m3", "m2")]
    start = latest_event(client)
    client.update("Project", project["id"], {"phases": []})
    events = events_after(client, start, ("project",))
    assert [event["description"] for event in events] == [
        'Fake Admin changed "Phases" on Project Phased: removed m2, m3, ',
        'Fake Admin changed "Project" on m3: removed "Phased".', 'Fake Admin changed "Project" on m2: removed "Phased".',
    ]
    assert [removed["name"] for removed in events[0]["meta"]["removed"]] == ["m3", "m2"]
    assert all(link(event["project"]) == project for event in events[1:])
    assert client.find("Phase", [["id", "in", [phase["id"] for phase in phases]]]) == []
