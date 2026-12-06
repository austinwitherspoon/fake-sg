"""Check REST reference capture metadata without connecting to a server."""

import pytest

from rest_reference import exchanges, paired_query_results, spec_coverage


def test_spec_coverage_prefers_literal_routes() -> None:
    """Do not count a named route as its overlapping parameterized route."""
    snapshot = {
        "rest_spec": {"paths": {
            "/entity/{entity}": ["GET", "POST"],
            "/entity/_batch": ["POST"],
            "/spec.{format}": ["GET"],
        }},
        "cases": [
            {"rest_exchanges": [
                {"request": {"method": "POST", "path": "/api/v1.1/entity/_batch"},
                 "response": {"status": 200}},
                {"request": {"method": "GET", "path": "/api/v1/entity/assets/"},
                 "response": {"status": 200}},
                {"request": {"method": "GET", "path": "/api/v1.1/spec.json"},
                 "response": {"status": 200}},
                {"request": {"method": "POST", "path": "/api/v2/entity/assets"},
                 "response": {"status": 200}},
            ]},
        ],
    }
    covered, missing = spec_coverage(snapshot)
    assert covered == {
        ("/entity/{entity}", "GET"), ("/entity/_batch", "POST"), ("/spec.{format}", "GET"),
    }
    assert missing == {("/entity/{entity}", "POST")}
    assert len(list(exchanges(snapshot))) == 4


def test_paired_queries_normalize_seeds_without_hiding_differences() -> None:
    """Compare corresponding synthetic results and retain actual mismatches."""
    def snapshot(entity_id: int, nonce: str, value: str) -> dict:
        """Create a small capture with a synthetic entity and one fault."""
        return {
            "seed": {
                "project_code": f"project {nonce}",
                "entities": {"asset": {"type": "Asset", "id": entity_id}},
            },
            "queries": [
                {"query_id": "result", "outcome": "result",
                 "result": [{"type": "Asset", "id": entity_id, "code": f"{nonce} {value}"}]},
                {"query_id": "error", "outcome": "error",
                 "error": {"type": "Fault", "message": f"transport {value}"}},
            ],
        }

    first = paired_query_results(snapshot(1, "123456abcdef", "same"))
    assert first == paired_query_results(snapshot(2, "abcdef123456", "same"))
    assert first != paired_query_results(snapshot(2, "abcdef123456", "different"))
    duplicate = snapshot(1, "123456abcdef", "same")
    duplicate["queries"].append(duplicate["queries"][0])
    with pytest.raises(ValueError, match="Duplicate query ID"):
        paired_query_results(duplicate)
