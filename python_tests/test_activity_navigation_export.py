"""Replay captured note threads, activity streams, navigation, and page exports.

Each test starts a fresh server on the standard-field schema fixture (see
``test_standard_mutations.build_database``) and runs the same capture function
that recorded the reference snapshot from a real site, then compares every
step. The captures cover ``note_thread_read()``, ``activity_stream_read()``,
``update_project_last_accessed()``, ``nav_expand()``, ``nav_search_string()``,
``nav_search_entity()``, ``export_page()``, and the web page that makes a Page
exportable.
"""

import pickle
import sqlite3
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun

from python_tests.test_standard_mutations import CALLER_LOGIN, TEST_DATA, build_database
from scripts.capture_shotgun_queries import (
    capture_activity_queries, capture_export_page_queries, capture_navigation_queries,
)


@pytest.fixture(scope="module")
def snapshot():
    """Load the tracked, trusted reference snapshot."""
    with (TEST_DATA / "shotgun_queries.pkl").open("rb") as stream:
        return pickle.load(stream)


def start_client(path: Path) -> Shotgun:
    """Start a server on a built database and connect as the synthetic caller."""
    from fake_sg import start_server

    port = start_server(str(path))
    return Shotgun(
        f"http://127.0.0.1:{port}", login=CALLER_LOGIN, password="not-checked",
        convert_datetimes_to_utc=False,
    )


@pytest.fixture
def client(tmp_path):
    """Start a fresh standard-schema server so streams and root nodes see only this test's data."""
    path = tmp_path / "standard.sqlite"
    build_database(path)
    with sqlite3.connect(path) as database:
        # The export capture switches this preference off and on and restores it afterwards.
        database.executescript("""
            CREATE TABLE _fake_sg_site_preferences_data (key TEXT PRIMARY KEY, entry_json TEXT NOT NULL);
            INSERT INTO _fake_sg_site_preferences_data VALUES ('enable_export_csv_api',
                '{"default_value": "no", "value": "no", "options": ["yes", "no"],
                  "display_name": "Enable CSV export API", "description": null}');
        """)
    shotgun = start_client(path)
    yield shotgun
    shotgun.close()


def compare(actual: list[dict], expected: list[dict]) -> None:
    """Compare captured steps label by label, naming the first one that differs."""
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]


def test_activity_reference_cases(client, snapshot):
    """Match captured note threads, activity streams, and project access times."""
    compare(capture_activity_queries(client, []), snapshot["activity_queries"])


def test_navigation_reference_cases(client, snapshot):
    """Match captured nav_expand and nav_search trees, paths, and faults."""
    compare(capture_navigation_queries(client, []), snapshot["navigation_queries"])


def test_export_page_reference_cases(client, snapshot):
    """Match captured CSV exports, exportable-page responses, and faults."""
    compare(capture_export_page_queries(client, []), snapshot["export_page_queries"])
