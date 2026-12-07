"""Check server info, credential checks, stored passwords, and sessions.

The reference replay runs ``capture_authentication_queries`` against a server
with authentication on and compares it with the trusted snapshot captured from
a real site, including fault order and ``sudo_as_login``. The other tests cover
the default mode, where any password is accepted, session storage and expiry,
and role-based sudo checks, which the snapshot can't show.
"""

import base64
import hashlib
import hmac
import json
import re
import sqlite3
import time
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import AuthenticationFault

from permission_catalog import write_permission_catalog
from scripts.capture_shotgun_queries import capture_authentication_queries
from test_standard_mutations import CALLER_LOGIN, build_database

CALLER_PASSWORD = "caller-password"
READ = {
    "type": "HumanUser", "filters": {"logical_operator": "and", "conditions": []}, "return_fields": ["id"],
    "paging": {"entities_per_page": 1, "current_page": 1}, "return_only": "active",
}


@pytest.fixture
def database(tmp_path):
    """Build a standard-schema database whose caller has a stored password."""
    import fake_sg

    path = tmp_path / "auth.sqlite"
    build_database(path)
    setup = Shotgun(
        f"http://127.0.0.1:{fake_sg.start_server(str(path))}", login=CALLER_LOGIN, password="anything",
    )
    setup.update("HumanUser", 900001, {"password_proxy": CALLER_PASSWORD})
    setup.close()
    return path


def rpc(url: str, payload: dict) -> dict:
    """Send one raw JSON-RPC request and return the decoded response."""
    request = Request(
        f"{url}/api3/json", data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json"}, method="POST",
    )
    with urlopen(request) as response:
        return json.load(response)


def test_authentication_reference_cases(database, snapshot):
    """Match every captured info, credential, password, script key, and session result."""
    import fake_sg

    url = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    client = Shotgun(url, login=CALLER_LOGIN, password=CALLER_PASSWORD, convert_datetimes_to_utc=False)
    expected = snapshot["authentication_queries"]
    actual = capture_authentication_queries(client, [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        if reference["label"] == "info":
            # fake-sg reports its own feature flags, but the same keys in the same order.
            assert list(observed["result"]) == list(reference["result"])
            assert observed["result"]["version"] == reference["result"]["version"]
        else:
            assert observed == reference, reference["label"]


def test_info_reports_supported_features(database):
    """Describe only what fake-sg supports, without requiring credentials."""
    import fake_sg

    url = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    info = rpc(url, {"method_name": "info", "params": []})
    assert info["full_version"][:3] == info["version"] == [8, 87, 0]
    assert info["s3_uploads_enabled"] is info["s3_direct_uploads_enabled"] is False
    assert info["s3_enabled_upload_types"] == {}
    assert info["unified_login_flow_enabled"] is False
    assert info["user_authentication_method"] == "default"
    assert info["api_max_entities_per_page"] == 5000
    assert Shotgun(url, login=CALLER_LOGIN, password=CALLER_PASSWORD).server_info == info


def test_default_mode_accepts_any_password_and_issues_sessions(database):
    """Accept any password or key without authentication, but still check session tokens."""
    import fake_sg

    url = f"http://127.0.0.1:{fake_sg.start_server(str(database))}"
    caller = Shotgun(url, login=CALLER_LOGIN, password="wrong")
    assert caller.find_one("HumanUser", [["id", "is", 900001]])["id"] == 900001
    unknown = Shotgun(url, script_name="no-such-script", api_key="anything")
    assert unknown.find_one("HumanUser", [["id", "is", 900001]])["id"] == 900001
    session = rpc(url, {"method_name": "get_session_token", "params": [
        {"user_login": CALLER_LOGIN.upper(), "user_password": "wrong"},
    ]})
    assert session["user_type"] == "HumanUser" and session["user_id"] == 900001
    assert len(session["session_id"]) == 32
    unknown_session = rpc(url, {"method_name": "get_session_token", "params": [
        {"script_name": "no-such-script", "script_key": "anything"},
    ]})
    assert unknown_session["user_type"] == "ApiUser" and unknown_session["user_id"] is None
    by_token = Shotgun(url, session_token=session["session_id"])
    tag = by_token.create("Tag", {"name": "session author"}, ["created_by"])
    assert tag["created_by"]["id"] == 900001
    with pytest.raises(AuthenticationFault, match="Can't authenticate session token ending with 'oken'"):
        Shotgun(url, session_token="bad-token").find_one("HumanUser", [])
    missing = rpc(url, {"method_name": "read", "params": [{"user_login": CALLER_LOGIN}, {}]})
    assert missing == {
        "exception": True, "error_code": 103,
        "message": "API read() invalid/missing hash authentication argument. "
        "The submitted authentication args: user_login",
    }


def test_sessions_are_hashed_shared_and_expire(database):
    """Store only token digests, share sessions, refresh use every 5 minutes, and expire idle ones."""
    import fake_sg

    first = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    second = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    token = Shotgun(first, login=CALLER_LOGIN, password=CALLER_PASSWORD).get_session_token()
    assert Shotgun(second, session_token=token).find_one("HumanUser", [["id", "is", 900001]])
    with sqlite3.connect(database) as connection:
        rows = connection.execute("SELECT token_digest, user_type, user_id FROM _fake_sg_sessions").fetchall()
        assert all(token not in row for row in rows)
        assert ("HumanUser", 900001) in [row[1:] for row in rows]
    for idle_seconds, refreshed in ((4 * 60, False), (6 * 60, True), (23 * 3600, True)):
        stale = int(time.time()) - idle_seconds
        with sqlite3.connect(database) as connection:
            connection.execute("UPDATE _fake_sg_sessions SET last_used_at = ?", (stale,))
        assert Shotgun(first, session_token=token).find_one("HumanUser", [["id", "is", 900001]])
        with sqlite3.connect(database) as connection:
            last_used = connection.execute("SELECT last_used_at FROM _fake_sg_sessions").fetchone()[0]
        assert (last_used > stale) == refreshed, idle_seconds
    with sqlite3.connect(database) as connection:
        connection.execute("UPDATE _fake_sg_sessions SET last_used_at = ?", (int(time.time()) - 25 * 3600,))
    for _ in range(2):
        with pytest.raises(AuthenticationFault, match=re.escape(f"Session token '{token} has expired.'")):
            Shotgun(first, session_token=token).find_one("HumanUser", [])
    with sqlite3.connect(database) as connection:
        assert connection.execute("SELECT COUNT(*) FROM _fake_sg_sessions").fetchone()[0] == 1


def test_passwords_and_keys_are_stored_as_salted_hashes(database):
    """Set passwords and script keys through the API without storing them as written."""
    import fake_sg

    url = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    client = Shotgun(url, login=CALLER_LOGIN, password=CALLER_PASSWORD)
    first = client.create("HumanUser", {"login": "first", "password_proxy": "same-password"})
    second = client.create("HumanUser", {"login": "second", "password_proxy": "same-password"})
    script = client.create("ApiUser", {"firstname": "tool", "salted_password": "tool-key"})
    with sqlite3.connect(database) as connection:
        stored = [
            connection.execute("SELECT password_proxy FROM HumanUser WHERE id = ?", (record["id"],)).fetchone()[0]
            for record in (first, second)
        ]
        key = connection.execute("SELECT salted_password FROM ApiUser WHERE id = ?", (script["id"],)).fetchone()[0]
    assert stored[0] != stored[1]
    assert "same-password" not in stored[0] and "tool-key" not in key
    assert Shotgun(url, login="first", password="same-password").find_one("HumanUser", [["id", "is", first["id"]]])
    tool = Shotgun(url, script_name="tool", api_key="tool-key")
    assert tool.find_one("ApiUser", [["id", "is", script["id"]]], ["salted_password"]) == {
        "type": "ApiUser", "id": script["id"], "salted_password": "*******",
    }
    updated = client.update("ApiUser", script["id"], {"salted_password": "new-tool-key"})
    assert len(updated["salted_password"]) == 64
    assert Shotgun(url, script_name="tool", api_key="new-tool-key").find_one("ApiUser", [])


def test_rest_token_grants_use_shared_credentials_and_sessions(database):
    """Authenticate REST grants against real stored hashes, sudo targets, and sessions."""
    import fake_sg

    first = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    second = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    client = Shotgun(first, login=CALLER_LOGIN, password=CALLER_PASSWORD)
    target = client.create("HumanUser", {"login": "rest-target"})
    script = client.create("ApiUser", {"firstname": "rest-script", "salted_password": "rest-key"})

    def grant(url, **values):
        """Post a form grant and return its status and decoded JSON response."""
        request = Request(
            f"{url}/api/v1/auth/access_token", data=urlencode(values).encode(),
            headers={"Accept": "application/json", "Content-Type": "application/x-www-form-urlencoded"},
        )
        try:
            response = urlopen(request)
        except HTTPError as error:
            response = error
        with response:
            return response.status, json.load(response)

    def claims(token):
        """Decode a synthetic test token's claims without printing credentials."""
        payload = token.split(".")[1]
        return json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))

    for fields, expected_status, expected_code, expected_title in [
        ({}, 400, 103, "Missing grant_type"),
        ({"grant_type": "unknown"}, 400, 103, "Unsupported grant_type"),
        ({"grant_type": "password", "username": CALLER_LOGIN}, 400, 103, "Missing or invalid authentication arguments"),
        ({"grant_type": "password", "username": CALLER_LOGIN, "password": "wrong"}, 400, 102, f"Can't authenticate user '{CALLER_LOGIN}'."),
        ({"grant_type": "client_credentials", "client_id": "rest-script", "client_secret": "wrong"}, 400, 102, "Can't authenticate script 'rest-script'"),
        ({"grant_type": "session_token", "session_token": "invalid"}, 400, 102, "Can't authenticate session token ending with 'alid'"),
        ({"grant_type": "refresh_token", "refresh_token": "invalid"}, 401, 102, "Unauthorized"),
        ({"grant_type": "client_credentials", "client_id": "rest-script", "client_secret": "rest-key", "scope": "sudo_as_login:missing"}, 400, 102, "Cannot 'sudo' - unknown or retired user: 'missing'"),
    ]:
        status, response = grant(first, **fields)
        error = response["errors"][0]
        assert (status, error["status"], error["code"], error["title"]) == (
            expected_status, expected_status, expected_code, expected_title,
        )
        assert error["source"] == (None if expected_status == 401 else {})
        assert error["detail"] is None

    status, password = grant(first, grant_type="password", username=CALLER_LOGIN, password=CALLER_PASSWORD)
    assert status == 200
    caller_claims = claims(password["access_token"])
    assert caller_claims["user"] == {"type": "HumanUser", "id": 900001}
    assert caller_claims["auth_type"] == "login"
    request = Request(
        f"{second}/api/v1/preferences",
        headers={"Accept": "application/json", "Authorization": f"Bearer {password['access_token']}"},
    )
    with urlopen(request) as response:
        assert response.status == 200
        assert isinstance(json.load(response)["data"], dict)
    status, rejected = grant(first, grant_type="password", username=CALLER_LOGIN, password="wrong")
    assert status == 400 and rejected["errors"][0]["code"] == 102
    status, script_token = grant(first, grant_type="client_credentials", client_id="rest-script", client_secret="rest-key")
    assert status == 200
    assert claims(script_token["access_token"])["user"] == {"type": "ApiUser", "id": script["id"]}
    status, rejected = grant(first, grant_type="client_credentials", client_id="rest-script", client_secret="wrong")
    assert status == 400 and rejected["errors"][0]["title"] == "Can't authenticate script 'rest-script'"
    status, sudo = grant(
        first, grant_type="client_credentials", client_id="rest-script", client_secret="rest-key",
        scope="sudo_as_login:rest-target",
    )
    assert status == 200
    sudo_claims = claims(sudo["access_token"])
    assert sudo_claims["user"] == {"type": "ApiUser", "id": script["id"]}
    assert sudo_claims["sudo_as_login"] == "rest-target"
    assert sudo_claims["fake_sg_name"] == "rest-target"
    assert target["id"] != sudo_claims["user"]["id"]
    client.delete("HumanUser", target["id"])
    status, rejected = grant(
        first, grant_type="client_credentials", client_id="rest-script", client_secret="rest-key",
        scope="sudo_as_login:rest-target",
    )
    assert status == 400 and rejected["errors"][0]["title"] == "Cannot 'sudo' - unknown or retired user: 'rest-target'"
    session = client.get_session_token()
    status, session_grant = grant(first, grant_type="session_token", session_token=session)
    assert status == 200
    assert claims(session_grant["access_token"])["auth_type"] == "session_token"
    status, rejected = grant(first, grant_type="session_token", session_token="invalid")
    assert status == 400 and rejected["errors"][0]["title"] == "Can't authenticate session token ending with 'alid'"
    status, refreshed = grant(second, grant_type="refresh_token", refresh_token=password["refresh_token"])
    assert status == 200 and refreshed["refresh_token"] != password["refresh_token"]
    assert claims(refreshed["access_token"])["user"] == caller_claims["user"]
    status, rejected = grant(first, grant_type="refresh_token", refresh_token=password["refresh_token"])
    assert status == 401 and rejected["errors"][0]["title"] == "Unauthorized"
    assert rejected["errors"][0]["detail"] == "Token invalid"
    status, _ = grant(first, grant_type="refresh_token", refresh_token=refreshed["refresh_token"])
    assert status == 200


def test_rest_bearer_tokens_reject_tampering_and_expiration(database):
    """Return distinct REST faults for a tampered token and a correctly signed expired token."""
    import fake_sg

    url = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    request = Request(
        f"{url}/api/v1/auth/access_token",
        data=urlencode({
            "grant_type": "password", "username": CALLER_LOGIN, "password": CALLER_PASSWORD,
        }).encode(),
        headers={"Accept": "application/json", "Content-Type": "application/x-www-form-urlencoded"},
    )
    with urlopen(request) as response:
        access_token = json.load(response)["access_token"]

    header, payload, signature = access_token.split(".")
    tampered_signature = ("A" if signature[0] != "A" else "B") + signature[1:]
    tampered_token = f"{header}.{payload}.{tampered_signature}"

    with sqlite3.connect(database) as connection:
        key = connection.execute(
            "SELECT value FROM _fake_sg_secrets WHERE name = 'jwt'"
        ).fetchone()[0]
    expired_claims = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
    expired_claims["exp"] = 0
    encoded_payload = base64.urlsafe_b64encode(
        json.dumps(expired_claims, separators=(",", ":")).encode()
    ).rstrip(b"=").decode()
    unsigned = f"{header}.{encoded_payload}"
    expired_signature = base64.urlsafe_b64encode(
        hmac.new(key, unsigned.encode(), hashlib.sha256).digest()
    ).rstrip(b"=").decode()
    expired_token = f"{unsigned}.{expired_signature}"

    def bearer_response(token):
        """Return the status and JSON body for one authenticated REST request."""
        request = Request(
            f"{url}/api/v1/preferences",
            headers={"Accept": "application/json", "Authorization": f"Bearer {token}"},
        )
        try:
            response = urlopen(request)
        except HTTPError as error:
            response = error
        with response:
            return response.status, json.load(response)

    status, tampered = bearer_response(tampered_token)
    assert status == 401 and tampered["errors"][0]["detail"] == "Token invalid"
    status, expired = bearer_response(expired_token)
    assert status == 401 and expired["errors"][0]["detail"] == "Token Expired"


def grant_role(database: Path, sudo: bool) -> None:
    """Give every human a cloned role that allows everything, with or without the sudo rule."""
    groups = [
        {"rule_type": rule_type, "rules": [
            {"id": rule_id, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
        ]}
        for rule_id, rule_type in enumerate(
            ("see_entity", "see_field", "create_entity", "retire_entity", "update_field"), start=10,
        )
    ] + [
        {"rule_type": rule_type, "rules": []}
        for rule_type in (
            "retire_entity_condition", "update_field_condition", "see_entity_condition",
            "see_assigned_projects_only", "see_tasks_with_no_project", "see_notes_with_no_project",
        )
    ]
    if sudo:
        groups.append({"rule_type": "sudo", "rules": [{"id": 2, "allow": True, "parameter_1": None}]})
    payload = {
        "permission_rule_sets": {"synthetic": {"set_id": 1, "display_name": "Synthetic", "rule_groups": groups}},
        "reset_to_default": [],
    }
    with sqlite3.connect(database) as connection:
        write_permission_catalog(connection, "HumanUser", payload)
        connection.execute(
            "UPDATE HumanUser SET permission_rule_set__type = 'PermissionRuleSet', permission_rule_set__id = 1"
        )


def test_sudo_follows_the_callers_role(database):
    """Refuse sudo for roles without the sudo rule, unless the request's arguments are invalid."""
    import fake_sg

    url = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    client = Shotgun(url, login=CALLER_LOGIN, password=CALLER_PASSWORD)
    target = client.create("HumanUser", {"login": "target", "name": "Sudo Target"})
    grant_role(database, sudo=False)
    acting = Shotgun(url, login=CALLER_LOGIN, password=CALLER_PASSWORD, sudo_as_login="target", connect=False)
    acting._server_caps = client.server_caps
    with pytest.raises(AuthenticationFault, match=f"The user does not have permission to 'sudo': {CALLER_LOGIN}"):
        acting.find_one("Tag", [])
    auth = {"user_login": CALLER_LOGIN, "user_password": CALLER_PASSWORD, "sudo_as_login": "target"}
    assert rpc(url, {"method_name": "read", "params": [auth, {"type": "HumanUser"}]})["message"] == (
        "API read() invalid/missing hash 'paging':\n{\"type\" => \"HumanUser\"}"
    )
    grant_role(database, sudo=True)
    tag = acting.create("Tag", {"name": "sudo tag"}, ["created_by", "updated_by"])
    assert tag["created_by"]["id"] == tag["updated_by"]["id"] == target["id"]


def test_script_sudo_needs_the_sudo_rule(database):
    """Refuse sudo for a script whose role lacks the sudo rule, naming it as a script.

    The source names the script by a hidden internal login; fake-sg uses its name.
    """
    import fake_sg

    url = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    client = Shotgun(url, login=CALLER_LOGIN, password=CALLER_PASSWORD)
    client.create("HumanUser", {"login": "target", "name": "Sudo Target"})
    script = client.create("ApiUser", {"firstname": "sudo script", "salted_password": "script-key"})
    groups = [{"rule_type": "see_entity", "rules": [
        {"id": 30, "allow": True, "parameter_1": None, "parameter_2": None, "parameter_3": None},
    ]}]
    payload = {
        "permission_rule_sets": {"script": {"set_id": 3, "display_name": "Script", "rule_groups": groups}},
        "reset_to_default": [],
    }
    with sqlite3.connect(database) as connection:
        write_permission_catalog(connection, "ApiUser", payload)
        connection.execute(
            "UPDATE ApiUser SET permission_rule_set__type = 'PermissionRuleSet', permission_rule_set__id = 3 "
            "WHERE id = ?", (script["id"],),
        )
    acting = Shotgun(url, script_name="sudo script", api_key="script-key", sudo_as_login="target")
    with pytest.raises(AuthenticationFault, match="The script does not have permission to 'sudo': sudo script"):
        acting.find_one("HumanUser", [])


def test_sudo_without_authentication(database):
    """Act as any named human without checks, but keep the structural sudo faults."""
    import fake_sg

    url = f"http://127.0.0.1:{fake_sg.start_server(str(database))}"
    grant_role(database, sudo=False)
    acting = Shotgun(url, login=CALLER_LOGIN, password="wrong", sudo_as_login=CALLER_LOGIN.upper())
    assert acting.create("Tag", {"name": "sudo tag"}, ["created_by"])["created_by"]["id"] == 900001
    session = Shotgun(url, login=CALLER_LOGIN, password="wrong").get_session_token()
    fault = rpc(url, {"method_name": "read", "params": [
        {"session_token": session, "sudo_as_login": CALLER_LOGIN}, READ,
    ]})
    assert fault["message"] == "The 'sudo_as_login' option can only be used with script authentication."
    empty = rpc(url, {"method_name": "get_session_token", "params": [
        {"user_login": CALLER_LOGIN, "user_password": "wrong", "sudo_as_login": ""},
    ]})
    assert empty["message"] == "Cannot 'sudo' - unknown or retired user: ''"


def test_upload_requires_valid_credentials(database, tmp_path):
    """Reject uploads with missing or rejected credentials before reading the form."""
    import fake_sg

    url = f"http://127.0.0.1:{fake_sg.start_server(str(database), authentication=True)}"
    upload = tmp_path / "upload.txt"
    upload.write_text("synthetic")
    client = Shotgun(url, login=CALLER_LOGIN, password=CALLER_PASSWORD)
    assert client.upload("HumanUser", 900001, str(upload))
    rejected = Shotgun(url, login=CALLER_LOGIN, password="wrong", connect=False)
    rejected._server_caps = client.server_caps
    with pytest.raises(Exception, match="not authorized"):
        rejected.upload("HumanUser", 900001, str(upload))
