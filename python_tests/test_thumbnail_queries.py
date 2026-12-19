"""Replay the captured thumbnail query behavior against fake-sg.

``capture_thumbnail_queries`` uploads coloured thumbnails to Shots, Assets,
Tasks, Versions, and Notes and records which image each thumbnail field
shows (a Shot's newest Version, a Task's newest Version or Note, or the own
upload), its ``image_source_entity``, image filters, dotted reads, and REST
attributes and downloads. This module runs the same capture on a fresh
fake-sg server and compares every step with the reference.
"""

import fake_sg
from scripts.capture_shotgun_queries import capture_thumbnail_queries


def test_thumbnail_reference_cases(snapshot):
    """Match every captured thumbnail step on the bundled empty site."""
    expected = snapshot["thumbnail_queries"]
    with fake_sg.start_server(in_memory=True) as server:
        actual = capture_thumbnail_queries(server.sg(), [])
    assert [step["label"] for step in actual] == [step["label"] for step in expected]
    for observed, reference in zip(actual, expected):
        assert observed == reference, reference["label"]
