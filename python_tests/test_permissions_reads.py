"""Check how permission rules limit reads, filters, sorts, summaries, and searches.

Covers entity, field, and condition rules, current-user tokens, assigned
project limits, and dotted paths through hidden fields, as observed on the
reference server.
"""

import json
import sqlite3
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import AuthenticationFault, Fault

from permission_catalog import read_permission_catalog, set_read_rules, write_permission_catalog


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_schema_read_ignores_entity_and_field_visibility_rules(permission_clients, kind):
    """Keep schema metadata visible despite entity, field, and project rules."""
    clients, path = permission_clients
    sg = clients[kind]
    entity_before = sg.schema_entity_read()["Asset"]
    field_before = sg.schema_field_read("Asset", "description")
    assert "description" in field_before
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 65, "allow": False, "parameter_1": "Asset"},
    ])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 66, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
    ])
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 64, "allow": True, "parameter_1": None},
    ])
    assert sg.schema_entity_read()["Asset"] == entity_before
    assert sg.schema_field_read("Asset", "description") == field_before
    assert "description" in sg.schema_field_read("Asset")


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_multilink_summary_and_search_permissions(permission_clients, kind):
    """Keep hidden project members in summary groups but do not search their names."""
    clients, path = permission_clients
    sg = clients[kind]
    project = [["id", "is", 9000015]]
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 67, "allow": False, "parameter_1": "HumanUser"},
    ])
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 64, "allow": True, "parameter_1": None},
    ])
    grouped = sg.summarize(
        "Project", project, [{"field": "id", "type": "record_count"}],
        grouping=[{"field": "users", "type": "exact", "direction": "asc"}],
    )["groups"]
    assert {group["group_value"][0]["id"] for group in grouped} == {9000001, 9000003}
    assert all(group["group_name"] == "" for group in grouped)
    assert all(
        group["group_value"][0]["name"] == ""
        and group["group_value"][0]["valid"] == "valid"
        for group in grouped
    )
    assert sg.text_search("Synthetic human", {"Project": project})["matches"] == []


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_summary_and_search_permissions(permission_clients, kind):
    """Match observed summary and search entity, field, and record visibility."""
    clients, path = permission_clients
    sg = clients[kind]
    scope = [["id", "is", 9000011]]
    summaries = [{"field": "id", "type": "record_count"}]
    assert sg.summarize("Asset", scope, summaries)["summaries"]["id"] == 1
    assert len(sg.text_search("synthetic-asset", {"Asset": scope})["matches"]) == 1

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 61, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault) as error:
        sg.summarize("Asset", scope, summaries)
    assert str(error.value) == (
        "Entity of type Asset can not be accessed by this user. "
        "Rule: Synthetic role -- PermissionRule 61: DENY see_entity FOR entity_type => Asset"
    )
    assert sg.text_search("synthetic-asset", {"Asset": scope})["matches"] == []
    linked_search = sg.text_search("synthetic-asset", {"Task": [["id", "is", 9000012]]})
    assert len(linked_search["matches"]) == 1
    task_scope = [["id", "is", 9000012]]
    grouping = [{"field": "entity", "type": "exact", "direction": "asc"}]
    grouped = sg.summarize("Task", task_scope, summaries, grouping=grouping)
    assert grouped["groups"][0]["group_name"] == ""
    assert grouped["groups"][0]["group_value"] == {
        "type": "Asset", "id": 9000011, "name": "", "valid": "valid",
    }
    assert sg.summarize("Task", task_scope, [
        {"field": "entity.Asset.code", "type": "count"},
    ])["summaries"]["entity.Asset.code"] == 1

    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 62, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
    ])
    assert sg.summarize("Asset", scope, [{"field": "description", "type": "count"}]) == {
        "summaries": {}, "groups": [],
    }
    assert sg.summarize("Asset", scope, summaries, grouping=[
        {"field": "description", "type": "exact", "direction": "asc"},
    ]) == {"summaries": {"id": 1}, "groups": []}
    filtered = scope + [["description", "is", "not present"]]
    assert sg.summarize("Asset", filtered, summaries)["summaries"]["id"] == 1
    assert sg.text_search("synthetic-asset", {"Asset": filtered})["matches"] == []
    assert sg.summarize("Task", task_scope, [
        {"field": "entity.Asset.description", "type": "count"},
    ])["summaries"] == {}

    set_read_rules(path, kind, "see_field", [{"id": 11, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 63, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps({"path": "id", "relation": "is", "values": [-1]}),
    }])
    assert sg.summarize("Asset", scope, summaries)["summaries"]["id"] == 0
    assert sg.text_search("synthetic-asset", {"Asset": scope})["matches"] == []
    assert len(sg.text_search("synthetic-asset", {"Task": [["id", "is", 9000012]]})["matches"]) == 1
    grouped = sg.summarize("Task", task_scope, summaries, grouping=grouping)
    assert grouped["groups"][0]["group_value"]["name"] == ""
    set_read_rules(path, kind, "see_entity_condition", [])
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 64, "allow": True, "parameter_1": None},
    ])
    unassigned = [["id", "is", 9000013]]
    assert sg.summarize("Asset", unassigned, summaries)["summaries"]["id"] == 0
    assert sg.text_search("synthetic-other", {"Asset": unassigned})["matches"] == []
    assert sg.summarize("Asset", scope, summaries)["summaries"]["id"] == 1
    assert len(sg.text_search("synthetic-asset", {"Asset": scope})["matches"]) == 1


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_read_permissions_on_entities_fields_and_dotted_paths(permission_clients, kind):
    """Match the reference site's entity denials, field omission, and dotted filters."""
    clients, path = permission_clients
    sg = clients[kind]
    asset_filter = [["id", "is", 9000011]]
    task_filter = [["id", "is", 9000012]]
    fields = ["entity", "entity.Asset.code", "entity.Asset.sg_fake_sg_text"]
    assert sg.find_one("Asset", asset_filter, ["code", "sg_fake_sg_text"])["sg_fake_sg_text"] == "match"

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 42, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault) as error:
        sg.find("Asset", asset_filter, ["code"])
    assert str(error.value) == (
        "API read() CRUD ERROR #1: Entity of type Asset can not be accessed by this user. "
        "Rule: Synthetic role -- PermissionRule 42: DENY see_entity FOR entity_type => Asset"
    )
    row = sg.find_one("Task", task_filter, fields)
    assert {field: row[field] for field in fields} == dict.fromkeys(fields)
    assert sg.find_one("Task", task_filter + [["entity.Asset.sg_fake_sg_text", "is", "match"]])
    assert not sg.find_one("Task", task_filter + [["entity.Asset.sg_fake_sg_text", "is", "not-match"]])

    set_read_rules(path, kind, "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 43, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_fake_sg_text"},
    ])
    assert "sg_fake_sg_text" not in sg.find_one("Asset", asset_filter, ["sg_fake_sg_text"])
    assert "entity.Asset.sg_fake_sg_text" not in sg.find_one("Task", task_filter, fields)
    assert sg.find_one("Asset", asset_filter + [["sg_fake_sg_text", "is", "not-match"]])
    assert sg.find_one("Task", task_filter + [["entity.Asset.sg_fake_sg_text", "is", "not-match"]])
    group = {"filter_operator": "any", "filters": [
        ["sg_fake_sg_text", "is", "match"], ["code", "is", "not-match"],
    ]}
    assert not sg.find_one("Asset", asset_filter + [group])
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 43, "allow": False, "parameter_1": "Asset", "parameter_2": None},
        {"id": 44, "allow": True, "parameter_1": "Asset", "parameter_2": "sg_fake_sg_text"},
    ])
    result = sg.find_one("Asset", asset_filter, ["code", "sg_fake_sg_text"])
    assert "code" not in result and result["sg_fake_sg_text"] == "match"
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 48, "allow": False, "parameter_1": "Task", "parameter_2": "entity"},
    ])
    row = sg.find_one("Task", task_filter, fields)
    assert all(field not in row for field in fields)
    assert sg.find_one("Task", task_filter + [["entity.Asset.sg_fake_sg_text", "is", "not-match"]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_read_permission_validation_precedence(permission_clients, kind):
    """Validate filters before permissions, but ignore deferred errors on hidden fields."""
    clients, path = permission_clients
    sg = clients[kind]
    base = [["id", "is", 9000011]]
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 43, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
        {"id": 44, "allow": False, "parameter_1": "Asset", "parameter_2": "task_template"},
    ])
    with pytest.raises(Fault, match="doesn't support 'bad_operator'"):
        sg.find("Asset", base + [["description", "bad_operator", "x"]])
    with pytest.raises(Fault, match=r"expected \[String, NilClass\].*Integer"):
        sg.find("Asset", base + [["description", "contains", 123]])
    assert sg.find_one("Asset", base + [["description", "starts_with", None]])
    task = [["id", "is", 9000012]]
    assert sg.find_one("Task", task + [["entity.Asset.description", "starts_with", None]])
    with pytest.raises(Fault, match="doesn't support 'bad_operator'"):
        sg.find("Task", task + [["entity.Asset.description", "bad_operator", "x"]])
    assert sg.find_one("Asset", base + [["task_template", "in", [{"type": "Asset", "id": 9000011}]]])
    with pytest.raises(Fault, match=r"CRUD ERROR #10"):
        sg.find("Asset", base + [["description", "starts_with", None], ["code", "starts_with", None]])
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 42, "allow": False, "parameter_1": "Asset"},
    ])
    with pytest.raises(Fault, match="doesn't support 'bad_operator'"):
        sg.find("Asset", base + [["code", "bad_operator", "x"]])
    for filters in (
        [["code", "starts_with", None]],
        [["project", "in", [{"type": "Asset", "id": 9000011}]]],
    ):
        with pytest.raises(Fault, match=r"CRUD ERROR #1: Entity of type Asset can not be accessed"):
            sg.find("Asset", base + filters)


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_conditional_and_multi_link_visibility(permission_clients, kind):
    """Apply observed conditional visibility to records and linked results, not dotted filters."""
    clients, path = permission_clients
    sg = clients[kind]
    condition = {"path": "code", "relation": "is", "values": ["synthetic-asset"]}
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps(condition),
    }])
    assert sg.find_one("Asset", [["id", "is", 9000011]])
    assert not sg.find_one("Asset", [["id", "is", 9000013]])
    visible = sg.find_one("Task", [["id", "is", 9000012]], ["entity", "entity.Asset.code"])
    hidden = sg.find_one("Task", [["id", "is", 9000014]], ["entity", "entity.Asset.code"])
    assert visible["entity"]["id"] == 9000011
    assert visible["entity.Asset.code"] == "synthetic-asset"
    assert hidden["entity"] is None
    assert hidden["entity.Asset.code"] is None
    assert sg.find_one("Task", [["id", "is", 9000014], ["entity.Asset.code", "is", "synthetic-other"]])

    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 45, "allow": False, "parameter_1": "HumanUser"},
    ])
    assert sg.find_one("Project", [["id", "is", 9000015]], ["users"])["users"] == []


@pytest.mark.parametrize(("kind", "own", "other"), [
    ("HumanUser", 9000011, 9000013),
    ("ApiUser", 9000013, 9000011),
])
def test_current_user_condition_for_human_and_script(permission_clients, kind, own, other):
    """Resolve the reference token to either kind of actual caller."""
    clients, path = permission_clients
    condition = {
        "path": "created_by", "relation": "is",
        "values": [{"type": "HumanUser", "id": 0, "valid": "logged_in_user_token"}],
    }
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps(condition),
    }])
    assert clients[kind].find_one("Asset", [["id", "is", own]])
    assert not clients[kind].find_one("Asset", [["id", "is", other]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_current_user_field_tokens_are_literal_in_single_links(permission_clients, kind):
    """Match the reference site's literal field-token IDs, including mixed values."""
    clients, path = permission_clients
    sg = clients[kind]
    projects_token = {
        "type": "HumanUser", "id": 0, "valid": "logged_in_user_token.projects",
        "name": "logged_in_user_token.projects",
    }
    cases = [
        ("is", [projects_token], [False, False]),
        ("is_not", [projects_token], [True, True]),
        ("in", [projects_token, {"type": "Project", "id": 9000017}], [False, True]),
        ("is", [{"type": "Project", "id": 9000017,
                 "valid": "logged_in_user_token.projects"}], [False, True]),
    ]
    for relation, values, expected in cases:
        condition = {"path": "project", "relation": relation, "values": values}
        set_read_rules(path, kind, "see_entity_condition", [{
            "id": 44, "allow": False, "parameter_1": "Asset",
            "retrieve_value": json.dumps(condition),
        }])
        assert [bool(sg.find_one("Asset", [["id", "is", entity_id]]))
                for entity_id in (9000011, 9000013)] == expected

    for task_id, expected in ((9000012, False), (9000014, True)):
        task_filter = [["id", "is", task_id]]
        row = sg.find_one("Task", task_filter, ["entity", "entity.Asset.code"])
        assert (row["entity"] is not None) == expected
        assert (row["entity.Asset.code"] is not None) == expected
        code = "synthetic-asset" if task_id == 9000012 else "synthetic-other"
        assert sg.find_one("Task", task_filter + [["entity.Asset.code", "is", code]])

    for relation, expected in (("is", False), ("is_not", True)):
        condition = {"path": "project", "relation": relation, "values": [projects_token]}
        set_read_rules(path, kind, "see_entity_condition", [{
            "id": 44, "allow": False, "parameter_1": "Attachment",
            "retrieve_value": json.dumps(condition),
        }])
        assert bool(sg.find_one("Attachment", [["id", "is", 9000022]])) == expected

    condition = {
        "path": "department", "relation": "is",
        "values": [{"type": "Department", "id": 9000030,
                    "valid": "logged_in_user_token.department"}],
    }
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "HumanUser",
        "retrieve_value": json.dumps(condition),
    }])
    assert not sg.find_one("HumanUser", [["id", "is", 9000001]])
    assert sg.find_one("HumanUser", [["id", "is", 9000003]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_current_user_field_tokens_are_literal_in_multi_links(permission_clients, kind):
    """Compare field tokens as literal values in positive, negative, and mixed multi-link rules."""
    clients, path = permission_clients
    sg = clients[kind]
    token = {"type": "HumanUser", "id": 0, "valid": "logged_in_user_token.projects"}
    positive = {"type": "HumanUser", "id": 9000001, "valid": token["valid"]}
    cases = [
        ("is", [token], [False, False]),
        ("is", [positive], [True, False]),
        ("is_not", [positive], [False, True]),
        ("in", [token, {"type": "HumanUser", "id": 9000001}], [True, False]),
        ("is", [{"type": "HumanUser", "id": 9000001,
                 "valid": "logged_in_user_token.groups"}], [True, False]),
        ("is", [{"type": "HumanUser", "id": 9000001,
                 "valid": "logged_in_user_token.id"}], [True, False]),
        ("is", [{"type": "HumanUser", "id": 9000001,
                 "valid": "logged_in_user_token.fake_sg_unrecognized"}], [True, False]),
    ]
    for relation, values, expected in cases:
        condition = {"path": "users", "relation": relation, "values": values}
        set_read_rules(path, kind, "see_entity_condition", [{
            "id": 44, "allow": False, "parameter_1": "Project",
            "retrieve_value": json.dumps(condition),
        }])
        assert [bool(sg.find_one("Project", [["id", "is", entity_id]]))
                for entity_id in (9000015, 9000017)] == expected


@pytest.mark.parametrize(("kind", "own_id", "other_id", "own_row", "other_row"), [
    ("HumanUser", 9000001, 9000002, 9000032, 9000033),
    ("ApiUser", 9000002, 9000001, 9000033, 9000032),
])
def test_current_user_id_token_in_numeric_conditions(permission_clients, kind, own_id, other_id, own_row, other_row):
    """Resolve a sole zero ID sentinel, but keep nonzero and multi-value inputs literal."""
    clients, path = permission_clients
    sg = clients[kind]
    cases = [
        ("is", [0], [False, True, False]),
        ("is_not", [0], [True, False, True]),
        ("in", [0], [False, True, False]),
        ("not_in", [0], [True, False, True]),
        ("is", [other_id], [False, False, True]),
        ("in", [0, other_id], [True, False, True]),
    ]
    for relation, values, expected in cases:
        numeric = {
            "path": "sg_fake_sg_number", "valid": "logged_in_user_token.id",
            "relation": relation, "values": values,
        }
        condition = {"logical_operator": "and", "conditions": [
            numeric, {"path": "sg_fake_sg_text", "relation": "is", "values": ["token"]},
        ]}
        set_read_rules(path, kind, "see_entity_condition", [{
            "id": 44, "allow": False, "parameter_1": "Asset",
            "retrieve_value": json.dumps(condition),
        }])
        assert [bool(sg.find_one("Asset", [["id", "is", entity_id]]))
                for entity_id in (9000031, own_row, other_row)] == expected

    condition = {"path": "id", "valid": "logged_in_user_token.id", "relation": "is", "values": [0]}
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "HumanUser",
        "retrieve_value": json.dumps(condition),
    }])
    assert bool(sg.find_one("HumanUser", [["id", "is", 9000001]])) == (own_id == 9000001)
    assert not sg.find_one("HumanUser", [["id", "is", 9000003]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_unverified_current_user_field_condition_fails_explicitly(permission_clients, kind):
    """Do not assume caller-field tokens on condition objects resolve like link values."""
    clients, path = permission_clients
    condition = {
        "path": "project", "relation": "is", "valid": "logged_in_user_token.groups",
        "values": [{"type": "HumanUser", "id": 0}],
    }
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps(condition),
    }])
    with pytest.raises(Fault, match="current-user field token is not implemented"):
        clients[kind].find("Asset", [])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_second_hop_is_null_but_still_filterable(permission_clients, kind):
    """Keep the first link while hiding a denied entity at the second hop."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 47, "allow": False, "parameter_1": "Project"},
    ])
    filters = [["id", "is", 9000012]]
    row = sg.find_one("Task", filters, [
        "entity", "entity.Asset.code", "entity.Asset.project", "entity.Asset.project.Project.name",
    ])
    assert row["entity"]["id"] == 9000011
    assert row["entity.Asset.code"] == "synthetic-asset"
    assert row["entity.Asset.project"] is None
    assert row["entity.Asset.project.Project.name"] is None
    assert sg.find_one("Task", filters + [["entity.Asset.project.Project.name", "is", "synthetic-project"]])
    assert not sg.find_one("Task", filters + [["entity.Asset.project.Project.name", "is", "not-matching"]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_intermediate_field_is_omitted_and_filter_ignored(permission_clients, kind):
    """Omit a denied intermediate link and all returned or filtered paths through it."""
    clients, path = permission_clients
    sg = clients[kind]
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 49, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_fake_sg_entity"},
    ])
    filters = [["id", "is", 9000012]]
    fields = ["entity.Asset.sg_fake_sg_entity", "entity.Asset.sg_fake_sg_entity.Asset.code"]
    row = sg.find_one("Task", filters, fields)
    assert all(field not in row for field in fields)
    assert sg.find_one("Task", filters + [[fields[1], "is", "synthetic-other"]])
    assert sg.find_one("Task", filters + [[fields[1], "is", "not-matching"]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_hidden_field_is_ignored_when_sorting(permission_clients, kind):
    """Ignore a denied sort key while retaining allowed keys for both caller types."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_field", [
        {"id": 11, "allow": True, "parameter_1": None, "parameter_2": None},
        {"id": 50, "allow": False, "parameter_1": "Asset", "parameter_2": "code"},
    ])
    sg = clients[kind]
    filters = [["id", "in", [9000011, 9000013]]]
    denied = {"field_name": "code", "direction": "desc"}
    rows = sg.find("Asset", filters, ["code"], order=[denied])
    assert [row["id"] for row in rows] == [9000011, 9000013]
    assert all("code" not in row for row in rows)
    rows = sg.find("Asset", filters, order=[denied, {"field_name": "id", "direction": "desc"}])
    assert [row["id"] for row in rows] == [9000013, 9000011]


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_assigned_projects_limit_reads_and_linked_values(permission_clients, kind):
    """Apply the reference project's membership rules to direct and linked reads."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    sg = clients[kind]
    for entity in ("Project", "Asset", "Task", "Version"):
        ids = {"Project": (9000015, 9000017), "Asset": (9000011, 9000013),
               "Task": (9000012, 9000014), "Version": (9000027, 9000028)}[entity]
        assert sg.find_one(entity, [["id", "is", ids[0]]])
        assert not sg.find_one(entity, [["id", "is", ids[1]]])
    fields = ["sg_fake_sg_entity", "sg_fake_sg_entity.Asset.code"]
    row = sg.find_one("Asset", [["id", "is", 9000011]], fields)
    assert all(row[field] is None for field in fields)
    task = [["id", "is", 9000012]]
    path_field = "entity.Asset.sg_fake_sg_entity.Asset.code"
    assert sg.find_one("Task", task + [[path_field, "is", "synthetic-other"]])
    assert not sg.find_one("Task", task + [[path_field, "is", "not-matching"]])
    user = sg.find_one("HumanUser", [["id", "is", 9000003]], ["projects"])
    assert [project["id"] for project in user["projects"]] == [9000015]
    assert sg.find_one("Attachment", [["id", "is", 9000022]])
    assert sg.find_one("Attachment", [["id", "is", 9000023]])
    assert not sg.find_one("Attachment", [["id", "is", 9000024]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_projectless_task_and_note_rules(permission_clients, kind):
    """Apply projectless Task and Note behavior verified against the source."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    sg = clients[kind]
    assert not sg.find_one("Task", [["id", "is", 9000018]])
    assert not sg.find_one("Note", [["id", "is", 9000025]])
    set_read_rules(path, kind, "see_tasks_with_no_project", [
        {"id": 51, "allow": True, "parameter_1": None},
    ])
    assert sg.find_one("Task", [["id", "is", 9000018]])
    set_read_rules(path, kind, "see_notes_with_no_project", [
        {"id": 52, "allow": True, "parameter_1": None},
    ])
    assert not sg.find_one("Note", [["id", "is", 9000025]])
    assert sg.find_one("Page", [["id", "is", 9000034]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_assigned_project_rules_cover_other_project_entities(permission_clients, kind):
    """Filter other project-bearing entities while retaining observed projectless rows."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    sg = clients[kind]
    assert sg.find_one("WorkDayRule", [["id", "is", 9000031]])
    assert not sg.find_one("WorkDayRule", [["id", "is", 9000032]])
    assert sg.find_one("WorkDayRule", [["id", "is", 9000033]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_child_role_keeps_copied_read_rules(permission_clients, kind):
    """Keep the child's copied read rules when its parent role later changes."""
    clients, path = permission_clients
    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, kind)
        parent = payload["permission_rule_sets"]["synthetic"]
        child = json.loads(json.dumps(parent))
        child_id = 3
        child["set_id"] = child_id
        child["display_name"] = "Copied child"
        payload["permission_rule_sets"]["copied_child"] = child
        next(group for group in parent["rule_groups"] if group["rule_type"] == "see_entity")[
            "rules"
        ] = [
            {"id": 10, "allow": True, "parameter_1": None},
            {"id": 68, "allow": False, "parameter_1": "Asset"},
        ]
        table = "HumanUser" if kind == "HumanUser" else "ApiUser"
        database.execute(
            f'UPDATE "{table}" SET permission_rule_set__id = ? WHERE id = ?',
            (child_id, 9000001 if kind == "HumanUser" else 9000002),
        )
        write_permission_catalog(database, kind, payload)
    assert clients[kind].find_one("Asset", [["id", "is", 9000011]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_assigned_project_conditions_combine_with_record_rules(permission_clients, kind):
    """Require both the assigned project and a matching visibility condition."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    set_read_rules(path, kind, "see_entity_condition", [{
        "id": 44, "allow": False, "parameter_1": "Asset",
        "retrieve_value": json.dumps({"path": "code", "relation": "is", "values": ["synthetic-other"]}),
    }])
    assert not clients[kind].find_one("Asset", [["id", "is", 9000011]])
    assert not clients[kind].find_one("Asset", [["id", "is", 9000013]])


@pytest.mark.parametrize(("kind", "connection"), [
    ("HumanUser", "ProjectUserConnection"), ("ApiUser", "ApiUserProjectConnection"),
])
def test_caller_without_project_membership_sees_only_projectless_records(permission_clients, kind, connection):
    """A caller with no assigned projects still sees a projectless attachment."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    with sqlite3.connect(path) as database:
        database.execute(f'DELETE FROM "{connection}" WHERE user__type = ?', (kind,))
    sg = clients[kind]
    assert not sg.find_one("Project", [["id", "is", 9000015]])
    assert not sg.find_one("Asset", [["id", "is", 9000011]])
    assert sg.find_one("Attachment", [["id", "is", 9000022]])


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_assigned_project_visibility_with_retired_records(permission_clients, kind):
    """Keep retired assets visible only while their assigned project is active."""
    clients, path = permission_clients
    set_read_rules(path, kind, "see_assigned_projects_only", [
        {"id": 46, "allow": True, "parameter_1": None},
    ])
    with sqlite3.connect(path) as database:
        database.execute("INSERT INTO _fake_sg_retired_entities VALUES ('Asset', 9000011)")
        database.execute("INSERT INTO _fake_sg_retired_entities VALUES ('Attachment', 9000022)")
    sg = clients[kind]
    assert sg.find_one("Asset", [["id", "is", 9000011]], retired_only=True)
    assert sg.find_one("Attachment", [["id", "is", 9000022]], retired_only=True)
    with sqlite3.connect(path) as database:
        database.execute("INSERT INTO _fake_sg_retired_entities VALUES ('Project', 9000015)")
    assert not sg.find_one("Project", [["id", "is", 9000015]], retired_only=True)
    assert not sg.find_one("Asset", [["id", "is", 9000011]], retired_only=True)


def deny_assets(path):
    """Deny reading and creating Assets in both synthetic roles."""
    for kind in ("HumanUser", "ApiUser"):
        set_read_rules(path, kind, "see_entity", [
            {"id": 10, "allow": True, "parameter_1": None},
            {"id": 42, "allow": False, "parameter_1": "Asset"},
        ])
        set_read_rules(path, kind, "create_entity", [
            {"id": 12, "allow": True, "parameter_1": None},
            {"id": 45, "allow": False, "parameter_1": "Asset"},
        ])


@pytest.mark.parametrize("credentials", [
    {"login": "unknown-caller", "password": "unchecked"},
    {"script_name": "unknown-script", "api_key": "unchecked"},
])
def test_unknown_caller_has_full_permissions_without_authentication(permission_clients, credentials):
    """Give a caller with no user record full permissions when authentication is off.

    A schema-only clone has permission roles but no users, so any claimed
    login or script name is unknown. Known callers keep their roles' rules.
    """
    clients, path = permission_clients
    deny_assets(path)
    unknown = Shotgun(clients["HumanUser"].base_url, **credentials)
    try:
        assert unknown.find_one("Asset", [["id", "is", 9000011]], ["code"])["code"] == "synthetic-asset"
        assert unknown.summarize("Asset", [["id", "is", 9000011]], [{"field": "id", "type": "count"}])
        project = {"type": "Project", "id": 9000015}
        created = unknown.create("Asset", {"code": "unknown-caller-asset", "project": project})
        unknown.update("Asset", created["id"], {"code": "unknown-caller-renamed"})
        assert unknown.delete("Asset", created["id"])
    finally:
        unknown.close()
    for kind, sg in clients.items():
        with pytest.raises(Fault, match="Entity of type Asset can not be accessed by this user"):
            sg.find("Asset", [["id", "is", 9000011]])
        with pytest.raises(Fault, match="PermissionRule 4[25]: DENY"):
            sg.create("Asset", {"code": f"denied-{kind}", "project": {"type": "Project", "id": 9000015}})


def test_unknown_rest_caller_has_full_permissions_without_authentication(permission_clients):
    """Give a REST caller with no user record full permissions when authentication is off."""
    clients, path = permission_clients
    deny_assets(path)
    base_url = clients["HumanUser"].base_url

    def get_asset(username):
        """Read Asset 9000011 over REST as ``username``, returning status and body."""
        grant = Request(
            f"{base_url}/api/v1/auth/access_token",
            data=urlencode({"grant_type": "password", "username": username, "password": "x"}).encode(),
            headers={"Accept": "application/json", "Content-Type": "application/x-www-form-urlencoded"},
        )
        with urlopen(grant) as response:
            token = json.load(response)["access_token"]
        request = Request(
            f"{base_url}/api/v1/entity/assets/9000011",
            headers={"Accept": "application/json", "Authorization": f"Bearer {token}"},
        )
        try:
            response = urlopen(request)
        except HTTPError as error:
            response = error
        with response:
            return response.status, json.load(response)

    status, body = get_asset("unknown-caller")
    assert status == 200 and body["data"]["id"] == 9000011
    status, _ = get_asset("permission-human")
    assert status != 200


def test_unknown_caller_is_rejected_with_authentication(permission_clients):
    """Keep refusing an unknown caller when authentication is on, instead of granting access."""
    from fake_sg import start_server

    _, path = permission_clients
    url = f"http://127.0.0.1:{start_server(str(path), authentication=True)}"
    for credentials in (
        {"login": "unknown-caller", "password": "unchecked"},
        {"script_name": "unknown-script", "api_key": "unchecked"},
    ):
        unknown = Shotgun(url, **credentials)
        try:
            with pytest.raises(AuthenticationFault, match="Can't authenticate"):
                unknown.find("Asset", [["id", "is", 9000011]])
        finally:
            unknown.close()
