"""Check the permission web pages and the summaries they report.

Covers ``/page/permissions`` style endpoints, role management pages, session
caller checks, and role and field summaries that follow rule edits, as
observed on the reference server.
"""

import json
import sqlite3
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, build_opener

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import Fault

from permission_catalog import read_permission_catalog, set_read_rules, write_permission_catalog
from web_session import NoRedirect, web_open


@pytest.mark.parametrize("kind", ["HumanUser", "ApiUser"])
def test_simple_global_permissions_http(permission_clients, kind):
    """Return cloned advanced and app rules for each role type on GET and POST."""
    clients, path = permission_clients

    def urlopen(request):
        """Open a web page with the caller's session cookie."""
        return web_open(request, clients[kind])

    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, kind)
        role = payload["permission_rule_sets"]["synthetic"]
        role["rule_groups"].append({"rule_type": "see_app", "rules": [
            {"id": 67, "allow": True, "parameter_1": "media_app"},
            {"id": 68, "allow": False, "parameter_1": "inbox_app"},
        ]})
        role["rule_groups"].append({"rule_type": "export_csv", "rules": [
            {"id": 69, "allow": True, "parameter_1": None},
        ]})
        advanced = [{"rule_type": "export_csv", "display_name": "export", "allow": False}]
        payload["advanced_permissions"] = {"synthetic": {"permissions": advanced}}
        advanced = [{**advanced[0], "allow": True}]
        write_permission_catalog(database, kind, payload)
    expected = [{
        "set_id": role["set_id"], "code": "synthetic", "display_name": "Synthetic role",
        "permissions": advanced, "see_app_permissions": [
            {"app_code": "inbox_app", "allow": False}, {"app_code": "media_app", "allow": True},
        ],
    }]
    base = clients[kind].base_url
    query = urlencode({"permission_rule_set_entity_type": kind})
    for request in (
        base + "/page/simple_global_permissions?" + query,
        Request(base + "/site/page/simple_global_permissions", data=query.encode()),
    ):
        with urlopen(request) as response:
            assert json.load(response) == expected
    if kind == "HumanUser":
        with urlopen(base + "/page/simple_global_permissions") as response:
            assert json.load(response) == expected
    with pytest.raises(HTTPError) as error:
        urlopen(base + "/page/simple_global_permissions?permission_rule_set_entity_type=Unknown")
    assert error.value.code == 400


NULL_PARAMETERS = {"parameter_2": None, "parameter_3": None, "parameter_4": None, "retrieve_value": None}


def test_get_permissions_http(permission_clients):
    """Return selected cloned rules in input order, including repeated IDs."""
    clients, path = permission_clients

    def urlopen(request):
        """Open a web page with the caller's session cookie."""
        return web_open(request, clients["HumanUser"])

    with sqlite3.connect(path) as database:
        for kind, rule_id in (("HumanUser", 9000101), ("ApiUser", 9000102)):
            payload = read_permission_catalog(database, kind)
            payload["permission_rule_sets"]["synthetic"]["rule_groups"].append({
                "rule_type": "synthetic_rule",
                "rules": [{"id": rule_id, "allow": False, "parameter_1": kind, "extra": "preserved"}],
            })
            write_permission_catalog(database, kind, payload)
    base = clients["HumanUser"].base_url
    ids = [9000102, 999999999, 9000101, 9000102]
    request = Request(base + "/site/page/get_permissions", data=urlencode({"ids": json.dumps(ids)}).encode())
    with urlopen(request) as response:
        assert json.load(response) == [
            {"id": 9000102, "allow": False, "parameter_1": "ApiUser", **NULL_PARAMETERS,
             "extra": "preserved", "rule_type": "synthetic_rule"},
            {"id": 9000101, "allow": False, "parameter_1": "HumanUser", **NULL_PARAMETERS,
             "extra": "preserved", "rule_type": "synthetic_rule"},
            {"id": 9000102, "allow": False, "parameter_1": "ApiUser", **NULL_PARAMETERS,
             "extra": "preserved", "rule_type": "synthetic_rule"},
        ]
    request = Request(base + "/page/get_permissions", data=urlencode({"ids": "1,2"}).encode())
    with pytest.raises(HTTPError) as error:
        urlopen(request)
    assert error.value.code == 400
    assert json.load(error.value) == {"status": "error", "error": "invalid ids"}
    request = Request(base + "/page/get_permissions", data=urlencode({"ids": "1"}).encode())
    with pytest.raises(HTTPError) as error:
        urlopen(request)
    assert error.value.code == 500


def test_set_entity_permissions_http(permission_clients):
    """Upsert entity checkbox rules and apply them to both caller types immediately."""
    clients, _ = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url

    def set_rule(rule_type, allow):
        """Send one entity checkbox change for the synthetic human role."""
        changes = [{
            "permission_rule_set_code": "synthetic",
            "rule_type": rule_type,
            "entity_type": "Asset",
            "allow": allow,
        }]
        request = Request(
            base + "/site/page/set_permissions",
            data=urlencode({"permission_changes": json.dumps(changes)}).encode(),
        )
        with web_open(request, sg) as response:
            return json.load(response)

    def asset_rule(stored_type):
        """Read the human role's stored rule of one type for Asset."""
        with web_open(base + "/permissions/data/HumanUser", sg) as response:
            role = json.load(response)["permission_rule_sets"]["synthetic"]
        return next(
            rule
            for group in role["rule_groups"]
            if group["rule_type"] == stored_type
            for rule in group["rules"]
            if rule["parameter_1"] == "Asset"
        )

    created = set_rule("see", False)
    # The response is the role as loaded before the request created its rule.
    assert [role["code"] for role in created] == ["synthetic"]
    assert set(created[0]) == {"set_id", "code", "display_name", "rule_groups"}
    assert all(
        rule["parameter_1"] != "Asset"
        for group in created[0]["rule_groups"]
        if group["rule_type"] == "see_entity"
        for rule in group["rules"]
    )
    denied = asset_rule("see_entity")
    with pytest.raises(Fault, match="Entity of type Asset can not be accessed"):
        sg.find_one("Asset", [["id", "is", 9000011]])
    assert clients["ApiUser"].find_one("Asset", [["id", "is", 9000011]])["id"] == 9000011

    updated = set_rule("see", True)
    # Rules updated in place appear with their new values and keep their IDs.
    assert {**denied, "allow": True} in next(
        group["rules"] for group in updated[0]["rule_groups"] if group["rule_type"] == "see_entity"
    )
    assert sg.find_one("Asset", [["id", "is", 9000011]])["id"] == 9000011

    project = {"type": "Project", "id": 9000015}
    set_rule("create", False)
    with pytest.raises(Fault, match="cannot be created by this user"):
        sg.create("Asset", {"project": project, "code": "blocked-by-web-rule"})
    set_rule("create", True)
    assert asset_rule("create_entity")["allow"] is True

    set_rule("retire", False)
    with pytest.raises(Fault, match="can not be deleted by this user"):
        sg.delete("Asset", 9000011)
    set_rule("retire", True)
    assert asset_rule("retire_entity")["allow"] is True


def test_set_permissions_rule_mapping_and_errors(permission_clients):
    """Map every observed change type to stored rules and match the source's errors."""
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, "HumanUser")
        groups = payload["permission_rule_sets"]["synthetic"]["rule_groups"]
        groups.append({"rule_type": "see_app", "parameter_names": ["app_code"], "rules": [
            {"id": 60, "allow": True, "parameter_1": "media_app"},
        ]})
        groups.append({"rule_type": "see_admin_settings", "parameter_names": ["setting_code"],
                       "rules": [{"id": 61, "allow": False, "parameter_1": "trash"}]})
        groups.append({"rule_type": "import_csv", "parameter_names": ["entity_type"], "rules": []})
        groups.append({"rule_type": "update_field_condition", "rules": [
            {"id": 62, "allow": False, "parameter_1": "Task", "parameter_2": "sg_status_list",
             "retrieve_value": json.dumps({"logical_operator": "and", "conditions": [
                 {"path": "task_assignees", "relation": "is", "values": [0]}]})},
            {"id": 63, "allow": False, "parameter_1": "Note",
             "retrieve_value": json.dumps({"path": "user", "relation": "is", "values": [0]})},
        ]})
        payload["advanced_permissions"] = {"synthetic": {"permissions": [
            {"rule_type": "cannot_see_globalnav", "display_name": "hide global nav", "allow": False},
        ]}}
        write_permission_catalog(database, "HumanUser", payload)

    def send(*changes):
        """Send changes for the synthetic human role and return the JSON response."""
        changes = [{"permission_rule_set_code": "synthetic", **change} for change in changes]
        request = Request(base + "/page/set_permissions",
                          data=urlencode({"permission_changes": json.dumps(changes)}).encode())
        with web_open(request, sg) as response:
            return json.load(response)

    def stored(rule_type, *parameters):
        """Return the synthetic role's rule of a type with exactly these parameters, if any."""
        parameters = (*parameters, None, None, None)[:3]
        with web_open(base + "/permissions/data/HumanUser", sg) as response:
            role = json.load(response)["permission_rule_sets"]["synthetic"]
        matches = [
            rule
            for group in role["rule_groups"]
            if group["rule_type"] == rule_type
            for rule in group["rules"]
            if (rule["parameter_1"], rule["parameter_2"], rule["parameter_3"]) == parameters
        ]
        assert len(matches) <= 1
        return matches[0] if matches else None

    condition = {"path": "code", "relation": "is", "values": ["x"]}
    send(
        {"rule_type": "see_field", "entity_type": "Shot", "field_name": "description", "allow": True},
        {"rule_type": "see_field", "entity_type": "Shot", "field_name": "*"},
        {"rule_type": "see_field", "entity_type": "*", "field_name": "code", "allow": True},
        {"rule_type": "update_field", "entity_type": "Shot", "field_name": "sg_status_list",
         "field_value": "ip", "allow": False},
        {"rule_type": "update_field_generic", "entity_type": None, "allow": False},
        {"rule_type": "see_entity_condition", "entity_type": "Shot", "allow": True,
         "conditions": condition},
        {"rule_type": "retire_entity_condition", "entity_type": "*"},
        {"rule_type": "update_field_condition", "entity_type": "Shot", "field_name": "code",
         "field_value": "v", "conditions": condition},
        {"rule_type": "cannot_see_globalnav", "entity_type": "Shot", "allow": True},
        {"rule_type": "see_app", "app_code": "media_app", "allow": False},
        {"rule_type": "see_admin_settings", "setting_code": "trash", "allow": True},
        {"rule_type": "use_connected_workflow", "workflow_code": "wf", "allow": "true"},
    )
    assert stored("see_field", "Shot", "description")["allow"] is True
    # A missing or non-boolean `allow` stores a denial.
    assert stored("see_field", "Shot")["allow"] is False
    assert stored("see_field", None, "code")["allow"] is True
    assert stored("update_field", "Shot", "sg_status_list", "ip")["allow"] is False
    assert stored("update_field")["allow"] is False
    see_condition = stored("see_entity_condition", "Shot")
    assert see_condition["allow"] is False
    assert json.loads(see_condition["retrieve_value"]) == condition
    assert stored("retire_entity_condition")["retrieve_value"] == "null"
    assert stored("update_field_condition", "Shot", "code", "v")["allow"] is False
    assert stored("cannot_see_globalnav")["allow"] is True
    assert stored("see_app", "media_app")["id"] == 60
    assert stored("see_app", "media_app")["allow"] is False
    assert stored("see_admin_settings", "trash") == {
        "id": 61, "allow": True, "parameter_1": "trash", "parameter_2": None,
        "parameter_3": None, "parameter_4": None, "retrieve_value": None,
    }
    assert stored("use_connected_workflow", "wf")["allow"] is False

    # Upserting a condition replaces it in place.
    first_id = see_condition["id"]
    send({"rule_type": "see_entity_condition", "entity_type": "Shot", "conditions": {"path": "id"}})
    assert stored("see_entity_condition", "Shot") == {**see_condition, "retrieve_value": '{"path":"id"}'}
    assert stored("see_entity_condition", "Shot")["id"] == first_id

    # Status transitions rebuild the field's rules; field-level custom conditions are kept.
    send({"rule_type": "update_field_values", "entity_type": "Task", "field_name": "sg_status_list",
          "update_from": [None, "ip"], "update_to": ["fin", None]})
    custom = [{"path": "task_assignees", "relation": "is", "values": [0]}]
    sources = {"logical_operator": "or", "conditions": [
        {"path": "sg_status_list", "relation": "is", "values": [None]},
        {"path": "sg_status_list", "relation": "is", "values": ["ip"]},
    ]}
    system = {"path": "id", "relation": "is", "values": [-1], "system_field_update_deny_rule": True}
    assert stored("update_field", "Task", "sg_status_list")["allow"] is True
    assert json.loads(stored("update_field_condition", "Task", "sg_status_list")["retrieve_value"]) == {
        "logical_operator": "and", "conditions": [*custom, system],
    }
    for target in ("fin", "$BLANK$"):
        rule = stored("update_field_condition", "Task", "sg_status_list", target)
        assert json.loads(rule["retrieve_value"]) == {
            "logical_operator": "and", "conditions": [*custom, sources],
        }
    send({"rule_type": "update_field_values", "entity_type": "Task", "field_name": "sg_status_list",
          "update_from": ["ip"], "update_to": []})
    assert stored("update_field", "Task", "sg_status_list")["allow"] is False
    assert stored("update_field_condition", "Task", "sg_status_list", "fin") is None
    assert json.loads(stored("update_field_condition", "Task", "sg_status_list")["retrieve_value"]) == {
        "logical_operator": "and", "conditions": custom,
    }
    # An entity-wide condition joins only the target conditions.
    send({"rule_type": "update_field_values", "entity_type": "Note", "field_name": "sg_status_list",
          "update_from": ["opn"], "update_to": ["clsd"]})
    assert json.loads(stored("update_field_condition", "Note", "sg_status_list")["retrieve_value"]) == system
    assert json.loads(stored("update_field_condition", "Note", "sg_status_list", "clsd")["retrieve_value"]) == {
        "logical_operator": "and", "conditions": [
            {"path": "user", "relation": "is", "values": [0]},
            {"logical_operator": "or", "conditions": [
                {"path": "sg_status_list", "relation": "is", "values": ["opn"]}]},
        ],
    }
    # Transition rules are enforced by the API right away.
    with pytest.raises(Fault):
        sg.update("Note", 9000025, {"sg_status_list": "clsd"})

    assert send() == []
    for changes, message in [
        ([{"rule_type": "see", "entity_type": "*", "allow": True}], "Invalid rule type see"),
        ([{"rule_type": "create", "allow": True}], "Invalid rule type create"),
        ([{"rule_type": "bogus", "allow": True}], "Invalid rule type bogus"),
        ([{"rule_type": "see_field_condition", "entity_type": "Shot"}],
         "Invalid rule type see_field_condition"),
        # fake-sg refuses the null-entity condition that breaks the source's field page.
        ([{"rule_type": "update_field_condition", "entity_type": None, "field_name": "code",
           "conditions": {"path": "id", "relation": "is", "values": [1]}}],
         "Invalid rule type update_field_condition"),
        ([{"rule_type": "update_field_condition", "entity_type": "*", "conditions": None}],
         "Invalid rule type update_field_condition"),
        ([{"rule_type": "see_entity", "entity_type": "Shot", "allow": True}],
         "Invalid rule arguments: {}"),
        ([{"rule_type": "import_csv", "entity_type": "Shot", "allow": True}],
         "Invalid rule arguments: {}"),
        ([{"rule_type": "update_field_values", "entity_type": "Asset",
           "field_name": "sg_status_list", "update_from": None, "update_to": []}],
         "no implicit conversion of nil into Array"),
    ]:
        assert send(*changes) == {"error_message": message}

    def raw(value):
        """Send a raw `permission_changes` value."""
        request = Request(base + "/page/set_permissions",
                          data=urlencode({"permission_changes": value}).encode())
        with web_open(request, sg) as response:
            return json.load(response)

    assert raw('[{"rule_type": "see"}]') == {"error_message": "Invalid permission rule set code "}
    assert raw('["x"]') == {"error_message": "Invalid permission rule set code "}
    assert raw('{"a": 1}') == {"error_message": "no implicit conversion of String into Integer"}
    assert raw("not json") == {"error_message": "invalid permission_changes"}

    # Changes before an invalid one stay applied.
    assert send(
        {"rule_type": "see", "entity_type": "Sequence", "allow": False},
        {"rule_type": "bogus"},
    ) == {"error_message": "Invalid rule type bogus"}
    assert stored("see_entity", "Sequence")["allow"] is False


def test_role_management_pages(permission_clients):
    """Create, rename, reset, and retire roles and delete rules like the source's role pages."""
    from fake_sg import start_server

    _, original = permission_clients
    path = original.parent / "roles.sqlite"
    with sqlite3.connect(original) as source, sqlite3.connect(path) as database:
        source.backup(database)
        database.executescript("""
            CREATE TABLE PermissionRuleSet (
                id INTEGER PRIMARY KEY, code TEXT, display_name TEXT, cached_display_name TEXT,
                entity_type TEXT, description TEXT, parent_set__type TEXT, parent_set__id INTEGER
            );
            INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('PermissionRuleSet', '{}');
            INSERT INTO _fake_sg_display_columns
                (entity_type, name, data_type, value_column, entity_type_column, entity_id_column)
                VALUES ('PermissionRuleSet', 'code', 'text', 'code', NULL, NULL),
                       ('PermissionRuleSet', 'display_name', 'text', 'display_name', NULL, NULL),
                       ('PermissionRuleSet', 'cached_display_name', 'text', 'cached_display_name', NULL, NULL),
                       ('PermissionRuleSet', 'entity_type', 'text', 'entity_type', NULL, NULL),
                       ('PermissionRuleSet', 'description', 'text', 'description', NULL, NULL),
                       ('PermissionRuleSet', 'parent_set', 'entity', NULL,
                        'parent_set__type', 'parent_set__id');
            INSERT INTO PermissionRuleSet (id, code, display_name, entity_type)
                VALUES (1, 'synthetic', 'Synthetic role', 'HumanUser'),
                       (2, 'synthetic', 'Synthetic role', 'ApiUser'),
                       (3, 'manager_system_default', 'Manager', 'HumanUser'),
                       (40, 'taken', 'Taken by a record', 'HumanUser');
            UPDATE PermissionRuleSet SET cached_display_name = display_name;
        """)
        payload = read_permission_catalog(database, "HumanUser")
        payload["reset_to_default"].append({
            "set_id": 3, "code": "manager_system_default", "display_name": "Manager",
            "rule_groups": [{"rule_type": "see_entity", "rules": [
                {"id": 30, "allow": False, "parameter_1": "Shot"},
                {"id": 31, "allow": True, "parameter_1": None},
                {"id": 32, "allow": True, "parameter_1": "Asset"},
                {"id": 33, "allow": False, "parameter_1": "Asset"},
            ]}],
        })
        write_permission_catalog(database, "HumanUser", payload)
    sg = Shotgun(f"http://127.0.0.1:{start_server(str(path))}", login="permission-human",
                 password="unchecked")
    base = sg.base_url

    def post(page, fields, expect=200):
        """Post a form to a role page; return the decoded JSON or text body."""
        request = Request(base + page, data=urlencode(fields).encode())
        try:
            with web_open(request, sg) as response:
                status, body = response.status, response.read().decode()
        except HTTPError as error:
            status, body = error.code, error.read().decode()
        assert status == expect, body
        try:
            return json.loads(body)
        except ValueError:
            return body

    def rule_ids(rule_set):
        """List a rule set's rule IDs in response order."""
        return [rule["id"] for group in rule_set["rule_groups"] for rule in group["rules"]]

    def record(set_id, retired=False):
        """Read a role's PermissionRuleSet record through the API."""
        fields = ["code", "display_name", "description", "parent_set", "entity_type"]
        found = sg.find("PermissionRuleSet", [["id", "is", set_id]], fields,
                        retired_only=retired)
        return found[0] if found else None

    def role_of(user):
        """Read a user's assigned role link."""
        value = sg.find_one("HumanUser", [["id", "is", user]], ["permission_rule_set"])
        return value["permission_rule_set"]

    created = post("/permissions/new_group", {
        "set_id": 1, "new_name": "A-B  Ünï (d/e)", "new_description": "about", "entity_type": "ApiUser",
    })
    template_ids = rule_ids(post("/permissions/new_group", {
        "set_id": 1, "new_name": "Probe", "entity_type": "HumanUser"})["rule_set"])
    assert list(created) == [
        "rule_set", "entity_permissions", "app_permissions", "advanced_admin_menu_items",
        "field_permissions", "advanced_permissions", "connected_workflow_permissions",
    ]
    rule_set = created["rule_set"]
    assert list(rule_set) == ["set_id", "code", "display_name", "description", "rule_groups",
                              "parent_set_id"]
    # The code keeps lowercase ASCII letters and digits; the caller type follows the template.
    assert rule_set["code"] == "a_b___n___d_e_"
    assert (rule_set["display_name"], rule_set["description"], rule_set["parent_set_id"]) == (
        "A-B  Ünï (d/e)", "about", 1)
    assert rule_set["set_id"] == 41
    assert len(rule_ids(rule_set)) == len(template_ids)
    assert min(rule_ids(rule_set)) > 31  # New IDs follow every stored rule.
    assert min(template_ids) > max(rule_ids(rule_set))
    assert created["advanced_permissions"]["code"] == "a_b___n___d_e_"
    assert record(41) == {
        "type": "PermissionRuleSet", "id": 41, "code": "a_b___n___d_e_",
        "display_name": "A-B  Ünï (d/e)", "description": "about",
        "parent_set": {"type": "PermissionRuleSet", "id": 1, "name": "Synthetic role"},
        "entity_type": "HumanUser",
    }
    # Taken codes, including record-only ones, get numbered suffixes.
    assert post("/permissions/new_group", {"set_id": 1, "new_name": "Probe"})["rule_set"]["code"] == "probe_1"
    assert post("/permissions/new_group", {"set_id": 1, "new_name": "Taken"})["rule_set"]["code"] == "taken_1"
    for fields, message in (
        ({"set_id": 999, "new_name": "x"}, "Invalid rule set id: 999"),
        ({"set_id": "abc", "new_name": "x"}, "Invalid rule set id: abc"),
        ({"new_name": "x"}, "Invalid rule set id: "),
        ({"set_id": 1, "new_name": ""}, "Role name can't be blank"),
    ):
        assert post("/permissions/new_group", fields, 400) == {"status": "error", "error": message}

    # Rename returns the escaped name; an empty description clears it, a missing one keeps it.
    assert post("/page/rename_permission_group",
                {"set_id": 41, "new_name": "Renamed <b>&", "new_description": "d2"}) == (
        "Renamed &lt;b&gt;&amp;")
    assert post("/page/rename_permission_group", {"set_id": 41, "new_name": "Again"}) == "Again"
    assert (record(41)["code"], record(41)["display_name"], record(41)["description"]) == (
        "a_b___n___d_e_", "Again", "d2")
    assert post("/page/rename_permission_group", {"set_id": "abc", "new_name": "x"}, 400) == {
        "status": "error", "error": "Invalid rule set id: abc"}

    # Reset copies another role's rules, templates included, under new IDs.
    reset = post("/permissions/reset_group", {
        "reset_permission_group_code": "a_b___n___d_e_",
        "copy_permission_group_code": "manager_system_default",
    })
    assert list(reset) == list(created)
    groups = {group["rule_type"]: group["rules"] for group in reset["rule_set"]["rule_groups"]}
    # Copies are numbered in listed order, denials before allows, like the source.
    assert [(rule["allow"], rule["parameter_1"]) for rule in groups["see_entity"]] == [
        (False, "Asset"), (True, "Asset"), (False, "Shot"), (True, None)]
    copied = [rule["id"] for rule in groups["see_entity"]]
    assert copied == sorted(copied) and min(copied) > 33
    assert all(not rules for rule_type, rules in groups.items() if rule_type != "see_entity")
    assert reset["rule_set"]["display_name"] == "Again"
    for fields, code in (
        ({"reset_permission_group_code": "nope", "copy_permission_group_code": "synthetic"}, "nope"),
        ({"reset_permission_group_code": "probe", "copy_permission_group_code": "nope"}, "nope"),
    ):
        assert post("/permissions/reset_group", fields, 400) == {
            "status": "error", "error": f"Invalid rule set code: {code}"}

    # The legacy pages need the admin role code as well as set_permissions.
    legacy = {"set_id": 1, "new_name": "Legacy"}
    denied = {"status": "error", "error": "User doesn't have permission to set permissions."}
    assert post("/page/new_permission_group", legacy, 400) == denied
    with sqlite3.connect(path) as database:
        database.execute("UPDATE _fake_sg_permission_roles SET code = 'admin' WHERE set_id = 1")
    assert list(post("/page/new_permission_group", legacy)) == [
        "set_id", "code", "display_name", "description", "rule_groups", "parent_set_id"]
    assert list(post("/page/reset_permission_group", {
        "reset_permission_group_code": "probe", "copy_permission_group_code": "admin",
    })) == ["set_id", "code", "display_name", "rule_groups"]

    # Rules are deleted in order; an unknown ID stops after earlier deletions.
    first, second, *rest = rule_ids(reset["rule_set"])
    assert post("/page/delete_permission_rule",
                {"permission_rule_ids": json.dumps([first, 99999999, second])}) == {
        "error_message": "Permission Rule not found"}
    with sqlite3.connect(path) as database:
        left = [row[0] for row in database.execute(
            "SELECT id FROM _fake_sg_permission_rules WHERE set_id = 41 ORDER BY id")]
    assert left == [second, *rest]
    for value, message in (
        ("[]", None),
        ("abc", "invalid permission_rule_ids"),
        (None, "invalid permission_rule_ids"),
        ('{"a": 1}', "undefined method 'to_i' for an instance of Array"),
        ("7", "undefined method 'each' for an instance of Integer"),
        ("[[1]]", "undefined method 'to_i' for an instance of Array"),
    ):
        fields = {} if value is None else {"permission_rule_ids": value}
        expected = {"success": "SUCCESS"} if message is None else {"error_message": message}
        assert post("/page/delete_permission_rule", fields) == expected

    # Retiring moves users to another role, or to none for -1, and can repeat.
    with sqlite3.connect(path) as database:
        database.execute("UPDATE HumanUser SET permission_rule_set__type = 'PermissionRuleSet', "
                         "permission_rule_set__id = 41 WHERE id = 9000003")
    assert post("/page/retire_permission_group", {"set_id": 41, "retarget_set_id": 999}, 400) == {
        "status": "error", "error": "Invalid rule set id: 999"}
    assert post("/page/retire_permission_group", {"set_id": 41}, 400) == {
        "status": "error", "error": "Invalid rule set id: "}
    probe = 42
    assert post("/page/retire_permission_group", {"set_id": 41, "retarget_set_id": probe}) == "SUCCESS"
    assert role_of(9000003)["id"] == probe
    assert record(41) is None and record(41, retired=True)["code"] == "a_b___n___d_e_"
    assert post("/page/retire_permission_group", {"set_id": 41, "retarget_set_id": -1}) == "SUCCESS"
    assert post("/page/retire_permission_group", {"set_id": probe, "retarget_set_id": -1}) == "SUCCESS"
    assert role_of(9000003) is None
    assert post("/page/retire_permission_group", {"set_id": 999, "retarget_set_id": -1}, 400) == {
        "status": "error", "error": "Invalid rule set id: 999"}
    with web_open(base + "/permissions/data/HumanUser", sg) as response:
        codes = set(json.load(response)["permission_rule_sets"])
    assert "probe" not in codes and "a_b___n___d_e_" not in codes and "probe_1" in codes
    sg.close()


def test_update_prefs_permissions_payload(permission_clients):
    """Apply the preference page's entity checkbox payload with the source's quirks."""
    clients, _ = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url

    def send(payload, **prefs):
        """Post update_prefs with a permissions payload; return the status and body."""
        fields = {"pref_type": "site", **prefs}
        fields["permissions"] = payload if isinstance(payload, str) else json.dumps(payload)
        request = Request(base + "/preferences/update_prefs", data=urlencode(fields).encode())
        try:
            with web_open(request, sg) as response:
                return response.status, response.read().decode()
        except HTTPError as error:
            return error.code, error.read().decode()

    def entity_rules():
        """Map the synthetic human role's entity rules to their allow values."""
        with web_open(base + "/permissions/data/HumanUser", sg) as response:
            role = json.load(response)["permission_rule_sets"]["synthetic"]
        return {
            (group["rule_type"], rule["parameter_1"]): rule["allow"]
            for group in role["rule_groups"]
            if group["rule_type"] in ("see_entity", "create_entity", "retire_entity", "update_field")
            for rule in group["rules"]
            if rule.get("parameter_2") is None
        }

    assert send({"Shot": {
        "see": [["synthetic", False]], "create": [["synthetic", "true"]],
        "retire": [["synthetic", 1]], "update_field_generic": [["synthetic", "yes"]],
        "see_field": [["synthetic", True]],
    }}) == (200, " ")
    rules = entity_rules()
    assert (rules[("see_entity", "Shot")], rules[("create_entity", "Shot")],
            rules[("retire_entity", "Shot")], rules[("update_field", "Shot")]) == (
        False, True, True, False)
    # Code-to-value objects work like entry lists, and "*" is stored literally.
    assert send({"*": {"see": {"synthetic": False}}, "Scene": {"see": [["synthetic", True, "x"]]}}) == (
        200, " ")
    rules = entity_rules()
    assert rules[("see_entity", "*")] is False and rules[("see_entity", "Scene")] is True
    assert rules[("see_entity", None)] is True
    # Failures keep earlier entries and skip later ones and the preferences.
    status, _ = send({"Sequence": {"see": [["synthetic", False], ["unknown", False],
                                           ["synthetic", True]]}},
                     hours_per_day="5")
    assert status == 500
    assert entity_rules()[("see_entity", "Sequence")] is False
    assert sg.preferences_read(["hours_per_day"]).get("hours_per_day") != 5
    for payload in ([1], "null", "", {"Level": [1]}, {"Level": {"see": ["synthetic"]}},
                    {"Level": {"see": [["synthetic"]]}}, {"Level": {"see": [["synthetic", None]]}},
                    {"Level": {"see": [["synthetic", ""]]}}, {"Level": {"see": [[1, True]]}}):
        assert send(payload)[0] == 500, payload
    assert ("see_entity", "Level") not in entity_rules()
    assert send("abc") == (400, json.dumps({"status": "error", "error": "Invalid JSON in parameter(s)"},
                                           separators=(",", ":")))
    assert send({}) == (200, " ")
    # The API enforces the edited rules on the next request.
    assert sg.find("Asset", [["id", "is", 9000011]], ["code"])
    assert send({"Asset": {"see": [["synthetic", False]]}}) == (200, " ")
    with pytest.raises(Fault):
        sg.find("Asset", [["id", "is", 9000011]], ["code"])


def test_permissions_for_entity_type_http(permission_clients):
    """Return human-role summaries derived from the rules and reject unknown types."""
    clients, path = permission_clients

    def urlopen(request):
        """Open a web page with the caller's session cookie."""
        return web_open(request, clients["HumanUser"])

    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, "HumanUser")
        payload["entity_permissions"] = {
            "synthetic": [{"entity_type": "Asset", "display_name": "Asset", "permissions": {}}],
        }
        write_permission_catalog(database, "HumanUser", payload)
    base = clients["HumanUser"].base_url
    request = Request(base + "/site/page/permissions_for_entity_type", data=urlencode({"entity_type": "Asset"}).encode())
    with urlopen(request) as response:
        assert json.load(response) == [{
            "set_id": 1, "code": "synthetic", "display_name": "Synthetic role",
            "see": True, "create": True, "retire": True, "update_field_generic": True,
        }]
    request = Request(base + "/page/permissions_for_entity_type", data=urlencode({"entity_type": "NoSuchEntity"}).encode())
    with pytest.raises(HTTPError) as error:
        urlopen(request)
    assert error.value.code == 400
    assert json.load(error.value) == {
        "status": "error",
        "error": "Invalid entity type or user doesn't have permission. NoSuchEntity",
    }


def test_permission_summaries_follow_rule_edits(permission_clients):
    """Recompute /permissions/data summaries from the current rules, as the source does.

    The cloned layout (listed entity types, apps, and advanced rule types) is
    kept, while values, role identity, and admin menu items come from the rules.
    """
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, "HumanUser")
        groups = payload["permission_rule_sets"]["synthetic"]["rule_groups"]
        groups += [
            {"rule_type": "see_admin_settings", "rules": [
                {"id": 31, "allow": True, "parameter_1": "trash"},
                {"id": 30, "allow": False, "parameter_1": "people"},
            ]},
            {"rule_type": "see_app", "rules": [
                {"id": 32, "allow": False, "parameter_1": "media_app"},
                {"id": 33, "allow": True, "parameter_1": "inbox_app"},
            ]},
            {"rule_type": "export_csv", "rules": [{"id": 34, "allow": True, "parameter_1": None}]},
        ]
        update = next(group for group in groups if group["rule_type"] == "update_field")
        update["rules"] += [
            {"id": 36, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
             "parameter_3": "$BLANK$"},
            {"id": 35, "allow": False, "parameter_1": "Asset", "parameter_2": "code"},
            {"id": 37, "allow": True, "parameter_1": None, "parameter_2": "description"},
        ]
        groups.append({"rule_type": "see_entity_condition", "rules": [
            {"id": 38, "allow": True, "parameter_1": "Asset", "retrieve_value": "{}"},
        ]})
        layout = {"set_id": 99, "code": "stale", "display_name": "Stale"}
        advanced = [
            {"rule_type": "export_csv", "display_name": "export records", "allow": False},
            {"rule_type": "save_shared_page", "display_name": "save shared pages", "allow": True,
             "restricted": False},
        ]
        payload |= {
            "entity_permissions": {"gone": [
                {"entity_type": "Asset", "display_name": "Asset", "permissions": {}},
                {"entity_type": "Phase", "display_name": "Phase", "permissions": {}},
            ]},
            "connected_workflow_permissions": {
                "gone": {**layout, "use_connected_workflow_permissions": []},
            },
            "app_permissions": {"gone": {
                "crew": {**layout, "permissions": advanced, "booking_permissions": {}},
                "project_timeline": {**layout, "phase_permissions": {}, "see_app_permissions": []},
            }},
            "advanced_permissions": {"gone": {**layout, "permissions": advanced}},
            "advanced_admin_menu_items": {"gone": []},
        }
        write_permission_catalog(database, "HumanUser", payload)

    def data():
        """Read the human permission page as the test caller."""
        with web_open(base + "/permissions/data/HumanUser", sg) as response:
            return json.load(response)

    role = {"set_id": 1, "code": "synthetic", "display_name": "Synthetic role"}
    plain = {"see": True, "create": True, "retire": True, "update_field_generic": True}
    restricted = {"update_field_generic_restricted": "special_rules"}
    asset = {
        **role, **plain, "see_restricted": "special_rules", **restricted,
        "update_field_generic_exceptions": {
            "allow": ["description"], "deny": ["code", "sg_status_list (blank)"],
        },
    }
    phase = {
        **role, **plain, **restricted,
        "update_field_generic_exceptions": {"allow": ["description"], "deny": []},
    }
    flags = [
        {"rule_type": "export_csv", "display_name": "export records", "allow": True},
        {"rule_type": "save_shared_page", "display_name": "save shared pages", "allow": False,
         "restricted": False},
    ]
    apps = [{"app_code": "inbox_app", "allow": True}, {"app_code": "media_app", "allow": False}]
    page = data()
    assert page["entity_permissions"] == {"synthetic": [
        {"entity_type": "Asset", "display_name": "Asset", "permissions": asset},
        {"entity_type": "Phase", "display_name": "Phase", "permissions": phase},
    ]}
    assert page["connected_workflow_permissions"] == {
        "synthetic": {**role, "use_connected_workflow_permissions": []},
    }
    assert page["app_permissions"] == {"synthetic": {
        "crew": {**role, "permissions": flags, "booking_permissions": {**role, **plain, **restricted,
            "update_field_generic_exceptions": {"allow": ["description"], "deny": []}}},
        "project_timeline": {**role, "phase_permissions": phase, "see_app_permissions": apps},
    }}
    assert page["advanced_permissions"] == {"synthetic": {**role, "permissions": flags}}
    assert page["advanced_admin_menu_items"] == {"synthetic": [
        {"setting_code": "people", "allow": False}, {"setting_code": "trash", "allow": True},
    ]}

    changes = [{"permission_rule_set_code": "synthetic", "rule_type": "see",
                "entity_type": "Asset", "allow": False}]
    request = Request(base + "/page/set_permissions",
                      data=urlencode({"permission_changes": json.dumps(changes)}).encode())
    with web_open(request, sg) as response:
        assert response.status == 200
    summary = data()["entity_permissions"]["synthetic"][0]["permissions"]
    assert summary["see"] is False
    request = Request(base + "/page/permissions_for_entity_type",
                      data=urlencode({"entity_type": "Asset"}).encode())
    with web_open(request, sg) as response:
        assert json.load(response) == [summary]

    # Entity names follow display_name_<entity> preferences, sorted like the source.
    with sqlite3.connect(path) as database:
        database.executescript("""
            CREATE TABLE IF NOT EXISTS _fake_sg_site_preferences_data (
                key TEXT PRIMARY KEY, entry_json TEXT NOT NULL);
            INSERT OR REPLACE INTO _fake_sg_site_preferences_data VALUES
                ('display_name_asset', '{"value": "Zebra Prop", "default_value": "Asset"}');
        """)
    assert [(entry["entity_type"], entry["display_name"])
            for entry in data()["entity_permissions"]["synthetic"]] == [
        ("Phase", "Phase"), ("Asset", "Zebra Prop")]


def test_field_permission_summaries_follow_rules_and_schema(permission_clients):
    """Recompute /permissions/fields_data from the role's rules and the current schema.

    The cloned layout lists the fields; values follow the rules as the source
    computes them, removed fields disappear, and new fields are inserted in
    display-name order. A role without its own layout uses another role's.
    """
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    sg.schema_field_create("Asset", "text", "Bravo")

    def field(field_id, name, display_name, **extra):
        """A cloned layout entry with stale permission values."""
        return {"field_id": field_id, "name": name, "display_name": display_name,
                "see": False, "update": False, **extra}

    layout = {
        "Asset": [
            field(1, "code", "Code"),
            field(2, "created_at", "Date Created", update_restricted="read_only"),
            field(3, "description", "Description"),
            field(4, "sg_removed", "Removed"),
            field(5, "sg_status_list", "Status", update_to=[], update_from=[]),
        ],
        "Project": [field(6, "current_user_favorite", "Favorite"), field(7, "name", "Name")],
    }
    with sqlite3.connect(path) as database:
        database.execute(
            "CREATE TABLE _fake_sg_permission_fields (entity_type TEXT PRIMARY KEY, payload TEXT NOT NULL)"
        )
        database.execute(
            "INSERT INTO _fake_sg_permission_fields VALUES ('HumanUser', ?)",
            (json.dumps({"cloned_elsewhere": layout}),),
        )
        payload = read_permission_catalog(database, "HumanUser")
        groups = payload["permission_rule_sets"]["synthetic"]["rule_groups"]
        next(group for group in groups if group["rule_type"] == "see_entity")["rules"] += [
            {"id": 40, "allow": False, "parameter_1": "Project"},
        ]
        next(group for group in groups if group["rule_type"] == "see_field")["rules"] += [
            {"id": 41, "allow": False, "parameter_1": "Asset", "parameter_2": "description"},
        ]
        next(group for group in groups if group["rule_type"] == "update_field")["rules"] += [
            {"id": 43, "allow": False, "parameter_1": "Asset", "parameter_2": "code",
             "parameter_3": "$BLANK$"},
            {"id": 44, "allow": False, "parameter_1": "Project"},
        ]
        transition = {"logical_operator": "or", "conditions": [
            {"path": "sg_status_list", "relation": "is", "values": ["wtg"]},
            {"path": "sg_status_list", "relation": "is", "values": [None]},
        ]}
        groups.append({"rule_type": "update_field_condition", "rules": [
            {"id": 45, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
             "parameter_3": "ip", "retrieve_value": json.dumps(transition)},
            {"id": 46, "allow": False, "parameter_1": "Asset", "parameter_2": "sg_status_list",
             "retrieve_value": json.dumps({"values": [-1], "relation": "is",
                                           "system_field_update_deny_rule": True, "path": "id"})},
            {"id": 47, "allow": False, "parameter_1": "Asset", "parameter_2": "description",
             "retrieve_value": json.dumps({"path": "id", "relation": "is", "values": [0]})},
        ]})
        write_permission_catalog(database, "HumanUser", payload)

    with web_open(base + "/permissions/fields_data/HumanUser?rs_ids%5B%5D=1", sg) as response:
        data = json.load(response)
    bravo = next(item for item in sg.schema_field_read("Asset") if item.startswith("sg_bravo"))
    hidden = {"see_restricted": "entity_type_not_visible"}
    assert data == {"synthetic": {
        "Asset": [
            {"field_id": None, "name": bravo, "display_name": "Bravo", "see": True, "update": True},
            {"field_id": 1, "name": "code", "display_name": "Code", "see": True, "update": False,
             "update_restricted": "special_rules",
             "update_exceptions": {"allow": [], "deny": ["code (blank)"]}},
            {"field_id": 2, "name": "created_at", "display_name": "Date Created", "see": True,
             "update": False, "update_restricted": "read_only"},
            {"field_id": 3, "name": "description", "display_name": "Description", "see": False,
             "update": True, "update_restricted": "special_rules"},
            # Schema fields the synthetic layout lacks, without display names.
            {"field_id": None, "name": "sg_assets", "display_name": "sg_assets", "see": True,
             "update": True},
            {"field_id": None, "name": "siblings", "display_name": "siblings", "see": True,
             "update": True},
            {"field_id": 5, "name": "sg_status_list", "display_name": "Status", "see": True,
             "update_to": ["ip"], "update_from": ["wtg", None], "update": True},
        ],
        # The synthetic schema has no Project.current_user_favorite, so it is dropped.
        "Project": [
            {"field_id": 7, "name": "name", "display_name": "Name", "see": True, **hidden,
             "update": False, "update_restricted": "entity_type_not_visible"},
        ],
    }}


def test_attachment_downloads_check_the_session_caller(permission_clients, tmp_path):
    """Check a session cookie's caller on file downloads, with the source's responses."""
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    upload = tmp_path / "notes.txt"
    upload.write_bytes(b"synthetic contents")
    attachment_id = sg.upload("Asset", 9000011, str(upload))

    def fetch(attachment, cookie=True):
        """Download an Attachment by ID, with or without the caller's session; return status and body."""
        request = Request(f"{base}/file_serve/attachment/{attachment}")
        if cookie is True:
            request.add_header("Cookie", f"_session_id={sg.get_session_token()}")
        elif cookie:
            request.add_header("Cookie", cookie)
        try:
            with build_opener(NoRedirect).open(request) as response:
                return response.status, response.read()
        except HTTPError as error:
            return error.code, error.read()

    assert fetch(attachment_id) == (200, b"synthetic contents")
    assert sg.download_attachment(attachment_id) == b"synthetic contents"
    cookie_handler = sg.get_auth_cookie_handler()
    cookies = {cookie.name: cookie.value for cookie in cookie_handler.cookiejar}
    assert cookies == {"_session_id": sg.get_session_token()}
    with build_opener(cookie_handler).open(f"{base}/file_serve/attachment/{attachment_id}") as response:
        assert response.status == 200
        assert response.read() == b"synthetic contents"
    assert fetch(99999999) == (404, b"ERROR: Attachment not found.")
    # A visible Attachment without stored bytes, like a cloned one.
    assert fetch(9000022) == (404, b"File not found")
    status, _ = fetch(attachment_id, "_session_id=not-a-session")
    assert status == 302
    set_read_rules(path, "HumanUser", "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None},
        {"id": 18, "allow": False, "parameter_1": "Attachment"},
    ])
    assert fetch(attachment_id) == (403, b"User does not have permission to view Attachment.")
    # shotgun_api3 never sends its cookie to a server on an explicit port, so
    # requests without one are served without a caller check.
    assert fetch(attachment_id, cookie=None) == (200, b"synthetic contents")
    assert sg.download_attachment(attachment_id) == b"synthetic contents"
    set_read_rules(path, "HumanUser", "see_entity", [{"id": 10, "allow": True, "parameter_1": None}])
    set_read_rules(path, "HumanUser", "see_entity_condition", [
        {"id": 19, "allow": False, "parameter_1": "Attachment",
         "retrieve_value": json.dumps({"path": "id", "relation": "is", "values": [0]})},
    ])
    assert fetch(attachment_id)[0] == 403
    set_read_rules(path, "HumanUser", "see_entity_condition", [])
    sg.delete("Attachment", attachment_id)
    assert fetch(attachment_id) == (404, b"Attachment deleted.")
    assert fetch(attachment_id, cookie=None) == (404, b"Attachment deleted.")


def test_page_visibility_follows_current_user_can_see(permission_clients):
    """Expand the source's Page condition on its computed current_user_can_see field."""
    from fake_sg import start_server

    _, original = permission_clients
    path = original.parent / "pages.sqlite"
    with sqlite3.connect(original) as source, sqlite3.connect(path) as database:
        source.backup(database)
        database.executescript("""
            ALTER TABLE Page ADD COLUMN admin INTEGER;
            INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column)
                VALUES ('Page', 'admin', 'checkbox', 'admin');
            CREATE TABLE IF NOT EXISTS _fake_sg_site_preferences_data (
                key TEXT PRIMARY KEY, entry_json TEXT NOT NULL);
            INSERT OR REPLACE INTO _fake_sg_site_preferences_data VALUES
                ('use_shots', '{"value": "no", "default_value": "yes"}');
            INSERT INTO Page (id, name, entity_type, admin) VALUES
                (9000040, 'synthetic-asset-page', 'Asset', 0),
                (9000041, 'synthetic-admin-page', 'Asset', 1),
                (9000042, 'synthetic-hidden-type-page', 'Task', 0),
                (9000043, 'synthetic-disabled-type-page', 'Shot', 0),
                (9000044, 'synthetic-untyped-page', NULL, NULL);
        """)
    set_read_rules(path, "HumanUser", "see_entity", [
        {"id": 10, "allow": True, "parameter_1": None}, {"id": 51, "allow": False, "parameter_1": "Task"},
    ])
    set_read_rules(path, "HumanUser", "see_entity_condition", [
        {"id": 52, "allow": False, "parameter_1": "Page",
         "retrieve_value": '{"values":[true],"relation":"is","path":"current_user_can_see"}'},
    ])
    set_read_rules(path, "HumanUser", "admin_ui_access", [])
    sg = Shotgun(f"http://127.0.0.1:{start_server(str(path))}", login="permission-human",
                 password="unchecked")

    def visible():
        """List the synthetic Pages the caller can see."""
        return sorted(page["id"] for page in sg.find("Page", [["id", "greater_than", 9000039]], ["id"]))

    # Admin pages, hidden or disabled entity types, and nothing else are hidden.
    assert visible() == [9000040, 9000044]
    set_read_rules(path, "HumanUser", "admin_ui_access", [{"id": 17, "allow": True, "parameter_1": None}])
    assert visible() == [9000040, 9000041, 9000044]
    sg.close()


def test_web_pages_require_a_session(permission_clients):
    """Redirect requests without a valid session cookie to the login page, like the source."""
    clients, _ = permission_clients
    base = clients["HumanUser"].base_url
    opener = build_opener(NoRedirect)
    host = base.removeprefix("http://")
    for path, return_path in (
        ("/permissions/data/HumanUser", "%2Fpermissions%2Fdata"),
        ("/permissions/fields_data/HumanUser?rs_ids[]=8", "%2Fpermissions%2Ffields_data%3Frs_ids%5B%5D%3D8"),
        ("/page/simple_global_permissions", "%2Fpage%2Fsimple_global_permissions"),
        ("/preferences/get_prefs", "%2Fpreferences%2Fget_prefs"),
    ):
        for cookie in (None, "_session_id=not-a-session"):
            request = Request(base + path)
            if cookie:
                request.add_header("Cookie", cookie)
            with pytest.raises(HTTPError) as error:
                opener.open(request)
            location = f"http://{host}/user/login?return_path={return_path}"
            assert error.value.code == 302
            assert error.value.headers["Location"] == location
            assert error.value.read().decode() == (
                f'<html><body>You are being <a href="{location}">redirected</a>.</body></html>'
            )


@pytest.mark.parametrize(("method", "path", "expected"), [
    *(("GET", path, (405, b"Method 'GET' is not allowed.")) for path in (
        "/page/get_permissions", "/page/set_permissions", "/page/permissions_for_entity_type",
        "/page/delete_permission_rule", "/page/new_permission_group", "/page/rename_permission_group",
        "/page/reset_permission_group", "/page/retire_permission_group", "/preferences/update_prefs",
    )),
    ("POST", "/permissions/data/HumanUser", (404, b"")),
    ("POST", "/permissions/fields_data/HumanUser?rs_ids[]=1", (404, b"")),
    ("GET", "/permissions/new_group", (302, "/page/index")),
    ("GET", "/permissions/reset_group", (302, "/page/index")),
])
def test_web_pages_reject_other_methods(permission_clients, method, path, expected):
    """Answer the wrong method on each web page as the source does.

    `/page` routes name the method, `/permissions` reads are not found, and the
    `/permissions` role pages redirect to the home page.
    """
    clients, _ = permission_clients
    sg = clients["HumanUser"]
    request = Request(sg.base_url + path, data=b"" if method == "POST" else None, method=method)
    request.add_header("Cookie", f"_session_id={sg.get_session_token()}")
    with pytest.raises(HTTPError) as error:
        build_opener(NoRedirect).open(request)
    status, body = expected
    assert error.value.code == status
    if status == 302:
        assert error.value.headers["Location"].endswith(body)
    else:
        assert error.value.read() == body


def test_get_permissions_bare_integer_is_a_server_error(permission_clients):
    """Fail a bare integer `ids` value with HTTP 500, as the source does."""
    clients, _ = permission_clients
    sg = clients["HumanUser"]
    request = Request(sg.base_url + "/page/get_permissions", data=b"ids=5")
    with pytest.raises(HTTPError) as error:
        web_open(request, sg)
    assert error.value.code == 500


def test_web_pages_check_the_session_callers_role(permission_clients):
    """Refuse role edits and site preferences to callers whose role lacks the governing rule."""
    clients, path = permission_clients
    sg = clients["HumanUser"]
    base = sg.base_url
    change = urlencode({
        "permission_changes": json.dumps([]), "csrf_token": "ignored-like-the-source",
    }).encode()
    with web_open(Request(base + "/page/set_permissions", data=change), sg) as response:
        assert json.load(response) == []
    set_read_rules(path, "HumanUser", "set_permissions", [])
    set_read_rules(path, "HumanUser", "admin_ui_access", [{"id": 17, "allow": False, "parameter_1": None}])
    with web_open(Request(base + "/page/set_permissions", data=change), sg) as response:
        assert json.load(response) == {"error_message": "User doesn't have permission to set permissions."}
    opener = build_opener(NoRedirect)
    request = Request(base + "/preferences/get_prefs")
    request.add_header("Cookie", f"_session_id={sg.get_session_token()}")
    with pytest.raises(HTTPError) as error:
        opener.open(request)
    assert error.value.code == 302
    assert error.value.headers["Location"].endswith(
        "/page/bad_request?json=true&warning%5Bmessage%5D=ERROR%3A+User+does+not+have+permission+to+"
        "access+site+preferences.&warning%5Bmessage_type%5D=page_forbidden"
    )
    update = Request(base + "/preferences/update_prefs", data=b"pref_type=site")
    with pytest.raises(HTTPError) as error:
        web_open(update, sg)
    assert error.value.code == 401
    assert error.value.read() == b" "
    # Other methods: /page routes name the method, /permissions routes are not found.
    with pytest.raises(HTTPError) as error:
        web_open(base + "/page/set_permissions", sg)
    assert (error.value.code, error.value.read()) == (405, b"Method 'GET' is not allowed.")
    with pytest.raises(HTTPError) as error:
        web_open(Request(base + "/permissions/data/HumanUser", data=b""), sg)
    assert error.value.code == 404
