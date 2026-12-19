"""Replay the captured calculated-field formulas against fake-sg.

``capture_calculated_field_queries`` sets a synthetic calculated field on Asset
and Task to one formula after another and records the renderer the reference
picked and the value it returned for each capture record. The formulas cover
how ``CONCAT`` prints every value type and dotted fields through single-entity
links. This module runs the same capture on a fresh fake-sg server and
compares every step.
"""

import pickle
from pathlib import Path

import pytest

import fake_sg
from scripts.capture_shotgun_queries import capture_calculated_field_queries


@pytest.fixture(scope="module")
def calculated_steps():
    """Run the calculated-field capture once on an empty in-memory fake-sg site."""
    with fake_sg.start_server(in_memory=True) as server:
        return capture_calculated_field_queries(server.sg(), [])


def reference_steps():
    """Load the captured steps so each formula becomes its own test case."""
    path = Path(__file__).parent / "test_data" / "shotgun_queries.pkl"
    with path.open("rb") as stream:
        return pickle.load(stream)["calculated_field_queries"]


@pytest.mark.parametrize("reference", reference_steps(), ids=lambda step: step["label"])
def test_calculated_field_reference_cases(calculated_steps, reference):
    """Match the reference's renderer and values for one captured formula."""
    observed = {step["label"]: step for step in calculated_steps}[reference["label"]]
    assert {key: observed.get(key) for key in ("outcome", "result", "message")} == {
        key: reference.get(key) for key in ("outcome", "result", "message")
    }


def test_calculated_field_capture_labels(calculated_steps, snapshot):
    """Replay every captured formula, in the same order."""
    assert [step["label"] for step in calculated_steps] == [
        step["label"] for step in snapshot["calculated_field_queries"]
    ]
