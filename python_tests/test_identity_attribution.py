"""Check how writes attribute records to the calling human user or script.

Uses an isolated copy of the synthetic site with human and script callers to
check ``created_by``, ``updated_by``, defaults, cascades, and upload side
effects, as observed on the reference server.
"""

import base64
import sqlite3
from datetime import datetime, timezone

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import Fault


@pytest.fixture
def identity_clients(client, tmp_path):
    """Start an isolated server with synthetic human and script identities."""
    from fake_sg import start_server

    path = tmp_path / "identity.sqlite"
    with sqlite3.connect(client._fake_sg_test_database) as source, sqlite3.connect(path) as database:
        source.backup(database)
        human_id = database.execute("SELECT COALESCE(MAX(id), 0) + 1 FROM HumanUser").fetchone()[0]
        database.execute(
            "INSERT INTO HumanUser (id, cached_display_name, login) VALUES (?, ?, ?)",
            (human_id, "Synthetic human", "synthetic-human"),
        )
        database.execute(
            "CREATE TABLE ApiUser (id INTEGER PRIMARY KEY, firstname TEXT, cached_display_name TEXT)"
        )
        database.execute("INSERT INTO _fake_sg_entities (name, official_schema) VALUES ('ApiUser', '{}')")
        database.execute(
            "INSERT INTO _fake_sg_display_columns (entity_type, name, data_type, value_column) "
            "VALUES ('ApiUser', 'firstname', 'text', 'firstname'), "
            "('ApiUser', 'cached_display_name', 'text', 'cached_display_name')"
        )
        database.execute(
            "INSERT INTO ApiUser VALUES (1, 'synthetic-script', 'Synthetic script')"
        )
        for kind in ("Asset", "Task", "Version", "Attachment"):
            fields = ["created_by", "updated_by"]
            if kind == "Version":
                fields.append("user")
            for name in fields:
                database.execute(f'ALTER TABLE "{kind}" ADD COLUMN "{name}__type" TEXT')
                database.execute(f'ALTER TABLE "{kind}" ADD COLUMN "{name}__id" INTEGER')
                database.execute(
                    "INSERT INTO _fake_sg_display_columns "
                    "(entity_type, name, data_type, entity_type_column, entity_id_column, official_schema) "
                    "VALUES (?, ?, 'entity', ?, ?, ?)",
                    (kind, name, f"{name}__type", f"{name}__id",
                     '{"properties":{"valid_types":{"value":["HumanUser","ApiUser"]}}}'),
                )
    base_url = f"http://127.0.0.1:{start_server(str(path))}"
    human = Shotgun(base_url, login="synthetic-human", password="not-checked", convert_datetimes_to_utc=False)
    script = Shotgun(base_url, script_name="synthetic-script", api_key="not-checked", convert_datetimes_to_utc=False)
    yield human, script, {"type": "HumanUser", "id": human_id}, {"type": "ApiUser", "id": 1}, path
    human.close()
    script.close()


def assert_actor(value, actor):
    """Compare an entity link to a synthetic actor without depending on display names."""
    assert value is not None
    assert value["type"] == actor["type"]
    assert value["id"] == actor["id"]


def test_timelog_creation_defaults_and_project(identity_clients, snapshot):
    """Default omitted TimeLog fields while preserving explicit nulls and project rules."""
    human, _, actor, _, _ = identity_clients
    project = snapshot["seed"]["project"]
    before = datetime.now(timezone.utc).date()
    record = human.create("TimeLog", {"project": project}, return_fields=["date", "duration", "user"])
    after = datetime.now(timezone.utc).date()
    explicit = human.create("TimeLog", {
        "project": project, "date": None, "duration": None, "user": None,
    })
    try:
        assert record["date"] in (before.isoformat(), after.isoformat())
        assert record["duration"] == 0
        assert_actor(record["user"], actor)
        assert explicit["date"] is None and explicit["duration"] is None and explicit["user"] is None
        with pytest.raises(Fault, match="missing 'project' attribute"):
            human.create("TimeLog", {"duration": 3})
        with pytest.raises(Fault, match="Project entities must belong to a project"):
            human.update("TimeLog", record["id"], {"project": None})
        human.update("TimeLog", record["id"], {"date": None, "user": None})
        assert human.find_one("TimeLog", [["id", "is", record["id"]]], ["date", "user"])["date"] is None
    finally:
        human.delete("TimeLog", record["id"])
        human.delete("TimeLog", explicit["id"])


def test_claimed_user_and_script_attribution(identity_clients, snapshot):
    """Attribute creates and sessions to matching users without authenticating credentials."""
    from fake_sg import start_server
    from scripts.capture_shotgun_queries import capture_actor_mutations

    human, script, human_actor, script_actor, path = identity_clients
    project = snapshot["seed"]["project"]
    created = []
    sessions = []
    try:
        for caller, settings in (
            (human, {"login": "synthetic-human"}),
            (script, {"script_name": "synthetic-script"}),
        ):
            assert capture_actor_mutations(caller, snapshot["seed"], settings, []) == snapshot["actor_mutations"]
        for caller, actor in ((human, human_actor), (script, script_actor)):
            asset = caller.create(
                "Asset", {"project": project, "code": "actor create"},
                return_fields=["created_by", "updated_by"],
            )
            created.append(asset)
            assert_actor(asset["created_by"], actor)
            assert_actor(asset["updated_by"], actor)
            token_client = Shotgun(
                human.base_url, session_token=caller.get_session_token(),
                convert_datetimes_to_utc=False,
            )
            sessions.append(token_client)
            version = token_client.create(
                "Version", {"project": project, "code": "actor session"},
                return_fields=["created_by", "updated_by", "user"],
            )
            created.append(version)
            for name in ("created_by", "updated_by", "user"):
                assert_actor(version[name], actor)
        assert sessions[0].config.session_token != sessions[1].config.session_token
        version = script.create(
            "Version", {"project": project, "code": "explicit user", "user": None},
            return_fields=["user"],
        )
        created.append(version)
        assert version["user"] is None
        unknown = Shotgun(human.base_url, login="unknown", password="anything", convert_datetimes_to_utc=False)
        sessions.append(unknown)
        asset = unknown.create(
            "Asset", {"project": project, "code": "unknown actor"}, return_fields=["created_by", "updated_by"],
        )
        created.append(asset)
        assert asset["created_by"] is None and asset["updated_by"] is None
        upper_human = Shotgun(
            human.base_url, login="SYNTHETIC-HUMAN", password="anything", convert_datetimes_to_utc=False,
        )
        upper_script = Shotgun(
            human.base_url, script_name="SYNTHETIC-SCRIPT", api_key="anything", convert_datetimes_to_utc=False,
        )
        sessions.extend([upper_human, upper_script])
        for caller, expected in ((upper_human, human_actor), (upper_script, None)):
            entity = caller.create(
                "Asset", {"project": project, "code": "case actor"}, return_fields=["created_by"],
            )
            created.append(entity)
            if expected is None:
                assert entity["created_by"] is None
            else:
                assert_actor(entity["created_by"], expected)
        other_server = Shotgun(
            f"http://127.0.0.1:{start_server(str(path))}",
            session_token=human.get_session_token(), convert_datetimes_to_utc=False,
        )
        sessions.append(other_server)
        # Sessions live in the database, so every server sharing it accepts the token.
        entity = other_server.create(
            "Asset", {"project": project, "code": "shared session token"}, return_fields=["created_by"],
        )
        created.append(entity)
        assert_actor(entity["created_by"], human_actor)
        with sqlite3.connect(path) as database:
            duplicate_id = database.execute("SELECT MAX(id) + 1 FROM HumanUser").fetchone()[0]
            database.execute(
                "INSERT INTO HumanUser (id, cached_display_name, login) VALUES (?, ?, ?)",
                (duplicate_id, "Duplicate synthetic human", "synthetic-human"),
            )
        try:
            with pytest.raises(Fault, match="Caller identity matches more than one active user"):
                human.create("Asset", {"project": project, "code": "ambiguous actor"})
        finally:
            with sqlite3.connect(path) as database:
                database.execute("DELETE FROM HumanUser WHERE id = ?", (duplicate_id,))
    finally:
        for entity in reversed(created):
            human.delete(entity["type"], entity["id"])
        for caller in sessions:
            caller.close()


def test_claimed_identity_updates_cascades_and_batch_rollback(identity_clients, snapshot):
    """Preserve actor attribution through changes, retirement cascades, and failed batches."""
    human, script, human_actor, script_actor, _ = identity_clients
    project = snapshot["seed"]["project"]
    asset = human.create("Asset", {"project": project, "code": "actor cascade"})
    task = human.create("Task", {
        "project": project, "content": "actor cascade", "entity": {"type": "Asset", "id": asset["id"]},
    })

    def author(entity, retired=False):
        """Read the current updater in the requested retirement state."""
        row = human.find_one(
            entity["type"], [["id", "is", entity["id"]]], ["updated_by"], retired_only=retired,
        )
        return row["updated_by"]

    try:
        script.update("Asset", asset["id"], {"code": "actor cascade"})
        assert_actor(author(asset), human_actor)
        script.update("Asset", asset["id"], {"code": "actor changed"})
        assert_actor(author(asset), script_actor)
        human.update("Asset", asset["id"], {"code": "actor before batch"})
        with pytest.raises(Fault):
            script.batch([
                {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
                 "data": {"code": "rolled back actor"}},
                {"request_type": "create", "entity_type": "Asset",
                 "data": {"project": project, "code": "invalid", "sg_fake_sg_list": "not-valid"}},
            ])
        assert_actor(author(asset), human_actor)
        assert human.find_one("Asset", [["id", "is", asset["id"]]], ["code"])["code"] == "actor before batch"
        result = script.batch([
            {"request_type": "update", "entity_type": "Asset", "entity_id": asset["id"],
             "data": {"code": "actor committed batch"}},
            {"request_type": "create", "entity_type": "Version",
             "data": {"project": project, "code": "actor batch version"},
             "return_fields": ["created_by", "updated_by", "user"]},
        ])
        version = result[1]
        try:
            assert_actor(author(asset), script_actor)
            for name in ("created_by", "updated_by", "user"):
                assert_actor(version[name], script_actor)
        finally:
            human.delete("Version", version["id"])
        script.delete("Asset", asset["id"])
        assert_actor(author(asset, True), script_actor)
        assert_actor(author(task, True), script_actor)
        script.revive("Asset", asset["id"])
        assert_actor(author(asset), script_actor)
        assert_actor(author(task), script_actor)
    finally:
        human.delete("Task", task["id"])
        human.delete("Asset", asset["id"])


def test_claimed_identity_upload_side_effects(identity_clients, snapshot, tmp_path):
    """Attribute automatic Attachments and uploaded thumbnails to their caller."""
    human, script, human_actor, script_actor, _ = identity_clients
    project = snapshot["seed"]["project"]
    image = tmp_path / "actor.png"
    image.write_bytes(base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
    ))
    asset = human.create("Asset", {"project": project, "code": "actor upload"})
    attachments = []
    try:
        script.update("Asset", asset["id"], {"sg_creative_brief": {"url": "https://example.invalid/actor"}})
        linked = human.find("Attachment", [["attachment_links", "is", asset]], ["created_by", "updated_by"])
        attachments.extend(linked)
        assert len(linked) == 1
        assert_actor(linked[0]["created_by"], script_actor)
        assert_actor(linked[0]["updated_by"], script_actor)
        human.update("Asset", asset["id"], {"code": "actor reset"})
        uploaded_id = script.upload("Asset", asset["id"], str(image))
        uploaded = human.find_one("Attachment", [["id", "is", uploaded_id]], ["created_by", "updated_by"])
        attachments.append(uploaded)
        assert_actor(uploaded["created_by"], script_actor)
        assert_actor(uploaded["updated_by"], script_actor)
        current = human.find_one("Asset", [["id", "is", asset["id"]]], ["updated_by"])
        assert_actor(current["updated_by"], human_actor)
        script.upload_thumbnail("Asset", asset["id"], str(image))
        current = human.find_one("Asset", [["id", "is", asset["id"]]], ["updated_by"])
        assert_actor(current["updated_by"], script_actor)
    finally:
        for attachment in attachments:
            human.delete("Attachment", attachment["id"])
        human.delete("Asset", asset["id"])
