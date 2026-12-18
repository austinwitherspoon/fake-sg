"""Test the REST-backed capture client without requiring a live site."""

from __future__ import annotations

import io
import hashlib
import itertools
import json
import pickle
from collections.abc import Callable
from datetime import date, datetime, timedelta, timezone
from email.message import Message
from pathlib import Path
from typing import Any
from urllib.error import HTTPError
from urllib.parse import parse_qs
from urllib.request import Request
from unittest.mock import MagicMock, call, patch

import pytest
from shotgun_api3.shotgun import AuthenticationFault, Fault, Shotgun, ShotgunError

from scripts import capture_shotgun_queries
from scripts.shotgun_rest_client import (
    REST_EXCHANGE_RECORDER, RestResponse, RestShotgun, RestUntranslatable, _entity_path,
    _body_encoding, _capture_body, _record_exchange,
)
from scripts.capture_shotgun_queries import CaptureCases, attach_captured_request, trace_capture_requests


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


def test_non_json_token_failure_is_authentication_fault() -> None:
    """Preserve a non-JSON token rejection without losing its authentication status."""
    error = HTTPError(
        "https://example.invalid", 401, "failure", Message(), io.BytesIO(b"unauthorized"),
    )
    with patch("scripts.shotgun_rest_client.urlopen", side_effect=error):
        with pytest.raises(AuthenticationFault, match="HTTP 401") as result:
            RestShotgun("https://example.invalid", login="user", password="pw")
    assert result.value.rest_error["body"] == b"unauthorized"


def test_text_json_exchange_body_is_structured_and_redacted() -> None:
    """Redact JSON in text responses without changing ordinary HTML or text."""
    assert _capture_body(b'{"access_token":"secret","value":1}', "text/html; charset=utf-8") == {
        "access_token": "<token>", "value": 1,
    }
    assert _capture_body(b"<html>failure</html>", "text/html") == "<html>failure</html>"
    assert _capture_body(
        b"grant_type=client_credentials&client_id=private&client_secret=secret",
        "application/x-www-form-urlencoded",
    ) == [["grant_type", "client_credentials"], ["client_id", "<private>"], ["client_secret", "<private>"]]


def test_record_exchange_redacts_html_documents_but_keeps_json() -> None:
    """Keep site-specific error pages out of fixtures without hiding HTML-typed JSON."""
    headers = Message()
    headers["Content-Type"] = "text/html; charset=utf-8"
    captured = []
    token = REST_EXCHANGE_RECORDER.set(captured.append)
    try:
        request = Request("https://example.invalid/api/v1.1/example")
        _record_exchange(request, RestResponse(500, headers, b"<!DOCTYPE html><html>private</html>"))
        _record_exchange(request, RestResponse(400, headers, b'{"error":"synthetic"}'))
    finally:
        REST_EXCHANGE_RECORDER.reset(token)
    assert captured[0]["response"]["body"] == "<site-data>"
    assert captured[1]["response"]["body"] == {"error": "synthetic"}


@pytest.mark.parametrize(("status", "fault_type"), [(302, Fault), (401, AuthenticationFault)])
def test_non_json_rest_fault_preserves_http_response(status: int, fault_type: type[Exception]) -> None:
    """Expose redirects and non-JSON failures as faults with their original bytes."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    headers = Message()
    headers["Content-Type"] = "text/html"
    response = RestResponse(status, headers, b"<html>failure</html>")
    with patch.object(client, "raw", return_value=response):
        with pytest.raises(fault_type, match=f"HTTP {status}") as result:
            client._rest_checked("DELETE", "/entity/assets/-1")
    assert result.value.rest_error == {
        "status": status, "content_type": "text/html", "body": b"<html>failure</html>",
    }


def test_update_rejects_empty_success_record() -> None:
    """Report that a successful REST write omitted values needed for the RPC result."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch.object(client, "_rest_json", return_value={"data": {}}) as send:
        with pytest.raises(RestUntranslatable, match="succeeded but omitted"):
            client.update("Note", 1, {"publish_status": "draft"})
    assert send.call_count == 1


@pytest.mark.parametrize("operation", ["update", "delete", "revive"])
def test_mutations_reject_non_integer_ids_without_request(operation: str) -> None:
    """Do not let REST path coercion mutate a record for an invalid RPC ID."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch.object(client, "raw") as raw:
        with pytest.raises(RestUntranslatable, match="non-integer entity ID"):
            if operation == "update":
                client.update("Note", "1", {"subject": "changed"})
            else:
                getattr(client, operation)("Note", "1")
        raw.assert_not_called()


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


def test_find_translates_filters_and_follows_full_pages() -> None:
    """Translate nested filters, options, and each page into flat records."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    records = [
        {"type": "Asset", "id": 1, "attributes": {"created_at": "2026-01-02T03:04:05Z"},
         "relationships": {"project": {"data": {"type": "Project", "id": 2}}}},
        {"type": "Asset", "id": 2, "attributes": {}, "relationships": {}},
    ]
    responses = [
        RestResponse(200, Message(), json.dumps({"data": [record]}).encode())
        for record in records
    ] + [RestResponse(200, Message(), b'{"data":[]}')]
    with patch("scripts.shotgun_rest_client._SEARCH_PAGE_SIZE", 1), patch.object(
        client, "raw", side_effect=responses,
    ) as raw:
        result = client.find(
            "Asset", [{"filter_operator": "any", "filters": [["id", "is", 1]]}],
            ["created_at", "project"], order=[{"field_name": "id", "direction": "desc"}],
            retired_only=True, include_archived_projects=False,
        )
    assert result == [
        {"type": "Asset", "id": 1, "created_at": datetime(2026, 1, 2, 3, 4, 5),
         "project": {"type": "Project", "id": 2}},
        {"type": "Asset", "id": 2},
    ]
    payloads = [call.kwargs["json_body"] for call in raw.call_args_list]
    assert [payload["page"]["number"] for payload in payloads] == [1, 2, 3]
    assert payloads[0]["filters"] == {
        "logical_operator": "and",
        "conditions": [{"logical_operator": "or", "conditions": [["id", "is", 1]]}],
    }
    assert payloads[0]["sort"] == "-id"
    assert payloads[0]["options"] == {"return_only": "retired", "include_archived_projects": False}


def test_find_one_and_search_faults() -> None:
    """Return one record and preserve a REST search fault on the exception."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    record = {"type": "Asset", "id": 1, "attributes": {}, "relationships": {}}
    response = RestResponse(200, Message(), json.dumps({"data": [record]}).encode())
    with patch.object(client, "raw", return_value=response) as raw:
        assert client.find_one("Asset", []) == {"type": "Asset", "id": 1}
    assert raw.call_args.kwargs["json_body"]["page"]["size"] == 1
    error = {"title": "Invalid filter", "code": 103}
    response = RestResponse(400, Message(), json.dumps({"errors": [error]}).encode())
    with patch.object(client, "raw", return_value=response):
        with pytest.raises(Fault, match="Invalid filter") as result:
            client.find("Asset", [])
    assert result.value.rest_error == error
    with pytest.raises(RestUntranslatable):
        client.find("Asset", [], additional_filter_presets=[{"preset_name": "x"}])


def test_find_translates_rpc_filter_values() -> None:
    """Keep multiple values together when translating RPC-style filter conditions."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), b'{"data":[]}')
    filters = {"logical_operator": "and", "conditions": [
        {"path": "id", "relation": "in", "values": [1, 2]},
        {"path": "code", "relation": "is", "values": ["test"]},
    ]}
    with patch.object(client, "raw", return_value=response) as raw:
        assert client.find("Asset", filters) == []
    assert raw.call_args.kwargs["json_body"]["filters"]["conditions"] == [
        ["id", "in", [1, 2]], ["code", "is", "test"],
    ]


@pytest.mark.parametrize("nested", [False, True])
def test_find_translates_expanded_filter_operands(nested: bool) -> None:
    """Group expanded RPC operands into the single REST condition value."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    conditions = [["id", "in", 1, 2], ["created_at", "in_last", 48, "HOUR"], ["id", "between", 1, 10]]
    filters = [{"filter_operator": "any", "filters": conditions}] if nested else conditions
    with patch.object(client, "raw", return_value=RestResponse(200, Message(), b'{"data":[]}')) as raw:
        assert client.find("Asset", filters) == []
    translated = raw.call_args.kwargs["json_body"]["filters"]
    if nested:
        translated = translated["conditions"][0]["conditions"]
    assert translated == [
        ["id", "in", [1, 2]], ["created_at", "in_last", [48, "HOUR"]], ["id", "between", [1, 10]],
    ]


@pytest.mark.parametrize("nested", [False, True])
def test_find_rejects_invalid_filter_items_before_request(nested: bool) -> None:
    """Match the RPC client's validation instead of sending malformed filter items."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    filters = [["id", "is", 1], "bad-filter"]
    if nested:
        filters = [{"filter_operator": "any", "filters": filters}]
    with patch.object(client, "raw") as raw, pytest.raises(
        ShotgunError, match="Invalid filters, expected a list, tuple or dict, got bad-filter",
    ):
        client.find("Asset", filters)
    raw.assert_not_called()


def test_search_entity_paths_match_standard_schema() -> None:
    """Use the recorded canonical plural for every available standard type."""
    path = Path(__file__).parent / "test_data" / "standard_schema.json"
    schema = json.loads(path.read_text(encoding="utf-8"))
    for entity_type, entity in schema.items():
        javascript = entity.get("javascript_schema") or {}
        plural = javascript.get("name_pluralized_underscored")
        if plural:
            assert _entity_path(entity_type) == plural
    assert _entity_path("Software") == "software"
    assert _entity_path("CustomEntity10") == "custom_entity10s"


def test_summarize_translates_grouped_filters() -> None:
    """Send summary and grouping options with the translated filter shape."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), b'{"data":{"summaries":{"id":2},"groups":[]}}')
    with patch.object(client, "raw", return_value=response) as raw:
        result = client.summarize(
            "Asset", [["id", "is", 1], ["id", "is", 2]],
            [{"field": "id", "type": "count"}], filter_operator="any",
            grouping=[], include_archived_projects=False,
        )
    assert result == {"summaries": {"id": 2}, "groups": []}
    assert raw.call_args.args == ("POST", "/entity/assets/_summarize")
    payload = raw.call_args.kwargs["json_body"]
    assert payload["filters"] == {
        "logical_operator": "or", "conditions": [["id", "is", 1], ["id", "is", 2]],
    }
    assert payload["grouping"] == []
    assert payload["options"]["include_archived_projects"] is False


def test_text_search_reconstructs_metadata_and_terms() -> None:
    """Reconstruct RPC match metadata from REST matches and record reads."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), json.dumps({"data": [
        {"type": "Asset", "id": 3, "attributes": {"name": "one", "links": ["", ""], "status": "ip"}},
        {"type": "Project", "id": 2, "attributes": {"name": "project", "links": ["", ""]}},
    ]}).encode())
    def find(entity_type: str, *args: object) -> list[dict]:
        """Return synthetic metadata for the matching entity type."""
        if entity_type == "Asset":
            return [{"type": "Asset", "id": 3, "project": {"id": 2}, "image": None}]
        return [{"type": "Project", "id": 2, "image": None}]
    with patch.object(client, "raw", return_value=response), patch.object(client, "find", side_effect=find):
        result = client.text_search('Hi "&" x', {"Asset": [], "Project": []}, limit=2)
    assert result["terms"] == ["hi", "&quot;&amp;&quot;", "x"]
    assert [item["project_id"] for item in result["matches"]] == [2, 2]
    assert result["matches"][1]["status"] is None
    assert all("image" in item for item in result["matches"])
    with pytest.raises(RestUntranslatable):
        client.text_search("abc", {"Asset": []}, project_ids=[2])


def test_text_search_zero_limit_and_missing_metadata() -> None:
    """Validate zero-limit searches and fail explicitly if a match cannot be read."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), json.dumps({"data": [
        {"type": "Asset", "id": 3, "attributes": {"name": "one", "links": ["", ""]}},
    ]}).encode())
    with patch.object(client, "raw", return_value=response) as raw, patch.object(
        client, "find", return_value=[],
    ) as find:
        assert client.text_search("abc", {"Asset": []}, limit=0) == {"matches": [], "terms": ["abc"]}
        assert raw.call_args.kwargs["json_body"]["page"] == {"size": 1}
        find.assert_not_called()
        with pytest.raises(Fault, match="could not be read"):
            client.text_search("abc", {"Asset": []})


def test_create_restores_missing_nulls_and_ruby_datetimes() -> None:
    """Translate a create response while keeping absent unknown fields absent."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    client._field_schemas["Asset"] = {
        "description": {"data_type": {"value": "text"}},
        "created_at": {"data_type": {"value": "date_time"}},
    }
    record = {
        "type": "Asset", "id": 3,
        "attributes": {"created_at": "2026-01-02 03:04:05 UTC"},
        "relationships": {},
    }
    response = RestResponse(201, Message(), json.dumps({"data": record}).encode())
    with patch.object(client, "raw", return_value=response) as raw:
        result = client.create(
            "Asset", {"description": None}, return_fields=["created_at", "unknown"],
        )
    assert result == {
        "type": "Asset", "id": 3, "description": None,
        "created_at": datetime(2026, 1, 2, 3, 4, 5),
    }
    assert raw.call_args.kwargs["query"] == [
        ("options[fields]", "description,created_at,unknown"),
    ]


def test_retirement_and_batch_translate_results_and_faults() -> None:
    """Distinguish repeated retirement from missing records and preserve batch order."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    client._field_schemas["Asset"] = {}
    repeated = {
        "status": 404, "code": 103, "title": "Not Found",
        "detail": "Entity of type [Asset] with id=3 does not exist.",
    }
    responses = [
        RestResponse(204, Message(), b""),
        RestResponse(404, Message(), json.dumps({"errors": [repeated]}).encode()),
        RestResponse(200, Message(), b'{"meta":{"did_revive":true}}'),
        RestResponse(200, Message(), b'{"meta":{"did_revive":false}}'),
    ]
    with patch.object(client, "raw", side_effect=responses):
        assert client.delete("Asset", 3)
        assert not client.delete("Asset", 3)
        assert client.revive("Asset", 3)
        assert not client.revive("Asset", 3)
    batch_result = {"data": [
        {"data": {"type": "Asset", "id": 4, "attributes": {"code": "new"}, "relationships": {}}},
        {"data": {"type": "Asset", "id": 3, "attributes": {"code": "updated"}, "relationships": {}}},
        {"request_type": "delete", "did_delete": True},
    ]}
    response = RestResponse(200, Message(), json.dumps(batch_result).encode())
    requests = [
        {"request_type": "create", "entity_type": "Asset", "data": {"code": "new"}},
        {"request_type": "update", "entity_type": "Asset", "entity_id": 3, "data": {"code": "updated"}},
        {"request_type": "delete", "entity_type": "Asset", "entity_id": 3},
    ]
    with patch.object(client, "raw", return_value=response) as raw:
        assert client.batch(requests) == [
            {"type": "Asset", "id": 4, "code": "new"},
            {"type": "Asset", "id": 3, "code": "updated"}, True,
        ]
    assert [item["entity"] for item in raw.call_args.kwargs["json_body"]["requests"]] == ["Asset"] * 3
    with pytest.raises(RestUntranslatable):
        client.update("Asset", 3, {"shots": []}, multi_entity_update_modes={"shots": "add"})


def test_schema_read_and_mutations_invalidate_cached_fields() -> None:
    """Translate schema operations and refresh metadata after field changes."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    field = {"data_type": {"value": "text"}}
    responses = [
        RestResponse(200, Message(), json.dumps({"data": field}).encode()),
        RestResponse(201, Message(), b'{"data":{},"links":{"self":"/api/v1.1/schema/asset/fields/sg_name"}}'),
        RestResponse(200, Message(), b'{"data":{}}'),
        RestResponse(204, Message(), b""),
    ]
    with patch.object(client, "raw", side_effect=responses) as raw:
        assert client.schema_field_read("Asset", "code", {"type": "Project", "id": 7}) == {"code": field}
        assert raw.call_args.kwargs["query"] == [("project_id", "7")]
        client._field_schemas["Asset"] = {"old": field}
        assert client.schema_field_create("Asset", "text", "Name", {"description": "help"}) == "sg_name"
        assert "Asset" not in client._field_schemas
        client._field_schemas["Asset"] = {"old": field}
        assert client.schema_field_update("Asset", "sg_name", {"visible": False}, {"type": "Project", "id": 7})
        assert raw.call_args.kwargs["json_body"]["project_id"] == 7
        assert "Asset" not in client._field_schemas
        client._field_schemas["Asset"] = {"old": field}
        assert client.schema_field_delete("Asset", "sg_name")
        assert "Asset" not in client._field_schemas


def test_upload_uses_three_steps_and_identifies_attachment(tmp_path: Path) -> None:
    """Upload bytes, pass the requested timestamp and identify the new attachment."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    path = tmp_path / "sample.txt"
    path.write_bytes(b"synthetic")
    start = {
        "data": {"storage_service": "sg", "timestamp": "now", "upload_id": None},
        "links": {"upload": "https://configured.invalid/api/v1.1/upload?signature=synthetic"},
    }
    transfer = {"data": {"upload_id": "uuid"}}
    timestamp = datetime(2020, 1, 2, 3, 4, 5, tzinfo=timezone(timedelta(hours=3)))
    with patch.object(client, "_rest_json", side_effect=[start, transfer]) as json_request, patch.object(
        client, "_rest_checked", return_value=RestResponse(201, Message(), b" ")
    ) as complete, patch.object(
        client, "find", side_effect=[[{"id": 1}], [{"id": 1}, {"id": 2}]],
    ):
        assert client.upload("Asset", 3, str(path), created_at=timestamp) == 2
    assert json_request.call_args.args == ("PUT", "/api/v1.1/upload?signature=synthetic")
    assert json_request.call_args.kwargs["body"] == b"synthetic"
    assert complete.call_args.kwargs["json_body"]["upload_data"]["created_at"] == timestamp.isoformat()


def test_upload_ambiguity_and_download(tmp_path: Path) -> None:
    """Reject ambiguous upload IDs and return or save attachment bytes."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    path = tmp_path / "sample.txt"
    path.write_bytes(b"synthetic")
    start = {"data": {"storage_service": "sg"}, "links": {"upload": "/api/v1.1/upload"}}
    with patch.object(client, "_rest_json", side_effect=[start, {"data": {}}]), patch.object(
        client, "_rest_checked", return_value=RestResponse(201, Message(), b" ")
    ), patch.object(client, "find", side_effect=[[], [{"id": 1}, {"id": 2}]]):
        with pytest.raises(ShotgunError, match="uniquely identify"):
            client.upload("Asset", 3, str(path))
    with patch.object(client, "_rest_checked", return_value=RestResponse(200, Message(), b"contents")) as send:
        assert client.download_attachment({"type": "Attachment", "id": 8}) == b"contents"
        assert send.call_args.kwargs["query"] == [("alt", "original")]
        destination = tmp_path / "download.txt"
        assert client.download_attachment(8, str(destination)) == str(destination)
        assert destination.read_bytes() == b"contents"


def test_filmstrip_upload_identifies_thumbnail_from_new_event(tmp_path: Path) -> None:
    """Resolve the filmstrip thumbnail ID from its change event rather than its URL."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    path = tmp_path / "filmstrip.png"
    path.write_bytes(b"synthetic")
    start = {"data": {"storage_service": "sg"}, "links": {"upload": "/api/v1.1/upload"}}
    events = [{"id": 5}], [{"meta": {"attribute_name": "filmstrip_image", "new_value": 42}}]
    with patch.object(client, "_rest_json", side_effect=[start, {"data": {}}]), patch.object(
        client, "_rest_checked", return_value=RestResponse(201, Message(), b" ")
    ), patch.object(client, "find", side_effect=events) as find:
        assert client.upload_filmstrip_thumbnail("Asset", 3, str(path)) == 42
    assert find.call_args.args[1] == [
        ["entity", "is", {"type": "Asset", "id": 3}], ["id", "greater_than", 5],
    ]


def test_social_and_thread_results() -> None:
    """Translate follow endpoints and decode thread and activity datetimes."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    user = {"type": "HumanUser", "id": 4}
    entity = {"type": "Asset", "id": 3}
    with patch.object(client, "_rest_checked") as send:
        assert client.follow(user, entity) == {"followed": True, "user": user, "entity": entity}
        assert send.call_args.kwargs["json_body"] == {"entities": [{"entity": "Asset", "record_id": 3}]}
        assert client.unfollow(user, entity) == {"unfollowed": True, "user": user, "entity": entity}
        assert send.call_args.kwargs["json_body"] == {"user_id": 4}
    with patch.object(client, "_rest_json", return_value={"data": [
        {"id": 4, "type": "HumanUser", "attributes": {"name": "Synthetic"}},
    ]}), patch.object(client, "find", return_value=[{"id": 4, "sg_status_list": "act"}]):
        assert client.followers(entity) == [
            {"id": 4, "type": "HumanUser", "name": "Synthetic", "valid": "valid", "status": "act"},
        ]
    with patch.object(client, "_rest_json", return_value={"data": [
        {"id": 3, "type": "Asset", "links": {}},
    ]}) as send:
        assert client.following(user, {"type": "Project", "id": 7}, "Asset") == [entity]
        assert send.call_args.kwargs["query"] == [("project_id", "7"), ("entity", "Asset")]
    with patch.object(client, "_rest_json", return_value={"data": [
        {"id": 8, "type": "Note", "created_at": "2026-01-02T03:04:05Z"},
    ]}) as send:
        assert client.note_thread_read(8, {"Note": ["subject"]})[0]["created_at"] == datetime(2026, 1, 2, 3, 4, 5)
        assert send.call_args.kwargs["query"] == [("entity_fields[Note]", "subject")]
    with patch.object(client, "_rest_json", return_value={"data": {"updates": [
        {"created_at": "2026-01-02T03:04:05Z"},
    ]}}):
        assert client.activity_stream_read("Asset", 3)["updates"][0]["created_at"] == datetime(2026, 1, 2, 3, 4, 5)


def test_navigation_calendar_and_preferences() -> None:
    """Translate navigation, date-keyed calendars, and preference queries."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch.object(client, "_rest_json", return_value={"data": {"children": []}}) as send:
        assert client.nav_expand("/Project/7", seed_entity_field="Task.entity") == {"children": []}
        assert send.call_args.kwargs["json_body"] == {"path": "/Project/7", "seed_entity_field": "Task.entity"}
    with patch.object(client, "_rest_json", return_value={"data": []}) as send:
        assert client.nav_search_string("/", "synthetic") == []
        assert send.call_args.kwargs["json_body"]["search_criteria"] == {"search_string": "synthetic"}
    day = {"date": "2030-01-01", "working": True, "description": None, "reason": "STUDIO_WORK_WEEK"}
    with patch.object(client, "_rest_json", return_value={"data": [day]}) as send:
        assert client.work_schedule_read("2030-01-01", "2030-01-01", project={"id": 7}) == {
            "2030-01-01": {"working": True, "description": None, "reason": "STUDIO_WORK_WEEK"},
        }
        assert ("project_id", "7") in send.call_args.kwargs["query"]
    with patch.object(client, "_rest_json", return_value={"data": {"working": False}}) as send:
        assert client.work_schedule_update("2030-01-01", False, project={"id": 7}) == {"working": False}
        assert send.call_args.kwargs["json_body"]["project_id"] == 7
    with patch.object(client, "_rest_json", return_value={"data": {"test": True}}) as send:
        assert client.preferences_read(["test"]) == {"test": True}
        assert send.call_args.kwargs["query"] == [("prefs", "test")]


def test_subscription_and_export_response_shapes() -> None:
    """Handle subscription maps, partial failure, and text export faults."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch.object(client, "_rest_json", return_value={"7": "standard"}):
        assert client.user_subscriptions_read() == [{"humanUserId": 7, "subscription": "standard"}]
    with patch.object(client, "_rest_checked", return_value=RestResponse(207, Message(), b'{"7":"failure"}')):
        assert not client.user_subscriptions_create([{"humanUserId": 7, "subscription": "standard"}])
    with patch.object(client, "raw", return_value=RestResponse(422, Message(), b"Retired Page")):
        with pytest.raises(Fault, match="Retired Page"):
            client.export_page(7, "csv")


def test_last_accessed_uses_authenticated_user() -> None:
    """Resolve the authenticated login when no explicit user was supplied."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch.object(client, "find_one", return_value={"type": "HumanUser", "id": 4}), patch.object(
        client, "_rest_checked",
    ) as send:
        assert client.update_project_last_accessed({"type": "Project", "id": 7}) is None
        assert send.call_args.args == ("PUT", "/entity/projects/7/_update_last_accessed")
        assert send.call_args.kwargs["json_body"] == {"user_id": 4}


def test_untranslatable_methods_do_not_call_other_endpoints() -> None:
    """Reject operations that cannot safely be represented as REST calls."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", session_token="existing")
    with patch.object(client, "raw") as raw:
        operations = [
            lambda: client.get_session_token(),
            lambda: client.authenticate_human_user("another", "password"),
            lambda: client.share_thumbnail([]),
            lambda: client.info(),
            lambda: client.find("Asset", [], additional_filter_presets=[]),
            lambda: client.text_search("abc", {"Asset": []}, project_ids=[]),
        ]
        for operation in operations:
            with pytest.raises(RestUntranslatable):
                operation()
        raw.assert_not_called()


def test_capture_records_exchanges_per_case_and_scrubs_secrets() -> None:
    """Keep ordered exchanges with each case without exposing credential fields."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")

    @trace_capture_requests
    def capture(client: RestShotgun, private_values: list[str]) -> list:
        """Capture a multipart call and a separate failing form request."""
        cases = CaptureCases()
        client.raw("POST", "/test?x=a&x=b", headers={"Accept": "application/json"},
                   json_body={"password": "hidden", "value": "visible"})
        cases.append({"label": "first"})
        marker = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.get().sequence
        client.raw("POST", "/form?session_token=secret", query=[("password", "hidden")],
                   headers={"Content-Type": "application/x-www-form-urlencoded", "Authorization": "Bearer secret"},
                   body=b"password=hidden&grant_type=password")
        cases.append(attach_captured_request({"label": "second"}, marker))
        client.raw("GET", "/unauthenticated", authenticated=False)
        cases.append({"label": "third"})
        return cases

    headers = Message()
    headers["Content-Type"] = "application/json"
    first = HTTPError("https://example.invalid", 400, "failure", headers,
                      io.BytesIO(b'{"errors":[{"title":"bad"}]}'))
    second = HTTPError("https://example.invalid", 401, "failure", headers,
                       io.BytesIO(b'{"access_token":"hidden"}'))
    with patch("scripts.shotgun_rest_client.build_opener") as build:
        build.return_value.open.side_effect = [
            first, second, HTTPError("https://example.invalid", 401, "failure", Message(), io.BytesIO(b"")),
        ]
        cases = capture(client, [])
    one = cases[0]["rest_exchanges"]
    two = cases[1]["rest_exchanges"]
    assert len(one) == len(two) == 1
    assert one[0]["request"]["path"] == "/api/v1.1/test"
    assert one[0]["request"]["query"] == [("x", "a"), ("x", "b")]
    assert one[0]["request"]["body"] == {"password": "<private>", "value": "visible"}
    assert one[0]["response"]["status"] == 400
    assert two[0]["request"]["body"] == [["password", "<private>"], ["grant_type", "password"]]
    assert two[0]["request"]["query"] == [("session_token", "<private>"), ("password", "<private>")]
    assert two[0]["response"]["body"] == {"access_token": "<token>"}
    assert one[0]["request"]["authorization_present"] is True
    assert two[0]["request"]["authorization_present"] is True
    assert cases[2]["rest_exchanges"][0]["request"]["authorization_present"] is False
    assert "secret" not in repr(cases) and "hidden" not in repr(cases)


def test_body_encoding_distinguishes_json_text_and_bytes() -> None:
    """Keep replayable JSON string values distinct from malformed JSON text."""
    assert _body_encoding(b'"value"', "application/json") == "json"
    assert _body_encoding(b"{", "application/json") == "text"
    assert _body_encoding(b"", "application/json") == "text"
    assert _body_encoding(b"x=1", "application/x-www-form-urlencoded") == "form"
    assert _body_encoding(b"binary", "application/octet-stream") == "bytes"
    assert _body_encoding(b"\xff", "application/json") == "bytes"
    assert _capture_body(b"\xff", "application/json") == {
        "bytes_sha256": hashlib.sha256(b"\xff").hexdigest(), "length": 1,
    }
    assert _body_encoding(None, "") == "none"


def test_capture_records_exchanges_for_explicit_request_cases() -> None:
    """Keep HTTP exchanges on mutation cases that already carry method and arguments."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")

    @trace_capture_requests
    def capture(client: RestShotgun, private_values: list[str]) -> list:
        """Record a case whose canonical request is already in its fields."""
        cases = CaptureCases()
        client.raw("GET", "/test")
        cases.append({"label": "case", "method": "find", "kwargs": {}})
        return cases

    response = HTTPError("https://example.invalid", 404, "failure", Message(), io.BytesIO(b""))
    with patch("scripts.shotgun_rest_client.build_opener") as build:
        build.return_value.open.side_effect = response
        cases = capture(client, [])
    assert cases[0]["rest_exchanges"][0]["response"]["status"] == 404
    assert "request" not in cases[0]


def test_capture_records_exchanges_for_named_observations() -> None:
    """Keep exchanges for dictionary observations derived from multiple REST calls."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")

    @trace_capture_requests
    def capture_named_observation(client: RestShotgun, private_values: list[str]) -> dict:
        """Associate one REST request with a named derived result."""
        trace = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.get()
        marker = trace.sequence
        client.raw("GET", "/test")
        capture_shotgun_queries.record_case_requests(["observation"], marker)
        return {"observation": True}

    response = HTTPError("https://example.invalid", 404, "failure", Message(), io.BytesIO(b""))
    try:
        with patch("scripts.shotgun_rest_client.build_opener") as build:
            build.return_value.open.side_effect = response
            capture_named_observation(client, [])
        exchanges = capture_shotgun_queries.CAPTURED_EXCHANGE_METADATA["named_observation"]["observation"]
        assert exchanges[0]["response"]["status"] == 404
    finally:
        capture_shotgun_queries.CAPTURED_REQUEST_METADATA.pop("named_observation", None)
        capture_shotgun_queries.CAPTURED_EXCHANGE_METADATA.pop("named_observation", None)


def test_capture_cases_preserve_explicit_exchange_boundary() -> None:
    """Do not add setup exchanges to a case with its own captured request."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    marker = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.set(trace)
    try:
        cases = capture_shotgun_queries.CaptureCases()
        trace.record_request("setup", {})
        trace.record_rest_exchange({"request": {"path": "/setup"}, "response": {}})
        sequence = trace.sequence
        trace.record_request("test", {})
        trace.record_rest_exchange({"request": {"path": "/test"}, "response": {}})
        cases.append(capture_shotgun_queries.attach_captured_request({"label": "case"}, sequence))
    finally:
        capture_shotgun_queries._ACTIVE_REQUEST_TRACE.reset(marker)
    assert [exchange["request"]["path"] for exchange in cases[0]["rest_exchanges"]] == ["/test"]


def test_navigation_scope_removes_unrelated_projects() -> None:
    """Exclude other site projects from recorded root navigation responses."""
    synthetic = {"ref": {"kind": "entity", "value": {"type": "Project", "id": 1}}}
    unrelated = {"ref": {"kind": "entity", "value": {"type": "Project", "id": 2}}}
    group = {"ref": {"kind": "group", "value": "test"}}
    response = {"children": [synthetic, unrelated, group]}
    capture_shotgun_queries.scope_navigation_children(response, {("Project", 1): "<Project#0>"})
    assert response["children"] == [synthetic, group]


def test_web_attachment_capture_normalizes_implicit_attachment_ids() -> None:
    """Replace IDs of Attachments created implicitly by URL writes."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    client = MagicMock(spec=Shotgun)
    project = {"type": "Project", "id": 1}
    asset = {"type": "Asset", "id": 2}
    attachment = {"type": "Attachment", "id": 3, "url": "https://example.invalid/a.txt",
                  "name": "a.txt", "content_type": "text/plain", "link_type": "web"}
    client.create.side_effect = [project, asset]

    def update(*args: object, **kwargs: object) -> dict:
        """Record a write response containing an implicitly created Attachment."""
        trace.record_request("update", {})
        trace.record_rest_exchange({"request": {"path": "/entity/assets/2"},
                                    "response": {"body": {"data": attachment}}})
        return {"sg_creative_brief": attachment}

    def find(*args: object, **kwargs: object) -> list:
        """Return the Attachment found in the synthetic Project."""
        trace.record_request("find", {})
        trace.record_rest_exchange({"request": {"path": "/entity/attachments"},
                                    "response": {"body": {"data": [attachment]}}})
        return [{"type": "Attachment", "id": 3, "this_file": attachment, "attachment_links": [asset]}]

    client.update.side_effect = update
    client.find.side_effect = find
    marker = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.set(trace)
    try:
        cases = capture_shotgun_queries.capture_web_url_attachments(client, [])
    finally:
        capture_shotgun_queries._ACTIVE_REQUEST_TRACE.reset(marker)
    assert len(cases[0]["rest_exchanges"]) == 2
    assert cases[0]["rest_exchanges"][0]["response"]["body"]["data"]["id"].startswith("<Attachment#")


def test_capture_cases_keep_final_rest_cleanup() -> None:
    """Keep cleanup after the last observation exactly once."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    marker = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.set(trace)
    try:
        cases = CaptureCases()
        trace.record_request("create", {})
        trace.record_rest_exchange({"request": {"path": "/create"}, "response": {}})
        cases.append({"label": "case"})
        trace.record_request("delete", {})
        trace.record_rest_exchange({"request": {"path": "/delete"}, "response": {}})
        cases.finish_rest_teardown()
        cases.finish_rest_teardown()
    finally:
        capture_shotgun_queries._ACTIVE_REQUEST_TRACE.reset(marker)
    assert [item["request"]["path"] for item in cases[0]["rest_exchanges"]] == ["/create"]
    assert [item["request"]["path"] for item in cases[0]["teardown"][0]["rest_exchanges"]] == ["/delete"]
    assert len(cases[0]["teardown"]) == 1


def test_observation_timeline_keeps_gaps_and_rpc_actions_in_order() -> None:
    """Keep setup, observations, and cleanup distinct even with RPC interleaving."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    timeline = capture_shotgun_queries.CaptureObservationTimeline(trace)

    def exchange(path: str) -> None:
        """Record one synthetic REST call at a new trace position."""
        trace.record_request("raw", {})
        trace.record_rest_exchange({"request": {"path": path}, "response": {}})

    exchange("/setup")
    timeline.collect_gap(trace.sequence)
    trace.record_request("create", {})
    timeline.record_rpc({"method": "create", "kwargs": {}, "result": {"type": "SavedFilter", "id": 12}})
    exchange("/more-setup")
    marker = trace.sequence
    exchange("/observation")
    timeline.record_case(["first"], marker)
    exchange("/cleanup")
    timeline.finish("first")

    setup, cleanup = trace.section_setup
    assert setup["before"] == "first"
    assert [action["method"] for action in setup["actions"]] == ["rest_exchanges", "create", "rest_exchanges"]
    assert [exchange["request"]["path"] for exchange in trace.case_exchanges["first"]] == ["/observation"]
    assert cleanup["after"] == "first"
    assert cleanup["actions"][0]["rest_exchanges"][0]["request"]["path"] == "/cleanup"
    with pytest.raises(ValueError, match="overlaps"):
        timeline.record_case(["duplicate"], marker)


def test_mutation_defaults_capture_keeps_rest_requests_and_cleanup() -> None:
    """Record each default-value create and the final record's deletion."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    next_id = iter(range(1, 7))

    def create(kind: str, data: dict, return_fields: list[str]) -> dict:
        """Return synthetic defaults while recording the corresponding REST call."""
        trace = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.get()
        assert trace is not None
        trace.record_request("create", {"entity_type": kind, "data": data})
        trace.record_rest_exchange({"request": {"path": "/create"}, "response": {}})
        return {"type": kind, "id": next(next_id), **dict.fromkeys(return_fields)}

    def delete(kind: str, entity_id: int) -> bool:
        """Record a synthetic cleanup call."""
        trace = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.get()
        assert trace is not None
        trace.record_request("delete", {"entity_type": kind, "entity_id": entity_id})
        trace.record_rest_exchange({"request": {"path": "/delete"}, "response": {}})
        return True

    with patch.object(client, "create", side_effect=create), patch.object(client, "delete", side_effect=delete):
        cases = capture_shotgun_queries.capture_mutation_defaults(
            client, {"entities": {"secondary_project": {"type": "Project", "id": 9}}}, [],
        )
    assert len(cases) == 6
    assert all(case.get("rest_exchanges") for case in cases)
    assert cases[-1]["teardown"][0]["rest_exchanges"][0]["request"]["path"] == "/delete"


def test_capture_token_grant_and_binary_body() -> None:
    """Capture token grants and binary uploads without storing secrets or file bytes."""
    token_response = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    token_response.status = 200
    token_response.headers = Message()
    token_response.headers["Content-Type"] = "application/json"
    captured = []
    marker = REST_EXCHANGE_RECORDER.set(captured.append)
    try:
        with patch("scripts.shotgun_rest_client.urlopen", return_value=token_response):
            client = RestShotgun("https://example.invalid", login="user", password="pw")
        error = HTTPError("https://example.invalid", 400, "failure", Message(), io.BytesIO(b"bad"))
        with patch("scripts.shotgun_rest_client.build_opener") as build:
            build.return_value.open.side_effect = error
            client.raw("PUT", "/upload", body=b"binary")
    finally:
        REST_EXCHANGE_RECORDER.reset(marker)
    assert captured[0]["request"]["body"] == [
        ["grant_type", "password"], ["username", "user"], ["password", "<private>"],
    ]
    assert captured[0]["response"]["body"] == {
        "access_token": "<token>", "refresh_token": "<token>",
    }
    assert captured[1]["request"]["body"] == {
        "bytes_sha256": "9a3a45d01531a20e89ac6ae10b0b0beb0492acd7216a368aa062d1a5fecaf9cd",
        "length": 6,
    }
    trace = capture_shotgun_queries.CaptureRequestTrace([])
    assert trace.normalize(captured[1])["request"]["body"] == captured[1]["request"]["body"]


def test_capture_redacts_signed_urls_in_exchanges() -> None:
    """Avoid persisting usable signed upload URLs in either side of an exchange."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    headers = Message()
    headers["Content-Type"] = "application/json"
    response = HTTPError(
        "https://example.invalid", 400, "failure", headers,
        io.BytesIO(b'{"url":"https://example.invalid/upload?Signature=secret&Expires=123&x=1"}'),
    )
    captured = []
    marker = REST_EXCHANGE_RECORDER.set(captured.append)
    try:
        with patch("scripts.shotgun_rest_client.build_opener") as build:
            build.return_value.open.side_effect = response
            client.raw("GET", "/upload?Signature=secret&x=1&expiration=2&Expires=3&AccessKeyId=4&x=5")
    finally:
        REST_EXCHANGE_RECORDER.reset(marker)
    assert captured[0]["request"]["query"] == [
        ("Signature", "<signature>"), ("x", "1"), ("expiration", "<expiration>"),
        ("Expires", "<expires>"), ("AccessKeyId", "<accesskeyid>"), ("x", "5"),
    ]
    assert "secret" not in repr(captured) and "123" not in repr(captured)


def test_rest_trace_normalizes_tokens_uuids_and_origins() -> None:
    """Keep live bearer tokens, dashed UUIDs, and site origins out of REST fixtures."""
    trace = capture_shotgun_queries.CaptureRequestTrace(
        ["https://example.invalid", "example.invalid", "synthetic-login"], rest=True,
        caller_values=["synthetic-login", "Synthetic Caller"],
    )
    value = {
        "link": "https://example.invalid/path/123e4567-e89b-12d3-a456-426614174000",
        "message": "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature",
        "refresh_token": "secret",
        "caller": "Synthetic Caller (synthetic-login)",
        "unrelated": "synthetic-login-extra",
    }
    assert trace.normalize(value) == {
        "link": "<origin>/path/<uuid>",
        "message": "Bearer <token>",
        "refresh_token": "<token>",
        "caller": "<caller> (<caller>)",
        "unrelated": "<caller>-extra",
    }


def test_rest_trace_normalizes_known_link_ids_and_response_timestamps() -> None:
    """Keep dynamic IDs and server timestamps stable without changing request values."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Asset", "id": 41}, "Asset")
    trace.remember_entity({"type": "Project", "id": 9}, "Project")
    trace.sequence = 1
    trace.record_rest_exchange({
        "request": {
            "path": "/api/v1.1/entity/assets/41",
            "query": [("filter[id]", "41,99"), ("other", "41")],
            "body": {"created_at": "2020-01-02T03:04:05Z"},
        },
        "response": {"body": {
            "type": "Asset", "id": 41, "links": {"self": "https://example.invalid/api/v1.1/entity/asset_items/41"},
            "created_at": "2026-01-02T03:04:05Z", "updated_at": "2026-01-02 03:04:05 +0000",
            "timestamp": "2026-01-02T03:04:05.123+00:00",
            "last_accessed_by_current_user": "2026-01-02T03:04:05Z",
            "nested": {"created_at": "2026-01-02 03:04:05 UTC"},
            "links_other": ["/entity/asset_items/41", "/entity/assets/99", "/projects/9/tasks"],
        }},
    })
    exchange = trace.exchanges_since(0)[0]
    assert exchange["request"] == {
        "path": "/api/v1.1/entity/assets/<Asset#0>",
        "query": [("filter[id]", "<Asset#0>,99"), ("other", "41")],
        "body": {"created_at": "2020-01-02T03:04:05Z"},
    }
    body = exchange["response"]["body"]
    assert body["links"]["self"] == "<origin>/api/v1.1/entity/asset_items/<Asset#0>"
    assert body["links_other"] == [
        "/entity/asset_items/<Asset#0>", "/entity/assets/99", "/projects/<Project#1>/tasks",
    ]
    assert body["created_at"] == "<datetime:iso>"
    assert body["updated_at"] == "<datetime:ruby>"
    assert body["timestamp"] == "<datetime:iso>"
    assert body["last_accessed_by_current_user"] == "<datetime:iso>"
    assert body["nested"]["created_at"] == "<datetime:ruby>"
    assert trace.normalize({"entity": "Asset", "record_id": 41}) == {
        "entity": "Asset", "record_id": "<Asset#0>",
    }
    assert trace.normalize("https://example.invalid/entity/assets?filter%5Bid%5D=41%2C99") == (
        "<origin>/entity/assets?filter%5Bid%5D=<Asset#0>%2C99"
    )
    assert trace.normalize({"decoded_claims": {"user": {"id": 17}, "iat": 123}}) == {
        "decoded_claims": "<claims:iat,user>",
    }


def test_rest_trace_normalizes_event_id_range_boundaries() -> None:
    """Make event-log range filters portable without changing unknown numeric IDs."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "EventLogEntry", "id": 41}, "EventLogEntry")
    request = {
        "path": "/api/v1.1/entity/event_log_entries/_search",
        "body": {"filters": [["id", "greater_than", 41], ["id", "less_than", 99],
                             ["id", "is_not", 41]]},
    }
    assert trace.normalize(request)["body"]["filters"] == [
        ["id", "greater_than", "<EventLogEntry#0>"],
        ["id", "less_than", 99],
        ["id", "is_not", "<EventLogEntry#0>"],
    ]


def test_rest_trace_normalizes_thumbnail_event_and_urls() -> None:
    """Keep uploaded thumbnail identities portable without rewriting unknown IDs."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Asset", "id": 41}, "Asset")
    trace.sequence = 1
    trace.record_rest_exchange({
        "request": {"path": "/api/v1.1/entity/event_log_entries/_search"},
        "response": {"body": {"data": [{
            "type": "EventLogEntry", "id": 99,
            "links": {"self": "/api/v1.1/entity/event_log_entries/99"},
            "attributes": {"meta": {"type": "attribute_change", "field_data_type": "image",
                                    "old_value": None, "new_value": 15}},
        }]}},
    })
    event = trace.exchanges_since(0)[0]["response"]["body"]["data"][0]
    thumbnail = event["attributes"]["meta"]["new_value"]
    assert thumbnail == "<Thumbnail#2>"
    assert trace.normalize("https://example.invalid/thumbnail/api_image/15?x=1") == (
        "<origin>/thumbnail/api_image/<Thumbnail#2>?x=1"
    )
    assert trace.normalize("/thumbnail/filmstrip/Asset/41?15=") == (
        "/thumbnail/filmstrip/Asset/<Asset#0>?<Thumbnail#2>="
    )
    assert trace.normalize("/thumbnail/filmstrip/Asset/77?18=") == "/thumbnail/filmstrip/Asset/77?18="


def test_rest_trace_normalizes_file_serving_attachment_ids() -> None:
    """Keep uploaded file links portable without replacing unknown IDs."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Attachment", "id": 41}, "Attachment")
    assert trace.normalize("https://example.invalid/file_serve/attachment/41") == (
        "<origin>/file_serve/attachment/<Attachment#0>"
    )
    assert trace.normalize("/file_serve/attachment/99") == "/file_serve/attachment/99"


def test_rest_trace_learns_embedded_url_attachment_identity() -> None:
    """Make typed web and local file field values portable without self links."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    body = {"data": {"attributes": {"file": {
        "type": "Attachment", "id": 41, "link_type": "web", "url": "https://example.invalid/test",
    }}}}
    trace.record_rest_exchange({"request": {}, "response": {"body": body}})
    normalized = trace.normalize(trace.rest_exchanges[-1][1]["response"]["body"])
    assert normalized["data"]["attributes"]["file"]["id"] == "<Attachment#0>"


def test_rest_cases_keep_normalized_untranslatable_mutation_request() -> None:
    """Keep local mutation failures replayable without retaining the source ID."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Asset", "id": 41}, "Asset")
    marker = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.set(trace)
    try:
        cases = CaptureCases()
        kwargs = {"entity_type": "Asset", "entity_id": 41, "data": {"tags": []}}
        trace.record_request("update", kwargs)
        cases.append({"method": "update", "kwargs": kwargs, "outcome": "error",
                      "error": {"type": "RestUntranslatable", "message": "not representable"}})
    finally:
        capture_shotgun_queries._ACTIVE_REQUEST_TRACE.reset(marker)
    assert cases[0]["request"]["kwargs"]["entity_id"] == "<Asset#0>"


def test_rest_trace_normalizes_typed_missing_record_faults() -> None:
    """Keep replayed missing-record faults portable without changing unknown IDs."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Asset", "id": 41}, "Asset")
    assert trace.normalize("Entity of type [Asset] with id=41 does not exist.") == (
        "Entity of type [Asset] with id=<Asset#0> does not exist."
    )
    assert trace.normalize("Entity of type [Asset] with id=99 does not exist.") == (
        "Entity of type [Asset] with id=99 does not exist."
    )
    assert trace.normalize("Revive failed for [Asset with id=41]: fault") == (
        "Revive failed for [Asset with id=<Asset#0>]: fault"
    )
    assert trace.normalize("Revive failed for [Asset with id=99]: fault") == (
        "Revive failed for [Asset with id=99]: fault"
    )


def test_rest_trace_normalizes_typed_ruby_fault_references() -> None:
    """Replace only known IDs in echoed typed Ruby hashes, regardless of key order."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Asset", "id": 41}, "Asset")
    text = 'Value: {"values" => [{"type" => "Asset", "id" => 41}, {"id" => 41, "type" => "Shot"}]}'
    assert trace.normalize(text) == (
        'Value: {"values" => [{"type" => "Asset", "id" => <Asset#0>}, {"id" => 41, "type" => "Shot"}]}'
    )
    assert trace.normalize('{"id" => 41,\n "type" => "Asset"}') == (
        '{"id" => <Asset#0>,\n "type" => "Asset"}'
    )
    assert trace.normalize('{"type" => "Asset", "id" => "0041"}') == (
        '{"type" => "Asset", "id" => "<string:<Asset#0>:2>"}'
    )
    assert trace.normalize('{"type" => "Asset", "id" => "99"}') == (
        '{"type" => "Asset", "id" => "99"}'
    )
    assert trace.normalize('{"type" => "Asset", "id" => 99}') == '{"type" => "Asset", "id" => 99}'


def test_rest_trace_preserves_known_caller_link_for_request_replay() -> None:
    """Keep the caller's typed link while redacting the actual ID and display name."""
    trace = capture_shotgun_queries.CaptureRequestTrace(
        [], rest=True, caller_id=17, caller_values=["Synthetic Caller"],
    )
    assert trace.normalize({"created_by": {"type": "HumanUser", "id": 17, "name": "Synthetic Caller"}}) == {
        "created_by": {"type": "HumanUser", "id": "<caller_id>", "name": "<caller>"},
    }
    link = {"created_by": {"type": "HumanUser", "id": "<caller_id>", "name": "<caller>"}}
    assert trace.normalize(link) == link
    assert trace.normalize({"created_by": {"type": "HumanUser", "id": 18, "name": "Other"}}) == {
        "created_by": "<caller>",
    }


def test_rest_trace_normalizes_generated_entity_names() -> None:
    """Keep generated entity display names tied to their own record IDs."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Booking", "id": 41}, "Booking")
    trace.remember_entity({"type": "PublishedFileType", "id": 42}, "PublishedFileType")
    assert trace.normalize("Booking 41") == "Booking <Booking#0>"
    assert trace.normalize("New Published File Type 42") == "New Published File Type <PublishedFileType#1>"
    assert trace.normalize("Booking 42") == "Booking 42"
    assert trace.normalize("custom Booking 41") == "custom Booking 41"
    trace.remember_entity({"type": "Task", "id": 43}, "Task")
    assert trace.normalize("Task 43 dependent on Task 44") == "Task <Task#2> dependent on Task 44"
    trace.remember_entity({"type": "Asset", "id": 45}, "Asset")
    assert trace.normalize("New Asset 45") == "New Asset <Asset#3>"
    trace.remember_entity({"type": "PageSetting", "id": 44}, "PageSetting")
    assert trace.normalize("PageSetting_44") == "PageSetting_<PageSetting#4>"
    assert trace.normalize("PageSetting_45") == "PageSetting_45"


def test_rest_trace_keeps_distinct_synthetic_unique_values() -> None:
    """Keep distinct generated logins and status codes independently replayable."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_synthetic_value("a" * 32, "uuid")
    trace.remember_synthetic_value("b" * 32, "uuid")
    trace.remember_synthetic_value("123abc", "code")
    assert trace.normalize({
        "login": f"fake-sg-{'a' * 32}", "email": f"{'b' * 32}@example.com", "code": "123abc",
    }) == {"login": "fake-sg-<uuid:0>", "email": "<uuid:1>@example.com", "code": "<code:0>"}
    assert trace.normalize("123abcd") == "123abcd"


def test_rest_trace_normalizes_activity_ids_and_boundaries() -> None:
    """Keep generated stream IDs and typed metadata replayable across captures."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Note", "id": 31}, "Note")
    trace.record_request("activity_stream_read", {})
    trace.record_rest_exchange({
        "request": {"path": "/api/v1.1/entity/assets/1/activity_stream", "query": []},
        "response": {"body": {"data": {
            "entity_type": "Note", "entity_id": 31, "latest_update_id": 51,
            "earliest_update_id": 51, "updates": [{
                "id": 51, "update_type": "note", "meta": {
                    "type": "Other", "entity_type": "Note", "entity_id": 31, "original_event_log_entry_id": 70,
                },
            }],
        }}},
    })
    data = trace.exchanges_since(0)[0]["response"]["body"]["data"]
    assert data["entity_id"] == "<Note#0>"
    assert data["updates"][0]["meta"]["entity_id"] == "<Note#0>"
    assert data["updates"][0]["id"] == data["latest_update_id"] == data["earliest_update_id"]
    assert data["updates"][0]["meta"]["original_event_log_entry_id"].startswith("<EventLogEntry#")
    assert trace.normalize({"query": [("min_id", "51"), ("max_id", "51")]})["query"] == [
        ("min_id", data["latest_update_id"]), ("max_id", data["latest_update_id"]),
    ]
    assert trace.normalize({"min_id": 51})["min_id"] == data["latest_update_id"]
    assert trace.normalize("/api/v1.1/entity/assets/1/activity_stream?max_id=51&min_id=999") == (
        f"/api/v1.1/entity/assets/1/activity_stream?max_id={data['latest_update_id']}&min_id=999"
    )
    assert trace.normalize("/other?max_id=51") == "/other?max_id=51"
    trace.record_request("activity_stream_read", {})
    trace.record_rest_exchange({
        "request": {"path": "/api/v1.1/entity/assets/1/activity_stream"},
        "response": {"body": {"data": {"latest_update_id": 100, "earliest_update_id": 0, "updates": []}}},
    })
    empty = trace.exchanges_since(1)[0]["response"]["body"]["data"]
    assert empty["latest_update_id"].startswith("<ActivityUpdate#")
    assert empty["earliest_update_id"] == 0


def test_export_csv_ids_keep_formatting_and_other_numeric_columns() -> None:
    """Normalize only typed Id cells, preserving quoted newlines and numeric data."""
    text = '\ufeff"Name","Id","Cut In",\r\n"line\n""quoted""","42","42",\r\n"other","43","7",\r\n'
    assert capture_shotgun_queries.normalize_export_csv_ids(text, "Shot", {("Shot", 42): "<Shot#1>"}) == (
        '\ufeff"Name","Id","Cut In",\r\n"line\n""quoted""","<Shot#1>","42",\r\n"other","43","7",\r\n'
    )
    with pytest.raises(ValueError, match="Unterminated"):
        capture_shotgun_queries.normalize_export_csv_ids('"Id"\n"42', "Shot", {})


def test_rest_trace_normalizes_reused_upload_timestamp() -> None:
    """Replace server-generated upload timestamps when clients send them back."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.record_request("raw", {})
    trace.record_rest_exchange({
        "request": {"method": "GET", "path": "/api/v1.1/entity/assets/1/image/_upload"},
        "response": {"body": {"data": {"timestamp": "2026-01-02T03:04:05Z"}}},
    })
    trace.record_request("raw", {})
    trace.record_rest_exchange({
        "request": {"method": "POST", "path": "/api/v1.1/entity/assets/1/image/_upload",
                    "body": {"upload_info": {"timestamp": "2026-01-02T03:04:05Z"},
                             "user_value": "2020-01-02T03:04:05Z"}},
        "response": {"body": {}},
    })
    assert trace.exchanges_since(0)[0]["response"]["body"]["data"]["timestamp"] == "<datetime:iso>"
    body = trace.exchanges_since(1)[0]["request"]["body"]
    assert body["upload_info"]["timestamp"] == "<datetime:iso>"
    assert body["user_value"] == "2020-01-02T03:04:05Z"


def test_rest_trace_normalizes_navigation_paths_and_prefixes() -> None:
    """Keep nested hierarchy references and synthetic names portable."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.synthetic_prefixes.add("fsgnavabc")
    trace.remember_entity({"type": "Project", "id": 10}, "Project")
    trace.remember_entity({"type": "Sequence", "id": 11}, "Sequence")
    assert trace.normalize("Unexpected result looking for project: 10: 0 found.") == (
        "Unexpected result looking for project: <Project#0>: 0 found."
    )
    assert trace.normalize("Unexpected result looking for project: 99: 0 found.") == (
        "Unexpected result looking for project: 99: 0 found."
    )
    trace.remember_entity({"type": "Shot", "id": 12}, "Shot")
    assert trace.normalize("/Project/10/Shot/sg_sequence/Sequence/11/id/12") == (
        "/Project/<Project#0>/Shot/sg_sequence/Sequence/<Sequence#1>/id/<Shot#2>"
    )
    assert trace.normalize("/Project/10/Asset/id/999") == "/Project/<Project#0>/Asset/id/999"
    assert trace.normalize("fsgnavabc sample") == "<prefix> sample"
    assert trace.normalize("FSGNAVABC sample") == "<prefix:upper> sample"
    trace.remember_entity({"type": "Task", "id": 13}, "Task")
    assert trace.normalize("Scheduling failed. Task: 13.") == "Scheduling failed. Task: <Task#3>."
    assert trace.normalize("Scheduling failed. Task: 99.") == "Scheduling failed. Task: 99."
    trace.remember_entity({"type": "Note", "id": 14}, "Note")
    assert trace.normalize("Note: 14 not found") == "Note: <Note#4> not found"
    assert trace.normalize("Note: 99 not found") == "Note: 99 not found"


def test_rest_trace_normalizes_structured_id_filter_operands() -> None:
    """Keep IDs in web export specifications tied to their entity type."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Project", "id": 10}, "Project")
    spec = {"type": "Project", "filters": {"conditions": [
        {"path": "id", "relation": "is", "values": [10]},
        {"path": "name", "relation": "is", "values": [10]},
    ]}}
    conditions = trace.normalize(spec)["filters"]["conditions"]
    assert conditions[0]["values"] == ["<Project#0>"]
    assert conditions[1]["values"] == [10]


def test_rest_trace_preserves_invalid_id_types() -> None:
    """Keep boolean and decimal-string IDs distinct from integer entity IDs."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.remember_entity({"type": "Shot", "id": 1}, "Shot")
    assert trace.normalize({"type": "Shot", "id": True})["id"] is True
    assert trace.normalize({"entity_type": "Shot", "entity_id": "001"})["entity_id"] == "<string:<Shot#0>:2>"
    assert trace.normalize(["id", "is", True], "Shot") == ["id", "is", True]
    assert trace.normalize(["id", "in", [True, 1]], "Shot") == ["id", "in", [True, "<Shot#0>"]]
    trace.remember_entity({"type": "Project", "id": 2}, "Project")
    assert trace.normalize({"project_id": "02"})["project_id"] == "<string:<Project#1>:1>"
    assert trace.normalize({"project_id": True})["project_id"] is True


def test_raw_recorder_disambiguates_typed_caller_id() -> None:
    """Keep the caller identifiable when another entity type shares its numeric ID."""
    client = MagicMock(spec=Shotgun)
    client.config = MagicMock(user_login=None)
    recorder = capture_shotgun_queries.RawRpcRecorder(client, "synthetic")
    recorder.caller = {"type": "HumanUser", "id": 5}
    recorder.remember({"type": "Project", "id": 5})
    assert recorder.normalize({"entity_type": "HumanUser", "entity_id": 5})["entity_id"] == "<caller>"
    assert recorder.normalize({"entity_type": "Project", "entity_id": 5})["entity_id"] == "<Project#0>"


@pytest.mark.parametrize("recorder_type", ["note", "raw"])
def test_recorders_distinguish_untranslatable_calls(recorder_type: str) -> None:
    """Keep adapter-only failures distinct from faults returned by the server."""
    client = MagicMock(spec=Shotgun)
    client.config = MagicMock(user_login=None)
    if recorder_type == "note":
        recorder = capture_shotgun_queries.NoteMutationRecorder(client)
    else:
        recorder = capture_shotgun_queries.RawRpcRecorder(client, "synthetic")

    def untranslatable() -> None:
        """Raise an adapter error without contacting a server."""
        raise RestUntranslatable("not representable")

    def server_fault() -> None:
        """Raise an ordinary server fault for comparison."""
        raise Fault("server fault")

    recorder.run("adapter", untranslatable)
    recorder.run("server", server_fault)
    assert recorder.steps[0]["fault_type"] == "RestUntranslatable"
    assert "fault_type" not in recorder.steps[1]


def test_rest_trace_learns_implicit_entities_from_response_links() -> None:
    """Normalize IDs discovered only in REST response records and later requests."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.record_request("find", {})
    trace.record_rest_exchange({
        "request": {"path": "/api/v1.1/entity/assets"},
        "response": {"body": {"data": [{
            "type": "Attachment", "id": 42,
            "links": {"self": "/api/v1.1/entity/attachments/42"},
        }]}},
    })
    body = trace.exchanges_since(0)[0]["response"]["body"]["data"][0]
    assert body["id"] == "<Attachment#0>"
    assert body["links"]["self"] == "/api/v1.1/entity/attachments/<Attachment#0>"
    assert trace.normalize("/api/v1.1/entity/attachments/42") == (
        "/api/v1.1/entity/attachments/<Attachment#0>"
    )


def test_short_rest_text_search_excludes_unrelated_site_records() -> None:
    """Keep global short-search matches and follow-up IDs out of recorded data."""
    token_response = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token_response):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    exchanges = []

    def search(method: str, path: str, **kwargs: Any) -> dict:
        """Return synthetic and unrelated raw search matches."""
        recorder = REST_EXCHANGE_RECORDER.get()
        assert recorder is not None
        data = [
            {"type": "Shot", "id": 1, "attributes": {"name": "synthetic"}},
            {"type": "Shot", "id": 99, "attributes": {"name": "unrelated site record"}},
        ]
        recorder({
            "request": {"path": "/api/v1.1/entity/_text_search", "body": kwargs["json_body"]},
            "response": {"body": {"data": data}},
        })
        return {"data": data}

    recording = REST_EXCHANGE_RECORDER.set(exchanges.append)
    captured_matches: list[dict] = []
    try:
        with patch.object(client, "_rest_json", side_effect=search), \
                patch.object(client, "find", return_value=[{"type": "Shot", "id": 1, "project": None}]) as find:
            result = capture_shotgun_queries.scoped_short_rest_text_search(client, {("Shot", 1)}, captured_matches)
    finally:
        REST_EXCHANGE_RECORDER.reset(recording)
    assert result["matches"][0]["id"] == 1
    find.assert_called_once_with("Shot", [["id", "in", [1]]], ["project", "image"])
    assert exchanges[0]["response"]["body"] == "<site-data>"
    assert captured_matches == [{"type": "Shot", "id": 1, "attributes": {"name": "synthetic"}}]
    assert "unrelated site record" not in repr((result, exchanges, captured_matches))
    with patch.object(client, "_text_search", return_value={"terms": ["ab"], "matches": []}):
        with pytest.raises(RuntimeError, match="did not return its synthetic records"):
            capture_shotgun_queries.scoped_short_rest_text_search(client, {("Shot", 1)}, [])


def test_rest_trace_normalizes_caller_and_project_ids_in_urls() -> None:
    """Hide the caller and synthetic project IDs in request bodies and signed links."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True, caller_id=17)
    trace.remember_entity({"type": "Project", "id": 9}, "Project")
    assert trace.normalize({
        "path": "/entity/projects/9/_upload?user_id=17&project_id=9",
        "query": [("user_id", "17"), ("project_id", "9")],
        "body": {"user_id": 17, "project_id": 9},
    }) == {
        "path": "/entity/projects/<Project#0>/_upload?user_id=<caller_id>&project_id=<Project#0>",
        "query": [("user_id", "<caller_id>"), ("project_id", "<Project#0>")],
        "body": {"user_id": "<caller_id>", "project_id": "<Project#0>"},
    }
    trace.remember_entity({"type": "Page", "id": 11}, "Page")
    assert trace.normalize("/exports/page/11.csv: Page id=11") == (
        "/exports/page/<Page#1>.csv: Page id=<Page#1>"
    )


def test_rest_protocol_capture_rejects_unscoped_records() -> None:
    """Abort before recording protocol responses if the asset filter is not isolated."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), b'{"data":[{"id":999}]}')
    with (
        patch.object(client, "create", side_effect=[
            {"type": "Project", "id": 1}, {"type": "Asset", "id": 2}, {"type": "Asset", "id": 3},
        ]),
        patch.object(client, "raw", return_value=response) as raw,
        patch.object(client, "delete") as delete,
    ):
        with pytest.raises(RuntimeError, match="did not isolate"):
            capture_shotgun_queries.capture_rest_protocol(client, [])
    assert raw.call_count == 1
    assert delete.call_count == 3


def test_rest_protocol_content_type_probes_use_valid_payloads() -> None:
    """Reach media-type validation rather than failing on missing request parameters."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    scoped = RestResponse(200, Message(), b'{"data":[{"id":2},{"id":3}]}')
    failure = RestResponse(415, Message(), b'{}')
    with (
        patch.object(client, "create", side_effect=[
            {"type": "Project", "id": 1}, {"type": "Asset", "id": 2}, {"type": "Asset", "id": 3},
        ]),
        patch.object(client, "raw", side_effect=itertools.chain([scoped], itertools.repeat(failure))) as raw,
        patch.object(client, "delete"),
    ):
        cases = capture_shotgun_queries.capture_rest_protocol(client, [])
    requests = [call for call in raw.call_args_list if call.args[:2] == ("POST", "/entity/assets/_search")]
    assert any(call.kwargs.get("json_body") == {"filters": [["id", "is", 2]]} for call in requests)
    assert any(json.loads(call.kwargs.get("body", b"null")) == {"filters": [["id", "is", 2]]}
               for call in requests)
    assert any(call.kwargs.get("json_body") == {"filters": [["id", "is", 2]]}
               and call.kwargs.get("authenticated") is False for call in requests)
    assert {"accept_api3_hash", "unknown_accept_api3_hash"}.issubset(
        {case["label"] for case in cases},
    )
    setup = cases[0]["setup"]
    assert [step["kwargs"]["entity_type"] for step in setup] == ["Project", "Asset", "Asset"]
    project = setup[0]["result"]
    assert project["id"].startswith("<Project#")
    assert all(step["kwargs"]["data"]["project"] == project for step in setup[1:])
    assert len({step["result"]["id"] for step in setup}) == 3


def test_rest_records_capture_rejects_unscoped_list() -> None:
    """Do not save a record-list response containing an unrelated asset."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), b'{"data":[{"id":999}]}')
    with (
        patch.object(client, "create", side_effect=[
            {"type": "Project", "id": 1}, {"type": "Asset", "id": 2},
        ]),
        patch.object(client, "raw", return_value=response),
        patch.object(client, "delete") as delete,
    ):
        with pytest.raises(RuntimeError, match="escaped its synthetic Asset scope"):
            capture_shotgun_queries.capture_rest_records(client, [])
    assert delete.call_count == 2


def test_rest_records_capture_records_interleaved_upload_setup() -> None:
    """Make record and attachment setup available before their dependent cases."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    next_id = iter((3, 5))

    def raw(method: str, path: str, **kwargs: object) -> RestResponse:
        """Return synthetic success responses for the record capture workflow."""
        body = kwargs.get("json_body")
        status = 200
        data: object = {}
        if method == "GET" and path == "/entity/assets":
            query = kwargs.get("query") or []
            data = [] if any(pair[0] == "filter[code]" for pair in query) else [{"id": 2}]
        elif method == "POST" and path == "/entity/assets" and isinstance(body, dict):
            status, data = 201, {"type": "Asset", "id": next(next_id)}
        elif method == "POST" and path == "/entity/_batch" and isinstance(body, dict):
            requests = body["requests"]
            if len(requests) == 1 and requests[0]["request_type"] == "create":
                data = [{"data": {"type": "Asset", "id": 6}}]
        return RestResponse(status, Message(), json.dumps({"data": data}).encode())

    with (
        patch.object(client, "create", side_effect=[
            {"type": "Project", "id": 1}, {"type": "Asset", "id": 2},
        ]),
        patch.object(client, "raw", side_effect=raw),
        patch.object(client, "upload", return_value=4),
        patch.object(client, "delete"),
    ):
        cases = capture_shotgun_queries.capture_rest_records(client, [])
    project, asset = (step["result"] for step in cases[0]["setup"])
    assert cases[0]["setup"][1]["kwargs"]["data"]["project"] == project
    upload = next(case for case in cases if case["label"] == "file_default")["setup"][0]
    assert upload["kwargs"]["entity_id"] == asset["id"]
    assert upload["result"]["id"].startswith("<Attachment#")
    assert upload["file"] == {"name": "synthetic.txt", "bytes": b"synthetic REST record attachment"}


def test_rest_upload_capture_requires_signed_parameters() -> None:
    """Do not treat an unsigned upload URL as a signature-expiry test."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), b'{"data":{},"links":{"upload":"/api/v1/upload"}}')
    with (
        patch.object(client, "create", side_effect=[
            {"type": "Project", "id": 1}, {"type": "Asset", "id": 2},
        ]),
        patch.object(client, "raw", return_value=response),
        patch.object(client, "find", return_value=[]),
        patch.object(client, "delete") as delete,
    ):
        with pytest.raises(RuntimeError, match="missing signature"):
            capture_shotgun_queries.capture_rest_uploads(client, [])
    assert delete.call_count == 2


def test_rest_upload_capture_keeps_replay_setup_and_payloads() -> None:
    """Keep the synthetic setup and bytes needed to replay signed transfers."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")

    def raw(method: str, path: str, **kwargs: object) -> RestResponse:
        """Return synthetic upload URLs and completion results."""
        body = {"data": {}}
        if method == "GET":
            body["links"] = {"upload": "https://example.invalid/upload?signature=s&expiration=2"}
        return RestResponse(200, Message(), json.dumps(body).encode())

    with (
        patch.object(client, "create", side_effect=[
            {"type": "Project", "id": 1}, {"type": "Asset", "id": 2},
        ]),
        patch.object(client, "raw", side_effect=raw),
        patch.object(client, "find", return_value=[]),
        patch.object(client, "delete"),
    ):
        cases = capture_shotgun_queries.capture_rest_uploads(client, [])
    project, asset = (step["result"] for step in cases[0]["setup"])
    assert cases[0]["setup"][1]["kwargs"]["data"]["project"] == project
    assert asset["id"].startswith("<Asset#")
    bodies = {case["label"]: case["body_bytes"] for case in cases if "body_bytes" in case}
    assert bodies["attachment/transfer"] == bodies["bad_signature"] == bodies["expired"]
    assert bodies["default/transfer"] == bodies["attachment/transfer"]
    assert bodies["multipart"] == b"--synthetic--\r\n"
    assert bodies["image/transfer"] == bodies["filmstrip/transfer"]
    bindings = {case["label"]: case["upload_binding"] for case in cases if "upload_binding" in case}
    assert bindings["bad_signature"] == {"query_overrides": {"signature": "fake_sg_invalid"}}
    assert bindings["expired"] == {"query_overrides": {"expiration": "1"}}
    assert bindings["attachment/start"] == {"capture": "start"}
    assert bindings["attachment/transfer"] == {"capture": "transfer"}
    assert bindings["attachment/complete"] == {"apply_upload_info": True}
    assert {
        "default/start", "default/complete", "default/multipart", "default/multipart_abort",
        "attachment/multipart", "attachment/multipart_abort",
    }.issubset({case["label"] for case in cases})


def test_rest_site_capture_rejects_unexpected_preferences() -> None:
    """Avoid recording source preferences if an unknown-name filter is ignored."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), b'{"data":{"unexpected":"value"}}')
    info = RestResponse(200, Message(), b'{"data":{"api_version":"1.1"}}')
    spec = RestResponse(200, Message(), b'{"paths":{}}')
    setup = MagicMock(spec=Shotgun)
    setup.find.return_value = []
    with (
        patch.object(client, "create", side_effect=[
            {"type": "Project", "id": 1}, {"type": "HumanUser", "id": 2},
            {"type": "Page", "id": 3},
        ]),
        patch.object(capture_shotgun_queries, "redacted_rest_raw", side_effect=[info, spec, response]),
        patch.object(client, "raw", return_value=response),
        patch.object(client, "delete") as delete,
    ):
        with pytest.raises(RuntimeError, match="returned site data"):
            capture_shotgun_queries.capture_rest_site(client, [], setup_client=setup)
    assert delete.call_count == 3


@pytest.mark.parametrize("fail_update", [False, True])
def test_rest_schema_capture_retires_disposable_field(fail_update: bool) -> None:
    """Clean up the synthetic field after successful or failed schema captures."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    success = RestResponse(200, Message(), b'{"data":{}}')
    created = RestResponse(
        201, Message(), b'{"links":{"self":"/schema/assets/fields/sg_synthetic_rest_schema_fsg123456789abc"}}',
    )
    failure = RestResponse(400, Message(), b'{"errors":[{"title":"synthetic failure"}]}')
    responses = [success, success, created, success, failure if fail_update else success]
    if not fail_update:
        responses.extend([success, success])
    with (
        patch.object(client, "raw", side_effect=responses),
        patch.object(client, "schema_field_delete", return_value=True) as cleanup,
        patch("scripts.capture_shotgun_queries.uuid4", return_value=MagicMock(hex="123456789abc00000000000000000000")),
    ):
        if fail_update:
            with pytest.raises(Fault, match="synthetic failure"):
                capture_shotgun_queries.capture_rest_schema(client, [])
        else:
            cases = capture_shotgun_queries.capture_rest_schema(client, [])
            assert [case["label"] for case in cases] == [
                "entity", "fields", "create", "read", "update", "delete", "revive",
            ]
            assert cases[2]["schema_binding"] == {
                "entity_type": "Asset", "name_prefix": "sg_synthetic_rest_schema_fsg",
            }
    cleanup.assert_called_once_with("Asset", "sg_synthetic_rest_schema_fsg123456789abc")


def test_rest_schema_capture_refuses_unrelated_cleanup_target() -> None:
    """Never retire an unrelated field if the create response names it."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    success = RestResponse(200, Message(), b'{"data":{}}')
    created = RestResponse(201, Message(), b'{"links":{"self":"/schema/assets/fields/sg_existing"}}')
    with (
        patch.object(client, "raw", side_effect=[success, success, created]),
        patch.object(client, "schema_field_delete") as cleanup,
    ):
        with pytest.raises(RuntimeError, match="expected synthetic name"):
            capture_shotgun_queries.capture_rest_schema(client, [])
    cleanup.assert_not_called()


def test_rest_site_capture_records_retired_page_setup() -> None:
    """Recreate the synthetic site entities and retire the Page before replay."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), b'{"data":{}}')
    info = RestResponse(200, Message(), b'{"data":{"api_version":"1.1"}}')
    spec = RestResponse(200, Message(), b'{"paths":{}}')
    setup = MagicMock(spec=Shotgun)
    setup.find.return_value = []
    with (
        patch.object(client, "create", side_effect=[
            {"type": "Project", "id": 1}, {"type": "HumanUser", "id": 2},
            {"type": "Page", "id": 3},
        ]),
        patch.object(capture_shotgun_queries, "redacted_rest_raw", side_effect=[info, spec, response, response]),
        patch.object(client, "raw", return_value=response),
        patch.object(client, "delete", return_value=True),
    ):
        cases = capture_shotgun_queries.capture_rest_site(client, [], setup_client=setup)
    steps = cases[0]["setup"]
    assert [step["method"] for step in steps] == ["create", "create", "create", "delete"]
    assert steps[2]["kwargs"]["data"]["project"] == steps[0]["result"]
    assert steps[3]["kwargs"]["entity_id"] == steps[2]["result"]["id"]
    assert steps[3]["result"] is True
    rule_cleanup = cases[-1]["teardown"][0]
    assert rule_cleanup["method"] == "retire_calendar_rules"
    assert rule_cleanup["kwargs"]["owner"] == steps[0]["result"]


def test_entity_metadata_probe_discards_response_body() -> None:
    """Keep source records and schema values out of the persisted HTTP exchanges."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    response = RestResponse(200, Message(), b'{"data":{"private":"site data"}}')
    captured = []

    def raw(*args: object, **kwargs: object) -> RestResponse:
        """Simulate a raw exchange carrying a private schema body."""
        recorder = REST_EXCHANGE_RECORDER.get()
        assert recorder is not None
        recorder({"request": {"method": "GET"}, "response": {"status": 200, "body": {"private": "site data"}}})
        return response

    marker = REST_EXCHANGE_RECORDER.set(captured.append)
    try:
        with patch.object(client, "raw", side_effect=raw):
            assert capture_shotgun_queries.redacted_rest_raw(client, "GET", "/schema") is response
    finally:
        REST_EXCHANGE_RECORDER.reset(marker)
    assert captured == [{"request": {"method": "GET"}, "response": {"status": 200, "body": "<site-data>"}}]


def test_internal_create_schema_lookup_discards_recorded_body() -> None:
    """Keep source schema details out of implicit create metadata exchanges."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    headers = Message()
    headers["Content-Type"] = "application/json"
    response = HTTPError("https://example.invalid", 200, "ok", headers,
                         io.BytesIO(b'{"data":{"private_field":{"description":"site data"}}}'))
    captured = []
    marker = REST_EXCHANGE_RECORDER.set(captured.append)
    try:
        with patch("scripts.shotgun_rest_client.build_opener") as build:
            build.return_value.open.side_effect = response
            assert "private_field" in client._fields_for_type("Asset")
    finally:
        REST_EXCHANGE_RECORDER.reset(marker)
    assert captured[0]["response"]["body"] == "<site-data>"
    assert "private_field" not in repr(captured)


def test_saved_filter_rest_capture_uses_rpc_setup_for_later_faults() -> None:
    """Keep every REST mutation case even when REST rejects SavedFilter creation."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.return_value = {"type": "SavedFilter", "id": 12}
    setup.delete.return_value = True
    recorder = capture_shotgun_queries.NoteMutationRecorder(client)
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    token = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.set(trace)
    try:
        with (
            patch.object(client, "create", side_effect=Fault("Action not allowed")),
            patch.object(client, "update", side_effect=Fault("Action not allowed")),
            patch.object(client, "delete", side_effect=Fault("Action not allowed")),
            patch.object(client, "revive", side_effect=Fault("Action not allowed")),
        ):
            capture_shotgun_queries.capture_saved_filter_mutations(recorder, setup)
    finally:
        capture_shotgun_queries._ACTIVE_REQUEST_TRACE.reset(token)
    assert [step["label"] for step in recorder.steps] == [
        "saved_filter", "saved_filter_blank", "saved_filter_delete", "saved_filter_delete_again",
        "saved_filter_update_retired", "saved_filter_revive",
    ]
    assert all(step["outcome"] == "error" for step in recorder.steps)
    setup.delete.assert_called_once_with("SavedFilter", 12)
    created = recorder.steps[1]["setup"][0]
    retired = recorder.steps[3]["setup"][0]
    assert created["method"] == "create"
    assert retired["method"] == "delete"
    assert retired["kwargs"]["entity_id"] == created["result"]["id"]


def test_custom_entity_capture_restores_preference_on_failure() -> None:
    """Restore the original site flag even when a custom-entity lookup fails."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.get_session_token.return_value = "session"
    setup.find.side_effect = RuntimeError("synthetic lookup failure")
    initial = {
        "use_custom_entity01s": {"value": "no"},
        "use_custom_non_project_entity01s": {"value": "no"},
    }
    enabled = {**initial, "use_custom_entity01s": {"value": "yes"}}
    responses = [
        TokenResponse(json.dumps({"prefs": initial}).encode()), TokenResponse(b"{}"),
        TokenResponse(json.dumps({"prefs": enabled}).encode()), TokenResponse(b"{}"),
        TokenResponse(json.dumps({"prefs": initial}).encode()),
    ]
    with (
        patch.object(client, "create", return_value={"type": "Project", "id": 1}),
        patch.object(client, "delete") as delete,
        patch("scripts.capture_shotgun_queries.urlopen", side_effect=responses) as web,
    ):
        with pytest.raises(RuntimeError, match="synthetic lookup failure"):
            capture_shotgun_queries.capture_rest_custom_entity_paths(client, [], setup_client=setup)
    posts = [parse_qs(call.args[0].data.decode()) for call in web.call_args_list if call.args[0].data]
    assert [post["use_custom_entity01s"] for post in posts] == [["yes"], ["no"]]
    delete.assert_called_once_with("Project", 1)


def test_custom_entity_capture_records_setup_and_restoration() -> None:
    """Describe custom-type creation and preference restoration around each group."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.get_session_token.return_value = "session-secret"
    setup.find.return_value = []
    setup.create.side_effect = [
        {"type": "CustomEntity01", "id": 2},
        {"type": "CustomNonProjectEntity01", "id": 3},
    ]
    setup.delete.return_value = True
    preferences = {
        "use_custom_entity01s": {"value": "no"},
        "use_custom_non_project_entity01s": {"value": "no"},
    }

    def send(request: Request, **kwargs: object) -> TokenResponse:
        """Simulate site preference reads and writes for both custom types."""
        if request.data:
            data = parse_qs(request.data.decode())
            for name in preferences:
                if name in data:
                    preferences[name]["value"] = data[name][0]
            return TokenResponse(b"{}")
        return TokenResponse(json.dumps({"prefs": preferences}).encode())

    with (
        patch.object(client, "create", return_value={"type": "Project", "id": 1}),
        patch.object(client, "delete"),
        patch.object(client, "raw", return_value=RestResponse(200, Message(), b"{}")),
        patch("scripts.capture_shotgun_queries.urlopen", side_effect=send),
    ):
        cases = capture_shotgun_queries.capture_rest_custom_entity_paths(client, [], setup_client=setup)
    assert len(cases) == 14
    project = cases[0]["setup"][0]["result"]
    assert cases[0]["setup"][2]["kwargs"]["data"]["project"] == project
    assert cases[0]["setup"][3]["kwargs"]["entity_id"] == cases[0]["setup"][2]["result"]["id"]
    assert cases[7]["setup"][0]["kwargs"]["name"] == "use_custom_non_project_entity01s"
    assert cases[7]["setup"][2]["kwargs"]["entity_id"] == cases[7]["setup"][1]["result"]["id"]
    assert cases[6]["teardown"][0]["kwargs"]["value"] == "no"
    assert cases[13]["teardown"][0]["kwargs"]["value"] == "no"
    assert all(value["value"] == "no" for value in preferences.values())


def test_rest_auth_capture_keeps_only_claim_shapes_and_retires_once() -> None:
    """Capture claim structure without token contents and avoid a second user retirement."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.return_value = {"type": "HumanUser", "id": 2}
    setup.get_session_token.return_value = "session-secret"
    setup.delete.return_value = True
    jwt = "header.eyJ1c2VyIjp7ImlkIjoyLCJ0eXBlIjoiSHVtYW5Vc2VyIn0sImlhdCI6MX0.signature"
    response = RestResponse(200, Message(), json.dumps({
        "access_token": jwt, "refresh_token": jwt,
    }).encode())
    with patch.object(client, "raw", return_value=response):
        cases = capture_shotgun_queries.capture_rest_auth(client, ["pw"], setup_client=setup)
    assert cases[0]["access_claims"] == {
        "claims": "<claims:iat,user>", "shape": {"iat": "int", "user": {"id": "int", "type": "str"}},
    }
    assert jwt not in repr(cases)
    assert "session-secret" not in repr(cases)
    user, session = cases[0]["setup"]
    assert user["result"]["id"].startswith("<HumanUser#")
    assert user["bindings"] == {"login": "<sudo_login>"}
    assert session == {"method": "get_session_token", "kwargs": {}, "result": "<session_token>"}
    retired = next(case for case in cases if case["label"] == "sudo_retired")
    assert retired["setup"][0]["kwargs"]["entity_id"] == user["result"]["id"]
    assert next(case for case in cases if case["label"] == "session_token")["bindings"] == {
        "form": {"session_token": "<session_token>"},
    }
    by_label = {case["label"]: case for case in cases}
    assert by_label["password"]["bindings"]["form"] == {"username": "<login>", "password": "<password>"}
    assert by_label["refresh"]["bindings"] == {
        "form": {"refresh_token": "<client_refresh_token>"},
        "response": {"refresh_token": "<rotated_refresh_token>"},
    }
    assert by_label["refresh_rotation"]["bindings"]["form"] == {"refresh_token": "<rotated_refresh_token>"}
    assert by_label["sudo_valid"]["bindings"]["form"]["scope"] == "sudo_as_login:<sudo_login>"
    assert by_label["bad_script"]["bindings"]["form"] == {
        "client_id": "fake_sg_missing", "client_secret": "synthetic",
    }
    assert by_label["bad_refresh"]["bindings"]["form"] == {"refresh_token": "fake_sg_invalid"}
    assert by_label["bearer_lowercase"]["bindings"]["headers"] == {
        "Authorization": "bearer <client_access_token>",
    }
    assert by_label["bearer_missing"].get("bindings") is None
    setup.delete.assert_called_once_with("HumanUser", 2)


def test_rest_auth_slow_capture_waits_and_checks_expired_token() -> None:
    """Wait for the issued lifetime and retain the expired-token response."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.return_value = {"type": "HumanUser", "id": 2}
    setup.get_session_token.return_value = "session-secret"
    setup.delete.return_value = True
    jwt = "header.eyJpYXQiOjF9.signature"
    grant = RestResponse(200, Message(), json.dumps({
        "access_token": jwt, "refresh_token": jwt, "expires_in": 600,
    }).encode())
    unauthorized = RestResponse(401, Message(), b'{}')
    with (
        patch.object(client, "raw", side_effect=[*([grant] * 24), unauthorized]),
        patch("scripts.capture_shotgun_queries.sleep") as wait,
        patch.dict("os.environ", {"SHOTGUN_SCRIPT_NAME": "", "SHOTGUN_API_KEY": ""}),
    ):
        cases = capture_shotgun_queries.capture_rest_auth(client, ["pw"], setup_client=setup, slow=True)
    wait.assert_called_once_with(601)
    assert cases[-1]["label"] == "bearer_expired"
    assert cases[-1]["bindings"] == {
        "headers": {"Authorization": "Bearer <expired_access_token>"},
        "wait_for_expiry": "expired_token_grant",
    }
    assert jwt not in repr(cases)


@pytest.mark.parametrize(
    ("capture", "types"),
    [
        (capture_shotgun_queries.capture_web_url_attachments, ["Project", "Asset"]),
        (capture_shotgun_queries.capture_local_url_attachments, ["LocalStorage", "Project", "Asset"]),
    ],
)
def test_rest_attachment_captures_record_rpc_setup(
    capture: Callable[..., list[dict]], types: list[str],
) -> None:
    """Keep disposable URL attachment setup replayable and outside REST exchanges."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.side_effect = [
        {"type": entity_type, "id": index + 1} for index, entity_type in enumerate(types)
    ]
    with (
        patch.object(client, "update", return_value={"sg_creative_brief": {}}),
        patch.object(client, "find", return_value=[]),
    ):
        cases = capture(client, [], setup_client=setup)
    operations = cases[0]["setup"]
    assert [operation["kwargs"]["entity_type"] for operation in operations] == types
    project = next(operation["result"] for operation in operations if operation["result"]["type"] == "Project")
    assert operations[-1]["kwargs"]["data"]["project"] == project
    assert all(operation["result"]["id"].startswith("<") for operation in operations)
    assert setup.delete.call_count == len(types)


def test_rest_project_calendar_capture_records_project_setup() -> None:
    """Keep the project available before replaying its calendar update."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.return_value = {"type": "Project", "id": 1}
    setup.find.return_value = []
    task = {"type": "Task", "id": 2}
    fields = {name: None for name in ("start_date", "due_date", "duration", "splits", "split_durations")}
    with (
        patch.object(client, "work_schedule_update"),
        patch.object(client, "create", return_value=task),
        patch.object(client, "update"),
        patch.object(client, "find_one", return_value=fields),
        patch.object(client, "delete"),
    ):
        cases = capture_shotgun_queries.capture_project_calendar_mutations(client, [], setup_client=setup)
    assert cases[0]["setup"][0]["result"]["id"].startswith("<Project#")
    assert cases[0]["setup"][0]["kwargs"]["entity_type"] == "Project"
    setup.delete.assert_called_once_with("Project", 1)


def test_rest_user_calendar_capture_records_project_and_users() -> None:
    """Create the calendar project and assignees before replaying their schedules."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.side_effect = [
        {"type": "Project", "id": 1}, {"type": "HumanUser", "id": 2}, {"type": "HumanUser", "id": 3},
    ]
    setup.find.return_value = []
    fields = {name: None for name in ("start_date", "due_date", "duration", "splits", "split_durations")}
    with (
        patch.object(client, "work_schedule_update"),
        patch.object(client, "create", return_value={"type": "Task", "id": 4}),
        patch.object(client, "update"),
        patch.object(client, "find_one", return_value=fields),
        patch.object(client, "delete"),
    ):
        cases = capture_shotgun_queries.capture_user_calendar_mutations(client, [], setup_client=setup)
    assert [operation["result"]["type"] for operation in cases[0]["setup"]] == [
        "Project", "HumanUser", "HumanUser",
    ]
    assert setup.delete.call_count == 3


def test_rest_recurring_calendar_records_rule_lifecycle() -> None:
    """Replay each disposable rule around its own Task and clean it up in order."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.side_effect = [
        {"type": "Project", "id": 1}, {"type": "HumanUser", "id": 2},
        *[{"type": "WorkDayRule", "id": index + 10} for index in range(12)],
    ]
    task = {"type": "Task", "id": 3, "start_date": None, "due_date": None, "duration": None}
    with patch.object(client, "create", return_value=task):
        cases = capture_shotgun_queries.capture_recurring_calendar_mutations(client, [], setup_client=setup)
    assert len(cases) == 12
    assert [action["result"]["type"] for action in cases[0]["setup"]] == [
        "Project", "HumanUser", "WorkDayRule",
    ]
    assert [action["result"]["type"] for action in cases[1]["setup"]] == ["WorkDayRule"]
    assert [action["kwargs"]["entity_type"] for action in cases[0]["teardown"]] == ["Task", "WorkDayRule"]
    assert setup.delete.call_count == 26


def test_rest_calendar_precedence_records_rule_order() -> None:
    """Keep ordered conflicting rules and cleanup for each precedence scenario."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.side_effect = [
        {"type": "Project", "id": 1}, {"type": "HumanUser", "id": 2},
        *[{"type": "WorkDayRule", "id": index + 10} for index in range(16)],
    ]
    with patch.object(client, "create", return_value={"type": "Task", "id": 3, "due_date": None}):
        cases = capture_shotgun_queries.capture_calendar_precedence_mutations(client, [], setup_client=setup)
    assert len(cases) == 8
    assert [action["result"]["type"] for action in cases[0]["setup"]] == [
        "Project", "HumanUser", "WorkDayRule", "WorkDayRule",
    ]
    rule_setup = cases[0]["setup"][-2:]
    assert "project" in rule_setup[0]["kwargs"]["data"]
    assert "user" in rule_setup[1]["kwargs"]["data"]
    assert [action["kwargs"]["entity_type"] for action in cases[0]["teardown"]] == [
        "Task", "WorkDayRule", "WorkDayRule",
    ]
    assert setup.delete.call_count == 26


def test_rest_workday_capture_records_rpc_interventions() -> None:
    """Keep fallback rule creation and deletion between the REST fault probes."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.side_effect = [
        {"type": "Project", "id": 1},
        {"type": "WorkDayRule", "id": 20}, {"type": "WorkDayRule", "id": 21},
    ]
    setup.delete.side_effect = [True, False, True, False, True]
    fields = {name: None for name in ("start_date", "due_date", "duration", "milestone", "splits", "split_durations")}
    next_task = iter(range(3, 8))

    def create(entity_type: str, *args: object, **kwargs: object) -> dict:
        """Create synthetic setup entities but reject REST workday writes."""
        if entity_type == "WorkDayRule":
            raise Fault("not supported")
        return {"type": entity_type, "id": 2 if entity_type == "HumanUser" else next(next_task)}

    def delete(entity_type: str, entity_id: int) -> bool:
        """Reject REST rule deletion while allowing ordinary cleanup."""
        if entity_type == "WorkDayRule":
            raise Fault("not supported")
        return True

    with (
        patch.object(client, "create", side_effect=create),
        patch.object(client, "update"),
        patch.object(client, "delete", side_effect=delete),
        patch.object(client, "revive", side_effect=Fault("not supported")),
        patch.object(client, "find_one", return_value=fields),
    ):
        cases = capture_shotgun_queries.capture_workday_rule_mutations(client, [], setup_client=setup)
    assert cases[0]["setup"][0]["result"]["type"] == "Project"
    for case in cases:
        assert [step["action"]["method"] for step in case["interventions"]] == ["create", "delete"]
        rule = case["interventions"][0]["action"]["result"]
        assert case["interventions"][1]["action"]["kwargs"]["entity_id"] == rule["id"]
        assert case["teardown"][0]["kwargs"]["entity_id"] == rule["id"]
        assert case["teardown"][0]["result"] is False


def test_rest_dotted_capture_records_setup_graph() -> None:
    """Keep linked seed records, retirement, and thumbnail bytes for REST replay."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    identities = iter(range(1, 30))
    setup.create.side_effect = lambda entity_type, data: {"type": entity_type, "id": next(identities)}
    setup.delete.return_value = True
    with patch.object(client, "find", return_value=[]):
        cases = capture_shotgun_queries.capture_dotted_queries(client, [], setup_client=setup)
    actions = cases[0]["setup"]
    assert len(actions) == 22
    assert actions[0]["result"]["type"] == "Project"
    assert actions[-3]["method"] == "delete"
    assert [action["method"] for action in actions[-2:]] == ["upload_thumbnail", "upload_thumbnail"]
    assert all(action["file"]["bytes"] for action in actions[-2:])
    assert actions[1]["kwargs"]["data"]["project"] == actions[0]["result"]


def test_rest_summary_capture_records_seed_and_retirement() -> None:
    """Seed summary records through RPC and keep the retired Shot in sequence."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    identities = iter(range(1, 100))
    setup.create.side_effect = lambda entity_type, data: {"type": entity_type, "id": next(identities)}
    setup.delete.return_value = True

    def summarize(entity_type: str, filters: list, summary_fields: list, **kwargs: object) -> dict:
        """Simulate the duplicate-ID sum and its captured REST exchange."""
        if len(summary_fields) == 2 and summary_fields[0]["field"] == summary_fields[1]["field"] == "id":
            result = {"summaries": {"id": 34}, "groups": []}
            trace = capture_shotgun_queries._ACTIVE_REQUEST_TRACE.get()
            trace.record_request("summarize", {})
            trace.record_rest_exchange({
                "request": {"method": "POST", "path": "/api/v1.1/entity/shots/_summarize"},
                "response": {"status": 200, "body": {"data": result}},
            })
            return result
        return {"summaries": {}, "groups": []}

    with patch.object(client, "summarize", side_effect=summarize):
        cases = capture_shotgun_queries.capture_summarize_queries(client, [], setup_client=setup)
    actions = cases[0]["setup"]
    assert actions[0]["result"]["type"] == "Project"
    assert actions[1]["kwargs"]["data"]["archived"] is True
    retired = next(action for action in actions if action["method"] == "delete")
    assert retired["kwargs"]["entity_type"] == "Shot"
    assert any(action.get("result", {}).get("id") == retired["kwargs"]["entity_id"] for action in actions)
    duplicate = next(case for case in cases if case["label"] == "fault/dup_sum_field")
    assert duplicate["result"]["summaries"]["id"] == "<sum:<Shot#6>+<Shot#7>+<Shot#8>+<Shot#9>>"
    assert duplicate["rest_exchanges"][0]["response"]["body"]["data"]["summaries"]["id"] == (
        duplicate["result"]["summaries"]["id"]
    )


def test_rest_text_search_capture_records_synthetic_scope() -> None:
    """Make each text-search seed and the special short match available for replay."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    identities = iter(range(1, 100))
    setup.create.side_effect = lambda entity_type, data: {"type": entity_type, "id": next(identities)}
    setup.delete.return_value = True

    def search(text: str, *args: object, **kwargs: object) -> dict:
        """Return the known short-text match and empty synthetic results otherwise."""
        matches = [{"type": "Shot", "id": 18, "name": "ab"}] if text == "ab" else []
        return {"terms": [text], "matches": matches}

    with (
        patch.object(client, "text_search", side_effect=search),
        patch.object(client, "_text_search", side_effect=search),
        patch.object(client, "_call_rpc", side_effect=RestUntranslatable("not representable")),
    ):
        cases = capture_shotgun_queries.capture_text_search_queries(client, [], setup_client=setup)
    actions = cases[0]["setup"]
    assert [action["result"]["type"] for action in actions[:3]] == ["Project", "Project", "Project"]
    assert actions[-1]["kwargs"]["data"]["code"] == "ab"
    assert actions[-1]["result"]["id"].startswith("<Shot#")
    assert any(action["method"] == "delete" for action in actions)


def test_rest_setup_preserves_requested_fields() -> None:
    """Keep setup return fields available while recording a replayable entity identity."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    entity = {"type": "Note", "id": 4, "created_by": {"type": "ApiUser", "id": 8}}
    setup.create.return_value = entity
    recorder = capture_shotgun_queries.NoteMutationRecorder(client)
    actions = []
    result = recorder.create_setup(setup, actions, "Note", {"content": "body"}, ["created_by"], link_only=False)
    assert result == entity
    setup.create.assert_called_once_with("Note", {"content": "body"}, ["created_by"])
    assert actions == [{
        "method": "create",
        "kwargs": {"entity_type": "Note", "data": {"content": "body"}, "return_fields": ["created_by"]},
        "result": {"type": "Note", "id": 4},
    }]


def test_rest_setup_preserves_fixed_date_inputs() -> None:
    """Keep supplied seed dates instead of turning them into volatile timestamps."""
    action = capture_shotgun_queries.rest_create_setup(
        {"type": "Note", "id": 4},
        {"created_at": datetime(2026, 1, 2, 3, 4, 5), "nested": [date(2026, 1, 3)]},
    )
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    assert trace.normalize(action)["kwargs"]["data"] == {
        "created_at": "2026-01-02T03:04:05Z", "nested": ["2026-01-03"],
    }


def test_field_type_capture_records_schema_setup() -> None:
    """Make custom field prerequisites explicit and establish them through RPC."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    with (
        patch.object(capture_shotgun_queries, "ensure_asset_field") as ensure,
        patch.object(capture_shotgun_queries, "ensure_url_template_field") as ensure_template,
        patch.object(capture_shotgun_queries, "_capture_field_type_mutations", return_value=[]) as capture,
    ):
        capture_shotgun_queries.capture_field_type_mutations(client, [], setup_client=setup)
    fields = [
        (capture_shotgun_queries.FOOTAGE_FIELD, "footage"),
        (capture_shotgun_queries.TIMECODE_FIELD, "timecode"),
        *capture_shotgun_queries.URL_TEMPLATE_VALUE_FIELDS,
    ]
    templates = capture_shotgun_queries.URL_TEMPLATES
    assert ensure.call_args_list == [call(setup, name, kind) for name, kind in fields]
    assert ensure_template.call_args_list == [call(setup, name, template) for name, template in templates.items()]
    assert capture.call_args.args[3] == [
        *({"method": "ensure_asset_field", "kwargs": {"name": name, "kind": kind}} for name, kind in fields),
        *(
            {"method": "ensure_asset_field", "kwargs": {"name": name, "kind": "url_template", "template": template}}
            for name, template in templates.items()
        ),
    ]


def test_page_settings_capture_records_project_setup_and_cleanup() -> None:
    """Keep the Page scope and its cleanup available to a REST replay."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    setup.create.return_value = {"type": "Project", "id": 1}
    setup.delete.return_value = True
    ids = iter(range(10, 100))

    def create(entity_type: str, data: dict, fields: list | None = None) -> dict:
        """Return synthetic Page or PageSetting identities."""
        return {"type": entity_type, "id": next(ids)}

    with (
        patch.object(client, "create", side_effect=create),
        patch.object(client, "update", return_value={}),
        patch.object(client, "find", return_value=[]),
        patch.object(client, "find_one", return_value={}),
        patch.object(client, "batch", return_value=[]),
        patch.object(client, "text_search", return_value={"terms": [], "matches": []}),
    ):
        cases = capture_shotgun_queries.capture_page_settings_queries(client, [], setup_client=setup)
    assert cases[0]["setup"][0]["result"]["id"].startswith("<Project#")
    teardown = cases[-1]["teardown"]
    assert teardown[-1]["kwargs"]["entity_id"] == cases[0]["setup"][0]["result"]["id"]
    assert any(action["kwargs"]["entity_type"] == "Page" for action in teardown)
    assert setup.delete.call_count == len(teardown)


def test_navigation_capture_records_seed_updates_and_retirements() -> None:
    """Keep the hierarchy graph and its setup mutations available for replay."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    identities = iter(range(1, 100))
    setup.create.side_effect = lambda entity_type, data: {"type": entity_type, "id": next(identities)}
    setup.find_one.return_value = {"type": "HumanUser", "id": 100, "name": "Caller"}
    setup.update.return_value = {}
    setup.delete.return_value = True
    with (
        patch.object(capture_shotgun_queries.RawRpcRecorder, "rpc", return_value={}),
        patch.object(client, "nav_expand", return_value={}),
        patch.object(client, "nav_search_string", return_value={}),
        patch.object(client, "nav_search_entity", return_value={}),
    ):
        cases = capture_shotgun_queries.capture_navigation_queries(client, [], setup_client=setup)
    actions = cases[0]["setup"]
    assert sum(action["method"] == "create" for action in actions) > 20
    assert any(action["method"] == "update" for action in actions)
    assert sum(action["method"] == "delete" for action in actions) == 2
    assert len(cases[-1]["teardown"]) == 6
    assert "<prefix>" in str(actions)


def test_follow_capture_records_retirement_and_revival() -> None:
    """Keep follow seed records and their ordered lifecycle available to replay."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    identities = iter(range(1, 100))
    setup.create.side_effect = lambda entity_type, data: {"type": entity_type, "id": next(identities)}
    setup.delete.return_value = True
    setup.revive.return_value = True
    with patch.object(capture_shotgun_queries.RawRpcRecorder, "rpc", return_value={}):
        cases = capture_shotgun_queries.capture_follow_queries(client, [], setup_client=setup)
    assert len(cases[0]["setup"]) == 10
    retired = next(case for case in cases if case["label"] == "after_retire/following_u_act")
    revived = next(case for case in cases if case["label"] == "after_revive/following_u_act")
    assert [action["method"] for action in retired["setup"]] == ["delete", "delete"]
    assert [action["method"] for action in revived["setup"]] == ["revive", "revive"]
    assert len(cases[-1]["teardown"]) == 10


def test_work_schedule_capture_records_ordered_setup_stages() -> None:
    """Keep schedule rule, task, and teardown stages in replay order."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    identities = iter(range(1, 100))
    setup.create.side_effect = lambda entity_type, data: {"type": entity_type, "id": next(identities)}
    setup.find.return_value = []
    setup.delete.return_value = True

    def update_schedule(*args: object, **kwargs: object) -> dict:
        """Return the fields consumed from a schedule update."""
        return {
            "date": args[0] if args else kwargs.get("date"),
            "working": args[1] if len(args) > 1 else kwargs.get("working"),
            "description": kwargs.get("description"),
            "project": kwargs.get("project"), "user": kwargs.get("user"),
        }

    row = {field: None for field in [
        "start_date", "due_date", "duration", "milestone", "splits", "split_durations",
    ]}
    metadata = capture_shotgun_queries.CAPTURED_SETUP_METADATA
    metadata.pop("work_schedule_api", None)
    try:
        with (
            patch.object(client, "work_schedule_read", return_value={}),
            patch.object(client, "work_schedule_update", side_effect=update_schedule),
            patch.object(client, "create", side_effect=lambda entity_type, data: {
                "type": entity_type, "id": next(identities),
            }),
            patch.object(client, "update", return_value={}),
            patch.object(client, "delete", return_value=True),
            patch.object(client, "find_one", return_value=row),
        ):
            result = capture_shotgun_queries.capture_work_schedule_api(client, [], setup_client=setup)
        assert len(result["read_cases"][0]["setup"]) == 2
        assert len(result["read_cases"][1]["setup"]) == 11
        stages = metadata["work_schedule_api"]
        assert [stage.get("before", stage.get("after")) for stage in stages] == [
            "update_payloads", "after_dur_off", "error_cases",
        ]
        assert len(stages[0]["actions"]) == 11
        assert any(action["method"] == "rest_create" for action in stages[1]["actions"])
        assert stages[-1]["actions"][-1]["kwargs"]["entity_type"] == "Project"
        invalid_working = next(case for case in result["error_cases"] if case["label"] == "update_bad_working")
        assert invalid_working["result"]["project"]["id"].startswith("<Project#")
    finally:
        metadata.pop("work_schedule_api", None)


def test_dependency_capture_records_seed_tasks_before_observations() -> None:
    """Keep dependency Tasks and the synthetic owners available for replay."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    setup = MagicMock(spec=Shotgun)
    identities = iter(range(1, 1000))
    setup.create.side_effect = lambda entity_type, data: {"type": entity_type, "id": next(identities)}
    setup.delete.return_value = True
    setup.find.return_value = []

    def create(entity_type: str, data: dict, fields: list | None = None) -> dict:
        """Return a synthetic identity for each Task or dependency."""
        return {"type": entity_type, "id": next(identities)}

    with (
        patch.object(client, "create", side_effect=create),
        patch.object(client, "update", return_value={}),
        patch.object(client, "delete", return_value=True),
        patch.object(client, "revive", return_value=True),
        patch.object(client, "find", return_value=[]),
        patch.object(client, "find_one", return_value={}),
        patch.object(client, "batch", return_value=[]),
        patch.object(client, "work_schedule_update", return_value={}),
    ):
        cases = capture_shotgun_queries.capture_task_dependency_mutations(client, [], setup_client=setup)
    actions = cases[0]["setup"]
    assert [action["result"]["type"] for action in actions] == ["Project", "HumanUser", "Task", "Task", "Task"]
    assert [action["method"] for action in actions[-3:]] == ["rest_create"] * 3
    assert [action["kwargs"]["entity_type"] for action in cases[-1]["teardown"]] == [
        "Project", "HumanUser", "HumanUser", "Project",
    ]


@pytest.mark.parametrize(
    ("values", "expected"),
    [
        ([True], "true"),
        ([None], ""),
        ([[1, 2]], "1,2"),
        ([datetime(2026, 1, 2, 3, 4, 5)], "2026-01-02T03:04:05"),
        ([{"type": "Asset", "id": 2}], '{"id":2,"type":"Asset"}'),
    ],
)
def test_simple_filter_value(values: list, expected: str) -> None:
    """Translate scalar, list, null and link operands into REST query strings."""
    assert capture_shotgun_queries.simple_filter_value(values) == expected


def test_simple_filter_capture_rejects_unscoped_records() -> None:
    """Reject an ID scope returning records outside the synthetic seed."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    seed = {"project": {"type": "Project", "id": 1}, "entities": {"asset": {"type": "Asset", "id": 2}}}
    queries = [{
        "query_id": "text/is/present/find", "method": "find", "field_type": "text", "operator": "is",
        "kwargs": {"entity_type": "Asset", "filters": [["project", "is", seed["project"]], ["code", "is", "a"]]},
    }]
    response = RestResponse(200, Message(), b'{"data":[{"id":999}]}')
    with (
        patch.object(capture_shotgun_queries, "make_queries", return_value=queries),
        patch.object(client, "raw", return_value=response) as raw,
    ):
        with pytest.raises(RuntimeError, match="escaped its synthetic Asset scope"):
            capture_shotgun_queries.capture_rest_simple_filters(client, seed, [])
    assert raw.call_count == 1


def test_simple_filter_capture_includes_untyped_scalar_matrix_cases() -> None:
    """Include ID and known scalar filters even when matrix cases omit field_type."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    seed = {
        "project": {"type": "Project", "id": 1},
        "entities": {"asset": {"type": "Asset", "id": 2}},
        "fields": {"number": {"entity_type": "Asset", "field": "sg_number"}},
    }
    queries = [{
        "query_id": label, "method": "find", "field_type": None, "operator": None,
        "kwargs": {"entity_type": "Asset", "filters": [
            ["project", "is", seed["project"]], [field, "is", value],
        ]},
    } for label, field, value in [
        ("invalid_number", "sg_number", "wrong"),
        ("missing_id", "id", -1),
        ("unknown_field", "sg_unknown", "wrong"),
    ]]
    queries.append({**queries[0], "query_id": "invalid_number_one", "method": "find_one"})
    response = RestResponse(200, Message(), b'{"data":[]}')
    with (
        patch.object(capture_shotgun_queries, "make_queries", return_value=queries),
        patch.object(client, "raw", return_value=response) as raw,
    ):
        cases = capture_shotgun_queries.capture_rest_simple_filters(client, seed, [])
    assert [case["query_id"] for case in cases] == ["invalid_number", "missing_id", "invalid_number_one"]
    assert raw.call_count == 4


def test_seed_project_rejects_rest_client() -> None:
    """Keep setup independent of REST features and the operations under capture."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with pytest.raises(ValueError, match="JSON-RPC client"):
        capture_shotgun_queries.seed_project(client, None)


def test_capture_rest_spec_omits_private_spec_metadata() -> None:
    """Persist only endpoint methods and the original spec's content digest."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    spec = b'{"servers":[{"url":"private"}],"paths":{"/test":{"get":{},"post":{},"parameters":[]}}}'
    response = RestResponse(200, Message(), spec)
    with patch.object(client, "raw", return_value=response) as raw:
        result = capture_shotgun_queries.capture_rest_spec(client)
    assert result["paths"] == {"/test": ["GET", "POST"]}
    assert result["sha256"] == hashlib.sha256(spec).hexdigest()
    assert "private" not in repr(result)
    raw.assert_called_once_with("GET", "/spec.json", authenticated=False)


def test_raw_rpc_capture_rejects_rest_client() -> None:
    """Prevent RPC-only capture cases from silently bypassing the REST adapter."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    recorder = capture_shotgun_queries.RawRpcRecorder(client, "synthetic")
    with patch("scripts.capture_shotgun_queries.urlopen") as send:
        with pytest.raises(RuntimeError, match="cannot run through a REST client"):
            recorder.rpc("unsupported_method", {})
        send.assert_not_called()


def test_raw_social_capture_uses_rest_methods() -> None:
    """Translate shared social cases instead of sending JSON-RPC traffic."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    recorder = capture_shotgun_queries.RawRpcRecorder(client, "synthetic")
    user = {"type": "HumanUser", "id": 1}
    entity = {"type": "Shot", "id": 2}
    with patch.object(client, "follow", return_value={"followed": True}) as follow:
        assert recorder.rpc("follow", {"user": user, "entity": entity}) == {"followed": True}
    follow.assert_called_once_with(user=user, entity=entity)


def test_raw_navigation_capture_translates_optional_nulls() -> None:
    """Omit optional null parameters while preserving invalid search criteria."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    recorder = capture_shotgun_queries.RawRpcRecorder(client, "synthetic")
    params = {"root_path": "/", "search_criteria": {"nothing": 1}, "seed_entity_field": None}
    with patch.object(client, "_rest_json", return_value={"data": []}) as send:
        assert recorder.rpc("nav_search", params) == []
    send.assert_called_once_with(
        "POST", "/hierarchy/_search",
        json_body={"root_path": "/", "search_criteria": {"nothing": 1}},
    )


def test_raw_activity_capture_translates_paths_without_coercing_ids() -> None:
    """Translate valid thread and stream calls while rejecting unrepresentable IDs."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    recorder = capture_shotgun_queries.RawRpcRecorder(client, "synthetic")
    with patch.object(client, "note_thread_read", return_value=[]) as thread:
        assert recorder.rpc("note_thread_contents", {"note_id": 5, "entity_fields": {}}) == []
        with pytest.raises(RestUntranslatable):
            recorder.rpc("note_thread_contents", {"note_id": "5"})
    thread.assert_called_once_with(5, {})
    with patch.object(client, "activity_stream_read", return_value={"updates": []}) as stream:
        assert recorder.rpc("activity_stream", {"type": "Shot", "id": 3, "limit": 1}) == {"updates": []}
    stream.assert_called_once_with("Shot", 3, None, None, None, 1)


def test_raw_activity_capture_uses_matching_sudo_client() -> None:
    """Route a sudo operation through its separately authenticated REST client."""
    tokens = [
        TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}'),
        TokenResponse(b'{"access_token":"sudo","refresh_token":"refresh"}'),
    ]
    with patch("scripts.shotgun_rest_client.urlopen", side_effect=tokens):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
        sudo = RestShotgun("https://example.invalid", login="user", password="pw", sudo_as_login="target")
    recorder = capture_shotgun_queries.RawRpcRecorder(client, "synthetic")
    recorder.sudo_client = sudo
    with patch.object(sudo, "update_project_last_accessed") as update:
        recorder.rpc(
            "update_project_last_accessed_by_current_user",
            {"project_id": 7}, {"sudo_as_login": "target"},
        )
        with pytest.raises(RestUntranslatable):
            recorder.rpc(
                "update_project_last_accessed_by_current_user",
                {"project_id": 7}, {"sudo_as_login": "someone_else"},
            )
    update.assert_called_once_with({"type": "Project", "id": 7}, None)


def test_raw_export_capture_translates_valid_page_and_rejects_bad_ids() -> None:
    """Translate export calls without coercing invalid Page IDs through a URL."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    recorder = capture_shotgun_queries.RawRpcRecorder(client, "synthetic")
    with patch.object(client, "export_page", return_value="csv data") as export:
        assert recorder.rpc("export_page", {"page_id": 7, "format": "csv"}) == {"results": "csv data"}
        with pytest.raises(RestUntranslatable):
            recorder.rpc("export_page", {"page_id": "7", "format": "csv"})
    export.assert_called_once_with(7, "csv", None)


def test_saved_filter_updates_record_rest_faults() -> None:
    """Retain reference SavedFilter write failures instead of reporting fake values."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch.object(client, "update", side_effect=Fault("Action not allowed")) as update:
        results = capture_shotgun_queries.saved_filter_updates(client, 1)
    assert results == [
        {"outcome": "error", "type": "Fault", "message": "Action not allowed"}
    ] * 4
    assert update.call_count == 4


def test_rest_calendar_capture_requires_rpc_setup() -> None:
    """Reject REST calendar captures before creating records without a setup client."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch.object(client, "create") as create:
        with pytest.raises(ValueError, match="JSON-RPC setup client"):
            capture_shotgun_queries.capture_project_calendar_mutations(client, [])
    create.assert_not_called()


@pytest.mark.parametrize(
    ("owner", "method"),
    [
        ({"type": "Shot", "id": 1}, "read"),
        ({"type": "Project"}, "read"),
        ({"type": "Shot", "id": 1}, "update"),
        ({"type": "Project"}, "update"),
    ],
)
def test_rest_schedule_rejects_unrepresentable_owner(owner: dict, method: str) -> None:
    """Do not turn an invalid typed owner link into an unrelated REST request."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    with patch.object(client, "_rest_json") as send:
        with pytest.raises(RestUntranslatable, match="Invalid Project schedule owner"):
            if method == "read":
                client.work_schedule_read("2026-12-08", "2026-12-08", project=owner)
            else:
                client.work_schedule_update("2026-12-08", False, project=owner)
    send.assert_not_called()


def test_rest_section_capture_is_isolated_and_atomic(tmp_path: Path) -> None:
    """Create and refresh a REST-only fixture without writing partial failures."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    output = tmp_path / "rest.pkl"
    sections = capture_shotgun_queries.STANDALONE_SECTIONS
    with patch.object(capture_shotgun_queries, "capture_rest_spec", return_value={"sha256": "hash", "paths": {}}):
        with patch.dict(sections, {"dotted_queries": lambda client, private_values: [{"label": "first"}]}):
            capture_shotgun_queries.run_rest_sections(client, [], output, ["dotted_queries"], (8, 2, 1))
    with output.open("rb") as stream:
        results = pickle.load(stream)
    assert results["rest_api_version"] == "1.1"
    assert results["dotted_queries"] == [{"label": "first"}]
    original = output.read_bytes()
    with patch.dict(sections, {"dotted_queries": lambda client, private_values: [{"label": "private"}]}):
        with pytest.raises(ValueError, match="private connection"):
            capture_shotgun_queries.run_rest_sections(client, ["private"], output, ["dotted_queries"], (8, 2, 1))
    assert output.read_bytes() == original


def test_independent_rest_section_can_be_recaptured(tmp_path: Path) -> None:
    """Refresh a seed-independent REST section without recapturing the full fixture."""
    token = TokenResponse(b'{"access_token":"access","refresh_token":"refresh"}')
    with patch("scripts.shotgun_rest_client.urlopen", return_value=token):
        client = RestShotgun("https://example.invalid", login="user", password="pw")
    output = tmp_path / "rest.pkl"
    sections = capture_shotgun_queries.REST_INDEPENDENT_SECTIONS
    with (
        patch.object(capture_shotgun_queries, "capture_rest_spec", return_value={"sha256": "hash", "paths": {}}),
        patch.dict(sections, {"uploaded_attachment": lambda client, private_values: {"name": "synthetic"}}),
    ):
        capture_shotgun_queries.run_rest_sections(client, [], output, ["uploaded_attachment"], (8, 2, 1))
    with output.open("rb") as stream:
        results = pickle.load(stream)
    assert results["uploaded_attachment"] == {"name": "synthetic"}


def test_synthetic_upload_bytes_are_kept_only_for_matching_transfers() -> None:
    """Make known upload bytes replayable without retaining unrelated binary bodies."""
    trace = capture_shotgun_queries.CaptureRequestTrace([], rest=True)
    trace.sequence = 1
    content = b"synthetic upload contents"
    body = {"bytes_sha256": hashlib.sha256(content).hexdigest(), "length": len(content)}
    trace.record_rest_exchange({
        "request": {"method": "PUT", "path": "/api/v1.1/upload", "body": body},
        "response": {"status": 200, "body": {}},
    })
    trace.retain_synthetic_upload(0, content)
    assert trace.exchanges_since(0)[0]["request"]["body_bytes"] == content
    with pytest.raises(RuntimeError, match="recorded 0"):
        trace.retain_synthetic_upload(0, b"different contents")
    with pytest.raises(RuntimeError, match="Expected 2"):
        trace.retain_synthetic_upload(0, content, expected_count=2)
