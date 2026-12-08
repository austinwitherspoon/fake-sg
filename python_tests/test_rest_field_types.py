"""Replay the REST field-type capture and check REST value rules that differ from JSON-RPC.

The replay runs the reference's ``field_type_mutations`` capture over REST
against fake-sg and compares it with ``shotgun_rest_queries.pkl``. The focused
cases come from the reference site: REST comparison filters require
plain decimal strings on numeric fields, timecode writes report the class
list on both transports, and REST single-record creates refuse strings for
JSONB fields that JSON-RPC and REST batch requests store.
"""

from __future__ import annotations

import pickle
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun

from scripts.capture_shotgun_queries import FOOTAGE_FIELD, TIMECODE_FIELD, capture_field_type_mutations
from scripts.shotgun_rest_client import RestShotgun
from test_standard_mutations import CALLER_LOGIN, build_database

TEST_DATA = Path(__file__).parent / "test_data"


@pytest.fixture(scope="module")
def clients(tmp_path_factory):
    """Start a standard-schema server and return JSON-RPC and REST clients for it."""
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("rest-field-types") / "schema.sqlite"
    build_database(path)
    base = f"http://127.0.0.1:{start_server(str(path))}"
    rpc = Shotgun(base, login=CALLER_LOGIN, password="not-checked", convert_datetimes_to_utc=False)
    yield rpc, RestShotgun(base, login=CALLER_LOGIN, password="not-checked")
    rpc.close()


@pytest.fixture(scope="module")
def asset(clients):
    """Create one Asset with footage and timecode values in its own Project."""
    rpc, _rest = clients
    project = rpc.create("Project", {"name": "rest field types"})
    return rpc.create("Asset", {"project": project, "code": "a", FOOTAGE_FIELD: 165, TIMECODE_FIELD: 1000})


def rest_fault(call) -> str:
    """Run a REST call that should fail and return its fault text."""
    with pytest.raises(Exception) as error:
        call()
    return str(error.value)


@pytest.mark.parametrize(
    ("field", "data_type", "relation", "text"),
    [
        (FOOTAGE_FIELD, "footage", "greater_than", "10-00"),
        (FOOTAGE_FIELD, "footage", "less_than", ""),
        (FOOTAGE_FIELD, "footage", "greater_than", "+5"),
        (FOOTAGE_FIELD, "footage", "greater_than", "1e2"),
        (TIMECODE_FIELD, "timecode", "greater_than", "abc"),
        ("sg_fake_sg_float", "float", "greater_than", "abc"),
        ("id", "number", "greater_than", "abc"),
        ("id", "number", "less_than", "-"),
    ],
)
def test_rest_comparisons_need_decimal_strings(clients, asset, field, data_type, relation, text):
    """Reject REST ``greater_than``/``less_than`` strings that aren't plain decimals, as the reference does."""
    _rpc, rest = clients
    message = rest_fault(lambda: rest.find("Asset", [["id", "is", asset["id"]], [field, relation, text]], ["id"]))
    assert f"API read() '{relation}' 'relation' expects a numeric value for '{data_type}' data type: \"{text}\"" in message


def test_rest_comparison_strings_that_pass(clients, asset):
    """Keep REST decimal strings, other relations, and dotted paths working as on the reference."""
    rpc, rest = clients
    base = [["id", "is", asset["id"]]]
    for condition in (
        [FOOTAGE_FIELD, "greater_than", " 10 "],
        [FOOTAGE_FIELD, "greater_than", ".5"],
        [FOOTAGE_FIELD, "less_than", "1000"],
        [FOOTAGE_FIELD, "between", ["a", "b"]],
        [FOOTAGE_FIELD, "not_in", ["abc"]],
    ):
        expected = rpc.find("Asset", [*base, condition], ["id"])
        assert [row["id"] for row in rest.find("Asset", [*base, condition], ["id"])] == [
            row["id"] for row in expected
        ], condition
    # JSON-RPC has no such check: footage text compares as Ruby's to_i would.
    assert rpc.find("Asset", [*base, [FOOTAGE_FIELD, "greater_than", "abc"]], ["id"]) == [
        {"type": "Asset", "id": asset["id"]}
    ]
    message = rest_fault(
        lambda: rest.find("Task", [[f"entity.Asset.{FOOTAGE_FIELD}", "greater_than", "abc"]], ["id"])
    )
    assert "expects a numeric value for 'footage' data type" in message
    # A decimal string passes the check and still gets the timecode class fault.
    message = rest_fault(lambda: rest.find("Asset", [*base, [TIMECODE_FIELD, "greater_than", "10"]], ["id"]))
    assert f"Asset.{TIMECODE_FIELD} expected [Integer, NilClass] data type(s) but got String: \"10\"" in message


@pytest.mark.parametrize(("value", "shown"), [(10.5, "Float: 10.5"), ("10", 'String: "10"')])
def test_timecode_writes_report_the_class_list(clients, asset, value, shown):
    """Report a non-integer timecode with the class list over REST, as JSON-RPC does, not as invalid data."""
    rpc, rest = clients
    expected = f"API update() Asset.{TIMECODE_FIELD} expected [Integer, NilClass] data type(s) but got {shown}"
    assert expected in rest_fault(lambda: rest.update("Asset", asset["id"], {TIMECODE_FIELD: value}))
    rpc_message = rest_fault(lambda: rpc.update("Asset", asset["id"], {TIMECODE_FIELD: value}))
    # JSON-RPC puts the value on its own line.
    assert expected.replace(shown, shown.replace(": ", ":\n")) in rpc_message


JSONB_CLASSES = (
    "[Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n"
    " ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n Array,\n NilClass]"
)


def test_rest_create_refuses_jsonb_strings(clients, asset):
    """Refuse ``Note.meta`` strings on REST creates, in field order, but store them from REST batch and JSON-RPC."""
    rpc, rest = clients
    project = {"type": "Project", "id": rpc.find_one("Asset", [["id", "is", asset["id"]]], ["project"])["project"]["id"]}
    for text in ("str", ""):
        message = rest_fault(lambda: rest.create("Note", {"project": project, "subject": "s", "meta": text}))
        assert f'API create() Note.meta expected {JSONB_CLASSES} data type(s) but got String: "{text}"' in message
    # Earlier fields fault first, and the meta fault wins over a later unknown field.
    assert "Note.subject expected [String, NilClass]" in rest_fault(
        lambda: rest.create("Note", {"project": project, "subject": 5, "meta": "str"})
    )
    assert "Note.bogus doesn't exist" in rest_fault(
        lambda: rest.create("Note", {"project": project, "bogus": 1, "meta": "str"})
    )
    assert "Note.meta expected" in rest_fault(
        lambda: rest.create("Note", {"project": project, "meta": "str", "bogus": 1})
    )
    created = rest.batch([
        {"request_type": "create", "entity_type": "Note", "data": {"project": project, "subject": "s", "meta": "str"}},
    ])
    assert created[0]["meta"] == "str"
    assert rpc.create("Note", {"project": project, "subject": "s", "meta": "str"}, ["meta"])["meta"] == "str"


def test_rest_field_type_reference_cases(tmp_path):
    """Match every captured REST field-type read, write, filter, and summarize result and fault."""
    from fake_sg import start_server

    with (TEST_DATA / "shotgun_rest_queries.pkl").open("rb") as stream:
        expected = pickle.load(stream)["field_type_mutations"]
    path = tmp_path / "schema.sqlite"
    build_database(path)
    base = f"http://127.0.0.1:{start_server(str(path))}"
    setup = Shotgun(base, login=CALLER_LOGIN, password="not-checked", convert_datetimes_to_utc=False)
    rest = RestShotgun(base, login=CALLER_LOGIN, password="not-checked")
    try:
        actual = capture_field_type_mutations(rest, [], create_fields=False, setup_client=setup)
    finally:
        setup.close()
    keys = ("label", "outcome", "result", "message")
    assert [{key: case[key] for key in keys if key in case} for case in actual] == [
        {key: case[key] for key in keys if key in case} for case in expected
    ]
