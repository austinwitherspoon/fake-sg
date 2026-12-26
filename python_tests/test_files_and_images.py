"""Check image, thumbnail, filmstrip, attachment, upload, and URL field writes.

Covers captured reference URL attachment mutations, local storage selection,
upload round trips and atomic failures, and thumbnail sharing.
"""

import base64
import sqlite3
from datetime import datetime, timedelta, timezone
from urllib.error import HTTPError
from urllib.request import urlopen

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import Fault, ShotgunError, ShotgunFileDownloadError


def test_image_clear_also_clears_filmstrip(client, snapshot):
    """Return stored image URLs and clear both thumbnail fields together."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "image clear"})
    try:
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE Asset SET image = ?, filmstrip_image = ? WHERE id = ?",
                ("https://example.invalid/image", "https://example.invalid/filmstrip", asset["id"]),
            )
        before = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        assert before["image"] == "https://example.invalid/image"
        assert before["filmstrip_image"] == "https://example.invalid/filmstrip"
        assert client.update("Asset", asset["id"], {"image": None})["image"] is None
        after = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        assert after["image"] is None
        assert after["filmstrip_image"] is None
    finally:
        client.delete("Asset", asset["id"])


def test_thumbnail_uploads_through_create_and_update(client, snapshot, tmp_path):
    """Upload, read, and clear image and filmstrip fields through the Python client."""
    project = snapshot["seed"]["project"]
    path = tmp_path / "synthetic.png"
    contents = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
    )
    path.write_bytes(contents)
    asset = client.create("Asset", {
        "project": project, "code": "thumbnail upload", "image": str(path),
        "filmstrip_image": str(path),
    })
    try:
        assert asset["image"].startswith(f"{client.base_url}/thumbnail/api_image/")
        film_path, _, thumbnail_id = asset["filmstrip_image"].partition("?")
        assert film_path == f"{client.base_url}/thumbnail/filmstrip/Asset/{asset['id']}"
        assert thumbnail_id.isdigit()
        with urlopen(asset["image"]) as response:
            assert response.headers["Content-Type"] == "image/jpeg"
            assert response.read().startswith(b"\xff\xd8")
        with urlopen(asset["filmstrip_image"]) as response:
            assert response.read() == contents
        result = client.update("Asset", asset["id"], {"image": str(path)})
        assert result["image"].split("?")[0] != asset["image"].split("?")[0]
        row = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        assert row["image"].split("?")[0] == result["image"].split("?")[0]
        assert row["filmstrip_image"] == asset["filmstrip_image"]
        bad = tmp_path / "invalid.png"
        bad.write_bytes(b"not an image")
        with pytest.raises(ShotgunError):
            client.upload_thumbnail("Asset", asset["id"], str(bad))
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["image"])["image"].split("?")[0] == result["image"].split("?")[0]
        with pytest.raises(ShotgunError):
            client.upload_thumbnail("Asset", 2_000_000_000, str(path))
        client.update("Asset", asset["id"], {"image": None})
        cleared = client.find_one("Asset", [["id", "is", asset["id"]]], ["image", "filmstrip_image"])
        observed = {
            "image_path_matches": asset["image"].startswith(f"{client.base_url}/thumbnail/api_image/"),
            "filmstrip_path_matches": asset["filmstrip_image"].split("?")[0] == f"{client.base_url}/thumbnail/filmstrip/Asset/{asset['id']}",
            "both_cleared": cleared["image"] is None and cleared["filmstrip_image"] is None,
        }
        assert observed == snapshot["thumbnail_mutations"]
        with pytest.raises(HTTPError) as error:
            urlopen(asset["filmstrip_image"])
        assert error.value.code == 404
    finally:
        client.delete("Asset", asset["id"])


def test_share_thumbnails_and_filmstrips(client, snapshot, tmp_path):
    """Share stored images atomically and retain original IDs through repeated shares."""
    project = snapshot["seed"]["project"]
    path = tmp_path / "synthetic.png"
    contents = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
    )
    path.write_bytes(contents)
    assets = []
    try:
        for code in ("share source", "share target", "share second target"):
            assets.append(client.create("Asset", {"project": project, "code": code}))
        source, target, second = assets
        image_id = client.upload_thumbnail("Asset", source["id"], str(path))
        film_id = client.upload_filmstrip_thumbnail("Asset", source["id"], str(path))
        with pytest.raises(ShotgunError):
            client.share_thumbnail(
                [target, {"type": "Asset", "id": 2_000_000_000}], source_entity=source,
            )
        target_before = client.find_one("Asset", [["id", "is", target["id"]]], ["image"])
        shared_image = client.share_thumbnail([target], source_entity=source)
        shared_film = client.share_thumbnail([target], source_entity=source, filmstrip_thumbnail=True)
        source_row = client.find_one("Asset", [["id", "is", source["id"]]], ["image", "filmstrip_image"])
        target_row = client.find_one("Asset", [["id", "is", target["id"]]], ["image", "filmstrip_image"])
        with urlopen(target_row["filmstrip_image"]) as response:
            assert response.read() == contents
        chained_film = client.share_thumbnail([second], source_entity=target, filmstrip_thumbnail=True)
        client.update("Asset", source["id"], {"image": None})
        empty_result = client.share_thumbnail([target], source_entity=source)
        cleared = client.find_one("Asset", [["id", "is", target["id"]]], ["image", "filmstrip_image"])
        assert {
            "invalid_is_atomic": target_before["image"] is None,
            "image_id_matches": shared_image == image_id,
            "film_id_matches": shared_film == film_id,
            "image_url_matches": target_row["image"].split("?")[0] == source_row["image"].split("?")[0],
            "film_url_targets_entity": target_row["filmstrip_image"].split("?")[0].endswith(f"/Asset/{target['id']}"),
            "chained_film_id_matches": chained_film == film_id,
            "empty_clears_only_image": empty_result is None and cleared["image"] is None
            and cleared["filmstrip_image"] == target_row["filmstrip_image"],
        } == snapshot["thumbnail_sharing"]
        upload_id = client.share_thumbnail([target, second], thumbnail_path=str(path))
        shared = [
            client.find_one("Asset", [["id", "is", asset["id"]]], ["image"])["image"]
            for asset in (target, second)
        ]
        assert shared[0].split("?")[0] == shared[1].split("?")[0]
        assert shared[0].split("?")[0].endswith(f"/{upload_id}")
        with sqlite3.connect(client._fake_sg_test_database) as database:
            database.execute(
                "UPDATE Asset SET filmstrip_image = ? WHERE id = ?",
                ("https://example.invalid/filmstrip", source["id"]),
            )
        with pytest.raises(ShotgunError, match="Source filmstrip bytes are unavailable"):
            client.share_thumbnail([target], source_entity=source, filmstrip_thumbnail=True)
        assert client.find_one("Asset", [["id", "is", target["id"]]], ["filmstrip_image"])[
            "filmstrip_image"
        ] == target_row["filmstrip_image"]
    finally:
        for asset in reversed(assets):
            client.delete("Asset", asset["id"])


def test_local_url_attachment_reference_mutations(client, snapshot):
    """Replay local URL path mapping and linked Attachment results from the source."""
    project = snapshot["seed"]["project"]
    roots = {
        "linux": "/fake_sg_local_synthetic",
        "mac": "/Volumes/fake_sg_local_synthetic",
        "windows": "Z:\\fake_sg_local_synthetic",
    }
    storage = client.create("LocalStorage", {
        "code": "synthetic local storage", **{f"{key}_path": value for key, value in roots.items()},
    })
    asset = client.create("Asset", {"project": project, "code": "local attachment replay"})
    attachments = []

    def clean(value):
        """Normalize storage identities and platform roots for fixture comparison."""
        result = {key: item for key, item in value.items() if key not in {"id", "type", "local_path", "url"}}
        if result.get("local_storage") is not None:
            assert result["local_storage"]["id"] == storage["id"]
            result["local_storage"] = "<storage>"
        for platform, root in roots.items():
            key = f"local_path_{platform}"
            if isinstance(result.get(key), str):
                result[key] = result[key].replace(root, f"<{platform}>")
        return result

    try:
        for case in snapshot["local_url_attachments"]:
            value = dict(case["value"])
            for platform, root in roots.items():
                value["local_path"] = value["local_path"].replace(f"<{platform}>", root)
            result = client.update("Asset", asset["id"], {"sg_creative_brief": value})
            assert clean(result["sg_creative_brief"]) == case["result"], case
            attachments = client.find(
                "Attachment", [["attachment_links", "is", asset]],
                ["this_file", "attachment_links", "local_storage"],
                order=[{"field_name": "id", "direction": "asc"}],
            )
            assert all(row["local_storage"]["id"] == storage["id"] for row in attachments)
            observed = [{
                "file": clean(row["this_file"]),
                "file_identity_matches": (
                    row["this_file"].get("type") == "Attachment"
                    and row["this_file"].get("id") == row["id"]
                ),
                "linked_to_asset": any(
                    link["type"] == "Asset" and link["id"] == asset["id"]
                    for link in row["attachment_links"]
                ),
            } for row in attachments]
            assert observed == case["attachments"], case
        previous_count = len(attachments)
        client.update("Asset", asset["id"], {"sg_creative_brief": result["sg_creative_brief"]})
        attachments = client.find("Attachment", [["attachment_links", "is", asset]])
        assert len(attachments) == previous_count + 1
        client.update("LocalStorage", storage["id"], {"windows_path": "Z:\\changed_synthetic"})
        result = client.find_one("Asset", [["id", "is", asset["id"]]], ["sg_creative_brief"])
        assert result["sg_creative_brief"]["local_path_windows"] == "Z:\\changed_synthetic\\folder\\a.txt"
        with pytest.raises(Fault, match="doesn't match any defined Local Storage"):
            client.update("Asset", asset["id"], {"sg_creative_brief": {"local_path": "/not_a_storage/file.txt"}})
    finally:
        for attachment in attachments:
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])
        client.delete("LocalStorage", storage["id"])


def test_local_url_storage_selection(client, snapshot):
    """Choose the longest live storage root and reject non-boundary matches."""
    project = snapshot["seed"]["project"]
    first = client.create("LocalStorage", {
        "code": "synthetic root", "linux_path": "/fake_sg_root",
    })
    second = client.create("LocalStorage", {
        "code": "synthetic nested", "linux_path": "/fake_sg_root/nested",
    })
    asset = client.create("Asset", {"project": project, "code": "storage selection"})
    attachments = []
    try:
        value = client.update("Asset", asset["id"], {
            "sg_creative_brief": {"local_path": "/fake_sg_root/nested/test.txt"},
        })["sg_creative_brief"]
        assert value["local_storage"]["id"] == second["id"]
        assert value["relative_path"] == "test.txt"
        assert value["local_path_windows"] is None
        assert client.delete("LocalStorage", second["id"])
        value = client.update("Asset", asset["id"], {
            "sg_creative_brief": {"local_path": "/fake_sg_root/nested/next.txt"},
        })["sg_creative_brief"]
        assert value["local_storage"]["id"] == first["id"]
        assert value["relative_path"] == "nested/next.txt"
        for path in ("/fake_sg_root", "/fake_sg_root_other/file.txt"):
            with pytest.raises(Fault, match="doesn't match any defined Local Storage"):
                client.update("Asset", asset["id"], {"sg_creative_brief": {"local_path": path}})
        with pytest.raises(Fault, match="invalid/missing url hash string 'local_path'"):
            client.update("Asset", asset["id"], {"sg_creative_brief": {"local_path": ""}})
    finally:
        attachments = client.find("Attachment", [["attachment_links", "is", asset]])
        for attachment in attachments:
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])
        client.delete("LocalStorage", first["id"])
        client.delete("LocalStorage", second["id"])


def test_direct_attachment_local_storage_override(client, snapshot):
    """Derive implicit storage, but preserve an explicit Attachment storage override."""
    project = snapshot["seed"]["project"]
    storage = client.create("LocalStorage", {"code": "direct storage", "linux_path": "/fake_sg_direct"})
    attachments = []
    try:
        for supplied in (None, storage):
            attachment = client.create("Attachment", {
                "project": project,
                "this_file": {"local_path": "/fake_sg_direct/file.txt"},
                "local_storage": supplied,
            }, return_fields=["this_file", "local_storage"])
            attachments.append(attachment)
            assert attachment["local_storage"]["id"] == storage["id"]
            expected = "file.txt" if supplied is None else "/fake_sg_direct/file.txt"
            assert attachment["this_file"]["relative_path"] == expected
            assert attachment["this_file"]["id"] == attachment["id"]
    finally:
        for attachment in attachments:
            client.delete("Attachment", attachment["id"])
        client.delete("LocalStorage", storage["id"])


def test_local_url_unix_root_storage(client, snapshot):
    """Match paths below a Unix root while rejecting the root itself."""
    project = snapshot["seed"]["project"]
    storage = client.create("LocalStorage", {"code": "root storage", "linux_path": "/"})
    asset = client.create("Asset", {"project": project, "code": "root storage URL"})
    try:
        value = client.update("Asset", asset["id"], {
            "sg_creative_brief": {"local_path": "/synthetic/file.txt"},
        })["sg_creative_brief"]
        assert value["local_storage"]["id"] == storage["id"]
        assert value["relative_path"] == "synthetic/file.txt"
        assert value["local_path_linux"] == "/synthetic/file.txt"
        with pytest.raises(Fault, match="doesn't match any defined Local Storage"):
            client.update("Asset", asset["id"], {"sg_creative_brief": {"local_path": "/"}})
    finally:
        for attachment in client.find("Attachment", [["attachment_links", "is", asset]]):
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])
        client.delete("LocalStorage", storage["id"])


def test_uploaded_attachment_round_trip(client, snapshot, tmp_path):
    """Upload a file, read its Attachment and owner, and download the stored bytes."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "upload owner"})
    path = tmp_path / "synthetic.txt"
    contents = b"synthetic upload contents"
    path.write_bytes(contents)
    attachment_id = None
    other_attachment_id = None
    tags = []
    try:
        attachment_id = client.upload(
            "Asset", asset["id"], str(path), field_name="sg_creative_brief",
            display_name="Synthetic Display",
            created_at=datetime(2020, 1, 2, 3, 4, 5, 999999, tzinfo=timezone(timedelta(hours=3))),
            tag_list="synthetic_upload_tag, synthetic_upload_tag, , synthetic_upload_tag_other",
        )
        attachment = client.find_one("Attachment", [["id", "is", attachment_id]], [
            "this_file", "file_size", "created_at", "project", "attachment_links", "tags",
        ])
        tags = list(attachment["tags"])
        assert {tag["name"] for tag in tags} == {"synthetic_upload_tag", "synthetic_upload_tag_other"}
        other_attachment_id = client.upload(
            "Asset", asset["id"], str(path),
            tag_list="SYNTHETIC_UPLOAD_TAG,Synthetic_Upload_CASE,synthetic_upload_case",
        )
        other_attachment = client.find_one("Attachment", [["id", "is", other_attachment_id]], ["tags"])
        assert next(tag for tag in tags if tag["name"] == "synthetic_upload_tag") in other_attachment["tags"]
        new_tag = next(tag for tag in other_attachment["tags"] if tag["name"] == "synthetic_upload_case")
        tags.append(new_tag)
        value = attachment["this_file"]
        assert value == {
            "type": "Attachment", "id": attachment_id, "link_type": "upload",
            "url": f"{client.base_url}/file_serve/attachment/{attachment_id}",
            "name": "Synthetic Display", "content_type": "text/plain",
        }
        assert attachment["file_size"] == len(contents)
        assert attachment["created_at"] == datetime(2020, 1, 2, 0, 4, 5)
        assert attachment["project"]["id"] == project["id"]
        assert any(link["id"] == asset["id"] and link["type"] == "Asset"
                   for link in attachment["attachment_links"])
        owner = client.find_one("Asset", [["id", "is", asset["id"]]], ["sg_creative_brief"])
        assert owner["sg_creative_brief"] == value
        reference = {
            "name": value["name"], "content_type": value["content_type"], "link_type": value["link_type"],
            "file_size": attachment["file_size"],
            "created_at": attachment["created_at"].strftime("%Y-%m-%dT%H:%M:%SZ"),
            "attachment_identity_matches": value["type"] == "Attachment" and value["id"] == attachment_id,
            "download_path_matches": value["url"].endswith(f"/file_serve/attachment/{attachment_id}"),
            "owner_value_matches": owner["sg_creative_brief"] == value,
            "project_matches": attachment["project"]["id"] == project["id"],
            "linked_to_asset": any(link["type"] == "Asset" and link["id"] == asset["id"]
                                   for link in attachment["attachment_links"]),
            "tag_names": sorted(tag["name"].replace("synthetic_upload_tag", "<tag>")
                                for tag in attachment["tags"]),
        }
        assert reference == snapshot["uploaded_attachment"]
        assert client.download_attachment(value) == contents
        assert client.download_attachment(attachment_id) == contents
        with pytest.raises(Fault, match="can't refer to an uploaded file"):
            client.update("Asset", asset["id"], {"sg_creative_brief": value})
        with pytest.raises(Fault, match="can't refer to an uploaded file"):
            client.batch([{"request_type": "update", "entity_type": "Asset",
                           "entity_id": asset["id"], "data": {"sg_creative_brief": value}}])
        assert client.delete("Attachment", attachment_id)
        with pytest.raises(ShotgunFileDownloadError):
            client.download_attachment(attachment_id)
        assert client.revive("Attachment", attachment_id)
        assert client.download_attachment(attachment_id) == contents
        other_client = Shotgun(client.base_url.replace("127.0.0.1", "localhost"),
                               login="test", password="test")
        try:
            other = other_client.find_one("Attachment", [["id", "is", attachment_id]], ["this_file"])
            assert other["this_file"]["url"] == f"{other_client.base_url}/file_serve/attachment/{attachment_id}"
            assert other_client.download_attachment(other["this_file"]) == contents
        finally:
            other_client.close()
    finally:
        if attachment_id is not None:
            client.delete("Attachment", attachment_id)
        if other_attachment_id is not None:
            client.delete("Attachment", other_attachment_id)
        for tag in tags:
            client.delete("Tag", tag["id"])
        client.delete("Asset", asset["id"])


def test_upload_failures_are_atomic(client, snapshot, tmp_path):
    """Reject invalid owners, fields, and unsupported options without leaving Attachments."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "invalid upload owner"})
    path = tmp_path / "synthetic.txt"
    path.write_text("synthetic", encoding="utf-8")
    try:
        for kwargs in ({"field_name": "code"}, {"field_name": "missing"}):
            with pytest.raises(ShotgunError):
                client.upload("Asset", asset["id"], str(path), **kwargs)
        with pytest.raises(ShotgunError):
            client.upload("Asset", 999999999, str(path))
        assert client.find("Attachment", [["attachment_links", "is", asset]]) == []
    finally:
        client.delete("Asset", asset["id"])


def test_web_url_attachment_reference_mutations(client, snapshot):
    """Replay web URL writes and their Attachment records and owner links."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {"project": project, "code": "web attachment replay"})
    attachments = []
    try:
        for case in snapshot["web_url_attachments"]:
            result = client.update("Asset", asset["id"], {"sg_creative_brief": case["value"]})
            assert result["sg_creative_brief"] == case["result"]
            attachments = client.find(
                "Attachment", [["attachment_links", "is", asset]], ["this_file", "attachment_links"],
                order=[{"field_name": "id", "direction": "asc"}],
            )
            observed = [{
                "file": {key: row["this_file"][key] for key in ("url", "name", "content_type", "link_type")},
                "file_identity_matches": (
                    row["this_file"].get("type") == "Attachment"
                    and row["this_file"].get("id") == row["id"]
                ),
                "linked_to_asset": any(
                    link["type"] == "Asset" and link["id"] == asset["id"]
                    for link in row["attachment_links"]
                ),
            } for row in attachments]
            assert observed == case["attachments"]
    finally:
        for attachment in attachments:
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])


def test_web_url_attachment_creation_and_batch_rollback(client, snapshot):
    """Link only an updated field's Attachment, and roll it back with a failed batch."""
    project = snapshot["seed"]["project"]
    asset = client.create("Asset", {
        "sg_creative_brief": {"url": "https://example.invalid/create"},
        "project": project, "code": "web attachment create",
    })
    try:
        def linked():
            """Read the Attachments generated for this disposable owner."""
            return client.find(
                "Attachment", [["attachment_links", "is", asset]], ["project", "this_file"],
            )

        # Shotgun doesn't link the file a record is created with.
        assert linked() == []
        created = asset["sg_creative_brief"]
        file = client.find_one("Attachment", [["id", "is", created["id"]]], ["project", "this_file"])
        assert file["project"] is None and file["this_file"]["id"] == file["id"]
        client.update("Asset", asset["id"], {"sg_creative_brief": {
            **file["this_file"], "url": "https://example.invalid/reassigned",
            "storage": "ignored", "relative_path": "ignored", "local_path_linux": None,
        }})
        reassigned = linked()
        assert [row["this_file"]["url"] for row in reassigned] == ["https://example.invalid/reassigned"]
        assert reassigned[0]["project"]["id"] == project["id"]
        with pytest.raises(Fault):
            client.batch([
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"sg_creative_brief": {"url": "https://example.invalid/rollback"}}},
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"missing_field": "invalid"}},
            ])
        assert linked() == reassigned
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["sg_creative_brief"])[
            "sg_creative_brief"
        ]["url"] == "https://example.invalid/reassigned"
    finally:
        for attachment in [*linked(), asset["sg_creative_brief"]]:
            client.delete("Attachment", attachment["id"])
        client.delete("Asset", asset["id"])


def test_web_url_mutations_and_readback(client, snapshot):
    """Round-trip web URL objects and reject malformed URLs without changing the value."""
    project = snapshot["seed"]["project"]
    record = client.create("Asset", {
        "project": project, "code": "web URL",
        "sg_creative_brief": {"url": "https://example.invalid/test"},
    })
    filters = [["id", "is", record["id"]]]
    expected = {
        "url": "https://example.invalid/test", "name": "https://example.invalid/test",
        "content_type": None, "link_type": "web",
    }
    try:
        # Creates and reads name the Attachment holding the link, but updates don't.
        holder = {"type": "Attachment", "id": record["sg_creative_brief"]["id"]}
        assert record["sg_creative_brief"] == expected | holder
        expected["name"] = "Example"
        expected["content_type"] = "text/plain"
        result = client.update("Asset", record["id"], {"sg_creative_brief": {
            "url": expected["url"], "name": "Example", "content_type": "text/plain",
        }})
        assert result["sg_creative_brief"] == expected
        with pytest.raises(Fault, match="invalid/missing url hash string 'url'"):
            client.update("Asset", record["id"], {
                "sg_fake_sg_text": "must roll back", "sg_creative_brief": {"url": "not-url"},
            })
        found = client.find_one("Asset", filters, ["sg_creative_brief"])["sg_creative_brief"]
        assert found["id"] > holder["id"]
        assert found == expected | {"type": "Attachment", "id": found["id"]}
        assert client.find_one("Asset", filters, ["sg_fake_sg_text"])["sg_fake_sg_text"] is None
        assert client.update("Asset", record["id"], {
            "sg_creative_brief": {"link_type": "local", "url": expected["url"]},
        })["sg_creative_brief"] == expected
        assert client.update("Asset", record["id"], {
            "sg_creative_brief": {"url": expected["url"], "name": None, "content_type": None},
        })["sg_creative_brief"] == expected
        assert client.update("Asset", record["id"], {
            "sg_creative_brief": {"url": expected["url"], "name": "", "content_type": ""},
        })["sg_creative_brief"] == {
            "url": expected["url"], "name": expected["url"], "content_type": None, "link_type": "web",
        }
        with pytest.raises(Fault, match="doesn't match any defined Local Storage"):
            client.update("Asset", record["id"], {
                "sg_creative_brief": {"local_path": "/synthetic"},
            })
        assert client.update("Asset", record["id"], {"sg_creative_brief": None})["sg_creative_brief"] is None
    finally:
        client.delete("Asset", record["id"])
