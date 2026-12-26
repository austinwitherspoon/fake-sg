# /// script
# requires-python = ">=3.10"
# dependencies = [
#     "python-dotenv>=1.2.4",
#     "shotgun-api3>=3.10.5",
# ]
# ///

"""Seed synthetic Shotgun data and capture query and mutation behavior in a pickle.

Custom fields are shared across projects, but every record belongs to this seed
or has a unique synthetic name. The pickle contains queries, results or faults,
timestamps, timings, the filter matrix, and replayable seed inputs.
"""

from __future__ import annotations

import argparse
import base64
import copy
import functools
import hashlib
import html
import inspect
import json
import os
import pickle
import re
import ssl
import sys
from collections import OrderedDict
from contextlib import ExitStack
from contextvars import ContextVar
from datetime import date, datetime, timedelta, timezone
from importlib.metadata import version
from pathlib import Path
from pprint import pformat
from tempfile import NamedTemporaryFile, TemporaryDirectory
from textwrap import indent
from time import perf_counter, sleep
from typing import Any, Callable
from urllib.parse import parse_qsl, quote, unquote, urlencode, urlsplit, urlunsplit
from urllib.error import HTTPError
from urllib.request import Request, urlopen
from uuid import uuid4

import shotgun_api3.shotgun as shotgun_module
from dotenv import load_dotenv
from shotgun_api3.shotgun import AuthenticationFault, Fault, Shotgun, ShotgunError

if __package__:
    from .shotgun_rest_client import (
        REST_EXCHANGE_RECORDER, RestShotgun, RestUntranslatable,
        _capture_body, _entity_path, _redact_exchange, _redact_query,
    )
else:
    from shotgun_rest_client import (
        REST_EXCHANGE_RECORDER, RestShotgun, RestUntranslatable,
        _capture_body, _entity_path, _redact_exchange, _redact_query,
    )


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_QUERY_FILE = ROOT / "python_tests" / "test_data" / "shotgun_queries.pkl"
DEFAULT_REST_QUERY_FILE = ROOT / "python_tests" / "test_data" / "shotgun_rest_queries.pkl"
_SHOTGUN_CLIENT_TYPE = Shotgun


def capture_rest_spec(client: RestShotgun) -> dict[str, Any]:
    """Keep the reference spec's digest and endpoint methods, not its site metadata."""
    response = client.raw("GET", "/spec.json", authenticated=False)
    if not 200 <= response.status < 300:
        client._raise_rest_error(response)
    paths = response.json()["paths"]
    methods = {"get", "post", "put", "patch", "delete", "head", "options", "trace"}
    return {
        "sha256": hashlib.sha256(response.body).hexdigest(),
        "paths": {
            path: sorted(key.upper() for key in definition if key.lower() in methods)
            for path, definition in paths.items()
        },
    }


def rest_create_setup(entity: dict[str, Any], data: dict[str, Any]) -> dict[str, Any]:
    """Describe a synthetic create, preserving fixed dates in RPC wire format."""
    def wire_value(value: Any) -> Any:
        """Serialize fixed date inputs like the capture's non-converting RPC client."""
        if isinstance(value, datetime):
            return value.strftime("%Y-%m-%dT%H:%M:%SZ")
        if isinstance(value, date):
            return value.isoformat()
        if isinstance(value, dict):
            return {key: wire_value(item) for key, item in value.items()}
        if isinstance(value, list):
            return [wire_value(item) for item in value]
        if isinstance(value, tuple):
            return tuple(wire_value(item) for item in value)
        return value

    return {
        "method": "create", "kwargs": {"entity_type": entity["type"], "data": wire_value(data)},
        "result": entity_link(entity),
    }


def string_id_placeholder(token: str, value: str) -> str:
    """Keep a decimal ID's string type and leading zeros in a replay binding."""
    zeros = len(value) - len(str(int(value)))
    return f"<string:{token}:{zeros}>" if zeros else f"<string:{token}>"


def capture_rest_protocol(client: RestShotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture REST routing, negotiation, paging, and validation with disposable assets."""
    project_data = {"name": f"synthetic rest protocol {uuid4().hex}"}
    project = client.create("Project", project_data)
    assets = []
    cases = None
    try:
        code = f"synthetic rest protocol {uuid4().hex}"
        asset_data = {"project": entity_link(project), "code": code}
        for _ in range(2):
            assets.append(client.create("Asset", asset_data))
        path = f"/entity/assets/{assets[0]['id']}"
        scoped = [("filter[code]", code)]
        scope_response = client.raw("GET", "/entity/assets", query=scoped)
        if scope_response.status != 200 or {
            row["id"] for row in scope_response.json()["data"]
        } != {asset["id"] for asset in assets}:
            raise RuntimeError("REST protocol capture filter did not isolate its synthetic assets")
        cases = CaptureCases()
        search_body = {"filters": [["id", "is", assets[0]["id"]]]}
        summarize_body = {**search_body, "summary_fields": [{"field": "id", "type": "count"}]}
        text_search_body = {"text": f"synthetic_missing_{uuid4().hex}", "entity_types": {"Asset": []}}
        requests: list[tuple[str, str, str, dict[str, Any]]] = [
            ("version_1", "GET", f"/api/v1{path}", {}),
            ("version_1_1", "GET", path, {}),
            ("version_2", "GET", f"/api/v2{path}", {}),
            ("unknown_path", "GET", "/unknown_fake_sg_route", {}),
            ("unknown_method", "PATCH", path, {}),
            ("nonnumeric_id", "GET", "/entity/assets/not-an-id", {}),
            ("version_2_json", "GET", f"/api/v2{path}", {"headers": {"Accept": "application/json"}}),
            ("unknown_path_json", "GET", "/unknown_fake_sg_route", {"headers": {"Accept": "application/json"}}),
            ("unknown_method_json", "PATCH", path, {"headers": {"Accept": "application/json"}}),
            ("nonnumeric_id_json", "GET", "/entity/assets/not-an-id", {"headers": {"Accept": "application/json"}}),
            ("missing_id", "GET", "/entity/assets/999999999", {}),
            ("trailing_slash", "GET", "/entity/assets/", {"query": scoped}),
            ("head", "HEAD", path, {}),
            ("options", "OPTIONS", path, {
                "headers": {"Origin": "https://example.invalid", "Access-Control-Request-Method": "GET"},
            }),
            ("accept_html", "GET", path, {"headers": {"Accept": "text/html"}}),
            ("accept_json", "GET", path, {"headers": {"Accept": "application/json"}}),
            ("accept_any", "GET", path, {"headers": {"Accept": "*/*"}}),
            ("accept_api3_hash", "GET", path, {
                "headers": {"Accept": "application/vnd+shotgun.api3_hash+json"},
            }),
            ("unknown_accept_api3_hash", "GET", "/unknown_fake_sg_route", {
                "headers": {"Accept": "application/vnd+shotgun.api3_hash+json"},
            }),
            ("search_wrong_content_type", "POST", "/entity/assets/_search", {"json_body": search_body}),
            ("summarize_wrong_content_type", "POST", "/entity/assets/_summarize", {"json_body": summarize_body}),
            ("text_search_wrong_content_type", "POST", "/entity/_text_search", {"json_body": text_search_body}),
            ("search_text_content_type", "POST", "/entity/assets/_search", {
                "headers": {"Content-Type": "text/plain"}, "body": json.dumps(search_body).encode(),
            }),
            ("summarize_text_content_type", "POST", "/entity/assets/_summarize", {
                "headers": {"Content-Type": "text/plain"}, "body": json.dumps(summarize_body).encode(),
            }),
            ("text_search_text_content_type", "POST", "/entity/_text_search", {
                "headers": {"Content-Type": "text/plain"}, "body": json.dumps(text_search_body).encode(),
            }),
            ("create_wrong_content_type", "POST", "/entity/assets", {
                "headers": {"Content-Type": "text/plain"}, "body": b"{}",
            }),
            ("update_wrong_content_type", "PUT", path, {
                "headers": {"Content-Type": "text/plain"}, "body": b"{}",
            }),
            ("batch_wrong_content_type", "POST", "/entity/_batch", {
                "headers": {"Content-Type": "text/plain"}, "body": b"{}",
            }),
            ("token_wrong_content_type", "POST", "/auth/access_token", {
                "json_body": {}, "authenticated": False,
            }),
            ("invalid_empty", "POST", "/entity/assets", {
                "headers": {"Content-Type": "application/json"}, "body": b"",
            }),
            ("invalid_garbage", "POST", "/entity/assets", {
                "headers": {"Content-Type": "application/json"}, "body": b"{",
            }),
            ("invalid_array", "POST", "/entity/assets", {"json_body": []}),
            ("sort_empty", "GET", "/entity/assets", {"query": [*scoped, ("sort", "")]}),
            ("default_order", "GET", "/entity/assets", {"query": scoped}),
            ("link_parameters", "GET", "/entity/assets", {"query": [
                *scoped, ("unknown", "a b"), ("fields", "code,description"), ("sort", "code"),
            ]}),
            ("link_wildcard", "GET", "/entity/assets", {"query": [*scoped, ("fields", "*")]}),
            ("auth_before_validation", "GET", "/entity/assets", {
                "query": [("page[size]", "abc")], "authenticated": False,
            }),
            ("auth_before_content_type", "POST", "/entity/assets/_search", {
                "json_body": search_body, "authenticated": False,
            }),
            ("search_validation_before_content_type", "POST", "/entity/assets/_search", {
                "headers": {"Content-Type": "application/json"}, "body": b"{}",
            }),
            ("search_api3_charset", "POST", "/entity/assets/_search", {
                "headers": {"Content-Type": "application/vnd+shotgun.api3_array+json; charset=utf-8"},
                "body": json.dumps(search_body).encode(),
            }),
            ("search_bad_json", "POST", "/entity/assets/_search", {
                "headers": {"Content-Type": "application/vnd+shotgun.api3_array+json"}, "body": b"{",
            }),
            ("search_auth_before_bad_json", "POST", "/entity/assets/_search", {
                "headers": {"Content-Type": "application/vnd+shotgun.api3_array+json"}, "body": b"{",
                "authenticated": False,
            }),
            ("create_bad_json_before_auth", "POST", "/entity/assets", {
                "headers": {"Content-Type": "application/json"}, "body": b"{", "authenticated": False,
            }),
        ]
        for size in ("0", "1", "4999", "5000", "5001", "abc"):
            requests.append((f"page_size_{size}", "GET", "/entity/assets", {
                "query": [*scoped, ("page[size]", size)],
            }))
        requests.append(("page_past_end", "GET", "/entity/assets", {
            "query": [*scoped, ("page[size]", "1"), ("page[number]", "999999")],
        }))
        for label, method, request_path, kwargs in requests:
            response = client.raw(method, request_path, **kwargs)
            case = {
                "label": label,
                "cors_headers": {
                    key.lower(): value for key, value in response.headers.items()
                    if key.lower().startswith("access-control-") or key.lower() == "vary"
                },
            }
            if label == "options":
                case["request_headers"] = {
                    "Origin": "https://example.invalid", "Access-Control-Request-Method": "GET",
                }
            cases.append(case)
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace is not None:
            for entity in [project, *assets]:
                trace.remember_entity(entity, entity["type"])
            cases[0]["setup"] = trace.normalize([
                rest_create_setup(project, project_data),
                *[rest_create_setup(asset, asset_data) for asset in assets],
            ])
        check_public_data(cases, private_values)
        return cases
    finally:
        for asset in assets:
            client.delete("Asset", asset["id"])
        client.delete("Project", project["id"])
        if cases is not None:
            cases.finish_rest_teardown()


def simple_filter_value(values: list[Any]) -> str:
    """Encode an RPC is/in operand as the REST simple-filter string."""
    if len(values) == 1 and isinstance(values[0], list):
        values = values[0]

    def encode(value: Any) -> str:
        """Encode one filter operand without inventing an RPC null representation."""
        if value is None:
            return ""
        if isinstance(value, bool):
            return str(value).lower()
        if isinstance(value, datetime):
            return value.isoformat()
        if isinstance(value, dict):
            return json.dumps(value, separators=(",", ":"), sort_keys=True)
        return str(value)

    return ",".join(encode(value) for value in values)


def capture_rest_simple_filters(
    client: RestShotgun, seed: dict[str, Any], private_values: list[str | None],
) -> list[dict[str, Any]]:
    """Reissue seeded scalar and dotted is/in filters through scoped REST GET requests."""
    ids_by_type: dict[str, set[int]] = {}
    for entity in [seed["project"], *seed["entities"].values()]:
        if isinstance(entity, dict) and isinstance(entity.get("type"), str) and isinstance(entity.get("id"), int):
            ids_by_type.setdefault(entity["type"], set()).add(entity["id"])

    selected = []
    link_types = {"entity", "multi_entity", "tag_list", "addressing"}
    field_types = {
        (definition["entity_type"], definition["field"]): kind
        for kind, definition in seed.get("fields", {}).items()
    }
    for query in make_queries(seed):
        if query["method"] not in {"find", "find_one"}:
            continue
        conditions = query["kwargs"]["filters"]
        if len(conditions) != 2 or not isinstance(conditions[1], list):
            continue
        field, operator, *values = conditions[1]
        if operator not in {"is", "in"}:
            continue
        entity_type = query["kwargs"]["entity_type"]
        kind = query.get("field_type") or field_types.get((entity_type, field))
        if kind is None and "." not in field and field != "id":
            continue
        if kind == "image":
            continue
        if entity_type not in ids_by_type:
            raise RuntimeError(f"No synthetic IDs available for {entity_type} simple filters")
        selected.append((query, field, values, kind in link_types))

    def validate_response(response: Any, entity_type: str) -> None:
        """Prevent unrelated records from being retained if the scope is ignored."""
        if response.status != 200:
            return
        data = response.json().get("data")
        if not isinstance(data, list) or any(row["id"] not in ids_by_type[entity_type] for row in data):
            raise RuntimeError(f"REST simple filter escaped its synthetic {entity_type} scope")

    for entity_type in {item[0]["kwargs"]["entity_type"] for item in selected}:
        ids = ",".join(str(item) for item in sorted(ids_by_type[entity_type]))
        response = client.raw("GET", f"/entity/{_entity_path(entity_type)}", query=[
            ("filter[id]", ids), ("fields", "id"),
        ])
        if response.status != 200:
            raise RuntimeError(f"Could not verify the synthetic {entity_type} filter scope")
        validate_response(response, entity_type)

    cases = CaptureCases()
    for query, field, values, is_link in selected:
        entity_type = query["kwargs"]["entity_type"]
        ids = ",".join(str(item) for item in sorted(ids_by_type[entity_type]))
        response = client.raw("GET", f"/entity/{_entity_path(entity_type)}", query=[
            ("filter[id]", ids), (f"filter[{field}]", simple_filter_value(values)), ("fields", "id"),
        ])
        validate_response(response, entity_type)
        cases.append({
            "query_id": query["query_id"],
            "field_type": query.get("field_type"),
            "operator": query.get("operator") or query["kwargs"]["filters"][1][1],
            "link_field": is_link,
        })
    check_public_data(cases, private_values)
    return cases


def capture_rest_auth(
    client: RestShotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
    *, slow: bool = False,
) -> list[dict[str, Any]]:
    """Capture grants and bearer validation; optionally wait for a token to expire."""
    setup = rpc_setup_client(client, setup_client)
    login, password = client.config.user_login, client.config.user_password
    if not login or not password:
        raise ValueError("REST authentication capture requires login and password credentials")
    suffix = uuid4().hex
    user_login = f"fake_sg_rest_sudo_{suffix}"
    user_data = {
        "login": user_login, "firstname": "Synthetic", "lastname": "REST Sudo", "sg_status_list": "act",
    }
    user = setup.create("HumanUser", user_data)
    retired = False
    try:
        session_token = setup.get_session_token()
        if not session_token:
            raise RuntimeError("The reference did not issue an RPC session token")
        cases = CaptureCases()

        def claim_shapes(token: str) -> dict[str, Any]:
            """Record JWT claim names and types, never their potentially private values."""
            payload = token.split(".")[1]
            claims = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))

            def shape(value: Any) -> Any:
                """Describe nested claim types without retaining claim contents."""
                if isinstance(value, dict):
                    return {key: shape(item) for key, item in sorted(value.items())}
                if isinstance(value, list):
                    return [shape(item) for item in value]
                return type(value).__name__

            return {"claims": f"<claims:{','.join(sorted(claims))}>", "shape": shape(claims)}

        def grant(
            label: str, values: dict[str, str], *, expect_success: bool = False,
            form_bindings: dict[str, str] | None = None,
            response_bindings: dict[str, str] | None = None,
        ) -> dict[str, Any]:
            """Record a token grant and return its decoded response for dependent grants."""
            response = client.raw(
                "POST", "/auth/access_token", authenticated=False,
                headers={"Content-Type": "application/x-www-form-urlencoded"},
                body=urlencode(values).encode("utf-8"),
            )
            body = response.json()
            case: dict[str, Any] = {"label": label}
            if expect_success:
                if response.status != 200:
                    client._raise_rest_error(response)
                case["access_claims"] = claim_shapes(body["access_token"])
                case["refresh_claims"] = claim_shapes(body["refresh_token"])
            if form_bindings or response_bindings:
                case["bindings"] = {}
                if form_bindings:
                    case["bindings"]["form"] = form_bindings
                if response_bindings:
                    case["bindings"]["response"] = response_bindings
            cases.append(case)
            return body

        password_grant = {"grant_type": "password", "username": login, "password": password}
        password_bindings = {"username": "<login>", "password": "<password>"}
        grant("password", password_grant, expect_success=True, form_bindings=password_bindings)
        refreshed = grant("refresh", {
            "grant_type": "refresh_token", "refresh_token": client.refresh_token,
        }, expect_success=True, form_bindings={"refresh_token": "<client_refresh_token>"},
            response_bindings={"refresh_token": "<rotated_refresh_token>"})
        cases[-1]["refresh_changed"] = refreshed["refresh_token"] != client.refresh_token
        cases[-1]["access_changed"] = refreshed["access_token"] != client.access_token
        grant("refresh_reuse", {
            "grant_type": "refresh_token", "refresh_token": client.refresh_token,
        }, form_bindings={"refresh_token": "<client_refresh_token>"})
        grant("refresh_rotation", {
            "grant_type": "refresh_token", "refresh_token": refreshed["refresh_token"],
        }, expect_success=True, form_bindings={"refresh_token": "<rotated_refresh_token>"})
        grant("session_token", {"grant_type": "session_token", "session_token": session_token},
              expect_success=True, form_bindings={"session_token": "<session_token>"})
        sudo_bindings = {**password_bindings, "scope": "sudo_as_login:<sudo_login>"}
        grant("sudo_valid", {**password_grant, "scope": f"sudo_as_login:{user_login}"},
              expect_success=True, form_bindings=sudo_bindings)
        retirement_result = setup.delete("HumanUser", user["id"])
        retired = True
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace is not None:
            cases._request_sequence = trace.sequence
        grant("sudo_retired", {**password_grant, "scope": f"sudo_as_login:{user_login}"},
              form_bindings=sudo_bindings)
        grant("sudo_unknown", {**password_grant, "scope": f"sudo_as_login:fake_sg_missing_{suffix}"},
              form_bindings=password_bindings)
        for label, values in (
            ("missing_grant", {}),
            ("unknown_grant", {"grant_type": "fake_sg_unknown"}),
            ("invalid_scope", {"grant_type": "password", "scope": "fake_sg_unknown"}),
            ("missing_username", {"grant_type": "password", "password": "synthetic"}),
            ("missing_password", {"grant_type": "password", "username": "fake_sg_missing"}),
            ("bad_password", {"grant_type": "password", "username": "fake_sg_missing", "password": "synthetic"}),
            ("bad_script", {"grant_type": "client_credentials", "client_id": "fake_sg_missing", "client_secret": "synthetic"}),
            ("bad_session", {"grant_type": "session_token", "session_token": "fake_sg_invalid"}),
            ("bad_refresh", {"grant_type": "refresh_token", "refresh_token": "fake_sg_invalid"}),
        ):
            form_bindings = {
                key: value for key, value in values.items()
                if key in {"password", "client_id", "client_secret", "session_token", "refresh_token"}
            }
            grant(label, values, form_bindings=form_bindings)
        script_name = os.environ.get("SHOTGUN_SCRIPT_NAME")
        api_key = os.environ.get("SHOTGUN_API_KEY")
        if script_name and api_key:
            grant("script", {
                "grant_type": "client_credentials", "client_id": script_name, "client_secret": api_key,
            }, expect_success=True, form_bindings={"client_id": "<script_name>", "client_secret": "<api_key>"})
        for label, authorization in (
            ("bearer_missing", None),
            ("bearer_invalid", "Bearer fake_sg_invalid"),
            ("bearer_basic", "Basic fake_sg_invalid"),
            ("bearer_lowercase", f"bearer {client.access_token}"),
            ("bearer_extra", f"Bearer {client.access_token} extra"),
            ("bearer_valid", f"Bearer {client.access_token}"),
        ):
            headers = {"Authorization": authorization} if authorization is not None else {}
            client.raw("GET", "/entity/assets/999999999", headers=headers, authenticated=False)
            case = {"label": label}
            if authorization is not None:
                replay_authorization = {
                    "bearer_invalid": "Bearer fake_sg_invalid",
                    "bearer_basic": "Basic fake_sg_invalid",
                    "bearer_lowercase": "bearer <client_access_token>",
                    "bearer_extra": "Bearer <client_access_token> extra",
                    "bearer_valid": "Bearer <client_access_token>",
                }[label]
                case["bindings"] = {"headers": {"Authorization": replay_authorization}}
            cases.append(case)
        if slow:
            expiring = grant(
                "expired_token_grant", password_grant, expect_success=True, form_bindings=password_bindings,
                response_bindings={"access_token": "<expired_access_token>"},
            )
            lifetime = expiring["expires_in"]
            if not isinstance(lifetime, int) or isinstance(lifetime, bool) or lifetime < 1:
                raise ValueError("Reference token grant returned an invalid expires_in")
            sleep(lifetime + 1)
            response = client.raw(
                "GET", "/entity/assets/999999999",
                headers={"Authorization": f"Bearer {expiring['access_token']}"},
                authenticated=False,
            )
            if response.status != 401:
                raise RuntimeError(f"Expired bearer token returned HTTP {response.status}, not 401")
            cases.append({"label": "bearer_expired", "bindings": {
                "headers": {"Authorization": "Bearer <expired_access_token>"},
                "wait_for_expiry": "expired_token_grant",
            }})
        if trace is not None:
            trace.remember_entity(user, "HumanUser")
            cases[0]["setup"] = trace.normalize([
                rest_create_setup(user, user_data),
                {"method": "get_session_token", "kwargs": {}, "result": "<session_token>"},
            ])
            cases[0]["setup"][0]["bindings"] = {"login": "<sudo_login>"}
            retired_case = next(case for case in cases if case["label"] == "sudo_retired")
            retired_case["setup"] = trace.normalize([{
                "method": "delete", "kwargs": {"entity_type": "HumanUser", "entity_id": user["id"]},
                "result": retirement_result,
            }])
        check_public_data(cases, [*private_values, session_token, user_login, api_key, script_name])
        return cases
    finally:
        if not retired:
            setup.delete("HumanUser", user["id"])


def capture_rest_records(client: RestShotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture record envelopes, relationships, writes, and batch rollback on disposable records."""
    project_data = {"name": f"synthetic rest records {uuid4().hex}"}
    project = client.create("Project", project_data)
    active_assets: list[int] = []
    attachment_id = None
    cases = None
    try:
        asset_data = {"project": entity_link(project), "code": f"synthetic records {uuid4().hex}"}
        asset = client.create("Asset", asset_data)
        active_assets.append(asset["id"])
        asset_path = f"/entity/assets/{asset['id']}"
        cases = CaptureCases()
        trace = _ACTIVE_REQUEST_TRACE.get()

        def request(label: str, method: str, path: str, **kwargs: Any) -> Any:
            """Record one HTTP exchange and its protocol outcome."""
            response = client.raw(method, path, **kwargs)
            if label in {"list_default", "list_all_fields"} and response.status == 200:
                if any(row["id"] != asset["id"] for row in response.json()["data"]):
                    raise RuntimeError("REST record list escaped its synthetic Asset scope")
            cases.append({"label": label})
            return response

        scope = [("filter[id]", str(asset["id"]))]
        request("list_default", "GET", "/entity/assets", query=scope)
        request("list_all_fields", "GET", "/entity/assets", query=[*scope, ("fields", "*")])
        request("single_default", "GET", asset_path)
        request("single_all_fields", "GET", asset_path, query=[("fields", "*")])
        request("direct_and_dotted", "GET", asset_path, query=[
            ("fields", "code,project,shots,project.Project.code,project.Project.created_by,shots.Shot.code"),
        ])
        for field in ("project", "shots", "code", "sg_fake_sg_no_such_field"):
            request(f"relationship_{field}", "GET", f"{asset_path}/relationships/{field}")
        request("relationship_missing_record", "GET", "/entity/assets/999999999/relationships/project")
        request("file_non_file", "GET", f"{asset_path}/code")
        file_bytes = b"synthetic REST record attachment"
        with TemporaryDirectory() as directory:
            path = Path(directory) / "synthetic.txt"
            path.write_bytes(file_bytes)
            attachment_id = client.upload("Asset", asset["id"], str(path), field_name="sg_creative_brief")
        if trace:
            trace.remember_entity({"type": "Attachment", "id": attachment_id}, "Attachment")
            cases._request_sequence = trace.sequence
        for alt in (None, "original", "thumbnail", "invalid"):
            query = [("alt", alt)] if alt else None
            request(f"file_{alt or 'default'}", "GET", f"{asset_path}/sg_creative_brief", query=query)

        for label, query in (("create_default", None), ("create_empty_fields", [("options[fields]", "")])):
            response = client.raw("POST", "/entity/assets", query=query, json_body={
                "code": f"synthetic rest create {uuid4().hex}", "project": entity_link(project),
            })
            if response.status != 201:
                client._raise_rest_error(response)
            created = response.json()["data"]
            active_assets.append(created["id"])
            if trace:
                trace.remember_entity(created, "Asset")
            cases.append({"label": label})
        request("update_default", "PUT", asset_path, json_body={"description": "synthetic update"})
        request("update_empty", "PUT", asset_path, json_body={})
        request("update_empty_fields", "PUT", asset_path, query=[("options[fields]", "")], json_body={
            "description": "synthetic empty fields",
        })
        batch_create = client.raw("POST", "/entity/_batch", json_body={"requests": [{
            "request_type": "create", "entity": "Asset",
            "data": {"project": entity_link(project), "code": f"synthetic batch {uuid4().hex}"},
        }]})
        if not 200 <= batch_create.status < 300:
            client._raise_rest_error(batch_create)
        batch_asset = batch_create.json()["data"][0]["data"]
        active_assets.append(batch_asset["id"])
        if trace:
            trace.remember_entity(batch_asset, "Asset")
        cases.append({"label": "batch_create"})
        request("batch_update", "POST", "/entity/_batch", json_body={"requests": [{
            "request_type": "update", "entity": "Asset", "record_id": batch_asset["id"],
            "data": {"description": "synthetic batch update"},
        }]})
        batch_delete = request("batch_delete", "POST", "/entity/_batch", json_body={"requests": [{
            "request_type": "delete", "entity": "Asset", "record_id": batch_asset["id"],
        }]})
        if not 200 <= batch_delete.status < 300:
            client._raise_rest_error(batch_delete)
        active_assets.remove(batch_asset["id"])
        rollback_code = f"synthetic_rollback_{uuid4().hex}"
        request("batch_rollback", "POST", "/entity/_batch", json_body={"requests": [
            {"request_type": "create", "entity": "Asset", "data": {
                "project": entity_link(project), "code": rollback_code,
            }},
            {"request_type": "update", "entity": "Asset", "record_id": 999999999,
             "data": {"code": "synthetic invalid update"}},
        ]})
        rollback_read = client.raw("GET", "/entity/assets", query=[
            ("filter[code]", rollback_code), ("fields", "code"),
        ])
        if rollback_read.status != 200:
            client._raise_rest_error(rollback_read)
        for row in rollback_read.json()["data"]:
            if row["attributes"]["code"] != rollback_code:
                raise RuntimeError("Rollback verification returned an unrelated Asset")
            active_assets.append(row["id"])
        cases.append({"label": "batch_rollback_read"})
        deletion = request("delete_first", "DELETE", asset_path)
        if not 200 <= deletion.status < 300:
            client._raise_rest_error(deletion)
        active_assets.remove(asset["id"])
        request("delete_second", "DELETE", asset_path)
        request("revive_missing", "POST", asset_path)
        request("revive_false", "POST", asset_path, query=[("revive", "false")])
        revival = request("revive_first", "POST", asset_path, query=[("revive", "true")])
        if not 200 <= revival.status < 300:
            client._raise_rest_error(revival)
        active_assets.append(asset["id"])
        request("revive_second", "POST", asset_path, query=[("revive", "true")])
        if trace:
            for entity in (project, asset):
                trace.remember_entity(entity, entity["type"])
            cases[0]["setup"] = trace.normalize([
                rest_create_setup(project, project_data),
                rest_create_setup(asset, asset_data),
            ])
            file_case = next(case for case in cases if case["label"] == "file_default")
            file_case["setup"] = trace.normalize([{
                "method": "upload",
                "kwargs": {"entity_type": "Asset", "entity_id": asset["id"],
                           "field_name": "sg_creative_brief"},
                "file": {"name": "synthetic.txt", "bytes": file_bytes},
                "result": {"type": "Attachment", "id": attachment_id},
            }])
        check_public_data(cases, private_values)
        return cases
    finally:
        if attachment_id is not None:
            client.delete("Attachment", attachment_id)
        for entity_id in active_assets:
            client.delete("Asset", entity_id)
        client.delete("Project", project["id"])
        if cases is not None:
            cases.finish_rest_teardown()


def capture_rest_uploads(client: RestShotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture upload initiation, signed transfer, completion, and rejection cases."""
    project_data = {"name": f"synthetic rest uploads {uuid4().hex}"}
    project = client.create("Project", project_data)
    asset = None
    cases = None
    try:
        asset_data = {"project": entity_link(project), "code": f"synthetic uploads {uuid4().hex}"}
        asset = client.create("Asset", asset_data)
        cases = CaptureCases()
        for label, field, filename, content in (
            ("attachment", "sg_creative_brief", "synthetic.txt", b"synthetic REST upload"),
            ("image", "image", "synthetic.png", base64.b64decode(PIXEL_PNG)),
            ("filmstrip", "filmstrip_image", "synthetic.png", base64.b64decode(PIXEL_PNG)),
        ):
            endpoint = f"/entity/assets/{asset['id']}/{field}/_upload"
            started = client.raw("GET", endpoint, query=[("filename", filename)])
            if started.status != 200:
                client._raise_rest_error(started)
            info = started.json()["data"]
            upload_url = urlsplit(started.json()["links"]["upload"])
            signed_path = upload_url.path + ("?" + upload_url.query if upload_url.query else "")
            cases.append({"label": f"{label}/start", "upload_binding": {"capture": "start"}})
            if label == "attachment":
                query = parse_qsl(upload_url.query, keep_blank_values=True)
                for case, key, value in (
                    ("bad_signature", "signature", "fake_sg_invalid"),
                    ("expired", "expiration", "1"),
                ):
                    if not any(name.lower() == key for name, _ in query):
                        raise RuntimeError(f"Upload URL is missing {key}")
                    changed = [(name, value if name.lower() == key else item) for name, item in query]
                    client.raw("PUT", upload_url.path + "?" + urlencode(changed), body=content,
                               headers={"Content-Type": "application/octet-stream"})
                    cases.append({
                        "label": case, "body_bytes": content,
                        "upload_binding": {"query_overrides": {key: value}},
                    })
                multipart_body = b"--synthetic--\r\n"
                client.raw("PUT", signed_path, body=multipart_body, headers={
                    "Content-Type": "multipart/form-data; boundary=synthetic",
                })
                cases.append({"label": "multipart", "body_bytes": multipart_body})
                for missing_label, missing in (
                    ("empty", {}), ("upload_info_only", {"upload_info": {}}),
                    ("upload_data_only", {"upload_data": {}}),
                ):
                    client.raw("POST", endpoint, json_body=missing)
                    cases.append({"label": f"missing_completion_{missing_label}"})
            transferred = client.raw(
                "PUT", signed_path, body=content, headers={"Content-Type": "application/octet-stream"},
            )
            if transferred.status != 200:
                client._raise_rest_error(transferred)
            info.update(transferred.json()["data"])
            cases.append({
                "label": f"{label}/transfer", "body_bytes": content,
                "upload_binding": {"capture": "transfer"},
            })
            completed = client.raw("POST", endpoint, json_body={"upload_info": info, "upload_data": {}})
            if not 200 <= completed.status < 300:
                client._raise_rest_error(completed)
            cases.append({"label": f"{label}/complete", "upload_binding": {"apply_upload_info": True}})
        for label, method, suffix, kwargs in (
            ("default/start", "GET", "/_upload", {"query": [("filename", "synthetic.txt")]}),
            ("default/transfer", "PUT", "/_upload", {
                "body": b"synthetic REST upload", "headers": {"Content-Type": "application/octet-stream"},
            }),
            ("default/complete", "POST", "/_upload", {"json_body": {}}),
            ("default/multipart", "GET", "/_upload/multipart", {}),
            ("default/multipart_abort", "POST", "/_upload/multipart_abort", {"json_body": {}}),
            ("attachment/multipart", "GET", "/sg_creative_brief/_upload/multipart", {}),
            ("attachment/multipart_abort", "POST", "/sg_creative_brief/_upload/multipart_abort", {
                "json_body": {},
            }),
        ):
            client.raw(method, f"/entity/assets/{asset['id']}{suffix}", **kwargs)
            case = {"label": label}
            if "body" in kwargs:
                case["body_bytes"] = kwargs["body"]
            cases.append(case)
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace is not None:
            for entity in (project, asset):
                trace.remember_entity(entity, entity["type"])
            cases[0]["setup"] = trace.normalize([
                rest_create_setup(project, project_data),
                rest_create_setup(asset, asset_data),
            ])
        check_public_data(cases, private_values)
        return cases
    finally:
        if asset is not None:
            attachments = client.find("Attachment", [["attachment_links", "is", entity_link(asset)]], ["id"])
            for attachment in attachments:
                client.delete("Attachment", attachment["id"])
            client.delete("Asset", asset["id"])
        client.delete("Project", project["id"])
        if cases is not None:
            cases.finish_rest_teardown()


def capture_rest_schema(client: RestShotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture schema reads and the lifecycle of a disposable custom Asset field."""
    cases = CaptureCases()
    field_name = None
    retired = False
    try:
        for label, path in (("entity", "/schema/assets"), ("fields", "/schema/assets/fields")):
            response = redacted_rest_raw(client, "GET", path)
            if response.status != 200:
                client._raise_rest_error(response)
            cases.append({"label": label})
        suffix = uuid4().hex[:12]
        response = client.raw("POST", "/schema/assets/fields", json_body={
            "data_type": "text",
            "properties": [{"property_name": "name", "value": f"synthetic REST schema fsg{suffix}"}],
        })
        if not 200 <= response.status < 300:
            client._raise_rest_error(response)
        candidate = unquote(urlsplit(response.json()["links"]["self"]).path.rsplit("/", 1)[-1])
        if not candidate.startswith("sg_synthetic_rest_schema_") or suffix not in candidate:
            raise RuntimeError("The created schema field did not have the expected synthetic name")
        field_name = candidate
        cases.append({
            "label": "create",
            "schema_binding": {"entity_type": "Asset", "name_prefix": "sg_synthetic_rest_schema_fsg"},
        })
        path = f"/schema/assets/fields/{quote(field_name, safe='')}"
        response = client.raw("GET", path)
        if response.status != 200:
            client._raise_rest_error(response)
        cases.append({"label": "read"})
        response = client.raw("PUT", path, json_body={
            "properties": [{"property_name": "description", "value": "synthetic REST schema update"}],
        })
        if not 200 <= response.status < 300:
            client._raise_rest_error(response)
        cases.append({"label": "update"})
        response = client.raw("DELETE", path)
        if not 200 <= response.status < 300:
            client._raise_rest_error(response)
        retired = True
        cases.append({"label": "delete"})
        response = client.raw("POST", path, query=[("revive", "true")])
        if not 200 <= response.status < 300:
            client._raise_rest_error(response)
        retired = False
        cases.append({"label": "revive"})
        check_public_data(cases, private_values)
        return cases
    finally:
        if field_name is not None and not retired:
            client.schema_field_delete("Asset", field_name)
        cases.finish_rest_teardown()


def capture_rest_site(
    client: RestShotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture site endpoint faults and synthetic project access without retaining site preferences."""
    setup = rpc_setup_client(client, setup_client)
    project_data = {"name": f"synthetic rest site {uuid4().hex}"}
    project = client.create("Project", project_data)
    user = page = None
    page_retired = False
    cases = None
    try:
        user_data = {
            "login": f"fake_sg_rest_site_{uuid4().hex}", "firstname": "Synthetic",
            "lastname": "REST Site", "sg_status_list": "dis",
        }
        user = client.create("HumanUser", user_data)
        page_data = {
            "project": entity_link(project), "name": f"synthetic rest page {uuid4().hex}", "entity_type": "Shot",
        }
        page = client.create("Page", page_data)
        retired = client.delete("Page", page["id"])
        page_retired = True
        cases = CaptureCases()
        info = redacted_rest_raw(client, "GET", "/")
        if info.status != 200:
            client._raise_rest_error(info)
        info_data = info.json()["data"]
        cases.append({
            "label": "info", "keys": sorted(info_data), "api_version": info_data["api_version"],
        })
        spec = redacted_rest_raw(client, "GET", "/spec.json", authenticated=False)
        if spec.status != 200:
            client._raise_rest_error(spec)
        cases.append({
            "label": "spec", "sha256": hashlib.sha256(spec.body).hexdigest(),
            "paths": sorted(spec.json()["paths"]),
        })
        schema = redacted_rest_raw(client, "GET", "/schema")
        if schema.status != 200:
            client._raise_rest_error(schema)
        cases.append({"label": "schema"})
        requests: list[tuple[str, str, str, dict[str, Any]]] = [
            ("preferences_unknown", "GET", "/preferences", {"query": [("prefs", "fake_sg_unknown_preference")]}),
            ("preferences_update", "PUT", "/preferences/update", {"json_body": {}}),
            ("license", "GET", "/license_info", {}),
            ("subscriptions_read", "GET", "/subscription_seat/user_subscriptions", {}),
            ("subscriptions_create", "POST", "/subscription_seat/user_subscriptions", {"json_body": {}}),
            ("transcode_missing", "POST", "/transcode/attachment_metadata/999999999", {"json_body": {}}),
            ("retired_page_export", "GET", f"/exports/page/{page['id']}.csv", {}),
            ("project_last_accessed", "PUT", f"/entity/projects/{project['id']}/_update_last_accessed", {
                "json_body": {"user_id": user["id"]},
            }),
            ("project_last_accessed_missing_user", "PUT", f"/entity/projects/{project['id']}/_update_last_accessed", {
                "json_body": {},
            }),
            ("schedule_missing_dates", "GET", "/schedule/work_day_rules", {}),
            ("schedule_invalid_update", "PUT", "/schedule/work_day_rules", {"json_body": {}}),
            ("schedule_update", "PUT", "/schedule/work_day_rules", {"json_body": {
                "date": "2026-12-09", "working": False, "description": "synthetic REST site",
                "project_id": project["id"],
            }}),
            ("hierarchy_expand_invalid", "POST", "/hierarchy/_expand", {"json_body": {}}),
            ("hierarchy_search_invalid", "POST", "/hierarchy/_search", {"json_body": {}}),
            ("follow_invalid", "POST", f"/entity/human_users/{user['id']}/follow", {"json_body": {}}),
            ("unfollow_invalid", "PUT", f"/entity/projects/{project['id']}/unfollow", {"json_body": {}}),
            ("following_invalid", "GET", f"/entity/human_users/{user['id']}/following", {
                "query": [("project_id", "not-an-id")],
            }),
        ]
        for label, method, path, kwargs in requests:
            response = client.raw(method, path, **kwargs)
            if label == "preferences_unknown" and response.status == 200 and response.json().get("data"):
                raise RuntimeError("Unknown preferences query returned site data")
            cases.append({"label": label})
        redacted_rest_raw(client, "GET", "/schedule/work_day_rules", query=[
            ("start_date", "2026-12-09"), ("end_date", "2026-12-09"), ("project_id", str(project["id"])),
        ])
        cases.append({"label": "schedule_read"})
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace is not None:
            for entity in (project, user, page):
                trace.remember_entity(entity, entity["type"])
            cases[0]["setup"] = trace.normalize([
                rest_create_setup(project, project_data),
                rest_create_setup(user, user_data),
                rest_create_setup(page, page_data),
                {"method": "delete", "kwargs": {"entity_type": "Page", "entity_id": page["id"]},
                 "result": retired},
            ])
        check_public_data(cases, private_values)
        return cases
    finally:
        if page is not None and not page_retired:
            client.delete("Page", page["id"])
        if user is not None:
            client.delete("HumanUser", user["id"])
        trace = _ACTIVE_REQUEST_TRACE.get()
        if cases is not None:
            cases.finish_rest_teardown()
        retire_calendar_rules(setup, "project", entity_link(project))
        if cases and trace is not None and trace.rest:
            cases[-1].setdefault("teardown", []).append(trace.normalize({
                "method": "retire_calendar_rules",
                "kwargs": {"owner_field": "project", "owner": entity_link(project)},
            }))
        client.delete("Project", project["id"])
        if cases is not None:
            cases.finish_rest_teardown()


def rest_entity_metadata(client: RestShotgun, setup_client: Shotgun | None) -> tuple[dict, dict]:
    """Fetch routable types and canonical JavaScript names without persisting site schema data."""
    setup = rpc_setup_client(client, setup_client)
    token = setup.get_session_token()
    if not token:
        raise RuntimeError("The reference did not issue an RPC session token")
    request = Request(client.base_url.rstrip("/") + "/page/reload_schema", headers={
        "Cookie": f"_session_id={token}",
    })
    with urlopen(request, context=client._ssl_context) as response:
        javascript = json.load(response)["schema"]["entity_types"]
    response = redacted_rest_raw(client, "GET", "/schema")
    if response.status != 200:
        client._raise_rest_error(response)
    return response.json()["data"], javascript


def redacted_rest_raw(client: RestShotgun, method: str, path: str, **kwargs: Any) -> Any:
    """Record a request's status while discarding unrelated source schema or record values."""
    recorder = REST_EXCHANGE_RECORDER.get()
    if recorder is None:
        return client.raw(method, path, **kwargs)

    def redact(exchange: dict[str, Any]) -> None:
        """Retain protocol metadata but not the source response body."""
        exchange["response"]["body"] = "<site-data>"
        recorder(exchange)

    token = REST_EXCHANGE_RECORDER.set(redact)
    try:
        return client.raw(method, path, **kwargs)
    finally:
        REST_EXCHANGE_RECORDER.reset(token)


def capture_rest_entity_path_forms(
    client: RestShotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture accepted and rejected entity path spellings without storing source schema."""
    routable, javascript = rest_entity_metadata(client, setup_client)
    cases = CaptureCases()
    for kind in sorted(routable):
        metadata = javascript[kind]
        singular = metadata["name_underscored"]
        plural = metadata["name_pluralized_underscored"]
        forms = (
            ("exact", kind), ("singular", singular), ("plural", plural),
            ("upper", plural.upper()), ("lower_camel", kind[0].lower() + kind[1:]),
            ("spaced", plural.replace("_", " ")), ("dashed", plural.replace("_", "-")),
        )
        for label, form in forms:
            response = redacted_rest_raw(client, "GET", f"/schema/{quote(form, safe='')}")
            cases.append({"entity_type": kind, "form": form, "variant": label, "status": response.status})
    for form in (
        "event_log_entrys", "event_log_entry_s", "softwares", "statuss", "human_userses",
        "workdayrule", "AppWelcome", "Banner", "CustomEntity01",
    ):
        response = redacted_rest_raw(client, "GET", f"/schema/{quote(form, safe='')}")
        cases.append({"entity_type": None, "form": form, "variant": "edge", "status": response.status})
    check_public_data(cases, private_values)
    return cases


def capture_rest_entity_link_mismatches(
    client: RestShotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> dict[str, Any]:
    """Check record link plurals while discarding every source record's data and ID."""
    routable, javascript = rest_entity_metadata(client, setup_client)
    checked = CaptureCases()
    mismatches = []
    for kind in sorted(routable):
        plural = javascript[kind]["name_pluralized_underscored"]
        response = redacted_rest_raw(client, "GET", f"/entity/{quote(plural, safe='')}", query=[
            ("page[size]", "1"),
        ])
        if response.status != 200:
            raise RuntimeError(f"Could not inspect {kind} record links: HTTP {response.status}")
        records = response.json()["data"]
        actual = None
        if records:
            path = urlsplit(records[0]["links"]["self"]).path
            match = re.search(r"/entity/([^/]+)/\d+$", path)
            if not match:
                raise ValueError(f"Unexpected self link for {kind}")
            actual = match.group(1)
            if actual != plural:
                mismatches.append({"entity_type": kind, "expected": plural, "actual": actual})
        checked.append({"entity_type": kind, "has_record": bool(records), "matches": actual == plural if records else None})
    result = {"checked": checked, "mismatches": mismatches}
    check_public_data(result, private_values)
    return result


def capture_rest_custom_entity_paths(
    client: RestShotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Temporarily enable unused custom entities and capture their REST path forms."""
    setup = rpc_setup_client(client, setup_client)
    session = setup.get_session_token()
    if not session:
        raise RuntimeError("The reference did not issue an RPC session token")
    cookie = {"Cookie": f"_session_id={session}"}

    def preferences() -> dict[str, Any]:
        """Read current preferences solely to choose and restore custom-entity flags."""
        request = Request(client.base_url.rstrip("/") + "/preferences/get_prefs", headers=cookie)
        with urlopen(request, context=client._ssl_context) as response:
            return json.load(response)["prefs"]

    def set_preference(name: str, value: str) -> None:
        """Change one custom-entity flag and confirm its actual saved value."""
        request = Request(
            client.base_url.rstrip("/") + "/preferences/update_prefs",
            data=urlencode({"pref_type": "site", name: value}).encode("utf-8"),
            headers=cookie, method="POST",
        )
        with urlopen(request, context=client._ssl_context) as response:
            response.read()
        if preferences()[name]["value"] != value:
            raise RuntimeError(f"Could not set custom entity preference {name}")

    original = preferences()
    selections = []
    for prefix in ("custom_entity", "custom_non_project_entity"):
        candidates = [
            f"use_{prefix}{index:02d}s" for index in range(1, 100)
            if f"use_{prefix}{index:02d}s" in original
            and original[f"use_{prefix}{index:02d}s"]["value"] == "no"
        ]
        if not candidates:
            raise RuntimeError(f"No unused {prefix} preference is available")
        selections.append((prefix, candidates))

    project_data = {"name": f"synthetic custom entity {uuid4().hex}"}
    project = client.create("Project", project_data)
    cases = CaptureCases()
    try:
        for prefix, candidates in selections:
            captured = False
            for name in candidates:
                index = name.removeprefix(f"use_{prefix}").removesuffix("s")
                kind = ("CustomEntity" if prefix == "custom_entity" else "CustomNonProjectEntity") + index
                entity = None
                retired = False
                try:
                    set_preference(name, "yes")
                    active = setup.find(kind, [], ["id"], limit=1)
                    retired_records = setup.find(kind, [], ["code"], retired_only=True)
                    if active or any(
                        not isinstance(record.get("code"), str)
                        or not record["code"].startswith("synthetic custom ")
                        for record in retired_records
                    ):
                        continue
                    data: dict[str, Any] = {"code": f"synthetic custom {uuid4().hex}"}
                    if prefix == "custom_entity":
                        data["project"] = entity_link(project)
                    entity = setup.create(kind, data)
                    if not setup.delete(kind, entity["id"]):
                        raise RuntimeError(f"Could not retire synthetic {kind} record")
                    retired = True
                    trace = _ACTIVE_REQUEST_TRACE.get()
                    if trace:
                        trace.remember_entity(project, "Project")
                        trace.remember_entity(entity, kind)
                        cases._request_sequence = trace.sequence
                    first_case = len(cases)
                    singular = name.removeprefix("use_").removesuffix("s")
                    plural = name.removeprefix("use_")
                    for variant, form in (
                        ("exact", kind), ("singular", singular), ("plural", plural),
                        ("upper", plural.upper()), ("lower_camel", kind[0].lower() + kind[1:]),
                        ("spaced", plural.replace("_", " ")), ("dashed", plural.replace("_", "-")),
                    ):
                        response = redacted_rest_raw(client, "GET", f"/schema/{quote(form, safe='')}")
                        cases.append({"entity_type": kind, "form": form, "variant": variant, "status": response.status})
                    if trace:
                        initial_setup = [rest_create_setup(project, project_data)] if first_case == 0 else []
                        cases[first_case]["setup"] = trace.normalize([
                            *initial_setup,
                            {"method": "set_site_preference", "kwargs": {"name": name, "value": "yes"}},
                            rest_create_setup(entity, data),
                            {"method": "delete", "kwargs": {"entity_type": kind, "entity_id": entity["id"]},
                             "result": True},
                        ])
                        cases[-1]["teardown"] = [{
                            "method": "set_site_preference",
                            "kwargs": {"name": name, "value": original[name]["value"]},
                        }]
                    captured = True
                finally:
                    try:
                        if entity is not None and not retired:
                            setup.delete(kind, entity["id"])
                    finally:
                        set_preference(name, original[name]["value"])
                if captured:
                    break
            if not captured:
                raise RuntimeError(f"No empty {prefix} entity type is available")
        check_public_data(cases, private_values)
        return cases
    finally:
        client.delete("Project", project["id"])
        cases.finish_rest_teardown()


class CaptureRequestTrace:
    """Keep the most recent top-level Shotgun call while one capture runs."""

    def __init__(
        self, private_values: list[str | None], *, rest: bool = False,
        caller_values: list[str] | None = None, caller_id: int | None = None,
    ) -> None:
        """Start a trace and remember secrets that must not enter the fixture."""
        self.private_values = [value for value in private_values if value]
        self.rest = rest
        self.caller_values = [value for value in (caller_values or []) if value]
        self.sequence = 0
        self.latest_request: dict[str, Any] | None = None
        self.requests: list[dict[str, Any]] = []
        self.active_frames: set[int] = set()
        self.root_frame: int | None = None
        self.root_request: dict[str, Any] | None = None
        self.dynamic_ids: dict[tuple[str, int], str] = {}
        self.synthetic_values: dict[str, str] = {}
        self.rest_entity_paths: dict[str, str] = {"projects": "Project"}
        if rest and caller_id is not None:
            self.dynamic_ids[("HumanUser", caller_id)] = "<caller_id>"
            self.rest_entity_paths["human_users"] = "HumanUser"
            self.rest_entity_paths["HumanUser"] = "HumanUser"
        self.entity_count = 0
        self.case_requests: dict[str, list[dict[str, Any]]] = {}
        self.case_exchanges: dict[str, list[dict[str, Any]]] = {}
        self.section_setup: list[dict[str, Any]] = []
        self.rest_exchanges: list[tuple[int, dict[str, Any]]] = []
        self.upload_timestamps: set[str] = set()
        self.synthetic_prefixes: set[str] = set()

    def profile(self, frame: Any, event: str, value: Any) -> None:
        """Capture arguments from public Shotgun methods and note created record IDs."""
        frame_id = id(frame)
        if event == "call":
            client = frame.f_locals.get("self")
            method = frame.f_code.co_name
            member = getattr(type(client), method, None)
            if (
                not isinstance(client, _SHOTGUN_CLIENT_TYPE)
                or method.startswith("_")
                or not callable(member)
            ):
                return
            if not self.active_frames:
                request = self.request_from_frame(frame, method)
                self.latest_request = request
                self.sequence += 1
                self.requests.append(request)
                self.root_frame = frame_id
                self.root_request = request
            self.active_frames.add(frame_id)
        elif event == "return" and frame_id in self.active_frames:
            if frame_id == self.root_frame and self.root_request:
                self.remember_created(self.root_request, value)
                self.root_frame = None
                self.root_request = None
            self.active_frames.remove(frame_id)

    def request_from_frame(self, frame: Any, method: str) -> dict[str, Any]:
        """Copy the bound arguments for one public Shotgun method call."""
        client = frame.f_locals["self"]
        signature = inspect.signature(getattr(type(client), method))
        kwargs: dict[str, Any] = {}
        for parameter in list(signature.parameters.values())[1:]:
            if parameter.kind in {
                inspect.Parameter.VAR_POSITIONAL,
                inspect.Parameter.VAR_KEYWORD,
            }:
                continue
            if parameter.name not in frame.f_locals:
                continue
            value = frame.f_locals[parameter.name]
            if parameter.default is not inspect.Parameter.empty and value == parameter.default:
                continue
            kwargs[parameter.name] = copy.deepcopy(value)
        if method == "raw":
            if isinstance(kwargs.get("body"), bytes):
                headers = kwargs.get("headers") or {}
                content_type = next(
                    (value for key, value in headers.items() if key.lower() == "content-type"), "",
                )
                kwargs["body"] = _capture_body(kwargs["body"], content_type)
            if kwargs.get("query"):
                kwargs["query"] = _redact_query(kwargs["query"])
            if "json_body" in kwargs:
                kwargs["json_body"] = _redact_exchange(kwargs["json_body"])
            if "path" in kwargs:
                parts = urlsplit(kwargs["path"])
                if parts.query:
                    query = urlencode(_redact_query(parse_qsl(parts.query, keep_blank_values=True)))
                    kwargs["path"] = urlunsplit(parts._replace(query=query))
        return {"method": method, "kwargs": kwargs}

    def remember_created(self, request: dict[str, Any], result: Any) -> None:
        """Assign stable placeholders to IDs returned by create and batch calls."""
        method = request["method"]
        kwargs = request["kwargs"]
        if method == "create" and isinstance(result, dict):
            entity_type = kwargs.get("entity_type")
            self.remember_entity(result, entity_type)
        elif method == "batch" and isinstance(result, list):
            requests = kwargs.get("requests", [])
            for operation, response in zip(requests, result):
                if operation.get("request_type") == "create" and isinstance(response, dict):
                    self.remember_entity(response, operation.get("entity_type"))

    def remember_entity(self, entity: dict[str, Any], entity_type: Any) -> None:
        """Assign one placeholder to a newly created entity."""
        kind = entity.get("type", entity_type)
        entity_id = entity.get("id")
        if isinstance(kind, str) and type(entity_id) is int:
            if self.rest:
                self.rest_entity_paths[_entity_path(kind)] = kind
                self.rest_entity_paths[kind] = kind
            key = (kind, entity_id)
            if key not in self.dynamic_ids:
                self.dynamic_ids[key] = f"<{kind}#{self.entity_count}>"
                self.entity_count += 1

    def remember_synthetic_value(self, value: str, kind: str) -> None:
        """Assign a distinct portable placeholder to a synthetic unique value."""
        if kind not in {"uuid", "code"} or not re.fullmatch(
            r"[0-9a-f]{32}" if kind == "uuid" else r"[0-9a-f]{6}", value,
        ):
            raise ValueError("Invalid synthetic unique value")
        if value not in self.synthetic_values:
            index = sum(token.startswith(f"<{kind}:") for token in self.synthetic_values.values())
            self.synthetic_values[value] = f"<{kind}:{index}>"

    def remember_seed_entities(self, seed: dict[str, Any]) -> None:
        """Replace source-site IDs in requests with stable seed-entity placeholders."""
        def remember(value: Any, label: str) -> None:
            """Record typed entity references found in one seed value."""
            if isinstance(value, dict):
                kind = value.get("type")
                entity_id = value.get("id")
                if isinstance(kind, str) and isinstance(entity_id, int):
                    if self.rest:
                        self.rest_entity_paths[_entity_path(kind)] = kind
                        self.rest_entity_paths[kind] = kind
                    self.dynamic_ids.setdefault(
                        (kind, entity_id), f"<{kind}#seed:{label}>",
                    )
                for key, item in value.items():
                    if key not in {"id", "type"}:
                        remember(item, f"{label}_{key}")
            elif isinstance(value, list):
                for index, item in enumerate(value):
                    remember(item, f"{label}_{index}")

        for name, entity in seed.get("entities", {}).items():
            remember(entity, str(name))
        for name in ("project", "mutation_shot", "mutation_asset"):
            if name in seed:
                remember(seed[name], name)

    def record_request(self, method: str, kwargs: dict[str, Any]) -> None:
        """Record one explicitly captured request such as raw JSON-RPC."""
        self.latest_request = {"method": method, "kwargs": copy.deepcopy(kwargs)}
        self.sequence += 1
        self.requests.append(self.latest_request)

    def requests_since(self, sequence: int) -> list[dict[str, Any]]:
        """Return requests recorded after one list or case began capturing."""
        return self.requests[sequence:]

    def record_rest_exchange(self, exchange: dict[str, Any]) -> None:
        """Associate a sanitized HTTP exchange with the active public call."""
        def remember_paths(value: Any) -> None:
            """Learn REST plural names and IDs from typed response records."""
            if isinstance(value, dict):
                kind = value.get("type")
                links = value.get("links")
                if (
                    self.rest and kind == "attribute_change" and value.get("field_data_type") == "image"
                    and type(value.get("new_value")) is int
                ):
                    self.remember_entity({"type": "Thumbnail", "id": value["new_value"]}, "Thumbnail")
                if (
                    kind == "Attachment" and value.get("link_type") in {"web", "local"}
                    and type(value.get("id")) is int
                ):
                    self.remember_entity(value, kind)
                if isinstance(kind, str) and isinstance(links, dict):
                    link = links.get("self")
                    if isinstance(link, str):
                        match = re.search(r"/entity/([^/]+)/(\d+)(?:[/?#]|$)", link)
                        if match and value.get("id") == int(match.group(2)):
                            self.rest_entity_paths[match.group(1)] = kind
                            self.rest_entity_paths[kind] = kind
                            self.remember_entity(value, kind)
                for item in value.values():
                    remember_paths(item)
            elif isinstance(value, list):
                for item in value:
                    remember_paths(item)

        def normalize_timestamps(value: Any) -> Any:
            """Hide server-generated response timestamps while preserving their formats."""
            if isinstance(value, dict):
                result = {}
                for key, item in value.items():
                    if key in {"created_at", "updated_at", "timestamp", "last_accessed_by_current_user"} and isinstance(item, str):
                        if re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)", item):
                            result[key] = "<datetime:iso>"
                            continue
                        if re.fullmatch(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d (?:UTC|[+-]\d{4})", item):
                            result[key] = "<datetime:ruby>"
                            continue
                    result[key] = normalize_timestamps(item)
                return result
            if isinstance(value, list):
                return [normalize_timestamps(item) for item in value]
            return value

        remember_paths(exchange.get("response", {}).get("body"))
        request_path = exchange.get("request", {}).get("path", "")
        body = exchange.get("response", {}).get("body")
        if (
            self.rest and request_path.endswith("/_upload")
            and exchange.get("request", {}).get("method") == "GET"
            and isinstance(body, dict) and isinstance(body.get("data"), dict)
        ):
            timestamp = body["data"].get("timestamp")
            if isinstance(timestamp, str) and re.fullmatch(
                r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)", timestamp,
            ):
                self.upload_timestamps.add(timestamp)
        if self.rest and request_path.endswith("/activity_stream") and isinstance(body, dict):
            data = body.get("data")
            if isinstance(data, dict):
                for key in ("latest_update_id", "earliest_update_id"):
                    boundary = data.get(key)
                    if isinstance(boundary, int) and boundary > 0:
                        self.remember_entity({"type": "ActivityUpdate", "id": boundary}, "ActivityUpdate")
                if isinstance(data.get("updates"), list):
                    for update in data["updates"]:
                        if isinstance(update, dict) and isinstance(update.get("id"), int):
                            self.remember_entity({"type": "ActivityUpdate", "id": update["id"]}, "ActivityUpdate")
                            meta = update.get("meta")
                            if isinstance(meta, dict) and type(meta.get("original_event_log_entry_id")) is int:
                                self.remember_entity(
                                    {"type": "EventLogEntry", "id": meta["original_event_log_entry_id"]},
                                    "EventLogEntry",
                                )
        exchange = copy.deepcopy(exchange)
        if "response" in exchange and "body" in exchange["response"]:
            exchange["response"]["body"] = normalize_timestamps(exchange["response"]["body"])
        self.rest_exchanges.append((self.sequence, exchange))

    def exchanges_since(self, sequence: int) -> list[dict[str, Any]]:
        """Normalize HTTP exchanges made after a case's request marker."""
        return [
            self.normalize(exchange)
            for index, exchange in self.rest_exchanges if index > sequence
        ]

    def retain_synthetic_upload(self, sequence: int, content: bytes, *, expected_count: int = 1) -> None:
        """Retain known synthetic upload bytes and reject missing or extra transfers."""
        digest = hashlib.sha256(content).hexdigest()
        matching = []
        for index, exchange in self.rest_exchanges:
            request = exchange["request"]
            if (
                index > sequence and request.get("method") == "PUT"
                and request.get("body") == {"bytes_sha256": digest, "length": len(content)}
            ):
                matching.append(request)
        if len(matching) != expected_count:
            raise RuntimeError(f"Expected {expected_count} synthetic upload transfers, recorded {len(matching)}")
        for request in matching:
            request["body_bytes"] = content

    def record_case_requests(self, case_names: list[str], sequence: int) -> None:
        """Associate the calls since one marker with each derived observation."""
        requests = [
            self.normalize(request) for request in self.requests_since(sequence)
        ]
        exchanges = self.exchanges_since(sequence)
        for case_name in case_names:
            if requests:
                self.case_requests[case_name] = copy.deepcopy(requests)
            if exchanges:
                self.case_exchanges[case_name] = copy.deepcopy(exchanges)

    def latest_since(self, sequence: int) -> dict[str, Any] | None:
        """Return the latest normalized request if a call occurred since the marker."""
        if self.sequence <= sequence or self.latest_request is None:
            return None
        return self.normalize(self.latest_request)

    def normalize(self, value: Any, entity_type: str | None = None) -> Any:
        """Replace generated IDs, UUIDs, temporary paths, and private values."""
        if isinstance(value, dict):
            kind = value.get("type", value.get("entity_type", entity_type))
            if self.rest and isinstance(value.get("entity"), str):
                kind = value["entity"]
            if self.rest and isinstance(value.get("path"), str):
                match = re.search(r"/entity/([^/?#]+)", value["path"])
                if match:
                    kind = self.rest_entity_paths.get(match.group(1), kind)
            normalized = {}
            for key, item in value.items():
                if key == "auth":
                    normalized[key] = "<auth>"
                elif self.rest and key.lower() in {"access_token", "refresh_token"}:
                    normalized[key] = "<token>"
                elif self.rest and key == "decoded_claims" and isinstance(item, dict):
                    normalized[key] = f"<claims:{','.join(sorted(item))}>"
                elif key.lower() in {
                    "password", "api_key", "session_id", "session_token", "client_secret",
                    "access_token", "refresh_token", "auth_token", "authorization",
                }:
                    normalized[key] = "<private>"
                elif key == "bytes_sha256":
                    normalized[key] = item
                elif (
                    key in {"created_by", "updated_by"}
                    and isinstance(item, dict)
                    and item.get("type") == "HumanUser"
                ):
                    if self.rest and (
                        item.get("id") == "<caller_id>"
                        or self.dynamic_ids.get(("HumanUser", item.get("id"))) == "<caller_id>"
                    ):
                        normalized[key] = self.normalize(item)
                    else:
                        normalized[key] = "<caller>"
                elif key == "code" and isinstance(item, str) and re.fullmatch(r"[0-9a-f]{6}", item):
                    normalized[key] = self.synthetic_values.get(item, "<code>")
                elif self.rest and key == "id" and type(item) is int and "update_type" in value:
                    normalized[key] = self.dynamic_ids.get(("ActivityUpdate", item), item)
                elif self.rest and key in {"latest_update_id", "earliest_update_id", "min_id", "max_id"} and type(item) is int:
                    normalized[key] = self.dynamic_ids.get(("ActivityUpdate", item), item)
                elif self.rest and key == "original_event_log_entry_id" and type(item) is int:
                    normalized[key] = self.dynamic_ids.get(("EventLogEntry", item), item)
                elif (
                    self.rest and key in {"old_value", "new_value"} and type(item) is int
                    and value.get("type") == "attribute_change" and value.get("field_data_type") == "image"
                ):
                    normalized[key] = self.dynamic_ids.get(("Thumbnail", item), item)
                elif key == "entity_id" and type(item) is int and isinstance(value.get("entity_type"), str):
                    normalized[key] = self.dynamic_ids.get((value["entity_type"], item), item)
                elif key == "id" and type(item) is int and isinstance(kind, str):
                    normalized[key] = self.dynamic_ids.get((kind, item), item)
                elif key in {"entity_id", "record_id"} and type(item) is int and isinstance(kind, str):
                    normalized[key] = self.dynamic_ids.get((kind, item), item)
                elif self.rest and key in {"user_id", "project_id"} and type(item) is int:
                    target = "HumanUser" if key == "user_id" else "Project"
                    normalized[key] = self.dynamic_ids.get((target, item), item)
                elif key in {"task_id", "dependent_task_id"} and type(item) is int and kind == "TaskDependency":
                    normalized[key] = self.dynamic_ids.get(("Task", item), item)
                elif self.rest and key in {"user_id", "project_id"} and isinstance(item, str) and item.isdecimal():
                    target = "HumanUser" if key == "user_id" else "Project"
                    token = self.dynamic_ids.get((target, int(item)))
                    normalized[key] = string_id_placeholder(token, item) if token else item
                elif (
                    key in {"id", "entity_id", "record_id"}
                    and isinstance(item, str)
                    and item.isdecimal()
                    and isinstance(kind, str)
                ):
                    token = self.dynamic_ids.get((kind, int(item)))
                    normalized[key] = string_id_placeholder(token, item) if self.rest and token else token or item
                elif key == "project_ids" and isinstance(item, list):
                    normalized[key] = [
                        self.dynamic_ids.get(("Project", project_id), project_id)
                        if type(project_id) is int
                        else (
                            string_id_placeholder(self.dynamic_ids[("Project", int(project_id))], project_id)
                            if self.rest and ("Project", int(project_id)) in self.dynamic_ids
                            else self.dynamic_ids.get(("Project", int(project_id)), project_id)
                        )
                        if isinstance(project_id, str) and project_id.isdecimal()
                        else self.normalize(project_id, "Project")
                        for project_id in item
                    ]
                elif key == "values" and value.get("path") == "id" and isinstance(kind, str) and isinstance(item, list):
                    normalized[key] = [
                        self.dynamic_ids.get((kind, record_id), record_id)
                        if isinstance(record_id, int) and not isinstance(record_id, bool) else record_id
                        for record_id in item
                    ]
                elif self.rest and key == "query" and isinstance(item, list):
                    pairs = []
                    for pair in item:
                        if isinstance(pair, (list, tuple)) and len(pair) == 2 and pair[0] in {
                            "filter[id]", "user_id", "project_id", "min_id", "max_id",
                        }:
                            target = {
                                "user_id": "HumanUser", "project_id": "Project",
                                "min_id": "ActivityUpdate", "max_id": "ActivityUpdate",
                            }.get(pair[0], kind)
                            parts = str(pair[1]).split(",")
                            ids = [
                                self.dynamic_ids.get((target, int(part)), part) if part.isdecimal() else part
                                for part in parts
                            ]
                            pairs.append(type(pair)((pair[0], ",".join(ids))))
                        else:
                            pairs.append(self.normalize(pair, kind))
                    normalized[key] = pairs
                else:
                    normalized[key] = self.normalize(item, kind)
            return normalized
        if isinstance(value, list):
            if len(value) >= 3 and value[0] == "id" and isinstance(entity_type, str):
                operator, operands = value[1], value[2]
                if (
                    (operator == "is" or self.rest and operator in {"is_not", "greater_than", "less_than"})
                    and type(operands) is int
                ):
                    operands = self.dynamic_ids.get((entity_type, operands), operands)
                elif operator in {"in", "not_in"} and isinstance(operands, list):
                    operands = [
                        self.dynamic_ids.get((entity_type, item), item)
                        if type(item) is int else item
                        for item in operands
                    ]
                return [value[0], operator, operands, *[
                    self.normalize(item, entity_type) for item in value[3:]
                ]]
            return [self.normalize(item, entity_type) for item in value]
        if isinstance(value, tuple):
            return tuple(self.normalize(item, entity_type) for item in value)
        if isinstance(value, datetime):
            return "<datetime>"
        if isinstance(value, str):
            if self.rest:
                for original, token in self.synthetic_values.items():
                    value = re.sub(
                        rf"(?<![0-9a-f]){re.escape(original)}(?![0-9a-f])", token, value,
                        flags=re.IGNORECASE,
                    )
            if self.rest:
                if value in self.upload_timestamps:
                    return "<datetime:iso>"
                generated_name = re.fullmatch(r"(Booking|New Published File Type|New Asset) (\d+)", value)
                if generated_name:
                    kind = {
                        "Booking": "Booking", "New Published File Type": "PublishedFileType", "New Asset": "Asset",
                    }[generated_name.group(1)]
                    replacement = self.dynamic_ids.get((kind, int(generated_name.group(2))))
                    if replacement:
                        value = f"{generated_name.group(1)} {replacement}"
                page_setting_name = re.fullmatch(r"PageSetting_(\d+)", value)
                if page_setting_name:
                    replacement = self.dynamic_ids.get(("PageSetting", int(page_setting_name.group(1))))
                    if replacement:
                        value = f"PageSetting_{replacement}"
                dependency_name = re.fullmatch(r"Task (\d+) dependent on Task (\d+)", value)
                if dependency_name:
                    first, second = (
                        self.dynamic_ids.get(("Task", int(item)), item)
                        for item in dependency_name.groups()
                    )
                    value = f"Task {first} dependent on Task {second}"
                def normalize_link(match: re.Match[str]) -> str:
                    """Replace known IDs in entity links without altering unknown IDs."""
                    kind = self.rest_entity_paths.get(match.group(2))
                    replacement = self.dynamic_ids.get((kind, int(match.group(3)))) if kind else None
                    return match.group(1) + match.group(2) + "/" + (replacement or match.group(3))

                value = re.sub(r"(/entity/)([^/?#]+)/(\d+)(?=[/?#]|$)", normalize_link, value)
                value = re.sub(r"(/)(projects)/(\d+)(?=[/?#]|$)", normalize_link, value)
                if "/activity_stream" in value:
                    def normalize_stream_bound(match: re.Match[str]) -> str:
                        """Replace known activity IDs in pagination links."""
                        replacement = self.dynamic_ids.get(("ActivityUpdate", int(match.group(2))), match.group(2))
                        return match.group(1) + replacement

                    value = re.sub(r"([?&](?:min_id|max_id)=)(\d+)(?=[&#]|$)", normalize_stream_bound, value)
                if re.match(r"^/Project/\d+(?:/|$)", value):
                    category = value.split("/")[3] if len(value.split("/")) > 3 else None

                    def normalize_hierarchy_id(match: re.Match[str]) -> str:
                        """Replace typed hierarchy IDs and category leaf IDs when known."""
                        kind = category if match.group(1) == "id" else match.group(1)
                        replacement = self.dynamic_ids.get((kind, int(match.group(2))), match.group(2))
                        return "/" + match.group(1) + "/" + replacement

                    value = re.sub(r"/([A-Za-z][A-Za-z0-9_]*)/(\d+)(?=/|$)", normalize_hierarchy_id, value)
                entity_match = re.search(r"/entity/([^/?#]+)", value)
                link_kind = self.rest_entity_paths.get(entity_match.group(1)) if entity_match else None
                if link_kind:
                    def normalize_filter_ids(match: re.Match[str]) -> str:
                        """Replace known IDs in a URL's simple-filter parameter."""
                        parts = re.split(r"(%2[cC]|,)", match.group(2))
                        normalized = [
                            self.dynamic_ids.get((link_kind, int(part)), part) if part.isdecimal() else part
                            for part in parts
                        ]
                        return match.group(1) + "".join(normalized)

                    value = re.sub(
                        r"(?i)(filter(?:%5b|\[)id(?:%5d|\])=)([^&#]+)",
                        normalize_filter_ids, value,
                    )
                def normalize_page_id(match: re.Match[str]) -> str:
                    """Normalize a synthetic Page ID in an export link or fault."""
                    replacement = self.dynamic_ids.get(("Page", int(match.group(2))), match.group(2))
                    return match.group(1) + replacement

                value = re.sub(r"(/exports/page/)(\d+)(?=[./?#]|$)", normalize_page_id, value)
                value = re.sub(r"(Page id=)(\d+)(?=\D|$)", normalize_page_id, value)

                def normalize_navigation_project(match: re.Match[str]) -> str:
                    """Normalize a synthetic Project ID in a navigation fault."""
                    replacement = self.dynamic_ids.get(("Project", int(match.group(2))), match.group(2))
                    return match.group(1) + replacement

                value = re.sub(
                    r"(Unexpected result looking for project: )(\d+)(?=:)",
                    normalize_navigation_project, value,
                )

                def normalize_task_fault(match: re.Match[str]) -> str:
                    """Normalize a synthetic Task ID in a scheduling fault."""
                    replacement = self.dynamic_ids.get(("Task", int(match.group(2))), match.group(2))
                    return match.group(1) + replacement

                value = re.sub(r"(Task: )(\d+)(?!\d)", normalize_task_fault, value)

                def normalize_note_fault(match: re.Match[str]) -> str:
                    """Normalize a synthetic Note ID in a thread lookup fault."""
                    replacement = self.dynamic_ids.get(("Note", int(match.group(2))), match.group(2))
                    return match.group(1) + replacement

                value = re.sub(r"(Note: )(\d+)(?= not found\b)", normalize_note_fault, value)

                def normalize_attachment_id(match: re.Match[str]) -> str:
                    """Normalize a known Attachment ID in a file-serving URL."""
                    replacement = self.dynamic_ids.get(("Attachment", int(match.group(2))), match.group(2))
                    return match.group(1) + replacement

                value = re.sub(
                    r"(/file_serve/attachment/)(\d+)(?=[/?#]|$)", normalize_attachment_id, value,
                )

                def normalize_thumbnail_url(match: re.Match[str]) -> str:
                    """Normalize a known Thumbnail ID in an image-serving URL."""
                    replacement = self.dynamic_ids.get(("Thumbnail", int(match.group(2))), match.group(2))
                    return match.group(1) + replacement

                def normalize_filmstrip_url(match: re.Match[str]) -> str:
                    """Normalize known owner and Thumbnail IDs in a filmstrip URL."""
                    kind, entity_id, thumbnail_id = match.group(2), match.group(3), match.group(5)
                    owner = self.dynamic_ids.get((kind, int(entity_id)), entity_id)
                    thumbnail = self.dynamic_ids.get(("Thumbnail", int(thumbnail_id)), thumbnail_id)
                    return match.group(1) + kind + "/" + owner + match.group(4) + thumbnail

                value = re.sub(
                    r"(/thumbnail/api_image/)(\d+)(?=[/?#]|$)", normalize_thumbnail_url, value,
                )
                value = re.sub(
                    r"(/thumbnail/filmstrip/)([A-Za-z][A-Za-z0-9_]*)/(\d+)(\?)(\d+)(?==|&|#|$)",
                    normalize_filmstrip_url, value,
                )

                def normalize_missing_entity(match: re.Match[str]) -> str:
                    """Normalize a known ID in a typed missing-record fault."""
                    replacement = self.dynamic_ids.get((match.group(2), int(match.group(3))), match.group(3))
                    return match.group(1) + replacement

                value = re.sub(
                    r"(Entity of type \[([A-Za-z][A-Za-z0-9_]*)\] with id=)(\d+)(?=\D|$)",
                    normalize_missing_entity, value,
                )

                def normalize_crud_entity(match: re.Match[str]) -> str:
                    """Normalize a known typed ID in a CRUD failure."""
                    replacement = self.dynamic_ids.get((match.group(2), int(match.group(3))), match.group(3))
                    return match.group(1) + replacement

                value = re.sub(
                    r"(\[([A-Za-z][A-Za-z0-9_]*) with id=)(\d+)(?=\])",
                    normalize_crud_entity, value,
                )

                def normalize_ruby_reference(match: re.Match[str]) -> str:
                    """Normalize a known typed entity ID inside an echoed Ruby hash."""
                    reference = match.group()
                    kind = re.search(r'"type"\s*=>\s*"([A-Za-z][A-Za-z0-9_]*)"', reference)
                    entity_id = re.search(r'"id"\s*=>\s*("?)(\d+)\1(?=\s*[,}])', reference)
                    if kind is None or entity_id is None:
                        return reference
                    replacement = self.dynamic_ids.get((kind.group(1), int(entity_id.group(2))))
                    if replacement is None:
                        return reference
                    if entity_id.group(1):
                        replacement = string_id_placeholder(replacement, entity_id.group(2))
                    return reference[:entity_id.start(2)] + replacement + reference[entity_id.end(2):]

                value = re.sub(r"\{[^{}]*\}", normalize_ruby_reference, value)
                def normalize_query_id(match: re.Match[str]) -> str:
                    """Normalize known user or project IDs embedded in URL queries."""
                    kind = "HumanUser" if match.group(2) == "user_id" else "Project"
                    replacement = self.dynamic_ids.get((kind, int(match.group(3))), match.group(3))
                    return match.group(1) + match.group(2) + "=" + replacement

                value = re.sub(r"([?&])(user_id|project_id)=(\d+)(?=&|$)", normalize_query_id, value)
                for caller_value in self.caller_values:
                    value = re.sub(
                        rf"(?<!\w){re.escape(caller_value)}(?!\w)", "<caller>", value,
                    )
                for prefix in self.synthetic_prefixes:
                    value = value.replace(prefix.upper(), "<prefix:upper>")
                    value = value.replace(prefix, "<prefix>")
                value = re.sub(
                    r"\beyJ[A-Za-z0-9_-]*\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\b",
                    "<token>", value,
                )
                value = re.sub(
                    r"(?<![0-9a-f])[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-"
                    r"[0-9a-f]{4}-[0-9a-f]{12}(?![0-9a-f])",
                    "<uuid>", value, flags=re.IGNORECASE,
                )
                value = re.sub(r"https?://[^/?#\s\"'<>]+", "<origin>", value)
            for private_value in self.private_values:
                value = value.replace(private_value, "<private>")
            value = re.sub(r"[0-9a-f]{32}", "<uuid>", value, flags=re.IGNORECASE)
            value = re.sub(
                r"(?<=fsg)[0-9a-f]{12}", "<uuid>", value, flags=re.IGNORECASE,
            )
            temporary_directory = os.environ.get("TEMP") or os.environ.get("TMP")
            if temporary_directory:
                value = value.replace(temporary_directory, "<tempdir>")
            return value
        return value


_ACTIVE_REQUEST_TRACE: ContextVar[CaptureRequestTrace | None] = ContextVar(
    "fake_sg_capture_request_trace",
    default=None,
)
CAPTURED_REQUEST_METADATA: dict[str, dict[str, list[dict[str, Any]]]] = {}
CAPTURED_EXCHANGE_METADATA: dict[str, dict[str, list[dict[str, Any]]]] = {}
CAPTURED_SETUP_METADATA: dict[str, list[dict[str, Any]]] = {}


def record_case_requests(case_names: list[str], sequence: int) -> None:
    """Associate traced Shotgun calls with results derived from those calls."""
    trace = _ACTIVE_REQUEST_TRACE.get()
    if trace is not None:
        trace.record_case_requests(case_names, sequence)


def attach_captured_request(record: dict[str, Any], sequence: int) -> dict[str, Any]:
    """Add the call made during one recorded step when request tracing is active."""
    trace = _ACTIVE_REQUEST_TRACE.get()
    request = trace.latest_since(sequence) if trace else None
    if request:
        record["request"] = request
        exchanges = trace.exchanges_since(sequence)
        if exchanges:
            record["rest_exchanges"] = exchanges
    return record


class CaptureCases(list[Any]):
    """Attach the latest traced API request to each captured case."""

    def __init__(self) -> None:
        """Start a case list at the current request-trace position."""
        super().__init__()
        trace = _ACTIVE_REQUEST_TRACE.get()
        self._request_sequence = trace.sequence if trace else 0

    def append(self, item: Any) -> None:
        """Add one case and include its most recent API request when available."""
        trace = _ACTIVE_REQUEST_TRACE.get()
        if (
            trace
            and trace.sequence > self._request_sequence
            and isinstance(item, dict)
        ):
            if "request" not in item and not ("method" in item and "kwargs" in item):
                requests = trace.requests_since(self._request_sequence)
                normalized = [trace.normalize(request) for request in requests]
                item["request"] = normalized[0] if len(normalized) == 1 else normalized
            if "rest_exchanges" not in item:
                exchanges = trace.exchanges_since(self._request_sequence)
                if exchanges:
                    item["rest_exchanges"] = exchanges
            if (
                trace.rest and "request" not in item and not item.get("rest_exchanges")
                and isinstance(item.get("error"), dict) and item["error"].get("type") == "RestUntranslatable"
                and "method" in item and "kwargs" in item
            ):
                item["request"] = trace.normalize({"method": item["method"], "kwargs": item["kwargs"]})
        if trace:
            self._request_sequence = trace.sequence
        super().append(item)

    def __reduce__(self) -> tuple[type[list[Any]], tuple[list[Any]]]:
        """Serialize recorded cases as a built-in list for portable fixtures."""
        return list, (list(self),)

    def finish_rest_teardown(self) -> None:
        """Attach final REST cleanup exchanges to the last case for replay."""
        trace = _ACTIVE_REQUEST_TRACE.get()
        if not trace or not trace.rest or not self:
            return
        exchanges = trace.exchanges_since(self._request_sequence)
        if exchanges:
            self[-1].setdefault("teardown", []).append({
                "method": "rest_exchanges", "kwargs": {}, "rest_exchanges": exchanges,
            })
        self._request_sequence = trace.sequence


def normalize_export_csv_ids(text: str, kind: str, identities: dict[tuple[str, int], str]) -> str:
    """Replace known IDs only in CSV Id columns while preserving the original bytes as text."""
    position = 1 if text.startswith("\ufeff") else 0
    result = [text[:position]]
    row, column = 0, 0
    id_columns: set[int] = set()
    while position < len(text):
        start = position
        quoted = text[position] == '"'
        if quoted:
            position += 1
            value = []
            while position < len(text):
                if text[position] == '"':
                    if position + 1 < len(text) and text[position + 1] == '"':
                        value.append('"')
                        position += 2
                    else:
                        position += 1
                        break
                else:
                    value.append(text[position])
                    position += 1
            else:
                raise ValueError("Unterminated quoted CSV field")
            field = "".join(value)
        else:
            while position < len(text) and text[position] not in ",\r\n":
                if text[position] == '"':
                    raise ValueError("Unexpected quote in CSV field")
                position += 1
            field = text[start:position]
        if position < len(text) and text[position] not in ",\r\n":
            raise ValueError("Unexpected character after CSV field")
        if row == 0 and field == "Id":
            id_columns.add(column)
        replacement = identities.get((kind, int(field))) if row and column in id_columns and field.isdecimal() else None
        result.append(f'"{replacement}"' if quoted and replacement else replacement or text[start:position])
        if position == len(text):
            break
        separator = text[position]
        position += 1
        if separator == "\r" and position < len(text) and text[position] == "\n":
            separator += "\n"
            position += 1
        result.append(separator)
        if separator == ",":
            column += 1
        else:
            row += 1
            column = 0
    return "".join(result)


class CaptureObservationTimeline:
    """Track ordered state changes between named dictionary observations."""

    def __init__(self, trace: CaptureRequestTrace | None) -> None:
        """Start recording at the current trace position."""
        self.trace = trace
        self.boundary = trace.sequence if trace else 0
        self.pending: list[dict[str, Any]] = []

    def collect_gap(self, sequence: int) -> None:
        """Retain REST calls before the next observation or RPC action."""
        trace = self.trace
        if trace is None or not trace.rest:
            return
        if sequence < self.boundary:
            raise ValueError("Observation overlaps an earlier observation")
        exchanges = [
            trace.normalize(exchange)
            for index, exchange in trace.rest_exchanges if self.boundary < index <= sequence
        ]
        if exchanges:
            self.pending.append({"method": "rest_exchanges", "kwargs": {}, "rest_exchanges": exchanges})
        self.boundary = sequence

    def record_case(self, names: list[str], sequence: int) -> None:
        """Record one observation's exchanges and its preceding setup."""
        trace = self.trace
        if trace is None:
            return
        if trace.rest:
            self.collect_gap(sequence)
            trace.section_setup.append({"before": names[0], "actions": self.pending.copy()})
            self.pending.clear()
        trace.record_case_requests(names, sequence)
        self.boundary = trace.sequence

    def record_rpc(self, action: dict[str, Any]) -> None:
        """Append a completed RPC action after collecting earlier REST calls."""
        trace = self.trace
        if trace and trace.rest:
            self.pending.append(trace.normalize(action))
            self.collect_gap(trace.sequence)

    def finish(self, after: str) -> None:
        """Record remaining cleanup after the final observation."""
        trace = self.trace
        if trace and trace.rest:
            self.collect_gap(trace.sequence)
            trace.section_setup.append({"after": after, "actions": self.pending.copy()})
            self.pending.clear()


def trace_capture_requests(function: Any) -> Any:
    """Trace Shotgun calls during one capture without changing its public arguments."""
    @functools.wraps(function)
    def traced(client: Shotgun, *args: Any, **kwargs: Any) -> Any:
        """Run one capture with a request trace active for its recorded cases."""
        if _ACTIVE_REQUEST_TRACE.get() is not None:
            return function(client, *args, **kwargs)
        bound = inspect.signature(function).bind_partial(client, *args, **kwargs)
        private_values = bound.arguments.get("private_values", [])
        trace = CaptureRequestTrace(
            private_values, rest=isinstance(client, RestShotgun),
            caller_values=getattr(client, "_capture_caller_values", None),
            caller_id=getattr(client, "_capture_caller_id", None),
        )
        for argument in bound.arguments.values():
            if isinstance(argument, dict) and isinstance(argument.get("entities"), dict):
                trace.remember_seed_entities(argument)
        token = _ACTIVE_REQUEST_TRACE.set(trace)
        rest_token = REST_EXCHANGE_RECORDER.set(trace.record_rest_exchange)
        previous_profile = sys.getprofile()
        sys.setprofile(trace.profile)
        try:
            result = function(client, *args, **kwargs)
            if function.__name__ == "capture_queries" and isinstance(result, dict):
                trace.case_requests = {
                    query["query_id"]: [trace.normalize({
                        "method": query["method"], "kwargs": query["kwargs"],
                    })]
                    for query in result.get("queries", [])
                }
            return result
        finally:
            if trace.case_requests:
                section = function.__name__.removeprefix("capture_")
                CAPTURED_REQUEST_METADATA[section] = trace.case_requests
            if trace.case_exchanges:
                section = function.__name__.removeprefix("capture_")
                CAPTURED_EXCHANGE_METADATA[section] = trace.case_exchanges
            if trace.section_setup:
                section = function.__name__.removeprefix("capture_")
                CAPTURED_SETUP_METADATA[section] = trace.section_setup
            sys.setprofile(previous_profile)
            REST_EXCHANGE_RECORDER.reset(rest_token)
            _ACTIVE_REQUEST_TRACE.reset(token)

    return traced
DEFAULT_QUERY_MATRIX_FILE = ROOT / "TEST_QUERIES.md"
THUMBNAIL_FIXTURE_SOURCES = (
    "gray.png",
    "half-alpha.png",
    "jpeg-420.jpg",
    "jpeg-exif-orientation-6.jpg",
    "jpeg-gray.jpg",
    "jpeg-progressive.jpg",
    "palette.png",
    "rgb-downscale.png",
    "rgba.png",
    "gray16.png",
    "upscale.png",
)

FILTER_OPERATORS = (
    "is",
    "is_not",
    "less_than",
    "greater_than",
    "contains",
    "not_contains",
    "starts_with",
    "ends_with",
    "between",
    "not_between",
    "in_last",
    "not_in_last",
    "in_next",
    "not_in_next",
    "in",
    "not_in",
    "type_is",
    "type_is_not",
    "in_calendar_day",
    "in_calendar_week",
    "in_calendar_month",
    "in_calendar_year",
    "name_contains",
    "name_not_contains",
    "name_is",
    "name_starts_with",
    "name_ends_with",
)
NUMBER_FILTERS = (
    "is",
    "is_not",
    "greater_than",
    "less_than",
    "between",
    "in",
    "not_in",
)
DATE_FILTERS = (
    "is",
    "is_not",
    "greater_than",
    "less_than",
    "in_last",
    "not_in_last",
    "in_next",
    "not_in_next",
    "in_calendar_day",
    "in_calendar_week",
    "in_calendar_month",
    "in_calendar_year",
    "between",
    "in",
    "not_in",
)
LINK_FILTERS = (
    "is",
    "is_not",
    "type_is",
    "type_is_not",
    "name_contains",
    "name_not_contains",
    "in",
    "not_in",
)
VALID_FILTERS: dict[str, tuple[str, ...]] = {
    "addressing": (
        "is",
        "is_not",
        "contains",
        "not_contains",
        "in",
        "type_is",
        "type_is_not",
        "name_contains",
        "name_not_contains",
        "name_starts_with",
        "name_ends_with",
    ),
    "checkbox": ("is", "is_not"),
    "currency": (*NUMBER_FILTERS, "not_between"),
    "date": DATE_FILTERS,
    "date_time": DATE_FILTERS,
    "duration": NUMBER_FILTERS,
    "entity": (*LINK_FILTERS, "name_is"),
    "float": NUMBER_FILTERS,
    "image": ("is", "is_not"),
    "list": ("is", "is_not", "in", "not_in"),
    "multi_entity": LINK_FILTERS,
    "number": (*NUMBER_FILTERS, "not_between"),
    "password": (),
    "percent": NUMBER_FILTERS,
    "serializable": (),
    "status_list": ("is", "is_not", "in", "not_in"),
    "summary": (),
    "tag_list": (*LINK_FILTERS, "name_is"),
    "text": (
        "is",
        "is_not",
        "contains",
        "not_contains",
        "starts_with",
        "ends_with",
        "in",
        "not_in",
    ),
    "timecode": NUMBER_FILTERS,
    "url": (),
    "color": (),
    "footage": (),
    "system_task_type": (),
}


def add_server_arguments(parser: argparse.ArgumentParser) -> None:
    """Add login options so the capture script can use CLI values or environment settings."""
    parser.add_argument("--env-file", type=Path, default=ROOT / ".env")
    parser.add_argument("--server", help="Server URL, or SHOTGUN_SERVER")
    parser.add_argument("--login", help="User login, or SHOTGUN_LOGIN")
    parser.add_argument("--password", help="User password, or SHOTGUN_PASSWORD")
    parser.add_argument("--script-name", help="Script name, or SHOTGUN_SCRIPT_NAME")
    parser.add_argument("--api-key", help="Script key, or SHOTGUN_API_KEY")
    parser.add_argument("--ca-certs", help="Certificate bundle, or SHOTGUN_API_CACERTS")


def shotgun_settings(args: argparse.Namespace) -> tuple[str, dict[str, Any]]:
    """Read server credentials and ensure exactly one complete authentication method is set."""
    if args.env_file.exists():
        load_dotenv(args.env_file, override=False)
    server = args.server or os.getenv("SHOTGUN_SERVER")
    login = args.login or os.getenv("SHOTGUN_LOGIN")
    password = args.password or os.getenv("SHOTGUN_PASSWORD")
    script_name = args.script_name or os.getenv("SHOTGUN_SCRIPT_NAME")
    api_key = args.api_key or os.getenv("SHOTGUN_API_KEY")
    ca_certs = args.ca_certs or os.getenv("SHOTGUN_API_CACERTS")

    parsed = urlsplit(server or "")
    if not server or parsed.scheme not in {"http", "https"} or not parsed.hostname:
        raise ValueError("Provide an HTTP(S) server through --server or SHOTGUN_SERVER")
    if parsed.username or parsed.password:
        raise ValueError("Pass credentials separately, not inside the server URL")
    if args.login or args.password:
        if args.script_name or args.api_key:
            raise ValueError("Do not combine CLI user and script credentials")
        script_name = api_key = None
    elif args.script_name or args.api_key:
        login = password = None
    user_auth = bool(login or password)
    script_auth = bool(script_name or api_key)
    if user_auth == script_auth:
        raise ValueError("Provide one complete user or script credential pair")
    if user_auth and not (login and password):
        raise ValueError("User login requires both --login and --password")
    if script_auth and not (script_name and api_key):
        raise ValueError("Script login requires both --script-name and --api-key")
    settings = {
        "convert_datetimes_to_utc": False,
    }
    if user_auth:
        settings.update(login=login, password=password)
    else:
        settings.update(script_name=script_name, api_key=api_key)
    if ca_certs:
        settings["ca_certs"] = ca_certs
    return server.rstrip("/"), settings


def check_public_data(value: Any, private_values: list[str | None]) -> None:
    """Reject connection details before a query or result is saved to the shared fixture."""
    private_values = [value for value in private_values if value]
    if isinstance(value, str):
        if any(secret in value for secret in private_values):
            raise ValueError("Reference data contains private connection information")
    elif isinstance(value, dict):
        for key, item in value.items():
            check_public_data(key, private_values)
            check_public_data(item, private_values)
    elif isinstance(value, (list, tuple)):
        for item in value:
            check_public_data(item, private_values)


def check_rest_public_data(value: Any, private_values: list[str | None]) -> None:
    """Reject connection secrets and unredacted JWTs before writing REST fixtures."""
    check_public_data(value, private_values)

    def check_tokens(item: Any) -> None:
        """Check nested keys and values without printing a potentially sensitive token."""
        if isinstance(item, str):
            if re.search(r"\beyJ[A-Za-z0-9_-]*\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\b", item):
                raise ValueError("REST reference data contains an unredacted token")
        elif isinstance(item, dict):
            for key, child in item.items():
                check_tokens(key)
                check_tokens(child)
        elif isinstance(item, (list, tuple)):
            for child in item:
                check_tokens(child)

    check_tokens(value)


def private_connection_values(
    server: str, settings: dict[str, Any]
) -> list[str | None]:
    """List server and credential strings that must never appear in the shared fixture."""
    return [
        server,
        urlsplit(server).netloc,
        settings.get("password"),
        settings.get("api_key"),
    ]


def entity_link(entity: dict[str, Any]) -> dict[str, Any]:
    """Keep only the entity type and ID when storing links as replay inputs."""
    return {"type": entity["type"], "id": entity["id"]}


def make_filter_matrix(
    shotgun_data_snapshot: dict[str, Any],
) -> dict[str, dict[str, Any]]:
    """List every filter operator for each documented or observed server field type."""
    field_types = set(VALID_FILTERS) | set(
        shotgun_data_snapshot.get("server_field_types", [])
    )
    return {
        kind: {
            "field": shotgun_data_snapshot["fields"].get(kind),
            "operators": {
                operator: operator in VALID_FILTERS.get(kind, ())
                for operator in FILTER_OPERATORS
            },
            "reason": (
                "Filtering is not supported by the documentation"
                if kind in {"password", "serializable", "summary", "url"}
                else "No valid operators are documented"
                if not VALID_FILTERS.get(kind)
                else None
            ),
        }
        for kind in sorted(field_types)
    }


def python_cell(value: str) -> str:
    """Render Python-like source safely inside one Markdown table cell."""
    escaped = html.escape(value).replace("|", "&#124;").replace("\n", "<br>")
    return f"<code>{escaped}</code>"


def python_repr(value: Any) -> str:
    """Format a captured value as a readable Python object representation."""
    return pformat(value, width=100, sort_dicts=False, compact=True)


def format_shotgun_call(method: str, kwargs: dict[str, Any]) -> str:
    """Format captured Shotgun API arguments as a call with defaults omitted."""
    if method == "_call_rpc":
        arguments = [python_repr(kwargs["method"])]
        if kwargs.get("params") is not None:
            arguments.append(python_repr(kwargs["params"]))
        return f"sg._call_rpc({', '.join(arguments)})"
    if method == "web":
        arguments = [python_repr(kwargs["path"])]
        if kwargs.get("data") is not None:
            arguments.append(python_repr(kwargs["data"]))
        return f"web({', '.join(arguments)})"
    if method == "json_rpc":
        arguments = [python_repr(kwargs["method_name"])]
        if kwargs.get("params") is not None:
            arguments.append(python_repr(kwargs["params"]))
        if kwargs.get("auth") is not None:
            arguments.append(f"auth={python_repr(kwargs['auth'])}")
        return f"json_rpc({', '.join(arguments)})"
    if method == "http_post":
        arguments = [python_repr(kwargs["path"])]
        if kwargs.get("data") is not None:
            arguments.append(f"data={python_repr(kwargs['data'])}")
        return f"http.post({', '.join(arguments)})"
    if method in {"find", "find_one"} and {"entity_type", "filters"} <= kwargs.keys():
        arguments = [python_repr(kwargs["entity_type"]), python_repr(kwargs["filters"])]
        fields = kwargs.get("fields")
        if fields is not None:
            arguments.append(python_repr(fields))
        defaults = {
            "fields": None,
            "order": None,
            "filter_operator": None,
            "limit": 0,
            "retired_only": False,
            "page": 0,
            "include_archived_projects": True,
            "additional_filter_presets": None,
        }
        for key, value in kwargs.items():
            if key in {"entity_type", "filters", "fields"}:
                continue
            if (
                key in defaults and value == defaults[key]
                or key == "filter_operator" and value == "all"
            ):
                continue
            arguments.append(f"{key}={python_repr(value)}")
        return f"sg.{method}({', '.join(arguments)})"

    defaults = {"return_fields": None}
    arguments = [
        f"{key}={python_repr(value)}"
        for key, value in kwargs.items()
        if key not in defaults or value != defaults[key]
    ]
    return f"sg.{method}({', '.join(arguments)})"


def format_request(
    section: str, case: str, request: dict[str, Any] | list[Any] | str,
) -> str:
    """Format a recorded request as a Python API call or an explicit missing-input note."""
    if isinstance(request, list):
        return "; ".join(
            format_request(section, case, item) if isinstance(item, dict)
            else python_repr(item)
            for item in request
        )
    if isinstance(request, dict):
        if "method" in request and "kwargs" in request:
            return format_shotgun_call(request["method"], request["kwargs"])
        if section == "mutation_defaults":
            return format_shotgun_call(
                "create",
                {
                    "entity_type": request["entity_type"],
                    "data": request["data"],
                    "return_fields": request["fields"],
                },
            )
        if "captured_input" in request:
            return f"# captured input: {python_repr(request['captured_input'])}"
        if request:
            return f"# captured input: {python_repr(request)}"
    method = {
        "dotted_queries": "find",
        "summarize_queries": "summarize",
        "text_search_queries": "text_search",
    }.get(section)
    if method:
        return f"sg.{method}(...)  # {case}; arguments not stored in fixture"
    return f"# {case}; request arguments not stored in fixture"


def format_result(result: Any) -> str:
    """Format a recorded return value or exception without capture metadata."""
    if result == "Not separately captured.":
        return "<result not separately captured>"
    if isinstance(result, dict):
        error = result.get("error")
        if isinstance(error, dict):
            exception_type = error.get("type", "Fault")
            message = error.get("message", "")
            return f"{exception_type}({message!r})"
        if "fault" in result and "message" in result:
            return f"{result['fault']}({result['message']!r})"
        if result.get("outcome") == "error" and "message" in result:
            return f"Fault({result['message']!r})"
        if result.get("outcome") == "result" and "result" in result:
            return python_repr(result["result"])
        if isinstance(error, str):
            return f"Fault({error!r})"
    return python_repr(result)


def captured_case_parts(
    record: dict[str, Any], section: str,
) -> tuple[dict[str, Any] | list[Any] | str, Any]:
    """Separate the recorded request/input from its result or captured fault."""
    metadata = {
        "label", "query_id", "outcome", "started_at", "finished_at", "elapsed_seconds",
    }
    outputs = {"result", "error", "fault", "message", "response", "values"}
    outputs.add("request")
    input_data = {key: value for key, value in record.items() if key not in metadata | outputs}
    result_data = {
        key: record[key]
        for key in ("outcome", "result", "error", "fault", "message", "response")
        if key in record
    }
    if "values" in record and section == "mutation_defaults":
        input_data.pop("values", None)
        result_data = record["values"]
    elif "values" in record and section == "booking_mutations":
        input_data.pop("values", None)
        result_data["values"] = record["values"]
    elif "retired" in record and "active_after_revive" in record:
        input_data = {key: record[key] for key in ("kind",) if key in record}
        result_data.update(
            retired=record["retired"],
            active_after_revive=record["active_after_revive"],
        )
    elif section == "calendar_precedence_mutations" and "due_date" in record:
        input_data = {"rules": record["rules"]}
        result_data = {"due_date": record["due_date"]}
    elif section == "workday_rule_mutations" and {
        "owner", "created", "deleted", "revived",
    } <= record.keys():
        input_data = {"owner": record["owner"]}
        result_data = {
            key: record[key] for key in ("created", "deleted", "revived")
        }
    if "request" in record:
        input_data = record["request"]
    return input_data or "Request arguments not stored in fixture.", result_data or "Not separately captured."


def captured_test_rows(
    query_results: dict[str, Any],
) -> list[tuple[str, str, dict[str, Any] | list[Any] | str, Any]]:
    """Collect every captured case, including named observations in dictionary sections."""
    excluded = {
        "format_version", "captured_at", "api_version", "server_version",
        "datetime_policy", "finished_at", "seed", "operator_matrix", "_request_metadata",
        "_rest_exchange_metadata", "_rest_setup_metadata", "rest_api_version", "rest_spec",
    }
    rows: list[tuple[str, str, dict[str, Any] | list[Any] | str, Any]] = []
    for section, captured in query_results.items():
        if section in excluded:
            continue
        request_metadata = query_results.get("_request_metadata", {}).get(section, {})
        if isinstance(captured, list):
            for index, record in enumerate(captured, start=1):
                if isinstance(record, dict):
                    case = record.get("query_id") or record.get("label") or f"case-{index:03d}"
                    request, result = captured_case_parts(record, section)
                    if case in request_metadata:
                        request = request_metadata[case]
                else:
                    case = f"case-{index:03d}"
                    request, result = "Request arguments not stored in fixture.", record
                rows.append((section, str(case), request, result))
        elif isinstance(captured, dict):
            for name, value in captured.items():
                if section == "work_schedule_api" and name in {"rule_specs", "task_specs"}:
                    continue
                if (
                    isinstance(value, list)
                    and value
                    and all(isinstance(item, dict) and "label" in item for item in value)
                ):
                    for record in value:
                        request, result = captured_case_parts(record, section)
                        if request == "Request arguments not stored in fixture.":
                            request = request_metadata.get(record.get("label"), request)
                        rows.append((section, f"{name}/{record['label']}", request, result))
                elif section == "work_schedule_api" and name == "update_payloads":
                    rows.append(
                        (
                            section, name,
                            request_metadata.get(name, {"captured_input": value}),
                            value,
                        )
                    )
                else:
                    request = request_metadata.get(name, "Request arguments not stored in fixture.")
                    rows.append((section, str(name), request, value))
        else:
            rows.append((section, section, "Request arguments not stored in fixture.", captured))
    return rows


def rest_test_rows(
    results: dict[str, Any],
) -> list[tuple[str, str, dict[str, Any], list[dict[str, Any]]]]:
    """Collect REST cases and their HTTP exchanges, including named observations."""
    rows = []
    exchange_metadata = results.get("_rest_exchange_metadata", {})
    for section in REST_SECTIONS:
        if section not in results:
            continue
        captured = results[section]

        def append(case: str, record: Any) -> None:
            """Keep one case and use named exchange metadata when needed."""
            data = record if isinstance(record, dict) else {"result": record}
            exchanges = data.get("rest_exchanges", exchange_metadata.get(section, {}).get(case, []))
            rows.append((section, case, data, exchanges))

        def case_name(record: Any, index: int) -> str:
            """Use stable query IDs, labels, or entity-name variants where available."""
            if isinstance(record, dict):
                if record.get("query_id") or record.get("label"):
                    return str(record.get("query_id") or record["label"])
                if record.get("variant"):
                    return f"{record.get('entity_type') or record.get('form')}/{record['variant']}"
                if record.get("entity_type"):
                    return str(record["entity_type"])
            return f"case-{index:03d}"

        if isinstance(captured, list):
            for index, record in enumerate(captured, 1):
                append(case_name(record, index), record)
        elif isinstance(captured, dict):
            for name, value in captured.items():
                if isinstance(value, list) and value and all(isinstance(item, dict) for item in value):
                    for index, record in enumerate(value, 1):
                        append(f"{name}/{case_name(record, index)}", record)
                else:
                    append(name, value)
        else:
            append(section, captured)
    return rows


def render_rest_query_matrix(
    rpc_results: dict[str, Any], rest_results: dict[str, Any],
) -> list[str]:
    """Render paired RPC calls and the actual REST exchanges for every captured case."""
    rpc_requests = {
        (section, case): request
        for section, case, request, _ in captured_test_rows(rpc_results)
    }
    rows = rest_test_rows(rest_results)
    lines = ["", "## REST captures", ""]
    current = None
    for section, case, record, exchanges in rows:
        if section != current:
            current = section
            lines.extend([
                f"### REST `{section}`", "",
                "| Case | Shotgun call | REST request | Status / response |",
                "| --- | --- | --- | --- |",
            ])
        request = rpc_requests.get((section, case), record.get("request"))
        if request is None and "method" in record and "kwargs" in record:
            request = {"method": record["method"], "kwargs": record["kwargs"]}
        rpc_call = format_request(section, case, request) if request is not None else "REST-only case"
        request_parts = []
        response_parts = []
        for exchange in exchanges:
            sent, received = exchange["request"], exchange["response"]
            query = urlencode(sent.get("query") or [])
            path = sent["path"] + ("?" + query if query else "")
            body = "" if sent.get("body") is None else f" {python_repr(sent['body'])}"
            request_parts.append(f"{sent['method']} {path}{body}")
            response_parts.append(f"{received['status']} {python_repr(received.get('body'))}")
        lines.append(
            f"| `{case}` | {python_cell(rpc_call)} | "
            f"{python_cell('; '.join(request_parts) or 'No HTTP exchange captured')} | "
            f"{python_cell('; '.join(response_parts) or format_result(record))} |"
        )
    lines.append("")
    return lines


def render_query_matrix(
    query_results: dict[str, Any], rest_results: dict[str, Any] | None = None,
) -> str:
    """Render the operator matrix and every captured test with its recorded result."""
    operator_matrix = query_results["operator_matrix"]
    rows = captured_test_rows(query_results)
    sections: dict[str, list[tuple[str, dict[str, Any] | list[Any] | str, Any]]] = {}
    for section, case, request, result in rows:
        sections.setdefault(section, []).append((case, request, result))

    lines = [
        "# Shotgun Query Test Matrix",
        "",
        "The reference pickle at `python_tests/test_data/shotgun_queries.pkl` stores query inputs,",
        "replayable synthetic seed data, and results or faults captured from a real Shotgun server.",
        "Tests replay the queries against fake-sg with that seed data to compare behavior.",
        "",
        f"This document lists all {len(rows)} captured cases in the fixture, including every saved",
        "query and mutation section. The request/input column shows recorded inputs; where the",
        "fixture only stores a label and result, that limitation is called out. Capture timestamps",
        "and elapsed timings are omitted.",
        "",
        "## Filter operator matrix",
        "",
        "| Field type | Supported filter operators |",
        "| --- | --- |",
    ]
    for kind, details in sorted(operator_matrix.items()):
        operators = [
            operator for operator, supported in details["operators"].items() if supported
        ]
        supported = ", ".join(f"`{operator}`" for operator in operators) or "None"
        lines.append(f"| `{kind}` | {supported} |")
    lines.extend(["", "## Captured cases by section", "", "| Section | Cases |", "| --- | ---: |"])
    for section, cases in sections.items():
        lines.append(f"| `{section}` | {len(cases)} |")
    lines.extend(["", "## Captured requests and results", ""])
    for section, cases in sections.items():
        lines.extend(
            [
                f"### `{section}` ({len(cases)} cases)",
                "",
                "| Case | Request / input | Result |",
                "| --- | --- | --- |",
            ]
        )
        for case, request, result in cases:
            lines.append(
                f"| `{case}` | {python_cell(format_request(section, case, request))} | "
                f"{python_cell(format_result(result))} |"
            )
        lines.append("")
    if rest_results is not None:
        lines.extend(render_rest_query_matrix(query_results, rest_results))
    return "\n".join(lines)


def write_query_matrix(
    path: Path = DEFAULT_QUERY_MATRIX_FILE,
    query_file: Path = DEFAULT_QUERY_FILE,
    rest_query_file: Path = DEFAULT_REST_QUERY_FILE,
) -> None:
    """Overwrite the generated document from the trusted RPC and optional REST fixtures."""
    with query_file.open("rb") as stream:
        query_results = pickle.load(stream)
    rest_results = None
    if rest_query_file.is_file():
        with rest_query_file.open("rb") as stream:
            rest_results = pickle.load(stream)
    with path.open("w", encoding="utf-8", newline="\n") as stream:
        stream.write(render_query_matrix(query_results, rest_results))


def filter_arguments(
    kind: str,
    operator: str,
    shotgun_data_snapshot: dict[str, Any],
) -> list[tuple[str, list[Any]]]:
    """Pick present, absent, boundary, and null values from the small seed dataset."""
    anchor = datetime.fromisoformat(shotgun_data_snapshot["anchor_utc"])
    entities = shotgun_data_snapshot["entities"]
    if kind == "image":
        return [("presence", [None])]
    if kind == "checkbox":
        return [("true", [True]), ("false", [False])]
    if kind in {"date", "date_time"}:
        if operator in {"in_last", "not_in_last", "in_next", "not_in_next"}:
            return [
                (unit.lower(), [48 if unit == "HOUR" else 2, unit])
                for unit in ("HOUR", "DAY", "WEEK", "MONTH", "YEAR")
            ]
        if operator.startswith("in_calendar_"):
            return [(f"offset_{offset}", [offset]) for offset in (-1, 0, 1)]
        values: list[Any] = [
            anchor - timedelta(days=1),
            anchor,
            anchor + timedelta(days=1),
        ]
        absent: Any = anchor + timedelta(days=400)
        if kind == "date":
            values = [value.date().isoformat() for value in values]
            absent = absent.date().isoformat()
    elif kind in {"entity", "multi_entity", "tag_list", "addressing"}:
        first, second = {
            "entity": ("asset_alpha", "shot"),
            "multi_entity": ("asset_alpha", "shot"),
            "tag_list": ("tag_alpha", "tag_beta"),
            "addressing": ("group", "recipient"),
        }[kind]
        values = [entities[first], entities[second]]
        absent = {"type": values[0]["type"], "id": -1}
        if operator in {"type_is", "type_is_not"}:
            return [("first_type", [values[0]["type"]]), ("other_type", ["Task"])]
        if operator.startswith("name_"):
            needle = {
                "name_contains": "middle",
                "name_not_contains": "middle",
                "name_is": shotgun_data_snapshot["entity_names"][first],
                "name_starts_with": "Alpha",
                "name_ends_with": "Omega",
            }[operator]
            return [("present", [needle]), ("absent", ["missing synthetic name"])]
    elif kind in {"text", "list", "status_list"}:
        values = (
            ["Alpha", "Beta", "Gamma"]
            if kind == "list"
            else shotgun_data_snapshot["status_values"]
            if kind == "status_list"
            else ["Alpha middle Omega", "alpha middle omega", "Beta_100%_Tail"]
        )
        absent = "missing synthetic value"
        if operator in {"contains", "not_contains", "starts_with", "ends_with"}:
            needle = {
                "contains": "middle",
                "not_contains": "middle",
                "starts_with": "Alpha",
                "ends_with": "Omega",
            }[operator]
            cases = [("present", [needle]), ("absent", [absent])]
            if operator in {"contains", "not_contains"}:
                cases.extend(
                    [("literal_percent", ["%"]), ("literal_underscore", ["_"])]
                )
            return cases
    else:
        values = [-10, 0, 10]
        if kind in {"float", "currency"}:
            values = [-10.5, 0.0, 10.5]
        absent = 999.0 if kind in {"float", "currency"} else 999
    if operator in {"type_is", "type_is_not"}:
        raise ValueError(f"No link values are available for {kind}")
    if operator in {"contains", "not_contains"}:
        return [("present", [values[0]]), ("absent", [absent])]
    if operator in {"in", "not_in"}:
        return [
            ("list", [[values[0], values[1]]]),
            ("expanded", [values[0], values[1]]),
            ("absent", [[absent]]),
        ]
    if operator in {"between", "not_between"}:
        return [
            ("bounds", [values[0], values[-1]]),
            ("equal_bounds", [values[1], values[1]]),
            ("absent", [absent, absent]),
        ]
    cases = [("present", [values[1]]), ("absent", [absent])]
    if operator in {"is", "is_not"}:
        cases.append(("null", [None]))
        if kind == "text":
            cases.append(("empty", [""]))
    return cases


def make_queries(shotgun_data_snapshot: dict[str, Any]) -> list[dict[str, Any]]:
    """Build project-scoped find and find_one calls for each valid filter and key option."""
    queries: list[dict[str, Any]] = []
    project = shotgun_data_snapshot["project"]
    entities = shotgun_data_snapshot["entities"]

    def add(
        name: str,
        entity_type: str,
        filters: list[Any],
        fields: list[str] | None,
        field_type: str | None = None,
        operator: str | None = None,
        variant: str = "baseline",
        client_validation_error: bool = False,
        **options: Any,
    ) -> None:
        """Add matching find and find_one calls with the same explicit query settings."""
        common = {
            "entity_type": entity_type,
            "filters": filters,
            "fields": fields,
            "order": [{"field_name": "id", "direction": "asc"}],
            "filter_operator": "all",
            "retired_only": False,
            "include_archived_projects": True,
            "additional_filter_presets": None,
        }
        for method in ("find", "find_one"):
            kwargs = dict(common)
            if method == "find":
                kwargs.update(limit=0, page=0)
            kwargs.update(
                {
                    key: value
                    for key, value in options.items()
                    if method == "find" or key not in {"limit", "page"}
                }
            )
            query = {
                "query_id": f"{name}/{method}",
                "method": method,
                "kwargs": kwargs,
                "field_type": field_type,
                "operator": operator,
                "variant": variant,
            }
            if client_validation_error:
                query["client_validation_error"] = True
            queries.append(query)

    for kind, operators in VALID_FILTERS.items():
        if not operators:
            continue
        binding = shotgun_data_snapshot["fields"][kind]
        entity_type, field = binding["entity_type"], binding["field"]
        for operator in operators:
            for variant, values in filter_arguments(
                kind, operator, shotgun_data_snapshot
            ):
                # Exclude image fields from results because their values contain the real server address.
                fields = (
                    [binding["name_field"]]
                    if kind == "image"
                    else [
                        binding["name_field"],
                        field,
                    ]
                )
                add(
                    f"{kind}/{operator}/{variant}",
                    entity_type,
                    [["project", "is", project], [field, operator, *values]],
                    fields,
                    kind,
                    operator,
                    variant,
                )

    scope = [["project", "is", project]]
    number = shotgun_data_snapshot["fields"]["number"]["field"]
    text = shotgun_data_snapshot["fields"]["text"]["field"]
    option_queries = [
        (
            "all",
            [*scope, [number, "greater_than", -1], [text, "contains", "middle"]],
            {},
        ),
        (
            "nested_any",
            [
                *scope,
                {
                    "filter_operator": "any",
                    "filters": [
                        [number, "is", -10],
                        [number, "is", 10],
                    ],
                },
            ],
            {},
        ),
        (
            "nested_all_any",
            [
                *scope,
                {
                    "filter_operator": "all",
                    "filters": [
                        [number, "greater_than", -11],
                        {
                            "filter_operator": "any",
                            "filters": [
                                [text, "starts_with", "Alpha"],
                                [text, "ends_with", "Tail"],
                            ],
                        },
                    ],
                },
            ],
            {},
        ),
        (
            "top_level_any",
            [
                {
                    "filter_operator": "all",
                    "filters": [
                        *scope,
                        [number, "is", value],
                    ],
                }
                for value in (-10, 10)
            ],
            {"filter_operator": "any"},
        ),
        ("no_match", [*scope, ["id", "is", -1]], {}),
        ("retired", scope, {"retired_only": True}),
        (
            "descending",
            scope,
            {
                "order": [
                    {"field_name": number, "direction": "desc"},
                    {"field_name": "id", "direction": "asc"},
                ]
            },
        ),
        ("page_one", scope, {"limit": 2, "page": 1}),
        ("page_two", scope, {"limit": 2, "page": 2}),
        ("page_past_end", scope, {"limit": 2, "page": 99}),
        ("exclude_archived", scope, {"include_archived_projects": False}),
    ]
    for name, filters, options in option_queries:
        add(f"options/{name}", "Asset", filters, ["code", number, text], **options)
    add("options/default_fields", "Asset", scope, None, order=None)

    link = shotgun_data_snapshot["fields"]["entity"]
    for linked_type in ("Shot", "Asset"):
        deep_field = f"{link['field']}.{linked_type}.project.Project.code"
        add(
            f"deep/{linked_type}/project_code",
            link["entity_type"],
            [*scope, [deep_field, "is", shotgun_data_snapshot["project_code"]]],
            [link["name_field"], deep_field],
        )
        add(
            f"deep/{linked_type}/null",
            link["entity_type"],
            [*scope, [deep_field, "is", None]],
            [link["name_field"], deep_field],
        )
    add(
        "reverse/asset_shots",
        "Asset",
        [
            *scope,
            ["shots", "is", entities["shot"]],
        ],
        ["code", "shots"],
    )
    add(
        "reverse/shot_assets",
        "Shot",
        [
            *scope,
            ["assets", "is", entities["asset_alpha"]],
        ],
        ["code", "assets"],
    )
    secondary = entities["secondary_project"]
    recipient = entities["recipient"]
    second_recipient = entities["second_recipient"]
    user_ids = [recipient["id"], second_recipient["id"], entities["unlinked_recipient"]["id"]]
    project_ids = [project["id"], secondary["id"]]
    user_scope = [["id", "in", user_ids]]
    project_scope = [["id", "in", project_ids]]
    project_user_scope = [["project", "is", project]]
    asset_shot_scope = [["asset", "is", entities["asset_alpha"]]]
    connection_queries = [
        (
            "project_user/role",
            "ProjectUserConnection",
            [*project_user_scope, ["sg_fake_sg_role", "is", "Lead"]],
            ["project", "user", "sg_fake_sg_role"],
        ),
        (
            "project_user/dotted_project",
            "ProjectUserConnection",
            [*project_user_scope, ["project.Project.code", "is", shotgun_data_snapshot["project_code"]]],
            ["project.Project.code", "user.HumanUser.name", "sg_fake_sg_role"],
        ),
        (
            "project_user/dotted_user",
            "ProjectUserConnection",
            [*project_user_scope, ["user.HumanUser.name", "contains", "Beta"]],
            ["project", "user", "sg_fake_sg_role"],
        ),
        (
            "asset_shot/dotted_shot",
            "AssetShotConnection",
            [*asset_shot_scope, ["shot.Shot.code", "contains", "Beta"]],
            ["asset", "shot", "asset.Asset.code", "shot.Shot.code"],
        ),
        (
            "user/all_memberships",
            "HumanUser",
            user_scope,
            ["name", "projects"],
        ),
        (
            "user/projects_primary",
            "HumanUser",
            [*user_scope, ["projects", "is", project]],
            ["name", "projects"],
        ),
        (
            "user/projects_secondary_dotted",
            "HumanUser",
            [*user_scope, ["projects.Project.code", "is", shotgun_data_snapshot["secondary_project_code"]]],
            ["name", "projects"],
        ),
        (
            "user/projects_missing_dotted",
            "HumanUser",
            [*user_scope, ["projects.Project.code", "is", "missing synthetic project"]],
            ["name", "projects"],
        ),
        (
            "project/users_dotted",
            "Project",
            [*project_scope, ["users.HumanUser.name", "contains", "Beta"]],
            ["code", "users"],
        ),
        (
            "asset/shots_dotted",
            "Asset",
            [*scope, ["shots.Shot.code", "contains", "Beta"]],
            ["code", "shots"],
        ),
        (
            "asset/shots_missing_dotted",
            "Asset",
            [*scope, ["shots.Shot.code", "contains", "missing synthetic shot"]],
            ["code", "shots"],
        ),
    ]
    for name, entity_type, filters, fields in connection_queries:
        add(f"connection/{name}", entity_type, filters, fields)
    list_field = shotgun_data_snapshot["fields"]["list"]["field"]
    date_field = shotgun_data_snapshot["fields"]["date"]["field"]
    invalid_filters = [
        ("unknown_field", ["sg_fake_sg_no_such_field", "is", "x"], False),
        ("unknown_operator", ["code", "fake_sg_invalid_operator", "x"], False),
        ("number_wrong_type", [number, "is", "not-a-number"], False),
        ("date_invalid", [date_field, "is", "not-a-date"], False),
        ("list_wrong_type", [list_field, "is", 123], False),
        ("list_mixed_types", [list_field, "in", ["Alpha", 123]], False),
        ("list_unsupported_operator", [list_field, "greater_than", "Alpha"], False),
        ("filter_item", "not-a-filter", True),
        (
            "nested_operator",
            {"filter_operator": "invalid", "filters": [["code", "is", "x"]]},
            True,
        ),
    ]
    for name, condition, client_validation_error in invalid_filters:
        add(
            f"invalid/{name}",
            "Asset",
            [*scope, condition],
            ["code"],
            client_validation_error=client_validation_error,
        )
    return queries


CUSTOM_TYPES = (
    "checkbox",
    "currency",
    "date",
    "date_time",
    "duration",
    "float",
    "list",
    "number",
    "percent",
    "text",
    "timecode",
)
THUMBNAIL = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8"
    "/x8AAwMCAO+jRZkAAAAASUVORK5CYII="
)


def find_test_fields(
    client: Shotgun,
) -> tuple[dict[str, dict[str, Any]], list[dict[str, Any]]]:
    """Find compatible fields or create the small set needed by the filter tests."""
    schema = client.schema_field_read("Asset")
    fields: dict[str, dict[str, Any]] = {}
    definitions: list[dict[str, Any]] = []
    for kind in CUSTOM_TYPES:
        name = f"sg_fake_sg_{kind}"
        properties: dict[str, Any] = {}
        if kind == "checkbox":
            properties["default_value"] = False
        elif kind == "list":
            properties["valid_values"] = ["Alpha", "Beta", "Gamma"]
        if name not in schema:
            name = client.schema_field_create(
                "Asset", kind, f"Fake SG {kind}", properties
            )
            schema.update(client.schema_field_read("Asset", name))
        field = schema[name]
        if field["data_type"]["value"] != kind:
            raise ValueError(f"Existing synthetic field {name} has the wrong data type")
        for prop, expected in properties.items():
            if field["properties"][prop]["value"] != expected:
                raise ValueError(
                    f"Existing synthetic field {name} has incompatible {prop}"
                )
        fields[kind] = {
            "entity_type": "Asset",
            "field": name,
            "server_type": kind,
            "name_field": "code",
        }
        definitions.append(
            {
                "entity_type": "Asset",
                "field": name,
                "data_type": kind,
                "display_name": f"Fake SG {kind}",
                "properties": properties,
            }
        )
    for kind, entity, name, label in [
        ("entity", "Task", "entity", "content"),
        ("multi_entity", "Note", "note_links", "subject"),
        ("image", "Asset", "image", "code"),
        ("status_list", "Asset", "sg_status_list", "code"),
        ("tag_list", "Asset", "tags", "code"),
        ("addressing", "Note", "addressings_to", "subject"),
        ("summary", "Asset", "open_notes_count", "code"),
        ("url", "Asset", "sg_creative_brief", "code"),
        ("serializable", "Project", "tracking_settings", "name"),
        ("password", "HumanUser", "password_proxy", "name"),
        ("color", "Project", "color", "name"),
    ]:
        field = client.schema_field_read(entity, name)[name]
        fields[kind] = {
            "entity_type": entity,
            "field": name,
            "server_type": field["data_type"]["value"],
            "name_field": label,
        }
    for kind, operators in VALID_FILTERS.items():
        if operators and kind not in fields:
            raise ValueError(f"No seed field is available for documented type {kind}")
    connection_fields = client.schema_field_read("ProjectUserConnection")
    role_field = "sg_fake_sg_role"
    if role_field not in connection_fields:
        role_field = client.schema_field_create("ProjectUserConnection", "text", "Fake SG Role")
        if role_field != "sg_fake_sg_role":
            raise ValueError(f"Unexpected synthetic connection field name: {role_field}")
        connection_fields.update(client.schema_field_read("ProjectUserConnection", role_field))
    if connection_fields[role_field]["data_type"]["value"] != "text":
        raise ValueError(f"Existing synthetic field {role_field} has the wrong data type")
    definitions.append({
        "entity_type": "ProjectUserConnection", "field": role_field,
        "data_type": "text", "display_name": "Fake SG Role", "properties": {},
    })
    return fields, definitions


def seed_project(
    client: Shotgun,
    project_name: str | None,
    on_create: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Create filter seed records and optionally register each one immediately for cleanup."""
    if isinstance(client, RestShotgun):
        raise ValueError("Seed projects must be created with a JSON-RPC client")
    fields, definitions = find_test_fields(client)
    anchor = datetime.now(timezone.utc).replace(microsecond=0)
    suffix = uuid4().hex[:12]
    shotgun_data_snapshot: dict[str, Any] = {
        "format_version": 1,
        "anchor_utc": anchor.isoformat(),
        "fields": fields,
        "schema_fields": definitions,
        "entities": {},
        "entity_names": {},
        "operations": [],
        "thumbnail_base64": THUMBNAIL,
        "project_code": f"FAKE_SG_FILTERS_{suffix}",
        "seed_design": {
            "asset_rows": "lower, equal, higher, null, empty, and a retired equal row",
            "note_rows": "group only, user only, both recipients, and no recipients",
            "task_rows": "polymorphic Asset link, Shot link, and null for deep field hopping",
            "clock": "Relative date queries must be replayed at their recorded timestamps",
            "legacy_types": "Addressing and tag_list may be exposed as multi_entity in the schema",
        },
    }

    def create(key: str, entity: str, data: dict[str, Any]) -> dict[str, Any]:
        """Remember replay inputs without persisting server-added or private fields."""
        result = entity_link(client.create(entity, data))
        if on_create is not None:
            on_create(result)
        shotgun_data_snapshot["entities"][key] = result
        shotgun_data_snapshot["entity_names"][key] = (
            data.get("code")
            or data.get("name")
            or " ".join(
                data.get(part, "") for part in ("firstname", "lastname")
            ).strip()
        )
        shotgun_data_snapshot["operations"].append(
            {
                "method": "create",
                "entity_type": entity,
                "key": key,
                "id": result["id"],
                "data": data,
            }
        )
        return result

    def update(
        entity: dict[str, Any], data: dict[str, Any],
        multi_entity_update_modes: dict[str, str] | None = None,
    ) -> None:
        """Record explicit relationship changes so an emulator can reconstruct the same graph."""
        options = {}
        if multi_entity_update_modes is not None:
            options["multi_entity_update_modes"] = multi_entity_update_modes
        client.update(entity["type"], entity["id"], data, **options)
        shotgun_data_snapshot["operations"].append({
            "method": "update", "entity_type": entity["type"], "id": entity["id"],
            "data": data, **options,
        })

    def remember_connection(key: str, entity_type: str, filters: list[Any]) -> dict[str, Any]:
        """Find the generated connection and record how to remap its ID during replay."""
        connections = client.find(entity_type, filters, ["id"], limit=2)
        if len(connections) != 1:
            raise ValueError(f"Expected one synthetic {entity_type} for {key}")
        connection = entity_link(connections[0])
        shotgun_data_snapshot["entities"][key] = connection
        shotgun_data_snapshot["operations"].append({
            "method": "find_one", "entity_type": entity_type, "key": key,
            "id": connection["id"], "filters": filters, "fields": ["id"],
        })
        return connection

    project = create(
        "project",
        "Project",
        {
            "name": project_name or f"fake-sg filter reference {suffix}",
            "code": shotgun_data_snapshot["project_code"],
        },
    )
    shotgun_data_snapshot["project"] = project
    secondary_code = f"FAKE_SG_FILTERS_SECONDARY_{suffix}"
    shotgun_data_snapshot["secondary_project_code"] = secondary_code
    secondary = create("secondary_project", "Project", {
        "name": f"fake-sg filter reference secondary {suffix}", "code": secondary_code,
    })
    status = client.schema_field_read("Asset", "sg_status_list")["sg_status_list"]
    statuses = status["properties"]["valid_values"]["value"][:3]
    if len(statuses) < 2:
        raise ValueError("The seed needs at least two Asset status values")
    shotgun_data_snapshot["status_values"] = statuses
    texts = ["Alpha middle Omega", "alpha middle omega", "Beta_100%_Tail", None, ""]
    rows = []
    for index, key in enumerate(
        ("asset_alpha", "asset_beta", "asset_gamma", "asset_null", "asset_empty")
    ):
        data: dict[str, Any] = {"project": project, "code": key.replace("asset_", "")}
        if index == 0:
            data["code"] = "Alpha middle Omega"
        for kind in CUSTOM_TYPES:
            name = fields[kind]["field"]
            if kind == "text":
                value: Any = texts[index]
            elif kind == "checkbox":
                value = index % 2 == 0
            elif kind in {"date", "date_time"}:
                value = anchor + timedelta(days=index - 1) if index < 3 else None
                if kind == "date" and value is not None:
                    value = value.date().isoformat()
            elif kind == "list":
                value = ["Alpha", "Beta", "Gamma"][index] if index < 3 else None
            elif kind in {"float", "currency"}:
                value = [-10.5, 0.0, 10.5][index] if index < 3 else None
            else:
                value = [-10, 0, 10][index] if index < 3 else None
            data[name] = value
        data["sg_status_list"] = statuses[index % len(statuses)] if index < 3 else None
        rows.append(create(key, "Asset", data))
    shot = create(
        "shot", "Shot", {"project": project, "code": "Beta Delta", "assets": [rows[0]]}
    )
    group = create("group", "Group", {"code": f"Alpha {suffix} middle Omega"})
    recipient = create(
        "recipient",
        "HumanUser",
        {
            "login": f"fake_sg_reference_{suffix}",
            "firstname": "Beta",
            "lastname": "Delta",
            "sg_status_list": "dis",
        },
    )
    second_recipient = create("second_recipient", "HumanUser", {
        "login": f"fake_sg_reference_second_{suffix}", "firstname": "Gamma",
        "lastname": "Example", "sg_status_list": "dis",
    })
    unlinked_recipient = create("unlinked_recipient", "HumanUser", {
        "login": f"fake_sg_reference_unlinked_{suffix}", "firstname": "Unlinked",
        "lastname": "Example", "sg_status_list": "dis",
    })
    for entity, field in (
        (project, "users"), (secondary, "users"), (recipient, "projects"),
        (second_recipient, "projects"), (unlinked_recipient, "projects"),
    ):
        existing = client.find_one(entity["type"], [["id", "is", entity["id"]]], [field])
        if existing is None or existing[field]:
            raise ValueError(f"Synthetic {entity['type']} must start with an empty {field} field")
    update(project, {"users": [recipient]}, {"users": "add"})
    update(recipient, {"projects": [secondary]}, {"projects": "add"})
    update(project, {"users": [second_recipient]}, {"users": "add"})
    for key, linked_project, linked_user, role in (
        ("primary_user_connection", project, recipient, "Lead"),
        ("secondary_user_connection", secondary, recipient, "Reviewer"),
        ("second_user_connection", project, second_recipient, "Artist"),
    ):
        connection = remember_connection(
            key, "ProjectUserConnection",
            [["project", "is", linked_project], ["user", "is", linked_user]],
        )
        update(connection, {"sg_fake_sg_role": role})
    remember_connection(
        "asset_shot_connection", "AssetShotConnection",
        [["asset", "is", rows[0]], ["shot", "is", shot]],
    )
    tags = [
        create("tag_alpha", "Tag", {"name": f"Alpha {suffix} middle Omega"}),
        create("tag_beta", "Tag", {"name": f"Beta {suffix} Delta"}),
    ]
    for index, row in enumerate(rows):
        update(
            row,
            {
                "tags": [[tags[0]], [tags[1]], tags, [], []][index],
            },
        )
    for index, link in enumerate((rows[0], shot, None)):
        create(
            f"task_{index}",
            "Task",
            {
                "project": project,
                "content": f"synthetic deep link {index}",
                "entity": link,
            },
        )
    for index, recipients in enumerate(([group], [recipient], [group, recipient], [])):
        create(
            f"note_{index}",
            "Note",
            {
                "project": project,
                "subject": f"synthetic addressing {index}",
                "content": "Synthetic filter fixture",
                "addressings_to": recipients,
                "note_links": [[rows[0]], [shot], [rows[0], shot], []][index],
            },
        )
    retired = create(
        "asset_retired",
        "Asset",
        {
            "project": project,
            "code": "retired",
            fields["number"]["field"]: 0,
            fields["text"]["field"]: "Retired only",
        },
    )
    if not client.delete("Asset", retired["id"]):
        raise RuntimeError("The synthetic retirement failed")
    shotgun_data_snapshot["operations"].append(
        {"method": "delete", "entity_type": "Asset", "id": retired["id"]}
    )
    with TemporaryDirectory() as directory:
        image = Path(directory) / "synthetic.png"
        image.write_bytes(base64.b64decode(THUMBNAIL))
        client.upload_thumbnail("Asset", rows[0]["id"], str(image))
    shotgun_data_snapshot["operations"].append(
        {
            "method": "upload_thumbnail",
            "entity_type": "Asset",
            "id": rows[0]["id"],
            "content": "thumbnail_base64",
        }
    )
    return shotgun_data_snapshot


def capture_queries(
    client: Shotgun,
    shotgun_data_snapshot: dict[str, Any],
    private_values: list[str | None],
    server_version: tuple[int, ...] | None = None,
) -> dict[str, Any]:
    """Capture query outcomes, using an RPC-provided server version when supplied."""
    project = client.find_one(
        "Project",
        [["id", "is", shotgun_data_snapshot["project"]["id"]]],
        ["code"],
    )
    if project is None or project.get("code") != shotgun_data_snapshot["project_code"]:
        raise ValueError("The synthetic project was not found on the server")
    if server_version is None:
        server_version = client.server_caps.version
    if server_version is None:
        raise RuntimeError("The server did not report its version")
    entity_types = {
        entity["type"] for entity in shotgun_data_snapshot["entities"].values()
    }
    shotgun_data_snapshot = {
        **shotgun_data_snapshot,
        "server_field_types": sorted(
            {
                field["data_type"]["value"]
                for entity in sorted(entity_types)
                for field in client.schema_field_read(entity).values()
            }
        ),
    }
    query_results: dict[str, Any] = {
        "format_version": 1,
        "captured_at": datetime.now(timezone.utc).isoformat(),
        "api_version": version("shotgun-api3"),
        "server_version": tuple(server_version),
        "datetime_policy": "UTC; convert_datetimes_to_utc=False",
        "seed": shotgun_data_snapshot,
        "operator_matrix": make_filter_matrix(shotgun_data_snapshot),
        "queries": [],
    }
    queries = make_queries(shotgun_data_snapshot)
    for index, query in enumerate(queries, start=1):
        record = dict(query)
        trace = _ACTIVE_REQUEST_TRACE.get()
        sequence = trace.sequence if trace else 0
        record["started_at"] = datetime.now(timezone.utc).isoformat()
        start = perf_counter()
        try:
            result = getattr(client, query["method"])(**query["kwargs"])
        except AuthenticationFault:
            raise
        except Fault as error:
            record["elapsed_seconds"] = perf_counter() - start
            record["outcome"] = "error"
            record["error"] = {"type": type(error).__name__, "message": str(error)}
        except ShotgunError as error:
            if type(error) is not ShotgunError or not query.get("client_validation_error"):
                raise
            record["elapsed_seconds"] = perf_counter() - start
            record["outcome"] = "error"
            record["error"] = {"type": type(error).__name__, "message": str(error)}
        else:
            record["elapsed_seconds"] = perf_counter() - start
            record["result"] = result
            record["outcome"] = "result"
        record["finished_at"] = datetime.now(timezone.utc).isoformat()
        if trace:
            exchanges = trace.exchanges_since(sequence)
            if exchanges:
                record["rest_exchanges"] = exchanges
        check_public_data(record, private_values)
        query_results["queries"].append(record)
        if index % 100 == 0:
            print(f"Captured {index}/{len(queries)} queries")
    query_results["finished_at"] = datetime.now(timezone.utc).isoformat()
    check_public_data(query_results, private_values)
    return query_results


def capture_parent_retirement_mutations(
    client: Shotgun, seed: dict[str, Any], private_values: list[str | None],
) -> list[dict[str, Any]]:
    """Capture dependent retirement and revival using uniquely named synthetic records."""
    project = seed["entities"]["secondary_project"]
    cases = CaptureCases()
    for kind in ("Episode", "Playlist", "PublishedFile", "FilesystemLocation", "HumanUser"):
        marker = f"fake-sg-cascade-{uuid4().hex[:16]}"
        data = {"name": marker} if kind == "HumanUser" else {"project": project, "code": marker}
        records = []
        retired_parent = False
        try:
            parent = client.create(kind, data)
            records.append(parent)
            task = client.create("Task", {"project": project, "content": marker, "entity": parent})
            records.append(task)
            version = client.create("Version", {"project": project, "code": marker, "entity": parent})
            records.append(version)
            note = client.create("Note", {"project": project, "subject": marker, "note_links": [parent]})
            records.append(note)
            retired_parent = client.delete(kind, parent["id"])
            if not retired_parent:
                raise RuntimeError(f"Synthetic {kind} was not retired")
            retired = {
                row["type"]: client.find_one(row["type"], [["id", "is", row["id"]]], [], retired_only=True)
                is not None
                for row in (task, version, note)
            }
            if not client.revive(kind, parent["id"]):
                raise RuntimeError(f"Synthetic {kind} was not revived")
            retired_parent = False
            active = {
                row["type"]: client.find_one(row["type"], [["id", "is", row["id"]]], []) is not None
                for row in (task, version, note)
            }
            cases.append({"kind": kind, "retired": retired, "active_after_revive": active})
        finally:
            if retired_parent:
                client.revive(kind, parent["id"])
            for record in reversed(records):
                client.delete(record["type"], record["id"])
    cases.finish_rest_teardown()
    check_public_data(cases, private_values)
    return cases


def capture_booking_mutations(
    client: Shotgun, seed: dict[str, Any], private_values: list[str | None],
) -> list[dict[str, Any]]:
    """Capture Booking creation and update rules using disposable synthetic records."""
    project = seed["entities"]["secondary_project"]
    dates = {"start_date": "2031-02-04", "end_date": "2031-02-06"}
    fields = ["start_date", "end_date", "vacation"]
    cases = CaptureCases()
    for label, data in (
        ("missing_project", {"vacation": False, **dates}),
        ("vacation_with_project", {"project": project, "vacation": True, **dates}),
        ("missing_start", {"project": project}),
        ("missing_end", {"project": project, "start_date": dates["start_date"]}),
        ("reversed_dates", {"project": project, "start_date": dates["end_date"], "end_date": dates["start_date"]}),
        ("equal_dates", {"project": project, "start_date": dates["start_date"], "end_date": dates["start_date"]}),
        ("vacation_without_project", {"vacation": True, **dates}),
    ):
        try:
            booking = client.create("Booking", data, return_fields=fields)
        except AuthenticationFault:
            raise
        except Fault as error:
            cases.append({"label": label, "error": str(error)})
        else:
            try:
                cases.append({"label": label, "values": {field: booking[field] for field in fields}})
            finally:
                client.delete("Booking", booking["id"])
    booking = client.create("Booking", {"project": project, **dates})
    try:
        for label, data in (
            ("clear_start", {"start_date": None}),
            ("clear_end", {"end_date": None}),
            ("update_reversed", {"start_date": "2031-02-07"}),
            ("clear_project", {"project": None}),
            ("reset_dates", dates),
            ("reversed_start_first", {"start_date": "2031-02-07", "end_date": "2031-02-03"}),
            ("reversed_end_first", {"end_date": "2031-02-03", "start_date": "2031-02-07"}),
        ):
            try:
                response = client.update("Booking", booking["id"], data)
            except AuthenticationFault:
                raise
            except Fault as error:
                cases.append({"label": label, "error": str(error)})
            else:
                result = client.find_one("Booking", [["id", "is", booking["id"]]], fields)
                if result is None:
                    raise RuntimeError("Synthetic Booking disappeared")
                cases.append({
                    "label": label, "values": {field: result[field] for field in fields},
                    "response": {field: response[field] for field in data},
                })
    finally:
        client.delete("Booking", booking["id"])
    cases.finish_rest_teardown()
    check_public_data(cases, private_values)
    return cases


def capture_task_schedule_mutations(
    client: Shotgun, seed: dict[str, Any], private_values: list[str | None],
) -> list[dict[str, Any]]:
    """Capture disposable unsplit Task scheduling transitions for replay."""
    project = seed["entities"]["secondary_project"]
    fields = ["start_date", "due_date", "duration", "milestone"]
    initials = [
        {}, {"start_date": "2026-12-07"}, {"due_date": "2026-12-10"},
        {"duration": 960}, {"start_date": "2026-12-07", "duration": 960},
        {"start_date": "2026-12-11", "duration": 1},
    ]
    updates = [
        {"start_date": "2026-12-11"}, {"due_date": "2026-12-06"},
        {"duration": 480}, {"duration": 0}, {"duration": -480}, {"duration": None},
        {"start_date": None}, {"due_date": None},
        {"start_date": "2026-12-07", "due_date": "2026-12-10", "duration": 120},
        {"start_date": "2026-12-10", "due_date": "2026-12-07"},
        {"duration": 960, "due_date": "2026-12-10"},
    ]
    cases = CaptureCases()
    for initial in initials:
        for update in updates:
            task = client.create("Task", {
                "project": project, "content": "synthetic schedule reference", **initial,
            })
            try:
                client.update("Task", task["id"], update)
                result = client.find_one("Task", [["id", "is", task["id"]]], fields)
                if result is None:
                    raise RuntimeError("Synthetic schedule Task disappeared")
                case = {
                    "initial": initial, "update": update,
                    "result": {field: result[field] for field in fields},
                }
                check_public_data(case, private_values)
                cases.append(case)
            finally:
                client.delete("Task", task["id"])
    cases.finish_rest_teardown()
    return cases


def capture_task_create_mutations(
    client: Shotgun, seed: dict[str, Any], private_values: list[str | None],
) -> list[dict[str, Any]]:
    """Capture scheduling precedence when creating disposable split and unsplit Tasks."""
    project = seed["entities"]["secondary_project"]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    splits = [
        {"start": "2026-12-07", "end": "2026-12-08"},
        {"start": "2026-12-10", "end": "2026-12-11"},
    ]
    cases = CaptureCases()
    for data in (
        {"splits": splits},
        {"splits": splits, "start_date": "2026-12-01", "duration": 1},
        {"splits": splits, "milestone": True},
        {"start_date": "2026-12-07", "due_date": "2026-12-11", "duration": 480},
        {"milestone": True, "start_date": "2026-12-07", "duration": 480},
    ):
        task = client.create("Task", {
            "project": project, "content": "synthetic create schedule", **data,
        }, return_fields=fields)
        try:
            case = {"data": data, "result": {field: task[field] for field in fields}}
            check_public_data(case, private_values)
            cases.append(case)
        finally:
            client.delete("Task", task["id"])
    cases.finish_rest_teardown()
    return cases


def capture_task_split_mutations(
    client: Shotgun, seed: dict[str, Any], private_values: list[str | None],
) -> list[dict[str, Any]]:
    """Capture disposable split Task updates and validation faults for replay."""
    project = seed["entities"]["secondary_project"]
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    first = {"start": "2026-12-07", "end": "2026-12-08"}
    second = {"start": "2026-12-10", "end": "2026-12-11"}
    splits = [first, second]
    zero_gap = [{"start": "2026-12-11", "end": "2026-12-11"},
                {"start": "2026-12-14", "end": "2026-12-14"}]
    three_splits = [{"start": "2026-12-07", "end": "2026-12-07"},
                    {"start": "2026-12-09", "end": "2026-12-09"},
                    {"start": "2026-12-11", "end": "2026-12-11"}]
    transitions = [
        ({}, {"splits": splits}),
        ({}, {"splits": [dict(first, label="synthetic"), second]}),
        ({}, {"splits": zero_gap}),
        ({}, {"splits": splits, "start_date": "2026-12-01", "duration": 1}),
        ({}, {"splits": splits, "milestone": True}),
        ({}, {"splits": splits, "milestone": True, "due_date": "2026-12-19"}),
        ({}, {"splits": None, "start_date": "2026-12-07", "duration": 960}),
        ({}, {"splits": [], "start_date": "2026-12-07", "duration": 960}),
        ({}, {"splits": [first], "start_date": "2026-12-07"}),
        ({}, {"splits": None, "milestone": True, "start_date": "2026-12-07"}),
        ({"milestone": True, "start_date": "2026-12-07"},
         {"splits": splits, "milestone": False, "duration": 480}),
        ({"milestone": True, "start_date": "2026-12-07"},
         {"splits": None, "milestone": False, "duration": 480}),
        ({"milestone": True, "start_date": "2026-12-07"},
         {"splits": None, "start_date": "2026-12-14"}),
        ({"splits": splits}, {"splits": splits}),
        ({"splits": splits}, {"splits": splits, "milestone": True}),
        ({"splits": splits}, {"splits": None}),
        ({"splits": splits}, {"splits": []}),
        ({"splits": splits}, {"splits": [first]}),
        ({"splits": splits}, {"splits": None, "start_date": "2026-12-14"}),
        ({"splits": splits}, {"splits": None, "start_date": None}),
        ({"splits": splits}, {"splits": None, "duration": 480}),
        ({"splits": splits}, {"splits": None, "due_date": "2026-12-18"}),
        ({"splits": splits}, {"splits": None, "milestone": False}),
        ({"splits": splits}, {"splits": None, "milestone": True}),
        ({"splits": splits}, {"splits": None, "milestone": True, "start_date": "2026-12-14"}),
        ({"splits": splits}, {"splits": [], "milestone": True, "start_date": "2026-12-14"}),
        ({"splits": splits}, {"start_date": "2026-12-08"}),
        ({"splits": splits}, {"start_date": "2026-12-12"}),
        ({"splits": splits}, {"start_date": None}),
        ({"splits": splits}, {"due_date": None}),
        ({"splits": splits}, {"due_date": "2026-12-10"}),
        ({"splits": splits}, {"due_date": "2026-12-09"}),
        ({"splits": splits}, {"due_date": "2026-12-08"}),
        ({"splits": splits}, {"due_date": "2026-12-04"}),
        ({"splits": splits}, {"due_date": "2026-12-06"}),
        ({"splits": splits}, {"due_date": "2026-12-12"}),
        ({"splits": splits}, {"due_date": "2026-12-18"}),
        ({"splits": splits}, {"duration": None}),
        ([{"splits": splits}, {"duration": None}], {"start_date": "2026-12-14"}),
        ([{"splits": splits}, {"duration": None}], {"due_date": "2026-12-18"}),
        ([{"splits": splits}, {"duration": None}], {"splits": None}),
        ([{"splits": splits}, {"duration": None}], {"start_date": None}),
        ([{"splits": splits}, {"duration": None}], {"due_date": None}),
        ([{"splits": splits}, {"duration": 1441}], {"start_date": "2026-12-14"}),
        ([{"splits": splits}, {"duration": 1441}], {"start_date": None}),
        ([{"splits": splits}, {"duration": 1441}], {"due_date": None}),
        ([{"splits": splits}, {"duration": 1441}], {"splits": None}),
        ([{"splits": splits}, {"duration": 1441}],
         {"start_date": None, "due_date": "2026-12-18"}),
        ({"splits": splits}, {"duration": -480}),
        ({"splits": splits}, {"duration": 481}),
        ({"splits": splits}, {"duration": 960}),
        ({"splits": splits}, {"duration": 1440}),
        ({"splits": splits}, {"duration": 1441}),
        ({"splits": splits}, {"duration": 1921}),
        ({"splits": splits}, {"duration": 2400}),
        ({"splits": splits}, {"start_date": "2026-12-14", "duration": 1440}),
        ({"splits": splits}, {"start_date": "2026-12-14", "duration": 1441}),
        ({"splits": splits}, {"start_date": "2026-12-14", "duration": 480}),
        ({"splits": splits}, {"start_date": "2026-12-14", "duration": 0}),
        ({"splits": splits}, {"start_date": "2026-12-12", "duration": 1440}),
        ({"splits": splits}, {"start_date": "2026-12-14", "duration": None}),
        ({"splits": splits}, {"start_date": None, "duration": 480}),
        ({"splits": splits}, {"start_date": None, "duration": None}),
        ({"splits": splits}, {"due_date": None, "duration": 480}),
        ({"splits": splits}, {"due_date": None, "duration": None}),
        ({"splits": splits}, {"start_date": None, "due_date": "2026-12-18"}),
        ({"splits": splits}, {"start_date": "2026-12-14", "due_date": None}),
        ({"splits": splits}, {"start_date": None, "due_date": None}),
        ({"splits": splits}, {"start_date": None, "due_date": "2026-12-18", "duration": 480}),
        ({"splits": splits}, {"start_date": "2026-12-14", "due_date": None, "duration": None}),
        ({"splits": splits}, {"start_date": "2026-12-14", "due_date": "2026-12-18"}),
        ({"splits": splits}, {"start_date": "2026-12-14", "due_date": "2026-12-15"}),
        ({"splits": splits}, {"start_date": "2026-12-14", "due_date": "2026-12-16"}),
        ({"splits": splits}, {"start_date": "2026-12-14", "due_date": "2026-12-13"}),
        ({"splits": splits}, {"start_date": "2026-12-12", "due_date": "2026-12-12"}),
        ({"splits": splits}, {"due_date": "2026-12-18", "duration": 1440}),
        ({"splits": splits}, {"due_date": "2026-12-18", "duration": None}),
        ({"splits": splits}, {"start_date": "2026-12-14",
                              "due_date": "2026-12-18", "duration": 480}),
        ({"splits": zero_gap}, {"start_date": "2026-12-07"}),
        ({"splits": three_splits}, {"duration": 960}),
        ({"splits": three_splits}, {"start_date": "2026-12-14"}),
        ({"splits": three_splits}, {"due_date": "2026-12-09"}),
        ({"splits": three_splits}, {"due_date": "2026-12-10"}),
        ({"splits": [dict(first, label="synthetic"), second]}, {"duration": 1440}),
        ({"splits": [dict(first, label="synthetic"), second]}, {"due_date": "2026-12-13"}),
        ({"splits": splits}, {"splits": [first, {"start": "2026-12-08", "end": "2026-12-11"}]}),
        ({"splits": splits}, {"splits": [first, {"start": "2026-12-09", "end": "2026-12-10"}]}),
        ({"splits": splits}, {"splits": [first, {"start": "2026-12-12", "end": "2026-12-13"}]}),
        ({"splits": splits}, {"splits": [first, {"start": "2026-12-11", "end": "2026-12-10"}]}),
    ]
    cases = CaptureCases()
    for setup, update in transitions:
        task = client.create("Task", {"project": project, "content": "synthetic split reference"})
        try:
            for step in (setup if isinstance(setup, list) else [setup]):
                if step:
                    client.update("Task", task["id"], step)
            case = {"setup": setup, "update": update}
            try:
                response = client.update("Task", task["id"], update)
            except AuthenticationFault:
                raise
            except Fault as error:
                case["error"] = str(error).replace(f"Task: {task['id']}", "Task: <id>")
            else:
                case["update_result"] = {field: response[field] for field in update}
            result = client.find_one("Task", [["id", "is", task["id"]]], fields)
            if result is None:
                raise RuntimeError("Synthetic split Task disappeared")
            case["result"] = {field: result[field] for field in fields}
            check_public_data(case, private_values)
            cases.append(case)
        finally:
            client.delete("Task", task["id"])
    cases.finish_rest_teardown()
    return cases


def rpc_setup_client(client: Shotgun, setup_client: Shotgun | None) -> Shotgun:
    """Use a separate RPC client for setup when a capture uses REST."""
    if isinstance(client, RestShotgun):
        if setup_client is None or isinstance(setup_client, RestShotgun):
            raise ValueError("This REST capture requires a JSON-RPC setup client")
        return setup_client
    return client


def retire_calendar_rules(client: Shotgun, owner_field: str, owner: dict[str, Any]) -> None:
    """Retire rules belonging to a disposable owner before retiring that owner."""
    for rule in client.find("WorkDayRule", [[owner_field, "is", owner]], ["id"]):
        client.delete("WorkDayRule", rule["id"])


def capture_project_calendar_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture schedules using a disposable project's dated workday exception."""
    rules_client = rpc_setup_client(client, setup_client)
    project_data = {"name": f"synthetic calendar {uuid4().hex}"}
    project = rules_client.create("Project", project_data)
    cases = CaptureCases()
    fields = ["start_date", "due_date", "duration", "splits", "split_durations"]
    try:
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.remember_entity(project, "Project")
        client.work_schedule_update(
            "2026-12-09", False, description="synthetic holiday",
            project=project, recalculate_field="due_date",
        )
        for initial, update in [
            ({"start_date": "2026-12-07", "duration": 1440}, None),
            ({"due_date": "2026-12-10", "duration": 1440}, None),
            ({"start_date": "2026-12-07", "due_date": "2026-12-10"}, None),
            ({}, {"splits": [
                {"start": "2026-12-07", "end": "2026-12-08"},
                {"start": "2026-12-10", "end": "2026-12-11"},
            ]}),
        ]:
            task = client.create("Task", {
                "project": project, "content": "synthetic project calendar", **initial,
            })
            try:
                if update:
                    client.update("Task", task["id"], update)
                result = client.find_one("Task", [["id", "is", task["id"]]], fields)
                if result is None:
                    raise RuntimeError("Synthetic project calendar Task disappeared")
                case = {
                    "initial": initial, "update": update,
                    "result": {field: result[field] for field in fields},
                }
                check_public_data(case, private_values)
                cases.append(case)
            finally:
                client.delete("Task", task["id"])
        if isinstance(client, RestShotgun) and trace:
            cases[0]["setup"] = trace.normalize([rest_create_setup(project, project_data)])
    finally:
        retire_calendar_rules(rules_client, "project", project)
        rules_client.delete("Project", project["id"])
    return cases


def capture_user_calendar_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture disposable users' dated calendar overrides and reassignment effects."""
    rules_client = rpc_setup_client(client, setup_client)
    project_data = {"name": f"synthetic calendar {uuid4().hex}"}
    project = rules_client.create("Project", project_data)
    users = []
    user_data = []
    cases = CaptureCases()
    fields = ["start_date", "due_date", "duration", "splits", "split_durations"]
    try:
        for name in ("first", "second"):
            data = {
                "login": f"fake_sg_calendar_{name}_{uuid4().hex}",
                "firstname": name, "lastname": "Calendar", "sg_status_list": "dis",
            }
            user_data.append(data)
            users.append(rules_client.create("HumanUser", data))
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.remember_entity(project, "Project")
            for user in users:
                trace.remember_entity(user, "HumanUser")
            if isinstance(client, RestShotgun):
                cases._request_sequence = trace.sequence
        client.work_schedule_update(
            "2026-12-09", False, description="synthetic project holiday",
            project=project, recalculate_field="due_date",
        )
        client.work_schedule_update(
            "2026-12-09", True, description="synthetic user workday",
            user=users[0], recalculate_field="due_date",
        )
        scenarios = [
            ([], None, None),
            ([0], None, None),
            ([1], None, None),
            ([0, 1], None, None),
            ([1, 0], None, None),
            ([], [0], None),
            ([0], [], None),
            ([0], [1], None),
            ([], [0], [
                {"start": "2026-12-07", "end": "2026-12-08"},
                {"start": "2026-12-14", "end": "2026-12-15"},
            ]),
        ]
        for initial_users, updated_users, splits in scenarios:
            data = {
                "project": project, "content": "synthetic user calendar",
                "start_date": "2026-12-07", "duration": 1440,
                "task_assignees": [users[index] for index in initial_users],
            }
            task = client.create("Task", data)
            try:
                if splits:
                    client.update("Task", task["id"], {"splits": splits})
                if updated_users is not None:
                    client.update("Task", task["id"], {
                        "task_assignees": [users[index] for index in updated_users],
                    })
                result = client.find_one("Task", [["id", "is", task["id"]]], fields)
                if result is None:
                    raise RuntimeError("Synthetic user calendar Task disappeared")
                case = {
                    "initial_users": initial_users, "updated_users": updated_users,
                    "splits": splits, "result": {field: result[field] for field in fields},
                }
                check_public_data(case, private_values)
                cases.append(case)
            finally:
                client.delete("Task", task["id"])
        if isinstance(client, RestShotgun) and trace:
            cases[0]["setup"] = trace.normalize([
                rest_create_setup(project, project_data),
                *[rest_create_setup(user, data) for user, data in zip(users, user_data)],
            ])
    finally:
        retire_calendar_rules(rules_client, "project", project)
        for user in users:
            retire_calendar_rules(rules_client, "user", user)
        rules_client.delete("Project", project["id"])
        for user in users:
            rules_client.delete("HumanUser", user["id"])
    return cases


def capture_recurring_calendar_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture project and user weekly rules with optional inclusive date bounds."""
    rules_client = rpc_setup_client(client, setup_client)
    project_data = {"name": f"synthetic weekly calendar {uuid4().hex}"}
    project = rules_client.create("Project", project_data)
    user = None
    cases = CaptureCases()
    try:
        user_data = {
            "login": f"fake_sg_weekly_{uuid4().hex}", "firstname": "Weekly",
            "lastname": "Calendar", "sg_status_list": "dis",
        }
        user = rules_client.create("HumanUser", user_data)
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.remember_entity(project, "Project")
            trace.remember_entity(user, "HumanUser")
        for owner in ("project", "user"):
            for start, end in (
                (None, None), ("2026-12-09", None), (None, "2026-12-09"),
                ("2026-12-10", None), (None, "2026-12-08"),
                ("2026-12-09", "2026-12-09"),
            ):
                data = {
                    owner: project if owner == "project" else user,
                    "day_of_week": 3, "working": False, "precedence": 1,
                    "start_date": start, "end_date": end,
                }
                rule = rules_client.create("WorkDayRule", data)
                try:
                    if isinstance(client, RestShotgun) and trace:
                        trace.remember_entity(rule, "WorkDayRule")
                        cases._request_sequence = trace.sequence
                    task = client.create("Task", {
                        "project": project, "content": "synthetic weekly calendar",
                        "start_date": "2026-12-07", "duration": 1440,
                        "task_assignees": [user] if owner == "user" else [],
                    }, return_fields=["start_date", "due_date", "duration"])
                    try:
                        case = {
                            "owner": owner, "start": start, "end": end,
                            "result": {field: task[field] for field in ("start_date", "due_date", "duration")},
                        }
                        check_public_data(case, private_values)
                        cases.append(case)
                        if isinstance(client, RestShotgun) and trace:
                            trace.remember_entity(task, "Task")
                            setup = []
                            if len(cases) == 1:
                                setup.extend([
                                    rest_create_setup(project, project_data),
                                    rest_create_setup(user, user_data),
                                ])
                            setup.append(rest_create_setup(rule, data))
                            case["setup"] = trace.normalize(setup)
                            case["teardown"] = trace.normalize([
                                {"method": "delete", "kwargs": {"entity_type": "Task", "entity_id": task["id"]}},
                                {"method": "delete", "kwargs": {"entity_type": "WorkDayRule", "entity_id": rule["id"]}},
                            ])
                    finally:
                        rules_client.delete("Task", task["id"])
                finally:
                    rules_client.delete("WorkDayRule", rule["id"])
    finally:
        if user is not None:
            rules_client.delete("HumanUser", user["id"])
        rules_client.delete("Project", project["id"])
    return cases


def capture_calendar_precedence_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture conflicting project and user rule precedence and equal-priority ties."""
    rules_client = rpc_setup_client(client, setup_client)
    project_data = {"name": f"synthetic rule priority {uuid4().hex}"}
    project = rules_client.create("Project", project_data)
    user = None
    cases = CaptureCases()
    try:
        user_data = {
            "login": f"fake_sg_priority_{uuid4().hex}", "firstname": "Priority",
            "lastname": "Calendar", "sg_status_list": "dis",
        }
        user = rules_client.create("HumanUser", user_data)
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.remember_entity(project, "Project")
            trace.remember_entity(user, "HumanUser")
        scenarios = [
            [("project", False, 100), ("user", True, 1)],
            [("project", False, 1), ("user", True, 100)],
            [("project", False, 1), ("user", True, 1)],
            [("user", True, 1), ("project", False, 1)],
            [("project", False, 1), ("project", True, 1)],
            [("project", True, 1), ("project", False, 1)],
            [("project", False, 1), ("project", True, 2)],
            [("project", False, 2), ("project", True, 1)],
        ]
        for rules in scenarios:
            created = []
            rule_data = []
            try:
                for owner, working, precedence in rules:
                    data = {
                        owner: project if owner == "project" else user,
                        "day_of_week": 3, "working": working, "precedence": precedence,
                    }
                    rule_data.append(data)
                    created.append(rules_client.create("WorkDayRule", data))
                if isinstance(client, RestShotgun) and trace:
                    for rule in created:
                        trace.remember_entity(rule, "WorkDayRule")
                    cases._request_sequence = trace.sequence
                assigned = any(owner == "user" for owner, _, _ in rules)
                task = client.create("Task", {
                    "project": project, "content": "synthetic priority calendar",
                    "start_date": "2026-12-07", "duration": 1440,
                    "task_assignees": [user] if assigned else [],
                }, return_fields=["due_date"])
                try:
                    case = {"rules": rules, "due_date": task["due_date"]}
                    check_public_data(case, private_values)
                    cases.append(case)
                    if isinstance(client, RestShotgun) and trace:
                        trace.remember_entity(task, "Task")
                        setup = []
                        if len(cases) == 1:
                            setup.extend([
                                rest_create_setup(project, project_data),
                                rest_create_setup(user, user_data),
                            ])
                        setup.extend(rest_create_setup(rule, data) for rule, data in zip(created, rule_data))
                        case["setup"] = trace.normalize(setup)
                        case["teardown"] = trace.normalize([
                            {"method": "delete", "kwargs": {"entity_type": "Task", "entity_id": task["id"]}},
                            *[
                                {"method": "delete", "kwargs": {"entity_type": "WorkDayRule", "entity_id": rule["id"]}}
                                for rule in created
                            ],
                        ])
                finally:
                    rules_client.delete("Task", task["id"])
            finally:
                for rule in created:
                    rules_client.delete("WorkDayRule", rule["id"])
    finally:
        if user is not None:
            rules_client.delete("HumanUser", user["id"])
        rules_client.delete("Project", project["id"])
    return cases


def capture_workday_rule_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture how rule creation, retirement, and revival reschedule existing tasks."""
    rules_client = rpc_setup_client(client, setup_client)
    project_data = {"name": f"synthetic rule changes {uuid4().hex}"}
    project = rules_client.create("Project", project_data)
    user = None
    tasks = []
    cases = CaptureCases()
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    try:
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.remember_entity(project, "Project")
        user = client.create("HumanUser", {
            "login": f"fake_sg_rule_{uuid4().hex}", "firstname": "Rule",
            "lastname": "Calendar", "sg_status_list": "dis",
        })
        for assigned, initial in (
            (False, {"start_date": "2026-12-07", "duration": 1440}),
            (True, {"start_date": "2026-12-07", "duration": 1440}),
            (True, {"start_date": "2026-12-07"}),
            (True, {"start_date": "2026-12-09", "milestone": True}),
            (True, {"start_date": "2026-12-07", "duration": 1440}),
        ):
            tasks.append(client.create("Task", {
                "project": project, "content": "synthetic rule change",
                "task_assignees": [user] if assigned else [], **initial,
            }))
        client.update("Task", tasks[-1]["id"], {"splits": [
            {"start": "2026-12-07", "end": "2026-12-08"},
            {"start": "2026-12-14", "end": "2026-12-15"},
        ]})

        def capture() -> list[dict[str, Any]]:
            """Record only synthetic Task scheduling fields, not source identities."""
            result = []
            for task in tasks:
                row = client.find_one("Task", [["id", "is", task["id"]]], fields)
                if row is None:
                    raise RuntimeError("Synthetic calendar Task disappeared")
                result.append({field: row[field] for field in fields})
            return result

        for owner in ("user", "project"):
            data = {
                owner: user if owner == "user" else project,
                "day_of_week": 3, "working": False, "precedence": 1,
            }
            if isinstance(client, RestShotgun):
                interventions = []

                def observe(operation: Any) -> tuple[dict[str, Any], Any]:
                    """Record an actual REST rule operation or its explicit fault."""
                    try:
                        result = operation()
                    except AuthenticationFault:
                        raise
                    except Fault as error:
                        return {"outcome": "error", "type": type(error).__name__, "message": str(error)}, None
                    return {"outcome": "result"}, result

                created, rule = observe(lambda: client.create("WorkDayRule", data))
                created["state"] = capture()
                if rule is None:
                    before_exchange = len(trace.exchanges_since(cases._request_sequence)) if trace else 0
                    rule = rules_client.create("WorkDayRule", data)
                    if trace:
                        trace.remember_entity(rule, "WorkDayRule")
                        interventions.append({
                            "before_exchange": before_exchange, "action": rest_create_setup(rule, data),
                        })
                recorded_case = None
                try:
                    deleted, _ = observe(lambda: client.delete("WorkDayRule", rule["id"]))
                    deleted["state"] = capture()
                    if deleted["outcome"] == "error":
                        before_exchange = len(trace.exchanges_since(cases._request_sequence)) if trace else 0
                        deletion = rules_client.delete("WorkDayRule", rule["id"])
                        interventions.append({
                            "before_exchange": before_exchange,
                            "action": {
                                "method": "delete",
                                "kwargs": {"entity_type": "WorkDayRule", "entity_id": rule["id"]},
                                "result": deletion,
                            },
                        })
                    revived, _ = observe(lambda: client.revive("WorkDayRule", rule["id"]))
                    revived["state"] = capture()
                    case = {"owner": owner, "created": created, "deleted": deleted, "revived": revived}
                    check_public_data(case, private_values)
                    cases.append(case)
                    if trace:
                        if len(cases) == 1:
                            case["setup"] = trace.normalize([rest_create_setup(project, project_data)])
                        case["interventions"] = trace.normalize(interventions)
                        case["teardown"] = trace.normalize([{
                            "method": "delete",
                            "kwargs": {"entity_type": "WorkDayRule", "entity_id": rule["id"]},
                        }])
                        recorded_case = case
                finally:
                    deleted_result = rules_client.delete("WorkDayRule", rule["id"])
                    if recorded_case is not None:
                        recorded_case["teardown"][0]["result"] = deleted_result
                continue
            rule = client.create("WorkDayRule", data)
            try:
                created = capture()
                client.delete("WorkDayRule", rule["id"])
                deleted = capture()
                client.revive("WorkDayRule", rule["id"])
                revived = capture()
                case = {"owner": owner, "created": created, "deleted": deleted, "revived": revived}
                check_public_data(case, private_values)
                cases.append(case)
            finally:
                client.delete("WorkDayRule", rule["id"])
    finally:
        for task in tasks:
            if task == tasks[-1]:
                client.update("Task", task["id"], {"splits": None})
            client.delete("Task", task["id"])
        if user is not None:
            client.delete("HumanUser", user["id"])
        rules_client.delete("Project", project["id"])
    return cases


def capture_work_schedule_api(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> dict[str, Any]:
    """Capture work_schedule_read, work_schedule_update, duration recalculation, and faults."""
    rules_client = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []

    def create_setup(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a synthetic setup record through RPC and capture its identity."""
        entity = rules_client.create(entity_type, data)
        if isinstance(client, RestShotgun) and trace:
            trace.remember_entity(entity, entity_type)
            setup_actions.append(rest_create_setup(entity, data))
        return entity

    def retire_rule(record_id: int) -> None:
        """Retire a recorded calendar rule before the next schedule stage."""
        deleted = rules_client.delete("WorkDayRule", record_id)
        if isinstance(client, RestShotgun):
            setup_actions.append({
                "method": "delete", "kwargs": {"entity_type": "WorkDayRule", "entity_id": record_id},
                "result": deleted,
            })

    def retire_owned_rules(owner_field: str, owner: dict[str, Any]) -> None:
        """Find and retire current rules for one synthetic owner."""
        filters = [[owner_field, "is", owner]]
        rules = rules_client.find("WorkDayRule", filters, ["id"])
        if isinstance(client, RestShotgun) and trace:
            for rule in rules:
                trace.remember_entity(rule, "WorkDayRule")
            setup_actions.append({
                "method": "find", "kwargs": {"entity_type": "WorkDayRule", "filters": filters, "fields": ["id"]},
                "result": rules,
            })
        for rule in rules:
            retire_rule(rule["id"])

    def stage(name: str) -> None:
        """Place pending setup before a named dictionary-shaped observation."""
        if isinstance(client, RestShotgun) and trace and setup_actions:
            trace.section_setup.append({"before": name, "actions": trace.normalize(setup_actions)})
            setup_actions.clear()

    project = create_setup("Project", {"name": f"synthetic ws api {uuid4().hex}"})
    user = None
    created_tasks: list[int] = []
    created_rules: list[int] = []
    fields = ["start_date", "due_date", "duration", "milestone", "splits", "split_durations"]
    try:
        user = create_setup("HumanUser", {
            "login": f"fake_sg_ws_{uuid4().hex}", "firstname": "Schedule",
            "lastname": "Api", "sg_status_list": "dis",
        })
        proj_ref = entity_link(project)
        user_ref = entity_link(user)

        def normalize_error(error: Fault) -> str:
            """Replace disposable IDs in captured fault strings for deterministic replay."""
            text = str(error)
            text = text.replace(f"\"id\" => {project['id']}", "\"id\" => <project_id>")
            text = text.replace(f"\"id\" => {user['id']}", "\"id\" => <user_id>")
            return text

        def schedule_update(*args: Any, **kwargs: Any) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
            """Record REST update faults while retaining the RPC capture's strict behavior."""
            try:
                return client.work_schedule_update(*args, **kwargs), None
            except AuthenticationFault:
                raise
            except Fault as error:
                if not isinstance(client, RestShotgun):
                    raise
                return None, {"outcome": "error", "type": type(error).__name__, "message": normalize_error(error)}

        def read_case(
            label: str, start: str, end: str, *, use_project: bool = False, use_user: bool = False,
        ) -> dict[str, Any]:
            """Capture one work_schedule_read call."""
            request_sequence = trace.sequence if trace else 0
            result = client.work_schedule_read(
                start, end,
                project=proj_ref if use_project else None,
                user=user_ref if use_user else None,
            )
            case = attach_captured_request({
                "label": label, "start_date": start, "end_date": end,
                "use_project": use_project, "use_user": use_user, "result": result,
            }, request_sequence)
            if setup_actions and trace:
                case["setup"] = trace.normalize(setup_actions)
                setup_actions.clear()
            return case

        read_cases: list[dict[str, Any]] = [
            read_case("studio_week", "2026-12-05", "2026-12-13"),
        ]
        # Set up precedence 0/1/2 rules on project and user, combined rule, and date-bound ties.
        rule_specs = [
            {"owner": "project", "day_of_week": 1, "working": False, "precedence": 0, "description": "proj p0"},
            {"owner": "project", "day_of_week": 2, "working": False, "precedence": 1, "description": "proj p1"},
            {"owner": "project", "day_of_week": 3, "working": False, "precedence": 2, "description": "proj p2"},
            {"owner": "project", "day_of_week": 4, "working": False, "precedence": 1, "description": "open off"},
            {
                "owner": "project", "day_of_week": 4, "working": True, "precedence": 1,
                "start_date": "2026-12-10", "end_date": "2026-12-10", "description": "day on",
            },
            {
                "owner": "project", "day_of_week": 5, "working": False, "precedence": 1,
                "start_date": "2026-12-04", "end_date": "2026-12-25", "description": "wide off",
            },
            {
                "owner": "project", "day_of_week": 5, "working": True, "precedence": 1,
                "start_date": "2026-12-04", "end_date": "2026-12-18", "description": "narrow on",
            },
            {"owner": "user", "day_of_week": 1, "working": True, "precedence": 0, "description": "user p0"},
            {"owner": "user", "day_of_week": 2, "working": True, "precedence": 1, "description": "user p1"},
            {"owner": "user", "day_of_week": 3, "working": True, "precedence": 2, "description": "user p2"},
            {"owner": "both", "day_of_week": 4, "working": False, "precedence": 1, "description": "combined p1"},
        ]
        for spec in rule_specs:
            data = {k: v for k, v in spec.items() if k != "owner"}
            if spec["owner"] in ("project", "both"):
                data["project"] = proj_ref
            if spec["owner"] in ("user", "both"):
                data["user"] = user_ref
            created_rules.append(create_setup("WorkDayRule", data)["id"])

        read_cases.extend([
            read_case("project_reasons_and_ties", "2026-12-07", "2026-12-12", use_project=True),
            read_case("user_reasons", "2026-12-07", "2026-12-12", use_user=True),
            read_case("combined_reasons", "2026-12-07", "2026-12-12", use_project=True, use_user=True),
        ])

        # Clean rules before testing work_schedule_update & duration recalculation.
        for rule_id in created_rules:
            retire_rule(rule_id)
        created_rules.clear()
        stage("update_payloads")

        # Test work_schedule_update replacement & return payload.
        updates_sequence = trace.sequence if trace else 0
        upd_1 = schedule_update(
            "2026-12-08", False, description="  synthetic holiday  ", project=proj_ref,
        )
        upd_2 = schedule_update(
            "2026-12-08", True, description="", project=proj_ref,
        )
        upd_user = schedule_update(
            "2026-12-12", True, description="synthetic sat", user=user_ref,
        )
        record_case_requests(["update_payloads"], updates_sequence)
        update_payloads = [
            error if error is not None else {
                "date": res["date"], "working": res["working"], "description": res["description"],
                "has_project": res["project"] is not None, "has_user": res["user"] is not None,
            }
            for res, error in (upd_1, upd_2, upd_user)
        ]
        after_updates_sequence = trace.sequence if trace else 0
        after_updates_read = {
            "project": client.work_schedule_read("2026-12-08", "2026-12-08", project=proj_ref),
            "user": client.work_schedule_read("2026-12-12", "2026-12-12", user=user_ref),
        }
        record_case_requests(["after_updates_read"], after_updates_sequence)

        # Clean rules before duration recalculation scenarios.
        retire_owned_rules("project", proj_ref)
        retire_owned_rules("user", user_ref)

        task_specs = [
            ("unsplit", {"start_date": "2026-12-07", "duration": 1440}, None),
            ("split_gap", {}, [
                {"start": "2026-12-07", "end": "2026-12-08"},
                {"start": "2026-12-10", "end": "2026-12-11"},
            ]),
            ("split_seg", {}, [
                {"start": "2026-12-08", "end": "2026-12-09"},
                {"start": "2026-12-11", "end": "2026-12-11"},
            ]),
            ("one_day_seg", {}, [
                {"start": "2026-12-07", "end": "2026-12-07"},
                {"start": "2026-12-09", "end": "2026-12-09"},
            ]),
            ("three_seg_gap", {}, [
                {"start": "2026-12-07", "end": "2026-12-08"},
                {"start": "2026-12-10", "end": "2026-12-10"},
                {"start": "2026-12-14", "end": "2026-12-15"},
            ]),
            ("three_seg_mid", {}, [
                {"start": "2026-12-07", "end": "2026-12-07"},
                {"start": "2026-12-09", "end": "2026-12-09"},
                {"start": "2026-12-11", "end": "2026-12-11"},
            ]),
            ("milestone", {"start_date": "2026-12-09", "milestone": True}, None),
        ]
        tasks: list[tuple[str, int]] = []
        for label, initial, splits in task_specs:
            data = {"project": proj_ref, "content": f"ws {label}", **initial}
            sequence = trace.sequence if trace else 0
            task = client.create("Task", data)
            created_tasks.append(task["id"])
            if isinstance(client, RestShotgun) and trace:
                action = rest_create_setup(task, data)
                action["method"] = "rest_create"
                action["rest_exchanges"] = trace.exchanges_since(sequence)
                setup_actions.append(action)
            if splits:
                sequence = trace.sequence if trace else 0
                updated = client.update("Task", task["id"], {"splits": splits})
                if isinstance(client, RestShotgun) and trace:
                    setup_actions.append({
                        "method": "rest_update", "kwargs": {
                            "entity_type": "Task", "entity_id": task["id"], "data": {"splits": splits},
                        }, "result": updated, "rest_exchanges": trace.exchanges_since(sequence),
                    })
            tasks.append((label, task["id"]))
        stage("after_dur_off")

        def snapshot_tasks() -> dict[str, dict[str, Any]]:
            """Read scheduling fields for all synthetic tasks."""
            out = {}
            for label, tid in tasks:
                row = client.find_one("Task", [["id", "is", tid]], fields)
                if row is None:
                    raise RuntimeError("Synthetic work schedule Task disappeared")
                out[label] = {field: row[field] for field in fields}
            return out

        after_dur_off_sequence = trace.sequence if trace else 0
        _, dur_off_error = schedule_update(
            "2026-12-09", False, description="synthetic dur off",
            project=proj_ref, recalculate_field="duration",
        )
        after_dur_off = snapshot_tasks()
        record_case_requests(["after_dur_off"], after_dur_off_sequence)
        after_dur_on_sequence = trace.sequence if trace else 0
        _, dur_on_error = schedule_update(
            "2026-12-09", True, description="synthetic dur on",
            project=proj_ref, recalculate_field="duration",
        )
        after_dur_on = snapshot_tasks()
        record_case_requests(["after_dur_on"], after_dur_on_sequence)
        after_due_off_sequence = trace.sequence if trace else 0
        _, due_off_error = schedule_update(
            "2026-12-09", False, description="synthetic due off",
            project=proj_ref, recalculate_field="due_date",
        )
        after_due_off = snapshot_tasks()
        record_case_requests(["after_due_off"], after_due_off_sequence)

        # Validation faults
        error_cases: list[dict[str, Any]] = CaptureCases()
        for label, method, call_params in (
            ("read_reversed", "work_schedule_read", {
                "start_date": "2026-12-10", "end_date": "2026-12-08", "project": None, "user": None,
            }),
            ("read_bad_format", "work_schedule_read", {
                "start_date": "bad", "end_date": "2026-12-08", "project": None, "user": None,
            }),
            ("read_invalid_date", "work_schedule_read", {
                "start_date": "2026-12-08", "end_date": "2026-02-30", "project": None, "user": None,
            }),
            ("read_wrong_project_type", "work_schedule_read", {
                "start_date": "2026-12-08", "end_date": "2026-12-08",
                "project": {"type": "Shot", "id": 1}, "user": None,
            }),
            ("read_missing_project_id", "work_schedule_read", {
                "start_date": "2026-12-08", "end_date": "2026-12-08",
                "project": {"type": "Project"}, "user": None,
            }),
            ("update_both_owners", "work_schedule_update", {
                "date": "2026-12-09", "working": False, "description": None,
                "project": proj_ref, "user": user_ref, "recalculate_field": None,
            }),
            ("update_bad_recalc", "work_schedule_update", {
                "date": "2026-12-09", "working": False, "description": None,
                "project": proj_ref, "user": None, "recalculate_field": "start_date",
            }),
            ("update_bad_working", "work_schedule_update", {
                "date": "2026-12-09", "working": "yes", "description": None,
                "project": proj_ref, "user": None, "recalculate_field": None,
            }),
            ("update_missing_project", "work_schedule_update", {
                "date": "2026-12-09", "working": False, "description": None,
                "project": {"type": "Project", "id": 99999999}, "user": None, "recalculate_field": None,
            }),
            ("update_missing_user", "work_schedule_update", {
                "date": "2026-12-09", "working": False, "description": None,
                "project": None, "user": {"type": "HumanUser", "id": 99999999}, "recalculate_field": None,
            }),
        ):
            if trace and not isinstance(client, RestShotgun):
                trace.record_request("_call_rpc", {"method": method, "params": call_params})
            try:
                if isinstance(client, RestShotgun):
                    result = getattr(client, method)(**call_params)
                else:
                    result = client._call_rpc(method, call_params)
            except AuthenticationFault:
                raise
            except Fault as error:
                case = {"label": label, "method": method, "error": normalize_error(error)}
                if isinstance(client, RestShotgun):
                    case["type"] = type(error).__name__
                error_cases.append(case)
            else:
                if not isinstance(client, RestShotgun):
                    raise RuntimeError(f"Expected fault for work schedule case {label}")
                error_cases.append({
                    "label": label, "method": method, "result": trace.normalize(result) if trace else result,
                })

        payload = {
            "rule_specs": rule_specs,
            "read_cases": read_cases,
            "update_payloads": update_payloads,
            "after_updates_read": after_updates_read,
            "task_specs": [
                {"label": label, "initial": initial, "splits": splits}
                for label, initial, splits in task_specs
            ],
            "after_dur_off": after_dur_off,
            "after_dur_on": after_dur_on,
            "after_due_off": after_due_off,
            "error_cases": error_cases,
        }
        if isinstance(client, RestShotgun):
            payload["recalculation_errors"] = {
                "after_dur_off": dur_off_error,
                "after_dur_on": dur_on_error,
                "after_due_off": due_off_error,
            }
        check_public_data(payload, private_values)
        return payload
    finally:
        for tid in created_tasks:
            sequence = trace.sequence if trace else 0
            try:
                updated = client.update("Task", tid, {"splits": None})
                update_result = {"result": updated}
            except Fault as error:
                update_result = {"error": str(error)}
            if isinstance(client, RestShotgun) and trace:
                setup_actions.append({
                    "method": "rest_update", "kwargs": {
                        "entity_type": "Task", "entity_id": tid, "data": {"splits": None},
                    }, **update_result, "rest_exchanges": trace.exchanges_since(sequence),
                })
            sequence = trace.sequence if trace else 0
            deleted = client.delete("Task", tid)
            if isinstance(client, RestShotgun) and trace:
                setup_actions.append({
                    "method": "rest_delete", "kwargs": {"entity_type": "Task", "entity_id": tid},
                    "result": deleted, "rest_exchanges": trace.exchanges_since(sequence),
                })
        retire_owned_rules("project", entity_link(project))
        if user is not None:
            retire_owned_rules("user", entity_link(user))
        for rule_id in created_rules:
            try:
                rules_client.delete("WorkDayRule", rule_id)
            except Fault:
                pass
        if user is not None:
            deleted = rules_client.delete("HumanUser", user["id"])
            if isinstance(client, RestShotgun):
                setup_actions.append({
                    "method": "delete", "kwargs": {"entity_type": "HumanUser", "entity_id": user["id"]},
                    "result": deleted,
                })
        deleted = rules_client.delete("Project", project["id"])
        if isinstance(client, RestShotgun) and trace:
            setup_actions.append({
                "method": "delete", "kwargs": {"entity_type": "Project", "entity_id": project["id"]},
                "result": deleted,
            })
            trace.section_setup.append({"after": "error_cases", "actions": trace.normalize(setup_actions)})


def capture_web_url_attachments(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture Attachment creation and links for repeated web URL writes."""
    setup = rpc_setup_client(client, setup_client)
    project_data = {"name": f"synthetic web attachments {uuid4().hex}"}
    project = setup.create("Project", project_data)
    asset = None
    cases = CaptureCases()
    try:
        asset_data = {"project": entity_link(project), "code": "synthetic web attachments"}
        asset = setup.create("Asset", asset_data)
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.remember_entity(project, "Project")
            trace.remember_entity(asset, "Asset")
            cases._request_sequence = trace.sequence
        for value in (
            {"url": "https://example.invalid/a.txt"},
            {"url": "https://example.invalid/a.txt"},
            {"url": "https://example.invalid/a.txt", "name": "custom"},
            {"url": "https://example.invalid/a.txt"},
            {"url": "https://example.invalid/b.txt"},
            None,
        ):
            result = client.update("Asset", asset["id"], {"sg_creative_brief": value})
            attachments = client.find(
                "Attachment", [["project", "is", project]],
                ["this_file", "attachment_links"], order=[{"field_name": "id", "direction": "asc"}],
            )
            if trace:
                for attachment in attachments:
                    trace.remember_entity(attachment, "Attachment")
            case = {
                "value": value,
                "result": result["sg_creative_brief"],
                "attachments": [{
                    "file": {key: row["this_file"][key] for key in ("url", "name", "content_type", "link_type")},
                    "file_identity_matches": (
                        row["this_file"].get("type") == "Attachment"
                        and row["this_file"].get("id") == row["id"]
                    ),
                    "linked_to_asset": any(
                        link["type"] == "Asset" and link["id"] == asset["id"]
                        for link in row["attachment_links"]
                    ),
                } for row in attachments],
            }
            check_public_data(case, private_values)
            cases.append(case)
        if isinstance(client, RestShotgun) and trace:
            cases[0]["setup"] = trace.normalize([
                rest_create_setup(project, project_data),
                rest_create_setup(asset, asset_data),
            ])
    finally:
        if asset is not None:
            setup.delete("Asset", asset["id"])
        setup.delete("Project", project["id"])
    return cases


def capture_local_url_attachments(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture local URL paths and Attachment links using disposable storage roots."""
    setup = rpc_setup_client(client, setup_client)
    suffix = uuid4().hex
    roots = {
        "linux": f"/fake_sg_reference_{suffix}",
        "mac": f"/Volumes/fake_sg_reference_{suffix}",
        "windows": f"Z:\\fake_sg_reference_{suffix}",
    }
    storage = project = asset = None
    cases = CaptureCases()
    try:
        storage_data = {
            "code": f"synthetic_{suffix}", **{f"{key}_path": value for key, value in roots.items()},
        }
        project_data = {"name": f"synthetic local attachments {suffix}"}
        storage = setup.create("LocalStorage", storage_data)
        project = setup.create("Project", project_data)
        asset_data = {"project": entity_link(project), "code": "synthetic local attachments"}
        asset = setup.create("Asset", asset_data)
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.remember_entity(storage, "LocalStorage")
            trace.remember_entity(project, "Project")
            trace.remember_entity(asset, "Asset")
            cases._request_sequence = trace.sequence

        def clean(value: dict[str, Any]) -> dict[str, Any]:
            """Replace disposable storage identities and roots with replay placeholders."""
            result = {
                key: item for key, item in value.items()
                if key not in {"id", "type", "local_path", "url"}
            }
            if result.get("local_storage") is not None:
                result["local_storage"] = "<storage>"
            for platform, root in roots.items():
                key = f"local_path_{platform}"
                if isinstance(result.get(key), str):
                    result[key] = result[key].replace(root, f"<{platform}>")
            return result

        for value in (
            {"local_path": f"{roots['linux']}/folder/a.txt"},
            {"local_path": f"{roots['linux']}/folder/a.txt"},
            {"local_path": f"{roots['windows']}\\folder\\image.JPG"},
            {"local_path": f"{roots['linux']}/folder/render.exr"},
            {"local_path": f"{roots['linux']}/folder/render.dpx"},
            {"local_path": f"{roots['linux']}/folder/config.yaml"},
            {"local_path": f"{roots['linux']}/folder/scene.ma"},
            {"local_path": f"{roots['linux']}/folder/archive.gz"},
            {"local_path": f"{roots['mac']}/folder/no_extension"},
            {"local_path": f"{roots['linux']}/folder/file.fake_sg_unknown"},
            {"local_path": f"{roots['linux']}/folder/a.txt", "name": "custom", "content_type": "custom/type"},
        ):
            result = client.update("Asset", asset["id"], {"sg_creative_brief": value})
            attachments = client.find(
                "Attachment", [["project", "is", project]],
                ["this_file", "attachment_links"], order=[{"field_name": "id", "direction": "asc"}],
            )
            if trace:
                for attachment in attachments:
                    trace.remember_entity(attachment, "Attachment")
            input_value = dict(value)
            for platform, root in roots.items():
                input_value["local_path"] = input_value["local_path"].replace(root, f"<{platform}>")
            case = {
                "value": input_value,
                "result": clean(result["sg_creative_brief"]),
                "attachments": [{
                    "file": clean(row["this_file"]),
                    "file_identity_matches": (
                        row["this_file"].get("type") == "Attachment"
                        and row["this_file"].get("id") == row["id"]
                    ),
                    "linked_to_asset": any(
                        link["type"] == "Asset" and link["id"] == asset["id"]
                        for link in row["attachment_links"]
                    ),
                } for row in attachments],
            }
            check_public_data(case, private_values)
            cases.append(case)
        if isinstance(client, RestShotgun) and trace:
            cases[0]["setup"] = trace.normalize([
                rest_create_setup(storage, storage_data),
                rest_create_setup(project, project_data),
                rest_create_setup(asset, asset_data),
            ])
    finally:
        if asset is not None:
            setup.delete("Asset", asset["id"])
        if project is not None:
            setup.delete("Project", project["id"])
        if storage is not None:
            setup.delete("LocalStorage", storage["id"])
    return cases


# A valid one-pixel PNG for uploads that the receiving server must decode.
PIXEL_PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="


def capture_thumbnail_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> dict[str, Any]:
    """Capture thumbnail and filmstrip URL shapes and clearing behavior."""
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    project = asset = None
    try:
        project_data = {"name": f"synthetic thumbnails {uuid4().hex}"}
        project = setup.create("Project", project_data)
        asset_data = {"project": entity_link(project), "code": "synthetic thumbnails"}
        asset = setup.create("Asset", asset_data)
        if isinstance(client, RestShotgun) and trace:
            trace.remember_entity(project, "Project")
            trace.remember_entity(asset, "Asset")
            trace.section_setup = trace.normalize([
                rest_create_setup(project, project_data), rest_create_setup(asset, asset_data),
            ])
        with TemporaryDirectory() as directory:
            path = Path(directory) / "synthetic.png"
            content = base64.b64decode(PIXEL_PNG)
            path.write_bytes(content)
            image_sequence = trace.sequence if trace else 0
            thumbnail_id = client.upload_thumbnail("Asset", asset["id"], str(path))
            client.upload_filmstrip_thumbnail("Asset", asset["id"], str(path))
            if isinstance(client, RestShotgun) and trace:
                trace.retain_synthetic_upload(image_sequence, content, expected_count=2)
        record = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        record_case_requests(["image_path_matches", "filmstrip_path_matches"], image_sequence)
        result = {
            "image_path_matches": urlsplit(record["image"]).path == f"/thumbnail/api_image/{thumbnail_id}",
            "filmstrip_path_matches": urlsplit(record["filmstrip_image"]).path == f"/thumbnail/filmstrip/Asset/{asset['id']}",
        }
        clear_sequence = trace.sequence if trace else 0
        client.update("Asset", asset["id"], {"image": None})
        cleared = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        record_case_requests(["both_cleared"], clear_sequence)
        result["both_cleared"] = cleared["image"] is None and cleared["filmstrip_image"] is None
        check_public_data(result, private_values)
        return result
    finally:
        if asset is not None:
            setup.delete("Asset", asset["id"])
        if project is not None:
            setup.delete("Project", project["id"])


def capture_thumbnail_fixtures(
    client: Shotgun, source_directory: Path, output_directory: Path,
) -> None:
    """Capture source JPEGs for the known synthetic thumbnail image fixtures."""
    missing = [
        name for name in THUMBNAIL_FIXTURE_SOURCES
        if not (source_directory / name).is_file()
    ]
    if missing:
        raise FileNotFoundError(
            f"missing synthetic thumbnail source fixtures: {', '.join(missing)}"
        )
    unexpected = sorted(
        path.name for path in source_directory.iterdir()
        if path.is_file() and path.name not in THUMBNAIL_FIXTURE_SOURCES
    )
    if unexpected:
        raise ValueError(
            f"unexpected files in synthetic thumbnail source directory: {', '.join(unexpected)}"
        )

    output_directory.mkdir(parents=True, exist_ok=True)
    project = asset = None
    try:
        suffix = uuid4().hex
        project = client.create("Project", {"name": f"synthetic thumbnail fixtures {suffix}"})
        asset = client.create(
            "Asset", {"project": project, "code": f"synthetic thumbnail fixtures {suffix}"}
        )
        for name in THUMBNAIL_FIXTURE_SOURCES:
            source = source_directory / name
            client.upload_thumbnail("Asset", asset["id"], str(source))
            record = client.find_one("Asset", [["id", "is", asset["id"]]], ["image"])
            if not record or not record["image"]:
                raise RuntimeError(f"source returned no image URL for synthetic fixture {name}")
            with urlopen(record["image"], timeout=30) as response:
                if response.headers.get_content_type() != "image/jpeg":
                    raise RuntimeError(
                        f"source returned {response.headers.get_content_type()} for {name}"
                    )
                output = output_directory / f"{Path(name).stem}.jpg"
                output.write_bytes(response.read())
            print(f"Captured {name} -> {output}")
    finally:
        if asset is not None:
            client.delete("Asset", asset["id"])
        if project is not None:
            client.delete("Project", project["id"])


def capture_thumbnail_sharing(
    client: Shotgun, private_values: list[str | None],
) -> dict[str, Any]:
    """Capture shared thumbnail IDs, atomic failures, and clearing semantics."""
    trace = _ACTIVE_REQUEST_TRACE.get()
    project = None
    assets = []
    try:
        project = client.create("Project", {"name": f"synthetic sharing {uuid4().hex}"})
        for code in ("source", "target", "second target"):
            assets.append(client.create("Asset", {"project": project, "code": code}))
        source, target, second = assets
        with TemporaryDirectory() as directory:
            path = Path(directory) / "synthetic.png"
            path.write_bytes(base64.b64decode(PIXEL_PNG))
            image_id = client.upload_thumbnail("Asset", source["id"], str(path))
            film_id = client.upload_filmstrip_thumbnail("Asset", source["id"], str(path))
        invalid_fault = False
        invalid_sequence = trace.sequence if trace else 0
        try:
            client.share_thumbnail([target, {"type": "Asset", "id": 2_000_000_000}], source_entity=source)
        except AuthenticationFault:
            raise
        except ShotgunError:
            invalid_fault = True
        target_before = client.find_one("Asset", [["id", "is", target["id"]]], ["image"])
        record_case_requests(["invalid_is_atomic"], invalid_sequence)
        image_share_sequence = trace.sequence if trace else 0
        shared_image = client.share_thumbnail([target], source_entity=source)
        record_case_requests(["image_id_matches"], image_share_sequence)
        film_share_sequence = trace.sequence if trace else 0
        shared_film = client.share_thumbnail([target], source_entity=source, filmstrip_thumbnail=True)
        record_case_requests(["film_id_matches"], film_share_sequence)
        shared_urls_sequence = trace.sequence if trace else 0
        source_row = client.find_one("Asset", [["id", "is", source["id"]]], ["image", "filmstrip_image"])
        target_row = client.find_one("Asset", [["id", "is", target["id"]]], ["image", "filmstrip_image"])
        record_case_requests(["image_url_matches", "film_url_targets_entity"], shared_urls_sequence)
        chained_film_sequence = trace.sequence if trace else 0
        chained_film = client.share_thumbnail([second], source_entity=target, filmstrip_thumbnail=True)
        record_case_requests(["chained_film_id_matches"], chained_film_sequence)
        empty_clears_sequence = trace.sequence if trace else 0
        client.update("Asset", source["id"], {"image": None})
        empty_result = client.share_thumbnail([target], source_entity=source)
        cleared = client.find_one("Asset", [["id", "is", target["id"]]], ["image", "filmstrip_image"])
        record_case_requests(["empty_clears_only_image"], empty_clears_sequence)
        result = {
            "invalid_is_atomic": invalid_fault and target_before["image"] is None,
            "image_id_matches": shared_image == image_id,
            "film_id_matches": shared_film == film_id,
            "image_url_matches": target_row["image"] == source_row["image"],
            "film_url_targets_entity": urlsplit(target_row["filmstrip_image"]).path.endswith(f"/Asset/{target['id']}"),
            "chained_film_id_matches": chained_film == film_id,
            "empty_clears_only_image": empty_result is None and cleared["image"] is None
            and cleared["filmstrip_image"] == target_row["filmstrip_image"],
        }
        check_public_data(result, private_values)
        return result
    finally:
        for asset in reversed(assets):
            client.delete("Asset", asset["id"])
        if project is not None:
            client.delete("Project", project["id"])


def capture_uploaded_attachment(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> dict[str, Any]:
    """Capture uploaded file metadata without recording source URLs or identities."""
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    suffix = uuid4().hex
    tag_prefix = f"synthetic_upload_{suffix}"
    project = asset = attachment_id = None
    tags = []
    try:
        project_data = {"name": f"synthetic upload {suffix}"}
        project = setup.create("Project", project_data)
        asset_data = {"project": entity_link(project), "code": "synthetic upload"}
        asset = setup.create("Asset", asset_data)
        if isinstance(client, RestShotgun) and trace:
            trace.remember_entity(project, "Project")
            trace.remember_entity(asset, "Asset")
            trace.section_setup = trace.normalize([
                rest_create_setup(project, project_data), rest_create_setup(asset, asset_data),
            ])
        with TemporaryDirectory() as directory:
            path = Path(directory) / "synthetic.txt"
            content = b"synthetic upload contents"
            path.write_bytes(content)
            attachment_sequence = trace.sequence if trace else 0
            attachment_id = client.upload(
                "Asset", asset["id"], str(path), field_name="sg_creative_brief",
                display_name="Synthetic Display",
                created_at=datetime(2020, 1, 2, 3, 4, 5, 999999, tzinfo=timezone(timedelta(hours=3))),
                tag_list=f"{tag_prefix}, {tag_prefix}, , {tag_prefix}_other",
            )
            if isinstance(client, RestShotgun) and trace:
                trace.retain_synthetic_upload(attachment_sequence, content)
        attachment = client.find_one("Attachment", [["id", "is", attachment_id]], [
            "this_file", "file_size", "created_at", "project", "attachment_links", "tags",
        ])
        tags = attachment["tags"]
        owner = client.find_one("Asset", [["id", "is", asset["id"]]], ["sg_creative_brief"])
        record_case_requests([
            "name", "content_type", "link_type", "file_size", "created_at",
            "attachment_identity_matches", "download_path_matches", "owner_value_matches",
            "project_matches", "linked_to_asset", "tag_names",
        ], attachment_sequence)
        value = attachment["this_file"]
        result = {
            "name": value["name"],
            "content_type": value["content_type"],
            "link_type": value["link_type"],
            "file_size": attachment["file_size"],
            "created_at": attachment["created_at"].strftime("%Y-%m-%dT%H:%M:%SZ"),
            "attachment_identity_matches": value.get("type") == "Attachment" and value.get("id") == attachment_id,
            "download_path_matches": urlsplit(value["url"]).path == f"/file_serve/attachment/{attachment_id}",
            "owner_value_matches": owner["sg_creative_brief"] == value,
            "project_matches": attachment["project"]["id"] == project["id"],
            "linked_to_asset": any(link["type"] == "Asset" and link["id"] == asset["id"]
                                   for link in attachment["attachment_links"]),
            "tag_names": sorted(tag["name"].replace(tag_prefix, "<tag>") for tag in tags),
        }
        check_public_data(result, private_values)
        return result
    finally:
        if attachment_id is not None:
            client.delete("Attachment", attachment_id)
        if asset is not None:
            setup.delete("Asset", asset["id"])
        for tag in tags:
            client.delete("Tag", tag["id"])
        if project is not None:
            setup.delete("Project", project["id"])


def capture_actor_mutations(
    client: Shotgun, seed: dict[str, Any], settings: dict[str, Any],
    private_values: list[str | None],
) -> dict[str, bool]:
    """Capture author and session behavior without saving account details or tokens."""
    if settings.get("login"):
        kind, field, name = "HumanUser", "login", settings["login"]
    else:
        kind, field, name = "ApiUser", "firstname", settings["script_name"]
    actor = client.find_one(kind, [[field, "is", name]], [])
    if actor is None:
        raise RuntimeError("The authenticated caller is not visible in the source schema")

    def is_actor(value: dict[str, Any] | None) -> bool:
        """Check an author link without recording its private identity."""
        return value is not None and value.get("type") == actor["type"] and value.get("id") == actor["id"]

    project = seed["entities"]["secondary_project"]
    created = []
    session = None
    trace = _ACTIVE_REQUEST_TRACE.get()
    try:
        asset_sequence = trace.sequence if trace else 0
        asset = client.create(
            "Asset", {"project": project, "code": "actor capture"},
            return_fields=["created_by", "updated_by"],
        )
        record_case_requests(["created_by_actor", "updated_by_actor"], asset_sequence)
        created.append(asset)
        version_sequence = trace.sequence if trace else 0
        version = client.create(
            "Version", {"project": project, "code": "actor capture"},
            return_fields=["created_by", "updated_by", "user"],
        )
        record_case_requests(
            ["version_created_by_actor", "version_updated_by_actor", "version_user_actor"],
            version_sequence,
        )
        created.append(version)
        session_settings = {"session_token": client.get_session_token(), "convert_datetimes_to_utc": False}
        if settings.get("ca_certs"):
            session_settings["ca_certs"] = settings["ca_certs"]
        session = Shotgun(client.base_url, **session_settings)
        session_asset_sequence = trace.sequence if trace else 0
        session_asset = session.create(
            "Asset", {"project": project, "code": "session actor capture"},
            return_fields=["created_by", "updated_by"],
        )
        record_case_requests(
            ["session_created_by_actor", "session_updated_by_actor"], session_asset_sequence,
        )
        created.append(session_asset)
        observations = {
            "created_by_actor": is_actor(asset["created_by"]),
            "updated_by_actor": is_actor(asset["updated_by"]),
            "version_created_by_actor": is_actor(version["created_by"]),
            "version_updated_by_actor": is_actor(version["updated_by"]),
            "version_user_actor": is_actor(version["user"]),
            "session_created_by_actor": is_actor(session_asset["created_by"]),
            "session_updated_by_actor": is_actor(session_asset["updated_by"]),
        }
        check_public_data(observations, private_values)
        return observations
    finally:
        try:
            for entity in reversed(created):
                client.delete(entity["type"], entity["id"])
        finally:
            if session is not None:
                session.close()


class NoteMutationRecorder:
    """Record Note mutation outcomes with portable placeholders instead of site IDs.

    Created records become ``<Type#n>`` tokens in creation order, the caller's
    links and name become ``<caller>`` placeholders, timestamps become
    ``<datetime>``, random names become ``<uuid>``, and the site-specific list of
    valid entity types is elided so the same steps can be replayed elsewhere.
    """

    def __init__(self, client: Shotgun) -> None:
        """Start an empty record for one client."""
        self.client = client
        self.tokens: dict[tuple[str, int], str] = {}
        self.caller: dict[str, Any] | None = None
        self.steps: list[dict[str, Any]] = CaptureCases()

    def remember(self, value: Any) -> None:
        """Assign placeholders to records returned by create calls."""
        if isinstance(value, dict) and "type" in value and "id" in value:
            key = (value["type"], value["id"])
            self.tokens.setdefault(key, f"<{value['type']}#{len(self.tokens)}>")
        elif isinstance(value, list):
            for item in value:
                self.remember(item)

    def create(self, *args: Any, **kwargs: Any) -> dict[str, Any]:
        """Create a setup record and remember its placeholder."""
        result = self.client.create(*args, **kwargs)
        self.remember(result)
        return result

    def create_setup(
        self, setup: Shotgun, actions: list[dict[str, Any]], entity_type: str, data: dict[str, Any],
        return_fields: list[str] | None = None, *, link_only: bool = True,
    ) -> dict[str, Any]:
        """Create a setup entity through RPC for REST capture and record its replay action."""
        if not isinstance(self.client, RestShotgun):
            entity = self.create(entity_type, data, return_fields) if return_fields is not None else self.create(
                entity_type, data,
            )
            return entity_link(entity) if link_only else entity
        entity = setup.create(entity_type, data, return_fields) if return_fields is not None else setup.create(
            entity_type, data,
        )
        self.remember(entity)
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.remember_entity(entity, entity_type)
        action = rest_create_setup(entity, data)
        if return_fields is not None:
            action["kwargs"]["return_fields"] = return_fields
        actions.append(action)
        return entity_link(entity) if link_only else entity

    def normalize(self, value: Any) -> Any:
        """Replace site-specific IDs, caller details, and times in one value."""
        if isinstance(value, dict):
            if self.caller and value.get("type") == self.caller["type"] and value.get("id") == self.caller["id"]:
                return "<caller>"
            normalized = {
                key: "<datetime>" if isinstance(item, datetime) else self.normalize(item)
                for key, item in value.items()
            }
            if (value.get("type"), value.get("id")) in self.tokens:
                normalized["id"] = self.tokens[(value["type"], value["id"])]
            if ("Project", value.get("project_id")) in self.tokens:
                normalized["project_id"] = self.tokens[("Project", value["project_id"])]
            for key in ("task_id", "dependent_task_id", "template_task_id"):
                if ("Task", value.get(key)) in self.tokens:
                    normalized[key] = self.tokens[("Task", value[key])]
            return normalized
        if isinstance(value, list):
            return [self.normalize(item) for item in value]
        if isinstance(value, tuple):
            return tuple(self.normalize(item) for item in value)
        if isinstance(value, datetime):
            return "<datetime>"
        if isinstance(value, str):
            ids = {record_id: token for (_, record_id), token in self.tokens.items()}
            if self.caller:
                ids[self.caller["id"]] = "<caller>"
                if self.caller.get("name"):
                    value = value.replace(self.caller["name"], "<caller name>")
            value = re.sub(r"[0-9a-f]{32}", "<uuid>", value)
            value = re.sub(
                r"(?<=[A-Za-z] )(\d+)\b",
                lambda match: ids.get(int(match.group(1)), match.group(1)),
                value,
            )
            value = re.sub(r"Valid entity types:\n\[.*\]\Z", "Valid entity types:\n<entity types>", value, flags=re.S)
            return re.sub(
                r'(id=|"id" => "?)(\d+)',
                lambda match: match.group(1) + ids.get(int(match.group(2)), "<id>"),
                value,
            )
        return value

    def run(
        self, label: str, call: Any, creates: bool = False, *, include_pending_requests: bool = False,
    ) -> Any:
        """Record one result or explicit API fault and return the raw result.

        Set ``creates`` when the call returns new records, such as a batch, so
        they receive placeholders before the result is normalized. Include
        pending requests only when the RPC reference groups setup with a case.
        """
        trace = _ACTIVE_REQUEST_TRACE.get()
        request_sequence = trace.sequence if trace else 0
        try:
            result = call()
        except AuthenticationFault:
            raise
        except Fault as error:
            record = {
                "label": label, "outcome": "error", "message": self.normalize(str(error)),
            }
            if not include_pending_requests:
                record = attach_captured_request(record, request_sequence)
            if isinstance(error, RestUntranslatable):
                record["fault_type"] = "RestUntranslatable"
            self.steps.append(record)
            return None
        if creates:
            self.remember(result)
        record = {
            "label": label, "outcome": "result", "result": self.normalize(result),
        }
        if not include_pending_requests:
            record = attach_captured_request(record, request_sequence)
        self.steps.append(record)
        return result


def capture_note_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture Note and Reply create, update, delete, revive, and batch behavior.

    The capture creates its own disposable projects so it can be replayed
    against any server with the standard Note schema. It turns off the
    client's entity-hash trimming, which sends keys in a random set order, so
    echoed request values are reproducible.
    """
    previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
    shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
    try:
        return _capture_note_mutations(client, private_values, setup_client)
    finally:
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous


def _capture_note_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None,
) -> list[dict[str, Any]]:
    """Run the Note capture steps with client entity trimming already disabled."""
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    recorder = NoteMutationRecorder(client)
    run = recorder.run

    def create_setup(
        entity_type: str, data: dict[str, Any], return_fields: list[str] | None = None,
    ) -> dict[str, Any]:
        """Create a setup record while keeping fields needed by the Note capture."""
        return recorder.create_setup(setup, setup_actions, entity_type, data, return_fields, link_only=False)

    project = create_setup("Project", {"name": f"fake-sg note capture {uuid4().hex}"})
    retired_project = create_setup("Project", {"name": f"fake-sg retired note capture {uuid4().hex}"})
    retired = False
    group = None
    try:
        shot = create_setup("Shot", {"project": project, "code": "b note shot"})
        asset = create_setup("Asset", {"project": project, "code": "a note asset"})
        group = create_setup("Group", {"code": f"note group {uuid4().hex}"})
        task = create_setup("Task", {"project": project, "content": "note task", "entity": shot})
        note = create_setup("Note", {
            "project": project, "subject": "hello", "content": "body",
            "note_links": [shot], "addressings_cc": [group], "tasks": [task],
        }, ["created_by"])
        recorder.caller = note["created_by"]
        note_fields = [
            "cached_display_name", "user", "created_by", "updated_by", "publish_status", "reply_content",
            "read_by_current_user", "replies", "note_links", "tasks", "addressings_cc", "client_note",
            "sg_status_list", "nope",
        ]
        run("find_created", lambda: client.find_one("Note", [["id", "is", note["id"]]], note_fields))
        run("create_key_order", lambda: list(recorder.create("Note", {
            "content": "ordered", "project": project,
        }, ["sg_status_list", "type", "id", "subject"]).keys()))
        run("update_content", lambda: client.update("Note", note["id"], {"content": "new body"}))
        run("update_display_name", lambda: client.update("Note", note["id"], {"cached_display_name": "ignored"}))
        run("update_subject_none", lambda: client.update("Note", note["id"], {"subject": None}))
        run("find_display_name", lambda: client.find_one("Note", [["id", "is", note["id"]]], ["cached_display_name"]))
        run("update_links", lambda: client.update("Note", note["id"], {"note_links": [shot, asset, asset]}))
        run("update_links_remove", lambda: client.update(
            "Note", note["id"], {"note_links": [shot]}, multi_entity_update_modes={"note_links": "remove"},
        ))
        run("mark_unread", lambda: client.update("Note", note["id"], {"read_by_current_user": "unread"}))
        run("filter_unread", lambda: client.find(
            "Note", [["id", "is", note["id"]], ["read_by_current_user", "is", "unread"]], ["read_by_current_user"],
        ))
        run("links_keep_unread", lambda: client.update("Note", note["id"], {"note_links": [shot]}))
        run("read_after_links", lambda: client.find_one("Note", [["id", "is", note["id"]]], ["read_by_current_user"]))
        run("edit_marks_read", lambda: client.update("Note", note["id"], {"content": "body", "read_by_current_user": "unread"}))
        run("read_after_edit", lambda: client.find_one("Note", [["id", "is", note["id"]]], ["read_by_current_user"]))
        run("invalid_read_state", lambda: client.update("Note", note["id"], {"read_by_current_user": "bogus"}))
        run("polymorphic_user", lambda: client.update("Note", note["id"], {"user": shot}))
        run("user_integer", lambda: client.update("Note", note["id"], {"user": 1}))
        run("user_unknown_type", lambda: client.update("Note", note["id"], {"user": {"type": "Nope", "id": 987654321}}))
        run("user_string_id", lambda: client.update("Note", note["id"], {"user": {"type": "Shot", "id": str(shot["id"])}}))
        run("link_not_hash", lambda: client.update("Note", note["id"], {"note_links": [1]}))
        run("addressing_shot", lambda: client.update("Note", note["id"], {"addressings_to": [shot]}))
        run("tags_shot", lambda: client.update("Note", note["id"], {"tags": [shot]}))
        run("replies_shot", lambda: client.update("Note", note["id"], {"replies": [shot]}))
        run("project_shot", lambda: client.update("Note", note["id"], {"project": shot}))
        run("mode_on_text", lambda: client.update(
            "Note", note["id"], {"subject": "x"}, multi_entity_update_modes={"subject": "add"},
        ))
        run("mode_invalid", lambda: client.update(
            "Note", note["id"], {"note_links": [shot]}, multi_entity_update_modes={"note_links": "bogus"},
        ))
        run("validation_before_crud", lambda: client.update(
            "Note", note["id"], {"sg_status_list": "bogus", "subject": 5},
        ))
        run("publish_status_draft", lambda: client.update("Note", note["id"], {"publish_status": "draft"}))
        run("updated_by_on_update", lambda: client.update("Note", note["id"], {"updated_by": None}))
        run("missing_record", lambda: client.update("Note", 999999999, {"subject": "x"}))
        run("string_record_id", lambda: client.update("Note", str(note["id"]), {"subject": "x"}))
        run("delete_string_id", lambda: client.delete("Note", str(note["id"])))
        run("client_note", lambda: client.create("Note", {"project": project, "client_note": True}))
        run("missing_project", lambda: client.create("Note", {"subject": "no project"}))
        run("unknown_field", lambda: client.create("Note", {"project": project, "nope": 1}))
        run("unknown_type", lambda: client.create("Nope", {"subject": "x"}))
        run("create_tasks_link_parent", lambda: recorder.create("Note", {
            "project": project, "tasks": [task], "note_links": [asset],
        }, ["note_links", "tasks", "cached_display_name"]))
        run("create_reply", lambda: recorder.create("Reply", {"entity": note, "content": "zz reply"}, [
            "cached_display_name", "user", "publish_status", "entity",
        ]))
        run("create_empty_reply", lambda: recorder.create("Reply", {"entity": note}, ["cached_display_name", "content"]))
        reply_setup = []
        reply = recorder.create_setup(
            setup, reply_setup, "Reply", {"entity": note, "content": "aa reply"}, link_only=False,
        )
        run("find_replies", lambda: client.find_one("Note", [["id", "is", note["id"]]], ["replies", "read_by_current_user"]))
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[-1]["setup"] = trace.normalize(reply_setup)
        run("update_reply_display", lambda: client.update("Reply", reply["id"], {"cached_display_name": "x"}))
        run("update_reply_content", lambda: client.update("Reply", reply["id"], {"content": "mm reply"}))
        run("find_reply_display", lambda: client.find_one("Reply", [["id", "is", reply["id"]]], ["cached_display_name"]))
        run("batch_failure", lambda: client.batch([
            {"request_type": "update", "entity_type": "Note", "entity_id": note["id"], "data": {"subject": "batch"}},
            {"request_type": "delete", "entity_type": "Nope", "entity_id": 987654321},
        ]))
        run("batch_empty_update", lambda: client.batch([
            {"request_type": "update", "entity_type": "Note", "entity_id": note["id"], "data": {}},
        ]))
        run("batch_success", lambda: client.batch([
            {"request_type": "update", "entity_type": "Note", "entity_id": note["id"], "data": {"note_links": [asset]}},
            {"request_type": "create", "entity_type": "Note", "data": {"project": project, "subject": "batch note"}},
        ]), creates=True)
        run("delete_note", lambda: client.delete("Note", note["id"]))
        run("retired_replies", lambda: client.find("Reply", [["id", "is", reply["id"]]], ["content"]))
        run("revive_note", lambda: client.revive("Note", note["id"]))
        run("revived_replies", lambda: client.find_one("Note", [["id", "is", note["id"]]], ["replies"]))
        retired = setup.delete("Project", retired_project["id"])
        run("retired_project_create", lambda: recorder.create(
            "Note", {"project": retired_project, "subject": "retired project"}, ["project"],
        ))
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[0]["setup"] = trace.normalize(setup_actions)
            recorder.steps[-1]["setup"] = trace.normalize([{
                "method": "delete", "kwargs": {"entity_type": "Project", "entity_id": retired_project["id"]},
                "result": retired,
            }])
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        try:
            project_deleted = setup.delete("Project", project["id"])
            if isinstance(client, RestShotgun) and trace and recorder.steps:
                recorder.steps[-1]["teardown"] = trace.normalize([{
                    "method": "delete", "kwargs": {"entity_type": "Project", "entity_id": project["id"]},
                    "result": project_deleted,
                }])
        finally:
            try:
                if group is not None:
                    group_deleted = setup.delete("Group", group["id"])
                    if isinstance(client, RestShotgun) and trace and recorder.steps:
                        recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                            "method": "delete", "kwargs": {"entity_type": "Group", "entity_id": group["id"]},
                            "result": group_deleted,
                        }]))
            finally:
                # The source refuses to retire an already retired Project again.
                if not retired:
                    setup.delete("Project", retired_project["id"])


# Smart cut writes, including mixed raw and smart fields in one request.
SMART_CUT_WRITES: tuple[dict[str, int | None], ...] = (
    {"cut_duration": 502}, {"smart_tail_in": None, "smart_head_in": 979},
    {"cut_in": 997, "smart_head_duration": 1}, {"smart_head_in": 1385}, {"smart_tail_out": 434},
    {"tail_out": 1366, "smart_cut_duration": None, "smart_tail_duration": None}, {"smart_cut_in": 1000},
    {"cut_out": 477, "smart_tail_in": 1}, {"smart_cut_duration": None, "cut_duration": 995, "smart_head_duration": 1},
    {"cut_in": 999, "smart_tail_in": 1194}, {"head_duration": None}, {"smart_tail_out": 1, "smart_cut_duration": 998},
    {"cut_in": 0, "smart_head_in": 852, "head_out": 1001}, {"tail_in": 973, "smart_tail_out": 990, "smart_head_out": 1009},
    {"smart_head_duration": 0}, {"smart_tail_duration": None}, {"smart_cut_duration": 0},
    {"smart_head_duration": 1418}, {"smart_head_out": 0, "cut_in": 52, "tail_out": 1423},
    {"tail_out": None, "smart_tail_out": 1, "smart_head_duration": 1331}, {"smart_cut_in": None},
    {"smart_head_in": None}, {"smart_head_out": 1191}, {"smart_head_in": 586}, {"smart_cut_out": 1},
)
SMART_CUT_FIELDS = [
    f"{prefix}{segment}_{part}" for prefix in ("", "smart_") for segment in ("head", "cut", "tail")
    for part in ("in", "out", "duration")
] + ["smart_working_duration", "smart_cut_summary_display", "smart_duration_summary_display"]


def capture_saved_filter_mutations(recorder: NoteMutationRecorder, setup: Shotgun) -> None:
    """Capture SavedFilter writes, using RPC only to establish and clean up their state."""
    client = recorder.client
    run = recorder.run
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    saved_filter = run("saved_filter", lambda: recorder.create("SavedFilter", {"entity_type": "Shot"}, [
        "cached_display_name", "code",
    ]))
    if saved_filter is None and isinstance(client, RestShotgun):
        saved_filter = recorder.create_setup(setup, setup_actions, "SavedFilter", {"entity_type": "Shot"})
    if not saved_filter:
        return
    retired = False
    try:
        run("saved_filter_blank", lambda: client.update("SavedFilter", saved_filter["id"], {"code": None}))
        if setup_actions and trace:
            recorder.steps[-1]["setup"] = trace.normalize(setup_actions)
        deleted = run("saved_filter_delete", lambda: client.delete("SavedFilter", saved_filter["id"]))
        retired = bool(deleted)
        if isinstance(client, RestShotgun) and not deleted:
            if not setup.delete("SavedFilter", saved_filter["id"]):
                raise RuntimeError("The synthetic SavedFilter could not be retired for REST capture")
            retired = True
        run("saved_filter_delete_again", lambda: client.delete("SavedFilter", saved_filter["id"]))
        if isinstance(client, RestShotgun) and not deleted and trace:
            recorder.steps[-1]["setup"] = trace.normalize([{
                "method": "delete", "kwargs": {"entity_type": "SavedFilter", "entity_id": saved_filter["id"]},
                "result": True,
            }])
        run("saved_filter_update_retired", lambda: client.update("SavedFilter", saved_filter["id"], {"code": "x"}))
        if run("saved_filter_revive", lambda: client.revive("SavedFilter", saved_filter["id"])):
            retired = False
    finally:
        if not retired:
            deleted = setup.delete("SavedFilter", saved_filter["id"])
            if isinstance(client, RestShotgun) and trace and recorder.steps:
                recorder.steps[-1]["teardown"] = trace.normalize([{
                    "method": "delete", "kwargs": {"entity_type": "SavedFilter", "entity_id": saved_filter["id"]},
                    "result": deleted,
                }])


def capture_entity_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture create, update, and delete rules that apply beyond Notes.

    This covers Shot smart cut fields, publish status transitions, per-user
    fields, locked Playlists, computed display names and identifiers,
    Connection entities, and retired SavedFilters, all on disposable records.
    """
    previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
    shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
    try:
        return _capture_entity_mutations(client, private_values, setup_client)
    finally:
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous


def _capture_entity_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None,
) -> list[dict[str, Any]]:
    """Run the cross-entity capture steps with client entity trimming already disabled."""
    recorder = NoteMutationRecorder(client)
    site_records: list[dict[str, Any]] = []
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []

    def create_setup(
        entity_type: str, data: dict[str, Any], return_fields: list[str] | None = None,
    ) -> dict[str, Any]:
        """Create an independent setup record before the next observed case."""
        return recorder.create_setup(setup, setup_actions, entity_type, data, return_fields, link_only=False)

    def run(label: str, action: Callable[[], Any], **kwargs: Any) -> Any:
        """Record a case and any setup actions that immediately precede it."""
        result = recorder.run(label, action, **kwargs)
        if setup_actions and trace:
            recorder.steps[-1]["setup"] = trace.normalize(setup_actions)
            setup_actions.clear()
        return result

    project = create_setup("Project", {"name": f"fake-sg entity capture {uuid4().hex}"})
    try:
        shot = None

        def create_shot() -> dict[str, Any]:
            """Record the Shot creation that provides the initial smart-cut values."""
            nonlocal shot
            shot = recorder.create("Shot", {"project": project, "code": "smart cut"}, ["created_by"] + SMART_CUT_FIELDS)
            return {field: shot[field] for field in SMART_CUT_FIELDS}

        run("shot_create_cut_fields", create_shot, include_pending_requests=not isinstance(client, RestShotgun))
        if shot is None:
            raise RuntimeError("Could not create the synthetic smart-cut Shot")
        recorder.caller = shot["created_by"]
        for index, data in enumerate(SMART_CUT_WRITES):
            run(f"smart_cut_{index}", lambda data=data: client.update("Shot", shot["id"], dict(data)))
            run(f"smart_cut_{index}_state", lambda: client.find_one("Shot", [["id", "is", shot["id"]]], SMART_CUT_FIELDS))
        run("shot_create_smart", lambda: recorder.create("Shot", {
            "project": project, "code": "created smart", "smart_cut_in": 10, "smart_cut_out": 20,
            "smart_head_in": 5, "smart_tail_out": 30,
        }, SMART_CUT_FIELDS))
        for start in ("draft", "pending_publication", "published"):
            for target in ("draft", "pending_publication", "published", None, "bogus"):
                note = create_setup("Note", {"project": project, "publish_status": start})
                run(f"publish_{start}_to_{target}", lambda: client.update("Note", note["id"], {"publish_status": target}))
                run(f"publish_{start}_to_{target}_visible", lambda: client.find_one(
                    "Note", [["id", "is", note["id"]]], ["publish_status"],
                ))
        run("publish_create_invalid", lambda: client.create("Note", {"project": project, "publish_status": "bogus"}))
        run("publish_create_none", lambda: client.create("Note", {"project": project, "publish_status": None}))
        playlist = create_setup("Playlist", {"project": project, "code": "locked playlist", "locked": True}, [
            "current_user_favorite", "media_center_viewed_by_current_user", "locked",
        ])
        version = create_setup("Version", {"project": project, "code": "viewed version"}, ["viewed_by_current_user"])
        run("playlist_created", lambda: client.find_one("Playlist", [["id", "is", playlist["id"]]], [
            "current_user_favorite", "media_center_viewed_by_current_user", "locked",
        ]))
        run("version_created", lambda: client.find_one("Version", [["id", "is", version["id"]]], ["viewed_by_current_user"]))
        run("locked_edit", lambda: client.update("Playlist", playlist["id"], {"description": "x"}))
        run("locked_link", lambda: client.update("Version", version["id"], {"playlists": [playlist]}))
        run("locked_favorite", lambda: client.update("Playlist", playlist["id"], {"current_user_favorite": True}))
        run("locked_unviewed", lambda: client.update("Playlist", playlist["id"], {"media_center_viewed_by_current_user": "unread"}))
        run("unlock_after_edit", lambda: client.update("Playlist", playlist["id"], {"description": "y", "locked": False}))
        run("unlock_before_edit", lambda: client.update("Playlist", playlist["id"], {"locked": False, "description": "y"}))
        run("edit_then_lock", lambda: client.update("Playlist", playlist["id"], {"description": "z", "locked": True}))
        run("favorite_filter", lambda: client.find("Playlist", [
            ["id", "is", playlist["id"]], ["current_user_favorite", "is", True],
        ], ["current_user_favorite", "media_center_viewed_by_current_user"]))
        run("favorite_none", lambda: client.update("Project", project["id"], {"current_user_favorite": None}))
        run("project_favorite", lambda: client.update("Project", project["id"], {"current_user_favorite": True}))
        run("last_accessed", lambda: client.update("Project", project["id"], {
            "last_accessed_by_current_user": "2026-01-02T03:04:05Z",
        }))
        run("last_accessed_none", lambda: client.update("Project", project["id"], {"last_accessed_by_current_user": None}))
        run("version_unviewed", lambda: client.update("Version", version["id"], {"viewed_by_current_user": "unread"}))
        run("version_edit_keeps_unviewed", lambda: (
            client.update("Version", version["id"], {"description": "edited"}),
            client.find_one("Version", [["id", "is", version["id"]]], ["viewed_by_current_user"]),
        )[1])
        run("version_viewed_none", lambda: client.update("Version", version["id"], {"viewed_by_current_user": None}))
        attachment = create_setup("Attachment", {"project": project}, ["cached_display_name", "display_name"])
        run("attachment_original_name", lambda: client.update("Attachment", attachment["id"], {"original_fname": "file.txt"}))
        run("attachment_display", lambda: client.find_one("Attachment", [["id", "is", attachment["id"]]], [
            "cached_display_name", "display_name",
        ]))
        run("attachment_display_echo", lambda: client.update("Attachment", attachment["id"], {"cached_display_name": "x"}))
        run("attachment_clear_name", lambda: client.update("Attachment", attachment["id"], {"display_name": None}))
        run("attachment_empty_echo", lambda: client.update("Attachment", attachment["id"], {"cached_display_name": "x"}))
        run("attachment_named", lambda: recorder.create("Attachment", {
            "project": project, "display_name": "named", "original_fname": "other.txt",
        }, ["cached_display_name"]))
        run("booking_display", lambda: recorder.create("Booking", {
            "project": project, "vacation": False, "start_date": "2026-01-05", "end_date": "2026-01-06",
        }, ["cached_display_name"]))
        run("timelog_default", lambda: recorder.create("TimeLog", {"project": project}, ["cached_display_name", "description"]))
        run("timelog_explicit_none", lambda: recorder.create(
            "TimeLog", {"project": project, "description": None}, ["cached_display_name", "description"],
        ))
        capture_saved_filter_mutations(recorder, setup)
        file_type = run("published_file_type", lambda: recorder.create("PublishedFileType", {"short_name": "probe"}, [
            "cached_display_name", "code",
        ]))
        if file_type:
            site_records.append(file_type)
        task = create_setup("Task", {"project": project, "content": "upstream"})
        run("connection_missing_link", lambda: client.create("TaskDependency", {"task": task}))
        run("list_without_choices", lambda: client.update("Version", version["id"], {"sg_version_type": "probe"}))
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        try:
            deleted = setup.delete("Project", project["id"])
            if isinstance(client, RestShotgun) and trace and recorder.steps:
                recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                    "method": "delete", "kwargs": {"entity_type": "Project", "entity_id": project["id"]},
                    "result": deleted,
                }]))
        finally:
            for record in site_records:
                deleted = setup.delete(record["type"], record["id"])
                if isinstance(client, RestShotgun) and trace and recorder.steps:
                    recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                        "method": "delete", "kwargs": {"entity_type": record["type"], "entity_id": record["id"]},
                        "result": deleted,
                    }]))


DEPENDENCY_TASK_FIELDS = [
    "start_date", "due_date", "duration", "milestone", "pinned", "dependency_violation", "splits",
    "inventory_date",
]
DEPENDENCY_TYPES = ("finish-to-start-next-day", "start-to-start", "finish-to-finish", "start-to-finish-next-day")
# A far-future weekday for the dependency capture's site-wide calendar change.
# Site-wide days off move every Task on the site that spans them, so the
# capture first checks that no other Task is scheduled near this day.
SITE_CALENDAR_DAY = "2035-03-13"


def guard_site_calendar(setup: Shotgun, project: dict[str, Any], day: str) -> None:
    """Refuse a site-wide calendar change that could touch records outside the capture.

    Raises ``RuntimeError`` when a Task in another project is scheduled within
    eight weeks of ``day``, has a start date but no due date, or a site-wide
    rule for ``day`` already exists, so the capture never moves a real
    schedule or removes someone else's rule.
    """
    start = (date.fromisoformat(day) - timedelta(weeks=8)).isoformat()
    end = (date.fromisoformat(day) + timedelta(weeks=8)).isoformat()
    foreign = setup.find("Task", [
        ["project", "is_not", {"type": "Project", "id": project["id"]}],
        ["start_date", "less_than", end], ["due_date", "greater_than", start],
    ], ["id"], limit=1)
    if foreign:
        raise RuntimeError(f"Another Task is scheduled near {day}; refusing a site-wide calendar change")
    # Calendar changes may recalculate a Task with a start but no due date
    # whatever its dates, and give it a due date that undoing the change keeps.
    open_ended = setup.find("Task", [
        ["project", "is_not", {"type": "Project", "id": project["id"]}],
        ["start_date", "is_not", None], ["due_date", "is", None],
    ], ["id"], limit=1)
    if open_ended:
        raise RuntimeError("Another Task has a start date but no due date; refusing a site-wide calendar change")
    if setup.find("WorkDayRule", site_calendar_filters(day), ["id"], limit=1):
        raise RuntimeError(f"A site-wide calendar rule already exists for {day}")


def site_calendar_filters(day: str) -> list[list[Any]]:
    """Return filters matching site-wide WorkDayRule records for one date."""
    return [["project", "is", None], ["user", "is", None], ["start_date", "is", day]]


def site_calendar_rule_ids(setup: Shotgun, day: str) -> set[int]:
    """Return the IDs of the active site-wide rules for one date."""
    return {rule["id"] for rule in setup.find("WorkDayRule", site_calendar_filters(day), ["id"])}


def retire_site_calendar_rules(setup: Shotgun, rule_ids: set[int]) -> None:
    """Retire the site-wide rules a capture created, and no others."""
    active = {rule["id"] for rule in setup.find("WorkDayRule", [["id", "in", sorted(rule_ids)]], ["id"])}
    for rule_id in sorted(active):
        setup.delete("WorkDayRule", rule_id)


def capture_task_dependency_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture TaskDependency loop faults and dependency-driven Task scheduling.

    This covers loop checks, dependency type validation, how each dependency
    type and offset places a dependent Task, pinning and violations, chains,
    several upstream Tasks, splits, calendars, retirement, and the key order
    of Task update results. A larger graph (a long chain, branches that rejoin,
    and a pinned Task) records how project, user, and site-wide calendar
    changes move Tasks downstream. Everything runs on a disposable project and
    users; the site-wide day is checked first so no other Task can move.
    """
    previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
    shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
    try:
        return _capture_task_dependency_mutations(client, private_values, setup_client)
    finally:
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous


def _capture_task_dependency_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None,
) -> list[dict[str, Any]]:
    """Run the dependency capture steps with client entity trimming already disabled."""
    recorder = NoteMutationRecorder(client)
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []

    def run(label: str, action: Callable[[], Any], **kwargs: Any) -> Any:
        """Attach the setup Tasks and owners needed by this observation."""
        result = recorder.run(label, action, **kwargs)
        if setup_actions and trace:
            recorder.steps[-1]["setup"] = trace.normalize(setup_actions)
            setup_actions.clear()
        return result

    project = recorder.create_setup(
        setup, setup_actions, "Project", {"name": f"fake-sg dependency capture {uuid4().hex}"}, link_only=False,
    )
    user = recorder.create_setup(setup, setup_actions, "HumanUser", {
        "login": f"fake_sg_dependency_{uuid4().hex}", "firstname": "Dependency", "lastname": "Calendar",
        "sg_status_list": "dis",
    }, link_only=False)
    first = {"start_date": "2026-12-07", "due_date": "2026-12-08"}
    later = {"start_date": "2026-12-14", "due_date": "2026-12-15"}
    splits = [{"start": "2026-12-14", "end": "2026-12-15"}, {"start": "2026-12-17", "end": "2026-12-18"}]
    second_user: dict[str, Any] | None = None
    second_project: dict[str, Any] | None = None
    site_rules: set[int] = set()

    def task(name: str, owner: dict[str, Any] | None = None, **data: Any) -> dict[str, Any]:
        """Create a Task through REST when capturing its scheduling behavior.

        The Task belongs to the capture's project unless ``owner`` names another.
        """
        values = {"project": owner or project, "content": name, **data}
        sequence = trace.sequence if trace else 0
        entity = recorder.create("Task", values)
        if isinstance(client, RestShotgun) and trace:
            trace.remember_entity(entity, "Task")
            action = rest_create_setup(entity, values)
            action["method"] = "rest_create"
            action["rest_exchanges"] = trace.exchanges_since(sequence)
            setup_actions.append(action)
        return entity

    def state(label: str, *tasks: dict[str, Any]) -> None:
        """Record the scheduling fields of several Tasks."""
        run(label, lambda: [
            client.find_one("Task", [["id", "is", item["id"]]], DEPENDENCY_TASK_FIELDS) for item in tasks
        ])

    def depend(label: str, downstream: dict[str, Any], upstream: dict[str, Any], **data: Any) -> Any:
        """Make one Task depend on another and record the new dependency."""
        return run(label, lambda: client.create(
            "TaskDependency", {"task": downstream, "dependent_task": upstream, **data},
            ["dependency_type", "offset_days", "cached_display_name"],
        ), creates=True)

    def update(label: str, record: dict[str, Any], data: dict[str, Any], **kwargs: Any) -> Any:
        """Update a record and record its result fields in their returned order."""
        return run(label, lambda: [
            (key, value) for key, value in client.update(record["type"], record["id"], data, **kwargs).items()
            if key != "id"
        ])

    try:
        guard_site_calendar(setup, project, SITE_CALENDAR_DAY)
        # Loops through TaskDependency records and Task link fields.
        a, b, c = task("loop a"), task("loop b"), task("loop c")
        ab = depend("loop_first", b, a)
        depend("loop_reverse", a, b)
        depend("loop_self", a, a)
        depend("loop_chain", c, b)
        depend("loop_three", a, c)
        update("loop_upstream_field", a, {"upstream_tasks": [c]})
        update("loop_downstream_field", c, {"downstream_tasks": [a]})
        update("loop_self_upstream", a, {"upstream_tasks": [a]})
        update("loop_add_mode", a, {"upstream_tasks": [c]}, multi_entity_update_modes={"upstream_tasks": "add"})
        if ab:
            update("loop_update_upstream", ab, {"dependent_task": c})
            update("loop_update_task", ab, {"task": a})
        depend("loop_duplicate", b, a)
        run("loop_create_both", lambda: client.create("Task", {
            "project": project, "content": "loop both", "upstream_tasks": [a], "downstream_tasks": [a],
        }))
        run("loop_create_closing", lambda: client.create("Task", {
            "project": project, "content": "loop closing", "upstream_tasks": [c], "downstream_tasks": [a],
        }))
        run("loop_batch", lambda: client.batch([{
            "request_type": "create", "entity_type": "TaskDependency", "data": {"task": a, "dependent_task": c},
        }]))
        state("loop_state", a, b, c)
        d, e = task("retired loop d"), task("retired loop e")
        de = depend("retired_first", e, d)
        if de:
            run("retired_delete", lambda: client.delete("TaskDependency", de["id"]))
            depend("retired_reverse", d, e)
            run("retired_revive", lambda: client.revive("TaskDependency", de["id"]))

        # Dependency type validation and defaults.
        a, b = task("type a", **first), task("type b", **later)
        for kind in ("bogus", "start-to-finish", "finish-to-start", "", None):
            depend(f"type_invalid_{kind}", b, a, dependency_type=kind)
        typed = depend("type_default", b, a)
        if typed:
            update("type_update_invalid", typed, {"dependency_type": "bogus"})
            update("type_update_none", typed, {"dependency_type": None})
            update("type_update_shift_ratio", typed, {"shift_ratio": 2.0})
        linked = task("type link", upstream_tasks=[a])
        run("type_link_default", lambda: [
            (record["dependency_type"], record["cached_display_name"])
            for record in client.find("TaskDependency", [["task", "is", linked]], [
                "dependency_type", "cached_display_name",
            ])
        ])

        # Each dependency type with no, positive, and negative offsets.
        for kind in DEPENDENCY_TYPES:
            for offset in (None, 2, -2):
                label = f"{kind}_{offset}"
                a, b = task(f"{label} a", **first), task(f"{label} b", **later)
                depend(f"{label}_create", b, a, dependency_type=kind, offset_days=offset)
                state(f"{label}_placed", a, b)
                update(f"{label}_move_start", a, {"start_date": "2026-12-09"})
                state(f"{label}_moved_start", a, b)
                update(f"{label}_move_due", a, {"due_date": "2026-12-14"})
                state(f"{label}_moved_due", a, b)

        # Upstream and downstream Tasks with partial dates, milestones, and weekends.
        for label, upstream, downstream in (
            ("dates_downstream_none", first, {}),
            ("dates_downstream_duration", first, {"duration": 960}),
            ("dates_downstream_due", first, {"due_date": "2026-12-18"}),
            ("dates_downstream_start", first, {"start_date": "2026-12-14"}),
            ("dates_upstream_none", {}, later),
            ("dates_upstream_start", {"start_date": "2026-12-07"}, later),
            ("dates_upstream_due", {"due_date": "2026-12-08"}, later),
            ("dates_upstream_weekend", {"start_date": "2026-12-11", "due_date": "2026-12-12"}, later),
            ("dates_upstream_zero", {"start_date": "2026-12-08", "duration": 0}, later),
            ("dates_upstream_milestone", {"milestone": True, "start_date": "2026-12-08"}, later),
            ("dates_downstream_milestone", first, {"milestone": True, "start_date": "2026-12-14"}),
        ):
            for kind in DEPENDENCY_TYPES:
                a, b = task(f"{label} a", **upstream), task(f"{label} b", **downstream)
                depend(f"{label}_{kind}", b, a, dependency_type=kind)
                state(f"{label}_{kind}_state", a, b)
        a, b = task("dates later a"), task("dates later b", **later)
        depend("dates_upstream_later_create", b, a)
        update("dates_upstream_later_set", a, first)
        state("dates_upstream_later_state", a, b)
        update("dates_upstream_clear_start", a, {"start_date": None})
        state("dates_upstream_clear_start_state", a, b)

        # Chains and several upstream Tasks.
        a, b, c = task("chain a", **first), task("chain b", **later), task("chain c")
        depend("chain_ab", b, a)
        depend("chain_bc", c, b)
        update("chain_move", a, {"due_date": "2026-12-10"})
        state("chain_moved", a, b, c)
        update("chain_pin_middle", b, {"pinned": True})
        update("chain_move_pinned", a, {"due_date": "2026-12-14"})
        state("chain_pinned", a, b, c)
        a1, a2, b = task("many a1", **first), task("many a2", start_date="2026-12-07", due_date="2026-12-10"), task("many b", **later)
        depend("many_first", b, a1)
        many = depend("many_second", b, a2)
        state("many_placed", b)
        update("many_shorten", a2, {"due_date": "2026-12-08"})
        state("many_shortened", b)
        update("many_lengthen", a2, {"due_date": "2026-12-10"})
        if many:
            run("many_delete_latest", lambda: client.delete("TaskDependency", many["id"]))
            state("many_deleted", b)
            run("many_revive_latest", lambda: client.revive("TaskDependency", many["id"]))
            state("many_revived", b)
        update("many_set_first", b, {"upstream_tasks": [a1]})
        state("many_set_state", b)
        update("many_set_both", b, {"upstream_tasks": [a1, a2]})
        state("many_set_both_state", b)

        # Pinning and dependency violations.
        a, b = task("pin a", **first), task("pin b", **later)
        depend("pin_create", b, a)
        for label, data in (
            ("pin_duration", {"duration": 1440}),
            ("pin_same_start", {"start_date": "2026-12-09"}),
            ("pin_due_only", {"due_date": "2026-12-18"}),
            ("pin_due_before_start", {"due_date": "2026-12-07"}),
            ("pin_milestone", {"milestone": True}),
            ("pin_milestone_off", {"milestone": False, "duration": 960}),
            ("pin_later", {"start_date": "2026-12-16"}),
            ("pin_unpin", {"pinned": False}),
            ("pin_earlier_unpin", {"start_date": "2026-12-01", "pinned": False}),
            ("pin_again", {"pinned": True}),
        ):
            update(label, b, data)
            state(f"{label}_state", a, b)
        for label, data in (
            ("pin_upstream_later", {"due_date": "2026-12-14"}),
            ("pin_upstream_earlier", {"due_date": "2026-12-07"}),
        ):
            update(label, a, data)
            state(f"{label}_state", a, b)
        update("pin_unpin_snaps", b, {"pinned": False})
        state("pin_unpin_snaps_state", a, b)
        update("pin_start_none", b, {"start_date": None})
        state("pin_start_none_state", a, b)
        a, b = task("finish pin a", **first), task("finish pin b", **later)
        depend("finish_pin_create", b, a, dependency_type="finish-to-finish")
        for label, data in (
            ("finish_pin_due_later", {"due_date": "2026-12-10"}),
            ("finish_pin_due_earlier", {"due_date": "2026-12-07"}),
            ("finish_pin_same_start", {"start_date": "2026-12-07"}),
            ("finish_pin_start_target", {"start_date": "2026-12-08"}),
        ):
            update(label, b, data)
            state(f"{label}_state", a, b)
        for kind in DEPENDENCY_TYPES:
            a, b = task("violation a", **first), task("violation b", pinned=True, start_date="2026-12-01", due_date="2026-12-02")
            depend(f"violation_{kind}", b, a, dependency_type=kind)
            state(f"violation_{kind}_state", a, b)
            update(f"violation_{kind}_late", b, {"start_date": "2026-12-21"})
            state(f"violation_{kind}_late_state", a, b)
        a = task("violation link a", **first)
        b = task("violation link b", upstream_tasks=[a], start_date="2026-12-01", due_date="2026-12-02")
        state("violation_link_state", b)
        update("violation_link_remove", b, {"upstream_tasks": []})
        state("violation_link_removed", b)

        # New Tasks created with dependency links.
        a = task("create a", **first)
        for label, data in (
            ("create_dates", later),
            ("create_none", {}),
            ("create_duration", {"duration": 960}),
            ("create_due", {"due_date": "2026-12-18"}),
            ("create_target", {"start_date": "2026-12-09"}),
            ("create_milestone", {"milestone": True}),
            ("create_pinned", {"pinned": True}),
            ("create_unpinned_start", {"pinned": False, "start_date": "2026-12-01"}),
        ):
            created = run(label, lambda data=data: client.create("Task", {
                "project": project, "content": label, "upstream_tasks": [a], **data,
            }, ["pinned"]), creates=True)
            if created:
                state(f"{label}_state", created)
        created = run("create_downstream", lambda: client.create("Task", {
            "project": project, "content": "create downstream", "downstream_tasks": [a],
            "start_date": "2026-12-01", "due_date": "2026-12-01",
        }), creates=True)
        if created:
            state("create_downstream_state", created, a)

        # Editing, deleting, and reviving dependencies and Tasks.
        a, b = task("edit a", **first), task("edit b", **later)
        edited = depend("edit_create", b, a)
        if edited:
            update("edit_offset", edited, {"offset_days": 3})
            state("edit_offset_state", b)
            update("edit_type", edited, {"dependency_type": "start-to-start"})
            state("edit_type_state", b)
            other = task("edit other", **later)
            update("edit_upstream", edited, {"dependent_task": other})
            state("edit_upstream_state", b)
            run("edit_delete", lambda: client.delete("TaskDependency", edited["id"]))
            update("edit_move_after_delete", other, {"due_date": "2026-12-18"})
            state("edit_deleted_state", b)
            run("edit_revive", lambda: client.revive("TaskDependency", edited["id"]))
            state("edit_revived_state", b)
        a, b = task("retire a", **first), task("retire b", **later)
        depend("retire_create", b, a)
        update("retire_pin", b, {"start_date": "2026-12-01"})
        state("retire_pinned", b)
        run("retire_upstream", lambda: client.delete("Task", a["id"]))
        state("retire_upstream_state", b)
        update("retire_unpin", b, {"pinned": False, "start_date": "2026-12-21"})
        state("retire_unpinned_state", b)
        run("retire_revive", lambda: client.revive("Task", a["id"]))
        state("retire_revived_state", b)

        # Split Tasks moved by dependencies and by hand.
        for kind in DEPENDENCY_TYPES:
            a, b = task(f"split {kind} a", **first), task(f"split {kind} b", splits=splits)
            depend(f"split_{kind}", b, a, dependency_type=kind)
            state(f"split_{kind}_state", a, b)
            update(f"split_{kind}_move", a, {"due_date": "2026-12-10"})
            state(f"split_{kind}_moved", a, b)
        a = task("split upstream a", splits=[
            {"start": "2026-12-07", "end": "2026-12-08"}, {"start": "2026-12-10", "end": "2026-12-11"},
        ])
        b = task("split upstream b", **later)
        depend("split_upstream", b, a)
        state("split_upstream_state", a, b)
        for label, start, segments in (
            ("split_move_thursday", "2026-12-09", splits),
            ("split_move_friday", "2026-12-10", splits),
            ("split_move_monday", "2026-12-11", splits),
            ("split_move_saturday", "2026-12-12", splits),
            ("split_move_wide_gap", "2026-12-08", [
                {"start": "2026-12-14", "end": "2026-12-15"}, {"start": "2026-12-18", "end": "2026-12-21"},
            ]),
            ("split_move_three", "2026-12-10", [
                {"start": "2026-12-14", "end": "2026-12-14"}, {"start": "2026-12-16", "end": "2026-12-16"},
                {"start": "2026-12-18", "end": "2026-12-18"},
            ]),
        ):
            split = task(label, splits=segments)
            update(label, split, {"start_date": start})
            state(f"{label}_state", split)

        # Calendars: the dependent Task's own working days place it.
        run("calendar_user_day_off", lambda: client.work_schedule_update(
            "2026-12-09", False, description="synthetic dependency day off", user=user,
            recalculate_field="due_date",
        ))
        for label, upstream, downstream, data in (
            ("calendar_downstream_user", first, {"task_assignees": [user]}, {}),
            ("calendar_upstream_user", {**first, "task_assignees": [user]}, {}, {"offset_days": 1}),
            ("calendar_offset_user", first, {"task_assignees": [user]},
             {"dependency_type": "start-to-start", "offset_days": 2}),
        ):
            a = task(f"{label} a", **upstream)
            b = task(f"{label} b", start_date="2026-12-14", duration=960, **downstream)
            depend(label, b, a, **data)
            state(f"{label}_state", a, b)
        a, b = task("calendar assign a", start_date="2026-12-08", duration=960), task("calendar assign b", **later)
        depend("calendar_assign_create", b, a)
        update("calendar_assign", a, {"task_assignees": [user]})
        state("calendar_assign_state", a, b)

        # Calendar changes moving a larger dependency graph: a four-Task chain
        # with an assigned Task, a fan-out of two branches that rejoin, and a
        # pinned Task with a dependent of its own. Project, user, and site-wide
        # days off each move the Tasks they touch and everything downstream.
        second_user = recorder.create_setup(setup, setup_actions, "HumanUser", {
            "login": f"fake_sg_dependency_{uuid4().hex}", "firstname": "Dependency", "lastname": "Branch",
            "sg_status_list": "dis",
        }, link_only=False)
        week = {"start_date": "2035-03-05", "duration": 960}
        root = task("graph root", **week)
        chain = [
            task("graph chain first", **week), task("graph chain second", **week),
            task("graph chain third", task_assignees=[user], **week), task("graph chain fourth", **week),
        ]
        fan = task("graph fan", **week)
        branch = task("graph branch", task_assignees=[second_user], **week)
        join = task("graph join", **week)
        pinned = task("graph pinned", pinned=True, start_date="2035-03-21", duration=960)
        after_pin = task("graph after pin", **week)
        graph = [root, *chain, fan, branch, join, pinned, after_pin]
        depend("graph_chain_1", chain[0], root)
        for index in range(1, len(chain)):
            depend(f"graph_chain_{index + 1}", chain[index], chain[index - 1])
        depend("graph_fan", fan, root, dependency_type="start-to-start")
        depend("graph_branch", branch, root, offset_days=1)
        depend("graph_join_chain", join, chain[1])
        depend("graph_join_branch", join, branch)
        depend("graph_pinned", pinned, chain[2])
        depend("graph_after_pin", after_pin, pinned)
        state("graph_placed", *graph)

        def schedule(label: str, date: str, working: bool, mode: str = "due_date", **owner: Any) -> None:
            """Change one calendar day and record every graph Task afterward."""
            run(label, lambda: client.work_schedule_update(
                date, working, description="synthetic graph calendar", recalculate_field=mode, **owner,
            ))
            state(f"{label}_state", *graph)

        schedule("graph_project_day_off", "2035-03-06", False, project=project)
        schedule("graph_user_day_off", "2035-03-15", False, user=user)
        schedule("graph_second_user_day_off", "2035-03-09", False, user=second_user)
        schedule("graph_site_day_off", SITE_CALENDAR_DAY, False)
        site_rules.update(site_calendar_rule_ids(setup, SITE_CALENDAR_DAY))
        schedule("graph_project_override", SITE_CALENDAR_DAY, True, project=project)
        schedule("graph_project_duration_mode", "2035-03-16", False, "duration", project=project)
        update("graph_move_root", root, {"start_date": "2035-03-07"})
        state("graph_move_root_state", *graph)
        schedule("graph_project_day_on", "2035-03-06", True, project=project)
        schedule("graph_user_day_on", "2035-03-15", True, user=user)
        schedule("graph_site_day_on", SITE_CALENDAR_DAY, True)
        site_rules.update(site_calendar_rule_ids(setup, SITE_CALENDAR_DAY))

        # TaskDependency's numeric task_id and dependent_task_id fields.
        a, b = task("ids a", **first), task("ids b", **later)
        ids = depend("ids_create", b, a)
        if ids:
            run("ids_read", lambda: client.find_one(
                "TaskDependency", [["id", "is", ids["id"]]], ["task_id", "dependent_task_id", "task", "dependent_task"],
            ))

        # A dependency across projects: each project has its own day off
        # inside the gap the offset leaves, and the upstream Task moves later.
        second_project = recorder.create_setup(setup, setup_actions, "Project", {
            "name": f"fake-sg dependency capture second {uuid4().hex}",
        }, link_only=False)
        run("cross_upstream_day_off", lambda: client.work_schedule_update(
            "2035-04-04", False, description="synthetic upstream holiday", project=project,
            recalculate_field="due_date",
        ))
        run("cross_downstream_day_off", lambda: client.work_schedule_update(
            "2035-04-05", False, description="synthetic downstream holiday", project=second_project,
            recalculate_field="due_date",
        ))
        upstream = task("cross upstream", start_date="2035-04-02", duration=480)
        downstream = task("cross downstream", owner=second_project, start_date="2035-04-02", duration=960)
        for kind, offset in (("finish-to-start-next-day", 2), ("start-to-start", 2)):
            dependency = depend(f"cross_{kind}", downstream, upstream, dependency_type=kind, offset_days=offset)
            state(f"cross_{kind}_state", upstream, downstream)
            update(f"cross_{kind}_move", upstream, {"start_date": "2035-04-03"})
            state(f"cross_{kind}_moved", upstream, downstream)
            update(f"cross_{kind}_move_back", upstream, {"start_date": "2035-04-02"})
            if dependency:
                run(f"cross_{kind}_delete", lambda dependency=dependency: client.delete(
                    "TaskDependency", dependency["id"],
                ))

        # Finish-to-finish with a split upstream Task, unpinned and pinned.
        ff_splits = [{"start": "2026-12-07", "end": "2026-12-08"}, {"start": "2026-12-14", "end": "2026-12-17"}]
        a, b = task("ff split a", **first), task("ff split b", **later)
        depend("ff_split_create", b, a, dependency_type="finish-to-finish")
        update("ff_split_upstream", a, {"splits": ff_splits})
        state("ff_split_upstream_state", a, b)
        a, b = task("ff pinned split a", **first), task("ff pinned split b", **later)
        depend("ff_pinned_split_create", b, a, dependency_type="finish-to-finish")
        update("ff_pinned_split_pin_downstream", b, {"pinned": True})
        update("ff_pinned_split_pin_upstream", a, {"pinned": True})
        update("ff_pinned_split_upstream", a, {"splits": ff_splits})
        state("ff_pinned_split_state", a, b)
        update("ff_pinned_split_unpin", b, {"pinned": False})
        state("ff_pinned_split_unpin_state", a, b)
        update("ff_pinned_split_clear", a, {"splits": None})
        state("ff_pinned_split_clear_state", a, b)

        # A pinned Task's inventory_date follows a new assignee's calendar...
        run("assign_placement_day_off", lambda: client.work_schedule_update(
            "2035-07-11", False, description="synthetic placement day off", user=user,
            recalculate_field="due_date",
        ))
        a = task("assign placement a", start_date="2035-07-09", due_date="2035-07-10")
        b = task("assign placement b", duration=960)
        depend("assign_placement_create", b, a)
        update("assign_placement_pin", b, {"start_date": "2035-07-13", "pinned": True})
        state("assign_placement_pinned", a, b)
        update("assign_placement_assign", b, {"task_assignees": [user]})
        state("assign_placement_assigned", a, b)

        # ...but a calendar change that moves neither Task leaves it alone.
        a = task("pinned calendar a", start_date="2035-07-02", due_date="2035-07-02")
        b = task("pinned calendar b", duration=960)
        depend("pinned_calendar_create", b, a, offset_days=1)
        update("pinned_calendar_pin", b, {"start_date": "2035-07-05", "pinned": True})
        state("pinned_calendar_pinned", a, b)
        run("pinned_calendar_day_off", lambda: client.work_schedule_update(
            "2035-07-03", False, description="synthetic placement holiday", project=project,
            recalculate_field="due_date",
        ))
        state("pinned_calendar_day_off_state", a, b)

        # Task update result key order.
        for label, data in (
            ("order_pinned_start", {"start_date": "2026-12-01", "pinned": False}),
            ("order_dates", {"due_date": "2026-12-20", "content": "ordered", "start_date": "2026-12-03"}),
            ("order_duration", {"duration": 960, "due_date": "2026-12-20", "start_date": "2026-12-03"}),
            ("order_milestone", {"milestone": False, "content": "ordered", "start_date": "2026-12-03"}),
            ("order_splits", {"duration": 960, "splits": None, "start_date": "2026-12-03"}),
            ("order_split_content", {"content": "ordered", "splits": splits, "pinned": False}),
        ):
            update(label, task(label), data)
        update("order_existing_split", task("order existing split", splits=splits), {
            "duration": 1920, "start_date": "2026-12-09",
        })
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        with ExitStack() as cleanup:

            def retire(entity_type: str, record: dict[str, Any]) -> None:
                """Retire one disposable owner and record the matching REST teardown."""
                deleted = setup.delete(entity_type, record["id"])
                if isinstance(client, RestShotgun) and trace and recorder.steps:
                    recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                        "method": "delete", "kwargs": {"entity_type": entity_type, "entity_id": record["id"]},
                        "result": deleted,
                    }]))

            # ExitStack runs callbacks in reverse, so the site rule goes first.
            if second_project is not None:
                cleanup.callback(retire, "Project", second_project)
            if second_user is not None:
                cleanup.callback(retire, "HumanUser", second_user)
            cleanup.callback(retire, "HumanUser", user)
            cleanup.callback(retire, "Project", project)
            if site_rules:
                cleanup.callback(retire_site_calendar_rules, setup, site_rules)


# Dotted path filters and returned fields, as (label, value) pairs per leaf kind.
DOTTED_LINK_RELATIONS = (
    "is_none", "is_not_none", "is", "is_not", "in", "not_in", "type_is", "type_is_not",
    "type_is_other", "type_is_not_other", "name_is", "name_contains", "name_not_contains",
)
DOTTED_TEXT_RELATIONS = (
    ("contains", "alpha"), ("not_contains", "alpha"), ("is", None), ("is_not", None),
    ("is", "Alpha asset"), ("is_not", "Alpha asset"), ("starts_with", "Beta"),
    ("in", ["Beta asset"]), ("not_in", ["Beta asset"]),
)


# Task fields recorded around an "Hours in a Work Day" preference change.
HOURS_TASK_FIELDS = [
    "start_date", "due_date", "duration", "milestone", "splits", "split_durations", "inventory_date",
]


def web_ssl_context(client: Shotgun) -> ssl.SSLContext | None:
    """Return an SSL context using the client's configured CA bundle, if it has one."""
    ca_certs = getattr(client, "_Shotgun__ca_certs", None) or getattr(client, "_ca_certs", None)
    return ssl.create_default_context(cafile=ca_certs) if ca_certs else None


def site_preference(client: Shotgun, name: str) -> Any:
    """Read one site preference's value through the web preferences page."""
    request = Request(
        client.base_url.rstrip("/") + "/preferences/get_prefs",
        headers={"Cookie": f"_session_id={client.get_session_token()}"},
    )
    with urlopen(request, context=web_ssl_context(client)) as response:
        return json.load(response)["prefs"][name]["value"]


def same_preference_value(saved: Any, wanted: Any) -> bool:
    """Compare preference values that the page may return as numbers or strings."""
    try:
        return float(saved) == float(wanted)
    except (TypeError, ValueError):
        return str(saved) == str(wanted)


def set_site_preference(client: Shotgun, name: str, value: Any, timeout: float = 600.0) -> None:
    """Save one site preference through the web preferences page and wait until it reads back.

    The page may finish a large change in the background, so this polls until
    the saved value appears and raises ``RuntimeError`` if it never does.
    """
    request = Request(
        client.base_url.rstrip("/") + "/preferences/update_prefs",
        data=urlencode({"pref_type": "site", name: str(value)}).encode("utf-8"),
        headers={"Cookie": f"_session_id={client.get_session_token()}"}, method="POST",
    )
    with urlopen(request, context=web_ssl_context(client)) as response:
        response.read()
    deadline = perf_counter() + timeout
    while not same_preference_value(site_preference(client, name), value):
        if perf_counter() > deadline:
            raise RuntimeError(f"Site preference {name} did not change to {value}")
        sleep(2)


def capture_hours_per_day_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture how changing "Hours in a Work Day" affects existing and new Tasks.

    This changes the site-wide ``hours_per_day`` preference, which Shotgun may
    apply to every Task on the site, so it always restores the original value
    afterwards, even when a step fails, and raises if the restore does not
    read back. Tasks of each schedule shape, including a split Task, a
    milestone, and a dependency, are recorded before the change, after it,
    when created or edited under the new hours, and after the restore.
    """
    recorder = NoteMutationRecorder(client)
    original = site_preference(client, "hours_per_day")
    changed = 8 if float(original) != 8 else 10
    recorder.steps.append({"label": "hours", "outcome": "result", "result": {
        "original": original, "changed": changed,
    }})
    project = recorder.create("Project", {"name": f"fake-sg hours capture {uuid4().hex}"})
    tasks: list[dict[str, Any]] = []

    def task(name: str, **data: Any) -> dict[str, Any]:
        """Create one disposable Task and include it in every recorded state."""
        created = recorder.create("Task", {"project": project, "content": name, **data})
        tasks.append(created)
        return created

    def state(label: str) -> list[dict[str, Any]]:
        """Record every Task's schedule after waiting for background updates to settle."""
        def read() -> list[dict[str, Any]]:
            """Read the schedule fields of every capture Task."""
            return [client.find_one("Task", [["id", "is", item["id"]]], HOURS_TASK_FIELDS) for item in tasks]
        deadline = perf_counter() + 600
        previous = read()
        while True:
            sleep(3)
            current = read()
            if current == previous:
                break
            if perf_counter() > deadline:
                raise RuntimeError(f"Task schedules were still changing at {label}")
            previous = current
        return recorder.run(label, lambda: current)

    restored = False
    try:
        edited = task("start and duration", start_date="2035-05-07", duration=960)
        task("start and due", start_date="2035-05-07", due_date="2035-05-10")
        task("due and duration", due_date="2035-05-11", duration=1440)
        task("duration only", duration=960)
        task("partial day", start_date="2035-05-07", duration=600)
        task("milestone", milestone=True, start_date="2035-05-09")
        task("split", splits=[{"start": "2035-05-07", "end": "2035-05-08"}, {"start": "2035-05-10", "end": "2035-05-11"}])
        upstream = task("upstream", start_date="2035-05-07", duration=960)
        task("downstream", duration=960, upstream_tasks=[upstream])
        state("before_change")
        set_site_preference(client, "hours_per_day", changed)
        state("after_change")
        task("created after change", start_date="2035-05-07", duration=960)
        task("partial day after change", start_date="2035-05-07", duration=600)
        task("long partial after change", start_date="2035-05-07", duration=1200)
        task("start and due after change", start_date="2035-05-07", due_date="2035-05-08")
        recorder.run("update_after_change", lambda: client.update("Task", edited["id"], {"duration": 1440}))
        recorder.run("shorten_after_change", lambda: client.update("Task", edited["id"], {"duration": 600}))
        recorder.run("move_after_change", lambda: client.update("Task", upstream["id"], {"start_date": "2035-05-08"}))
        state("edited_after_change")
        set_site_preference(client, "hours_per_day", original)
        restored = True
        state("after_restore")
    finally:
        try:
            if not restored or not same_preference_value(site_preference(client, "hours_per_day"), original):
                set_site_preference(client, "hours_per_day", original)
        finally:
            client.delete("Project", project["id"])
    if not same_preference_value(site_preference(client, "hours_per_day"), original):
        raise RuntimeError("hours_per_day was not restored; set it back by hand")
    check_public_data(recorder.steps, private_values)
    return recorder.steps


SCHEDULE_RULE_FIELDS = [
    "start_date", "due_date", "duration", "milestone", "pinned", "dependency_violation", "inventory_date",
    "splits", "split_durations", "upstream_tasks", "downstream_tasks", "task_assignees",
]


def march(day: int) -> str:
    """Return a date in March 2030, whose fourth day is a Monday.

    Days after the 31st continue into April and later months.
    """
    return (date(2030, 3, 1) + timedelta(days=day - 1)).isoformat()


def schedule_segments(*days: tuple[int, int]) -> list[dict[str, str]]:
    """Return split segments from pairs of March 2030 days."""
    return [{"start": march(start), "end": march(end)} for start, end in days]


def schedule_rule_scenarios() -> dict[str, list[tuple[Any, ...]]]:
    """List the scheduling scenarios that :func:`capture_task_schedule_rules` runs.

    A step is a tuple. ``task`` creates a named Task, ``link`` makes the first
    Task depend on the second and names the dependency ``first<second``, ``set``
    updates a record, ``rule`` changes the Project's calendar or, with a
    ``user``, a person's, ``closed`` takes one weekday away from the Project,
    ``idle`` takes all of a person's working days away, ``prefer`` changes a
    site preference until the scenario ends, and ``delete`` and ``revive`` do
    what they say. Never link or split the
    Tasks of an ``idle`` person: the source server then searches forever.
    Texts starting with ``@`` stand for links to named records, and ``@u``,
    ``@v``, and ``@p`` for the two people and the Project. Scenarios whose name
    starts with ``events`` also record the events each step logs.
    """
    first = {"start_date": march(4), "due_date": march(5)}
    two_days = {"duration": 960}
    split = {"splits": schedule_segments((4, 5), (7, 8))}
    chain = [("task", "a", first), ("task", "b", two_days), ("link", "b", "a", {})]
    away = [("rule", march(day), False, {"user": "@u"}) for day in (5, 6)]
    measure = ("prefer", "field_to_recalculate_on_task_schedule_changes", "duration")
    own_days = [("rule", march(5), False, {"user": "@u"}), ("rule", march(6), False, {"user": "@v"})]
    three_days = {"start_date": march(4), "due_date": march(6)}
    scenarios: dict[str, list[tuple[Any, ...]]] = {
        # The order a request lists its fields in, and values that clear them.
        "null duration after start": [("task", "a", {"start_date": march(4), "duration": None})],
        "null duration before start": [("task", "a", {"duration": None, "start_date": march(4)})],
        "empty date": [("task", "a", first), ("set", "a", {"due_date": ""}), ("set", "a", {"start_date": ""})],
        "own dates of a dependent task": [
            *chain, ("set", "b", {"duration": 1440}), ("set", "b", {"due_date": march(13)}),
            ("set", "b", {"start_date": march(6)}), ("set", "b", {"start_date": march(7)}),
            ("set", "b", {"start_date": None}), ("set", "b", {"pinned": False}),
        ],
        "pin and links in request order": [
            *chain, ("task", "c", {"start_date": march(11), "duration": 480}),
            ("set", "b", {"upstream_tasks": ["@c"], "pinned": True}), ("set", "b", {"pinned": False, "upstream_tasks": ["@a"]}),
            ("set", "b", {"start_date": march(12), "pinned": False}), ("set", "b", {"upstream_tasks": []}),
        ],
        "create with links": [
            ("task", "a", first), ("task", "b", {"upstream_tasks": ["@a"], **two_days}),
            ("task", "c", {"pinned": True, "upstream_tasks": ["@b"], "start_date": march(4), "duration": 480}),
            ("task", "d", {"downstream_tasks": ["@a"], "start_date": march(4), "duration": 480}),
        ],
        # Splits: how they are checked, resized, cleared, and measured.
        "split checks": [
            ("task", "a", first),
            *[("set", "a", {"splits": splits}) for splits in (
                schedule_segments((4, 5), (5, 6)), schedule_segments((4, 5), (6, 7)), schedule_segments((6, 4), (8, 8)),
                schedule_segments((7, 8), (4, 5)), [{}, {}], [{"start": march(4)}, {"start": march(7)}], ["x", "y"], [1, 2],
                [None, None], [[], []], [{"start": 5, "end": 6}, *schedule_segments((7, 8))],
                [{"start": "nope", "end": march(5)}, *schedule_segments((7, 8))],
                [{"start": "2030-3-4", "end": f"{march(5)}T10:00:00Z"}, *schedule_segments((7, 8))],
                schedule_segments((4, 5)), schedule_segments((2, 3), (6, 7)),
            )],
        ],
        "split longer and shorter": [
            ("task", "a", split), ("set", "a", {"duration": 2400}), ("set", "a", {"duration": 1440}), ("set", "a", {"duration": 700}),
            ("set", "a", split), ("set", "a", {"duration": None}), ("set", "a", {"duration": 0}),
        ],
        "split dates": [
            ("task", "a", split), ("set", "a", {"start_date": march(9)}), ("set", "a", {"due_date": march(20)}),
            ("set", "a", {"due_date": march(13)}), ("set", "a", {"due_date": march(4)}),
            ("set", "a", split), ("set", "a", {"start_date": march(5), "due_date": march(15), "duration": 1440}),
            ("set", "a", {"due_date": march(18), "duration": 480}), ("set", "a", {"splits": None}),
        ],
        "split and milestone": [
            ("task", "a", split), ("set", "a", {"milestone": True}), ("set", "a", split), ("set", "a", {"splits": []}),
            ("task", "b", {"splits": [], "milestone": False}),
        ],
        "split measured in the current calendar": [
            ("task", "a", {**split, "task_assignees": ["@u"]}), ("rule", march(7), False, {"user": "@u"}),
            ("rule", march(12), False, {"user": "@u"}), ("set", "a", {"start_date": march(5)}),
            ("set", "a", {"duration": 2400}), ("set", "a", {"splits": None}),
        ],
        "assignee change that breaks a split": [
            ("rule", march(9), True, {"user": "@u"}), ("rule", march(7), False, {"user": "@v"}),
            ("task", "a", {"splits": schedule_segments((8, 8), (10, 11))}), ("set", "a", {"task_assignees": ["@u"]}),
            ("set", "a", {"task_assignees": ["@v"]}), ("set", "a", {"task_assignees": []}), ("delete", "a"),
        ],
        # Working days that never come.
        "no working day within reach": [
            ("idle", "u"), ("task", "a", {"start_date": march(4), "duration": 960, "task_assignees": ["@u"]}),
            ("set", "a", {"duration": 480}), ("set", "a", {"start_date": march(6)}), ("set", "a", {"due_date": march(15)}),
            ("set", "a", {"duration": 1440}), ("set", "a", {"task_assignees": []}),
        ],
        # Dependencies: which changes reach the Tasks that follow.
        "offset from a weekend": [
            ("task", "a", {"start_date": march(9), "due_date": march(10)}), ("task", "b", two_days), ("link", "b", "a", {"offset_days": 1}),
            ("set", "b<a", {"offset_days": -2}), ("set", "b<a", {"dependency_type": "start-to-start", "offset_days": 1}),
            ("set", "b<a", {"dependency_type": "finish-to-finish"}), ("set", "b<a", {"dependency_type": "start-to-finish-next-day"}),
        ],
        "upstream without dates": [
            ("task", "a", {"duration": 960}), ("task", "b", {"start_date": march(4), "duration": 480}), ("link", "b", "a", {}),
            ("set", "a", {"due_date": march(7), "duration": None}), ("set", "a", {"start_date": march(6)}),
            ("set", "a", {"start_date": None, "due_date": None}),
        ],
        "several upstream tasks": [
            ("task", "a", first), ("task", "c", {"start_date": march(7), "due_date": march(8)}), ("task", "b", two_days),
            ("link", "b", "a", {"dependency_type": "start-to-start"}), ("link", "b", "c", {"dependency_type": "finish-to-finish"}),
            ("set", "a", {"start_date": march(12)}), ("set", "b", {"start_date": march(5)}), ("set", "c", {"due_date": march(20)}),
            ("set", "b", {"pinned": False}), ("delete", "b<a"), ("revive", "b<a"),
        ],
        "violations": [
            *chain, ("set", "b", {"start_date": march(5)}), ("set", "a", {"due_date": march(4)}), ("set", "a", {"due_date": march(12)}),
            ("set", "b", {"start_date": march(18)}), ("set", "b", {"upstream_tasks": []}),
        ],
        "split follower": [
            *chain, ("set", "b", {"splits": schedule_segments((6, 6), (8, 11))}), ("set", "a", {"due_date": march(6)}),
            ("rule", march(8), False, {"project": "@p"}), ("set", "a", {"due_date": march(8)}), ("set", "b", {"splits": None}),
        ],
        "split follower in the way": [
            ("rule", march(9), True, {"project": "@p"}), *chain, ("set", "b", {"splits": schedule_segments((8, 8), (10, 11))}),
            ("set", "a", {"due_date": march(6)}), ("set", "b<a", {"offset_days": 1}), ("set", "a", {"due_date": march(14)}),
        ],
        "milestones in a chain": [
            *chain, ("set", "a", {"milestone": True}), ("set", "a", {"start_date": march(13)}), ("set", "b", {"milestone": True}),
            ("set", "a", {"milestone": False, "duration": 1440}), ("set", "b", {"milestone": False}),
        ],
        "loops and repeats": [
            *chain, ("task", "c", {}), ("link", "c", "b", {}), ("link", "a", "c", {}), ("link", "b", "a", {}),
            ("set", "c<b", {"dependent_task": "@c"}), ("link", "c", "a", {}), ("set", "c<a", {"dependent_task": "@b"}),
        ],
        # Calendars.
        "recalculate due date": [
            *chain, ("rule", march(5), False, {"project": "@p"}), ("rule", march(9), True, {"project": "@p"}),
            ("rule", march(5), True, {"project": "@p"}),
        ],
        "recalculate duration": [
            ("task", "a", {"start_date": march(4), "due_date": march(12)}), ("task", "s", split),
            ("rule", march(5), False, {"project": "@p", "recalculate_field": "duration"}),
            ("rule", march(9), True, {"project": "@p", "recalculate_field": "duration"}),
        ],
        "calendar and tasks without both dates": [
            ("task", "a", {"start_date": march(4)}), ("task", "b", {"due_date": march(5)}), ("task", "c", {"start_date": march(5), "milestone": True}),
            ("rule", march(5), False, {"project": "@p"}),
        ],
        "assignees with calendars": [
            *away, ("task", "a", {"start_date": march(4), "duration": 1440}), ("task", "b", two_days), ("link", "b", "a", {}),
            ("set", "a", {"task_assignees": ["@u"]}), ("set", "a", {"task_assignees": ["@u", "@v"]}), ("set", "a", {"task_assignees": []}),
            ("set", "a", {"task_assignees": ["@u"], "due_date": march(8)}), ("delete", "a"), ("revive", "a"),
        ],
        "assignees edited while deleted": [
            ("task", "a", {**first, "task_assignees": ["@u", "@v"]}), ("delete", "a"), ("set", "a", {"task_assignees": ["@v", "@u"]}),
            ("set", "a", {"start_date": march(6)}), ("revive", "a"), ("set", "a", {"task_assignees": ["@u"]}),
        ],
        # The site can keep dates instead, and measure durations again, when a calendar changes.
        "measured by default": [
            measure, ("task", "a", three_days), ("task", "s", split), ("closed", 2), ("delete", "closed"), ("revive", "closed"),
            ("rule", march(6), False, {"project": "@p"}), ("rule", march(6), True, {"project": "@p", "recalculate_field": "due_date"}),
        ],
        "measured for a deleted person": [
            measure, *own_days, ("task", "a", {**three_days, "task_assignees": ["@u"]}),
            ("task", "s", {**split, "task_assignees": ["@u", "@v"]}), ("delete", "u"), ("revive", "u"),
        ],
        "segments without working days allowed": [
            ("prefer", "enable_task_splits_with_zero_duration", "yes"), ("task", "a", {"splits": schedule_segments((4, 5), (9, 10))}),
            ("set", "a", {"duration": 960}), ("set", "a", {"splits": schedule_segments((2, 3), (5, 5), (9, 10))}),
            ("set", "a", {"duration": 480}), ("set", "a", {"splits": schedule_segments((2, 3), (9, 10))}), ("set", "a", {"start_date": march(6)}),
            ("set", "a", {"duration": 0}),
        ],
        # The events each step logs, in order.
        "events of measured assignees": [
            measure, *own_days, ("task", "a", three_days), ("task", "b", two_days), ("link", "b", "a", {}), ("task", "s", split),
            ("task", "m", {"start_date": march(5), "milestone": True}),
            *[("set", name, {"task_assignees": people}) for people in (["@u"], ["@v"], []) for name in ("a", "s", "m")],
        ],
        "events of a deleted person": [
            *own_days, ("task", "a", {**three_days, "task_assignees": ["@u"]}), ("task", "b", two_days), ("link", "b", "a", {}),
            ("task", "s", {**split, "task_assignees": ["@u"]}), ("delete", "u"), ("revive", "u"),
        ],
        "events of a date that comes back": [
            *own_days, ("task", "a", {"start_date": march(4), "duration": 480}),
            ("task", "b", {"duration": 1440, "task_assignees": ["@u"]}), ("link", "b", "a", {}), ("set", "b", {"task_assignees": ["@v"]}),
        ],
        "events of dates in a chain": [
            *chain, ("set", "a", {"sg_description": "moved", "due_date": march(7), "content": "a2"}), ("set", "b", {"start_date": march(8)}),
            ("set", "b", {"pinned": False}),
        ],
        "events of links": [
            *chain, ("task", "c", {"start_date": march(11), "duration": 480}), ("set", "b", {"upstream_tasks": ["@c"], "sg_description": "b"}),
            ("set", "a", {"downstream_tasks": ["@b", "@c"]}), ("set", "b", {"upstream_tasks": []}),
        ],
        "events of a dependency": [
            *chain, ("set", "b<a", {"dependency_type": "start-to-start", "offset_days": 2}), ("delete", "b<a"), ("revive", "b<a"),
        ],
        "events of splits": [
            ("task", "a", split), ("set", "a", {"start_date": march(6)}), ("set", "a", {"duration": 960}), ("set", "a", {"splits": None}),
            ("rule", march(7), False, {"project": "@p"}),
        ],
        "events of a calendar": [
            ("task", "a", {"start_date": march(4), "due_date": march(6)}), ("task", "s", split), ("rule", march(5), False, {"project": "@p"}),
            ("rule", march(5), True, {"project": "@p", "recalculate_field": "duration"}),
        ],
        "events of assignees": [
            ("rule", march(5), False, {"user": "@u"}), *chain, ("set", "a", {"task_assignees": ["@u"], "sg_description": "x"}),
            ("delete", "a"), ("revive", "a"),
        ],
        "events of a new task with links": [
            ("task", "a", first), ("task", "b", {"upstream_tasks": ["@a"], "task_assignees": ["@u"], **two_days}),
        ],
    }
    # Measuring repairs the first segment or gap that lost its working days, and refuses a second one.
    for shape in (
        ((5, 5), (8, 11)), ((4, 4), (6, 6)), ((5, 5), (12, 12)), ((5, 5), (7, 7), (11, 13)), ((7, 7), (11, 11), (13, 13)),
        ((5, 5), (7, 7), (12, 12)), ((4, 4), (6, 6), (11, 11), (13, 13)),
    ):
        scenarios[f"events of segments {' '.join(f'{start}-{end}' for start, end in shape)}"] = [
            measure, ("task", "a", {"splits": schedule_segments(*shape)}), ("closed", 2),
        ]
    # Every dependency type, each with an edit that does and one that doesn't move the follower.
    for kind in ("finish-to-start-next-day", "start-to-start", "finish-to-finish", "start-to-finish-next-day"):
        scenarios[f"type {kind}"] = [
            ("task", "a", {"start_date": march(5), "due_date": march(8)}), ("task", "b", {"start_date": march(4), "duration": 700}),
            ("link", "b", "a", {"dependency_type": kind}), ("set", "a", {"start_date": march(6)}), ("set", "a", {"duration": 480}),
            ("set", "a", {"due_date": march(10)}), ("set", "b<a", {"offset_days": 3}), ("set", "b<a", {"offset_days": None}),
            ("set", "b", {"duration": 0}), ("set", "a", {"milestone": True}),
        ]
    return scenarios


def capture_task_schedule_rules(client: Shotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture detailed Task scheduling rules as named scenarios.

    :func:`schedule_rule_scenarios` lists the steps. Each recorded step has the
    write's result or fault, the schedule of every Task the scenario made, and,
    for the ``events`` scenarios, the Task and TaskDependency events it logged.
    Records are written with their scenario names instead of IDs. Everything
    happens in a disposable Project with two disposable people, and only their
    calendars change, so no other Task on the site can move. A few scenarios
    change one of the site's scheduling preferences, which always gets its
    original value back; the caller has to be an administrator for that.
    """
    steps: list[dict[str, Any]] = CaptureCases()
    tag = uuid4().hex
    people = [client.create("HumanUser", {
        "login": f"fake_sg_schedule_{tag}_{name}", "firstname": "Schedule", "lastname": f"{tag} {name}", "sg_status_list": "dis",
    }) for name in ("u", "v")]
    projects: list[dict[str, Any]] = []

    def run(name: str, scenario: list[tuple[Any, ...]]) -> None:
        """Run one scenario in its own Project and record its steps."""
        project = client.create("Project", {"name": f"fake-sg schedule capture {uuid4().hex}"})
        projects.append(project)
        records = {"p": project, "u": people[0], "v": people[1]}
        preferences: dict[str, Any] = {}

        def resolve(value: Any) -> Any:
            """Replace ``@name`` texts with links."""
            if isinstance(value, dict):
                return {key: resolve(item) for key, item in value.items()}
            if isinstance(value, list):
                return [resolve(item) for item in value]
            return entity_link(records[value[1:]]) if isinstance(value, str) and value.startswith("@") else value

        def show(value: Any) -> Any:
            """Replace links and the IDs in faults with scenario names."""
            names = {(record["type"], record["id"]): f"@{key}" for key, record in records.items()}
            if isinstance(value, dict):
                if "type" in value and "id" in value:
                    return names.get((value["type"], value["id"]), value["type"])
                return {key: show(item) for key, item in value.items()}
            if isinstance(value, list):
                return [show(item) for item in value]
            if isinstance(value, str):
                value = re.sub(r"[0-9a-f]{32}", "<uuid>", value)
                value = re.sub(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d UTC", "<time>", value)
                return re.sub(r'(Task: |id=|"id" => )(\d+)', lambda match: match[1] + next(
                    (key for (_, number), key in names.items() if str(number) == match[2]), "<id>",
                ), value)
            return value

        def perform(kind: str, *details: Any) -> Any:
            """Do one step and return what the server answered, without its ID."""
            if kind == "task":
                records[details[0]] = client.create("Task", {"project": project, "content": details[0], **resolve(details[1])})
                return None
            if kind == "link":
                task, upstream, data = details
                records[f"{task}<{upstream}"] = client.create("TaskDependency", {
                    "task": entity_link(records[task]), "dependent_task": entity_link(records[upstream]), **data,
                })
                return None
            if kind == "rule":
                return client.work_schedule_update(details[0], details[1], "synthetic", **resolve(details[2]))
            if kind == "prefer":
                preferences.setdefault(details[0], site_preference(client, details[0]))
                set_site_preference(client, details[0], details[1])
                return None
            if kind == "closed":
                records["closed"] = client.create("WorkDayRule", {
                    "project": entity_link(project), "day_of_week": details[0], "working": False, "precedence": 1,
                })
                return None
            if kind == "idle":
                for weekday in range(7):
                    client.create("WorkDayRule", {
                        "user": entity_link(records[details[0]]), "day_of_week": weekday, "working": False, "precedence": 1,
                    })
                return None
            record = records[details[0]]
            if kind == "set":
                result = client.update(record["type"], record["id"], resolve(details[1]))
                return [[key, value] for key, value in result.items() if key not in ("id", "type")]
            return getattr(client, kind)(record["type"], record["id"])

        try:
            for number, (kind, *details) in enumerate(scenario):
                step: dict[str, Any] = {"label": f"{name} {number}: {kind} {details[0]}"}
                marker = newest_event_id(client) if name.startswith("events") else None
                try:
                    step |= {"outcome": "result", "result": show(perform(kind, *details))}
                except AuthenticationFault:
                    raise
                except Fault as error:
                    step |= {"outcome": "error", "message": show(str(error))}
                tasks = {key: record["id"] for key, record in records.items() if record["type"] == "Task"}
                rows = {row["id"]: row for row in client.find("Task", [["id", "in", list(tasks.values())]], SCHEDULE_RULE_FIELDS)} if tasks else {}
                step["tasks"] = {
                    key: {field: show(rows[task][field]) for field in SCHEDULE_RULE_FIELDS} if task in rows else None
                    for key, task in tasks.items()
                }
                if marker is not None:
                    events = client.find(
                        "EventLogEntry", [["id", "greater_than", marker], {"filter_operator": "any", "filters": [
                            ["project", "is", entity_link(project)],
                            ["entity", "in", [entity_link(record) for key, record in records.items() if key not in ("u", "v")]],
                        ]}],
                        ["event_type", "attribute_name", "entity", "project", "meta"], order=[{"field_name": "id", "direction": "asc"}],
                    )
                    step["events"] = [[
                        event["event_type"], show(event["entity"]), show(event["project"]), event["attribute_name"],
                        show((event["meta"] or {}).get("old_value")), show((event["meta"] or {}).get("new_value")),
                        show((event["meta"] or {}).get("added")), show((event["meta"] or {}).get("removed")),
                    ] for event in events if not str(event["attribute_name"]).startswith("sg_fake_sg")]
                steps.append(step)
        finally:
            for preference, value in preferences.items():
                set_site_preference(client, preference, value)
        # Later scenarios reuse the people, so their calendars go back to normal.
        for link in records.values():
            if link["type"] == "TaskDependency" and client.find_one("TaskDependency", [["id", "is", link["id"]]]):
                client.delete("TaskDependency", link["id"])
        for record in records.values():
            if record["type"] == "Task" and client.find_one("Task", [["id", "is", record["id"]]]):
                client.update("Task", record["id"], {"splits": None})
                client.delete("Task", record["id"])
        for rule in client.find("WorkDayRule", [["user", "in", [entity_link(person) for person in people]]]):
            client.delete("WorkDayRule", rule["id"])

    try:
        for name, scenario in schedule_rule_scenarios().items():
            run(name, scenario)
        check_public_data(steps, private_values)
        return steps
    finally:
        for record in [*projects, *people]:
            try:
                client.delete(record["type"], record["id"])
            except Fault:
                pass


TASK_TEMPLATE_CUSTOM_FIELDS: dict[str, dict[str, Any] | None] = {
    "number": None, "float": None, "date": None, "date_time": None,
    "checkbox": {"default_value": False}, "text": None,
    "list": {"valid_values": ["one", "two"]},
    "status_list": {"valid_values": ["wtg", "ip", "fin"]},
    "entity": {"valid_types": ["Asset"]}, "multi_entity": {"valid_types": ["Asset"]},
    "percent": None, "duration": None, "timecode": None,
}

TASK_TEMPLATE_TASK_FIELDS = [
    "content", "sg_status_list", "step", "duration", "est_in_mins", "start_date", "due_date",
    "milestone", "splits", "pinned", "implicit", "color", "sg_description", "sg_sort_order",
    "proposed_start_date", "task_assignees", "task_reviewers", "addressings_cc", "tags", "notes",
    "project", "entity", "template_task", "task_template", "inventory_date",
    *(f"sg_fake_sg_tt_{kind}" for kind in TASK_TEMPLATE_CUSTOM_FIELDS),
]


def ensure_task_template_fields(client: Shotgun) -> None:
    """Create the synthetic custom Task fields the TaskTemplate capture copies, once per site."""
    schema = client.schema_field_read("Task")
    for kind, properties in TASK_TEMPLATE_CUSTOM_FIELDS.items():
        name = f"sg_fake_sg_tt_{kind}"
        if name not in schema:
            created = client.schema_field_create("Task", kind, f"Fake SG tt {kind}", properties)
            if created != name:
                raise ValueError(f"Unexpected synthetic field name: {created}")
        elif schema[name]["data_type"]["value"] != kind:
            raise ValueError(f"Existing synthetic field {name} has the wrong data type")


def capture_task_template_mutations(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture how applying a TaskTemplate to an entity creates and updates its Tasks.

    Setting an entity's ``task_template`` to a new template, on create or
    update, copies the template's active Tasks onto the entity and links their
    copies with the template's dependencies; setting it again after a change
    re-applies the template to the Tasks it created. The capture records the
    copied fields (standard, custom, schedule, link, note, and thumbnail), the
    reapply rules for every kind of value, switching templates, applying over
    manual Tasks, batch writes, faults, and the event log of one application.

    Shotgun reads template Tasks in an unspecified order, so copies whose
    templates have dependencies can be created in any order; Tasks are listed
    by their template Task and then by ID so the steps replay deterministically.
    Disposable Groups stand in for people, so no user accounts are created.
    """
    recorder = NoteMutationRecorder(client)
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions: list[dict[str, Any]] = []
    ensure_task_template_fields(setup)
    owned: list[dict[str, Any]] = []

    def create_setup(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a setup record (through JSON-RPC for a REST capture) and record its replay action."""
        return recorder.create_setup(setup, setup_actions, entity_type, data, link_only=False)

    def run(label: str, action: Callable[[], Any], **kwargs: Any) -> Any:
        """Record a step with the setup records created since the previous step."""
        result = recorder.run(label, action, **kwargs)
        if setup_actions and trace:
            recorder.steps[-1]["setup"] = trace.normalize(setup_actions)
            setup_actions.clear()
        return result

    def make(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a disposable setup record and retire it after the capture."""
        created = create_setup(entity_type, data)
        owned.append(created)
        return created

    def template(name: str, entity_type: str | None = "Shot", **data: Any) -> dict[str, Any]:
        """Create a disposable TaskTemplate."""
        fields = {"code": f"fake-sg tt {name} {uuid4().hex}", **data}
        if entity_type:
            fields["entity_type"] = entity_type
        return make("TaskTemplate", fields)

    def template_task(owner: dict[str, Any], content: str, **data: Any) -> dict[str, Any]:
        """Create one Task in a template."""
        return create_setup("Task", {"task_template": owner, "content": content, **data})

    def token_order(value: Any) -> int:
        """Sort remembered records by their placeholder number."""
        if not isinstance(value, dict):
            return -1
        token = recorder.tokens.get((value["type"], value["id"]))
        return int(token.split("#")[1][:-1]) if token else value["id"]

    def tasks_of(entity: dict[str, Any], fields: list[str] | None = None) -> list[dict[str, Any]]:
        """Read an entity's Tasks ordered by template Task, remembering new ones."""
        rows = client.find("Task", [["entity", "is", entity]], fields or TASK_TEMPLATE_TASK_FIELDS)
        rows.sort(key=lambda row: (
            row.get("template_task") is None,
            token_order(row.get("template_task")),
            row["id"],
        ))
        recorder.remember(rows)
        return rows

    def upload(task: dict[str, Any], image: Path) -> bool:
        """Upload a thumbnail to a Task and report whether an Attachment was made."""
        return type(client.upload_thumbnail("Task", task["id"], str(image))) is int

    def image_of(task: dict[str, Any]) -> str | None:
        """Identify the stored thumbnail a Task shows without its signed URL query."""
        row = client.find_one("Task", [["id", "is", task["id"]]], ["image"])
        return row["image"].split("?")[0] if row and row["image"] else None

    def dependencies_of(entity: dict[str, Any]) -> list[dict[str, Any]]:
        """Read the dependencies between an entity's Tasks in placeholder order."""
        tasks_of(entity, ["content"])
        rows = client.find(
            "TaskDependency", [["task.Task.entity", "is", entity]],
            ["task", "dependent_task", "dependency_type", "offset_days"],
        )
        rows.sort(key=lambda row: (token_order(row["task"]), token_order(row["dependent_task"])))
        recorder.remember(rows)
        return rows

    def last_event_id(label: str) -> int:
        """Record and return the newest EventLogEntry ID so later events can be read on their own."""
        def newest() -> dict[str, Any] | None:
            """Read and remember the newest EventLogEntry."""
            found = client.find_one("EventLogEntry", [], ["id"], order=[{"field_name": "id", "direction": "desc"}])
            recorder.remember(found)
            return found

        row = run(label, newest)
        return row["id"] if row else 0

    def link_summary(value: Any) -> Any:
        """Keep only the type, ID, and name of logged link values."""
        if isinstance(value, dict) and "type" in value and "id" in value:
            return {key: value[key] for key in ("type", "id", "name") if key in value}
        if isinstance(value, list):
            return [link_summary(item) for item in value]
        return value

    def events_since(marker: int) -> list[dict[str, Any]]:
        """Read the Shot, Task, and TaskDependency events logged after a marker, by record.

        Events are grouped into runs of consecutive events for one record, with
        reverse-link events kept in the run of the write that caused them. Only
        the order of runs is kept: the order of fields within one record's
        create is not part of template behavior.
        """
        rows = client.find(
            "EventLogEntry", [["id", "greater_than", marker]],
            ["event_type", "attribute_name", "entity", "meta"],
            order=[{"field_name": "id", "direction": "asc"}],
        )
        events = []
        for row in rows:
            meta = row["meta"] or {}
            if meta.get("entity_type") not in ("Shot", "Task", "TaskDependency", "Note"):
                continue
            summary = {"event_type": row["event_type"], "attribute_name": row["attribute_name"], "entity": row["entity"]}
            for key in ("in_create", "old_value", "new_value", "added", "removed", "actual_attribute_changed"):
                if key in meta:
                    summary[key] = link_summary(meta[key])
            # Shotgun logs every empty status-list field when any Task is created;
            # that is ordinary create logging, not part of applying a template.
            if summary.get("in_create") and "new_value" in summary and summary["new_value"] is None \
                    and summary.get("old_value") is None:
                continue
            if "actual_attribute_changed" in meta and events:
                events[-1]["events"].append(summary)
            elif events and events[-1]["entity"] == row["entity"]:
                events[-1]["events"].append(summary)
            else:
                events.append({"entity": row["entity"], "events": [summary]})
        for group in events:
            group["events"].sort(key=lambda event: (event["event_type"], event["attribute_name"] or ""))
        return events

    project = create_setup("Project", {"name": f"fake-sg task template capture {uuid4().hex}"})
    try:
        groups = [make("Group", {"code": f"fake-sg tt group {letter} {uuid4().hex}"}) for letter in "abc"]
        tags = [make("Tag", {"name": f"fake-sg-tt-tag-{letter}-{uuid4().hex}"}) for letter in "ab"]
        steps = [make("Step", {"code": f"fake-sg tt step {letter} {uuid4().hex}", "entity_type": "Shot"}) for letter in "ab"]
        asset = create_setup("Asset", {"project": project, "code": "linked asset"})
        other_project = make("Project", {"name": f"fake-sg task template other {uuid4().hex}"})

        # A template with every kind of copied value and dependencies.
        full = template("full")
        plain = template_task(full, "plain")
        valued = template_task(
            full, "valued", step=steps[0], duration=600, est_in_mins=120, sg_description="template text",
            sg_status_list="ip", pinned=True, implicit=True, color="255,0,0", sg_sort_order=5,
            proposed_start_date="2035-05-01",
        )
        linked = template_task(
            full, "linked", task_assignees=[groups[0]], task_reviewers=[groups[0]], addressings_cc=[groups[1]],
            tags=[tags[0]],
        )
        dated = template_task(full, "dated", start_date="2035-05-07", due_date="2035-05-09")
        milestone = template_task(full, "milestone", milestone=True, start_date="2035-06-01")
        template_task(full, "split", splits=[
            {"start": "2035-05-07", "end": "2035-05-08"}, {"start": "2035-05-10", "end": "2035-05-11"},
        ])
        custom = template_task(full, "custom", sg_status_list="fin", **{
            "sg_fake_sg_tt_number": 3, "sg_fake_sg_tt_float": 1.5, "sg_fake_sg_tt_date": "2035-01-02",
            "sg_fake_sg_tt_date_time": "2035-01-02T03:04:05Z", "sg_fake_sg_tt_checkbox": True,
            "sg_fake_sg_tt_text": "custom text", "sg_fake_sg_tt_list": "two", "sg_fake_sg_tt_status_list": "fin",
            "sg_fake_sg_tt_entity": asset, "sg_fake_sg_tt_multi_entity": [asset], "sg_fake_sg_tt_percent": 40,
            "sg_fake_sg_tt_duration": 120, "sg_fake_sg_tt_timecode": 1000,
        })
        shown = template_task(full, "thumbnail")
        retired = template_task(full, "retired template task")
        run("retire_template_task", lambda: client.delete("Task", retired["id"]))
        note = create_setup("Note", {"project": project, "subject": "template note", "content": "x", "tasks": [plain]})
        run("dependency_default", lambda: client.create(
            "TaskDependency", {"task": valued, "dependent_task": plain}, ["dependency_type", "offset_days"],
        ), creates=True)
        run("dependency_offset", lambda: client.create(
            "TaskDependency", {"task": milestone, "dependent_task": dated, "dependency_type": "start-to-start",
                               "offset_days": 2}, ["dependency_type", "offset_days"],
        ), creates=True)
        with TemporaryDirectory() as folder:
            image = Path(folder) / "red.png"
            image.write_bytes(solid_png((255, 0, 0)))
            run("upload_template_thumbnail", lambda: upload(shown, image))
            run("template_tasks", lambda: client.find(
                "Task", [["task_template", "is", full]], TASK_TEMPLATE_TASK_FIELDS,
                order=[{"field_name": "id", "direction": "asc"}],
            ))

            # Creating an entity with a template copies the template's active Tasks.
            shot = run("create_shot", lambda: client.create(
                "Shot", {"project": project, "code": "created", "task_template": full},
            ), creates=True)
            run("created_tasks", lambda: tasks_of(shot))
            run("created_dependencies", lambda: dependencies_of(shot))
            run("note_tasks", lambda: client.find_one("Note", [["id", "is", note["id"]]], ["tasks"]))
            copied = {row["content"]: row for row in tasks_of(shot, ["content"])}
            run("thumbnail_shared", lambda: image_of(copied["thumbnail"]) == image_of(shown))
            run("reupload_template_thumbnail", lambda: upload(shown, image))
            run("thumbnail_after_template_upload", lambda: (
                image_of(copied["thumbnail"]) == image_of(shown),
                image_of(copied["thumbnail"]) is not None,
            ))

            # Reapplying after clearing the link updates copies and adds missing Tasks.
            local = copied
            run("edit_local_tasks", lambda: client.batch([
                {"request_type": "update", "entity_type": "Task", "entity_id": local["plain"]["id"],
                 "data": {"content": "plain local", "sg_description": "local text", "duration": 2400}},
                {"request_type": "update", "entity_type": "Task", "entity_id": local["valued"]["id"],
                 "data": {"sg_status_list": "fin", "est_in_mins": 30, "sg_sort_order": 9, "start_date": "2035-07-02"}},
                {"request_type": "update", "entity_type": "Task", "entity_id": local["linked"]["id"],
                 "data": {"task_assignees": [groups[1]], "task_reviewers": [groups[2]], "addressings_cc": [],
                          "tags": [tags[1]]}},
                {"request_type": "update", "entity_type": "Task", "entity_id": local["custom"]["id"],
                 "data": {"sg_fake_sg_tt_status_list": "ip", "sg_fake_sg_tt_text": "local custom",
                          "sg_fake_sg_tt_number": 7}},
            ]))
            run("local_note", lambda: client.create(
                "Note", {"project": project, "subject": "local note", "content": "x", "tasks": [local["linked"]]},
                ["tasks"],
            ), creates=True)
            run("retire_local_copy", lambda: client.delete("Task", local["dated"]["id"]))
            run("edit_template_tasks", lambda: client.batch([
                {"request_type": "update", "entity_type": "Task", "entity_id": plain["id"],
                 "data": {"content": "plain renamed", "sg_description": "changed", "duration": 960,
                          "sg_status_list": "fin"}},
                {"request_type": "update", "entity_type": "Task", "entity_id": valued["id"],
                 "data": {"est_in_mins": 0, "sg_sort_order": 0, "sg_description": None, "pinned": False,
                          "implicit": False, "step": steps[1], "color": "0,255,0", "duration": 1440}},
                {"request_type": "update", "entity_type": "Task", "entity_id": linked["id"],
                 "data": {"task_assignees": [groups[0], groups[2]], "task_reviewers": [groups[0], groups[1]],
                          "addressings_cc": [groups[0]], "tags": []}},
                {"request_type": "update", "entity_type": "Task", "entity_id": milestone["id"],
                 "data": {"sg_status_list": "ip"}},
            ]))
            run("template_custom_edit", lambda: client.update("Task", custom["id"], {
                "sg_fake_sg_tt_status_list": "wtg", "sg_fake_sg_tt_text": "changed custom",
                "sg_fake_sg_tt_number": None, "sg_fake_sg_tt_checkbox": False,
            }))
            added = template_task(full, "added later", duration=480)
            run("dependency_added_later", lambda: client.create(
                "TaskDependency", {"task": added, "dependent_task": linked}, ["dependency_type"],
            ), creates=True)
            run("template_note", lambda: client.create(
                "Note", {"project": project, "subject": "later template note", "content": "x", "tasks": [linked]},
                ["tasks"],
            ), creates=True)
            run("update_same_template", lambda: client.update("Shot", shot["id"], {"task_template": full}))
            run("tasks_after_same_template", lambda: tasks_of(shot))
            run("clear_template", lambda: client.update("Shot", shot["id"], {"task_template": None}))
            run("tasks_after_clear", lambda: tasks_of(shot, ["content", "template_task"]))
            run("reapply_template", lambda: client.update("Shot", shot["id"], {"task_template": full}))
            run("reapplied_tasks", lambda: tasks_of(shot))
            run("reapplied_dependencies", lambda: dependencies_of(shot))
            run("reapplied_thumbnail", lambda: image_of(
                [row for row in tasks_of(shot, ["content"]) if row["content"] == "thumbnail"][0],
            ) == image_of(shown))
            run("reapplied_note_tasks", lambda: client.find(
                "Note", [["project", "is", project]], ["subject", "tasks"],
                order=[{"field_name": "id", "direction": "asc"}],
            ))

        # Dates and durations on reapply follow whether the copy has dates.
        schedule = template("schedule")
        undated = template_task(schedule, "undated", duration=480)
        both = template_task(schedule, "both", start_date="2035-05-07", due_date="2035-05-08")
        due_only = template_task(schedule, "due only", duration=480)
        scheduled = run("create_scheduled_shot", lambda: client.create(
            "Shot", {"project": project, "code": "scheduled", "task_template": schedule},
        ), creates=True)
        copies = {row["content"]: row for row in run("scheduled_copies", lambda: tasks_of(scheduled, ["content"]))}
        run("edit_scheduled_copies", lambda: client.batch([
            {"request_type": "update", "entity_type": "Task", "entity_id": copies["both"]["id"],
             "data": {"start_date": None, "due_date": None}},
            {"request_type": "update", "entity_type": "Task", "entity_id": copies["due only"]["id"],
             "data": {"due_date": "2035-08-01"}},
        ]))
        run("edit_scheduled_templates", lambda: client.batch([
            {"request_type": "update", "entity_type": "Task", "entity_id": undated["id"],
             "data": {"start_date": "2035-06-01", "due_date": "2035-06-05"}},
            {"request_type": "update", "entity_type": "Task", "entity_id": both["id"],
             "data": {"start_date": "2035-06-11", "due_date": "2035-06-12"}},
            {"request_type": "update", "entity_type": "Task", "entity_id": due_only["id"],
             "data": {"duration": 1440}},
        ]))
        run("scheduled_before_reapply", lambda: tasks_of(scheduled))
        run("clear_scheduled_template", lambda: client.update("Shot", scheduled["id"], {"task_template": None}))
        run("reapply_scheduled", lambda: client.update("Shot", scheduled["id"], {"task_template": schedule}))
        run("scheduled_after_reapply", lambda: tasks_of(scheduled))

        # Updating, switching, and applying over existing Tasks only adds Tasks.
        simple = template("simple")
        template_task(simple, "a", duration=480, task_assignees=[groups[0]])
        template_task(simple, "b", sg_description="b text")
        other = template("other")
        template_task(other, "a", duration=60)
        template_task(other, "z", duration=60)
        updated = create_setup("Shot", {"project": project, "code": "updated"})
        marker = last_event_id("update_apply_marker")
        run("update_apply", lambda: client.update(
            "Shot", updated["id"], {"task_template": simple, "description": "with template"},
        ))
        run("update_applied_tasks", lambda: tasks_of(updated))
        run("update_apply_events", lambda: events_since(marker))
        run("switch_template", lambda: client.update("Shot", updated["id"], {"task_template": other}))
        run("switched_tasks", lambda: tasks_of(updated, ["content", "duration", "template_task"]))
        manual = create_setup("Shot", {"project": project, "code": "manual"})
        create_setup("Task", {"project": project, "entity": manual, "content": "a"})
        run("apply_over_manual", lambda: client.update("Shot", manual["id"], {"task_template": other}))
        run("manual_tasks", lambda: tasks_of(manual, ["content", "duration", "template_task"]))
        run("update_other_field", lambda: client.update("Shot", manual["id"], {"description": "x"}))
        run("manual_tasks_after_other_field", lambda: tasks_of(manual, ["content", "template_task"]))
        marker = last_event_id("create_apply_marker")
        created = run("create_apply_events_shot", lambda: client.create(
            "Shot", {"project": project, "code": "events", "task_template": simple},
        ), creates=True)
        tasks_of(created, ["content"])
        run("create_apply_events", lambda: events_since(marker))
        run("batch_apply", lambda: client.batch([
            {"request_type": "create", "entity_type": "Shot",
             "data": {"project": project, "code": "batched", "task_template": simple}},
            {"request_type": "update", "entity_type": "Shot", "entity_id": manual["id"],
             "data": {"task_template": simple}},
        ]), creates=True)
        run("batch_created_tasks", lambda: tasks_of(
            client.find_one("Shot", [["project", "is", project], ["code", "is", "batched"]]), ["content", "template_task"],
        ))
        run("batch_updated_tasks", lambda: tasks_of(manual, ["content", "template_task"]))

        # Templates apply whatever their entity type, projects, or Task count.
        run("asset_with_shot_template", lambda: client.create(
            "Asset", {"project": project, "code": "mismatch", "task_template": simple},
        ), creates=True)
        run("asset_tasks", lambda: tasks_of(
            client.find_one("Asset", [["project", "is", project], ["code", "is", "mismatch"]]),
            ["content", "project", "entity", "template_task"],
        ))
        untyped = template("untyped", None)
        template_task(untyped, "untyped task")
        restricted = template("restricted", projects=[other_project])
        template_task(restricted, "restricted task")
        empty = template("empty")
        for label, owner in (("untyped", untyped), ("other_project", restricted), ("empty", empty)):
            made = run(f"create_{label}", lambda owner=owner, label=label: client.create(
                "Shot", {"project": project, "code": label, "task_template": owner},
            ), creates=True)
            run(f"{label}_tasks", lambda made=made: tasks_of(made, ["content", "project", "template_task"]))

        # Links from a template Task to records retired since are not copied.
        retired_asset = create_setup("Asset", {"project": project, "code": "retired link"})
        links = template("links", None)
        template_task(links, "links", sg_fake_sg_tt_entity=retired_asset, sg_fake_sg_tt_multi_entity=[retired_asset])
        run("retire_linked_asset", lambda: client.delete("Asset", retired_asset["id"]))
        linked_shot = run("create_retired_links", lambda: client.create(
            "Shot", {"project": project, "code": "retired links", "task_template": links},
        ), creates=True)
        run("retired_links_tasks", lambda: tasks_of(
            linked_shot, ["content", "sg_fake_sg_tt_entity", "sg_fake_sg_tt_multi_entity"],
        ))

        # Faults for templates that cannot be applied and for template Task links.
        gone = template("gone")
        template_task(gone, "gone task")
        run("retire_template", lambda: client.delete("TaskTemplate", gone["id"]))
        run("retired_template", lambda: client.create(
            "Shot", {"project": project, "code": "retired", "task_template": gone},
        ))
        run("missing_template", lambda: client.create(
            "Shot", {"project": project, "code": "missing", "task_template": {"type": "TaskTemplate", "id": 987654321}},
        ))
        run("faulted_shots", lambda: client.find(
            "Shot", [["project", "is", project], ["code", "in", ["retired", "missing"]]], ["code"],
        ))
        run("template_task_with_project", lambda: client.create(
            "Task", {"task_template": simple, "content": "projected", "project": project},
        ), creates=True)
        run("template_task_with_entity", lambda: client.create(
            "Task", {"task_template": simple, "content": "linked to shot", "entity": updated},
            ["project", "entity", "task_template"],
        ), creates=True)
        # The fault echoes the link, and shotgun_api3's entity optimization
        # rebuilds links in set order, which changes with Python's hash seed.
        previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
        try:
            run("project_task_template", lambda: client.update(
                "Project", project["id"], {"task_template": {"type": "TaskTemplate", "id": 987654321}},
            ))
        finally:
            shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        for record in [project, *reversed(owned)]:
            try:
                setup.delete(record["type"], record["id"])
            except Fault:
                pass


def logged_value_summary(value: Any) -> Any:
    """Reduce one logged event value to what is the same on every site.

    Links become their type, times and today's date become placeholders, and
    generated names such as ``New Shot 12`` lose their ID.
    """
    now = datetime.now(timezone.utc)
    if isinstance(value, dict):
        return value.get("type")
    if isinstance(value, list):
        return [logged_value_summary(item) for item in value]
    if isinstance(value, str):
        if re.fullmatch(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d UTC", value):
            return "<time>"
        if value in {now.date().isoformat(), date.today().isoformat()}:
            return "<today>"
        return re.sub(r"^New (.+) \d+$", r"New \1 <id>", value)
    return value


def newest_event_id(client: Shotgun) -> int:
    """Return the newest EventLogEntry ID, so later events can be read on their own."""
    row = client.find_one("EventLogEntry", [], ["id"], order=[{"field_name": "id", "direction": "desc"}])
    return row["id"] if row else 0


def logged_events(
    client: Shotgun, marker: int, entity_types: list[str], *, changes_only: bool = False,
) -> list[list[Any]]:
    """Read the events logged for some record types after a marker, in order.

    Each attribute change is its record type, attribute name, summarized old
    and new values, ``in_create`` flag, and field type. New, Retirement, and
    Revival events are their record type and kind with ``None`` padding, and
    ``changes_only`` leaves them out.
    """
    rows = client.find(
        "EventLogEntry", [["id", "greater_than", marker]], ["event_type", "attribute_name", "meta"],
        order=[{"field_name": "id", "direction": "asc"}],
    )
    events = []
    for row in rows:
        meta = row["meta"] or {}
        kind = row["event_type"].removeprefix("Shotgun_").rsplit("_", 1)
        if len(kind) != 2 or kind[0] not in entity_types or meta.get("entity_type", kind[0]) != kind[0]:
            continue
        if kind[1] == "Change":
            events.append([
                kind[0], row["attribute_name"], logged_value_summary(meta.get("old_value")),
                logged_value_summary(meta.get("new_value")), meta.get("in_create", False), meta.get("field_data_type"),
            ])
        elif not changes_only:
            events.append([kind[0], kind[1], None, None, None, None])
    return events


def capture_create_event_mutations(client: Shotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture the attribute-change events Shotgun logs when records are created.

    Each step creates one record and records its ``Shotgun_<Type>_Change``
    events in order, with their old and new values, ``in_create`` flag, and
    field type. The cases cover identifiers (given and generated), status
    lists (including empty ones), defaults such as a Task's ``color`` or a
    Note's ``user``, request order, every combination of Task start date, due
    date, and duration, milestones, pins, splits, and Playlist locks, plus
    the events of locking and unlocking a Playlist. Links are reduced to their
    type and generated names, dates, and times to placeholders. The caller
    must be a HumanUser, as the default ``user`` fields need one.
    """
    recorder = NoteMutationRecorder(client)
    ensure_task_template_fields(client)

    def events_since(marker: int, entity_type: str) -> list[list[Any]]:
        """Read one record type's attribute-change events logged after a marker."""
        return [event[1:] for event in logged_events(client, marker, [entity_type], changes_only=True)]

    def last_event_id() -> int:
        """Return the newest EventLogEntry ID."""
        return newest_event_id(client)

    def write(label: str, action: Callable[[], dict[str, Any]], entity_type: str) -> dict[str, Any] | None:
        """Run one write and record the events it logged for its record type."""
        created: dict[str, Any] = {}

        def observe() -> list[list[Any]]:
            """Write, then read back the events."""
            marker = last_event_id()
            created.update(action())
            return events_since(marker, entity_type)

        recorder.run(label, observe)
        return created or None

    def create(label: str, entity_type: str, data: dict[str, Any]) -> dict[str, Any] | None:
        """Create one record and record its creation events."""
        return write(label, lambda: client.create(entity_type, data), entity_type)

    project = recorder.create("Project", {"name": f"fake-sg create event capture {uuid4().hex}"})
    owned: list[dict[str, Any]] = []
    try:
        shot = create("shot", "Shot", {"description": "d", "sg_cut_in": 5, "project": project, "code": "x"})
        create("shot_status", "Shot", {"project": project, "sg_status_list": "ip", "description": "d", "code": "y"})
        create("shot_bare", "Shot", {"project": project})
        create("asset", "Asset", {"project": project, "description": "d", "code": "a"})
        create("asset_bare", "Asset", {"project": project})
        create("sequence", "Sequence", {"project": project, "description": "d", "code": "s"})
        create("episode", "Episode", {"project": project, "code": "e", "description": "d"})
        create("version", "Version", {"project": project, "description": "d", "code": "v", "entity": shot})
        note = create("note", "Note", {"project": project, "content": "d", "subject": "s"})
        create("reply", "Reply", {"entity": note, "content": "r"})
        create("published_file", "PublishedFile", {"project": project, "code": "pf", "description": "d"})
        playlist = create("playlist_locked", "Playlist", {"description": "d", "project": project, "code": "c", "locked": True})
        unlocked = create("playlist_unlocked", "Playlist", {"project": project, "code": "u", "locked": False})
        write("playlist_unlock", lambda: client.update("Playlist", playlist["id"], {"locked": False}), "Playlist")
        write("playlist_lock", lambda: client.update("Playlist", unlocked["id"], {"locked": True}), "Playlist")
        write("playlist_lock_again", lambda: client.update("Playlist", unlocked["id"], {"locked": True}), "Playlist")
        for label, entity_type, data in (
            ("tag", "Tag", {"name": f"fake-sg-create-event-{uuid4().hex}"}),
            ("group", "Group", {"code": f"fake-sg create event {uuid4().hex}"}),
        ):
            made = create(label, entity_type, data)
            if made:
                owned.append(made)
        task = create("task_full", "Task", {
            "duration": 60, "project": project, "sg_description": "x", "entity": shot, "content": "c",
            "sg_status_list": "ip", "start_date": "2035-01-01", "color": "1,2,3",
        })
        create("task_bare", "Task", {"project": project, "sg_description": "x"})
        create("task_custom", "Task", {
            "project": project, "sg_fake_sg_tt_status_list": "ip", "content": "q", "sg_fake_sg_tt_text": "t",
        })
        create("timelog", "TimeLog", {"project": project, "entity": task, "duration": 60, "description": "x"})
        values = {
            "start_date": "2035-01-08", "due_date": "2035-01-10", "duration": 960, "milestone": True,
            "pinned": True, "sg_description": "x", "sg_sort_order": 2,
        }
        orders = [
            ("start_date",), ("due_date",), ("duration",), ("start_date", "due_date"), ("start_date", "duration"),
            ("due_date", "start_date"), ("due_date", "duration"), ("duration", "start_date"), ("duration", "due_date"),
            ("start_date", "due_date", "duration"), ("duration", "due_date", "start_date"),
            ("milestone",), ("milestone", "start_date"), ("start_date", "milestone"), ("due_date", "milestone"),
            ("duration", "milestone"), ("pinned", "start_date"), ("start_date", "pinned"),
            ("start_date", "due_date", "pinned"), ("start_date", "sg_description", "sg_sort_order"),
            ("duration", "sg_description", "start_date", "sg_sort_order"), ("due_date", "sg_description", "duration"),
        ]
        for names in orders:
            create("task " + " ".join(names), "Task", {
                "project": project, "content": "t", **{name: values[name] for name in names},
            })
        create("task start due milestone", "Task", {
            "project": project, "content": "t", "start_date": "2035-01-08", "due_date": "2035-01-08", "milestone": True,
        })
        splits = [{"start": "2035-01-08", "end": "2035-01-08"}, {"start": "2035-01-10", "end": "2035-01-11"}]
        create("task splits", "Task", {"project": project, "content": "t", "splits": splits})
        create("task start splits", "Task", {
            "project": project, "content": "t", "start_date": "2035-01-08", "splits": splits, "sg_description": "x",
        })
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        for record in [*reversed(owned), project]:
            try:
                client.delete(record["type"], record["id"])
            except Fault:
                pass


def capture_time_log_totals(client: Shotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture how Task time totals follow TimeLogs and estimates.

    ``time_logs_sum`` adds up a Task's active TimeLog durations,
    ``time_vs_est`` is the estimate minus that total, and
    ``time_percent_of_est`` is the total as a percentage of the estimate.
    Each step writes, retires, or revives a TimeLog or changes an estimate,
    then records both Tasks' totals and the Task and TimeLog events the write
    logged. Later steps filter, sort, summarize, and try to write the totals.
    It needs a HumanUser caller, because TimeLogs default ``user`` to the
    caller, and adds the ``sg_fake_sg_tt_*`` Task fields, whose status list is
    logged when Tasks are created.
    """
    recorder = NoteMutationRecorder(client)
    ensure_task_template_fields(client)
    fields = ["time_logs_sum", "time_vs_est", "time_percent_of_est"]
    project = recorder.create("Project", {"name": f"fake-sg time log capture {uuid4().hex}"})
    tasks: dict[str, dict[str, Any]] = {}

    def totals() -> dict[str, Any]:
        """Read every Task's totals by Task name."""
        rows = client.find("Task", [["project", "is", project]], ["content", *fields])
        return {row["content"]: [row[field] for field in fields] for row in rows}

    def step(label: str, action: Callable[[], Any]) -> Any:
        """Run one write and record the totals and the events it logged."""
        made: list[Any] = []

        def observe() -> dict[str, Any]:
            """Write, then read the totals and events back."""
            marker = newest_event_id(client)
            made.append(action())
            return {"totals": totals(), "events": logged_events(client, marker, ["Task", "TimeLog"])}

        recorder.run(label, observe)
        return made[0] if made else None

    def log(task: str, duration: int) -> dict[str, Any]:
        """Create a TimeLog against a Task."""
        return client.create("TimeLog", {"project": project, "entity": tasks[task], "duration": duration})

    try:
        tasks["a"] = step("create_estimated", lambda: client.create(
            "Task", {"project": project, "content": "a", "est_in_mins": 120},
        ))
        tasks["b"] = step("create_unestimated", lambda: client.create("Task", {"project": project, "content": "b"}))
        first = step("log_30", lambda: log("a", 30))
        step("edit_duration", lambda: client.update("TimeLog", first["id"], {"duration": 90}))
        second = step("log_100", lambda: log("a", 100))
        step("move_log", lambda: client.update("TimeLog", second["id"], {"entity": tasks["b"]}))
        step("retire_log", lambda: client.delete("TimeLog", first["id"]))
        step("revive_log", lambda: client.revive("TimeLog", first["id"]))
        for label, estimate in (("estimate_0", 0), ("estimate_7", 7), ("estimate_negative", -30), ("estimate_none", None)):
            step(label, lambda estimate=estimate: client.update("Task", tasks["a"]["id"], {"est_in_mins": estimate}))
        step("estimate_other", lambda: client.update("Task", tasks["b"]["id"], {"est_in_mins": 300}))
        step("estimate_with_field", lambda: client.update(
            "Task", tasks["b"]["id"], {"sg_description": "x", "est_in_mins": 200},
        ))
        step("unlink_log", lambda: client.update("TimeLog", second["id"], {"entity": None}))
        step("relink_log", lambda: client.update("TimeLog", second["id"], {"entity": tasks["a"], "duration": 50}))
        step("log_zero", lambda: log("b", 0))
        step("retire_task", lambda: client.delete("Task", tasks["a"]["id"]))
        step("log_retired_task", lambda: log("a", 10))
        step("revive_task", lambda: client.revive("Task", tasks["a"]["id"]))
        for label, filters in (
            ("filter_sum", [["time_logs_sum", "greater_than", 50]]),
            ("filter_versus", [["time_vs_est", "less_than", 0]]),
            ("filter_percent_empty", [["time_percent_of_est", "is", None]]),
        ):
            recorder.run(label, lambda filters=filters: sorted(
                row["content"] for row in client.find("Task", [["project", "is", project], *filters], ["content"])
            ))
        for field in fields:
            recorder.run(f"sort_{field}", lambda field=field: [row["content"] for row in client.find(
                "Task", [["project", "is", project]], ["content"],
                order=[{"field_name": field, "direction": "desc"}, {"field_name": "content", "direction": "asc"}],
            )])
        recorder.run("summarize", lambda: client.summarize(
            "Task", [["project", "is", project]],
            [{"field": "time_logs_sum", "type": "sum"}, {"field": "time_vs_est", "type": "sum"},
             {"field": "time_percent_of_est", "type": "average"}],
        ))
        for field in fields:
            recorder.run(f"write_{field}", lambda field=field: client.update("Task", tasks["b"]["id"], {field: 5}))
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        client.delete("Project", project["id"])


THUMBNAIL_COLOURS = {
    "red": (255, 0, 0), "blue": (0, 0, 255), "green": (0, 255, 0),
    "yellow": (255, 255, 0), "magenta": (255, 0, 255),
}


def solid_png(rgb: tuple[int, int, int], width: int = 64, height: int = 48) -> bytes:
    """Encode a solid-colour RGB PNG, so each upload can be told apart by colour."""
    import struct
    import zlib

    def chunk(kind: bytes, data: bytes) -> bytes:
        """Frame one PNG chunk with its length and CRC."""
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    row = b"\x00" + bytes(rgb) * width
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(row * height))
        + chunk(b"IEND", b"")
    )


def capture_thumbnail_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture which image thumbnail fields show when a query or a Task's renderer picks it.

    Shot thumbnails show the newest linked Version's image (``use_image_query``),
    Asset thumbnails use the same default query, and Task thumbnails show the
    newest Version or Note with an image (``use_latest_version_or_note``),
    each falling back to the record's own upload. Uploads are solid colours,
    and every returned image is recorded as ``<image:colour>`` so the steps
    replay on another server. Each step records ``image``,
    ``image_source_entity``, and what ``image`` filters match; later steps
    cover dotted reads, ``image_source_entity`` filters and writes,
    summaries, and the REST attributes and file downloads (the rendered
    thumbnail's colour, and only the status of the uploaded original). Versions and
    Notes linked to one Task are created a second apart so their order does
    not depend on sub-second timestamps.
    """
    recorder = NoteMutationRecorder(client)

    def unrecorded(call: Callable[[], Any]) -> Any:
        """Make a REST request without adding its raw exchange to the step.

        Raw bodies hold site-specific IDs and JPEG bytes; the steps record
        the colour each response shows instead.
        """
        token = REST_EXCHANGE_RECORDER.set(None)
        try:
            return call()
        finally:
            REST_EXCHANGE_RECORDER.reset(token)

    rest = unrecorded(lambda: RestShotgun(client.base_url, session_token=client.get_session_token()))
    labels_by_id: dict[int, str] = {}
    labels_by_hash: dict[str, str] = {}
    pending = re.compile(r"thumbnail_pending|/transient/")
    plural = {"Shot": "shots", "Asset": "assets", "Task": "tasks", "Version": "versions", "Note": "notes"}

    def image_id(url: str) -> int | None:
        """Read the thumbnail ID from an image URL."""
        match = re.search(r"/thumbnail/api_image/(\d+)", url)
        return int(match.group(1)) if match else None

    def labelled(value: Any) -> Any:
        """Replace image URLs in a result with the colour of the upload they show."""
        if isinstance(value, dict):
            return {key: labelled(item) for key, item in value.items()}
        if isinstance(value, list):
            return [labelled(item) for item in value]
        if isinstance(value, str) and "/thumbnail/" in value:
            return f"<image:{labels_by_id.get(image_id(value), 'unknown')}>"
        return value

    def settled(read: Callable[[], Any]) -> Any:
        """Repeat a read until no image in it is still being processed."""
        deadline = perf_counter() + 300
        while True:
            value = read()
            if not pending.search(json.dumps(value, default=str)):
                return value
            if perf_counter() > deadline:
                raise RuntimeError("Thumbnails were still processing")
            sleep(1)

    def download(entity: dict[str, Any], alt: str = "thumbnail") -> tuple[int, bytes]:
        """Fetch an image download through REST and return its status and body."""
        response = unrecorded(lambda: rest.raw(
            "GET", f"entity/{plural[entity['type']]}/{entity['id']}/image", query=[("alt", alt)],
        ))
        return response.status, response.body

    def register(colour: str, entity: dict[str, Any], thumbnail_id: int | None = None) -> None:
        """Remember an upload's thumbnail ID and downloaded bytes under its colour.

        Without an ID the record's shown image must be its own upload.
        """
        if thumbnail_id is None:
            shown = settled(lambda: client.find_one(entity["type"], [["id", "is", entity["id"]]], ["image"]))
            thumbnail_id = image_id(shown["image"])
        labels_by_id[thumbnail_id] = colour
        # Downloads serve the own upload, which redirects while it is processing.
        deadline = perf_counter() + 300
        status, body = download(entity)
        while status != 200:
            if perf_counter() > deadline:
                raise RuntimeError(f"The {colour} upload never became downloadable: HTTP {status}")
            sleep(1)
            status, body = download(entity)
        labels_by_hash[hashlib.sha256(body).hexdigest()] = colour

    with TemporaryDirectory() as directory:
        paths = {}
        for colour, rgb in THUMBNAIL_COLOURS.items():
            path = Path(directory) / f"{colour}.png"
            path.write_bytes(solid_png(rgb))
            paths[colour] = str(path)

        def upload(colour: str, entity: dict[str, Any]) -> None:
            """Upload a coloured thumbnail to a record and remember it."""
            register(colour, entity, client.upload_thumbnail(entity["type"], entity["id"], paths[colour]))

        def create(entity_type: str, colour: str | None = None, **data: Any) -> dict[str, Any]:
            """Create a disposable record, optionally with a coloured thumbnail."""
            if colour is not None:
                data["image"] = paths[colour]
            created = entity_link(recorder.create(entity_type, {"project": project, **data}))
            if colour is not None and entity_type in ("Version", "Note"):
                register(colour, created)
            return created

        def state(label: str, entity: dict[str, Any]) -> None:
            """Record a record's shown image, its source, and what image filters match."""
            def read() -> dict[str, Any]:
                """Read the image fields and image filter matches of one record."""
                record = settled(lambda: client.find_one(
                    entity["type"], [["id", "is", entity["id"]]], ["image", "image_source_entity"],
                ))
                matches = {
                    relation: bool(client.find(
                        entity["type"], [["id", "is", entity["id"]], ["image", relation, None]],
                    ))
                    for relation in ("is", "is_not")
                }
                return labelled({
                    "image": record["image"], "image_source_entity": record["image_source_entity"],
                    "image_filter_is_null": matches["is"], "image_filter_is_not_null": matches["is_not"],
                })
            recorder.run(label, read)

        def codes(entity_type: str, filters: list[Any]) -> list[str]:
            """Return the sorted names of capture records that match filters."""
            name = "content" if entity_type == "Task" else "code"
            rows = client.find(entity_type, [["project", "is", project], *filters], [name])
            return sorted(row[name] for row in rows)

        def rest_state(label: str, entity: dict[str, Any]) -> None:
            """Record a record's REST image attribute, source relationship, and downloads."""
            def read() -> dict[str, Any]:
                """Read the REST record and both image downloads."""
                response = unrecorded(lambda: rest.raw(
                    "GET", f"entity/{plural[entity['type']]}/{entity['id']}",
                    query=[("fields", "image,image_source_entity")],
                ))
                data = response.json()["data"]
                result: dict[str, Any] = {
                    "image": data["attributes"].get("image"),
                    "image_source_entity": data["relationships"]["image_source_entity"]["data"],
                }
                status, body = download(entity)
                result["thumbnail"] = (
                    labels_by_hash.get(hashlib.sha256(body).hexdigest(), "unknown") if status == 200 else status
                )
                # The reference serves the uploaded PNG as the original, which
                # fake-sg does not keep, so only the status is compared.
                result["original_status"] = download(entity, "original")[0]
                return labelled(result)
            recorder.run(label, read)
            # The traced request is a raw REST path holding the site's record ID,
            # so record the calls with the record's placeholder instead.
            path = f"entity/{plural[entity['type']]}/{recorder.normalize(entity)['id']}"
            recorder.steps[-1]["request"] = [
                {"method": "raw", "kwargs": {
                    "method": "GET", "path": path, "query": [("fields", "image,image_source_entity")],
                }},
                *({"method": "raw", "kwargs": {"method": "GET", "path": f"{path}/image", "query": [("alt", alt)]}}
                  for alt in ("thumbnail", "original")),
            ]

        project = recorder.create("Project", {"name": f"fake-sg thumbnail capture {uuid4().hex}"})
        try:
            shot = create("Shot", code="S1")
            state("shot/created", shot)
            upload("red", shot)
            state("shot/own_upload_without_versions", shot)
            first = create("Version", code="V1", entity=shot)
            state("shot/newest_version_without_image", shot)
            upload("blue", first)
            state("shot/version_image", shot)
            upload("green", shot)
            state("shot/own_upload_hidden_by_version", shot)
            second = create("Version", "yellow", code="V2", entity=shot)
            state("shot/newer_version", shot)
            recorder.run("shot/update_image_none", lambda: labelled(client.update("Shot", shot["id"], {"image": None})))
            state("shot/own_upload_cleared", shot)
            client.update("Version", second["id"], {"image": None})
            state("shot/newest_version_image_cleared", shot)
            client.delete("Version", second["id"])
            state("shot/newest_version_retired", shot)
            client.delete("Version", first["id"])
            state("shot/versions_retired", shot)

            shot2 = create("Shot", code="S2")
            linked = create("Version", "magenta", code="V3", entity=shot2)
            state("shot2/version_without_upload", shot2)
            upload("red", shot2)
            state("shot2/own_upload_hidden_by_version", shot2)
            client.update("Version", linked["id"], {"entity": None})
            state("shot2/version_unlinked", shot2)

            shot3 = create("Shot", code="S3")
            upload("green", shot3)
            state("shot3/own_upload", shot3)

            asset = create("Asset", code="A1")
            upload("red", asset)
            state("asset/own_upload", asset)
            create("Version", "blue", code="VA", entity=asset)
            state("asset/version_image", asset)

            host = create("Shot", code="S-task")
            upload("green", host)
            task = create("Task", content="T1", entity=host)
            state("task/entity_upload", task)
            upload("red", task)
            state("task/own_upload", task)
            sleep(1.1)
            task_version = create("Version", "blue", code="VT", entity=host, sg_task=task)
            state("task/version_image", task)
            state("task_host/version_image", host)
            sleep(1.1)
            note = create("Note", subject="N", content="N", tasks=[task])
            upload("yellow", note)
            state("task/newer_note_image", task)
            sleep(1.1)
            create("Version", code="VT2", entity=host, sg_task=task)
            state("task/newer_version_without_image", task)
            state("task_host/newest_version_without_image", host)
            task2 = create("Task", content="T2", entity=host)
            state("task2/entity_upload_not_query", task2)
            bare = create("Shot", code="S-bare")
            create("Version", "magenta", code="VB", entity=bare)
            task3 = create("Task", content="T3", entity=bare)
            state("task3/entity_shows_only_version", task3)
            task4 = create("Task", content="T4")
            state("task4/no_entity", task4)

            recorder.run("dotted/version_entity_image", lambda: labelled(client.find_one(
                "Version", [["id", "is", task_version["id"]]], ["entity.Shot.image", "entity.Shot.image_source_entity"],
            )))
            recorder.run("dotted/task_entity_image", lambda: labelled(client.find_one(
                "Task", [["id", "is", task["id"]]], ["entity.Shot.image", "entity.Shot.image_source_entity"],
            )))
            recorder.run("dotted/version_entity_image_filter", lambda: codes(
                "Version", [["entity.Shot.image", "is_not", None]],
            ))
            for relation, value in (("is", None), ("is_not", None), ("is", task_version)):
                recorder.run(f"filter/image_source_entity_{relation}_{'null' if value is None else 'version'}",
                             lambda relation=relation, value=value: codes(
                                 "Shot", [["image_source_entity", relation, value]],
                             ))
            recorder.run("filter/shot_image_is_null", lambda: codes("Shot", [["image", "is", None]]))
            recorder.run("filter/shot_image_is_not_null", lambda: codes("Shot", [["image", "is_not", None]]))
            def write_source() -> Any:
                """Try to set ``image_source_entity``, with the echoed link replaced in the fault.

                The echoed link holds the bare Version ID, which can equal
                another type's ID on a server that numbers each type
                separately, and its key order follows the request's.
                """
                try:
                    return client.update("Shot", shot["id"], {"image_source_entity": task_version})
                except Fault as error:
                    raise Fault(re.sub(
                        r'"value" => \{[^}]*\}', '"value" => <source version>', str(error),
                    )) from error
            recorder.run("update/image_source_entity", write_source)
            for field in ("image", "image_source_entity"):
                recorder.run(f"summarize/{field}_count", lambda field=field: client.summarize(
                    "Shot", [["project", "is", project]], [{"field": field, "type": "count"}],
                ))
            for label, entity in (
                ("shot2", shot2), ("shot3", shot3), ("asset", asset), ("task", task),
                ("task_host", host), ("task2", task2), ("task3", task3), ("version", task_version),
            ):
                rest_state(f"rest/{label}", entity)
        finally:
            client.delete("Project", project["id"])
    check_public_data(recorder.steps, private_values)
    return recorder.steps


def capture_dotted_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture dotted-path filters and returned fields on disposable records.

    The records cover links that are empty, point at another entity type, or
    point at a retired record, and paths through single-entity, multi-entity,
    and reverse links. Images use uploaded thumbnails on Sequences and Assets
    because Shot thumbnails are computed from Versions in the standard schema.
    """
    previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
    shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
    try:
        return _capture_dotted_queries(client, private_values, setup_client)
    finally:
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous


def _capture_dotted_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None,
) -> list[dict[str, Any]]:
    """Run the dotted-path capture steps with client entity trimming already disabled."""
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    recorder = NoteMutationRecorder(client)
    run = recorder.run

    def create(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a setup record and return only its type and ID."""
        return recorder.create_setup(setup, setup_actions, entity_type, data)

    project = create("Project", {"name": f"fake-sg dotted capture {uuid4().hex}"})
    scope = [["project", "is", project]]
    try:
        seq_alpha = create("Sequence", {"project": project, "code": "Seq Alpha"})
        seq_beta = create("Sequence", {"project": project, "code": "Seq Beta"})
        seq_retired = create("Sequence", {"project": project, "code": "Seq Retired"})
        alpha = create("Asset", {"project": project, "code": "Alpha asset"})
        beta = create("Asset", {"project": project, "code": "Beta asset"})
        lonely = create("Asset", {"project": project, "code": "Lonely asset"})
        shot_one = create("Shot", {
            "project": project, "code": "Shot one", "sg_sequence": seq_alpha, "assets": [alpha, beta],
        })
        shot_two = create("Shot", {"project": project, "code": "Shot two"})
        shot_three = create("Shot", {
            "project": project, "code": "Shot three", "sg_sequence": seq_beta, "assets": [beta],
        })
        shot_four = create("Shot", {"project": project, "code": "Shot four", "sg_sequence": seq_retired})
        for index, (link, extra) in enumerate((
            (shot_one, {"color": "255,0,0"}), (shot_two, {}), (shot_three, {}), (alpha, {}),
            (lonely, {}), (None, {}), (shot_four, {}), (seq_alpha, {}),
        )):
            create("Task", {"project": project, "content": f"task {index}", "entity": link, **extra})
        retired = setup.delete("Sequence", seq_retired["id"])
        if not retired:
            raise RuntimeError("The synthetic Sequence retirement failed")
        if isinstance(client, RestShotgun):
            setup_actions.append({
                "method": "delete", "kwargs": {"entity_type": "Sequence", "entity_id": seq_retired["id"]},
                "result": retired,
            })
        with TemporaryDirectory() as directory:
            image = Path(directory) / "synthetic.png"
            content = base64.b64decode(PIXEL_PNG)
            image.write_bytes(content)
            for entity in (seq_alpha, alpha):
                setup.upload_thumbnail(entity["type"], entity["id"], str(image))
                if isinstance(client, RestShotgun):
                    setup_actions.append({
                        "method": "upload_thumbnail",
                        "kwargs": {"entity_type": entity["type"], "entity_id": entity["id"]},
                        "file": {"name": "synthetic.png", "bytes": content},
                    })

        def find(label: str, entity_type: str, filters: list[Any], fields: list[str] | None = None) -> None:
            """Record one project-scoped find ordered by ID."""
            run(label, lambda: client.find(
                entity_type, scope + filters, fields or ["id"],
                order=[{"field_name": "id", "direction": "asc"}],
            ))

        def link_values(link: dict[str, Any], other: dict[str, Any], kind: str, name: str) -> dict[str, Any]:
            """Pick one value per entity relation for a link leaf."""
            return {
                "is_none": ("is", None), "is_not_none": ("is_not", None), "is": ("is", link),
                "is_not": ("is_not", link), "in": ("in", [link, other]), "not_in": ("not_in", [link]),
                "type_is": ("type_is", kind), "type_is_not": ("type_is_not", kind),
                "type_is_other": ("type_is", "Shot" if kind != "Shot" else "Asset"),
                "type_is_not_other": ("type_is_not", "Shot" if kind != "Shot" else "Asset"),
                "name_is": ("name_is", name), "name_contains": ("name_contains", name.split()[0].lower()),
                "name_not_contains": ("name_not_contains", name.split()[0].lower()),
            }

        find("return/task", "Task", [], [
            "entity", "entity.Shot.sg_sequence", "entity.Shot.assets", "entity.Asset.shots",
            "entity.Shot.sg_sequence.Sequence.code", "entity.Shot.sg_sequence.Sequence.shots",
            "entity.Shot.assets.Asset.code", "entity.Shot.project", "entity.Shot.tasks",
            "entity.Sequence.shots", "entity.Project.name", "entity.Shot.nope", "entity.Shot",
            "entity.Nope.code", "entity.Shot.code.Shot.code", "entity.Shot.sg_sequence.Shot.code",
        ])
        find("return/shot", "Shot", [], [
            "assets.Asset.code", "sg_sequence.Sequence.shots", "assets.Asset.shots", "sg_sequence",
            "sg_sequence.Sequence.code",
        ])
        for path, root, (link, other, kind, name) in (
            ("entity.Shot.sg_sequence", "Task", (seq_alpha, seq_beta, "Sequence", "Seq Alpha")),
            ("entity.Shot.assets", "Task", (alpha, lonely, "Asset", "Beta asset")),
            ("shots.Shot.sg_sequence", "Asset", (seq_alpha, seq_beta, "Sequence", "Seq Alpha")),
            ("shots.Shot.assets", "Asset", (alpha, lonely, "Asset", "Beta asset")),
            ("tasks.Task.entity", "Shot", (shot_one, shot_two, "Shot", "Shot one")),
            ("entity.Project.users", "Task", (alpha, lonely, "HumanUser", "Nobody")),
        ):
            values = link_values(link, other, kind, name)
            for key in DOTTED_LINK_RELATIONS:
                relation, value = values[key]
                find(f"link/{path}/{key}", root, [[path, relation, value]])
        find("link/retired_name", "Task", [["entity.Shot.sg_sequence", "name_is", "Seq Retired"]])
        find("link/retired_is", "Task", [["entity.Shot.sg_sequence", "is", seq_retired]])
        for path, root in (
            ("entity.Shot.assets.Asset.code", "Task"), ("shots.Shot.assets.Asset.code", "Asset"),
            ("shots.Shot.assets.Asset.code", "Sequence"),
            ("entity.Shot.sg_sequence.Sequence.shots.Shot.code", "Task"),
            ("entity.Project.users.HumanUser.name", "Task"), ("entity.Project.name", "Task"),
        ):
            for relation, value in DOTTED_TEXT_RELATIONS:
                find(f"text/{root}/{path}/{relation}/{value}", root, [[path, relation, value]])
        for relation in ("is", "is_not"):
            find(f"image/single/{relation}", "Task", [["entity.Shot.sg_sequence.Sequence.image", relation, None]])
            find(f"image/multi/{relation}", "Shot", [["assets.Asset.image", relation, None]])
            find(f"image/deep_multi/{relation}", "Task", [["entity.Shot.assets.Asset.image", relation, None]])
            find(f"color/multi/{relation}", "Shot", [["tasks.Task.color", relation, None]])
            find(f"color/single/{relation}", "Task", [["project.Project.color", relation, None]])
        for label, root, condition in (
            ("image_value", "Task", ["entity.Shot.sg_sequence.Sequence.image", "is", "x"]),
            ("image_relation", "Task", ["entity.Shot.assets.Asset.image", "contains", "x"]),
            ("color_task_value", "Shot", ["tasks.Task.color", "is", "255,0,0"]),
            ("color_task_unchecked", "Shot", ["tasks.Task.color", "is", "x"]),
            ("color_task_in", "Shot", ["tasks.Task.color", "in", ["pipeline_step", "1,2,3"]]),
            ("color_task_not_in", "Shot", ["tasks.Task.color", "not_in", ["pipeline_step"]]),
            ("color_task_class", "Shot", ["tasks.Task.color", "in", ["x", 5]]),
            ("color_format", "Task", ["project.Project.color", "is", "x"]),
            ("color_range", "Task", ["project.Project.color", "is", "256,0,0"]),
            ("color_padded", "Task", ["project.Project.color", "is_not", "01,2,3"]),
            ("color_relation", "Task", ["project.Project.color", "contains", "x"]),
            ("color_deep_format", "Shot", ["tasks.Task.project.Project.color", "is", "x"]),
            ("missing_field", "Task", ["entity.Shot.nope", "is", None]),
            ("missing_type", "Task", ["entity.Nope.code", "is", "x"]),
            ("missing_disallowed_field", "Task", ["entity.Project.nope", "is", None]),
            ("missing_middle_scalar", "Task", ["entity.Shot.code.Shot.code", "is", None]),
            ("missing_multi_field", "Shot", ["assets.Asset.nope", "is", None]),
            ("incomplete", "Task", ["entity.Shot", "is", None]),
            ("incomplete_multi", "Task", ["entity.Shot.assets.Asset", "is", None]),
            ("disallowed_multi", "Shot", ["assets.Shot.code", "is", None]),
            ("disallowed_deep_multi", "Task", ["entity.Shot.assets.Shot.code", "is", None]),
            ("disallowed_single", "Task", ["entity.Shot.sg_sequence.Shot.code", "is", None]),
            ("text_relation", "Task", ["entity.Shot.assets.Asset.code", "not_between", ["a", "b"]]),
            ("text_relation_single", "Task", ["entity.Shot.code", "type_is", "Shot"]),
            ("status_relation", "Task", ["entity.Shot.assets.Asset.sg_status_list", "greater_than", "x"]),
            ("number_relation", "Asset", ["shots.Shot.cut_in", "not_between", [1, 2]]),
            ("datetime_relation", "Asset", ["shots.Shot.created_at", "not_between", [
                "2020-01-01T00:00:00Z", "2021-01-01T00:00:00Z",
            ]]),
            ("date_relation", "Task", ["start_date", "contains", "x"]),
            ("entity_relation", "Task", ["entity.Shot.sg_sequence", "greater_than", 1]),
            ("multi_relation", "Task", ["entity.Shot.assets", "contains", alpha]),
            ("entity_string", "Task", ["entity.Shot.sg_sequence", "is", "x"]),
            ("multi_string", "Task", ["entity.Shot.assets", "is", "x"]),
            ("entity_missing_id", "Task", ["entity.Shot.sg_sequence", "is", {"type": "Sequence"}]),
            ("entity_string_id", "Task", ["entity.Shot.sg_sequence", "in", [{"type": "Sequence", "id": "1"}]]),
            ("entity_unknown_type", "Task", ["entity.Shot.sg_sequence", "is", {"type": "Nope", "id": 1}]),
            ("entity_type_class", "Task", ["entity.Shot.sg_sequence", "type_is", 5]),
            ("entity_name_class", "Task", ["entity.Shot.assets", "name_is", 5]),
            ("direct_entity_string", "Task", ["entity", "is", "x"]),
            ("direct_entity_integer", "Task", ["entity", "in", [shot_one, 5]]),
            ("direct_entity_missing_id", "Task", ["entity", "is", {"type": "Shot"}]),
            ("direct_entity_type_none", "Task", ["entity", "type_is", None]),
            ("direct_entity_name_none", "Task", ["entity", "name_contains", None]),
            ("direct_entity_relation", "Task", ["entity", "greater_than", 5]),
            ("direct_multi_string", "Shot", ["assets", "is", "x"]),
            ("direct_multi_type_class", "Shot", ["assets", "type_is", 5]),
            ("direct_multi_type_none", "Shot", ["assets", "type_is", None]),
            ("direct_multi_type_not_none", "Shot", ["assets", "type_is_not", None]),
            ("direct_multi_in_disallowed", "Shot", ["assets", "in", [shot_one]]),
            ("direct_multi_not_in_null", "Shot", ["assets", "not_in", [None]]),
            ("direct_entity_in_null", "Task", ["entity", "in", [None]]),
            ("direct_entity_in_other_type", "Task", ["entity", "in", [project]]),
            ("multi_in_disallowed", "Task", ["entity.Shot.assets", "in", [shot_one]]),
            ("entity_in_other_type", "Task", ["entity.Shot.sg_sequence", "in", [shot_one]]),
            ("entity_not_in_null", "Task", ["entity.Shot.sg_sequence", "not_in", [None]]),
            ("entity_type_none", "Task", ["entity.Shot.sg_sequence", "type_is", None]),
            ("entity_type_not_none", "Task", ["entity.Shot.sg_sequence", "type_is_not", None]),
            ("multi_type_none", "Task", ["entity.Shot.assets", "type_is", None]),
            ("multi_type_not_none", "Task", ["entity.Shot.assets", "type_is_not", None]),
            ("multi_hop_type_none", "Asset", ["shots.Shot.sg_sequence", "type_is", None]),
            ("multi_hop_type_not_none", "Asset", ["shots.Shot.assets", "type_is_not", None]),
            ("direct_color_value", "Task", ["color", "is", "pipeline_step"]),
            ("direct_color_relation", "Task", ["color", "contains", "x"]),
            ("direct_image_value", "Sequence", ["image", "is", "x"]),
            ("direct_image_relation", "Sequence", ["image", "contains", "x"]),
        ):
            find(f"condition/{label}", root, [condition])
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[0]["setup"] = trace.normalize(setup_actions)
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        setup.delete("Project", project["id"])


FOOTAGE_FIELD = "sg_fake_sg_footage"
TIMECODE_FIELD = "sg_fake_sg_timecode"
# Synthetic Asset fields whose values the URL templates below print.
URL_TEMPLATE_VALUE_FIELDS: tuple[tuple[str, str], ...] = (
    ("sg_fake_sg_float", "float"), ("sg_fake_sg_currency", "currency"),
    ("sg_fake_sg_checkbox", "checkbox"), ("sg_fake_sg_date", "date"),
    ("sg_fake_sg_date_time", "date_time"),
)
URL_TEMPLATE_FIELD = "sg_fake_sg_url_template"
URL_TEMPLATE_NULL_FIELD = "sg_fake_sg_url_template_null"
URL_TEMPLATE_LINK_NAME = "Open"
# Print the synthetic Asset's value types, plus literal braces and a brace
# pair that isn't a token. The null template names a link field, which makes
# the reference return null for the whole value. Footage is left out: while a
# template names a footage field, the reference refuses REST creates that set
# it ("Entity could not be created, insufficient permissions"), which would
# change the footage cases above.
URL_TEMPLATES = {
    URL_TEMPLATE_FIELD: (
        "https://example.com/asset/{code}?id={id}&status={sg_status_list}&type={sg_asset_type}"
        "&desc={description}&tc={sg_fake_sg_timecode}"
        "&f={sg_fake_sg_float}&cur={sg_fake_sg_currency}&chk={sg_fake_sg_checkbox}"
        "&day={sg_fake_sg_date}&at={sg_fake_sg_date_time}&lit={{code}}&raw={not-a-token}"
    ),
    URL_TEMPLATE_NULL_FIELD: "https://example.com/asset/{code}/{project}",
}

# Footage writes accept several formats and fall back to Ruby's `to_i`.
FOOTAGE_WRITES: tuple[Any, ...] = (
    10, -3, 0, 10.5, 10.0, 10.97, -0.5, -10.5, 1e15, 1.5e16, 1e-05, -1e-05, 3e-05, 0.0001,
    123456789.12345679, 134217727.0, 134217728.0, 1e14,
    "10", " 10 ", "-10", "10-05", "10-5", "10+05", "10+5", "10'5\"", "10'05\"", "010-005",
    "10.3125", "165", "10.5", "0.3", "-1-13", "-10.5", "-10.5\n1.5", "10-5-3", "10 - 5",
    "10-5 ", "10-5\n", "x\n10-5", "10-5\r\n", "\n10.5", "ab\n10.5", "5\n10.5",
    "10.5e3\n1.5", "1_0.5\n2.5", "10_5", "1__0", "_10", "0d10", "0x10", "1e2", "+5", "-_5",
    "\u00a010", "abc", "10'5", "10'5\"\n10-20", "3.9999999999999999999", "1e400", "",
    "  ", "\t", None, "10-15", "10-16", "10+16", "10'16\"", "a\n10-20", "10-20\n10-5",
    2147483647, -2147483648, 2147483648, -2147483649, 2**40, "2147483648",
    "99999999999999999999999.5", True, [], {},
)
FOOTAGE_FILTERS: tuple[list[Any], ...] = (
    ["is", 165], ["is", "165"], ["is", "10-05"], ["is", 165.0], ["is", 165.5], ["is", True],
    ["greater_than", "10-00"], ["greater_than", "abc"], ["less_than", 200], ["in", ["165"]],
    ["in", [165.0]], ["between", ["1", "200"]], ["not_in", [1]], ["is_not", "x"],
    ["is_not", 165], ["is", None], ["contains", "10"], ["not_between", [1, 2]],
)
COLOR_WRITES: tuple[Any, ...] = (
    "255,0,0", "001,002,003", " 1,2,3 ", "1, 2, 3", "256,0,0", "1,2", "1,2,3,4", "-1,0,0",
    "a,b,c", "1,,3", "red", "pipeline_step", "#ff0000", "", 5, [1, 2, 3], None,
)
SERIALIZABLE_WRITES: tuple[Any, ...] = (
    {"a": [1, 2], "b": {"c": None}}, [1, 2], {"bb": 1, "a": 2}, {"f": 1.0, "g": 1e20, "h": 1.5e-07},
    {"a": "\u0000"}, {"big": 2**70}, {}, [], None, "text", 5, 1.5, True,
)
JSONB_CREATES: tuple[Any, ...] = (
    {"bb": 1, "a": 2, "ab": {"z": 1, "y": 2}},
    {"f": 1.0, "g": 1e20, "h": 1.5e-07, "i": 12345678901234567890, "j": -0.0, "k": 1.5e1},
    {"b": 1, "a": [3, {"d": 1, "c": 2}]}, [1, 2], "str", '{"a": 1}', {}, [], None,
    {"a": "\u0000"}, 5, 1.5, True,
)
PASSWORD_UPDATES: tuple[Any, ...] = (
    "another-pass", "", "ab", "abc", "  ab", "a" * 40, "a" * 41, "\u00e9" * 40, "\u00e9" * 41,
    "   ", " " * 41, "\t", "\u00a0", "a\u00a0", None, 5, True, [],
)
PASSWORD_CREATES: tuple[Any, ...] = ("", "ab", "   ", "\t", "a" * 41, " " * 41, None, 5)


def ensure_asset_field(client: Shotgun, name: str, kind: str) -> None:
    """Create a synthetic Asset field of one type when the site doesn't have it yet.

    Checkboxes get a ``False`` default, since the reference refuses to create
    one without a default value.
    """
    schema = client.schema_field_read("Asset")
    if name not in schema:
        properties = {"default_value": False} if kind == "checkbox" else None
        created = client.schema_field_create("Asset", kind, f"Fake SG {kind}", properties)
        if created != name:
            raise ValueError(f"Unexpected synthetic field name: {created}")
        schema = client.schema_field_read("Asset", name)
    if schema[name]["data_type"]["value"] != kind:
        raise ValueError(f"Existing synthetic field {name} has the wrong data type")


def url_template_javascript(client: Shotgun, name: str) -> dict[str, Any] | None:
    """Read an Asset field's JavaScript metadata, the only place that holds a URL template."""
    request = Request(f"{client.base_url}/page/reload_schema", headers={
        "Cookie": f"_session_id={client.get_session_token()}",
    })
    with urlopen(request) as response:
        return json.load(response)["schema"]["entity_fields"]["Asset"].get(name)


def configure_url_template(
    client: Shotgun, name: str, display_name: str, template: str, *, existing: bool,
) -> None:
    """Create or edit a URL template field with the web app's field dialog request.

    The web app posts ``/background_job/configure_dc`` and builds the field in
    a background job, so this waits until the JavaScript schema shows the
    template. ``existing`` edits the field named ``name``; otherwise the server
    names the new field after ``display_name``.
    """
    params = {
        "field_owner_entity_type": "Asset", "field_data_type": "url_template",
        "col_name": name if existing else None, "allow_recode": False,
        "field_name": display_name, "field_name_prefix": "",
        "url_template_link_name": URL_TEMPLATE_LINK_NAME, "url_template_template": template,
    }
    request = Request(
        f"{client.base_url}/background_job/configure_dc",
        data=urlencode({"dialog_params": json.dumps(params)}).encode(),
        headers={"Cookie": f"_session_id={client.get_session_token()}"}, method="POST",
    )
    with urlopen(request) as response:
        response.read()
    deadline = perf_counter() + 120
    while perf_counter() < deadline:
        field = url_template_javascript(client, name)
        if field and field.get("url_template_template") == template and (
            field.get("url_template_link_name") == URL_TEMPLATE_LINK_NAME
        ):
            return
        sleep(1)
    raise RuntimeError(f"The reference did not apply the URL template for Asset.{name}")


def ensure_url_template_field(client: Shotgun, name: str, template: str) -> None:
    """Find or create a synthetic Asset ``url_template`` field with one template.

    The API is tried first. The reference's ``schema_field_create`` refuses
    the ``url_template`` type and has no property for the template, so a
    refused field is created, and any template is set, through the web app.
    """
    display_name = "Fake SG " + name.removeprefix("sg_fake_sg_")
    schema = client.schema_field_read("Asset")
    if name not in schema:
        try:
            created = client.schema_field_create("Asset", "url_template", display_name)
        except Fault as error:
            if "can't create 'url_template' data type" not in str(error):
                raise
            configure_url_template(client, name, display_name, template, existing=False)
            created = name
        if created != name:
            raise ValueError(f"Unexpected synthetic field name: {created}")
        schema = client.schema_field_read("Asset", name)
    if schema[name]["data_type"]["value"] != "url_template":
        raise ValueError(f"Existing synthetic field {name} has the wrong data type")
    field = url_template_javascript(client, name)
    if not field or field.get("url_template_template") != template or (
        field.get("url_template_link_name") != URL_TEMPLATE_LINK_NAME
    ):
        configure_url_template(client, name, display_name, template, existing=True)


def capture_field_type_mutations(
    client: Shotgun, private_values: list[str | None], create_fields: bool = True,
    setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture writes, reads, and filters for less common field types.

    This covers footage, timecode, URL templates, color fields other than
    ``Task.color``, serializable fields such as ``RvLicense.meta``, the
    create-only ``Note.meta`` JSONB field, and ``HumanUser`` passwords, plus
    the faults for filters on types that can't be filtered. Unless
    ``create_fields`` is off, as it is for replays on servers without schema
    methods, it first creates the synthetic Asset footage, timecode, and URL
    template fields, and the value fields the templates print, if they are
    missing.
    """
    setup = rpc_setup_client(client, setup_client)
    schema_setup = []
    if create_fields:
        for field, kind in ((FOOTAGE_FIELD, "footage"), (TIMECODE_FIELD, "timecode"), *URL_TEMPLATE_VALUE_FIELDS):
            ensure_asset_field(setup, field, kind)
            if isinstance(client, RestShotgun):
                schema_setup.append({"method": "ensure_asset_field", "kwargs": {"name": field, "kind": kind}})
        for field, template in URL_TEMPLATES.items():
            ensure_url_template_field(setup, field, template)
            if isinstance(client, RestShotgun):
                schema_setup.append({"method": "ensure_asset_field", "kwargs": {
                    "name": field, "kind": "url_template", "template": template,
                }})
    previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
    shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
    try:
        return _capture_field_type_mutations(client, private_values, setup, schema_setup)
    finally:
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous


def _capture_field_type_mutations(
    client: Shotgun, private_values: list[str | None], setup: Shotgun, setup_actions: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Run the field type capture steps with client entity trimming already disabled."""
    steps: list[dict[str, Any]] = CaptureCases()
    trace = _ACTIVE_REQUEST_TRACE.get()

    def unique_value(kind: str) -> str:
        """Create a distinct synthetic code or UUID and retain its replay identity."""
        value = uuid4().hex[:6] if kind == "code" else uuid4().hex
        if isinstance(client, RestShotgun) and trace:
            trace.remember_synthetic_value(value, kind)
        return value

    def section(*records: dict[str, Any]) -> NoteMutationRecorder:
        """Start placeholders for one group of steps, sharing the step list.

        Each group only replaces the IDs of its own records, so a small site ID
        can't hide a number in another group's messages, such as a password
        length limit.
        """
        part = NoteMutationRecorder(client)
        part.steps = steps
        for record in records:
            part.remember(record)
        return part

    recorder = section()

    def create_setup(
        entity_type: str, data: dict[str, Any], return_fields: list[str] | None = None,
    ) -> dict[str, Any]:
        """Create a setup record through RPC and keep the fields used later."""
        return recorder.create_setup(setup, setup_actions, entity_type, data, return_fields, link_only=False)

    def run(label: str, action: Callable[[], Any], **kwargs: Any) -> Any:
        """Attach pending setup to the first case that needs it."""
        result = recorder.run(label, action, **kwargs)
        if setup_actions and trace:
            steps[-1]["setup"] = trace.normalize(setup_actions)
            setup_actions.clear()
        return result

    site_records: list[dict[str, Any]] = []
    project = create_setup("Project", {"name": f"fake-sg field type capture {uuid4().hex}"})
    try:
        asset = create_setup("Asset", {"project": project, "code": "field types"})
        task = create_setup("Task", {"project": project, "content": "field types", "entity": asset})

        def find_asset(filters: list[Any], fields: list[str]) -> Any:
            """Read the capture Asset with extra filters."""
            return client.find("Asset", [["id", "is", asset["id"]], *filters], fields)

        for index, value in enumerate(FOOTAGE_WRITES):
            run(f"footage_{index}", lambda value=value: client.update("Asset", asset["id"], {FOOTAGE_FIELD: value}))
        run("footage_read", lambda: find_asset([], [FOOTAGE_FIELD]))
        for label, value in (("string", "x"), ("invalid", "10-20"), ("int32", 2**31), ("int64", 2**70), ("class", True)):
            run(f"footage_create_{label}", lambda value=value: recorder.create(
                "Asset", {"project": project, "code": "footage create", FOOTAGE_FIELD: value},
            ))
        updated = setup.update("Asset", asset["id"], {FOOTAGE_FIELD: 165})
        if isinstance(client, RestShotgun):
            setup_actions.append({
                "method": "update", "kwargs": {
                    "entity_type": "Asset", "entity_id": asset["id"], "data": {FOOTAGE_FIELD: 165},
                }, "result": updated,
            })
        for index, condition in enumerate(FOOTAGE_FILTERS):
            run(f"footage_filter_{index}", lambda condition=condition: find_asset(
                [[FOOTAGE_FIELD, *condition]], [FOOTAGE_FIELD],
            ))
        run("footage_order", lambda: client.find(
            "Asset", [["project", "is", project]], [FOOTAGE_FIELD],
            order=[{"field_name": FOOTAGE_FIELD, "direction": "desc"}],
        ))
        for label, value in (("integer", 10), ("float", 10.5), ("string", "10"), ("int32", 2**31), ("none", None), ("negative", -7)):
            run(f"timecode_{label}", lambda value=value: client.update("Asset", asset["id"], {TIMECODE_FIELD: value}))
        run("timecode_create_float", lambda: client.create(
            "Asset", {"project": project, "code": "timecode create", TIMECODE_FIELD: 2.5},
        ))
        run("dotted_values", lambda: client.find(
            "Task", [["id", "is", task["id"]]], [f"entity.Asset.{TIMECODE_FIELD}", f"entity.Asset.{FOOTAGE_FIELD}"],
        ))
        for label, condition in (
            ("timecode", [f"entity.Asset.{TIMECODE_FIELD}", "is", -7]),
            ("footage", [f"entity.Asset.{FOOTAGE_FIELD}", "is", 165]),
            ("footage_text", [f"entity.Asset.{FOOTAGE_FIELD}", "is", "10-05"]),
        ):
            run(f"dotted_filter_{label}", lambda condition=condition: client.find(
                "Task", [["id", "is", task["id"]], condition], ["content"],
            ))

        # URL templates are filled from each record on read, can't be written,
        # filtered, summarized, or grouped, and sorts on them are ignored.
        url_asset = create_setup("Asset", {
            "project": project, "code": "url a&b<c>\"d'e f/g?h#i%j+k", "description": "x > y",
            "sg_status_list": "ip", FOOTAGE_FIELD: 165, TIMECODE_FIELD: -7, "sg_fake_sg_float": 1.5,
            "sg_fake_sg_currency": 2.25, "sg_fake_sg_checkbox": True, "sg_fake_sg_date": "2024-02-03",
            "sg_fake_sg_date_time": datetime(2024, 2, 3, 4, 5, 6),
        })
        url_fields = list(URL_TEMPLATES)
        run("url_template_schema", lambda: client.schema_field_read("Asset", URL_TEMPLATE_FIELD))
        run("url_template_read", lambda: client.find_one("Asset", [["id", "is", url_asset["id"]]], url_fields))
        run("url_template_read_unset", lambda: client.find_one("Asset", [["id", "is", asset["id"]]], url_fields))
        run("url_template_create", lambda: recorder.create(
            "Asset", {"project": project, "code": "url create"}, url_fields,
        ))
        run("url_template_order", lambda: client.find(
            "Asset", [["project", "is", project]], ["code"],
            order=[{"field_name": URL_TEMPLATE_FIELD, "direction": "desc"}],
        ))
        run("url_template_dotted", lambda: client.find(
            "Task", [["id", "is", task["id"]]], [f"entity.Asset.{URL_TEMPLATE_FIELD}"],
        ))
        for label, value in (("text", "x"), ("null", None)):
            run(f"url_template_update_{label}", lambda value=value: client.update(
                "Asset", url_asset["id"], {URL_TEMPLATE_FIELD: value},
            ))
        run("url_template_create_value", lambda: recorder.create(
            "Asset", {"project": project, "code": "url value", URL_TEMPLATE_FIELD: "x"},
        ))
        run("url_template_batch", lambda: client.batch([{
            "request_type": "update", "entity_type": "Asset", "entity_id": url_asset["id"],
            "data": {URL_TEMPLATE_FIELD: "x"},
        }]))
        for label, condition in (
            ("is_null", ["is", None]), ("is", ["is", "x"]), ("contains", ["contains", "x"]), ("in", ["in", ["x"]]),
        ):
            run(f"url_template_filter_{label}", lambda condition=condition: find_asset(
                [[URL_TEMPLATE_FIELD, *condition]], ["code"],
            ))
        run("url_template_dotted_filter", lambda: client.find(
            "Task", [["id", "is", task["id"]], [f"entity.Asset.{URL_TEMPLATE_FIELD}", "is", None]], ["content"],
        ))
        run("url_template_summarize", lambda: client.summarize(
            "Asset", [["project", "is", project]], [{"field": URL_TEMPLATE_FIELD, "type": "count"}],
        ))
        run("url_template_grouping", lambda: client.summarize(
            "Asset", [["project", "is", project]], [{"field": "id", "type": "count"}],
            grouping=[{"field": URL_TEMPLATE_FIELD, "type": "exact", "direction": "asc"}],
        ))

        # Status codes are unique, even among retired ones, and limited to six
        # characters, so each run uses a random code and records a placeholder.
        icon = setup.find_one("Icon", [["name", "is", "Active"]], ["name"])
        if icon is None:
            raise RuntimeError("The reference site has no Active icon for the synthetic Status")
        if isinstance(client, RestShotgun) and trace:
            trace.remember_entity(icon, "Icon")
            setup_actions.append({
                "method": "find_one", "kwargs": {
                    "entity_type": "Icon", "filters": [["name", "is", "Active"]], "fields": ["name"],
                }, "result": icon,
            })
        recorder = section(icon, project)
        status = None

        def create_status() -> dict[str, Any]:
            """Create the capture Status and hide its random code in the result."""
            nonlocal status
            status = recorder.create("Status", {
                "code": unique_value("code"), "name": "fake-sg color", "icon": icon, "bg_color": "1,2,3",
            }, ["bg_color"])
            return dict(status, code="<code>")

        run("status_create", create_status)
        if status:
            site_records.append(status)
            for index, value in enumerate(COLOR_WRITES):
                run(f"status_color_{index}", lambda value=value: client.update("Status", status["id"], {"bg_color": value}))
            run("status_color_read", lambda: client.find_one("Status", [["id", "is", status["id"]]], ["bg_color"]))
        run("status_create_invalid", lambda: recorder.create(
            "Status", {"code": unique_value("code"), "name": "fake-sg bad color", "icon": icon, "bg_color": "red"},
        ))
        for value in ("001,002,003", " 1,2,3 "):
            run(f"project_color_{value.strip()}", lambda value=value: client.update("Project", project["id"], {"color": value}))

        recorder = section()
        license = run("serializable_create", lambda: recorder.create("RvLicense", {"meta": {"a": 1}}, ["meta"]))
        if license:
            site_records.append(license)
            for index, value in enumerate(SERIALIZABLE_WRITES):
                run(f"serializable_{index}", lambda value=value: client.update("RvLicense", license["id"], {"meta": value}))
            run("serializable_read", lambda: client.find_one("RvLicense", [["id", "is", license["id"]]], ["meta"]))
            run("serializable_filter", lambda: client.find("RvLicense", [["meta", "is", None]], ["meta"]))
        run("serializable_create_list", lambda: site_records.append(
            recorder.create("RvLicense", {"meta": [1]}, ["meta"])) or site_records[-1],
        )

        recorder = section(project)
        note = None
        for index, value in enumerate(JSONB_CREATES):
            created = run(f"jsonb_create_{index}", lambda value=value: recorder.create(
                "Note", {"project": project, "subject": "jsonb", "meta": value}, ["meta"],
            ))
            note = note or created
        if note:
            run("jsonb_read", lambda: client.find_one("Note", [["id", "is", note["id"]]], ["meta"]))
            run("jsonb_update", lambda: client.update("Note", note["id"], {"meta": {"a": 1}}))

        recorder = section(project)
        user = create_setup("HumanUser", {
            "login": f"fake-sg-{unique_value('uuid')}", "name": "Fake Password",
            "email": f"{unique_value('uuid')}@example.com",
            "password_proxy": "first-pass",
        }, ["password_proxy"])
        site_records.append(user)
        run("password_read", lambda: client.find_one("HumanUser", [["id", "is", user["id"]]], ["password_proxy"]))
        for index, value in enumerate(PASSWORD_UPDATES):
            run(f"password_{index}", lambda value=value: client.update("HumanUser", user["id"], {"password_proxy": value}))
        for index, value in enumerate(PASSWORD_CREATES):
            run(f"password_create_{index}", lambda value=value: site_records.append(recorder.create("HumanUser", {
                "login": f"fake-sg-{unique_value('uuid')}", "name": "Fake Password",
                "email": f"{unique_value('uuid')}@example.com",
                "password_proxy": value,
            }, ["password_proxy"])) or site_records[-1])
        unset = create_setup("HumanUser", {
            "login": f"fake-sg-{unique_value('uuid')}", "name": "Fake No Password",
            "email": f"{unique_value('uuid')}@example.com",
        }, ["password_proxy"])
        site_records.append(unset)
        run("password_unset", lambda: client.find_one("HumanUser", [["id", "is", unset["id"]]], ["password_proxy"]))
        password_note = create_setup("Note", {"project": project, "subject": "password", "user": user})
        run("password_dotted", lambda: client.find_one(
            "Note", [["id", "is", password_note["id"]]], ["user.HumanUser.password_proxy"],
        ))
        run("password_batch", lambda: client.batch([{
            "request_type": "update", "entity_type": "HumanUser", "entity_id": user["id"],
            "data": {"password_proxy": "ab"},
        }]))

        for label, entity_type, path in (
            ("password", "HumanUser", "password_proxy"),
            ("password_dotted", "Note", "user.HumanUser.password_proxy"),
            ("serializable", "Project", "tracking_settings"),
            ("url", "Version", "sg_uploaded_movie"),
            ("summary", "Asset", "open_notes_count"),
            ("calculated", "Task", "workload"),
        ):
            run(f"unfilterable_{label}", lambda entity_type=entity_type, path=path: client.find(
                entity_type, [[path, "is", None]], ["id"], limit=1,
            ))
        check_public_data(steps, private_values)
        return steps
    finally:
        try:
            deleted = setup.delete("Project", project["id"])
            if isinstance(client, RestShotgun) and trace and steps:
                steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                    "method": "delete", "kwargs": {"entity_type": "Project", "entity_id": project["id"]},
                    "result": deleted,
                }]))
        finally:
            for record in site_records:
                deleted = setup.delete(record["type"], record["id"])
                if isinstance(client, RestShotgun) and trace and steps:
                    steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                        "method": "delete", "kwargs": {"entity_type": record["type"], "entity_id": record["id"]},
                        "result": deleted,
                    }]))


CALCULATED_FIELD = "sg_fake_sg_calculated"
# Value fields the calculated formulas read, created on Asset when missing.
CALCULATED_VALUE_FIELDS: tuple[tuple[str, str], ...] = (
    ("sg_fake_sg_number", "number"), ("sg_fake_sg_percent", "percent"),
    ("sg_fake_sg_duration", "duration"), *URL_TEMPLATE_VALUE_FIELDS,
)
# The site's archive label formula, rewritten for the synthetic Asset number field.
ARCHIVE_LABEL_FORMULA = (
    'Concat(UPPER({project.Project.code}), "-", IF({sg_fake_sg_number}<10,"000",'
    'IF({sg_fake_sg_number}<100,"00",IF({sg_fake_sg_number}<1000,"0",""))),{sg_fake_sg_number})'
)
# Asset formulas: how CONCAT prints each value type, and dotted fields through `project`.
ASSET_CALCULATED_FORMULAS: tuple[tuple[str, str], ...] = (
    ("archive_label", ARCHIVE_LABEL_FORMULA),
    ("number", "{sg_fake_sg_number}"),
    ("number_plus_one", "{sg_fake_sg_number} + 1"),
    ("concat_number", 'CONCAT("n", {sg_fake_sg_number})'),
    ("concat_float", 'CONCAT("n", {sg_fake_sg_float})'),
    ("concat_currency", 'CONCAT("n", {sg_fake_sg_currency})'),
    ("concat_percent", 'CONCAT("n", {sg_fake_sg_percent})'),
    ("concat_duration", 'CONCAT("n", {sg_fake_sg_duration})'),
    ("concat_checkbox", 'CONCAT("n", {sg_fake_sg_checkbox})'),
    ("concat_date", 'CONCAT("n", {sg_fake_sg_date})'),
    ("concat_date_time", 'CONCAT("n", {sg_fake_sg_date_time})'),
    ("concat_text", 'CONCAT("n", {description})'),
    ("concat_status", 'CONCAT("n", {sg_status_list})'),
    ("concat_list", 'CONCAT("n", {sg_asset_type})'),
    ("concat_link", 'CONCAT("n", {project})'),
    ("concat_literal_integer", 'CONCAT("n", 7)'),
    ("concat_literal_float", 'CONCAT("n", 2.5)'),
    ("concat_number_sum", 'CONCAT("n", {sg_fake_sg_number} + 1)'),
    ("concat_number_product", 'CONCAT("n", {sg_fake_sg_number} * 2)'),
    ("concat_number_quotient", 'CONCAT("n", {sg_fake_sg_number} / 2)'),
    ("concat_negated_number", 'CONCAT("n", -{sg_fake_sg_number})'),
    ("concat_if_number", 'CONCAT("n", IF({sg_fake_sg_checkbox}, {sg_fake_sg_number}, 0))'),
    ("concat_len", 'CONCAT("n", LEN({description}))'),
    ("concat_to_days", 'CONCAT("n", TO_DAYS({sg_fake_sg_duration}))'),
    ("concat_comparison", 'CONCAT("n", {sg_fake_sg_number} < 10)'),
    ("concat_unknown_field", 'CONCAT("n", {sg_fake_sg_missing})'),
    ("concat_integer_sum", 'CONCAT("n", {sg_fake_sg_number} + {sg_fake_sg_number})'),
    ("concat_integer_difference", 'CONCAT("n", {sg_fake_sg_number} - {sg_fake_sg_number})'),
    ("concat_integer_product", 'CONCAT("n", {sg_fake_sg_number} * {sg_fake_sg_number})'),
    ("concat_integer_quotient", 'CONCAT("n", {sg_fake_sg_number} / {sg_fake_sg_number})'),
    ("concat_currency_sum", 'CONCAT("n", {sg_fake_sg_currency} + 1)'),
    ("concat_percent_sum", 'CONCAT("n", {sg_fake_sg_percent} + 1)'),
    ("concat_duration_sum", 'CONCAT("n", {sg_fake_sg_duration} + {sg_fake_sg_duration})'),
    ("concat_if_literal_first", 'CONCAT("n", IF({sg_fake_sg_checkbox}, 0, {sg_fake_sg_number}))'),
    ("concat_if_float", 'CONCAT("n", IF({sg_fake_sg_checkbox}, {sg_fake_sg_float}, {sg_fake_sg_number}))'),
    ("if_mixed_types", 'IF({sg_fake_sg_checkbox}, "yes", 1)'),
    ("if_number_branches", "IF({sg_fake_sg_checkbox}, {sg_fake_sg_number}, 2.5)"),
    ("negated_number", "-{sg_fake_sg_number}"),
    ("negated_literal", "-1"),
    ("subtract_from_literal", "1 - {sg_fake_sg_number}"),
    ("bare_float", "{sg_fake_sg_float}"),
    ("bare_currency", "{sg_fake_sg_currency}"),
    ("bare_percent", "{sg_fake_sg_percent}"),
    ("bare_duration", "{sg_fake_sg_duration}"),
    ("bare_checkbox", "{sg_fake_sg_checkbox}"),
    ("bare_date", "{sg_fake_sg_date}"),
    ("bare_date_time", "{sg_fake_sg_date_time}"),
    ("bare_text", "{description}"),
    ("bare_status", "{sg_status_list}"),
    ("bare_list", "{sg_asset_type}"),
    ("bare_link", "{project}"),
    ("bare_unknown_field", "{sg_fake_sg_missing}"),
    ("text_plus_number", '{description} + 1'),
    ("comparison", "{sg_fake_sg_number} < 10"),
    ("dotted_code", "{project.Project.code}"),
    ("dotted_upper", "UPPER({project.Project.code})"),
    ("dotted_name", 'CONCAT({project.Project.name}, "!")'),
    ("dotted_len", "LEN({project.Project.code})"),
    ("dotted_missing_field", "{project.Project.sg_fake_sg_missing}"),
    ("dotted_wrong_type", "{project.Shot.code}"),
    ("dotted_is_empty", "IS_EMPTY({project.Shot.code})"),
    # Leave the archive label in place for the Task formulas that read it.
    ("archive_label_again", ARCHIVE_LABEL_FORMULA),
)
# Task formulas: dotted fields through the polymorphic `entity` link and more hops.
TASK_CALCULATED_FORMULAS: tuple[tuple[str, str], ...] = (
    ("dotted_text", "{entity.Asset.code}"),
    ("dotted_number", "{entity.Asset.sg_fake_sg_number}"),
    ("dotted_number_sum", "{entity.Asset.sg_fake_sg_number} + 1"),
    ("dotted_concat_number", 'CONCAT("n", {entity.Asset.sg_fake_sg_number})'),
    ("dotted_float_product", "{entity.Asset.sg_fake_sg_float} * 2"),
    ("dotted_duration_days", "TO_DAYS({entity.Asset.sg_fake_sg_duration})"),
    ("dotted_date", "{entity.Asset.sg_fake_sg_date}"),
    ("dotted_date_add", "{entity.Asset.sg_fake_sg_date} + 1"),
    ("dotted_checkbox", 'IF({entity.Asset.sg_fake_sg_checkbox}, "yes", "no")'),
    ("dotted_two_hops", "UPPER({entity.Asset.project.Project.code})"),
    ("dotted_calculated", "{entity.Asset.sg_fake_sg_calculated}"),
    ("dotted_wrong_type", "{entity.Shot.code}"),
    ("dotted_is_empty", "IS_EMPTY({entity.Asset.code})"),
    ("dotted_unset_link", "{step.Step.code}"),
    ("dotted_project", "{project.Project.code}"),
)


def ensure_calculated_field(client: Shotgun, entity_type: str) -> None:
    """Create the synthetic ``sg_fake_sg_calculated`` field on one entity type when it is missing."""
    schema = client.schema_field_read(entity_type)
    if CALCULATED_FIELD not in schema:
        created = client.schema_field_create(
            entity_type, "calculated", "Fake SG calculated", {"calculated_function": "1"},
        )
        if created != CALCULATED_FIELD:
            raise ValueError(f"Unexpected synthetic field name: {created}")
        schema = client.schema_field_read(entity_type, CALCULATED_FIELD)
    if schema[CALCULATED_FIELD]["data_type"]["value"] != "calculated":
        raise ValueError(f"Existing synthetic field {entity_type}.{CALCULATED_FIELD} has the wrong data type")


def capture_calculated_field_queries(
    client: Shotgun, private_values: list[str | None],
) -> list[dict[str, Any]]:
    """Capture the values calculated fields return for formulas over each field type.

    It makes sure Asset has the synthetic value fields and Asset and Task have
    a synthetic ``sg_fake_sg_calculated`` field, then sets that field to each
    formula in turn with ``schema_field_update`` and records the renderer the
    server picks and the value it returns for every capture record. The Asset
    formulas cover how ``CONCAT`` prints each type and dotted fields through
    the Project link; the Task formulas follow its ``entity`` link, including
    a missing link, a link of another type, and a dotted calculated field.
    The fields stay on the site; the capture Project and records are retired.
    """
    for name, kind in CALCULATED_VALUE_FIELDS:
        ensure_asset_field(client, name, kind)
    for entity_type in ("Asset", "Task"):
        ensure_calculated_field(client, entity_type)
    recorder = NoteMutationRecorder(client)
    project = recorder.create("Project", {
        "name": f"fake-sg calculated capture {uuid4().hex}", "code": "fake-sg calc",
    })
    records: list[dict[str, Any]] = []
    try:
        full = recorder.create("Asset", {
            "project": project, "code": "full", "description": "Mixed Case", "sg_status_list": "ip",
            "sg_asset_type": "Character", "sg_fake_sg_number": 7, "sg_fake_sg_float": 2.5,
            "sg_fake_sg_currency": 1234.5, "sg_fake_sg_percent": 15, "sg_fake_sg_duration": 600,
            "sg_fake_sg_checkbox": True, "sg_fake_sg_date": "2035-05-07",
            "sg_fake_sg_date_time": datetime(2035, 5, 7, 12, 30, tzinfo=timezone.utc),
        })
        large = recorder.create("Asset", {
            "project": project, "code": "large", "sg_fake_sg_number": 1234567,
            "sg_fake_sg_float": 1234567.125, "sg_fake_sg_currency": -3.0, "sg_fake_sg_percent": 0,
            "sg_fake_sg_duration": 0, "sg_fake_sg_checkbox": False,
        })
        negative = recorder.create("Asset", {
            "project": project, "code": "negative", "sg_fake_sg_number": -1234, "sg_fake_sg_float": -0.5,
        })
        boundary = recorder.create("Asset", {
            "project": project, "code": "boundary", "sg_fake_sg_number": 1000, "sg_fake_sg_float": 0.1234567,
            "sg_fake_sg_currency": 0.005, "sg_fake_sg_percent": 100, "sg_fake_sg_duration": 480,
            "sg_fake_sg_checkbox": True,
        })
        empty = recorder.create("Asset", {"project": project, "code": "empty"})
        assets = [full, large, negative, boundary, empty]
        tasks = [
            recorder.create("Task", {"project": project, "content": "full", "entity": full}),
            recorder.create("Task", {"project": project, "content": "large", "entity": large}),
            recorder.create("Task", {"project": project, "content": "empty", "entity": empty}),
            recorder.create("Task", {"project": project, "content": "unlinked"}),
        ]
        records = assets + tasks

        def evaluate(entity_type: str, formula: str, targets: list[dict[str, Any]]) -> dict[str, Any]:
            """Set the calculated formula, then read its renderer and each record's value."""
            updated = client.schema_field_update(entity_type, CALCULATED_FIELD, {"calculated_function": formula})
            properties = client.schema_field_read(entity_type, CALCULATED_FIELD)[CALCULATED_FIELD]["properties"]
            values = [
                client.find_one(entity_type, [["id", "is", target["id"]]], [CALCULATED_FIELD])[CALCULATED_FIELD]
                for target in targets
            ]
            return {
                "formula": formula, "updated": updated,
                "renderer": properties["renderer"]["value"], "values": values,
            }

        for label, formula in ASSET_CALCULATED_FORMULAS:
            recorder.run(f"asset/{label}", lambda formula=formula: evaluate("Asset", formula, assets))
        for label, formula in TASK_CALCULATED_FORMULAS:
            recorder.run(f"task/{label}", lambda formula=formula: evaluate("Task", formula, tasks))
    finally:
        for record in reversed(records):
            client.delete(record["type"], record["id"])
        client.delete("Project", project["id"])
    check_public_data(recorder.steps, private_values)
    return recorder.steps


def capture_mutation_defaults(
    client: Shotgun, seed: dict[str, Any], private_values: list[str | None],
) -> list[dict[str, Any]]:
    """Capture built-in defaults from disposable records, including read-only fields."""
    project = seed["entities"]["secondary_project"]
    cases = (
        ("Project", {"name": "mutation default project"}, ["archived", "is_template"]),
        ("Asset", {"project": project, "code": "mutation defaults"}, ["sg_keep", "sg_fake_sg_checkbox"]),
        ("Asset", {"project": project, "code": "explicit mutation defaults", "sg_keep": True},
         ["sg_keep", "sg_fake_sg_checkbox"]),
        ("Task", {"project": project, "content": "mutation defaults"},
         ["pinned", "dependency_violation", "milestone", "color"]),
        ("Version", {"project": project, "code": "mutation defaults"}, ["flagged"]),
        ("Note", {"project": project, "subject": "mutation defaults"}, ["client_note"]),
    )
    observations = CaptureCases() if isinstance(client, RestShotgun) else []
    for kind, data, fields in cases:
        entity = client.create(kind, data, return_fields=fields)
        try:
            observations.append({
                "entity_type": kind, "data": data, "fields": fields,
                "values": {field: entity[field] for field in fields},
            })
        finally:
            client.delete(kind, entity["id"])
    if isinstance(observations, CaptureCases):
        observations.finish_rest_teardown()
    check_public_data(observations, private_values)
    return observations


def capture_mutations(
    client: Shotgun, seed: dict[str, Any], private_values: list[str | None],
) -> list[dict[str, Any]]:
    """Capture mutation results and faults on disposable records in the secondary project."""
    project = seed["entities"]["secondary_project"]
    steps = CaptureCases()
    asset: dict[str, Any] | None = None
    shot: dict[str, Any] | None = None

    def run(label: str, method: str, kwargs: dict[str, Any]) -> Any:
        """Record one source result or its explicit API fault."""
        record: dict[str, Any] = {"label": label, "method": method, "kwargs": kwargs}
        try:
            result = getattr(client, method)(**kwargs)
        except AuthenticationFault:
            raise
        except Fault as error:
            record.update(outcome="error", error={"type": type(error).__name__, "message": str(error)})
            result = None
        else:
            record.update(outcome="result", result=result)
        check_public_data(record, private_values)
        steps.append(record)
        return result

    try:
        shot = client.create("Shot", {"project": project, "code": "mutation target"})
        asset = run("create", "create", {
            "entity_type": "Asset",
            "data": {"project": project, "code": "mutation asset"},
            "return_fields": ["sg_fake_sg_checkbox", "sg_fake_sg_text", "sg_status_list"],
        })
        if asset is None:
            raise RuntimeError("Could not create the synthetic mutation asset")
        seed["mutation_shot"] = entity_link(shot)
        seed["mutation_asset"] = entity_link(asset)
        entity_id = asset["id"]
        for label, data in (
            ("create_invalid_checkbox", {"sg_fake_sg_checkbox": None}),
            ("create_invalid_number", {"sg_fake_sg_number": "bad"}),
            ("create_invalid_text", {"sg_fake_sg_text": 123}),
            ("create_unknown_field", {"sg_does_not_exist": 1}),
            ("create_invalid_list", {"sg_fake_sg_list": "not-valid"}),
            ("create_invalid_status", {"sg_status_list": "not-valid"}),
            ("create_invalid_link", {"sg_fake_sg_entity": {"type": "Asset", "id": -1}}),
            ("create_invalid_multi_link", {"shots": [{"type": "Shot", "id": -1}]}),
            ("create_null_multi", {"shots": None}),
            ("create_integer_multi", {"shots": 1}),
            ("create_string_multi", {"shots": "text"}),
        ):
            unexpected = run(label, "create", {
                "entity_type": "Asset",
                "data": {"project": project, "code": "invalid create", **data},
            })
            if unexpected is not None:
                client.delete("Asset", unexpected["id"])
                raise RuntimeError(f"Expected {label} to fail")
        for label, kind, data in (
            ("create_invalid_entity_type", "ActionMenuItem", {"title": "invalid create", "entity_type": 1}),
            ("create_invalid_color", "Project", {"name": "invalid create", "color": 1}),
            ("create_invalid_color_format", "Project", {"name": "invalid create", "color": "blue"}),
            ("create_invalid_color_range", "Project", {"name": "invalid create", "color": "256,2,3"}),
            ("create_invalid_serializable", "Project", {"name": "invalid create", "tracking_settings": 1}),
            ("create_invalid_serializable_array", "Project", {"name": "invalid create", "tracking_settings": []}),
            ("create_invalid_task_color", "Task", {"project": project, "content": "invalid create", "color": "bad"}),
        ):
            unexpected = run(label, "create", {"entity_type": kind, "data": data})
            if unexpected is not None:
                client.delete(kind, unexpected["id"])
                raise RuntimeError(f"Expected {label} to fail")
        for label, data in (
            ("update_text", {"sg_fake_sg_text": "mutation"}),
            ("update_null", {"sg_fake_sg_text": None}),
            ("update_list", {"sg_fake_sg_list": "Alpha"}),
            ("invalid_list", {"sg_fake_sg_list": "invalid synthetic value"}),
            ("invalid_checkbox_null", {"sg_fake_sg_checkbox": None}),
            ("invalid_checkbox_integer", {"sg_fake_sg_checkbox": 0}),
            ("invalid_multi_null", {"shots": None}),
            ("invalid_multi_integer", {"shots": 1}),
            ("invalid_single_link", {"sg_fake_sg_entity": {"type": "Asset", "id": -1}}),
            ("invalid_number_type", {"sg_fake_sg_number": "not-a-number"}),
            ("invalid_float_integer", {"sg_fake_sg_float": 1}),
            ("invalid_currency_integer", {"sg_fake_sg_currency": 1}),
            ("invalid_percent_fraction", {"sg_fake_sg_percent": 1.5}),
            ("invalid_text_type", {"sg_fake_sg_text": 123}),
            ("invalid_status", {"sg_status_list": "not-valid"}),
            ("invalid_date_format", {"sg_fake_sg_date": "2026-02-30"}),
            ("invalid_datetime_format", {"sg_fake_sg_date_time": "not-a-date"}),
            ("duration_fraction", {"sg_fake_sg_duration": -1.9}),
            ("datetime_offset", {"sg_fake_sg_date_time": "2026-02-01T04:30:45+02:30"}),
            ("datetime_calendar_overflow", {"sg_fake_sg_date_time": "2026-02-30T00:00:00Z"}),
            ("datetime_clear", {"sg_fake_sg_date_time": None}),
            ("url_default_name", {"sg_creative_brief": {"url": "https://example.invalid/test"}}),
            ("url_named", {"sg_creative_brief": {
                "url": "https://example.invalid/test", "name": "Example", "content_type": "text/plain",
            }}),
            ("url_ignored_link_type", {"sg_creative_brief": {
                "url": "https://example.invalid/test", "link_type": "local",
            }}),
            ("url_empty_metadata", {"sg_creative_brief": {
                "url": "https://example.invalid/test", "name": "", "content_type": "",
            }}),
            ("url_clear", {"sg_creative_brief": None}),
        ):
            run(label, "update", {"entity_type": "Asset", "entity_id": entity_id, "data": data})
        run("missing_project", "create", {
            "entity_type": "Asset", "data": {"code": "missing project"},
        })
        for mode, links in (
            ("set", [entity_link(shot)]), ("add", [entity_link(shot)]),
            ("remove", [entity_link(shot)]), ("set", [entity_link(shot)]),
        ):
            run(f"shots_{mode}_{len(steps)}", "update", {
                "entity_type": "Asset", "entity_id": entity_id, "data": {"shots": links},
                "multi_entity_update_modes": {"shots": mode},
            })
        def batch_update(data: dict[str, Any]) -> dict[str, Any]:
            """Describe one synthetic asset update for a batch request."""
            return {"request_type": "update", "entity_type": "Asset", "entity_id": entity_id, "data": data}

        run("batch_success", "batch", {"requests": [
            batch_update({"sg_fake_sg_text": "batch first"}),
            batch_update({"sg_fake_sg_text": "batch committed"}),
        ]})
        run("batch_failure", "batch", {"requests": [
            batch_update({"sg_fake_sg_text": "batch rolled back"}),
            batch_update({"sg_fake_sg_list": "invalid synthetic value"}),
        ]})
        run("batch_after_failure", "find_one", {
            "entity_type": "Asset", "filters": [["id", "is", entity_id]],
            "fields": ["sg_fake_sg_text"],
        })
        run("batch_create_failure", "batch", {"requests": [
            batch_update({"sg_fake_sg_text": "create batch rolled back"}),
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": project, "code": "invalid batch create", "sg_fake_sg_list": "not-valid"}},
        ]})
        run("batch_after_create_failure", "find_one", {
            "entity_type": "Asset", "filters": [["id", "is", entity_id]],
            "fields": ["sg_fake_sg_text"],
        })
        for label, method, ident in (
            ("delete", "delete", entity_id), ("delete_again", "delete", entity_id),
            ("revive", "revive", entity_id), ("revive_again", "revive", entity_id),
            ("delete_missing", "delete", -1), ("revive_missing", "revive", -1),
        ):
            run(label, method, {"entity_type": "Asset", "entity_id": ident})
    finally:
        try:
            if asset is not None:
                client.delete("Asset", asset["id"])
        finally:
            if shot is not None:
                client.delete("Shot", shot["id"])
    steps.finish_rest_teardown()
    return steps


def saved_filter_updates(client: Shotgun, record_id: int) -> list[Any]:
    """Capture each SavedFilter update, retaining REST faults as explicit outcomes."""
    results = []
    for value in ({"nested": [1, None]}, [], [1, 2], None):
        try:
            results.append(client.update("SavedFilter", record_id, {"filters": value})["filters"])
        except AuthenticationFault:
            raise
        except Fault as error:
            if not isinstance(client, RestShotgun):
                raise
            results.append({"outcome": "error", "type": type(error).__name__, "message": str(error)})
    return results


def capture_relationship_mutations(
    client: Shotgun, seed: dict[str, Any], private_values: list[str | None],
    setup_client: Shotgun | None = None,
) -> dict[str, Any]:
    """Capture disposable reverse, connection, and dependent-retirement observations."""
    project = seed["entities"]["secondary_project"]
    created: list[dict[str, Any]] = []
    trace = _ACTIVE_REQUEST_TRACE.get()
    timeline = CaptureObservationTimeline(trace)
    saved_setup = client
    if isinstance(client, RestShotgun):
        if setup_client is None or isinstance(setup_client, RestShotgun):
            raise ValueError("REST SavedFilter setup requires a JSON-RPC client")
        saved_setup = setup_client

    def record_case_requests(case_names: list[str], sequence: int) -> None:
        """Record named observations and the state changes that precede them."""
        timeline.record_case(case_names, sequence)

    def create(kind: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a synthetic entity and remember it for cleanup."""
        if trace and trace.rest and kind == "SavedFilter":
            timeline.collect_gap(trace.sequence)
        entity = (saved_setup if kind == "SavedFilter" else client).create(kind, data)
        if trace and trace.rest and kind == "SavedFilter":
            timeline.record_rpc({
                "method": "create", "kwargs": {"entity_type": kind, "data": data},
                "result": entity,
            })
        created.append(entity)
        return entity

    def read(entity: dict[str, Any], fields: list[str], retired: bool = False) -> dict[str, Any] | None:
        """Read a disposable entity in the requested retirement state."""
        return client.find_one(
            entity["type"], [["id", "is", entity["id"]]], fields,
            retired_only=retired, include_archived_projects=True,
        )

    def fault_message(method: str, **kwargs: Any) -> str:
        """Capture a required source fault without masking authentication errors."""
        try:
            getattr(client, method)(**kwargs)
        except AuthenticationFault:
            raise
        except Fault as error:
            return str(error)
        raise RuntimeError(f"Synthetic {method} unexpectedly succeeded")

    def wait_for_timestamp_boundary() -> None:
        """Separate updates and retirements that must occur in different seconds."""
        sleep(1.1)
        if trace and trace.rest:
            timeline.collect_gap(trace.sequence)
            timeline.pending.append({"method": "wait_for_timestamp_boundary", "kwargs": {}})

    try:
        timestamp_initial_sequence = trace.sequence if trace else 0
        parent = create("Asset", {"project": project, "code": "relationship mutation parent"})
        timestamps = read(parent, ["created_at", "updated_at"])
        timestamp_initial = timestamps["created_at"] is not None and timestamps["created_at"] == timestamps["updated_at"]
        record_case_requests(["timestamp_initial"], timestamp_initial_sequence)
        wait_for_timestamp_boundary()
        timestamp_unchanged_sequence = trace.sequence if trace else 0
        client.update("Asset", parent["id"], {"code": "relationship mutation parent"})
        timestamp_unchanged = read(parent, ["updated_at"])["updated_at"] == timestamps["updated_at"]
        record_case_requests(["timestamp_unchanged"], timestamp_unchanged_sequence)
        timestamp_changed_sequence = trace.sequence if trace else 0
        client.update("Asset", parent["id"], {"code": "relationship mutation parent changed"})
        timestamp_changed = read(parent, ["updated_at"])["updated_at"] > timestamps["updated_at"]
        record_case_requests(["timestamp_changed"], timestamp_changed_sequence)
        generated_sequence = trace.sequence if trace else 0
        generated = create("Asset", {"project": project})
        generated_code = read(generated, ["code"])["code"]
        generated_default = generated_code == f"New Asset {generated['id']}"
        record_case_requests(["generated_identifier"], generated_sequence)
        batch_create_sequence = trace.sequence if trace else 0
        batch_create_error = fault_message("batch", requests=[
            {"request_type": "create", "entity_type": "Asset",
             "data": {"project": project, "code": "sequence rolled back"}},
            {"request_type": "update", "entity_type": "Asset", "entity_id": generated["id"],
             "data": {"sg_fake_sg_list": "invalid synthetic value"}},
        ])
        record_case_requests(["batch_create_failure"], batch_create_sequence)
        after_rollback_sequence = trace.sequence if trace else 0
        after_rollback = create("Asset", {"project": project, "code": "sequence after rollback"})
        failed_create_consumes_id = after_rollback["id"] == generated["id"] + 2
        record_case_requests(["failed_create_consumes_id"], after_rollback_sequence)
        child = create("Asset", {"project": project, "code": "relationship mutation child"})
        shot = create("Shot", {"project": project, "code": "relationship mutation shot"})
        reverse_assigned_sequence = trace.sequence if trace else 0
        client.update("Asset", parent["id"], {"sg_assets": [entity_link(child)]})
        child_link = read(child, ["sg_fake_sg_entity"])["sg_fake_sg_entity"]
        reverse_assigned = child_link is not None and child_link["id"] == parent["id"]
        record_case_requests(["reverse_assigned"], reverse_assigned_sequence)
        retired_target_sequence = trace.sequence if trace else 0
        client.delete("Asset", parent["id"])
        child_hidden = read(child, ["sg_fake_sg_entity"])["sg_fake_sg_entity"] is None
        record_case_requests(["retired_target_is_null"], retired_target_sequence)
        retired_owner_sequence = trace.sequence if trace else 0
        reverse_retired = read(parent, ["sg_assets"], retired=True)["sg_assets"]
        reverse_visible_on_retired_owner = any(link["id"] == child["id"] for link in reverse_retired)
        record_case_requests(["retired_owner_reverse_visible"], retired_owner_sequence)
        client.revive("Asset", parent["id"])
        reverse_cleared_sequence = trace.sequence if trace else 0
        client.update("Asset", parent["id"], {"sg_assets": []})
        reverse_cleared = read(child, ["sg_fake_sg_entity"])["sg_fake_sg_entity"] is None
        record_case_requests(["reverse_cleared"], reverse_cleared_sequence)
        connection_data = {"asset": entity_link(parent), "shot": entity_link(shot)}
        first = create("AssetShotConnection", connection_data)
        duplicate_connection_sequence = trace.sequence if trace else 0
        duplicate_error = fault_message("create", entity_type="AssetShotConnection", data=connection_data)
        record_case_requests(["duplicate_connection_error"], duplicate_connection_sequence)
        client.delete("AssetShotConnection", first["id"])
        replacement_sequence = trace.sequence if trace else 0
        second = create("AssetShotConnection", connection_data)
        record_case_requests(["replacement_has_new_id"], replacement_sequence)
        duplicate_revive_sequence = trace.sequence if trace else 0
        revive_error = fault_message("revive", entity_type="AssetShotConnection", entity_id=first["id"])
        record_case_requests(["duplicate_revive_error"], duplicate_revive_sequence)
        client.delete("AssetShotConnection", second["id"])
        original_revived_sequence = trace.sequence if trace else 0
        original_revived = client.revive("AssetShotConnection", first["id"])
        record_case_requests(["original_connection_revived"], original_revived_sequence)
        task = create("Task", {"project": project, "content": "relationship mutation task", "entity": entity_link(parent)})
        task_colors_sequence = trace.sequence if trace else 0
        task_colors = [
            client.update("Task", task["id"], {"color": value})["color"]
            for value in ("red", "001,002,003", "pipeline_step")
        ]
        record_case_requests(["task_colors"], task_colors_sequence)
        task_color_errors_sequence = trace.sequence if trace else 0
        task_color_errors = [
            fault_message("update", entity_type="Task", entity_id=task["id"], data={"color": value})
            for value in (None, "256,2,3", "1, 2, 3")
        ]
        record_case_requests(["task_color_errors"], task_color_errors_sequence)
        action = create("ActionMenuItem", {"title": "synthetic mutation action"})
        action_type_sequence = trace.sequence if trace else 0
        action_type = client.update("ActionMenuItem", action["id"], {"entity_type": "Asset"})["entity_type"]
        record_case_requests(["action_type"], action_type_sequence)
        invalid_action_type_sequence = trace.sequence if trace else 0
        invalid_action_type = fault_message(
            "update", entity_type="ActionMenuItem", entity_id=action["id"],
            data={"entity_type": "NotAnEntity"},
        ).startswith("API update() CRUD ERROR #5: Update failed for [ActionMenuItem.entity_type]: 'NotAnEntity' is not a valid entity type.")
        record_case_requests(["invalid_action_type"], invalid_action_type_sequence)
        tracking_project = create("Project", {"name": "synthetic mutation tracking"})
        settings = {"nested": {"enabled": True}, "values": [1, None]}
        tracking_settings_sequence = trace.sequence if trace else 0
        tracking_settings = client.update(
            "Project", tracking_project["id"], {"tracking_settings": settings},
        )["tracking_settings"]
        record_case_requests(["tracking_settings"], tracking_settings_sequence)
        tracking_error_sequence = trace.sequence if trace else 0
        tracking_error = fault_message(
            "update", entity_type="Project", entity_id=tracking_project["id"],
            data={"tracking_settings": []},
        )
        record_case_requests(["tracking_error"], tracking_error_sequence)
        saved = create("SavedFilter", {"code": "synthetic mutation filter", "entity_type": "Asset"})
        saved_filters_sequence = trace.sequence if trace else 0
        saved_filters = saved_filter_updates(client, saved["id"])
        record_case_requests(["saved_filters"], saved_filters_sequence)
        saved_filter_error_sequence = trace.sequence if trace else 0
        saved_filter_error = fault_message(
            "update", entity_type="SavedFilter", entity_id=saved["id"], data={"filters": "invalid"},
        )
        record_case_requests(["saved_filter_error"], saved_filter_error_sequence)
        cascade_project = create("Project", {"name": "synthetic cascade project"})
        cascade_asset = create("Asset", {"project": cascade_project, "code": "project cascade asset"})
        retired_asset = create("Asset", {"project": cascade_project, "code": "project cascade retired"})
        cascade_shot = create("Shot", {"project": cascade_project, "code": "project cascade shot"})
        retired_task = create("Task", {
            "project": cascade_project, "content": "project cascade task", "entity": entity_link(cascade_asset),
        })
        cascade_version = create("Version", {
            "project": cascade_project, "code": "project cascade version", "entity": entity_link(cascade_asset),
        })
        cascade_note = create("Note", {
            "project": cascade_project, "subject": "project cascade note", "note_links": [entity_link(cascade_asset)],
        })
        cascade_entities = (cascade_asset, retired_asset, cascade_shot, retired_task, cascade_version, cascade_note)
        client.delete("Asset", retired_asset["id"])
        client.delete("Task", retired_task["id"])
        wait_for_timestamp_boundary()
        project_retired_sequence = trace.sequence if trace else 0
        client.delete("Project", cascade_project["id"])
        project_retired = [read(entity, [], retired=True) is not None for entity in cascade_entities]
        record_case_requests(["project_retired"], project_retired_sequence)
        project_revived_sequence = trace.sequence if trace else 0
        client.revive("Project", cascade_project["id"])
        project_revived = [read(entity, []) is not None for entity in cascade_entities]
        record_case_requests(["project_revived"], project_revived_sequence)
        version = create("Version", {"project": project, "code": "relationship mutation version", "entity": entity_link(parent)})
        note = create("Note", {"project": project, "subject": "relationship mutation note", "note_links": [entity_link(parent)]})
        dependent_retired_sequence = trace.sequence if trace else 0
        client.delete("Asset", parent["id"])
        dependent_retired = [read(entity, [], retired=True) is not None for entity in (task, version, note)]
        record_case_requests(["dependent_retired"], dependent_retired_sequence)
        dependent_revived_sequence = trace.sequence if trace else 0
        client.revive("Asset", parent["id"])
        dependent_revived = [read(entity, []) is not None for entity in (task, version, note)]
        record_case_requests(["dependent_revived"], dependent_revived_sequence)
        observations = {
            "generated_identifier": generated_default,
            "failed_create_consumes_id": failed_create_consumes_id,
            "batch_create_failure": batch_create_error.startswith("API batch() request with index 1 failed."),
            "timestamp_initial": timestamp_initial,
            "timestamp_unchanged": timestamp_unchanged,
            "timestamp_changed": timestamp_changed,
            "reverse_assigned": reverse_assigned,
            "retired_target_is_null": child_hidden,
            "retired_owner_reverse_visible": reverse_visible_on_retired_owner,
            "reverse_cleared": reverse_cleared,
            "duplicate_connection_error": duplicate_error,
            "replacement_has_new_id": first["id"] != second["id"],
            "duplicate_revive_error": revive_error.replace(f"id={first['id']}", "id=<connection>"),
            "original_connection_revived": original_revived,
            "dependent_retired": dependent_retired,
            "dependent_revived": dependent_revived,
            "task_colors": task_colors,
            "task_color_errors": task_color_errors,
            "action_type": action_type,
            "invalid_action_type": invalid_action_type,
            "tracking_settings": tracking_settings,
            "tracking_error": tracking_error,
            "saved_filters": saved_filters,
            "saved_filter_error": saved_filter_error,
            "project_retired": project_retired,
            "project_revived": project_revived,
        }
        if trace and trace.rest:
            observations = trace.normalize(observations)
        check_public_data(observations, private_values)
        return observations
    finally:
        for entity in reversed(created):
            if trace and trace.rest and entity["type"] == "SavedFilter":
                timeline.collect_gap(trace.sequence)
                deleted = saved_setup.delete(entity["type"], entity["id"])
                timeline.record_rpc({
                    "method": "delete",
                    "kwargs": {"entity_type": entity["type"], "entity_id": entity["id"]},
                    "result": deleted,
                })
            else:
                client.delete(entity["type"], entity["id"])
        timeline.finish("dependent_revived")


def save_query_results(path: Path, query_results: dict[str, Any]) -> None:
    """Save completed query results atomically so interrupted captures keep the old file."""
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary: Path | None = None
    try:
        with NamedTemporaryFile(dir=path.parent, delete=False) as stream:
            temporary = Path(stream.name)
            pickle.dump(query_results, stream, protocol=4)
        os.replace(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def print_query_results(query_results: dict[str, Any]) -> None:
    """Show each query's filters, result count or fault, and elapsed time."""
    queries = query_results["queries"]
    for index, query in enumerate(queries, start=1):
        kwargs = query["kwargs"]
        print(
            f"\n[{index}/{len(queries)}] {query['method']} "
            f"{kwargs['entity_type']} ({query['query_id']})"
        )
        print(f"  Filter operator: {kwargs['filter_operator']}")
        print("  Filters:")
        print(indent(pformat(kwargs["filters"], sort_dicts=False, width=100), "    "))
        if query["outcome"] == "error":
            error = query["error"]
            result = f"ERROR ({error['type']}): {error['message']}"
        elif query["method"] == "find":
            result = str(len(query["result"]))
        else:
            result = str(int(query["result"] is not None))
        print(f"  Results: {result} | Time: {query['elapsed_seconds']:.6f} s")


def capture_summarize_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture summarize() aggregations, groupings, nested groupings, dotted fields, and faults."""
    previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
    shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
    try:
        return _capture_summarize_queries(client, private_values, setup_client)
    finally:
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous


def _capture_summarize_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None,
) -> list[dict[str, Any]]:
    """Run summarize() capture steps with client entity trimming disabled."""
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    recorder = NoteMutationRecorder(client)
    run = recorder.run

    def create(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a setup record and return only its type and ID."""
        return recorder.create_setup(setup, setup_actions, entity_type, data)

    prefix = f"fsgsum{uuid4().hex}"
    project = create("Project", {"name": f"{prefix}_proj"})
    archived_project = create("Project", {"name": f"{prefix}_arch", "archived": True})
    scope = [["project", "is", project]]
    created_extra: list[dict[str, Any]] = []
    try:
        seq_b = create("Sequence", {"project": project, "code": f"{prefix}_seqB"})
        seq_a = create("Sequence", {"project": project, "code": f"{prefix}_seqA"})
        tag1 = create("Tag", {"name": f"{prefix}_tag1"})
        tag2 = create("Tag", {"name": f"{prefix}_tag2"})
        created_extra.extend([tag1, tag2])

        shot1 = create("Shot", {
            "project": project, "code": f"{prefix}_B_sh010", "sg_sequence": seq_b,
            "sg_status_list": "ip", "sg_cut_duration": 15, "description": "alpha",
            "tags": [tag1, tag2],
        })
        shot2 = create("Shot", {
            "project": project, "code": f"{prefix}_A_sh020", "sg_sequence": seq_b,
            "sg_status_list": "fin", "sg_cut_duration": 25, "description": "beta",
            "tags": [tag1],
        })
        shot3 = create("Shot", {
            "project": project, "code": f"{prefix}_a_sh030", "sg_sequence": seq_a,
            "sg_status_list": "wtg", "sg_cut_duration": 105, "description": None,
            "tags": [],
        })
        shot4 = create("Shot", {
            "project": project, "code": f"{prefix}_1_sh040", "sg_sequence": None,
            "sg_status_list": None, "sg_cut_duration": None, "description": None,
        })
        shot_retired = create("Shot", {
            "project": project, "code": f"{prefix}_retired", "sg_status_list": "ip",
            "sg_cut_duration": 999,
        })
        retired = setup.delete("Shot", shot_retired["id"])
        if isinstance(client, RestShotgun):
            setup_actions.append({
                "method": "delete", "kwargs": {"entity_type": "Shot", "entity_id": shot_retired["id"]},
                "result": retired,
            })
        create("Shot", {
            "project": archived_project, "code": f"{prefix}_arch_shot",
            "sg_status_list": "ip", "sg_cut_duration": 500,
        })

        asset1 = create("Asset", {
            "project": project, "code": f"{prefix}_a1",
            "sg_asset_type": "Character", "sg_status_list": "fin",
        })
        create("Asset", {
            "project": project, "code": f"{prefix}_a2",
            "sg_asset_type": "Prop", "sg_status_list": "fin",
        })
        create("Asset", {
            "project": project, "code": f"{prefix}_a3",
            "sg_asset_type": None, "sg_status_list": None,
        })

        create("Task", {
            "project": project, "content": f"{prefix}_t1", "entity": shot1,
            "sg_status_list": "ip", "est_in_mins": 480, "start_date": "2026-01-05",
            "due_date": "2026-01-05", "milestone": True,
        })
        create("Task", {
            "project": project, "content": f"{prefix}_t2", "entity": shot1,
            "sg_status_list": "fin", "est_in_mins": 240, "start_date": "2026-01-06",
            "due_date": "2026-01-06", "milestone": False,
        })
        create("Task", {
            "project": project, "content": f"{prefix}_t3", "entity": asset1,
            "sg_status_list": "wtg", "est_in_mins": 2400, "start_date": "2026-02-15",
            "due_date": "2026-02-15", "milestone": True,
        })
        create("Task", {
            "project": project, "content": f"{prefix}_t4", "entity": None,
            "sg_status_list": None, "est_in_mins": 5000, "start_date": "2026-04-20",
            "due_date": "2026-04-20", "milestone": False,
        })
        create("Task", {
            "project": project, "content": f"{prefix}_t5", "entity": shot2,
            "sg_status_list": "ip", "est_in_mins": None, "start_date": None,
            "due_date": None, "milestone": False,
        })

        create("Version", {
            "project": project, "code": f"{prefix}_v1", "entity": shot1,
            "sg_frames_aspect_ratio": 1.333333,
        })
        create("Version", {
            "project": project, "code": f"{prefix}_v2", "entity": shot1,
            "sg_frames_aspect_ratio": 2.35,
        })
        create("Version", {
            "project": project, "code": f"{prefix}_v3", "entity": shot1,
            "sg_frames_aspect_ratio": None,
        })

        # Scalar and numeric summaries
        for stype in ("record_count", "count", "sum", "minimum", "maximum", "average"):
            run(f"sum/shot_num/{stype}", lambda st=stype: client.summarize(
                "Shot", scope, [{"field": "sg_cut_duration", "type": st}],
            ))
        for stype in ("record_count", "count", "sum", "minimum", "maximum", "average"):
            run(f"sum/ver_float/{stype}", lambda st=stype: client.summarize(
                "Version", scope, [{"field": "sg_frames_aspect_ratio", "type": st}],
            ))
        for stype in ("record_count", "count", "sum", "minimum", "maximum", "average"):
            run(f"sum/task_dur/{stype}", lambda st=stype: client.summarize(
                "Task", scope, [{"field": "est_in_mins", "type": st}],
            ))

        # Date, checkbox, text, status_list, and list summaries
        for stype in ("record_count", "count", "earliest", "latest"):
            run(f"sum/task_date/{stype}", lambda st=stype: client.summarize(
                "Task", scope, [{"field": "due_date", "type": st}],
            ))
        for stype in ("record_count", "checked", "unchecked"):
            run(f"sum/task_chk/{stype}", lambda st=stype: client.summarize(
                "Task", scope, [{"field": "milestone", "type": st}],
            ))
        for stype in ("record_count", "count"):
            run(f"sum/shot_text/{stype}", lambda st=stype: client.summarize(
                "Shot", scope, [{"field": "description", "type": st}],
            ))
        run("sum/shot_status_list_mixed", lambda: client.summarize(
            "Shot", scope, [{"field": "sg_status_list", "type": "status_list"}],
        ))
        run("sum/asset_status_list_all_fin", lambda: client.summarize(
            "Asset", scope, [{"field": "sg_status_list", "type": "status_list"}],
        ))
        run("sum/shot_status_pct_ip", lambda: client.summarize(
            "Shot", scope, [{"field": "sg_status_list", "type": "status_percentage", "value": "ip"}],
        ))
        run("sum/shot_status_pctf_ip", lambda: client.summarize(
            "Shot", scope, [{"field": "sg_status_list", "type": "status_percentage_as_float", "value": "ip"}],
        ))
        run("sum/asset_list_pct", lambda: client.summarize(
            "Asset", scope, [{"field": "sg_asset_type", "type": "percentage", "value": "Character"}],
        ))
        run("sum/multi_fields", lambda: client.summarize(
            "Task", scope, [
                {"field": "id", "type": "record_count"},
                {"field": "est_in_mins", "type": "sum"},
                {"field": "due_date", "type": "latest"},
                {"field": "milestone", "type": "checked"},
            ],
        ))
        run("sum/empty_summaries", lambda: client.summarize("Shot", scope, []))

        # Empty result set behavior
        empty_scope = scope + [["code", "is", "no_match_ever"]]
        for etype, field_name, stype, extra in (
            ("Shot", "id", "record_count", {}),
            ("Shot", "sg_cut_duration", "sum", {}),
            ("Shot", "sg_cut_duration", "average", {}),
            ("Shot", "sg_cut_duration", "minimum", {}),
            ("Shot", "sg_cut_duration", "maximum", {}),
            ("Shot", "sg_status_list", "status_list", {}),
            ("Shot", "sg_status_list", "status_percentage", {"value": "ip"}),
            ("Shot", "sg_status_list", "status_percentage_as_float", {"value": "ip"}),
            ("Version", "sg_frames_aspect_ratio", "sum", {}),
            ("Version", "sg_frames_aspect_ratio", "average", {}),
            ("Task", "due_date", "earliest", {}),
            ("Task", "milestone", "checked", {}),
            ("Task", "milestone", "unchecked", {}),
        ):
            spec = {"field": field_name, "type": stype, **extra}
            run(f"sum/empty/{etype}/{field_name}/{stype}", lambda e=etype, s=spec: client.summarize(
                e, empty_scope, [s],
            ))

        # Archived project toggle
        prefix_filter = [["code", "starts_with", prefix]]
        run("sum/archived/include", lambda: client.summarize(
            "Shot", prefix_filter, [{"field": "id", "type": "record_count"}],
            include_archived_projects=True,
        ))
        run("sum/archived/exclude", lambda: client.summarize(
            "Shot", prefix_filter, [{"field": "id", "type": "record_count"}],
            include_archived_projects=False,
        ))

        # Grouping across field types, buckets, directions, multi-entity, nested, dotted
        for label, etype, summaries, grouping in (
            ("text_exact_asc", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "code", "type": "exact", "direction": "asc"}]),
            ("text_exact_desc", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "code", "type": "exact", "direction": "desc"}]),
            ("text_firstletter", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "code", "type": "firstletter", "direction": "asc"}]),
            ("num_exact_asc", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "sg_cut_duration", "type": "exact", "direction": "asc"}]),
            ("num_exact_desc", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "sg_cut_duration", "type": "exact", "direction": "desc"}]),
            ("num_tens", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "sg_cut_duration", "type": "tens", "direction": "asc"}]),
            ("num_hundreds", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "sg_cut_duration", "type": "hundreds", "direction": "asc"}]),
            ("float_exact", "Version", [{"field": "id", "type": "record_count"}], [{"field": "sg_frames_aspect_ratio", "type": "exact", "direction": "asc"}]),
            ("status_exact_asc", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "sg_status_list", "type": "exact", "direction": "asc"}]),
            ("status_exact_desc", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "sg_status_list", "type": "exact", "direction": "desc"}]),
            ("chk_asc", "Task", [{"field": "id", "type": "record_count"}], [{"field": "milestone", "type": "exact", "direction": "asc"}]),
            ("chk_desc", "Task", [{"field": "id", "type": "record_count"}], [{"field": "milestone", "type": "exact", "direction": "desc"}]),
            ("dur_exact", "Task", [{"field": "id", "type": "record_count"}], [{"field": "est_in_mins", "type": "exact", "direction": "asc"}]),
            ("dur_oneday", "Task", [{"field": "id", "type": "record_count"}], [{"field": "est_in_mins", "type": "oneday", "direction": "asc"}]),
            ("dur_fivedays", "Task", [{"field": "id", "type": "record_count"}], [{"field": "est_in_mins", "type": "fivedays", "direction": "asc"}]),
            ("date_exact_asc", "Task", [{"field": "id", "type": "record_count"}], [{"field": "due_date", "type": "exact", "direction": "asc"}]),
            ("date_exact_desc", "Task", [{"field": "id", "type": "record_count"}], [{"field": "due_date", "type": "exact", "direction": "desc"}]),
            ("date_day", "Task", [{"field": "id", "type": "record_count"}], [{"field": "due_date", "type": "day", "direction": "asc"}]),
            ("date_week", "Task", [{"field": "id", "type": "record_count"}], [{"field": "due_date", "type": "week", "direction": "asc"}]),
            ("date_month", "Task", [{"field": "id", "type": "record_count"}], [{"field": "due_date", "type": "month", "direction": "asc"}]),
            ("date_quarter", "Task", [{"field": "id", "type": "record_count"}], [{"field": "due_date", "type": "quarter", "direction": "asc"}]),
            ("date_year", "Task", [{"field": "id", "type": "record_count"}], [{"field": "due_date", "type": "year", "direction": "asc"}]),
            ("entity_exact", "Task", [{"field": "id", "type": "record_count"}], [{"field": "entity", "type": "exact", "direction": "asc"}]),
            ("entity_entitytype", "Task", [{"field": "id", "type": "record_count"}], [{"field": "entity", "type": "entitytype", "direction": "asc"}]),
            ("entity_firstletter", "Task", [{"field": "id", "type": "record_count"}], [{"field": "entity", "type": "firstletter", "direction": "asc"}]),
            ("multi_entity_tags", "Shot", [{"field": "id", "type": "record_count"}], [{"field": "tags", "type": "exact", "direction": "asc"}]),
            ("nested_2", "Task", [{"field": "id", "type": "record_count"}, {"field": "est_in_mins", "type": "sum"}], [
                {"field": "entity", "type": "entitytype", "direction": "asc"},
                {"field": "entity", "type": "exact", "direction": "asc"},
            ]),
            ("dotted_group", "Task", [{"field": "id", "type": "record_count"}], [{"field": "entity.Shot.sg_sequence", "type": "exact", "direction": "asc"}]),
        ):
            run(f"grp/{label}", lambda e=etype, s=summaries, g=grouping: client.summarize(
                e, scope, s, grouping=g,
            ))
        run("sum/dotted_field", lambda: client.summarize(
            "Task", scope, [{"field": "entity.Shot.sg_cut_duration", "type": "sum"}],
        ))

        # Validation faults
        run("fault/unknown_entity", lambda: client.summarize(
            "NoSuchEntity", [], [{"field": "id", "type": "record_count"}],
        ))
        run("fault/unknown_sum_field", lambda: client.summarize(
            "Shot", scope, [{"field": "no_such_field", "type": "record_count"}],
        ))
        duplicate = run("fault/dup_sum_field", lambda: client.summarize(
            "Shot", scope, [{"field": "id", "type": "record_count"}, {"field": "id", "type": "sum"}],
        ))
        if isinstance(client, RestShotgun) and duplicate is not None:
            shots = (shot1, shot2, shot3, shot4)
            if duplicate["summaries"]["id"] != sum(shot["id"] for shot in shots):
                raise RuntimeError("Unexpected synthetic Shot ID sum")
            tokens = [recorder.tokens[(shot["type"], shot["id"])] for shot in shots]
            expression = "<sum:" + "+".join(tokens) + ">"
            case = recorder.steps[-1]
            case["result"]["summaries"]["id"] = expression
            exchanges = [
                exchange for exchange in case.get("rest_exchanges", [])
                if exchange["request"]["path"].endswith("/_summarize")
            ]
            if len(exchanges) != 1:
                raise RuntimeError("The duplicate summary exchange was not recorded exactly once")
            exchanges[0]["response"]["body"]["data"]["summaries"]["id"] = expression
        run("fault/invalid_sum_type_num", lambda: client.summarize(
            "Shot", scope, [{"field": "sg_cut_duration", "type": "bogus"}],
        ))
        run("fault/invalid_sum_type_status", lambda: client.summarize(
            "Shot", scope, [{"field": "sg_status_list", "type": "count"}],
        ))
        run("fault/missing_pct_value", lambda: client.summarize(
            "Shot", scope, [{"field": "sg_status_list", "type": "status_percentage"}],
        ))
        run("fault/entity_count", lambda: client.summarize(
            "Shot", scope, [{"field": "sg_sequence", "type": "count"}],
        ))
        run("fault/unknown_grp_field", lambda: client.summarize(
            "Shot", scope, [{"field": "id", "type": "record_count"}],
            grouping=[{"field": "no_such_field", "type": "exact", "direction": "asc"}],
        ))
        run("fault/invalid_grp_type", lambda: client.summarize(
            "Shot", scope, [{"field": "id", "type": "record_count"}],
            grouping=[{"field": "sg_cut_duration", "type": "bogus", "direction": "asc"}],
        ))
        run("fault/invalid_grp_dir", lambda: client.summarize(
            "Shot", scope, [{"field": "id", "type": "record_count"}],
            grouping=[{"field": "code", "type": "exact", "direction": "sideways"}],
        ))
        run("fault/missing_grp_dir", lambda: client.summarize(
            "Shot", scope, [{"field": "id", "type": "record_count"}],
            grouping=[{"field": "code", "type": "exact"}],
        ))
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[0]["setup"] = trace.normalize(setup_actions)
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        for item in created_extra:
            setup.delete(item["type"], item["id"])
        setup.delete("Project", archived_project["id"])
        setup.delete("Project", project["id"])


def scoped_short_rest_text_search(
    client: RestShotgun, synthetic_ids: set[tuple[str, int]], captured_matches: list[dict[str, Any]],
) -> dict[str, Any]:
    """Keep the short-text probe's unrelated site records out of the capture."""
    recorder = REST_EXCHANGE_RECORDER.get()

    def redact(exchange: dict[str, Any]) -> None:
        """Discard source search results while retaining synthetic-only metadata reads."""
        if exchange["request"]["path"].endswith("/_text_search"):
            body = exchange["response"].get("body")
            if not isinstance(body, dict) or not isinstance(body.get("data"), list):
                raise ValueError("Short REST text search returned invalid results")
            captured_matches.extend(
                item for item in body["data"]
                if isinstance(item, dict) and (item.get("type"), item.get("id")) in synthetic_ids
            )
            exchange["response"]["body"] = "<site-data>"
        if recorder is not None:
            recorder(exchange)

    token = REST_EXCHANGE_RECORDER.set(redact) if recorder is not None else None
    try:
        result = client._text_search("ab", {"Shot": []}, allowed_records=synthetic_ids)
    finally:
        if token is not None:
            REST_EXCHANGE_RECORDER.reset(token)
    matches = [
        match for match in result["matches"]
        if (match["type"], match["id"]) in synthetic_ids
    ]
    if len(matches) != len(synthetic_ids):
        raise RuntimeError("The short REST text search did not return its synthetic records")
    return {**result, "matches": matches}


def capture_text_search_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture text_search() matching, links, filtering, project scoping, limits, and faults."""
    previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
    shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
    try:
        return _capture_text_search_queries(client, private_values, setup_client)
    finally:
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous


def _capture_text_search_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None,
) -> list[dict[str, Any]]:
    """Run text_search() capture steps with client entity trimming disabled."""
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    recorder = NoteMutationRecorder(client)
    run = recorder.run

    def create(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a setup record and return only its type and ID."""
        return recorder.create_setup(setup, setup_actions, entity_type, data)

    prefix = f"fsgtxt{uuid4().hex}"
    proj1 = create("Project", {"name": f"{prefix}_ProjAlpha"})
    proj2 = create("Project", {"name": f"{prefix}_ProjBeta"})
    proj_arch = create("Project", {"name": f"{prefix}_ProjArch", "archived": True})
    created_extra: list[dict[str, Any]] = []
    try:
        seq1 = create("Sequence", {"project": proj1, "code": f"{prefix}_SeqOne", "sg_status_list": "ip"})
        sh1 = create("Shot", {
            "project": proj1, "code": f"{prefix}_ShotBunny", "sg_sequence": seq1,
            "sg_status_list": "ip", "description": f"{prefix}_desc_only",
        })
        create("Shot", {"project": proj2, "code": f"{prefix}_ShotFox", "sg_status_list": "fin"})
        create("Shot", {"project": proj_arch, "code": f"{prefix}_ShotArch", "sg_status_list": "ip"})
        sh_ret = create("Shot", {"project": proj1, "code": f"{prefix}_ShotRetired", "sg_status_list": "ip"})
        retired = setup.delete("Shot", sh_ret["id"])
        if isinstance(client, RestShotgun):
            setup_actions.append({
                "method": "delete", "kwargs": {"entity_type": "Shot", "entity_id": sh_ret["id"]},
                "result": retired,
            })

        asset1 = create("Asset", {
            "project": proj1, "code": f"{prefix}_AssetBunny",
            "sg_asset_type": "Character", "sg_status_list": "ip",
        })
        create("Asset", {
            "project": proj1, "code": f"{prefix}_AssetProp",
            "sg_asset_type": "Prop", "sg_status_list": "wtg",
        })
        create("Task", {"project": proj1, "content": f"{prefix}_TaskAnim", "entity": sh1, "sg_status_list": "ip"})
        create("Task", {"project": proj1, "content": f"{prefix}_TaskModel", "entity": asset1, "sg_status_list": "fin"})
        create("Task", {"project": proj1, "content": f"{prefix}_TaskOrphan", "sg_status_list": "wtg"})
        create("Version", {"project": proj1, "code": f"{prefix}_Ver001", "entity": sh1, "sg_status_list": "rev"})
        create("Note", {"project": proj1, "subject": f"{prefix}_NotePub", "note_links": [sh1], "sg_status_list": "opn"})
        create("Note", {
            "project": proj1, "subject": f"{prefix}_NoteDraft",
            "publish_status": "draft", "note_links": [sh1],
        })
        tag1 = create("Tag", {"name": f"{prefix}_TagOne"})
        created_extra.append(tag1)
        short_match = (
            create("Shot", {"project": proj1, "code": "ab"})
            if isinstance(client, RestShotgun) else None
        )

        all_types = {
            "Project": [], "Sequence": [], "Shot": [], "Asset": [],
            "Task": [], "Version": [], "Note": [], "Tag": [],
        }

        def sort_matches(result: dict[str, Any]) -> dict[str, Any]:
            """Sort matches deterministically by (type, name, id) for cross-server comparison."""
            return {
                "terms": result["terms"],
                "matches": sorted(
                    result["matches"],
                    key=lambda m: (m["type"], m["name"], m["id"]),
                ),
            }

        run("ts/all_by_prefix", lambda: sort_matches(client.text_search(prefix, all_types)))
        run("ts/case_upper", lambda: sort_matches(client.text_search(prefix.upper(), all_types)))
        run("ts/multi_word", lambda: sort_matches(client.text_search(f"{prefix} bunny", all_types)))
        run("ts/linked_entity", lambda: sort_matches(
            client.text_search(f"{prefix}_ShotBunny", {"Task": [], "Version": [], "Note": []}),
        ))
        run("ts/desc_only_none", lambda: client.text_search(f"{prefix}_desc_only", {"Shot": []}))
        run("ts/proj1_only", lambda: sort_matches(
            client.text_search(prefix, all_types, project_ids=[proj1["id"]]),
        ))
        run("ts/proj2_only", lambda: sort_matches(
            client.text_search(prefix, all_types, project_ids=[proj2["id"]]),
        ))
        run("ts/proj_arch_explicit", lambda: sort_matches(
            client.text_search(prefix, {"Shot": [], "Project": []}, project_ids=[proj_arch["id"]]),
        ))
        run("ts/with_filters", lambda: sort_matches(client.text_search(
            prefix,
            {
                "Asset": [["sg_asset_type", "is", "Character"]],
                "Shot": [["sg_status_list", "is", "fin"]],
            },
        )))
        run("ts/limit_0", lambda: client.text_search(prefix, all_types, limit=0))
        run("ts/limit_2_count", lambda: {
            "terms": (r := client.text_search(prefix, all_types, limit=2))["terms"],
            "count": len(r["matches"]),
        })
        run("ts/html_escape", lambda: client.text_search(f'{prefix} "q"&<x>', {"Shot": []}))
        run("ts/fault_short_empty", lambda: client.text_search("", {"Shot": []}))
        scoped_matches: list[dict[str, Any]] = []
        run("ts/fault_short_two", lambda: (
            scoped_short_rest_text_search(client, {("Shot", short_match["id"])}, scoped_matches)
            if isinstance(client, RestShotgun) else client.text_search("ab", {"Shot": []})
        ))
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[-1]["scoped_search_matches"] = trace.normalize(scoped_matches)
        run("ts/fault_unknown_entity", lambda: client.text_search(prefix, {"NoSuchEntity": []}))
        def missing_text() -> Any:
            """Call the raw display-name RPC with its required text omitted."""
            params = {
                "text": None,
                "entity_types": {"Shot": {"logical_operator": "and", "conditions": []}},
                "project_ids": [],
                "max_results": None,
            }
            trace = _ACTIVE_REQUEST_TRACE.get()
            if trace:
                trace.record_request("_call_rpc", {
                    "method": "query_display_name_cache",
                    "params": params,
                })
            return client._call_rpc("query_display_name_cache", params)

        run("ts/fault_missing_text", missing_text)
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[0]["setup"] = trace.normalize(setup_actions)
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        for item in created_extra:
            setup.delete(item["type"], item["id"])
        setup.delete("Project", proj_arch["id"])
        setup.delete("Project", proj2["id"])
        setup.delete("Project", proj1["id"])


PAGE_FIELDS = [
    "name", "cached_display_name", "page_type", "ui_category", "default_type", "folder", "shared",
    "admin", "system_owned", "project", "entity_type", "description",
]


def capture_page_settings_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture Page creation, PageSetting.settings_json typing, and Page text_search links.

    Pages are created for ``PageHit``, which has no "Default Layouts" List page,
    so the server copies its built-in generic tree and the steps replay on any
    site. Created Pages are deleted afterwards; PageSettings can't be retired
    through the API, so they stay behind with their Page links cleared.
    Project UUIDs become ``<uuid>``. Creating a Project also creates project
    Pages on the reference site, so searches name only this capture's Pages.
    """
    previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
    shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
    try:
        return _capture_page_settings_queries(client, private_values, setup_client)
    finally:
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous


def _capture_page_settings_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None,
) -> list[dict[str, Any]]:
    """Run the Page and PageSetting capture steps with client entity trimming disabled."""
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    recorder = NoteMutationRecorder(client)
    run = recorder.run
    prefix = f"fsgpg{uuid4().hex}"
    project = recorder.create_setup(setup, setup_actions, "Project", {"name": f"{prefix}_Proj"})
    pages: list[dict[str, Any]] = []

    def create_page(label: str, data: dict[str, Any], fields: list[str] | None = None) -> Any:
        """Create a Page in one step and remember it for cleanup."""
        page = run(label, lambda: client.create("Page", data, fields or PAGE_FIELDS), creates=True)
        if page:
            pages.append(entity_link(page))
        return page

    def settings_of(page: dict[str, Any]) -> list[dict[str, Any]]:
        """Read a Page's PageSettings, checking each display name against its ID."""
        rows = client.find(
            "PageSetting", [["page", "is", page]], ["settings_json", "user", "page", "cached_display_name"],
            order=[{"field_name": "id", "direction": "asc"}],
        )
        recorder.remember(rows)
        for row in rows:
            row["cached_display_name"] = row["cached_display_name"] == f"PageSetting_{row['id']}"
        return rows

    try:
        for label, data in [
            ("page/create_missing_entity_type", {"name": f"{prefix}_none"}),
            ("page/create_null_entity_type", {"entity_type": None}),
            ("page/create_empty_entity_type", {"entity_type": ""}),
            ("page/create_integer_entity_type", {"entity_type": 5}),
            ("page/create_invalid_entity_type", {"entity_type": "NoSuchType"}),
            ("page/create_page_type", {"entity_type": "PageHit", "page_type": "canvas"}),
            ("page/create_ui_category", {"entity_type": "PageHit", "ui_category": "reports"}),
            ("page/create_default_type", {"entity_type": "PageHit", "default_type": "canvas"}),
            ("page/create_admin", {"entity_type": "PageHit", "admin": True}),
        ]:
            create_page(label, data)
        global_page = create_page("page/create_global", {"entity_type": "PageHit"})
        project_page = create_page("page/create_project", {
            "entity_type": "PageHit", "name": f"{prefix} Hits", "project": project, "shared": False,
        })
        named_page = create_page("page/create_named_global", {
            "entity_type": "PageHit", "name": f"{prefix} Hits", "folder": "synthetic",
        })
        create_page("page/create_null_name", {"entity_type": "PageHit", "name": None})
        run("page/update_entity_type", lambda: client.update("Page", global_page["id"], {"entity_type": "Version"}))
        run("page/update_page_type", lambda: client.update("Page", global_page["id"], {"page_type": "detail"}))
        run("page/global_settings", lambda: settings_of(global_page))
        run("page/project_settings", lambda: settings_of(project_page))

        def create_setting(label: str, value: Any) -> Any:
            """Create a PageSetting on the named Page with one settings_json value."""
            return run(label, lambda: client.create(
                "PageSetting", {"page": named_page, "settings_json": value},
                ["settings_json", "user"],
            ), creates=True)

        for label, value in [
            ("settings/create_hash", {"a": 1}),
            ("settings/create_integer", 5),
            ("settings/create_not_json", "not json"),
            ("settings/create_truncated", '{"a": '),
            ("settings/create_trailing", "[1, 2] x"),
            ("settings/create_blank", "  "),
            ("settings/create_document", '{"b": [1, 2.50, "x"], "a": null}'),
            ("settings/create_scalar", "5"),
        ]:
            create_setting(label, value)
        setting = create_setting("settings/create_list", "[]")
        for label, value in [
            ("settings/update_document", '{"n": "\u00e9\\u00e9", "f": 1.0, "e": 1e3, "k": [true, false]}'),
            ("settings/find_document", None),
            ("settings/update_string", '"hi"'),
            ("settings/update_blank", " "),
            ("settings/find_blank", None),
            ("settings/update_null", None),
            ("settings/update_true", True),
            ("settings/update_array", [1]),
            ("settings/update_nested_error", '{"a": {"b": [1, {"c": x}]}}'),
            ("settings/update_missing_comma", "[1 2]"),
            ("settings/update_unterminated", '["abc'),
            ("settings/update_close", '{"a":1,"b"}'),
        ]:
            if label.startswith("settings/find"):
                run(label, lambda: client.find_one(
                    "PageSetting", [["id", "is", setting["id"]]], ["settings_json"],
                ))
            else:
                run(label, lambda value=value: client.update(
                    "PageSetting", setting["id"], {"settings_json": value},
                ))
        run("settings/batch", lambda: client.batch([
            {"request_type": "update", "entity_type": "PageSetting", "entity_id": setting["id"],
             "data": {"settings_json": '{"z": 1}'}},
            {"request_type": "create", "entity_type": "PageSetting",
             "data": {"page": named_page, "settings_json": '{"y": [2]}'}},
        ]), creates=True)
        for label, condition in [
            ("settings/filter_contains", ["settings_json", "contains", "no such text"]),
            ("settings/filter_is_null", ["settings_json", "is", None]),
            ("settings/filter_is_not_null", ["settings_json", "is_not", None]),
        ]:
            run(label, lambda condition=condition: client.find(
                "PageSetting", [["page", "is", named_page], condition], ["id"],
                order=[{"field_name": "id", "direction": "asc"}],
            ), creates=True)

        def search(text: str) -> dict[str, Any]:
            """Search Pages by display name and sort the matches for comparison."""
            result = client.text_search(text, {"Page": []})
            return {"terms": result["terms"], "matches": sorted(result["matches"], key=lambda m: m["id"])}

        run("search/global", lambda: search(f"{prefix} Global"))
        run("search/project", lambda: search(f"hits {prefix}_Proj"))
        run("search/both", lambda: search(f"{prefix} hits"))
    finally:
        try:
            for page in pages:
                deleted = setup.delete("Page", page["id"])
                if isinstance(client, RestShotgun) and trace and recorder.steps:
                    recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                        "method": "delete", "kwargs": {"entity_type": "Page", "entity_id": page["id"]},
                        "result": deleted,
                    }]))
        finally:
            deleted = setup.delete("Project", project["id"])
            if isinstance(client, RestShotgun) and trace and recorder.steps:
                recorder.steps[0]["setup"] = trace.normalize(setup_actions)
                recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                    "method": "delete", "kwargs": {"entity_type": "Project", "entity_id": project["id"]},
                    "result": deleted,
                }]))

    def scrub(value: Any) -> Any:
        """Replace Project UUIDs, which the reference server keeps internally, with placeholders."""
        if isinstance(value, dict):
            return {key: scrub(item) for key, item in value.items()}
        if isinstance(value, list):
            return [scrub(item) for item in value]
        if isinstance(value, str):
            return re.sub(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b", "<uuid>", value)
        return value

    steps = recorder.steps
    for index, step in enumerate(steps):
        steps[index] = scrub(step)
        message = steps[index].get("message")
        if isinstance(message, str):
            steps[index]["message"] = re.sub(
                r"Valid entity types: .*\Z", "Valid entity types: <entity types>", message, flags=re.S,
            )
    check_public_data(steps, private_values)
    return steps


def capture_authentication_queries(client: Shotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture info(), credential checks, fault order, sudo_as_login, sessions, and stored secrets.

    Failed logins only use synthetic accounts created here or names that do not
    exist, so no real account receives a failed attempt. Session tokens are
    reduced to their shape, record IDs become placeholders, and site-specific
    info() values are recorded by type only. The client must log in with a
    password, which the capture reuses for session, precedence, and sudo checks,
    so it must be allowed to sudo (an admin role).
    """
    steps: list[dict[str, Any]] = CaptureCases()
    prefix = f"fsgauth{uuid4().hex}"
    ids: dict[int, str] = {}
    tokens: list[str] = []
    created: list[dict[str, Any]] = []

    def normalize(value: Any) -> Any:
        """Replace synthetic names, tokens, and IDs with portable placeholders."""
        if isinstance(value, dict):
            return {
                key: (
                    ids.get(item, "<id>") if key in {"id", "user_id"} and isinstance(item, int)
                    else normalize(item)
                )
                for key, item in value.items()
            }
        if isinstance(value, list):
            return [normalize(item) for item in value]
        if isinstance(value, str):
            for token in tokens:
                value = value.replace(token, "<token>")
            value = value.replace(prefix, "<synthetic>").replace(prefix.upper(), "<SYNTHETIC>")
            # Argument faults list every entity type on the site, which test schemas don't share.
            value = re.sub(r"Valid entity types:\n\[.*\]\Z", "Valid entity types:\n<entity types>", value, flags=re.S)
            if re.fullmatch(r"[0-9a-f]{32}|[0-9a-f]{64}", value):
                return f"<hex{len(value)}>"
        return value

    def connect(**settings: Any) -> Shotgun:
        """Open an unconnected client that reuses the main client's server details."""
        other = Shotgun(client.base_url, connect=False, convert_datetimes_to_utc=False, **settings)
        other._server_caps = client.server_caps
        return other

    def run(label: str, call: Any) -> Any:
        """Record one result or fault, including authentication faults."""
        trace = _ACTIVE_REQUEST_TRACE.get()
        request_sequence = trace.sequence if trace else 0
        try:
            result = call()
        except Fault as error:
            record = attach_captured_request({
                "label": label, "outcome": "error",
                "fault": type(error).__name__, "message": normalize(str(error)),
            }, request_sequence)
            steps.append(record)
            return None
        record = attach_captured_request({
            "label": label, "outcome": "result", "result": normalize(result),
        }, request_sequence)
        steps.append(record)
        return result

    def rpc(auth: Any, method: str, params: Any = None, with_params: bool = True) -> Any:
        """Send one JSON-RPC call with an exact authentication argument."""
        caller = connect(session_token="unused")
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.record_request(
                "json_rpc",
                {"auth": auth, "method_name": method, "params": params if with_params else None},
            )
        payload = {"method_name": method, "params": [] if auth is None else [auth]}
        if with_params and params is not None:
            payload["params"].append(params)
        response = caller._decode_response(*caller._make_call(
            "POST", caller.config.api_path, caller._encode_payload(payload),
            {"content-type": "application/json; charset=utf-8"},
        )[1:])
        caller._response_errors(response)
        return response.get("results", response) if isinstance(response, dict) else response

    def session(auth: dict[str, Any]) -> Any:
        """Issue a session token, remembering it so later faults can hide it."""
        result = rpc(auth, "get_session_token")
        if isinstance(result, dict) and isinstance(result.get("session_id"), str):
            tokens.append(result["session_id"])
        return result

    def lookup(other: Shotgun, entity_type: str, record: dict[str, Any]) -> Any:
        """Read one synthetic record by ID to prove a login worked."""
        return other.find_one(entity_type, [["id", "is", record["id"]]], ["id"])

    login, password = client.config.user_login, client.config.user_password
    if not (login and password):
        raise ValueError("The authentication capture needs a user login and password")
    caller_auth = {"user_login": login, "user_password": password}
    read = {
        "type": "HumanUser", "filters": {"logical_operator": "and", "conditions": []},
        "return_fields": ["id"], "paging": {"entities_per_page": 1, "current_page": 1},
        "return_only": "active",
    }
    stable_info = {
        "version", "s3_uploads_enabled", "s3_direct_uploads_enabled", "user_authentication_method",
        "analytics_site_id",
    }
    # A local reference server's host name also appears in one info key, so mask it there.
    run("info", lambda: {
        key.replace("localhost", "<host>"): value if key in stable_info else f"<{type(value).__name__}>"
        for key, value in rpc(None, "info").items()
    })
    run("missing/empty_params", lambda: rpc(None, "read"))
    run("missing/empty_auth", lambda: rpc({}, "read", read))
    run("missing/login_only", lambda: rpc({"user_login": prefix}, "read", read))
    run("missing/script_only", lambda: rpc({"script_name": prefix}, "read", read))
    run("missing/not_a_hash", lambda: rpc("text", "read", read))
    run("missing/params_as_auth", lambda: rpc(read, "read"))
    run("missing/session_request", lambda: rpc({}, "get_session_token"))
    run("unknown/login", lambda: rpc({"user_login": prefix, "user_password": "synthetic"}, "read", read))
    run("unknown/login_session", lambda: session({"user_login": prefix, "user_password": "synthetic"}))
    run("unknown/script", lambda: rpc({"script_name": prefix, "script_key": "synthetic"}, "read", read))
    run("unknown/session", lambda: rpc({"session_token": f"{prefix}tokn"}, "read", read))
    run("unknown/session_rejected", lambda: rpc(
        {"session_token": f"{prefix}tokn", "reject_if_expired": True}, "read", read,
    ))
    run("unknown/session_reissue", lambda: session({"session_token": f"{prefix}tokn"}))
    caller_session = run("caller/session", lambda: session(caller_auth))
    caller_token = caller_session["session_id"]
    run("caller/session_reissue", lambda: session({"session_token": caller_token}))
    run("caller/session_read", lambda: rpc({"session_token": caller_token}, "read", read) is not None)
    run("precedence/script_over_user", lambda: rpc(
        {**caller_auth, "script_name": prefix, "script_key": "synthetic"}, "read", read,
    ))
    run("precedence/user_over_session", lambda: rpc(
        {"user_login": prefix, "user_password": "synthetic", "session_token": caller_token}, "read", read,
    ))
    run("precedence/lone_login_uses_session", lambda: rpc(
        {"user_login": prefix, "session_token": caller_token}, "read", read,
    ) is not None)
    run("precedence/user_over_bad_session", lambda: rpc(
        {**caller_auth, "session_token": f"{prefix}tokn"}, "read", read,
    ) is not None)
    # A rejected credential loses to argument faults, but not to CRUD errors or schema reads.
    rejected_credentials = {
        "user": {"user_login": prefix, "user_password": "synthetic"},
        "script": {"script_name": prefix, "script_key": "synthetic"},
        "session": {"session_token": f"{prefix}tokn"},
    }
    for kind, auth in rejected_credentials.items():
        run(f"order/{kind}/read_arguments", lambda auth=auth: rpc(auth, "read", {"type": "HumanUser"}))
        run(f"order/{kind}/read_valid", lambda auth=auth: rpc(auth, "read", read))
    bad_user = rejected_credentials["user"]
    missing_record = {"type": "HumanUser", "id": 2_000_000_000, "fields": [{"field_name": "firstname", "value": "x"}]}
    for label, method, params in (
        ("create_unknown_type", "create", {"type": f"{prefix}Type", "fields": []}),
        ("update_arguments", "update", {"type": "HumanUser"}),
        ("update_missing_record", "update", missing_record),
        ("delete_arguments", "delete", {"type": "HumanUser"}),
        ("revive_arguments", "revive", {"type": "HumanUser"}),
        ("batch_arguments", "batch", "text"),
        ("batch_nested", "batch", [{"request_type": "update", **missing_record}]),
        ("summarize_arguments", "summarize", {"type": "HumanUser"}),
        ("text_search_arguments", "query_display_name_cache", {}),
        ("schema_read", "schema_read", {}),
        ("schema_entity_read", "schema_entity_read", {}),
        ("schema_field_read_arguments", "schema_field_read", {}),
        ("schema_field_create_arguments", "schema_field_create", {}),
        ("schema_field_update_arguments", "schema_field_update", {}),
        ("schema_field_delete_arguments", "schema_field_delete", {}),
        ("follow_arguments", "follow", {}),
        ("unfollow_arguments", "unfollow", {}),
        ("followers_arguments", "followers", {}),
        ("following_arguments", "following", {}),
        ("work_schedule_read_arguments", "work_schedule_read", {}),
        ("work_schedule_update_arguments", "work_schedule_update", {}),
        ("preferences_read_arguments", "preferences_read", {}),
        ("user_subscriptions_read", "user_subscriptions_read", {}),
    ):
        run(f"order/user/{label}", lambda method=method, params=params: rpc(bad_user, method, params))
    try:
        human_login = f"{prefix}h"
        human = run("human/create", lambda: client.create("HumanUser", {
            "login": human_login, "firstname": "Synthetic", "lastname": "Login",
            "email": f"{human_login}@example.com", "password_proxy": "first-pw",
        }, ["password_proxy", "sg_status_list"]))
        created.append(human)
        ids[human["id"]] = "<HumanUser>"
        run("human/create_short_password", lambda: client.create("HumanUser", {
            "login": f"{prefix}s", "firstname": "Synthetic", "lastname": "Short",
            "email": f"{prefix}s@example.com", "password_proxy": "ab",
        }))
        run("human/read_password", lambda: client.find_one(
            "HumanUser", [["id", "is", human["id"]]], ["password_proxy"],
        ))
        run("human/login", lambda: lookup(connect(login=human_login, password="first-pw"), "HumanUser", human))
        run("human/login_upper", lambda: lookup(
            connect(login=human_login.upper(), password="first-pw"), "HumanUser", human,
        ))
        run("human/wrong_password", lambda: lookup(
            connect(login=human_login, password="wrong-pw"), "HumanUser", human,
        ))
        run("human/empty_password", lambda: rpc(
            {"user_login": human_login, "user_password": ""}, "read", read,
        ))
        run("human/authenticate", lambda: client.authenticate_human_user(human_login, "first-pw"))
        try:
            # The default (Artist) role can't create Tags, so let the sudo target act as an admin.
            # Schemas without roles, such as fake-sg test fixtures, enforce no permissions anyway.
            admin_role = client.find_one(
                "PermissionRuleSet", [["entity_type", "is", "HumanUser"], ["code", "is", "admin"]],
            )
        except Fault:
            admin_role = None
        if admin_role:
            client.update("HumanUser", human["id"], {"permission_rule_set": admin_role})
        sudo_tag = run("sudo/create", lambda: connect(login=login, password=password, sudo_as_login=human_login).create(
            "Tag", {"name": f"{prefix}tag"}, ["created_by", "updated_by"],
        ))
        if sudo_tag:
            created.append(sudo_tag)
            ids[sudo_tag["id"]] = "<Tag>"
        run("sudo/session_upper", lambda: session({**caller_auth, "sudo_as_login": human_login.upper()}))
        for label, target in (("unknown", f"{prefix}x"), ("empty", ""), ("null", None), ("integer", 5)):
            run(f"sudo/{label}", lambda target=target: rpc({**caller_auth, "sudo_as_login": target}, "read", read))
        run("sudo/session_token", lambda: rpc({"session_token": caller_token, "sudo_as_login": human_login}, "read", read))
        run("sudo/session_token_unknown", lambda: rpc(
            {"session_token": caller_token, "sudo_as_login": f"{prefix}x"}, "read", read,
        ))
        run("sudo/rejected_password", lambda: rpc({**bad_user, "sudo_as_login": human_login}, "read", read))
        run("sudo/missing_credential", lambda: rpc({"user_login": prefix, "sudo_as_login": human_login}, "read", read))
        run("sudo/unknown_read_arguments", lambda: rpc(
            {**caller_auth, "sudo_as_login": f"{prefix}x"}, "read", {"type": "HumanUser"},
        ))
        run("sudo/unknown_missing_record", lambda: rpc(
            {**caller_auth, "sudo_as_login": f"{prefix}x"}, "update", missing_record,
        ))
        run("sudo/unknown_schema_read", lambda: rpc({**caller_auth, "sudo_as_login": f"{prefix}x"}, "schema_read", {}))
        run("human/authenticate_wrong", lambda: client.authenticate_human_user(human_login, "wrong-pw"))
        human_session = run("human/session", lambda: session({"user_login": human_login, "user_password": "first-pw"}))
        human_token = human_session["session_id"]
        run("human/update_password", lambda: client.update("HumanUser", human["id"], {"password_proxy": "second-pw"}))
        run("human/session_after_change", lambda: lookup(connect(session_token=human_token), "HumanUser", human))
        run("human/old_password", lambda: lookup(connect(login=human_login, password="first-pw"), "HumanUser", human))
        run("human/new_password", lambda: lookup(connect(login=human_login, password="second-pw"), "HumanUser", human))
        run("human/disable", lambda: client.update("HumanUser", human["id"], {"sg_status_list": "dis"}))
        run("human/disabled_login", lambda: lookup(
            connect(login=human_login, password="second-pw"), "HumanUser", human,
        ))
        run("human/disabled_wrong_password", lambda: lookup(
            connect(login=human_login, password="wrong-pw"), "HumanUser", human,
        ))
        run("human/disabled_session", lambda: lookup(connect(session_token=human_token), "HumanUser", human))
        run("human/disabled_new_session", lambda: session({"user_login": human_login, "user_password": "second-pw"}))
        run("sudo/disabled_target", lambda: rpc({**caller_auth, "sudo_as_login": human_login}, "read", read))
        run("human/retire", lambda: client.delete("HumanUser", human["id"]))
        run("human/retired_login", lambda: rpc(
            {"user_login": human_login, "user_password": "second-pw"}, "read", read,
        ))
        run("human/retired_session", lambda: rpc({"session_token": human_token}, "read", read))
        run("sudo/retired_target", lambda: rpc({**caller_auth, "sudo_as_login": human_login}, "read", read))

        script_name = f"{prefix}k"
        keyless = run("script/create_without_key", lambda: client.create(
            "ApiUser", {"firstname": f"{prefix}n"}, ["salted_password"],
        ))
        created.append(keyless)
        ids[keyless["id"]] = "<ApiUser#0>"
        run("script/read_without_key", lambda: client.find_one(
            "ApiUser", [["id", "is", keyless["id"]]], ["salted_password"],
        ))
        run("script/empty_key_login", lambda: rpc(
            {"script_name": f"{prefix}n", "script_key": ""}, "read", read,
        ))
        run("script/update_empty_key", lambda: client.update("ApiUser", keyless["id"], {"salted_password": ""}))
        run("script/update_invalid_key", lambda: client.update("ApiUser", keyless["id"], {"salted_password": "a"}))
        for label, key in (("short", "ab"), ("blank", "   "), ("long", "x" * 41), ("null", None), ("integer", 5)):
            # Short names keep these faults about the key rather than the name's length.
            run(f"script/create_{label}_key", lambda key=key, label=label: client.create(
                "ApiUser", {"firstname": f"fsgauth{label}", "salted_password": key},
            ))
        script = run("script/create", lambda: client.create(
            "ApiUser", {"firstname": script_name, "salted_password": "first-key"}, ["salted_password"],
        ))
        created.append(script)
        ids[script["id"]] = "<ApiUser#1>"
        run("script/read_key", lambda: client.find_one("ApiUser", [["id", "is", script["id"]]], ["salted_password"]))
        run("script/filter_key", lambda: client.find("ApiUser", [["salted_password", "is", "first-key"]], ["id"]))
        run("script/login", lambda: lookup(connect(script_name=script_name, api_key="first-key"), "ApiUser", script))
        run("script/login_upper", lambda: lookup(
            connect(script_name=script_name.upper(), api_key="first-key"), "ApiUser", script,
        ))
        run("script/wrong_key", lambda: lookup(connect(script_name=script_name, api_key="wrong-key"), "ApiUser", script))
        script_session = run("script/session", lambda: session({"script_name": script_name, "script_key": "first-key"}))
        script_token = script_session["session_id"]
        run("script/session_read", lambda: lookup(connect(session_token=script_token), "ApiUser", script))
        run("script/update_key", lambda: client.update("ApiUser", keyless["id"], {"salted_password": "second-key"}))
        run("script/updated_key_login", lambda: lookup(
            connect(script_name=f"{prefix}n", api_key="second-key"), "ApiUser", keyless,
        ))
        run("script/read_updated_key", lambda: client.find_one(
            "ApiUser", [["id", "is", keyless["id"]]], ["salted_password"],
        ))
        run("script/retire", lambda: client.delete("ApiUser", script["id"]))
        run("script/retired_login", lambda: rpc(
            {"script_name": script_name, "script_key": "first-key"}, "read", read,
        ))
        run("script/retired_session", lambda: rpc({"session_token": script_token}, "read", read))
    finally:
        for record in created:
            if record:
                try:
                    client.delete(record["type"], record["id"])
                except Fault:
                    pass  # Already retired by a capture step.
    check_public_data(steps, private_values)
    return steps


def capture_subscription_queries(client: Shotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture user_subscriptions_read() and user_subscriptions_create() responses.

    Shotgun only serves these methods on sites with subscription management, so
    whole raw response bodies are recorded, including fault codes. Calls are
    sent with the caller's password, a session token, a ``sudo_as_login`` to a
    synthetic (default role) user, and a rejected credential, and with valid,
    empty, and malformed parameters. The only subscription written names the
    synthetic user, which is retired afterwards. The client must log in with a
    password and be allowed to sudo.
    """
    recorder = RawRpcRecorder(client, f"fsgsub{uuid4().hex}")
    login, password = client.config.user_login, client.config.user_password
    if not (login and password):
        raise ValueError("The subscription capture needs a user login and password")
    caller_auth = {"user_login": login, "user_password": password}
    human = recorder.create("HumanUser", {
        "login": recorder.prefix, "firstname": "Synthetic", "lastname": "Subscriber",
        "email": f"{recorder.prefix}@example.com",
    })
    try:
        run, rpc = recorder.run, recorder.rpc
        run("read/no_params", lambda: rpc("user_subscriptions_read", auth=caller_auth))
        run("read/empty_params", lambda: rpc("user_subscriptions_read", {}, caller_auth))
        run("create/valid", lambda: rpc("user_subscriptions_create", {"users": [
            {"humanUserId": human["id"], "subscription": ["synthetic-a", "synthetic-b"]},
        ]}, caller_auth))
        run("read/after_create", lambda: rpc("user_subscriptions_read", auth=caller_auth))
        run("create/empty_users", lambda: rpc("user_subscriptions_create", {"users": []}, caller_auth))
        run("create/missing_users", lambda: rpc("user_subscriptions_create", {}, caller_auth))
        run("create/users_not_array", lambda: rpc("user_subscriptions_create", {"users": "text"}, caller_auth))
        run("create/invalid_subscription", lambda: rpc("user_subscriptions_create", {"users": [
            {"humanUserId": human["id"], "subscription": 5},
        ]}, caller_auth))
        run("create/unknown_user", lambda: rpc("user_subscriptions_create", {"users": [
            {"humanUserId": 2_000_000_000, "subscription": "synthetic"},
        ]}, caller_auth))
        token = rpc("get_session_token", auth=caller_auth)["session_id"]
        run("read/session", lambda: rpc("user_subscriptions_read", auth={"session_token": token}))
        sudo = {**caller_auth, "sudo_as_login": recorder.prefix}
        run("read/sudo", lambda: rpc("user_subscriptions_read", auth=sudo))
        run("create/sudo", lambda: rpc("user_subscriptions_create", {"users": []}, sudo))
        rejected = {"user_login": f"{recorder.prefix}x", "user_password": "synthetic"}
        run("read/rejected_credential", lambda: rpc("user_subscriptions_read", auth=rejected))
        run("create/rejected_credential", lambda: rpc("user_subscriptions_create", {"users": "text"}, rejected))
        # The client wrappers turn the read fault into an exception and report create as a result.
        run("client/read", client.user_subscriptions_read)
        run("client/create", lambda: client.user_subscriptions_create([
            {"humanUserId": human["id"], "subscription": None},
        ]))
    finally:
        client.delete("HumanUser", human["id"])
    check_public_data(recorder.steps, private_values)
    return recorder.steps


def capture_permission_queries(client: Shotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture how site permission rules change API results for human and script callers.

    For each caller type this copies the ``admin`` (or ``api_admin``) role into
    a synthetic role through the web permission pages, signs in a synthetic
    caller on it, and records reads, writes, and faults while editing that
    role's rules with ``/page/set_permissions``. Every role, caller, and record
    is created here and removed afterwards. Rule IDs, record IDs, and synthetic
    names become placeholders. The client must log in with a password as a
    caller allowed to edit permissions, whose session cookie the web pages use.
    """
    steps: list[dict[str, Any]] = CaptureCases()
    prefix = f"fsgperm{uuid4().hex[:12]}"
    ids: dict[tuple[str, int], str] = {}
    rules: dict[str, str] = {}
    created: list[tuple[str, int]] = []
    roles: list[int] = []
    cookie = f"_session_id={client.get_session_token()}"
    never = {"path": "id", "relation": "is", "values": [0]}
    always = {"path": "id", "relation": "is_not", "values": [0]}
    token = {"type": "HumanUser", "id": 0, "valid": "logged_in_user_token", "name": "logged_in_user_token"}

    def rule_placeholder(match: re.Match[str]) -> str:
        """Number rule IDs in the order faults first mention them."""
        return f"PermissionRule <rule#{rules.setdefault(match.group(1), str(len(rules) + 1))}>"

    def normalize(value: Any) -> Any:
        """Replace synthetic names, record IDs, and rule IDs with portable placeholders."""
        if isinstance(value, dict):
            kind = value.get("type")
            return {
                key: (
                    ids.get((kind, item), "<id>") if key == "id" and isinstance(item, int)
                    else normalize(item)
                )
                for key, item in value.items()
            }
        if isinstance(value, list):
            return [normalize(item) for item in value]
        if isinstance(value, str):
            value = re.sub(r"PermissionRule (\d+)", rule_placeholder, value)
            # Retirement-condition and project faults name the record by its ID.
            value = re.sub(
                r"Entity (\w+) (\d+)",
                lambda match: f"Entity {match.group(1)} {ids.get((match.group(1), int(match.group(2))), '<id>')}",
                value,
            )
            value = re.sub(
                r"project \[(\d+)\]",
                lambda match: f"project [{ids.get(('Project', int(match.group(1))), '<id>')}]",
                value,
            )
            return value.replace(prefix, "<synthetic>")
        return value

    def run(label: str, call: Any) -> Any:
        """Record one result or fault."""
        trace = _ACTIVE_REQUEST_TRACE.get()
        request_sequence = trace.sequence if trace else 0
        try:
            result = call()
        except Fault as error:
            record = attach_captured_request({
                "label": label, "outcome": "error", "message": normalize(str(error)),
            }, request_sequence)
            steps.append(record)
            return None
        record = attach_captured_request({
            "label": label, "outcome": "result", "result": normalize(result),
        }, request_sequence)
        steps.append(record)
        return result

    def web(path: str, data: dict[str, Any]) -> Any:
        """Post a form to a permission page with the client's session cookie."""
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.record_request(
                "http_post",
                {"path": path, "data": data, "cookie": "<session-cookie>"},
            )
        body = urlencode(data).encode()
        request = Request(f"{client.base_url}{path}", data=body, headers={"Cookie": cookie}, method="POST")
        with urlopen(request) as response:
            text = response.read().decode()
        try:
            return json.loads(text)
        except ValueError:
            return text  # Pages such as retire_permission_group reply with an empty body.

    def remember(record: dict[str, Any], label: str) -> dict[str, Any]:
        """Track a synthetic record for cleanup and give its ID a placeholder."""
        created.append((record["type"], record["id"]))
        ids[(record["type"], record["id"])] = f"<{label}>"
        return record

    try:
        for kind, template in (("HumanUser", "admin"), ("ApiUser", "api_admin")):
            short = "human" if kind == "HumanUser" else "script"
            template_id = client.find_one(
                "PermissionRuleSet", [["entity_type", "is", kind], ["code", "is", template]],
            )["id"]

            def copy(name: str, set_id: int) -> dict[str, Any]:
                """Copy a role through the web page and remember it for cleanup."""
                role = web("/permissions/new_group", {
                    "set_id": set_id, "new_name": f"{prefix} {name}", "new_description": "", "entity_type": kind,
                })["rule_set"]
                roles.append(role["set_id"])
                return role

            role = copy(short, template_id)

            def change(*changes: dict[str, Any], role: dict[str, Any] = role) -> None:
                """Apply rule changes to the synthetic role, as the permissions page does."""
                result = web("/page/set_permissions", {"permission_changes": json.dumps(
                    [{"permission_rule_set_code": role["code"], **item} for item in changes],
                )})
                if not isinstance(result, list):
                    raise ValueError(f"set_permissions failed: {result}")

            link_role = {"type": "PermissionRuleSet", "id": role["set_id"]}
            name = f"{prefix}{short[0]}"
            if kind == "HumanUser":
                caller = remember(client.create("HumanUser", {
                    "login": name, "firstname": "Synthetic", "lastname": name, "email": f"{name}@example.com",
                    "password_proxy": "synthetic-pw", "permission_rule_set": link_role,
                }), short)
                sg = Shotgun(client.base_url, login=name, password="synthetic-pw")
            else:
                caller = remember(client.create("ApiUser", {
                    "firstname": name, "salted_password": "synthetic-key", "permission_rule_set": link_role,
                }), short)
                sg = Shotgun(client.base_url, script_name=name, api_key="synthetic-key")
            me = {"type": kind, "id": caller["id"]}
            assigned = remember(client.create("Project", {"name": f"{prefix} {short} assigned"}), "assigned")
            other = remember(client.create("Project", {"name": f"{prefix} {short} other"}), "other")
            client.update(kind, caller["id"], {"projects": [assigned]})
            first = remember(client.create("Asset", {
                "project": assigned, "code": f"{prefix} first", "description": "first",
            }), "first")
            second = remember(client.create("Asset", {
                "project": other, "code": f"{prefix} second", "description": "second",
            }), "second")
            task = remember(client.create("Task", {
                "project": assigned, "content": f"{prefix} task", "entity": first,
            }), "task")
            projects = ["project", "in", [assigned, other]]
            asset_fields = ["code", "description", "project"]
            task_fields = ["entity", "entity.Asset.code", "entity.Asset.description"]

            def assets(filters: list[Any] | None = None, order: list[Any] | None = None) -> Any:
                """Read the synthetic Assets as the caller."""
                return sg.find("Asset", [projects, *(filters or [])], asset_fields,
                               order=order or [{"field_name": "id", "direction": "asc"}])

            def tasks(filters: list[Any] | None = None) -> Any:
                """Read the synthetic Task as the caller."""
                return sg.find("Task", [["id", "is", task["id"]], *(filters or [])], task_fields)

            run(f"{short}/baseline/assets", assets)
            run(f"{short}/baseline/tasks", tasks)

            change({"rule_type": "see", "entity_type": "Asset", "allow": False})
            run(f"{short}/see_entity/assets", assets)
            run(f"{short}/see_entity/tasks", tasks)
            run(f"{short}/see_entity/dotted_filter", lambda: tasks([["entity.Asset.code", "is", first["code"]]]))
            run(f"{short}/see_entity/session", lambda: Shotgun(
                client.base_url, session_token=sg.get_session_token(),
            ).find("Asset", [projects], ["code"]))
            change({"rule_type": "see", "entity_type": "Asset", "allow": True})

            change({"rule_type": "see_field", "entity_type": "Asset", "field_name": "description", "allow": False})
            run(f"{short}/see_field/assets", assets)
            run(f"{short}/see_field/filter", lambda: assets([["description", "is", "nothing"]]))
            run(f"{short}/see_field/sort", lambda: assets(order=[
                {"field_name": "description", "direction": "desc"}, {"field_name": "code", "direction": "desc"},
            ]))
            run(f"{short}/see_field/tasks", tasks)
            run(f"{short}/see_field/dotted_filter", lambda: tasks([["entity.Asset.description", "is", "nothing"]]))
            change({"rule_type": "see_field", "entity_type": "Asset", "field_name": "description", "allow": True})

            change({"rule_type": "see_entity_condition", "entity_type": "Asset",
                    "conditions": {"path": "id", "relation": "is", "values": [first["id"]]}})
            run(f"{short}/see_condition/matching", assets)
            change({"rule_type": "see_entity_condition", "entity_type": "Asset", "conditions": never})
            run(f"{short}/see_condition/nonmatching", assets)
            run(f"{short}/see_condition/tasks", tasks)
            change({"rule_type": "see_entity_condition", "entity_type": "Asset",
                    "conditions": {"path": "created_by", "relation": "is", "values": [token]}})
            own = run(f"{short}/token/create", lambda: sg.create("Asset", {
                "project": assigned, "code": f"{prefix} own", "description": "own",
            }, ["code"]))
            if own:
                remember(own, "own")
            run(f"{short}/token/assets", assets)
            change({"rule_type": "see_entity_condition", "entity_type": "Asset", "conditions": always})
            run(f"{short}/see_condition/always", assets)

            change({"rule_type": "create", "entity_type": "Asset", "allow": False})
            run(f"{short}/create/denied", lambda: sg.create("Asset", {"project": assigned, "code": f"{prefix} no"}))
            run(f"{short}/create/batch", lambda: sg.batch([
                {"request_type": "create", "entity_type": "Task",
                 "data": {"project": assigned, "content": f"{prefix} rolled back"}},
                {"request_type": "create", "entity_type": "Asset", "data": {"project": assigned, "code": f"{prefix} no"}},
            ]))
            run(f"{short}/create/rolled_back", lambda: client.find(
                "Task", [["content", "is", f"{prefix} rolled back"]], ["content"],
            ))
            change({"rule_type": "create", "entity_type": "Asset", "allow": True})

            change({"rule_type": "update_field", "entity_type": "Asset", "field_name": "description", "allow": False},
                   {"rule_type": "update_field", "entity_type": "Asset", "field_name": "sg_status_list",
                    "field_value": "fin", "allow": False})
            run(f"{short}/update_field/denied", lambda: sg.update("Asset", first["id"], {"description": "no"}))
            run(f"{short}/update_field/allowed", lambda: sg.update("Asset", first["id"], {"code": f"{prefix} first"}))
            run(f"{short}/update_field/value_denied", lambda: sg.update("Asset", first["id"], {"sg_status_list": "fin"}))
            run(f"{short}/update_field/value_allowed", lambda: sg.update("Asset", first["id"], {"sg_status_list": "ip"}))
            change({"rule_type": "update_field", "entity_type": "Asset", "field_name": "description", "allow": True},
                   {"rule_type": "update_field", "entity_type": "Asset", "field_name": "sg_status_list",
                    "field_value": "fin", "allow": True})
            change({"rule_type": "update_field_condition", "entity_type": "Asset", "field_name": None, "conditions": never})
            run(f"{short}/update_condition/denied", lambda: sg.update("Asset", first["id"], {"description": "no"}))
            change({"rule_type": "update_field_condition", "entity_type": "Asset", "field_name": None, "conditions": always})
            run(f"{short}/update_condition/allowed", lambda: sg.update("Asset", first["id"], {"description": "first"}))

            # Moving an upstream Task moves downstream Tasks the caller can't edit or see.
            upstream = remember(client.create("Task", {
                "project": assigned, "content": f"{prefix} upstream",
                "start_date": "2026-12-07", "due_date": "2026-12-08",
            }), "upstream")
            downstream = remember(client.create("Task", {
                "project": other, "content": f"{prefix} downstream",
                "start_date": "2026-12-09", "duration": 960, "upstream_tasks": [upstream],
            }), "downstream")
            in_assigned = {"path": "project", "relation": "is", "values": [{"type": "Project", "id": assigned["id"]}]}

            def downstream_state() -> Any:
                """Read the downstream Task's schedule as the admin client."""
                return client.find_one("Task", [["id", "is", downstream["id"]]], [
                    "start_date", "due_date", "pinned", "dependency_violation",
                ])

            change({"rule_type": "update_field_condition", "entity_type": "Task", "field_name": None,
                    "conditions": in_assigned})
            run(f"{short}/cascade/edit_denied_move", lambda: sg.update("Task", upstream["id"], {"due_date": "2026-12-10"}))
            run(f"{short}/cascade/edit_denied_state", downstream_state)
            change({"rule_type": "update_field_condition", "entity_type": "Task", "field_name": None, "conditions": always})
            change({"rule_type": "see_entity_condition", "entity_type": "Task", "conditions": in_assigned})
            run(f"{short}/cascade/hidden_move", lambda: sg.update("Task", upstream["id"], {"due_date": "2026-12-14"}))
            run(f"{short}/cascade/hidden_state", downstream_state)
            change({"rule_type": "see_entity_condition", "entity_type": "Task", "conditions": always})

            change({"rule_type": "retire", "entity_type": "Asset", "allow": False})
            run(f"{short}/retire/denied", lambda: sg.delete("Asset", second["id"]))
            change({"rule_type": "retire", "entity_type": "Asset", "allow": True},
                   {"rule_type": "retire_entity_condition", "entity_type": "Asset", "conditions": never})
            run(f"{short}/retire_condition/denied", lambda: sg.delete("Asset", second["id"]))
            change({"rule_type": "retire_entity_condition", "entity_type": "Asset", "conditions": always})
            run(f"{short}/retire_condition/allowed", lambda: sg.delete("Asset", second["id"]))
            change({"rule_type": "retire", "entity_type": "Asset", "allow": False})
            run(f"{short}/revive/denied", lambda: sg.revive("Asset", second["id"]))
            change({"rule_type": "retire", "entity_type": "Asset", "allow": True})
            run(f"{short}/revive/allowed", lambda: sg.revive("Asset", second["id"]))

            change({"rule_type": "see_assigned_projects_only", "allow": True})
            run(f"{short}/assigned/assets", assets)
            run(f"{short}/assigned/projects", lambda: sg.find("Project", [["id", "in", [assigned["id"], other["id"]]]], ["name"]))
            run(f"{short}/assigned/create_unassigned", lambda: sg.create("Asset", {"project": other, "code": f"{prefix} no"}))
            change({"rule_type": "see_assigned_projects_only", "allow": False})

            child = copy(f"{short} child", role["set_id"])
            client.update(kind, caller["id"], {"permission_rule_set": {"type": "PermissionRuleSet", "id": child["set_id"]}})
            change({"rule_type": "see", "entity_type": "Asset", "allow": False})
            run(f"{short}/inheritance/parent_change", assets)
            change({"rule_type": "see", "entity_type": "Asset", "allow": False}, role=child)
            run(f"{short}/inheritance/child_change", assets)
            client.update(kind, caller["id"], {"permission_rule_set": link_role})
    finally:
        for entity_type, record_id in reversed(created):
            try:
                client.delete(entity_type, record_id)
            except Fault:
                pass  # Already retired by a capture step.
        for set_id in roles:
            web("/page/retire_permission_group", {"set_id": set_id, "retarget_set_id": -1})
    check_public_data(steps, private_values)
    return steps


# Captures that create their own records, so they can be refreshed on their own.
def admin_role(client: Shotgun) -> dict[str, Any]:
    """Return a ``permission_rule_set`` value for the admin role, or nothing if roles are absent."""
    try:
        role = client.find_one("PermissionRuleSet", [["code", "is", "admin"]])
    except Fault:
        return {}
    return {"permission_rule_set": role} if role else {}


def rest_entity_fields_supported(fields: Any) -> bool:
    """Check that RPC entity fields can be encoded as REST query parameters."""
    return fields is None or (
        isinstance(fields, dict)
        and all(
            isinstance(value, list) and all(isinstance(item, str) for item in value)
            for value in fields.values()
        )
    )


class RawRpcRecorder:
    """Record raw JSON-RPC responses for the activity, navigation, and export captures.

    Responses are decoded with ``OrderedDict`` so recorded key order is compared
    too, and faults stay in the body with their ``error_code``. Created records
    become ``<Type#n>`` placeholders, activity update IDs become ``<Update#n>`` in
    the order they are first seen, the caller becomes ``<caller>``, and
    timestamps, UUIDs, the synthetic prefix, and the server origin are replaced
    so the same steps can be replayed against another server.
    """

    def __init__(self, client: Shotgun, prefix: str) -> None:
        """Start an empty record for one client and synthetic name prefix."""
        self.client = client
        self.prefix = prefix
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace and trace.rest:
            trace.synthetic_prefixes.add(prefix)
        self.tokens: dict[tuple[str, int], str] = {}
        self.updates: dict[int, str] = {}
        self.caller: dict[str, Any] | None = None
        self.steps: list[dict[str, Any]] = CaptureCases()
        self.sudo_client: RestShotgun | None = None
        # Keys whose string values only get name replacement, such as CSV text with dates.
        self.verbatim_keys: set[str] = set()

    def remember(self, entity: dict[str, Any]) -> dict[str, Any]:
        """Give a created record a placeholder and return its type and ID."""
        key = (entity["type"], entity["id"])
        self.tokens.setdefault(key, f"<{entity['type']}#{len(self.tokens)}>")
        return {"type": entity["type"], "id": entity["id"]}

    def create(self, entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a setup record and remember its placeholder."""
        return self.remember(self.client.create(entity_type, data))

    def create_setup(
        self, setup: Shotgun, actions: list[dict[str, Any]], entity_type: str, data: dict[str, Any],
    ) -> dict[str, Any]:
        """Create and record an RPC setup entity for a REST capture."""
        if not isinstance(self.client, RestShotgun):
            return self.create(entity_type, data)
        entity = setup.create(entity_type, data)
        self.remember(entity)
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.remember_entity(entity, entity_type)
        actions.append(rest_create_setup(entity, data))
        return entity_link(entity)

    def rpc(self, method: str, params: Any = None, auth: dict[str, Any] | None = None) -> Any:
        """Send an RPC call, or translate supported social and navigation calls."""
        if isinstance(self.client, RestShotgun):
            trace = _ACTIVE_REQUEST_TRACE.get()
            if trace and auth is None:
                trace.record_request("raw_rpc", {"method": method, "params": params})
            target = self.client
            if auth is not None:
                sudo_login = auth.get("sudo_as_login")
                if self.sudo_client is None or sudo_login != self.sudo_client.config.sudo_as_login:
                    raise RestUntranslatable("REST capture cannot translate these per-call credentials")
                target = self.sudo_client
            if method in {"follow", "unfollow", "followers", "following"} and auth is None:
                return getattr(target, method)(**params)
            if method in {"nav_expand", "nav_search"} and auth is None:
                path = "/hierarchy/_expand" if method == "nav_expand" else "/hierarchy/_search"
                payload = (
                    {key: value for key, value in params.items() if value is not None}
                    if isinstance(params, dict) else params
                )
                result = target._rest_json("POST", path, json_body=payload)
                return target._transform_inbound(result["data"])
            if method == "update_project_last_accessed_by_current_user":
                if not isinstance(params, dict) or type(params.get("project_id")) is not int:
                    raise RestUntranslatable("REST requires a numeric Project ID in its path")
                if set(params) - {"project_id", "user_id"}:
                    raise RestUntranslatable("REST cannot represent extra RPC parameters")
                user_id = params.get("user_id")
                if "user_id" in params and type(user_id) is not int:
                    raise RestUntranslatable("REST cannot preserve the type of this user ID")
                project = {"type": "Project", "id": params["project_id"]}
                user = {"type": "HumanUser", "id": user_id} if user_id is not None else None
                return target.update_project_last_accessed(project, user)
            if method == "note_thread_contents":
                if not isinstance(params, dict) or type(params.get("note_id")) is not int:
                    raise RestUntranslatable("REST requires a numeric Note ID in its path")
                if set(params) - {"note_id", "entity_fields"}:
                    raise RestUntranslatable("REST cannot represent extra RPC parameters")
                fields = params.get("entity_fields")
                if not rest_entity_fields_supported(fields):
                    raise RestUntranslatable("REST cannot represent these entity fields")
                return target.note_thread_read(params["note_id"], fields)
            if method == "activity_stream":
                if (
                    not isinstance(params, dict)
                    or not isinstance(params.get("type"), str)
                    or type(params.get("id")) is not int
                ):
                    raise RestUntranslatable("REST requires an entity type and numeric ID in its path")
                if set(params) - {"type", "id", "entity_fields", "min_id", "max_id", "limit"}:
                    raise RestUntranslatable("REST cannot represent extra RPC parameters")
                fields = params.get("entity_fields")
                if not rest_entity_fields_supported(fields):
                    raise RestUntranslatable("REST cannot represent these entity fields")
                return target.activity_stream_read(
                    params["type"], params["id"], fields,
                    params.get("min_id"), params.get("max_id"), params.get("limit"),
                )
            if method == "export_page":
                if (
                    not isinstance(params, dict)
                    or type(params.get("page_id")) is not int
                    or not isinstance(params.get("format"), str)
                    or not isinstance(params.get("layout_name"), (str, type(None)))
                ):
                    raise RestUntranslatable("REST export requires a numeric Page ID and string format")
                return {"results": target.export_page(
                    params["page_id"], params["format"], params.get("layout_name"),
                )}
            raise RuntimeError("Raw JSON-RPC captures cannot run through a REST client")
        auth_params = auth or self.client._auth_params()
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace:
            trace.record_request(
                "json_rpc",
                {"auth": auth_params, "method_name": method, "params": params},
            )
        payload = {"method_name": method, "params": [auth_params]}
        if params is not None:
            payload["params"].append(params)
        request = Request(
            f"{self.client.base_url}/api3/json", data=json.dumps(payload).encode(),
            headers={"content-type": "application/json; charset=utf-8"}, method="POST",
        )
        with urlopen(request) as response:
            text = response.read().decode("utf-8")
        return json.loads(text, object_pairs_hook=OrderedDict)

    def update_token(self, value: int) -> str:
        """Return the placeholder for an activity update ID, assigning one if new."""
        return self.updates.setdefault(value, f"<Update#{len(self.updates)}>")

    def boundary(self, value: Any) -> Any:
        """Express a stream boundary ID relative to the activity updates seen so far."""
        if not isinstance(value, int) or value == 0:
            return value
        for offset in (0, 1, -1):
            if value - offset in self.updates:
                token = self.updates[value - offset]
                return token if offset == 0 else f"{token}{offset:+d}"
        return self.update_token(value)

    def record_id(self, value: int) -> str:
        """Return a created record's placeholder for a bare ID, or ``<id>``."""
        matches = [token for (_, record_id), token in self.tokens.items() if record_id == value]
        if self.caller and value == self.caller["id"]:
            matches.append("<caller>")
        return matches[0] if len(matches) == 1 else "<id>"

    def names(self, value: str) -> str:
        """Replace the caller's name and login and the synthetic prefix inside one string."""
        if self.caller and self.caller.get("name"):
            value = value.replace(self.caller["name"], "<caller name>")
        if self.client.config.user_login:
            value = value.replace(self.client.config.user_login, "<caller login>")
        return value.replace(self.prefix, "<prefix>")

    def text(self, value: str) -> str:
        """Replace timestamps, UUIDs, origins, names, and IDs inside one string."""
        value = re.sub(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", "<datetime>", value)
        value = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", value)
        value = re.sub(r"https?://[^/\s\"]+/(file_serve|thumbnail)/", r"<origin>/\1/", value)
        value = self.names(value)
        return re.sub(
            r"(?<=/)(\d+)(?=/|$)|(?<=id=)(\d+)|(?<=project: )(\d+)|(?<==> )(\d+)|(?<==> \")(\d+)",
            lambda match: self.record_id(int(match.group(0))),
            value,
        )

    def normalize(self, value: Any, key: str | None = None, kind: str | None = None) -> Any:
        """Replace site-specific values in a response while keeping its shape and key order."""
        if isinstance(value, dict):
            entity_type = value.get("type") if isinstance(value.get("type"), str) else None
            for update in value.get("updates") or []:
                if isinstance(update, dict) and isinstance(update.get("id"), int):
                    self.update_token(update["id"])
            items = []
            is_update = "update_type" in value
            for item_key, item in value.items():
                if item_key == "id" and isinstance(item, int) and is_update:
                    items.append((item_key, self.update_token(item)))
                elif item_key == "id" and isinstance(item, int) and entity_type:
                    if self.caller and (entity_type, item) == (self.caller["type"], self.caller["id"]):
                        items.append((item_key, "<caller>"))
                    else:
                        items.append((item_key, self.tokens.get((entity_type, item), "<id>")))
                elif item_key in {"latest_update_id", "earliest_update_id"}:
                    items.append((item_key, self.boundary(item)))
                elif item_key == "entity_id" and isinstance(item, int):
                    kind_name = value.get("entity_type")
                    if self.caller and (kind_name, item) == (self.caller["type"], self.caller["id"]):
                        items.append((item_key, "<caller>"))
                    else:
                        items.append((item_key, self.tokens.get((kind_name, item), self.record_id(item))))
                elif item_key == "original_event_log_entry_id":
                    items.append((item_key, "<event>"))
                elif item_key in {"project_id", "page_id", "note_id"} and isinstance(item, int):
                    items.append((item_key, self.record_id(item)))
                elif item_key in self.verbatim_keys and isinstance(item, str):
                    items.append((item_key, self.names(item)))
                else:
                    items.append((item_key, self.normalize(item, item_key)))
            return type(value)(items) if isinstance(value, OrderedDict) else dict(items)
        if isinstance(value, list):
            return [self.normalize(item, key) for item in value]
        if isinstance(value, tuple):
            return tuple(self.normalize(item, key) for item in value)
        if isinstance(value, datetime):
            return "<datetime>"
        if isinstance(value, str):
            return self.text(value)
        return value

    def run(self, label: str, call: Any) -> Any:
        """Record one response, client result, or client fault and return the raw value."""
        trace = _ACTIVE_REQUEST_TRACE.get()
        request_sequence = trace.sequence if trace else 0
        try:
            result = call()
        except AuthenticationFault:
            raise
        except Fault as error:
            record = attach_captured_request({
                "label": label, "outcome": "error", "message": self.normalize(str(error)),
            }, request_sequence)
            if isinstance(error, RestUntranslatable):
                record["fault_type"] = "RestUntranslatable"
            self.steps.append(record)
            return None
        record = attach_captured_request({
            "label": label, "outcome": "result", "result": self.normalize(result),
        }, request_sequence)
        self.steps.append(record)
        return result


def capture_activity_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture note_thread_read(), activity_stream_read(), and update_project_last_accessed().

    Every record is created in disposable projects here and retired afterwards.
    Replies and Attachments get explicit creation times so the thread order is
    reproducible, and activity streams are read with raw JSON-RPC calls so key
    order and fault codes are part of the record.
    """
    previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
    shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
    try:
        return _capture_activity_queries(client, private_values, setup_client)
    finally:
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous


def _capture_activity_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None,
) -> list[dict[str, Any]]:
    """Run the activity capture steps with client entity trimming already disabled."""
    prefix = f"fsgact{uuid4().hex[:12]}"
    recorder = RawRpcRecorder(client, prefix)
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    retired_records: set[tuple[str, int]] = set()
    rpc = recorder.rpc

    def create(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create an activity seed record and queue it for replay."""
        return recorder.create_setup(setup, setup_actions, entity_type, data)

    def setup_write(method: str, entity: dict[str, Any], data: dict[str, Any] | None = None) -> None:
        """Apply and queue a mutation between activity observations."""
        kwargs = {"entity_type": entity["type"], "entity_id": entity["id"]}
        if data is not None:
            kwargs["data"] = data
        result = getattr(setup, method)(**kwargs)
        if method in {"delete", "revive"} and result is not True:
            raise RuntimeError(f"Could not {method} synthetic {entity['type']} for activity capture")
        if method == "delete":
            retired_records.add((entity["type"], entity["id"]))
        elif method == "revive":
            retired_records.discard((entity["type"], entity["id"]))
        if isinstance(client, RestShotgun):
            setup_actions.append({"method": method, "kwargs": kwargs, "result": result})

    def run(label: str, action: Callable[[], Any]) -> Any:
        """Record one observation and the setup actions preceding it."""
        result = recorder.run(label, action)
        if setup_actions and trace:
            recorder.steps[-1]["setup"] = trace.normalize(setup_actions)
            setup_actions.clear()
        if isinstance(client, RestShotgun) and trace and label in {
            "ula/other_user_own_view", "ula/sudo_default", "ula/sudo_view",
        }:
            recorder.steps[-1]["auth"] = {"sudo_as_login": trace.normalize(f"{prefix}_user")}
        return result

    login = client.config.user_login
    caller = setup.find_one("HumanUser", [["login", "is", login]], ["name"])
    recorder.caller = caller
    project = create("Project", {"name": f"{prefix} activity"})
    other_project = create("Project", {"name": f"{prefix} other"})
    retired_project = create("Project", {"name": f"{prefix} retired"})
    role = admin_role(setup)
    if isinstance(client, RestShotgun) and trace and role:
        trace.remember_entity(role["permission_rule_set"], "PermissionRuleSet")
        setup_actions.append({
            "method": "find_one", "kwargs": {
                "entity_type": "PermissionRuleSet", "filters": [["code", "is", "admin"]],
            }, "result": role["permission_rule_set"],
        })
    user = create("HumanUser", {
        "login": f"{prefix}_user", "firstname": "Activity", "lastname": "Probe",
        **role,
    })
    sudo_options: dict[str, Any] = {
        "login": login, "password": client.config.user_password,
        "sudo_as_login": f"{prefix}_user", "convert_datetimes_to_utc": False,
    }
    if isinstance(client, RestShotgun):
        sudo_options["ca_certs"] = client._ca_certs
        sudo = RestShotgun(client.base_url, **sudo_options)
        sudo._capture_caller_values = getattr(client, "_capture_caller_values", [])
        recorder.sudo_client = sudo
    else:
        sudo = Shotgun(client.base_url, **sudo_options)
    try:
        def accessed(shotgun: Shotgun, target: dict[str, Any]) -> Any:
            """Read whether a Project has a last-accessed time for the calling user."""
            record = shotgun.find_one("Project", [["id", "is", target["id"]]], ["last_accessed_by_current_user"])
            return record and isinstance(record["last_accessed_by_current_user"], datetime)

        # update_project_last_accessed: per-user time, user_id override, and argument faults.
        method = "update_project_last_accessed_by_current_user"
        run("ula/before", lambda: accessed(client, project))
        run("ula/client", lambda: client.update_project_last_accessed(project))
        run("ula/after", lambda: accessed(client, project))
        run("ula/raw", lambda: rpc(method, {"project_id": project["id"]}))
        run("ula/other_user", lambda: rpc(method, {"project_id": other_project["id"], "user_id": user["id"]}))
        run("ula/other_user_caller_view", lambda: accessed(client, other_project))
        run("ula/other_user_own_view", lambda: accessed(sudo, other_project))
        run("ula/sudo_default", lambda: rpc(
            method, {"project_id": project["id"]}, {**client._auth_params(), "sudo_as_login": f"{prefix}_user"},
        ))
        run("ula/sudo_view", lambda: accessed(sudo, project))
        run("ula/filter", lambda: [
            recorder.tokens.get(("Project", record["id"]), "<id>") for record in client.find(
                "Project",
                [["name", "starts_with", prefix], ["last_accessed_by_current_user", "is_not", None]],
                ["id"], order=[{"field_name": "id", "direction": "asc"}],
            )
        ])
        setup_write("delete", retired_project)
        run("ula/retired_project", lambda: rpc(method, {"project_id": retired_project["id"]}))
        setup_write("revive", retired_project)
        run("ula/revived_project", lambda: accessed(client, retired_project))
        run("ula/unknown_user", lambda: rpc(method, {"project_id": project["id"], "user_id": 2_000_000_000}))
        for label, params in (
            ("missing", {}),
            ("string", {"project_id": str(project["id"])}),
            ("float", {"project_id": project["id"] + 0.5}),
            ("null", {"project_id": None}),
            ("bool", {"project_id": True}),
            ("unknown", {"project_id": 2_000_000_000}),
            ("zero", {"project_id": 0}),
            ("user_string", {"project_id": project["id"], "user_id": "abc"}),
            ("user_null", {"project_id": project["id"], "user_id": None}),
            ("extra_key", {"project_id": project["id"], "extra": 1}),
            ("list", []),
        ):
            run(f"ula/fault_{label}", lambda params=params: rpc(method, params))
        run("ula/no_params", lambda: rpc(method))

        # note_thread_read: Note, Replies, and Attachments in thread order.
        shot = create("Shot", {"project": project, "code": f"{prefix}_shot"})
        task = create("Task", {"project": project, "content": f"{prefix}_task", "entity": shot})
        note = create("Note", {
            "project": project, "subject": f"{prefix} subject", "content": "thread body",
            "note_links": [shot], "tasks": [task], "created_at": datetime(2026, 1, 2, 3, 4, 5),
        })
        tie = datetime(2026, 1, 3, 0, 0, 0)
        early = create("Reply", {"entity": note, "content": "older than note", "created_at": datetime(2025, 1, 1)})
        tied_first = create("Reply", {"entity": note, "content": "tied first", "created_at": tie})
        tied_second = create("Reply", {"entity": note, "content": "tied second", "created_at": tie})
        retired_reply = create("Reply", {"entity": note, "content": "retired", "created_at": datetime(2026, 1, 4)})
        setup_write("delete", retired_reply)
        old_link = create("Attachment", {
            "this_file": {"url": "https://example.com/old.png", "name": "old link"},
            "project": project, "created_at": datetime(2024, 6, 1),
        })
        tied_link = create("Attachment", {
            "this_file": {"url": "https://example.com/tied.png", "name": "tied link"},
            "project": project, "created_at": tie,
        })
        gone_link = create("Attachment", {
            "this_file": {"url": "https://example.com/gone.png", "name": "gone link"},
            "project": project, "created_at": datetime(2026, 1, 5),
        })
        setup_write("update", note, {"attachments": [tied_link, gone_link, old_link]})
        setup_write("delete", gone_link)
        with TemporaryDirectory() as directory:
            upload_path = Path(directory) / "thread.txt"
            upload_path.write_bytes(b"thread attachment\n")
            sequence = trace.sequence if trace else 0
            attachment = {"type": "Attachment", "id": client.upload("Note", note["id"], str(upload_path))}
            recorder.remember(attachment)
            if isinstance(client, RestShotgun) and trace:
                trace.remember_entity(attachment, "Attachment")
                trace.retain_synthetic_upload(sequence, b"thread attachment\n")
                setup_actions.append({
                    "method": "rest_upload_bytes", "kwargs": {
                        "entity_type": "Note", "entity_id": note["id"], "filename": upload_path.name,
                        "content": b"thread attachment\n",
                    }, "result": attachment, "rest_exchanges": trace.exchanges_since(sequence),
                })
        thread = "note_thread_contents"
        run("thread/client", lambda: client.note_thread_read(note["id"]))
        run("thread/raw", lambda: rpc(thread, {"note_id": note["id"], "entity_fields": {}}))
        run("thread/entity_fields", lambda: rpc(thread, {"note_id": note["id"], "entity_fields": {
            "Note": ["subject", "note_links", "created_by.HumanUser.login", "bogus", "user", "content", "id", "type"],
            "Reply": ["entity", "created_by", "user.HumanUser.login"],
            "Attachment": ["this_file", "filename", "created_by", "attachment_links"],
        }}))
        run("thread/dotted", lambda: rpc(thread, {"note_id": note["id"], "entity_fields": {"Note": [
            "note_links.Shot.code", "tasks.Task.content", "project.Project.name", "project.Project.bogus",
            "nope.Shot.code", "created_by",
        ]}}))
        run("thread/unknown_types", lambda: rpc(thread, {"note_id": note["id"], "entity_fields": {
            "Bogus": ["x"], "Shot": ["code"], "Attachment": ["created_at"],
        }}))
        run("thread/no_entity_fields", lambda: rpc(thread, {"note_id": note["id"]}))
        run("thread/null_entity_fields", lambda: rpc(thread, {"note_id": note["id"], "entity_fields": None}))
        run("thread/null_type_fields", lambda: rpc(thread, {"note_id": note["id"], "entity_fields": {"Note": None}}))
        run("thread/extra_key", lambda: rpc(thread, {"note_id": note["id"], "entity_fields": {}, "x": 1}))
        lonely = create("Note", {"project": project, "subject": "lonely", "content": "no replies"})
        run("thread/lonely", lambda: rpc(thread, {"note_id": lonely["id"], "entity_fields": {}}))
        draft = create("Note", {"project": project, "subject": "draft", "content": "d", "publish_status": "draft"})
        run("thread/draft", lambda: rpc(thread, {"note_id": draft["id"], "entity_fields": {}}))
        gone = create("Note", {"project": project, "subject": "gone", "content": "retired note"})
        setup_write("delete", gone)
        run("thread/retired", lambda: rpc(thread, {"note_id": gone["id"], "entity_fields": {}}))
        for label, params in (
            ("unknown", {"note_id": 2_000_000_000, "entity_fields": {}}),
            ("zero", {"note_id": 0, "entity_fields": {}}),
            ("negative", {"note_id": -1, "entity_fields": {}}),
            ("missing", {"entity_fields": {}}),
            ("string", {"note_id": str(note["id"]), "entity_fields": {}}),
            ("float", {"note_id": note["id"] + 0.0, "entity_fields": {}}),
            ("null", {"note_id": None, "entity_fields": {}}),
            ("fields_list", {"note_id": note["id"], "entity_fields": []}),
            ("fields_string", {"note_id": note["id"], "entity_fields": {"Note": "subject"}}),
            ("fields_number", {"note_id": note["id"], "entity_fields": {"Note": [1]}}),
            ("list", []),
        ):
            run(f"thread/fault_{label}", lambda params=params: rpc(thread, params))
        run("thread/no_params", lambda: rpc(thread))

        # activity_stream_read: generated updates, links, superseded Note updates, and paging.
        stream = "activity_stream"

        def read(entity: dict[str, Any], **params: Any) -> Any:
            """Read one entity's activity stream with raw parameters."""
            return rpc(stream, {
                "type": entity["type"], "id": entity["id"], "max_id": None, "min_id": None,
                "limit": None, "entity_fields": {}, **params,
            })

        place = create("Project", {"name": f"{prefix} stream"})
        sequence = create("Sequence", {"project": place, "code": f"{prefix}_seq"})
        stream_shot = create("Shot", {"project": place, "code": f"{prefix}_sshot", "sg_sequence": sequence})
        setup_write("update", stream_shot, {"description": "not tracked"})
        setup_write("update", stream_shot, {"sg_status_list": "ip"})
        setup_write("update", stream_shot, {"sg_status_list": "ip"})
        setup_write("update", sequence, {"sg_status_list": "fin"})
        asset = create("Asset", {"project": place, "code": f"{prefix}_asset"})
        setup_write("update", asset, {"sg_status_list": "ip", "description": "both"})
        version = create("Version", {"project": place, "code": f"{prefix}_ver", "entity": stream_shot})
        setup_write("update", version, {"sg_status_list": "vwd"})
        stream_task = create("Task", {"project": place, "content": f"{prefix}_stask", "entity": asset})
        setup_write("update", stream_task, {"sg_status_list": "ip"})
        stream_note = create("Note", {
            "project": place, "subject": "stream note", "content": "s", "note_links": [stream_shot],
        })
        run("stream/note_created", lambda: read(place, limit=2))
        create("Reply", {"entity": stream_note, "content": "first stream reply"})
        create("Reply", {"entity": stream_note, "content": "second stream reply"})
        task_note = create("Note", {
            "project": place, "subject": "task note", "content": "t", "tasks": [stream_task],
        })
        playlist = create("Playlist", {"project": place, "code": f"{prefix}_pl", "versions": [version]})
        second_version = create("Version", {"project": place, "code": f"{prefix}_ver2", "entity": stream_shot})
        setup_write("update", playlist, {"versions": [version, second_version]})
        setup_write("update", playlist, {"versions": [second_version]})
        setup_write("update", playlist, {"description": "not tracked"})
        setup_write("update", second_version, {"playlists": []})
        group = create("Group", {"code": f"{prefix}_group"})
        tag = create("Tag", {"name": f"{prefix}_tag"})
        create("Attachment", {"this_file": {"url": "https://example.com/s.png", "name": "s"}, "project": place})
        create("TimeLog", {"project": place, "entity": stream_task, "duration": 60})
        moved = create("Version", {"project": place, "code": f"{prefix}_moved", "entity": stream_shot})
        setup_write("update", moved, {"entity": asset})
        retired_asset = create("Asset", {"project": place, "code": f"{prefix}_gone"})
        setup_write("delete", retired_asset)
        retired_note = create("Note", {"project": place, "subject": "gone note", "content": "g"})
        setup_write("delete", retired_note)
        create("Note", {"project": place, "subject": "draft note", "content": "d", "publish_status": "draft"})

        run("stream/project", lambda: read(place))
        run("stream/client", lambda: client.activity_stream_read("Project", place["id"]))
        run("stream/shot", lambda: read(stream_shot))
        run("stream/sequence", lambda: read(sequence))
        run("stream/asset", lambda: read(asset))
        run("stream/version", lambda: read(version))
        run("stream/task", lambda: read(stream_task))
        run("stream/note", lambda: read(stream_note))
        run("stream/task_note", lambda: read(task_note))
        run("stream/playlist", lambda: read(playlist))
        run("stream/group", lambda: read(group))
        run("stream/tag", lambda: read(tag))
        run("stream/caller", lambda: read({"type": "HumanUser", "id": caller["id"]}, limit=4))
        setup_write("revive", retired_asset)
        run("stream/revived", lambda: read(place, limit=1))
        setup_write("delete", stream_shot)
        run("stream/retired_entity", lambda: read(stream_shot))
        setup_write("revive", stream_shot)
        run("stream/revived_entity", lambda: read(stream_shot))
        run("stream/entity_fields", lambda: read(place, limit=6, entity_fields={
            "Shot": ["description", "project", "sg_sequence.Sequence.code", "bogus"],
            "Note": ["subject"], "HumanUser": ["login"], "Asset": ["sg_status_list", "code"],
            "Project": ["name"], "Playlist": ["code"],
        }))
        run("stream/entity_fields_list", lambda: read(place, limit=1, entity_fields=[]))
        run("stream/entity_fields_null", lambda: read(place, limit=1, entity_fields=None))
        sequence = trace.sequence if trace else 0
        snapshot = read(place)
        everything = [update["id"] for update in snapshot["updates"]]
        if isinstance(client, RestShotgun) and trace:
            setup_actions.append({
                "method": "activity_stream_snapshot",
                "kwargs": {"entity_type": place["type"], "entity_id": place["id"]},
                "result": snapshot, "rest_exchanges": trace.exchanges_since(sequence),
            })
        count = len(everything)
        for limit in (1, 2, count, count + 1, 0):
            run(f"stream/limit_{limit if limit < count else 'count' if limit == count else 'over'}",
                lambda limit=limit: read(place, limit=limit))
        run("stream/limit_string", lambda: read(place, limit="2"))
        run("stream/limit_float", lambda: read(place, limit=1.5))
        for label, index in (("newest", 0), ("second", 1), ("third", 2), ("oldest", count - 1)):
            run(f"stream/max_{label}", lambda index=index: read(place, max_id=everything[index]))
            run(f"stream/min_{label}", lambda index=index: read(place, min_id=everything[index]))
        def offset_bound(label: str, field: str, base: int, offset: int) -> None:
            """Record a paging bound as an offset from a captured update ID."""
            run(label, lambda: read(place, **{field: base + offset}))
            if isinstance(client, RestShotgun) and trace:
                token = trace.dynamic_ids.get(("ActivityUpdate", base))
                if token is None:
                    raise RuntimeError("Activity paging base was not captured")
                expression = f"<offset:{token}{offset:+d}>"
                recorder.steps[-1]["request"]["kwargs"][field] = expression
                for exchange in recorder.steps[-1].get("rest_exchanges", []):
                    query = exchange["request"].get("query", [])
                    exchange["request"]["query"] = [
                        (key, expression if key == field else value) for key, value in query
                    ]
                    body = exchange.get("response", {}).get("body")
                    links = body.get("links") if isinstance(body, dict) else None
                    if isinstance(links, dict) and isinstance(links.get("self"), str):
                        captured_bound = trace.dynamic_ids.get(("ActivityUpdate", base + offset), str(base + offset))
                        links["self"] = re.sub(
                            rf"([?&]{field}=){re.escape(captured_bound)}(?=[&#]|$)",
                            lambda match: match.group(1) + expression,
                            links["self"],
                        )

        offset_bound("stream/max_minus_one", "max_id", everything[1], -1)
        offset_bound("stream/max_past_end", "max_id", everything[0], 1000)
        offset_bound("stream/min_past_end", "min_id", everything[0], 1000)
        run("stream/min_limit", lambda: read(place, min_id=everything[-1], limit=2))
        run("stream/max_limit", lambda: read(place, max_id=everything[0], limit=2))
        run("stream/only_type_id", lambda: rpc(stream, {"type": "Project", "id": place["id"]}))
        run("stream/string_id", lambda: read(place, id=str(place["id"]), limit=1))
        run("stream/extra_key", lambda: read(place, limit=1, x=1))
        for label, params in (
            ("both_bounds", {"min_id": everything[-1], "max_id": everything[0]}),
            ("no_id", {"id": None}),
            ("float_id", {"id": float(place["id"])}),
            ("bad_type", {"type": "Nope"}),
            ("lower_type", {"type": "project"}),
            ("null_type", {"type": None}),
            ("unknown_record", {"id": 2_000_000_000}),
            ("negative_limit", {"limit": -1}),
            ("max_string", {"max_id": "x"}),
            ("min_string", {"min_id": "x"}),
            ("min_negative", {"min_id": -5}),
            ("fields_string", {"entity_fields": {"Project": "name"}}),
        ):
            run(f"stream/fault_{label}", lambda params=params: read(place, **params))
        run("stream/fault_missing_id", lambda: rpc(stream, {"type": "Project"}))
        run("stream/fault_missing_type", lambda: rpc(stream, {"id": place["id"]}))
        run("stream/fault_no_params", lambda: rpc(stream))
        run("stream/fault_list", lambda: rpc(stream, []))
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        sudo.close()
        records = [key for key in recorder.tokens if key[0] in {"HumanUser", "Group", "Tag", "Project"}]
        for entity_type, record_id in records:
            if (entity_type, record_id) in retired_records:
                continue
            deleted = setup.delete(entity_type, record_id)
            if isinstance(client, RestShotgun) and trace and recorder.steps:
                recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                    "method": "delete", "kwargs": {"entity_type": entity_type, "entity_id": record_id},
                    "result": deleted,
                }]))


def scope_navigation_children(response: Any, tokens: dict[tuple[str, int], str]) -> Any:
    """Keep only captured projects when the reference expands its global navigation root."""
    if isinstance(response, dict) and isinstance(response.get("children"), list):
        response["children"] = [
            child for child in response["children"]
            if not isinstance(child, dict)
            or (child.get("ref") or {}).get("kind") != "entity"
            or ("Project", child["ref"]["value"]["id"]) in tokens
        ]
    return response


def capture_navigation_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture nav_expand(), nav_search_string(), and nav_search_entity() responses.

    Projects, Sequences, Shots, Assets, Versions, and Tasks are created here
    under a unique prefix and retired afterwards. Root expansions keep only the
    projects created here, because the site's other projects are not part of
    the replayed data. One project groups Assets by type and lists Shots flat
    through ``tracking_settings`` navchains.
    """
    prefix = f"fsgnav{uuid4().hex[:10]}"
    recorder = RawRpcRecorder(client, prefix)
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    run, rpc = recorder.run, recorder.rpc
    recorder.caller = setup.find_one("HumanUser", [["login", "is", client.config.user_login]], ["name"])
    projects: list[dict[str, Any]] = []
    retired = None
    retired_deleted = False

    def create(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a navigation seed record through the RPC setup client."""
        return recorder.create_setup(setup, setup_actions, entity_type, data)

    def setup_write(method: str, entity: dict[str, Any], data: dict[str, Any] | None = None) -> None:
        """Apply and record a navigation setup update or retirement."""
        kwargs = {"entity_type": entity["type"], "entity_id": entity["id"]}
        if data is not None:
            kwargs["data"] = data
        result = getattr(setup, method)(**kwargs)
        if method == "delete" and result is not True:
            raise RuntimeError(f"Could not retire synthetic {entity['type']} for navigation capture")
        if isinstance(client, RestShotgun):
            setup_actions.append({"method": method, "kwargs": kwargs, "result": result})

    def project(name: str, **data: Any) -> dict[str, Any]:
        """Create one disposable project and remember it for cleanup."""
        record = create("Project", {"name": f"{prefix} {name}", **data})
        projects.append(record)
        return record

    def ours(response: Any) -> Any:
        """Scope both the returned root and its recorded REST envelope."""
        trace = _ACTIVE_REQUEST_TRACE.get()
        if trace and trace.rest and trace.rest_exchanges:
            exchange = trace.rest_exchanges[-1][1]
            if exchange["request"]["path"].endswith("/hierarchy/_expand"):
                body = exchange["response"].get("body")
                if isinstance(body, dict):
                    scope_navigation_children(body.get("data"), recorder.tokens)
        return scope_navigation_children(response, recorder.tokens)

    try:
        alpha = project("alpha")
        project("Beta")
        grouped = project("grouped")
        # tracking_settings given on create is ignored, so the navchains are set by an update.
        setup_write("update", grouped, {"tracking_settings": {"navchains": {
            "Asset": "Asset.sg_asset_type", "Shot": "__flat__",
            "Cut": "Cut.entity", "CutItem": "CutItem.cut.entity",
        }}})
        empty = project("empty")
        archived = project("archived", archived=True)
        template = project("template", is_template=True)
        retired = project("retired")
        setup_write("delete", retired)
        retired_deleted = True
        b_seq = create("Sequence", {"project": alpha, "code": f"{prefix}_Bseq"})
        a_seq = create("Sequence", {"project": alpha, "code": f"{prefix}_aseq"})
        lonely_seq = create("Sequence", {"project": alpha, "code": f"{prefix}_lonely"})
        z_shot = create("Shot", {"project": alpha, "code": f"{prefix}_zshot", "sg_sequence": b_seq})
        a_shot = create("Shot", {"project": alpha, "code": f"{prefix}_Ashot", "sg_sequence": a_seq})
        orphan = create("Shot", {"project": alpha, "code": f"{prefix}_orphan", "description": "loose"})
        prop = create("Asset", {"project": alpha, "code": f"{prefix}_prop", "sg_asset_type": "Prop"})
        char = create("Asset", {"project": alpha, "code": f"X{prefix}_char", "sg_asset_type": "Character"})
        create("Asset", {"project": alpha, "code": f"{prefix}_Beta"})
        gone_asset = create("Asset", {"project": alpha, "code": f"{prefix}_gone"})
        setup_write("delete", gone_asset)
        version = create("Version", {"project": alpha, "code": f"{prefix}_ver", "entity": z_shot})
        create("Task", {"project": alpha, "content": f"{prefix}_task", "entity": z_shot})
        create("Asset", {"project": grouped, "code": f"{prefix}_Zed", "sg_asset_type": "Character"})
        create("Asset", {"project": grouped, "code": f"{prefix}_alpha", "sg_asset_type": "Prop"})
        create("Asset", {"project": grouped, "code": f"{prefix}_untyped"})
        create("Shot", {"project": grouped, "code": f"{prefix}_flat"})
        create("Sequence", {"project": empty, "code": f"{prefix}_unused"})

        def expand(label: str, path: Any, keep: bool = False, **params: Any) -> None:
            """Record one nav_expand call with default seed and entity fields."""
            body = {"path": path, "seed_entity_field": None, "entity_fields": None, **params}
            run(f"expand/{label}", lambda: ours(rpc("nav_expand", body)) if keep else rpc("nav_expand", body))
            if keep and isinstance(client, RestShotgun) and trace:
                recorder.steps[-1]["scope_navigation_projects"] = True

        def path(record: dict[str, Any], *parts: Any) -> str:
            """Build a nav path below a project."""
            return "/".join([f"/Project/{record['id']}", *(str(part) for part in parts)])

        expand("root", "/", keep=True)
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[-1]["setup"] = trace.normalize(setup_actions)
        expand("root_empty_string", "", keep=True)
        expand("project", path(alpha))
        expand("assets", path(alpha, "Asset"))
        expand("shots", path(alpha, "Shot"))
        expand("sequence", path(alpha, "Shot", "sg_sequence", "Sequence", b_seq["id"]))
        expand("empty_sequence", path(alpha, "Shot", "sg_sequence", "Sequence", lonely_seq["id"]))
        expand("no_sequence", path(alpha, "Shot", "sg_sequence", "Sequence", "__none__"))
        expand("grouped_shot", path(alpha, "Shot", "sg_sequence", "Sequence", b_seq["id"], "id", z_shot["id"]))
        expand("asset_leaf", path(alpha, "Asset", "id", prop["id"]))
        expand("missing_leaf", path(alpha, "Asset", "id", 2_000_000_000))
        expand("retired_leaf", path(alpha, "Asset", "id", gone_asset["id"]))
        expand("shot_id_fault", path(alpha, "Shot", "id", orphan["id"]))
        expand("grouped_project", path(grouped))
        expand("grouped_assets", path(grouped, "Asset"))
        expand("grouped_prop", path(grouped, "Asset", "sg_asset_type", "Prop"))
        expand("grouped_character", path(grouped, "Asset", "sg_asset_type", "Character"))
        expand("grouped_vehicle", path(grouped, "Asset", "sg_asset_type", "Vehicle"))
        expand("grouped_none", path(grouped, "Asset", "sg_asset_type", "__none__"))
        expand("flat_shots", path(grouped, "Shot"))
        expand("empty_project", path(empty))
        expand("empty_assets", path(empty, "Asset"))
        expand("empty_shots", path(empty, "Shot"))
        expand("seed_task", path(alpha), seed_entity_field="Task.entity")
        expand("seed_note", path(alpha), seed_entity_field="Note.note_links")
        expand("seed_note_assets", path(alpha, "Asset"), seed_entity_field="Note.note_links")
        expand("seed_extra_part", path(alpha), seed_entity_field="Version.entity.extra")
        expand("seed_type_only", path(alpha), seed_entity_field="Version")
        expand("seed_unknown_type", path(alpha), seed_entity_field="Nope.entity")
        expand("seed_unknown_field", path(alpha), seed_entity_field="Version.nope")
        expand("seed_hash", path(alpha), seed_entity_field={"type": "Version", "field": "entity"})
        expand("entity_fields", path(alpha, "Asset"), entity_fields={
            "Asset": ["sg_asset_type", "description", "bogus", "project.Project.name"],
        })
        expand("entity_fields_group", path(alpha, "Shot", "sg_sequence", "Sequence", "__none__"),
               entity_fields={"Shot": ["description"], "Sequence": ["code"]})
        expand("entity_fields_project", path(alpha), entity_fields={"Project": ["name"]})
        expand("entity_fields_list", path(alpha, "Asset"), entity_fields=["x"])
        expand("unknown_project", "/Project/2000000000")
        expand("archived_project", path(archived))
        expand("template_project", path(template))
        expand("retired_project", path(retired))
        expand("bad_root_type", "/Nope/1")
        expand("no_project_id", "/Project")
        expand("not_in_tree", path(alpha, "Version"))
        expand("bad_field", path(alpha, "Asset", "x"))
        expand("trailing_slash", path(alpha) + "/", keep=True)
        expand("trailing_slash_category", path(alpha, "Asset") + "/", keep=True)
        expand("null_path", None, keep=True)
        run("expand/no_path", lambda: ours(rpc("nav_expand", {"seed_entity_field": None, "entity_fields": None})))
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[-1]["scope_navigation_projects"] = True
        run("expand/no_params", lambda: ours(rpc("nav_expand")))
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[-1]["scope_navigation_projects"] = True

        def search(label: str, root: str, criteria: Any, seed: Any = None) -> None:
            """Record one raw nav_search call."""
            body = {"root_path": root, "seed_entity_field": seed, "search_criteria": criteria}
            run(f"search/{label}", lambda: rpc("nav_search", body))

        search("root_prefix", "/", {"search_string": prefix})
        search("upper", path(alpha), {"search_string": prefix.upper()})
        search("seq", path(alpha), {"search_string": "seq"})
        search("category", path(alpha), {"search_string": "shots"})
        search("project_name", path(alpha), {"search_string": "alpha"})
        search("empty_string", path(alpha), {"search_string": ""})
        search("letter", path(alpha), {"search_string": "z"})
        search("grouped", path(grouped), {"search_string": prefix})
        search("deep_root", path(alpha, "Shot"), {"search_string": prefix})
        search("entity_sequence", path(alpha), {"entity": a_seq})
        search("entity_orphan", path(alpha), {"entity": orphan})
        search("entity_grouped_shot", path(alpha), {"entity": a_shot})
        search("entity_asset", path(alpha), {"entity": char})
        search("entity_version", path(alpha), {"entity": version})
        search("entity_project", path(alpha), {"entity": alpha})
        search("entity_from_root", "/", {"entity": a_shot})
        search("seed_task", path(alpha), {"search_string": prefix}, "Task.entity")
        search("unknown_criteria", path(alpha), {"nothing": 1})
        search("no_criteria", path(alpha), {})
        search("both_criteria", path(alpha), {"search_string": prefix, "entity": a_shot})
        run("client/expand", lambda: client.nav_expand(path(alpha, "Asset")))
        run("client/search_string", lambda: client.nav_search_string(path(alpha), prefix))
        run("client/search_entity", lambda: client.nav_search_entity(path(alpha), orphan))
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        for record in projects:
            if retired_deleted and record == retired:
                continue
            deleted = setup.delete("Project", record["id"])
            if isinstance(client, RestShotgun) and trace and recorder.steps:
                recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                    "method": "delete", "kwargs": {"entity_type": "Project", "entity_id": record["id"]},
                    "result": deleted,
                }]))


def capture_export_page_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture export_page() CSV output and the web page that makes a Page exportable.

    The site preference ``enable_export_csv_api`` is turned off and on through
    ``/preferences/update_prefs`` and restored afterwards. A Page is created
    here and given CSV specs with ``/page/set_page_exportable``, the call the
    web app makes when a page is marked exportable. Records get explicit
    creation times so the exported dates are reproducible, and record IDs in
    the CSV text become placeholders.
    """
    prefix = f"fsgexp{uuid4().hex[:10]}"
    recorder = RawRpcRecorder(client, prefix)
    recorder.verbatim_keys = {"results"}
    rpc = recorder.rpc
    web_client = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    export_layout_types: dict[tuple[Any, str], str] = {}
    in_case = False
    cleaning_up = False
    retired: set[tuple[str, int]] = set()
    recorder.caller = web_client.find_one("HumanUser", [["login", "is", client.config.user_login]], ["name"])
    cookie = f"_session_id={web_client.get_session_token()}"

    def create(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create export seed records, preserving REST Task scheduling behavior."""
        if isinstance(client, RestShotgun) and trace and entity_type == "Task":
            sequence = trace.sequence
            entity = recorder.create(entity_type, data)
            action = rest_create_setup(entity, data)
            action["method"] = "rest_create"
            action["rest_exchanges"] = trace.exchanges_since(sequence)
            setup_actions.append(action)
            return entity
        return recorder.create_setup(web_client, setup_actions, entity_type, data)

    def run(label: str, action: Callable[[], Any]) -> Any:
        """Record one observation with any immediately preceding setup."""
        nonlocal in_case
        if trace and trace.rest:
            recorder.steps._request_sequence = trace.sequence
        in_case = True
        try:
            result = recorder.run(label, action)
        finally:
            in_case = False
        if isinstance(client, RestShotgun) and trace:
            for exchange in recorder.steps[-1].get("rest_exchanges", []):
                response = exchange["response"]
                if response["status"] != 200 or not (response.get("content-type") or "").startswith("text/csv"):
                    continue
                path = exchange["request"]["path"]
                match = re.fullmatch(r"/api/v1(?:\.1)?/exports/page/([^/]+)(?:/([^/]+))?\.csv", path)
                if not match:
                    raise ValueError("CSV export has an unexpected path")
                layout = unquote(match.group(2)) if match.group(2) else ""
                kind = export_layout_types.get((match.group(1), layout))
                if not kind or not isinstance(response.get("body"), str):
                    raise ValueError("CSV export has no known synthetic layout")
                recorder.steps[-1]["csv_id_kind"] = kind
                response["body"] = normalize_export_csv_ids(response["body"], kind, trace.dynamic_ids)
        if setup_actions and trace:
            recorder.steps[-1]["setup"] = trace.normalize(setup_actions)
            setup_actions.clear()
        return result

    def web(path: str, data: dict[str, Any] | None) -> dict[str, Any]:
        """Send a web form with the session cookie; return status, media type, and body."""
        recorded_data = copy.deepcopy(data)
        if trace and recorded_data and "csv_spec" in recorded_data:
            try:
                csv_spec = json.loads(recorded_data["csv_spec"])
            except json.JSONDecodeError:
                pass
            else:
                recorded_data["csv_spec"] = json.dumps(trace.normalize(csv_spec))
        if trace:
            recorded_request = {"path": path, "data": recorded_data}
            if path == "/page/set_page_exportable":
                recorded_request["entity_type"] = "Page"
            trace.record_request("web", recorded_request)
        body = None if data is None else urlencode(data).encode()
        request = Request(f"{client.base_url}{path}", data=body, headers={"Cookie": cookie},
                          method="GET" if data is None else "POST")
        try:
            with urlopen(request) as response:
                status, kind, text = response.status, response.headers.get("content-type", ""), response.read()
        except HTTPError as error:
            status, kind, text = error.code, error.headers.get("content-type", ""), error.read()
        result = {"status": status, "content_type": kind.split(";")[0], "body": text.decode("utf-8")}
        if isinstance(client, RestShotgun) and not in_case and not cleaning_up:
            kwargs = {"path": path, "data": recorded_data}
            if path == "/page/set_page_exportable":
                kwargs["entity_type"] = "Page"
                if recorded_data and "csv_spec" in recorded_data:
                    kwargs["data"] = dict(recorded_data)
                    kwargs["json_form_fields"] = {"csv_spec": json.loads(kwargs["data"].pop("csv_spec"))}
            setup_actions.append({"method": "web", "kwargs": kwargs, "result": {"status": status}})
        return result

    def preference() -> Any:
        """Read the current ``enable_export_csv_api`` value from the preferences page."""
        request = Request(f"{client.base_url}/preferences/get_prefs", headers={"Cookie": cookie})
        with urlopen(request) as response:
            return json.loads(response.read())["prefs"]["enable_export_csv_api"]["value"]

    def set_preference(value: str) -> None:
        """Change ``enable_export_csv_api`` through the site preferences page."""
        result = web("/preferences/update_prefs", {"pref_type": "site", "enable_export_csv_api": value})
        if not 200 <= result["status"] < 300:
            raise RuntimeError(f"Could not change the export preference: HTTP {result['status']}")

    def csv_ids(value: Any) -> Any:
        """Replace created record IDs that appear as whole CSV cells."""
        if isinstance(value, dict) and isinstance(value.get("results"), str):
            known = {record_id for _, record_id in recorder.tokens}
            value["results"] = re.sub(
                r'"(\d+)"',
                lambda match: f'"{recorder.record_id(int(match.group(1)))}"'
                if int(match.group(1)) in known else match.group(0),
                value["results"],
            )
        return value

    previous = preference()
    if isinstance(client, RestShotgun):
        setup_actions.append({
            "method": "save_web_preference", "kwargs": {"name": "enable_export_csv_api"},
            "result": "<previous:enable_export_csv_api>",
        })
    project = create("Project", {"name": f"{prefix} export"})
    try:
        when = datetime(2026, 2, 3, 16, 5, 6)
        page = create("Page", {"name": f"{prefix} page", "entity_type": "Shot", "project": project})
        spare_page = create("Page", {"name": f"{prefix} spare", "entity_type": "Shot", "project": project})
        tag = create("Tag", {"name": f"{prefix}_tag"})
        sequence = create("Sequence", {"project": project, "code": f"{prefix}_seq", "created_at": when})
        other_sequence = create("Sequence", {"project": project, "code": f"{prefix}_aseq", "created_at": when})
        asset = create("Asset", {"project": project, "code": f"{prefix}_asset", "sg_asset_type": "Prop",
                                 "created_at": when})
        second_asset = create("Asset", {"project": project, "code": f"{prefix}_rock", "created_at": when})
        shot = create("Shot", {
            "project": project, "code": f"{prefix}_sh1", "sg_sequence": sequence, "created_at": when,
            "description": 'say "hi", then\nleave \u00e9', "sg_cut_in": 7, "sg_cut_duration": 12,
            "assets": [asset, second_asset], "tags": [tag], "sg_status_list": "ip",
        })
        second_shot = create("Shot", {
            "project": project, "code": f"{prefix}_sh2", "sg_sequence": other_sequence,
            "created_at": datetime(2026, 2, 3, 0, 0, 1),
        })
        create("Shot", {"project": project, "code": f"{prefix}_sh0", "created_at": datetime(2025, 12, 31, 12, 0, 0)})
        task = create("Task", {
            "project": project, "content": f"{prefix}_task", "entity": shot, "start_date": "2026-03-02",
            "duration": 600 * 5, "est_in_mins": 600, "color": "255,0,0", "milestone": True,
            "created_at": when,
        })
        create("Task", {"project": project, "content": f"{prefix}_task2", "entity": asset, "est_in_mins": 30,
                        "created_at": when})
        create("Task", {"project": project, "content": f"{prefix}_task3", "entity": asset,
                        "start_date": "2026-03-02", "duration": 1200, "created_at": when})
        version = create("Version", {
            "project": project, "code": f"{prefix}_ver", "entity": shot, "frame_count": 24,
            "sg_uploaded_movie": {"url": "https://example.com/movie.mov", "name": "movie link"},
            "client_approved": True, "sg_path_to_frames": "/frames/####.exr", "created_at": when,
        })
        create("Playlist", {"project": project, "code": f"{prefix}_pl", "versions": [version], "created_at": when})

        def spec(entity_type: str, columns: list[str], **extra: Any) -> dict[str, Any]:
            """Build a CSV spec like the web app's list page query."""
            return {
                "request_type": "read", "type": entity_type, "read": ["entities"],
                "filters": {"logical_operator": "and", "conditions": [
                    {"path": "project", "relation": "is", "values": [project]},
                ]},
                "columns": columns, "sorts": [], "include_archived_projects": False, **extra,
            }

        def exportable(target: dict[str, Any], csv_spec: Any, layout: str = "body",
                       display: str = "Default", flag: str = "true") -> dict[str, Any]:
            """Post one ``/page/set_page_exportable`` form."""
            form = {"id": target["id"], "page_display_name": f"{prefix} page", "layout_name": layout,
                    "layout_display_name": display, "exportable": flag, "csrf_token": "ignored"}
            if csv_spec is not None:
                form["csv_spec"] = json.dumps(csv_spec)
            result = web("/page/set_page_exportable", form)
            if isinstance(client, RestShotgun) and trace and isinstance(csv_spec, dict) and 200 <= result["status"] < 300:
                page_id = trace.dynamic_ids.get(("Page", target["id"]), str(target["id"]))
                keys = [(page_id, display)]
                if layout == "body":
                    keys.append((page_id, ""))
                for key in keys:
                    if flag == "true":
                        export_layout_types[key] = csv_spec["type"]
                    else:
                        export_layout_types.pop(key, None)
            return result

        def export(params: Any) -> Any:
            """Call export_page with raw parameters and hide record IDs in the CSV."""
            return csv_ids(rpc("export_page", params))

        def check(label: str, csv_spec: dict[str, Any], **params: Any) -> None:
            """Make the page export one spec, then record the CSV result."""
            exportable(page, csv_spec)
            run(f"csv/{label}", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": None,
                                                **params}))

        set_preference("no")
        for label, params in (
            ("missing_format", {"page_id": page["id"], "layout_name": None}),
            ("missing_page", {"format": "csv", "layout_name": None}),
            ("string_page", {"format": "csv", "page_id": str(page["id"]), "layout_name": None}),
            ("float_page", {"format": "csv", "page_id": page["id"] + 0.5, "layout_name": None}),
            ("null_page", {"format": "csv", "page_id": None, "layout_name": None}),
            ("disabled", {"format": "csv", "page_id": page["id"], "layout_name": None}),
            ("disabled_bad_format", {"format": "xls", "page_id": page["id"], "layout_name": None}),
        ):
            run(f"fault/{label}", lambda params=params: export(params))
        run("fault/disabled_no_params", lambda: export(None))
        set_preference("yes")
        run("fault/bad_format", lambda: export({"format": "xls", "page_id": page["id"], "layout_name": None}))
        run("fault/upper_format", lambda: export({"format": "CSV", "page_id": page["id"], "layout_name": None}))
        run("fault/unknown_page", lambda: export({"format": "csv", "page_id": 2_000_000_000, "layout_name": None}))
        run("fault/not_exportable", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": None}))
        run("fault/list_params", lambda: export([]))
        shots = spec("Shot", ["code", "sg_sequence", "assets", "description", "sg_cut_in", "sg_cut_duration",
                              "created_at", "created_by", "sg_status_list", "project", "image", "tags"])
        run("web/first", lambda: exportable(page, shots))
        run("web/again", lambda: exportable(page, shots))
        run("web/unknown_page", lambda: exportable({"id": 2_000_000_000}, shots))
        run("web/not_json", lambda: exportable(spare_page, "not json"))
        run("web/get", lambda: web("/page/set_page_exportable", None))
        run("csv/client", lambda: csv_ids({"results": client.export_page(page["id"], "csv")}))
        run("fault/bad_format_exportable", lambda: export({"format": "xls", "page_id": page["id"], "layout_name": None}))
        run("fault/upper_format_exportable", lambda: export({"format": "CSV", "page_id": page["id"],
                                                             "layout_name": None}))
        run("fault/bad_format_unknown_page", lambda: export({"format": "xls", "page_id": 2_000_000_000,
                                                              "layout_name": None}))
        run("fault/zero_page", lambda: export({"format": "csv", "page_id": 0, "layout_name": None}))
        run("csv/shots", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": None}))
        run("csv/extra_key", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": None, "x": 1}))
        run("csv/missing_layout_key", lambda: export({"format": "csv", "page_id": page["id"]}))
        run("csv/layout_default", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": "Default"}))
        run("csv/layout_internal", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": "body"}))
        run("csv/layout_unknown", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": "nope"}))
        alt = spec("Shot", ["code", "id"], sorts=[{"column": "code", "direction": "desc"}])
        run("web/alt_layout", lambda: exportable(page, alt, "alt", "Alt Layout"))
        run("csv/alt_layout", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": "Alt Layout"}))
        run("csv/alt_internal", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": "alt"}))
        run("csv/body_after_alt", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": None}))
        run("web/alt_off", lambda: exportable(page, alt, "alt", "Alt Layout", "false"))
        run("csv/alt_off", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": "Alt Layout"}))
        check("dotted", spec("Shot", ["code", "sg_sequence.Sequence.code", "bogus"],
                             column_display_names={"code": "Name!"},
                             sorts=[{"column": "code", "direction": "desc"}]))
        check("dotted_multi_entity", spec("Shot", ["code", "assets.Asset.code"]))
        check("dotted_bogus", spec("Shot", ["code", "sg_sequence.Sequence.bogus"]))
        check("display_name_bogus", spec("Shot", ["code", "bogus"], column_display_names={"bogus": "Bogus"}))
        check("display_name_unused", spec("Shot", ["code"], column_display_names={"sg_cut_in": "Cut"}))
        check("sort_entity", spec("Shot", ["code"], sorts=[{"column": "sg_sequence", "direction": "asc"}]))
        check("sort_field_name", spec("Shot", ["code"], sorts=[{"field_name": "code", "direction": "desc"}]))
        check("sort_two", spec("Shot", ["code", "sg_cut_in"], sorts=[
            {"column": "sg_cut_in", "direction": "desc"}, {"column": "code", "direction": "asc"},
        ]))
        check("filter", spec("Shot", ["code"], filters={"logical_operator": "and", "conditions": [
            {"path": "project", "relation": "is", "values": [project]},
            {"path": "code", "relation": "is", "values": [f"{prefix}_sh2"]},
        ]}))
        check("no_rows", spec("Shot", ["code"], filters={"logical_operator": "and", "conditions": [
            {"path": "project", "relation": "is", "values": [project]},
            {"path": "code", "relation": "is", "values": ["nothing"]},
        ]}))
        check("tasks", spec("Task", ["content", "entity", "start_date", "due_date", "duration", "est_in_mins",
                                     "color", "milestone", "time_logs_sum", "sg_status_list", "entity.Shot.code"]))
        check("versions", spec("Version", ["code", "frame_count", "sg_uploaded_movie", "entity", "playlists",
                                           "sg_path_to_frames", "client_approved", "entity.Shot.sg_cut_in"]))
        check("assets", spec("Asset", ["code", "sg_asset_type", "shots", "tasks"]))
        check("sequences", spec("Sequence", ["code", "shots", "created_at"]))
        check("project", {
            "request_type": "read", "type": "Project", "read": ["entities"],
            "filters": {"logical_operator": "and", "conditions": [
                {"path": "id", "relation": "is", "values": [project["id"]]},
            ]},
            "columns": ["name", "archived", "is_template"], "sorts": [],
        })
        check("other_entity_type", spec("Asset", ["code"], type="Asset"))
        deleted = web_client.delete("Shot", second_shot["id"])
        if deleted is not True:
            raise RuntimeError("Could not retire the synthetic export Shot")
        retired.add(("Shot", second_shot["id"]))
        if isinstance(client, RestShotgun):
            setup_actions.append({
                "method": "delete", "kwargs": {"entity_type": "Shot", "entity_id": second_shot["id"]},
                "result": deleted,
            })
        check("retired_row", spec("Shot", ["code"]))
        deleted = web_client.delete("Page", page["id"])
        if deleted is not True:
            raise RuntimeError("Could not retire the synthetic export Page")
        retired.add(("Page", page["id"]))
        if isinstance(client, RestShotgun):
            setup_actions.append({
                "method": "delete", "kwargs": {"entity_type": "Page", "entity_id": page["id"]},
                "result": deleted,
            })
        run("fault/retired_page", lambda: export({"format": "csv", "page_id": page["id"], "layout_name": None}))
        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        cleaning_up = True
        try:
            set_preference(previous)
            if isinstance(client, RestShotgun) and trace and recorder.steps:
                recorder.steps[-1].setdefault("teardown", []).append({
                    "method": "restore_web_preference", "kwargs": {"name": "enable_export_csv_api"},
                })
        finally:
            records = sorted(recorder.tokens, key=lambda record: record[0] == "Project")
            for entity_type, record_id in records:
                if entity_type not in {"Tag", "Page", "Project"} or (entity_type, record_id) in retired:
                    continue
                deleted = web_client.delete(entity_type, record_id)
                if isinstance(client, RestShotgun) and trace and recorder.steps:
                    recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                        "method": "delete", "kwargs": {"entity_type": entity_type, "entity_id": record_id},
                        "result": deleted,
                    }]))


def capture_follow_queries(
    client: Shotgun, private_values: list[str | None], setup_client: Shotgun | None = None,
) -> list[dict[str, Any]]:
    """Capture follow(), unfollow(), followers(), and following() reference responses.

    Creates isolated synthetic Projects (one archived), HumanUsers (active,
    disabled, and retired), Shots, an Asset, and a Tag, records follow state
    across multi-follower ordering, retirement, post-retirement follows,
    revival, and unfollow, then retires all created records.
    """
    prefix = f"fsgfol{uuid4().hex[:10]}"
    recorder = RawRpcRecorder(client, prefix)
    setup = rpc_setup_client(client, setup_client)
    trace = _ACTIVE_REQUEST_TRACE.get()
    setup_actions = []
    run, rpc = recorder.run, recorder.rpc
    created: list[dict[str, Any]] = []
    retired: set[tuple[str, int]] = set()

    def make(entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create one synthetic record and remember it for cleanup."""
        record = recorder.create_setup(setup, setup_actions, entity_type, data)
        created.append(record)
        return record

    def transition(method: str, record: dict[str, Any], actions: list[dict[str, Any]]) -> None:
        """Retire or revive one seed record and record the intervening operation."""
        kwargs = {"entity_type": record["type"], "entity_id": record["id"]}
        result = getattr(setup, method)(**kwargs)
        if result is not True:
            raise RuntimeError(f"Could not {method} synthetic {record['type']} for follow capture")
        key = (record["type"], record["id"])
        if method == "delete":
            retired.add(key)
        else:
            retired.remove(key)
        if isinstance(client, RestShotgun):
            actions.append({"method": method, "kwargs": kwargs, "result": result})

    try:
        project = make("Project", {"name": f"{prefix} proj"})
        archived = make("Project", {"name": f"{prefix} arch", "archived": True})
        u_act = make("HumanUser", {
            "login": f"{prefix}_act", "firstname": prefix, "lastname": "Act",
            "sg_status_list": "act", "projects": [project, archived],
        })
        u_dis = make("HumanUser", {
            "login": f"{prefix}_dis", "firstname": prefix, "lastname": "Dis",
            "sg_status_list": "dis", "projects": [project, archived],
        })
        u_ret = make("HumanUser", {
            "login": f"{prefix}_ret", "firstname": prefix, "lastname": "Ret",
            "sg_status_list": "act", "projects": [project, archived],
        })
        shot_act = make("Shot", {"code": f"{prefix}_act_sh", "project": project})
        shot_arch = make("Shot", {"code": f"{prefix}_arch_sh", "project": archived})
        shot_ret = make("Shot", {"code": f"{prefix}_ret_sh", "project": project})
        asset = make("Asset", {"code": f"{prefix}_as", "project": project})
        tag = make("Tag", {"name": f"{prefix}_tag"})

        run("follow/u_ret_shot_act", lambda: rpc("follow", {"user": u_ret, "entity": shot_act}))
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[-1]["setup"] = trace.normalize(setup_actions)
        run("follow/u_act_shot_act", lambda: rpc("follow", {"user": u_act, "entity": shot_act}))
        run("follow/u_dis_shot_act", lambda: rpc("follow", {"user": u_dis, "entity": shot_act}))
        run("follow/u_act_shot_arch", lambda: rpc("follow", {"user": u_act, "entity": shot_arch}))
        run("follow/u_act_shot_ret", lambda: rpc("follow", {"user": u_act, "entity": shot_ret}))
        run("follow/u_act_tag", lambda: rpc("follow", {"user": u_act, "entity": tag}))
        run("follow/u_dis_asset", lambda: rpc("follow", {"user": u_dis, "entity": asset}))
        run("follow/u_ret_asset", lambda: rpc("follow", {"user": u_ret, "entity": asset}))

        run("before_retire/following_u_act", lambda: rpc("following", {"user": u_act}))
        run("before_retire/following_u_dis", lambda: rpc("following", {"user": u_dis}))
        run("before_retire/following_u_ret", lambda: rpc("following", {"user": u_ret}))
        run("before_retire/followers_shot_act", lambda: rpc("followers", {"entity": shot_act}))
        run("before_retire/followers_shot_arch", lambda: rpc("followers", {"entity": shot_arch}))
        run("before_retire/followers_asset", lambda: rpc("followers", {"entity": asset}))

        retire_actions = []
        transition("delete", u_ret, retire_actions)
        transition("delete", shot_ret, retire_actions)
        run("after_retire/following_u_act", lambda: rpc("following", {"user": u_act}))
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[-1]["setup"] = trace.normalize(retire_actions)
        run("after_retire/following_u_ret", lambda: rpc("following", {"user": u_ret}))
        run("after_retire/followers_shot_act", lambda: rpc("followers", {"entity": shot_act}))
        run("after_retire/followers_shot_ret", lambda: rpc("followers", {"entity": shot_ret}))

        run("after_retire/follow_u_ret_tag", lambda: rpc("follow", {"user": u_ret, "entity": tag}))
        run("after_retire/following_u_ret_post_follow", lambda: rpc("following", {"user": u_ret}))
        run("after_retire/followers_tag", lambda: rpc("followers", {"entity": tag}))

        revive_actions = []
        transition("revive", u_ret, revive_actions)
        transition("revive", shot_ret, revive_actions)
        run("after_revive/following_u_act", lambda: rpc("following", {"user": u_act}))
        if isinstance(client, RestShotgun) and trace:
            recorder.steps[-1]["setup"] = trace.normalize(revive_actions)
        run("after_revive/following_u_ret", lambda: rpc("following", {"user": u_ret}))
        run("after_revive/followers_shot_act", lambda: rpc("followers", {"entity": shot_act}))
        run("after_revive/followers_shot_ret", lambda: rpc("followers", {"entity": shot_ret}))

        run("unfollow/u_dis_shot_act", lambda: rpc("unfollow", {"user": u_dis, "entity": shot_act}))
        run("after_unfollow/followers_shot_act", lambda: rpc("followers", {"entity": shot_act}))
        run("after_unfollow/following_u_dis", lambda: rpc("following", {"user": u_dis}))

        check_public_data(recorder.steps, private_values)
        return recorder.steps
    finally:
        for record in reversed(created):
            if (record["type"], record["id"]) in retired:
                continue
            deleted = setup.delete(record["type"], record["id"])
            if isinstance(client, RestShotgun) and trace and recorder.steps:
                recorder.steps[-1].setdefault("teardown", []).extend(trace.normalize([{
                    "method": "delete", "kwargs": {"entity_type": record["type"], "entity_id": record["id"]},
                    "result": deleted,
                }]))


class MagicFieldRecorder(NoteMutationRecorder):
    """Also hide the times that some links carry as text."""

    def normalize(self, value: Any) -> Any:
        """Replace site details and any UTC time written inside text."""
        value = super().normalize(value)
        if isinstance(value, str):
            return re.sub(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d UTC", "<time>", value)
        return value


class MagicFieldScenario:
    """Share the setup and recording steps the server-computed field scenarios need.

    Each scenario works in its own disposable Project, records labelled steps
    with ``NoteMutationRecorder`` placeholders, and removes what it made.
    """

    def __init__(self, client: Shotgun, name: str) -> None:
        """Create the scenario's Project and remember the caller for placeholders."""
        self.client = client
        self.name = name
        self.recorder = MagicFieldRecorder(client)
        self.created: list[tuple[str, int]] = []
        self.project_name = f"fake-sg magic {name} {uuid4().hex}"
        self.project = self.make("Project", {"name": self.project_name})
        author = client.find_one("Project", [["id", "is", self.project["id"]]], ["created_by"])["created_by"]
        # Requests are recorded as sent, so the caller's link leaves out their name.
        self.caller = entity_link(author)
        self.caller_name = author["name"]
        self.recorder.caller = author
        # Text that differs between sites, and what full event records show instead.
        self.hidden = {self.caller_name: "<caller>", self.project_name: "<project>"}

    def make(self, entity_type: str, data: dict[str, Any]) -> dict[str, Any]:
        """Create a setup record, remember it for removal, and return its link."""
        record = self.recorder.create(entity_type, data)
        self.created.append((entity_type, record["id"]))
        return entity_link(record)

    def run(self, label: str, call: Callable[[], Any], creates: bool = False) -> Any:
        """Record one labelled step, removing any records it creates afterwards."""
        result = self.recorder.run(f"{self.name}.{label}", call, creates)
        if creates and isinstance(result, dict):
            self.created.append((result["type"], result["id"]))
        return result

    def read(self, label: str, record: dict[str, Any], fields: list[str]) -> Any:
        """Record one record's fields."""
        return self.run(label, lambda: self.client.find_one(
            record["type"], [["id", "is", record["id"]]], fields,
        ))

    def update(self, label: str, record: dict[str, Any], data: dict[str, Any]) -> Any:
        """Record one update's result or fault."""
        return self.run(label, lambda: self.client.update(record["type"], record["id"], data))

    def names(self, label: str, entity_type: str, filters: list[Any], field: str = "code",
              order: list[dict[str, str]] | None = None) -> Any:
        """Record which of the scenario's records match some filters, in order."""
        return self.run(label, lambda: [
            row[field] for row in self.client.find(entity_type, filters, [field], order=order or [])
        ])

    def events(self, label: str, action: Callable[[], Any], entity_types: list[str]) -> Any:
        """Record the events one write logs for some record types."""
        def observe() -> Any:
            """Run the write between two looks at the event log."""
            marker = newest_event_id(self.client)
            action()
            return logged_events(self.client, marker, entity_types)
        return self.run(label, observe)

    def full_events(self, label: str, action: Callable[[], Any]) -> Any:
        """Record everything the events of one write say, with site details replaced.

        IDs, UUIDs, and the server's address become placeholders. A write that
        faults is recorded as its fault.
        """
        def hide(value: Any, key: str = "") -> Any:
            """Replace the details of a value that differ between sites."""
            if isinstance(value, dict):
                image = value.get("field_data_type") == "image"
                return {
                    name: hide(item, "id" if image and name in ("old_value", "new_value") else name)
                    for name, item in value.items()
                }
            if isinstance(value, list):
                return [hide(item) for item in value]
            if type(value) is int and (key == "id" or key.endswith("_id")):
                return "<id>"
            if not isinstance(value, str):
                return value
            if key.endswith("uuid"):
                return "<uuid>"
            for private, placeholder in self.hidden.items():
                value = value.replace(private, placeholder)
            value = re.sub(r"https?://[^/\s\"]+(?=/images/)", "", value)
            return re.sub(r"(/api_image/|/attachment/|/full/Attachment/)\d+", r"\1<id>", value)

        def observe() -> Any:
            """Run the write between two looks at the event log."""
            marker = newest_event_id(self.client)
            action()
            rows = self.client.find(
                "EventLogEntry", [["id", "greater_than", marker]],
                ["event_type", "attribute_name", "description", "entity", "project", "meta"],
                order=[{"field_name": "id", "direction": "asc"}],
            )
            return [
                [row["event_type"], row["attribute_name"], hide(row["description"]),
                 row["entity"] and row["entity"]["type"], row["project"] is not None, hide(row["meta"])]
                for row in rows
            ]
        return self.run(label, observe)

    def finish(self) -> None:
        """Retire everything the scenario made, newest first."""
        for entity_type, record_id in reversed(self.created):
            try:
                self.client.delete(entity_type, record_id)
            except Fault:
                # Some records are already gone or, like PageHit, cannot be retired.
                pass


def magic_scenario(body: Callable[[MagicFieldScenario], None]) -> Callable[[Shotgun], list[dict[str, Any]]]:
    """Turn a scenario body into a function that runs it and always cleans up."""
    @functools.wraps(body)
    def scenario(client: Shotgun) -> list[dict[str, Any]]:
        """Run the body against a client and return its recorded steps.

        Entity-hash trimming is off, as it sends keys in a random order that
        faults would echo.
        """
        previous = shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION
        shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = True
        case = MagicFieldScenario(client, body.__name__.removeprefix("magic_"))
        try:
            body(case)
        finally:
            case.finish()
            shotgun_module.SHOTGUN_API_DISABLE_ENTITY_OPTIMIZATION = previous
        return case.recorder.steps
    return scenario


@magic_scenario
def magic_open_notes(case: MagicFieldScenario) -> None:
    """Record how ``open_notes`` follows Note status, links, and retirement."""
    client, project = case.client, case.project
    shot = case.make("Shot", {"project": project, "code": "a"})
    other = case.make("Shot", {"project": project, "code": "b"})
    task = case.make("Task", {"project": project, "content": "t", "entity": shot})
    fields = ["open_notes", "open_notes_count", "notes"]
    case.read("none", shot, fields)
    notes = [
        case.make("Note", {"project": project, "subject": f"n{index}", "content": f"body-{index}",
                           "note_links": [shot], "tasks": [task], "sg_status_list": status})
        for index, status in enumerate(["opn", "ip", "clsd"])
    ]
    case.read("statuses", shot, fields)
    case.read("task", task, fields)
    for label, status in (("closed", "clsd"), ("reopened", "opn"), ("no_status", None)):
        case.update(f"set_{label}", notes[0], {"sg_status_list": status})
        case.read(label, shot, fields)
    case.update("restore_status", notes[0], {"sg_status_list": "opn"})
    base = ["project", "is", project]
    for label, condition in (
        ("is_none", ["open_notes", "is", None]), ("is_not_none", ["open_notes", "is_not", None]),
        ("is_open", ["open_notes", "is", notes[0]]), ("is_closed", ["open_notes", "is", notes[2]]),
        ("is_not_open", ["open_notes", "is_not", notes[0]]), ("is_not_closed", ["open_notes", "is_not", notes[2]]),
        ("in", ["open_notes", "in", [notes[1], notes[2]]]), ("in_closed", ["open_notes", "in", [notes[2]]]),
        ("not_in_closed", ["open_notes", "not_in", [notes[2]]]),
        ("name", ["open_notes", "name_contains", "n1"]), ("name_closed", ["open_notes", "name_contains", "n2"]),
        ("dotted", ["open_notes.Note.subject", "is", "n1"]),
        ("dotted_closed", ["open_notes.Note.subject", "is", "n2"]),
        ("count", ["open_notes_count", "is", 2]),
    ):
        case.names(f"filter_{label}", "Shot", [base, condition])
    case.names("filter_task_closed", "Task", [base, ["open_notes", "is", notes[2]]], "content")
    case.names("filter_task_open", "Task", [base, ["open_notes", "is", notes[0]]], "content")
    case.names("sort", "Shot", [base], order=[{"field_name": "open_notes", "direction": "asc"}])
    case.run("dotted_return", lambda: client.find_one(
        "Task", [["id", "is", task["id"]]], ["entity.Shot.open_notes", "entity.Shot.open_notes_count"]))
    case.update("write", shot, {"open_notes": [notes[2]]})
    case.run("write_create", lambda: client.create("Shot", {"project": project, "code": "c", "open_notes": []}))
    case.make("Note", {"project": project, "subject": "only", "sg_status_list": "clsd",
                       "note_links": [case.make("Shot", {"project": project, "code": "d"})]})
    for label, condition in (
        ("is_none", ["open_notes", "is", None]), ("is_not_none", ["open_notes", "is_not", None]),
        ("type", ["open_notes", "type_is", "Note"]), ("not_type", ["open_notes", "type_is_not", "Note"]),
        ("name", ["open_notes", "name_is", "only"]), ("not_name", ["open_notes", "name_not_contains", "only"]),
        ("dotted", ["open_notes.Note.subject", "is", "only"]),
    ):
        case.names(f"only_closed_{label}", "Shot", [base, condition])
    case.update("move", notes[1], {"note_links": [other]})
    case.read("moved_from", shot, fields)
    case.read("moved_to", other, fields)
    client.delete("Note", notes[0]["id"])
    case.read("retired", shot, fields)
    client.revive("Note", notes[0]["id"])
    case.read("revived", shot, fields)


@magic_scenario
def magic_sibling_tasks(case: MagicFieldScenario) -> None:
    """Record ``sibling_tasks`` membership and the assignee-driven Task figures."""
    client, project = case.client, case.project
    shot = case.make("Shot", {"project": project, "code": "a"})
    other = case.make("Shot", {"project": project, "code": "b"})
    steps = [
        case.make("Step", {"code": f"magic {letter} {uuid4().hex}", "entity_type": "Shot"}) for letter in "ab"
    ]
    tasks = {
        name: case.make("Task", {"project": project, "content": name, **data})
        for name, data in (
            ("one", {"entity": shot, "step": steps[0]}), ("two", {"entity": shot, "step": steps[1]}),
            ("three", {"entity": shot}), ("elsewhere", {"entity": other, "step": steps[0]}),
            ("unlinked", {}), ("unlinked_too", {}), ("on_project", {"entity": project}),
        )
    }
    for name, task in tasks.items():
        case.read(name, task, ["sibling_tasks"])
    base = ["project", "is", project]
    for label, condition in (
        ("is", ["sibling_tasks", "is", tasks["one"]]), ("is_not", ["sibling_tasks", "is_not", tasks["one"]]),
        ("none", ["sibling_tasks", "is", None]), ("in", ["sibling_tasks", "in", [tasks["one"]]]),
        ("name", ["sibling_tasks", "name_contains", "tw"]),
        ("dotted", ["sibling_tasks.Task.content", "is", "two"]),
        ("dotted_status", ["sibling_tasks.Task.sg_status_list", "is", "wtg"]),
    ):
        case.names(f"filter_{label}", "Task", [base, condition], "content")
    case.update("write", tasks["one"], {"sibling_tasks": [tasks["elsewhere"]]})
    case.update("move", tasks["two"], {"entity": other})
    case.read("moved_from", tasks["one"], ["sibling_tasks"])
    case.read("moved_to", tasks["elsewhere"], ["sibling_tasks"])
    client.delete("Task", tasks["three"]["id"])
    case.read("retired", tasks["one"], ["sibling_tasks"])


@magic_scenario
def magic_workload(case: MagicFieldScenario) -> None:
    """Record the assignee count and calculated workload fields."""
    client, project = case.client, case.project
    users = [
        case.make("HumanUser", {"login": f"magic-{uuid4().hex}", "firstname": f"Work{letter}", "lastname": "Load",
                                "email": f"{letter}@example.invalid", "sg_status_list": "dis"})
        for letter in "ab"
    ]
    group = case.make("Group", {"code": f"magic {uuid4().hex}", "users": users})
    fields = ["workload_assignee_count", "workload", "workload_per_day", "workload_per_day_per_assignee", "duration"]
    dates = {"start_date": "2026-01-05", "due_date": "2026-01-09"}
    tasks = {
        name: case.make("Task", {"project": project, "content": name, **data})
        for name, data in (
            ("bare", {}), ("dated", dates), ("one", {**dates, "task_assignees": users[:1]}),
            ("both", {**dates, "task_assignees": users}), ("group", {**dates, "task_assignees": [group]}),
            ("mixed", {**dates, "task_assignees": [group, users[0]]}), ("undated", {"task_assignees": users[:1]}),
        )
    }
    for name, task in tasks.items():
        case.read(name, task, fields)
    case.update("assign", tasks["bare"], {"task_assignees": users})
    case.read("assigned", tasks["bare"], fields)
    case.events("unassign_events", lambda: client.update("Task", tasks["bare"]["id"], {"task_assignees": []}), ["Task"])
    case.read("unassigned", tasks["bare"], fields)
    base = ["project", "is", project]
    case.names("filter", "Task", [base, ["workload_assignee_count", "greater_than", 0]], "content")
    case.names("sort", "Task", [base], "content", [
        {"field_name": "workload_assignee_count", "direction": "desc"}, {"field_name": "content", "direction": "asc"}])
    case.run("summarize", lambda: client.summarize(
        "Task", [base], [{"field": "workload_assignee_count", "type": "sum"}]))
    case.update("write", tasks["one"], {"workload_assignee_count": 3})
    client.delete("HumanUser", users[0]["id"])
    case.read("user_retired", tasks["both"], [*fields, "task_assignees"])


@magic_scenario
def magic_tag_usage(case: MagicFieldScenario) -> None:
    """Record how ``Tag.usage`` counts tagged records."""
    client, project = case.client, case.project
    tags = {letter: case.make("Tag", {"name": f"magic-{letter}-{uuid4().hex}"}) for letter in "ab"}
    shot = case.make("Shot", {"project": project, "code": "a", "tags": [tags["a"], tags["b"]]})
    asset = case.make("Asset", {"project": project, "code": "a", "tags": [tags["a"]]})
    case.read("used_twice", tags["a"], ["usage"])
    case.read("used_once", tags["b"], ["usage"])
    ids = ["id", "in", [tag["id"] for tag in tags.values()]]
    for label, condition in (("is", ["usage", "is", 2]), ("greater", ["usage", "greater_than", 0]),
                             ("less", ["usage", "less_than", 2]), ("none", ["usage", "is", None])):
        case.names(f"filter_{label}", "Tag", [ids, condition], "name")
    for direction in ("asc", "desc"):
        case.names(f"sort_{direction}", "Tag", [ids], "name", [{"field_name": "usage", "direction": direction}])
    case.run("summarize", lambda: client.summarize("Tag", [ids], [{"field": "usage", "type": "sum"}]))
    case.run("dotted", lambda: client.find("Shot", [["id", "is", shot["id"]], ["tags.Tag.usage", "is", 2]], ["code"]))
    case.update("write", tags["a"], {"usage": 5})
    case.run("write_create", lambda: client.create("Tag", {"name": f"magic-{uuid4().hex}", "usage": 5}))
    case.update("untag", shot, {"tags": [tags["b"]]})
    case.read("untagged", tags["a"], ["usage"])
    client.delete("Asset", asset["id"])
    case.read("record_retired", tags["a"], ["usage"])
    client.revive("Asset", asset["id"])
    case.read("record_revived", tags["a"], ["usage"])


@magic_scenario
def magic_display_names(case: MagicFieldScenario) -> None:
    """Record writes to ``cached_display_name`` and to people's joined names."""
    client, project = case.client, case.project
    records = {
        "shot": case.make("Shot", {"project": project, "code": "real"}),
        "task": case.make("Task", {"project": project, "content": "real"}),
        "note": case.make("Note", {"project": project, "subject": "real", "content": "x"}),
        "version": case.make("Version", {"project": project, "code": "real"}),
    }
    for name, record in records.items():
        case.update(f"write_{name}", record, {"cached_display_name": "manual"})
        case.read(f"after_{name}", record, ["cached_display_name"])
    created = case.run("create", lambda: client.create(
        "Shot", {"project": project, "code": "made", "cached_display_name": "manual"}), True)
    if created:
        case.read("created", created, ["code", "cached_display_name"])
    case.run("write_with_code", lambda: client.update(
        "Shot", records["shot"]["id"], {"cached_display_name": "manual", "code": "renamed"}))
    case.read("after_code", records["shot"], ["code", "cached_display_name"])
    case.run("write_after_code", lambda: client.update(
        "Shot", records["shot"]["id"], {"code": "again", "cached_display_name": "manual"}))
    case.run("write_code_back", lambda: client.update("Shot", records["shot"]["id"], {"code": "renamed"}))
    case.events("events", lambda: client.update(
        "Shot", records["shot"]["id"], {"cached_display_name": "again"}), ["Shot"])
    case.names("filter", "Shot", [["project", "is", project], ["cached_display_name", "is", "renamed"]])
    names = ["name", "firstname", "lastname", "cached_display_name"]
    for kind in ("HumanUser", "ClientUser"):
        extra = {"login": f"magic-{uuid4().hex}", "sg_status_list": "dis"} if kind == "HumanUser" else {}
        person = case.make(kind, {"firstname": "First", "lastname": "Last", "email": f"{uuid4().hex}@example.invalid",
                                  **extra})
        case.read(f"{kind}_new", person, names)
        for label, data in (
            ("name", {"name": "Renamed Person"}), ("three", {"name": "One Two Three"}), ("single", {"name": "Single"}),
            ("spaces", {"name": "  Wide   Gap  "}), ("first", {"firstname": "Other"}), ("last", {"lastname": "Final"}),
            ("no_first", {"firstname": None}), ("both", {"firstname": "A", "lastname": "B", "name": "C D"}),
            ("both_after", {"name": "E F", "firstname": "G"}), ("empty", {"name": ""}), ("none", {"name": None}),
        ):
            case.update(f"{kind}_write_{label}", person, data)
            case.read(f"{kind}_after_{label}", person, names)
        case.events(f"{kind}_events", lambda: client.update(kind, person["id"], {"name": "Event Person"}), [kind])
        extra = {"login": f"magic-{uuid4().hex}", "sg_status_list": "dis"} if kind == "HumanUser" else {}
        made = case.run(f"{kind}_create_named", lambda: client.create(
            kind, {"name": "Made Whole", "email": f"{uuid4().hex}@example.invalid", **extra}), True)
        if made:
            case.read(f"{kind}_created_named", made, names)


@magic_scenario
def magic_approval(case: MagicFieldScenario) -> None:
    """Record how client approval stamps a Version's time and user."""
    client, project = case.client, case.project
    fields = ["client_approved", "client_approved_at", "client_approved_by"]
    when = datetime(2020, 1, 2, 3, 4, 5, tzinfo=timezone.utc)
    user = case.make("HumanUser", {"login": f"magic-{uuid4().hex}", "firstname": "Ap", "lastname": "Prover",
                                   "email": f"{uuid4().hex}@example.invalid", "sg_status_list": "dis"})

    def stamped(label: str, record: dict[str, Any]) -> None:
        """Record the fields, showing whether the time is the fixed one or a new stamp."""
        def look() -> Any:
            """Read the approval fields with a comparable time."""
            row = client.find_one("Version", [["id", "is", record["id"]]], fields)
            at = row["client_approved_at"]
            # Clients differ in how they convert times, but never by a year.
            row["client_approved_at"] = None if at is None else "fixed" if at.year == when.year else "now"
            return row
        case.run(label, look)

    version = case.make("Version", {"project": project, "code": "v"})
    stamped("new", version)
    for label, data in (
        ("approve", {"client_approved": True}), ("approve_again", {"client_approved": True}),
        ("set_at", {"client_approved_at": when}), ("set_by", {"client_approved_by": user}),
        ("approve_kept", {"client_approved": True}), ("unapprove", {"client_approved": False}),
        ("at_unapproved", {"client_approved_at": when}), ("unapprove_again", {"client_approved": False}),
        ("approve_with", {"client_approved": True, "client_approved_at": when, "client_approved_by": user}),
        ("reset", {"client_approved": False}),
        ("approve_after", {"client_approved_at": when, "client_approved_by": user, "client_approved": True}),
    ):
        case.run(f"write_{label}", lambda data=data: sorted(client.update("Version", version["id"], data)))
        stamped(f"after_{label}", version)
    case.events("events_unapprove", lambda: client.update("Version", version["id"], {"client_approved": False}), ["Version"])
    case.events("events_approve", lambda: client.update("Version", version["id"], {"client_approved": True}), ["Version"])
    for label, data in (("approved", {"client_approved": True}), ("timed", {"client_approved_at": when}),
                        ("full", {"client_approved": True, "client_approved_at": when, "client_approved_by": user})):
        made = case.make("Version", {"project": project, "code": label, **data})
        stamped(f"created_{label}", made)


@magic_scenario
def magic_viewer_state(case: MagicFieldScenario) -> None:
    """Record per-caller read, viewed, and favorite fields and their times."""
    client, project = case.client, case.project
    version = case.make("Version", {"project": project, "code": "v"})
    playlist = case.make("Playlist", {"project": project, "code": "p"})
    ticket = case.make("Ticket", {"project": project, "title": "t"})
    delivery = case.make("Delivery", {"project": project, "title": "d"})
    for record, field, stamp in (
        (version, "viewed_by_current_user", "viewed_by_current_user_at"),
        (playlist, "media_center_viewed_by_current_user", "media_center_viewed_by_current_user_at"),
        (ticket, "read_by_current_user", None), (delivery, "read_by_current_user", None),
    ):
        kind = record["type"]
        fields = [field, *([stamp] if stamp else [])]
        case.read(f"{kind}_new", record, fields)
        base = ["project", "is", project]
        name = "title" if kind in ("Ticket", "Delivery") else "code"
        for state in ("unread", "read", None):
            case.update(f"{kind}_write_{state}", record, {field: state})
            case.read(f"{kind}_after_{state}", record, fields)
            for value in ("read", "unread"):
                case.names(f"{kind}_filter_{state}_{value}", kind, [base, [field, "is", value]], name)
        case.update(f"{kind}_write_other", record, {field: "seen"})
        if stamp:
            def moved(kind: str = kind, record: dict[str, Any] = record, field: str = field, stamp: str = stamp) -> bool:
                """Tell whether marking a viewed record viewed again changes its time."""
                before = client.find_one(kind, [["id", "is", record["id"]]], [stamp])[stamp]
                sleep(1.1)
                client.update(kind, record["id"], {field: "read"})
                return client.find_one(kind, [["id", "is", record["id"]]], [stamp])[stamp] != before

            case.run(f"{kind}_marked_again", moved)
            case.run(f"{kind}_summarize_stamp", lambda kind=kind, stamp=stamp: client.summarize(
                kind, [base], [{"field": stamp, "type": "latest"}]))
            case.names(f"{kind}_filter_stamp", kind, [base, [stamp, "is_not", None]], name)
            case.names(f"{kind}_filter_stamp_none", kind, [base, [stamp, "is", None]], name)
            case.names(f"{kind}_sort_stamp", kind, [base], name, [{"field_name": stamp, "direction": "desc"}])
            case.update(f"{kind}_write_stamp", record, {stamp: datetime(2020, 1, 1, tzinfo=timezone.utc)})
    for record in (ticket, delivery):
        case.read(f"{record['type']}_reply_content", record, ["reply_content"])
        case.update(f"{record['type']}_write_reply_content", record, {"reply_content": "x"})
        case.make("Reply", {"entity": record, "content": "first"})
        case.make("Reply", {"entity": record, "content": "second"})
        case.read(f"{record['type']}_replied", record, ["reply_content", "replies", "read_by_current_user"])


@magic_scenario
def magic_pages(case: MagicFieldScenario) -> None:
    """Record a Page's visit totals and per-caller fields."""
    client, project = case.client, case.project
    page = case.make("Page", {"project": project, "name": "a", "entity_type": "Shot"})
    fields = ["hits_last_month", "accesses_by_current_user", "last_accessed", "last_accessed_by_current_user"]
    more = ["admin", "system_owned", "page_type", "default_type", "ui_category", "current_user_favorite",
            "current_user_can_see", "shared"]
    case.read("new", page, fields)
    case.read("defaults", page, more)
    user = case.make("HumanUser", {"login": f"magic-{uuid4().hex}", "firstname": "Page", "lastname": "Visitor",
                                   "email": f"{uuid4().hex}@example.invalid", "sg_status_list": "dis"})
    case.run("hits", lambda: [
        [hit["page"], hit["user"]] for hit in client.find("PageHit", [["page", "is", page]], ["page", "user"])
    ])
    for label, data in (("anonymous", {}), ("caller", {"user": case.caller}), ("other", {"user": user})):
        case.run(f"hit_{label}", lambda data=data: client.create("PageHit", {"page": page, **data}), True)
        case.read(f"after_{label}", page, fields)
    base = [["project", "is", project], ["name", "is", "a"]]
    for label, condition in (
        ("hits", ["hits_last_month", "greater_than", 1]), ("accesses", ["accesses_by_current_user", "greater_than", 0]),
        ("accessed", ["last_accessed", "is_not", None]), ("accessed_mine", ["last_accessed_by_current_user", "is_not", None]),
        ("favorite", ["current_user_favorite", "is", True]), ("not_favorite", ["current_user_favorite", "is", False]),
        ("can_see", ["current_user_can_see", "is", True]), ("admin", ["admin", "is", False]),
    ):
        case.names(f"filter_{label}", "Page", [*base, condition], "name")
    for field in fields:
        case.names(f"sort_{field}", "Page", base, "name", [{"field_name": field, "direction": "desc"}])
        case.update(f"write_{field}", page, {field: 1})
        case.run(f"summarize_{field}", lambda field=field: client.summarize(
            "Page", base, [{"field": field, "type": "maximum" if "access" in field and "by" in field else "sum"}]))
    case.events("create_events", lambda: client.create(
        "Page", {"project": project, "name": "c", "entity_type": "Shot"}), ["Page", "PageHit"])
    for value in (True, False, None):
        case.update(f"favorite_{value}", page, {"current_user_favorite": value})
        case.read(f"after_favorite_{value}", page, ["current_user_favorite"])
    for field, value in (("page_type", "canvas"), ("admin", True), ("system_owned", True), ("default_type", "x"),
                         ("ui_category", "x"), ("current_user_can_see", True)):
        case.update(f"write_{field}", page, {field: value})
        case.run(f"create_{field}", lambda field=field, value=value: client.create(
            "Page", {"project": project, "name": "b", "entity_type": "Shot", field: value}), True)


@magic_scenario
def magic_sharing(case: MagicFieldScenario) -> None:
    """Record Playlist share counts, share keys, and lock stamps."""
    client, project = case.client, case.project
    playlist = case.make("Playlist", {"project": project, "code": "p"})
    case.read("none", playlist, ["external_share_count"])
    user = case.caller
    disabled = case.make("HumanUser", {"login": f"magic-{uuid4().hex}", "firstname": "Share", "lastname": "Target",
                                       "email": f"{uuid4().hex}@example.invalid", "sg_status_list": "dis"})
    shares = []
    for label, data in (("first", {"user": user}), ("again", {"user": user}), ("disabled", {"user": disabled}),
                        ("no_user", {}), ("null_user", {"user": None})):
        made = case.run(f"share_{label}", lambda data=data: client.create(
            "PlaylistShare", {"playlist": playlist, **data}), True)
        case.read(f"count_{label}", playlist, ["external_share_count"])
        if made:
            shares.append(made)
    case.run("live", lambda: [
        [share["id"] == made["id"] for made in shares] for share in client.find("PlaylistShare", [["playlist", "is", playlist]])
    ])

    def key_shape() -> Any:
        """Describe the generated key without storing it."""
        key = client.find_one("PlaylistShare", [["id", "is", shares[1]["id"]]], ["access_key"])["access_key"]
        return [len(key), re.fullmatch(r"[A-Za-z0-9_-]+", key) is not None]

    case.run("access_key", key_shape)
    case.run("defaults", lambda: client.find_one("PlaylistShare", [["id", "is", shares[1]["id"]]], [
        "access_count", "last_accessed", "revoked_at", "revoked_by", "expiry_count", "expiry_period", "group_id",
        "allow_download_source_file", "can_see_notes", "require_user_authentication", "downloaded_media",
        "display_thumbnails_in_emails", "email_message", "cached_display_name"]))
    case.run("write_key", lambda: client.update("PlaylistShare", shares[1]["id"], {"access_key": "x"}))
    case.run("create_key", lambda: client.create("PlaylistShare", {"playlist": playlist, "user": user, "access_key": "x"}))
    case.run("revoke", lambda: client.update(
        "PlaylistShare", shares[1]["id"], {"revoked_at": datetime(2020, 1, 1, tzinfo=timezone.utc)}))
    case.read("count_revoked", playlist, ["external_share_count"])
    case.run("unrevoke", lambda: client.update("PlaylistShare", shares[1]["id"], {"revoked_at": None}))
    case.run("retire", lambda: client.delete("PlaylistShare", shares[1]["id"]))
    case.read("count_retired", playlist, ["external_share_count"])
    case.run("revive", lambda: client.revive("PlaylistShare", shares[1]["id"]))
    case.read("count_revived", playlist, ["external_share_count"])
    base = ["project", "is", project]
    case.names("filter", "Playlist", [base, ["external_share_count", "greater_than", 0]])
    case.names("sort", "Playlist", [base], order=[{"field_name": "external_share_count", "direction": "desc"}])
    case.update("write", playlist, {"external_share_count": 9})
    case.run("summarize", lambda: client.summarize(
        "Playlist", [base], [{"field": "external_share_count", "type": "sum"}]))
    case.events("events", lambda: client.create("PlaylistShare", {"playlist": playlist, "user": user}),
                ["PlaylistShare", "Playlist"])
    case.run("no_playlist", lambda: client.create("PlaylistShare", {"user": user}))


@magic_scenario
def magic_totals(case: MagicFieldScenario) -> None:
    """Record TaskTemplate counts, Ticket time totals, contracts, and split lengths."""
    client, project = case.client, case.project
    template = case.make("TaskTemplate", {"code": f"magic {uuid4().hex}", "entity_type": "Shot"})
    case.read("template_empty", template, ["task_count"])
    tasks = [case.make("Task", {"content": f"t{index}", "task_template": template}) for index in range(2)]
    case.read("template_two", template, ["task_count"])
    client.delete("Task", tasks[1]["id"])
    case.read("template_retired", template, ["task_count"])
    ids = ["id", "is", template["id"]]
    case.run("template_filter", lambda: len(client.find("TaskTemplate", [ids, ["task_count", "is", 1]])))
    case.run("template_sort", lambda: len(client.find(
        "TaskTemplate", [ids], order=[{"field_name": "task_count", "direction": "asc"}])))
    for kind in ("sum", "maximum", "count"):
        case.run(f"template_summarize_{kind}", lambda kind=kind: client.summarize(
            "TaskTemplate", [ids], [{"field": "task_count", "type": kind}]))
    case.run("template_dotted", lambda: client.find_one("Task", [["id", "is", tasks[0]["id"]]], [
        "task_template.TaskTemplate.task_count"]))
    case.update("template_write", template, {"task_count": 4})
    ticket = case.make("Ticket", {"project": project, "title": "t"})
    fields = ["time_logs_sum"]
    case.read("ticket_empty", ticket, fields)
    logs = [case.make("TimeLog", {"project": project, "entity": ticket, "duration": minutes}) for minutes in (90, 30)]
    case.read("ticket_two", ticket, fields)
    case.run("ticket_edit", lambda: client.update("TimeLog", logs[0]["id"], {"duration": 10}))
    case.read("ticket_edited", ticket, fields)
    client.delete("TimeLog", logs[1]["id"])
    case.read("ticket_retired", ticket, fields)
    base = ["project", "is", project]
    case.names("ticket_filter", "Ticket", [base, ["time_logs_sum", "is", 10]], "title")
    case.names("ticket_sort", "Ticket", [base], "title", [{"field_name": "time_logs_sum", "direction": "desc"}])
    case.run("ticket_summarize", lambda: client.summarize("Ticket", [base], [{"field": "time_logs_sum", "type": "sum"}]))
    case.update("ticket_write", ticket, {"time_logs_sum": 4})
    case.events("ticket_events", lambda: client.create(
        "TimeLog", {"project": project, "entity": ticket, "duration": 5}), ["Ticket", "TimeLog"])
    extra = client.find_one("TimeLog", [["entity", "is", ticket], ["duration", "is", 5]])
    case.events("ticket_edit_events", lambda: client.update("TimeLog", extra["id"], {"duration": 6}), ["Ticket", "TimeLog"])
    case.events("ticket_delete_events", lambda: client.delete("TimeLog", extra["id"]), ["Ticket", "TimeLog"])
    case.events("ticket_revive_events", lambda: client.revive("TimeLog", extra["id"]), ["Ticket", "TimeLog"])
    task = case.make("Task", {"project": project, "content": "logged"})
    case.events("ticket_move_events", lambda: client.update("TimeLog", extra["id"], {"entity": task}), ["Ticket", "TimeLog"])
    case.read("ticket_moved", ticket, fields)
    user = case.make("HumanUser", {"login": f"magic-{uuid4().hex}", "firstname": "Con", "lastname": "Tractor",
                                   "email": f"{uuid4().hex}@example.invalid", "sg_status_list": "dis"})
    case.read("contracts_none", user, ["contracts"])
    contract = case.make("Contract", {"user": user, "start_date": "2099-01-01", "end_date": "2099-01-31"})
    case.run("contracts", lambda: len(client.find_one("HumanUser", [["id", "is", user["id"]]], ["contracts"])["contracts"]))
    case.run("contracts_filter", lambda: len(client.find("HumanUser", [["contracts", "is", contract]])))
    case.update("contracts_write", user, {"contracts": []})
    case.read("user_state", user, ["autodesk_account_status", "autodesk_pat_assigned", "merge_in_progress",
                                   "autodesk_identity_invite_expiry_date", "password_set", "password_strength"])
    for field, value in (("autodesk_account_status", "x"), ("autodesk_pat_assigned", True), ("merge_in_progress", 5),
                         ("autodesk_identity_invite_expiry_date", "2026-01-01")):
        case.update(f"user_write_{field}", user, {field: value})
    for field, value in (("autodesk_account_status", "Not invited"), ("autodesk_pat_assigned", False),
                         ("merge_in_progress", None)):
        case.run(f"user_filter_{field}", lambda field=field, value=value: len(client.find(
            "HumanUser", [["id", "is", user["id"]], [field, "is", value]])))
    case.update("user_password", user, {"password_proxy": "Tr0ub4dor&3-horse-battery"})
    case.read("user_password_after", user, ["password_set", "password_strength"])


@magic_scenario
def magic_splits(case: MagicFieldScenario) -> None:
    """Record how ``split_durations`` follows a Task's splits and schedule."""
    client, project = case.client, case.project
    task = case.make("Task", {"project": project, "content": "s", "start_date": "2026-01-05", "due_date": "2026-01-16"})
    fields = ["start_date", "due_date", "duration", "splits", "split_durations"]
    splits = [{"start": "2026-01-05", "end": "2026-01-06"}, {"start": "2026-01-12", "end": "2026-01-16"}]
    for label, data in (
        ("split", {"splits": splits}), ("move", {"start_date": "2026-01-07"}), ("longer", {"due_date": "2026-01-23"}),
        ("duration", {"duration": 1920}), ("three", {"splits": [
            {"start": "2026-02-02", "end": "2026-02-02"}, {"start": "2026-02-04", "end": "2026-02-05"},
            {"start": "2026-02-10", "end": "2026-02-13"}]}),
        ("clear", {"splits": None}),
    ):
        case.update(f"write_{label}", task, data)
        case.read(f"after_{label}", task, fields)
    case.update("write", task, {"split_durations": [1, 2, 3]})


@magic_scenario
def magic_storage(case: MagicFieldScenario) -> None:
    """Record how a local path picks a PublishedFile's ``path_cache_storage``."""
    client, project = case.client, case.project
    root = f"magic-{uuid4().hex}"
    storages = [
        case.make("LocalStorage", {"code": f"{name} {root}", "windows_path": f"Z:\\{root}-{name}",
                                   "linux_path": f"/{root}-{name}", "mac_path": f"/{root}-{name}"})
        for name in "ab"
    ]
    fields = ["path_cache", "path_cache_storage"]

    def path(name: str) -> dict[str, str]:
        """Name a file under one storage."""
        return {"local_path": f"/{root}-{name}/shots/a.ma"}

    local = case.make("PublishedFile", {"project": project, "code": "local", "path": path("a")})
    case.read("local", local, fields)
    plain = case.make("PublishedFile", {"project": project, "code": "plain"})
    case.read("plain", plain, fields)
    web = case.make("PublishedFile", {"project": project, "code": "web", "path": {"url": "https://example.com/a", "name": "a"}})
    case.read("web", web, fields)
    for label, record, data in (
        ("set_path", plain, {"path": path("b")}), ("change_path", local, {"path": path("b")}),
        ("web_path", local, {"path": {"url": "https://example.com/b", "name": "b"}}),
        ("clear_path", plain, {"path": None}),
        ("set_storage", web, {"path_cache_storage": storages[0]}), ("clear_storage", web, {"path_cache_storage": None}),
        ("set_cache", web, {"path_cache": "x/y.ma"}),
        ("mismatch", local, {"path": path("a"), "path_cache_storage": storages[1]}),
    ):
        case.run(f"write_{label}", lambda record=record, data=data: sorted(client.update("PublishedFile", record["id"], data)))
        case.read(f"after_{label}", record, fields)
    base = ["project", "is", project]
    for label, condition in (
        ("is", ["path_cache_storage", "is", storages[0]]), ("is_not", ["path_cache_storage", "is_not", storages[0]]),
        ("none", ["path_cache_storage", "is", None]), ("in", ["path_cache_storage", "in", storages]),
        ("name", ["path_cache_storage", "name_contains", "magic"]),
        ("dotted", ["path_cache_storage.LocalStorage.code", "starts_with", "a magic"]),
    ):
        case.names(f"filter_{label}", "PublishedFile", [base, condition])
    case.run("dotted_return", lambda: client.find_one(
        "PublishedFile", [["id", "is", local["id"]]], ["path_cache_storage.LocalStorage.mac_path"]))
    case.names("sort", "PublishedFile", [base], order=[{"field_name": "path_cache_storage", "direction": "asc"}])
    case.run("outside", lambda: client.create("PublishedFile", {
        "project": project, "code": "outside", "path": {"local_path": "/magic-nowhere/b.ma"}}))
    case.run("uuid", lambda: re.fullmatch(r"[0-9a-f-]{36}", client.find_one(
        "LocalStorage", [["id", "is", storages[0]["id"]]], ["uuid"])["uuid"]) is not None)
    case.update("write_uuid", storages[0], {"uuid": "00000000-0000-4000-8000-000000000000"})


@magic_scenario
def magic_fixed_values(case: MagicFieldScenario) -> None:
    """Record server-set Project, Status, and Version fields and their write faults."""
    client, project = case.client, case.project
    fields = ["is_template", "is_template_project", "is_demo", "last_accessed_by_current_user", "current_user_favorite"]
    case.read("project", project, fields)

    def landing_page(record: dict[str, Any]) -> Any:
        """Read the landing page with the Project's ID replaced."""
        url = client.find_one("Project", [["id", "is", record["id"]]], ["landing_page_url"])["landing_page_url"]
        return url and re.sub(r"(project_id=|page/)\d+", r"\1<id>", url)

    case.run("landing_page", lambda: landing_page(project))
    template = case.make("Project", {"name": f"fake-sg magic template {uuid4().hex}", "is_template": True})
    case.read("template", template, fields)
    case.run("template_landing_page", lambda: landing_page(template))
    case.run("landing_page_dotted", lambda: client.find_one(
        "Shot", [["id", "is", case.make("Shot", {"project": project, "code": "l"})["id"]]],
        ["project.Project.landing_page_url"])["project.Project.landing_page_url"].replace(str(project["id"]), "<id>"))
    for field, value in (("is_template_project", True), ("is_demo", True), ("landing_page_url", "x")):
        case.update(f"write_{field}", project, {field: value})
        case.run(f"filter_{field}", lambda field=field, value=value: len(client.find(
            "Project", [["id", "is", project["id"]], [field, "is", value]])))
    icon = client.find_one("Icon", [])
    status = case.make("Status", {"code": f"m{uuid4().hex[:5]}", "name": f"Magic {uuid4().hex}", "icon": icon})
    case.read("status", status, ["system"])
    case.update("write_system", status, {"system": True})
    version = case.make("Version", {"project": project, "code": "v"})
    movie = ["sg_uploaded_movie_transcoding_status", "sg_uploaded_movie_frame_rate", "uploaded_movie_duration",
             "sg_uploaded_movie_mp4", "sg_uploaded_movie_webm", "sg_uploaded_movie_image", "frame_count"]
    case.read("version", version, movie)
    with TemporaryDirectory() as folder:
        picture = Path(folder) / "blue.png"
        picture.write_bytes(solid_png((0, 0, 255)))
        client.upload("Version", version["id"], str(picture), field_name="sg_uploaded_movie")
        shot = case.make("Shot", {"project": project, "code": "s"})
        attachment = client.upload("Shot", shot["id"], str(picture))
        for label, name, contents in (("text", "notes.txt", b"hello"), ("movie", "broken.mov", b"not a movie")):
            other = case.make("Version", {"project": project, "code": label})
            path = Path(folder) / name
            path.write_bytes(contents)
            client.upload("Version", other["id"], str(path), field_name="sg_uploaded_movie")
            case.read(f"{label}_uploaded", other, movie)
    case.read("version_uploaded", version, movie)
    case.run("version_image", lambda: bool(client.find_one("Version", [["id", "is", version["id"]]], ["image"])["image"]))
    case.recorder.remember({"type": "Attachment", "id": attachment})
    case.run("attachment", lambda: client.find_one(
        "Attachment", [["id", "is", attachment]], ["filename", "file_size", "file_extension", "original_fname"]))
    for field, value in (("filename", "x"), ("file_size", 1), ("file_extension", "x")):
        case.run(f"write_{field}", lambda field=field, value=value: client.update("Attachment", attachment, {field: value}))
        case.run(f"filter_{field}", lambda field=field: len(client.find(
            "Attachment", [["id", "is", attachment], [field, "is_not", None]])))


@magic_scenario
def magic_pipeline_columns(case: MagicFieldScenario) -> None:
    """Record filters through a ``step_N`` pipeline column."""
    client, project = case.client, case.project
    step = case.make("Step", {"code": f"magic {uuid4().hex}", "entity_type": "Shot"})
    other = case.make("Step", {"code": f"magic {uuid4().hex}", "entity_type": "Shot"})
    shots = {name: case.make("Shot", {"project": project, "code": name}) for name in ("ip", "wtg", "none", "other")}
    for name, status, used in (("ip", "ip", step), ("wtg", "wtg", step), ("other", "ip", other)):
        case.make("Task", {"project": project, "content": f"task {name}", "entity": shots[name], "step": used,
                           "sg_status_list": status})
    column = f"step_{step['id']}"
    base = ["project", "is", project]

    def matching(condition: list[Any]) -> list[str]:
        """List the Shots a condition matches, hiding the Step's ID in faults."""
        try:
            return [row["code"] for row in client.find("Shot", [base, condition], ["code"])]
        except Fault as error:
            raise Fault(str(error).replace(column, "step_<id>")) from error

    def fields(names: list[str]) -> dict[str, Any]:
        """Read one Shot with the Step's ID hidden in its keys."""
        row = client.find_one("Shot", [["id", "is", shots["ip"]["id"]]], names)
        return {key.replace(column, "step_<id>"): value for key, value in row.items()}

    case.run("read", lambda: fields([column, f"{column}.Task.sg_status_list", "step_0"]))
    case.run("schema", lambda: {
        key: value["value"] for key, value in client.schema_field_read("Shot", column)[column].items()
        if isinstance(value, dict) and "value" in value and key != "name"
    })
    case.run("missing", lambda: client.find("Shot", [base, ["step_999999.Task.sg_status_list", "is", "ip"]]))
    for label, condition in (
        ("status", [f"{column}.Task.sg_status_list", "is", "ip"]),
        ("not_status", [f"{column}.Task.sg_status_list", "is_not", "ip"]),
        ("status_in", [f"{column}.Task.sg_status_list", "in", ["ip", "wtg"]]),
        ("content", [f"{column}.Task.content", "contains", "wtg"]),
        ("status_none", [f"{column}.Task.sg_status_list", "is", None]),
        ("any_step", ["step_0.Task.sg_status_list", "is", "ip"]),
        ("plain", [column, "is_not", None]), ("plain_is", [column, "is", None]),
    ):
        case.run(f"filter_{label}", lambda condition=condition: matching(condition))


@magic_scenario
def magic_phases(case: MagicFieldScenario) -> None:
    """Record how Phases set a Project's dates while Project Timeline is on.

    The ``project_timeline_app_active`` preference is turned on for the
    scenario and put back afterwards.
    """
    client, project = case.client, case.project
    original = site_preference(client, "project_timeline_app_active")
    set_site_preference(client, "project_timeline_app_active", "no")
    try:
        case.run("off_visible", lambda: "Phase" in client.schema_entity_read())
        case.run("off_create", lambda: client.create("Phase", {"project": project, "code": "x"}))
        case.run("off_valid_types", lambda: client.schema_field_read("Project", "phases")["phases"]["properties"]["valid_types"])
        fields = ["start_date", "end_date", "duration"]
        case.read("off_dates", project, [*fields, "phases"])
        set_site_preference(client, "project_timeline_app_active", "yes")
        case.run("on_fields", lambda: [
            [name, field["data_type"]["value"], field["editable"]["value"], field["mandatory"]["value"]]
            for name, field in sorted(client.schema_field_read("Phase").items())
        ])
        case.run("on_valid_types", lambda: client.schema_field_read("Project", "phases")["phases"]["properties"]["valid_types"])

        def phase(label: str, data: dict[str, Any]) -> Any:
            """Create a Phase and record the Project's dates after it."""
            made = case.run(label, lambda: client.create("Phase", {"project": project, "code": label, **data}), True)
            case.read(f"after_{label}", project, fields)
            return made

        first = phase("first", {"start_date": "2026-12-06", "end_date": "2026-12-22"})
        case.read("first_read", first, ["code", "start_date", "end_date", "milestone", "color", "description",
                                         "cached_display_name", "project"])
        case.read("project_phases", project, ["phases"])
        milestone = phase("milestone", {"milestone": True, "start_date": "2027-02-01"})
        case.read("milestone_read", milestone, ["start_date", "end_date", "milestone"])
        both = phase("milestone_both", {"milestone": True, "start_date": "2027-01-01", "end_date": "2027-01-20"})
        case.read("milestone_both_read", both, ["start_date", "end_date"])
        ends = phase("milestone_end", {"milestone": True, "end_date": "2027-01-25"})
        if ends:
            case.read("milestone_end_read", ends, ["start_date", "end_date"])
        early = phase("early", {"start_date": "2026-11-20", "end_date": "2026-12-01"})
        for label, data in (("start_only", {"start_date": "2026-10-01"}), ("end_only", {"end_date": "2027-06-01"}),
                            ("neither", {}), ("inverted", {"start_date": "2027-08-10", "end_date": "2027-08-01"}),
                            ("same_day", {"start_date": "2026-12-10", "end_date": "2026-12-10"})):
            phase(label, data)
        case.run("no_project", lambda: client.create("Phase", {
            "code": "x", "start_date": "2026-01-01", "end_date": "2026-01-02"}))
        for label, record, data in (
            ("earlier", early, {"start_date": "2026-11-01"}), ("invert", early, {"start_date": "2027-11-01"}),
            ("clear_start", early, {"start_date": None}), ("clear_end", early, {"end_date": None}),
            ("milestone_start", milestone, {"start_date": "2027-03-01"}),
            ("milestone_end_date", milestone, {"end_date": "2027-04-01"}),
            ("to_milestone", early, {"milestone": True}), ("from_milestone", early, {"milestone": False}),
            ("widen", early, {"start_date": "2026-11-01", "end_date": "2026-11-30"}),
            ("color", early, {"color": "10,20,30"}),
        ):
            case.update(f"write_{label}", record, data)
            case.read(f"after_write_{label}", record, ["start_date", "end_date", "milestone"])
            case.read(f"dates_{label}", project, fields)
        for label, start, end in (("two_years", "2020-01-01", "2022-01-01"), ("month_end", "2023-01-31", "2028-03-01"),
                                  ("leap", "2020-02-29", "2027-04-28")):
            case.update(f"write_{label}", early, {"start_date": start, "end_date": end})
            case.read(f"dates_{label}", project, fields)
        case.update("write_short_again", early, {"start_date": "2026-11-01", "end_date": "2026-11-30"})
        case.run("retire", lambda: client.delete("Phase", early["id"]))
        case.read("dates_retired", project, fields)
        case.run("revive", lambda: client.revive("Phase", early["id"]))
        case.read("dates_revived", project, fields)
        ids = ["id", "is", project["id"]]
        for label, condition in (
            ("before", ["start_date", "less_than", "2026-12-01"]), ("after", ["end_date", "greater_than", "2027-01-01"]),
            ("none", ["start_date", "is", None]), ("duration", ["duration", "greater_than", 20]),
            ("phase", ["phases", "is", first]), ("phase_dotted", ["phases.Phase.code", "is", "first"]),
        ):
            case.run(f"filter_{label}", lambda condition=condition: len(client.find("Project", [ids, condition])))
        for field in fields:
            case.run(f"sort_{field}", lambda field=field: len(client.find(
                "Project", [ids], order=[{"field_name": field, "direction": "asc"}])))
            case.update(f"write_{field}", project, {field: 3 if field == "duration" else "2026-01-01"})
        case.run("bubble", lambda: client.find_one("Phase", [["id", "is", first["id"]]], [
            "project.Project.start_date", "project.Project.end_date", "project.Project.duration"]))
        case.events("events", lambda: client.update("Phase", first["id"], {"end_date": "2027-12-22"}), ["Project", "Phase"])
        case.events("create_events", lambda: phase("logged", {"start_date": "2026-12-06", "end_date": "2026-12-07"}),
                    ["Project", "Phase"])
        elsewhere = case.make("Project", {"name": f"fake-sg magic phases other {uuid4().hex}"})
        case.update("move", first, {"project": elsewhere})
        case.read("moved_from", project, fields)
        case.read("moved_to", elsewhere, [*fields, "phases"])
        case.update("adopt", project, {"phases": [first]})
        case.read("adopted", project, [*fields, "phases"])
        case.read("adopted_from", elsewhere, [*fields, "phases"])
        for label, record in (("removed", early), ("kept", first)):
            case.run(f"{label}_live", lambda record=record: len(client.find("Phase", [["id", "is", record["id"]]])))
            case.run(f"{label}_retired", lambda record=record: len(client.find(
                "Phase", [["id", "is", record["id"]]], retired_only=True)))
        case.run("removed_delete", lambda: client.delete("Phase", early["id"]))
        case.run("removed_update", lambda: client.update("Phase", early["id"], {"code": "x"}))
        case.run("removed_adopt", lambda: client.update("Project", project["id"], {"phases": [first, early]}))
        set_site_preference(client, "project_timeline_app_active", "no")
        case.read("off_again", project, [*fields, "phases"])
        set_site_preference(client, "project_timeline_app_active", "yes")
        case.update("empty", project, {"phases": []})
        case.read("emptied", project, [*fields, "phases"])
        for kind in ("sum", "maximum"):
            for field in fields:
                case.run(f"summarize_{field}_{kind}", lambda field=field, kind=kind: client.summarize(
                    "Project", [ids], [{"field": field, "type": kind}]))
    finally:
        set_site_preference(client, "project_timeline_app_active", original)


@magic_scenario
def magic_upload_events(case: MagicFieldScenario) -> None:
    """Record every event that uploading files logs."""
    client, project = case.client, case.project
    shot = case.make("Shot", {"project": project, "code": "s"})
    note = case.make("Note", {"project": project, "subject": "n"})
    version = case.make("Version", {"project": project, "code": "v"})
    # Real servers replace a movie's placeholder thumbnail at an unpredictable time.
    movie_version = case.make("Version", {"project": project, "code": "m"})
    published = case.make("PublishedFile", {"project": project, "code": "f"})
    tag = f"magic {uuid4().hex}"
    with TemporaryDirectory() as directory:
        def write(name: str, content: bytes) -> str:
            """Write one file to upload and return its path."""
            path = Path(directory) / name
            path.write_bytes(content)
            return str(path)

        text, image = write("a b(1).txt", b"x"), write("b.png", solid_png((0, 0, 255)))
        movie, broken = write("c.mov", b"not a movie"), write("broken.png", b"x")
        for label, record, path, options in (
            ("text", shot, text, {}), ("image", shot, image, {"display_name": "Shown"}),
            ("broken_image", shot, broken, {}), ("project", project, text, {}),
            ("note", note, text, {"field_name": "attachments"}),
            ("field", published, text, {"field_name": "path"}),
            ("field_again", published, image, {"field_name": "path", "display_name": "Shown"}),
            ("movie_text", version, text, {"field_name": "sg_uploaded_movie"}),
            ("movie_image", version, image, {"field_name": "sg_uploaded_movie"}),
            ("movie", movie_version, movie, {"field_name": "sg_uploaded_movie", "display_name": "M"}),
        ):
            case.full_events(label, lambda record=record, path=path, options=options: client.upload(
                record["type"], record["id"], path, **options))
        case.full_events("clear", lambda: client.update("Version", version["id"], {"sg_uploaded_movie": None}))

        def tagged() -> None:
            """Upload a file with a tag that is new to the site."""
            client.upload("Shot", shot["id"], text, tag_list=tag)
            case.created.append(("Tag", client.find_one("Tag", [["name", "is", tag]])["id"]))

        case.hidden[tag] = "<tag>"
        case.full_events("tagged", tagged)
        case.full_events("tagged_again", lambda: client.upload("Shot", shot["id"], text, tag_list=tag))
        case.full_events("thumbnail", lambda: client.upload_thumbnail("Shot", shot["id"], image))


@magic_scenario
def magic_link_events(case: MagicFieldScenario) -> None:
    """Record every event that writing web and local links logs."""
    client, project = case.client, case.project
    root = f"magic-{uuid4().hex}"
    case.make("LocalStorage", {"code": root, "linux_path": f"/{root}", "mac_path": f"/{root}"})
    shot = case.make("Shot", {"project": project, "code": "s"})
    published = case.make("PublishedFile", {"project": project, "code": "f"})
    web = {"url": "https://example.com/x.png", "name": "Named"}

    def create(entity_type: str, data: dict[str, Any]) -> None:
        """Create a record in the scenario's Project."""
        case.make(entity_type, {"project": project, **data})

    case.full_events("create", lambda: create("PublishedFile", {"code": "g", "path": web, "description": "d"}))
    case.full_events("create_attachment", lambda: create("Attachment", {"this_file": web}))
    case.full_events("create_unnamed", lambda: create("Attachment", {"this_file": {"url": "https://example.com/y"}}))
    for label, data in (
        ("web", {"path": web, "description": "e"}), ("same", {"path": web}),
        ("rename", {"path": {**web, "name": "Other"}}), ("unnamed", {"path": {"url": "https://example.com/z"}}),
        ("local", {"path": {"local_path": f"/{root}/x/y.png"}}), ("clear", {"path": None}),
    ):
        case.full_events(label, lambda data=data: client.update("PublishedFile", published["id"], data))
    for label, path in (("web", web), ("local", {"local_path": f"/{root}/x/y.png"})):
        # Only these keys are the same on every client platform.
        def shown(record: dict[str, Any]) -> dict[str, Any]:
            """Describe a link without its ID or its site's paths."""
            keys = ("url", "name", "content_type", "link_type", "relative_path", "type")
            return {key: value for key, value in record["path"].items()
                    if key in keys and not str(value).startswith("file:")} | {"has_id": "id" in record["path"]}

        case.run(f"{label}_updated", lambda path=path: shown(client.update("PublishedFile", published["id"], {"path": path})))
        case.run(f"{label}_read", lambda: shown(client.find_one("PublishedFile", [["id", "is", published["id"]]], ["path"])))
    attachment = case.make("Attachment", {"project": project, "this_file": web, "attachment_links": [shot]})
    case.full_events("change_file", lambda: client.update(
        "Attachment", attachment["id"], {"this_file": {"url": "https://example.com/z", "name": "Z"}}))


@magic_scenario
def magic_share_events(case: MagicFieldScenario) -> None:
    """Record every event that sharing a Playlist logs."""
    client = case.client
    playlist = case.make("Playlist", {"project": case.project, "code": "p"})
    # The other built-in roles can't open shared Playlists, so sharing with them is refused.
    role = client.find_one("PermissionRuleSet", [["code", "is", "admin"], ["entity_type", "is", "HumanUser"]])
    other = case.make("HumanUser", {"login": f"magic-{uuid4().hex}", "firstname": "Share", "lastname": "Target",
                                    "email": f"{uuid4().hex}@example.invalid", "permission_rule_set": role})
    shares = []

    def share(user: dict[str, Any], **options: Any) -> None:
        """Share the Playlist with someone and remember the share."""
        shares.append(case.make("PlaylistShare", {"playlist": playlist, "user": user, **options}))

    case.full_events("create", lambda: share(case.caller))
    case.full_events("again", lambda: share(case.caller))
    case.full_events("options", lambda: share(
        other, allow_download_source_file=True, display_thumbnails_in_emails=True, can_see_notes=False,
        require_user_authentication=False, access_count=5))
    for label, data in (
        ("update_two", {"can_see_notes": True, "display_thumbnails_in_emails": False}),
        ("update_same", {"can_see_notes": True}), ("update_download", {"allow_download_source_file": False}),
        ("update_sign_in", {"require_user_authentication": False}),
    ):
        case.full_events(label, lambda data=data: client.update("PlaylistShare", shares[-1]["id"], data))
    case.read("settings", shares[-1], ["require_user_authentication", "can_see_notes", "access_count"])
    case.full_events("retire", lambda: client.delete("PlaylistShare", shares[-1]["id"]))
    case.full_events("revive", lambda: client.revive("PlaylistShare", shares[-1]["id"]))


@magic_scenario
def magic_password_set(case: MagicFieldScenario) -> None:
    """Record that only direct writes change ``password_set`` through the API."""
    client = case.client
    fields = ["password_set", "password_change_next_login", "password_strength"]
    # Throwaway passwords for users this scenario makes and retires.
    first, second = "Synthetic-1!", "Synthetic-2!"

    def person(**data: Any) -> dict[str, Any]:
        """Create a disposable person whose login is hidden from the capture."""
        login = f"magic-{uuid4().hex}"
        case.hidden[login] = "<login>"
        return case.make("HumanUser", {"login": login, "firstname": "Pass", "lastname": "Word",
                                       "email": f"{uuid4().hex}@example.invalid", **data})

    for label, data in (
        ("none", {}), ("password", {"password_proxy": first}), ("set", {"password_set": True}),
        ("set_then_password", {"password_set": True, "password_proxy": first}),
        ("unset", {"password_set": False, "password_proxy": first}),
        ("change_on", {"password_change_next_login": True}), ("change_off", {"password_change_next_login": False}),
    ):
        made: list[dict[str, Any]] = []

        def created(data: dict[str, Any] = data, made: list[dict[str, Any]] = made) -> Any:
            """Create the person and keep only its password events, as real servers log random placeholder names."""
            marker = newest_event_id(client)
            made.append(person(**data))
            return [event for event in logged_events(client, marker, ["HumanUser"]) if "password" in event[1]]

        case.run(f"create_{label}_events", created)
        case.read(f"create_{label}", made[0], fields)
    case.run("create_null", lambda: person(password_set=None))
    login = f"magic-{uuid4().hex}"
    user = person(login=login, password_proxy=first)
    case.hidden[login] = "<login>"
    # A person who signs in and changes their own password doesn't set it either.
    own = Shotgun(client.base_url, login=login, password=first)
    case.run("sign_in", lambda: own.find_one("Project", [["id", "is", 0]]))
    case.read("after_sign_in", user, fields)
    case.full_events("own_password", lambda: own.update("HumanUser", user["id"], {"password_proxy": second}))
    case.read("after_own_password", user, fields)
    other = person()
    own = Shotgun(client.base_url, login=login, password=second)
    case.run("own_name", lambda: own.update("HumanUser", user["id"], {"firstname": "Own"}))
    case.run("other_name", lambda: own.update("HumanUser", other["id"], {"firstname": "Other"}))
    for label, data in (
        ("on", {"password_set": True}), ("password", {"password_proxy": first}), ("off", {"password_set": False}),
        ("both", {"password_set": True, "password_proxy": second}), ("null", {"password_set": None}),
    ):
        case.full_events(f"write_{label}", lambda data=data: client.update("HumanUser", user["id"], data))
        case.read(f"after_{label}", user, fields)
    for value in (True, False):
        case.run(f"filter_{value}", lambda value=value: len(client.find(
            "HumanUser", [["id", "is", user["id"]], ["password_set", "is", value]])))


MAGIC_FIELD_SCENARIOS = (
    magic_open_notes, magic_sibling_tasks, magic_workload, magic_tag_usage, magic_display_names, magic_approval,
    magic_viewer_state, magic_pages, magic_sharing, magic_totals, magic_splits, magic_storage, magic_fixed_values,
    magic_pipeline_columns, magic_phases, magic_upload_events, magic_link_events, magic_share_events,
    magic_password_set,
)


def capture_magic_field_mutations(client: Shotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
    """Capture fields that look stored but that Shotgun computes or rewrites.

    Each scenario covers one family of fields described in ``MAGIC_FIELDS.md``
    in its own disposable Project. Labels start with the scenario's name.
    It needs a HumanUser administrator, because several fields answer for the
    caller, and a site with the standard entity types enabled.
    """
    steps = [step for scenario in MAGIC_FIELD_SCENARIOS for step in scenario(client)]
    author = client.find_one("Project", [["created_by", "is_not", None]], ["created_by"],
                             order=[{"field_name": "id", "direction": "desc"}])["created_by"]
    check_public_data(steps, [*private_values, author["name"]])
    return steps


STANDALONE_SECTIONS = {
    "activity_queries": capture_activity_queries,
    "navigation_queries": capture_navigation_queries,
    "export_page_queries": capture_export_page_queries,
    "follow_queries": capture_follow_queries,
    "authentication_queries": capture_authentication_queries,
    "permission_queries": capture_permission_queries,
    "subscription_queries": capture_subscription_queries,
    "note_mutations": capture_note_mutations,
    "entity_mutations": capture_entity_mutations,
    "task_dependency_mutations": capture_task_dependency_mutations,
    "hours_per_day_mutations": capture_hours_per_day_mutations,
    "task_schedule_rules": capture_task_schedule_rules,
    "task_template_mutations": capture_task_template_mutations,
    "create_event_mutations": capture_create_event_mutations,
    "time_log_totals": capture_time_log_totals,
    "magic_field_mutations": capture_magic_field_mutations,
    "thumbnail_queries": capture_thumbnail_queries,
    "dotted_queries": capture_dotted_queries,
    "field_type_mutations": capture_field_type_mutations,
    "calculated_field_queries": capture_calculated_field_queries,
    "summarize_queries": capture_summarize_queries,
    "text_search_queries": capture_text_search_queries,
    "page_settings_queries": capture_page_settings_queries,
}

REST_ONLY_SECTIONS = {
    "rest_protocol": capture_rest_protocol, "rest_auth": capture_rest_auth,
    "rest_records": capture_rest_records, "rest_uploads": capture_rest_uploads,
    "rest_schema": capture_rest_schema, "rest_site": capture_rest_site,
    "rest_entity_path_forms": capture_rest_entity_path_forms,
    "rest_entity_link_mismatches": capture_rest_entity_link_mismatches,
    "rest_custom_entity_paths": capture_rest_custom_entity_paths,
}

REST_SECTIONS = (
    "queries", "dotted_queries", "mutations", "mutation_defaults",
    "entity_mutations", "note_mutations", "field_type_mutations",
    "relationship_mutations", "booking_mutations", "parent_retirement_mutations",
    "task_dependency_mutations", "task_template_mutations", "task_schedule_mutations", "task_create_mutations",
    "task_split_mutations", "project_calendar_mutations", "user_calendar_mutations",
    "recurring_calendar_mutations", "calendar_precedence_mutations", "workday_rule_mutations",
    "summarize_queries", "text_search_queries", "page_settings_queries",
    "uploaded_attachment", "thumbnail_mutations", "web_url_attachments", "local_url_attachments",
    "activity_queries", "navigation_queries", "export_page_queries", "follow_queries",
    "work_schedule_api", "rest_protocol", "rest_simple_filters", "rest_auth", "rest_records", "rest_uploads",
    "rest_schema", "rest_site", "rest_entity_path_forms", "rest_entity_link_mismatches", "rest_custom_entity_paths",
)


def install_capture_request_tracing() -> None:
    """Wrap public capture functions and keep the section dispatch table in sync."""
    for name, function in list(globals().items()):
        if not name.startswith("capture_") or not callable(function):
            continue
        parameters = list(inspect.signature(function).parameters)
        if not parameters or parameters[0] != "client":
            continue
        globals()[name] = trace_capture_requests(function)
    for section, function in STANDALONE_SECTIONS.items():
        STANDALONE_SECTIONS[section] = globals()[function.__name__]
    for section, function in REST_ONLY_SECTIONS.items():
        REST_ONLY_SECTIONS[section] = globals()[function.__name__]


install_capture_request_tracing()

REST_INDEPENDENT_SECTIONS = {
    name: globals()[f"capture_{name}"]
    for name in (
        "project_calendar_mutations", "user_calendar_mutations", "recurring_calendar_mutations",
        "calendar_precedence_mutations", "workday_rule_mutations", "uploaded_attachment",
        "thumbnail_mutations", "web_url_attachments", "local_url_attachments", "work_schedule_api",
    )
}


def refresh_sections(
    client: Shotgun, private_values: list[str | None], path: Path, sections: list[str],
) -> None:
    """Recapture only the named standalone sections and keep the rest of the fixture."""
    with path.open("rb") as stream:
        query_results = pickle.load(stream)
    for section in sections:
        CAPTURED_REQUEST_METADATA.pop(section, None)
        query_results[section] = STANDALONE_SECTIONS[section](client, private_values)
        print(f"Captured {len(query_results[section])} {section} steps")
    request_metadata = query_results.get("_request_metadata", {})
    for section in sections:
        if section in CAPTURED_REQUEST_METADATA:
            request_metadata[section] = CAPTURED_REQUEST_METADATA[section]
        else:
            request_metadata.pop(section, None)
    if request_metadata:
        query_results["_request_metadata"] = request_metadata
    else:
        query_results.pop("_request_metadata", None)
    check_public_data(query_results, private_values)
    save_query_results(path, query_results)


def preserve_previous_standalone_sections(
    query_results: dict[str, Any], previous_results: dict[str, Any],
) -> None:
    """Keep independently captured sections that a full run did not recapture."""
    for section in STANDALONE_SECTIONS:
        if section not in query_results and section in previous_results:
            query_results[section] = previous_results[section]


def run_rest_sections(
    client: RestShotgun, private_values: list[str | None], output: Path,
    sections: list[str], server_version: tuple[int, ...], setup_client: Shotgun | None = None,
    *, slow: bool = False,
) -> None:
    """Capture selected independent REST sections without modifying the RPC fixture.

    An existing fixture retains its other sections. The output is written only
    after every requested section succeeds and passes the privacy check.
    """
    available = {**REST_INDEPENDENT_SECTIONS, **STANDALONE_SECTIONS, **REST_ONLY_SECTIONS}
    unsupported = set(sections) - (set(REST_SECTIONS) & available.keys())
    if unsupported:
        raise ValueError(f"Sections are not standalone REST captures: {', '.join(sorted(unsupported))}")
    if output.is_file():
        with output.open("rb") as stream:
            results = pickle.load(stream)
        if results.get("rest_api_version") != "1.1":
            raise ValueError("The output is not a REST 1.1 capture fixture")
    else:
        results = {
            "format_version": 1,
            "captured_at": datetime.now(timezone.utc).isoformat(),
            "api_version": version("shotgun-api3"),
            "server_version": tuple(server_version),
            "datetime_policy": "UTC; convert_datetimes_to_utc=False",
            "rest_api_version": "1.1",
            "rest_spec": capture_rest_spec(client),
        }
    metadata = results.get("_request_metadata", {})
    exchange_metadata = results.get("_rest_exchange_metadata", {})
    setup_metadata = results.get("_rest_setup_metadata", {})
    for section in sections:
        CAPTURED_REQUEST_METADATA.pop(section, None)
        CAPTURED_EXCHANGE_METADATA.pop(section, None)
        CAPTURED_SETUP_METADATA.pop(section, None)
        function = available[section]
        arguments: dict[str, Any] = {"private_values": private_values}
        if "setup_client" in inspect.signature(function).parameters:
            arguments["setup_client"] = setup_client
        if "slow" in inspect.signature(function).parameters:
            arguments["slow"] = slow
        results[section] = function(client, **arguments)
        if section in CAPTURED_REQUEST_METADATA:
            metadata[section] = CAPTURED_REQUEST_METADATA[section]
        else:
            metadata.pop(section, None)
        if section in CAPTURED_EXCHANGE_METADATA:
            exchange_metadata[section] = CAPTURED_EXCHANGE_METADATA[section]
        else:
            exchange_metadata.pop(section, None)
        if section in CAPTURED_SETUP_METADATA:
            setup_metadata[section] = CAPTURED_SETUP_METADATA[section]
        else:
            setup_metadata.pop(section, None)
        print(f"Captured {len(results[section])} {section} steps")
    if metadata:
        results["_request_metadata"] = metadata
    else:
        results.pop("_request_metadata", None)
    if exchange_metadata:
        results["_rest_exchange_metadata"] = exchange_metadata
    else:
        results.pop("_rest_exchange_metadata", None)
    if setup_metadata:
        results["_rest_setup_metadata"] = setup_metadata
    else:
        results.pop("_rest_setup_metadata", None)
    check_rest_public_data(results, private_values)
    save_query_results(output, results)


def retire_rest_seed_record(client: Shotgun, entity: dict[str, Any]) -> None:
    """Retire an owned REST seed record and any linked synthetic attachments."""
    kind, entity_id = entity["type"], entity["id"]
    for attachment in client.find("Attachment", [["attachment_links", "is", entity]], ["id"]):
        if not client.delete("Attachment", attachment["id"]):
            raise RuntimeError("Could not retire a synthetic seed attachment")
    record = client.find_one(kind, [["id", "is", entity_id]], ["id"], include_archived_projects=True)
    if record is not None and not client.delete(kind, entity_id):
        raise RuntimeError(f"Could not retire synthetic seed {kind}")


def run_rest_capture(
    args: argparse.Namespace, server: str, settings: dict[str, Any],
    private_values: list[str | None],
) -> None:
    """Run REST captures with a separate RPC client for seeding and server metadata."""
    setup = Shotgun(server, **settings)
    seed_cleanup = ExitStack()
    try:
        server_version = setup.server_caps.version
        if server_version is None:
            raise RuntimeError("The server did not report its version")
        client = RestShotgun(server, **settings)
        try:
            login = settings.get("login")
            caller_values: list[str] = []
            if login:
                caller = setup.find_one("HumanUser", [["login", "is", login]], ["name"])
                if caller is None:
                    raise RuntimeError("The authenticated caller is not visible in the source schema")
                caller_values = [login]
                if caller.get("name"):
                    caller_values.append(caller["name"])
            client._capture_caller_values = caller_values
            if login:
                client._capture_caller_id = caller["id"]
            rest_private_values = [*private_values, *caller_values]
            CAPTURED_REQUEST_METADATA.clear()
            CAPTURED_EXCHANGE_METADATA.clear()
            CAPTURED_SETUP_METADATA.clear()
            if args.section:
                run_rest_sections(
                    client, rest_private_values, args.output, args.section, server_version, setup,
                    slow=getattr(args, "slow", False),
                )
                return
            seed = seed_project(
                setup, args.project_name,
                on_create=lambda entity: seed_cleanup.callback(retire_rest_seed_record, setup, entity),
            )
            check_public_data(seed, rest_private_values)
            results = capture_queries(client, seed, rest_private_values, server_version)
            results["rest_api_version"] = "1.1"
            results["rest_spec"] = capture_rest_spec(client)
            for section in REST_SECTIONS:
                if section == "queries":
                    continue
                if section == "rest_custom_entity_paths" and not getattr(args, "custom_entities", False):
                    continue
                function = globals()[f"capture_{section}"]
                parameters = inspect.signature(function).parameters
                arguments: dict[str, Any] = {"private_values": rest_private_values}
                if "seed" in parameters:
                    arguments["seed"] = results["seed"]
                if "setup_client" in parameters:
                    arguments["setup_client"] = setup
                if "slow" in parameters:
                    arguments["slow"] = getattr(args, "slow", False)
                results[section] = function(client, **arguments)
                print(f"Captured {len(results[section])} {section} steps")
            if CAPTURED_REQUEST_METADATA:
                results["_request_metadata"] = copy.deepcopy(CAPTURED_REQUEST_METADATA)
            if CAPTURED_EXCHANGE_METADATA:
                results["_rest_exchange_metadata"] = copy.deepcopy(CAPTURED_EXCHANGE_METADATA)
            if CAPTURED_SETUP_METADATA:
                results["_rest_setup_metadata"] = copy.deepcopy(CAPTURED_SETUP_METADATA)
            check_rest_public_data(results, rest_private_values)
            save_query_results(args.output, results)
            print(f"Saved REST capture to {args.output.name}")
        finally:
            client.close()
    finally:
        try:
            seed_cleanup.close()
        finally:
            setup.close()


def run_rpc_capture(
    args: argparse.Namespace, server: str, settings: dict[str, Any],
    private_values: list[str | None],
) -> None:
    """Run the existing JSON-RPC capture with its own client and output."""
    client = Shotgun(server, **settings)
    CAPTURED_REQUEST_METADATA.clear()
    if args.thumbnail_fixtures:
        try:
            capture_thumbnail_fixtures(client, *args.thumbnail_fixtures)
        finally:
            client.close()
        return
    if args.section:
        try:
            refresh_sections(client, private_values, args.output, args.section)
        finally:
            client.close()
        write_query_matrix(query_file=args.output)
        return
    try:
        previous_results: dict[str, Any] = {}
        if args.output.resolve() == DEFAULT_QUERY_FILE.resolve() and args.output.is_file():
            with args.output.open("rb") as stream:
                previous_results = pickle.load(stream)
        shotgun_data_snapshot = seed_project(client, args.project_name)
        check_public_data(shotgun_data_snapshot, private_values)
        print(f"Created {len(shotgun_data_snapshot['entities'])} synthetic entities")
        query_results = capture_queries(client, shotgun_data_snapshot, private_values)
        query_results["mutations"] = capture_mutations(client, query_results["seed"], private_values)
        query_results["mutation_defaults"] = capture_mutation_defaults(
            client, query_results["seed"], private_values,
        )
        query_results["note_mutations"] = capture_note_mutations(client, private_values)
        query_results["entity_mutations"] = capture_entity_mutations(client, private_values)
        query_results["task_dependency_mutations"] = capture_task_dependency_mutations(
            client, private_values,
        )
        query_results["hours_per_day_mutations"] = capture_hours_per_day_mutations(client, private_values)
        query_results["task_schedule_rules"] = capture_task_schedule_rules(client, private_values)
        query_results["task_template_mutations"] = capture_task_template_mutations(client, private_values)
        query_results["create_event_mutations"] = capture_create_event_mutations(client, private_values)
        query_results["time_log_totals"] = capture_time_log_totals(client, private_values)
        query_results["magic_field_mutations"] = capture_magic_field_mutations(client, private_values)
        query_results["thumbnail_queries"] = capture_thumbnail_queries(client, private_values)
        query_results["dotted_queries"] = capture_dotted_queries(client, private_values)
        query_results["field_type_mutations"] = capture_field_type_mutations(client, private_values)
        query_results["summarize_queries"] = capture_summarize_queries(client, private_values)
        query_results["text_search_queries"] = capture_text_search_queries(client, private_values)
        query_results["page_settings_queries"] = capture_page_settings_queries(client, private_values)
        query_results["actor_mutations"] = capture_actor_mutations(
            client, query_results["seed"], settings, private_values,
        )
        query_results["relationship_mutations"] = capture_relationship_mutations(
            client, query_results["seed"], private_values,
        )
        query_results["booking_mutations"] = capture_booking_mutations(
            client, query_results["seed"], private_values,
        )
        query_results["parent_retirement_mutations"] = capture_parent_retirement_mutations(
            client, query_results["seed"], private_values,
        )
        query_results["task_schedule_mutations"] = capture_task_schedule_mutations(
            client, query_results["seed"], private_values,
        )
        query_results["task_create_mutations"] = capture_task_create_mutations(
            client, query_results["seed"], private_values,
        )
        query_results["task_split_mutations"] = capture_task_split_mutations(
            client, query_results["seed"], private_values,
        )
        query_results["project_calendar_mutations"] = capture_project_calendar_mutations(
            client, private_values,
        )
        query_results["user_calendar_mutations"] = capture_user_calendar_mutations(
            client, private_values,
        )
        query_results["recurring_calendar_mutations"] = capture_recurring_calendar_mutations(
            client, private_values,
        )
        query_results["calendar_precedence_mutations"] = capture_calendar_precedence_mutations(
            client, private_values,
        )
        query_results["workday_rule_mutations"] = capture_workday_rule_mutations(
            client, private_values,
        )
        query_results["work_schedule_api"] = capture_work_schedule_api(
            client, private_values,
        )
        query_results["web_url_attachments"] = capture_web_url_attachments(
            client, private_values,
        )
        query_results["local_url_attachments"] = capture_local_url_attachments(
            client, private_values,
        )
        query_results["uploaded_attachment"] = capture_uploaded_attachment(client, private_values)
        query_results["thumbnail_mutations"] = capture_thumbnail_mutations(client, private_values)
        query_results["thumbnail_sharing"] = capture_thumbnail_sharing(client, private_values)
        preserve_previous_standalone_sections(query_results, previous_results)
        if CAPTURED_REQUEST_METADATA:
            query_results["_request_metadata"] = copy.deepcopy(CAPTURED_REQUEST_METADATA)
        check_public_data(query_results, private_values)
    finally:
        client.close()
    save_query_results(args.output, query_results)
    write_query_matrix(query_file=args.output)
    print_query_results(query_results)
    errors = sum(record["outcome"] == "error" for record in query_results["queries"])
    print(
        f"Saved {len(query_results['queries'])} queries "
        f"({errors} explicit faults) to {args.output.name}"
    )


def main() -> None:
    """Seed a developer-provided server and save its query results as a fixture."""
    parser = argparse.ArgumentParser(description=__doc__)
    add_server_arguments(parser)
    parser.add_argument("--project-name")
    parser.add_argument("--output", type=Path)
    parser.add_argument(
        "--api", choices=("rpc", "rest", "both"), default="both",
        help="Choose the API to capture (default: both)",
    )
    parser.add_argument(
        "--section", action="append", choices=sorted(
            set(STANDALONE_SECTIONS) | set(REST_ONLY_SECTIONS) | set(REST_INDEPENDENT_SECTIONS)
        ),
        help="Recapture only this standalone section of an existing fixture (repeatable)",
    )
    parser.add_argument(
        "--thumbnail-fixtures", nargs=2, type=Path, metavar=("SOURCE_DIR", "OUTPUT_DIR"),
        help="Capture JPEG references for the known synthetic thumbnail source fixtures",
    )
    parser.add_argument(
        "--custom-entities", action="store_true",
        help="Temporarily enable unused custom entities to capture REST path forms",
    )
    parser.add_argument(
        "--slow", action="store_true",
        help="Wait for a REST access token to expire during the authentication capture",
    )
    args = parser.parse_args()
    if args.section and args.thumbnail_fixtures:
        parser.error("--section and --thumbnail-fixtures cannot be combined")
    if args.api == "both" and args.output:
        parser.error("--output requires --api rpc or --api rest")
    if args.thumbnail_fixtures and args.api == "rest":
        parser.error("--thumbnail-fixtures requires the JSON-RPC API")
    if args.custom_entities and (args.api == "rpc" or args.thumbnail_fixtures):
        parser.error("--custom-entities requires REST capture without --thumbnail-fixtures")
    if args.slow and (args.api == "rpc" or args.thumbnail_fixtures):
        parser.error("--slow requires REST capture without --thumbnail-fixtures")
    if args.section and "rest_custom_entity_paths" in args.section and not args.custom_entities:
        parser.error("rest_custom_entity_paths requires --custom-entities")
    if args.api == "rest" and args.section:
        unsupported = set(args.section) - set(REST_SECTIONS)
        if unsupported:
            parser.error(f"Sections are JSON-RPC-only: {', '.join(sorted(unsupported))}")
    if args.api == "rpc" and args.section and set(args.section) - STANDALONE_SECTIONS.keys():
        parser.error("These sections require --api rest or both")
    if args.api in ("rpc", "both"):
        write_query_matrix(query_file=DEFAULT_QUERY_FILE)
    server, settings = shotgun_settings(args)
    private_values = private_connection_values(server, settings)
    if args.api in ("rpc", "both"):
        rpc_args = copy.copy(args)
        rpc_args.output = args.output or DEFAULT_QUERY_FILE
        if args.section:
            rpc_args.section = [section for section in args.section if section in STANDALONE_SECTIONS]
        if not args.section or rpc_args.section:
            run_rpc_capture(rpc_args, server, settings, private_values)
    if args.api in ("rest", "both") and not args.thumbnail_fixtures:
        rest_args = copy.copy(args)
        rest_args.output = args.output or DEFAULT_REST_QUERY_FILE
        if args.section:
            rest_args.section = [section for section in args.section if section in REST_SECTIONS]
            if args.custom_entities and "rest_custom_entity_paths" not in rest_args.section:
                rest_args.section.append("rest_custom_entity_paths")
            if not rest_args.section:
                return
        run_rest_capture(rest_args, server, settings, private_values)


if __name__ == "__main__":
    main()
