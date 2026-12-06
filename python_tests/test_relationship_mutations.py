"""Check writes to single-entity, multi-entity, reverse, and symmetric links.

Covers captured reference relationship mutations, update modes, Connection
row identity and uniqueness, and links to retired or illegal targets.
"""

import sqlite3

import pytest
from shotgun_api3.shotgun import Fault


def test_relationship_mutation_reference_cases(client, snapshot):
    """Compare reverse links, connection uniqueness, and cascades with source observations."""
    from scripts.capture_shotgun_queries import capture_relationship_mutations

    actual = capture_relationship_mutations(client, snapshot["seed"], [])
    expected = snapshot["relationship_mutations"]
    actual_revive_error = actual.pop("duplicate_revive_error")
    expected_revive_error = expected["duplicate_revive_error"]
    assert expected_revive_error.startswith(actual_revive_error)
    assert actual == {key: value for key, value in expected.items() if key != "duplicate_revive_error"}


def test_multi_entity_update_modes(client, snapshot):
    """Reconcile multi-entity links while retaining unchanged connection metadata."""
    note_id = snapshot["seed"]["entities"]["note_0"]["id"]
    asset = snapshot["seed"]["entities"]["asset_alpha"]
    shot = snapshot["seed"]["entities"]["shot"]
    filters = [["id", "is", note_id]]
    with sqlite3.connect(client._fake_sg_test_database) as database:
        database.execute("ALTER TABLE NoteLink ADD COLUMN test_metadata TEXT")
        database.execute(
            "UPDATE NoteLink SET test_metadata = 'preserved' WHERE source__id = ? AND target__id = ?",
            (note_id, asset["id"]),
        )
    try:
        result = client.update("Note", note_id, {"note_links": [asset, shot]})
        assert {link["id"] for link in result["note_links"]} == {asset["id"], shot["id"]}
        client.update("Note", note_id, {"note_links": [shot]}, multi_entity_update_modes={"note_links": "add"})
        with sqlite3.connect(client._fake_sg_test_database) as database:
            assert database.execute(
                "SELECT test_metadata FROM NoteLink WHERE source__id = ? AND target__id = ?",
                (note_id, asset["id"]),
            ).fetchone() == ("preserved",)
            assert database.execute("SELECT COUNT(*) FROM NoteLink WHERE source__id = ?", (note_id,)).fetchone()[0] == 2
        client.update("Note", note_id, {"note_links": [shot]}, multi_entity_update_modes={"note_links": "remove"})
        assert [link["id"] for link in client.find_one("Note", filters, ["note_links"])["note_links"]] == [asset["id"]]
        with pytest.raises(Fault):
            client.update("Note", note_id, {"note_links": [{"type": "Shot", "id": -1}]})
    finally:
        try:
            client.update("Note", note_id, {"note_links": [asset]})
        finally:
            with sqlite3.connect(client._fake_sg_test_database) as database:
                database.execute("ALTER TABLE NoteLink DROP COLUMN test_metadata")


def test_relink_allocates_a_new_connection_id(client, snapshot):
    """Unlinking and relinking the latest connection must not reuse its identity."""
    project = snapshot["seed"]["project"]
    shot = client.create("Shot", {"project": project, "code": "connection identity"})
    asset = client.create("Asset", {"project": project, "code": "connection identity", "shots": [shot]})
    filters = [["asset", "is", asset], ["shot", "is", shot]]
    try:
        original = client.find_one("AssetShotConnection", filters, [])["id"]
        client.update("Asset", asset["id"], {"shots": []})
        client.update("Asset", asset["id"], {"shots": [shot]})
        replacement = client.find_one("AssetShotConnection", filters, [])["id"]
        assert replacement > original
    finally:
        client.delete("Asset", asset["id"])
        client.delete("Shot", shot["id"])


@pytest.mark.parametrize("retired_type", ["Shot", "Asset"])
def test_retired_connection_endpoints_hide_links_until_revived(client, snapshot, retired_type):
    """Retirement hides both relationship directions and the connection without deleting it."""
    project = snapshot["seed"]["project"]
    shot = client.create("Shot", {"project": project, "code": "retirement visibility"})
    asset = client.create("Asset", {"project": project, "code": "retirement visibility", "shots": [shot]})
    filters = [["asset", "is", asset], ["shot", "is", shot]]
    retired = shot if retired_type == "Shot" else asset
    try:
        original = client.find_one("AssetShotConnection", filters, [])["id"]
        assert client.delete(retired_type, retired["id"])
        asset_row = client.find_one("Asset", [["id", "is", asset["id"]]], ["shots"],
                                    retired_only=retired_type == "Asset")
        shot_row = client.find_one("Shot", [["id", "is", shot["id"]]], ["assets"],
                                   retired_only=retired_type == "Shot")
        assert asset_row["shots"] == []
        assert shot_row["assets"] == []
        assert client.find_one("AssetShotConnection", filters) is None
        assert client.find_one("AssetShotConnection", filters, retired_only=True) is None
        assert client.find_one("Asset", [["shots", "is", shot]]) is None
        assert client.find_one("Asset", [["shots.Shot.code", "is", "retirement visibility"]]) is None
        client.update("Asset", asset["id"], {"shots": []})
        if retired_type == "Shot":
            with pytest.raises(Fault, match="Value is not legal"):
                client.update("Asset", asset["id"], {"shots": [shot]},
                              multi_entity_update_modes={"shots": "remove"})
        assert client.revive(retired_type, retired["id"])
        assert client.find_one("AssetShotConnection", filters, [])["id"] == original
        assert client.find_one("Asset", [["id", "is", asset["id"]]], ["shots"])["shots"][0]["id"] == shot["id"]
    finally:
        client.revive(retired_type, retired["id"])
        client.delete("Asset", asset["id"])
        client.delete("Shot", shot["id"])


def test_direct_connection_uniqueness_and_revival(client, snapshot):
    """Direct connections can be replaced while retired but not revived over an active duplicate."""
    project = snapshot["seed"]["project"]
    shot = client.create("Shot", {"project": project, "code": "direct connection"})
    asset = client.create("Asset", {"project": project, "code": "direct connection"})
    first = second = None
    try:
        first = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
        with pytest.raises(Fault, match="There is already a connection between the entities"):
            client.create("AssetShotConnection", {"asset": asset, "shot": shot})
        with pytest.raises(Fault, match="editable on create only"):
            client.update("AssetShotConnection", first["id"], {"shot": shot})
        assert client.delete("AssetShotConnection", first["id"])
        second = client.create("AssetShotConnection", {"asset": asset, "shot": shot})
        assert second["id"] != first["id"]
        with pytest.raises(Fault, match="non-unique value"):
            client.revive("AssetShotConnection", first["id"])
        assert client.delete("AssetShotConnection", second["id"])
        assert client.revive("AssetShotConnection", first["id"])
        links = client.find_one("Asset", [["id", "is", asset["id"]]], ["shots"])["shots"]
        assert [link["id"] for link in links] == [shot["id"]]
    finally:
        if first:
            client.delete("AssetShotConnection", first["id"])
        if second:
            client.delete("AssetShotConnection", second["id"])
        client.delete("Asset", asset["id"])
        client.delete("Shot", shot["id"])


def test_symmetric_connections_read_and_write_both_directions(client, snapshot):
    """Keep symmetric links bidirectional, unique, and removable from either end."""
    project = snapshot["seed"]["project"]
    assets = [
        client.create("Asset", {"project": project, "code": f"symmetric-{index}"})
        for index in range(3)
    ]
    first, second, third = assets
    try:
        client.update("Asset", first["id"], {"siblings": [second]})
        reverse = client.find_one("Asset", [["id", "is", second["id"]]], ["siblings"])
        assert [link["id"] for link in reverse["siblings"]] == [first["id"]]
        assert client.find_one("Asset", [["id", "is", second["id"]], ["siblings", "is", first]])
        assert client.find_one("Asset", [
            ["id", "is", second["id"]], ["siblings.Asset.code", "is", "symmetric-0"],
        ])
        client.update("Asset", second["id"], {"siblings": [first, third, second]})
        links = client.find_one("Asset", [["id", "is", second["id"]]], ["siblings"])["siblings"]
        assert {link["id"] for link in links} == {first["id"], second["id"], third["id"]}
        assert len(links) == 3
        client.update("Asset", first["id"], {"siblings": [second]},
                      multi_entity_update_modes={"siblings": "remove"})
        links = client.find_one("Asset", [["id", "is", second["id"]]], ["siblings"])["siblings"]
        assert {link["id"] for link in links} == {second["id"], third["id"]}
        with sqlite3.connect(client._fake_sg_test_database) as database:
            assert database.execute(
                "SELECT COUNT(*) FROM AssetSiblingConnection WHERE source__id = ? OR target__id = ?",
                (second["id"], second["id"]),
            ).fetchone()[0] == 2
    finally:
        for asset in assets:
            client.delete("Asset", asset["id"])


def test_single_entity_reverse_updates_and_polymorphic_owners(client, snapshot):
    """Reverse writes update the child reference and move it between allowed owner types."""
    project = snapshot["seed"]["project"]
    parent = client.create("Asset", {"project": project, "code": "reverse parent"})
    child = client.create("Asset", {"project": project, "code": "reverse child"})
    shot = client.create("Shot", {"project": project, "code": "reverse shot"})
    try:
        client.update("Asset", child["id"], {"sg_fake_sg_entity": parent})
        links = client.find_one("Asset", [["id", "is", parent["id"]]], ["sg_assets"])["sg_assets"]
        assert [link["id"] for link in links] == [child["id"]]
        assert client.find_one("Asset", [["id", "is", parent["id"]], ["sg_assets", "is", child]])
        assert client.find_one("Asset", [
            ["id", "is", parent["id"]], ["sg_assets.Asset.code", "is", "reverse child"],
        ])
        client.update("Shot", shot["id"], {"sg_assets": [child]})
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["sg_fake_sg_entity"])["sg_fake_sg_entity"]["id"] == shot["id"]
        assert client.find_one("Asset", [["id", "is", parent["id"]]], ["sg_assets"])["sg_assets"] == []
        client.update("Shot", shot["id"], {"sg_assets": [child]},
                      multi_entity_update_modes={"sg_assets": "remove"})
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["sg_fake_sg_entity"])["sg_fake_sg_entity"] is None
        client.update("Asset", parent["id"], {"sg_assets": [child]})
        assert client.delete("Asset", parent["id"])
        child_filters = [["id", "is", child["id"]]]
        child_row = client.find_one("Asset", child_filters,
                                    ["sg_fake_sg_entity", "sg_fake_sg_entity.Asset.code"])
        assert child_row["sg_fake_sg_entity"] is None
        assert child_row["sg_fake_sg_entity.Asset.code"] is None
        assert client.find_one("Asset", child_filters + [["sg_fake_sg_entity", "is", None]])
        assert client.find_one("Asset", child_filters + [["sg_fake_sg_entity", "is", parent]]) is None
        links = client.find_one("Asset", [["id", "is", parent["id"]]], ["sg_assets"],
                                retired_only=True)["sg_assets"]
        assert [link["id"] for link in links] == [child["id"]]
        client.update("Asset", parent["id"], {"sg_assets": []})
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["sg_fake_sg_entity"])["sg_fake_sg_entity"] is None
    finally:
        client.revive("Asset", parent["id"])
        client.delete("Asset", parent["id"])
        client.delete("Asset", child["id"])
        client.delete("Shot", shot["id"])


def test_single_entity_rejects_retired_or_illegal_targets(client, snapshot):
    """Reject missing, retired, and incompatible targets without changing the stored link."""
    project = snapshot["seed"]["project"]
    parent = client.create("Asset", {"project": project, "code": "illegal target"})
    child = client.create("Asset", {"project": project, "code": "target validation"})
    try:
        client.delete("Asset", parent["id"])
        message = "API update() CRUD ERROR #5: Update failed for [Asset.sg_fake_sg_entity]: Value is not legal."
        for value in (parent, {"type": "Asset", "id": -1},
                      {"type": "Asset", "id": 99999999}, {"type": "HumanUser", "id": 1}):
            with pytest.raises(Fault) as error:
                client.update("Asset", child["id"], {"sg_fake_sg_entity": value})
            assert str(error.value) == message
        assert client.find_one("Asset", [["id", "is", child["id"]]], ["sg_fake_sg_entity"])["sg_fake_sg_entity"] is None
    finally:
        client.delete("Asset", child["id"])
        client.delete("Asset", parent["id"])
