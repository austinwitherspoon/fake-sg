"""Replay captured REST upload exchanges and transcode checks against fake-sg.

Verifies the three-step REST upload flow (``GET``/``PUT``/``POST /_upload``),
attachment and thumbnail/filmstrip uploads, multipart rejections, signed URL
faults, ``POST /transcode/attachment_metadata/{id}``, and SQLite vs directory
upload size limits.
"""

from __future__ import annotations

import base64
from datetime import datetime, timezone
from typing import Any
from urllib.parse import urlsplit
from uuid import uuid4

import pytest
from shotgun_api3 import Shotgun

from rest_reference import replay_rest_cases
from scripts.shotgun_rest_client import RestShotgun
from test_rest_reads import CALLER_VALUES, add_project_code
from test_standard_mutations import CALLER_LOGIN, build_database


@pytest.fixture(scope="module")
def rest_upload_site(
    rest_snapshot: dict[str, Any], tmp_path_factory: pytest.TempPathFactory
) -> tuple[RestShotgun, Shotgun]:
    """Start a standard-schema server with the capture's custom fields for upload tests."""
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("rest-uploads") / "schema.sqlite"
    build_database(path)
    add_project_code(path)
    port = start_server(str(path)).port
    base = f"http://127.0.0.1:{port}"
    setup = Shotgun(
        base, login=CALLER_LOGIN, password="not-checked", convert_datetimes_to_utc=False
    )
    existing = {
        (entity_type, name)
        for entity_type in {
            field["entity_type"] for field in rest_snapshot["seed"]["schema_fields"]
        }
        for name in setup.schema_field_read(entity_type)
    }
    for field in rest_snapshot["seed"]["schema_fields"]:
        if (field["entity_type"], field["field"]) in existing:
            continue
        created = setup.schema_field_create(
            field["entity_type"],
            field["data_type"],
            field["display_name"],
            field["properties"] or None,
        )
        assert created == field["field"]
    if "sg_creative_brief" not in setup.schema_field_read("Asset"):
        assert (
            setup.schema_field_create("Asset", "url", "Creative Brief")
            == "sg_creative_brief"
        )
    rest = RestShotgun(base, login=CALLER_LOGIN, password="not-checked")
    yield rest, setup
    setup.close()


def test_rest_uploads_replay_matches_reference(
    rest_snapshot: dict[str, Any], rest_upload_site: tuple[RestShotgun, Shotgun]
) -> None:
    """Replay every captured exchange in ``rest_uploads`` against fake-sg."""
    rest, setup = rest_upload_site
    caller_id = setup.find_one("HumanUser", [["login", "is", CALLER_LOGIN]])["id"]
    replay_rest_cases(
        rest,
        setup,
        rest_snapshot["rest_uploads"],
        caller_values=CALLER_VALUES,
        entities={"<caller_id>": caller_id},
        substitutions={"<uuid>": uuid4().hex},
    )


def test_transcode_attachment_metadata(
    rest_snapshot: dict[str, Any],
    rest_upload_site: tuple[RestShotgun, Shotgun],
    tmp_path,
) -> None:
    """Replay ``transcode_missing`` and verify 200 space for an existing Attachment."""
    rest, setup = rest_upload_site
    transcode_cases = [
        case for case in rest_snapshot["rest_site"] if case["label"] == "transcode_missing"
    ]
    assert len(transcode_cases) == 1
    replay_rest_cases(rest, setup, transcode_cases, caller_values=CALLER_VALUES)

    project = setup.create("Project", {"name": f"transcode {uuid4().hex}"})
    asset = setup.create("Asset", {"project": project, "code": f"transcode {uuid4().hex}"})
    file_path = tmp_path / "sample.txt"
    file_path.write_bytes(b"hello transcode")
    try:
        attachment_id = rest.upload("Asset", asset["id"], str(file_path))
        response = rest.raw(
            "POST",
            f"/transcode/attachment_metadata/{attachment_id}",
            headers={"Accept": "application/json"},
            json_body={"metadata": {"width": 1920}},
        )
        assert response.status == 200
        assert response.body == b" "
    finally:
        setup.delete("Asset", asset["id"])
        setup.delete("Project", project["id"])


def test_rest_uploaded_attachment_and_thumbnails_match_reference(
    rest_snapshot: dict[str, Any],
    rest_upload_site: tuple[RestShotgun, Shotgun],
    tmp_path,
) -> None:
    """Verify ``RestShotgun`` attachment, thumbnail, and filmstrip uploads end-to-end."""
    rest, setup = rest_upload_site
    project = setup.create("Project", {"name": f"rest files {uuid4().hex}"})
    asset = setup.create("Asset", {"project": project, "code": f"rest files {uuid4().hex}"})
    tag_prefix = f"rest_tag_{uuid4().hex[:8]}"
    try:
        # Uploaded attachment with display_name, tag_list, created_at, and download round trip
        text_path = tmp_path / "synthetic.txt"
        payload = b"synthetic REST upload 123"
        text_path.write_bytes(payload)
        created_at = datetime(2020, 1, 2, 0, 4, 5, tzinfo=timezone.utc)
        attachment_id = rest.upload(
            "Asset",
            asset["id"],
            str(text_path),
            field_name="sg_creative_brief",
            display_name="Synthetic Display",
            tag_list=f"{tag_prefix}, {tag_prefix}_other",
            created_at=created_at,
        )
        attachment = rest.find_one(
            "Attachment",
            [["id", "is", attachment_id]],
            ["this_file", "file_size", "created_at", "project", "attachment_links", "tags"],
        )
        assert attachment is not None
        owner = rest.find_one("Asset", [["id", "is", asset["id"]]], ["sg_creative_brief"])
        assert rest.download_attachment(attachment_id) == payload
        observed_attachment = {
            "name": attachment["this_file"]["name"],
            "content_type": attachment["this_file"]["content_type"],
            "link_type": attachment["this_file"]["link_type"],
            "file_size": attachment["file_size"],
            "created_at": attachment["created_at"].strftime("%Y-%m-%dT%H:%M:%SZ"),
            "attachment_identity_matches": attachment["this_file"]["id"] == attachment_id,
            "download_path_matches": attachment["this_file"]["url"].endswith(
                f"/file_serve/attachment/{attachment_id}"
            ),
            "owner_value_matches": owner["sg_creative_brief"] == attachment["this_file"],
            "project_matches": attachment["project"]["id"] == project["id"],
            "linked_to_asset": any(
                link["type"] == "Asset" and link["id"] == asset["id"]
                for link in attachment["attachment_links"]
            ),
            "tag_names": sorted(
                tag["name"].replace(tag_prefix, "<tag>") for tag in attachment["tags"]
            ),
        }
        assert observed_attachment == rest_snapshot["uploaded_attachment"]

        # Image and filmstrip uploads and clearing
        png_path = tmp_path / "synthetic.png"
        png_bytes = base64.b64decode(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
        )
        png_path.write_bytes(png_bytes)
        rest.upload_thumbnail("Asset", asset["id"], str(png_path))
        rest.upload_filmstrip_thumbnail("Asset", asset["id"], str(png_path))
        with_images = rest.find_one(
            "Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"]
        )
        rest.update("Asset", asset["id"], {"image": None})
        cleared = rest.find_one(
            "Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"]
        )
        observed_thumbs = {
            "image_path_matches": with_images["image"].startswith(
                f"{rest.base_url}/thumbnail/api_image/"
            ),
            "filmstrip_path_matches": with_images["filmstrip_image"].split("?")[0]
            == f"{rest.base_url}/thumbnail/filmstrip/Asset/{asset['id']}",
            "both_cleared": cleared["image"] is None and cleared["filmstrip_image"] is None,
        }
        assert observed_thumbs == rest_snapshot["thumbnail_mutations"]
    finally:
        setup.delete("Asset", asset["id"])
        setup.delete("Project", project["id"])


def test_rest_upload_directory_storage_and_pending_cleanup(tmp_path) -> None:
    """Verify REST uploads work with directory-backed file storage."""
    from fake_sg import start_server

    db_path = tmp_path / "schema.sqlite"
    storage_dir = tmp_path / "files"
    build_database(db_path)
    add_project_code(db_path)
    port = start_server(str(db_path), file_storage=str(storage_dir)).port
    base = f"http://127.0.0.1:{port}"
    setup = Shotgun(
        base, login=CALLER_LOGIN, password="not-checked", convert_datetimes_to_utc=False
    )
    rest = RestShotgun(base, login=CALLER_LOGIN, password="not-checked")
    project = setup.create("Project", {"name": f"dir storage {uuid4().hex}"})
    asset = setup.create("Asset", {"project": project, "code": f"dir storage {uuid4().hex}"})
    file_path = tmp_path / "dir_test.bin"
    payload = b"directory-backed REST upload bytes"
    file_path.write_bytes(payload)
    try:
        attachment_id = rest.upload("Asset", asset["id"], str(file_path))
        assert rest.download_attachment(attachment_id) == payload
        assert (storage_dir / "attachments" / str(attachment_id)).read_bytes() == payload
        pending_dir = storage_dir / "pending"
        assert not pending_dir.exists() or list(pending_dir.iterdir()) == []
    finally:
        setup.delete("Asset", asset["id"])
        setup.delete("Project", project["id"])
        setup.close()


def test_rest_sqlite_upload_size_limit(tmp_path) -> None:
    """Reject REST upload bodies larger than the SQLite file-storage limit."""
    from fake_sg import start_server

    database = tmp_path / "rest-large-upload.sqlite"
    build_database(database)
    port = start_server(str(database)).port
    base = f"http://127.0.0.1:{port}"
    setup = Shotgun(base, login=CALLER_LOGIN, password="not-checked")
    rest = RestShotgun(base, login=CALLER_LOGIN, password="not-checked")
    project = setup.create("Project", {"name": f"REST large upload {uuid4().hex}"})
    try:
        started = rest.raw(
            "GET", f"/entity/projects/{project['id']}/_upload", query=[("filename", "oversized.bin")],
        )
        assert started.status == 200
        upload_url = started.json()["links"]["upload"]
        parsed_upload_url = urlsplit(upload_url)
        upload_path = parsed_upload_url.path + "?" + parsed_upload_url.query
        transferred = rest.raw(
            "PUT",
            upload_path,
            body=bytes(64 * 1024 * 1024 + 1),
            headers={"Content-Type": "application/octet-stream"},
        )
        assert transferred.status == 413
        error = transferred.json()["errors"][0]
        assert error["code"] == 103
        assert "64 MiB limit" in error["title"]
        assert error["source"] == {}
    finally:
        setup.delete("Project", project["id"])
        setup.close()


def test_rest_upload_events_follow_reference_order(
    rest_upload_site: tuple[RestShotgun, Shotgun], tmp_path
) -> None:
    """Log a REST upload's steps in the order observed on the reference server.

    The legacy upload route logs the same steps in another order, which
    ``test_magic_fields.py`` replays.
    """
    rest, setup = rest_upload_site
    project = setup.create("Project", {"name": f"rest events {uuid4().hex}"})
    shot = setup.create("Shot", {"project": project, "code": "s"})
    text = tmp_path / "a b.txt"
    text.write_bytes(b"x")
    try:
        attachment_id = rest.upload("Shot", shot["id"], str(text), display_name="Shown", tag_list="rest event tag")
        events = setup.find(
            "EventLogEntry", [["entity", "is", {"type": "Attachment", "id": attachment_id}]],
            ["event_type", "attribute_name", "description", "project"], order=[{"field_name": "id", "direction": "asc"}],
        )
        assert events[0]["event_type"] == "Shotgun_Attachment_New"
        assert [event["attribute_name"] for event in events] == [
            None, "filename", "file_size", "original_fname", "project", "attachment_links", "display_name", "tags",
            "tag_list",
        ]
        # The file goes by its own name, outside any Project, until both are set.
        assert [event["project"] is not None for event in events] == [False] * 4 + [True] * 5
        assert events[1]["description"].endswith('to "a_b.txt" on File a b.txt')
        assert events[4]["description"].endswith("on File Shown")
    finally:
        setup.delete("Project", project["id"])
