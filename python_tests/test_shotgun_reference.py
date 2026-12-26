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
from unittest.mock import MagicMock, call

import pytest
from shotgun_api3.shotgun import AuthenticationFault, Fault, Shotgun, ShotgunError

from scripts import capture_shotgun_queries
from scripts.capture_shotgun_queries import (
    DEFAULT_QUERY_FILE, FILTER_OPERATORS, VALID_FILTERS, add_server_arguments,
    check_public_data, make_filter_matrix, make_queries, private_connection_values,
    render_query_matrix, shotgun_settings, write_query_matrix,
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


def test_query_capture_accepts_reference_server_version(monkeypatch: pytest.MonkeyPatch) -> None:
    """Allow a REST capture to use the RPC client's version without requesting RPC info."""
    client = MagicMock()
    client.find_one.return_value = {"code": "synthetic"}
    client.schema_field_read.return_value = {}
    client.server_caps.version = None
    monkeypatch.setattr(capture_shotgun_queries, "make_queries", lambda seed: [])
    monkeypatch.setattr(capture_shotgun_queries, "make_filter_matrix", lambda seed: {})
    seed = {
        "project": {"type": "Project", "id": 1},
        "project_code": "synthetic",
        "entities": {},
    }
    result = capture_shotgun_queries.capture_queries(client, seed, [], (8, 2, 1))
    assert result["server_version"] == (8, 2, 1)


def test_rest_sections_select_shared_standalone_captures() -> None:
    """Include standalone phase-exit captures without the RPC-only sections."""
    excluded = {
        "authentication_queries", "permission_queries", "subscription_queries", "hours_per_day_mutations",
        "thumbnail_queries", "calculated_field_queries", "create_event_mutations",
        "task_schedule_rules",
        "time_log_totals",
        "magic_field_mutations",
    }
    sections = set(capture_shotgun_queries.REST_SECTIONS)
    assert not sections & excluded
    assert set(capture_shotgun_queries.STANDALONE_SECTIONS) - excluded <= sections
    assert {"queries", "mutations", "work_schedule_api", "uploaded_attachment"} <= sections


@pytest.mark.parametrize(
    ("api", "sections", "expected_rpc", "expected_rest"),
    [
        ("both", [], True, True),
        ("rpc", ["dotted_queries"], True, False),
        ("rest", ["dotted_queries"], False, True),
        ("both", ["permission_queries"], True, False),
        ("rest", ["uploaded_attachment"], False, True),
        ("both", ["uploaded_attachment"], False, True),
    ],
)
def test_capture_api_selection(
    monkeypatch: pytest.MonkeyPatch, api: str, sections: list[str],
    expected_rpc: bool, expected_rest: bool,
) -> None:
    """Dispatch each API separately and keep RPC-only sections out of REST runs."""
    argv = ["capture_shotgun_queries", "--api", api]
    for section in sections:
        argv.extend(["--section", section])
    monkeypatch.setattr(sys, "argv", argv)
    write_matrix = MagicMock()
    monkeypatch.setattr(capture_shotgun_queries, "write_query_matrix", write_matrix)
    monkeypatch.setattr(capture_shotgun_queries, "shotgun_settings", lambda args: ("https://example.invalid", {}))
    rpc, rest = MagicMock(), MagicMock()
    monkeypatch.setattr(capture_shotgun_queries, "run_rpc_capture", rpc)
    monkeypatch.setattr(capture_shotgun_queries, "run_rest_capture", rest)
    capture_shotgun_queries.main()
    assert rpc.called is expected_rpc
    assert rest.called is expected_rest
    assert write_matrix.called is (api != "rest")
    if expected_rpc:
        assert rpc.call_args.args[0].output == DEFAULT_QUERY_FILE
    if expected_rest:
        assert rest.call_args.args[0].output == capture_shotgun_queries.DEFAULT_REST_QUERY_FILE


def test_rest_full_capture_uses_separate_seed_and_is_atomic(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    """Seed through RPC, execute REST sections, and only save a complete fixture."""
    setup, client = MagicMock(), MagicMock()
    setup.server_caps.version = (8, 2, 1)
    monkeypatch.setattr(capture_shotgun_queries, "Shotgun", lambda *args, **kwargs: setup)
    monkeypatch.setattr(capture_shotgun_queries, "RestShotgun", lambda *args, **kwargs: client)
    seed = {"entities": {}}
    seed_project = MagicMock(return_value=seed)
    monkeypatch.setattr(capture_shotgun_queries, "seed_project", seed_project)
    capture_queries = MagicMock(return_value={"queries": [], "seed": seed})
    monkeypatch.setattr(capture_shotgun_queries, "capture_queries", capture_queries)
    monkeypatch.setattr(capture_shotgun_queries, "capture_rest_spec", lambda client: {"sha256": "hash", "paths": {}})

    def capture(client: Any, private_values: list, seed: dict | None = None) -> list:
        """Return one deterministic result for a mocked REST section."""
        return []

    for section in capture_shotgun_queries.REST_SECTIONS:
        if section != "queries":
            monkeypatch.setattr(capture_shotgun_queries, f"capture_{section}", capture)
    output = tmp_path / "rest.pkl"
    args = SimpleNamespace(section=None, output=output, project_name=None)
    capture_shotgun_queries.run_rest_capture(args, "https://example.invalid", {}, [])
    seed_project.assert_called_once()
    assert seed_project.call_args.args == (setup, None)
    assert callable(seed_project.call_args.kwargs["on_create"])
    capture_queries.assert_called_once_with(client, seed, [], (8, 2, 1))
    with output.open("rb") as stream:
        results = pickle.load(stream)
    assert results["rest_api_version"] == "1.1"
    assert set(capture_shotgun_queries.REST_SECTIONS) - {"rest_custom_entity_paths"} <= results.keys()
    assert "rest_custom_entity_paths" not in results
    setup.close.assert_called_once()
    client.close.assert_called_once()


def test_rest_seed_cleanup_runs_after_partial_failure(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    """Retire registered synthetic records and attachments even when seed construction fails."""
    setup, client = MagicMock(), MagicMock()
    setup.server_caps.version = (8, 2, 1)
    setup.find.return_value = [{"type": "Attachment", "id": 13}]
    setup.find_one.return_value = {"id": 10}
    setup.delete.return_value = True
    monkeypatch.setattr(capture_shotgun_queries, "Shotgun", lambda *args, **kwargs: setup)
    monkeypatch.setattr(capture_shotgun_queries, "RestShotgun", lambda *args, **kwargs: client)

    def failed_seed(_setup: Any, _name: Any, *, on_create: Any) -> None:
        """Register a partial synthetic seed and then simulate a capture failure."""
        on_create({"type": "Project", "id": 10})
        raise RuntimeError("seed failed")

    monkeypatch.setattr(capture_shotgun_queries, "seed_project", failed_seed)
    args = SimpleNamespace(section=None, output=tmp_path / "rest.pkl", project_name=None)
    with pytest.raises(RuntimeError, match="seed failed"):
        capture_shotgun_queries.run_rest_capture(args, "https://example.invalid", {}, [])
    assert setup.delete.call_args_list == [call("Attachment", 13), call("Project", 10)]
    client.close.assert_called_once()
    setup.close.assert_called_once()


def test_mutation_reference_outcomes(query_results: dict[str, Any]) -> None:
    """Keep representative mutation results, relationship modes, and faults in the fixture."""
    steps = query_results["mutations"]
    outcomes = {step["label"]: step for step in steps}
    assert outcomes["create"]["outcome"] == "result"
    assert outcomes["invalid_list"]["error"]["type"] == "Fault"
    assert outcomes["url_default_name"]["result"]["sg_creative_brief"] == {
        "url": "https://example.invalid/test", "name": "https://example.invalid/test",
        "content_type": None, "link_type": "web",
    }
    assert [outcomes[label]["result"] for label in ("delete", "delete_again", "revive", "revive_again")] == [
        True, False, True, False,
    ]
    assert outcomes["delete_missing"]["error"]["type"] == "Fault"
    assert outcomes["revive_missing"]["error"]["type"] == "Fault"
    assert {
        step["kwargs"]["multi_entity_update_modes"]["shots"]
        for step in steps if "multi_entity_update_modes" in step["kwargs"]
    } == {"set", "add", "remove"}


def test_calendar_capture_retires_rules_before_their_owner() -> None:
    """Clean up a scoped rule even if calendar capture fails after creating it."""
    client = MagicMock()
    project = {"type": "Project", "id": 123}
    client.create.return_value = project
    client.find.return_value = [{"type": "WorkDayRule", "id": 456}]
    client.work_schedule_update.side_effect = Fault("synthetic capture failure")
    with pytest.raises(Fault, match="synthetic capture failure"):
        capture_shotgun_queries.capture_project_calendar_mutations(client, [])
    client.find.assert_called_once_with("WorkDayRule", [["project", "is", project]], ["id"])
    assert client.delete.call_args_list == [
        call("WorkDayRule", 456), call("Project", 123),
    ]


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


def test_query_matrix_lists_every_capture_with_results(
    query_results: dict[str, Any], tmp_path: Path,
) -> None:
    """Write every captured case and result deterministically, replacing old contents."""
    path = tmp_path / "TEST_QUERIES.md"
    path.write_text("stale content", encoding="utf-8")

    write_query_matrix(path)
    first = path.read_text(encoding="utf-8")
    write_query_matrix(path)

    rest_path = capture_shotgun_queries.DEFAULT_REST_QUERY_FILE
    rest_results = None
    if rest_path.is_file():
        with rest_path.open("rb") as stream:
            rest_results = pickle.load(stream)
    assert first == render_query_matrix(query_results, rest_results) == path.read_text(encoding="utf-8")
    assert "results or faults captured from a real Shotgun server" in first
    assert "| `checkbox` | `is`, `is_not` |" in first
    assert "| Case | Request / input | Result |" in first
    assert "| `queries` | 810 |" in first
    assert "&lt;Project#seed:project&gt;" in first
    expected_rows = {
        f"| `{case}` | "
        f"{capture_shotgun_queries.python_cell(capture_shotgun_queries.format_request(section, case, request))} | "
        f"{capture_shotgun_queries.python_cell(capture_shotgun_queries.format_result(result))} |"
        for section, case, request, result in capture_shotgun_queries.captured_test_rows(
            query_results,
        )
    }
    rendered_rows = {line for line in first.splitlines() if line.startswith("| `")}
    assert expected_rows <= rendered_rows
    for query in query_results["queries"]:
        assert query["query_id"] in first
    for section, records in query_results.items():
        if section in {
            "format_version", "captured_at", "api_version", "server_version",
            "datetime_policy", "finished_at", "seed", "operator_matrix", "_request_metadata",
        }:
            continue
        assert f"### `{section}` (" in first
        if isinstance(records, list):
            for index, record in enumerate(records, start=1):
                case = record.get("label") or record.get("query_id") or f"case-{index:03d}"
                assert f"| `{case}` |" in first
        elif isinstance(records, dict):
            for name, value in records.items():
                if section == "work_schedule_api" and name in {"rule_specs", "task_specs"}:
                    continue
                if isinstance(value, list) and value and all(
                    isinstance(item, dict) and "label" in item for item in value
                ):
                    for item in value:
                        assert f"| `{name}/{item['label']}` |" in first
                else:
                    assert f"| `{name}` |" in first
    assert "stale content" not in first
    assert all(
        "request arguments not stored" not in capture_shotgun_queries.format_request(section, case, request)
        and "arguments not stored in fixture" not in capture_shotgun_queries.format_request(section, case, request)
        for section, case, request, _ in capture_shotgun_queries.captured_test_rows(query_results)
    )
    assert all(
        "captured input:" not in capture_shotgun_queries.format_request(section, case, request)
        and capture_shotgun_queries.format_result(result) != "<result not separately captured>"
        for section, case, request, result in capture_shotgun_queries.captured_test_rows(query_results)
    )
    if rest_results is not None:
        rest_rows = capture_shotgun_queries.rest_test_rows(rest_results)
        for section in {row[0] for row in rest_rows}:
            section_text = first.split(f"### REST `{section}`\n", 1)[1].split("\n### ", 1)[0]
            cases = [case for row_section, case, _, _ in rest_rows if row_section == section]
            for case in set(cases):
                assert section_text.count(f"| `{case}` |") == cases.count(case)


def test_query_matrix_includes_rest_requests_and_responses(query_results: dict[str, Any]) -> None:
    """Pair REST exchange details with RPC cases and list REST-only observations."""
    first = query_results["queries"][0]
    exchange = {
        "request": {"method": "POST", "path": "/api/v1.1/entity/assets/_search",
                    "query": [("page[size]", "1")], "body": {"filters": []}},
        "response": {"status": 200, "body": {"data": []}},
    }
    results = {
        "queries": [{"query_id": first["query_id"], "rest_exchanges": [exchange]}],
        "rest_protocol": [{"label": "head", "rest_exchanges": [{
            "request": {"method": "HEAD", "path": "/api/v1.1/entity/assets/1", "query": [], "body": None},
            "response": {"status": 200, "body": ""},
        }]}],
    }
    text = "\n".join(capture_shotgun_queries.render_rest_query_matrix(query_results, results))
    assert first["query_id"] in text
    assert "POST /api/v1.1/entity/assets/_search?page%5Bsize%5D=1" in text
    assert "200 {&#x27;data&#x27;: []}" in text
    assert "HEAD /api/v1.1/entity/assets/1" in text
    assert "| `head` |" in text
    for section, case, _, _ in capture_shotgun_queries.rest_test_rows(results):
        section_text = text.split(f"### REST `{section}`\n", 1)[1].split("\n### ", 1)[0]
        assert f"| `{case}` |" in section_text


def test_query_matrix_formats_calls_and_results_as_python() -> None:
    """Show explicit non-default request arguments and unwrapped Python results or faults."""
    request = capture_shotgun_queries.format_shotgun_call("find_one", {
        "entity_type": "Shot",
        "filters": [["code", "is", "sh010"]],
        "fields": ["id", "code"],
        "order": None,
        "filter_operator": "all",
        "retired_only": False,
        "include_archived_projects": True,
    })
    assert request == "sg.find_one('Shot', [['code', 'is', 'sh010']], ['id', 'code'])"
    assert capture_shotgun_queries.format_result({
        "outcome": "result", "result": {"type": "Shot", "id": 123},
    }) == "{'type': 'Shot', 'id': 123}"
    assert capture_shotgun_queries.format_result({
        "outcome": "error",
        "error": {"type": "ShotgunFault", "message": "bad query"},
    }) == "ShotgunFault('bad query')"
    assert capture_shotgun_queries.format_request("export_page_queries", "web/first", {
        "method": "web",
        "kwargs": {"path": "/page/set_page_exportable", "data": {"exportable": "true"}},
    }) == "web('/page/set_page_exportable', {'exportable': 'true'})"


def test_capture_records_request_arguments_without_connecting() -> None:
    """Keep the exact API call beside its captured result, without needing a server."""
    trace = capture_shotgun_queries.CaptureRequestTrace([])
    assert trace.normalize(f"FSGTXT{'A' * 32}") == "FSGTXT<uuid>"
    trace.remember_seed_entities({
        "entities": {"secondary_project": {"type": "Project", "id": 123}},
    })
    assert trace.normalize({"project_ids": [123]}) == {
        "project_ids": ["<Project#seed:secondary_project>"],
    }
    trace.remember_entity({"type": "Shot", "id": 456}, "Shot")
    assert trace.normalize({"type": "Shot", "id": "456"}) == {
        "type": "Shot", "id": "<Shot#0>",
    }
    assert trace.normalize({
        "created_by": {"type": "HumanUser", "id": 789, "name": "Private Caller"},
    }) == {"created_by": "<caller>"}

    class StubShotgun(Shotgun):
        """Return a stable result for checking the request-tracing hook."""

        def find_one(
            self, entity_type: str, filters: list[Any], fields: list[str] | None = None,
        ) -> dict[str, Any]:
            """Return one predictable entity for the request-capture test."""
            return {"type": entity_type, "id": 123}

    @capture_shotgun_queries.trace_capture_requests
    def capture(client: Shotgun, private_values: list[str | None]) -> list[dict[str, Any]]:
        """Run one traced request and return its recorded step."""
        cases = capture_shotgun_queries.CaptureCases()
        result = client.find_one("Shot", [["code", "is", "sh010"]], ["id"])
        cases.append({"label": "sample", "outcome": "result", "result": result})
        return cases

    client = StubShotgun.__new__(StubShotgun)
    record = capture(client, [])

    assert record[0]["request"] == {
        "method": "find_one",
        "kwargs": {
            "entity_type": "Shot",
            "filters": [["code", "is", "sh010"]],
            "fields": ["id"],
        },
    }


def test_queries_stay_in_seed_project(query_results: dict[str, Any]) -> None:
    """Keep project, user, and connection queries restricted to synthetic records."""
    seed = query_results["seed"]
    project = seed["project"]
    entities = seed["entities"]
    for query in make_queries(seed):
        filters = query["kwargs"]["filters"]
        entity_type = query["kwargs"]["entity_type"]
        if entity_type == "HumanUser":
            assert query["kwargs"]["filter_operator"] == "all"
            assert ["id", "in", [
                entities["recipient"]["id"], entities["second_recipient"]["id"],
                entities["unlinked_recipient"]["id"],
            ]] in filters
        elif entity_type == "Project":
            assert query["kwargs"]["filter_operator"] == "all"
            assert ["id", "in", [project["id"], entities["secondary_project"]["id"]]] in filters
        elif entity_type == "AssetShotConnection":
            assert query["kwargs"]["filter_operator"] == "all"
            assert ["asset", "is", entities["asset_alpha"]] in filters
        else:
            assert has_project_filter(filters, project, query["kwargs"]["filter_operator"])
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


def test_connection_queries_capture_relationships_and_metadata(
    query_results: dict[str, Any],
) -> None:
    """Verify actual connection rows, reverse links, and multi-entity dotted matches."""
    seed = query_results["seed"]
    entities = seed["entities"]
    queries = {row["query_id"]: row for row in query_results["queries"]}
    expected = {
        "project_user/role": {entities["primary_user_connection"]["id"]},
        "project_user/dotted_project": {
            entities["primary_user_connection"]["id"], entities["second_user_connection"]["id"],
        },
        "project_user/dotted_user": {entities["primary_user_connection"]["id"]},
        "asset_shot/dotted_shot": {entities["asset_shot_connection"]["id"]},
        "user/all_memberships": {
            entities["recipient"]["id"], entities["second_recipient"]["id"],
            entities["unlinked_recipient"]["id"],
        },
        "user/projects_primary": {entities["recipient"]["id"], entities["second_recipient"]["id"]},
        "user/projects_secondary_dotted": {entities["recipient"]["id"]},
        "user/projects_missing_dotted": set(),
        "project/users_dotted": {seed["project"]["id"], entities["secondary_project"]["id"]},
        "asset/shots_dotted": {entities["asset_alpha"]["id"]},
        "asset/shots_missing_dotted": set(),
    }
    for name, ids in expected.items():
        find = queries[f"connection/{name}/find"]
        find_one = queries[f"connection/{name}/find_one"]
        assert find["outcome"] == "result", (name, find.get("error"))
        assert {row["id"] for row in find["result"]} == ids
        assert find_one["outcome"] == "result", (name, find_one.get("error"))
        assert (find_one["result"]["id"] if find_one["result"] else None) == (
            min(ids) if ids else None
        )
    connection = queries["connection/project_user/role/find"]["result"][0]
    assert connection["sg_fake_sg_role"] == "Lead"
    dotted = queries["connection/project_user/dotted_project/find"]["result"]
    assert all(row["project.Project.code"] == seed["project_code"] for row in dotted)
    assert any(row["user.HumanUser.name"] == "Beta Delta" for row in dotted)
    users = {
        row["id"]: {project["id"] for project in row["projects"]}
        for row in queries["connection/user/all_memberships/find"]["result"]
    }
    assert users == {
        entities["recipient"]["id"]: {seed["project"]["id"], entities["secondary_project"]["id"]},
        entities["second_recipient"]["id"]: {seed["project"]["id"]},
        entities["unlinked_recipient"]["id"]: set(),
    }
    projects = {
        row["id"]: {user["id"] for user in row["users"]}
        for row in queries["connection/project/users_dotted/find"]["result"]
    }
    assert projects == {
        seed["project"]["id"]: {entities["recipient"]["id"], entities["second_recipient"]["id"]},
        entities["secondary_project"]["id"]: {entities["recipient"]["id"]},
    }


def test_connection_seed_operations_can_be_replayed(query_results: dict[str, Any]) -> None:
    """Retain the schema, both-sided updates, and generated connection lookup instructions."""
    seed = query_results["seed"]
    entities = seed["entities"]
    assert any(
        field["entity_type"] == "ProjectUserConnection"
        and field["field"] == "sg_fake_sg_role" and field["data_type"] == "text"
        for field in seed["schema_fields"]
    )
    operations = seed["operations"]
    assert any(
        op["method"] == "update" and op["entity_type"] == "Project"
        and op["id"] == seed["project"]["id"] and op["data"]["users"] == [entities["recipient"]]
        and op["multi_entity_update_modes"] == {"users": "add"}
        for op in operations if "users" in op.get("data", {})
    )
    assert any(
        op["method"] == "update" and op["entity_type"] == "HumanUser"
        and op["id"] == entities["recipient"]["id"]
        and op["data"]["projects"] == [entities["secondary_project"]]
        and op["multi_entity_update_modes"] == {"projects": "add"}
        for op in operations if "projects" in op.get("data", {})
    )
    for key in ("primary_user_connection", "secondary_user_connection",
                "second_user_connection", "asset_shot_connection"):
        assert any(
            op["method"] == "find_one" and op.get("key") == key
            and op["id"] == entities[key]["id"] and op["filters"]
            for op in operations
        )
    assert any(
        op["method"] == "update" and op["entity_type"] == "ProjectUserConnection"
        and op["id"] == entities["primary_user_connection"]["id"]
        and op["data"] == {"sg_fake_sg_role": "Lead"}
        for op in operations
    )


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


def test_rest_privacy_check_rejects_unredacted_tokens() -> None:
    """Prevent nested JWTs from being saved even if they are not configured credentials."""
    jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature"
    with pytest.raises(ValueError, match="unredacted token"):
        capture_shotgun_queries.check_rest_public_data({"body": [{"message": f"Bearer {jwt}"}]}, [])
    capture_shotgun_queries.check_rest_public_data({"body": [{"message": "Bearer <token>"}]}, [])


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


def test_split_capture_propagates_authentication_failure(query_results: dict[str, Any]) -> None:
    """Do not record an authentication failure as an ordinary split validation fault."""
    client = MagicMock()
    client.create.return_value = {"id": 123}
    client.update.side_effect = AuthenticationFault("authentication failed")
    with pytest.raises(AuthenticationFault, match="authentication failed"):
        capture_shotgun_queries.capture_task_split_mutations(client, query_results["seed"], [])
    client.delete.assert_called_once_with("Task", 123)


def test_booking_capture_propagates_authentication_failure(query_results: dict[str, Any]) -> None:
    """Do not record an authentication failure as a Booking validation fault."""
    client = MagicMock()
    client.create.side_effect = AuthenticationFault("authentication failed")
    with pytest.raises(AuthenticationFault, match="authentication failed"):
        capture_shotgun_queries.capture_booking_mutations(client, query_results["seed"], [])


def test_parent_retirement_capture_propagates_authentication_failure(query_results: dict[str, Any]) -> None:
    """Fail the capture rather than recording an authentication error as lifecycle behavior."""
    client = MagicMock()
    client.create.side_effect = AuthenticationFault("authentication failed")
    with pytest.raises(AuthenticationFault, match="authentication failed"):
        capture_shotgun_queries.capture_parent_retirement_mutations(client, query_results["seed"], [])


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
        "capture_shotgun_queries", "--api", "rpc", "--output", str(path), "--project-name", "test project",
    ])
    matrix_writer = MagicMock()
    monkeypatch.setattr(capture_shotgun_queries, "write_query_matrix", matrix_writer)
    monkeypatch.setattr(
        capture_shotgun_queries, "shotgun_settings",
        lambda _args: ("https://example.invalid", {}),
    )
    monkeypatch.setattr(capture_shotgun_queries, "Shotgun", lambda *_args, **_kwargs: client)
    monkeypatch.setattr(capture_shotgun_queries, "seed_project", seed)
    monkeypatch.setattr(capture_shotgun_queries, "make_queries", lambda _snapshot: queries)
    monkeypatch.setattr(capture_shotgun_queries, "capture_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_mutation_defaults", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_note_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_entity_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_field_type_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_summarize_queries", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_text_search_queries", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_page_settings_queries", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_actor_mutations", lambda *_args: {})
    monkeypatch.setattr(capture_shotgun_queries, "capture_relationship_mutations", lambda *_args: {})
    monkeypatch.setattr(capture_shotgun_queries, "capture_booking_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_parent_retirement_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_task_schedule_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_task_create_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_task_split_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_task_dependency_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_hours_per_day_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_task_schedule_rules", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_task_template_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_create_event_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_time_log_totals", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_magic_field_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_thumbnail_queries", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_project_calendar_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_user_calendar_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_recurring_calendar_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_calendar_precedence_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_workday_rule_mutations", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_work_schedule_api", lambda *_args: {})
    monkeypatch.setattr(capture_shotgun_queries, "capture_web_url_attachments", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_local_url_attachments", lambda *_args: [])
    monkeypatch.setattr(capture_shotgun_queries, "capture_uploaded_attachment", lambda *_args: {})
    monkeypatch.setattr(capture_shotgun_queries, "capture_thumbnail_mutations", lambda *_args: {})
    monkeypatch.setattr(capture_shotgun_queries, "capture_thumbnail_sharing", lambda *_args: {})

    if authentication_error:
        with pytest.raises(AuthenticationFault):
            capture_shotgun_queries.main()
        assert path.read_bytes() == b"old fixture"
        assert matrix_writer.call_args_list == [call(query_file=DEFAULT_QUERY_FILE)]
    else:
        capture_shotgun_queries.main()
        assert matrix_writer.call_args_list == [
            call(query_file=DEFAULT_QUERY_FILE), call(query_file=path),
        ]
        with path.open("rb") as stream:
            saved = pickle.load(stream)
        assert saved["seed"]["operations"] == snapshot["operations"]
        assert saved["queries"][0]["result"] == []
        assert "[1/1] find Asset (test)" in capsys.readouterr().out
    seed.assert_called_once_with(client, "test project")
    client.close.assert_called_once_with()
    assert list(tmp_path.iterdir()) == [path]


def test_section_recaptures_only_named_sections(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    """Replace only the named standalone section and keep every other captured result."""
    path = tmp_path / "queries.pkl"
    with path.open("wb") as stream:
        pickle.dump({"queries": ["kept"], "field_type_mutations": ["old"]}, stream)
    client = MagicMock()
    step = MagicMock(return_value=[{"label": "new", "outcome": "result", "result": 1}])
    matrix_writer = MagicMock()
    monkeypatch.setitem(capture_shotgun_queries.STANDALONE_SECTIONS, "field_type_mutations", step)
    monkeypatch.setattr(sys, "argv", [
        "capture_shotgun_queries", "--api", "rpc", "--output", str(path), "--section", "field_type_mutations",
    ])
    monkeypatch.setattr(capture_shotgun_queries, "write_query_matrix", matrix_writer)
    monkeypatch.setattr(
        capture_shotgun_queries, "shotgun_settings",
        lambda _args: ("https://example.invalid", {}),
    )
    monkeypatch.setattr(capture_shotgun_queries, "Shotgun", lambda *_args, **_kwargs: client)
    capture_shotgun_queries.main()
    with path.open("rb") as stream:
        saved = pickle.load(stream)
    assert saved == {"queries": ["kept"], "field_type_mutations": step.return_value}
    assert matrix_writer.call_args_list == [
        call(query_file=DEFAULT_QUERY_FILE), call(query_file=path),
    ]
    step.assert_called_once_with(client, ["https://example.invalid", "example.invalid", None, None])
    client.close.assert_called_once_with()


def test_full_capture_preserves_independent_standalone_sections() -> None:
    """Keep sections that a full primary capture does not refresh."""
    current = {"queries": [], "field_type_mutations": ["new"]}
    previous = {
        "activity_queries": ["saved activity"],
        "field_type_mutations": ["old"],
    }

    capture_shotgun_queries.preserve_previous_standalone_sections(current, previous)

    assert current == {
        "queries": [],
        "field_type_mutations": ["new"],
        "activity_queries": ["saved activity"],
    }
