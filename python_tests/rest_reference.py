"""Helpers for checking captured REST exchanges against the reference spec."""

from __future__ import annotations

import base64
import copy
import hashlib
import json
import re
import time
from collections.abc import Callable, Iterator
from contextlib import ExitStack
from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.parse import parse_qsl, unquote, urlencode, urlsplit
from urllib.request import HTTPSHandler, Request, build_opener
from uuid import uuid4

from scripts.capture_shotgun_queries import (
    URL_TEMPLATE_VALUE_FIELDS, URL_TEMPLATES, CaptureRequestTrace, RawRpcRecorder,
    normalize_export_csv_ids, retire_rest_seed_record, scope_navigation_children,
)
from scripts.shotgun_rest_client import RestResponse, RestShotgun, RestUntranslatable, _NoRedirect, _capture_body, _entity_path
from shotgun_api3 import Shotgun, ShotgunError

ENTITY_PLACEHOLDER = re.compile(r"<([A-Za-z][A-Za-z0-9_]*)#(?:seed:[A-Za-z0-9_]+|[0-9]+)>")
REPLAY_ID_PLACEHOLDER = re.compile(r"(?:<caller_id>|" + ENTITY_PLACEHOLDER.pattern + r")")


def exchanges(value: Any) -> Iterator[dict[str, Any]]:
    """Find recorded request/response exchanges anywhere in a capture."""
    if isinstance(value, dict):
        if (
            isinstance(value.get("request"), dict)
            and isinstance(value.get("response"), dict)
            and "method" in value["request"]
            and "path" in value["request"]
            and "status" in value["response"]
        ):
            yield value
            return
        for child in value.values():
            yield from exchanges(child)
    elif isinstance(value, (list, tuple)):
        for child in value:
            yield from exchanges(child)


def web_session_request(
    client: RestShotgun, setup_client: Shotgun, path: str, data: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Send a session-authenticated web request and return its status and decoded text."""
    token = setup_client.get_session_token()
    if not isinstance(token, str) or not token:
        raise ValueError("Web replay requires a session token")
    request = Request(
        client.base_url.rstrip("/") + path,
        data=None if data is None else urlencode(data).encode(),
        headers={"Cookie": f"_session_id={token}"},
        method="GET" if data is None else "POST",
    )
    opener = build_opener(HTTPSHandler(context=client._ssl_context))
    try:
        response = opener.open(request)
    except HTTPError as error:
        response = error
    with response:
        return {
            "status": response.status,
            "content_type": response.headers.get("content-type", "").split(";")[0],
            "body": response.read().decode("utf-8"),
        }


def ordered_observation_cases(
    observations: dict[str, Any], exchange_metadata: dict[str, list[dict[str, Any]]],
    stages: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Convert ordered dictionary-observation stages into exchange replay cases.

    The returned cases compare recorded exchanges, not the derived observation
    values; callers must separately verify those values.
    """
    cases = []
    seen: set[str] = set()
    previous = None
    for stage in stages:
        if not isinstance(stage, dict) or not isinstance(stage.get("actions"), list):
            raise ValueError("Invalid observation stage")
        before, after = stage.get("before"), stage.get("after")
        if (before is None) == (after is None) or set(stage) - {"before", "after", "actions"}:
            raise ValueError("Observation stage requires exactly one boundary")
        name = before if before is not None else after
        if not isinstance(name, str) or name not in observations:
            raise ValueError("Observation stage references an unknown observation")
        if before is not None:
            if name in seen or not isinstance(exchange_metadata.get(name), list) or not exchange_metadata[name]:
                raise ValueError("Observation stage has duplicate or missing exchanges")
            seen.add(name)
            previous = name
        elif previous != name:
            raise ValueError("Observation cleanup is not after its observation")
        recorded: list[dict[str, Any]] = []
        interventions = []
        for action in stage["actions"]:
            if not isinstance(action, dict):
                raise ValueError("Invalid observation setup action")
            if action.get("method") == "rest_exchanges":
                items = action.get("rest_exchanges")
                if not isinstance(items, list):
                    raise ValueError("Invalid observation setup exchanges")
                recorded.extend(items)
            else:
                interventions.append({"before_exchange": len(recorded), "action": action})
        if before is not None:
            recorded.extend(exchange_metadata[name])
        if recorded:
            cases.append({"label": name if before is not None else f"{name}/cleanup",
                          "rest_exchanges": recorded, "interventions": interventions})
            if before is not None:
                cases[-1]["observation_exchange_count"] = len(exchange_metadata[name])
        elif interventions:
            if before is not None or not cases:
                raise ValueError("Observation stage has actions but no exchanges")
            cases[-1].setdefault("teardown", []).extend(item["action"] for item in interventions)
        elif before is not None:
            raise ValueError("Observation has no recorded exchanges")
    if seen != set(exchange_metadata):
        raise ValueError("Observation stages do not cover every exchange")
    return cases


def file_upload_cases(
    groups: list[tuple[str, list[dict[str, Any]]]], setup: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Arrange file exchanges with fresh upload signatures, bytes, and completion data."""
    if not isinstance(setup, list) or not groups or any(not exchanges for _, exchanges in groups):
        raise ValueError("Incomplete file upload exchange metadata")
    cases = []
    for group, recorded in groups:
        for index, exchange in enumerate(recorded):
            request = exchange["request"]
            case: dict[str, Any] = {"label": f"file/{group}/{index}", "rest_exchanges": [exchange]}
            if not cases:
                case["setup"] = copy.deepcopy(setup)
            if request["path"].endswith("/_upload"):
                method = request["method"]
                if method == "GET":
                    case["upload_binding"] = {"capture": "start"}
                elif method == "PUT":
                    if not isinstance(request.get("body_bytes"), bytes):
                        raise ValueError("File transfer has no synthetic bytes")
                    case["body_bytes"] = request["body_bytes"]
                    case["upload_binding"] = {"capture": "transfer"}
                elif method == "POST":
                    case["upload_binding"] = {"apply_upload_info": True}
                else:
                    raise ValueError("Unexpected file upload method")
            if index == len(recorded) - 1:
                case["file_observation"] = group
            cases.append(case)
    return cases


def thumbnail_mutation_cases(
    observations: dict[str, Any], exchange_metadata: dict[str, list[dict[str, Any]]],
    setup: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Replay the shared thumbnail upload sequence once, then its clearing sequence."""
    names = {"image_path_matches", "filmstrip_path_matches", "both_cleared"}
    if set(observations) != names or set(exchange_metadata) != names:
        raise ValueError("Invalid thumbnail observations")
    uploads = exchange_metadata["image_path_matches"]
    cleared = exchange_metadata["both_cleared"]
    if not uploads or uploads != exchange_metadata["filmstrip_path_matches"] or not cleared:
        raise ValueError("Incomplete thumbnail exchange metadata")
    return file_upload_cases([("uploads", uploads), ("cleared", cleared)], setup)


def thumbnail_observation_checker(
    observations: dict[str, Any], entities: dict[str, int],
) -> Callable[[dict[str, Any], list[RestResponse]], None]:
    """Check thumbnail URLs and clearing against the replayed image events."""
    thumbnails: dict[str, int] = {}

    def check(case: dict[str, Any], responses: list[RestResponse]) -> None:
        """Gather image event IDs and validate each final Asset observation."""
        if len(responses) != 1:
            raise ValueError("Thumbnail case must have one response")
        response = responses[0]
        request = case["rest_exchanges"][0]["request"]
        if request["path"].endswith("/entity/event_log_entries/_search"):
            for record in response.json()["data"]:
                meta = record.get("attributes", {}).get("meta")
                if isinstance(meta, dict) and meta.get("field_data_type") == "image":
                    field, entity_id = meta.get("attribute_name"), meta.get("new_value")
                    if field in {"image", "filmstrip_image"} and type(entity_id) is int:
                        thumbnails[field] = entity_id
        group = case.get("file_observation")
        if group is None:
            return
        records = response.json()["data"]
        if not isinstance(records, list) or len(records) != 1:
            raise ValueError("Thumbnail observation requires one Asset")
        record = records[0]
        filters = request.get("body", {}).get("filters")
        if (
            not isinstance(filters, list) or len(filters) != 1 or not isinstance(filters[0], list)
            or len(filters[0]) != 3 or filters[0][:2] != ["id", "is"]
        ):
            raise ValueError("Thumbnail observation has an invalid Asset filter")
        if record.get("type") != "Asset" or record.get("id") != entities.get(filters[0][2]):
            raise ValueError("Thumbnail observation has the wrong Asset")
        attributes = record["attributes"]
        if group == "uploads":
            if set(thumbnails) != {"image", "filmstrip_image"}:
                raise ValueError("Thumbnail upload events are missing")
            actual = {
                "image_path_matches": urlsplit(attributes["image"]).path == f"/thumbnail/api_image/{thumbnails['image']}",
                "filmstrip_path_matches": urlsplit(attributes["filmstrip_image"]).path
                == f"/thumbnail/filmstrip/Asset/{record['id']}",
            }
        elif group == "cleared":
            actual = {"both_cleared": attributes["image"] is None and attributes["filmstrip_image"] is None}
        else:
            raise ValueError("Unknown thumbnail observation")
        if any(value != observations[name] or type(value) is not type(observations[name])
               for name, value in actual.items()):
            raise AssertionError(f"Thumbnail observation differs: {group}")

    return check


def uploaded_attachment_cases(
    observations: dict[str, Any], exchange_metadata: dict[str, list[dict[str, Any]]],
    setup: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Replay the shared attachment upload exchanges once for all observations."""
    names = {
        "name", "content_type", "link_type", "file_size", "created_at", "attachment_identity_matches",
        "download_path_matches", "owner_value_matches", "project_matches", "linked_to_asset", "tag_names",
    }
    if set(observations) != names or set(exchange_metadata) != names:
        raise ValueError("Invalid uploaded attachment observations")
    recorded = exchange_metadata["name"]
    if not recorded or any(exchanges != recorded for exchanges in exchange_metadata.values()):
        raise ValueError("Incomplete uploaded attachment exchange metadata")
    return file_upload_cases([("attachment", recorded)], setup)


def uploaded_attachment_checker(
    observations: dict[str, Any], entities: dict[str, int], *, project_token: str, tag_prefix: str,
) -> Callable[[dict[str, Any], list[RestResponse]], None]:
    """Check attachment metadata, relationships, and owner values after replay."""
    if not tag_prefix:
        raise ValueError("Attachment replay requires a synthetic tag prefix")
    attachment: dict[str, Any] | None = None

    def check(case: dict[str, Any], responses: list[RestResponse]) -> None:
        """Gather the attachment record and compare the final derived observations."""
        nonlocal attachment
        if len(responses) != 1:
            raise ValueError("Attachment case must have one response")
        request = case["rest_exchanges"][0]["request"]
        if request["path"].endswith("/entity/attachments/_search"):
            fields = request.get("body", {}).get("fields", [])
            if "this_file" in fields:
                data = responses[0].json()["data"]
                if not isinstance(data, list) or len(data) != 1:
                    raise ValueError("Attachment observation requires one record")
                attachment = data[0]
        if case.get("file_observation") != "attachment":
            return
        if attachment is None:
            raise ValueError("Attachment record was not observed")
        owners = responses[0].json()["data"]
        if not isinstance(owners, list) or len(owners) != 1:
            raise ValueError("Attachment observation requires one owner")
        owner = owners[0]
        attributes = attachment["attributes"]
        links = attachment["relationships"]
        value = attributes["this_file"]
        attachment_id = attachment["id"]
        project = links["project"]["data"]
        owner_links = links["attachment_links"]["data"]
        tags = links["tags"]["data"]
        timestamp = datetime.fromisoformat(attributes["created_at"].replace("Z", "+00:00"))
        if timestamp.utcoffset() is None:
            raise ValueError("Attachment creation time has no timezone")
        actual = {
            "name": value["name"], "content_type": value["content_type"], "link_type": value["link_type"],
            "file_size": attributes["file_size"], "created_at": timestamp.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "attachment_identity_matches": value.get("type") == "Attachment" and value.get("id") == attachment_id,
            "download_path_matches": urlsplit(value["url"]).path == f"/file_serve/attachment/{attachment_id}",
            "owner_value_matches": owner["attributes"]["sg_creative_brief"] == value,
            "project_matches": project["id"] == entities.get(project_token),
            "linked_to_asset": any(link["type"] == "Asset" and link["id"] == owner["id"] for link in owner_links),
            "tag_names": sorted(tag["name"].replace(tag_prefix, "<tag>") for tag in tags),
        }
        if actual != observations or any(type(value) is not type(observations[name]) for name, value in actual.items()):
            raise AssertionError("Uploaded attachment observations differ")

    return check


def relationship_observation_checker(
    observations: dict[str, Any], entities: dict[str, int] | None = None, *,
    caller_values: list[str] | None = None,
) -> Callable[[dict[str, Any], list[RestResponse]], None]:
    """Check relationship observations against the original, unnormalized responses."""
    state: dict[str, Any] = {}

    def check(case: dict[str, Any], responses: list[RestResponse]) -> None:
        """Check each supported derived value against the unnormalized responses."""
        label = case["label"]
        if label not in {
            "timestamp_initial", "timestamp_unchanged", "timestamp_changed", "generated_identifier",
            "failed_create_consumes_id", "duplicate_connection_error", "replacement_has_new_id",
            "reverse_assigned", "retired_target_is_null", "retired_owner_reverse_visible", "reverse_cleared",
            "original_connection_revived", "task_colors", "action_type", "tracking_settings",
            "project_retired", "project_revived", "dependent_retired", "dependent_revived",
            "batch_create_failure", "duplicate_revive_error", "task_color_errors", "invalid_action_type",
            "tracking_error", "saved_filters", "saved_filter_error",
        }:
            if not label.endswith("/cleanup"):
                raise ValueError(f"Unknown relationship observation: {label}")
            return
        if not responses:
            raise ValueError(f"Missing relationship observation response: {label}")
        if label == "duplicate_connection_error":
            matches = [
                response.json()["data"]["id"]
                for exchange, response in zip(case["rest_exchanges"], responses)
                if exchange["request"]["method"] == "POST"
                and exchange["request"]["path"].endswith("/entity/asset_shot_connections")
                and 200 <= response.status < 300
            ]
            if len(matches) != 1 or type(matches[0]) is not int:
                raise ValueError("Missing original relationship connection")
            state["connection_id"] = matches[0]
        fault_labels = {
            "batch_create_failure", "duplicate_connection_error", "duplicate_revive_error",
            "task_color_errors", "invalid_action_type", "tracking_error", "saved_filters", "saved_filter_error",
        }
        if label in fault_labels:
            count = case["observation_exchange_count"]
            relevant = responses[-count:]
            trace = CaptureRequestTrace([], rest=True, caller_values=caller_values)
            for token, entity_id in (entities or {}).items():
                match = ENTITY_PLACEHOLDER.fullmatch(token)
                if match:
                    trace.dynamic_ids[(match.group(1), entity_id)] = token

            def title(response: RestResponse) -> str:
                """Return the normalized title of a recorded REST fault."""
                if 200 <= response.status < 300:
                    raise ValueError("Expected a relationship REST fault")
                message = response.json()["errors"][0]["title"]
                if label == "duplicate_revive_error":
                    message = message.replace(f"id={state['connection_id']}", "id=<connection>")
                return trace.normalize(message)

            if label == "batch_create_failure":
                actual = title(relevant[0]).startswith("API batch() request with index 1 failed.")
            elif label == "invalid_action_type":
                actual = title(relevant[0]).startswith(
                    "API update() CRUD ERROR #5: Update failed for [ActionMenuItem.entity_type]: "
                    "'NotAnEntity' is not a valid entity type."
                )
            elif label == "task_color_errors":
                actual = [title(response) for response in relevant]
            elif label == "saved_filters":
                actual = [
                    {"outcome": "error", "type": "Fault", "message": title(response)}
                    if not 200 <= response.status < 300 else response.json()["data"]["attributes"]["filters"]
                    for response in relevant
                ]
            else:
                actual = title(relevant[-1])
            if label not in observations or type(actual) is not type(observations[label]) or actual != observations[label]:
                raise AssertionError(f"Relationship observation differs: {label}")
            return
        data = responses[-1].json()["data"]
        if label.startswith("timestamp_"):
            record = data[0]
            created = record["attributes"].get("created_at")
            updated = record["attributes"]["updated_at"]
            if not isinstance(updated, str):
                raise ValueError("Invalid relationship timestamp")
            if label == "timestamp_initial":
                actual = isinstance(created, str) and created == updated
                state["initial_timestamp"] = updated
                state["parent_id"] = record["id"]
            else:
                initial = state["initial_timestamp"]
                actual = updated == initial if label == "timestamp_unchanged" else updated > initial
        elif label == "generated_identifier":
            record = data[0]
            state["generated_id"] = record["id"]
            actual = record["attributes"]["code"] == f"New Asset {record['id']}"
        elif label == "failed_create_consumes_id":
            actual = data["id"] == state["generated_id"] + 2
        elif label == "replacement_has_new_id":
            actual = data["id"] != state["connection_id"]
        elif label == "reverse_assigned":
            record = data[0]
            state["child_id"] = record["id"]
            link = record["relationships"]["sg_fake_sg_entity"]["data"]
            actual = link is not None and link["id"] == state["parent_id"]
        elif label in {"retired_target_is_null", "reverse_cleared"}:
            actual = data[0]["relationships"]["sg_fake_sg_entity"]["data"] is None
        elif label == "retired_owner_reverse_visible":
            links = data[0]["relationships"]["sg_assets"]["data"]
            actual = any(link["id"] == state["child_id"] for link in links)
        elif label == "original_connection_revived":
            actual = 200 <= responses[-1].status < 300
        elif label in {"project_retired", "project_revived", "dependent_retired", "dependent_revived"}:
            count = 6 if label.startswith("project_") else 3
            actual = [bool(response.json()["data"]) for response in responses[-count:]]
        elif label == "task_colors":
            count = case["observation_exchange_count"]
            actual = [response.json()["data"]["attributes"]["color"] for response in responses[-count:]]
        else:
            field = "entity_type" if label == "action_type" else "tracking_settings"
            actual = data["attributes"][field]
        if label not in observations or type(actual) is not type(observations[label]) or actual != observations[label]:
            raise AssertionError(f"Relationship observation differs: {label}")

    return check


def work_schedule_cases(
    observations: dict[str, Any], exchange_metadata: dict[str, list[dict[str, Any]]],
    stages: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Arrange work-schedule reads, derived observations, faults, and cleanup in capture order."""
    names = ("update_payloads", "after_updates_read", "after_dur_off", "after_dur_on", "after_due_off")
    if set(exchange_metadata) != set(names):
        raise ValueError("Work-schedule observations have incomplete exchange metadata")
    stage_map: dict[tuple[str, str], list[dict[str, Any]]] = {}
    for stage in stages:
        if not isinstance(stage, dict) or not isinstance(stage.get("actions"), list):
            raise ValueError("Invalid work-schedule stage")
        before, after = stage.get("before"), stage.get("after")
        if (before is None) == (after is None) or set(stage) - {"before", "after", "actions"}:
            raise ValueError("Work-schedule stage requires exactly one boundary")
        key = ("before", before) if before is not None else ("after", after)
        if key in stage_map or key not in {
            ("before", "update_payloads"), ("before", "after_dur_off"), ("after", "error_cases"),
        }:
            raise ValueError("Unexpected work-schedule stage")
        stage_map[key] = stage["actions"]
    if set(stage_map) != {
        ("before", "update_payloads"), ("before", "after_dur_off"), ("after", "error_cases"),
    }:
        raise ValueError("Missing work-schedule stage")
    reads = observations.get("read_cases")
    errors = observations.get("error_cases")
    if not isinstance(reads, list) or not reads or not isinstance(errors, list) or not errors:
        raise ValueError("Work-schedule cases are missing")
    cases = copy.deepcopy(reads)
    for name in names:
        recorded = exchange_metadata[name]
        if not isinstance(recorded, list) or not recorded or name not in observations:
            raise ValueError("Work-schedule observation has no recorded exchanges")
        cases.append({
            "label": name, "setup": copy.deepcopy(stage_map.get(("before", name), [])),
            "rest_exchanges": copy.deepcopy(recorded),
        })
    for error in copy.deepcopy(errors):
        if not isinstance(error, dict):
            raise ValueError("Invalid work-schedule error case")
        if not error.get("rest_exchanges") and error.get("type") == "RestUntranslatable":
            error["outcome"] = "error"
            error["fault_type"] = error["type"]
            error["message"] = error["error"]
        cases.append(error)
    cases[-1].setdefault("teardown", []).extend(copy.deepcopy(stage_map[("after", "error_cases")]))
    return cases


def work_schedule_observation_checker(
    observations: dict[str, Any], entities: dict[str, int],
) -> Callable[[dict[str, Any], list[RestResponse]], None]:
    """Recompute work-schedule observations from replayed REST response data."""
    read_names = {case["label"] for case in observations["read_cases"]}
    error_names = {case["label"] for case in observations["error_cases"]}
    task_names = [spec["label"] for spec in observations["task_specs"]]
    fields = ("start_date", "due_date", "duration", "milestone", "splits", "split_durations")
    owner_tokens = {
        action["kwargs"]["entity_type"]: action["result"]["id"]
        for action in observations["read_cases"][0]["setup"]
        if action["kwargs"]["entity_type"] in {"Project", "HumanUser"}
    }

    def normalized_error(response: RestResponse) -> str:
        """Normalize scoped owner IDs in one REST error title."""
        if 200 <= response.status < 300:
            raise ValueError("Expected a work-schedule REST fault")
        try:
            document = response.json()
        except (json.JSONDecodeError, UnicodeDecodeError):
            document = None
        errors = document.get("errors") if isinstance(document, dict) else None
        message = (
            errors[0]["title"] if isinstance(errors, list) and errors
            and isinstance(errors[0], dict) and isinstance(errors[0].get("title"), str)
            else f"HTTP {response.status}"
        )
        for kind, placeholder in (("Project", "<project_id>"), ("HumanUser", "<user_id>")):
            owner_id = entities[owner_tokens[kind]]
            message = message.replace(f'"id" => {owner_id}', f'"id" => {placeholder}')
        return message

    def check(case: dict[str, Any], responses: list[RestResponse]) -> None:
        """Compare a named schedule observation and reject mismatched values."""
        label = case["label"]
        if not responses:
            raise ValueError(f"Missing schedule observation response: {label}")
        if label in read_names or label == "after_updates_read":
            def schedule(response: RestResponse) -> dict[str, Any]:
                """Convert REST workday data to the date-keyed client shape."""
                return {
                    day["date"]: {key: value for key, value in day.items() if key != "date"}
                    for day in response.json()["data"]
                }

            if label == "after_updates_read":
                actual = {"project": schedule(responses[0]), "user": schedule(responses[1])}
                expected = observations[label]
            else:
                actual = schedule(responses[-1])
                expected = case["result"]
        elif label == "update_payloads":
            actual = []
            for response in responses:
                if 200 <= response.status < 300:
                    data = response.json()["data"]
                    actual.append({
                        "date": data["date"], "working": data["working"], "description": data["description"],
                        "has_project": data["project"] is not None, "has_user": data["user"] is not None,
                    })
                else:
                    actual.append({"outcome": "error", "type": "Fault", "message": normalized_error(response)})
            expected = observations[label]
        elif label in {"after_dur_off", "after_dur_on", "after_due_off"}:
            if len(responses) != len(task_names) + 1:
                raise ValueError("Work-schedule task snapshot has an unexpected length")
            error = None
            if not 200 <= responses[0].status < 300:
                error = {"outcome": "error", "type": "Fault", "message": normalized_error(responses[0])}
            if error != observations["recalculation_errors"][label]:
                raise AssertionError(f"Work-schedule recalculation fault differs: {label}")
            actual = {
                name: {field: response.json()["data"][0]["attributes"][field] for field in fields}
                for name, response in zip(task_names, responses[1:])
            }
            expected = observations[label]
        elif label in error_names:
            if "result" in case:
                response_data = responses[-1].json()["data"]
                trace = CaptureRequestTrace([], rest=True)
                for token, entity_id in entities.items():
                    match = ENTITY_PLACEHOLDER.fullmatch(token)
                    if match:
                        trace.dynamic_ids[(match.group(1), entity_id)] = token
                actual = trace.normalize(response_data)
                expected = case["result"]
            else:
                actual = normalized_error(responses[-1])
                expected = case["error"]
        else:
            raise ValueError(f"Unknown work-schedule observation: {label}")
        if actual != expected:
            raise AssertionError(f"Work-schedule observation differs: {label}")

    return check


def spec_coverage(snapshot: dict[str, Any]) -> tuple[set[tuple[str, str]], set[tuple[str, str]]]:
    """Return covered and missing spec path-method pairs from captured exchanges.

    Literal path components take priority over parameterized ones, so a call to
    a named route cannot incorrectly count as coverage of a generic entity route.
    """
    paths = snapshot["rest_spec"]["paths"]
    expected = {(path, method.upper()) for path, methods in paths.items() for method in methods}
    patterns = []
    for path in paths:
        parts = re.split(r"(\{[^{}]+\})", path)
        pattern = "".join("[^/]+" if part.startswith("{") and part.endswith("}") else re.escape(part)
                          for part in parts)
        literal_size = sum(len(part) for part in parts if not part.startswith("{"))
        patterns.append((literal_size, path, re.compile(f"^{pattern}/?$")))

    covered = set()
    for exchange in exchanges(snapshot):
        request = exchange["request"]
        path = request["path"]
        prefix = re.match(r"^/api/v1(?:\.1)?(?=/|$)", path)
        if not prefix:
            continue
        relative = path[prefix.end():] or "/"
        matches = [(size, template) for size, template, pattern in patterns if pattern.fullmatch(relative)]
        if matches:
            _, template = max(matches)
            pair = template, request["method"].upper()
            if pair in expected:
                covered.add(pair)
    return covered, expected - covered


def paired_query_results(snapshot: dict[str, Any]) -> dict[str, tuple[str, Any]]:
    """Normalize seed identities and compare query outcomes independently of capture time.

    Fault messages are transport-specific; the fault type remains part of the
    comparison. Duplicate query IDs are rejected instead of hiding a case.
    """
    trace = CaptureRequestTrace([], rest=True)
    trace.remember_seed_entities(snapshot["seed"])
    nonce = re.search(r"[0-9a-f]{12}$", snapshot["seed"]["project_code"])

    def normalize_names(value: Any) -> Any:
        """Replace the synthetic seed nonce in nested text values."""
        if isinstance(value, str) and nonce:
            return value.replace(nonce.group(), "<seed_nonce>")
        if isinstance(value, list):
            return [normalize_names(item) for item in value]
        if isinstance(value, tuple):
            return tuple(normalize_names(item) for item in value)
        if isinstance(value, dict):
            return {key: normalize_names(item) for key, item in value.items()}
        return value

    results = {}
    for query in snapshot["queries"]:
        query_id = query["query_id"]
        if query_id in results:
            raise ValueError(f"Duplicate query ID: {query_id}")
        outcome = query["outcome"]
        if outcome == "result":
            result = normalize_names(trace.normalize(query["result"]))
        elif outcome == "error":
            result = query["error"]["type"]
        else:
            raise ValueError(f"Unknown query outcome: {outcome}")
        results[query_id] = outcome, result
    return results


def bound_auth_request(
    request: dict[str, Any], bindings: dict[str, Any], values: dict[str, str],
) -> tuple[dict[str, Any], dict[str, str]]:
    """Apply recorded authentication substitutions to a copied exchange request.

    The returned headers are separate because captures deliberately omit
    Authorization from their stored wire headers. Missing values or form fields
    are errors rather than requests containing redacted credentials.
    """
    def resolve(template: str) -> str:
        """Replace each named binding, rejecting an unresolved placeholder."""
        def replace(match: re.Match[str]) -> str:
            """Resolve one placeholder without exposing the missing value."""
            name = match.group()
            if name not in values:
                raise ValueError(f"Missing authentication binding: {name}")
            return values[name]

        return re.sub(r"<[A-Za-z_][A-Za-z0-9_]*>", replace, template)

    request = copy.deepcopy(request)
    form_bindings = bindings.get("form", {})
    if form_bindings:
        body = request.get("body")
        if not isinstance(body, list):
            raise ValueError("Authentication form bindings require a recorded form body")
        if any(not isinstance(pair, (list, tuple)) or len(pair) != 2 for pair in body):
            raise ValueError("Authentication form body contains an invalid pair")
        for field, template in form_bindings.items():
            indexes = [index for index, pair in enumerate(body) if pair[0] == field]
            if len(indexes) != 1:
                raise ValueError(f"Authentication form field must occur once: {field}")
            index = indexes[0]
            body[index] = [field, resolve(template)]
    headers = {name: resolve(template) for name, template in bindings.get("headers", {}).items()}
    return request, headers


def bind_auth_response(
    response: dict[str, Any], bindings: dict[str, Any], values: dict[str, str],
) -> None:
    """Save named token fields from a real response for later dependent cases."""
    pending = {}
    for field, name in bindings.get("response", {}).items():
        value = response.get(field)
        if not isinstance(value, str) or not value:
            raise ValueError(f"Authentication response is missing token field: {field}")
        pending[name] = value
    values.update(pending)


def resolve_replay_input(value: Any, entities: dict[str, int], substitutions: dict[str, str] | None) -> Any:
    """Resolve entity identities and explicit string substitutions in replay inputs."""
    def substitute(value: Any) -> Any:
        """Replace explicit string bindings in request values and query pairs."""
        if isinstance(value, str):
            if substitutions and "<prefix>" in substitutions:
                value = value.replace("<prefix:upper>", substitutions["<prefix>"].upper())
            for name, replacement in (substitutions or {}).items():
                value = value.replace(name, replacement)
            return value
        if isinstance(value, dict):
            return {key: substitute(item) for key, item in value.items()}
        if isinstance(value, list):
            return [substitute(item) for item in value]
        if isinstance(value, tuple):
            return tuple(substitute(item) for item in value)
        return value

    return substitute(resolve_entity_placeholders(value, entities))


def reject_unresolved_replay_input(value: Any) -> None:
    """Reject redactions that need an explicit replay binding."""
    if isinstance(value, str) and re.search(
        r"<(?:private|token|caller|uuid(?::\d+)?|code(?::\d+)?|origin|prefix(?::upper)?|signature|expiration|site-data|datetime(?::[a-z]+)?)>", value,
    ):
        raise ValueError("Captured request contains an unresolved replay placeholder")
    if isinstance(value, dict):
        for item in value.values():
            reject_unresolved_replay_input(item)
    elif isinstance(value, (list, tuple)):
        for item in value:
            reject_unresolved_replay_input(item)


def prepare_rest_request(
    request: dict[str, Any], entities: dict[str, int], *,
    bindings: dict[str, Any] | None = None, auth_values: dict[str, str] | None = None,
    request_headers: dict[str, str] | None = None, body_bytes: bytes | None = None,
    substitutions: dict[str, str] | None = None, query_overrides: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Prepare a captured request for ``RestShotgun.raw`` without guessing missing data."""
    request, auth_headers = bound_auth_request(request, bindings or {}, auth_values or {})
    request = resolve_replay_input(request, entities, substitutions)
    if query_overrides:
        if not isinstance(query_overrides, dict) or any(
            not isinstance(key, str) or not isinstance(value, str) for key, value in query_overrides.items()
        ):
            raise ValueError("Invalid query override values")
        query = request.get("query")
        if not isinstance(query, list) or any(
            not isinstance(pair, (list, tuple)) or len(pair) != 2 or not isinstance(pair[0], str)
            for pair in query
        ):
            raise ValueError("Query overrides require recorded query pairs")
        for key, value in query_overrides.items():
            indexes = [index for index, pair in enumerate(query) if pair[0].lower() == key.lower()]
            if len(indexes) != 1:
                raise ValueError(f"Query override field must occur once: {key}")
            index = indexes[0]
            query[index] = (query[index][0], value)
    if not isinstance(request.get("authorization_present"), bool):
        raise ValueError("Captured request is missing authorization presence")
    headers = dict(request_headers or {})
    for key in ("content-type", "accept"):
        if request.get(key) is not None:
            headers[key] = request[key]
    headers.update(auth_headers)
    if any(key.lower() == "authorization" for key in headers) and not request["authorization_present"]:
        raise ValueError("Authentication binding conflicts with captured authorization presence")
    prepared = {
        "method": request["method"], "path": request["path"],
        "query": request.get("query"), "headers": headers,
        "authenticated": request["authorization_present"],
    }
    encoding = request.get("body_encoding")
    body = request.get("body")
    if body_bytes is not None and encoding != "bytes":
        raise ValueError("Unexpected binary payload for a non-binary request")
    if encoding == "none":
        if body is not None or body_bytes is not None:
            raise ValueError("Unexpected content for an empty request")
    elif encoding == "json":
        prepared["body"] = json.dumps(body).encode("utf-8")
    elif encoding == "text":
        if not isinstance(body, str):
            raise ValueError("Captured text request has no text body")
        prepared["body"] = body.encode("utf-8")
    elif encoding == "form":
        if body == "":
            prepared["body"] = b""
        elif isinstance(body, list) and all(isinstance(pair, (list, tuple)) and len(pair) == 2 for pair in body):
            prepared["body"] = urlencode([tuple(pair) for pair in body]).encode("utf-8")
        else:
            raise ValueError("Captured form request has invalid fields")
    elif encoding == "bytes":
        if not isinstance(body, dict) or body_bytes is None:
            raise ValueError("Captured binary request is missing replay bytes")
        if body != {"bytes_sha256": hashlib.sha256(body_bytes).hexdigest(), "length": len(body_bytes)}:
            raise ValueError("Captured binary request does not match replay bytes")
        prepared["body"] = body_bytes
    else:
        raise ValueError("Captured request is missing a valid body encoding")

    reject_unresolved_replay_input((prepared["path"], prepared["query"], body, headers))
    return prepared


def resolve_entity_placeholders(value: Any, entities: dict[str, int]) -> Any:
    """Resolve typed entity IDs in nested requests and links.

    An exact placeholder retains its numeric ID type; placeholders embedded in
    paths or text are rendered as decimal strings. Missing bindings fail
    explicitly instead of sending a partially substituted request.
    """
    if isinstance(value, str):
        token_pattern = r"<[A-Za-z][A-Za-z0-9_]*#(?:seed:[A-Za-z0-9_]+|[0-9]+)>"
        sum_match = re.fullmatch(rf"<sum:({token_pattern}(?:\+{token_pattern})*)>", value)
        if sum_match:
            parts = sum_match.group(1).split("+")
            return sum(resolve_entity_placeholders(part, entities) for part in parts)
        offset_match = re.fullmatch(rf"<offset:({token_pattern})([+-]\d+)>", value)
        if offset_match:
            return resolve_entity_placeholders(offset_match.group(1), entities) + int(offset_match.group(2))
        string_match = re.fullmatch(rf"<string:({token_pattern}|<caller_id>)(?::(\d+))?>", value)
        if string_match:
            token = string_match.group(1)
            if token not in entities:
                raise ValueError(f"Missing entity binding: {token}")
            zeros = int(string_match.group(2) or 0)
            return "0" * zeros + str(entities[token])
        def find_id(match: re.Match[str]) -> int:
            """Look up one synthetic entity and reject an unbound identity."""
            token = match.group()
            if token not in entities:
                raise ValueError(f"Missing entity binding: {token}")
            return entities[token]

        match = REPLAY_ID_PLACEHOLDER.fullmatch(value)
        if match:
            return find_id(match)
        return REPLAY_ID_PLACEHOLDER.sub(lambda item: str(find_id(item)), value)
    if isinstance(value, list):
        return [resolve_entity_placeholders(item, entities) for item in value]
    if isinstance(value, tuple):
        return tuple(resolve_entity_placeholders(item, entities) for item in value)
    if isinstance(value, dict):
        return {key: resolve_entity_placeholders(item, entities) for key, item in value.items()}
    return value


def bind_entity_results(expected: Any, actual: Any, entities: dict[str, int]) -> None:
    """Bind typed record identities from a response, rejecting conflicting IDs.

    Only matching typed records bind identities; the caller must separately
    compare the full response, including fields not involved in binding.
    """
    pending = dict(entities)

    def visit(reference: Any, result: Any) -> None:
        """Walk matching response containers and collect their typed identities."""
        if isinstance(reference, dict) and isinstance(result, dict):
            if reference.get("type") == "attribute_change" and reference.get("field_data_type") == "image":
                for key in ("old_value", "new_value"):
                    token = reference.get(key)
                    match = ENTITY_PLACEHOLDER.fullmatch(token) if isinstance(token, str) else None
                    if match and match.group(1) == "Thumbnail":
                        result_id = result.get(key)
                        if type(result_id) is not int:
                            raise ValueError(f"Invalid response identity for {token}")
                        if token in pending and pending[token] != result_id:
                            raise ValueError(f"Conflicting response identity for {token}")
                        pending[token] = result_id
            for key, kind in (
                ("latest_update_id", "ActivityUpdate"), ("earliest_update_id", "ActivityUpdate"),
                ("original_event_log_entry_id", "EventLogEntry"),
            ):
                token = reference.get(key)
                match = ENTITY_PLACEHOLDER.fullmatch(token) if isinstance(token, str) else None
                if match and match.group(1) == kind and key in result:
                    result_id = result[key]
                    if type(result_id) is not int:
                        raise ValueError(f"Invalid response identity for {token}")
                    if token in pending and pending[token] != result_id:
                        raise ValueError(f"Conflicting response identity for {token}")
                    pending[token] = result_id
            token = reference.get("id")
            match = ENTITY_PLACEHOLDER.fullmatch(token) if isinstance(token, str) else None
            activity_update = match and match.group(1) == "ActivityUpdate" and "update_type" in reference
            if match and (reference.get("type") == match.group(1) or activity_update):
                result_id = result.get("id")
                if (
                    (activity_update and result.get("update_type") != reference["update_type"])
                    or (not activity_update and result.get("type") != reference["type"])
                    or isinstance(result_id, bool)
                    or not isinstance(result_id, int)
                ):
                    raise ValueError(f"Invalid response identity for {token}")
                if token in pending and pending[token] != result_id:
                    raise ValueError(f"Conflicting response identity for {token}")
                pending[token] = result_id
            for key, item in reference.items():
                if key in result:
                    visit(item, result[key])
        elif isinstance(reference, list) and isinstance(result, list):
            for item, output in zip(reference, result):
                visit(item, output)

    visit(expected, actual)
    entities.update(pending)


def compare_rest_response(
    exchange: dict[str, Any], response: RestResponse, entities: dict[str, int], *,
    caller_values: list[str] | None = None, substitutions: dict[str, str] | None = None,
    csv_id_kind: str | None = None,
) -> None:
    """Compare a response and atomically bind identities after a complete match."""
    expected = exchange["response"]
    if response.status != expected["status"]:
        raise AssertionError(f"REST status differs: expected {expected['status']}, got {response.status}")
    content_type = response.headers.get("Content-Type")
    if content_type != expected.get("content-type"):
        raise AssertionError("REST response content type differs")
    expected_body = expected.get("body")
    if expected_body == "<site-data>":
        return
    actual_body = _capture_body(response.body, content_type or "")
    pending = dict(entities)
    if 200 <= response.status < 300:
        bind_entity_results(expected_body, actual_body, pending)
    trace = CaptureRequestTrace([], rest=True, caller_values=caller_values)
    trace.synthetic_values = {
        value: token for token, value in (substitutions or {}).items()
        if re.fullmatch(r"<(?:uuid|code):\d+>", token)
    }
    if substitutions and "<prefix>" in substitutions:
        trace.synthetic_prefixes.add(substitutions["<prefix>"])
    for token, entity_id in pending.items():
        match = ENTITY_PLACEHOLDER.fullmatch(token)
        kind = match.group(1) if match else "HumanUser" if token == "<caller_id>" else None
        if kind is not None:
            trace.dynamic_ids[(kind, entity_id)] = token
            trace.rest_entity_paths[_entity_path(kind)] = kind
            trace.rest_entity_paths[kind] = kind
    trace.record_rest_exchange({
        "request": exchange["request"], "response": {"body": actual_body},
    })
    actual_body = trace.normalize(trace.rest_exchanges[-1][1]["response"]["body"])
    if csv_id_kind is not None:
        if not isinstance(actual_body, str) or not (content_type or "").startswith("text/csv"):
            raise ValueError("CSV identity normalization requires a CSV response")
        actual_body = normalize_export_csv_ids(actual_body, csv_id_kind, trace.dynamic_ids)
    def resolve_arithmetic(value: Any) -> Any:
        """Evaluate recorded ID arithmetic without replacing ordinary identity tokens."""
        if isinstance(value, str) and (value.startswith("<sum:") or value.startswith("<offset:")):
            return resolve_entity_placeholders(value, pending)
        if isinstance(value, str):
            def resolve_link_offset(match: re.Match[str]) -> str:
                """Resolve an offset using the same identity normalization as the link."""
                result = resolve_entity_placeholders(match.group(), pending)
                return trace.dynamic_ids.get(("ActivityUpdate", result), str(result))

            return re.sub(
                r"<offset:<[A-Za-z][A-Za-z0-9_]*#\d+>[+-]\d+>",
                resolve_link_offset,
                value,
            )
        if isinstance(value, list):
            return [resolve_arithmetic(item) for item in value]
        if isinstance(value, dict):
            return {key: resolve_arithmetic(item) for key, item in value.items()}
        return value

    expected_body = resolve_arithmetic(expected_body)
    if actual_body != expected_body:
        raise AssertionError("REST response body differs")
    entities.update(pending)


def replay_rest_exchange(
    client: RestShotgun, exchange: dict[str, Any], entities: dict[str, int], *,
    bindings: dict[str, Any] | None = None, auth_values: dict[str, str] | None = None,
    request_headers: dict[str, str] | None = None, body_bytes: bytes | None = None,
    substitutions: dict[str, str] | None = None, caller_values: list[str] | None = None,
    query_overrides: dict[str, str] | None = None,
    on_response: Callable[[RestResponse], None] | None = None,
    response_transform: Callable[[RestResponse], RestResponse] | None = None,
    csv_id_kind: str | None = None,
) -> RestResponse:
    """Send and compare one recorded exchange, saving successful token bindings."""
    if bindings and bindings.get("response") and auth_values is None:
        raise ValueError("Authentication response bindings require a mutable value dictionary")
    request = copy.deepcopy(exchange["request"])
    if request.get("path", "").endswith("/entity/human_users/_search"):
        body = request.get("body")
        filters = body.get("filters") if isinstance(body, dict) else None
        if isinstance(filters, list):
            for condition in filters:
                if condition == ["login", "is", "<caller>"]:
                    if not caller_values or not caller_values[0]:
                        raise ValueError("Caller login is required for a redacted login lookup")
                    condition[2] = caller_values[0]
    prepared = prepare_rest_request(
        request, entities, bindings=bindings, auth_values=auth_values,
        request_headers=request_headers, body_bytes=body_bytes, substitutions=substitutions,
        query_overrides=query_overrides,
    )
    response = client.raw(**prepared)
    if on_response is not None:
        on_response(response)
    if response_transform is not None:
        response = response_transform(response)
    compare_rest_response(
        exchange, response, entities, caller_values=caller_values, substitutions=substitutions,
        csv_id_kind=csv_id_kind,
    )
    if bindings and bindings.get("response"):
        assert auth_values is not None
        bind_auth_response(response.json(), bindings, auth_values)
    return response


def replay_seeded_rest_cases(
    client: RestShotgun, setup_client: Shotgun, seed: dict[str, Any], cases: list[dict[str, Any]], *,
    entities: dict[str, int] | None = None, auth_values: dict[str, str] | None = None,
    substitutions: dict[str, str] | None = None, caller_values: list[str] | None = None,
    checker_factory: Callable[[dict[str, int]], Callable[[dict[str, Any], list[RestResponse]], None]] | None = None,
) -> None:
    """Recreate a synthetic seed, check its cases, and retire its records.

    An optional checker factory receives the live placeholder bindings after
    seeding so derived observations can resolve IDs created during replay.
    """
    project_code = seed.get("project_code")
    match = re.fullmatch(r"FAKE_SG_FILTERS_([0-9a-f]{12})", project_code or "")
    if not match:
        raise ValueError("Seed project code is not synthetic")
    old_nonce, new_nonce = match.group(1), uuid4().hex[:12]
    source_entities = seed["entities"]
    source_ids: dict[tuple[str, int], int] = {}
    created_ids: set[tuple[str, int]] = set()
    bindings = dict(entities or {})

    def remap(value: Any) -> Any:
        """Replace captured seed links and its unique suffix in setup data."""
        if isinstance(value, str):
            return value.replace(old_nonce, new_nonce)
        if isinstance(value, list):
            return [remap(item) for item in value]
        if isinstance(value, tuple):
            return tuple(remap(item) for item in value)
        if isinstance(value, dict):
            result = {key: remap(item) for key, item in value.items()}
            if isinstance(value.get("type"), str) and type(value.get("id")) is int:
                identity = (value["type"], value["id"])
                if identity not in source_ids:
                    raise ValueError("Seed setup references an unknown entity")
                result["id"] = source_ids[identity]
            return result
        return value

    with ExitStack() as cleanup:
        for operation in seed["operations"]:
            method, kind = operation["method"], operation["entity_type"]
            original_id = operation["id"]
            identity = (kind, original_id)
            if method == "create":
                if identity in source_ids:
                    raise ValueError("Duplicate seed entity")
                created = setup_client.create(kind, remap(operation["data"]))
                if created.get("type") != kind or type(created.get("id")) is not int:
                    raise ValueError("Seed create returned an invalid entity")
                source_ids[identity] = created["id"]
                created_ids.add(identity)
                cleanup.callback(retire_rest_seed_record, setup_client, {"type": kind, "id": created["id"]})
            elif method == "find_one":
                filters = operation["filters"]
                if not isinstance(filters, list) or not filters or any(
                    not isinstance(item, list) or len(item) != 3 or item[1] != "is"
                    or not isinstance(item[2], dict) or not isinstance(item[2].get("type"), str)
                    or type(item[2].get("id")) is not int
                    or (item[2]["type"], item[2]["id"]) not in created_ids
                    for item in filters
                ):
                    raise ValueError("Seed lookup must reference only created synthetic entities")
                found = setup_client.find_one(kind, remap(operation["filters"]), operation["fields"])
                if not found or found.get("type") != kind or type(found.get("id")) is not int:
                    raise ValueError("Seed connection lookup failed")
                if identity in source_ids:
                    raise ValueError("Duplicate seed entity")
                source_ids[identity] = found["id"]
            elif method in {"update", "delete", "upload_thumbnail"}:
                if identity not in source_ids:
                    raise ValueError("Seed operation references an unknown entity")
                entity_id = source_ids[identity]
                if method == "update":
                    options = {}
                    if "multi_entity_update_modes" in operation:
                        options["multi_entity_update_modes"] = operation["multi_entity_update_modes"]
                    setup_client.update(kind, entity_id, remap(operation["data"]), **options)
                elif method == "delete":
                    if not setup_client.delete(kind, entity_id):
                        raise RuntimeError(f"Failed to retire synthetic {kind}")
                else:
                    if operation.get("content") != "thumbnail_base64":
                        raise ValueError("Unknown synthetic thumbnail")
                    with TemporaryDirectory() as directory:
                        path = Path(directory) / "synthetic.png"
                        path.write_bytes(base64.b64decode(seed["thumbnail_base64"], validate=True))
                        setup_client.upload_thumbnail(kind, entity_id, str(path))
            else:
                raise ValueError(f"Unsupported seed operation: {method}")
            key = operation.get("key")
            if key is not None:
                expected = source_entities[key]
                if expected != {"type": kind, "id": original_id}:
                    raise ValueError("Seed entity identity does not match its operation")
                bindings[f"<{kind}#seed:{key}>"] = source_ids[identity]

        def rename(value: Any) -> Any:
            """Apply the fresh seed suffix to captured case inputs and outputs."""
            if isinstance(value, str):
                return value.replace(old_nonce, new_nonce)
            if isinstance(value, dict):
                return {key: rename(item) for key, item in value.items()}
            if isinstance(value, list):
                return [rename(item) for item in value]
            if isinstance(value, tuple):
                return tuple(rename(item) for item in value)
            return value

        replay_cases = rename(cases)
        for case in replay_cases:
            if case.get("client_validation_error") and not case.get("rest_exchanges"):
                case["kwargs"] = remap(case["kwargs"])
        replay_rest_cases(
            client, setup_client, replay_cases, entities=bindings, auth_values=auth_values,
            substitutions=substitutions, caller_values=caller_values,
            on_case=checker_factory(bindings) if checker_factory else None,
        )


def replay_rest_cases(
    client: RestShotgun, setup_client: Shotgun, cases: list[dict[str, Any]], *,
    entities: dict[str, int] | None = None, auth_values: dict[str, str] | None = None,
    substitutions: dict[str, str] | None = None, caller_values: list[str] | None = None,
    allow_expiry_wait: bool = False,
    on_case: Callable[[dict[str, Any], list[RestResponse]], None] | None = None,
) -> None:
    """Replay and clean up cases, optionally checking raw responses; expiry waits are opt-in."""
    entities = entities if entities is not None else {}
    owned: set[tuple[str, int]] = set()
    known_records: set[tuple[str, int]] = set()
    owned_fields: set[tuple[str, str]] = set()
    known_fields: set[tuple[str, str]] = set()
    changed_preferences: dict[str, str] = {}
    export_preference: dict[str, str] = {}
    substitutions = dict(substitutions or {})
    def bind_unique_values(value: Any) -> None:
        """Allocate one distinct value for each recorded synthetic uniqueness token."""
        if isinstance(value, str):
            for token in re.findall(r"<(?:uuid|code):\d+>", value):
                if token not in substitutions:
                    replacement = uuid4().hex[:6] if token.startswith("<code:") else uuid4().hex
                    while replacement in substitutions.values():
                        replacement = uuid4().hex[:6] if token.startswith("<code:") else uuid4().hex
                    substitutions[token] = replacement
        elif isinstance(value, dict):
            for item in value.values():
                bind_unique_values(item)
        elif isinstance(value, (list, tuple)):
            for item in value:
                bind_unique_values(item)

    bind_unique_values(cases)
    upload_info: dict[str, Any] | None = None
    expiry_deadlines: dict[str, float] = {}
    sudo_clients: dict[str, RestShotgun] = {}

    with ExitStack() as cleanup:
        def retire_owned(kind: str, entity_id: int) -> None:
            """Retire an owned record only if it remains active after the replay."""
            if type(entity_id) is int and (kind, entity_id) in owned:
                record = setup_client.find_one(
                    kind, [["id", "is", entity_id]], ["id"], include_archived_projects=True,
                )
                if record is not None:
                    setup_client.delete(kind, entity_id)

        def retire_uploaded_attachments(kind: str, entity_id: int) -> None:
            """Retire attachments created on a replay-owned record after a failure."""
            if (kind, entity_id) not in owned:
                return
            owner = {"type": kind, "id": entity_id}
            for attachment in setup_client.find("Attachment", [["attachment_links", "is", owner]], ["id"]):
                setup_client.delete("Attachment", attachment["id"])

        def cleanup_new_url_attachments(kind: str, entity_id: int, data: Any) -> None:
            """Arrange cleanup for URL attachments created with an owned record."""
            if isinstance(data, dict) and any(
                isinstance(value, dict) and "id" not in value and ("url" in value or "local_path" in value)
                for value in data.values()
            ):
                cleanup.callback(retire_uploaded_attachments, kind, entity_id)

        def retire_workday_rules(owner_field: str, owner: dict[str, Any]) -> None:
            """Retire rules only while their synthetic owner still needs cleanup."""
            if (owner["type"], owner["id"]) not in owned:
                return
            for rule in setup_client.find("WorkDayRule", [[owner_field, "is", owner]], ["id"]):
                setup_client.delete("WorkDayRule", rule["id"])

        def retire_schema_field(entity_type: str, field_name: str) -> None:
            """Retire only a schema field created by this replay."""
            if (entity_type, field_name) in owned_fields:
                setup_client.schema_field_delete(entity_type, field_name)

        def custom_preference(name: str, value: str | None = None) -> str:
            """Read or update one synthetic custom-entity flag without following redirects."""
            token = setup_client.get_session_token()
            if not isinstance(token, str) or not token:
                raise ValueError("Custom entity replay requires a session token")
            headers = {"Cookie": f"_session_id={token}"}
            opener = build_opener(HTTPSHandler(context=client._ssl_context), _NoRedirect())
            base = client.base_url.rstrip("/")
            if value is not None:
                request = Request(
                    base + "/preferences/update_prefs",
                    data=urlencode({"pref_type": "site", name: value}).encode("utf-8"),
                    headers=headers, method="POST",
                )
                with opener.open(request) as response:
                    response.read()
            request = Request(base + "/preferences/get_prefs", headers=headers)
            with opener.open(request) as response:
                preferences = json.load(response)["prefs"]
            result = preferences.get(name, {}).get("value")
            if result not in {"yes", "no"} or value is not None and result != value:
                raise ValueError("Custom entity preference did not have the requested value")
            return result

        def restore_custom_preference(name: str) -> None:
            """Restore an enabled custom-entity flag after success or failure."""
            if name not in changed_preferences:
                return
            previous = changed_preferences[name]
            if custom_preference(name) != previous:
                custom_preference(name, previous)
            del changed_preferences[name]

        def export_preference_value() -> str:
            """Read the export flag without retaining unrelated preferences."""
            result = web_session_request(client, setup_client, "/preferences/get_prefs")
            if result["status"] != 200:
                raise ValueError("Could not read the export preference")
            value = json.loads(result["body"])["prefs"]["enable_export_csv_api"]["value"]
            if value not in {"yes", "no"}:
                raise ValueError("Invalid export preference")
            return value

        def restore_export_preference() -> None:
            """Restore the saved export flag after success or failure."""
            if "previous" not in export_preference:
                return
            previous = export_preference["previous"]
            if export_preference_value() != previous:
                result = web_session_request(client, setup_client, "/preferences/update_prefs", {
                    "pref_type": "site", "enable_export_csv_api": previous,
                })
                if not 200 <= result["status"] < 300 or export_preference_value() != previous:
                    raise ValueError("Could not restore the export preference")
            del export_preference["previous"]

        def replay_web(kwargs: dict[str, Any]) -> dict[str, Any]:
            """Replay a permitted export web form against an owned synthetic Page."""
            kwargs = copy.deepcopy(kwargs)
            path = kwargs.get("path")
            if path not in {"/page/set_page_exportable", "/preferences/update_prefs"}:
                raise ValueError("Unsupported replay web endpoint")
            data = kwargs.get("data")
            json_fields = kwargs.get("json_form_fields", {})
            if not isinstance(json_fields, dict) or set(json_fields) - {"csv_spec"}:
                raise ValueError("Invalid replay web JSON fields")
            if data is not None and not isinstance(data, dict):
                raise ValueError("Invalid replay web form")
            if data is None and json_fields:
                raise ValueError("Replay web JSON fields require a form")
            if isinstance(data, dict) and "csv_spec" in data:
                if json_fields:
                    raise ValueError("Duplicate replay web CSV specification")
                json_fields = {"csv_spec": json.loads(data.pop("csv_spec"))}
            data = resolve_replay_input(data, entities, substitutions)
            json_fields = resolve_replay_input(json_fields, entities, substitutions)
            reject_unresolved_replay_input(data)
            reject_unresolved_replay_input(json_fields)
            if data is not None:
                data.update({name: json.dumps(value) for name, value in json_fields.items()})
            if path == "/page/set_page_exportable" and data is not None:
                if ("Page", data.get("id")) not in owned:
                    raise ValueError("Export web form requires a replay-owned Page")
            elif path == "/preferences/update_prefs":
                if (
                    "previous" not in export_preference or not isinstance(data, dict)
                    or set(data) != {"pref_type", "enable_export_csv_api"}
                    or data["pref_type"] != "site" or data["enable_export_csv_api"] not in {"yes", "no"}
                ):
                    raise ValueError("Export preference update requires a saved preference")
            return web_session_request(client, setup_client, path, data)

        def update_schema_state(request: dict[str, Any], response: RestResponse) -> None:
            """Track retirement and revival of a known synthetic schema field."""
            if not 200 <= response.status < 300:
                return
            path = resolve_replay_input(request["path"], entities, substitutions)
            for kind, name in known_fields:
                if unquote(path).rstrip("/").endswith(f"/schema/{_entity_path(kind)}/fields/{name}"):
                    if request["method"] == "DELETE":
                        owned_fields.discard((kind, name))
                    elif request["method"] == "POST":
                        owned_fields.add((kind, name))

        def action_step(action: dict[str, Any]) -> None:
            """Execute a supported setup or cleanup action in its recorded order."""
            method = action["method"]
            if method not in {"rest_exchanges", "rest_create", "rest_update", "rest_delete",
                              "rest_upload_bytes", "activity_stream_snapshot"} and action.get("rest_exchanges"):
                raise ValueError(f"Embedded exchanges for {method} are not yet supported")
            if method == "wait_for_timestamp_boundary":
                if action.get("kwargs") != {}:
                    raise ValueError("Invalid timestamp boundary wait")
                time.sleep(1.1)
                return
            if method == "save_web_preference":
                if (
                    action.get("kwargs") != {"name": "enable_export_csv_api"} or export_preference
                    or action.get("result") != "<previous:enable_export_csv_api>"
                ):
                    raise ValueError("Invalid export preference save")
                export_preference["previous"] = export_preference_value()
                cleanup.callback(restore_export_preference)
                return
            if method == "restore_web_preference":
                if action.get("kwargs") != {"name": "enable_export_csv_api"} or not export_preference:
                    raise ValueError("Invalid export preference restore")
                restore_export_preference()
                return
            if method == "web":
                result = replay_web(action["kwargs"])
                if result["status"] != action["result"]["status"]:
                    raise AssertionError("Replay web setup status differs")
                return
            if method == "activity_stream_snapshot":
                kwargs = resolve_replay_input(action["kwargs"], entities, substitutions)
                reject_unresolved_replay_input(kwargs)
                owner = (kwargs.get("entity_type"), kwargs.get("entity_id"))
                exchanges = action.get("rest_exchanges")
                if owner not in known_records or not isinstance(exchanges, list) or len(exchanges) != 1:
                    raise ValueError("Activity snapshot requires one exchange for a synthetic record")
                request = exchanges[0]["request"]
                path = resolve_replay_input(request["path"], entities, substitutions)
                if request["method"] != "GET" or not path.endswith(
                    f"/entity/{_entity_path(owner[0])}/{owner[1]}/activity_stream"
                ):
                    raise ValueError("Activity snapshot has an invalid request")
                replay_rest_exchange(client, exchanges[0], entities, substitutions=substitutions, caller_values=caller_values)
                return
            if method == "rest_upload_bytes":
                kwargs = resolve_replay_input(action["kwargs"], entities, substitutions)
                reject_unresolved_replay_input(kwargs)
                owner = (kwargs.get("entity_type"), kwargs.get("entity_id"))
                if owner not in owned or not isinstance(kwargs.get("content"), bytes):
                    raise ValueError("Synthetic upload requires an owned record and bytes")
                exchanges = action.get("rest_exchanges")
                if not isinstance(exchanges, list) or len(exchanges) != 5:
                    raise ValueError("Synthetic upload requires five recorded exchanges")
                paths = [exchange["request"]["path"] for exchange in exchanges]
                methods = [exchange["request"]["method"] for exchange in exchanges]
                if methods != ["POST", "GET", "PUT", "POST", "POST"] or not (
                    paths[0].endswith("/entity/attachments/_search")
                    and paths[1].endswith("/_upload") and paths[1] == paths[2] == paths[3]
                    and paths[4].endswith("/entity/attachments/_search")
                    and resolve_replay_input(paths[1], entities, substitutions).endswith(
                        f"/entity/{_entity_path(owner[0])}/{owner[1]}/_upload"
                    )
                ):
                    raise ValueError("Synthetic upload exchange sequence is invalid")
                cleanup.callback(retire_uploaded_attachments, *owner)
                upload_values = dict(substitutions)
                replay_rest_exchange(client, exchanges[0], entities, substitutions=upload_values, caller_values=caller_values)
                start = replay_rest_exchange(
                    client, exchanges[1], entities, substitutions=upload_values, caller_values=caller_values,
                ).json()
                info, link = start.get("data"), start.get("links", {}).get("upload")
                if not isinstance(info, dict) or not isinstance(link, str):
                    raise ValueError("Synthetic upload initiation is missing upload information")
                for key in ("signature", "expiration"):
                    values = [value for name, value in parse_qsl(urlsplit(link).query, keep_blank_values=True)
                              if name.lower() == key]
                    if len(values) != 1:
                        raise ValueError(f"Synthetic upload initiation is missing {key}")
                    upload_values[f"<{key}>"] = values[0]
                transfer = replay_rest_exchange(
                    client, exchanges[2], entities, body_bytes=kwargs["content"],
                    substitutions=upload_values, caller_values=caller_values,
                ).json()
                transferred = transfer.get("data")
                if not isinstance(transferred, dict) or "upload_id" not in transferred:
                    raise ValueError("Synthetic upload transfer is missing its ID")
                info.update(transferred)
                completion = copy.deepcopy(exchanges[3])
                body = completion["request"].get("body")
                if not isinstance(body, dict) or "upload_info" not in body:
                    raise ValueError("Synthetic upload completion is missing upload information")
                body["upload_info"] = info
                replay_rest_exchange(client, completion, entities, substitutions=upload_values, caller_values=caller_values)
                replay_rest_exchange(client, exchanges[4], entities, substitutions=upload_values, caller_values=caller_values)
                expected = action.get("result")
                if not isinstance(expected, dict) or expected.get("type") != "Attachment":
                    raise ValueError("Synthetic upload result is invalid")
                attachment_id = resolve_replay_input(expected.get("id"), entities, substitutions)
                if type(attachment_id) is not int:
                    raise ValueError("Synthetic upload attachment was not bound")
                owned.add(("Attachment", attachment_id))
                known_records.add(("Attachment", attachment_id))
                cleanup.callback(retire_owned, "Attachment", attachment_id)
                return
            if method == "rest_exchanges":
                for exchange in action.get("rest_exchanges", []):
                    response = replay_rest_exchange(
                        client, exchange, entities, auth_values=auth_values,
                        substitutions=substitutions, caller_values=caller_values,
                        on_response=lambda result: update_schema_state(exchange["request"], result),
                    )
                    request = exchange["request"]
                    if request["method"] == "DELETE" and 200 <= response.status < 300:
                        path = resolve_replay_input(request["path"], entities, substitutions).rstrip("/")
                        for kind, entity_id in tuple(owned):
                            if path.endswith(f"/entity/{_entity_path(kind)}/{entity_id}"):
                                owned.remove((kind, entity_id))
                return
            if method == "get_session_token":
                if auth_values is None or action.get("result") != "<session_token>":
                    raise ValueError("Session-token setup requires an authentication binding")
                token = setup_client.get_session_token()
                if not isinstance(token, str) or not token:
                    raise ValueError("Replay setup did not return a session token")
                auth_values["<session_token>"] = token
                return
            if method == "set_site_preference":
                kwargs = action["kwargs"]
                name, value = kwargs.get("name"), kwargs.get("value")
                if not isinstance(name, str) or not re.fullmatch(
                    r"use_custom_(?:entity|non_project_entity)(?:0[1-9]|[1-9][0-9])s", name,
                ) or value not in {"yes", "no"}:
                    raise ValueError("Replay may only change synthetic custom-entity flags")
                if value == "yes":
                    if name in changed_preferences or custom_preference(name) != "no":
                        raise ValueError("Custom entity replay requires a disabled type")
                    changed_preferences[name] = "no"
                    cleanup.callback(restore_custom_preference, name)
                    custom_preference(name, "yes")
                    match = re.fullmatch(r"use_custom_(entity|non_project_entity)([0-9]{2})s", name)
                    assert match is not None
                    kind = ("CustomEntity" if match.group(1) == "entity" else "CustomNonProjectEntity") + match.group(2)
                    active = setup_client.find(kind, [], ["id"], limit=1)
                    retired = setup_client.find(kind, [], ["code"], retired_only=True)
                    if active or any(
                        not isinstance(record.get("code"), str)
                        or not record["code"].startswith("synthetic custom ")
                        for record in retired
                    ):
                        raise ValueError("Custom entity replay requires an unused type")
                else:
                    if changed_preferences.get(name) != value:
                        raise ValueError("Custom entity replay has no matching preference to restore")
                    restore_custom_preference(name)
                return
            if method == "retire_calendar_rules":
                kwargs = resolve_replay_input(action["kwargs"], entities, substitutions)
                owner = kwargs.get("owner")
                owner_field = kwargs.get("owner_field")
                if (
                    not isinstance(owner, dict) or not isinstance(owner.get("type"), str)
                    or type(owner.get("id")) is not int or (owner["type"], owner["id"]) not in owned
                    or owner_field not in {"project", "user"}
                    or owner["type"] != {"project": "Project", "user": "HumanUser"}[owner_field]
                ):
                    raise ValueError("Calendar cleanup requires a replay-owned Project or user")
                retire_workday_rules(owner_field, owner)
                return
            if method == "find":
                kwargs = resolve_replay_input(action["kwargs"], entities, substitutions)
                reject_unresolved_replay_input(kwargs)
                filters = kwargs.get("filters")
                if (
                    kwargs.get("entity_type") != "WorkDayRule" or kwargs.get("fields") != ["id"]
                    or not isinstance(filters, list) or len(filters) != 1
                    or not isinstance(filters[0], list) or len(filters[0]) != 3
                    or filters[0][0] not in {"project", "user"} or filters[0][1] != "is"
                ):
                    raise ValueError("Calendar rule lookup requires a single owned scope")
                field, _, owner = filters[0]
                if (
                    not isinstance(owner, dict) or owner.get("type") != {"project": "Project", "user": "HumanUser"}[field]
                    or (owner["type"], owner.get("id")) not in owned
                ):
                    raise ValueError("Calendar rule lookup requires a replay-owned owner")
                results = setup_client.find(**kwargs)
                pending = dict(entities)
                bind_entity_results(action["result"], results, pending)
                expected = resolve_replay_input(action["result"], pending, substitutions)
                if results != expected:
                    raise AssertionError("Replay calendar rule lookup differs")
                for result in results:
                    record = ("WorkDayRule", result["id"])
                    if record not in known_records:
                        known_records.add(record)
                        owned.add(record)
                        cleanup.callback(retire_owned, *record)
                entities.update(pending)
                return
            if method in {"rest_update", "rest_delete"}:
                kwargs = resolve_replay_input(action["kwargs"], entities, substitutions)
                reject_unresolved_replay_input(kwargs)
                owner = (kwargs.get("entity_type"), kwargs.get("entity_id"))
                recorded = action.get("rest_exchanges")
                if owner not in owned or not isinstance(recorded, list) or len(recorded) != 1:
                    raise ValueError("REST mutation setup requires one exchange for an owned record")
                request = recorded[0]["request"]
                path = resolve_replay_input(request["path"], entities, substitutions)
                expected_method = "PUT" if method == "rest_update" else "DELETE"
                if request["method"] != expected_method or not path.endswith(
                    f"/entity/{_entity_path(owner[0])}/{owner[1]}"
                ):
                    raise ValueError("REST mutation setup has an invalid request")
                response = replay_rest_exchange(
                    client, recorded[0], entities, substitutions=substitutions, caller_values=caller_values,
                )
                if method == "rest_delete" and 200 <= response.status < 300:
                    owned.discard(owner)
                return
            if method == "ensure_asset_field":
                kwargs = action["kwargs"]
                supported = {
                    ("sg_fake_sg_footage", "footage"), ("sg_fake_sg_timecode", "timecode"),
                    *URL_TEMPLATE_VALUE_FIELDS, *((name, "url_template") for name in URL_TEMPLATES),
                }
                if (kwargs.get("name"), kwargs.get("kind")) not in supported:
                    raise ValueError("Unsupported synthetic field requirement")
                if kwargs["kind"] == "url_template" and kwargs.get("template") != URL_TEMPLATES[kwargs["name"]]:
                    raise ValueError(f"Synthetic URL template differs for {kwargs['name']}")
                fields = setup_client.schema_field_read("Asset", kwargs["name"])
                if fields.get(kwargs["name"], {}).get("data_type", {}).get("value") != kwargs["kind"]:
                    raise ValueError(f"Required synthetic Asset field is missing or has the wrong type: {kwargs['name']}")
                return
            if method in {"update", "find_one"}:
                kwargs = resolve_replay_input(action["kwargs"], entities, substitutions)
                reject_unresolved_replay_input(kwargs)
                if method == "update" and (kwargs["entity_type"], kwargs["entity_id"]) not in owned:
                    raise ValueError("Replay setup update requires an owned record")
                result = getattr(setup_client, method)(**kwargs)
                pending = dict(entities)
                bind_entity_results(action["result"], result, pending)
                expected = resolve_replay_input(action["result"], pending, substitutions)
                if result != expected:
                    raise AssertionError(f"Replay setup {method} result differs")
                entities.update(pending)
                return
            if method in {"delete", "revive"}:
                kwargs = resolve_replay_input(action["kwargs"], entities, substitutions)
                reject_unresolved_replay_input(kwargs)
                record = (kwargs["entity_type"], kwargs["entity_id"])
                if record not in known_records:
                    raise ValueError(f"Replay setup {method} requires an owned record")
                result = getattr(setup_client, method)(**kwargs)
                if result != action.get("result", True):
                    raise AssertionError(f"Replay setup {method} result differs")
                if result:
                    if method == "delete":
                        owned.discard(record)
                    else:
                        owned.add(record)
                return
            if method in {"upload", "upload_thumbnail"}:
                file = action.get("file")
                if (
                    not isinstance(file, dict) or not isinstance(file.get("name"), str) or not file["name"]
                    or Path(file["name"]).name != file["name"] or not isinstance(file.get("bytes"), bytes)
                ):
                    raise ValueError("Replay upload is missing a safe synthetic file")
                kwargs = resolve_replay_input(action["kwargs"], entities, substitutions)
                reject_unresolved_replay_input(kwargs)
                owner = (kwargs["entity_type"], kwargs["entity_id"])
                if owner not in owned:
                    raise ValueError("Replay setup upload requires an owned record")
                if method == "upload_thumbnail":
                    cleanup.callback(retire_uploaded_attachments, *owner)
                with TemporaryDirectory() as directory:
                    path = Path(directory) / file["name"]
                    path.write_bytes(file["bytes"])
                    if method == "upload_thumbnail":
                        setup_client.upload_thumbnail(path=str(path), **kwargs)
                        return
                    entity_id = client.upload(path=str(path), **kwargs)
                if type(entity_id) is not int:
                    raise ValueError("Replay upload returned an invalid Attachment ID")
                owned.add(("Attachment", entity_id))
                known_records.add(("Attachment", entity_id))
                cleanup.callback(retire_owned, "Attachment", entity_id)
                bind_entity_results(action["result"], {"type": "Attachment", "id": entity_id}, entities)
                return
            if method not in {"create", "rest_create"}:
                raise ValueError(f"Unsupported replay action: {method}")
            if method == "rest_create" and action.get("rest_exchanges"):
                kind = action["kwargs"]["entity_type"]
                expected_path = f"/entity/{_entity_path(kind)}"
                recorded = action["rest_exchanges"]
                creates = [
                    exchange for exchange in recorded
                    if exchange["request"]["method"] == "POST"
                    and exchange["request"]["path"].rstrip("/").endswith(expected_path)
                ]
                if len(creates) != 1 or any(
                    exchange is not creates[0] and exchange["request"]["method"] != "GET"
                    for exchange in recorded
                ):
                    raise ValueError("REST setup create requires one matching recorded create")

                def register_created(response: RestResponse) -> None:
                    """Register a created record before comparing the response."""
                    if not 200 <= response.status < 300:
                        return
                    result = response.json().get("data")
                    if not isinstance(result, dict) or result.get("type") != kind or type(result.get("id")) is not int:
                        raise ValueError("REST setup create returned an invalid entity")
                    entity_id = result["id"]
                    owned.add((kind, entity_id))
                    known_records.add((kind, entity_id))
                    cleanup.callback(retire_owned, kind, entity_id)
                    cleanup_new_url_attachments(kind, entity_id, action["kwargs"].get("data"))
                    bind_entity_results(action["result"], result, entities)

                for exchange in recorded:
                    replay_rest_exchange(
                        client, exchange, entities, auth_values=auth_values,
                        substitutions=substitutions, caller_values=caller_values,
                        on_response=register_created if exchange is creates[0] else None,
                    )
                return
            target = client if method == "rest_create" else setup_client
            kwargs = resolve_replay_input(action["kwargs"], entities, substitutions)
            reject_unresolved_replay_input(kwargs)
            result = target.create(**kwargs)
            if not isinstance(result, dict) or not isinstance(result.get("type"), str) or type(result.get("id")) is not int:
                raise ValueError("Replay setup create returned an invalid entity")
            owned.add((result["type"], result["id"]))
            known_records.add((result["type"], result["id"]))
            cleanup.callback(retire_owned, result["type"], result["id"])
            cleanup_new_url_attachments(result["type"], result["id"], kwargs.get("data"))
            bind_entity_results(action["result"], result, entities)
            login_binding = action.get("bindings", {}).get("login")
            if login_binding:
                if auth_values is None or not isinstance(kwargs.get("data", {}).get("login"), str):
                    raise ValueError("Replay setup login binding is invalid")
                auth_values[login_binding] = kwargs["data"]["login"]

        for case in cases:
            try:
                setup = case.get("setup", [])
                if (
                    "update" in case and "result" in case and case.get("rest_exchanges")
                    and (isinstance(setup, dict) and "method" not in setup or isinstance(setup, list)
                         and all(isinstance(item, dict) and "method" not in item for item in setup))
                ):
                    setup = []
                if not isinstance(setup, list):
                    raise ValueError("Invalid replay setup")
                for action in setup:
                    action_step(action)
                case_client = client
                auth = case.get("auth")
                if auth is not None:
                    if not isinstance(auth, dict) or set(auth) != {"sudo_as_login"}:
                        raise ValueError("Invalid replay caller scope")
                    login = resolve_replay_input(auth["sudo_as_login"], entities, substitutions)
                    reject_unresolved_replay_input(login)
                    if not isinstance(login, str) or not login:
                        raise ValueError("Replay sudo login is invalid")
                    user = setup_client.find_one("HumanUser", [["login", "is", login]], ["id"])
                    if not user or ("HumanUser", user.get("id")) not in owned:
                        raise ValueError("Replay sudo requires an owned synthetic user")
                    if login not in sudo_clients:
                        if not client.config.user_login or not client.config.user_password:
                            raise ValueError("Replay sudo requires caller login credentials")
                        sudo = RestShotgun(
                            client.base_url, login=client.config.user_login, password=client.config.user_password,
                            sudo_as_login=login, ca_certs=client._ca_certs,
                        )
                        sudo_clients[login] = sudo
                        cleanup.callback(sudo.close)
                    case_client = sudo_clients[login]
                case_exchanges = case.get("rest_exchanges", [])
                if not case_exchanges:
                    request = case.get("request")
                    if (
                        isinstance(request, dict) and request.get("method") == "web"
                        and isinstance(request.get("kwargs"), dict) and case.get("outcome") == "result"
                    ):
                        result = replay_web(request["kwargs"])
                        if result != case.get("result"):
                            raise AssertionError("Replay web observation differs")
                        for action in case.get("teardown", []):
                            action_step(action)
                        continue
                    error_info = case.get("error")
                    if (
                        case.get("client_validation_error") is True
                        and case.get("outcome") == "error"
                        and case.get("method") in {"find", "find_one"}
                        and isinstance(case.get("kwargs"), dict)
                        and isinstance(error_info, dict) and error_info.get("type") == "ShotgunError"
                        and isinstance(error_info.get("message"), str)
                    ):
                        kwargs = resolve_replay_input(case["kwargs"], entities, substitutions)
                        reject_unresolved_replay_input(kwargs)
                        with patch.object(case_client, "raw", side_effect=AssertionError("Unexpected REST request")):
                            try:
                                getattr(case_client, case["method"])(**kwargs)
                            except ShotgunError as error:
                                if type(error) is not ShotgunError or str(error) != error_info["message"]:
                                    raise AssertionError("Client validation fault differs") from error
                            else:
                                raise AssertionError("Client validation unexpectedly succeeded")
                        for action in case.get("teardown", []):
                            action_step(action)
                        continue
                    request = case.get("request")
                    fault_type = case.get("fault_type", error_info.get("type") if isinstance(error_info, dict) else None)
                    fault_message = case.get("message", error_info.get("message") if isinstance(error_info, dict) else None)
                    if (
                        case.get("outcome") != "error" or fault_type != "RestUntranslatable"
                        or not isinstance(request, dict)
                        or request.get("method") not in {
                            "update", "delete", "text_search", "_call_rpc", "raw_rpc",
                            "work_schedule_read", "work_schedule_update",
                        }
                        or not isinstance(request.get("kwargs"), dict)
                    ):
                        raise ValueError("Replay case has no recorded exchange")
                    kwargs = resolve_replay_input(request["kwargs"], entities, substitutions)
                    reject_unresolved_replay_input(kwargs)
                    with patch.object(case_client, "raw", side_effect=AssertionError("Unexpected REST request")):
                        try:
                            if request["method"] == "raw_rpc":
                                RawRpcRecorder(case_client, substitutions.get("<prefix>", "synthetic")).rpc(**kwargs)
                            else:
                                getattr(case_client, request["method"])(**kwargs)
                        except RestUntranslatable as error:
                            if str(error) != fault_message:
                                raise AssertionError("REST translation fault differs") from error
                        else:
                            raise AssertionError("REST translation unexpectedly succeeded")
                    for action in case.get("teardown", []):
                        action_step(action)
                    continue
                wait_for = case.get("bindings", {}).get("wait_for_expiry")
                if wait_for:
                    if not allow_expiry_wait:
                        raise ValueError("Replay token expiry waits require explicit opt-in")
                    if wait_for not in expiry_deadlines:
                        raise ValueError("Replay token expiry has no preceding grant")
                    remaining = expiry_deadlines[wait_for] - time.monotonic()
                    if remaining > 0:
                        time.sleep(remaining)
                interventions = case.get("interventions", [])
                if not isinstance(interventions, list):
                    raise ValueError("Invalid replay interventions")
                previous = -1
                for entry in interventions:
                    if not isinstance(entry, dict) or not isinstance(entry.get("action"), dict):
                        raise ValueError("Invalid replay intervention")
                    index = entry.get("before_exchange")
                    if type(index) is not int or index < previous or not 0 <= index <= len(case_exchanges):
                        raise ValueError("Invalid replay intervention index")
                    previous = index
                responses: list[RestResponse] = []
                for index in range(len(case_exchanges) + 1):
                    for entry in interventions:
                        if entry["before_exchange"] == index:
                            action_step(entry["action"])
                    if index == len(case_exchanges):
                        break
                    exchange = case_exchanges[index]
                    request = exchange["request"]
                    if request["method"] == "PUT" and request["path"].endswith("/schedule/work_day_rules"):
                        body = resolve_replay_input(request.get("body"), entities, substitutions)
                        if isinstance(body, dict):
                            for field, kind in (("project_id", "Project"), ("user_id", "HumanUser")):
                                entity_id = body.get(field)
                                if (kind, entity_id) in owned:
                                    owner = {"type": kind, "id": entity_id}
                                    cleanup.callback(retire_workday_rules, field.removesuffix("_id"), owner)
                    upload_binding = case.get("upload_binding", {})
                    if not isinstance(upload_binding, dict) or set(upload_binding) - {
                        "capture", "apply_upload_info", "query_overrides",
                    }:
                        raise ValueError("Invalid upload replay binding")
                    if upload_binding.get("apply_upload_info"):
                        if upload_info is None:
                            raise ValueError("Upload completion has no preceding upload information")
                        path = resolve_replay_input(exchange["request"]["path"], entities, substitutions)
                        for kind, entity_id in tuple(owned):
                            if re.search(rf"/entity/{re.escape(_entity_path(kind))}/{entity_id}/[^/]+/_upload$", path):
                                cleanup.callback(retire_uploaded_attachments, kind, entity_id)
                                break
                        exchange = copy.deepcopy(exchange)
                        body = exchange["request"].get("body")
                        if not isinstance(body, dict) or "upload_info" not in body:
                            raise ValueError("Upload completion has no recorded upload_info")
                        body["upload_info"] = copy.deepcopy(upload_info)
                    schema_binding = case.get("schema_binding")
                    if schema_binding is not None:
                        if schema_binding != {
                            "entity_type": "Asset", "name_prefix": "sg_synthetic_rest_schema_fsg",
                        }:
                            raise ValueError("Invalid synthetic schema cleanup binding")
                        suffix = substitutions.get("<uuid>")
                        if not isinstance(suffix, str) or not re.fullmatch(r"[0-9a-f]{12,32}", suffix):
                            raise ValueError("Schema replay requires a synthetic hexadecimal suffix")

                    def record_schema_field(response: RestResponse) -> None:
                        """Track synthetic records and fields before comparing responses."""
                        if not 200 <= response.status < 300:
                            return
                        def register_record(kind: str, created: Any, data: Any) -> None:
                            """Retire a successful create even if its response does not match."""
                            if not isinstance(created, dict) or created.get("type") != kind or type(created.get("id")) is not int:
                                raise ValueError("REST case create returned an invalid entity")
                            if kind == "PageSetting":
                                data = resolve_replay_input(data, entities, substitutions)
                                page = data.get("page") if isinstance(data, dict) else None
                                if not isinstance(page, dict) or (page.get("type"), page.get("id")) not in owned:
                                    raise ValueError("PageSetting replay requires a replay-owned Page")
                                return
                            entity_id = created["id"]
                            owned.add((kind, entity_id))
                            known_records.add((kind, entity_id))
                            cleanup.callback(retire_owned, kind, entity_id)

                        path = exchange["request"]["path"].rstrip("/")
                        match = re.fullmatch(r"/api/v\d+(?:\.\d+)?/entity/([^/]+)", path)
                        if exchange["request"]["method"] == "POST" and match and not match.group(1).startswith("_"):
                            created = response.json().get("data")
                            kind = created.get("type") if isinstance(created, dict) else None
                            if not isinstance(kind, str) or _entity_path(kind) != match.group(1):
                                raise ValueError("REST case create returned an invalid entity type")
                            register_record(kind, created, exchange["request"].get("body"))
                        elif exchange["request"]["method"] == "POST" and path.endswith("/entity/_batch"):
                            body = exchange["request"].get("body")
                            requests = body.get("requests") if isinstance(body, dict) else None
                            results = response.json().get("data")
                            if not isinstance(requests, list) or not isinstance(results, list):
                                raise ValueError("REST batch create returned invalid results")
                            for operation, result in zip(requests, results):
                                if isinstance(operation, dict) and operation.get("request_type") == "create":
                                    kind = operation.get("entity")
                                    if not isinstance(kind, str) or not isinstance(result, dict):
                                        raise ValueError("REST batch create returned an invalid entity")
                                    register_record(kind, result.get("data"), operation.get("data"))
                        elif exchange["request"]["method"] == "PUT":
                            resolved_path = resolve_replay_input(path, entities, substitutions)
                            owner = next(
                                ((kind, entity_id) for kind, entity_id in owned
                                 if resolved_path.endswith(f"/entity/{_entity_path(kind)}/{entity_id}")),
                                None,
                            )
                            data = exchange["request"].get("body")
                            if owner and isinstance(data, dict):
                                result = response.json().get("data")
                                attributes = result.get("attributes") if isinstance(result, dict) else None
                                if isinstance(attributes, dict):
                                    for field, value in data.items():
                                        created = attributes.get(field)
                                        if (
                                            isinstance(value, dict) and ("url" in value or "local_path" in value)
                                            and "id" not in value
                                            and isinstance(created, dict) and created.get("type") == "Attachment"
                                            and created.get("link_type") in {"web", "local"}
                                        ):
                                            register_record("Attachment", created, value)
                        if schema_binding is not None:
                            link = response.json().get("links", {}).get("self")
                            if not isinstance(link, str):
                                raise ValueError("Schema creation response has no field link")
                            name = unquote(urlsplit(link).path.rsplit("/", 1)[-1])
                            if name != schema_binding["name_prefix"] + suffix:
                                raise ValueError("Schema creation returned an unexpected field name")
                            known_fields.add(("Asset", name))
                            owned_fields.add(("Asset", name))
                            cleanup.callback(retire_schema_field, "Asset", name)
                        update_schema_state(exchange["request"], response)

                    def scope_navigation(response: RestResponse) -> RestResponse:
                        """Keep only replay-owned Projects in recorded navigation scopes."""
                        if not case.get("scope_navigation_projects") or not request["path"].endswith("/hierarchy/_expand"):
                            return response
                        body = response.json()
                        if not isinstance(body, dict):
                            raise ValueError("Navigation scope returned an invalid response")
                        scope_navigation_children(body.get("data"), {record: "" for record in known_records})
                        return RestResponse(response.status, response.headers, json.dumps(body).encode())

                    response = replay_rest_exchange(
                        case_client, exchange, entities, bindings=case.get("bindings"), auth_values=auth_values,
                        request_headers=case.get("request_headers"),
                        body_bytes=case.get("body_bytes") if exchange["request"].get("body_encoding") == "bytes" else None,
                        substitutions=substitutions, caller_values=caller_values,
                        query_overrides=upload_binding.get("query_overrides"),
                        on_response=record_schema_field,
                        response_transform=scope_navigation,
                        csv_id_kind=case.get("csv_id_kind"),
                    )
                    responses.append(response)
                    if "scoped_search_matches" in case and request["path"].endswith("/_text_search"):
                        expected_matches = case["scoped_search_matches"]
                        if not isinstance(expected_matches, list) or not expected_matches:
                            raise ValueError("Scoped text search has no synthetic matches")
                        identifiers = {
                            (item["type"], resolve_entity_placeholders(item["id"], entities))
                            for item in expected_matches
                        }
                        data = response.json().get("data")
                        if not isinstance(data, list):
                            raise ValueError("Scoped text search returned invalid results")
                        matches = [
                            item for item in data
                            if isinstance(item, dict) and (item.get("type"), item.get("id")) in identifiers
                        ]
                        scoped_exchange = {
                            **exchange, "response": {**exchange["response"], "body": {"data": expected_matches}},
                        }
                        scoped_response = RestResponse(
                            response.status, response.headers, json.dumps({"data": matches}).encode(),
                        )
                        compare_rest_response(
                            scoped_exchange, scoped_response, entities,
                            caller_values=caller_values, substitutions=substitutions,
                        )
                    capture = upload_binding.get("capture")
                    if capture == "start":
                        document = response.json()
                        data, link = document.get("data"), document.get("links", {}).get("upload")
                        if not isinstance(data, dict) or not isinstance(link, str):
                            raise ValueError("Upload initiation response is missing upload information")
                        signed = parse_qsl(urlsplit(link).query, keep_blank_values=True)
                        for key in ("signature", "expiration"):
                            values = [value for name, value in signed if name.lower() == key]
                            if len(values) != 1:
                                raise ValueError(f"Upload initiation is missing signed {key}")
                            substitutions[f"<{key}>"] = values[0]
                        upload_info = copy.deepcopy(data)
                    elif capture == "transfer":
                        data = response.json().get("data")
                        if upload_info is None or not isinstance(data, dict) or "upload_id" not in data:
                            raise ValueError("Upload transfer has no preceding upload information or ID")
                        upload_info.update(data)
                    elif capture is not None:
                        raise ValueError(f"Unknown upload capture binding: {capture}")
                if "cors_headers" in case:
                    cors_headers = {
                        key.lower(): value for key, value in response.headers.items()
                        if key.lower().startswith("access-control-") or key.lower() == "vary"
                    }
                    if cors_headers != case["cors_headers"]:
                        raise AssertionError("REST response CORS headers differ")
                if "keys" in case and "api_version" in case:
                    data = response.json().get("data")
                    if not isinstance(data, dict) or sorted(data) != case["keys"] or data.get("api_version") != case["api_version"]:
                        raise AssertionError("REST info observation differs")
                if "sha256" in case and "paths" in case:
                    if hashlib.sha256(response.body).hexdigest() != case["sha256"]:
                        raise AssertionError("REST spec digest differs")
                    if sorted(response.json()["paths"]) != case["paths"]:
                        raise AssertionError("REST spec paths differ")
                if "has_record" in case and "matches" in case:
                    records = response.json().get("data")
                    if not isinstance(records, list):
                        raise AssertionError("REST entity link probe did not return a record list")
                    if records:
                        if not isinstance(records[0], dict) or not isinstance(records[0].get("links"), dict):
                            raise AssertionError("REST entity record has no self link")
                        link = records[0]["links"].get("self")
                        if not isinstance(link, str):
                            raise AssertionError("REST entity record has no self link")
                        actual = re.search(r"/entity/([^/]+)/\d+$", urlsplit(link).path)
                        expected = unquote(urlsplit(exchange["request"]["path"]).path.rsplit("/", 1)[-1])
                        if actual is None or actual.group(1) != expected:
                            raise AssertionError("REST entity self link uses an unexpected plural")
                if "access_claims" in case or "refresh_claims" in case:
                    body = response.json()
                    for field, observation in (("access_token", "access_claims"), ("refresh_token", "refresh_claims")):
                        if observation in case and jwt_claim_shapes(body[field]) != case[observation]:
                            raise AssertionError(f"REST {field} claim shape differs")
                if case.get("bindings", {}).get("response", {}).get("access_token"):
                    lifetime = response.json().get("expires_in")
                    if type(lifetime) is not int or lifetime < 1:
                        raise ValueError("Replay token grant has no valid expiry")
                    expiry_deadlines[case["label"]] = time.monotonic() + lifetime + 1
                for field, original in (("access_changed", "<client_access_token>"),
                                        ("refresh_changed", "<client_refresh_token>")):
                    if field in case:
                        if auth_values is None or original not in auth_values:
                            raise ValueError(f"Missing authentication binding: {original}")
                        token_field = "access_token" if field == "access_changed" else "refresh_token"
                        if (response.json()[token_field] != auth_values[original]) != case[field]:
                            raise AssertionError(f"REST {field} observation differs")
                if on_case is not None:
                    on_case(case, responses)
                for action in case.get("teardown", []):
                    action_step(action)
            except (AssertionError, ValueError) as error:
                message = f"{case.get('label', case.get('query_id', '<unlabelled>'))}: {error}"
                if isinstance(error, AssertionError):
                    raise AssertionError(message) from error
                raise ValueError(message) from error


def jwt_claim_shapes(token: str) -> dict[str, Any]:
    """Describe JWT claim names and types without retaining their values."""
    payload = token.split(".")[1]
    claims = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))

    def shape(value: Any) -> Any:
        """Represent nested claim values by their types."""
        if isinstance(value, dict):
            return {key: shape(item) for key, item in sorted(value.items())}
        if isinstance(value, list):
            return [shape(item) for item in value]
        return type(value).__name__

    return {"claims": f"<claims:{','.join(sorted(claims))}>", "shape": shape(claims)}


def validate_entity_dependencies(
    cases: list[dict[str, Any]], initial_entities: dict[str, int] | None = None, *,
    legacy_observations: bool = False,
) -> None:
    """Check that setup or an earlier response introduces each requested entity.

    This static check assigns temporary IDs; actual replay binds the values
    returned by the server. It does not check non-entity placeholders.
    Legacy captures may use ``setup`` for observations rather than actions;
    callers must explicitly opt in to ignoring those observation shapes.
    """
    entities = dict(initial_entities or {})

    def remember(value: Any) -> None:
        """Learn typed placeholders from a setup result or response body."""
        if isinstance(value, dict):
            if value.get("type") == "attribute_change" and value.get("field_data_type") == "image":
                for key in ("old_value", "new_value"):
                    thumbnail = value.get(key)
                    match = ENTITY_PLACEHOLDER.fullmatch(thumbnail) if isinstance(thumbnail, str) else None
                    if match and match.group(1) == "Thumbnail":
                        entities.setdefault(thumbnail, len(entities) + 1)
            token = value.get("id")
            match = ENTITY_PLACEHOLDER.fullmatch(token) if isinstance(token, str) else None
            if match and (
                value.get("type") == match.group(1)
                or match.group(1) == "ActivityUpdate" and "update_type" in value
            ):
                entities.setdefault(token, len(entities) + 1)
            for item in value.values():
                remember(item)
        elif isinstance(value, (list, tuple)):
            for item in value:
                remember(item)

    def exchange_step(exchange: dict[str, Any]) -> None:
        """Validate one exchange before learning identities in its response."""
        request = exchange["request"]
        for key in ("path", "query", "body"):
            resolve_entity_placeholders(request.get(key), entities)
        if 200 <= exchange["response"]["status"] < 300:
            remember(exchange["response"].get("body"))

    def action_step(action: Any, stage: str = "setup") -> None:
        """Validate action exchanges in their recorded order."""
        if not isinstance(action, dict) or not isinstance(action.get("kwargs"), dict):
            raise ValueError(f"Invalid replay {stage} action")
        resolve_entity_placeholders(action["kwargs"], entities)
        for exchange in action.get("rest_exchanges", []):
            exchange_step(exchange)
        remember(action.get("result"))

    for case in cases:
        try:
            setup = case.get("setup", [])
            if legacy_observations and (
                isinstance(setup, dict)
                or isinstance(setup, list)
                and all(isinstance(item, dict) and "method" not in item for item in setup)
            ):
                setup = []
            if not isinstance(setup, list):
                raise ValueError("Invalid replay setup")
            for action in setup:
                action_step(action)
            case_exchanges = case.get("rest_exchanges", [])
            interventions = case.get("interventions", [])
            previous_index = -1
            for entry in interventions:
                if not isinstance(entry, dict) or not isinstance(entry.get("action"), dict):
                    raise ValueError("Invalid replay intervention")
                if not isinstance(entry["action"].get("kwargs"), dict):
                    raise ValueError("Invalid replay intervention action")
                index = entry.get("before_exchange")
                if (
                    not isinstance(index, int) or isinstance(index, bool)
                    or index < 0 or index < previous_index or index > len(case_exchanges)
                ):
                    raise ValueError("Invalid replay intervention index")
                previous_index = index
            for index in range(len(case_exchanges) + 1):
                for entry in interventions:
                    if entry["before_exchange"] == index:
                        action_step(entry["action"])
                if index == len(case_exchanges):
                    break
                exchange_step(case_exchanges[index])
            resolve_entity_placeholders(case.get("request"), entities)
            for action in case.get("teardown", []):
                action_step(action, "teardown")
        except ValueError as error:
            raise ValueError(f"{case.get('label', '<unlabelled>')}: {error}") from error
