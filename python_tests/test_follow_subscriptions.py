"""Integration tests for Shotgun's follow and user subscription APIs.

Verifies ``follow``, ``unfollow``, ``followers``, ``following``,
``user_subscriptions_read``, and ``user_subscriptions_create`` through
``shotgun_api3`` against a live ``fake-sg`` server built from the standard
schema, including fault messages, retirement/revival visibility, and automatic
follow side effects on Tasks, Notes, and Replies.
"""

from __future__ import annotations

import json
import urllib.request
from pathlib import Path

import fake_sg
import pytest
from shotgun_api3 import Fault, Shotgun

from python_tests.test_standard_mutations import build_database


def raw_rpc(base_url: str, auth: dict, method: str, params) -> tuple[int, dict]:
    """Send a raw JSON-RPC POST request so tests can inspect exact envelopes and error codes."""
    payload = {
        "method_name": method,
        "params": [auth] if params is None else [auth, params],
    }
    request = urllib.request.Request(
        f"{base_url}/api3/json",
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(request) as response:
        return response.status, json.loads(response.read().decode("utf-8"))


@pytest.fixture()
def sg_env(tmp_path: Path):
    """Start a fresh fake-sg server populated with users, groups, projects, and shots."""
    db_path = tmp_path / "follow_subs.sqlite"
    build_database(db_path)
    port = fake_sg.start_server(str(db_path))
    base_url = f"http://127.0.0.1:{port}"
    admin_sg = Shotgun(base_url, script_name="setup", api_key="key")

    caller = admin_sg.create(
        "HumanUser",
        {
            "login": "caller-user",
            "name": "Caller User",
            "email": "caller@example.com",
            "sg_status_list": "act",
        },
    )
    sg = Shotgun(base_url, login="caller-user", password="secret")
    auth = {"user_login": "caller-user", "user_password": "secret"}
    return sg, base_url, auth, caller


def test_follow_unfollow_followers_and_following(sg_env):
    """Verify basic follow, unfollow, followers, and following behavior and response shapes."""
    sg, base_url, auth, _caller = sg_env
    proj1 = sg.create("Project", {"name": "Proj 1"})
    proj2 = sg.create("Project", {"name": "Proj 2"})
    proj_arch = sg.create("Project", {"name": "Proj Archived", "archived": True})

    u1 = sg.create(
        "HumanUser",
        {"login": "u1", "name": "Zebra User", "sg_status_list": "act"},
    )
    u2 = sg.create(
        "HumanUser",
        {"login": "u2", "name": "Alpha User", "sg_status_list": "dis"},
    )
    u3 = sg.create(
        "HumanUser",
        {"login": "u3", "name": "Middle User", "sg_status_list": "act"},
    )

    shot1 = sg.create("Shot", {"code": "SH010", "project": proj1})
    shot2 = sg.create("Shot", {"code": "SH020", "project": proj2})
    shot_arch = sg.create("Shot", {"code": "SH030", "project": proj_arch})
    asset1 = sg.create("Asset", {"code": "AS010", "project": proj1})
    task1 = sg.create("Task", {"content": "Anim", "project": proj1, "entity": shot1})
    tag1 = sg.create("Tag", {"name": "hero"})

    # Extra keys in user/entity dicts are stripped from the raw response, which has no "results" wrapper.
    status, raw_follow = raw_rpc(
        base_url,
        auth,
        "follow",
        {
            "user": {"type": "HumanUser", "id": u1["id"], "name": "Ignored", "extra": 1},
            "entity": {"type": "Shot", "id": shot1["id"], "name": "IgnoredShot"},
        },
    )
    assert status == 200
    assert raw_follow == {
        "followed": True,
        "user": {"type": "HumanUser", "id": u1["id"]},
        "entity": {"type": "Shot", "id": shot1["id"]},
    }

    # Following again is idempotent and does not change updated_at.
    shot_before = sg.find_one("Shot", [["id", "is", shot1["id"]]], ["updated_at"])
    user_before = sg.find_one("HumanUser", [["id", "is", u1["id"]]], ["updated_at"])
    assert sg.follow(u1, shot1) == {
        "followed": True,
        "user": {"type": "HumanUser", "id": u1["id"]},
        "entity": {"type": "Shot", "id": shot1["id"]},
    }
    shot_after = sg.find_one("Shot", [["id", "is", shot1["id"]]], ["updated_at"])
    user_after = sg.find_one("HumanUser", [["id", "is", u1["id"]]], ["updated_at"])
    assert shot_before["updated_at"] == shot_after["updated_at"]
    assert user_before["updated_at"] == user_after["updated_at"]

    # Unfollow returns bare envelope without "results" and is idempotent.
    status, raw_unfollow = raw_rpc(
        base_url,
        auth,
        "unfollow",
        {
            "user": {"type": "HumanUser", "id": u1["id"], "extra": "x"},
            "entity": {"type": "Shot", "id": shot1["id"], "extra": "y"},
        },
    )
    assert status == 200
    assert raw_unfollow == {
        "unfollowed": True,
        "user": {"type": "HumanUser", "id": u1["id"]},
        "entity": {"type": "Shot", "id": shot1["id"]},
    }
    assert sg.unfollow(u1, shot1)["unfollowed"] is True
    assert sg.followers(shot1) == []

    # followers() preserves follow order and returns Shotgun's full follower dict shape.
    sg.follow(u3, shot1)
    sg.follow(u1, shot1)
    sg.follow(u2, shot1)
    followers = sg.followers(shot1)
    assert [f["id"] for f in followers] == [u3["id"], u1["id"], u2["id"]]
    assert [f["name"] for f in followers] == ["Middle User", "Zebra User", "Alpha User"]
    assert [f["status"] for f in followers] == ["act", "act", "dis"]
    for entry in followers:
        assert entry["type"] == "HumanUser"
        assert entry["valid"] == "valid"

    # following() returns {"type", "id"} sorted by (type, id) and supports project/entity_type filters.
    for target in (shot2, shot_arch, asset1, task1, proj1, u2, tag1):
        sg.follow(u1, target)

    all_following = sg.following(u1)
    assert all_following == [
        {"type": "Asset", "id": asset1["id"]},
        {"type": "HumanUser", "id": u2["id"]},
        {"type": "Project", "id": proj1["id"]},
        {"type": "Shot", "id": shot1["id"]},
        {"type": "Shot", "id": shot2["id"]},
        {"type": "Shot", "id": shot_arch["id"]},
        {"type": "Tag", "id": tag1["id"]},
        {"type": "Task", "id": task1["id"]},
    ]
    assert sg.following(u1, project=proj1) == [
        {"type": "Asset", "id": asset1["id"]},
        {"type": "Shot", "id": shot1["id"]},
        {"type": "Task", "id": task1["id"]},
    ]
    assert sg.following(u1, project=proj2) == [{"type": "Shot", "id": shot2["id"]}]
    assert sg.following(u1, project=proj_arch) == [{"type": "Shot", "id": shot_arch["id"]}]
    assert sg.following(u1, entity_type="Shot") == [
        {"type": "Shot", "id": shot1["id"]},
        {"type": "Shot", "id": shot2["id"]},
        {"type": "Shot", "id": shot_arch["id"]},
    ]
    assert sg.following(u1, project=proj1, entity_type="Shot") == [
        {"type": "Shot", "id": shot1["id"]}
    ]
    assert sg.following(u1, project=proj1, entity_type="Project") == []
    assert sg.following(u1, project=proj1, entity_type="HumanUser") == []


def test_follow_retirement_and_revival_side_effects(sg_env):
    """Verify follow visibility across direct and cascaded entity/user retirements and revivals."""
    sg, _base_url, _auth, _caller = sg_env
    proj = sg.create("Project", {"name": "Retire Proj"})
    proj_ret = sg.create("Project", {"name": "Cascade Retire Proj"})
    u1 = sg.create("HumanUser", {"login": "ret_u1", "name": "Ret U1"})
    u2 = sg.create("HumanUser", {"login": "ret_u2", "name": "Ret U2"})
    u3 = sg.create("HumanUser", {"login": "ret_u3", "name": "Ret U3"})
    shot1 = sg.create("Shot", {"code": "RSH01", "project": proj})
    shot2 = sg.create("Shot", {"code": "RSH02", "project": proj})
    shot_cascade = sg.create("Shot", {"code": "RSH03", "project": proj_ret})
    asset1 = sg.create("Asset", {"code": "RAS01", "project": proj})

    sg.follow(u3, shot1)
    sg.follow(u1, shot1)
    sg.follow(u2, shot1)
    sg.follow(u1, shot2)
    sg.follow(u1, shot_cascade)

    # Retiring u3 hides u3 from followers(shot1) and hides prior follows in following(u3).
    sg.delete("HumanUser", u3["id"])
    assert [f["id"] for f in sg.followers(shot1)] == [u1["id"], u2["id"]]
    assert sg.following(u3) == []

    # Following a new entity as a retired user succeeds and shows in following(u3).
    assert sg.follow(u3, asset1)["followed"] is True
    assert sg.following(u3) == [{"type": "Asset", "id": asset1["id"]}]

    # Reviving u3 restores u3 in followers(shot1) at the end of the order.
    sg.revive("HumanUser", u3["id"])
    assert [f["id"] for f in sg.followers(shot1)] == [u1["id"], u2["id"], u3["id"]]

    # Retiring shot2 hides it from following(u1) and clears followers(shot2).
    sg.delete("Shot", shot2["id"])
    assert sg.followers(shot2) == []
    assert {"type": "Shot", "id": shot2["id"]} not in sg.following(u1, entity_type="Shot")

    # Reviving shot2 without unfollowing restores the follow.
    sg.revive("Shot", shot2["id"])
    assert {"type": "Shot", "id": shot2["id"]} in sg.following(u1, entity_type="Shot")

    # Unfollowing a retired entity removes the follow permanently across revival.
    sg.delete("Shot", shot2["id"])
    assert sg.unfollow(u1, shot2)["unfollowed"] is True
    sg.revive("Shot", shot2["id"])
    assert {"type": "Shot", "id": shot2["id"]} not in sg.following(u1, entity_type="Shot")

    # Retiring a Project hides its cascade-retired Shots and makes project-filtered following empty.
    sg.delete("Project", proj_ret["id"])
    assert sg.following(u1, project=proj_ret) == []
    assert {"type": "Shot", "id": shot_cascade["id"]} not in sg.following(u1)

    sg.revive("Project", proj_ret["id"])
    assert sg.following(u1, project=proj_ret) == [{"type": "Shot", "id": shot_cascade["id"]}]


def test_auto_follow_side_effects_on_tasks_notes_and_replies(sg_env):
    """Verify automatic follow/unfollow side effects on Task, Note, Reply, and Version writes."""
    sg, _base_url, _auth, caller = sg_env
    proj = sg.create("Project", {"name": "AutoFollow Proj"})
    u1 = sg.create("HumanUser", {"login": "af_u1", "name": "AF U1"})
    u2 = sg.create("HumanUser", {"login": "af_u2", "name": "AF U2"})
    grp = sg.create("Group", {"code": "af_grp", "users": [u1]})
    shot = sg.create("Shot", {"code": "AF010", "project": proj})

    # Task creation with task_assignees auto-follows assignee, not the parent Shot.
    t1 = sg.create("Task", {"content": "T1", "project": proj, "entity": shot, "task_assignees": [u1]})
    assert [f["id"] for f in sg.followers(t1)] == [u1["id"]]
    assert sg.followers(shot) == []

    # Unassigning unfollows even if the user manually followed the Task earlier.
    t2 = sg.create("Task", {"content": "T2", "project": proj, "entity": shot})
    sg.follow(u1, t2)
    sg.update("Task", t2["id"], {"task_assignees": [u1]})
    assert [f["id"] for f in sg.followers(t2)] == [u1["id"]]
    sg.update("Task", t2["id"], {"task_assignees": []})
    assert sg.followers(t2) == []

    # Group assignment expands members on Task update; editing Group.users does not retroactively follow.
    sg.update("Task", t2["id"], {"task_assignees": [grp]})
    assert [f["id"] for f in sg.followers(t2)] == [u1["id"]]
    sg.update("Group", grp["id"], {"users": [u1, u2]})
    assert [f["id"] for f in sg.followers(t2)] == [u1["id"]]
    sg.update("Task", t2["id"], {"task_assignees": []})
    assert sg.followers(t2) == []

    # Removing direct u1 while u1 remains in assigned Group keeps u1 following.
    sg.update("Task", t2["id"], {"task_assignees": [u1, grp]})
    assert {f["id"] for f in sg.followers(t2)} == {u1["id"], u2["id"]}
    sg.update("Task", t2["id"], {"task_assignees": [grp]})
    assert {f["id"] for f in sg.followers(t2)} == {u1["id"], u2["id"]}

    # multi_entity_update_modes add / remove auto-follow and auto-unfollow.
    sg.update("Task", t2["id"], {"task_assignees": []})
    sg.update("Task", t2["id"], {"task_assignees": [u1]}, multi_entity_update_modes={"task_assignees": "add"})
    assert [f["id"] for f in sg.followers(t2)] == [u1["id"]]
    sg.update("Task", t2["id"], {"task_assignees": [u1]}, multi_entity_update_modes={"task_assignees": "remove"})
    assert sg.followers(t2) == []

    # task_reviewers does not auto-follow.
    t_rev = sg.create("Task", {"content": "TRev", "project": proj, "entity": shot, "task_reviewers": [u2]})
    assert sg.followers(t_rev) == []

    # Note creation auto-follows caller (created_by) and addressings_to / addressings_cc (including Groups).
    n1 = sg.create("Note", {"subject": "N1", "project": proj, "user": u1})
    assert [f["id"] for f in sg.followers(n1)] == [caller["id"]]
    sg.update("Note", n1["id"], {"addressings_to": [u2]})
    assert {f["id"] for f in sg.followers(n1)} == {caller["id"], u2["id"]}
    # Removing from addressings_to does NOT unfollow.
    sg.update("Note", n1["id"], {"addressings_to": []})
    assert {f["id"] for f in sg.followers(n1)} == {caller["id"], u2["id"]}

    n2 = sg.create(
        "Note",
        {"subject": "N2", "project": proj, "addressings_cc": [grp]},
    )
    assert {f["id"] for f in sg.followers(n2)} == {caller["id"], u1["id"], u2["id"]}

    # Creating a Reply on a Note auto-follows the Reply's user on the parent Note.
    n3 = sg.create("Note", {"subject": "N3", "project": proj})
    assert [f["id"] for f in sg.followers(n3)] == [caller["id"]]
    sg.create("Reply", {"entity": n3, "content": "Hello", "user": u2})
    assert {f["id"] for f in sg.followers(n3)} == {caller["id"], u2["id"]}

    # Version creation with user does not auto-follow.
    v1 = sg.create("Version", {"code": "V1", "project": proj, "user": u1})
    assert sg.followers(v1) == []


def test_follow_api_validation_faults(sg_env):
    """Verify exact Shotgun validation fault messages and error code 103."""
    sg, base_url, auth, _caller = sg_env
    proj = sg.create("Project", {"name": "Fault Proj"})
    u1 = sg.create("HumanUser", {"login": "flt_u1", "name": "Fault U1"})
    grp = sg.create("Group", {"code": "flt_grp"})
    shot = sg.create("Shot", {"code": "FLT01", "project": proj})

    # Invalid user type across follow, unfollow, following.
    for method, extra in (
        ("follow", {"entity": shot}),
        ("unfollow", {"entity": shot}),
        ("following", {}),
    ):
        _, resp = raw_rpc(base_url, auth, method, {"user": grp, **extra})
        assert resp == {
            "exception": True,
            "error_code": 103,
            "message": f"API {method}() invalid user type. Must be HumanUser. Found: Group",
        }

    # Missing / non-object entity hashes.
    for method in ("follow", "unfollow", "followers", "following"):
        _, resp = raw_rpc(base_url, auth, method, {})
        assert resp == {
            "exception": True,
            "error_code": 103,
            "message": f"API {method}() invalid/missing entity hash:\nnil",
        }

    # Nonexistent user / entity / project messages.
    _, resp = raw_rpc(
        base_url, auth, "follow", {"user": {"type": "HumanUser", "id": 999999}, "entity": shot}
    )
    assert resp["error_code"] == 103
    assert resp["message"] == "API follow() user not found: HumanUser 999999"

    _, resp = raw_rpc(
        base_url, auth, "follow", {"user": u1, "entity": {"type": "Shot", "id": 999999}}
    )
    assert resp["error_code"] == 103
    assert resp["message"] == f"API follow() entity not found: Shot {u1['id']}"

    _, resp = raw_rpc(
        base_url, auth, "unfollow", {"user": u1, "entity": {"type": "Shot", "id": 999999}}
    )
    assert resp["error_code"] == 103
    assert resp["message"] == f"API unfollow() entity not found: Shot {u1['id']}"

    _, resp = raw_rpc(base_url, auth, "followers", {"entity": {"type": "Shot", "id": 999999}})
    assert resp["error_code"] == 103
    assert resp["message"] == "API followers() entity not found: Shot"

    _, resp = raw_rpc(base_url, auth, "following", {"user": u1, "entity_type": "NoSuchEntity"})
    assert resp["error_code"] == 103
    assert resp["message"].startswith('API following() invalid/missing \'type\' string:\n"NoSuchEntity"\nValid types:\n')

    _, resp = raw_rpc(base_url, auth, "following", {"user": u1, "project": shot})
    assert resp == {
        "exception": True,
        "error_code": 103,
        "message": "API following() invalid project type. Must be Project. Found: Shot",
    }

    _, resp = raw_rpc(
        base_url, auth, "following", {"user": u1, "project": {"type": "Project", "id": 999999}}
    )
    assert resp == {
        "exception": True,
        "error_code": 103,
        "message": "API following() project not found: Project 999999",
    }


def test_user_subscriptions_read_and_create(sg_env):
    """Verify user_subscriptions_create and user_subscriptions_read storage, retirement, and validation."""
    sg, base_url, auth, _caller = sg_env
    u1 = sg.create("HumanUser", {"login": "sub_u1", "name": "Sub U1"})
    u2 = sg.create("HumanUser", {"login": "sub_u2", "name": "Sub U2"})
    u3 = sg.create("HumanUser", {"login": "sub_u3", "name": "Sub U3"})

    assert sg.user_subscriptions_read() == []

    # Assign single string, array of strings, and None.
    assert (
        sg.user_subscriptions_create(
            [
                {"humanUserId": u2["id"], "subscription": ["flex", "pro"]},
                {"humanUserId": u1["id"], "subscription": "standard"},
                {"humanUserId": u3["id"], "subscription": None},
            ]
        )
        is True
    )

    # Results are sorted by humanUserId.
    assert sg.user_subscriptions_read() == [
        {"humanUserId": u1["id"], "subscription": "standard"},
        {"humanUserId": u2["id"], "subscription": ["flex", "pro"]},
        {"humanUserId": u3["id"], "subscription": None},
    ]

    # Updating an existing user's subscription overwrites the previous value.
    assert sg.user_subscriptions_create([{"humanUserId": u1["id"], "subscription": None}]) is True
    assert sg.user_subscriptions_read() == [
        {"humanUserId": u1["id"], "subscription": None},
        {"humanUserId": u2["id"], "subscription": ["flex", "pro"]},
        {"humanUserId": u3["id"], "subscription": None},
    ]

    # Retiring a user hides their subscription; reviving restores it.
    sg.delete("HumanUser", u2["id"])
    assert sg.user_subscriptions_read() == [
        {"humanUserId": u1["id"], "subscription": None},
        {"humanUserId": u3["id"], "subscription": None},
    ]
    sg.revive("HumanUser", u2["id"])
    assert sg.user_subscriptions_read() == [
        {"humanUserId": u1["id"], "subscription": None},
        {"humanUserId": u2["id"], "subscription": ["flex", "pro"]},
        {"humanUserId": u3["id"], "subscription": None},
    ]

    # Validation faults roll back the whole batch.
    with pytest.raises(Fault, match="user not found: HumanUser 999999"):
        sg.user_subscriptions_create(
            [
                {"humanUserId": u1["id"], "subscription": "should-rollback"},
                {"humanUserId": 999999, "subscription": "bad"},
            ]
        )
    assert sg.user_subscriptions_read()[0] == {"humanUserId": u1["id"], "subscription": None}

    with pytest.raises(Fault, match="invalid 'subscription' value"):
        sg.user_subscriptions_create([{"humanUserId": u1["id"], "subscription": 123}])

    _, resp = raw_rpc(base_url, auth, "user_subscriptions_create", {"users": "not-a-list"})
    assert resp == {
        "exception": True,
        "error_code": 103,
        "message": "API user_subscriptions_create() 'users' must be an array.",
    }
