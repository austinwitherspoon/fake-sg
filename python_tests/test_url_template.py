"""Check URL template fields, which fill a JavaScript-schema template from each record on read.

The reference capture (``capture_field_type_mutations``) covers the common
value types, writes, filters, sorts, dotted reads, and summarize faults over
JSON-RPC and REST. These tests add the rendering rules seen on the reference
site that the capture can't hold in one template: footage, number, percent,
duration, and text values, numeric formatting edge cases, templates on other
entity types, and the tokens that make the whole value null.
"""

from __future__ import annotations

import pickle
from datetime import datetime
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun

from scripts.capture_shotgun_queries import FOOTAGE_FIELD, TIMECODE_FIELD, capture_field_type_mutations
from scripts.shotgun_rest_client import RestShotgun
from test_standard_mutations import CALLER_LOGIN, build_database, custom_field, url_template_field

TEST_DATA = Path(__file__).parent / "test_data"

ASSET_TEMPLATES = {
    "sg_fake_sg_url_template_numbers": (
        f"{{sg_fake_sg_number}}|{{sg_fake_sg_percent}}|{{sg_fake_sg_duration}}|{{{FOOTAGE_FIELD}}}"
        f"|{{{TIMECODE_FIELD}}}|{{sg_fake_sg_float}}|{{sg_fake_sg_currency}}|{{sg_fake_sg_checkbox}}"
    ),
    "sg_fake_sg_url_template_text": (
        "{code}|{sg_fake_sg_text}|{sg_status_list}|{sg_asset_type}|{cached_display_name}"
        "|{sg_fake_sg_date}|{sg_fake_sg_date_time}"
    ),
    "sg_fake_sg_url_template_syntax": "{{code}}{ code }{code-x}{}{code}{",
}
# Each of these tokens names something other than a plain value field.
NULL_TOKENS = (
    "project", "image", "open_notes_count", "shots", "nope", "CODE", "code.x", "_",
    "sg_fake_sg_url_template", "project.Project.name",
)


@pytest.fixture(scope="module")
def client(tmp_path_factory):
    """Start a standard-schema server with extra URL template fields and value fields."""
    from fake_sg import start_server

    path = tmp_path_factory.mktemp("url-template") / "schema.sqlite"
    asset_fields = [
        custom_field("sg_fake_sg_number", "number"), custom_field("sg_fake_sg_percent", "percent"),
        custom_field("sg_fake_sg_duration", "duration"), custom_field("sg_fake_sg_text", "text"),
        *(url_template_field(name, template) for name, template in ASSET_TEMPLATES.items()),
        *(
            url_template_field(f"sg_fake_sg_url_template_null_{index}", f"x{{{token}}}")
            for index, token in enumerate(NULL_TOKENS)
        ),
    ]
    build_database(path, extra_fields={
        "Asset": asset_fields,
        "Task": [url_template_field("sg_fake_sg_url_template", "{color}|{milestone}|{content}", "Task")],
        "Note": [url_template_field("sg_fake_sg_url_template", "{meta}", "Note")],
        "Project": [url_template_field("sg_fake_sg_url_template", "{tracking_settings}", "Project")],
        "HumanUser": [url_template_field("sg_fake_sg_url_template", "x{password_proxy}", "HumanUser")],
    })
    port = start_server(str(path))
    shotgun = Shotgun(
        f"http://127.0.0.1:{port}", login=CALLER_LOGIN, password="not-checked",
        convert_datetimes_to_utc=False,
    )
    yield shotgun
    shotgun.close()


def test_values_print_like_postgres_text(client):
    """Print each value type the way the reference prints its column, with nulls empty.

    The expected strings were read from the reference site. Floats keep six
    decimals and currency two after the write's rounding, checkboxes print
    ``t``/``f``, footage prints its frame count, and HTML special characters in
    values are escaped (``shotgun_api3`` turns ``&lt;`` back into ``<``).
    """
    project = client.create("Project", {"name": "url template values"})
    typed = client.create("Asset", {
        "project": project, "code": "typed", "sg_fake_sg_number": -5, "sg_fake_sg_percent": 50,
        "sg_fake_sg_duration": 60, FOOTAGE_FIELD: 165, TIMECODE_FIELD: 1000,
        "sg_fake_sg_float": 123456.123456789, "sg_fake_sg_currency": 2.255, "sg_fake_sg_checkbox": True,
        "sg_fake_sg_text": "t'x <b>&", "sg_fake_sg_date": "2024-02-03",
        "sg_fake_sg_date_time": datetime(2024, 2, 3, 4, 5, 6),
    })
    zero = client.create("Asset", {
        "project": project, "code": "zero", "sg_fake_sg_number": 0, "sg_fake_sg_percent": -3,
        "sg_fake_sg_float": 1e-7, "sg_fake_sg_currency": 1e10,
    })
    nulls = client.create("Asset", {"project": project, "code": "nulls", "sg_status_list": None})
    rows = client.find(
        "Asset", [["id", "in", [typed["id"], zero["id"], nulls["id"]]]], list(ASSET_TEMPLATES),
        order=[{"field_name": "id", "direction": "asc"}],
    )
    assert [[row[name] for name in ASSET_TEMPLATES] for row in rows] == [
        [
            "-5|50|60|165|1000|123456.123457|2.26|t",
            "typed|t&#x27;x <b&gt;&amp;|wtg||typed|2024-02-03|2024-02-03 04:05:06",
            "{typed}{ code }{code-x}{}typed{",
        ],
        ["0|-3||||0.000000|10000000000.00|f", "zero||wtg||zero||", "{zero}{ code }{code-x}{}zero{"],
        ["|||||||f", "nulls||||nulls||", "{nulls}{ code }{code-x}{}nulls{"],
    ]


def test_tokens_that_are_not_value_fields_null_the_value(client):
    """Return null for the whole value when any token names a link, image, summary, or unknown field."""
    project = client.create("Project", {"name": "url template nulls"})
    asset = client.create("Asset", {"project": project, "code": "nulls"})
    fields = [f"sg_fake_sg_url_template_null_{index}" for index in range(len(NULL_TOKENS))]
    row = client.find_one("Asset", [["id", "is", asset["id"]]], fields)
    assert {name: row[name] for name in fields} == dict.fromkeys(fields)
    user = client.find_one("HumanUser", [["login", "is", CALLER_LOGIN]], ["sg_fake_sg_url_template"])
    assert user["sg_fake_sg_url_template"] is None


def test_other_entity_types_print_their_own_fields(client):
    """Print color, checkbox, JSONB, and serializable values seen on other reference entity types.

    JSONB prints in PostgreSQL's key order and spacing; serializable values
    print as their stored JSON text.
    """
    project = client.create("Project", {
        "name": "url template others", "tracking_settings": {"bb": [1, 2.5], "a": "x'y"},
    })
    task = client.create("Task", {"project": project, "content": "t", "color": "1,2,3"})
    note = client.create("Note", {
        "project": project, "subject": "s",
        "meta": {"bb": [1, 2.5, None], "a": "x'y", "c": {"z": True, "y": 1e20, "x": 1.0}},
    })
    assert client.find_one("Task", [["id", "is", task["id"]]], ["sg_fake_sg_url_template"])[
        "sg_fake_sg_url_template"
    ] == "1,2,3|f|t"
    assert client.find_one("Note", [["id", "is", note["id"]]], ["sg_fake_sg_url_template"])[
        "sg_fake_sg_url_template"
    ] == (
        "{&quot;a&quot;: &quot;x&#x27;y&quot;, &quot;c&quot;: {&quot;x&quot;: 1.0, "
        "&quot;y&quot;: 100000000000000000000, &quot;z&quot;: true}, &quot;bb&quot;: [1, 2.5, null]}"
    )
    assert client.find_one("Project", [["id", "is", project["id"]]], ["sg_fake_sg_url_template"])[
        "sg_fake_sg_url_template"
    ] == "{&quot;bb&quot;:[1,2.5],&quot;a&quot;:&quot;x&#x27;y&quot;}"


def test_rest_url_template_reference_cases(tmp_path):
    """Match the captured REST URL template reads, write and filter faults, and summarize results."""
    from fake_sg import start_server

    with (TEST_DATA / "shotgun_rest_queries.pkl").open("rb") as stream:
        expected = [
            case for case in pickle.load(stream)["field_type_mutations"]
            if case["label"].startswith("url_template")
        ]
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
    actual = [
        {key: case[key] for key in keys if key in case}
        for case in actual if case["label"].startswith("url_template")
    ]
    assert actual == [{key: case[key] for key in keys if key in case} for case in expected]
