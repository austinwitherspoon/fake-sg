"""Check REST reference capture metadata without connecting to a server."""

from rest_reference import exchanges, spec_coverage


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
