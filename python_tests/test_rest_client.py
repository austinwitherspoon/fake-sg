"""Test the REST-backed capture client without requiring a live site."""

from __future__ import annotations

import io
import json
from email.message import Message
from urllib.error import HTTPError
from urllib.parse import parse_qs
from unittest.mock import patch

import pytest
from shotgun_api3.shotgun import AuthenticationFault, Fault, Shotgun

from scripts.shotgun_rest_client import RestShotgun, RestUntranslatable


class TokenResponse(io.BytesIO):
    """Provide a context-managed token endpoint response for client tests."""


@pytest.mark.parametrize(
    ("credentials", "expected"),
    [
        ({"login": "user", "password": "pw"}, {"grant_type": ["password"], "username": ["user"], "password": ["pw"]}),
        ({"script_name": "script", "api_key": "key"}, {"grant_type": ["client_credentials"], "client_id": ["script"], "client_secret": ["key"]}),
        ({"session_token": "session"}, {"grant_type": ["session_token"], "session_token": ["session"]}),
    ],
)
def test_token_grants(credentials: dict, expected: dict) -> None:
    """Exchange each supported credential without connecting through JSON-RPC."""
    response = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=response) as send:
        client = RestShotgun("https://example.invalid", sudo_as_login="other", **credentials)
    request = send.call_args.args[0]
    assert isinstance(client, Shotgun)
    assert request.full_url == "https://example.invalid/api/v1.1/auth/access_token"
    assert parse_qs(request.data.decode()) == {**expected, "scope": ["sudo_as_login:other"]}
    assert client.access_token == "access"
    assert client.refresh_token == "refresh"
    with pytest.raises(RestUntranslatable):
        client._call_rpc("read", {})


@pytest.mark.parametrize(("status", "fault_type"), [(400, Fault), (401, AuthenticationFault)])
def test_token_grant_fault(status: int, fault_type: type[Exception]) -> None:
    """Expose the reference error and distinguish unauthorized responses."""
    details = {"title": "Synthetic failure", "code": 102}
    error = HTTPError(
        "https://example.invalid", status, "failure", {}, io.BytesIO(
            json.dumps({"errors": [details]}).encode(),
        ),
    )
    with patch("scripts.shotgun_rest_client.urlopen", side_effect=error):
        with pytest.raises(fault_type, match="Synthetic failure") as result:
            RestShotgun("https://example.invalid", login="user", password="pw")
    assert result.value.rest_error == details


def test_missing_credentials() -> None:
    """Reject missing credentials before attempting an HTTP request."""
    with pytest.raises(ValueError, match="credential"):
        RestShotgun("https://example.invalid")


def test_raw_preserves_http_error_and_request_details() -> None:
    """Capture a REST error without losing its response body or query order."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    error = HTTPError(
        "https://example.invalid", 400, "failure", Message(), io.BytesIO(b'{"errors":[]}'),
    )
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch("scripts.shotgun_rest_client.build_opener") as build:
        build.return_value.open.side_effect = error
        response = client.raw(
            "POST", "/entity/assets/_search", query=[("x", "a b"), ("x", "c")],
            headers={"Accept": "application/json"}, json_body={"filters": []},
        )
    request = build.return_value.open.call_args.args[0]
    assert request.full_url == "https://example.invalid/api/v1.1/entity/assets/_search?x=a+b&x=c"
    assert request.get_header("Authorization") == "Bearer access"
    assert request.get_header("Content-type") == "application/json"
    assert json.loads(request.data) == {"filters": []}
    assert response.status == 400
    assert response.json() == {"errors": []}


def test_raw_rejects_external_urls_and_conflicting_bodies() -> None:
    """Prevent accidentally forwarding a bearer token outside the configured site."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with pytest.raises(ValueError, match="relative"):
        client.raw("GET", "https://another.invalid/")
    with pytest.raises(ValueError, match="either"):
        client.raw("POST", "/", body=b"x", json_body={})


def test_raw_accepts_other_versions_and_custom_authorization() -> None:
    """Allow protocol captures to exercise version and bearer-header faults."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    error = HTTPError("https://example.invalid", 404, "failure", Message(), io.BytesIO(b""))
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch("scripts.shotgun_rest_client.build_opener") as build:
        build.return_value.open.side_effect = error
        client.raw("GET", "/api/v2/", headers={"authorization": "Basic invalid"})
    request = build.return_value.open.call_args.args[0]
    assert request.full_url == "https://example.invalid/api/v2/"
    assert request.get_header("Authorization") == "Basic invalid"
