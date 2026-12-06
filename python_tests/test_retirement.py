"""Check delete and revive, and the retirement cascades the reference server applies.

Covers which dependents retire automatically with their parents, which are
restored on revival, uniqueness checks on revival, and batch rollback.
"""

import sqlite3

import pytest
from shotgun_api3.shotgun import Fault


def test_asset_retirement_restores_only_automatically_retired_dependents(client, snapshot):
    """Cascade to dependent tasks, versions, and notes without reviving manual retirements."""
    project = snapshot["seed"]["project"]
    first = client.create("Asset", {"project": project, "code": "cascade first"})
    second = client.create("Asset", {"project": project, "code": "cascade second"})
    task = client.create("Task", {"project": project, "content": "cascade task", "entity": first})
    moved = client.create("Task", {"project": project, "content": "moved task", "entity": first})
    manual = client.create("Task", {"project": project, "content": "manual task", "entity": first})
    version = client.create("Version", {"project": project, "code": "cascade version", "entity": first})
    note = client.create("Note", {"project": project, "subject": "cascade note", "note_links": [first]})
    shared = client.create("Note", {"project": project, "subject": "shared note", "note_links": [first, second]})
    try:
        assert client.delete("Task", manual["id"])
        assert client.delete("Asset", first["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]]) is None
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        client.update("Task", moved["id"], {"entity": second})
        assert client.find_one("Note", [["id", "is", shared["id"]]])
        assert client.revive("Asset", first["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
        assert client.find_one("Task", [["id", "is", manual["id"]]], retired_only=True)
        assert client.find_one("Task", [["id", "is", moved["id"]]], retired_only=True)
        assert client.delete("Asset", first["id"])
        assert client.delete("Asset", second["id"])
        assert client.find_one("Note", [["id", "is", shared["id"]]], retired_only=True)
        assert client.revive("Asset", first["id"])
        assert client.find_one("Note", [["id", "is", shared["id"]]])
    finally:
        client.revive("Asset", first["id"])
        client.revive("Asset", second["id"])
        for kind, row in [("Note", note), ("Note", shared), ("Task", task), ("Task", moved),
                          ("Task", manual), ("Version", version), ("Asset", first), ("Asset", second)]:
            client.delete(kind, row["id"])


def test_version_and_note_retirement_cascades_to_replies(client, snapshot):
    """Restore replies only when their parent Note automatically becomes active."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "reply cascade"})
    first = client.create("Version", {"project": project, "code": "first", "entity": asset})
    second = client.create("Version", {"project": project, "code": "second"})
    note = client.create("Note", {"project": project, "subject": "shared", "note_links": [first, second]})
    reply = client.create("Reply", {"entity": note, "content": "active"})
    manual = client.create("Reply", {"entity": note, "content": "independently retired"})

    def is_retired(kind, row):
        """Check the retirement state without relying on hidden references."""
        return client.find_one(kind, [["id", "is", row["id"]]], retired_only=True) is not None

    try:
        assert client.delete("Reply", manual["id"])
        assert client.delete("Asset", asset["id"])
        assert is_retired("Version", first)
        assert not is_retired("Note", note)
        assert client.delete("Version", second["id"])
        assert is_retired("Note", note)
        assert is_retired("Reply", reply)
        assert client.revive("Asset", asset["id"])
        assert not is_retired("Note", note)
        assert not is_retired("Reply", reply)
        assert is_retired("Reply", manual)
        assert client.delete("Note", note["id"])
        assert is_retired("Reply", reply)
        assert client.revive("Note", note["id"])
        assert not is_retired("Reply", reply)
        assert is_retired("Reply", manual)
    finally:
        client.revive("Asset", asset["id"])
        client.revive("Version", second["id"])
        client.revive("Note", note["id"])
        for kind, row in [("Reply", reply), ("Reply", manual), ("Note", note),
                          ("Version", first), ("Version", second), ("Asset", asset)]:
            client.delete(kind, row["id"])


def test_note_reply_retirement_rolls_back_with_batch(client, snapshot):
    """A later batch fault rolls back cascaded Note and Reply retirements."""
    project = snapshot["seed"]["project"]
    version = client.create("Version", {"project": project, "code": "batch cascade"})
    note = client.create("Note", {"project": project, "subject": "batch", "note_links": [version]})
    reply = client.create("Reply", {"entity": note, "content": "batch"})
    try:
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "delete", "entity_type": "Version", "entity_id": version["id"]},
                {"request_type": "delete", "entity_type": "Version", "entity_id": 2_000_000_000},
            ])
        for kind, row in [("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        for kind, row in [("Reply", reply), ("Note", note), ("Version", version)]:
            client.delete(kind, row["id"])


def test_reply_deletion_requires_active_parent(client, snapshot):
    """Match delete faults for orphaned Replies while allowing revival and repeated delete."""
    project = snapshot["seed"]["project"]
    note = client.create("Note", {"project": project, "subject": "reply parent"})
    reply = client.create("Reply", {"content": "orphan"})
    message = (
        f"API delete() CRUD ERROR #10: Delete failed for [Reply with id={reply['id']}]: "
        "undefined method 'reflect_on_association' for class NilClass"
    )
    try:
        with pytest.raises(Fault) as error:
            client.delete("Reply", reply["id"])
        assert str(error.value) == message
        assert client.find_one("Reply", [["id", "is", reply["id"]]])
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Note", "entity_id": note["id"],
                 "data": {"subject": "rolled back"}},
                {"request_type": "delete", "entity_type": "Reply", "entity_id": reply["id"]},
            ])
        assert client.find_one("Note", [["id", "is", note["id"]]], ["subject"])["subject"] == "reply parent"
        client.update("Reply", reply["id"], {"entity": note})
        assert client.delete("Reply", reply["id"])
        client.update("Reply", reply["id"], {"entity": None})
        assert client.delete("Reply", reply["id"]) is False
        assert client.revive("Reply", reply["id"])
        client.update("Reply", reply["id"], {"entity": note})
        assert client.delete("Note", note["id"])
        assert client.revive("Reply", reply["id"])
        with pytest.raises(Fault) as error:
            client.delete("Reply", reply["id"])
        assert str(error.value) == message
        assert client.revive("Note", note["id"])
        assert client.delete("Reply", reply["id"])
    finally:
        client.revive("Note", note["id"])
        client.update("Reply", reply["id"], {"entity": note})
        client.delete("Reply", reply["id"])
        client.delete("Note", note["id"])


@pytest.mark.parametrize("parent_kind", ["Asset", "Project"])
def test_nested_retirement_cascades_through_version_and_note(client, parent_kind):
    """Cascade an Asset or Project lifecycle through a Version, Note, and Reply."""
    project = client.create("Project", {"name": "nested retirement"})
    asset = client.create("Asset", {"project": project, "code": "nested retirement"})
    version = client.create("Version", {"project": project, "code": "nested", "entity": asset})
    note = client.create("Note", {"project": project, "subject": "nested", "note_links": [version]})
    reply = client.create("Reply", {"entity": note, "content": "nested"})
    parent = asset if parent_kind == "Asset" else project
    try:
        assert client.delete(parent_kind, parent["id"])
        for kind, row in [("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive(parent_kind, parent["id"])
        for kind, row in [("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive(parent_kind, parent["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Version", version),
                          ("Asset", asset), ("Project", project)]:
            client.delete(kind, row["id"])


def test_note_links_to_retired_tasks_block_automatic_retirement(client, snapshot):
    """Keep a Note active when a hidden, retired Task is still linked to it."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "mixed links"})
    task = client.create("Task", {"project": project, "content": "mixed links"})
    note = client.create("Note", {"project": project, "subject": "mixed", "note_links": [asset, task]})
    try:
        assert client.delete("Task", task["id"])
        assert client.delete("Asset", asset["id"])
        assert client.find_one("Note", [["id", "is", note["id"]]])
    finally:
        client.revive("Task", task["id"])
        client.revive("Asset", asset["id"])
        for kind, row in [("Note", note), ("Task", task), ("Asset", asset)]:
            client.delete(kind, row["id"])


def test_sequence_note_retirement_respects_other_links(client, snapshot):
    """Retire Notes only after their linked Sequence and Asset are both retired."""
    project = snapshot["seed"]["project"]
    sequence = client.create("Sequence", {"project": project, "code": "mixed links"})
    asset = client.create("Asset", {"project": project, "code": "mixed links"})
    note = client.create("Note", {"project": project, "subject": "mixed", "note_links": [sequence, asset]})
    reply = client.create("Reply", {"entity": note, "content": "mixed"})
    try:
        assert client.delete("Sequence", sequence["id"])
        assert client.find_one("Note", [["id", "is", note["id"]]])
        assert client.delete("Asset", asset["id"])
        for child_kind, row in [("Note", note), ("Reply", reply)]:
            assert client.find_one(child_kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive("Sequence", sequence["id"])
        for kind, row in [("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive("Sequence", sequence["id"])
        client.revive("Asset", asset["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Sequence", sequence), ("Asset", asset)]:
            client.delete(kind, row["id"])


def test_sequence_retirement_cascades_through_task_and_version(client, snapshot):
    """Restore Sequence dependents without reviving an independently retired Task."""
    project = snapshot["seed"]["project"]
    sequence = client.create("Sequence", {"project": project, "code": "sequence cascade"})
    task = client.create("Task", {"project": project, "content": "active", "entity": sequence})
    manual = client.create("Task", {"project": project, "content": "manual", "entity": sequence})
    version = client.create("Version", {"project": project, "code": "version", "entity": sequence})
    note = client.create("Note", {"project": project, "subject": "version", "note_links": [version]})
    reply = client.create("Reply", {"entity": note, "content": "version"})
    try:
        assert client.delete("Task", manual["id"])
        assert client.delete("Sequence", sequence["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive("Sequence", sequence["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
        assert client.find_one("Task", [["id", "is", manual["id"]]], retired_only=True)
    finally:
        client.revive("Sequence", sequence["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Version", version),
                          ("Task", task), ("Task", manual), ("Sequence", sequence)]:
            client.delete(kind, row["id"])


@pytest.mark.parametrize(("parent_kind", "retire_version"), [
    ("Episode", True), ("Playlist", False), ("Cut", False),
    ("MocapPass", True), ("Routine", True), ("Performer", True),
    ("PublishedFile", True), ("Composition", False), ("CutItem", False),
    ("Booking", False), ("TimeLog", False), ("Attachment", False),
    ("FilesystemLocation", True), ("PipelineConfiguration", True),
])
def test_additional_parent_retirement_cascades(client, snapshot, parent_kind, retire_version):
    """Apply observed Task, Version, and Note retirement rules and restore dependents."""
    project = snapshot["seed"]["project"]
    extra = {"start_date": "2031-02-04", "end_date": "2031-02-06"} if parent_kind == "Booking" else {}
    parent = client.create(parent_kind, {"project": project, "code": "cascade parent", **extra})
    task = client.create("Task", {"project": project, "content": "cascade", "entity": parent})
    version = client.create("Version", {"project": project, "code": "cascade", "entity": parent})
    note = client.create("Note", {"project": project, "subject": "cascade", "note_links": [parent]})
    try:
        assert client.delete(parent_kind, parent["id"])
        for kind, row in [("Task", task), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert bool(client.find_one("Version", [["id", "is", version["id"]]], retired_only=True)) is retire_version
        assert client.revive(parent_kind, parent["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive(parent_kind, parent["id"])
        for kind, row in [("Note", note), ("Version", version), ("Task", task), (parent_kind, parent)]:
            client.delete(kind, row["id"])


@pytest.mark.parametrize(("parent_kind", "parent_data"), [
    ("Group", {"code": "cascade"}),
    ("HumanUser", {"name": "Cascade Parent"}),
    ("Department", {"name": "cascade"}),
    ("Tag", {"name": "cascade"}),
    ("Version", {"code": "cascade"}),
])
def test_nonproject_parent_retirement_cascades(client, snapshot, parent_kind, parent_data):
    """Retire linked Tasks and Notes, but not Versions, for additional parent types."""
    project = snapshot["seed"]["project"]
    if parent_kind == "Version":
        parent_data = {**parent_data, "project": project}
    parent = client.create(parent_kind, parent_data)
    task = client.create("Task", {"project": project, "content": "cascade", "entity": parent})
    version = client.create("Version", {"project": project, "code": "cascade", "entity": parent})
    note = client.create("Note", {"project": project, "subject": "cascade", "note_links": [parent]})
    try:
        assert client.delete(parent_kind, parent["id"])
        for kind, row in [("Task", task), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.find_one("Version", [["id", "is", version["id"]]])
        assert client.revive(parent_kind, parent["id"])
        for kind, row in [("Task", task), ("Version", version), ("Note", note)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive(parent_kind, parent["id"])
        for kind, row in [("Note", note), ("Version", version), ("Task", task), (parent_kind, parent)]:
            client.delete(kind, row["id"])


@pytest.mark.parametrize("kind", ["Department", "Booking"])
def test_linked_owner_retirement_cascades_to_note_and_reply(client, snapshot, kind):
    """Retire linked Notes and Replies when an observed owner is retired."""
    project = snapshot["seed"]["project"]
    data = {"name": "synthetic retirement"} if kind == "Department" else {
        "project": project, "code": "synthetic retirement",
        "start_date": "2031-02-04", "end_date": "2031-02-06",
    }
    owner = client.create(kind, data)
    note = client.create("Note", {"project": project, "subject": "owner", "note_links": [owner]})
    reply = client.create("Reply", {"entity": note, "content": "owner"})
    try:
        assert client.delete(kind, owner["id"])
        for child_kind, row in [("Note", note), ("Reply", reply)]:
            assert client.find_one(child_kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive(owner["type"], owner["id"])
        for child_kind, row in [("Note", note), ("Reply", reply)]:
            assert client.find_one(child_kind, [["id", "is", row["id"]]])
    finally:
        client.revive(owner["type"], owner["id"])
        for child_kind, row in [("Reply", reply), ("Note", note), (owner["type"], owner)]:
            client.delete(child_kind, row["id"])


@pytest.mark.parametrize("retire_user", [False, True])
def test_contract_retirement_cascades_to_task_and_version(client, snapshot, retire_user):
    """Retire and restore Contract-linked Tasks and Versions directly or through its user."""
    project = snapshot["seed"]["project"]
    user = client.create("HumanUser", {"name": "Contract Cascade"})
    contract = client.create("Contract", {"user": user, "start_date": "2031-02-04"})
    task = client.create("Task", {"project": project, "content": "cascade", "entity": contract})
    version = client.create("Version", {"project": project, "code": "cascade", "entity": contract})
    parent = user if retire_user else contract
    try:
        assert client.delete(parent["type"], parent["id"])
        for row in (task, version):
            assert client.find_one(row["type"], [["id", "is", row["id"]]], retired_only=True)
        assert client.revive(parent["type"], parent["id"])
        for row in (task, version):
            assert client.find_one(row["type"], [["id", "is", row["id"]]])
    finally:
        client.revive("HumanUser", user["id"])
        client.revive("Contract", contract["id"])
        for row in (version, task, contract, user):
            client.delete(row["type"], row["id"])


def test_contract_revival_requires_active_user_and_restores_notes(client, snapshot):
    """Keep the Contract and its dependents retired until its user can be revived."""
    project = snapshot["seed"]["project"]
    user = client.create("HumanUser", {"cached_display_name": "contract owner"})
    contract = client.create("Contract", {"code": "owned", "user": user, "start_date": "2031-02-01"})
    orphan = client.create("Contract", {"code": "ownerless"})
    note = client.create("Note", {"project": project, "subject": "contract", "note_links": [contract]})
    reply = client.create("Reply", {"entity": note, "content": "contract"})
    try:
        assert client.revive("Contract", orphan["id"]) is False
        assert client.delete("Contract", orphan["id"])
        with pytest.raises(Fault, match="undefined method 'retired\\?' for nil"):
            client.revive("Contract", orphan["id"])
        assert client.delete("Contract", contract["id"])
        assert client.delete("HumanUser", user["id"])
        with pytest.raises(Fault, match="Revive the user from the trash prior to reviving the contract"):
            client.revive("Contract", contract["id"])
        for kind, row in [("Contract", contract), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive("HumanUser", user["id"])
        assert client.revive("Contract", contract["id"])
        for kind, row in [("Contract", contract), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
    finally:
        client.revive("HumanUser", user["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Contract", contract),
                          ("Contract", orphan), ("HumanUser", user)]:
            client.delete(kind, row["id"])


def test_user_retirement_restores_only_automatic_contracts(client, snapshot):
    """Cascade through a user's Contracts without reviving an independent retirement."""
    project = snapshot["seed"]["project"]
    user = client.create("HumanUser", {"firstname": "Contract", "lastname": "Owner"})
    active = client.create("Contract", {
        "code": "active", "user": user, "start_date": "2031-02-01", "end_date": "2031-02-10",
    })
    manual = client.create("Contract", {
        "code": "manual", "user": user, "start_date": "2031-03-01", "end_date": "2031-03-10",
    })
    note = client.create("Note", {"project": project, "subject": "contract", "note_links": [active]})
    reply = client.create("Reply", {"entity": note, "content": "contract"})
    try:
        assert client.delete("Contract", manual["id"])
        assert client.delete("HumanUser", user["id"])
        for kind, row in [("Contract", active), ("Contract", manual), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]], retired_only=True)
        assert client.revive("HumanUser", user["id"])
        for kind, row in [("Contract", active), ("Note", note), ("Reply", reply)]:
            assert client.find_one(kind, [["id", "is", row["id"]]])
        assert client.find_one("Contract", [["id", "is", manual["id"]]], retired_only=True)
    finally:
        client.revive("HumanUser", user["id"])
        for kind, row in [("Reply", reply), ("Note", note), ("Contract", active),
                          ("Contract", manual), ("HumanUser", user)]:
            client.delete(kind, row["id"])


def test_parent_retirement_reference_mutations(client, snapshot):
    """Replay source-captured polymorphic parent retirement and revival."""
    from python_tests.test_standard_mutations import without_requests
    from scripts.capture_shotgun_queries import capture_parent_retirement_mutations

    actual = capture_parent_retirement_mutations(client, snapshot["seed"], [])
    assert without_requests(actual) == without_requests(snapshot["parent_retirement_mutations"])


@pytest.mark.parametrize("kind", [
    "Sequence", "Episode", "Playlist", "PublishedFile", "Composition", "Cut", "CutItem",
    "Level", "MocapPass", "MocapSetup", "MocapTake", "MocapTakeRange", "Performer",
    "Routine", "TimeLog", "WorkDayRule", "Booking", "Attachment",
    "FilesystemLocation", "PipelineConfiguration",
])
def test_project_retirement_children(client, kind):
    """Distinguish earlier retirements from the Project's same-second retirement window."""
    project = client.create("Project", {"name": "project retirement test"})
    extra = {"start_date": "2031-02-04", "end_date": "2031-02-06"} if kind == "Booking" else {}
    child = client.create(kind, {"project": project, "code": "project retirement child", **extra})
    same_second = client.create(kind, {"project": project, "code": "same-second child", **extra})
    later = client.create(kind, {"project": project, "code": "later retired child", **extra})
    active = client.create(kind, {"project": project, "code": "active project retirement child", **extra})
    filters = [["id", "is", child["id"]]]
    try:
        client.delete(kind, child["id"])
        client.delete(kind, same_second["id"])
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE _fake_sg_retirement_times SET retired_at = retired_at - 10 "
                "WHERE entity_type = ? AND entity_id = ?", (kind, child["id"]),
            )
        client.delete("Project", project["id"])
        client.revive(kind, later["id"])
        client.delete(kind, later["id"])
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE _fake_sg_retirement_times SET retired_at = "
                "(SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = 'Project' AND entity_id = ?) "
                "WHERE entity_type = ? AND entity_id = ?", (project["id"], kind, same_second["id"]),
            )
            database.execute(
                "UPDATE _fake_sg_retirement_times SET retired_at = "
                "(SELECT retired_at + 10 FROM _fake_sg_retirement_times WHERE entity_type = 'Project' AND entity_id = ?) "
                "WHERE entity_type = ? AND entity_id = ?", (project["id"], kind, later["id"]),
            )
        assert client.find_one(kind, filters, [], retired_only=True, include_archived_projects=True)
        assert client.find_one(kind, [["id", "is", active["id"]]], [],
                               retired_only=True, include_archived_projects=True)
        client.revive("Project", project["id"])
        assert client.find_one(kind, filters, [], include_archived_projects=True) is None
        assert client.find_one(kind, [["id", "is", same_second["id"]]], [], include_archived_projects=True)
        assert client.find_one(kind, [["id", "is", later["id"]]], [], include_archived_projects=True) is None
        assert client.find_one(kind, [["id", "is", active["id"]]], [], include_archived_projects=True)
    finally:
        client.delete(kind, child["id"])
        client.delete(kind, same_second["id"])
        client.delete(kind, later["id"])
        client.delete(kind, active["id"])
        client.delete("Project", project["id"])


def test_delete_and_revive(client, snapshot):
    """Retirement toggles visibility without losing values and reports missing records."""
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    filters = [["id", "is", entity_id]]
    before = client.find_one("Asset", filters, ["code"])
    try:
        assert client.delete("Asset", entity_id) is True
        assert client.delete("Asset", entity_id) is False
        assert client.find_one("Asset", filters, ["code"]) is None
        assert client.find_one("Asset", filters, ["code"], retired_only=True) == before
        assert client.revive("Asset", entity_id) is True
        assert client.revive("Asset", entity_id) is False
        assert client.find_one("Asset", filters, ["code"]) == before
        for operation in (client.delete, client.revive):
            with pytest.raises(Fault, match="CRUD ERROR #3"):
                operation("Asset", -1)
    finally:
        client.revive("Asset", entity_id)


def test_non_retireable_entities_delete_and_revive(client):
    """Non-retireable entities match Shotgun's delete faults and revive behavior."""
    event = client.find_one("EventLogEntry", [], ["id"])
    assert event is not None
    with pytest.raises(Fault, match=r"CRUD ERROR #4: Entity of type EventLogEntry can not be deleted"):
        client.delete("EventLogEntry", event["id"])
    with pytest.raises(Fault, match=r"CRUD ERROR #4: Entity of type EventLogEntry can not be revived"):
        client.revive("EventLogEntry", event["id"])
    for kind in ("PageHit", "PageSetting"):
        record = client.find_one(kind, [], ["id"])
        assert record is not None
        with pytest.raises(
            Fault,
            match=rf"CRUD ERROR #10: Delete failed for \[{kind} with id={record['id']}\]: Entity type {kind} doesn't respond to retirement",
        ):
            client.delete(kind, record["id"])
        assert client.revive(kind, record["id"]) is False
        for op in (client.delete, client.revive):
            with pytest.raises(Fault, match=r"CRUD ERROR #3"):
                op(kind, 999999999)


def test_revive_unique_constraints_human_user_and_published_file_type(client):
    """HumanUser.login (case-insensitive) and PublishedFileType.code (case-sensitive) block conflicting revives."""
    first_user = client.create("HumanUser", {"login": "ReviveUniqueUser", "firstname": "First", "lastname": "User"})
    second_user = None
    first_pft = client.create("PublishedFileType", {"code": "ReviveUniquePft"})
    second_pft = case_pft = None
    try:
        assert client.delete("HumanUser", first_user["id"]) is True
        second_user = client.create(
            "HumanUser", {"login": "reviveuniqueuser", "firstname": "Second", "lastname": "User"}
        )
        with pytest.raises(
            Fault,
            match=r"Can't revive the Person because the column 'Login' \(login\) has a non-unique value 'ReviveUniqueUser'\.",
        ):
            client.revive("HumanUser", first_user["id"])
        assert client.delete("HumanUser", second_user["id"]) is True
        assert client.revive("HumanUser", first_user["id"]) is True

        assert client.delete("PublishedFileType", first_pft["id"]) is True
        case_pft = client.create("PublishedFileType", {"code": "reviveuniquepft"})
        assert client.revive("PublishedFileType", first_pft["id"]) is True
        assert client.delete("PublishedFileType", first_pft["id"]) is True
        second_pft = client.create("PublishedFileType", {"code": "ReviveUniquePft"})
        with pytest.raises(Fault, match=r"(?s)PG::InFailedSqlTransaction.*'PublishedFileType'"):
            client.revive("PublishedFileType", first_pft["id"])
        assert client.delete("PublishedFileType", second_pft["id"]) is True
        assert client.revive("PublishedFileType", first_pft["id"]) is True
    finally:
        for kind, record in (
            ("HumanUser", first_user),
            ("HumanUser", second_user),
            ("PublishedFileType", first_pft),
            ("PublishedFileType", second_pft),
            ("PublishedFileType", case_pft),
        ):
            if record:
                client.delete(kind, record["id"])


def test_task_and_task_template_retirement_cascades(client, snapshot):
    """Task retirement cascades to both TaskDependency sides; TaskTemplate cascades to template Tasks."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "cascade task asset"})
    t1 = client.create("Task", {"project": project, "entity": asset, "content": "t1"})
    t2 = client.create("Task", {"project": project, "entity": asset, "content": "t2"})
    t3 = client.create("Task", {"project": project, "entity": asset, "content": "t3"})
    t4 = client.create("Task", {"project": project, "entity": asset, "content": "t4"})
    td_down = client.create("TaskDependency", {"task": t1, "dependent_task": t2})
    td_up = client.create("TaskDependency", {"task": t3, "dependent_task": t1})
    td_manual = client.create("TaskDependency", {"task": t1, "dependent_task": t4})
    template = client.create("TaskTemplate", {"code": "cascade template"})
    t_template = client.create("Task", {"task_template": template, "content": "from template"})
    t_entity = client.create("Task", {"project": project, "entity": template, "content": "entity template"})
    v_entity = client.create("Version", {"project": project, "entity": template, "code": "version template"})
    note_template = client.create("Note", {"project": project, "subject": "note template", "note_links": [template]})
    try:
        assert client.delete("TaskDependency", td_manual["id"]) is True
        assert client.delete("Task", t1["id"]) is True
        for td in (td_down, td_up):
            assert client.find_one("TaskDependency", [["id", "is", td["id"]]]) is None
            assert client.find_one("TaskDependency", [["id", "is", td["id"]]], retired_only=True) is not None
        assert client.revive("Task", t1["id"]) is True
        for td in (td_down, td_up):
            assert client.find_one("TaskDependency", [["id", "is", td["id"]]]) is not None
        assert client.find_one("TaskDependency", [["id", "is", td_manual["id"]]]) is None

        assert client.delete("TaskTemplate", template["id"]) is True
        assert client.find_one("Task", [["id", "is", t_template["id"]]]) is None
        assert client.find_one("Task", [["id", "is", t_template["id"]]], retired_only=True) is not None
        assert client.find_one("Task", [["id", "is", t_entity["id"]]]) is not None
        assert client.find_one("Version", [["id", "is", v_entity["id"]]]) is not None
        assert client.find_one("Note", [["id", "is", note_template["id"]]]) is None
        assert client.revive("TaskTemplate", template["id"]) is True
        assert client.find_one("Task", [["id", "is", t_template["id"]]]) is not None
        assert client.find_one("Note", [["id", "is", note_template["id"]]]) is not None
    finally:
        for kind, record in (
            ("Note", note_template),
            ("Version", v_entity),
            ("Task", t_entity),
            ("Task", t_template),
            ("TaskTemplate", template),
            ("TaskDependency", td_down),
            ("TaskDependency", td_up),
            ("TaskDependency", td_manual),
            ("Task", t1),
            ("Task", t2),
            ("Task", t3),
            ("Task", t4),
            ("Asset", asset),
        ):
            client.delete(kind, record["id"])


def test_project_retirement_cascades_to_page_and_connections(client):
    """Retiring a Project also retires its Pages and Connection rows, restoring them on revive."""
    project = client.create("Project", {"name": "project page and conn cascade"})
    page = client.create("Page", {"name": "project cascade page", "project": project, "entity_type": "Asset"})
    user = client.create("HumanUser", {"login": "proj_conn_cascade_user", "firstname": "Proj", "lastname": "User"})
    puc = client.create("ProjectUserConnection", {"project": project, "user": user})
    asset = client.create("Asset", {"project": project, "code": "proj cascade asset"})
    shot = client.create("Shot", {"project": project, "code": "proj cascade shot"})
    asc = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
    try:
        assert client.delete("Project", project["id"]) is True
        for kind, record in (
            ("Page", page),
            ("ProjectUserConnection", puc),
            ("AssetShotConnection", asc),
        ):
            assert client.find_one(kind, [["id", "is", record["id"]]], include_archived_projects=True) is None
            assert (
                client.find_one(
                    kind, [["id", "is", record["id"]]], retired_only=True, include_archived_projects=True
                )
                is not None
            )
        assert client.revive("Project", project["id"]) is True
        for kind, record in (
            ("Page", page),
            ("ProjectUserConnection", puc),
            ("AssetShotConnection", asc),
        ):
            assert client.find_one(kind, [["id", "is", record["id"]]], include_archived_projects=True) is not None
    finally:
        client.delete("HumanUser", user["id"])
        client.delete("Project", project["id"])


def test_connection_endpoint_cascades_and_duplicate_revive_rules(client, snapshot):
    """Endpoint deletes cascade to Connections (with Shotgun exceptions), and duplicate revives match Shotgun."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "conn cascade asset"})
    shot = client.create("Shot", {"project": project, "code": "conn cascade shot"})
    episode = client.create("Episode", {"project": project, "code": "conn cascade episode"})
    playlist = client.create("Playlist", {"project": project, "code": "conn cascade playlist"})
    version = client.create("Version", {"project": project, "code": "conn cascade version"})
    cut = client.create("Cut", {"project": project, "code": "conn cascade cut"})
    group = client.create("Group", {"code": "conn cascade group"})
    user = client.create("HumanUser", {"login": "conn_cascade_user", "firstname": "Conn", "lastname": "User"})
    pf1 = client.create("PublishedFile", {"project": project, "code": "conn cascade pf1"})
    pf2 = client.create("PublishedFile", {"project": project, "code": "conn cascade pf2"})

    asc = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
    pvc = client.create("PlaylistVersionConnection", {"playlist": playlist, "version": version})
    cvc = client.create("CutVersionConnection", {"cut": cut, "version": version})
    guc = client.create("GroupUserConnection", {"group": group, "user": user})
    svg = client.create("Shot_sg_vendor_groups_Connection", {"shot": shot, "group": group})
    pfd = client.create("PublishedFileDependency", {"published_file": pf1, "dependent_published_file": pf2})
    aep1 = client.create("AssetEpisodeConnection", {"asset": asset, "episode": episode})
    aep2 = asc2 = svg2 = None
    try:
        # Endpoint delete retires Connection; deleting both endpoints and reviving the first restores it.
        assert client.delete("Asset", asset["id"]) is True
        assert client.find_one("AssetShotConnection", [["id", "is", asc["id"]]]) is None
        assert client.find_one("AssetShotConnection", [["id", "is", asc["id"]]], retired_only=True) is not None
        assert client.delete("Shot", shot["id"]) is True
        assert client.revive("Asset", asset["id"]) is True
        assert client.find_one("AssetShotConnection", [["id", "is", asc["id"]]]) is not None
        assert client.revive("Shot", shot["id"]) is True

        # Playlist, Group, and Shot_sg_vendor_groups_Connection cascade on endpoint delete/revive.
        assert client.delete("Playlist", playlist["id"]) is True
        assert client.find_one("PlaylistVersionConnection", [["id", "is", pvc["id"]]], retired_only=True) is not None
        assert client.revive("Playlist", playlist["id"]) is True
        assert client.find_one("PlaylistVersionConnection", [["id", "is", pvc["id"]]]) is not None

        assert client.delete("Group", group["id"]) is True
        assert client.find_one("GroupUserConnection", [["id", "is", guc["id"]]], retired_only=True) is not None
        assert client.find_one("Shot_sg_vendor_groups_Connection", [["id", "is", svg["id"]]], retired_only=True) is not None
        assert client.revive("Group", group["id"]) is True
        assert client.find_one("GroupUserConnection", [["id", "is", guc["id"]]]) is not None
        assert client.find_one("Shot_sg_vendor_groups_Connection", [["id", "is", svg["id"]]]) is not None

        # CutVersionConnection and PublishedFileDependency do NOT cascade on endpoint delete.
        assert client.delete("Cut", cut["id"]) is True
        assert client.find_one("CutVersionConnection", [["id", "is", cvc["id"]]]) is not None
        assert client.revive("Cut", cut["id"]) is True
        assert client.delete("PublishedFile", pf1["id"]) is True
        assert client.find_one("PublishedFileDependency", [["id", "is", pfd["id"]]]) is not None
        assert client.revive("PublishedFile", pf1["id"]) is True

        # Exact unique index name on duplicate revive for unique Connections.
        assert client.delete("AssetShotConnection", asc["id"]) is True
        asc2 = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
        with pytest.raises(Fault, match=r"unique index: sgcu_asset_shot_conn$"):
            client.revive("AssetShotConnection", asc["id"])

        assert client.delete("Shot_sg_vendor_groups_Connection", svg["id"]) is True
        svg2 = client.create("Shot_sg_vendor_groups_Connection", {"shot": shot, "group": group})
        with pytest.raises(Fault, match=r"unique index: sgcu_shot_sg_vendor_groups_conn$"):
            client.revive("Shot_sg_vendor_groups_Connection", svg["id"])

        # Non-unique Connections allow duplicate create and duplicate revive.
        assert client.delete("AssetEpisodeConnection", aep1["id"]) is True
        aep2 = client.create("AssetEpisodeConnection", {"asset": asset, "episode": episode})
        assert client.revive("AssetEpisodeConnection", aep1["id"]) is True
    finally:
        for kind, record in (
            ("AssetShotConnection", asc),
            ("AssetShotConnection", asc2),
            ("Shot_sg_vendor_groups_Connection", svg),
            ("Shot_sg_vendor_groups_Connection", svg2),
            ("AssetEpisodeConnection", aep1),
            ("AssetEpisodeConnection", aep2),
            ("PlaylistVersionConnection", pvc),
            ("CutVersionConnection", cvc),
            ("GroupUserConnection", guc),
            ("PublishedFileDependency", pfd),
            ("PublishedFile", pf1),
            ("PublishedFile", pf2),
            ("Cut", cut),
            ("Version", version),
            ("Playlist", playlist),
            ("Episode", episode),
            ("Shot", shot),
            ("Asset", asset),
            ("Group", group),
            ("HumanUser", user),
        ):
            if record:
                client.delete(kind, record["id"])
