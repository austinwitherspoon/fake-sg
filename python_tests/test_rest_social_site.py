"""Verify REST social, navigation, site, schedule, and specification routes."""

import sqlite3
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun

from python_tests.test_activity_navigation_export import add_event_log_support
from python_tests.test_standard_mutations import CALLER_LOGIN, build_database
from scripts.shotgun_rest_client import RestShotgun


@pytest.fixture
def rest_site(tmp_path: Path):
    """Start paired REST and JSON-RPC clients with local spec and preference metadata."""
    from fake_sg import start_server

    path = tmp_path / "rest-social-site.sqlite"
    build_database(path, skip=frozenset({"EventLogEntry"}))
    add_event_log_support(path)
    with sqlite3.connect(path) as database:
        database.executescript("""
            CREATE TABLE _fake_sg_site_preferences_data (key TEXT PRIMARY KEY, entry_json TEXT NOT NULL);
            INSERT INTO _fake_sg_site_preferences_data VALUES ('enable_export_csv_api',
                '{"default_value":"yes","value":"yes","options":["yes","no"],
                  "display_name":"Enable CSV export API","description":null}');
            CREATE TABLE _fake_sg_rest_metadata (
                path TEXT PRIMARY KEY, content_type TEXT NOT NULL,
                body TEXT NOT NULL, source_origin TEXT NOT NULL
            );
            INSERT INTO _fake_sg_rest_metadata VALUES
                ('spec.json', 'application/json',
                 '{"servers":[{"url":"https://source.example/api/v1.1"}]}',
                 'https://source.example'),
                ('spec.yaml', 'text/yaml',
                 'servers:\\n  - url: https://source.example/api/v1.1\\n',
                 'https://source.example');
        """)
    port = start_server(str(path), user_subscriptions=True).port
    base = f"http://127.0.0.1:{port}"
    setup = Shotgun(
        base, login=CALLER_LOGIN, password="not-checked", convert_datetimes_to_utc=False,
    )
    rest = RestShotgun(base, login=CALLER_LOGIN, password="not-checked")
    yield rest, setup, path
    rest.close()
    setup.close()


def test_rest_follow_unfollow_followers_and_following(rest_site):
    """Follow a synthetic Shot and check follower and filtered-following envelopes."""
    rest, setup, _path = rest_site
    project = setup.create("Project", {"name": "REST social project"})
    shot = setup.create("Shot", {"code": "REST_SOCIAL", "project": project})
    user = setup.find_one("HumanUser", [["login", "is", CALLER_LOGIN]], ["id"])
    entity = {"type": "Shot", "id": shot["id"]}
    follower = {"type": "HumanUser", "id": user["id"]}

    response = rest.raw(
        "POST",
        f"/entity/human_users/{user['id']}/follow",
        json_body={"entities": [{"entity": "Shot", "record_id": shot["id"]}]},
    )
    assert response.status == 204

    followers = rest.raw("GET", f"/entity/shots/{shot['id']}/followers").json()
    assert "links" not in followers
    assert followers["data"] == [{
        "type": "HumanUser",
        "id": user["id"],
        "attributes": {"name": "Synthetic Author"},
        "links": {"self": f"/api/v1.1/entity/human_users/{user['id']}"},
    }]
    following = rest.raw(
        "GET",
        f"/entity/human_users/{user['id']}/following",
        query=[("entity", "Shot"), ("project_id", str(project["id"]))],
    ).json()
    assert following["data"] == [entity]

    response = rest.raw(
        "PUT",
        f"/entity/shots/{shot['id']}/unfollow",
        json_body={"user_id": follower["id"]},
    )
    assert response.status == 204
    assert rest.raw("GET", f"/entity/shots/{shot['id']}/followers").json()["data"] == []


def test_rest_activity_thread_and_navigation_routes(rest_site):
    """Return shared activity/thread data and expand the hierarchy over HTTP."""
    rest, setup, _path = rest_site
    project = setup.create("Project", {"name": "REST activity project"})
    note = setup.create(
        "Note",
        {"project": project, "subject": "REST thread", "content": "thread body"},
    )

    activity = rest.raw(
        "GET",
        f"/entity/projects/{project['id']}/activity_stream",
        query=[("limit", "2"), ("entity_fields[Project]", "name")],
    )
    assert activity.status == 200
    activity_body = activity.json()
    assert activity_body["data"]["entity_type"] == "Project"
    assert "updates" in activity_body["data"]
    assert activity_body["links"]["self"].startswith(
        f"/api/v1.1/entity/projects/{project['id']}/activity_stream?max_id="
    )

    thread = rest.raw(
        "GET",
        f"/entity/notes/{note['id']}/thread_contents",
        query=[("entity_fields[Note]", "subject")],
    )
    assert thread.status == 200
    assert thread.json()["data"][0]["subject"] == "REST thread"

    hierarchy = rest.raw(
        "POST", "/hierarchy/_expand", json_body={"path": "/"},
    )
    assert hierarchy.status == 200
    assert any(
        child.get("ref", {}).get("value", {}).get("id") == project["id"]
        for child in hierarchy.json()["data"]["children"]
    )
    search = rest.raw(
        "POST",
        "/hierarchy/_search",
        json_body={
            "root_path": "/",
            "search_criteria": {"search_string": "REST activity"},
        },
    )
    assert search.status == 200
    assert any(hit["label"] == "REST activity project" for hit in search.json()["data"])
    invalid = rest.raw("POST", "/hierarchy/_expand", json_body={"path": "Project/not-a-path"})
    error = invalid.json()["errors"][0]
    assert invalid.status == 400
    assert error["code"] == 107
    assert error["source"] is None
    assert not error["title"].startswith("Uncaught exception!")


def test_rest_preferences_license_schedule_and_project_access(rest_site):
    """Match preference filtering, site faults, schedule validation, and access writes."""
    rest, setup, _path = rest_site
    project = setup.create("Project", {"name": "REST site project"})
    user = setup.find_one("HumanUser", [["login", "is", CALLER_LOGIN]], ["id"])

    unfiltered_response = rest.raw(
        "GET", "/preferences", headers={"Accept": "application/json"},
    )
    unfiltered = unfiltered_response.json()
    assert unfiltered_response.headers.get("Content-Type") == "application/json; charset=utf-8"
    assert "links" not in unfiltered
    head = rest.raw("HEAD", "/preferences", headers={"Accept": "application/json"})
    assert head.status == 200
    assert head.body == b""
    html = rest.raw("GET", "/preferences", headers={"Accept": "text/html"})
    assert html.headers.get("Content-Type") == "text/html; charset=utf-8"
    assert html.json() == unfiltered
    filtered = rest.raw("GET", "/preferences", query=[("prefs", "fake_sg_unknown_preference")]).json()
    assert filtered["data"] == {}
    assert filtered["links"]["self"].endswith(
        "/preferences?prefs=fake_sg_unknown_preference"
    )
    update = rest.raw("PUT", "/preferences/update", json_body={})
    assert update.status == 400
    assert update.json()["errors"][0]["code"] == 111

    license_response = rest.raw("GET", "/license_info")
    assert license_response.status == 401
    assert license_response.json()["errors"][0]["code"] == 110

    missing_schedule = rest.raw("GET", "/schedule/work_day_rules")
    assert missing_schedule.status == 400
    assert set(missing_schedule.json()["errors"][0]["source"]) == {"start_date", "end_date"}
    invalid_update = rest.raw("PUT", "/schedule/work_day_rules", json_body={})
    assert invalid_update.status == 400
    assert set(invalid_update.json()["errors"][0]["source"]) == {"date", "working"}
    schedule = rest.raw(
        "GET",
        "/schedule/work_day_rules",
        query=[("start_date", "2099-01-05"), ("end_date", "2099-01-06")],
    )
    assert schedule.status == 200
    assert schedule.json()["links"]["self"].endswith(
        "?start_date=2099-01-05&end_date=2099-01-06"
    )
    updated_schedule = rest.raw(
        "PUT",
        "/schedule/work_day_rules",
        json_body={
            "date": "2099-01-05",
            "working": False,
            "description": "REST test holiday",
            "recalculate_field": "duration",
        },
    )
    assert updated_schedule.status == 200
    assert updated_schedule.json()["data"]["working"] is False
    assert updated_schedule.json()["links"]["self"].endswith(
        "?start_date=2099-01-05&end_date=2099-01-05"
    )

    access = rest.raw(
        "PUT",
        f"/entity/projects/{project['id']}/_update_last_accessed",
        json_body={"user_id": user["id"]},
    )
    assert access.status == 200
    assert access.json()["data"] is True


def test_rest_spec_and_retired_page_export(rest_site):
    """Serve cloned OpenAPI specs with the request origin and the CSV 422 fault."""
    rest, setup, _path = rest_site
    json_spec = rest.raw("GET", "/spec.json")
    assert json_spec.status == 200
    assert json_spec.json()["servers"][0]["url"] == f"{rest.base_url}/api/v1.1"
    yaml_spec = rest.raw("GET", "/spec.yaml")
    assert yaml_spec.status == 200
    assert f"{rest.base_url}/api/v1.1" in yaml_spec.body.decode()

    project = setup.create("Project", {"name": "REST export project"})
    page = setup.create("Page", {"name": "REST retired export", "project": project, "entity_type": "Asset"})
    setup.delete("Page", page["id"])
    retired = rest.raw(
        "GET",
        f"/exports/page/{page['id']}.csv",
        headers={"Accept": "text/csv"},
    )
    assert retired.status == 422
    assert retired.headers.get("Content-Type") == "text/csv; charset=utf-8"
    assert retired.body.decode() == f"Trying to perform export for retired Page id={page['id']}"
    with sqlite3.connect(_path) as database:
        database.execute("DROP TABLE _fake_sg_rest_metadata")
    missing_spec = rest.raw("GET", "/spec.json")
    assert missing_spec.status == 404


def test_rest_subscription_default_and_partial_local_updates(rest_site):
    """Return the default 404 and preserve per-user outcomes in local opt-in mode."""
    from fake_sg import start_server

    rest, setup, path = rest_site
    default_port = start_server(str(path)).port
    default = RestShotgun(
        f"http://127.0.0.1:{default_port}",
        login=CALLER_LOGIN,
        password="not-checked",
    )
    unavailable = default.raw("GET", "/subscription_seat/user_subscriptions")
    assert unavailable.status == 404
    assert unavailable.json()["errors"][0]["code"] == -1
    default.close()

    user = setup.find_one("HumanUser", [["login", "is", CALLER_LOGIN]], ["id"])
    response = rest.raw(
        "POST",
        "/subscription_seat/user_subscriptions",
        json_body={
            str(user["id"]): "standard",
            str(user["id"] + 9000000): "invalid",
        },
    )
    assert response.status == 207
    results = response.json()
    assert results[str(user["id"])] is None
    assert isinstance(results[str(user["id"] + 9000000)], str)
    stored = rest.raw("GET", "/subscription_seat/user_subscriptions").json()
    assert stored[str(user["id"])] == "standard"
    html = rest.raw(
        "GET",
        "/subscription_seat/user_subscriptions",
        headers={"Accept": "text/html"},
    )
    assert html.headers.get("Content-Type") == "text/html; charset=utf-8"
    assert html.json() == stored
