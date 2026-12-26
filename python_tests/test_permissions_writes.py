"""Check permission rules on create, update, retirement, uploads, and side effects.

Rules are edited directly in the synthetic site's stored catalog. Expected
denials, validation order, and batch rollbacks follow the reference server.
"""

import base64
import json
import sqlite3

import pytest
from shotgun_api3.shotgun import Fault

from permission_catalog import set_read_rules


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_entity_permissions_and_batch_rollback(permission_clients, kind):
    """Match reference create denials, validation order, and atomic batches for both callers."""
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    data = {"project": project, "code": "permission-create"}
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 42, "allow": False, "parameter_1": "Asset"},
    ])
    denial = (
        "API create() CRUD ERROR #7: Entity of type Asset cannot be created by this user. "
        "Rule: Synthetic role -- PermissionRule 42: DENY create_entity FOR entity_type => Asset"
    )
    with pytest.raises(Fault) as error:
        sg.create("Asset", data)
    assert str(error.value) == denial
    with pytest.raises(Fault, match="Asset.no_such_field doesn't exist"):
        sg.create("Asset", {**data, "no_such_field": 1})
    with pytest.raises(Fault, match="missing 'project' attribute"):
        sg.create("Asset", {"code": "permission-create"})

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 43, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault) as error:
        sg.create("Asset", data)
    assert str(error.value) == (
        "API create() CRUD ERROR #9: Entity of type Asset can not be accessed by this user. "
        "Rule: Synthetic role -- PermissionRule 43: DENY see_entity FOR entity_type => Asset"
    )
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "create_entity", [])
    with pytest.raises(Fault) as error:
        sg.create("Asset", data)
    assert str(error.value) == (
        "API create() CRUD ERROR #7: Entity of type Asset cannot be created by this user."
    )
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 44, "allow": False, "parameter_1": "Shot"},
    ])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 45, "allow": False, "parameter_1": "Asset", "parameter_2": "code"},
    ])
    assert "code" not in sg.create("Asset", data)
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": project, "code": "permission-batch-rollback"}},
            {"request_type": "create", "entity_type": "Shot",
             "data": {"project": project, "code": "permission-shot"}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        "API create() CRUD ERROR #7: Entity of type Shot cannot be created by this user. "
        "Rule: Synthetic role -- PermissionRule 44: DENY create_entity FOR entity_type => Shot"
    )
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT count(*) FROM Asset WHERE code = ?", ("permission-batch-rollback",),
        ).fetchone()[0] == 0


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_url_attachment_side_effect_requires_create_permission(permission_clients, kind):
    """Enforce Attachment create permissions for URL fields on create and update."""
    clients, path = permission_clients
    sg = clients[kind]
    denied = [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 54, "allow": False, "parameter_1": "Attachment"},
    ]
    set_read_rules(path, kind, "create_entity", denied)
    with pytest.raises(Fault) as error:
        sg.create("Asset", {
            "project": {"type": "Project", "id": 9000015},
            "code": "denied-url-attachment",
            "sg_creative_brief": {"url": "https://example.invalid/denied-create"},
        })
    assert str(error.value) == (
        "API create() CRUD ERROR #7: Entity of type Attachment cannot be created by this user. "
        "Rule: Synthetic role -- PermissionRule 54: DENY create_entity FOR entity_type => Attachment"
    )
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT count(*) FROM Asset WHERE code = 'denied-url-attachment'",
        ).fetchone()[0] == 0

    with pytest.raises(Fault, match="Entity of type Attachment cannot be created by this user"):
        sg.update("Asset", 9000011, {
            "sg_creative_brief": {"url": "https://example.invalid/denied-update"},
        })
    assert sg.find_one("Asset", [["id", "is", 9000011]], ["sg_creative_brief"])["sg_creative_brief"] is None

    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 54, "allow": True, "parameter_1": "Attachment"},
    ])
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 56, "allow": False, "parameter_1": "Attachment"},
    ])
    with pytest.raises(Fault, match="Entity of type Attachment can not be accessed"):
        sg.create("Asset", {
            "project": {"type": "Project", "id": 9000015},
            "code": "hidden-url-attachment",
            "sg_creative_brief": {"url": "https://example.invalid/hidden-create"},
        })

    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 55, "allow": True, "parameter_1": "Attachment"},
    ])
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    created = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "allowed-url-attachment",
        "sg_creative_brief": {"url": "https://example.invalid/allowed-create"},
    })
    assert created["sg_creative_brief"]["url"] == "https://example.invalid/allowed-create"
    assert sg.find("Attachment", [["id", "is", created["sg_creative_brief"]["id"]]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_upload_permissions_match_upload_specific_rules(permission_clients, kind, tmp_path):
    """Keep upload, thumbnail, and upload-created records outside CRUD write checks."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 57, "allow": False, "parameter_1": "Asset", "parameter_2": "image", "parameter_3": None},
        {"id": 58, "allow": False, "parameter_1": "Asset", "parameter_2": "filmstrip_image", "parameter_3": None},
        {"id": 59, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_creative_brief", "parameter_3": None},
    ])
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 60, "allow": False, "parameter_1": "Attachment"},
        {"id": 61, "allow": False, "parameter_1": "Tag"},
    ])
    image = tmp_path / "permission-thumbnail.png"
    image.write_bytes(base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
    ))
    uploaded_image = sg.upload_thumbnail("Asset", 9000011, str(image))
    uploaded_filmstrip = sg.upload_filmstrip_thumbnail("Asset", 9000011, str(image))
    assert uploaded_image > 0
    assert uploaded_filmstrip > 0

    text = tmp_path / "permission-upload.txt"
    text.write_bytes(b"synthetic permission upload")
    tag_name = f"permission-upload-{kind}"
    attachment_id = sg.upload(
        "Asset", 9000011, str(text), field_name="sg_creative_brief",
        display_name="permission upload", tag_list=tag_name,
    )
    saved = sg.find_one("Asset", [["id", "is", 9000011]], ["sg_creative_brief"])
    assert saved["sg_creative_brief"]["id"] == attachment_id
    attachment = sg.find_one("Attachment", [["id", "is", attachment_id]], ["tags"])
    assert [tag["name"] for tag in attachment["tags"]] == [tag_name]


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_result_ignores_record_visibility_condition(permission_clients, kind):
    """Return a newly created record even if its conditional read rule hides it."""
    clients, path = permission_clients
    sg = clients[kind]
    condition = {"path": "code", "relation": "is", "values": ["visible"]}
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 46, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps(condition),
    }])
    created = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "hidden-by-condition",
    })
    assert created["code"] == "hidden-by-condition"
    assert sg.find_one("Asset", [["id", "is", created["id"]]]) is None


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
@pytest.mark.parametrize(("entity", "field"), [
    ("Asset", "code"), ("Shot", "code"), ("Task", "content"), ("Version", "code"),
])
def test_create_requires_visible_project(permission_clients, kind, entity, field):
    """Match reference create faults for assigned, unassigned, and nonexistent projects."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 15, "allow": True, "parameter_1": None},
    ])
    assigned = {"type": "Project", "id": 9000015}
    unassigned = {"type": "Project", "id": 9000017}
    missing = {"type": "Project", "id": 999999999}
    assert sg.create(entity, {"project": assigned, field: "assigned-create"})["type"] == entity
    for project, code, message in [
        (unassigned, 13, "can not be accessed by this user"),
        (missing, 3, "does not exist"),
    ]:
        with pytest.raises(Fault) as error:
            sg.create(entity, {"project": project, field: "blocked-create"})
        assert str(error.value) == (
            f"API create() CRUD ERROR #{code}: Invalid project: project [{project['id']}] {message}."
        )


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_project_visibility_rules_and_batch_rollback(permission_clients, kind):
    """Honor project entity and conditional rules, and roll back denied batches."""
    clients, path = permission_clients
    sg = clients[kind]
    assigned = {"type": "Project", "id": 9000015}
    other = {"type": "Project", "id": 9000017}
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "Project"},
    ])
    with pytest.raises(Fault) as error:
        sg.create("Asset", {"project": assigned, "code": "hidden-project"})
    assert str(error.value) == (
        "API create() CRUD ERROR #13: Invalid project: project [9000015] "
        "can not be accessed by this user."
    )
    with pytest.raises(Fault) as error:
        sg.create("Episode", {
            "project": assigned, "code": "hidden-project-episode",
        })
    assert str(error.value) == (
        "API create() CRUD ERROR #13: Invalid project: project [9000015] "
        "can not be accessed by this user."
    )
    with pytest.raises(Fault) as error:
        sg.create("Note", {
            "project": assigned, "subject": "hidden-project-note",
        })
    assert str(error.value) == (
        "API create() CRUD ERROR #13: Invalid project: project [9000015] "
        "can not be accessed by this user."
    )
    with pytest.raises(Fault) as error:
        sg.create("Asset", {"project": {"type": "Project", "id": 999999999}, "code": "missing"})
    assert str(error.value) == (
        "API create() CRUD ERROR #3: Invalid project: project [999999999] does not exist."
    )
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    condition = {"path": "name", "relation": "is", "values": ["synthetic-other-project"]}
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 48, "allow": False, "parameter_1": "Project",
        "retrieve_value": json.dumps(condition),
    }])
    assert sg.create("Asset", {"project": other, "code": "visible-project"})["type"] == "Asset"
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": other, "code": "visible-project-rollback"}},
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": assigned, "code": "hidden-project"}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        "API create() CRUD ERROR #13: Invalid project: project [9000015] "
        "can not be accessed by this user."
    )
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT count(*) FROM Asset WHERE code = ?", ("visible-project-rollback",),
        ).fetchone()[0] == 0


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_task_template_allows_projectless_task_with_hidden_project(permission_clients, kind):
    """Allow a projectless Task made from a TaskTemplate despite Project visibility denial."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "Project"},
    ])
    template = sg.create("TaskTemplate", {"code": f"projectless-{kind}"})
    task = sg.create(
        "Task",
        {"content": f"projectless-{kind}", "task_template": template},
        return_fields=["project"],
    )
    assert task["project"] is None
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 55, "allow": False, "parameter_1": "Task"},
    ])
    with pytest.raises(Fault, match="Entity of type Task can not be deleted"):
        sg.delete("Task", task["id"])
    assert sg.delete("TaskTemplate", template["id"])
    assert sg.find_one("Task", [["id", "is", task["id"]]], retired_only=True)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_with_retired_project_and_assignment_rule(permission_clients, kind):
    """Keep retired projects usable without assignment restrictions, as observed."""
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000017}
    with sqlite3.connect(path) as database:
        database.execute(
            "INSERT INTO _fake_sg_retired_entities VALUES ('Project', ?)", (project["id"],),
        )
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 15, "allow": True, "parameter_1": None},
    ])
    with pytest.raises(Fault) as error:
        sg.create("Asset", {"project": project, "code": "retired-project"})
    assert str(error.value) == (
        "API create() CRUD ERROR #13: Invalid project: project [9000017] "
        "can not be accessed by this user."
    )
    set_read_rules(path, kind, "see_assigned_projects_only", [])
    assert sg.create("Asset", {"project": project, "code": "retired-project"})["type"] == "Asset"


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_schema_field_and_work_schedule_permissions(permission_clients, kind):
    """Check DisplayColumn rules for schema edits and WorkDayRule creation for schedules."""
    clients, path = permission_clients
    sg = clients[kind]
    allow_all = {"id": 12, "allow": True, "parameter_1": None}
    field = sg.schema_field_create("Asset", "text", "Permission Probe")
    assert sg.schema_field_update("Asset", field, {"description": "allowed"})
    assert sg.work_schedule_update("2026-01-05", False, user={"type": "HumanUser", "id": 9000001})
    set_read_rules(path, kind, "create_entity", [
        allow_all, {"id": 40, "allow": False, "parameter_1": "DisplayColumn"},
        {"id": 44, "allow": False, "parameter_1": "WorkDayRule"},
    ])
    with pytest.raises(Fault, match=r"^API schema_field_create\(\) RuntimeError: "
                                    r"User doesn't have permission to create a Field$"):
        sg.schema_field_create("Asset", "text", "Permission Refused")
    assert "sg_permission_refused" not in sg.schema_field_read("Asset")
    with pytest.raises(Fault, match=r"^Entity of type WorkDayRule cannot be created by this user\.$"):
        sg.work_schedule_update("2026-01-05", False, user={"type": "HumanUser", "id": 9000001})
    # A field-specific rule doesn't govern schema updates; the generic one does.
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 41, "allow": True, "parameter_1": "DisplayColumn", "parameter_2": "description",
         "parameter_3": None},
        {"id": 42, "allow": False, "parameter_1": "DisplayColumn", "parameter_2": None,
         "parameter_3": None},
    ])
    with pytest.raises(Fault, match=r"^API schema_field_update\(\) RuntimeError: "
                                    r"User doesn't have permission to configure Field properties\.$"):
        sg.schema_field_update("Asset", field, {"description": "refused"})
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 43, "allow": False, "parameter_1": "DisplayColumn"},
    ])
    with pytest.raises(Fault, match=r"^API schema_field_delete\(\) RuntimeError: "
                                    r"User doesn't have permission to retire a Field$"):
        sg.schema_field_delete("Asset", field)
    assert sg.schema_field_read("Asset", field)[field]["description"]["value"] == "allowed"


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_follow_checks_the_followers_visibility(permission_clients, kind):
    """Refuse follows of records the follower can't see, whoever calls, like the source."""
    clients, path = permission_clients
    sg = clients[kind]
    follower = {"type": "HumanUser", "id": 9000003}
    asset = {"type": "Asset", "id": 9000011}
    with pytest.raises(Fault, match=r"^API follow\(\) entity not found: Asset 9000003$"):
        sg.follow(follower, {"type": "Asset", "id": 99999999})
    assert sg.follow(follower, asset)["followed"] is True
    # The follower's role (the human role) decides, not the caller's.
    set_read_rules(path, "HumanUser", "see_entity_condition", [
        {"id": 50, "allow": False, "parameter_1": "Asset",
         "retrieve_value": json.dumps({"path": "id", "relation": "is", "values": [0]})},
    ])
    with pytest.raises(Fault) as error:
        sg.follow(follower, {"type": "Asset", "id": 9000013})
    assert str(error.value) == "API follow() HumanUser 9000003 doesn't have permission to see  "
    # Unfollowing has no check.
    assert sg.unfollow(follower, asset)["unfollowed"] is True


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_same_level_rule_conflicts_deny(permission_clients, kind):
    """Let the denial win between equally specific allow and deny rules, as the source does."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 45, "allow": True, "parameter_1": "Asset", "parameter_2": "description",
         "parameter_3": None},
        {"id": 46, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
         "parameter_3": None},
    ])
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"description": "conflict"})
    assert str(error.value).startswith(
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.description]. "
        "Rule: Synthetic role -- PermissionRule 46: DENY update_field FOR entity_type => Asset, "
        "field_name => description"
    )
    assert sg.update("Asset", 9000011, {"code": "synthetic-asset"})["code"] == "synthetic-asset"
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": True, "parameter_1": "Asset"},
        {"id": 48, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault, match="PermissionRule 48: DENY see_entity"):
        sg.find("Asset", [], ["code"])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_condition_precedence_and_connection_side_effects(permission_clients, kind):
    """Match the source's mix of field rules and entity- and field-level update conditions."""
    clients, path = permission_clients
    sg = clients[kind]
    never = json.dumps({"path": "id", "relation": "is", "values": [0]}, separators=(",", ":"))
    always = json.dumps({"path": "id", "relation": "is_not", "values": [0]}, separators=(",", ":"))
    playlist = sg.create("Playlist", {"code": "synthetic-playlist",
                                      "project": {"type": "Project", "id": 9000015}})
    version = {"type": "Version", "id": 9000027}

    def condition(rule_id, field, raw):
        """Build a stored conditional update rule for Asset."""
        return {"id": rule_id, "allow": False, "parameter_1": "Asset", "parameter_2": field,
                "parameter_3": None, "retrieve_value": raw}

    def refused(field, value):
        """Return the fault text of a refused Asset update."""
        with pytest.raises(Fault) as error:
            sg.update("Asset", 9000011, {field: value})
        return str(error.value)

    prefix = "API update() CRUD ERROR #4: The field is not editable for this user: "
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 61, "allow": True, "parameter_1": "Asset", "parameter_2": "code", "parameter_3": None},
    ])
    # An entity-level condition applies even to a field with its own allow rule.
    set_read_rules(path, kind, "update_field_condition", [condition(60, None, never)])
    assert refused("code", "x") == (
        f"{prefix}[Asset.code]. Rule: Synthetic role -- PermissionRule 60: update_field_condition "
        f"FOR entity_type => Asset, field_name => , field_value => .  RULE: {never}"
    )
    # A field-level condition replaces the entity-level one for its field.
    set_read_rules(path, kind, "update_field_condition", [
        condition(60, None, never), condition(62, "code", always),
    ])
    assert sg.update("Asset", 9000011, {"code": "synthetic-asset"})["code"] == "synthetic-asset"
    set_read_rules(path, kind, "update_field_condition", [
        condition(60, None, always), condition(62, "code", never),
    ])
    assert "PermissionRule 62: update_field_condition" in refused("code", "x")
    # An explicit denial is reported before any condition.
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 63, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
         "parameter_3": None},
    ])
    assert "PermissionRule 63: DENY update_field" in refused("description", "x")
    # Multi-entity updates ignore the Connection's own rules and the other side's update rules.
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 64, "allow": False, "parameter_1": "PlaylistVersionConnection"},
    ])
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 65, "allow": False, "parameter_1": "PlaylistVersionConnection"},
    ])
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 66, "allow": False, "parameter_1": "Version", "parameter_2": None, "parameter_3": None},
    ])
    assert sg.update("Playlist", playlist["id"], {"versions": [version]})["versions"][0]["id"] == 9000027
    assert sg.update("Playlist", playlist["id"], {"versions": []})["versions"] == []


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_retirement_permissions_and_batch_rollback(permission_clients, kind):
    """Apply observed retirement, visibility, and conditional rules to both callers."""
    clients, path = permission_clients
    sg = clients[kind]
    asset_id = 9000011
    generic = {"id": 14, "allow": True, "parameter_1": None}
    denied = {"id": 55, "allow": False, "parameter_1": "Asset"}
    set_read_rules(path, kind, "retire_entity", [generic, denied])
    for method, verb in (("delete", "deleted"), ("revive", "revived")):
        with pytest.raises(Fault) as error:
            getattr(sg, method)("Asset", asset_id)
        assert str(error.value) == (
            f"API {method}() CRUD ERROR #4: Entity of type Asset can not be {verb} by this user. "
            "Rule: Synthetic role -- PermissionRule 55: DENY retire_entity FOR entity_type => Asset"
        )
    with pytest.raises(Fault, match="with id=999999999 does not exist"):
        sg.delete("Asset", 999999999)
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": asset_id,
             "data": {"code": "rolled-back"}},
            {"request_type": "delete", "entity_type": "Asset", "entity_id": asset_id},
        ])
    assert str(error.value).startswith("API batch() request with index 1 failed.  All requests rolled back.")
    assert sg.find_one("Asset", [["id", "is", asset_id]], ["code"])["code"] == "synthetic-asset"
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 56, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault) as error:
        sg.delete("Asset", asset_id)
    assert str(error.value) == (
        "API delete() CRUD ERROR #7: Entity of type Asset can not be accessed by this user. "
        "Rule: Synthetic role -- PermissionRule 56: DENY see_entity FOR entity_type => Asset"
    )
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    condition = {"path": "code", "relation": "is", "values": ["synthetic-asset"]}
    raw = json.dumps(condition, separators=(",", ":"))
    set_read_rules(path, kind, "retire_entity_condition", [{
        "id": 57, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    with pytest.raises(Fault, match="DENY retire_entity"):
        sg.delete("Asset", asset_id)
    set_read_rules(path, kind, "retire_entity", [generic])
    assert sg.delete("Asset", asset_id)
    assert sg.revive("Asset", asset_id)
    sg.update("Asset", asset_id, {"code": "nonmatching"})
    with pytest.raises(Fault) as error:
        sg.delete("Asset", asset_id)
    assert str(error.value) == (
        f"API delete() CRUD ERROR #4.1: Entity Asset {asset_id} can not be deleted by this user. "
        "Rule: Synthetic role -- PermissionRule 57: retire_entity_condition FOR entity_type => Asset.  "
        f"RULE: {raw}"
    )
    set_read_rules(path, kind, "retire_entity_condition", [])
    assert sg.delete("Asset", asset_id)
    set_read_rules(path, kind, "retire_entity_condition", [{
        "id": 57, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    with pytest.raises(Fault, match=r"revive\(\) CRUD ERROR #4\.1"):
        sg.revive("Asset", asset_id)
    set_read_rules(path, kind, "retire_entity_condition", [])
    assert sg.revive("Asset", asset_id)
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 58, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    set_read_rules(path, kind, "retire_entity", [generic, denied])
    with pytest.raises(Fault) as error:
        sg.delete("Asset", asset_id)
    assert str(error.value) == "API delete() CRUD ERROR #181: Entity can not be accessed by this user."
    set_read_rules(path, kind, "see_entity_condition", [])
    set_read_rules(path, kind, "retire_entity", [generic])
    assert sg.delete("Asset", asset_id)
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 58, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    with pytest.raises(Fault) as error:
        sg.revive("Asset", asset_id)
    assert str(error.value) == "API revive() CRUD ERROR #1801: Entity can not be accessed by this user."
    set_read_rules(path, kind, "see_entity_condition", [])
    assert sg.revive("Asset", asset_id)
    set_read_rules(path, kind, "retire_entity", [])
    with pytest.raises(Fault) as error:
        sg.delete("Asset", asset_id)
    assert str(error.value) == (
        "API delete() CRUD ERROR #4: Entity of type Asset can not be deleted by this user."
    )


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_project_retirement_cascade_ignores_child_retirement_rule(permission_clients, kind):
    """Retiring a Project cascades to its Asset even when Asset retirement is denied."""
    clients, path = permission_clients
    sg = clients[kind]
    project = sg.create("Project", {
        "name": f"permission cascade {kind}",
        "code": f"permission-cascade-{kind}",
    })
    asset = sg.create("Asset", {
        "project": project,
        "code": f"permission-cascade-{kind}",
    })
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 55, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault, match="Entity of type Asset can not be deleted"):
        sg.delete("Asset", asset["id"])
    assert sg.delete("Project", project["id"])
    assert sg.find_one("Asset", [["id", "is", asset["id"]]], retired_only=True)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_asset_retirement_cascade_ignores_child_retirement_rules(permission_clients, kind):
    """Cascade Asset retirement through Task, Version, Note, and Reply despite child denials."""
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    asset = sg.create("Asset", {"project": project, "code": f"cascade-permission-{kind}"})
    task = sg.create("Task", {
        "project": project, "content": f"cascade-permission-{kind}", "entity": asset,
    })
    version = sg.create("Version", {
        "project": project, "code": f"cascade-permission-{kind}", "entity": asset,
    })
    note = sg.create("Note", {
        "project": project, "subject": f"cascade-permission-{kind}", "note_links": [asset],
    })
    reply = sg.create("Reply", {"entity": note, "content": f"cascade-permission-{kind}"})
    set_read_rules(path, kind, "retire_entity", [
        {"id": 14, "allow": True, "parameter_1": None},
        {"id": 55, "allow": False, "parameter_1": "Task"},
        {"id": 56, "allow": False, "parameter_1": "Version"},
        {"id": 57, "allow": False, "parameter_1": "Note"},
        {"id": 58, "allow": False, "parameter_1": "Reply"},
    ])
    with pytest.raises(Fault, match="Entity of type Task can not be deleted"):
        sg.delete("Task", task["id"])
    assert sg.delete("Asset", asset["id"])
    for entity, record in (
        ("Task", task), ("Version", version), ("Note", note), ("Reply", reply),
    ):
        assert sg.find_one(entity, [["id", "is", record["id"]]], retired_only=True)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_create_toolkit_events_allows_toolkit_event_log_entries(permission_clients, kind):
    """Let `create_toolkit_events` create `Toolkit_` events that `create_entity` denies.

    The reference allowed `Toolkit_` events (case-sensitive, including in
    batches) when only that rule allowed them, refused every event when neither
    rule did, and allowed every event when `create_entity` did.
    """
    clients, path = permission_clients
    sg = clients[kind]
    denial = (
        "API create() CRUD ERROR #7: Entity of type EventLogEntry cannot be created by this user. "
        "Rule: Synthetic role -- PermissionRule 43: DENY create_entity FOR entity_type => EventLogEntry"
    )
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 43, "allow": False, "parameter_1": "EventLogEntry"},
    ])

    def create(event_type):
        """Create one event and return its type, or the fault text."""
        try:
            return sg.create("EventLogEntry", {"event_type": event_type})["event_type"]
        except Fault as error:
            return str(error)

    set_read_rules(path, kind, "create_toolkit_events", [{"id": 44, "allow": True, "parameter_1": None}])
    assert create("Toolkit_App_Startup") == "Toolkit_App_Startup"
    assert create("toolkit_lower") == denial
    assert create("Probe_Custom_Event") == denial
    batch = sg.batch([{"request_type": "create", "entity_type": "EventLogEntry",
                       "data": {"event_type": "Toolkit_Batch"}}])
    assert batch[0]["event_type"] == "Toolkit_Batch"
    set_read_rules(path, kind, "create_toolkit_events", [{"id": 44, "allow": False, "parameter_1": None}])
    assert create("Toolkit_App_Startup") == denial
    set_read_rules(path, kind, "create_entity", [{"id": 12, "allow": True, "parameter_1": None}])
    assert create("Probe_Custom_Event") == "Probe_Custom_Event"


def tag_ids(path, name):
    """Return active Tag IDs with a name, read straight from SQLite to bypass permissions."""
    with sqlite3.connect(path) as database:
        return [row[0] for row in database.execute(
            "SELECT id FROM Tag WHERE lower(name) = lower(?) AND id NOT IN "
            "(SELECT entity_id FROM _fake_sg_retired_entities WHERE entity_type = 'Tag')",
            (name,),
        )]


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_tag_list_creates_tags_despite_tag_rules(permission_clients, kind):
    """Create and reuse `tag_list` Tags even when the caller can't create or edit Tags.

    The reference created new Tags and reused existing ones case-insensitively,
    in standalone writes and batches, while the caller was denied creating Tags,
    updating `Tag.name`, and seeing `Tag.name`. Updating `Asset.tags` is denied
    only on update; the create ignores that rule, like other update rules.
    """
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    existing = sg.create("Tag", {"name": f"existing-{kind}"})
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 61, "allow": False, "parameter_1": "Tag"},
    ])
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 62, "allow": False, "parameter_1": "Tag", "parameter_2": "name", "parameter_3": None},
        {"id": 63, "allow": False, "parameter_1": "Asset", "parameter_2": "tags", "parameter_3": None},
    ])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 64, "allow": False, "parameter_1": "Tag", "parameter_2": "name"},
    ])
    with pytest.raises(Fault, match="Entity of type Tag cannot be created"):
        sg.create("Tag", {"name": f"direct-{kind}"})

    created = sg.create("Asset", {
        "code": "tagged", "project": project, "tag_list": [f"new-{kind}", f"EXISTING-{kind}"],
    })
    # The stored name is returned; the reference's order for several names wasn't checked.
    assert sorted(created["tag_list"]) == [f"existing-{kind}", f"new-{kind}"]
    assert len(tag_ids(path, f"new-{kind}")) == 1
    assert tag_ids(path, f"existing-{kind}") == [existing["id"]]
    batch = sg.batch([{"request_type": "create", "entity_type": "Asset",
                       "data": {"code": "tagged", "project": project, "tag_list": [f"batch-{kind}"]}}])
    assert batch[0]["tag_list"] == [f"batch-{kind}"]

    with pytest.raises(Fault) as error:
        sg.update("Asset", created["id"], {"tag_list": [f"refused-{kind}"]})
    assert str(error.value) == (
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.tags]. "
        "Rule: Synthetic role -- PermissionRule 63: DENY update_field FOR entity_type => Asset, "
        "field_name => tags, field_value => "
    )
    # The Tag made before the denial is kept, as on the reference.
    assert len(tag_ids(path, f"refused-{kind}")) == 1

    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 65, "allow": False, "parameter_1": "Asset", "parameter_2": "tags"},
    ])
    hidden = sg.create("Asset", {"code": "tagged", "project": project, "tag_list": [f"hidden-{kind}"]})
    assert "tag_list" not in hidden
    assert len(tag_ids(path, f"hidden-{kind}")) == 1


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_tag_list_tags_outlive_failed_standalone_writes(permission_clients, kind):
    """Keep Tags that `tag_list` made when the rest of a standalone write faults.

    The reference kept them after unknown fields, wrong value types, invalid
    projects, and create denials, but rolled them back with a failed batch.
    """
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}

    def refused(name, **data):
        """Create an Asset with one new tag that must fault, and count that tag's records."""
        with pytest.raises(Fault):
            sg.create("Asset", {"code": "tagged", "project": project, "tag_list": [name], **data})
        return len(tag_ids(path, name))

    assert refused(f"unknown-{kind}", sg_no_such_field=1) == 1
    assert refused(f"type-{kind}", code=5) == 1
    assert refused(f"project-{kind}", project={"type": "Project", "id": 99999999}) == 1
    with pytest.raises(Fault, match=r"request with index 1 failed"):
        sg.batch([
            {"request_type": "create", "entity_type": "Asset",
             "data": {"code": "tagged", "project": project, "tag_list": [f"batch-{kind}"]}},
            {"request_type": "create", "entity_type": "Asset", "data": {"code": 5}},
        ])
    assert tag_ids(path, f"batch-{kind}") == []
    set_read_rules(path, kind, "create_entity", [
        {"id": 12, "allow": True, "parameter_1": None},
        {"id": 42, "allow": False, "parameter_1": "Asset"},
    ])
    assert refused(f"denied-{kind}") == 1


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
@pytest.mark.parametrize("hidden_by", ["rule", "condition"])
def test_multi_entity_links_to_hidden_records_are_not_legal(permission_clients, kind, hidden_by):
    """Refuse multi-entity links to records the caller can't see, like missing records.

    The reference faulted direct `tags` links, `tag_list` names, and `add`
    updates to hidden Tags (keeping a Tag that `tag_list` had just made), but
    accepted an empty list. Single-entity links to hidden records were stored;
    the create result showed them as `None` and the update result echoed them.
    """
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    tag = sg.create("Tag", {"name": f"hidden-{kind}-{hidden_by}"})
    never = json.dumps({"path": "id", "relation": "is", "values": [0]})
    if hidden_by == "rule":
        set_read_rules(path, kind, "see_entity", [
            {"id": 10, "allow": True, "parameter_1": None},
            {"id": 66, "allow": False, "parameter_1": "Tag"},
            {"id": 67, "allow": False, "parameter_1": "Shot"},
        ])
    else:
        set_read_rules(path, kind, "see_entity_condition", [
            {"id": 66, "allow": False, "parameter_1": "Tag", "retrieve_value": never},
            {"id": 67, "allow": False, "parameter_1": "Shot", "retrieve_value": never},
        ])
    create_fault = ("API create() CRUD ERROR #6: Invalid field value, update failed "
                    "[5 - Update failed for [Asset.tags]: Value is not legal.]")
    update_fault = "API update() CRUD ERROR #5: Update failed for [Asset.tags]: Value is not legal."

    def fault_text(call):
        """Return the fault a call raises."""
        with pytest.raises(Fault) as error:
            call()
        return str(error.value)

    assert fault_text(lambda: sg.create("Asset", {"code": "x", "project": project, "tags": [tag]})) == create_fault
    assert fault_text(lambda: sg.update("Asset", 9000011, {"tags": [tag]})) == update_fault
    assert fault_text(lambda: sg.update(
        "Asset", 9000011, {"tags": [tag]}, multi_entity_update_modes={"tags": "add"},
    )) == update_fault
    assert fault_text(lambda: sg.update("Asset", 9000011, {"tag_list": [tag["name"]]})) == update_fault
    new_name = f"new-{kind}-{hidden_by}"
    assert fault_text(lambda: sg.create(
        "Asset", {"code": "x", "project": project, "tag_list": [new_name]},
    )) == create_fault
    assert len(tag_ids(path, new_name)) == 1
    assert sg.create("Asset", {"code": "x", "project": project, "tags": []})["tags"] == []

    with sqlite3.connect(path) as database:
        shot_id = database.execute(
            "INSERT INTO Shot (code, project__type, project__id) VALUES ('hidden', 'Project', 9000015)"
        ).lastrowid
    shot = {"type": "Shot", "id": shot_id}
    task = sg.create("Task", {"content": "linked", "project": project, "entity": shot})
    assert task["entity"] is None
    updated = sg.update("Task", task["id"], {"entity": shot})
    assert (updated["entity"]["type"], updated["entity"]["id"]) == ("Shot", shot_id)
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT entity__type, entity__id FROM Task WHERE id = ?", (task["id"],)
        ).fetchone() == ("Shot", shot_id)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_other_retirement_cascades_ignore_child_retirement_rules(permission_clients, kind):
    """Cascade and restore Shot, Sequence, Version, Note, Playlist, Task, and Asset children despite denials.

    The reference retired and revived every child below while the caller was
    denied retiring the child types.
    """
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    shot = sg.create("Shot", {"project": project, "code": "cascade rules shot"})
    sequence = sg.create("Sequence", {"project": project, "code": "cascade rules sequence"})
    version = sg.create("Version", {"project": project, "code": "cascade rules", "entity": shot})
    playlist = sg.create("Playlist", {"project": project, "code": "cascade rules", "versions": [version]})
    first = sg.create("Task", {"project": project, "content": "cascade first", "entity": shot})
    second = sg.create("Task", {
        "project": project, "content": "cascade second", "entity": shot, "upstream_tasks": [first],
    })
    note = sg.create("Note", {"project": project, "subject": "cascade rules", "note_links": [version]})
    reply = sg.create("Reply", {"entity": note, "content": "cascade rules"})
    asset = sg.create("Asset", {"project": project, "code": "cascade rules", "shots": [shot]})
    sequence_task = sg.create("Task", {"project": project, "content": "sequence", "entity": sequence})
    connection = sg.find_one("PlaylistVersionConnection", [["playlist", "is", playlist]])
    dependency = sg.find_one("TaskDependency", [["task", "is", second]])
    asset_shot = sg.find_one("AssetShotConnection", [["asset", "is", asset]])
    assert connection and dependency and asset_shot
    cases = [
        ("Note", note, [("Reply", reply)]),
        ("Version", version, [("Note", note), ("Reply", reply)]),
        ("Playlist", playlist, [("PlaylistVersionConnection", connection)]),
        ("Task", first, [("TaskDependency", dependency)]),
        ("Asset", asset, [("AssetShotConnection", asset_shot)]),
        ("Sequence", sequence, [("Task", sequence_task)]),
        ("Shot", shot, [("Task", first), ("Task", second), ("Version", version)]),
    ]
    for parent_kind, parent, children in cases:
        denied = sorted({child_kind for child_kind, _ in children})
        set_read_rules(path, kind, "retire_entity", [
            {"id": 14, "allow": True, "parameter_1": None},
            *({"id": 60 + index, "allow": False, "parameter_1": child_kind}
              for index, child_kind in enumerate(denied)),
        ])
        with pytest.raises(Fault, match=f"Entity of type {denied[0]} can not be deleted"):
            sg.delete(denied[0], next(child["id"] for child_kind, child in children if child_kind == denied[0]))
        assert sg.delete(parent_kind, parent["id"]), parent_kind
        for child_kind, child in children:
            assert sg.find_one(child_kind, [["id", "is", child["id"]]], retired_only=True), (
                parent_kind, child_kind,
            )
        assert sg.revive(parent_kind, parent["id"]), parent_kind
        for child_kind, child in children:
            assert sg.find_one(child_kind, [["id", "is", child["id"]]]), (parent_kind, child_kind)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_project_visibility(permission_clients, kind):
    """Match reference updates moving records into inaccessible projects."""
    clients, path = permission_clients
    sg = clients[kind]
    assigned = {"type": "Project", "id": 9000015}
    unassigned = {"type": "Project", "id": 9000017}
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 15, "allow": True, "parameter_1": None},
    ])
    with pytest.raises(Fault, match=r"CRUD ERROR #18: Entity can not be accessed"):
        sg.update("Asset", 9000013, {"description": "blocked"})
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": 9000011,
             "data": {"project": unassigned}},
            {"request_type": "update", "entity_type": "Asset", "entity_id": 9000011,
             "data": {"description": "blocked"}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        "API update() CRUD ERROR #18: Entity can not be accessed by this user."
    )
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT project__id FROM Asset WHERE id = 9000011",
        ).fetchone()[0] == assigned["id"]
    result = sg.update("Asset", 9000011, {"project": unassigned})
    assert result["project"]["id"] == unassigned["id"]
    assert sg.find_one("Asset", [["id", "is", 9000011]]) is None
    with sqlite3.connect(path) as database:
        assert database.execute(
            "SELECT project__id FROM Asset WHERE id = 9000011",
        ).fetchone()[0] == unassigned["id"]
        database.execute("UPDATE Asset SET project__id = ? WHERE id = 9000011", (assigned["id"],))
    set_read_rules(path, kind, "see_assigned_projects_only", [])
    note = sg.create("Note", {
        "project": assigned, "subject": f"hidden project update {kind}",
    })
    episode = sg.create("Episode", {
        "project": assigned, "code": f"hidden project update {kind}",
    })
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "Project"},
    ])
    result = sg.update("Asset", 9000011, {"project": unassigned})
    assert result["project"]["id"] == unassigned["id"]
    assert sg.update("Asset", 9000011, {"description": "allowed"})["description"] == "allowed"
    for entity, record in (("Note", note), ("Episode", episode)):
        result = sg.update(entity, record["id"], {"project": unassigned})
        assert result["project"]["id"] == unassigned["id"]
        assert sg.find_one(entity, [["id", "is", record["id"]]], ["project"])["project"] is None
    with pytest.raises(Fault, match=r"CRUD ERROR #5: Update failed for \[Asset\.project\]: Value is not legal"):
        sg.update("Asset", 9000011, {"project": {"type": "Project", "id": -1}})
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 48, "allow": False, "parameter_1": "Asset"},
    ])
    hidden_asset = {"type": "Asset", "id": 9000013}
    for _ in range(2):
        assert sg.update("Task", 9000012, {"entity": hidden_asset})["entity"]["id"] == hidden_asset["id"]
    assert sg.find_one("Task", [["id", "is", 9000012]], ["entity"])["entity"] is None
    result = sg.create(
        "Task", {"project": assigned, "entity": hidden_asset, "content": "hidden-link-create"},
        return_fields=["entity"],
    )
    assert result["entity"] is None


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_task_assignee_write_permissions(permission_clients, kind):
    """Reject explicit inaccessible assignees on create, set, and remove."""
    clients, path = permission_clients
    sg = clients[kind]
    target = {"type": "HumanUser", "id": 9000003}
    sg.update("Task", 9000012, {"task_assignees": [target]})
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "HumanUser"},
    ])
    message = "Update failed for [Task.task_assignees]: Value is not legal."
    for mode in ("set", "remove"):
        with pytest.raises(Fault) as error:
            sg.update("Task", 9000012, {"task_assignees": [target]},
                      multi_entity_update_modes={"task_assignees": mode})
        assert str(error.value) == "API update() CRUD ERROR #5: " + message
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "update", "entity_type": "Task", "entity_id": 9000012,
             "data": {"content": "rolled-back"}},
            {"request_type": "update", "entity_type": "Task", "entity_id": 9000012,
             "data": {"task_assignees": [target]}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        "API update() CRUD ERROR #5: " + message
    )
    assert sg.find_one("Task", [["id", "is", 9000012]], ["content"])["content"] == "synthetic-task"
    with pytest.raises(Fault) as error:
        sg.create("Task", {
            "project": {"type": "Project", "id": 9000015},
            "content": "hidden-assignee-create", "task_assignees": [target],
        })
    assert str(error.value) == (
        "API create() CRUD ERROR #6: Invalid field value, update failed [5 - " + message + "]"
    )
    assert sg.update("Task", 9000012, {"task_assignees": []})["task_assignees"] == []
    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 48, "allow": False, "parameter_1": "HumanUser",
        "retrieve_value": json.dumps({"path": "login", "relation": "is", "values": ["permission-human"]}),
    }])
    with pytest.raises(Fault) as error:
        sg.update("Task", 9000012, {"task_assignees": [target]})
    assert str(error.value) == "API update() CRUD ERROR #5: " + message
    assert sg.update("Task", 9000012, {
        "task_assignees": [{"type": "HumanUser", "id": 9000001}],
    })["task_assignees"][0]["id"] == 9000001


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_multi_entity_targets(permission_clients, kind):
    """Reject hidden multi-link targets on create and all update modes."""
    clients, path = permission_clients
    sg = clients[kind]
    project = {"type": "Project", "id": 9000015}
    asset = {"type": "Asset", "id": 9000011}
    shot_modes = {}
    note_modes = {}
    for mode in ("set", "add", "remove"):
        shot = sg.create("Shot", {"project": project, "code": f"multi-{mode}-{kind}"})
        note = sg.create("Note", {"project": project, "subject": f"multi-{mode}-{kind}"})
        if mode == "remove":
            sg.update("Shot", shot["id"], {"assets": [asset]})
            sg.update("Note", note["id"], {"note_links": [asset]})
        shot_modes[mode] = shot
        note_modes[mode] = note

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 57, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault, match=r"Invalid field value, update failed .*Shot\.assets"):
        sg.create("Shot", {"project": project, "code": "hidden-multi-create", "assets": [asset]})
    with pytest.raises(Fault, match=r"Invalid field value, update failed .*Note\.note_links"):
        sg.create("Note", {"project": project, "subject": "hidden-multi-create", "note_links": [asset]})

    for mode in ("set", "add", "remove"):
        with pytest.raises(Fault, match=rf"Update failed for \[Shot\.assets\]: Value is not legal"):
            sg.update(
                "Shot", shot_modes[mode]["id"], {"assets": [asset]},
                multi_entity_update_modes={"assets": mode},
            )
        with pytest.raises(Fault, match=rf"Update failed for \[Note\.note_links\]: Value is not legal"):
            sg.update(
                "Note", note_modes[mode]["id"], {"note_links": [asset]},
                multi_entity_update_modes={"note_links": mode},
            )

    assert sg.update("Shot", shot_modes["remove"]["id"], {"assets": []})["assets"] == []
    assert sg.update("Note", note_modes["remove"]["id"], {"note_links": []})["note_links"] == []
    with pytest.raises(Fault, match=r"Update failed for \[Shot\.assets\]: Value is not legal"):
        sg.batch([
            {"request_type": "update", "entity_type": "Shot",
             "entity_id": shot_modes["set"]["id"], "data": {"code": "rolled-back"}},
            {"request_type": "update", "entity_type": "Shot",
             "entity_id": shot_modes["set"]["id"], "data": {"assets": [asset]}},
        ])
    assert sg.find_one(
        "Shot", [["id", "is", shot_modes["set"]["id"]]], ["code"],
    )["code"] == f"multi-set-{kind}"


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_field_permissions_and_batch_rollback(permission_clients, kind):
    """Apply observed field denials to updates, but not to fields supplied on create."""
    clients, path = permission_clients
    sg = clients[kind]
    rules = [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 49, "allow": False, "parameter_1": "Asset", "parameter_2": "description", "parameter_3": None},
    ]
    set_read_rules(path, kind, "update_field", rules)
    denial = (
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.description]. "
        "Rule: Synthetic role -- PermissionRule 49: DENY update_field FOR "
        "entity_type => Asset, field_name => description, field_value => "
    )
    for value in ("after", "before"):
        with pytest.raises(Fault) as error:
            sg.update("Asset", 9000011, {"description": value})
        assert str(error.value) == denial
    with pytest.raises(Fault, match="Asset.no_such_field doesn't exist"):
        sg.update("Asset", 9000011, {"no_such_field": 1, "description": "after"})
    with pytest.raises(Fault, match="with id=999999999 does not exist"):
        sg.update("Asset", 999999999, {"description": "after"})
    created = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "create-with-field-denial", "description": "allowed",
    })
    assert created["description"] == "allowed"
    with pytest.raises(Fault) as error:
        sg.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": 9000011,
             "data": {"code": "rolled-back"}},
            {"request_type": "update", "entity_type": "Asset", "entity_id": 9000011,
             "data": {"description": "blocked"}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n" + denial
    )
    assert sg.find_one("Asset", [["id", "is", 9000011]], ["code"])["code"] == "synthetic-asset"
    set_read_rules(path, kind, "update_field", [
        rules[0],
        {"id": 50, "allow": False, "parameter_1": "Asset", "parameter_2": None, "parameter_3": None},
        {"id": 49, "allow": True, "parameter_1": "Asset", "parameter_2": "description", "parameter_3": None},
    ])
    assert sg.update("Asset", 9000011, {"description": "allowed"})["description"] == "allowed"
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"code": "blocked"})
    assert str(error.value).endswith(
        "PermissionRule 50: DENY update_field FOR entity_type => Asset, field_name => , field_value => "
    )
    set_read_rules(path, kind, "update_field", [])
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"description": "blocked"})
    assert str(error.value) == (
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.description]."
    )


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_field_visibility_and_conditions(permission_clients, kind):
    """Check visibility before updates and field conditions in request order."""
    clients, path = permission_clients
    sg = clients[kind]
    condition = {"path": "code", "relation": "is", "values": ["synthetic-asset"]}
    raw = json.dumps(condition, separators=(",", ":"))
    set_read_rules(path, kind, "update_field_condition", [{
        "id": 51, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
        "parameter_3": None, "retrieve_value": raw,
    }])
    assert sg.update("Asset", 9000011, {"description": "match"})["description"] == "match"
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"code": "nonmatch", "description": "blocked"})
    assert str(error.value) == (
        "API update() CRUD ERROR #4: The field is not editable for this user: [Asset.description]. "
        "Rule: Synthetic role -- PermissionRule 51: update_field_condition FOR "
        f"entity_type => Asset, field_name => description, field_value => .  RULE: {raw}"
    )
    assert sg.find_one("Asset", [["id", "is", 9000011]], ["code"])["code"] == "synthetic-asset"
    sg.update("Asset", 9000011, {"code": "nonmatch"})
    with pytest.raises(Fault):
        sg.update("Asset", 9000011, {"description": "blocked"})
    assert sg.update("Asset", 9000011, {"code": "synthetic-asset", "description": "allowed"})["description"] == "allowed"
    assert sg.update("Asset", 9000011, {"description": "allowed", "code": "nonmatch"})["code"] == "nonmatch"
    sg.update("Asset", 9000011, {"code": "synthetic-asset"})
    self_condition = {"path": "description", "relation": "is", "values": ["allowed"]}
    set_read_rules(path, kind, "update_field_condition", [{
        "id": 51, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
        "parameter_3": None, "retrieve_value": json.dumps(self_condition, separators=(",", ":")),
    }])
    assert sg.update("Asset", 9000011, {"description": "changed"})["description"] == "changed"
    with pytest.raises(Fault):
        sg.update("Asset", 9000011, {"description": "allowed"})
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 52, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
    ])
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"description": "hidden"})
    assert str(error.value) == (
        "API update() CRUD ERROR #2: Invalid field name: field [Asset.description] "
        "does not exist or user does not have access permission."
    )
    set_read_rules(path, kind, "see_field", [{"id": 11, "allow": True, "parameter_1": None, "parameter_2": None}])
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 53, "allow": False, "parameter_1": "Asset", "retrieve_value": raw,
    }])
    assert sg.update("Asset", 9000011, {"code": "nonmatch"})["code"] == "nonmatch"
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"code": "synthetic-asset"})
    assert str(error.value) == "API update() CRUD ERROR #18: Entity can not be accessed by this user."


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_status_value_permission(permission_clients, kind):
    """Apply status-specific update rules to the requested value, including unchanged values."""
    clients, path = permission_clients
    sg = clients[kind]
    with sqlite3.connect(path) as database:
        metadata = json.loads(database.execute(
            "SELECT official_schema FROM _fake_sg_display_columns "
            "WHERE entity_type = 'Asset' AND name = 'sg_status_list'",
        ).fetchone()[0])
    default_status = metadata["properties"]["default_value"]["value"]
    assert isinstance(default_status, str)
    with sqlite3.connect(path) as database:
        checkbox_metadata = json.loads(database.execute(
            "SELECT official_schema FROM _fake_sg_display_columns "
            "WHERE entity_type = 'Asset' AND name = 'sg_fake_sg_checkbox'",
        ).fetchone()[0])
    checkbox_default = checkbox_metadata["properties"]["default_value"]["value"]
    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 61, "allow": False, "parameter_1": "Asset",
         "parameter_2": "sg_fake_sg_checkbox", "parameter_3": None},
    ])
    created_with_checkbox_default = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "create-with-denied-checkbox-default",
    }, return_fields=["sg_fake_sg_checkbox"])
    assert created_with_checkbox_default["sg_fake_sg_checkbox"] == checkbox_default
    with pytest.raises(Fault):
        sg.update("Asset", created_with_checkbox_default["id"], {
            "sg_fake_sg_checkbox": checkbox_default,
        })

    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 54, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list", "parameter_3": "ip"},
    ])
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"sg_status_list": "ip"})
    assert str(error.value).endswith(
        "PermissionRule 54: DENY update_field FOR entity_type => Asset, "
        "field_name => sg_status_list, field_value => ip"
    )
    sg.update("Asset", 9000011, {"sg_status_list": "fin"})
    created = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015}, "code": "status-create", "sg_status_list": "ip",
    })
    with pytest.raises(Fault):
        sg.update("Asset", created["id"], {"sg_status_list": "ip"})

    set_read_rules(path, kind, "update_field", [
        {"id": 13, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        {"id": 62, "allow": False, "parameter_1": "Asset",
         "parameter_2": "sg_status_list", "parameter_3": default_status},
    ])
    created_with_default = sg.create("Asset", {
        "project": {"type": "Project", "id": 9000015},
        "code": "create-with-denied-default",
    }, return_fields=["sg_status_list"])
    assert created_with_default["sg_status_list"] == default_status
    with pytest.raises(Fault):
        sg.update("Asset", created_with_default["id"], {"sg_status_list": default_status})


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_update_status_transition_condition(permission_clients, kind):
    """Match transition conditions against the old status for human and script callers."""
    clients, path = permission_clients
    sg = clients[kind]
    condition = {"logical_operator": "or", "conditions": [
        {"path": "sg_status_list", "relation": "is", "values": ["wtg"]},
    ]}
    raw = json.dumps(condition, separators=(",", ":"))
    set_read_rules(path, kind, "update_field_condition", [
        {"id": 59, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
         "parameter_3": "ip", "retrieve_value": raw},
        {"id": 60, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
         "parameter_3": None, "retrieve_value": json.dumps({
             "path": "id", "relation": "is", "values": [-1], "system_field_update_deny_rule": True,
         }, separators=(",", ":"))},
    ])
    with sqlite3.connect(path) as database:
        database.execute("UPDATE Asset SET sg_status_list = 'wtg' WHERE id = 9000011")
    assert sg.update("Asset", 9000011, {"sg_status_list": "ip"})["sg_status_list"] == "ip"
    with pytest.raises(Fault):
        sg.update("Asset", 9000011, {"sg_status_list": "fin"})
    with sqlite3.connect(path) as database:
        database.execute("UPDATE Asset SET sg_status_list = 'fin' WHERE id = 9000011")
    with pytest.raises(Fault) as error:
        sg.update("Asset", 9000011, {"sg_status_list": "ip"})
    assert str(error.value).endswith(
        "PermissionRule 59: update_field_condition FOR entity_type => Asset, "
        f"field_name => sg_status_list, field_value => ip.  RULE: {raw}"
    )
