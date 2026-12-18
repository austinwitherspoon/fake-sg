"""Check that schema reads report each caller's own `editable` field values.

Shotgun's `editable` property combines whether a field can be written at all
with whether the caller's permission role lets them update it. These tests use
the bundled vanilla site, which has the standard schema and default roles, and
repeat rule combinations recorded on a reference site: copies of the admin
role are edited through the permission pages, and schema reads, REST schema
reads, and the permission page's field summaries must agree.
"""

import json
from urllib.parse import urlencode
from urllib.request import Request

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import Fault

from web_session import web_open


@pytest.fixture
def site():
    """Start a vanilla site with an admin and a user on an editable copy of the admin role.

    Yields a dictionary with the server's ``url``, the ``script`` client (the
    vanilla ``fake-sg`` script on API Admin), the ``admin`` and ``editor``
    human clients, the editor's role, and a ``change`` function that applies
    permission changes to that role through ``/page/set_permissions``.
    """
    from fake_sg import start_server

    url = f"http://127.0.0.1:{start_server()}"
    script = Shotgun(url, script_name="fake-sg", api_key="secret")
    roles = {
        role["code"]: role
        for role in script.find("PermissionRuleSet", [], ["code", "entity_type"])
    }
    clients = [script]

    def user(login, role_id):
        """Create a human caller on a role and sign it in."""
        script.create("HumanUser", {
            "login": login, "firstname": "Synthetic", "lastname": login,
            "email": f"{login}@example.com", "password_proxy": "synthetic-pw",
            "permission_rule_set": {"type": "PermissionRuleSet", "id": role_id},
        })
        client = Shotgun(url, login=login, password="synthetic-pw")
        clients.append(client)
        return client

    admin = user("editable-admin", roles["admin"]["id"])
    role = post(admin, url, "/permissions/new_group", {
        "set_id": roles["admin"]["id"], "new_name": "Editable copy",
        "new_description": "", "entity_type": "HumanUser",
    })["rule_set"]
    editor = user("editable-editor", role["set_id"])

    def change(*changes):
        """Apply rule changes to the copied role, as the permissions page does."""
        result = post(admin, url, "/page/set_permissions", {"permission_changes": json.dumps(
            [{"permission_rule_set_code": role["code"], **item} for item in changes],
        )})
        assert isinstance(result, list), result

    yield {
        "url": url, "script": script, "admin": admin, "editor": editor,
        "roles": roles, "role": role, "change": change, "user": user,
    }
    for client in clients:
        client.close()


def post(client, url, path, data):
    """Post a form to a web page as ``client`` and decode its JSON reply."""
    request = Request(f"{url}{path}", data=urlencode(data).encode(), method="POST")
    with web_open(request, client) as response:
        return json.loads(response.read())


def editable(client, entity, *fields):
    """Read the ``editable`` values of some of an entity's fields through ``schema_field_read``."""
    schema = client.schema_field_read(entity)
    return {field: schema[field]["editable"]["value"] for field in fields}


def field_updates(client, url, kind, role):
    """Read a role's field summaries as ``{"Entity.field": update}``."""
    with web_open(f"{url}/permissions/fields_data/{kind}?rs_ids[]={role['set_id']}", client) as response:
        summaries = json.loads(response.read())[role["code"]]
    return {
        f"{entity}.{field['name']}": field["update"]
        for entity, fields in summaries.items()
        for field in fields
    }


def test_read_only_role_makes_rule_governed_fields_read_only(site):
    """Deny every update and keep only per-user and explicitly allowed fields editable."""
    editor, change = site["editor"], site["change"]
    before = editable(editor, "Asset", "code", "description", "id", "created_at", "sg_status_list")
    assert before == {
        "code": True, "description": True, "id": False, "created_at": False, "sg_status_list": True,
    }
    change({"rule_type": "update_field", "allow": False})
    assert editable(editor, "Asset", "code", "description", "id", "sg_status_list") == {
        # The admin role keeps an explicit Asset.sg_status_list allowance.
        "code": False, "description": False, "id": False, "sg_status_list": True,
    }
    # Fields marked `fundamental: "read-write"` stay editable for every role.
    assert editable(editor, "Project", "current_user_favorite")["current_user_favorite"] is True
    assert editable(editor, "Task", "task_reviewers")["task_reviewers"] is True
    assert editable(editor, "HumanUser", "ui_theme")["ui_theme"] is True
    # Other callers keep their own role's values.
    assert editable(site["admin"], "Asset", "code")["code"] is True


def test_update_rules_decide_editable_like_the_source(site):
    """Follow each recorded rule combination: blank rules decide, other values don't."""
    editor, change = site["editor"], site["change"]

    def asset(field):
        """Read one Asset field's editable value as the editor."""
        return editable(editor, "Asset", field)[field]

    change({"rule_type": "update_field", "entity_type": "Asset", "field_name": "description", "allow": False})
    assert asset("description") is False
    assert asset("code") is True
    change({"rule_type": "update_field", "entity_type": "Asset", "field_name": "description", "allow": True})
    assert asset("description") is True

    # A denial for one value keeps the field editable; one for clearing it does not.
    change({"rule_type": "update_field", "entity_type": "Asset", "field_name": "sg_status_list",
            "field_value": "fin", "allow": False})
    assert asset("sg_status_list") is True
    change({"rule_type": "update_field", "entity_type": "Asset", "field_name": "sg_status_list",
            "field_value": "$BLANK$", "allow": False})
    assert asset("sg_status_list") is False

    # Allowing another value under a field denial isn't enough; allowing blank is.
    change({"rule_type": "update_field", "entity_type": "Asset", "field_name": "code", "allow": False},
           {"rule_type": "update_field", "entity_type": "Asset", "field_name": "code",
            "field_value": "x", "allow": True})
    assert asset("code") is False
    change({"rule_type": "update_field", "entity_type": "Asset", "field_name": "code",
            "field_value": "$BLANK$", "allow": True})
    assert asset("code") is True

    # Entity denials apply to every field without a more specific rule.
    change({"rule_type": "update_field", "entity_type": "Asset", "allow": False})
    assert asset("project") is False
    assert asset("code") is True

    # Visibility, creation, and update conditions don't change editability.
    change({"rule_type": "update_field", "entity_type": "Asset", "allow": True},
           {"rule_type": "see_field", "entity_type": "Asset", "field_name": "project", "allow": False},
           {"rule_type": "create", "entity_type": "Asset", "allow": False},
           {"rule_type": "update_field_condition", "entity_type": "Asset", "field_name": None,
            "conditions": {"path": "id", "relation": "is", "values": [0]}})
    assert asset("project") is True


def test_schema_read_and_rest_schema_use_the_callers_role(site):
    """Report the same caller-specific values through ``schema_read`` and REST schema reads."""
    editor, change, url = site["editor"], site["change"], site["url"]
    change({"rule_type": "update_field", "entity_type": "Asset", "field_name": "description", "allow": False})
    assert editor.schema_read()["Asset"]["description"]["editable"]["value"] is False
    assert site["admin"].schema_read()["Asset"]["description"]["editable"]["value"] is True

    token_request = Request(
        f"{url}/api/v1.1/auth/access_token",
        data=urlencode({"grant_type": "password", "username": "editable-editor",
                        "password": "synthetic-pw"}).encode(),
        headers={"Accept": "application/json"}, method="POST",
    )
    with web_open(token_request, editor) as response:
        token = json.loads(response.read())["access_token"]
    request = Request(f"{url}/api/v1.1/schema/assets/fields/description",
                      headers={"Authorization": f"Bearer {token}", "Accept": "application/json"})
    with web_open(request, editor) as response:
        rest = json.loads(response.read())["data"]
    assert rest["editable"] == {"value": False, "editable": False}


@pytest.mark.parametrize("code", ["admin", "manager", "artist", "vendor"])
def test_schema_editable_matches_field_permission_summaries(site, code):
    """Agree with the permission page's ``update`` flag on every summarized field.

    On the reference site, every role's `schema_read` values matched its field
    summaries exactly, including the admin role's own denials such as
    ``EventLogEntry`` fields.
    """
    role = site["roles"][code]
    caller = site["user"](f"editable-role-{code}", role["id"])
    schema = caller.schema_read()
    updates = field_updates(site["admin"], site["url"], "HumanUser", {"set_id": role["id"], "code": code})
    mismatches = [
        (key, schema[entity][field]["editable"]["value"], update)
        for key, update in updates.items()
        for entity, _, field in [key.partition(".")]
        if field in schema.get(entity, {})
        and schema[entity][field]["editable"]["value"] != update
    ]
    assert mismatches == []
    assert len(updates) > 500
    if code == "admin":
        assert schema["EventLogEntry"]["description"]["editable"]["value"] is False
        assert schema["HumanUser"]["permission_rule_set"]["editable"]["value"] is False


def test_script_editable_follows_api_admin_role(site):
    """Narrow a script caller's values with its own API Admin role."""
    script = site["script"]
    values = editable(script, "EventLogEntry", "description", "id")
    assert values["id"] is False
    # API Admin denies updates to these EventLogEntry fields, as on the source.
    assert values["description"] is False
    assert editable(script, "Asset", "code")["code"] is True


def test_admin_denied_fields_fault_as_permission_denials_not_read_only(site):
    """Refuse an admin's write to a field its role denies with the source's permission fault.

    The source reported ``HumanUser.oxygen_user_id`` as not editable for an
    admin and refused the write with ``CRUD ERROR #4``, not ``is read only``.
    """
    user = site["script"].create("HumanUser", {"login": "editable-target", "firstname": "T", "lastname": "T"})
    with pytest.raises(Fault, match="The field is not editable for this user: \\[HumanUser.oxygen_user_id\\]"):
        site["admin"].update("HumanUser", user["id"], {"oxygen_user_id": "oxy"})
