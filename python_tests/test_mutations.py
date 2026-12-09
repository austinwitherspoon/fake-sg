"""Check create, update, and batch writes of scalar fields and identifiers.

Covers captured reference mutations, value validation and normalization,
generated identifiers and display names, uniqueness rules, Booking and
Contract validation, batch atomicity, ID allocation, and timestamps.
"""

import sqlite3
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import Fault

from synthetic_site import GENERATED_CODE_LABELS


def test_mutation_reference_cases(client, snapshot):
    """Replay captured source mutations with the created entity ID remapped."""
    steps = snapshot["mutations"]
    first = steps[0]
    actual = client.create(**first["kwargs"])
    source_id = first["result"]["id"]
    entity_id = actual["id"]
    expected = dict(first["result"], id=entity_id)
    assert actual == expected
    try:
        for step in steps[1:]:
            kwargs = dict(step["kwargs"])
            if kwargs.get("entity_id") == source_id:
                kwargs["entity_id"] = entity_id
            if "requests" in kwargs:
                kwargs["requests"] = [
                    dict(request, entity_id=entity_id)
                    if request.get("entity_id") == source_id else request
                    for request in kwargs["requests"]
                ]
            if step["label"] in ("batch_after_failure", "batch_after_create_failure"):
                kwargs["filters"] = [["id", "is", entity_id]]
            if step["outcome"] == "error":
                with pytest.raises(Fault) as error:
                    getattr(client, step["method"])(**kwargs)
                expected_message = step["error"]["message"].replace(
                    f"id={source_id}", f"id={entity_id}"
                )
                assert str(error.value) == expected_message, step["label"]
            else:
                actual = getattr(client, step["method"])(**kwargs)
                expected = step["result"]
                if isinstance(expected, dict) and expected.get("id") == source_id:
                    expected = dict(expected, id=entity_id)
                elif isinstance(expected, list):
                    expected = [
                        dict(item, id=entity_id)
                        if isinstance(item, dict) and item.get("type") == "Asset"
                        and item.get("id") == source_id else item
                        for item in expected
                    ]
                assert actual == expected, step["label"]
    finally:
        client.delete("Asset", entity_id)


def test_mutation_default_reference_cases(client, snapshot):
    """Match captured default and explicit values for built-in checkbox and Task color fields."""
    for case in snapshot["mutation_defaults"]:
        entity = client.create(case["entity_type"], case["data"], return_fields=case["fields"])
        try:
            assert {field: entity[field] for field in case["fields"]} == case["values"]
        finally:
            client.delete(case["entity_type"], entity["id"])


def test_contract_date_validation_and_overlap_are_atomic(client):
    """Match source date boundaries, overlap checks, and failed revival rollback."""
    user = client.create("HumanUser", {"firstname": "Contract", "lastname": "Owner"})
    other = client.create("HumanUser", {"firstname": "Other", "lastname": "Owner"})
    contract = client.create("Contract", {
        "code": "baseline", "user": user, "start_date": "2031-02-10", "end_date": "2031-02-20",
    })
    other_contract = client.create("Contract", {
        "code": "other", "user": other, "start_date": "2031-02-15", "end_date": "2031-02-25",
    })
    before = client.create("Contract", {"code": "before", "user": user, "end_date": "2031-02-09"})
    after = client.create("Contract", {"code": "after", "user": user, "start_date": "2031-02-21"})
    replacement = None
    try:
        with pytest.raises(Fault, match="Either a Start Date or End Date is required"):
            client.create("Contract", {"code": "missing dates", "user": user})
        with pytest.raises(Fault, match="Start date must be before End date"):
            client.create("Contract", {"code": "reversed", "start_date": "2031-03-02", "end_date": "2031-03-01"})
        with pytest.raises(Fault, match="User has another contract with overlapping dates"):
            client.create("Contract", {
                "code": "boundary", "user": user, "start_date": "2031-02-20", "end_date": "2031-03-01",
            })
        with pytest.raises(Fault, match=r"Contract.end_date.*Start date must be before End date"):
            client.update("Contract", contract["id"], {"code": "changed", "end_date": "2031-02-01"})
        assert client.find_one("Contract", [["id", "is", contract["id"]]], ["code"])["code"] == "baseline"
        assert client.delete("Contract", contract["id"])
        replacement = client.create("Contract", {
            "code": "replacement", "user": user, "start_date": "2031-02-10", "end_date": "2031-02-20",
        })
        with pytest.raises(Fault, match="User has another contract with overlapping dates"):
            client.revive("Contract", contract["id"])
        assert client.find_one("Contract", [["id", "is", contract["id"]]], retired_only=True)
    finally:
        if replacement is not None:
            client.delete("Contract", replacement["id"])
        for kind, row in [("Contract", contract), ("Contract", other_contract), ("Contract", before), ("Contract", after),
                          ("HumanUser", user), ("HumanUser", other)]:
            client.delete(kind, row["id"])


def test_human_user_name_creation_and_updates(client):
    """Derive and synchronize names using source-observed precedence and defaults."""
    user = client.create(
        "HumanUser", {"firstname": " Synthetic ", "lastname": " Probe "},
        return_fields=["name", "cached_display_name"],
    )
    fallback = client.create("HumanUser", {"firstname": "First"}, return_fields=["name", "lastname"])
    fields = ["name", "firstname", "lastname", "cached_display_name", "updated_at"]
    try:
        assert user["name"] == user["cached_display_name"] == "Synthetic Probe"
        assert user["firstname"] == "Synthetic" and user["lastname"] == "Probe"
        suffix = fallback["lastname"].removeprefix("User ")
        assert len(suffix) == 10 and all(char in "0123456789abcdef" for char in suffix)
        assert fallback["name"] == f"First User {suffix}"
        client.update("HumanUser", user["id"], {
            "name": " Alpha   Beta Gamma ", "firstname": "ignored",
        })
        row = client.find_one("HumanUser", [["id", "is", user["id"]]], fields)
        assert (row["name"], row["firstname"], row["lastname"]) == ("Alpha   Beta Gamma", "Alpha Beta", "Gamma")
        assert row["cached_display_name"] == row["name"]
        client.update("HumanUser", user["id"], {"firstname": "", "lastname": ""})
        row = client.find_one("HumanUser", [["id", "is", user["id"]]], fields)
        assert row["name"] == f"Anonymous User #{user['id']}"
        assert row["firstname"] is None and row["lastname"] is None
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("UPDATE HumanUser SET updated_at = '2000-01-01T00:00:00Z' WHERE id = ?", (user["id"],))
        client.update("HumanUser", user["id"], {"firstname": " ", "cached_display_name": "ignored"})
        assert client.find_one("HumanUser", [["id", "is", user["id"]]], fields)["updated_at"].year == 2000
        with pytest.raises(Fault, match="undefined method 'split' for nil"):
            client.update("HumanUser", user["id"], {"name": None})
        assert client.find_one("HumanUser", [["id", "is", user["id"]]], ["name"])["name"] == row["name"]
        with pytest.raises(Fault, match="undefined method 'split' for nil"):
            client.create("HumanUser", {"name": ""})
    finally:
        client.delete("HumanUser", user["id"])
        client.delete("HumanUser", fallback["id"])


def test_human_user_name_sanitization(client):
    """Sanitize name components while preserving source-supported Unicode characters."""
    user = client.create(
        "HumanUser", {"name": " Zo\u00eb_\u6771\u4eac \U0001f600 "},
        return_fields=["firstname", "lastname"],
    )
    try:
        assert (user["name"], user["firstname"], user["lastname"]) == ("Zo\u00eb-\u6771\u4eac -", "Zo\u00eb-\u6771\u4eac", "-")
        client.update("HumanUser", user["id"], {"firstname": " A\u2003B ", "lastname": "O'Neil"})
        row = client.find_one("HumanUser", [["id", "is", user["id"]]], ["name", "firstname", "lastname"])
        assert (row["name"], row["firstname"], row["lastname"]) == ("A-B O'Neil", "A-B", "O'Neil")
        client.update("HumanUser", user["id"], {"name": "\u00a0A\u0661\u00b2\u0345\u00a0"})
        row = client.find_one("HumanUser", [["id", "is", user["id"]]], ["name", "firstname", "lastname"])
        assert (row["name"], row["firstname"], row["lastname"]) == ("-A\u0661-\u0345-", "-A\u0661-\u0345-", None)
    finally:
        client.delete("HumanUser", user["id"])


def test_batch_atomicity(client, snapshot):
    """Apply ordered writes together and roll back all writes after a fault."""
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    filters = [["id", "is", entity_id]]
    before = client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"]
    try:
        results = client.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
             "data": {"sg_fake_sg_text": "first"}},
            {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
             "data": {"sg_fake_sg_text": "second"}},
        ])
        assert [result["sg_fake_sg_text"] for result in results] == ["first", "second"]
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
                 "data": {"sg_fake_sg_text": "rolled back"}},
                {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
                 "data": {"sg_fake_sg_date": "2026-02-30"}},
            ])
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"] == "second"
    finally:
        client.update("Asset", entity_id, {"sg_fake_sg_text": before})


def test_batch_create_and_delete_rollback(client, snapshot):
    """A later fault rolls back earlier creates and deletes in the batch."""
    project = snapshot["seed"]["project"]
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    name = "batch rollback temporary asset"
    with pytest.raises(Fault):
        client.batch([
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": project, "code": name}},
            {"request_type": "delete", "entity_type": "Asset", "entity_id": entity_id},
            {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
             "data": {"sg_fake_sg_date": "2026-02-30"}},
        ])
    assert client.find_one("Asset", [["code", "is", name]]) is None
    assert client.find_one("Asset", [["id", "is", entity_id]]) is not None


def test_batch_scalar_type_fault_keeps_index_and_rolls_back(client, snapshot):
    """Keep the batch fault wrapper and rollback when a scalar type is invalid."""
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    filters = [["id", "is", entity_id]]
    before = client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"]
    with pytest.raises(Fault) as error:
        client.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
             "data": {"sg_fake_sg_text": "must roll back"}},
            {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id,
             "data": {"sg_fake_sg_text": 123}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        "API update() Asset.sg_fake_sg_text expected [String, NilClass] data type(s) "
        "but got Integer:\n123"
    )
    assert client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"] == before


def test_failed_creates_consume_ids_without_committing_data(client, snapshot):
    """Keep source-style ID gaps after failed batches and individual creates."""
    project = snapshot["seed"]["project"]
    before = client.create("Asset", {"project": project, "code": "sequence before"})
    created = [before]
    try:
        with pytest.raises(Fault):
            client.create("Asset", {"code": "missing project"})
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "create", "entity_type": "Asset",
                 "data": {"project": project, "code": "sequence rolled back"}},
                {"request_type": "update", "entity_type": "Asset", "entity_id": before["id"],
                 "data": {"sg_fake_sg_list": "invalid synthetic value"}},
            ])
        after = client.create("Asset", {"project": project, "code": "sequence after"})
        created.append(after)
        assert after["id"] == before["id"] + 2
        assert client.find_one("Asset", [["code", "is", "sequence rolled back"]]) is None
        with pytest.raises(Fault):
            client.create("Asset", {
                "project": project, "code": "invalid create", "sg_fake_sg_list": "invalid synthetic value",
            })
        last = client.create("Asset", {"project": project, "code": "sequence last"})
        created.append(last)
        assert last["id"] == after["id"] + 2
    finally:
        for entity in created:
            client.delete("Asset", entity["id"])


def test_concurrent_creates_have_distinct_ids(client, snapshot):
    """Concurrent clients allocate distinct IDs and retain every committed record."""
    project = snapshot["seed"]["project"]

    def create(index):
        """Create a record through a separate client for this worker."""
        worker = Shotgun(client.base_url, login="test", password="test",
                         convert_datetimes_to_utc=False)
        try:
            return worker.create("Asset", {"project": project, "code": f"concurrent-{index}"})
        finally:
            worker.close()

    created = []
    try:
        with ThreadPoolExecutor(max_workers=4) as executor:
            created = list(executor.map(create, range(8)))
        ids = [row["id"] for row in created]
        assert len(set(ids)) == len(ids)
        assert {row["id"] for row in client.find("Asset", [["id", "in", ids]])} == set(ids)
    finally:
        for row in created:
            client.delete("Asset", row["id"])


def test_create_scalar_entity(client, snapshot):
    """Create an entity with scalar and entity-link fields and return requested values."""
    project = snapshot["seed"]["project"]
    result = client.create(
        "Asset",
        {"project": project, "code": "created for testing", "sg_fake_sg_text": "hello"},
        return_fields=["sg_fake_sg_number"],
    )
    assert result["type"] == "Asset"
    assert result["id"] > 0
    assert result["code"] == "created for testing"
    assert result["sg_fake_sg_text"] == "hello"
    assert result["sg_fake_sg_number"] is None
    assert result["project"]["id"] == project["id"]
    assert client.find_one("Asset", [["id", "is", result["id"]]], ["code"])["code"] == "created for testing"
    assert client.delete("Asset", result["id"])


@pytest.mark.parametrize("kind,identifier,label", [
    *((kind, "code", label) for kind, label in GENERATED_CODE_LABELS.items()),
    ("Task", "content", "Task"),
])
def test_omitted_identifiers_receive_source_style_defaults(client, snapshot, kind, identifier, label):
    """Generate an ID-based identifier when the source would supply one."""
    result = client.create(kind, {"project": snapshot["seed"]["project"]}, return_fields=[identifier])
    try:
        assert result[identifier] == f"New {label} {result['id']}"
        assert client.find_one(kind, [["id", "is", result["id"]]], [identifier])[identifier] == result[identifier]
    finally:
        client.delete(kind, result["id"])


@pytest.mark.parametrize("kind,identifier", [
    *((kind, "code") for kind in GENERATED_CODE_LABELS),
    ("Task", "content"),
])
def test_generated_identifier_display_names_follow_writes(client, snapshot, kind, identifier):
    """Keep identifier display names synchronized and ignore direct overrides."""
    project = snapshot["seed"]["project"]
    record = client.create(kind, {"project": project, identifier: "  synthetic  "},
                           return_fields=["cached_display_name"])
    try:
        assert record[identifier] == record["cached_display_name"] == "synthetic"
        client.update(kind, record["id"], {identifier: "renamed", "cached_display_name": "ignored"})
        values = client.find_one(kind, [["id", "is", record["id"]]], [identifier, "cached_display_name"])
        assert values[identifier] == values["cached_display_name"] == "renamed"
        client.update(kind, record["id"], {"cached_display_name": "ignored again"})
        assert client.find_one(kind, [["id", "is", record["id"]]], ["cached_display_name"])["cached_display_name"] == "renamed"
    finally:
        client.delete(kind, record["id"])


def test_empty_task_content_uses_placeholder_display(client, snapshot):
    """Keep the source's dash display name when Task content is empty."""
    project = snapshot["seed"]["project"]
    task = client.create("Task", {"project": project, "content": None}, return_fields=["cached_display_name"])
    try:
        assert task["content"] is None
        assert task["cached_display_name"] == "-"
        client.update("Task", task["id"], {"content": "named"})
        for value in (None, "", "   "):
            client.update("Task", task["id"], {"content": value})
            saved = client.find_one("Task", [["id", "is", task["id"]]], ["content", "cached_display_name"])
            assert saved["content"] is None and saved["cached_display_name"] == "-"
    finally:
        client.delete("Task", task["id"])


def test_note_display_name_tracks_optional_subject(client, snapshot):
    """Keep the Note display name empty without a subject and synchronized otherwise."""
    project = snapshot["seed"]["project"]
    note = client.create("Note", {"project": project}, return_fields=["subject", "cached_display_name"])
    try:
        assert note["subject"] is None and note["cached_display_name"] == ""
        client.update("Note", note["id"], {"subject": "  named  ", "cached_display_name": "ignored"})
        saved = client.find_one("Note", [["id", "is", note["id"]]], ["subject", "cached_display_name"])
        assert saved["subject"] == saved["cached_display_name"] == "named"
        for value in (None, "", "   "):
            client.update("Note", note["id"], {"subject": value})
            saved = client.find_one("Note", [["id", "is", note["id"]]], ["subject", "cached_display_name"])
            assert saved["subject"] is None and saved["cached_display_name"] == ""
        client.update("Note", note["id"], {"cached_display_name": "ignored"})
        assert client.find_one("Note", [["id", "is", note["id"]]], ["cached_display_name"])["cached_display_name"] == ""
    finally:
        client.delete("Note", note["id"])


@pytest.mark.parametrize("kind,identifier,other", [
    ("Project", "name", "sg_description"),
    ("Group", "code", "cached_display_name"),
    ("TaskTemplate", "code", "description"),
    ("Tag", "name", "cached_display_name"),
    ("Contract", "code", "cached_display_name"),
])
def test_sitewide_identifier_defaults_and_validation(client, kind, identifier, other):
    """Generate site-wide identifiers and keep their display names synchronized."""
    record = client.create(kind, {other: "synthetic input"}, return_fields=[identifier, "cached_display_name"])
    try:
        expected = f"New {kind} {record['id']}"
        assert record[identifier] == expected
        assert record["cached_display_name"] == expected
        for value in (None, "", "   "):
            with pytest.raises(Fault) as error:
                client.create(kind, {other: "synthetic input", identifier: value})
            assert str(error.value) == (
                f"API create() CRUD ERROR #6: Create failed for [{kind}]: "
                f"Cannot set identifier field to empty. ({kind})"
            )
            with pytest.raises(Fault) as error:
                client.update(kind, record["id"], {identifier: value})
            assert str(error.value) == (
                f"API update() CRUD ERROR #5: Update failed for [{kind}.{identifier}]: "
                f"Cannot set identifier field to empty. ({kind})"
            )
        client.update(kind, record["id"], {identifier: "renamed", "cached_display_name": "ignored"})
        values = client.find_one(kind, [["id", "is", record["id"]]], [identifier, "cached_display_name"])
        assert values[identifier] == values["cached_display_name"] == "renamed"
        client.update(kind, record["id"], {"cached_display_name": "ignored again"})
        assert client.find_one(kind, [["id", "is", record["id"]]], ["cached_display_name"])["cached_display_name"] == "renamed"
    finally:
        client.delete(kind, record["id"])


def test_tag_list_is_translated_before_the_request_is_checked(client):
    """Turn `tag_list` into `tags` links before any other check, as the reference does.

    The reference made the Tags and echoed the rewritten `tags` entry (with
    each Tag's name) when the entity type was unknown or had no `tags` field,
    made them for an update of a missing record, reported `tag_list` rather
    than `tags` in create results, and made none when one list item was not a
    string.
    """
    def tag(name):
        """Return the active Tag with a name, if any."""
        return client.find_one("Tag", [["name", "is", name]], ["name"])

    with pytest.raises(Fault) as error:
        client.create("Task", {"tag_list": ["tl-missing"]})
    made = tag("tl-missing")
    assert str(error.value) == (
        "API create() Task.tags doesn't exist:\n"
        f'{{"field_name" => "tags",\n "value" => [{{"type" => "Tag", "id" => {made["id"]}, '
        '"name" => "tl-missing"}]}'
    )
    with pytest.raises(Fault) as error:
        client.create("NoSuchEntity", {"tag_list": ["tl-unknown"]})
    made = tag("tl-unknown")
    assert str(error.value).startswith(
        "API create() invalid/missing string entity 'type':\n"
        '{"type" => "NoSuchEntity",\n "fields" =>\n  [{"field_name" => "tags",\n'
        f'    "value" => [{{"type" => "Tag", "id" => {made["id"]}, "name" => "tl-unknown"}}]}}],'
    )
    with pytest.raises(Fault, match=r"^API update\(\) CRUD ERROR #3: Entity of type \[Asset\] with id=99999999"):
        client.update("Asset", 99999999, {"tag_list": ["translated-missing-record"]})
    assert tag("translated-missing-record")
    with pytest.raises(Fault, match="Name List must be a string or array of strings"):
        client.create("Asset", {"code": "x", "tag_list": ["translated-before-bad", 5]})
    assert tag("translated-before-bad") is None

    existing = client.create("Tag", {"name": "Translated Stored Case"})
    project = client.find_one("Project", [], ["id"])
    created = client.create("Asset", {"code": "x", "project": project, "tag_list": "translated stored case"})
    assert created == {
        "id": created["id"], "code": "x", "project": created["project"],
        "tag_list": ["Translated Stored Case"], "type": "Asset",
    }
    updated = client.update("Asset", created["id"], {"tag_list": ["translated stored case"]})
    assert updated == {"type": "Asset", "id": created["id"], "tag_list": ["Translated Stored Case"]}
    client.delete("Asset", created["id"])
    client.delete("Tag", existing["id"])


def test_tag_names_are_unique_among_active_records(client):
    """Enforce case-insensitive uniqueness while allowing retired names to be reused."""
    first = client.create("Tag", {"name": "synthetic tag \u00c9"})
    other = client.create("Tag", {"name": "other synthetic tag"})
    replacement = None
    try:
        for value in ("synthetic tag \u00e9", " SYNTHETIC TAG \u00c9 "):
            with pytest.raises(Fault) as error:
                client.create("Tag", {"name": value})
            assert str(error.value) == (
                "API create() CRUD ERROR #61: Create failed for [Tag]: "
                "The value for the Tag Name field is required to be unique. <br> "
            )
        with pytest.raises(Fault) as error:
            client.update("Tag", other["id"], {"name": "SYNTHETIC TAG \u00c9"})
        assert str(error.value) == (
            "API update() CRUD ERROR #51: Update failed for [Tag.name]: "
            "The value for the Tag Name field is required to be unique. <br> "
        )
        assert client.find_one("Tag", [["id", "is", other["id"]]], ["name"])["name"] == "other synthetic tag"
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Tag", "entity_id": other["id"],
                 "data": {"name": "temporary tag"}},
                {"request_type": "create", "entity_type": "Tag", "data": {"name": "SYNTHETIC TAG \u00c9"}},
            ])
        assert client.find_one("Tag", [["id", "is", other["id"]]], ["name"])["name"] == "other synthetic tag"
        client.delete("Tag", first["id"])
        replacement = client.create("Tag", {"name": "synthetic tag \u00e9"})
        with pytest.raises(Fault, match="Revive failed"):
            client.revive("Tag", first["id"])
        assert client.find_one("Tag", [["id", "is", first["id"]]], retired_only=True)
        client.delete("Tag", other["id"])
        client.update("Tag", other["id"], {"name": "synthetic tag \u00e9"})
        with pytest.raises(Fault, match="Revive failed"):
            client.revive("Tag", other["id"])
        client.delete("Tag", replacement["id"])
        assert client.revive("Tag", first["id"])
    finally:
        if replacement is not None:
            client.delete("Tag", replacement["id"])
        client.delete("Tag", first["id"])
        client.delete("Tag", other["id"])


def test_project_names_are_unique_among_active_records(client):
    """Keep Project names case-sensitive and reject conflicting revivals atomically."""
    project = client.create("Project", {"name": "synthetic unique project"})
    alternate = client.create("Project", {"name": "SYNTHETIC UNIQUE PROJECT"})
    task = client.create("Task", {"project": project, "content": "project uniqueness"})
    replacement = None
    try:
        with pytest.raises(Fault) as error:
            client.create("Project", {"name": " synthetic unique project "})
        assert str(error.value) == (
            "API create() CRUD ERROR #61: Create failed for [Project]: "
            "The value for the Project Name field is required to be unique. <br> "
        )
        with pytest.raises(Fault) as error:
            client.update("Project", alternate["id"], {"name": "synthetic unique project"})
        assert str(error.value) == (
            "API update() CRUD ERROR #51: Update failed for [Project.name]: "
            "The value for the Project Name field is required to be unique. <br> "
        )
        assert client.find_one("Project", [["id", "is", alternate["id"]]], ["name"])["name"] == "SYNTHETIC UNIQUE PROJECT"
        client.delete("Project", project["id"])
        replacement = client.create("Project", {"name": "synthetic unique project"})
        with pytest.raises(Fault) as error:
            client.revive("Project", project["id"])
        assert str(error.value) == (
            f"API revive() CRUD ERROR #10: Revive failed for [Project with id={project['id']}]: "
            "Can't revive the Project because the column 'Project Name' (name) has a non-unique value 'synthetic unique project'."
        )
        assert client.find_one("Project", [["id", "is", project["id"]]], retired_only=True)
        assert client.find_one("Task", [["id", "is", task["id"]]], retired_only=True)
        client.delete("Project", replacement["id"])
        assert client.revive("Project", project["id"])
        assert client.find_one("Task", [["id", "is", task["id"]]])
    finally:
        client.delete("Task", task["id"])
        if replacement is not None:
            client.delete("Project", replacement["id"])
        client.delete("Project", project["id"])
        client.delete("Project", alternate["id"])


def test_department_name_and_code_validation(client):
    """Require a Department name, generate its code, and derive its display name."""
    with pytest.raises(Fault, match="Cannot set identifier field to empty"):
        client.create("Department", {"code": "name is required"})
    record = client.create("Department", {"name": "synthetic department"}, return_fields=["code", "cached_display_name"])
    try:
        assert record["code"] == f"New Department {record['id']}"
        assert record["cached_display_name"] == "synthetic department"
        for field in ("name", "code"):
            for value in (None, "", "   "):
                with pytest.raises(Fault) as error:
                    client.update("Department", record["id"], {field: value})
                assert str(error.value) == (
                    f"API update() CRUD ERROR #5: Update failed for [Department.{field}]: "
                    "Cannot set identifier field to empty. (Department)"
                )
                data = {"name": "synthetic department", field: value}
                with pytest.raises(Fault, match="Cannot set identifier field to empty"):
                    client.create("Department", data)
        client.update("Department", record["id"], {"name": "renamed", "cached_display_name": "ignored"})
        values = client.find_one("Department", [["id", "is", record["id"]]], ["name", "code", "cached_display_name"])
        assert values["name"] == values["cached_display_name"] == "renamed"
        assert values["code"] == record["code"]
    finally:
        client.delete("Department", record["id"])


@pytest.mark.parametrize("kind", GENERATED_CODE_LABELS)
def test_explicit_empty_identifiers_are_rejected(client, snapshot, kind):
    """Reject explicit empty identifiers while keeping prior records unchanged."""
    project = snapshot["seed"]["project"]
    record = client.create(kind, {"project": project, "code": "existing identifier"})
    try:
        for value in (None, "", "   "):
            with pytest.raises(Fault) as error:
                client.update(kind, record["id"], {"code": value})
            assert str(error.value) == (
                f"API update() CRUD ERROR #5: Update failed for [{kind}.code]: "
                f"Cannot set identifier field to empty. ({kind})"
            )
            with pytest.raises(Fault) as error:
                client.create(kind, {"project": project, "code": value})
            assert str(error.value) == (
                f"API create() CRUD ERROR #6: Create failed for [{kind}]: "
                f"Cannot set identifier field to empty. ({kind})"
            )
        assert client.find_one(kind, [["id", "is", record["id"]]], ["code"])["code"] == "existing identifier"
    finally:
        client.delete(kind, record["id"])


@pytest.mark.parametrize("kind", [kind for kind in GENERATED_CODE_LABELS if kind != "PipelineConfiguration"])
def test_project_scoped_mutations_require_a_project(client, snapshot, kind):
    """Reject missing and removed projects without changing existing entities."""
    for data, expected in [
        ({"code": "probe"}, '[{"field_name" => "code", "value" => "probe"}]'),
        ({"code": "probe", "project": None},
         '[{"field_name" => "code", "value" => "probe"},\n {"field_name" => "project", "value" => nil}]'),
    ]:
        with pytest.raises(Fault) as error:
            client.create(kind, data)
        assert str(error.value) == f"API create() missing 'project' attribute:\n{expected}"
    record = client.create(kind, {"project": snapshot["seed"]["project"], "code": "project check"})
    try:
        with pytest.raises(Fault) as error:
            client.update(kind, record["id"], {"project": None})
        assert str(error.value) == (
            f"API update() CRUD ERROR #31: Update failed for [{kind}.project]. "
            "Project entities must belong to a project."
        )
        assert client.find_one(kind, [["id", "is", record["id"]]], ["project"])["project"]["id"] == snapshot["seed"]["project"]["id"]
    finally:
        client.delete(kind, record["id"])


def test_pipeline_configuration_project_is_optional(client, snapshot):
    """Allow PipelineConfigurations to be created and updated without a project."""
    record = client.create("PipelineConfiguration", {"code": "projectless"}, return_fields=["project"])
    try:
        assert record["project"] is None
        client.update("PipelineConfiguration", record["id"], {"project": snapshot["seed"]["project"]})
        assert client.update("PipelineConfiguration", record["id"], {"project": None})["project"] is None
    finally:
        client.delete("PipelineConfiguration", record["id"])


def test_booking_reference_mutations(client, snapshot):
    """Replay Booking creation, validation faults, and updates captured from the source."""
    from scripts.capture_shotgun_queries import capture_booking_mutations

    assert capture_booking_mutations(client, snapshot["seed"], []) == snapshot["booking_mutations"]


def test_booking_create_and_update_validation(client, snapshot):
    """Enforce observed Booking creation rules without rejecting valid updates."""
    project = snapshot["seed"]["project"]
    dates = {"start_date": "2031-02-04", "end_date": "2031-02-06"}
    for data, message in [
        ({"vacation": False}, "API create() Invalid booking: a non-vacation booking must have a project"),
        ({"project": project, "vacation": True}, "API create() Invalid booking: a vacation booking may not have a project"),
        ({"project": project}, "API create() CRUD ERROR #6: Create failed for [Booking]: Invalid properties for new Booking: start_date is required."),
        ({"project": project, "start_date": dates["start_date"]}, "API create() CRUD ERROR #6: Create failed for [Booking]: Invalid properties for new Booking: end_date is required."),
        ({"project": project, "start_date": dates["end_date"], "end_date": dates["start_date"]},
         "API create() CRUD ERROR #6: Create failed for [Booking]: Invalid properties for new Booking: start_date must be before end_date."),
    ]:
        with pytest.raises(Fault) as error:
            client.create("Booking", data)
        assert str(error.value) == message
    records = [
        client.create("Booking", {"project": project, **dates}),
        client.create("Booking", {"vacation": True, **dates}),
        client.create("Booking", {"project": project, "start_date": dates["start_date"], "end_date": dates["start_date"]}),
    ]
    try:
        record = records[0]
        for field in ("start_date", "end_date"):
            with pytest.raises(Fault) as error:
                client.update("Booking", record["id"], {field: None})
            assert str(error.value) == (
                f"API update() CRUD ERROR #5: Update failed for [Booking.{field}]: "
                f"Invalid properties for new Booking: {field} is required."
            )
        client.update("Booking", record["id"], {"start_date": "2031-02-07"})
        client.update("Booking", record["id"], {"project": None})
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Booking", "entity_id": record["id"],
                 "data": {"start_date": "2031-02-05"}},
                {"request_type": "update", "entity_type": "Booking", "entity_id": record["id"],
                 "data": {"end_date": None}},
            ])
        assert str(client.find_one("Booking", [["id", "is", record["id"]]], ["start_date"])["start_date"]) == "2031-02-07"
    finally:
        for record in records:
            client.delete("Booking", record["id"])


def test_text_mutation_normalization(client, snapshot):
    """Trim source-style text boundaries and turn blank values into null."""
    project = snapshot["seed"]["project"]
    record = client.create("Asset", {
        "project": project, "code": "  synthetic identifier  ", "sg_fake_sg_text": "\t text \n",
    })
    try:
        assert record["code"] == "synthetic identifier"
        assert record["sg_fake_sg_text"] == "text"
        for value, expected in (
            ("", None), (" \t\n", None), ("\x00", None), ("\u00a0", None),
            (" \u2003x\u2003 ", "\u2003x\u2003"), ("\x00x\x00", "x"),
        ):
            result = client.update("Asset", record["id"], {"sg_fake_sg_text": value})
            assert result["sg_fake_sg_text"] == expected
            assert client.find_one("Asset", [["id", "is", record["id"]]], ["sg_fake_sg_text"])["sg_fake_sg_text"] == expected
        for value in ("\x00", "\u2003"):
            with pytest.raises(Fault, match="Cannot set identifier field to empty"):
                client.update("Asset", record["id"], {"code": value})
    finally:
        client.delete("Asset", record["id"])


def test_update_scalars(client, snapshot):
    """Update scalar values atomically, including on retired entities."""
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    filters = [["id", "is", entity_id]]
    fields = ["code", "sg_fake_sg_text", "sg_fake_sg_date"]
    before = client.find_one("Asset", filters, fields)
    try:
        result = client.update("Asset", entity_id, {"code": "changed", "sg_fake_sg_text": "new"})
        assert result == {"type": "Asset", "id": entity_id, "code": "changed", "sg_fake_sg_text": "new"}
        with pytest.raises(Fault):
            client.update("Asset", entity_id, {"sg_fake_sg_text": "not saved", "sg_fake_sg_date": "2026-02-30"})
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"] == "new"
        assert client.delete("Asset", entity_id)
        assert client.update("Asset", entity_id, {"sg_fake_sg_text": None})["sg_fake_sg_text"] is None
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"], retired_only=True)["sg_fake_sg_text"] is None
        assert client.revive("Asset", entity_id)
    finally:
        client.revive("Asset", entity_id)
        client.update("Asset", entity_id, {field: before[field] for field in fields})


def test_checkbox_update_rejects_non_booleans_atomically(client, snapshot):
    """Checkboxes reject null and numeric values without committing other updates."""
    entity_id = snapshot["seed"]["entities"]["asset_beta"]["id"]
    filters = [["id", "is", entity_id]]
    before = client.find_one("Asset", filters, ["sg_fake_sg_text", "sg_fake_sg_checkbox"])
    for value, type_name, rendered in [(None, "NilClass", "nil"), (0, "Integer", "0")]:
        with pytest.raises(Fault) as error:
            client.update("Asset", entity_id, {"sg_fake_sg_text": "not saved", "sg_fake_sg_checkbox": value})
        assert str(error.value) == (
            "API update() Asset.sg_fake_sg_checkbox expected [FalseClass, TrueClass] "
            f"data type(s) but got {type_name}:\n{rendered}"
        )
        assert client.find_one("Asset", filters, ["sg_fake_sg_text", "sg_fake_sg_checkbox"]) == before


def test_scalar_mutation_type_validation(client, snapshot):
    """Match source integer, float, and duration classes and roll back invalid writes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "scalar type test"})
    filters = [["id", "is", asset["id"]]]
    try:
        with pytest.raises(Fault, match=r"expected \[BigDecimal, Float, NilClass\]"):
            client.update("Asset", asset["id"], {"sg_fake_sg_text": "rolled back", "sg_fake_sg_float": 1})
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"] is None
        with pytest.raises(Fault, match=r"expected \[Integer, NilClass\]"):
            client.update("Asset", asset["id"], {"sg_fake_sg_percent": 1.5})
        with pytest.raises(Fault) as error:
            client.update("Asset", asset["id"], {"sg_status_list": "not-valid"})
        assert str(error.value) == (
            "API update() CRUD ERROR #5: Update failed for [Asset.sg_status_list]: "
            "'not-valid' is not a valid status. Valid statuses: 'wtg', 'ip', 'fin'."
        )
        assert client.update("Asset", asset["id"], {"sg_fake_sg_percent": 1})["sg_fake_sg_percent"] == 1
        assert client.update("Asset", asset["id"], {"sg_fake_sg_duration": -1.9})["sg_fake_sg_duration"] == -1
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize(("kind", "field", "value", "ruby_value"), [
    ("Asset", "id", 5, "5"),
    ("Task", "split_durations", [1, 2], "[1, 2]"),
])
def test_read_only_field_mutations_match_source_faults(client, snapshot, kind, field, value, ruby_value):
    """Reject read-only fields with the source's create and update fault shapes.

    Creates accept ``id`` by default (``create_with_ids``), so only its update
    is checked here; ``test_create_with_ids.py`` covers the create fault.
    """
    project = snapshot["seed"]["project"]
    data = {"project": project, "content" if kind == "Task" else "code": "read-only test"}
    record = client.create(kind, data)
    try:
        for operation in ("update",) if field == "id" else ("create", "update"):
            with pytest.raises(Fault) as error:
                if operation == "create":
                    client.create(kind, {**data, field: value})
                else:
                    client.update(kind, record["id"], {field: value})
            assert str(error.value) == (
                f"API {operation}() {kind}.{field} is read only:\n"
                f'{{"field_name" => "{field}", "value" => {ruby_value}}}'
            )
        assert client.find_one(kind, [["id", "is", record["id"]]])
    finally:
        client.delete(kind, record["id"])


@pytest.mark.parametrize("field, valid", [("sg_fake_sg_list", "Alpha"), ("sg_status_list", "ip")])
def test_list_mutations_clear_blank_values(client, snapshot, field, valid):
    """Blank list and status values clear the field without trimming nonblank values."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "list blank test", field: "\u2003"})
    try:
        assert asset[field] is None
        assert client.update("Asset", asset["id"], {field: valid})[field] == valid
        assert client.update("Asset", asset["id"], {field: " \t"})[field] is None
        with pytest.raises(Fault):
            client.update("Asset", asset["id"], {field: f" {valid} "})
        with pytest.raises(Fault):
            client.update("Asset", asset["id"], {field: "\0"})
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize(("field", "detail"), [
    ("sg_fake_sg_list", "'invalid' is not a valid list value. Valid list values: 'Alpha', 'Beta', 'Gamma'."),
    ("sg_status_list", "'invalid' is not a valid status. Valid statuses: 'wtg', 'ip', 'fin'."),
])
def test_invalid_list_mutation_faults(client, snapshot, field, detail):
    """Return distinct source faults for create and update and roll back invalid writes."""
    project = snapshot["seed"]["project"]
    code = "invalid list creation"
    message = f"Update failed for [Asset.{field}]: {detail}"
    with pytest.raises(Fault) as error:
        client.create("Asset", {"project": project, "code": code, field: "invalid"})
    assert str(error.value) == (
        f"API create() CRUD ERROR #6: Invalid field value, update failed [5 - {message}]"
    )
    assert client.find_one("Asset", [["code", "is", code]]) is None

    asset = client.create("Asset", {"project": project, "code": "invalid list update"})
    try:
        with pytest.raises(Fault) as error:
            client.update("Asset", asset["id"], {"code": "not saved", field: "invalid"})
        assert str(error.value) == f"API update() CRUD ERROR #5: {message}"
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["code"])["code"] == asset["code"]
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize("field", [
    "sg_fake_sg_number", "sg_fake_sg_percent", "sg_fake_sg_duration", "sg_fake_sg_timecode",
])
def test_integer_mutations_enforce_source_storage_bounds(client, snapshot, field):
    """Reject values outside the source's signed 32-bit storage without partial writes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "integer bounds", field: 0})
    try:
        for value in (-(2**31), 2**31 - 1):
            assert client.update("Asset", asset["id"], {field: value})[field] == value
        for value in (-(2**31) - 1, 2**31):
            with pytest.raises(Fault) as error:
                client.update("Asset", asset["id"], {"sg_fake_sg_text": "rolled back", field: value})
            assert str(error.value) == f"API update() CRUD ERROR #5: Update failed for [Asset.{field}]: Invalid statement."
            with pytest.raises(Fault) as error:
                client.create("Asset", {"project": project, "code": "overflow", field: value})
            assert str(error.value) == (
                "API create() CRUD ERROR #6: Create failed for [Asset]: "
                "PG::NumericValueOutOfRange: ERROR:  integer out of range\n"
            )
        for value in (-(2**63) - 1, 2**63, 2**64):
            with pytest.raises(Fault) as error:
                client.update("Asset", asset["id"], {field: value})
            assert str(error.value) == (
                f"API update() CRUD ERROR #5: Update failed for [Asset.{field}]: "
                "            Provided value outside of the range of a signed 64bit integer.\n\n"
                "            PostgreSQL will treat the column type in question as a numeric.\n"
                "            This may result in a slow sequential scan due to a comparison\n"
                "            being performed between an integer or bigint value and a numeric value.\n\n"
                "            To allow for this potentially unwanted behavior, set\n"
                "            ActiveRecord::Base.raise_int_wider_than_64bit to false.\n"
            )
            with pytest.raises(Fault) as error:
                client.create("Asset", {"project": project, "code": "overflow", field: value})
            assert str(error.value) == (
                "API create() CRUD ERROR #6: Create failed for [Asset]: "
                "            Provided value outside of the range of a signed 64bit integer.\n"
            )
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["sg_fake_sg_text"])["sg_fake_sg_text"] is None
        if field == "sg_fake_sg_duration":
            assert client.update("Asset", asset["id"], {field: -2147483648.9})[field] == -(2**31)
            assert client.update("Asset", asset["id"], {field: 2147483647.9})[field] == 2**31 - 1
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize(("field", "input_value", "rounded", "same_value", "smaller"), [
    ("sg_fake_sg_float", 1.2345675, 1.234568, 1.2345684, 1.234567),
    ("sg_fake_sg_float", -0.0000005, -0.000001, -0.0000014, -0.000002),
    ("sg_fake_sg_currency", 1.005, 1.01, 1.014, 1.004),
    ("sg_fake_sg_currency", -2.675, -2.68, -2.684, -2.686),
])
def test_decimal_mutations_and_filters_use_source_precision(client, snapshot, field, input_value, rounded, same_value, smaller):
    """Round decimal writes and filter values to source precision, including half ties."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "decimal precision", field: input_value})
    try:
        assert asset[field] == rounded
        filters = [["id", "is", asset["id"]]]
        assert client.find_one("Asset", filters + [[field, "is", same_value]])
        assert client.find_one("Asset", filters + [[field, "greater_than", smaller]])
        assert client.update("Asset", asset["id"], {field: input_value})[field] == rounded
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize(("field", "accepted", "overflow"), [
    ("sg_fake_sg_float", 999999999.9999994, 999999999.9999996),
    ("sg_fake_sg_currency", 9999999999999.99, 9999999999999.996),
])
def test_dynamic_decimal_mutations_enforce_source_bounds(client, snapshot, field, accepted, overflow):
    """Enforce observed dynamic decimal storage bounds after rounding."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "decimal bounds", field: accepted})
    try:
        for value in (overflow, -overflow):
            with pytest.raises(Fault) as error:
                client.update("Asset", asset["id"], {field: value})
            assert str(error.value) == f"API update() CRUD ERROR #5: Update failed for [Asset.{field}]: Invalid statement."
            with pytest.raises(Fault) as error:
                client.create("Asset", {"project": project, "code": "overflow", field: value})
            assert str(error.value) == (
                "API create() CRUD ERROR #6: Create failed for [Asset]: "
                "PG::NumericValueOutOfRange: ERROR:  numeric field overflow\n"
            )
    finally:
        client.delete("Asset", asset["id"])


def test_datetime_mutations_normalize_to_utc(client, snapshot):
    """Return source-style update strings while storing normalized UTC datetimes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {
        "project": project, "code": "datetime mutation test",
        "sg_fake_sg_date_time": "2026-02-01T04:30:45+02:30",
    })
    filters = [["id", "is", asset["id"]]]
    field = "sg_fake_sg_date_time"
    try:
        assert asset[field] == datetime(2026, 2, 1, 2, 0, 45)
        for value, expected in [
            ("2026-02-01T04:30:45+02:30", "2026-02-01 02:00:45 UTC"),
            ("2026-02-30T00:00:00Z", "2026-03-02 00:00:00 UTC"),
            ("2026-01-01T23:59:60Z", "2026-01-02 00:00:00 UTC"),
            ("2026-01-01T00:00:00-14:00", "2026-01-01 14:00:00 UTC"),
        ]:
            assert client.update("Asset", asset["id"], {field: value})[field] == expected
            actual = client.find_one("Asset", filters, [field])[field]
            assert actual == datetime.strptime(expected, "%Y-%m-%d %H:%M:%S UTC")
        for value in ("2026-01-01T24:01:00Z", "2026-01-01T00:00:00+25:00"):
            with pytest.raises(Fault, match="Invalid date time format"):
                client.update("Asset", asset["id"], {field: value})
        assert client.update("Asset", asset["id"], {field: None})[field] is None
    finally:
        client.delete("Asset", asset["id"])


@pytest.mark.parametrize("kind", ["Project", "Department", "Step"])
def test_color_mutations(client, snapshot, kind):
    """Preserve color strings and reject malformed or out-of-range components."""
    entity_id = snapshot["seed"]["entities"]["secondary_project"]["id"] if kind == "Project" else 1
    try:
        assert client.update(kind, entity_id, {"color": "01,2,3"})["color"] == "01,2,3"
        for value, category in (("red", "format for"), ("256,2,3", "range in")):
            with pytest.raises(Fault, match=f"invalid {category} color value"):
                client.update(kind, entity_id, {"color": value})
        assert client.find_one(kind, [["id", "is", entity_id]], ["color"])["color"] == "01,2,3"
        assert client.update(kind, entity_id, {"color": None})["color"] is None
    finally:
        client.update(kind, entity_id, {"color": None})


def test_entity_type_mutations(client):
    """Return valid entity types and reject names absent from the source schema."""
    action = client.create("ActionMenuItem", {"title": "entity type test"})
    try:
        assert client.update("ActionMenuItem", action["id"], {"entity_type": "Project"})["entity_type"] == "Project"
        with pytest.raises(Fault, match="not a valid entity type"):
            client.update("ActionMenuItem", action["id"], {"entity_type": "AssetSiblingConnection"})
        assert client.find_one("ActionMenuItem", [["id", "is", action["id"]]], ["entity_type"])["entity_type"] == "Project"
        assert client.update("ActionMenuItem", action["id"], {"entity_type": None})["entity_type"] is None
    finally:
        client.delete("ActionMenuItem", action["id"])


def test_project_tracking_settings_mutations(client, snapshot):
    """Round-trip nested tracking settings and preserve them when a write fails."""
    project_id = snapshot["seed"]["entities"]["secondary_project"]["id"]
    settings = {"nested": {"enabled": True}, "values": [1, None]}
    try:
        assert client.update("Project", project_id, {"tracking_settings": settings})["tracking_settings"] == settings
        with pytest.raises(Fault, match="no implicit conversion"):
            client.update("Project", project_id, {"tracking_settings": []})
        assert client.find_one("Project", [["id", "is", project_id]], ["tracking_settings"])["tracking_settings"] == settings
        assert client.update("Project", project_id, {"tracking_settings": None})["tracking_settings"] is None
    finally:
        client.update("Project", project_id, {"tracking_settings": None})


def test_saved_filter_mutations(client):
    """Round-trip object and array filters without accepting scalar values."""
    saved = client.create("SavedFilter", {"code": "synthetic filter", "entity_type": "Asset"})
    try:
        for value in ({"nested": [1, None]}, [], [1, {"value": True}]):
            assert client.update("SavedFilter", saved["id"], {"filters": value})["filters"] == value
            assert client.find_one("SavedFilter", [["id", "is", saved["id"]]], ["filters"])["filters"] == value
        with pytest.raises(Fault, match="expected \\[Hash"):
            client.update("SavedFilter", saved["id"], {"filters": "invalid"})
        assert client.update("SavedFilter", saved["id"], {"filters": None})["filters"] is None
    finally:
        client.delete("SavedFilter", saved["id"])


def test_mutation_timestamps(client, snapshot):
    """Set creation timestamps and advance modification time only for real changes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "timestamp test"},
                          return_fields=["created_at", "updated_at"])
    old = "2001-01-01T00:00:00Z"
    shot = snapshot["seed"]["mutation_shot"]
    filters = [["id", "is", asset["id"]]]

    def backdate(kind, ident):
        """Set a known old timestamp without waiting for wall-clock seconds."""
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(f'UPDATE "{kind}" SET updated_at = ? WHERE id = ?', (old, ident))

    def modified(retired=False):
        """Read the current timestamp from the selected retirement state."""
        return client.find_one("Asset", filters, ["updated_at"], retired_only=retired)["updated_at"]

    try:
        assert asset["created_at"] is not None and asset["updated_at"] is not None
        assert asset["created_at"] == asset["updated_at"]
        backdate("Asset", asset["id"])
        baseline = modified()
        client.update("Asset", asset["id"], {"code": "timestamp test"})
        assert modified() == baseline
        client.update("Asset", asset["id"], {"code": "timestamp changed"})
        assert modified() > baseline
        backdate("Asset", asset["id"])
        client.update("Asset", asset["id"], {"shots": [shot]})
        assert modified() > baseline
        backdate("Asset", asset["id"])
        client.update("Asset", asset["id"], {"shots": [shot]})
        assert modified() == baseline
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"code": "rolled back"}},
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"sg_fake_sg_list": "invalid synthetic value"}},
            ])
        assert modified() == baseline
        client.delete("Asset", asset["id"])
        assert modified(True) > baseline
        backdate("Asset", asset["id"])
        assert client.delete("Asset", asset["id"]) is False
        assert modified(True) == baseline
        client.revive("Asset", asset["id"])
        assert modified() > baseline
    finally:
        client.delete("Asset", asset["id"])


def test_reverse_and_cascade_timestamps(client, snapshot):
    """Touch reverse-linked children and automatically retired dependents."""
    project = snapshot["seed"]["project"]
    parent = client.create("Asset", {"project": project, "code": "timestamp parent"})
    child = client.create("Asset", {"project": project, "code": "timestamp child"})
    task = client.create("Task", {"project": project, "content": "timestamp task", "entity": parent})
    old = "2001-01-01T00:00:00Z"
    try:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("UPDATE Asset SET updated_at = ? WHERE id = ?", (old, child["id"]))
            database.execute("UPDATE Task SET updated_at = ? WHERE id = ?", (old, task["id"]))
        client.update("Asset", parent["id"], {"sg_assets": [child]})
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["updated_at"])["updated_at"].year > 2001
        client.delete("Asset", parent["id"])
        assert client.find_one("Task", [["id", "is", task["id"]]], ["updated_at"], retired_only=True)["updated_at"].year > 2001
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute("UPDATE Task SET updated_at = ? WHERE id = ?", (old, task["id"]))
        client.revive("Asset", parent["id"])
        assert client.find_one("Task", [["id", "is", task["id"]]], ["updated_at"])["updated_at"].year > 2001
    finally:
        client.delete("Task", task["id"])
        client.delete("Asset", child["id"])
        client.delete("Asset", parent["id"])
