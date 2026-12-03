"""Check the tracked Shotgun query snapshot and scripts without a live server.

The fixture is trusted project data. Never load a downloaded or untrusted pickle.
"""

from __future__ import annotations

import argparse
import pickle
import subprocess
import sys
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import MagicMock

import pytest
from shotgun_api3.shotgun import AuthenticationFault, Fault, ShotgunError

from scripts import capture_shotgun_queries
from scripts.capture_shotgun_queries import (
    DEFAULT_QUERY_FILE, FILTER_OPERATORS, VALID_FILTERS, add_server_arguments,
    check_public_data, make_filter_matrix, make_queries, private_connection_values,
    shotgun_settings,
)


@pytest.fixture(scope="module")
def query_results() -> dict[str, Any]:
    """Load the tracked fixture so the tests verify its actual saved queries."""
    with DEFAULT_QUERY_FILE.open("rb") as stream:
        return pickle.load(stream)


def test_capture_script_runs_by_path() -> None:
    """Make sure the self-contained capture script starts without package imports."""
    script = Path(__file__).resolve().parents[1] / "scripts" / "capture_shotgun_queries.py"
    result = subprocess.run(
        [sys.executable, str(script), "--help"], capture_output=True, text=True, check=True,
    )
    assert "--project-name" in result.stdout
    assert "--output" in result.stdout


def has_project_filter(
    filters: list[Any] | dict[str, Any], project: dict[str, Any], mode: str = "all",
) -> bool:
    """Check that every OR branch has its own project filter."""
    if isinstance(filters, dict):
        return has_project_filter(
            filters["filters"], project, filters["filter_operator"],
        )
    if mode == "any":
        return all(
            item == ["project", "is", project]
            or isinstance(item, dict) and has_project_filter(item, project)
            for item in filters
        )
    return any(
        item == ["project", "is", project]
        or isinstance(item, dict) and has_project_filter(item, project)
        for item in filters
    )


def test_queries_cover_documented_filters(query_results: dict[str, Any]) -> None:
    """Check each documented field/operator pair has both find methods."""
    shotgun_data_snapshot = query_results["seed"]
    queries = make_queries(shotgun_data_snapshot)
    expected = {
        (kind, operator, method)
        for kind, operators in VALID_FILTERS.items()
        for operator in operators
        for method in ("find", "find_one")
    }
    found = {
        (query["field_type"], query["operator"], query["method"])
        for query in queries if query["field_type"]
    }
    assert found == expected
    assert len({query["query_id"] for query in queries}) == len(queries)
    for kind, details in make_filter_matrix(shotgun_data_snapshot).items():
        assert set(details["operators"]) == set(FILTER_OPERATORS)
        assert {
            operator for operator, valid in details["operators"].items() if valid
        } == set(VALID_FILTERS.get(kind, ()))


def test_queries_stay_in_seed_project(query_results: dict[str, Any]) -> None:
    """Keep recorded queries isolated from unrelated data on the reference site."""
    project = query_results["seed"]["project"]
    for query in make_queries(query_results["seed"]):
        assert has_project_filter(
            query["kwargs"]["filters"], project, query["kwargs"]["filter_operator"],
        )
        if query["method"] == "find_one":
            assert "limit" not in query["kwargs"] and "page" not in query["kwargs"]
        else:
            assert "limit" in query["kwargs"] and "page" in query["kwargs"]
        if query["field_type"] == "image":
            assert "image" not in query["kwargs"]["fields"]
            assert query["kwargs"]["filters"][-1][2:] == [None]


def test_float_filter_values_are_floats(query_results: dict[str, Any]) -> None:
    """Prevent integer operands from turning valid float tests into API faults."""
    queries = make_queries(query_results["seed"]) + query_results["queries"]
    for query in queries:
        if query["field_type"] not in {"float", "currency"}:
            continue
        for value in query["kwargs"]["filters"][-1][2:]:
            values = value if isinstance(value, list) else [value]
            assert all(item is None or isinstance(item, float) for item in values)


def test_fixture_matches_generated_queries(query_results: dict[str, Any]) -> None:
    """Check every saved result belongs to the current query set and has a timestamp and timing."""
    queries = {query["query_id"]: query for query in make_queries(query_results["seed"])}
    assert set(queries) == {row["query_id"] for row in query_results["queries"]}
    for saved in query_results["queries"]:
        query = queries[saved["query_id"]]
        assert saved["method"] == query["method"]
        assert saved["kwargs"] == query["kwargs"]
        assert saved["elapsed_seconds"] >= 0
        started = datetime.fromisoformat(saved["started_at"])
        finished = datetime.fromisoformat(saved["finished_at"])
        assert started.tzinfo is not None and finished >= started
        if saved["outcome"] == "error":
            assert "result" not in saved and saved["error"]["message"]
        else:
            assert saved["outcome"] == "result" and "error" not in saved
            if saved["method"] == "find":
                assert isinstance(saved["result"], list)
            else:
                assert saved["result"] is None or isinstance(saved["result"], dict)


def test_invalid_queries_record_exceptions(query_results: dict[str, Any]) -> None:
    """Keep actual exceptions for each malformed query and both find methods."""
    invalid = [
        row for row in query_results["queries"] if row["query_id"].startswith("invalid/")
    ]
    assert len(invalid) == 18
    assert all(row["outcome"] == "error" and row["error"]["message"] for row in invalid)
    for row in invalid:
        expected = "ShotgunError" if row.get("client_validation_error") else "Fault"
        assert row["error"]["type"] == expected


def test_supported_filters_have_matching_seed_data(query_results: dict[str, Any]) -> None:
    """Detect supported operator cases that fail to return any seeded rows."""
    for kind, operators in VALID_FILTERS.items():
        for operator in operators:
            results = [
                query for query in query_results["queries"]
                if query["field_type"] == kind and query["operator"] == operator
                and query["outcome"] == "result"
            ]
            if results:
                assert any(query["result"] for query in results), (kind, operator)
            else:
                faults = [
                    query for query in query_results["queries"]
                    if query["field_type"] == kind and query["operator"] == operator
                ]
                assert faults and all(query["outcome"] == "error" for query in faults)


def test_login_settings_can_use_either_auth_method(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    """Let command-line script credentials replace user credentials from the environment."""
    monkeypatch.setenv("SHOTGUN_SERVER", "https://example.invalid")
    monkeypatch.setenv("SHOTGUN_LOGIN", "example-user")
    monkeypatch.setenv("SHOTGUN_PASSWORD", "example-password")
    parser = argparse.ArgumentParser()
    add_server_arguments(parser)
    args = parser.parse_args([
        "--env-file", str(tmp_path / "missing.env"),
        "--script-name", "example-script", "--api-key", "example-key",
    ])
    server, settings = shotgun_settings(args)
    assert server == "https://example.invalid"
    assert settings == {
        "convert_datetimes_to_utc": False,
        "script_name": "example-script",
        "api_key": "example-key",
    }


def test_private_details_never_enter_query_results() -> None:
    """Catch the server URL and credentials if they appear in fixture values."""
    private = private_connection_values(
        "https://example.invalid/path",
        {"password": "example-password", "api_key": "synthetic-private-api-key"},
    )
    with pytest.raises(ValueError, match="private connection"):
        check_public_data({"result": "https://example.invalid/path/asset"}, private)
    with pytest.raises(ValueError, match="private connection"):
        check_public_data({"error": "example-password"}, private)
    check_public_data({"result": {"type": "Project", "id": 1}}, private)


def test_print_query_results_shows_counts_filters_and_faults(
    capsys: pytest.CaptureFixture[str],
) -> None:
    """Summarize find, find_one, and faults without printing returned records."""
    filters = [
        ["project", "is", {"type": "Project", "id": 1}],
        {"filter_operator": "any", "filters": [["code", "is", "Alpha"]]},
    ]
    kwargs = {"entity_type": "Asset", "filters": filters, "filter_operator": "all"}
    queries = [
        {
            "query_id": "many", "method": "find", "kwargs": kwargs,
            "outcome": "result", "result": [{"secret_result": 1}, {"secret_result": 2}],
            "elapsed_seconds": 0.125,
        },
        {
            "query_id": "one", "method": "find_one", "kwargs": kwargs,
            "outcome": "result", "result": {}, "elapsed_seconds": 0.25,
        },
        {
            "query_id": "none", "method": "find_one", "kwargs": kwargs,
            "outcome": "result", "result": None, "elapsed_seconds": 0.375,
        },
        {
            "query_id": "fault", "method": "find", "kwargs": kwargs,
            "outcome": "error", "error": {"type": "Fault", "message": "unsupported"},
            "elapsed_seconds": 0.5,
        },
    ]
    capture_shotgun_queries.print_query_results({"queries": queries})
    output = capsys.readouterr().out
    assert "[1/4] find Asset (many)" in output
    assert "Filter operator: all" in output
    assert "'filter_operator': 'any'" in output
    assert "'code', 'is', 'Alpha'" in output
    assert "Results: 2 | Time: 0.125000 s" in output
    assert "Results: 1 | Time: 0.250000 s" in output
    assert "Results: 0 | Time: 0.375000 s" in output
    assert "Results: ERROR (Fault): unsupported | Time: 0.500000 s" in output
    assert "secret_result" not in output


@pytest.mark.parametrize("authentication_error", [False, True])
def test_capture_records_query_faults_but_raises_authentication_errors(
    query_results: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
    authentication_error: bool,
) -> None:
    """Keep query faults explicit and prevent failed logins from creating a fixture."""
    client = MagicMock()
    client.server_caps = SimpleNamespace(version=(8, 87, 0))
    client.find_one.return_value = {"code": query_results["seed"]["project_code"]}
    client.schema_field_read.return_value = {"field": {"data_type": {"value": "number"}}}
    error = AuthenticationFault("authentication failed") if authentication_error else Fault(
        "unsupported filter"
    )
    client.find.side_effect = [error, []]
    queries = [
        {"query_id": "first", "method": "find", "kwargs": {}, "field_type": None},
        {"query_id": "second", "method": "find", "kwargs": {}, "field_type": None},
    ]
    monkeypatch.setattr(capture_shotgun_queries, "make_queries", lambda _snapshot: queries)
    snapshot = query_results["seed"]
    private = [
        "https://example.invalid", "example.invalid",
        "synthetic-private-password", "synthetic-private-api-key",
    ]
    if authentication_error:
        with pytest.raises(AuthenticationFault):
            capture_shotgun_queries.capture_queries(client, snapshot, private)
    else:
        result = capture_shotgun_queries.capture_queries(client, snapshot, private)
        assert result["queries"][0]["outcome"] == "error"
        assert "result" not in result["queries"][0]
        assert result["queries"][1]["outcome"] == "result"
        assert result["queries"][1]["result"] == []


@pytest.mark.parametrize("client_error", [False, True])
def test_capture_saves_exact_query_exception(
    query_results: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    client_error: bool,
) -> None:
    """Preserve server and known client validation exception messages in the pickle."""
    client = MagicMock()
    client.server_caps = SimpleNamespace(version=(8, 87, 0))
    client.find_one.return_value = {"code": query_results["seed"]["project_code"]}
    client.schema_field_read.return_value = {"field": {"data_type": {"value": "number"}}}
    message = "Invalid query:\n  bad list item 'x'"
    error = ShotgunError(message) if client_error else Fault(message)
    client.find.side_effect = error
    query = {
        "query_id": "invalid/test", "method": "find", "kwargs": {},
        "client_validation_error": client_error,
    }
    monkeypatch.setattr(capture_shotgun_queries, "make_queries", lambda _snapshot: [query])
    results = capture_shotgun_queries.capture_queries(client, query_results["seed"], [])
    path = tmp_path / "queries.pkl"
    capture_shotgun_queries.save_query_results(path, results)
    with path.open("rb") as stream:
        saved = pickle.load(stream)
    assert saved["queries"][0]["error"] == {
        "type": type(error).__name__, "message": message,
    }


def test_capture_propagates_unexpected_client_errors(
    query_results: dict[str, Any], monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Do not record an unexpected client failure as an ordinary query fault."""
    client = MagicMock()
    client.server_caps = SimpleNamespace(version=(8, 87, 0))
    client.find_one.return_value = {"code": query_results["seed"]["project_code"]}
    client.schema_field_read.return_value = {"field": {"data_type": {"value": "number"}}}
    client.find.side_effect = ShotgunError("unexpected failure")
    query = {"query_id": "valid/test", "method": "find", "kwargs": {}}
    monkeypatch.setattr(capture_shotgun_queries, "make_queries", lambda _snapshot: [query])
    with pytest.raises(ShotgunError, match="unexpected failure"):
        capture_shotgun_queries.capture_queries(client, query_results["seed"], [])


@pytest.mark.parametrize("authentication_error", [False, True])
def test_seed_and_capture_use_one_client_and_save_only_completed_results(
    query_results: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    authentication_error: bool,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """Capture the in-memory seed and preserve the previous fixture on authentication failure."""
    path = tmp_path / "queries.pkl"
    path.write_bytes(b"old fixture")
    snapshot = query_results["seed"]
    client = MagicMock()
    client.server_caps = SimpleNamespace(version=(8, 87, 0))
    client.find_one.return_value = {"code": snapshot["project_code"]}
    client.schema_field_read.return_value = {"field": {"data_type": {"value": "number"}}}
    if authentication_error:
        client.find.side_effect = AuthenticationFault("authentication failed")
    else:
        client.find.return_value = []
    seed = MagicMock(return_value=snapshot)
    queries = [{
        "query_id": "test", "method": "find",
        "kwargs": {"entity_type": "Asset", "filters": [], "filter_operator": "all"},
        "field_type": None,
    }]
    monkeypatch.setattr(sys, "argv", [
        "capture_shotgun_queries", "--output", str(path), "--project-name", "test project",
    ])
    monkeypatch.setattr(
        capture_shotgun_queries, "shotgun_settings",
        lambda _args: ("https://example.invalid", {}),
    )
    monkeypatch.setattr(capture_shotgun_queries, "Shotgun", lambda *_args, **_kwargs: client)
    monkeypatch.setattr(capture_shotgun_queries, "seed_project", seed)
    monkeypatch.setattr(capture_shotgun_queries, "make_queries", lambda _snapshot: queries)

    if authentication_error:
        with pytest.raises(AuthenticationFault):
            capture_shotgun_queries.main()
        assert path.read_bytes() == b"old fixture"
    else:
        capture_shotgun_queries.main()
        with path.open("rb") as stream:
            saved = pickle.load(stream)
        assert saved["seed"]["operations"] == snapshot["operations"]
        assert saved["queries"][0]["result"] == []
        assert "[1/1] find Asset (test)" in capsys.readouterr().out
    seed.assert_called_once_with(client, "test project")
    client.close.assert_called_once_with()
    assert list(tmp_path.iterdir()) == [path]
