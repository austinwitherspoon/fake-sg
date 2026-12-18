"""Check link filter references and sort orders against behavior seen on a real site.

Shotgun fails strict `in` / `not_in` link filters that reference an existing
entity of a type the field doesn't allow, and falls back to link presence when
none of the referenced entities exist. Sorts ignore unknown fields, put nulls
last, compare text case-insensitively, and order entity fields by display name.
The server uses the standard-field schema fixture from
``test_standard_mutations.py``.
"""

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import Fault

from test_standard_mutations import CALLER_LOGIN, build_database

MISSING_ID = 99999999


@pytest.fixture(scope="module")
def client(tmp_path_factory):
    """Start a server on the standard schema and connect as a known user."""
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("links") / "links.sqlite"
    build_database(path)
    port = start_server(str(path)).port
    shotgun = Shotgun(f"http://127.0.0.1:{port}", login=CALLER_LOGIN, password="not-checked")
    yield shotgun
    shotgun.close()


@pytest.fixture(scope="module")
def records(client):
    """Create a project, a parent Asset linked to a child, and a Shot to reference."""
    project = client.create("Project", {"name": "links"})
    child = client.create("Asset", {"code": "Beta", "project": project})
    parent = client.create(
        "Asset", {"code": "alpha", "project": project, "assets": [child], "description": "kept"},
    )
    shot = client.create("Shot", {"code": "shot", "project": project})
    return {"project": project, "parent": parent, "child": child, "shot": shot}


def ids(client, entity_type, filters, **kwargs):
    """Return the IDs `find` returns, in order."""
    return [record["id"] for record in client.find(entity_type, filters, ["id"], **kwargs)]


def crud_error(entity_type):
    """Return the generic read failure Shotgun raises while running SQL."""
    return f"API read() CRUD ERROR #10: Read failed for entity type [{entity_type}]"


def test_strict_link_filters_reject_existing_wrong_types(client, records):
    """Fail strict filters naming an existing entity whose type the field can't hold."""
    shot = records["shot"]
    for path in ("assets", "project"):
        for relation in ("in", "not_in"):
            with pytest.raises(Fault) as error:
                client.find("Asset", [[path, relation, [shot]]])
            assert str(error.value) == crud_error("Asset")
    # Custom-style `sg_*` fields and reverse fields don't check reference types.
    assert ids(client, "Shot", [["sg_sequence", "in", [records["parent"]]]]) == []
    # Dotted hops to a type a strict link can't hold fail; custom links never match.
    with pytest.raises(Fault) as error:
        client.find("Asset", [["project.Shot.code", "is", "x"]])
    assert str(error.value) == crud_error("Asset")
    assert ids(client, "Shot", [["sg_sequence.Asset.code", "is", "x"]]) == []
    # A wrong type that doesn't exist only takes part in the presence fallback.
    missing_shot = {"type": "Shot", "id": MISSING_ID}
    assert records["child"]["id"] in ids(client, "Asset", [["assets", "in", [missing_shot]]])


def test_strict_multi_entity_filters_fall_back_to_link_presence(client, records):
    """Treat `in` as "no links" and `not_in` as "has links" when no referenced entity exists."""
    parent, child = records["parent"]["id"], records["child"]["id"]
    scope = ["id", "in", [parent, child]]
    missing = {"type": "Asset", "id": MISSING_ID}
    assert ids(client, "Asset", [scope, ["assets", "in", [missing]]]) == [child]
    assert ids(client, "Asset", [scope, ["assets", "not_in", [missing]]]) == [parent]
    # Once one referenced entity exists, the filter compares links normally.
    both = [missing, records["child"]]
    assert ids(client, "Asset", [scope, ["assets", "in", both]]) == [parent]
    # Retired entities count as missing.
    client.delete("Asset", child)
    try:
        assert ids(client, "Asset", [["id", "is", parent], ["assets", "in", [records["child"]]]]) == [parent]
    finally:
        client.revive("Asset", child)


def test_sibling_tasks_rejects_list_and_null_filters(client):
    """Fail `Task.sibling_tasks` list and null filters, which Shotgun can't run."""
    for condition in (
        ["sibling_tasks", "is", None],
        ["sibling_tasks", "is_not", None],
        ["sibling_tasks", "in", [{"type": "Task", "id": MISSING_ID}]],
    ):
        with pytest.raises(Fault) as error:
            client.find("Task", [condition])
        assert str(error.value) == crud_error("Task")


def test_sorts_follow_source_rules(client, records):
    """Ignore unknown sorts, put nulls last, ignore case, and sort links by display name.

    `child` has the lower ID, so ties and ignored sorts list it first.
    """
    parent, child = records["parent"]["id"], records["child"]["id"]
    scope = [["id", "in", [parent, child]]]
    for direction in ("asc", "desc"):
        order = [{"field_name": "description", "direction": direction}]
        assert ids(client, "Asset", scope, order=order) == [parent, child]
    order = [{"field_name": "code", "direction": "asc"}]
    assert ids(client, "Asset", scope, order=order) == [parent, child]
    order = [{"field_name": "code", "direction": "desc"}]
    assert ids(client, "Asset", scope, order=order) == [child, parent]
    for name in ("bogus", "project.Project.bogus", "project.Shot.code", "project.Project"):
        order = [{"field_name": name, "direction": "desc"}]
        assert ids(client, "Asset", scope, order=order) == [child, parent]
    order = [{"field_name": "project.Project.name", "direction": "desc"}]
    assert ids(client, "Asset", scope, order=order) == [child, parent]
    order = [{"field_name": "project", "direction": "asc"}]
    assert ids(client, "Asset", scope, order=order) == [child, parent]
    with pytest.raises(Fault) as error:
        client.find("Asset", scope, order=[{"field_name": "assets.Asset.code", "direction": "asc"}])
    assert str(error.value) == crud_error("Asset")


def test_empty_string_filter_values(client, records):
    """Compare `in` text literally and treat empty multi-entity names and types like Shotgun."""
    parent, child = records["parent"]["id"], records["child"]["id"]
    scope = ["id", "in", [parent, child]]
    # `child` has no description; `is ""` matches null but `in [""]` does not.
    assert ids(client, "Asset", [scope, ["description", "is", ""]]) == [child]
    assert ids(client, "Asset", [scope, ["description", "in", [""]]]) == []
    assert ids(client, "Asset", [scope, ["description", "not_in", [""]]]) == [child, parent]
    # Only `parent` has linked assets.
    assert ids(client, "Asset", [scope, ["assets", "name_contains", ""]]) == [child, parent]
    assert ids(client, "Asset", [scope, ["assets", "name_not_contains", ""]]) == []
    assert ids(client, "Asset", [scope, ["assets", "type_is", ""]]) == [child]
    assert ids(client, "Asset", [scope, ["assets", "type_is_not", ""]]) == [parent]


def test_empty_string_text_matching(client, records):
    """Match empty `contains`, `starts_with`, and `ends_with` only on stored text."""
    parent, child = records["parent"]["id"], records["child"]["id"]
    scope = ["id", "in", [parent, child]]
    for relation in ("contains", "starts_with", "ends_with"):
        assert ids(client, "Asset", [scope, ["description", relation, ""]]) == [parent], relation
    assert ids(client, "Asset", [scope, ["description", "not_contains", ""]]) == [child]
    # Through a link, empty `contains` matches everything and the others need a target.
    shot = records["shot"]["id"]
    sequence = client.create("Sequence", {"code": "seq", "project": records["project"]})
    linked = client.create("Shot", {"code": "linked", "project": records["project"], "sg_sequence": sequence})
    shots = ["id", "in", [shot, linked["id"]]]
    path = "sg_sequence.Sequence.description"
    assert ids(client, "Shot", [shots, [path, "contains", ""]]) == [shot, linked["id"]]
    assert ids(client, "Shot", [shots, [path, "starts_with", ""]]) == [linked["id"]]
    assert ids(client, "Shot", [shots, [path, "not_contains", ""]]) == []


def test_sort_by_multi_entity_fields(client, records):
    """Sort Connection-backed, reverse, and dotted multi-entity fields like Shotgun."""
    project = records["project"]
    a_b = client.create("Asset", {"project": project, "code": "me_B"})
    a_a = client.create("Asset", {"project": project, "code": "me_A"})
    a_c = client.create("Asset", {"project": project, "code": "me_C"})
    a_ret = client.create("Asset", {"project": project, "code": "me_RET"})

    s_none1 = client.create("Shot", {"project": project, "code": "s_none1", "assets": []})
    s_b = client.create("Shot", {"project": project, "code": "s_B", "assets": [a_b]})
    s_ac = client.create("Shot", {"project": project, "code": "s_AC", "assets": [a_a, a_c]})
    s_none2 = client.create("Shot", {"project": project, "code": "s_none2", "assets": []})
    s_c = client.create("Shot", {"project": project, "code": "s_C", "assets": [a_c]})
    s_a = client.create("Shot", {"project": project, "code": "s_A", "assets": [a_a]})
    s_ret = client.create("Shot", {"project": project, "code": "s_ret", "assets": [a_ret]})
    client.delete("Asset", a_ret["id"])

    shot_ids = [s["id"] for s in (s_none1, s_b, s_ac, s_none2, s_c, s_a, s_ret)]
    scope = ["id", "in", shot_ids]

    # Ascending sorts by MIN active linked display name; ties break by ascending ID; empty/retired last.
    asc = client.find("Shot", [scope], ["code"], order=[{"field_name": "assets", "direction": "asc"}])
    assert [r["code"] for r in asc] == ["s_AC", "s_A", "s_B", "s_C", "s_none1", "s_none2", "s_ret"]

    # Descending sorts by MAX active linked display name; ties break by ascending ID; empty/retired last.
    desc = client.find("Shot", [scope], ["code"], order=[{"field_name": "assets", "direction": "desc"}])
    assert [r["code"] for r in desc] == ["s_AC", "s_C", "s_B", "s_A", "s_none1", "s_none2", "s_ret"]

    # Secondary sort breaks multi-entity ties.
    desc_tie = client.find(
        "Shot",
        [scope],
        ["code"],
        order=[
            {"field_name": "assets", "direction": "desc"},
            {"field_name": "code", "direction": "desc"},
        ],
    )
    assert [r["code"] for r in desc_tie] == ["s_C", "s_AC", "s_B", "s_A", "s_ret", "s_none2", "s_none1"]

    # Single-entity reverse multi-entity field (Asset.tasks).
    t_none = client.create("Asset", {"project": project, "code": "rev_none"})
    t_z = client.create("Asset", {"project": project, "code": "rev_Z"})
    t_a = client.create("Asset", {"project": project, "code": "rev_A"})
    t_az = client.create("Asset", {"project": project, "code": "rev_AZ"})
    client.create("Task", {"project": project, "entity": t_z, "content": "Z_task"})
    client.create("Task", {"project": project, "entity": t_a, "content": "A_task"})
    client.create("Task", {"project": project, "entity": t_az, "content": "A_task2"})
    client.create("Task", {"project": project, "entity": t_az, "content": "Z_task2"})

    rev_scope = ["id", "in", [t_none["id"], t_z["id"], t_a["id"], t_az["id"]]]
    rev_asc = client.find("Asset", [rev_scope], ["code"], order=[{"field_name": "tasks", "direction": "asc"}])
    assert [r["code"] for r in rev_asc] == ["rev_A", "rev_AZ", "rev_Z", "rev_none"]
    rev_desc = client.find("Asset", [rev_scope], ["code"], order=[{"field_name": "tasks", "direction": "desc"}])
    assert [r["code"] for r in rev_desc] == ["rev_AZ", "rev_Z", "rev_A", "rev_none"]

    # Dotted sort ending at a multi-entity field (Task -> entity.Shot.assets).
    task_c = client.create("Task", {"project": project, "entity": s_c, "content": "task_c"})
    task_a = client.create("Task", {"project": project, "entity": s_a, "content": "task_a"})
    task_empty = client.create("Task", {"project": project, "entity": s_none1, "content": "task_empty"})
    t_scope = ["id", "in", [task_c["id"], task_a["id"], task_empty["id"]]]
    dot_asc = client.find(
        "Task",
        [t_scope],
        ["content"],
        order=[{"field_name": "entity.Shot.assets", "direction": "asc"}],
    )
    assert [r["content"] for r in dot_asc] == ["task_a", "task_c", "task_empty"]
    dot_desc = client.find(
        "Task",
        [t_scope],
        ["content"],
        order=[{"field_name": "entity.Shot.assets", "direction": "desc"}],
    )
    assert [r["content"] for r in dot_desc] == ["task_c", "task_a", "task_empty"]


def test_text_sort_collation_matches_shotgun(client, records):
    """Order punctuation, currency, accents, and case-folded ties like Shotgun."""
    project = records["project"]
    values = [
        ("c01", "a-b"),
        ("c02", "a_b"),
        ("c03", "ab"),
        ("c04", "Ab"),
        ("c05", "a b"),
        ("c06", "a.b"),
        ("c07", "aa"),
        ("c08", "a$b"),
        ("c09", "a0b"),
        ("c10", "e-a"),
        ("c11", "ea"),
        ("c12", "é-a"),
        ("c13", "éa"),
        ("c14", "ss"),
        ("c15", "ß"),
    ]
    created_ids = []
    for code, desc in values:
        asset = client.create("Asset", {"project": project, "code": f"col_{code}", "description": desc})
        created_ids.append(asset["id"])

    scope = ["id", "in", created_ids]
    asc = client.find(
        "Asset",
        [scope],
        ["code", "description"],
        order=[
            {"field_name": "description", "direction": "asc"},
            {"field_name": "code", "direction": "asc"},
        ],
    )
    assert [r["description"] for r in asc] == [
        "a$b", "a0b", "aa", "a b", "a-b", "a.b", "a_b", "ab", "Ab", "e-a", "ea", "é-a", "éa", "ss", "ß",
    ]
    # Case-only variants ("ab" and "Ab") tie in both directions so secondary sort ("code asc") decides.
    desc = client.find(
        "Asset",
        [scope],
        ["code", "description"],
        order=[
            {"field_name": "description", "direction": "desc"},
            {"field_name": "code", "direction": "asc"},
        ],
    )
    assert [r["description"] for r in desc] == [
        "ß", "ss", "éa", "é-a", "ea", "e-a", "ab", "Ab", "a_b", "a.b", "a-b", "a b", "aa", "a0b", "a$b",
    ]
