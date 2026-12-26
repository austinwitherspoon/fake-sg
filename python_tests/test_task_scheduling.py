"""Check Task dates, milestones, split tasks, and work schedule calendars.

Covers captured reference scheduling mutations, site, project, and user
workday rules and their precedence, and rescheduling when rules or
assignments change.
"""

import json
import sqlite3

import pytest
from shotgun_api3.shotgun import Fault


def test_dependency_revival_rejects_loop(client, snapshot):
    """Keep the original RPC fault and roll back revival when it creates a loop."""
    project = snapshot["seed"]["project"]
    first_task = client.create("Task", {"project": project, "content": "revival loop first"})
    second_task = client.create("Task", {"project": project, "content": "revival loop second"})
    first = client.create("TaskDependency", {"task": first_task, "dependent_task": second_task})
    second = None
    try:
        assert client.delete("TaskDependency", first["id"])
        second = client.create("TaskDependency", {"task": second_task, "dependent_task": first_task})
        with pytest.raises(Fault) as error:
            client.revive("TaskDependency", first["id"])
        assert str(error.value) == (
            f"API revive() CRUD ERROR #10: Revive failed for [TaskDependency with id={first['id']}]: "
            "Can't create this dependency as it causes a loop."
        )
        assert client.find_one("TaskDependency", [["id", "is", first["id"]]]) is None
    finally:
        if second:
            client.delete("TaskDependency", second["id"])
        client.delete("Task", first_task["id"])
        client.delete("Task", second_task["id"])


def test_user_retirement_recalculates_assigned_task_calendar(client, snapshot):
    """Recalculate a Task when an assignee's calendar disappears and returns."""
    project = snapshot["seed"]["project"]
    user = client.create("HumanUser", {"firstname": "Calendar", "lastname": "Owner"})
    rule = client.create("WorkDayRule", {
        "user": user, "day_of_week": 3, "working": False, "precedence": 1,
    })
    task = client.create("Task", {
        "project": project, "content": "assignee retirement",
        "start_date": "2031-02-03", "duration": 1440, "task_assignees": [user],
    }, return_fields=["due_date"])
    split = client.create("Task", {
        "project": project, "content": "split assignee retirement", "task_assignees": [user],
    })
    client.update("Task", split["id"], {"splits": [
        {"start": "2031-02-03", "end": "2031-02-06"},
        {"start": "2031-02-10", "end": "2031-02-11"},
    ]})
    try:
        assert task["due_date"] == "2031-02-06"
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "delete", "entity_type": "HumanUser", "entity_id": user["id"]},
                {"request_type": "delete", "entity_type": "Task", "entity_id": 2_000_000_000},
            ])
        assert client.find_one("HumanUser", [["id", "is", user["id"]]])
        assert client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"] == "2031-02-06"
        assert client.delete("HumanUser", user["id"])
        row = client.find_one("Task", [["id", "is", task["id"]]], ["due_date", "task_assignees"])
        assert row["due_date"] == "2031-02-05" and row["task_assignees"] == []
        split_row = client.find_one("Task", [["id", "is", split["id"]]], ["splits", "split_durations"])
        assert split_row["splits"] == [
            {"start": "2031-02-03", "end": "2031-02-05"},
            {"start": "2031-02-07", "end": "2031-02-10"},
        ]
        assert split_row["split_durations"] == [3, 1, 2]
        assert client.revive("HumanUser", user["id"])
        row = client.find_one("Task", [["id", "is", task["id"]]], ["due_date", "task_assignees"])
        assert row["due_date"] == "2031-02-06"
        assert [assignee["id"] for assignee in row["task_assignees"]] == [user["id"]]
        split_row = client.find_one("Task", [["id", "is", split["id"]]], ["splits", "split_durations"])
        assert split_row["splits"] == [
            {"start": "2031-02-03", "end": "2031-02-06"},
            {"start": "2031-02-08", "end": "2031-02-11"},
        ]
        assert split_row["split_durations"] == [3, 1, 2]
    finally:
        client.revive("HumanUser", user["id"])
        client.delete("Task", split["id"])
        client.delete("Task", task["id"])
        client.delete("WorkDayRule", rule["id"])
        client.delete("HumanUser", user["id"])


def test_task_milestone_mutations(client, snapshot):
    """Keep milestone dates and duration synchronized and reject contradictory inputs."""
    project = snapshot["seed"]["project"]
    fields = ["milestone", "start_date", "due_date", "duration"]
    task = client.create("Task", {
        "project": project, "content": "milestone test",
        "milestone": True, "start_date": "2026-12-07",
    }, return_fields=fields)
    filters = [["id", "is", task["id"]]]
    try:
        assert [task[field] for field in fields] == [True, "2026-12-07", "2026-12-07", 0]
        assert client.update("Task", task["id"], {"duration": 480})["duration"] == 0
        client.update("Task", task["id"], {"due_date": "2026-12-10"})
        row = client.find_one("Task", filters, fields)
        assert [row[field] for field in fields] == [True, "2026-12-10", "2026-12-10", 0]
        with pytest.raises(Fault, match="Task.milestone set with non-matching"):
            client.update("Task", task["id"], {
                "milestone": True, "start_date": "2026-12-11", "due_date": "2026-12-12",
            })
        assert client.find_one("Task", filters, fields) == row
        client.update("Task", task["id"], {"start_date": None})
        row = client.find_one("Task", filters, fields)
        assert [row[field] for field in fields] == [True, None, None, 0]
    finally:
        client.delete("Task", task["id"])


def test_milestone_clears_existing_split_task(client, snapshot):
    """Read cloned split metadata and match the source milestone transition."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {"project": project, "content": "split milestone test"})
    splits = [{"start": "2026-12-07", "end": "2026-12-08"},
              {"start": "2026-12-10", "end": "2026-12-11"}]
    with sqlite3.connect(client._fake_sg_test_database) as database:
        database.execute(
            "UPDATE Task SET start_date = ?, due_date = ?, duration = ?, splits = ?, split_durations = ? WHERE id = ?",
            ("2026-12-07", "2026-12-11", 1920, json.dumps(splits), json.dumps([2, 1, 2]), task["id"]),
        )
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    filters = [["id", "is", task["id"]]]
    try:
        assert client.find_one("Task", filters, fields)["splits"] == splits
        with pytest.raises(Fault, match="only one calendar day away"):
            client.update("Task", task["id"], {"due_date": "2026-12-09"})
        client.update("Task", task["id"], {"milestone": True})
        result = client.find_one("Task", filters, fields)
        assert [result[field] for field in fields] == [
            "2026-12-11", "2026-12-11", 0, True, None, [2, 1, 2],
        ]
    finally:
        client.delete("Task", task["id"])


def test_set_and_clear_split_task(client, snapshot):
    """Set split segments, validate their gaps, and clear them without losing duration."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {"project": project, "content": "split task test"})
    splits = [{"start": "2026-12-07", "end": "2026-12-08"},
              {"start": "2026-12-10", "end": "2026-12-11"}]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    filters = [["id", "is", task["id"]]]
    try:
        result = client.update("Task", task["id"], {
            "splits": splits, "start_date": "2026-12-01", "duration": 1,
        })
        assert result["splits"] == splits
        assert result["start_date"] == "2026-12-07"
        assert result["duration"] == 1920
        row = client.find_one("Task", filters, fields)
        assert [row[field] for field in fields] == [
            "2026-12-07", "2026-12-11", 1920, False, splits, [2, 1, 2],
        ]
        result = client.update("Task", task["id"], {
            "splits": splits, "milestone": True, "start_date": "2026-12-01",
        })
        assert result["milestone"] is False
        assert result["start_date"] == "2026-12-07"
        adjacent = [splits[0], {"start": "2026-12-09", "end": "2026-12-10"}]
        with pytest.raises(Fault, match="only one calendar day away"):
            client.update("Task", task["id"], {"splits": adjacent})
        assert client.find_one("Task", filters, fields) == row
        assert client.update("Task", task["id"], {"splits": None})["splits"] is None
        row = client.find_one("Task", filters, fields)
        assert [row[field] for field in fields] == [
            "2026-12-07", "2026-12-10", 1920, False, None, None,
        ]
    finally:
        client.delete("Task", task["id"])


@pytest.mark.parametrize(("split", "data", "touched"), [
    (True, {"splits": [{"start": "2026-12-07", "end": "2026-12-08"}, {"start": "2026-12-10", "end": "2026-12-11"}]}, True),
    (True, {"start_date": "2026-12-07"}, True),
    (True, {"start_date": "2026-12-07", "due_date": "2026-12-11"}, True),
    (True, {"duration": 1920}, True),
    (True, {"task_assignees": []}, True),
    (True, {"milestone": False}, False),
    (True, {"pinned": False}, False),
    (True, {"content": "split touch test"}, False),
    (False, {"start_date": "2026-12-07", "due_date": "2026-12-10", "duration": 1920}, False),
])
def test_unchanged_schedule_touches_only_split_tasks(client, snapshot, split, data, touched):
    """Laying out a split Task again updates ``updated_at`` even when nothing changes, as on the source."""
    task = client.create("Task", {
        "project": snapshot["seed"]["project"], "content": "split touch test", "start_date": "2026-12-07", "duration": 1920,
    })
    filters, fields = [["id", "is", task["id"]]], ["start_date", "due_date", "duration", "splits", "split_durations"]
    try:
        if split:
            client.update("Task", task["id"], {"splits": [
                {"start": "2026-12-07", "end": "2026-12-08"}, {"start": "2026-12-10", "end": "2026-12-11"},
            ]})
        before = client.find_one("Task", filters, fields)
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE Task SET updated_at = ? WHERE id = ?", ("2001-01-01T00:00:00Z", task["id"]),
            )
        client.update("Task", task["id"], data)
        assert client.find_one("Task", filters, fields) == before
        assert (client.find_one("Task", filters, ["updated_at"])["updated_at"].year > 2001) is touched
    finally:
        client.delete("Task", task["id"])


@pytest.mark.parametrize(("initial", "update", "expected"), [
    ({"start_date": "2026-12-11", "duration": 481}, None, ("2026-12-11", "2026-12-14", 481)),
    ({"start_date": "2026-12-12", "duration": 960}, None, ("2026-12-12", "2026-12-15", 960)),
    ({"due_date": "2026-12-13", "duration": 480}, None, ("2026-12-11", "2026-12-13", 480)),
    ({"start_date": "2026-12-12", "due_date": "2026-12-13"}, None, ("2026-12-12", "2026-12-13", 0)),
    ({"start_date": "2026-12-11", "duration": 1}, {"due_date": "2026-12-11"},
     ("2026-12-11", "2026-12-11", 480)),
    ({"start_date": "2026-12-07", "duration": 960}, {"start_date": "2026-12-11"},
     ("2026-12-11", "2026-12-14", 960)),
    ({"start_date": "2026-12-07", "duration": 960}, {"due_date": "2026-12-10"},
     ("2026-12-07", "2026-12-10", 1920)),
    ({"start_date": "2026-12-07", "duration": 960}, {"due_date": "2026-12-06"},
     ("2026-12-03", "2026-12-06", 960)),
    ({"start_date": "2026-12-07", "duration": 960}, {"duration": None},
     ("2026-12-07", "2026-12-08", None)),
    ({"start_date": "2026-12-07", "duration": 960}, {"start_date": None},
     (None, "2026-12-08", 960)),
])
def test_unsplit_task_scheduling(client, snapshot, initial, update, expected):
    """Reproduce observed date and duration transitions using the cloned workweek."""
    project = snapshot["seed"]["project"]
    fields = ["start_date", "due_date", "duration", "milestone"]
    task = client.create("Task", {"project": project, "content": "schedule test", **initial},
                         return_fields=fields)
    try:
        if update is not None:
            client.update("Task", task["id"], update)
            task = client.find_one("Task", [["id", "is", task["id"]]], fields)
        assert tuple(task[field] for field in fields[:3]) == expected
        assert task["milestone"] is False
    finally:
        client.delete("Task", task["id"])


def test_task_schedule_respects_workday_settings(client, snapshot):
    """Use a dated holiday and a non-default workday length for duration calculations."""
    project = snapshot["seed"]["project"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute("UPDATE _fake_sg_site_preferences SET value = 7.5 WHERE name = 'hours_per_day'")
        database.execute(
            "INSERT INTO _fake_sg_global_workday_rules VALUES (1, 0, '2026-12-07', '2026-12-07', 10, NULL)"
        )
        database.execute(
            "INSERT INTO _fake_sg_global_workday_rules VALUES (1, 0, NULL, NULL, 0, NULL)"
        )
    task = None
    try:
        task = client.create("Task", {
            "project": project, "content": "holiday schedule test",
            "start_date": "2026-12-07", "duration": 900,
        }, return_fields=["start_date", "due_date", "duration"])
        assert (task["start_date"], task["due_date"], task["duration"]) == (
            "2026-12-07", "2026-12-09", 900,
        )
    finally:
        if task is not None:
            client.delete("Task", task["id"])
        with sqlite3.connect(path) as database:
            database.execute("UPDATE _fake_sg_site_preferences SET value = 8 WHERE name = 'hours_per_day'")
            database.execute("DELETE FROM _fake_sg_global_workday_rules WHERE precedence = 10")
            database.execute(
                "DELETE FROM _fake_sg_global_workday_rules WHERE day_of_week = 1 AND working = 0 AND precedence = 0"
            )


def test_task_schedule_reference_mutations(client, snapshot):
    """Replay source Task scheduling transitions on the synthetic workweek."""
    project = snapshot["seed"]["entities"]["secondary_project"]
    fields = ["start_date", "due_date", "duration", "milestone"]
    for case in snapshot["task_schedule_mutations"]:
        task = client.create("Task", {
            "project": project, "content": "schedule reference replay", **case["initial"],
        })
        try:
            client.update("Task", task["id"], case["update"])
            result = client.find_one("Task", [["id", "is", task["id"]]], fields)
            assert {field: result[field] for field in fields} == case["result"], case
        finally:
            client.delete("Task", task["id"])


def test_task_create_schedule_reference_mutations(client, snapshot):
    """Replay source Task creation precedence for split and unsplit schedules."""
    project = snapshot["seed"]["entities"]["secondary_project"]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    for case in snapshot["task_create_mutations"]:
        task = client.create(
            "Task", {"project": project, "content": "create schedule replay", **case["data"]},
            return_fields=fields,
        )
        try:
            assert {field: task[field] for field in fields} == case["result"]
        finally:
            client.delete("Task", task["id"])


def test_task_split_reference_mutations(client, snapshot):
    """Replay source split transitions and confirm validation faults roll back."""
    project = snapshot["seed"]["entities"]["secondary_project"]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    for case in snapshot["task_split_mutations"]:
        task = client.create("Task", {"project": project, "content": "split reference replay"})
        try:
            setup = case["setup"]
            for step in (setup if isinstance(setup, list) else [setup]):
                if step:
                    client.update("Task", task["id"], step)
            if "error" in case:
                with pytest.raises(Fault) as caught:
                    client.update("Task", task["id"], case["update"])
                assert str(caught.value).replace(f"Task: {task['id']}", "Task: <id>") == case["error"]
            else:
                response = client.update("Task", task["id"], case["update"])
                assert {field: response[field] for field in case["update"]} == case["update_result"], case
            result = client.find_one("Task", [["id", "is", task["id"]]], fields)
            assert {field: result[field] for field in fields} == case["result"], case
        finally:
            client.delete("Task", task["id"])


def test_task_schedule_without_cloned_calendar_uses_site_defaults(client, snapshot):
    """Schedule with a new site's Monday-Friday week and 8-hour day when nothing was cloned."""
    project = snapshot["seed"]["project"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.executescript(
            "ALTER TABLE _fake_sg_global_workday_rules RENAME TO saved_global_rules;"
            "ALTER TABLE _fake_sg_site_preferences RENAME TO saved_site_preferences;"
        )
    task = None
    try:
        # Friday plus two 8-hour days skips the weekend.
        task = client.create("Task", {
            "project": project, "content": "default calendar",
            "start_date": "2026-12-04", "duration": 960,
        }, ["due_date"])
        assert task["due_date"] == "2026-12-07"
        assert client.work_schedule_read("2026-12-05", "2026-12-07", project=project) == {
            "2026-12-05": {"working": False, "description": None, "reason": "STUDIO_WORK_WEEK"},
            "2026-12-06": {"working": False, "description": None, "reason": "STUDIO_WORK_WEEK"},
            "2026-12-07": {"working": True, "description": None, "reason": "STUDIO_WORK_WEEK"},
        }
    finally:
        if task is not None:
            client.delete("Task", task["id"])
        with sqlite3.connect(path) as database:
            database.executescript(
                "ALTER TABLE saved_global_rules RENAME TO _fake_sg_global_workday_rules;"
                "ALTER TABLE saved_site_preferences RENAME TO _fake_sg_site_preferences;"
            )


def test_task_schedule_uses_project_workday_exceptions(client, snapshot):
    """Apply a project's dated exception without affecting another project."""
    project = snapshot["seed"]["project"]
    other_project = snapshot["seed"]["entities"]["secondary_project"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO WorkDayRule (id, project__type, project__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-100, 'Project', ?, 3, 0, '2026-12-09', '2026-12-09', 1)",
            (project["id"],),
        )
    tasks = []
    try:
        for owner, due in ((project, "2026-12-10"), (other_project, "2026-12-09")):
            task = client.create("Task", {
                "project": owner, "content": "project calendar",
                "start_date": "2026-12-07", "duration": 1440,
            }, return_fields=["due_date"])
            tasks.append(task)
            assert task["due_date"] == due
        client.update("Task", tasks[1]["id"], {"project": project, "duration": 1440})
        moved = client.find_one("Task", [["id", "is", tasks[1]["id"]]], ["due_date"])
        assert moved["due_date"] == "2026-12-10"
        with sqlite3.connect(path) as database:
            database.execute("UPDATE WorkDayRule SET working = 1, precedence = 10 WHERE id = -100")
            database.execute(
                "INSERT INTO _fake_sg_global_workday_rules VALUES "
                "(3, 0, '2026-12-09', '2026-12-09', 1, NULL)"
            )
        task = client.create("Task", {
            "project": project, "content": "project calendar precedence",
            "start_date": "2026-12-07", "duration": 1440,
        }, return_fields=["due_date"])
        tasks.append(task)
        assert task["due_date"] == "2026-12-09"
    finally:
        for task in tasks:
            client.delete("Task", task["id"])
        with sqlite3.connect(path) as database:
            database.execute("DELETE FROM WorkDayRule WHERE id = -100")
            database.execute("DELETE FROM _fake_sg_global_workday_rules WHERE precedence = 1")


def test_project_calendar_reference_mutations(client, snapshot):
    """Replay source Task scheduling against a project-specific holiday."""
    project = snapshot["seed"]["project"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO WorkDayRule (id, project__type, project__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-100, 'Project', ?, 3, 0, '2026-12-09', '2026-12-09', 1)",
            (project["id"],),
        )
    fields = ["start_date", "due_date", "duration", "splits", "split_durations"]
    try:
        for case in snapshot["project_calendar_mutations"]:
            task = client.create("Task", {
                "project": project, "content": "project calendar replay", **case["initial"],
            })
            try:
                if case["update"]:
                    client.update("Task", task["id"], case["update"])
                result = client.find_one("Task", [["id", "is", task["id"]]], fields)
                assert {field: result[field] for field in fields} == case["result"], case
            finally:
                client.delete("Task", task["id"])
    finally:
        with sqlite3.connect(path) as database:
            database.execute("DELETE FROM WorkDayRule WHERE id = -100")


def test_task_schedule_uses_assignee_workday_exceptions(client, snapshot):
    """Use assigned-user exceptions and the union of multiple assignee calendars."""
    project = snapshot["seed"]["project"]
    first = snapshot["seed"]["entities"]["recipient"]
    second = snapshot["seed"]["entities"]["second_recipient"]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO WorkDayRule (id, user__type, user__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-101, 'HumanUser', ?, 3, 0, '2026-12-09', '2026-12-09', 1)",
            (first["id"],),
        )
    tasks = []
    try:
        for assignees, due in (([], "2026-12-09"), ([first], "2026-12-10"),
                               ([second], "2026-12-09"), ([first, second], "2026-12-09")):
            task = client.create("Task", {
                "project": project, "content": "assignee calendar",
                "task_assignees": assignees, "start_date": "2026-12-07", "duration": 1440,
            }, return_fields=["due_date"])
            tasks.append(task)
            assert task["due_date"] == due
        client.update("Task", tasks[0]["id"], {"task_assignees": [first]})
        assert client.find_one("Task", [["id", "is", tasks[0]["id"]]], ["due_date"])["due_date"] == "2026-12-10"
        client.update("Task", tasks[0]["id"], {"task_assignees": []})
        assert client.find_one("Task", [["id", "is", tasks[0]["id"]]], ["due_date"])["due_date"] == "2026-12-09"
        with sqlite3.connect(path) as database:
            connection_id = database.execute(
                "SELECT id FROM TaskAssigneeConnection WHERE source__id = ? AND target__id = ?",
                (tasks[1]["id"], first["id"]),
            ).fetchone()[0]
            database.execute(
                "INSERT INTO _fake_sg_retired_entities VALUES ('TaskAssigneeConnection', ?)",
                (connection_id,),
            )
        client.update("Task", tasks[1]["id"], {"duration": 1440})
        assert client.find_one("Task", [["id", "is", tasks[1]["id"]]], ["due_date"])["due_date"] == "2026-12-09"
        with sqlite3.connect(path) as database:
            database.execute(
                "DELETE FROM _fake_sg_retired_entities WHERE entity_type = 'TaskAssigneeConnection' AND entity_id = ?",
                (connection_id,),
            )
            database.execute(
                "INSERT INTO _fake_sg_retired_entities VALUES ('HumanUser', ?)", (first["id"],),
            )
        client.update("Task", tasks[1]["id"], {"duration": 1440})
        assert client.find_one("Task", [["id", "is", tasks[1]["id"]]], ["due_date"])["due_date"] == "2026-12-09"
    finally:
        with sqlite3.connect(path) as database:
            database.execute(
                "DELETE FROM _fake_sg_retired_entities WHERE entity_type = 'HumanUser' AND entity_id = ?",
                (first["id"],),
            )
            database.execute(
                "DELETE FROM _fake_sg_retired_entities WHERE entity_type = 'TaskAssigneeConnection' AND entity_id IN "
                "(SELECT id FROM TaskAssigneeConnection WHERE source__id IN (%s))" % ",".join("?" * len(tasks)),
                [task["id"] for task in tasks],
            )
        for task in tasks:
            client.delete("Task", task["id"])
        with sqlite3.connect(path) as database:
            database.execute("DELETE FROM WorkDayRule WHERE id = -101")


def test_user_calendar_reference_mutations(client, snapshot):
    """Replay source user overrides, multiple assignees, and split reassignment."""
    project = snapshot["seed"]["project"]
    users = [snapshot["seed"]["entities"][key] for key in ("recipient", "second_recipient")]
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO WorkDayRule (id, project__type, project__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-100, 'Project', ?, 3, 0, '2026-12-09', '2026-12-09', 1)", (project["id"],),
        )
        database.execute(
            "INSERT INTO WorkDayRule (id, user__type, user__id, day_of_week, working, "
            "start_date, end_date, precedence) VALUES "
            "(-101, 'HumanUser', ?, 3, 1, '2026-12-09', '2026-12-09', 1)", (users[0]["id"],),
        )
    fields = ["start_date", "due_date", "duration", "splits", "split_durations"]
    try:
        for case in snapshot["user_calendar_mutations"]:
            task = client.create("Task", {
                "project": project, "content": "user calendar replay",
                "start_date": "2026-12-07", "duration": 1440,
                "task_assignees": [users[index] for index in case["initial_users"]],
            })
            try:
                if case["splits"]:
                    client.update("Task", task["id"], {"splits": case["splits"]})
                if case["updated_users"] is not None:
                    client.update("Task", task["id"], {
                        "task_assignees": [users[index] for index in case["updated_users"]],
                    })
                result = client.find_one("Task", [["id", "is", task["id"]]], fields)
                assert {field: result[field] for field in fields} == case["result"], case
            finally:
                client.delete("Task", task["id"])
    finally:
        with sqlite3.connect(path) as database:
            database.execute("DELETE FROM WorkDayRule WHERE id IN (-100, -101)")


def test_recurring_calendar_reference_mutations(client, snapshot):
    """Replay recurring project and user rules, including open and inclusive bounds."""
    project = snapshot["seed"]["project"]
    user = snapshot["seed"]["entities"]["recipient"]
    path = client._fake_sg_test_database
    fields = ["start_date", "due_date", "duration"]
    for case in snapshot["recurring_calendar_mutations"]:
        assert case["owner"] in {"project", "user"}
        owner = project if case["owner"] == "project" else user
        with sqlite3.connect(path) as database:
            database.execute(
                f"INSERT INTO WorkDayRule (id, {case['owner']}__type, {case['owner']}__id, "
                "day_of_week, working, start_date, end_date, precedence) "
                "VALUES (-100, ?, ?, 3, 0, ?, ?, 1)",
                (owner["type"], owner["id"], case["start"], case["end"]),
            )
        try:
            task = client.create("Task", {
                "project": project, "content": "recurring calendar replay",
                "start_date": "2026-12-07", "duration": 1440,
                "task_assignees": [user] if case["owner"] == "user" else [],
            }, return_fields=fields)
            try:
                assert {field: task[field] for field in fields} == case["result"], case
            finally:
                client.delete("Task", task["id"])
        finally:
            with sqlite3.connect(path) as database:
                database.execute("DELETE FROM WorkDayRule WHERE id = -100")


def test_calendar_precedence_reference_mutations(client, snapshot):
    """Match source precedence and creation-order ties for scoped calendar rules."""
    project = snapshot["seed"]["project"]
    user = snapshot["seed"]["entities"]["recipient"]
    path = client._fake_sg_test_database
    for case in snapshot["calendar_precedence_mutations"]:
        with sqlite3.connect(path) as database:
            for index, (owner, working, precedence) in enumerate(case["rules"]):
                assert owner in {"project", "user"}
                link = project if owner == "project" else user
                database.execute(
                    f"INSERT INTO WorkDayRule (id, {owner}__type, {owner}__id, "
                    "day_of_week, working, precedence) VALUES (?, ?, ?, 3, ?, ?)",
                    (-100 + index, link["type"], link["id"], working, precedence),
                )
        try:
            task = client.create("Task", {
                "project": project, "content": "calendar precedence replay",
                "start_date": "2026-12-07", "duration": 1440,
                "task_assignees": [user] if any(rule[0] == "user" for rule in case["rules"]) else [],
            }, return_fields=["due_date"])
            try:
                assert task["due_date"] == case["due_date"], case
            finally:
                client.delete("Task", task["id"])
        finally:
            with sqlite3.connect(path) as database:
                database.execute("DELETE FROM WorkDayRule WHERE id IN (-100, -99)")


def test_site_workday_rule_reschedules_tasks_across_projects(client, snapshot):
    """Match the isolated reference's site-wide rule creation, retirement, and revival."""
    projects = [snapshot["seed"]["project"], snapshot["seed"]["entities"]["secondary_project"]]
    tasks = []
    rule = None
    try:
        for project in projects:
            tasks.append(client.create("Task", {
                "project": project, "content": "site calendar lifecycle",
                "start_date": "2031-02-03", "duration": 1440,
            }))

        def due_dates():
            """Read the dates affected by the temporary site-wide exception."""
            return [
                client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"]
                for task in tasks
            ]

        assert due_dates() == ["2031-02-05", "2031-02-05"]
        rule = client.create("WorkDayRule", {
            "day_of_week": 3, "working": False, "precedence": 1,
            "start_date": "2031-02-05", "end_date": "2031-02-05",
        })
        assert due_dates() == ["2031-02-06", "2031-02-06"]
        assert client.delete("WorkDayRule", rule["id"])
        assert due_dates() == ["2031-02-05", "2031-02-05"]
        assert client.revive("WorkDayRule", rule["id"])
        assert due_dates() == ["2031-02-06", "2031-02-06"]
    finally:
        for task in tasks:
            client.delete("Task", task["id"])
        if rule is not None:
            client.delete("WorkDayRule", rule["id"])


def test_site_workday_rule_missing_calendar_entry_rolls_back(client):
    """Keep the rule active when its cloned calendar entry is unexpectedly missing."""
    rule = client.create("WorkDayRule", {
        "day_of_week": 3, "working": False, "precedence": 11,
        "start_date": "2031-02-05", "end_date": "2031-02-05",
    })
    try:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("DELETE FROM _fake_sg_global_workday_rules WHERE precedence = 11")
        with pytest.raises(Fault, match="missing from the cloned calendar"):
            client.delete("WorkDayRule", rule["id"])
        assert client.find_one("WorkDayRule", [["id", "is", rule["id"]]]) is not None
    finally:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "INSERT INTO _fake_sg_global_workday_rules VALUES (3, 0, '2031-02-05', '2031-02-05', 11, NULL)"
            )
        client.delete("WorkDayRule", rule["id"])


def test_site_workday_rule_without_cloned_calendar_starts_from_default_week(client):
    """Store site-wide rule changes on top of the default week when no calendar was cloned."""
    path = client._fake_sg_test_database
    with sqlite3.connect(path) as database:
        database.execute("ALTER TABLE _fake_sg_global_workday_rules RENAME TO saved_global_rules")
    rule = None
    try:
        rule = client.create("WorkDayRule", {
            "day_of_week": 3, "working": False, "precedence": 1,
            "start_date": "2031-02-05", "end_date": "2031-02-05", "description": "Closed",
        })
        assert client.work_schedule_read("2031-02-04", "2031-02-05") == {
            "2031-02-04": {"working": True, "description": None, "reason": "STUDIO_WORK_WEEK"},
            "2031-02-05": {"working": False, "description": "Closed", "reason": "STUDIO_EXCEPTION"},
        }
        with sqlite3.connect(path) as database:
            assert database.execute(
                "SELECT day_of_week, working, start_date, precedence "
                "FROM _fake_sg_global_workday_rules ORDER BY rowid"
            ).fetchall() == [
                (0, 0, None, 0), (1, 1, None, 0), (2, 1, None, 0), (3, 1, None, 0),
                (4, 1, None, 0), (5, 1, None, 0), (6, 0, None, 0), (3, 0, "2031-02-05", 1),
            ]
        client.delete("WorkDayRule", rule["id"])
        rule = None
        assert client.work_schedule_read("2031-02-05", "2031-02-05") == {
            "2031-02-05": {"working": True, "description": None, "reason": "STUDIO_WORK_WEEK"},
        }
    finally:
        if rule is not None:
            client.delete("WorkDayRule", rule["id"])
        with sqlite3.connect(path) as database:
            database.executescript(
                "DROP TABLE IF EXISTS _fake_sg_global_workday_rules;"
                "ALTER TABLE saved_global_rules RENAME TO _fake_sg_global_workday_rules;"
            )


def test_site_workday_rule_precedence_and_duplicates(client, snapshot):
    """Keep scoped tie precedence and retain an identical remaining site rule."""
    projects = [snapshot["seed"]["project"], snapshot["seed"]["entities"]["secondary_project"]]
    tasks = []
    rules = []
    try:
        for project in projects:
            tasks.append(client.create("Task", {
                "project": project, "content": "site calendar precedence",
                "start_date": "2031-02-03", "duration": 1440,
            }))
        date_rule = {
            "day_of_week": 3, "precedence": 1,
            "start_date": "2031-02-05", "end_date": "2031-02-05",
        }
        rules.append(client.create("WorkDayRule", {**date_rule, "project": projects[0], "working": True}))
        rules.append(client.create("WorkDayRule", {**date_rule, "working": False}))
        rules.append(client.create("WorkDayRule", {**date_rule, "working": False}))
        assert client.delete("WorkDayRule", rules[1]["id"])
        assert [
            client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"]
            for task in tasks
        ] == ["2031-02-05", "2031-02-06"]
    finally:
        for task in tasks:
            client.delete("Task", task["id"])
        for rule in reversed(rules):
            client.delete("WorkDayRule", rule["id"])


def test_site_workday_rule_batch_rollback(client, snapshot):
    """Roll back calendar rows and rescheduled tasks when a later batch operation fails."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {
        "project": project, "content": "site calendar batch rollback",
        "start_date": "2031-02-03", "duration": 1440,
    })
    try:
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "create", "entity_type": "WorkDayRule", "data": {
                    "day_of_week": 3, "working": False, "precedence": 19,
                    "start_date": "2031-02-05", "end_date": "2031-02-05",
                }},
                {"request_type": "update", "entity_type": "Task", "entity_id": task["id"],
                 "data": {"start_date": "invalid-date"}},
            ])
        assert client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"] == "2031-02-05"
        with sqlite3.connect(client._fake_sg_test_database) as database:
            assert database.execute(
                "SELECT COUNT(*) FROM _fake_sg_global_workday_rules WHERE precedence = 19"
            ).fetchone() == (0,)
    finally:
        client.delete("Task", task["id"])


def test_workday_rule_reference_mutations(client, snapshot):
    """Replay scheduling side effects of creating, deleting, and reviving scoped rules."""
    project = snapshot["seed"]["project"]
    user = snapshot["seed"]["entities"]["recipient"]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    tasks = []
    try:
        for assigned, initial in (
            (False, {"start_date": "2026-12-07", "duration": 1440}),
            (True, {"start_date": "2026-12-07", "duration": 1440}),
            (True, {"start_date": "2026-12-07"}),
            (True, {"start_date": "2026-12-09", "milestone": True}),
            (True, {"start_date": "2026-12-07", "duration": 1440}),
        ):
            tasks.append(client.create("Task", {
                "project": project, "content": "rule lifecycle replay",
                "task_assignees": [user] if assigned else [], **initial,
            }))
        client.update("Task", tasks[-1]["id"], {"splits": [
            {"start": "2026-12-07", "end": "2026-12-08"},
            {"start": "2026-12-14", "end": "2026-12-15"},
        ]})

        def capture():
            """Read only schedule fields for comparison with the source."""
            rows = []
            for task in tasks:
                row = client.find_one("Task", [["id", "is", task["id"]]], fields)
                rows.append({field: row[field] for field in fields})
            return rows

        for case in snapshot["workday_rule_mutations"]:
            owner = case["owner"]
            rule = client.create("WorkDayRule", {
                owner: user if owner == "user" else project,
                "day_of_week": 3, "working": False, "precedence": 1,
            })
            try:
                assert capture() == case["created"], case
                assert client.delete("WorkDayRule", rule["id"])
                assert capture() == case["deleted"], case
                assert client.revive("WorkDayRule", rule["id"])
                assert capture() == case["revived"], case
            finally:
                client.delete("WorkDayRule", rule["id"])
    finally:
        for task in tasks:
            if task == tasks[-1]:
                client.update("Task", task["id"], {"splits": None})
            client.delete("Task", task["id"])


def test_workday_rule_split_recalculation_rolls_back(client, snapshot):
    """Roll back rule deletion when split reflow would produce adjacent segments."""
    project = snapshot["seed"]["project"]
    rule = client.create("WorkDayRule", {
        "project": project, "day_of_week": 3, "working": False, "precedence": 1,
        "start_date": "2026-12-09", "end_date": "2026-12-09",
    })
    task = client.create("Task", {"project": project, "content": "split rule rollback"})
    splits = [
        {"start": "2026-12-07", "end": "2026-12-08"},
        {"start": "2026-12-10", "end": "2026-12-11"},
    ]
    try:
        client.update("Task", task["id"], {"splits": splits})
        with pytest.raises(Fault, match="only one calendar day away"):
            client.delete("WorkDayRule", rule["id"])
        assert client.find_one("WorkDayRule", [["id", "is", rule["id"]]]) is not None
        assert client.find_one("Task", [["id", "is", task["id"]]], ["splits"])["splits"] == splits
    finally:
        client.update("Task", task["id"], {"splits": None})
        client.delete("Task", task["id"])
        client.delete("WorkDayRule", rule["id"])


def test_workday_rule_reflows_only_matching_split_dates(client, snapshot):
    """Keep unrelated splits intact but reflow even a matching unchanged workday."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {"project": project, "content": "split rule range"})
    splits = [
        {"start": "2026-12-07", "end": "2026-12-08"},
        {"start": "2026-12-14", "end": "2026-12-15"},
    ]
    try:
        client.update("Task", task["id"], {"splits": splits})
        future = client.create("WorkDayRule", {
            "project": project, "day_of_week": 3, "working": False, "precedence": 1,
            "start_date": "2027-01-06", "end_date": "2027-01-06",
        })
        try:
            assert client.find_one("Task", [["id", "is", task["id"]]], ["splits"])["splits"] == splits
        finally:
            client.delete("WorkDayRule", future["id"])
        matching = client.create("WorkDayRule", {
            "project": project, "day_of_week": 3, "working": True, "precedence": 1,
        })
        try:
            result = client.find_one("Task", [["id", "is", task["id"]]], ["splits", "split_durations"])
            assert result["splits"] == [
                splits[0], {"start": "2026-12-12", "end": "2026-12-15"},
            ]
            assert result["split_durations"] == [2, 3, 2]
        finally:
            client.delete("WorkDayRule", matching["id"])
    finally:
        client.update("Task", task["id"], {"splits": None})
        client.delete("Task", task["id"])


def test_workday_rule_creation_defaults(client, snapshot):
    """Apply observed default weekday, working flag, precedence, and display name to new rules."""
    project = snapshot["seed"]["project"]
    fields = ["day_of_week", "working", "precedence", "description", "cached_display_name"]
    rule = client.create("WorkDayRule", {"project": project}, return_fields=fields)
    try:
        assert {field: rule[field] for field in fields} == {
            "day_of_week": 0, "working": False, "precedence": 0,
            "description": None, "cached_display_name": "Work Day Rule",
        }
    finally:
        client.delete("WorkDayRule", rule["id"])
    described = client.create(
        "WorkDayRule", {"project": project, "description": "  Studio Holiday  "},
        return_fields=["description", "cached_display_name"],
    )
    try:
        assert described["description"] == "Studio Holiday"
        assert described["cached_display_name"] == "Studio Holiday"
    finally:
        client.delete("WorkDayRule", described["id"])
    for field in ("day_of_week", "precedence"):
        with pytest.raises(Fault, match="cannot be null"):
            client.create("WorkDayRule", {"project": project, field: None})


def test_work_schedule_api_reference(client, snapshot):
    """Replay real-server work_schedule_read, work_schedule_update, duration recalculation, and faults."""
    ref = snapshot["work_schedule_api"]
    project = client.create("Project", {"name": "work schedule api replay"})
    user = client.create("HumanUser", {"firstname": "Schedule", "lastname": "Replay"})
    proj_ref = {"type": "Project", "id": project["id"]}
    user_ref = {"type": "HumanUser", "id": user["id"]}
    created_rules = []
    created_tasks = []
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    try:
        # 1. Studio read before scoped rules
        studio_case = ref["read_cases"][0]
        assert client.work_schedule_read(
            studio_case["start_date"], studio_case["end_date"],
        ) == studio_case["result"]

        # 2. Scoped rules, reasons, and date-bound precedence tie-breaking
        for spec in ref["rule_specs"]:
            data = {k: v for k, v in spec.items() if k != "owner"}
            if spec["owner"] in ("project", "both"):
                data["project"] = proj_ref
            if spec["owner"] in ("user", "both"):
                data["user"] = user_ref
            created_rules.append(client.create("WorkDayRule", data)["id"])
        for case in ref["read_cases"][1:]:
            actual = client.work_schedule_read(
                case["start_date"], case["end_date"],
                project=proj_ref if case["use_project"] else None,
                user=user_ref if case["use_user"] else None,
            )
            assert actual == case["result"], f"Mismatch in read case {case['label']}"
        for rule_id in created_rules:
            client.delete("WorkDayRule", rule_id)
        created_rules.clear()

        # 3. work_schedule_update replacement and return payloads
        upd_1 = client.work_schedule_update(
            "2026-12-08", False, description="  synthetic holiday  ", project=proj_ref,
        )
        upd_2 = client.work_schedule_update(
            "2026-12-08", True, description="", project=proj_ref,
        )
        upd_user = client.work_schedule_update(
            "2026-12-12", True, description="synthetic sat", user=user_ref,
        )
        actual_payloads = [
            {
                "date": res["date"], "working": res["working"], "description": res["description"],
                "has_project": res["project"] is not None, "has_user": res["user"] is not None,
            }
            for res in (upd_1, upd_2, upd_user)
        ]
        assert actual_payloads == ref["update_payloads"]
        assert client.work_schedule_read("2026-12-08", "2026-12-08", project=proj_ref) == (
            ref["after_updates_read"]["project"]
        )
        assert client.work_schedule_read("2026-12-12", "2026-12-12", user=user_ref) == (
            ref["after_updates_read"]["user"]
        )
        for owner_field, owner in (("project", proj_ref), ("user", user_ref)):
            for rule in client.find("WorkDayRule", [[owner_field, "is", owner]], ["id"]):
                client.delete("WorkDayRule", rule["id"])

        # 4. recalculate_field="duration" vs "due_date" on unsplit, split, and milestone tasks
        tasks = []
        for spec in ref["task_specs"]:
            task = client.create(
                "Task", {"project": proj_ref, "content": f"ws {spec['label']}", **spec["initial"]},
            )
            created_tasks.append(task["id"])
            if spec["splits"]:
                client.update("Task", task["id"], {"splits": spec["splits"]})
            tasks.append((spec["label"], task["id"]))

        def snapshot_tasks():
            """Read scheduling fields for all replay tasks."""
            return {
                label: {
                    field: client.find_one("Task", [["id", "is", tid]], fields)[field]
                    for field in fields
                }
                for label, tid in tasks
            }

        client.work_schedule_update(
            "2026-12-09", False, description="synthetic dur off",
            project=proj_ref, recalculate_field="duration",
        )
        assert snapshot_tasks() == ref["after_dur_off"]
        client.work_schedule_update(
            "2026-12-09", True, description="synthetic dur on",
            project=proj_ref, recalculate_field="duration",
        )
        assert snapshot_tasks() == ref["after_dur_on"]
        client.work_schedule_update(
            "2026-12-09", False, description="synthetic due off",
            project=proj_ref, recalculate_field="due_date",
        )
        assert snapshot_tasks() == ref["after_due_off"]

        # 5. Validation faults
        fault_calls = {
            "read_reversed": (
                "work_schedule_read",
                {"start_date": "2026-12-10", "end_date": "2026-12-08", "project": None, "user": None},
            ),
            "read_bad_format": (
                "work_schedule_read",
                {"start_date": "bad", "end_date": "2026-12-08", "project": None, "user": None},
            ),
            "read_invalid_date": (
                "work_schedule_read",
                {"start_date": "2026-12-08", "end_date": "2026-02-30", "project": None, "user": None},
            ),
            "read_wrong_project_type": (
                "work_schedule_read",
                {"start_date": "2026-12-08", "end_date": "2026-12-08",
                 "project": {"type": "Shot", "id": 1}, "user": None},
            ),
            "read_missing_project_id": (
                "work_schedule_read",
                {"start_date": "2026-12-08", "end_date": "2026-12-08",
                 "project": {"type": "Project"}, "user": None},
            ),
            "update_both_owners": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": False, "description": None,
                 "project": proj_ref, "user": user_ref, "recalculate_field": None},
            ),
            "update_bad_recalc": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": False, "description": None,
                 "project": proj_ref, "user": None, "recalculate_field": "start_date"},
            ),
            "update_bad_working": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": "yes", "description": None,
                 "project": proj_ref, "user": None, "recalculate_field": None},
            ),
            "update_missing_project": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": False, "description": None,
                 "project": {"type": "Project", "id": 99999999}, "user": None,
                 "recalculate_field": None},
            ),
            "update_missing_user": (
                "work_schedule_update",
                {"date": "2026-12-09", "working": False, "description": None,
                 "project": None, "user": {"type": "HumanUser", "id": 99999999},
                 "recalculate_field": None},
            ),
        }
        for case in ref["error_cases"]:
            method, params = fault_calls[case["label"]]
            with pytest.raises(Fault) as exc_info:
                client._call_rpc(method, params)
            expected_prefix = case["error"].splitlines()[0]
            assert str(exc_info.value).splitlines()[0] == expected_prefix
    finally:
        for tid in created_tasks:
            try:
                client.update("Task", tid, {"splits": None})
            except Fault:
                pass
            client.delete("Task", tid)
        for owner_field, owner in (("project", proj_ref), ("user", user_ref)):
            for rule in client.find("WorkDayRule", [[owner_field, "is", owner]], ["id"]):
                client.delete("WorkDayRule", rule["id"])
        for rule_id in created_rules:
            try:
                client.delete("WorkDayRule", rule_id)
            except Fault:
                pass
        client.delete("HumanUser", user["id"])
        client.delete("Project", project["id"])


def test_work_schedule_studio_update(client):
    """Support studio-wide work_schedule_update and restore the work week when its rule is removed."""
    try:
        res = client.work_schedule_update("2099-01-05", False, description="  Studio Break  ")
        assert res == {
            "date": "2099-01-05", "working": False, "description": "Studio Break",
            "project": None, "user": None,
        }
        assert client.work_schedule_read("2099-01-05", "2099-01-05") == {
            "2099-01-05": {
                "working": False, "description": "Studio Break", "reason": "STUDIO_EXCEPTION",
            },
        }
        # Replacing the same studio date updates the global rule cleanly.
        res2 = client.work_schedule_update("2099-01-05", True, description="Back to work")
        assert res2["working"] is True
        assert client.work_schedule_read("2099-01-05", "2099-01-05") == {
            "2099-01-05": {
                "working": True, "description": "Back to work", "reason": "STUDIO_EXCEPTION",
            },
        }
    finally:
        for rule in client.find(
            "WorkDayRule",
            [["start_date", "is", "2099-01-05"], ["end_date", "is", "2099-01-05"]],
            ["id"],
        ):
            client.delete("WorkDayRule", rule["id"])
    assert client.work_schedule_read("2099-01-05", "2099-01-05") == {
        "2099-01-05": {"working": True, "description": None, "reason": "STUDIO_WORK_WEEK"},
    }


def test_task_schedule_combined_project_user_rule(client, snapshot):
    """Apply combined rules only to matching assignments, including lifecycle and precedence."""
    project = snapshot["seed"]["project"]
    other_project = snapshot["seed"]["entities"]["secondary_project"]
    user, other_user = [snapshot["seed"]["entities"][key] for key in ("recipient", "second_recipient")]
    tasks = []
    rules = []
    try:
        for owner, assignees in ((project, [user]), (project, [other_user]),
                                 (other_project, [user]), (project, [])):
            tasks.append(client.create("Task", {
                "project": owner, "content": "combined calendar rule",
                "task_assignees": assignees, "start_date": "2026-12-07", "duration": 1440,
            }))

        def due_dates():
            """Read the tasks' current end dates after a rule mutation."""
            return [client.find_one("Task", [["id", "is", task["id"]]], ["due_date"])["due_date"]
                    for task in tasks]

        assert due_dates() == ["2026-12-09"] * 4
        combined = client.create("WorkDayRule", {
            "project": project, "user": user, "day_of_week": 3, "working": False, "precedence": 1,
        })
        rules.append(combined)
        assert due_dates() == ["2026-12-10", "2026-12-09", "2026-12-09", "2026-12-09"]
        assert client.delete("WorkDayRule", combined["id"])
        assert due_dates() == ["2026-12-09"] * 4
        assert client.revive("WorkDayRule", combined["id"])
        assert due_dates()[0] == "2026-12-10"
        other = client.create("WorkDayRule", {
            "user": user, "day_of_week": 3, "working": True, "precedence": 1,
        })
        rules.append(other)
        assert due_dates()[0] == "2026-12-10"
        stronger = client.create("WorkDayRule", {
            "user": user, "day_of_week": 3, "working": True, "precedence": 2,
        })
        rules.append(stronger)
        assert due_dates()[0] == "2026-12-09"
    finally:
        for task in tasks:
            client.delete("Task", task["id"])
        for rule in reversed(rules):
            client.delete("WorkDayRule", rule["id"])


def test_split_task_noop_assignee_update_reflows(client, snapshot):
    """Reflow split dates even when the submitted assignment leaves links unchanged."""
    project = snapshot["seed"]["project"]
    user = snapshot["seed"]["entities"]["recipient"]
    task = client.create("Task", {
        "project": project, "content": "split no-op assignee", "task_assignees": [user],
    })
    try:
        client.update("Task", task["id"], {"splits": [
            {"start": "2026-12-07", "end": "2026-12-08"},
            {"start": "2026-12-14", "end": "2026-12-15"},
        ]})
        for mode, assignees in (("set", [user]), ("add", [user]), ("remove", [])):
            client.update("Task", task["id"], {"task_assignees": assignees},
                          multi_entity_update_modes={"task_assignees": mode})
            saved = client.find_one("Task", [["id", "is", task["id"]]],
                                    ["splits", "split_durations", "duration"])
            assert saved["splits"] == [
                {"start": "2026-12-07", "end": "2026-12-08"},
                {"start": "2026-12-12", "end": "2026-12-15"},
            ]
            assert saved["split_durations"] == [2, 3, 2]
            assert saved["duration"] == 1920
    finally:
        client.update("Task", task["id"], {"splits": None})
        client.delete("Task", task["id"])
