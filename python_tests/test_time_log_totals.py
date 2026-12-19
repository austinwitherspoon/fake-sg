"""Replay the captured Task time totals against fake-sg.

``capture_time_log_totals`` records how a Task's ``time_logs_sum``,
``time_vs_est``, and ``time_percent_of_est`` follow its TimeLogs and
estimate: the totals after each TimeLog create, edit, move, retirement, and
revival and each estimate change, the Task and TimeLog events those writes
log and their order, and how the totals filter, sort, summarize, and refuse
writes. This test runs the same capture on a fresh fake-sg server as a
HumanUser administrator, since TimeLogs default their ``user`` to the caller,
and compares every step. Another test checks that clones copy the stored
totals.
"""

from __future__ import annotations

import fake_sg
from shotgun_api3 import Shotgun

from scripts.capture_shotgun_queries import capture_time_log_totals


def admin_caller(server: fake_sg.ServerInfo, login: str) -> Shotgun:
    """Create an Admin-role HumanUser on a server and connect as it."""
    admin = server.sg()
    role = admin.find_one("PermissionRuleSet", [["entity_type", "is", "HumanUser"], ["code", "is", "Admin"]])
    admin.create("HumanUser", {
        "login": login, "firstname": "Time", "lastname": "Capture",
        "email": f"{login}@example.com", "permission_rule_set": role,
    })
    return Shotgun(server.url, login=login, password="not-checked")


def test_time_log_total_reference_cases(snapshot):
    """Match every captured time-total step on the bundled empty site."""
    with fake_sg.start_server(in_memory=True) as server:
        client = admin_caller(server, "time-capture")
        actual = capture_time_log_totals(client, [])
    expected = snapshot["time_log_totals"]
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert {key: observed.get(key) for key in ("outcome", "result", "message")} == {
            key: reference.get(key) for key in ("outcome", "result", "message")
        }, reference["label"]


def test_clone_copies_time_totals(tmp_path):
    """Store and copy ``time_logs_sum`` in clones, although its schema gives it a query."""
    with fake_sg.start_server(in_memory=True) as server:
        client = admin_caller(server, "time-clone")
        project = client.create("Project", {"name": "Time clone"})
        task = client.create("Task", {"project": project, "content": "t", "est_in_mins": 100})
        client.create("TimeLog", {"project": project, "entity": task, "duration": 25})
        output = tmp_path / "clone.sqlite"
        fake_sg.clone_schema(
            server.url, str(output), login="time-clone", password="not-checked",
            entity_types=["Project", "Task", "TimeLog", "HumanUser"],
        )
    with fake_sg.start_server(str(output), in_memory=True) as clone:
        rows = clone.sg().find("Task", [], ["time_logs_sum", "time_vs_est", "time_percent_of_est"])
    assert [[row[field] for field in ("time_logs_sum", "time_vs_est", "time_percent_of_est")] for row in rows] == [
        [25, 75, 25],
    ]
