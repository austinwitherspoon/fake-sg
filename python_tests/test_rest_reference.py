"""Check REST reference capture metadata without connecting to a server."""

import base64
import copy
import hashlib
import io
import json
import re
from email.message import Message
from pathlib import Path
from unittest.mock import MagicMock, patch
from urllib.parse import parse_qs

import pytest

from rest_reference import (
    bind_auth_response, bind_entity_results, bound_auth_request, compare_rest_response, exchanges, jwt_claim_shapes,
    ordered_observation_cases, paired_query_results, relationship_observation_checker,
    prepare_rest_request, reject_unresolved_replay_input, replay_rest_cases, replay_rest_exchange, replay_seeded_rest_cases,
    resolve_entity_placeholders, resolve_replay_input, spec_coverage, work_schedule_cases,
    thumbnail_mutation_cases, thumbnail_observation_checker, work_schedule_observation_checker,
    uploaded_attachment_cases, uploaded_attachment_checker, validate_entity_dependencies,
)
from scripts.shotgun_rest_client import RestResponse, RestShotgun
from scripts.capture_shotgun_queries import CaptureRequestTrace, REST_SECTIONS, check_rest_public_data


def test_rest_snapshot_spec_privacy_and_paired_filters(rest_snapshot, snapshot) -> None:
    """Check the tracked REST capture covers the spec and matches paired filter results."""
    assert rest_snapshot["rest_api_version"] == "1.1"
    assert len(rest_snapshot["rest_spec"]["sha256"]) == 64
    covered, missing = spec_coverage(rest_snapshot)
    assert len(covered) == 52
    assert not missing
    assert set(REST_SECTIONS) - {"rest_custom_entity_paths"} <= rest_snapshot.keys()
    check_rest_public_data(rest_snapshot, [])
    assert paired_query_results(rest_snapshot) == paired_query_results(snapshot)
    assert not rest_snapshot["rest_entity_link_mismatches"]["mismatches"]


def test_rest_and_rpc_captures_use_distinct_seeds_and_paired_case_ids(rest_snapshot, snapshot) -> None:
    """Keep independently seeded transport captures paired by stable case identifiers."""
    assert rest_snapshot["seed"]["project_code"] != snapshot["seed"]["project_code"]
    sections = {
        "activity_queries", "booking_mutations", "dotted_queries", "entity_mutations",
        "export_page_queries", "field_type_mutations", "follow_queries", "mutations",
        "navigation_queries", "note_mutations", "page_settings_queries",
        "summarize_queries", "task_dependency_mutations", "text_search_queries",
    }
    for section in sections | {"queries"}:
        key = "query_id" if section == "queries" else "label"
        rpc_ids = [case[key] for case in snapshot[section]]
        rest_ids = [case[key] for case in rest_snapshot[section]]
        assert len(rpc_ids) == len(set(rpc_ids)), section
        assert len(rest_ids) == len(set(rest_ids)), section
        assert set(rest_ids) == set(rpc_ids), section


def test_paired_filter_faults_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare filter errors while preserving the observed REST title differences."""
    rest = {case["query_id"]: case for case in rest_snapshot["queries"]}
    for expected in snapshot["queries"]:
        if expected["outcome"] != "error":
            continue
        query_id = expected["query_id"]
        rpc_message = expected["error"]["message"]
        actual = rest[query_id]["error"]["message"]
        if " data type doesn't support " in rpc_message:
            title, separator, _ = rpc_message.partition(":\n")
            assert separator, query_id
        elif query_id.startswith("invalid/unknown_field/"):
            title, separator, _ = rpc_message.partition(":\n")
            assert separator, query_id
            title += "."
        elif query_id.startswith("invalid/number_wrong_type/"):
            assert "expected [Integer, NilClass]" in rpc_message, query_id
            title = "Invalid data for 'number' data type"
        elif " data type(s) but got " in rpc_message:
            title = rpc_message.replace(":\n", ": ", 1)
        else:
            title = rpc_message
        assert actual == title, query_id


def test_paired_dotted_queries_have_matching_outcomes(rest_snapshot, snapshot) -> None:
    """Compare dotted-path results and each observed family of transport fault differences."""
    rpc = {case["label"]: case for case in snapshot["dotted_queries"]}
    rest = {case["label"]: case for case in rest_snapshot["dotted_queries"]}
    assert rpc.keys() == rest.keys()
    for label, expected in rpc.items():
        actual = rest[label]
        assert actual["outcome"] == expected["outcome"], label
        if expected["outcome"] == "result":
            assert actual["result"] == expected["result"], label
        else:
            assert expected["outcome"] == "error", label
            assert actual.get("fault_type") != "RestUntranslatable", label
            rpc_message, rest_message = expected["message"], actual["message"]
            if rpc_message.startswith("API read() CRUD ERROR #10: "):
                assert rest_message == rpc_message.removeprefix("API read() CRUD ERROR #10: "), label
            elif " data type doesn't support " in rpc_message:
                assert rest_message == rpc_message.split(":\n", 1)[0], label
            elif " doesn't exist:\n" in rpc_message:
                assert rest_message == rpc_message.split(":\n", 1)[0] + ".", label
            elif label == "condition/entity_unknown_type":
                prefix = "API read() invalid/missing entity hash string 'type': "
                assert rpc_message.startswith(prefix.rstrip() + "\n")
                assert rest_message.startswith(prefix)
                assert " Valid entity types: [" in rest_message and '"Shot"' in rest_message
            else:
                assert rest_message == rpc_message.replace(":\n", ": ").replace(
                    '"\nCorrect format', '" Correct format',
                ), label


def test_paired_follow_queries_match_except_follower_uuids(rest_snapshot, snapshot) -> None:
    """Compare social results after removing the RPC wrapper and RPC-only follower UUIDs."""
    rpc = {case["label"]: case for case in snapshot["follow_queries"]}
    rest = {case["label"]: case for case in rest_snapshot["follow_queries"]}
    assert rpc.keys() == rest.keys()
    for label, expected in rpc.items():
        actual = rest[label]
        assert actual["outcome"] == expected["outcome"], label
        if expected["outcome"] == "error":
            continue
        result = expected["result"]
        if isinstance(result, dict) and set(result) == {"results"}:
            result = result["results"]
        if "followers" in label and isinstance(result, list):
            result = [{key: value for key, value in item.items() if key != "uuid"} for item in result]
        assert actual["result"] == result, label


def test_paired_summarize_queries_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare summary results and explicitly track REST's looser validation."""
    rpc = {case["label"]: case for case in snapshot["summarize_queries"]}
    rest = {case["label"]: case for case in rest_snapshot["summarize_queries"]}
    assert rpc.keys() == rest.keys()
    accepted_by_rest = {
        "fault/dup_sum_field",
        "fault/invalid_sum_type_status",
        "fault/missing_pct_value",
        "fault/missing_grp_dir",
    }
    fault_differences = {
        "sum/empty/Task/due_date/earliest": (
            "API summarize() Task.code doesn't exist:", "API summarize() Task.code doesn't exist.",
        ),
        "sum/empty/Task/milestone/checked": (
            "API summarize() Task.code doesn't exist:", "API summarize() Task.code doesn't exist.",
        ),
        "sum/empty/Task/milestone/unchecked": (
            "API summarize() Task.code doesn't exist:", "API summarize() Task.code doesn't exist.",
        ),
        "fault/unknown_entity": ("API summarize() invalid/missing string entity", "Request Parameters invalid."),
        "fault/unknown_sum_field": (
            "API summarize() Shot.no_such_field doesn't exist:", "Summary field Shot.no_such_field does not exist.",
        ),
        "fault/invalid_sum_type_num": ("API summarize() summary type 'bogus'", "Request Parameters invalid."),
        "fault/entity_count": ("Uncaught exception! Summary type not supported:", "HTTP 500"),
        "fault/unknown_grp_field": (
            "API summarize() Shot.no_such_field doesn't exist:", "Grouping field Shot.no_such_field does not exist.",
        ),
        "fault/invalid_grp_type": ("API summarize() grouping option 'bogus'", "Request Parameters invalid."),
        "fault/invalid_grp_dir": ("API summarize() invalid/missing string 'direction':", "Request Parameters invalid."),
    }
    differences = set()
    compared_faults = set()
    for label, expected in rpc.items():
        actual = rest[label]
        if expected["outcome"] != actual["outcome"]:
            assert expected["outcome"] == "error" and actual["outcome"] == "result", label
            assert expected["message"] and set(actual["result"]) == {"summaries", "groups"}, label
            differences.add(label)
        elif expected["outcome"] == "result":
            assert actual["result"] == expected["result"], label
        else:
            assert expected["outcome"] == "error", label
            assert actual.get("fault_type") != "RestUntranslatable", label
            rpc_prefix, rest_message = fault_differences[label]
            assert expected["message"].startswith(rpc_prefix), label
            assert actual["message"] == rest_message, label
            compared_faults.add(label)
    assert differences == accepted_by_rest
    assert compared_faults == fault_differences.keys()


@pytest.mark.parametrize(
    "section",
    ["parent_retirement_mutations", "project_calendar_mutations", "local_url_attachments"],
)
def test_paired_reference_sections_match_in_order(rest_snapshot, snapshot, section) -> None:
    """Compare every captured outcome in sections with no observed differences."""
    rpc, rest = snapshot[section], rest_snapshot[section]
    assert len(rpc) == len(rest)
    for index, (expected, actual) in enumerate(zip(rpc, rest)):
        rpc_data = {key: value for key, value in expected.items() if key != "request"}
        rest_data = {
            key: value for key, value in actual.items()
            if key not in {"request", "rest_exchanges", "setup", "teardown"}
        }
        assert rest_data == rpc_data, (section, index)


@pytest.mark.parametrize(
    ("section", "indexes", "path", "rpc_value", "rest_value"),
    [
        ("user_calendar_mutations", {1, 3, 4}, ("result", "due_date"), "2026-12-09", "2026-12-10"),
        ("recurring_calendar_mutations", {6, 7, 8, 11}, ("result", "due_date"), "2026-12-10", "2026-12-09"),
        ("calendar_precedence_mutations", {1, 2, 3}, ("due_date",), "2026-12-09", "2026-12-10"),
    ],
)
def test_paired_user_calendars_match_with_documented_exceptions(
    rest_snapshot, snapshot, section, indexes, path, rpc_value, rest_value,
) -> None:
    """Compare every user-calendar case while checking the captured date differences."""
    rpc, rest = snapshot[section], rest_snapshot[section]
    assert len(rpc) == len(rest)
    assert indexes <= set(range(len(rpc)))
    for index, (expected, actual) in enumerate(zip(rpc, rest)):
        rpc_data = {key: copy.deepcopy(value) for key, value in expected.items() if key != "request"}
        rest_data = {
            key: value for key, value in actual.items()
            if key not in {"request", "rest_exchanges", "setup", "teardown"}
        }
        if index in indexes:
            target = rpc_data
            observed = rest_data
            for key in path[:-1]:
                target, observed = target[key], observed[key]
            assert target[path[-1]] == rpc_value and observed[path[-1]] == rest_value, index
            target[path[-1]] = rest_value
        assert rest_data == rpc_data, (section, index)


def test_paired_task_scheduling_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Check all task updates and REST's duration-versus-due-date precedence."""
    rpc, rest = snapshot["task_schedule_mutations"], rest_snapshot["task_schedule_mutations"]
    assert len(rpc) == len(rest) == 66
    exceptions = {8, 19, 30, 41, 52, 63}
    for index, (expected, actual) in enumerate(zip(rpc, rest)):
        rpc_data = {key: copy.deepcopy(value) for key, value in expected.items() if key != "request"}
        rest_data = {
            key: value for key, value in actual.items()
            if key not in {"request", "rest_exchanges", "setup", "teardown"}
        }
        if index in exceptions:
            assert rpc_data["result"]["due_date"] == "2026-12-10"
            assert rpc_data["result"]["duration"] == 1920
            assert rest_data["result"]["due_date"] == "2026-12-07"
            assert rest_data["result"]["duration"] == 120
            rpc_data["result"].update(due_date="2026-12-07", duration=120)
        assert rest_data == rpc_data, index


def test_paired_task_splits_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare split updates, including precise scheduling and CRUD-prefix differences."""
    rpc, rest = snapshot["task_split_mutations"], rest_snapshot["task_split_mutations"]
    assert len(rpc) == len(rest) == 89
    split = [
        {"start": "2026-12-07", "end": "2026-12-08"},
        {"start": "2026-12-10", "end": "2026-12-11"},
    ]
    differences = {
        3: {"start_date": ("2026-12-07", "2026-12-01"), "due_date": ("2026-12-11", "2026-12-01"),
            "duration": (1920, 1), "splits": (split, None), "split_durations": ([2, 1, 2], None)},
        4: {"start_date": ("2026-12-07", "2026-12-11"), "duration": (1920, 0),
            "milestone": (False, True), "splits": (split, None)},
        5: {"start_date": ("2026-12-07", "2026-12-19"), "due_date": ("2026-12-11", "2026-12-19"),
            "duration": (1920, 0), "milestone": (False, True), "splits": (split, None)},
        7: {"start_date": (None, "2026-12-07"), "due_date": (None, "2026-12-08"), "duration": (None, 960)},
        8: {"start_date": (None, "2026-12-07")},
        10: {"duration": (0, 480), "milestone": (True, False)},
        14: {"start_date": ("2026-12-07", "2026-12-11"), "duration": (1920, 0),
             "milestone": (False, True), "splits": (split, None)},
        25: {"start_date": ("2026-12-07", "2026-12-14"), "due_date": ("2026-12-10", "2026-12-14"),
             "duration": (1920, 0), "milestone": (False, True)},
        63: {"due_date": (None, "2026-12-07")},
        68: {"due_date": ("2026-12-18", "2026-12-15"), "duration": (1920, 480)},
        69: {"duration": (1920, None)},
        75: {"due_date": ("2026-12-18", "2026-12-10"), "duration": (4320, 1440),
             "splits": ([split[0], {"start": "2026-12-10", "end": "2026-12-18"}],
                        [split[0], {"start": "2026-12-10", "end": "2026-12-10"}]),
             "split_durations": ([2, 1, 7], [2, 1, 1])},
        76: {"duration": (4320, None)},
        77: {"due_date": ("2026-12-18", "2026-12-14"), "duration": (1920, 480),
             "splits": ([{"start": "2026-12-14", "end": "2026-12-15"},
                         {"start": "2026-12-17", "end": "2026-12-18"}], None),
             "split_durations": ([2, 1, 2], None)},
    }
    prefix_only = {31, 72, 78, 82, 85, 86, 87, 88}
    for index, (expected, actual) in enumerate(zip(rpc, rest)):
        rpc_data = {
            key: copy.deepcopy(value) for key, value in expected.items()
            if key not in {"request", "setup", "teardown"}
        }
        rest_data = {
            key: value for key, value in actual.items()
            if key not in {"request", "rest_exchanges", "setup", "teardown"}
        }
        seen = set()
        for field, (rpc_value, rest_value) in differences.get(index, {}).items():
            for name in ("update_result", "result"):
                left, right = rpc_data.get(name, {}), rest_data.get(name, {})
                if field in left and left[field] != right[field]:
                    assert left[field] == rpc_value and right[field] == rest_value, (index, name, field)
                    left[field] = copy.deepcopy(rest_value)
                    seen.add(field)
        assert seen == differences.get(index, {}).keys(), index
        if index in prefix_only:
            prefix = "API update() CRUD ERROR #5: "
            assert rpc_data["error"].startswith(prefix)
            assert rpc_data["error"][len(prefix):] == rest_data["error"]
            rpc_data["error"] = rest_data["error"]
        assert rpc_data == rest_data, index


def test_paired_workday_rules_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare rejected REST rule mutations and their captured Task states."""
    rpc, rest = snapshot["workday_rule_mutations"], rest_snapshot["workday_rule_mutations"]
    assert len(rpc) == len(rest) == 2
    for owner_index, (expected, actual) in enumerate(zip(rpc, rest)):
        assert expected["owner"] == actual["owner"] == ("user", "project")[owner_index]
        for stage in ("created", "deleted", "revived"):
            error = actual[stage]
            assert {key: value for key, value in error.items() if key != "state"} == {
                "outcome": "error", "type": "Fault", "message": "Action not allowed",
            }
            left, right = copy.deepcopy(expected[stage]), error["state"]
            assert len(left) == len(right) == 5
            rpc_due, rest_due = (
                ("2026-12-09", "2026-12-10") if stage == "deleted"
                else ("2026-12-10", "2026-12-09")
            )
            for task_index in ([1] if owner_index == 0 else [0, 1]):
                assert left[task_index]["due_date"] == rpc_due
                assert right[task_index]["due_date"] == rest_due
                left[task_index]["due_date"] = rest_due
            rpc_end, rest_end = (
                ("2026-12-15", "2026-12-17") if stage == "deleted"
                else ("2026-12-17", "2026-12-15")
            )
            assert left[4]["due_date"] == rpc_end and right[4]["due_date"] == rest_end
            left[4]["due_date"] = rest_end
            rpc_start = "2026-12-12" if stage == "deleted" else "2026-12-15"
            rest_start = (
                "2026-12-15" if stage == "deleted"
                else "2026-12-14" if owner_index == 0 and stage == "created"
                else "2026-12-12"
            )
            assert left[4]["splits"][1] == {"start": rpc_start, "end": rpc_end}
            assert right[4]["splits"][1] == {"start": rest_start, "end": rest_end}
            left[4]["splits"][1] = {"start": rest_start, "end": rest_end}
            assert left == right, (owner_index, stage)


def test_paired_work_schedule_matches_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare work schedules, recalculations, and transport-specific validation."""
    rpc, rest = snapshot["work_schedule_api"], rest_snapshot["work_schedule_api"]
    for key in ("rule_specs", "task_specs", "after_dur_off", "after_dur_on", "after_due_off"):
        assert rpc[key] == rest[key], key
    assert rest["recalculation_errors"] == {
        "after_dur_off": None, "after_dur_on": None, "after_due_off": None,
    }
    assert len(rpc["read_cases"]) == len(rest["read_cases"]) == 4
    for expected, actual in zip(rpc["read_cases"], rest["read_cases"]):
        assert {k: v for k, v in expected.items() if k != "request"} == {
            k: v for k, v in actual.items() if k not in {"request", "rest_exchanges", "setup", "teardown"}
        }
    assert len(rpc["update_payloads"]) == len(rest["update_payloads"]) == 3
    for index in (0, 2):
        assert rpc["update_payloads"][index] == rest["update_payloads"][index]
    assert rpc["update_payloads"][1] == {
        "date": "2026-12-08", "working": True, "description": None,
        "has_project": True, "has_user": False,
    }
    assert rest["update_payloads"][1] == {
        "outcome": "error", "type": "Fault", "message": "Request Parameters invalid.",
    }
    after = copy.deepcopy(rpc["after_updates_read"])
    assert after["project"]["2026-12-08"] == {
        "working": True, "description": None, "reason": "PROJECT_EXCEPTION",
    }
    after["project"]["2026-12-08"] = {
        "working": False, "description": "synthetic holiday", "reason": "PROJECT_EXCEPTION",
    }
    assert rest["after_updates_read"] == after
    errors = {
        "read_reversed": ("'end_date' must be greater", "Fault", "Request Parameters invalid."),
        "read_bad_format": ("invalid format for 'start_date'", "Fault", "HTTP 400"),
        "read_invalid_date": ("Uncaught exception! invalid date", "Fault", "HTTP 400"),
        "read_wrong_project_type": ("'project' entity type must be 'Project'", "RestUntranslatable",
                                    "Invalid Project schedule owner has no REST translation"),
        "read_missing_project_id": ("'id' missing for 'project'", "RestUntranslatable",
                                    "Invalid Project schedule owner has no REST translation"),
        "update_both_owners": ("'user' and 'project' can not be passed", "Fault", "Request Parameters invalid."),
        "update_bad_recalc": ("invalid value for 'recalculate_field'", "Fault", "Request Parameters invalid."),
        "update_bad_working": ("invalid type for 'working'", None, None),
        "update_missing_project": ("Invalid project: project [99999999] does not exist.", "Fault", None),
        "update_missing_user": ("Invalid field value, update failed", "Fault", None),
    }
    assert len(rpc["error_cases"]) == len(rest["error_cases"]) == len(errors)
    for expected, actual in zip(rpc["error_cases"], rest["error_cases"]):
        label = expected["label"]
        assert actual["label"] == label and actual["method"] == expected["method"]
        rpc_error, rest_type, rest_error = errors[label]
        assert rpc_error in expected["error"], label
        if label == "update_bad_working":
            assert actual["result"] == {
                "date": "2026-12-09", "working": True, "description": None,
                "project": {"id": "<Project#0>", "name": "synthetic ws api <uuid>", "type": "Project"},
                "user": None,
            }
        else:
            assert actual["type"] == rest_type
            assert actual["error"] == (rest_error if rest_error is not None else expected["error"])


def test_paired_web_url_attachments_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare URL writes while checking REST's extra Attachment identity."""
    rpc, rest = snapshot["web_url_attachments"], rest_snapshot["web_url_attachments"]
    assert len(rpc) == len(rest) == 6
    ids = []
    for index, (expected, actual) in enumerate(zip(rpc, rest)):
        rpc_data = {key: copy.deepcopy(value) for key, value in expected.items() if key != "request"}
        rest_data = {
            key: copy.deepcopy(value) for key, value in actual.items()
            if key not in {"request", "rest_exchanges", "setup", "teardown"}
        }
        if index < 5:
            result = rest_data["result"]
            assert result.pop("type") == "Attachment", index
            identifier = result.pop("id")
            assert isinstance(identifier, int) and identifier > 0, index
            ids.append(identifier)
        assert rest_data == rpc_data, index
    assert ids[0] == ids[1] and ids[2] == ids[3]
    assert len({ids[0], ids[2], ids[4]}) == 3


def test_paired_task_creates_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare Task creation while preserving observed field-order effects."""
    rpc, rest = snapshot["task_create_mutations"], rest_snapshot["task_create_mutations"]
    assert len(rpc) == len(rest) == 5
    expected_results = {
        1: {
            "start_date": "2026-12-01", "due_date": "2026-12-01", "duration": 1,
            "milestone": False, "splits": None, "split_durations": None,
        },
        2: {
            "start_date": "2026-12-11", "due_date": "2026-12-11", "duration": 0,
            "milestone": True, "splits": None, "split_durations": [2, 1, 2],
        },
        3: {
            "start_date": "2026-12-07", "due_date": "2026-12-07", "duration": 480,
            "milestone": False, "splits": None, "split_durations": None,
        },
    }
    for index, (expected, actual) in enumerate(zip(rpc, rest)):
        rpc_data = {key: copy.deepcopy(value) for key, value in expected.items() if key != "request"}
        rest_data = {
            key: value for key, value in actual.items()
            if key not in {"request", "rest_exchanges", "setup", "teardown"}
        }
        if index in expected_results:
            assert rest_data["result"] == expected_results[index]
            assert rpc_data["result"] != rest_data["result"]
            rpc_data["result"] = expected_results[index]
        assert rest_data == rpc_data, index


def test_paired_seeded_mutations_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare seeded mutations with explicit transport and identity differences."""
    traces = []
    nonces = []
    for fixture in (snapshot, rest_snapshot):
        trace = CaptureRequestTrace([], rest=True)
        trace.remember_seed_entities(fixture["seed"])
        traces.append(trace)
        nonce = re.search(r"[0-9a-f]{12}$", fixture["seed"]["project_code"])
        assert nonce is not None
        nonces.append(nonce.group())

    def normalize(value, trace, nonce):
        """Replace only seed identities and the capture's synthetic nonce."""
        value = trace.normalize(value)
        if isinstance(value, str):
            return value.replace(nonce, "<seed_nonce>")
        if isinstance(value, list):
            return [normalize(item, trace, nonce) for item in value]
        if isinstance(value, dict):
            return {key: normalize(item, trace, nonce) for key, item in value.items()}
        return value

    rpc = {case["label"]: case for case in snapshot["mutations"]}
    rest = {case["label"]: case for case in rest_snapshot["mutations"]}
    assert rpc.keys() == rest.keys()
    modes = {"shots_set_46", "shots_add_47", "shots_remove_48", "shots_set_49"}
    urls = {"url_default_name", "url_named", "url_ignored_link_type", "url_empty_metadata"}
    url_ids = {}
    for label, expected in rpc.items():
        actual = rest[label]
        if label in modes:
            assert expected["outcome"] == "result" and actual["outcome"] == "error", label
            assert actual["error"]["type"] == "RestUntranslatable", label
            continue
        if label == "datetime_calendar_overflow":
            assert expected["outcome"] == "result" and actual["outcome"] == "error"
            assert actual["error"]["message"].startswith("Invalid date time format:")
            continue
        assert actual["outcome"] == expected["outcome"], label
        if expected["outcome"] == "error":
            assert actual["error"]["type"] == expected["error"]["type"], label
            rpc_message = expected["error"]["message"]
            rest_message = actual["error"]["message"]
            if label in {"delete_missing", "revive_missing"}:
                assert rpc_message.endswith("Entity of type [Asset] with id=-1 does not exist."), label
                assert rest_message == "HTTP 302", label
            elif label in {"create_invalid_number", "invalid_number_type"}:
                assert "expected [Integer, NilClass]" in rpc_message, label
                assert rest_message == "Invalid data for 'number' data type", label
            elif label == "invalid_datetime_format":
                assert rpc_message.endswith("(UTC Offset)"), label
                assert rest_message == rpc_message.replace("(UTC) or ", "(UTC), ") + (
                    " or any ISO8601 compatible string."
                ), label
            elif label == "missing_project":
                assert rpc_message.startswith("API create() missing 'project' attribute:\n")
                assert rest_message == "API create() missing 'project' attribute: {\"code\" => \"missing project\"}"
            elif label == "create_unknown_field":
                assert rest_message == rpc_message.split(":\n", 1)[0] + ".", label
            else:
                if label in {"batch_failure", "batch_create_failure"}:
                    prefix = "API batch() request with index 1 failed.  All requests rolled back.\n"
                    assert rpc_message.startswith(prefix), label
                    rpc_message = rpc_message.removeprefix(prefix)
                if " CRUD ERROR #" in rpc_message:
                    rest_expected, count = re.subn(
                        r"^API (?:create|update)\(\) CRUD ERROR #\d+: ", "", rpc_message,
                    )
                    assert count == 1, label
                else:
                    rest_expected = rpc_message.replace(":\n", ": ", 1).replace(
                        '"\nCorrect format', '" Correct format', 1,
                    )
                    if "sg_fake_sg_checkbox expected " in rest_expected:
                        rest_expected = rest_expected.replace(
                            "[FalseClass, TrueClass]", "[String, FalseClass, TrueClass]",
                        )
                    if label in {"invalid_multi_null", "invalid_multi_integer"}:
                        rest_expected = rest_expected.replace("[Array]", "[Array, Hash]")
                    if label in {"invalid_float_integer", "invalid_currency_integer"}:
                        rest_expected = rest_expected.replace(
                            "[BigDecimal, Float, NilClass]", "[String, BigDecimal, Float, NilClass]",
                        )
                assert rest_message == rest_expected, label
            continue
        assert expected["outcome"] == "result", label
        rpc_result = copy.deepcopy(expected["result"])
        rest_result = copy.deepcopy(actual["result"])
        if label == "datetime_offset":
            assert rpc_result["sg_fake_sg_date_time"] == "2026-02-01 02:00:45 UTC"
            assert rest_result["sg_fake_sg_date_time"].isoformat() == "2026-02-01T02:00:45"
            rpc_result["sg_fake_sg_date_time"] = rest_result["sg_fake_sg_date_time"]
        if label == "create":
            assert rpc_result["sg_fake_sg_checkbox"] is False
            assert rest_result["sg_fake_sg_checkbox"] is None
            rpc_result["sg_fake_sg_checkbox"] = None
        if label in urls:
            link = rest_result["sg_creative_brief"]
            assert link.pop("type") == "Attachment", label
            url_ids[label] = link.pop("id")
            assert isinstance(url_ids[label], int) and url_ids[label] > 0, label
        assert normalize(rpc_result, traces[0], nonces[0]) == normalize(rest_result, traces[1], nonces[1]), label
    assert url_ids["url_named"] == url_ids["url_ignored_link_type"]


def test_paired_mutation_defaults_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare create defaults after normalizing independently seeded project IDs."""
    traces = []
    for fixture in (snapshot, rest_snapshot):
        trace = CaptureRequestTrace([], rest=True)
        trace.remember_seed_entities(fixture["seed"])
        traces.append(trace)
    rpc, rest = snapshot["mutation_defaults"], rest_snapshot["mutation_defaults"]
    assert len(rpc) == len(rest) == 6
    missing_false = [
        {"archived", "is_template"},
        {"sg_keep", "sg_fake_sg_checkbox"},
        {"sg_fake_sg_checkbox"},
        set(),
        {"flagged"},
        {"client_note"},
    ]
    for index, (expected, actual, missing) in enumerate(zip(rpc, rest, missing_false)):
        assert actual["entity_type"] == expected["entity_type"], index
        assert traces[1].normalize(actual["data"]) == traces[0].normalize(expected["data"]), index
        assert actual["fields"] == expected["fields"], index
        values = copy.deepcopy(expected["values"])
        for field in missing:
            assert values[field] is False and actual["values"][field] is None, (index, field)
            values[field] = None
        assert actual["values"] == values, index


def test_paired_thumbnails_match(rest_snapshot, snapshot) -> None:
    """Compare every captured thumbnail mutation observation across transports."""
    assert rest_snapshot["thumbnail_mutations"] == snapshot["thumbnail_mutations"]


def test_paired_relationship_mutations_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare relationship observations and verify transport-specific faults."""
    expected = copy.deepcopy(snapshot["relationship_mutations"])
    actual = rest_snapshot["relationship_mutations"]
    metadata = rest_snapshot["_rest_exchange_metadata"]["relationship_mutations"]
    assert expected.keys() == actual.keys()
    for key in ("invalid_action_type", "batch_create_failure"):
        assert expected[key] is True and actual[key] is False, key
        response = metadata[key][0]["response"]
        assert response["status"] == 400
        title = response["body"]["errors"][0]["title"]
        if key == "invalid_action_type":
            assert title.startswith("Update failed for [ActionMenuItem.entity_type]: 'NotAnEntity'"), key
        else:
            assert title.startswith("Update failed for [Asset.sg_fake_sg_list]:"), key
        expected[key] = False
    for key in ("tracking_error", "duplicate_connection_error", "duplicate_revive_error"):
        expected[key], count = re.subn(r"^API \w+\(\) CRUD ERROR #\d+: ", "", expected[key])
        assert count == 1, key
    colors = []
    for error in expected["task_color_errors"]:
        text, count = re.subn(r"^API \w+\(\) CRUD ERROR #\d+: ", "", error)
        assert count == 1
        colors.append(text)
    expected["task_color_errors"] = colors
    assert len(expected["saved_filters"]) == len(actual["saved_filters"]) == 4
    assert all(
        result == {"outcome": "error", "type": "Fault", "message": "Action not allowed"}
        for result in actual["saved_filters"]
    )
    expected["saved_filters"] = copy.deepcopy(actual["saved_filters"])
    assert "SavedFilter.filters expected" in expected["saved_filter_error"]
    expected["saved_filter_error"] = "Action not allowed"
    assert actual == expected


def test_paired_uploaded_attachments_match_with_documented_exception(rest_snapshot, snapshot) -> None:
    """Compare upload observations and the captured content-type difference."""
    expected = copy.deepcopy(snapshot["uploaded_attachment"])
    actual = rest_snapshot["uploaded_attachment"]
    assert expected["content_type"] == "text/plain"
    assert actual["content_type"] == "application/octet-stream"
    expected["content_type"] = "application/octet-stream"
    assert actual == expected


def test_paired_booking_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare Booking validation, stored state, and transport-specific echoes."""
    rpc = {case["label"]: case for case in snapshot["booking_mutations"]}
    rest = {case["label"]: case for case in rest_snapshot["booking_mutations"]}
    assert rpc.keys() == rest.keys()
    crud_errors = {"missing_start", "missing_end", "reversed_dates", "clear_start", "clear_end"}
    for label, expected in rpc.items():
        actual = rest[label]
        result = {key: copy.deepcopy(value) for key, value in expected.items() if key not in {"label", "request"}}
        observed = {
            key: value for key, value in actual.items()
            if key not in {"label", "request", "rest_exchanges", "setup", "teardown"}
        }
        if label in crud_errors:
            result["error"], count = re.subn(r"^API (create|update)\(\) CRUD ERROR #[56]: ", "", result["error"])
            assert count == 1, label
        elif label == "equal_dates":
            assert result["values"]["vacation"] is False and observed["values"]["vacation"] is None
            result["values"]["vacation"] = None
        elif label in {"reversed_start_first", "reversed_end_first"}:
            assert result["response"] != observed["response"], label
            assert observed["response"] == {
                key: observed["values"][key] for key in result["response"]
            }, label
            result["response"] = observed["response"]
        assert observed == result, label


def test_paired_activity_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare activity captures and classify REST-only validation and envelopes."""
    rpc = {case["label"]: case for case in snapshot["activity_queries"]}
    rest = {case["label"]: case for case in rest_snapshot["activity_queries"]}
    assert rpc.keys() == rest.keys()
    untranslatable = {
        "ula/fault_missing", "ula/fault_string", "ula/fault_float", "ula/fault_null", "ula/fault_bool",
        "ula/fault_user_string", "ula/fault_user_null", "ula/fault_extra_key", "ula/fault_list", "ula/no_params",
        "thread/null_type_fields", "thread/extra_key", "thread/fault_missing", "thread/fault_string",
        "thread/fault_float", "thread/fault_null", "thread/fault_fields_list", "thread/fault_fields_string",
        "thread/fault_fields_number", "thread/fault_list", "thread/no_params",
        "stream/entity_fields_list", "stream/string_id", "stream/extra_key", "stream/fault_no_id",
        "stream/fault_float_id", "stream/fault_null_type", "stream/fault_fields_string",
        "stream/fault_missing_id", "stream/fault_missing_type", "stream/fault_no_params", "stream/fault_list",
    }
    invalid = {
        "ula/fault_zero", "thread/unknown_types", "thread/fault_zero", "stream/limit_0", "stream/limit_float",
        "stream/fault_both_bounds", "stream/fault_negative_limit", "stream/fault_max_string",
        "stream/fault_min_string", "stream/fault_min_negative",
    }
    other_faults = {
        "ula/fault_unknown": "Api::Errors::CrudError",
        "thread/retired": "Not Found",
        "thread/fault_unknown": "Not Found",
        "thread/fault_negative": "HTTP 302",
        "stream/fault_bad_type": "Not Found",
        "stream/fault_unknown_record": "HTTP 500",
    }
    no_result = {"ula/raw", "ula/other_user", "ula/sudo_default", "ula/retired_project", "ula/unknown_user"}
    assert untranslatable | invalid | other_faults.keys() | no_result <= rpc.keys()
    for label, expected in rpc.items():
        actual = rest[label]
        assert expected["outcome"] == "result", label
        if label in untranslatable | invalid | other_faults.keys():
            assert actual["outcome"] == "error", label
            if label in untranslatable:
                assert actual["fault_type"] == "RestUntranslatable", label
            elif label in invalid:
                assert actual["message"] == "Request Parameters invalid.", label
            else:
                assert actual["message"] == other_faults[label], label
            continue
        assert actual["outcome"] == "result", label
        result = copy.deepcopy(expected["result"])
        if label in no_result:
            assert result == {"results": True} and actual["result"] is None, label
        elif label == "ula/sudo_view":
            assert result is True and actual["result"] is False
        elif label == "stream/fault_lower_type":
            assert result["exception"] is True and result["message"] == "Invalid parameter: type"
            assert actual["result"] == rest["stream/only_type_id"]["result"]
        else:
            if label == "thread/entity_fields":
                assert result[6]["this_file"]["content_type"] == "text/plain"
                result[6]["this_file"]["content_type"] = "application/octet-stream"
            assert actual["result"] == result, label


def test_paired_page_exports_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare export data and explicit HTTP faults against the RPC captures."""
    rpc = {case["label"]: case for case in snapshot["export_page_queries"]}
    rest = {case["label"]: case for case in rest_snapshot["export_page_queries"]}
    assert rpc.keys() == rest.keys()
    untranslatable = {
        "fault/missing_format", "fault/missing_page", "fault/string_page", "fault/float_page",
        "fault/null_page", "fault/disabled_no_params", "fault/list_params",
    }
    assert untranslatable <= rpc.keys()
    for label, expected in rpc.items():
        actual = rest[label]
        assert expected["outcome"] == "result", label
        if actual["outcome"] == "result":
            result = copy.deepcopy(expected["result"])
            if label == "csv/tasks":
                dates = '"2026-03-02","2026-03-02"'
                assert result["results"].count(dates) == 1
                result["results"] = result["results"].replace(dates, '"2026-03-10","2026-03-10"')
            assert actual["result"] == result, label
        else:
            assert actual["outcome"] == "error", label
            assert expected["result"]["exception"] is True, label
            if label in untranslatable:
                assert actual["fault_type"] == "RestUntranslatable", label
            elif label == "csv/dotted_multi_entity":
                assert actual["message"] == "HTTP 500"
                assert "display_column" in expected["result"]["message"]
            elif label == "fault/zero_page":
                assert "invalid 'page_id'" in expected["result"]["message"]
                assert "retired Page" in actual["message"]
            else:
                assert actual["message"] == expected["result"]["message"], label


def test_paired_navigation_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare navigation data and explicitly classify REST validation faults."""
    rpc = {case["label"]: case for case in snapshot["navigation_queries"]}
    rest = {case["label"]: case for case in rest_snapshot["navigation_queries"]}
    assert rpc.keys() == rest.keys()
    invalid = {
        "expand/root_empty_string", "expand/seed_extra_part", "expand/seed_type_only", "expand/seed_hash",
        "expand/entity_fields", "expand/entity_fields_group", "expand/entity_fields_project",
        "expand/entity_fields_list", "expand/null_path", "expand/no_path", "search/empty_string",
        "search/unknown_criteria", "search/no_criteria", "search/both_criteria",
    }
    no_body = {"expand/no_params"}
    assert invalid | no_body <= rpc.keys()
    for label, expected in rpc.items():
        actual = rest[label]
        assert expected["outcome"] == "result", label
        if actual["outcome"] == "result":
            assert label not in invalid | no_body, label
            assert actual["result"] == expected["result"], label
        else:
            assert actual["outcome"] == "error", label
            if label in invalid:
                assert actual["message"] == "Request Parameters invalid.", label
            elif label in no_body:
                assert actual["message"] == "No data in request body.", label
            else:
                result = expected["result"]
                assert isinstance(result, dict), label
                assert result.get("exception") is True or result.get("status") == "failed", label
                assert actual["message"] == result.get("message", result.get("description")), label


def test_paired_text_search_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare text searches, including REST's shorter minimum query length."""
    rpc = {case["label"]: case for case in snapshot["text_search_queries"]}
    rest = {case["label"]: case for case in rest_snapshot["text_search_queries"]}
    assert rpc.keys() == rest.keys()
    scoped = {"ts/proj1_only", "ts/proj2_only", "ts/proj_arch_explicit"}
    for label, expected in rpc.items():
        actual = rest[label]
        if label in scoped | {"ts/fault_missing_text"}:
            assert actual["outcome"] == "error" and actual["fault_type"] == "RestUntranslatable", label
            assert expected["outcome"] == ("error" if label == "ts/fault_missing_text" else "result"), label
        elif label == "ts/fault_short_two":
            assert expected["outcome"] == "error" and "too short" in expected["message"]
            assert actual["outcome"] == "result"
            assert actual["result"] == {
                "terms": ["ab"],
                "matches": [{
                    "id": "<Shot#17>", "type": "Shot", "status": "wtg", "name": "ab",
                    "links": ["", ""], "project_id": "<Project#0>", "image": None,
                }],
            }
        else:
            assert actual["outcome"] == expected["outcome"], label
            if expected["outcome"] == "result":
                assert actual["result"] == expected["result"], label
            else:
                assert expected["outcome"] == "error", label
                assert actual.get("fault_type") != "RestUntranslatable", label
                assert label in {"ts/fault_short_empty", "ts/fault_unknown_entity"}, label
                assert actual["message"] == "Request Parameters invalid.", label


def test_paired_task_dependencies_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare dependency captures without hiding REST's write-order effects."""
    rpc = {case["label"]: case for case in snapshot["task_dependency_mutations"]}
    rest = {case["label"]: case for case in rest_snapshot["task_dependency_mutations"]}
    assert rpc.keys() == rest.keys()
    link_fields = {"many_set_first", "many_set_both"}
    ordered_fields = {"order_pinned_start", "order_dates", "order_milestone", "order_splits", "order_split_content",
                      "assign_placement_pin", "pinned_calendar_pin"}
    state_fields = {"pin_earlier_unpin_state", "pin_again_state", "pin_upstream_later_state", "pin_upstream_earlier_state"}
    for label, expected in rpc.items():
        actual = rest[label]
        assert actual["outcome"] == expected["outcome"], label
        if expected["outcome"] == "error":
            assert (actual.get("fault_type") == "RestUntranslatable") == (label == "loop_add_mode"), label
            if label == "loop_add_mode":
                assert actual["message"] == "REST update does not expose multi_entity_update_modes"
            else:
                rpc_message = expected["message"]
                if label == "loop_batch":
                    prefix = "API batch() request with index 0 failed.  All requests rolled back.\n"
                    assert rpc_message.startswith(prefix)
                    rpc_message = rpc_message.removeprefix(prefix)
                stripped, count = re.subn(r"^API (?:create|update|revive)\(\) CRUD ERROR #\d+: ", "", rpc_message)
                assert count == 1, label
                assert actual["message"] == stripped, label
            continue
        assert expected["outcome"] == "result", label
        result = copy.deepcopy(expected["result"])
        if label in link_fields:
            for name, value in result:
                if name == "upstream_tasks":
                    for task in value:
                        task["template_task_id"] = None
        elif label in ordered_fields:
            assert result != actual["result"], label
            assert dict(result) == dict(actual["result"]), label
            continue
        elif label == "order_duration":
            assert dict(result) == {
                "type": "Task", "start_date": "2026-12-03", "due_date": "2026-12-20", "duration": 5760,
            }
            assert dict(actual["result"]) == {
                "type": "Task", "start_date": "2026-12-03", "due_date": "2026-12-04", "duration": 960,
            }
            continue
        elif label == "pin_earlier_unpin":
            assert dict(result) == {"type": "Task", "pinned": False, "start_date": "2026-12-01"}
            assert dict(actual["result"]) == {"type": "Task", "pinned": False, "start_date": "2026-12-09"}
            continue
        elif label in state_fields:
            downstream = result[1]
            assert downstream["start_date"] == "2026-12-01" and downstream["due_date"] == "2026-12-02"
            downstream["start_date"], downstream["due_date"] = "2026-12-09", "2026-12-10"
            if label == "pin_earlier_unpin_state":
                assert downstream["pinned"] is True and downstream["dependency_violation"] is True
                downstream["pinned"] = downstream["dependency_violation"] = False
            elif label in {"pin_again_state", "pin_upstream_earlier_state"}:
                assert downstream["dependency_violation"] is True
                downstream["dependency_violation"] = False
        assert actual["result"] == result, label


def test_paired_entity_mutations_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare entity mutations and check the observed REST-specific outcomes."""
    rpc = {case["label"]: case for case in snapshot["entity_mutations"]}
    rest = {case["label"]: case for case in rest_snapshot["entity_mutations"]}
    assert rpc.keys() == rest.keys()
    smart_cut = {
        "smart_cut_2": {"cut_in": (997, 980)},
        "smart_cut_5": {"tail_out": (1366, 1385)},
        "smart_cut_7": {"cut_out": (477, 0)},
        "smart_cut_8": {"smart_cut_duration": (0, 995)},
        "smart_cut_11": {"smart_tail_out": (1, 804)},
        "smart_cut_13": {"tail_in": (973, 2008), "smart_tail_out": (990, 2025)},
        "smart_cut_19": {"tail_out": (None, 2183), "smart_tail_out": (1, 2183)},
    }
    disallowed = {"saved_filter", "saved_filter_delete", "saved_filter_revive"}
    for label, expected in rpc.items():
        actual = rest[label]
        if label in disallowed | {"publish_draft_to_draft"}:
            assert expected["outcome"] == "result" and actual["outcome"] == "error", label
            if label in disallowed:
                assert actual["message"] == "Action not allowed", label
            else:
                assert actual["fault_type"] == "RestUntranslatable"
            continue
        assert actual["outcome"] == expected["outcome"], label
        if expected["outcome"] == "error":
            assert actual.get("fault_type") != "RestUntranslatable", label
            rpc_message = expected["message"]
            if label in {"saved_filter_blank", "saved_filter_delete_again", "saved_filter_update_retired"}:
                assert rpc_message.startswith("API ")
                assert actual["message"] == "Action not allowed"
            elif label == "favorite_none":
                assert rpc_message == (
                    "API update() Project.current_user_favorite expected [FalseClass, TrueClass] "
                    "data type(s) but got NilClass:\nnil"
                )
                assert actual["message"] == (
                    "API update() Project.current_user_favorite expected [String, FalseClass, TrueClass] "
                    "data type(s) but got NilClass: nil"
                )
            else:
                rest_message, count = re.subn(r"^API \w+\(\) CRUD ERROR #\d+: ", "", rpc_message)
                assert count == 1 and actual["message"] == rest_message, label
            continue
        assert expected["outcome"] == "result", label
        result = copy.deepcopy(expected["result"])
        if label in smart_cut:
            for field, (rpc_value, rest_value) in smart_cut[label].items():
                assert result[field] == rpc_value and actual["result"][field] == rest_value, (label, field)
                result[field] = rest_value
        elif label in {"attachment_display_echo", "attachment_empty_echo"}:
            result["cached_display_name"] = result["cached_display_name"]["wrapped_string"]
        elif label == "booking_display":
            assert result["vacation"] is False and actual["result"]["vacation"] is None
            result["vacation"] = None
        assert actual["result"] == result, label


def test_paired_field_types_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare field-type captures, including REST-only validation and ID shifts."""
    rpc = {case["label"]: case for case in snapshot["field_type_mutations"]}
    rest = {case["label"]: case for case in rest_snapshot["field_type_mutations"]}
    assert rpc.keys() == rest.keys()
    rest_faults = {
        "footage_filter_6", "footage_filter_7", "jsonb_create_4", "jsonb_create_5",
    }
    shifted_ids = {
        "jsonb_create_6": ("<Note#7>", "<Note#5>"),
        "jsonb_create_7": ("<Note#8>", "<Note#6>"),
        "jsonb_create_8": ("<Note#9>", "<Note#7>"),
    }
    # REST words these URL template faults differently, and its summarize
    # skips the field instead of refusing it.
    rest_messages = {
        "url_template_batch": "Invalid field: field [Asset.sg_fake_sg_url_template] is read-only.",
        "url_template_grouping": "Grouping is not allowed for field Asset.sg_fake_sg_url_template.",
    }
    for label, expected in rpc.items():
        actual = rest[label]
        if label in rest_messages:
            assert expected["outcome"] == actual["outcome"] == "error", label
            assert actual["message"] == rest_messages[label], label
            continue
        if label == "url_template_summarize":
            assert expected["outcome"] == "error" and actual["outcome"] == "result", label
            assert actual["result"] == {"summaries": {}, "groups": []}, label
            continue
        if label.startswith("url_template") and actual["outcome"] == "result":
            # shotgun_api3 turns the escaped "&lt;" in returned strings back into "<".
            actual = copy.deepcopy(actual)
            for record in actual["result"] if isinstance(actual["result"], list) else [actual["result"]]:
                for key, value in record.items():
                    if isinstance(value, str):
                        record[key] = value.replace("&lt;", "<")
        if label in rest_faults:
            assert expected["outcome"] == "result" and actual["outcome"] == "error", label
            if label.startswith("footage"):
                assert "numeric value" in actual["message"], label
            else:
                assert "Note.meta expected" in actual["message"] and "got String" in actual["message"], label
            continue
        assert actual["outcome"] == expected["outcome"], label
        if expected["outcome"] == "error":
            assert actual.get("fault_type") != "RestUntranslatable", label
            rpc_message = expected["message"]
            if label == "password_batch":
                prefix = "API batch() request with index 0 failed.  All requests rolled back.\n"
                assert rpc_message.startswith(prefix)
                rpc_message = rpc_message.removeprefix(prefix)
            if " CRUD ERROR #" in rpc_message:
                rest_message, count = re.subn(r"^API (?:create|update)\(\) CRUD ERROR #\d+: ", "", rpc_message)
                assert count == 1, label
            elif " data type(s) but got " in rpc_message:
                rest_message = rpc_message.replace(":\n", ": ", 1)
                if label in {"jsonb_create_10", "jsonb_create_11", "jsonb_create_12"}:
                    assert ",\n String,\n NilClass]" in rest_message
                    rest_message = rest_message.replace(",\n String,\n NilClass]", ",\n NilClass]")
            elif " color value:\n" in rpc_message:
                rest_message = rpc_message.replace(" color value:\n", " color value: ", 1)
                rest_message = rest_message.replace("\nCorrect format", " Correct format", 1)
            else:
                prefix, separator, _ = rpc_message.partition(":\n")
                assert separator, label
                rest_message = prefix if " doesn't support " in prefix else prefix + "."
            assert actual["message"] == rest_message, label
            continue
        assert expected["outcome"] == "result", label
        result = copy.deepcopy(expected["result"])
        if label in shifted_ids:
            rpc_id, rest_id = shifted_ids[label]
            assert result["id"] == rpc_id and actual["result"]["id"] == rest_id, label
            result["id"] = rest_id
        assert actual["result"] == result, label


def test_paired_note_mutations_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare Note mutations while checking known ordering and value differences."""
    rpc = {case["label"]: case for case in snapshot["note_mutations"]}
    rest = {case["label"]: case for case in rest_snapshot["note_mutations"]}
    assert rpc.keys() == rest.keys()
    display_names = {"update_display_name", "update_reply_display"}
    for label, expected in rpc.items():
        actual = rest[label]
        if label == "update_links_remove":
            assert expected["outcome"] == "result"
            assert actual["outcome"] == "error" and actual["fault_type"] == "RestUntranslatable"
            continue
        assert actual["outcome"] == expected["outcome"], label
        if expected["outcome"] == "error":
            rpc_message = expected["message"]
            if label in {"delete_string_id", "string_record_id"}:
                assert actual["fault_type"] == "RestUntranslatable"
                assert actual["message"] == "REST paths cannot preserve the type of a non-integer entity ID"
            elif label in {"mode_invalid", "mode_on_text"}:
                assert actual["fault_type"] == "RestUntranslatable"
                assert actual["message"] == "REST update does not expose multi_entity_update_modes"
            elif label in {"batch_empty_update", "batch_failure"}:
                assert rpc_message.startswith("API batch() request with index ")
                assert actual["message"] == "Request Parameters invalid."
                source = actual["rest_exchanges"][-1]["response"]["body"]["errors"][0]["source"]
                assert source == (
                    {"data": ["data hash containing field/value pairs is required for the given request"]}
                    if label == "batch_empty_update" else {"entity": ["entity is not valid"]}
                )
            elif label in {"missing_record", "unknown_type"}:
                assert actual["message"] == "Not Found"
                assert rpc_message.startswith(
                    "API update() CRUD ERROR #3:" if label == "missing_record"
                    else "API create() invalid/missing string entity 'type':"
                )
            elif label == "missing_project":
                assert rpc_message.startswith("API create() missing 'project' attribute:\n")
                assert actual["message"] == "API create() missing 'project' attribute: {\"subject\" => \"no project\"}"
            elif label == "user_unknown_type":
                assert rpc_message.startswith("API update() invalid/missing entity hash string 'type':\n")
                assert actual["message"].startswith(
                    "API update() invalid/missing entity hash string 'type': {\"type\" => \"Nope\", \"id\" => <id>} Valid entity types: ["
                )
                assert '"Shot"' in actual["message"]
            elif " CRUD ERROR #" in rpc_message:
                rest_message, count = re.subn(r"^API update\(\) CRUD ERROR #\d+: ", "", rpc_message)
                assert count == 1 and actual["message"] == rest_message, label
            elif label in {"unknown_field", "updated_by_on_update"}:
                prefix, separator, _ = rpc_message.partition(":\n")
                assert separator and actual["message"] == prefix + ".", label
            else:
                assert actual["message"] == rpc_message.replace(":\n", ": ", 1), label
            continue
        assert expected["outcome"] == "result", label
        result = copy.deepcopy(expected["result"])
        if label == "create_key_order":
            assert result == ["id", "sg_status_list", "subject", "content", "project", "type"]
            assert actual["result"] == ["type", "id", "sg_status_list", "content", "project", "subject"]
            continue
        if label in display_names:
            result["cached_display_name"] = result["cached_display_name"]["wrapped_string"]
        assert actual["result"] == result, label


def test_paired_page_settings_match_with_documented_exceptions(rest_snapshot, snapshot) -> None:
    """Compare Page settings while checking REST's create and JSON value shapes."""
    rpc = {case["label"]: case for case in snapshot["page_settings_queries"]}
    rest = {case["label"]: case for case in rest_snapshot["page_settings_queries"]}
    assert rpc.keys() == rest.keys()
    page_creates = {
        "page/create_global": {"shared", "admin", "system_owned"},
        "page/create_project": {"admin", "system_owned"},
        "page/create_named_global": {"shared", "admin", "system_owned"},
        "page/create_null_name": {"shared", "admin", "system_owned"},
    }
    json_updates = {"settings/update_document", "settings/update_string", "settings/update_blank", "settings/batch"}
    differences = set()
    for label, expected in rpc.items():
        actual = rest[label]
        assert actual["outcome"] == expected["outcome"], label
        if expected["outcome"] == "error":
            assert actual.get("fault_type") != "RestUntranslatable", label
            rpc_message = expected["message"]
            if " CRUD ERROR #" in rpc_message:
                rest_message, count = re.subn(r"^API (?:create|update)\(\) CRUD ERROR #\d+: ", "", rpc_message)
                assert count == 1, label
            elif " data type(s) but got " in rpc_message:
                rest_message = rpc_message.replace(":\n", ": ", 1)
            else:
                prefix, separator, _ = rpc_message.partition(":\n")
                assert separator and (" is read only" in prefix or " is editable on create only" in prefix), label
                rest_message = prefix + "."
            assert actual["message"] == rest_message, label
            continue
        assert expected["outcome"] == "result", label
        result = copy.deepcopy(expected["result"])
        if label in page_creates:
            for field in page_creates[label]:
                assert result[field] is False and actual["result"][field] is None, (label, field)
                result[field] = None
            differences.add(label)
        if label in json_updates:
            updated = result[0] if label == "settings/batch" else result
            updated["settings_json"] = json.loads(updated["settings_json"])
            differences.add(label)
        assert actual["result"] == result, label
    assert differences == page_creates.keys() | json_updates


def test_rest_snapshot_records_optional_expired_token(rest_snapshot) -> None:
    """Validate the expiry fault and opt-in replay dependency when captured."""
    cases = {case["label"]: case for case in rest_snapshot["rest_auth"]}
    if "bearer_expired" not in cases:
        assert "expired_token_grant" not in cases
        return
    grant = cases["expired_token_grant"]
    expired = cases["bearer_expired"]
    assert grant["bindings"]["response"]["access_token"] == "<expired_access_token>"
    assert expired["bindings"]["wait_for_expiry"] == grant["label"]
    response = expired["rest_exchanges"][0]["response"]
    assert response["status"] == 401
    assert response["body"]["errors"][0]["detail"] == "Token Expired"


def test_rest_auth_capture_covers_grants_and_faults(rest_snapshot) -> None:
    """Keep the observed authentication grants, claim shapes, and failure cases."""
    cases = {case["label"]: case for case in rest_snapshot["rest_auth"]}
    successes = {"password", "refresh", "refresh_rotation", "session_token", "sudo_valid"}
    faults = {
        "sudo_retired", "sudo_unknown", "missing_grant", "unknown_grant", "missing_username",
        "missing_password", "bad_password", "bad_script", "bad_session", "bad_refresh",
        "refresh_reuse", "invalid_scope",
        "bearer_missing", "bearer_invalid", "bearer_basic", "bearer_lowercase", "bearer_extra", "bearer_valid",
    }
    assert successes | faults <= cases.keys()
    for label in successes:
        case = cases[label]
        assert case["rest_exchanges"][0]["response"]["status"] == 200
        assert case["access_claims"]["shape"]["user"] == {"id": "int", "type": "str"}
        assert case["refresh_claims"]["claims"].startswith("<claims:")
    assert cases["refresh"]["refresh_changed"] and cases["refresh"]["access_changed"]
    reuse = cases["refresh_reuse"]["rest_exchanges"][0]["response"]
    assert reuse["status"] == 401
    assert reuse["body"]["errors"][0]["detail"] == "Token invalid"
    scope = cases["invalid_scope"]["rest_exchanges"][0]["response"]
    assert scope["status"] == 400
    assert scope["body"]["errors"][0]["code"] == 103
    assert scope["body"]["errors"][0]["title"] == "Invalid or unsupported scope"
    assert scope["body"]["errors"][0]["source"] == {}
    for label in faults - {"bearer_lowercase", "bearer_valid"}:
        response = cases[label]["rest_exchanges"][0]["response"]
        assert response["status"] in {400, 401}
        assert response["body"]["errors"][0]["source"] == ({} if response["status"] == 400 else None)
    for label in ("bearer_lowercase", "bearer_valid"):
        assert cases[label]["rest_exchanges"][0]["response"]["status"] == 404
    if "script" in cases:
        assert cases["script"]["rest_exchanges"][0]["response"]["status"] == 200


def test_rest_protocol_capture_covers_routing_and_negotiation(rest_snapshot) -> None:
    """Keep the reference cases needed to replay protocol and validation boundaries."""
    cases = {case["label"]: case for case in rest_snapshot["rest_protocol"]}
    expected_statuses = {
        200: {
            "version_1", "version_1_1", "trailing_slash", "head", "options",
            "accept_html", "accept_json", "accept_any", "default_order",
            "link_parameters", "link_wildcard", "page_size_1", "page_size_4999",
            "page_size_5000", "page_past_end",
        },
        302: {"version_2", "unknown_path", "unknown_method", "nonnumeric_id"},
        400: {"invalid_empty", "invalid_garbage", "invalid_array", "sort_empty",
              "page_size_0", "page_size_5001", "page_size_abc",
              "search_validation_before_content_type", "search_bad_json", "create_bad_json_before_auth"},
        401: {"auth_before_validation", "auth_before_content_type", "search_auth_before_bad_json"},
        404: {"version_2_json", "unknown_path_json", "unknown_method_json", "nonnumeric_id_json", "missing_id"},
        406: {"accept_api3_hash", "unknown_accept_api3_hash"},
        415: {
            "search_wrong_content_type", "summarize_wrong_content_type", "text_search_wrong_content_type",
            "search_text_content_type", "summarize_text_content_type", "text_search_text_content_type",
            "create_wrong_content_type", "update_wrong_content_type", "batch_wrong_content_type",
            "token_wrong_content_type", "search_api3_charset",
        },
    }
    assert set(cases) >= set().union(*expected_statuses.values())
    for status, labels in expected_statuses.items():
        for label in labels:
            assert cases[label]["rest_exchanges"][0]["response"]["status"] == status, label
    head = cases["head"]["rest_exchanges"][0]["response"]
    options = cases["options"]["rest_exchanges"][0]["response"]
    assert head["body"] == options["body"] == ""
    assert options["content-type"] is None
    assert cases["options"]["cors_headers"]["access-control-allow-origin"] == "https://example.invalid"
    link = cases["link_parameters"]["rest_exchanges"][0]["response"]["body"]["links"]["self"]
    assert "unknown" not in link and "fields=code%2Cdescription" in link
    assert "synthetic+rest+protocol+" in link


def test_rest_protocol_parser_and_media_precedence(rest_snapshot) -> None:
    """Keep distinct JSON middleware, authentication, and media-validation order."""
    cases = {case["label"]: case["rest_exchanges"][0]["response"] for case in rest_snapshot["rest_protocol"]}
    missing = cases["search_validation_before_content_type"]["body"]["errors"][0]
    assert missing["title"] == "Request Parameters invalid."
    assert missing["source"] == {"filters": ["filters is missing"]}
    media = cases["search_api3_charset"]["body"]["errors"][0]
    assert media["title"] == "Unsupported Content-Type 'application/vnd+shotgun.api3_array+json; charset=utf-8'"
    assert media["source"] == {
        "content_type": "Content-Type must be one of: 'application/vnd+shotgun.api3_array+json', "
                        "'application/vnd+shotgun.api3_hash+json'.",
    }
    search = cases["search_bad_json"]
    search_error = search["body"]["errors"][0]
    assert search["content-type"] == "text/html; charset=utf-8"
    assert search_error["id"] == "<uuid>" and search_error["title"] == "Invalid JSON body"
    assert search_error["source"] == {"body": "unexpected character (after ) at line 1, column 1 in '{"}
    unauthorized = cases["search_auth_before_bad_json"]["body"]["errors"][0]
    assert unauthorized["title"] == "Unauthorized" and unauthorized["source"] is None
    create = cases["create_bad_json_before_auth"]
    create_error = create["body"]["errors"][0]
    assert create["content-type"] == "application/json"
    assert create_error["id"] is None and create_error["title"] == "Invalid JSON body"
    assert create_error["source"] == {"body": "Hash/Object not terminated (after ) at line 1, column 1 "}


def test_rest_simple_filter_capture_includes_untyped_scalar_cases(rest_snapshot) -> None:
    """Keep every eligible matrix case, including scalar and ID cases without a type label."""
    cases = {case["query_id"]: case for case in rest_snapshot["rest_simple_filters"]}
    fields = {
        (definition["entity_type"], definition["field"]): kind
        for kind, definition in rest_snapshot["seed"]["fields"].items()
    }
    expected = set()
    for query in rest_snapshot["queries"]:
        filters = query["kwargs"]["filters"]
        if query["method"] not in {"find", "find_one"} or len(filters) != 2 or not isinstance(filters[1], list):
            continue
        field, operator, *_ = filters[1]
        kind = query["field_type"] or fields.get((query["kwargs"]["entity_type"], field))
        if operator in {"is", "in"} and kind != "image" and (kind is not None or "." in field or field == "id"):
            expected.add(query["query_id"])
    assert cases.keys() == expected
    assert {
        "options/no_match/find", "invalid/number_wrong_type/find", "invalid/date_invalid/find",
        "invalid/list_wrong_type/find", "invalid/list_mixed_types/find",
    } <= cases.keys()
    for query_id, case in cases.items():
        if query_id.endswith("/find"):
            paired = cases[query_id.removesuffix("/find") + "/find_one"]
            assert paired["rest_exchanges"] == case["rest_exchanges"], query_id
    assert cases["invalid/number_wrong_type/find"]["rest_exchanges"][0]["response"]["status"] == 400
    assert cases["invalid/date_invalid/find"]["rest_exchanges"][0]["response"]["status"] == 400


def test_rest_records_capture_covers_envelopes_and_mutations(rest_snapshot) -> None:
    """Keep record, relationship, file, and mutation observations for REST replay."""
    cases = {case["label"]: case for case in rest_snapshot["rest_records"]}
    assert {
        "list_default", "list_all_fields", "single_default", "single_all_fields", "direct_and_dotted",
        "relationship_project", "relationship_shots", "relationship_code",
        "relationship_sg_fake_sg_no_such_field", "relationship_missing_record",
        "file_non_file", "file_default", "file_original", "file_thumbnail", "file_invalid",
        "create_default", "create_empty_fields", "update_default", "update_empty", "update_empty_fields",
        "batch_create", "batch_update", "batch_delete", "batch_rollback", "batch_rollback_read",
        "delete_first", "delete_second", "revive_missing", "revive_false", "revive_first", "revive_second",
    } <= cases.keys()
    single = cases["single_all_fields"]["rest_exchanges"][0]["response"]["body"]["data"]
    for kind, field in rest_snapshot["seed"]["fields"].items():
        if field["entity_type"] == "Asset" and kind not in {"tag_list", "image"}:
            assert field["field"] in single["attributes"], kind
    assert "tags" in single["relationships"]
    assert "image" in single["attributes"]
    created = cases["create_default"]["rest_exchanges"][0]["response"]["body"]["data"]
    assert created["attributes"]["created_at"] == "<datetime:ruby>"
    assert cases["create_empty_fields"]["rest_exchanges"][0]["response"]["body"]["data"]["attributes"] == {}
    assert cases["batch_rollback_read"]["rest_exchanges"][0]["response"]["body"]["data"] == []
    second_delete = cases["delete_second"]["rest_exchanges"][0]["response"]
    assert second_delete["status"] == 404 and second_delete["body"]["errors"][0]["code"] == 103


def test_rest_upload_capture_covers_all_flows_and_rejections(rest_snapshot) -> None:
    """Keep signed transfer, completion, and rejection observations for each upload kind."""
    cases = {case["label"]: case for case in rest_snapshot["rest_uploads"]}
    for kind in ("attachment", "image", "filmstrip"):
        for operation, status in (("start", 200), ("transfer", 200), ("complete", 201)):
            case = cases[f"{kind}/{operation}"]
            assert case["rest_exchanges"][0]["response"]["status"] == status
        assert cases[f"{kind}/transfer"]["body_bytes"]
        assert cases[f"{kind}/complete"]["upload_binding"]["apply_upload_info"]
    for label in (
        "bad_signature", "expired", "multipart", "missing_completion_empty",
        "missing_completion_upload_info_only", "missing_completion_upload_data_only",
        "default/transfer", "default/complete", "default/multipart", "default/multipart_abort",
        "attachment/multipart", "attachment/multipart_abort",
    ):
        assert cases[label]["rest_exchanges"][0]["response"]["status"] == 400
    assert cases["default/start"]["rest_exchanges"][0]["response"]["status"] == 200


def test_rest_site_capture_covers_site_operations(rest_snapshot) -> None:
    """Keep site and social endpoint observations without exposing site preferences."""
    cases = {case["label"]: case for case in rest_snapshot["rest_site"]}
    statuses = {
        "info": 200, "spec": 200, "preferences_unknown": 200, "preferences_update": 400,
        "license": 401, "subscriptions_read": 404, "subscriptions_create": 404,
        "transcode_missing": 404, "retired_page_export": 422, "project_last_accessed": 200,
        "project_last_accessed_missing_user": 400, "schedule_missing_dates": 400,
        "schedule_invalid_update": 400, "schedule_update": 200, "schedule_read": 200,
        "hierarchy_expand_invalid": 400, "hierarchy_search_invalid": 400,
        "follow_invalid": 400, "unfollow_invalid": 400, "following_invalid": 400,
    }
    for label, status in statuses.items():
        assert cases[label]["rest_exchanges"][0]["response"]["status"] == status, label
    assert cases["preferences_unknown"]["rest_exchanges"][0]["response"]["body"]["data"] == {}
    update = cases["preferences_update"]["rest_exchanges"][0]["response"]["body"]
    assert update["errors"][0]["code"] == 111


def test_rest_snapshot_contains_only_synthetic_url_origins(rest_snapshot) -> None:
    """Reject reference-server origins while allowing the named synthetic URLs."""
    origins = set()

    def collect(value):
        """Find absolute URL origins in nested fixture values and keys."""
        if isinstance(value, str):
            origins.update(re.findall(r"https?://[^/\s\"'<>]+", value))
        elif isinstance(value, dict):
            for key, item in value.items():
                collect(key)
                collect(item)
        elif isinstance(value, (list, tuple)):
            for item in value:
                collect(item)

    collect(rest_snapshot)
    assert origins <= {"https://example.invalid", "https://example.com"}


def test_rest_snapshot_untranslatable_cases_are_explicit(rest_snapshot) -> None:
    """Reject new untranslatable cases unless their transport limitation is reviewed."""
    expected = {
        "mutations": {"shots_set_46", "shots_add_47", "shots_remove_48", "shots_set_49"},
        "entity_mutations": {"publish_draft_to_draft"},
        "note_mutations": {"update_links_remove", "mode_on_text", "mode_invalid", "string_record_id", "delete_string_id"},
        "task_dependency_mutations": {"loop_add_mode"},
        "text_search_queries": {"ts/proj1_only", "ts/proj2_only", "ts/proj_arch_explicit", "ts/fault_missing_text"},
        "activity_queries": {
            "ula/fault_missing", "ula/fault_string", "ula/fault_float", "ula/fault_null", "ula/fault_bool",
            "ula/fault_user_string", "ula/fault_user_null", "ula/fault_extra_key", "ula/fault_list", "ula/no_params",
            "thread/null_type_fields", "thread/extra_key", "thread/fault_missing", "thread/fault_string",
            "thread/fault_float", "thread/fault_null", "thread/fault_fields_list", "thread/fault_fields_string",
            "thread/fault_fields_number", "thread/fault_list", "thread/no_params",
            "stream/entity_fields_list", "stream/string_id", "stream/extra_key", "stream/fault_no_id",
            "stream/fault_float_id", "stream/fault_null_type", "stream/fault_fields_string",
            "stream/fault_missing_id", "stream/fault_missing_type", "stream/fault_no_params", "stream/fault_list",
        },
        "export_page_queries": {
            "fault/missing_format", "fault/missing_page", "fault/string_page", "fault/float_page",
            "fault/null_page", "fault/disabled_no_params", "fault/list_params",
        },
        "work_schedule_api": {"read_wrong_project_type", "read_missing_project_id"},
    }

    def labels(value):
        """Find untranslatable cases without double-counting nested fault objects."""
        if isinstance(value, dict):
            error = value.get("error")
            if (
                value.get("fault_type") == "RestUntranslatable"
                or value.get("type") == "RestUntranslatable"
                or isinstance(error, dict) and error.get("type") == "RestUntranslatable"
            ):
                yield value.get("label", value.get("query_id"))
                return
            for item in value.values():
                yield from labels(item)
        elif isinstance(value, (list, tuple)):
            for item in value:
                yield from labels(item)

    actual = {}
    for section in REST_SECTIONS:
        found = list(labels(rest_snapshot.get(section)))
        if found:
            assert len(found) == len(set(found)), section
            actual[section] = set(found)
    assert actual == expected


def test_rest_snapshot_entity_dependencies(rest_snapshot) -> None:
    """Require each captured entity placeholder to be bound before it is requested."""
    seeded = {
        "queries", "rest_simple_filters", "mutations", "mutation_defaults", "relationship_mutations",
        "booking_mutations", "parent_retirement_mutations", "task_schedule_mutations",
        "task_create_mutations", "task_split_mutations",
    }
    seed = {
        f"<{entity['type']}#seed:{name}>": entity["id"]
        for name, entity in rest_snapshot["seed"]["entities"].items()
    }
    seed["<caller_id>"] = 1
    for section in REST_SECTIONS:
        if section == "rest_custom_entity_paths" and section not in rest_snapshot:
            continue
        captured = rest_snapshot[section]
        metadata = rest_snapshot.get("_rest_exchange_metadata", {}).get(section)
        setup = rest_snapshot.get("_rest_setup_metadata", {}).get(section)
        if section == "relationship_mutations":
            cases = ordered_observation_cases(captured, metadata, setup)
        elif section == "work_schedule_api":
            cases = work_schedule_cases(captured, metadata, setup)
        elif section == "thumbnail_mutations":
            cases = thumbnail_mutation_cases(captured, metadata, setup)
        elif section == "uploaded_attachment":
            cases = uploaded_attachment_cases(captured, metadata, setup)
        elif section == "rest_entity_link_mismatches":
            cases = captured["checked"]
        else:
            cases = captured
        assert isinstance(cases, list), section
        validate_entity_dependencies(
            cases, seed if section in seeded else {"<caller_id>": 1},
            legacy_observations=section == "task_split_mutations",
        )


def test_ordered_observation_cases_preserves_interventions_and_cleanup() -> None:
    """Keep setup exchanges, RPC actions, observations, and cleanup in capture order."""
    first, second, observed, cleanup = ({"name": name} for name in ("first", "second", "observed", "cleanup"))
    create = {"method": "create", "kwargs": {}}
    stages = [
        {"before": "one", "actions": [
            {"method": "rest_exchanges", "rest_exchanges": [first]},
            create,
            {"method": "rest_exchanges", "rest_exchanges": [second]},
        ]},
        {"after": "one", "actions": [{"method": "rest_exchanges", "rest_exchanges": [cleanup]}]},
    ]
    cases = ordered_observation_cases({"one": True}, {"one": [observed]}, stages)
    assert cases == [
        {"label": "one", "rest_exchanges": [first, second, observed],
         "interventions": [{"before_exchange": 1, "action": create}], "observation_exchange_count": 1},
        {"label": "one/cleanup", "rest_exchanges": [cleanup], "interventions": []},
    ]
    with pytest.raises(ValueError, match="every exchange"):
        ordered_observation_cases({"one": True}, {"one": [observed], "missing": []}, stages)
    with pytest.raises(ValueError, match="unknown observation"):
        ordered_observation_cases({"one": True}, {"one": [observed]}, [
            {"before": "other", "actions": []},
        ])
    with pytest.raises(ValueError, match="cleanup"):
        ordered_observation_cases({"one": True}, {"one": [observed]}, [stages[1]])


def test_replay_waits_between_timestamp_sensitive_exchanges() -> None:
    """Wait for a new timestamp second before replaying a retirement cascade."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    client.raw.return_value = RestResponse(200, headers, b"{}")
    exchange = {
        "request": {"method": "GET", "path": "/api/v1.1/test", "query": [],
                    "content-type": None, "accept": None, "authorization_present": True,
                    "body_encoding": "none", "body": None},
        "response": {"status": 200, "content-type": "application/json", "body": {}},
    }
    action = {"method": "wait_for_timestamp_boundary", "kwargs": {}}
    case = {"label": "timestamp", "rest_exchanges": [exchange],
            "interventions": [{"before_exchange": 0, "action": action}]}
    with patch("rest_reference.time.sleep") as wait:
        replay_rest_cases(client, MagicMock(), [case])
        wait.assert_called_once_with(1.1)
        action["kwargs"] = {"seconds": 50}
        with pytest.raises(ValueError, match="Invalid timestamp boundary"):
            replay_rest_cases(client, MagicMock(), [case])


def test_replay_calendar_lookup_and_rest_mutations_are_owned() -> None:
    """Bind scoped calendar rules and reject mutations outside the owned record."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    setup.create.return_value = {"type": "Project", "id": 9}
    setup.find.return_value = [{"type": "WorkDayRule", "id": 11}]
    setup.find_one.return_value = {"id": 1}
    setup.delete.return_value = True
    response = RestResponse(200, headers, b"{}")
    client.raw.return_value = response
    request = {"method": "PUT", "path": "/api/v1.1/entity/projects/<Project#1>", "query": [],
               "content-type": None, "accept": None, "authorization_present": True,
               "body_encoding": "none", "body": None}
    exchange = {"request": request, "response": {"status": 200, "content-type": "application/json", "body": {}}}
    find = {"method": "find", "kwargs": {"entity_type": "WorkDayRule",
            "filters": [["project", "is", {"type": "Project", "id": "<Project#1>"}]], "fields": ["id"]},
            "result": [{"type": "WorkDayRule", "id": "<WorkDayRule#2>"}]}
    update = {"method": "rest_update", "kwargs": {"entity_type": "Project", "entity_id": "<Project#1>"},
              "rest_exchanges": [exchange]}
    case = {"label": "calendar", "setup": [
        {"method": "create", "kwargs": {"entity_type": "Project", "data": {}},
         "result": {"type": "Project", "id": "<Project#1>"}},
        find, update,
    ], "rest_exchanges": [exchange]}
    replay_rest_cases(client, setup, [case])
    assert [call.args for call in setup.delete.call_args_list] == [("WorkDayRule", 11), ("Project", 9)]
    bad = copy.deepcopy(case)
    bad["setup"][1]["kwargs"]["filters"][0][2]["id"] = 99
    with pytest.raises(ValueError, match="replay-owned owner"):
        replay_rest_cases(client, setup, [bad])
    bad = copy.deepcopy(case)
    bad["setup"][2]["rest_exchanges"][0]["request"]["path"] = "/api/v1.1/entity/projects/99"
    with pytest.raises(ValueError, match="invalid request"):
        replay_rest_cases(client, setup, [bad])
    deleted = copy.deepcopy(case)
    deleted["setup"][2]["rest_exchanges"][0] = copy.deepcopy(exchange)
    deleted["setup"][2]["method"] = "rest_delete"
    deleted["setup"][2]["rest_exchanges"][0]["request"]["method"] = "DELETE"
    deleted["setup"][2]["rest_exchanges"][0]["response"] = {
        "status": 204, "content-type": None, "body": "",
    }
    client.raw.side_effect = [RestResponse(204, Message(), b""), response]
    setup.reset_mock()
    replay_rest_cases(client, setup, [deleted])
    setup.delete.assert_called_once_with("WorkDayRule", 11)


def test_replay_accepts_empty_unfollow_response() -> None:
    """Do not parse a successful 204 social response as a record update."""
    client, setup = MagicMock(), MagicMock()
    setup.create.return_value = {"type": "Asset", "id": 9}
    setup.find_one.return_value = {"id": 9}
    setup.delete.return_value = True
    client.raw.return_value = RestResponse(204, Message(), b"")
    case = {
        "label": "unfollow",
        "setup": [{"method": "create", "kwargs": {"entity_type": "Asset", "data": {}},
                   "result": {"type": "Asset", "id": "<Asset#1>"}}],
        "rest_exchanges": [{
            "request": {"method": "PUT", "path": "/api/v1.1/entity/assets/<Asset#1>/unfollow",
                        "query": [], "content-type": "application/json", "accept": None,
                        "authorization_present": True, "body_encoding": "json", "body": {"user_id": 1}},
            "response": {"status": 204, "content-type": None, "body": ""},
        }],
    }
    replay_rest_cases(client, setup, [case])
    setup.delete.assert_called_once_with("Asset", 9)


def test_replay_reports_malformed_json_with_case_label() -> None:
    """Preserve the decoding error as the cause instead of failing to construct it."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    client.raw.return_value = RestResponse(200, headers, b"not-json")
    case = {
        "label": "invalid-create",
        "rest_exchanges": [{
            "request": {"method": "POST", "path": "/api/v1.1/entity/assets",
                        "query": [], "content-type": "application/json", "accept": None,
                        "authorization_present": True, "body_encoding": "json", "body": {}},
            "response": {"status": 200, "content-type": "application/json", "body": {}},
        }],
    }
    with pytest.raises(ValueError, match="invalid-create") as error:
        replay_rest_cases(client, MagicMock(), [case])
    assert isinstance(error.value.__cause__, json.JSONDecodeError)


def test_replay_binds_thumbnail_event_identity() -> None:
    """Bind the thumbnail from its event before comparing its image URLs."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    expected = {"data": [{"type": "EventLogEntry", "id": "<EventLogEntry#1>", "attributes": {
        "meta": {"type": "attribute_change", "field_data_type": "image", "new_value": "<Thumbnail#2>"},
    }}]}
    actual = {"data": [{"type": "EventLogEntry", "id": 7, "attributes": {
        "meta": {"type": "attribute_change", "field_data_type": "image", "new_value": 15},
    }}]}
    exchange = {"request": {"path": "/api/v1.1/entity/event_log_entries/_search"},
                "response": {"status": 200, "content-type": "application/json", "body": expected}}
    entities = {}
    compare_rest_response(exchange, RestResponse(200, headers, json.dumps(actual).encode()), entities)
    assert entities == {"<EventLogEntry#1>": 7, "<Thumbnail#2>": 15}
    bad = copy.deepcopy(actual)
    bad["data"][0]["attributes"]["meta"]["new_value"] = 16
    with pytest.raises(ValueError, match="Conflicting response identity"):
        compare_rest_response(exchange, RestResponse(200, headers, json.dumps(bad).encode()), entities)


def test_thumbnail_observations_replay_once_and_check_derived_values() -> None:
    """Keep the shared upload sequence and check its image and clearing observations."""
    def exchange(method, path, body_bytes=None):
        """Create a minimal recorded request for the thumbnail replay planner."""
        request = {"method": method, "path": path}
        if body_bytes is not None:
            request["body_bytes"] = body_bytes
        return {"request": request}

    start = exchange("GET", "/image/_upload")
    transfer = exchange("PUT", "/image/_upload", b"image")
    complete = exchange("POST", "/image/_upload")
    read = exchange("POST", "/api/v1.1/entity/assets/_search")
    read["request"]["body"] = {"filters": [["id", "is", "<Asset#1>"]]}
    uploads = [start, transfer, complete, read]
    observations = {"image_path_matches": True, "filmstrip_path_matches": True, "both_cleared": True}
    metadata = {"image_path_matches": uploads, "filmstrip_path_matches": copy.deepcopy(uploads),
                "both_cleared": [read]}
    cases = thumbnail_mutation_cases(observations, metadata, [{"method": "create"}])
    assert len(cases) == 5
    assert cases[0]["setup"] == [{"method": "create"}]
    assert [case.get("upload_binding") for case in cases[:3]] == [
        {"capture": "start"}, {"capture": "transfer"}, {"apply_upload_info": True},
    ]
    assert cases[1]["body_bytes"] == b"image"
    headers = Message()
    headers["Content-Type"] = "application/json"
    checker = thumbnail_observation_checker(observations, {"<Asset#1>": 9})
    for field, identifier in (("image", 15), ("filmstrip_image", 16)):
        event = {"data": [{"attributes": {"meta": {"field_data_type": "image",
                  "attribute_name": field, "new_value": identifier}}}]}
        checker({"rest_exchanges": [exchange("POST", "/entity/event_log_entries/_search")]},
                [RestResponse(200, headers, json.dumps(event).encode())])
    record = {"data": [{"type": "Asset", "id": 9, "attributes": {
        "image": "https://example.invalid/thumbnail/api_image/15",
        "filmstrip_image": "https://example.invalid/thumbnail/filmstrip/Asset/9?16",
    }}]}
    checker(cases[3], [RestResponse(200, headers, json.dumps(record).encode())])
    record["data"][0]["attributes"] = {"image": None, "filmstrip_image": None}
    checker(cases[4], [RestResponse(200, headers, json.dumps(record).encode())])
    observations["both_cleared"] = False
    with pytest.raises(AssertionError, match="Thumbnail observation differs"):
        checker(cases[4], [RestResponse(200, headers, json.dumps(record).encode())])
    metadata["filmstrip_path_matches"] = []
    with pytest.raises(ValueError, match="Incomplete thumbnail"):
        thumbnail_mutation_cases(observations, metadata, [])


def test_uploaded_attachment_checks_derived_observations() -> None:
    """Compare the uploaded file and its owner, relationships, and normalized tags."""
    observations = {
        "name": "file", "content_type": "text/plain", "link_type": "upload", "file_size": 5,
        "created_at": "2020-01-02T00:04:05Z", "attachment_identity_matches": True,
        "download_path_matches": True, "owner_value_matches": True, "project_matches": True,
        "linked_to_asset": True, "tag_names": ["<tag>", "<tag>_other"],
    }
    recorded = [
        {"request": {"method": "POST", "path": "/entity/attachments/_search", "body": {"fields": ["this_file"]}}},
        {"request": {"method": "POST", "path": "/entity/assets/_search", "body": {"fields": ["sg_creative_brief"]}}},
    ]
    metadata = {name: copy.deepcopy(recorded) for name in observations}
    cases = uploaded_attachment_cases(observations, metadata, [])
    assert len(cases) == 2
    headers = Message()
    headers["Content-Type"] = "application/json"
    value = {"type": "Attachment", "id": 20, "url": "https://example.invalid/file_serve/attachment/20",
             "name": "file", "content_type": "text/plain", "link_type": "upload"}
    attachment = {"data": [{"id": 20, "attributes": {"this_file": value, "file_size": 5,
                  "created_at": "2020-01-02T03:04:05+03:00"}, "relationships": {
                      "project": {"data": {"id": 10}},
                      "attachment_links": {"data": [{"type": "Asset", "id": 9}]},
                      "tags": {"data": [{"name": "synthetic_tag_other"}, {"name": "synthetic_tag"}]},
                  }}]}
    owner = {"data": [{"id": 9, "attributes": {"sg_creative_brief": value}}]}
    checker = uploaded_attachment_checker(
        observations, {"<Project#0>": 10}, project_token="<Project#0>", tag_prefix="synthetic_tag",
    )
    checker(cases[0], [RestResponse(200, headers, json.dumps(attachment).encode())])
    checker(cases[1], [RestResponse(200, headers, json.dumps(owner).encode())])
    owner["data"][0]["attributes"]["sg_creative_brief"] = None
    with pytest.raises(AssertionError, match="attachment observations differ"):
        checker(cases[1], [RestResponse(200, headers, json.dumps(owner).encode())])
    metadata["name"] = []
    with pytest.raises(ValueError, match="Incomplete uploaded attachment"):
        uploaded_attachment_cases(observations, metadata, [])


def test_work_schedule_cases_interleave_stages_and_local_faults() -> None:
    """Keep schedule setup and cleanup around their recorded observations."""
    names = ("update_payloads", "after_updates_read", "after_dur_off", "after_dur_on", "after_due_off")
    data = {"read_cases": [{"label": "read"}], "error_cases": [{
        "label": "local", "type": "RestUntranslatable", "error": "invalid",
        "request": {"method": "work_schedule_read", "kwargs": {}},
    }], **{name: {} for name in names}}
    metadata = {name: [{"name": name}] for name in names}
    stages = [
        {"before": "update_payloads", "actions": [{"method": "first"}]},
        {"before": "after_dur_off", "actions": [{"method": "second"}]},
        {"after": "error_cases", "actions": [{"method": "cleanup"}]},
    ]
    cases = work_schedule_cases(data, metadata, stages)
    assert [case["label"] for case in cases] == ["read", *names, "local"]
    assert cases[1]["setup"] == [{"method": "first"}]
    assert cases[3]["setup"] == [{"method": "second"}]
    assert cases[-1]["teardown"] == [{"method": "cleanup"}]
    assert cases[-1]["outcome"] == "error" and cases[-1]["message"] == "invalid"
    with pytest.raises(ValueError, match="Missing work-schedule stage"):
        work_schedule_cases(data, metadata, stages[:-1])


def test_replay_rejects_untranslatable_schedule_owner_without_http() -> None:
    """Reproduce schedule owner translation faults without issuing a request."""
    client = RestShotgun.__new__(RestShotgun)
    case = {
        "label": "invalid owner", "outcome": "error", "fault_type": "RestUntranslatable",
        "message": "Invalid Project schedule owner has no REST translation",
        "request": {"method": "work_schedule_read", "kwargs": {
            "start_date": "2026-12-08", "end_date": "2026-12-08", "project": {"type": "Shot", "id": 1},
        }},
    }
    replay_rest_cases(client, MagicMock(), [case])


def test_export_web_replay_restores_preference_on_failure() -> None:
    """Restore a saved site flag and reject Page forms outside the replay's ownership."""
    client, setup = MagicMock(), MagicMock()
    setup.create.side_effect = [
        {"type": "Project", "id": 9}, {"type": "Page", "id": 10},
    ]
    setup.find_one.return_value = {"id": 1}
    setup.delete.return_value = True
    state = {"value": "no", "page_forms": []}

    def web(_client: object, _setup: object, path: str, data: dict | None = None) -> dict:
        """Simulate the preference page and capture a synthetic Page form."""
        if path == "/preferences/get_prefs":
            body = json.dumps({"prefs": {"enable_export_csv_api": {"value": state["value"]}}})
        elif path == "/preferences/update_prefs":
            state["value"] = data["enable_export_csv_api"]
            body = ""
        else:
            state["page_forms"].append(data)
            body = "Page available for export"
        return {"status": 200, "content_type": "text/html", "body": body}

    page_data = {"id": "<Page#2>", "csv_spec": '{"project":{"type":"Project","id":"<Project#1>"}}'}
    case = {"label": "web", "setup": [
        {"method": "save_web_preference", "kwargs": {"name": "enable_export_csv_api"},
         "result": "<previous:enable_export_csv_api>"},
        {"method": "create", "kwargs": {"entity_type": "Project", "data": {}},
         "result": {"type": "Project", "id": "<Project#1>"}},
        {"method": "create", "kwargs": {"entity_type": "Page", "data": {}},
         "result": {"type": "Page", "id": "<Page#2>"}},
        {"method": "web", "kwargs": {"path": "/preferences/update_prefs", "data": {
            "pref_type": "site", "enable_export_csv_api": "yes",
        }}, "result": {"status": 200}},
    ], "outcome": "result", "request": {"method": "web", "kwargs": {
        "path": "/page/set_page_exportable", "data": page_data,
    }}, "result": {"status": 200, "content_type": "text/html", "body": "Page available for export"}}
    with patch("rest_reference.web_session_request", side_effect=web):
        replay_rest_cases(client, setup, [case])
        assert state["value"] == "no"
        assert json.loads(state["page_forms"][0]["csv_spec"])["project"]["id"] == 9
        setup.create.side_effect = [{"type": "Project", "id": 9}, {"type": "Page", "id": 10}]
        bad = copy.deepcopy(case)
        bad["request"]["kwargs"]["data"]["id"] = 99
        with pytest.raises(ValueError, match="replay-owned Page"):
            replay_rest_cases(client, setup, [bad])
        assert state["value"] == "no"


def test_replay_cleans_url_attachment_created_with_owner() -> None:
    """Retire an implicit URL attachment before retiring its synthetic owner."""
    client, setup = MagicMock(), MagicMock()
    setup.create.return_value = {"type": "Version", "id": 9}
    setup.find.return_value = [{"type": "Attachment", "id": 12}]
    setup.find_one.return_value = {"id": 9}
    setup.delete.return_value = True
    headers = Message()
    headers["Content-Type"] = "application/json"
    client.raw.return_value = RestResponse(200, headers, b"{}")
    case = {"label": "url", "setup": [{
        "method": "create", "kwargs": {"entity_type": "Version",
                                      "data": {"sg_uploaded_movie": {"url": "https://example.invalid/file"}}},
        "result": {"type": "Version", "id": "<Version#1>"},
    }], "rest_exchanges": [{
        "request": {"method": "GET", "path": "/api/v1.1/test", "query": [],
                    "content-type": None, "accept": None, "authorization_present": True,
                    "body_encoding": "none", "body": None},
        "response": {"status": 200, "content-type": "application/json", "body": {}},
    }]}
    replay_rest_cases(client, setup, [case])
    assert [call.args for call in setup.delete.call_args_list] == [("Attachment", 12), ("Version", 9)]


def test_work_schedule_observation_checker_validates_tasks_and_faults() -> None:
    """Recompute schedule snapshots and preserve nonstandard HTTP fault messages."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    setup = [
        {"kwargs": {"entity_type": "Project"}, "result": {"id": "<Project#1>"}},
        {"kwargs": {"entity_type": "HumanUser"}, "result": {"id": "<HumanUser#2>"}},
    ]
    task = {"start_date": "2026-12-07", "due_date": "2026-12-09", "duration": 960,
            "milestone": False, "splits": None, "split_durations": None}
    observations = {
        "read_cases": [{"label": "read", "setup": setup}],
        "error_cases": [{"label": "bad date"}],
        "task_specs": [{"label": "task"}],
        "after_dur_off": {"task": task},
        "recalculation_errors": {"after_dur_off": None},
    }
    check = work_schedule_observation_checker(observations, {"<Project#1>": 1, "<HumanUser#2>": 2})
    success = RestResponse(200, headers, json.dumps({"data": {}}).encode())
    task_response = RestResponse(200, headers, json.dumps({"data": [{"attributes": task}]}).encode())
    check({"label": "after_dur_off"}, [success, task_response])
    changed = {**task, "duration": 480}
    with pytest.raises(AssertionError, match="after_dur_off"):
        check({"label": "after_dur_off"}, [
            success, RestResponse(200, headers, json.dumps({"data": [{"attributes": changed}]}).encode()),
        ])
    fallback = RestResponse(400, headers, b'{"status":400,"error":"Bad Request"}')
    check({"label": "bad date", "error": "HTTP 400"}, [fallback])
    with pytest.raises(AssertionError, match="bad date"):
        check({"label": "bad date", "error": "wrong"}, [fallback])


def test_relationship_observation_checker_compares_raw_timestamps_and_ids() -> None:
    """Catch incorrect timestamp or generated-ID relationships despite normalized exchanges."""
    headers = Message()
    headers["Content-Type"] = "application/json"

    def response(data: object) -> RestResponse:
        """Return one synthetic JSON response for a relationship observation."""
        return RestResponse(200, headers, json.dumps({"data": data}).encode())

    check = relationship_observation_checker({
        "timestamp_initial": True, "timestamp_unchanged": True, "timestamp_changed": True,
        "generated_identifier": True, "failed_create_consumes_id": True,
        "replacement_has_new_id": True, "duplicate_connection_error": "duplicate",
    })
    record = {"id": 10, "attributes": {"created_at": "2026-01-01T00:00:00Z",
                                      "updated_at": "2026-01-01T00:00:00Z", "code": "New Asset 10"}}
    for label in ("timestamp_initial", "timestamp_unchanged", "generated_identifier"):
        check({"label": label}, [response([record])])
    with pytest.raises(AssertionError, match="timestamp_changed"):
        check({"label": "timestamp_changed"}, [response([record])])
    record["attributes"]["updated_at"] = "2026-01-01T00:00:01Z"
    check({"label": "timestamp_changed"}, [response([record])])
    check({"label": "failed_create_consumes_id"}, [response({"id": 12})])
    with pytest.raises(AssertionError, match="failed_create_consumes_id"):
        check({"label": "failed_create_consumes_id"}, [response({"id": 13})])
    check({"label": "duplicate_connection_error", "rest_exchanges": [
        {"request": {"method": "POST", "path": "/entity/asset_shot_connections"}},
        {"request": {"method": "POST", "path": "/entity/asset_shot_connections"}},
    ], "observation_exchange_count": 1}, [
        response({"id": 21}), RestResponse(400, headers, b'{"errors":[{"title":"duplicate"}]}'),
    ])
    check({"label": "replacement_has_new_id"}, [response({"id": 22})])
    with pytest.raises(AssertionError, match="replacement_has_new_id"):
        check({"label": "replacement_has_new_id"}, [response({"id": 21})])


def test_relationship_observation_checker_checks_links_and_cascades() -> None:
    """Recompute reverse-link and retirement observations from the live results."""
    headers = Message()
    headers["Content-Type"] = "application/json"

    def response(data: object) -> RestResponse:
        """Return one synthetic JSON response with the requested data."""
        return RestResponse(200, headers, json.dumps({"data": data}).encode())

    check = relationship_observation_checker({
        "timestamp_initial": True, "reverse_assigned": True, "retired_owner_reverse_visible": True,
        "project_revived": [True, False, True, False, True, True],
    })
    check({"label": "timestamp_initial"}, [response([{
        "id": 1, "attributes": {"created_at": "t", "updated_at": "t"},
    }])])
    check({"label": "reverse_assigned"}, [response([{
        "id": 2, "relationships": {"sg_fake_sg_entity": {"data": {"id": 1}}},
    }])])
    check({"label": "retired_owner_reverse_visible"}, [response([{
        "relationships": {"sg_assets": {"data": [{"id": 2}]}},
    }])])
    cascade = [response([{}] if active else []) for active in (True, False, True, False, True, True)]
    check({"label": "project_revived"}, cascade)
    cascade[1] = response([{}])
    with pytest.raises(AssertionError, match="project_revived"):
        check({"label": "project_revived"}, cascade)


def test_relationship_observation_checker_checks_fault_titles() -> None:
    """Compare derived REST faults with their normalized reference observations."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    check = relationship_observation_checker({
        "task_color_errors": ["invalid first", "invalid second"],
        "saved_filters": [{"outcome": "error", "type": "Fault", "message": "invalid filter"}],
    })

    def fault(title: str) -> RestResponse:
        """Create a REST fault carrying the supplied title."""
        return RestResponse(400, headers, json.dumps({"errors": [{"title": title}]}).encode())

    case = {"label": "task_color_errors", "observation_exchange_count": 2}
    check(case, [fault("invalid first"), fault("invalid second")])
    with pytest.raises(AssertionError, match="task_color_errors"):
        check(case, [fault("invalid first"), fault("different")])
    check({"label": "saved_filters", "observation_exchange_count": 1}, [fault("invalid filter")])
    with pytest.raises(ValueError, match="Unknown relationship observation"):
        check({"label": "unhandled"}, [fault("invalid")])


def test_observation_callback_failure_still_cleans_owned_records() -> None:
    """Run derived checks on live responses while retaining failure cleanup."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    setup.create.return_value = {"type": "Asset", "id": 9}
    setup.find_one.return_value = {"id": 9}
    setup.delete.return_value = True
    response = RestResponse(200, headers, b"{}")
    client.raw.return_value = response
    case = {
        "label": "derived", "setup": [
            {"method": "create", "kwargs": {"entity_type": "Asset", "data": {}},
             "result": {"type": "Asset", "id": "<Asset#1>"}},
        ], "rest_exchanges": [{
            "request": {"method": "GET", "path": "/api/v1.1/test", "query": [],
                        "content-type": None, "accept": None, "authorization_present": True,
                        "body_encoding": "none", "body": None},
            "response": {"status": 200, "content-type": "application/json", "body": {}},
        }],
    }
    check = MagicMock(side_effect=AssertionError("derived mismatch"))
    with pytest.raises(AssertionError, match="derived mismatch"):
        replay_rest_cases(client, setup, [case], on_case=check)
    check.assert_called_once_with(case, [response])
    setup.delete.assert_called_once_with("Asset", 9)


def test_uppercase_synthetic_prefix_is_resolved_without_changing_case() -> None:
    """Preserve uppercase searches when replaying with a fresh synthetic prefix."""
    assert resolve_replay_input("<prefix:upper> <prefix>", {}, {"<prefix>": "fsgnavAb1"}) == "FSGNAVAB1 fsgnavAb1"
    with pytest.raises(ValueError, match="unresolved replay placeholder"):
        reject_unresolved_replay_input("<prefix:upper>")


def test_seeded_replay_remaps_and_cleans_up_on_failure() -> None:
    """Recreate linked seed records with fresh names and clean them up if replay fails."""
    nonce = "abcdef123456"
    seed = {
        "project_code": f"FAKE_SG_FILTERS_{nonce}",
        "entities": {"project": {"type": "Project", "id": 1}, "user": {"type": "HumanUser", "id": 2}},
        "operations": [
            {"method": "create", "entity_type": "Project", "id": 1, "key": "project",
             "data": {"code": f"FAKE_SG_FILTERS_{nonce}"}},
            {"method": "create", "entity_type": "HumanUser", "id": 2, "key": "user",
             "data": {"login": f"fake_sg_reference_{nonce}", "projects": [{"type": "Project", "id": 1}]}},
        ],
    }
    setup = MagicMock()
    setup.create.side_effect = [{"type": "Project", "id": 10}, {"type": "HumanUser", "id": 20}]
    setup.find_one.return_value = {"id": 1}
    setup.delete.return_value = True
    with patch("rest_reference.replay_rest_cases", side_effect=AssertionError("replay failed")) as replay:
        with pytest.raises(AssertionError, match="replay failed"):
            replay_seeded_rest_cases(MagicMock(), setup, seed, [{"label": nonce}])
    project_data = setup.create.call_args_list[0].args[1]
    user_data = setup.create.call_args_list[1].args[1]
    assert project_data["code"] != seed["project_code"]
    assert user_data["projects"] == [{"type": "Project", "id": 10}]
    assert user_data["login"].endswith(project_data["code"][-12:])
    assert replay.call_args.kwargs["entities"] == {"<Project#seed:project>": 10, "<HumanUser#seed:user>": 20}
    assert replay.call_args.args[2][0]["label"] == project_data["code"][-12:]
    assert [call.args for call in setup.delete.call_args_list] == [("HumanUser", 20), ("Project", 10)]


def test_seeded_replay_rejects_unowned_links_and_cleans_partial_seed() -> None:
    """Do not link a synthetic record to an unrelated reference-site entity."""
    seed = {
        "project_code": "FAKE_SG_FILTERS_abcdef123456",
        "entities": {"project": {"type": "Project", "id": 1}},
        "operations": [
            {"method": "create", "entity_type": "Project", "id": 1, "key": "project", "data": {}},
            {"method": "create", "entity_type": "Asset", "id": 2, "key": "asset",
             "data": {"project": {"type": "Project", "id": 99}}},
        ],
    }
    setup = MagicMock()
    setup.create.return_value = {"type": "Project", "id": 10}
    setup.find_one.return_value = {"id": 10}
    setup.delete.return_value = True
    with pytest.raises(ValueError, match="unknown entity"):
        replay_seeded_rest_cases(MagicMock(), setup, seed, [])
    setup.create.assert_called_once()
    setup.delete.assert_called_once_with("Project", 10)


def test_seeded_replay_retires_linked_attachments() -> None:
    """Clean up attachments created while rebuilding a seed, even after replay fails."""
    seed = {
        "project_code": "FAKE_SG_FILTERS_abcdef123456",
        "entities": {"asset": {"type": "Asset", "id": 1}},
        "operations": [
            {"method": "create", "entity_type": "Asset", "id": 1, "key": "asset", "data": {}},
        ],
    }
    setup = MagicMock()
    setup.create.return_value = {"type": "Asset", "id": 10}
    setup.find.return_value = [{"id": 20}]
    setup.find_one.return_value = {"id": 10}
    setup.delete.return_value = True
    with patch("rest_reference.replay_rest_cases", side_effect=AssertionError("replay failed")):
        with pytest.raises(AssertionError, match="replay failed"):
            replay_seeded_rest_cases(MagicMock(), setup, seed, [])
    setup.find.assert_called_once_with(
        "Attachment", [["attachment_links", "is", {"type": "Asset", "id": 10}]], ["id"],
    )
    assert [call.args for call in setup.delete.call_args_list] == [("Attachment", 20), ("Asset", 10)]


def test_seeded_replay_checker_uses_live_entity_bindings() -> None:
    """Give derived checks the same bindings that replay updates for later cases."""
    seed = {
        "project_code": "FAKE_SG_FILTERS_abcdef123456",
        "entities": {"asset": {"type": "Asset", "id": 1}},
        "operations": [
            {"method": "create", "entity_type": "Asset", "id": 1, "key": "asset", "data": {}},
        ],
    }
    setup = MagicMock()
    setup.create.return_value = {"type": "Asset", "id": 10}
    setup.find.return_value = []
    setup.find_one.return_value = {"id": 10}
    setup.delete.return_value = True
    seen = []

    def factory(bindings):
        """Check both seeded and subsequently bound records."""
        def check(case, responses):
            """Record the bindings visible when a replay case completes."""
            seen.append(dict(bindings))
        return check

    def replay(client, setup_client, cases, *, entities, on_case, **kwargs):
        """Simulate a record created by a replayed REST exchange."""
        entities["<Shot#1>"] = 20
        on_case(cases[0], [])

    with patch("rest_reference.replay_rest_cases", side_effect=replay):
        replay_seeded_rest_cases(MagicMock(), setup, seed, [{"label": "case"}], checker_factory=factory)
    assert seen == [{"<Asset#seed:asset>": 10, "<Shot#1>": 20}]


def test_replay_checks_client_validation_without_sending_http() -> None:
    """Reproduce locally rejected find filters rather than treating them as empty results."""
    client = RestShotgun.__new__(RestShotgun)
    case = {
        "query_id": "invalid/filter",
        "method": "find",
        "kwargs": {"entity_type": "Asset", "filters": [42]},
        "client_validation_error": True,
        "outcome": "error",
        "error": {"type": "ShotgunError", "message": "Invalid filters, expected a list, tuple or dict, got 42"},
    }
    replay_rest_cases(client, MagicMock(), [case])
    case["error"]["message"] = "wrong"
    with pytest.raises(AssertionError, match="Client validation fault differs"):
        replay_rest_cases(client, MagicMock(), [case])


def test_replay_uses_login_for_redacted_caller_lookup() -> None:
    """Distinguish a caller's login filter from display-name substitutions."""
    exchange = {
        "request": {"method": "POST", "path": "/api/v1.1/entity/human_users/_search", "query": [],
                    "content-type": "application/json", "accept": None, "authorization_present": True,
                    "body_encoding": "json", "body": {"filters": [["login", "is", "<caller>"]]}},
        "response": {"status": 200, "content-type": "application/json", "body": {"data": []}},
    }
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    client.raw.return_value = RestResponse(200, headers, b'{"data":[]}')
    replay_rest_exchange(client, exchange, {}, caller_values=["login", "Display Name"],
                         substitutions={"<caller>": "Display Name"})
    assert json.loads(client.raw.call_args.kwargs["body"])["filters"] == [["login", "is", "login"]]
    with pytest.raises(ValueError, match="Caller login is required"):
        replay_rest_exchange(client, exchange, {})


def test_activity_boundaries_bind_even_without_matching_update() -> None:
    """Bind stream boundaries and original event IDs while checking conflicts."""
    expected = {"latest_update_id": "<ActivityUpdate#1>", "updates": [
        {"meta": {"original_event_log_entry_id": "<EventLogEntry#2>"}},
    ]}
    actual = {"latest_update_id": 42, "updates": [{"meta": {"original_event_log_entry_id": 90}}]}
    bindings = {}
    bind_entity_results(expected, actual, bindings)
    assert bindings == {"<ActivityUpdate#1>": 42, "<EventLogEntry#2>": 90}
    with pytest.raises(ValueError, match="Conflicting response identity"):
        bind_entity_results(expected, actual, {"<ActivityUpdate#1>": 43})


def test_activity_offset_in_self_link_is_checked() -> None:
    """Resolve paging arithmetic in links without accepting a different bound."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    exchange = {
        "request": {"path": "/api/v1.1/entity/assets/1/activity_stream"},
        "response": {"status": 200, "content-type": "application/json", "body": {
            "links": {"self": "/api/v1.1/entity/assets/1/activity_stream?max_id=<offset:<ActivityUpdate#1>+1000>"},
        }},
    }
    response = RestResponse(200, headers, b'{"links":{"self":"/api/v1.1/entity/assets/1/activity_stream?max_id=1042"}}')
    compare_rest_response(exchange, response, {"<ActivityUpdate#1>": 42})
    compare_rest_response(exchange, response, {"<ActivityUpdate#1>": 42, "<ActivityUpdate#2>": 1042})
    with pytest.raises(AssertionError, match="body differs"):
        compare_rest_response(exchange, response, {"<ActivityUpdate#1>": 43})


def test_export_csv_replay_checks_typed_id_cells_and_exact_content() -> None:
    """Resolve CSV record IDs without masking changes in other numeric columns."""
    headers = Message()
    headers["Content-Type"] = "text/csv; charset=utf-8"
    exchange = {"request": {"path": "/api/v1.1/exports/page/1.csv"},
                "response": {"status": 200, "content-type": "text/csv; charset=utf-8",
                             "body": '"Id","Count"\r\n"<Shot#1>","42"\r\n'}}
    response = RestResponse(200, headers, b'"Id","Count"\r\n"42","42"\r\n')
    compare_rest_response(exchange, response, {"<Shot#1>": 42}, csv_id_kind="Shot")
    with pytest.raises(AssertionError, match="body differs"):
        compare_rest_response(exchange, response, {"<Shot#1>": 42}, csv_id_kind="Asset")


def test_activity_snapshot_binds_ids_for_later_paging() -> None:
    """Replay a scoped stream snapshot before using its update ID as a paging bound."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    setup.create.return_value = {"type": "Asset", "id": 9}
    client.raw.return_value = RestResponse(200, headers, b'{"data":{"latest_update_id":42}}')
    request = {"method": "GET", "path": "/api/v1.1/entity/assets/<Asset#1>/activity_stream", "query": [],
               "content-type": None, "accept": None, "authorization_present": True, "body_encoding": "none", "body": None}
    response = {"status": 200, "content-type": "application/json",
                "body": {"data": {"latest_update_id": "<ActivityUpdate#2>"}}}
    case = {"label": "stream", "setup": [
        {"method": "create", "kwargs": {"entity_type": "Asset", "data": {}},
         "result": {"type": "Asset", "id": "<Asset#1>"}},
        {"method": "activity_stream_snapshot", "kwargs": {"entity_type": "Asset", "entity_id": "<Asset#1>"},
         "rest_exchanges": [{"request": request, "response": response}]},
    ], "rest_exchanges": [{"request": {**request, "query": [["min_id", "<ActivityUpdate#2>"]]},
                           "response": response}]}
    replay_rest_cases(client, setup, [case])
    assert client.raw.call_args.kwargs["query"] == [["min_id", 42]]
    bad = copy.deepcopy(case)
    bad["setup"][1]["rest_exchanges"][0]["request"]["path"] = "/api/v1.1/entity/assets/100/activity_stream"
    with pytest.raises(ValueError, match="invalid request"):
        replay_rest_cases(client, setup, [bad])


def test_replay_sudo_requires_owned_user_and_closes_client() -> None:
    """Run scoped exchanges as the synthetic user and reject unrelated sudo targets."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup, sudo = MagicMock(), MagicMock(), MagicMock()
    client.config.user_login = "caller"
    client.config.user_password = "secret"
    setup.create.return_value = {"type": "HumanUser", "id": 8}
    setup.find_one.return_value = {"type": "HumanUser", "id": 8}
    sudo.raw.return_value = RestResponse(200, headers, b'{"data":[]}')
    case = {"label": "sudo", "auth": {"sudo_as_login": "<prefix>_user"}, "setup": [{
        "method": "create", "kwargs": {"entity_type": "HumanUser", "data": {"login": "<prefix>_user"}},
        "result": {"type": "HumanUser", "id": "<HumanUser#1>"},
    }], "rest_exchanges": [{
        "request": {"method": "GET", "path": "/api/v1.1/example", "query": [],
                    "content-type": None, "accept": None, "authorization_present": True,
                    "body_encoding": "none", "body": None},
        "response": {"status": 200, "content-type": "application/json", "body": {"data": []}},
    }]}
    with patch("rest_reference.RestShotgun", return_value=sudo) as factory:
        replay_rest_cases(client, setup, [case], substitutions={"<prefix>": "synthetic"})
        assert factory.call_args.kwargs["sudo_as_login"] == "synthetic_user"
        sudo.close.assert_called_once()
        setup.find_one.return_value = {"type": "HumanUser", "id": 99}
        with pytest.raises(ValueError, match="requires an owned synthetic user"):
            replay_rest_cases(client, setup, [case], substitutions={"<prefix>": "synthetic"})


@pytest.mark.parametrize("setup", [{"splits": []}, [{"splits": []}, {"duration": 480}]])
def test_replay_accepts_recorded_split_setup_observations(setup: object) -> None:
    """Replay the recorded exchanges rather than interpreting split input data as actions."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    client.raw.return_value = RestResponse(200, headers, b'{"data":[]}')
    case = {
        "setup": setup, "update": {}, "result": {},
        "rest_exchanges": [{
            "request": {"method": "GET", "path": "/api/v1.1/example", "query": [],
                        "content-type": None, "accept": None, "authorization_present": True,
                        "body_encoding": "none", "body": None},
            "response": {"status": 200, "content-type": "application/json", "body": {"data": []}},
        }],
    }
    replay_rest_cases(client, MagicMock(), [case])
    client.raw.assert_called_once()


def test_spec_coverage_prefers_literal_routes() -> None:
    """Do not count a named route as its overlapping parameterized route."""
    snapshot = {
        "rest_spec": {"paths": {
            "/entity/{entity}": ["GET", "POST"],
            "/entity/_batch": ["POST"],
            "/spec.{format}": ["GET"],
        }},
        "cases": [
            {"rest_exchanges": [
                {"request": {"method": "POST", "path": "/api/v1.1/entity/_batch"},
                 "response": {"status": 200}},
                {"request": {"method": "GET", "path": "/api/v1/entity/assets/"},
                 "response": {"status": 200}},
                {"request": {"method": "GET", "path": "/api/v1.1/spec.json"},
                 "response": {"status": 200}},
                {"request": {"method": "POST", "path": "/api/v2/entity/assets"},
                 "response": {"status": 200}},
            ]},
        ],
    }
    covered, missing = spec_coverage(snapshot)
    assert covered == {
        ("/entity/{entity}", "GET"), ("/entity/_batch", "POST"), ("/spec.{format}", "GET"),
    }
    assert missing == {("/entity/{entity}", "POST")}
    assert len(list(exchanges(snapshot))) == 4


def test_paired_queries_normalize_seeds_without_hiding_differences() -> None:
    """Compare corresponding synthetic results and retain actual mismatches."""
    def snapshot(entity_id: int, nonce: str, value: str) -> dict:
        """Create a small capture with a synthetic entity and one fault."""
        return {
            "seed": {
                "project_code": f"project {nonce}",
                "entities": {"asset": {"type": "Asset", "id": entity_id}},
            },
            "queries": [
                {"query_id": "result", "outcome": "result",
                 "result": [{"type": "Asset", "id": entity_id, "code": f"{nonce} {value}"}]},
                {"query_id": "error", "outcome": "error",
                 "error": {"type": "Fault", "message": f"transport {value}"}},
            ],
        }

    first = paired_query_results(snapshot(1, "123456abcdef", "same"))
    assert first == paired_query_results(snapshot(2, "abcdef123456", "same"))
    assert first != paired_query_results(snapshot(2, "abcdef123456", "different"))
    duplicate = snapshot(1, "123456abcdef", "same")
    duplicate["queries"].append(duplicate["queries"][0])
    with pytest.raises(ValueError, match="Duplicate query ID"):
        paired_query_results(duplicate)


def test_auth_bindings_restore_redacted_form_and_rotated_bearer() -> None:
    """Replay authentication using explicit credentials and freshly issued tokens."""
    request = {"body": [["grant_type", "refresh_token"], ["refresh_token", "<private>"]]}
    bindings = {
        "form": {"refresh_token": "<initial>"},
        "response": {"refresh_token": "<rotated>"},
    }
    values = {"<initial>": "first"}
    resolved, headers = bound_auth_request(request, bindings, values)
    assert resolved["body"] == [["grant_type", "refresh_token"], ["refresh_token", "first"]]
    assert request["body"][1][1] == "<private>"
    assert headers == {}
    bind_auth_response({"refresh_token": "second"}, bindings, values)
    _, headers = bound_auth_request(
        {"body": None}, {"headers": {"Authorization": "Bearer <rotated>"}}, values,
    )
    assert headers == {"Authorization": "Bearer second"}


def test_auth_bindings_fail_when_data_is_missing() -> None:
    """Reject unresolved tokens, absent form fields, and malformed grant responses."""
    with pytest.raises(ValueError, match="Missing authentication binding"):
        bound_auth_request({"body": None}, {"headers": {"Authorization": "Bearer <missing>"}}, {})
    with pytest.raises(ValueError, match="form field must occur once"):
        bound_auth_request({"body": []}, {"form": {"password": "<password>"}}, {"<password>": "x"})
    with pytest.raises(ValueError, match="invalid pair"):
        bound_auth_request({"body": ["password"]}, {"form": {"password": "<password>"}}, {})
    with pytest.raises(ValueError, match="missing token field"):
        bind_auth_response({}, {"response": {"refresh_token": "<rotated>"}}, {})


def test_entity_placeholders_resolve_in_ids_and_paths() -> None:
    """Preserve numeric IDs while substituting embedded IDs in request paths."""
    payload = {
        "id": "<Asset#1>",
        "path": "/api/v1.1/entity/assets/<Asset#1>/relationships/project",
        "links": [("<Project#seed:project>", "<uuid>")],
    }
    assert resolve_entity_placeholders(payload, {"<Asset#1>": 42, "<Project#seed:project>": 7}) == {
        "id": 42,
        "path": "/api/v1.1/entity/assets/42/relationships/project",
        "links": [(7, "<uuid>")],
    }
    with pytest.raises(ValueError, match="Missing entity binding"):
        resolve_entity_placeholders(payload, {"<Asset#1>": 42})
    assert resolve_entity_placeholders(
        "<sum:<Asset#1>+<Project#seed:project>>", {"<Asset#1>": 42, "<Project#seed:project>": 7},
    ) == 49
    assert resolve_entity_placeholders("<offset:<Asset#1>-1>", {"<Asset#1>": 42}) == 41
    assert resolve_entity_placeholders("<offset:<Asset#1>+1000>", {"<Asset#1>": 42}) == 1042
    assert resolve_entity_placeholders("<string:<Asset#1>:2>", {"<Asset#1>": 42}) == "0042"
    assert resolve_entity_placeholders("<string:<caller_id>>", {"<caller_id>": 7}) == "7"
    assert resolve_entity_placeholders("<caller_id>", {"<caller_id>": 7}) == 7
    assert resolve_entity_placeholders("/users/<caller_id>", {"<caller_id>": 7}) == "/users/7"
    with pytest.raises(ValueError, match="Missing entity binding"):
        resolve_entity_placeholders("<caller_id>", {})
    with pytest.raises(ValueError, match="Missing entity binding"):
        resolve_entity_placeholders("<offset:<Asset#1>-1>", {})


def test_prepare_rest_request_preserves_encoding_and_auth_bindings() -> None:
    """Rebuild JSON, raw text, and authenticated forms without exposing credentials."""
    request = {
        "method": "POST", "path": "/entity/assets/<Asset#1>", "query": [("id", "<string:<Asset#1>>")],
        "content-type": "application/json", "accept": None, "authorization_present": True,
        "body_encoding": "json", "body": {"id": "<Asset#1>", "code": "synthetic-<uuid>"},
    }
    prepared = prepare_rest_request(request, {"<Asset#1>": 42}, substitutions={"<uuid>": "synthetic"})
    assert prepared["path"] == "/entity/assets/42"
    assert prepared["query"] == [("id", "42")]
    assert json.loads(prepared["body"]) == {"id": 42, "code": "synthetic-synthetic"}
    assert prepared["authenticated"] is True
    raw = prepare_rest_request({**request, "body_encoding": "text", "body": "{"}, {"<Asset#1>": 42})
    assert raw["body"] == b"{"
    form = prepare_rest_request({
        **request, "content-type": "application/x-www-form-urlencoded", "authorization_present": False,
        "body_encoding": "form", "body": [["username", "<private>"], ["password", "<private>"]],
    }, {"<Asset#1>": 42}, bindings={"form": {"username": "<login>", "password": "<password>"}},
        auth_values={"<login>": "user", "<password>": "pw"})
    assert form["body"] == b"username=user&password=pw"
    assert form["authenticated"] is False
    assert request["body"]["id"] == "<Asset#1>"
    signed = prepare_rest_request({
        **request, "query": [("signature", "<signature>"), ("expiration", "<expiration>")],
        "body_encoding": "none", "body": None,
    }, {"<Asset#1>": 42}, substitutions={"<signature>": "valid", "<expiration>": "99"},
        query_overrides={"signature": "invalid"})
    assert signed["query"] == [("signature", "invalid"), ("expiration", "99")]
    with pytest.raises(ValueError, match="occur once"):
        prepare_rest_request({**request, "query": []}, {"<Asset#1>": 42}, query_overrides={"signature": "invalid"})


def test_prepare_rest_request_rejects_missing_or_incorrect_inputs() -> None:
    """Do not replay incomplete, unbound, or corrupted captured requests."""
    content = b"synthetic"
    request = {
        "method": "PUT", "path": "/upload", "query": [],
        "content-type": "application/octet-stream", "accept": None, "authorization_present": True,
        "body_encoding": "bytes", "body": {
            "bytes_sha256": hashlib.sha256(content).hexdigest(), "length": len(content),
        },
    }
    assert prepare_rest_request(request, {}, body_bytes=content)["body"] == content
    with pytest.raises(ValueError, match="missing replay bytes"):
        prepare_rest_request(request, {})
    with pytest.raises(ValueError, match="does not match"):
        prepare_rest_request(request, {}, body_bytes=b"wrong")
    with pytest.raises(ValueError, match="unresolved"):
        prepare_rest_request({**request, "path": "/upload/<uuid>"}, {}, body_bytes=content)
    with pytest.raises(ValueError, match="authorization presence"):
        prepare_rest_request({**request, "authorization_present": None}, {}, body_bytes=content)


def test_compare_rest_response_binds_only_after_full_match() -> None:
    """Normalize real IDs and links while keeping failed comparisons atomic."""
    exchange = {
        "request": {"method": "POST", "path": "/api/v1.1/entity/assets"},
        "response": {"status": 201, "content-type": "application/json", "body": {"data": {
            "type": "Asset", "id": "<Asset#1>", "attributes": {"created_at": "<datetime:iso>"},
            "links": {"self": "<origin>/api/v1.1/entity/assets/<Asset#1>"},
        }}},
    }
    headers = Message()
    headers["Content-Type"] = "application/json"
    body = {"data": {"type": "Asset", "id": 42, "attributes": {"created_at": "2026-03-01T10:00:00Z"},
                     "links": {"self": "https://example.invalid/api/v1.1/entity/assets/42"}}}
    entities: dict[str, int] = {}
    bad = {**body, "extra": True}
    with pytest.raises(AssertionError, match="body differs"):
        compare_rest_response(exchange, RestResponse(201, headers, json.dumps(bad).encode()), entities)
    assert entities == {}
    compare_rest_response(exchange, RestResponse(201, headers, json.dumps(body).encode()), entities)
    assert entities == {"<Asset#1>": 42}
    with pytest.raises(AssertionError, match="status differs"):
        compare_rest_response(exchange, RestResponse(400, headers, b"{}"), entities)


def test_compare_rest_response_resolves_sums_and_preserves_entity_tokens() -> None:
    """Compare calculated summaries against the IDs assigned during replay."""
    exchange = {"request": {"method": "POST", "path": "/api/v1.1/entity/shots/_summarize"},
                "response": {"status": 200, "content-type": "application/json",
                             "body": {"data": {"summaries": {"id": "<sum:<Shot#1>+<Shot#2>>"},
                                               "entity": {"type": "Shot", "id": "<Shot#1>"}}}}}
    headers = Message()
    headers["Content-Type"] = "application/json"
    entities = {"<Shot#1>": 40, "<Shot#2>": 42}
    actual = {"data": {"summaries": {"id": 82}, "entity": {"type": "Shot", "id": 40}}}
    compare_rest_response(exchange, RestResponse(200, headers, json.dumps(actual).encode()), entities)
    actual["data"]["summaries"]["id"] = 83
    with pytest.raises(AssertionError, match="body differs"):
        compare_rest_response(exchange, RestResponse(200, headers, json.dumps(actual).encode()), entities)


def test_compare_rest_response_normalizes_distinct_unique_bindings() -> None:
    """Compare separately bound generated values without collapsing their identities."""
    exchange = {"request": {"method": "POST", "path": "/api/v1.1/entity/human_users"},
                "response": {"status": 200, "content-type": "application/json",
                             "body": {"login": "fake-sg-<uuid:0>", "email": "<uuid:1>@example.com"}}}
    headers = Message()
    headers["Content-Type"] = "application/json"
    first, second = "a" * 32, "b" * 32
    actual = {"login": f"fake-sg-{first}", "email": f"{second}@example.com"}
    compare_rest_response(exchange, RestResponse(200, headers, json.dumps(actual).encode()), {},
                          substitutions={"<uuid:0>": first, "<uuid:1>": second})
    actual["email"] = f"{first}@example.com"
    with pytest.raises(AssertionError, match="body differs"):
        compare_rest_response(exchange, RestResponse(200, headers, json.dumps(actual).encode()), {},
                              substitutions={"<uuid:0>": first, "<uuid:1>": second})


def test_compare_rest_response_normalizes_replay_prefix() -> None:
    """Keep generated record names comparable when replay uses a fresh prefix."""
    exchange = {"request": {"method": "GET", "path": "/api/v1.1/entity/assets"},
                "response": {"status": 200, "content-type": "application/json",
                             "body": {"name": "<prefix>_asset"}}}
    headers = Message()
    headers["Content-Type"] = "application/json"
    compare_rest_response(exchange, RestResponse(200, headers, b'{"name":"synthetic_asset"}'), {},
                          substitutions={"<prefix>": "synthetic"})


def test_replay_exchange_saves_tokens_only_after_matching_response() -> None:
    """Replay a grant and retain its token only after validating the result."""
    exchange = {
        "request": {"method": "POST", "path": "/api/v1.1/auth/access_token", "query": [],
                    "content-type": "application/x-www-form-urlencoded", "accept": None,
                    "authorization_present": False, "body_encoding": "form",
                    "body": [["password", "<private>"]]},
        "response": {"status": 200, "content-type": "application/json",
                     "body": {"access_token": "<token>", "expires_in": 600}},
    }
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    client.raw.return_value = RestResponse(
        200, headers, b'{"access_token":"actual-secret","expires_in":600}',
    )
    bindings = {"form": {"password": "<password>"}, "response": {"access_token": "<new_token>"}}
    values = {"<password>": "test-password"}
    replay_rest_exchange(client, exchange, {}, bindings=bindings, auth_values=values)
    assert values["<new_token>"] == "actual-secret"
    assert client.raw.call_args.kwargs["body"] == b"password=test-password"
    assert client.raw.call_args.kwargs["authenticated"] is False
    with pytest.raises(ValueError, match="mutable value"):
        replay_rest_exchange(client, exchange, {}, bindings=bindings)
    assert client.raw.call_count == 1


def test_replay_expiry_wait_uses_the_fresh_grant_and_requires_opt_in() -> None:
    """Wait for the replayed token rather than relying on captured timestamps."""
    request = {"method": "POST", "path": "/api/v1.1/auth/access_token", "query": [],
               "content-type": None, "accept": None, "authorization_present": False,
               "body_encoding": "none", "body": None}
    cases = [{
        "label": "grant", "bindings": {"response": {"access_token": "<expired>"}},
        "rest_exchanges": [{"request": request, "response": {
            "status": 200, "content-type": "application/json",
            "body": {"access_token": "<token>", "expires_in": 10}}}],
    }, {
        "label": "expired", "bindings": {"wait_for_expiry": "grant",
                                          "headers": {"Authorization": "Bearer <expired>"}},
        "rest_exchanges": [{"request": {**request, "method": "GET", "authorization_present": True}, "response": {
            "status": 401, "content-type": "application/json", "body": {}}}],
    }]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    grant = RestResponse(200, headers, b'{"access_token":"actual-secret","expires_in":10}')
    expired = RestResponse(401, headers, b"{}")
    client.raw.side_effect = [grant, expired]
    with patch("rest_reference.time.monotonic", side_effect=[100.0, 103.0]), \
            patch("rest_reference.time.sleep") as sleep:
        replay_rest_cases(client, MagicMock(), cases, auth_values={}, allow_expiry_wait=True)
    sleep.assert_called_once_with(8.0)
    assert client.raw.call_args.kwargs["headers"]["Authorization"] == "Bearer actual-secret"

    client.raw.side_effect = [grant]
    with patch("rest_reference.time.sleep") as sleep, pytest.raises(ValueError, match="explicit opt-in"):
        replay_rest_cases(client, MagicMock(), cases, auth_values={})
    sleep.assert_not_called()
    with pytest.raises(ValueError, match="no preceding grant"):
        replay_rest_cases(client, MagicMock(), cases[1:], auth_values={}, allow_expiry_wait=True)


def test_replay_checks_untranslatable_mutations_without_http() -> None:
    """Verify local adapter faults without risking an accidental server mutation."""
    client = object.__new__(RestShotgun)
    client.config = MagicMock(convert_datetimes_to_utc=False)
    case = {"label": "mode", "outcome": "error", "fault_type": "RestUntranslatable",
            "message": "REST update does not expose multi_entity_update_modes",
            "request": {"method": "update", "kwargs": {
                "entity_type": "Asset", "entity_id": "<Asset#1>", "data": {"tags": []},
                "multi_entity_update_modes": {"tags": "add"}}}}
    replay_rest_cases(client, MagicMock(), [case], entities={"<Asset#1>": 42})
    nested_fault = {key: value for key, value in case.items() if key not in {"fault_type", "message"}}
    nested_fault["error"] = {"type": case["fault_type"], "message": case["message"]}
    replay_rest_cases(client, MagicMock(), [nested_fault], entities={"<Asset#1>": 42})
    with pytest.raises(AssertionError, match="translation fault differs"):
        replay_rest_cases(client, MagicMock(), [{**case, "message": "unexpected"}],
                          entities={"<Asset#1>": 42})
    missing_mode = copy.deepcopy(case)
    del missing_mode["request"]["kwargs"]["multi_entity_update_modes"]
    with pytest.raises(AssertionError, match="Unexpected REST request"):
        replay_rest_cases(client, MagicMock(), [missing_mode], entities={"<Asset#1>": 42})


def test_replay_checks_raw_rpc_translation_fault_without_http() -> None:
    """Reproduce invalid raw-RPC parameters without sending an HTTP request."""
    client = object.__new__(RestShotgun)
    case = {"label": "missing", "outcome": "error", "fault_type": "RestUntranslatable",
            "message": "REST requires a numeric Project ID in its path",
            "request": {"method": "raw_rpc", "kwargs": {
                "method": "update_project_last_accessed_by_current_user", "params": {}}}}
    replay_rest_cases(client, MagicMock(), [case])
    case["message"] = "wrong"
    with pytest.raises(AssertionError, match="translation fault differs"):
        replay_rest_cases(client, MagicMock(), [case])


def test_replay_checks_untranslatable_text_search_without_http() -> None:
    """Check project-scoped text search and raw RPC translation faults locally."""
    client = object.__new__(RestShotgun)
    cases = [{
        "label": "scope", "outcome": "error", "fault_type": "RestUntranslatable",
        "message": "project_ids has no REST text search translation",
        "request": {"method": "text_search", "kwargs": {
            "text": "synthetic", "entity_types": {"Asset": []}, "project_ids": ["<Project#1>"]}},
    }, {
        "label": "rpc", "outcome": "error", "fault_type": "RestUntranslatable",
        "message": "This operation has no REST translation",
        "request": {"method": "_call_rpc", "kwargs": {"method": "query_display_name_cache", "params": {}}},
    }]
    replay_rest_cases(client, MagicMock(), cases, entities={"<Project#1>": 9})


def test_replay_schema_requirement_update_and_lookup() -> None:
    """Validate shared fields and bind lookup results while updating only owned records."""
    request = {"method": "GET", "path": "/test", "query": [], "content-type": None, "accept": None,
               "authorization_present": True, "body_encoding": "none", "body": None}
    cases = [{"label": "setup", "setup": [
        {"method": "ensure_asset_field", "kwargs": {"name": "sg_fake_sg_footage", "kind": "footage"}},
        {"method": "create", "kwargs": {"entity_type": "Asset", "data": {}},
         "result": {"type": "Asset", "id": "<Asset#1>"}},
        {"method": "update", "kwargs": {"entity_type": "Asset", "entity_id": "<Asset#1>",
                                         "data": {"sg_fake_sg_footage": 165}},
         "result": {"type": "Asset", "id": "<Asset#1>", "sg_fake_sg_footage": "10-05"}},
        {"method": "find_one", "kwargs": {"entity_type": "Icon", "filters": [], "fields": ["name"]},
         "result": {"type": "Icon", "id": "<Icon#2>", "name": "Active"}},
    ], "rest_exchanges": [{"request": request,
                           "response": {"status": 200, "content-type": "application/json", "body": {}}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(200, headers, b"{}")
    setup.schema_field_read.return_value = {"sg_fake_sg_footage": {"data_type": {"value": "footage"}}}
    setup.create.return_value = {"type": "Asset", "id": 9}
    setup.update.return_value = {"type": "Asset", "id": 9, "sg_fake_sg_footage": "10-05"}
    setup.find_one.side_effect = [{"type": "Icon", "id": 12, "name": "Active"}, {"type": "Asset", "id": 9}]
    entities: dict[str, int] = {}
    replay_rest_cases(client, setup, cases, entities=entities)
    assert entities["<Icon#2>"] == 12
    setup.delete.assert_called_once_with("Asset", 9)

    setup.schema_field_read.return_value = {}
    with pytest.raises(ValueError, match="missing or has the wrong type"):
        replay_rest_cases(client, setup, cases)
    with pytest.raises(ValueError, match="update requires an owned record"):
        replay_rest_cases(client, setup, [{**cases[0], "setup": [cases[0]["setup"][2]]}],
                          entities={"<Asset#1>": 9})


def test_replay_revive_restores_cleanup_for_owned_records() -> None:
    """Track a revived setup record without allowing revival of unrelated records."""
    request = {"method": "GET", "path": "/test", "query": [], "content-type": None, "accept": None,
               "authorization_present": True, "body_encoding": "none", "body": None}
    action = {"kwargs": {"entity_type": "Asset", "entity_id": "<Asset#1>"}, "result": True}
    cases = [{"label": "revive", "setup": [
        {"method": "create", "kwargs": {"entity_type": "Asset", "data": {}},
         "result": {"type": "Asset", "id": "<Asset#1>"}},
        {"method": "delete", **action}, {"method": "revive", **action},
    ], "rest_exchanges": [{"request": request,
                           "response": {"status": 200, "content-type": "application/json", "body": {}}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(200, headers, b"{}")
    setup.create.return_value = {"type": "Asset", "id": 9}
    setup.delete.return_value = True
    setup.revive.return_value = True
    replay_rest_cases(client, setup, cases)
    assert setup.delete.call_count == 2
    setup.revive.assert_called_once_with(entity_type="Asset", entity_id=9)
    no_result = copy.deepcopy(cases)
    del no_result[0]["setup"][1]["result"]
    replay_rest_cases(client, setup, no_result)
    setup.delete.return_value = False
    with pytest.raises(AssertionError, match="delete result differs"):
        replay_rest_cases(client, setup, no_result)
    with pytest.raises(ValueError, match="revive requires an owned record"):
        replay_rest_cases(client, setup, [{**cases[0], "setup": [cases[0]["setup"][2]]}],
                          entities={"<Asset#1>": 9})


def test_replay_checks_scoped_search_matches_without_exposing_other_results() -> None:
    """Compare only the recorded synthetic matches from a redacted global search."""
    request = {"method": "POST", "path": "/api/v1.1/entity/_text_search", "query": [],
               "content-type": "application/json", "accept": None, "authorization_present": True,
               "body_encoding": "json", "body": {"text": "ab"}}
    expected = {"type": "Shot", "id": "<Shot#1>", "attributes": {"name": "ab"}}
    case = {"label": "short", "scoped_search_matches": [expected], "rest_exchanges": [{
        "request": request, "response": {"status": 200, "content-type": "application/json", "body": "<site-data>"},
    }]}
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    records = [{"type": "Shot", "id": 9, "attributes": {"name": "ab"}},
               {"type": "Shot", "id": 10, "attributes": {"name": "other"}}]
    client.raw.return_value = RestResponse(200, headers, json.dumps({"data": records}).encode())
    replay_rest_cases(client, MagicMock(), [case], entities={"<Shot#1>": 9})
    client.raw.return_value = RestResponse(200, headers, json.dumps({"data": records[1:]}).encode())
    with pytest.raises(AssertionError, match="body differs"):
        replay_rest_cases(client, MagicMock(), [case], entities={"<Shot#1>": 9})
    with pytest.raises(ValueError, match="unresolved"):
        prepare_rest_request({**request, "body": "<site-data>"}, {})


def test_replay_scopes_navigation_to_owned_projects() -> None:
    """Filter unrelated site projects exactly as the reference capture does."""
    request = {"method": "POST", "path": "/api/v1.1/hierarchy/_expand", "query": [],
               "content-type": "application/json", "accept": None, "authorization_present": True,
               "body_encoding": "json", "body": {"path": "/"}}
    expected_child = {"ref": {"kind": "entity", "value": {"type": "Project", "id": "<Project#1>"}}}
    case = {"label": "root", "scope_navigation_projects": True, "setup": [{
        "method": "create", "kwargs": {"entity_type": "Project", "data": {}},
        "result": {"type": "Project", "id": "<Project#1>"},
    }], "rest_exchanges": [{"request": request, "response": {
        "status": 200, "content-type": "application/json", "body": {"data": {"children": [expected_child]}}}}]}
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    setup.create.return_value = {"type": "Project", "id": 9}
    children = [
        {"ref": {"kind": "entity", "value": {"type": "Project", "id": 10}}},
        {"ref": {"kind": "entity", "value": {"type": "Project", "id": 9}}},
    ]
    client.raw.return_value = RestResponse(200, headers, json.dumps({"data": {"children": children}}).encode())
    replay_rest_cases(client, setup, [case])
    client.raw.return_value = RestResponse(200, headers, json.dumps({"data": {"children": children[:1]}}).encode())
    with pytest.raises(AssertionError, match="body differs"):
        replay_rest_cases(client, setup, [case])


@pytest.mark.parametrize(("field", "link_type"), [("url", "web"), ("local_path", "local")])
def test_replay_cleans_up_url_attachments_before_owner(field: str, link_type: str) -> None:
    """Retire a URL attachment even when its update response does not match."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    setup.create.return_value = {"type": "Asset", "id": 9}
    setup.find_one.return_value = {"id": 1}
    setup.delete.return_value = True
    client.raw.return_value = RestResponse(200, headers, json.dumps({"data": {
        "type": "Asset", "id": 9, "attributes": {"file": {
            "type": "Attachment", "id": 12, "link_type": link_type, field: "https://example.invalid/test",
        }},
    }}).encode())
    case = {"label": "url", "setup": [{
        "method": "create", "kwargs": {"entity_type": "Asset", "data": {}},
        "result": {"type": "Asset", "id": "<Asset#1>"},
    }], "rest_exchanges": [{
        "request": {"method": "PUT", "path": "/api/v1.1/entity/assets/<Asset#1>", "query": [],
                    "content-type": "application/json", "accept": None, "authorization_present": True,
                    "body_encoding": "json", "body": {"file": {field: "<origin>/test"}}},
        "response": {"status": 200, "content-type": "application/json", "body": {"wrong": True}},
    }]}
    with pytest.raises(AssertionError, match="body differs"):
        replay_rest_cases(client, setup, [case], substitutions={"<origin>": "https://example.invalid"})
    assert [call.args for call in setup.delete.call_args_list] == [("Attachment", 12), ("Asset", 9)]


def test_replay_upload_bytes_uses_fresh_signature_and_cleans_attachment() -> None:
    """Replay the recorded upload flow with fresh signed data and owned cleanup."""
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    setup.create.return_value = {"type": "Note", "id": 9}
    setup.find_one.return_value = {"id": 9}
    setup.find.return_value = []
    setup.delete.return_value = True
    upload_id = "12345678-1234-1234-1234-123456789abc"
    url = "https://example.invalid/api/v1.1/entity/notes/9/_upload?signature=fresh&expiration=123"
    responses = [{"data": []}, {"data": {"timestamp": "2026-01-02T03:04:05Z"}, "links": {"upload": url}},
                 {"data": {"upload_id": upload_id}}, {}, {"data": [{"type": "Attachment", "id": 12}]}]
    client.raw.side_effect = [RestResponse(200, headers, json.dumps(body).encode()) for body in responses]
    upload_path = "/api/v1.1/entity/notes/<Note#1>/_upload"

    def exchange(method: str, path: str, body: object, expected: object, query: list | None = None) -> dict:
        """Create a recorded upload exchange with its expected response."""
        encoding = "bytes" if isinstance(body, bytes) else "none" if body is None else "json"
        payload = {"bytes_sha256": hashlib.sha256(body).hexdigest(), "length": len(body)} if isinstance(body, bytes) else body
        return {"request": {"method": method, "path": path, "query": query or [], "content-type": None,
                            "accept": None, "authorization_present": True, "body_encoding": encoding, "body": payload},
                "response": {"status": 200, "content-type": "application/json", "body": expected}}

    search = "/api/v1.1/entity/attachments/_search"
    exchanges = [
        exchange("POST", search, {}, {"data": []}),
        exchange("GET", upload_path, None, {"data": {"timestamp": "<datetime:iso>"},
                 "links": {"upload": "<origin>/api/v1.1/entity/notes/<Note#1>/_upload?signature=%3Csignature%3E&expiration=%3Cexpiration%3E"}}),
        exchange("PUT", upload_path, b"content", {"data": {"upload_id": "<uuid>"}},
                 [("signature", "<signature>"), ("expiration", "<expiration>")]),
        exchange("POST", upload_path, {"upload_info": {}}, {}),
        exchange("POST", search, {}, {"data": [{"type": "Attachment", "id": "<Attachment#2>"}]}),
    ]
    case = {"label": "upload", "setup": [
        {"method": "create", "kwargs": {"entity_type": "Note", "data": {}},
         "result": {"type": "Note", "id": "<Note#1>"}},
        {"method": "rest_upload_bytes",
         "kwargs": {"entity_type": "Note", "entity_id": "<Note#1>", "content": b"content"},
         "result": {"type": "Attachment", "id": "<Attachment#2>"}, "rest_exchanges": exchanges},
    ], "rest_exchanges": [exchange("POST", search, {}, {"data": [{"type": "Attachment", "id": "<Attachment#2>"}]})]}
    client.raw.side_effect = [
        *client.raw.side_effect, RestResponse(200, headers, json.dumps(responses[-1]).encode()),
    ]
    replay_rest_cases(client, setup, [case])
    assert dict(client.raw.call_args_list[2].kwargs["query"]) == {"signature": "fresh", "expiration": "123"}
    assert json.loads(client.raw.call_args_list[3].kwargs["body"])["upload_info"]["upload_id"] == upload_id
    assert [call.args for call in setup.delete.call_args_list] == [("Attachment", 12), ("Note", 9)]
    bad_case = copy.deepcopy(case)
    bad_case["setup"][1]["kwargs"]["content"] = b"changed"
    setup.reset_mock()
    client.raw.side_effect = [RestResponse(200, headers, json.dumps(body).encode()) for body in responses]
    with pytest.raises(ValueError, match="does not match replay bytes"):
        replay_rest_cases(client, setup, [bad_case])
    setup.delete.assert_called_once_with("Note", 9)


@pytest.mark.parametrize("match", [True, False])
def test_replay_embedded_rest_create_cleans_up_on_response_mismatch(match: bool) -> None:
    """Replay setup exchanges and retire the created record even if comparison fails."""
    request = {"method": "GET", "path": "/api/v1.1/schema/tasks/fields", "query": [],
               "content-type": None, "accept": None, "authorization_present": True,
               "body_encoding": "none", "body": None}
    action = {
        "method": "rest_create", "kwargs": {"entity_type": "Task", "data": {"content": "synthetic"}},
        "result": {"type": "Task", "id": "<Task#1>"},
        "rest_exchanges": [
            {"request": request, "response": {
                "status": 200, "content-type": "application/json", "body": "<site-data>"}},
            {"request": {**request, "method": "POST", "path": "/api/v1.1/entity/tasks",
                         "body_encoding": "json", "content-type": "application/json",
                         "body": {"content": "synthetic"}},
             "response": {"status": 201, "content-type": "application/json",
                          "body": {"data": {"type": "Task", "id": "<Task#1>", "content": "synthetic"}}}},
        ],
    }
    cases = [{"label": "observe", "setup": [action], "rest_exchanges": [{
        "request": {**request, "path": "/api/v1.1/entity/tasks/<Task#1>"},
        "response": {"status": 200, "content-type": "application/json", "body": {}},
    }]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    content = "synthetic" if match else "unexpected"
    client.raw.side_effect = [
        RestResponse(200, headers, b"{}"),
        RestResponse(201, headers, json.dumps({"data": {"type": "Task", "id": 9, "content": content}}).encode()),
        RestResponse(200, headers, b"{}"),
    ]
    if match:
        replay_rest_cases(client, setup, cases)
        assert client.raw.call_args.kwargs["path"] == "/api/v1.1/entity/tasks/9"
    else:
        with pytest.raises(AssertionError, match="REST response body differs"):
            replay_rest_cases(client, setup, cases)
    setup.delete.assert_called_once_with("Task", 9)


@pytest.mark.parametrize("match", [True, False])
def test_replay_case_create_is_retired_even_if_comparison_fails(match: bool) -> None:
    """Track records created by observed cases before response comparison."""
    request = {"method": "POST", "path": "/api/v1.1/entity/assets", "query": [],
               "content-type": "application/json", "accept": None, "authorization_present": True,
               "body_encoding": "json", "body": {"code": "synthetic"}}
    cases = [{"label": "create", "rest_exchanges": [{"request": request, "response": {
        "status": 201, "content-type": "application/json",
        "body": {"data": {"type": "Asset", "id": "<Asset#1>", "attributes": {"code": "synthetic"}}},
    }}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(201, headers, json.dumps({"data": {
        "type": "Asset", "id": 9, "attributes": {"code": "synthetic" if match else "unexpected"},
    }}).encode())
    if match:
        replay_rest_cases(client, setup, cases)
    else:
        with pytest.raises(AssertionError, match="REST response body differs"):
            replay_rest_cases(client, setup, cases)
    setup.delete.assert_called_once_with("Asset", 9)


def test_replay_cleans_up_unexpected_successful_create() -> None:
    """Clean up a record even when the captured request was expected to fail."""
    request = {"method": "POST", "path": "/api/v1.1/entity/assets", "query": [],
               "content-type": "application/json", "accept": None, "authorization_present": True,
               "body_encoding": "json", "body": {"code": "synthetic"}}
    cases = [{"label": "create", "rest_exchanges": [{"request": request, "response": {
        "status": 400, "content-type": "application/json", "body": {}}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(201, headers, b'{"data":{"type":"Asset","id":9}}')
    with pytest.raises(AssertionError, match="REST status differs"):
        replay_rest_cases(client, setup, cases)
    setup.delete.assert_called_once_with("Asset", 9)


def test_replay_page_setting_requires_owned_page_and_retires_its_parent() -> None:
    """Keep non-retirable PageSettings scoped to a Page that replay will retire."""
    request = {"method": "POST", "path": "/api/v1.1/entity/page_settings", "query": [],
               "content-type": "application/json", "accept": None, "authorization_present": True,
               "body_encoding": "json", "body": {"page": {"type": "Page", "id": "<Page#1>"}}}
    cases = [{"label": "setting", "setup": [{
        "method": "create", "kwargs": {"entity_type": "Page", "data": {}},
        "result": {"type": "Page", "id": "<Page#1>"},
    }], "rest_exchanges": [{"request": request, "response": {
        "status": 201, "content-type": "application/json",
        "body": {"data": {"type": "PageSetting", "id": "<PageSetting#2>"}}}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(201, headers, b'{"data":{"type":"PageSetting","id":12}}')
    setup.create.return_value = {"type": "Page", "id": 9}
    replay_rest_cases(client, setup, cases)
    setup.delete.assert_called_once_with("Page", 9)
    with pytest.raises(ValueError, match="requires a replay-owned Page"):
        replay_rest_cases(client, setup, [{**cases[0], "setup": []}], entities={"<Page#1>": 9})


def test_replay_batch_cleans_up_only_new_records_even_on_mismatch() -> None:
    """Track batch creates without treating updated existing records as owned."""
    request = {"method": "POST", "path": "/api/v1.1/entity/_batch", "query": [],
               "content-type": "application/json", "accept": None, "authorization_present": True,
               "body_encoding": "json", "body": {"requests": [
                   {"request_type": "update", "entity": "Asset", "record_id": "<Asset#1>", "data": {}},
                   {"request_type": "create", "entity": "Note", "data": {"subject": "synthetic"}},
               ]}}
    expected = {"data": [
        {"data": {"type": "Asset", "id": "<Asset#1>"}},
        {"data": {"type": "Note", "id": "<Note#2>", "attributes": {"subject": "synthetic"}}},
    ]}
    cases = [{"label": "batch", "rest_exchanges": [{"request": request, "response": {
        "status": 200, "content-type": "application/json", "body": expected}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    actual = {"data": [
        {"data": {"type": "Asset", "id": 9}},
        {"data": {"type": "Note", "id": 12, "attributes": {"subject": "unexpected"}}},
    ]}
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(200, headers, json.dumps(actual).encode())
    with pytest.raises(AssertionError, match="REST response body differs"):
        replay_rest_cases(client, setup, cases, entities={"<Asset#1>": 9})
    setup.delete.assert_called_once_with("Note", 12)


def test_replay_cleanup_skips_records_already_removed_by_cascades() -> None:
    """Avoid a second deletion when the source has removed a synthetic record."""
    request = {"method": "GET", "path": "/test", "query": [], "content-type": None, "accept": None,
               "authorization_present": True, "body_encoding": "none", "body": None}
    cases = [{"label": "case", "setup": [{
        "method": "create", "kwargs": {"entity_type": "TaskDependency", "data": {}},
        "result": {"type": "TaskDependency", "id": "<TaskDependency#1>"},
    }], "rest_exchanges": [{"request": request,
                           "response": {"status": 200, "content-type": "application/json", "body": {}}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(200, headers, b"{}")
    setup.create.return_value = {"type": "TaskDependency", "id": 9}
    setup.find_one.return_value = None
    replay_rest_cases(client, setup, cases)
    setup.find_one.assert_called_once_with(
        "TaskDependency", [["id", "is", 9]], ["id"], include_archived_projects=True,
    )
    setup.delete.assert_not_called()


@pytest.mark.parametrize("match", [True, False])
def test_replay_cases_retires_owned_setup_even_on_failure(match: bool) -> None:
    """Always clean up replay-created records, including after a response mismatch."""
    request = {"method": "GET", "path": "/api/v1.1/entity/projects/<Project#1>", "query": [],
               "content-type": None, "accept": None, "authorization_present": True,
               "body_encoding": "none", "body": None}
    expected = {"status": 200, "content-type": "application/json",
                "body": {"data": {"type": "Project", "id": "<Project#1>"}}}
    cases = [{
        "label": "project", "setup": [{"method": "create",
            "kwargs": {"entity_type": "Project", "data": {"name": "synthetic-<uuid>"}},
            "result": {"type": "Project", "id": "<Project#1>"}}],
        "rest_exchanges": [{"request": request, "response": expected}],
        "teardown": [{"method": "rest_exchanges", "kwargs": {}, "rest_exchanges": [{
            "request": {**request, "method": "DELETE"},
            "response": {"status": 200, "content-type": "application/json", "body": {}},
        }]}],
    }]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    client.raw.side_effect = [
        RestResponse(200 if match else 404, headers, b'{"data":{"type":"Project","id":9}}'),
        RestResponse(200, headers, b"{}"),
    ]
    setup = MagicMock()
    setup.create.return_value = {"type": "Project", "id": 9}
    if match:
        replay_rest_cases(client, setup, cases, substitutions={"<uuid>": "synthetic"})
        assert client.raw.call_args.kwargs["path"] == "/api/v1.1/entity/projects/9"
        setup.delete.assert_not_called()
    else:
        with pytest.raises(AssertionError, match="project: REST status differs"):
            replay_rest_cases(client, setup, cases, substitutions={"<uuid>": "synthetic"})
        setup.delete.assert_called_once_with("Project", 9)


def test_replay_cases_binds_synthetic_login_and_session_before_retirement() -> None:
    """Replay dependent authentication setup and avoid retiring the same user twice."""
    request = {"method": "POST", "path": "/api/v1.1/auth/access_token", "query": [],
               "content-type": "application/x-www-form-urlencoded", "accept": None,
               "authorization_present": False, "body_encoding": "form",
               "body": [["username", "<private>"], ["session_token", "<private>"]]}
    exchange = {"request": request,
                "response": {"status": 200, "content-type": "application/json", "body": {}}}
    cases = [{
        "label": "grant", "setup": [
            {"method": "create", "kwargs": {"entity_type": "HumanUser",
                                            "data": {"login": "synthetic-<uuid>"}},
             "result": {"type": "HumanUser", "id": "<HumanUser#1>"},
             "bindings": {"login": "<sudo_login>"}},
            {"method": "get_session_token", "kwargs": {}, "result": "<session_token>"},
        ],
        "bindings": {"form": {"username": "<sudo_login>", "session_token": "<session_token>"}},
        "rest_exchanges": [exchange],
    }, {
        "label": "retired", "setup": [{
            "method": "delete", "kwargs": {"entity_type": "HumanUser", "entity_id": "<HumanUser#1>"},
            "result": True,
        }], "rest_exchanges": [exchange],
        "bindings": {"form": {"username": "<sudo_login>", "session_token": "<session_token>"}},
    }]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    client.raw.side_effect = [RestResponse(200, headers, b"{}"), RestResponse(200, headers, b"{}")]
    setup = MagicMock()
    setup.create.return_value = {"type": "HumanUser", "id": 9}
    setup.get_session_token.return_value = "synthetic-session"
    setup.delete.return_value = True
    values: dict[str, str] = {}
    replay_rest_cases(client, setup, cases, auth_values=values, substitutions={"<uuid>": "synthetic"})
    assert values == {"<sudo_login>": "synthetic-synthetic", "<session_token>": "synthetic-session"}
    assert client.raw.call_args.kwargs["body"] == b"username=synthetic-synthetic&session_token=synthetic-session"
    setup.delete.assert_called_once_with(entity_type="HumanUser", entity_id=9)


def test_jwt_claim_shapes_omit_claim_values() -> None:
    """Compare token structure without retaining claim data."""
    payload = base64.urlsafe_b64encode(b'{"sub":"private","scope":["example"],"exp":123}').rstrip(b"=").decode()
    assert jwt_claim_shapes(f"e30.{payload}.signature") == {
        "claims": "<claims:exp,scope,sub>",
        "shape": {"exp": "int", "scope": ["str"], "sub": "str"},
    }


def test_replay_interventions_run_between_exchanges() -> None:
    """Apply state changes at the recorded exchange boundary."""
    request = {"method": "GET", "path": "/test", "query": [], "content-type": None, "accept": None,
               "authorization_present": True, "body_encoding": "none", "body": None}
    exchange = {"request": request, "response": {"status": 200, "content-type": "application/json", "body": {}}}
    cases = [{"label": "interleaved", "rest_exchanges": [exchange, exchange], "interventions": [{
        "before_exchange": 1, "action": {"method": "create",
            "kwargs": {"entity_type": "Asset", "data": {"code": "synthetic"}},
            "result": {"type": "Asset", "id": "<Asset#1>"}},
    }]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    events = []
    client, setup = MagicMock(), MagicMock()
    client.raw.side_effect = lambda **kwargs: (events.append("request"), RestResponse(200, headers, b"{}"))[1]
    setup.create.side_effect = lambda **kwargs: (events.append("create"), {"type": "Asset", "id": 9})[1]
    setup.delete.side_effect = lambda *args: events.append("cleanup")
    replay_rest_cases(client, setup, cases)
    assert events == ["request", "create", "request", "cleanup"]


def test_replay_upload_uses_synthetic_bytes_and_removes_temporary_file() -> None:
    """Upload only recorded synthetic bytes and clean their temporary file."""
    request = {"method": "GET", "path": "/test", "query": [], "content-type": None, "accept": None,
               "authorization_present": True, "body_encoding": "none", "body": None}
    cases = [{"label": "upload", "setup": [{
        "method": "create", "kwargs": {"entity_type": "Asset", "data": {"code": "synthetic"}},
        "result": {"type": "Asset", "id": "<Asset#1>"},
    }, {
        "method": "upload", "kwargs": {"entity_type": "Asset", "entity_id": "<Asset#1>", "field_name": "image"},
        "file": {"name": "synthetic.txt", "bytes": b"synthetic"},
        "result": {"type": "Attachment", "id": "<Attachment#2>"},
    }], "rest_exchanges": [{"request": request,
                           "response": {"status": 200, "content-type": "application/json", "body": {}}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(200, headers, b"{}")
    setup.create.return_value = {"type": "Asset", "id": 9}
    paths = []

    def upload(**kwargs: object) -> int:
        """Check the temporary payload while the upload is active."""
        path = Path(str(kwargs["path"]))
        assert path.read_bytes() == b"synthetic"
        paths.append(path)
        return 12

    client.upload.side_effect = upload
    replay_rest_cases(client, setup, cases)
    assert not paths[0].exists()
    assert [call.args for call in setup.delete.call_args_list] == [("Attachment", 12), ("Asset", 9)]


def test_replay_thumbnail_upload_retires_owned_record_on_failure() -> None:
    """Create thumbnails from synthetic files and clean up when a later request fails."""
    request = {"method": "GET", "path": "/test", "query": [], "content-type": None, "accept": None,
               "authorization_present": True, "body_encoding": "none", "body": None}
    cases = [{"label": "thumbnail", "setup": [
        {"method": "create", "kwargs": {"entity_type": "Asset", "data": {}},
         "result": {"type": "Asset", "id": "<Asset#1>"}},
        {"method": "upload_thumbnail", "kwargs": {"entity_type": "Asset", "entity_id": "<Asset#1>"},
         "file": {"name": "synthetic.png", "bytes": b"synthetic"}},
    ], "rest_exchanges": [{"request": request,
                           "response": {"status": 200, "content-type": "application/json", "body": {}}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(400, headers, b"{}")
    setup.create.return_value = {"type": "Asset", "id": 9}
    setup.find.return_value = [{"type": "Attachment", "id": 12}]
    paths = []

    def upload(**kwargs: object) -> None:
        """Check that the temporary file contains the recorded payload."""
        path = Path(str(kwargs["path"]))
        assert path.read_bytes() == b"synthetic"
        paths.append(path)

    setup.upload_thumbnail.side_effect = upload
    with pytest.raises(AssertionError, match="REST status differs"):
        replay_rest_cases(client, setup, cases)
    assert not paths[0].exists()
    assert [call.args for call in setup.delete.call_args_list] == [("Attachment", 12), ("Asset", 9)]
    with pytest.raises(ValueError, match="upload requires an owned record"):
        replay_rest_cases(client, setup, [{**cases[0], "setup": cases[0]["setup"][1:]}],
                          entities={"<Asset#1>": 9})


def test_replay_signed_upload_binds_actual_signature_and_upload_info() -> None:
    """Use each initiation's live signature and transfer ID in later requests."""
    base = {"query": [], "content-type": None, "accept": None, "authorization_present": True,
            "body_encoding": "none", "body": None}
    request = {"method": "GET", "path": "/api/v1.1/upload/_upload", **base}
    start = {"request": request, "response": {"status": 200, "content-type": "application/json", "body": {
        "data": {"timestamp": "<datetime:iso>", "upload_id": None},
        "links": {"upload": "<origin>/api/v1.1/upload?signature=%3Csignature%3E&expiration=%3Cexpiration%3E"},
    }}}
    content = b"synthetic"
    transfer_request = {**request, "method": "PUT", "path": "/api/v1.1/upload",
                        "query": [("signature", "<signature>"), ("expiration", "<expiration>")],
                        "content-type": "application/octet-stream", "body_encoding": "bytes",
                        "body": {"bytes_sha256": hashlib.sha256(content).hexdigest(), "length": len(content)}}
    invalid = {"request": transfer_request,
               "response": {"status": 400, "content-type": "application/json", "body": {}}}
    transfer = {"request": transfer_request, "response": {
        "status": 200, "content-type": "application/json", "body": {"data": {"upload_id": "<uuid>"}},
    }}
    completion = {"request": {**request, "method": "POST", "content-type": "application/json",
                               "body_encoding": "json", "body": {
                                   "upload_info": {"timestamp": "<datetime:iso>", "upload_id": "<uuid>"},
                               }},
                  "response": {"status": 200, "content-type": "application/json", "body": {}}}
    cases = [
        {"label": "start", "rest_exchanges": [start], "upload_binding": {"capture": "start"}},
        {"label": "invalid", "rest_exchanges": [invalid], "body_bytes": content,
         "upload_binding": {"query_overrides": {"signature": "invalid"}}},
        {"label": "transfer", "rest_exchanges": [transfer], "body_bytes": content,
         "upload_binding": {"capture": "transfer"}},
        {"label": "complete", "rest_exchanges": [completion], "upload_binding": {"apply_upload_info": True}},
    ]
    headers = Message()
    headers["Content-Type"] = "application/json"
    timestamp = "2026-03-01T10:00:00Z"
    upload_id = "12345678-1234-1234-1234-123456789abc"
    client = MagicMock()
    client.raw.side_effect = [
        RestResponse(200, headers, json.dumps({"data": {"timestamp": timestamp, "upload_id": None},
                     "links": {"upload": "https://example.invalid/api/v1.1/upload?signature=valid&expiration=42"}}).encode()),
        RestResponse(400, headers, b"{}"),
        RestResponse(200, headers, json.dumps({"data": {"upload_id": upload_id}}).encode()),
        RestResponse(200, headers, b"{}"),
    ]
    replay_rest_cases(client, MagicMock(), cases)
    assert client.raw.call_args_list[1].kwargs["query"] == [("signature", "invalid"), ("expiration", "42")]
    assert client.raw.call_args_list[2].kwargs["query"] == [("signature", "valid"), ("expiration", "42")]
    assert json.loads(client.raw.call_args_list[3].kwargs["body"])["upload_info"] == {
        "timestamp": timestamp, "upload_id": upload_id,
    }
    retry = copy.deepcopy(cases)
    retry[0]["setup"] = [{"method": "create", "kwargs": {"entity_type": "Asset", "data": {"code": "synthetic"}},
                           "result": {"type": "Asset", "id": "<Asset#1>"}}]
    retry[3]["rest_exchanges"][0]["request"]["path"] = (
        "/api/v1.1/entity/assets/<Asset#1>/sg_creative_brief/_upload"
    )
    retry.append({"label": "failure", "rest_exchanges": [{
        "request": request, "response": {"status": 201, "content-type": "application/json", "body": {}},
    }]})
    client.raw.side_effect = [
        RestResponse(200, headers, json.dumps({"data": {"timestamp": timestamp, "upload_id": None},
                     "links": {"upload": "https://example.invalid/api/v1.1/upload?signature=valid&expiration=42"}}).encode()),
        RestResponse(400, headers, b"{}"),
        RestResponse(200, headers, json.dumps({"data": {"upload_id": upload_id}}).encode()),
        RestResponse(200, headers, b"{}"), RestResponse(400, headers, b"{}"),
    ]
    setup = MagicMock()
    setup.create.return_value = {"type": "Asset", "id": 9}
    setup.find.return_value = [{"type": "Attachment", "id": 123}]
    with pytest.raises(AssertionError, match="failure: REST status differs"):
        replay_rest_cases(client, setup, retry)
    setup.delete.assert_any_call("Attachment", 123)
    setup.delete.assert_any_call("Asset", 9)


def test_replay_cleans_owned_calendar_rules_after_failure() -> None:
    """Retire synthetic workday rules before their replay-owned project on failure."""
    request = {"method": "PUT", "path": "/api/v1.1/schedule/work_day_rules", "query": [],
               "content-type": "application/json", "accept": None, "authorization_present": True,
               "body_encoding": "json", "body": {"project_id": "<Project#1>"}}
    cases = [{
        "label": "schedule", "setup": [{"method": "create",
            "kwargs": {"entity_type": "Project", "data": {"name": "synthetic"}},
            "result": {"type": "Project", "id": "<Project#1>"}}],
        "rest_exchanges": [{"request": request,
                            "response": {"status": 201, "content-type": "application/json", "body": {}}}],
    }]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = RestResponse(400, headers, b"{}")
    setup.create.return_value = {"type": "Project", "id": 9}
    setup.find.return_value = [{"type": "WorkDayRule", "id": 12}]
    with pytest.raises(AssertionError, match="schedule: REST status differs"):
        replay_rest_cases(client, setup, cases)
    assert [call.args for call in setup.delete.call_args_list] == [("WorkDayRule", 12), ("Project", 9)]
    setup.find.assert_called_once_with("WorkDayRule", [["project", "is", {"type": "Project", "id": 9}]], ["id"])


def test_replay_validates_observations_for_redacted_site_data() -> None:
    """Check safe info metadata even when the response body itself is redacted."""
    request = {"method": "GET", "path": "/api/v1.1", "query": [], "content-type": None, "accept": None,
               "authorization_present": True, "body_encoding": "none", "body": None}
    cases = [{"label": "info", "keys": ["api_version", "version"], "api_version": "1.1",
              "rest_exchanges": [{"request": request,
                                  "response": {"status": 200, "content-type": "application/json",
                                               "body": "<site-data>"}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    client.raw.return_value = RestResponse(200, headers, b'{"data":{"api_version":"1.1","version":"synthetic"}}')
    replay_rest_cases(client, MagicMock(), cases)
    client.raw.return_value = RestResponse(200, headers, b'{"data":{"api_version":"1.1"}}')
    with pytest.raises(AssertionError, match="info observation differs"):
        replay_rest_cases(client, MagicMock(), cases)


def test_replay_checks_entity_links_without_retaining_site_records() -> None:
    """Validate any available record's canonical plural in a redacted probe."""
    request = {"method": "GET", "path": "/api/v1.1/entity/assets", "query": [],
               "content-type": None, "accept": None, "authorization_present": True,
               "body_encoding": "none", "body": None}
    cases = [{"entity_type": "Asset", "has_record": False, "matches": None,
              "rest_exchanges": [{"request": request,
                                  "response": {"status": 200, "content-type": "application/json",
                                               "body": "<site-data>"}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client = MagicMock()
    client.raw.return_value = RestResponse(
        200, headers, b'{"data":[{"links":{"self":"https://example.invalid/api/v1.1/entity/assets/42"}}]}',
    )
    replay_rest_cases(client, MagicMock(), cases)
    client.raw.return_value = RestResponse(
        200, headers, b'{"data":[{"links":{"self":"https://example.invalid/api/v1.1/entity/asset/42"}}]}',
    )
    with pytest.raises(AssertionError, match="unexpected plural"):
        replay_rest_cases(client, MagicMock(), cases)


def test_replay_schema_cleanup_tracks_creation_and_retirement() -> None:
    """Retire only the expected synthetic field, and avoid deleting it twice."""
    suffix = "123456789abc"
    name = "sg_synthetic_rest_schema_fsg" + suffix
    request = {"method": "POST", "path": "/api/v1.1/schema/assets/fields", "query": [],
               "content-type": "application/json", "accept": None, "authorization_present": True,
               "body_encoding": "json", "body": {}}
    case = {"label": "create", "schema_binding": {
        "entity_type": "Asset", "name_prefix": "sg_synthetic_rest_schema_fsg",
    }, "rest_exchanges": [{"request": request, "response": {
        "status": 201, "content-type": "application/json",
        "body": {"links": {"self": "/api/v1.1/schema/assets/fields/sg_synthetic_rest_schema_fsg<uuid>"}},
    }}]}
    headers = Message()
    headers["Content-Type"] = "application/json"
    created = RestResponse(201, headers, json.dumps({"links": {
        "self": f"/api/v1.1/schema/assets/fields/{name}",
    }}).encode())
    client, setup = MagicMock(), MagicMock()
    client.raw.return_value = created
    replay_rest_cases(client, setup, [case], substitutions={"<uuid>": suffix})
    setup.schema_field_delete.assert_called_once_with("Asset", name)

    deleted_case = {"label": "delete", "rest_exchanges": [{
        "request": {**request, "method": "DELETE",
                    "path": "/api/v1.1/schema/assets/fields/sg_synthetic_rest_schema_fsg<uuid>"},
        "response": {"status": 999, "content-type": "application/json", "body": {}},
    }]}
    setup.reset_mock()
    client.raw.side_effect = [created, RestResponse(200, headers, b"{}")]
    with pytest.raises(AssertionError, match="delete: REST status differs"):
        replay_rest_cases(client, setup, [case, deleted_case], substitutions={"<uuid>": suffix})
    setup.schema_field_delete.assert_not_called()


@pytest.mark.parametrize("match", [True, False])
def test_replay_restores_custom_entity_preference_on_exit(match: bool) -> None:
    """Restore the disposable custom type's flag even when replay fails."""
    flag = "use_custom_entity01s"
    state = {flag: "no"}
    changes = []

    def open_request(request: object) -> io.BytesIO:
        """Emulate preference reads and writes without contacting a site."""
        data = request.data
        if data is not None:
            values = parse_qs(data.decode())
            state[flag] = values[flag][0]
            changes.append(state[flag])
            return io.BytesIO(b"{}")
        return io.BytesIO(json.dumps({"prefs": {flag: {"value": state[flag]}}}).encode())

    request = {"method": "GET", "path": "/api/v1.1/schema/custom_entity01s", "query": [],
               "content-type": None, "accept": None, "authorization_present": True,
               "body_encoding": "none", "body": None}
    cases = [{"label": "custom", "setup": [{
        "method": "set_site_preference", "kwargs": {"name": flag, "value": "yes"},
    }], "rest_exchanges": [{"request": request,
                           "response": {"status": 200, "content-type": "application/json", "body": {}}}],
        "teardown": [{"method": "set_site_preference", "kwargs": {"name": flag, "value": "no"}}]}]
    headers = Message()
    headers["Content-Type"] = "application/json"
    client, setup = MagicMock(), MagicMock()
    client.base_url = "https://example.invalid"
    client._ssl_context = None
    client.raw.return_value = RestResponse(200 if match else 400, headers, b"{}")
    setup.get_session_token.return_value = "synthetic-session"
    setup.find.return_value = []
    opener = MagicMock()
    opener.open.side_effect = open_request
    with patch("rest_reference.build_opener", return_value=opener):
        if match:
            replay_rest_cases(client, setup, cases)
        else:
            with pytest.raises(AssertionError, match="custom: REST status differs"):
                replay_rest_cases(client, setup, cases)
    assert state[flag] == "no"
    assert changes == ["yes", "no"]


def test_entity_response_bindings_support_batch_and_reject_conflicts() -> None:
    """Learn created IDs from typed nested records without overwriting prior bindings."""
    expected = {"data": [{"data": {"type": "Asset", "id": "<Asset#1>"}}]}
    entities = {}
    bind_entity_results(expected, {"data": [{"data": {"type": "Asset", "id": 42}}]}, entities)
    assert entities == {"<Asset#1>": 42}
    with pytest.raises(ValueError, match="Conflicting response identity"):
        bind_entity_results(expected, {"data": [{"data": {"type": "Asset", "id": 43}}]}, entities)
    with pytest.raises(ValueError, match="Invalid response identity"):
        bind_entity_results(expected, {"data": [{"data": {"type": "Shot", "id": 42}}]}, entities)
    assert entities == {"<Asset#1>": 42}


def test_activity_update_bindings_use_update_shape() -> None:
    """Bind activity IDs even though activity updates have no entity type field."""
    expected = {"updates": [{"id": "<ActivityUpdate#0>", "update_type": "change"}]}
    entities = {}
    bind_entity_results(expected, {"updates": [{"id": 71, "update_type": "change"}]}, entities)
    assert entities == {"<ActivityUpdate#0>": 71}
    with pytest.raises(ValueError, match="Invalid response identity"):
        bind_entity_results(expected, {"updates": [{"id": 71, "update_type": "other"}]}, entities)
    validate_entity_dependencies([{
        "label": "snapshot",
        "setup": [{"kwargs": {}, "result": expected}],
        "rest_exchanges": [{
            "request": {"query": [("max_id", "<ActivityUpdate#0>")]},
            "response": {"status": 200, "body": {}},
        }],
    }])


def test_static_entity_dependency_check() -> None:
    """Require setup and created responses to precede requests that use their IDs."""
    cases = [{
        "label": "create",
        "setup": [{"kwargs": {}, "result": {"type": "Project", "id": "<Project#0>"}}],
        "rest_exchanges": [{
            "request": {"path": "/entity/assets", "body": {"project": {"id": "<Project#0>"}}},
            "response": {"status": 201, "body": {"data": {"type": "Asset", "id": "<Asset#1>"}}},
        }],
    }, {
        "label": "read",
        "rest_exchanges": [{
            "request": {"path": "/entity/assets/<Asset#1>"},
            "response": {"status": 200, "body": {}},
        }],
    }]
    validate_entity_dependencies(cases)
    with pytest.raises(ValueError, match="read: Missing entity binding"):
        validate_entity_dependencies(cases[1:])
    validate_entity_dependencies(cases[1:], {"<Asset#1>": 42})
    validate_entity_dependencies([{"label": "legacy", "setup": {"observation": True}}],
                                 legacy_observations=True)
    validate_entity_dependencies([{"label": "legacy", "setup": [{"splits": []}]}],
                                 legacy_observations=True)
    with pytest.raises(ValueError, match="Invalid replay setup"):
        validate_entity_dependencies([{"label": "bad", "setup": "not a setup list"}])
    with pytest.raises(ValueError, match="Missing entity binding"):
        validate_entity_dependencies([{
            "label": "teardown", "teardown": [{"kwargs": {"entity_id": "<Task#2>"}}],
        }])
    with pytest.raises(ValueError, match="untranslatable: Missing entity binding"):
        validate_entity_dependencies([{
            "label": "untranslatable", "request": {"kwargs": {"entity_id": "<Task#2>"}},
        }])


def test_static_entity_dependencies_include_interventions() -> None:
    """Resolve a record created by RPC between two recorded REST exchanges."""
    case = {
        "label": "intervention",
        "interventions": [{
            "before_exchange": 1,
            "action": {"kwargs": {}, "result": {"type": "WorkDayRule", "id": "<WorkDayRule#1>"}},
        }],
        "rest_exchanges": [
            {"request": {"path": "/entity/work_day_rules"}, "response": {"status": 400}},
            {"request": {"path": "/entity/work_day_rules/<WorkDayRule#1>"}, "response": {"status": 400}},
        ],
    }
    validate_entity_dependencies([case])
    case["interventions"][0]["before_exchange"] = 2
    with pytest.raises(ValueError, match="Missing entity binding"):
        validate_entity_dependencies([case])


def test_static_entity_dependencies_track_thumbnail_events() -> None:
    """Require thumbnail IDs in requests to follow their image event."""
    event = {"label": "event", "rest_exchanges": [{
        "request": {"path": "/entity/event_log_entries"},
        "response": {"status": 200, "body": {"type": "attribute_change",
                     "field_data_type": "image", "new_value": "<Thumbnail#1>"}},
    }]}
    image = {"label": "image", "rest_exchanges": [{
        "request": {"path": "/thumbnail/api_image/<Thumbnail#1>"},
        "response": {"status": 200, "body": None},
    }]}
    validate_entity_dependencies([event, image])
    with pytest.raises(ValueError, match="Missing entity binding"):
        validate_entity_dependencies([image])


def test_static_entity_dependencies_check_setup_exchanges() -> None:
    """Validate embedded setup requests before binding their resulting identities."""
    action = {
        "kwargs": {},
        "rest_exchanges": [{
            "request": {"path": "/entity/assets/<Asset#0>"},
            "response": {"status": 200, "body": {"type": "Asset", "id": "<Asset#0>"}},
        }],
        "result": {"type": "Asset", "id": "<Asset#0>"},
    }
    with pytest.raises(ValueError, match="Missing entity binding"):
        validate_entity_dependencies([{"label": "setup", "setup": [action]}])
    validate_entity_dependencies([{"label": "setup", "setup": [action]}], {"<Asset#0>": 1})
