"""Replay captured REST protocol exchanges against a running fake-sg server.

The reference ``rest_protocol`` capture records routing, content negotiation,
media-type, and body-parsing behavior. Cases that only depend on that protocol
layer are replayed here through ``RestShotgun`` and compared literally with the
snapshot. Cases that need record reads or parameter validation are replayed
once those endpoints exist.
"""

from __future__ import annotations

import sqlite3
from typing import Any

import pytest

from rest_reference import replay_rest_exchange
from scripts.shotgun_rest_client import RestShotgun

# Captured protocol cases whose behavior does not depend on reading records.
REPLAYED_CASES = [
    # Unknown versions, paths, and methods, and non-numeric record IDs.
    "version_2", "version_2_json", "unknown_path", "unknown_path_json",
    "unknown_method", "unknown_method_json", "nonnumeric_id", "nonnumeric_id_json",
    # CORS preflight with an empty body and no content type.
    "options",
    # Accept negotiation that rejects the api3 media types alone.
    "accept_api3_hash", "unknown_accept_api3_hash",
    # Empty, malformed, and non-hash JSON bodies, before and after authentication.
    "invalid_empty", "invalid_garbage", "invalid_array", "create_bad_json_before_auth",
    "search_bad_json", "search_auth_before_bad_json",
    # Request media types for queries, writes, and token grants.
    "search_wrong_content_type", "summarize_wrong_content_type", "text_search_wrong_content_type",
    "search_text_content_type", "summarize_text_content_type", "text_search_text_content_type",
    "search_api3_charset", "create_wrong_content_type", "update_wrong_content_type",
    "batch_wrong_content_type", "token_wrong_content_type", "auth_before_content_type",
    # Authentication faults rendered through RestError before parameter validation.
    "auth_before_validation",
]


@pytest.fixture(scope="module")
def rest_client(tmp_path_factory) -> RestShotgun:
    """Start fake-sg on an empty schema and obtain a REST token from it."""
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("rest-protocol") / "schema.sqlite"
    database = sqlite3.connect(path)
    try:
        database.executescript("""
            CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT,
                javascript_schema TEXT, inferred_schema TEXT,
                javascript_position INTEGER UNIQUE
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );
            CREATE TABLE Asset (id INTEGER PRIMARY KEY, code TEXT);
            INSERT INTO _fake_sg_entities (name, official_schema)
                VALUES ('Asset', '{"name":{"value":"Asset"}}');
            INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column)
                VALUES ('Asset', 'id', 'number', 'id'), ('Asset', 'code', 'text', 'code');
            INSERT INTO Asset (id, code) VALUES (1, 'first'), (2, 'second');
        """)
        database.commit()
    finally:
        database.close()
    port = start_server(str(path)).port
    return RestShotgun(f"http://127.0.0.1:{port}", login="protocol", password="unused")


@pytest.mark.parametrize("label", REPLAYED_CASES)
def test_rest_protocol_case_matches_reference(
    rest_snapshot: dict[str, Any], rest_client: RestShotgun, label: str,
) -> None:
    """Send one captured protocol request and compare status, media type, body, and CORS headers."""
    case = next(case for case in rest_snapshot["rest_protocol"] if case["label"] == label)
    entities = {"<Asset#1>": 1, "<Asset#2>": 2, "<Project#0>": 1}
    substitutions = {"<uuid>": "00000000-0000-0000-0000-000000000000"}
    for exchange in case["rest_exchanges"]:
        response = replay_rest_exchange(
            rest_client, exchange, entities,
            request_headers=case.get("request_headers"), substitutions=substitutions,
        )
        for name, value in case["cors_headers"].items():
            if name.startswith("access-control-"):
                assert response.headers.get(name) == value, name
