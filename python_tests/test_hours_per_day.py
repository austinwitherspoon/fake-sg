"""Replay the captured "Hours in a Work Day" preference change against fake-sg.

``capture_hours_per_day_mutations`` records Tasks of each schedule shape
before and after the site's ``hours_per_day`` preference changes, when
created or edited under the new hours, and after the original value is
restored. This module runs the same capture on a fresh fake-sg server that
starts from the reference's original hours and compares every step.
"""

import fake_sg
from scripts.capture_shotgun_queries import capture_hours_per_day_mutations, set_site_preference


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
