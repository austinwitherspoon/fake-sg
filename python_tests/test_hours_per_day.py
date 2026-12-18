"""Replay the captured "Hours in a Work Day" preference change against fake-sg.

``capture_hours_per_day_mutations`` records Tasks of each schedule shape
before and after the site's ``hours_per_day`` preference changes, when
created or edited under the new hours, and after the original value is
restored. This module runs the same capture on a fresh fake-sg server that
starts from the reference's original hours and compares every step, and
checks that the capture restores the preference and cleans up when a step
fails.
"""

import pytest

import fake_sg
from scripts import capture_shotgun_queries as capture_module
from scripts.capture_shotgun_queries import capture_hours_per_day_mutations, set_site_preference, site_preference


def add_admin_caller(client):
    """Create the HumanUser the client logs in as, on the admin role.

    The web preference pages need a signed-in admin, and the empty default
    site has no HumanUser records.
    """
    role = client.find_one("PermissionRuleSet", [["code", "is", "admin"], ["entity_type", "is", "HumanUser"]])
    client.create("HumanUser", {
        "login": client.config.user_login, "firstname": "Fake", "lastname": "Admin", "permission_rule_set": role,
    })


def test_hours_per_day_reference_cases(snapshot):
    """Match captured Task schedules around an hours-per-day change and its restore."""
    expected = snapshot["hours_per_day_mutations"]
    with fake_sg.start_server(in_memory=True) as server:
        client = server.sg()
        add_admin_caller(client)
        set_site_preference(client, "hours_per_day", expected[0]["result"]["original"])
        actual = capture_hours_per_day_mutations(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_hours_per_day_capture_restores_after_failure(monkeypatch):
    """Restore the original hours and retire the capture Project when a step fails."""
    with fake_sg.start_server(in_memory=True) as server:
        client = server.sg()
        add_admin_caller(client)
        set_site_preference(client, "hours_per_day", 8)

        def fail(*_args, **_kwargs):
            """Stand in for an edit that the server rejects after the change."""
            raise RuntimeError("injected failure")

        monkeypatch.setattr(client, "update", fail)
        with pytest.raises(RuntimeError, match="injected failure"):
            capture_hours_per_day_mutations(client, [])
        assert float(site_preference(client, "hours_per_day")) == 8
        assert client.find("Project", [["name", "starts_with", "fake-sg hours capture"]]) == []


def test_hours_per_day_capture_raises_when_restore_fails(monkeypatch):
    """Fail the capture instead of saving results when the original hours do not come back."""
    with fake_sg.start_server(in_memory=True) as server:
        client = server.sg()
        add_admin_caller(client)
        set_site_preference(client, "hours_per_day", 8)
        real_set = capture_module.set_site_preference

        def refuse_restore(client, name, value, timeout=600.0):
            """Save the change, then refuse to put the original value back."""
            if float(value) == 8:
                raise RuntimeError("restore refused")
            real_set(client, name, value, timeout)

        monkeypatch.setattr(capture_module, "set_site_preference", refuse_restore)
        with pytest.raises(RuntimeError, match="restore refused"):
            capture_hours_per_day_mutations(client, [])
        assert client.find("Project", [["name", "starts_with", "fake-sg hours capture"]]) == []
