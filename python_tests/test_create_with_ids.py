"""Check that creates can choose record IDs by default, and fault like the reference server when disabled.

``start_server(..., create_with_ids=True)``, the default, lets unit tests
create records with stable IDs. A supplied ``id`` must be unused by any
record of that type, active or retired. ``create_with_ids=False`` keeps the
reference server's behavior: it rejects ``id`` on create as read only,
including inside a batch, which rolls back the whole batch.
"""

from __future__ import annotations

import pytest
from shotgun_api3 import Fault, Shotgun

from scripts.shotgun_rest_client import RestShotgun
from test_standard_mutations import CALLER_LOGIN, build_database


def connect(tmp_path, **options) -> tuple[Shotgun, RestShotgun, dict]:
    """Start a standard-schema server with ``options`` and return JSON-RPC and REST clients and a Project."""
    from fake_sg import start_server

    path = tmp_path / "schema.sqlite"
    build_database(path)
    base = f"http://127.0.0.1:{start_server(str(path), **options)}"
    rpc = Shotgun(base, login=CALLER_LOGIN, password="not-checked", convert_datetimes_to_utc=False)
    project = rpc.create("Project", {"name": "create with ids"})
    return rpc, RestShotgun(base, login=CALLER_LOGIN, password="not-checked"), project


def test_create_uses_requested_ids_by_default(tmp_path):
    """Store a supplied ID, continue generated IDs after it, and refuse IDs already in use."""
    rpc, rest, project = connect(tmp_path)
    created = rpc.create("Shot", {"id": 1000, "code": "chosen", "project": project})
    assert created["id"] == 1000
    assert rpc.find_one("Shot", [["id", "is", 1000]], ["code"])["code"] == "chosen"
    # Generated IDs continue after the highest ID used, and a lower unused ID
    # does not move them backwards. The test schema starts its sequences high.
    assert rpc.create("Shot", {"id": 900000, "code": "high", "project": project})["id"] == 900000
    assert rpc.create("Shot", {"code": "generated", "project": project})["id"] == 900001
    assert rpc.create("Shot", {"id": 5, "code": "low", "project": project})["id"] == 5
    assert rpc.create("Shot", {"code": "next", "project": project})["id"] == 900002

    with pytest.raises(Fault, match=r"API create\(\) CRUD ERROR #6: Create failed for \[Shot\]: id 1000 is already in use\."):
        rpc.create("Shot", {"id": 1000, "code": "again", "project": project})
    rpc.delete("Shot", 5)
    with pytest.raises(Fault, match="id 5 is already in use"):
        rpc.create("Shot", {"id": 5, "code": "retired", "project": project})
    for bad in (0, -1, "7", 2**31):
        with pytest.raises(Fault, match=r"Shot\.id must be a positive integer"):
            rpc.create("Shot", {"id": bad, "code": "bad", "project": project})

    # IDs are per entity type, so another type may reuse 1000.
    assert rpc.create("Asset", {"id": 1000, "code": "asset", "project": project})["id"] == 1000

    results = rpc.batch([
        {"request_type": "create", "entity_type": "Shot", "data": {"id": 2000, "code": "b1", "project": project}},
        {"request_type": "create", "entity_type": "Shot", "data": {"code": "b2", "project": project}},
    ])
    assert [result["id"] for result in results] == [2000, 900003]
    with pytest.raises(Fault, match=r"request with index 1 failed\.  All requests rolled back\.\n.*id 2000 is already in use"):
        rpc.batch([
            {"request_type": "create", "entity_type": "Shot", "data": {"id": 3000, "code": "rolled", "project": project}},
            {"request_type": "create", "entity_type": "Shot", "data": {"id": 2000, "code": "dup", "project": project}},
        ])
    assert rpc.find("Shot", [["id", "is", 3000]]) == []

    assert rest.create("Shot", {"id": 4000, "code": "rest", "project": project})["id"] == 4000
    rpc.close()


def test_create_rejects_ids_when_disabled(tmp_path):
    """Fault on ``id`` as read only, with the reference server's messages, and roll back batches."""
    rpc, _rest, project = connect(tmp_path, create_with_ids=False)
    with pytest.raises(Fault) as error:
        rpc.create("Shot", {"id": 1000, "code": "chosen", "project": project})
    assert str(error.value) == 'API create() Shot.id is read only:\n{"field_name" => "id", "value" => 1000}'
    with pytest.raises(Fault) as error:
        rpc.batch([
            {"request_type": "create", "entity_type": "Shot", "data": {"code": "kept?", "project": project}},
            {"request_type": "create", "entity_type": "Shot", "data": {"id": 1000, "code": "x", "project": project}},
        ])
    assert str(error.value) == (
        "API batch() request with index 1 failed.  All requests rolled back.\n"
        'API create() Shot.id is read only:\n{"field_name" => "id", "value" => 1000}'
    )
    assert rpc.find("Shot", []) == []
    rpc.close()
