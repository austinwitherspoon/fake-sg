"""Check the methods shotgun_api3 3.11 added: custom entities and permission groups.

They need Shotgun 8.91 or later, so expected results follow the documentation
of the client and the REST API. The installed client may be older, so the
tests send the same requests its methods would.
"""

import json
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import pytest
from shotgun_api3.shotgun import Fault

from vanilla_site import PASSWORD, admin_site

KIND = "CustomEntity08"
FLAGS = {
    "enable_tasks": False, "enable_versions": False, "enable_publishes": False,
    "enable_detail_page": True, "include_in_search": False, "include_in_global_menu": True,
}


@pytest.fixture(scope="module")
def site():
    """Share a site that also has an Artist, whose role can't change settings."""
    with admin_site() as site:
        role = site.client.find_one(
            "PermissionRuleSet", [["code", "is", "artist"], ["entity_type", "is", "HumanUser"]],
        )
        site.client.create("HumanUser", {
            "login": "artist", "firstname": "An", "lastname": "Artist", "email": "artist@example.invalid",
            "permission_rule_set": role, "password_proxy": PASSWORD, "projects": [site.project],
        })
        site.artist = site.server.sg(login="artist", password=PASSWORD)
        yield site


def call(client, method, **params):
    """Send one method with its parameters, or none."""
    return client._call_rpc(method, params or None)


def fault(client, method, **params):
    """Send a request that must fail and return its fault text."""
    with pytest.raises(Fault) as error:
        call(client, method, **params)
    return str(error.value)


def test_custom_entity_lifecycle(site):
    """Turn a type on, configure and use it, and turn it off again."""
    client = site.client
    off = {"entity_type": KIND, "enabled": False, "display_name": "Custom Entity08"}
    assert call(client, "custom_entity_read", entity_type=KIND) == off
    assert KIND not in client.schema_entity_read()
    assert "not enabled" in fault(client, "custom_entity_configure", entity_type=KIND, display_name="x")

    enabled = call(client, "custom_entity_enable", entity_type=KIND)
    assert enabled == {**off, "enabled": True, "entity_config": FLAGS, "description": None}
    assert call(client, "custom_entity_enable", entity_type=KIND) == enabled
    configured = call(
        client, "custom_entity_configure", entity_type=KIND, display_name="Episode",
        entity_config={"enable_tasks": True, "include_in_search": True}, description="One\nTwo",
    )
    assert configured == {
        "entity_type": KIND, "enabled": True, "display_name": "Episode", "description": "One\nTwo",
        "entity_config": {**FLAGS, "enable_tasks": True, "include_in_search": True},
    }
    assert client.schema_entity_read()[KIND]["name"]["value"] == "Episode"
    assert KIND in client.schema_field_read("Task", "entity")["entity"]["properties"]["valid_types"]["value"]
    record = client.create(KIND, {"code": "e1", "project": site.project})
    task = client.create("Task", {"content": "t", "entity": record, "project": site.project})
    assert client.find_one("Task", [["entity", "is", record]])["id"] == task["id"]

    assert "1 active record" in fault(client, "custom_entity_disable", entity_type=KIND)
    assert "1 active record" in fault(client, "custom_entity_disable", entity_type=KIND, force="yes")
    disabled = call(client, "custom_entity_disable", entity_type=KIND, force=True)
    assert disabled == {**off, "display_name": "Episode"}
    assert call(client, "custom_entity_disable", entity_type=KIND) == disabled
    assert KIND not in client.schema_entity_read()

    again = call(client, "custom_entity_enable", entity_type=KIND)
    assert (again["entity_config"], again["description"]) == (FLAGS, "One\nTwo")
    assert client.find_one(KIND, [["id", "is", record["id"]]], ["code"])["code"] == "e1"


def test_custom_entity_faults(site):
    """Refuse other types, bad settings, and callers without admin options."""
    client = site.client
    kind = "CustomNonProjectEntity03"
    for wrong in ("Shot", "CustomEntity999", "custom_entity_08", None):
        assert "invalid custom entity type" in fault(client, "custom_entity_read", entity_type=wrong)
    call(client, "custom_entity_enable", entity_type=kind)
    for settings in (
        {"display_name": " "}, {"entity_config": {"enable_magic": True}}, {"entity_config": {"enable_tasks": 1}},
        {"entity_config": []}, {"description": "x" * 1001}, {"description": "a\u0007"},
    ):
        fault(client, "custom_entity_configure", entity_type=kind, **settings)
    unchanged = call(client, "custom_entity_read", entity_type=kind)
    assert (unchanged["display_name"], unchanged["entity_config"]) == ("Custom Non Project Entity03", FLAGS)
    assert "permission" in fault(site.artist, "custom_entity_enable", entity_type=kind)


def test_permission_groups(site):
    """List every role for administrators, and only their own for others."""
    groups = call(site.client, "schema_permission_group_read")
    assert {"admin", "manager", "artist"} <= {group["code"] for group in groups}
    admin = next(group for group in groups if group["code"] == "admin")
    assert set(admin) == {"id", "code", "display_name", "entity_type", "parent_set_id", "updated_at"}
    assert (admin["display_name"], admin["entity_type"]) == ("Admin", "HumanUser")
    scripts = call(site.client, "schema_permission_group_read", permission_rule_set_entity_type="ApiUser")
    assert {group["entity_type"] for group in scripts} == {"ApiUser"}
    assert [group["code"] for group in call(
        site.client, "schema_permission_group_read", permission_group_code="manager",
    )] == ["manager"]
    assert [group["code"] for group in call(site.artist, "schema_permission_group_read")] == ["artist"]
    assert "HumanUser or ApiUser" in fault(
        site.client, "schema_permission_group_read", permission_rule_set_entity_type="Shot",
    )


def test_entity_permissions(site):
    """Describe allowed, denied, and conditional actions on an entity type."""
    def actions(code, kind):
        """Return each action's access for one role and entity type."""
        answer = call(site.client, "schema_permission_entity_read", permission_group_code=code, type=kind)
        assert (answer["permission_group"]["code"], answer["entity_type"]) == (code, kind)
        assert answer["permissions"]["code"] == code
        return answer["actions"]

    assert {name: action["access"] for name, action in actions("admin", "Shot").items()} == {
        "read": "allowed", "create": "allowed", "update": "allowed", "retire": "allowed", "delete": "allowed",
    }
    assert actions("artist", "Shot")["delete"]["access"] == "denied"
    note = actions("artist", "Note")["update"]
    assert note["access"] == "conditional"
    assert note["condition"]
    assert actions("admin", "Project")["retire"] == {
        "access": "conditional",
        "condition": {"path": "is_template_project", "relation": "is", "values": [False]},
    }
    assert "not found" in fault(
        site.client, "schema_permission_entity_read", permission_group_code="nope", type="Shot",
    )
    assert "not found" in fault(
        site.artist, "schema_permission_entity_read", permission_group_code="admin", type="Shot",
    )


def test_field_permissions(site):
    """Describe each field's access, with status changes for status fields."""
    answer = call(site.client, "schema_permission_field_read", permission_group_code="admin", type="Shot")
    fields = {field["field_name"]: field for field in answer["fields"]}
    assert (fields["code"]["see"]["access"], fields["code"]["update"]["access"]) == ("allowed", "allowed")
    assert fields["code"]["display_name"] == "Shot Code"
    assert fields["created_at"]["update"]["access"] == "denied"
    assert "status_transitions" not in fields["code"]
    transitions = fields["sg_status_list"]["status_transitions"]
    assert set(transitions["from"]) == set(transitions["to"])
    assert "fin" in transitions["to"]
    own = call(site.artist, "schema_permission_field_read", permission_group_code="artist", type="Shot")
    assert {field["field_name"] for field in own["fields"]} <= set(fields)


def test_rest_permission_groups(site):
    """Serve the same descriptions through REST."""
    grant = {"grant_type": "password", "username": "artist", "password": PASSWORD}
    with urlopen(Request(f"{site.server.url}/api/v1.1/auth/access_token", urlencode(grant).encode())) as answer:
        token = json.load(answer)["access_token"]

    def rest(path):
        """Read one path and return its status and body."""
        headers = {"Authorization": f"Bearer {token}", "Accept": "application/json"}
        try:
            with urlopen(Request(f"{site.server.url}/api/v1.1/{path}", headers=headers)) as response:
                return response.status, json.load(response)
        except HTTPError as error:
            return error.code, json.load(error)

    status, body = rest("schema/permission_groups")
    assert (status, [group["code"] for group in body["data"]]) == (200, ["artist"])
    assert body["links"] == {"self": "/api/v1.1/schema/permission_groups"}
    path = "schema/permission_groups/artist/entity_types/shots"
    status, body = rest(path)
    assert (status, body["data"]["entity_type"], body["links"]["self"]) == (200, "Shot", f"/api/v1.1/{path}")
    assert set(body["data"]["actions"]) == {"read", "create", "update", "retire", "delete"}
    status, body = rest(f"{path}/fields")
    assert (status, body["data"]["entity_type"]) == (200, "Shot")
    assert rest("schema/permission_groups/admin/entity_types/shots")[0] == 404
    status, body = rest("schema/permission_groups?permission_rule_set_entity_type=Shot")
    assert (status, list(body["errors"][0]["source"])) == (400, ["permission_rule_set_entity_type"])
    assert rest("webhook/hooks")[0] == 403
