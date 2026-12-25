"""Check date filters whose window depends on the clock.

Covers zero-width relative windows, and REST's ``local_timezone_offset``, which
moves the day that calendar filters use. The rules were observed on a real site.
"""

import json
from datetime import datetime, timedelta, timezone
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import pytest

from vanilla_site import PASSWORD, admin_site


@pytest.fixture(scope="module")
def site():
    """Share one empty site between the tests, which use different records."""
    with admin_site() as site:
        yield site


def test_zero_width_windows_hold_nothing(site):
    """Match no record with a count of 0, even one made this instant."""
    client = site.client
    for unit in ("HOUR", "DAY", "WEEK"):
        shot = client.create("Shot", {"code": f"now {unit}", "project": site.project})
        mine = ["id", "is", shot["id"]]
        for relation, matches in (("in_last", False), ("in_next", False), ("not_in_last", True), ("not_in_next", True)):
            found = client.find_one("Shot", [mine, ["created_at", relation, 0, unit]])
            assert (found is not None) == matches, (relation, unit)


def test_rest_timezone_offset(site):
    """Use the caller's day for calendar filters, and check the offset's range."""
    grant = {"grant_type": "password", "username": site.client.config.user_login, "password": PASSWORD}
    with urlopen(Request(f"{site.server.url}/api/v1.1/auth/access_token", urlencode(grant).encode())) as answer:
        token = json.load(answer)["access_token"]

    def search(offset):
        """Return the status and body of a search for Shots made today."""
        body = {
            "filters": [["code", "starts_with", "tz "], ["created_at", "in_calendar_day", 0]],
            "options": {"local_timezone_offset": offset}, "page": {"size": 500},
        }
        request = Request(
            f"{site.server.url}/api/v1.1/entity/shots/_search", json.dumps(body).encode(),
            {"Authorization": f"Bearer {token}", "Accept": "application/json",
             "Content-Type": "application/vnd+shotgun.api3_array+json"},
        )
        try:
            with urlopen(request) as response:
                return response.status, json.load(response)
        except HTTPError as error:
            return error.code, json.load(error)

    start = datetime.now(timezone.utc).replace(microsecond=0)
    times = {}
    for hours in range(-30, 31):
        made = start + timedelta(hours=hours)
        shot = site.client.create("Shot", {"code": f"tz {hours}", "project": site.project, "created_at": made})
        times[shot["id"]] = made

    for offset in (-11, -8, 0, 8, 13, 5.5, -3.5, 13.9, 5.0, -0.5):
        # The source drops the fraction of an hour.
        shift = timedelta(hours=int(offset))
        while True:
            # The local day can only change on the hour, so repeat a search that crossed one.
            now = datetime.now(timezone.utc)
            status, body = search(offset)
            if datetime.now(timezone.utc).hour == now.hour:
                break
        expected = {shot for shot, made in times.items() if (made + shift).date() == (now + shift).date()}
        assert (status, {record["id"] for record in body["data"]}) == (200, expected), offset

    for offset, message in (
        (-12, "must be greater than -12"), (14, "must be less than 14"), (14.0, "must be less than 14"),
        (-12.5, "must be greater than -12"), (True, "must be an integer"), ({}, "must be filled"), ("x", "must be an integer"),
    ):
        status, body = search(offset)
        assert status == 400
        assert message in json.dumps(body)
