"""Check who Playlists can be shared with and when a PlaylistShare can be revived.

The faults, including the source's own database error text, were recorded on a
real site.
"""

import re

import pytest
from shotgun_api3 import ShotgunError

from vanilla_site import admin_site, link


@pytest.fixture(scope="module")
def site():
    """Share one empty site between the tests, which make their own Playlists."""
    with admin_site() as site:
        yield site


def playlist(site):
    """Create a Playlist and return its link."""
    return link(site.client.create("Playlist", {"code": "list", "project": site.project}))


def count(site, shared):
    """Return how many people a Playlist is shared with."""
    found = site.client.find_one("Playlist", [["id", "is", shared["id"]]], ["external_share_count"])
    return found["external_share_count"]


def test_shares_need_a_person_and_a_playlist(site):
    """Fault on links to anything else, checking the person first."""
    client, shared = site.client, playlist(site)
    missing = {"type": "HumanUser", "id": 99999}
    for links, reason in (
        ({"playlist": shared, "user": shared}, "undefined method 'disabled?' for an instance of Playlist"),
        ({"playlist": shared, "user": site.project}, "undefined method 'disabled?' for an instance of Project"),
        ({"playlist": shared, "user": missing}, "undefined method 'disabled?' for nil"),
        ({"playlist": {**shared, "id": 99999}, "user": missing}, "undefined method 'disabled?' for nil"),
        ({"playlist": {**shared, "id": 99999}, "user": site.user}, "undefined method 'project' for nil"),
    ):
        message = f"API create() CRUD ERROR #2: Create failed for [PlaylistShare]: {reason}"
        with pytest.raises(ShotgunError, match=re.escape(message)):
            client.create("PlaylistShare", links)
    assert count(site, shared) == 0


def test_revive_needs_no_other_active_share(site):
    """Refuse a revival that would share a Playlist with someone twice."""
    client, shared = site.client, playlist(site)
    first = client.create("PlaylistShare", {"playlist": shared, "user": site.user})
    second = client.create("PlaylistShare", {"playlist": shared, "user": site.user})
    failed = re.escape(f"API revive() CRUD ERROR #10: Revive failed for [PlaylistShare with id={first['id']}]: ")
    with pytest.raises(ShotgunError, match=failed + "PG::InFailedSqlTransaction"):
        client.revive("PlaylistShare", first["id"])
    assert count(site, shared) == 1
    client.delete("PlaylistShare", second["id"])
    assert client.revive("PlaylistShare", first["id"]) is True
    assert count(site, shared) == 1
    client.delete("PlaylistShare", first["id"])
    client.delete("Playlist", shared["id"])
    with pytest.raises(ShotgunError, match=failed + "undefined method 'id' for nil"):
        client.revive("PlaylistShare", first["id"])
