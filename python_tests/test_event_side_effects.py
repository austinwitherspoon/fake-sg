"""Check what writes change and log beyond the record they name.

Covers the reference server's read-state events, ``updated_at`` on linked
records, mirrored link events, cleared thumbnails, ``sudo_as_login`` details,
and failed logins. Expected results were recorded on a real site.
"""

import time
from contextlib import contextmanager

import fake_sg
import pytest
from shotgun_api3 import Shotgun, ShotgunError
from shotgun_api3.shotgun import AuthenticationFault, ShotgunThumbnailNotReady

from vanilla_site import PASSWORD, admin_site, events_after, latest_event, link, write_png


@pytest.fixture
def site():
    """Start a fresh empty site, since these tests read its newest events."""
    with admin_site() as site:
        yield site


def logged(site, action):
    """Run a request and return its result with the events it logged."""
    start = latest_event(site.client)
    result = action()
    return result, events_after(site.client, start)


def reading(events):
    """List the read states among some events, as ``(type, state)`` pairs."""
    return [(event["entity"]["type"], event["meta"]["new_value"])
            for event in events if event["event_type"] == "Shotgun_Reading_Change"]


def test_creates_log_read_states_first(site):
    """Log that an author has read a new record, before the record itself."""
    client, project = site.client, site.project
    for kind, field in (("Version", "viewed_by_current_user"), ("Playlist", "media_center_viewed_by_current_user")):
        record, events = logged(site, lambda: client.create(kind, {"code": "new", "project": project}))
        assert [event["event_type"] for event in events[:2]] == ["Shotgun_Reading_Change", f"Shotgun_{kind}_New"]
        assert events[0]["description"] == f"Fake Admin read {kind} {record['id']}"
        assert events[0]["meta"] == {
            "type": "attribute_change", "attribute_name": field, "old_value": None, "new_value": "read",
        }
        assert reading(events) == [(kind, "read")]
    assert not reading(logged(site, lambda: client.create("Shot", {"code": "new", "project": project}))[1])


def test_note_text_changes_read_states(site):
    """Mark a Note unread and read again whenever its conversation gains text."""
    client, project = site.client, site.project
    _, events = logged(site, lambda: client.create("Note", {"subject": "quiet", "project": project}))
    assert reading(events) == [("Note", "read")]
    note, events = logged(site, lambda: client.create("Note", {"subject": "s", "content": "c", "project": project}))
    assert reading(events) == [("Note", "read"), ("Note", "unread"), ("Note", "read")]
    again = [("Note", "unread"), ("Note", "read")]
    note = link(note)
    reply, events = logged(site, lambda: client.create("Reply", {"entity": note, "content": "hi"}))
    assert reading(events) == again
    assert reading(logged(site, lambda: client.update("Reply", reply["id"], {"content": "hey"}))[1]) == again
    assert reading(logged(site, lambda: client.update("Note", note["id"], {"content": "new"}))[1]) == again
    assert reading(logged(site, lambda: client.update("Note", note["id"], {"sg_status_list": "clsd"}))[1]) == []
    assert reading(logged(site, lambda: client.delete("Reply", reply["id"]))[1]) == []
    client.update("Note", note["id"], {"read_by_current_user": "unread"})
    _, events = logged(site, lambda: client.create("Reply", {"entity": note, "content": "later"}))
    assert reading(events) == [("Note", "read")]


def test_batches_log_read_states_before_everything_else(site):
    """Group a batch's read states first and keep event cross-references right."""
    client, project = site.client, site.project
    shot = client.create("Shot", {"code": "shot", "project": project})
    _, events = logged(site, lambda: client.batch([
        {"request_type": "create", "entity_type": "Version",
         "data": {"code": "a", "project": project, "entity": link(shot)}},
        {"request_type": "create", "entity_type": "Note", "data": {"subject": "b", "project": project}},
    ]))
    kinds = [event["event_type"] for event in events]
    assert kinds[:3] == ["Shotgun_Reading_Change", "Shotgun_Reading_Change", "Shotgun_Version_New"]
    assert "Shotgun_Reading_Change" not in kinds[2:]
    mirrored = next(event for event in events if event["event_type"] == "Shotgun_Shot_Change")
    cause = next(event for event in events if event["id"] == mirrored["meta"]["original_event_log_entry_id"])
    assert (cause["event_type"], cause["attribute_name"]) == ("Shotgun_Version_Change", "entity")


def test_batches_return_the_events_they_create(site):
    """Give a batch's own events its first IDs and return them, except IDs the request chose."""
    client, project = site.client, site.project
    client.create("ApiUser", {"firstname": "bot", "salted_password": "bot-key"})
    script = Shotgun(site.server.url, script_name="bot", api_key="bot-key")

    def event(name, **data):
        """Return a batch request that creates an event."""
        return {"request_type": "create", "entity_type": "EventLogEntry",
                "data": {"event_type": name, "description": name, "project": project, **data}}

    version = {"request_type": "create", "entity_type": "Version", "data": {"code": "v", "project": project}}
    chosen = latest_event(client) + 50
    results, events = logged(site, lambda: script.batch(
        [version, event("My_A"), event("My_B"), event("My_C", id=chosen)]))
    kinds = {event["id"]: event["event_type"] for event in events}
    assert [event["event_type"] for event in events[:3]] == ["My_A", "My_B", "Shotgun_Version_New"]
    assert [kinds[result["id"]] for result in results[1:]] == ["My_A", "My_B", "My_C"]
    assert results[3]["id"] == chosen
    assert client.find_one("EventLogEntry", [["id", "is", chosen]], ["event_type"])["event_type"] == "My_C"


def test_scripts_have_no_read_states(site):
    """Keep records unread for a script, whose text also makes Notes unread for people."""
    client, project = site.client, site.project
    client.create("ApiUser", {"firstname": "bot", "salted_password": "bot-key"})
    script = Shotgun(site.server.url, script_name="bot", api_key="bot-key")
    state = "read_by_current_user"
    note, events = logged(site, lambda: script.create("Note", {"subject": "s", "content": "c", "project": project}))
    assert reading(events) == []
    mine = [["id", "is", note["id"]]]
    script.update("Note", note["id"], {state: "read"})
    assert script.find_one("Note", mine, [state])[state] == "unread"
    client.update("Note", note["id"], {state: "read"})
    assert reading(logged(site, lambda: script.update("Note", note["id"], {"content": "d"}))[1]) == [("Note", "unread")]
    assert client.find_one("Note", mine, [state])[state] == "unread"
    assert reading(logged(site, lambda: script.update("Note", note["id"], {"content": "e"}))[1]) == []


def test_multi_entity_change_wording(site):
    """Sort linked names and describe the other side of a reverse field as a plain link."""
    client, project = site.client, site.project
    shots = {code: link(client.create("Shot", {"code": code, "project": project})) for code in ("b", "a", "B")}
    sequence = client.create("Sequence", {"code": "sq", "project": project, "shots": [shots["b"], shots["a"]]})
    _, events = logged(site, lambda: client.update("Sequence", sequence["id"], {"shots": [shots["B"]]}))
    assert events[0]["description"] == 'Fake Admin changed "Shots" on Sequence sq: removed a, b, added B.'
    assert [event["description"] for event in events[1:]] == [
        'Fake Admin changed "Sequence" on b: removed "sq".', 'Fake Admin changed "Sequence" on a: removed "sq".',
        'Fake Admin changed "Sequence" on B: added "sq".',
    ]
    meta = events[-1]["meta"]
    assert meta["field_data_type"] == "entity" and meta["old_value"] is None
    assert link(meta["new_value"]) == link(sequence)
    _, events = logged(site, lambda: client.update("Sequence", sequence["id"], {"shots": []}))
    assert events[0]["description"] == 'Fake Admin changed "Shots" on Sequence sq: removed B, '
    client.update("Sequence", sequence["id"], {"shots": [shots["a"]]})
    _, events = logged(site, lambda: client.update(
        "Sequence", sequence["id"], {"shots": [shots["a"]]}, multi_entity_update_modes={"shots": "remove"}))
    assert events == []


def test_links_touch_their_targets(site):
    """Move ``updated_at`` on both ends of a link, but not when a record is retired."""
    client, project = site.client, site.project

    def make(kind, **data):
        """Create a project record and return its link."""
        return link(client.create(kind, {"code": kind, "project": project, **data}))

    shot, untouched, asset = make("Shot"), make("Shot"), make("Asset")
    version, linked = make("Version"), make("Version", entity=untouched)
    note = link(client.create("Note", {"subject": "note", "project": project}))

    def stamps():
        """Read every record's current ``updated_at``."""
        return {(record["type"], record["id"]): client.find_one(
            record["type"], [["id", "is", record["id"]]], ["updated_at"],
        )["updated_at"] for record in (shot, untouched, asset, note)}

    def touched(action):
        """Return the records whose ``updated_at`` an action moves."""
        before = stamps()
        time.sleep(1.1)
        action()
        return {record for record, stamp in stamps().items() if stamp != before[record]}

    assert touched(lambda: client.update("Version", version["id"], {"entity": shot})) == {("Shot", shot["id"])}
    assert touched(lambda: client.update("Shot", shot["id"], {"assets": [asset]})) == {
        ("Shot", shot["id"]), ("Asset", asset["id"]),
    }
    assert touched(lambda: client.delete("Version", linked["id"])) == set()
    assert touched(lambda: client.update("Note", note["id"], {"note_links": [shot]})) == {("Note", note["id"])}
    assert touched(lambda: client.create("Reply", {"entity": note, "content": "r"})) == {("Note", note["id"])}


def test_mirrored_links_are_logged(site):
    """Log link changes on the other side, dropped links before new ones."""
    client, project = site.client, site.project
    task = link(client.create("Task", {"content": "task", "project": project}))
    note = link(client.create("Note", {"subject": "note", "project": project}))
    _, events = logged(site, lambda: client.update("Note", note["id"], {"tasks": [task]}))
    assert [(event["event_type"], event["attribute_name"]) for event in events] == [
        ("Shotgun_Note_Change", "tasks"), ("Shotgun_Task_Change", "notes"), ("Shotgun_Task_Change", "open_notes"),
    ]
    _, events = logged(site, lambda: client.create("Reply", {"entity": note, "content": "hi"}))
    replies = next(event for event in events if event["attribute_name"] == "replies")
    assert replies["description"] == 'Fake Admin changed "Replies" on note: added "hi".'
    old, new = (link(client.create("Version", {"code": code, "project": project})) for code in ("old", "new"))
    playlist = client.create("Playlist", {"code": "list", "project": project, "versions": [old]})
    _, events = logged(site, lambda: client.update("Playlist", playlist["id"], {"versions": [new]}))
    changes = [event["entity"]["name"] for event in events if event["attribute_name"] in ("versions", "playlists")]
    assert changes == ["list", "old", "new"]


def test_cleared_images_are_logged(site, tmp_path):
    """Log a cleared filmstrip and image, and ignore clearing only the filmstrip."""
    client = site.client
    picture = write_png(tmp_path)
    shot = client.create("Shot", {"code": "shot", "project": site.project})
    image = client.upload_thumbnail("Shot", shot["id"], picture)
    strip = client.upload_filmstrip_thumbnail("Shot", shot["id"], picture)
    result, events = logged(site, lambda: client.update("Shot", shot["id"], {"filmstrip_image": None}))
    assert (result, events) == (link(shot), [])
    _, events = logged(site, lambda: client.update("Shot", shot["id"], {"image": None}))
    assert [event["description"] for event in events] == [
        f'Fake Admin changed "Filmstrip Thumbnail" from "/thumbnail/api_image/{strip}" to "" on Shot shot',
        f'Fake Admin changed "Thumbnail" from "/thumbnail/api_image/{image}" to "" on Shot shot',
    ]
    assert events[1]["meta"] == {
        "type": "attribute_change", "attribute_name": "image", "entity_type": "Shot", "entity_id": shot["id"],
        "field_data_type": "image", "old_value": image, "new_value": None,
    }


def test_uploaded_media_shows_a_pending_thumbnail(site, tmp_path):
    """Show the placeholder while media would be transcoded, until a thumbnail replaces it."""
    client = site.client
    shot = link(client.create("Shot", {"code": "shot", "project": site.project}))
    version = client.create("Version", {"code": "version", "project": site.project, "entity": shot})
    movie = tmp_path / "movie.mp4"
    movie.write_bytes(b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom")
    client.upload("Version", version["id"], str(movie), "sg_uploaded_movie")
    pending = f"{site.server.url}/images/status/transient/thumbnail_pending.png"

    def image(record):
        """Read a record's shown thumbnail."""
        return client.find_one(record["type"], [["id", "is", record["id"]]], ["image"])["image"]

    assert (image(version), image(shot)) == (pending, pending)
    with pytest.raises(ShotgunThumbnailNotReady):
        client.share_thumbnail([shot], source_entity=link(version))
    client.upload_thumbnail("Version", version["id"], write_png(tmp_path))
    assert "/thumbnail/api_image/" in image(version)


def test_sudo_events_name_the_signed_in_account(site):
    """Put the account behind ``sudo_as_login`` first in every event's ``meta``."""
    site.client.create("HumanUser", {
        "login": "target", "firstname": "Sudo", "lastname": "Target", "email": "t@example.invalid",
        "permission_rule_set": site.client.find_one(
            "PermissionRuleSet", [["code", "is", "admin"], ["entity_type", "is", "HumanUser"]],
        ),
    })
    sudo = Shotgun(site.server.url, login=site.client.config.user_login, password="x", sudo_as_login="target")
    start = latest_event(site.client)
    sudo.create("Shot", {"code": "sudo", "project": site.project})
    events = events_after(site.client, start, ("user",))
    assert events
    for event in events:
        assert event["user"]["name"] == "Sudo Target"
        assert next(iter(event["meta"])) == "sudo_actual_user"
        account = event["meta"]["sudo_actual_user"]
        assert (account["type"], account["id"], account["name"]) == ("HumanUser", site.user["id"], "Fake Admin")


def test_failed_logins_are_logged(site, tmp_path):
    """Log a known person's wrong password, but not unknown people or scripts."""
    copy = site.server.copy(tmp_path / "checked.sqlite")
    copy.shutdown()
    with admin_site_with_authentication(tmp_path / "checked.sqlite", site) as client:
        start = latest_event(client)
        login = client.config.user_login
        with pytest.raises(AuthenticationFault):
            client.authenticate_human_user(login, "wrong")
        for credentials in ({"login": "nobody", "password": "x"}, {"script_name": "nobody", "api_key": "x"}):
            with pytest.raises((AuthenticationFault, ShotgunError)):
                Shotgun(client.base_url, **credentials).schema_entity_read()
        assert client.authenticate_human_user(login, PASSWORD)
        events = [event for event in events_after(client, start, ("user", "project"))
                  if "Login" in event["event_type"]]
    assert [(event["event_type"], event["description"], event["meta"], event["project"]) for event in events] == [
        ("Shotgun_User_FailedLogin", "Fake Admin Invalid password", {"failure_type": "Invalid password"}, None),
    ]
    assert link(events[0]["entity"]) == link(events[0]["user"]) == site.user


@contextmanager
def admin_site_with_authentication(database, site):
    """Serve a copy of a site with authentication on, as its administrator."""
    with fake_sg.start_server(str(database), authentication=True) as server:
        yield Shotgun(server.url, login=site.client.config.user_login, password=PASSWORD)
