"""Check the order of the events one update logs, and the name each one uses.

Shotgun writes a request field by field: it logs a field's change, then that
change's side effects, and only then goes on to the next field. An event names
its record as it was at that moment, so a rename shows from its own event on.
Every expected list was recorded by running the same requests on a real site.
"""

import pytest

from vanilla_site import admin_site, events_after, latest_event, link


@pytest.fixture(scope="module")
def site():
    """Start an empty site for the module; each test reads only its own events."""
    with admin_site() as site:
        yield site


def step(event):
    """Shorten an event to its record type, field, and the name its text ends with."""
    kind = event["event_type"].removeprefix("Shotgun_").removesuffix("_Change")
    if kind == "Reading":
        return f"{event['entity']['type']} {event['meta']['new_value']}"
    if kind.endswith("_New"):
        return kind
    name = event["description"].rsplit(" on ", 1)[1].split(": ")[0]
    return f"{kind}.{event['attribute_name']} on {name}"


def steps(site, action):
    """Run a request and list the changes it logs, without new Connection records."""
    start = latest_event(site.client)
    action()
    events = [step(event) for event in events_after(site.client, start)]
    return [text for text in events if not text.endswith("_New") or text == "Attachment_New"]


def check(site, action, expected):
    """Assert that a request logs exactly the expected changes, in order."""
    assert steps(site, action) == expected


def make(site, kind, name, field="code", **data):
    """Create a record in the site's Project and return its link."""
    return link(site.client.create(kind, {"project": site.project, field: name, **data}))


def test_fields_are_logged_in_request_order(site):
    """Log links and plain fields as the request lists them, in batches too."""
    client = site.client
    shot, asset = make(site, "Shot", "s1"), make(site, "Asset", "a")
    check(site, lambda: client.update("Shot", shot["id"], {
        "description": "one", "assets": [asset], "code": "s2", "sg_status_list": "ip",
    }), [
        "Shot.description on Shot s1",
        "Shot.assets on Shot s1",
        "Asset.shots on a",
        "Shot.code on Shot s2",
        "Shot.sg_status_list on Shot s2",
    ])
    check(site, lambda: client.update("Shot", shot["id"], {
        "code": "s3", "assets": [], "description": "two",
    }), [
        "Shot.code on Shot s3",
        "Shot.assets on Shot s3",
        "Asset.shots on a",
        "Shot.description on Shot s3",
    ])
    check(site, lambda: client.batch([{
        "request_type": "update", "entity_type": "Shot", "entity_id": shot["id"],
        "data": {"assets": [asset], "code": "s4", "description": "three"},
    }]), [
        "Shot.assets on Shot s3",
        "Asset.shots on a",
        "Shot.code on Shot s4",
        "Shot.description on Shot s4",
    ])


def test_stamps_follow_their_checkbox(site):
    """Log approval and lock details right after the checkbox that sets them."""
    client, user = site.client, site.user
    version = make(site, "Version", "v1")
    check(site, lambda: client.update("Version", version["id"], {
        "description": "one", "client_approved": True, "code": "v2",
    }), [
        "Version.description on Version v1",
        "Version.client_approved on Version v1",
        "Version.client_approved_at on Version v1",
        "Version.client_approved_by on Version v1",
        "Version.code on Version v2",
    ])
    check(site, lambda: client.update("Version", version["id"], {
        "code": "v3", "client_approved": False, "description": "two",
    }), [
        "Version.code on Version v3",
        "Version.client_approved on Version v3",
        "Version.client_approved_at on Version v3",
        "Version.client_approved_by on Version v3",
        "Version.description on Version v3",
    ])
    check(site, lambda: client.update("Version", version["id"], {
        "client_approved_by": user, "code": "v4", "client_approved": True, "description": "three",
    }), [
        "Version.client_approved_by on Version v3",
        "Version.code on Version v4",
        "Version.client_approved on Version v4",
        "Version.client_approved_at on Version v4",
        "Version.description on Version v4",
    ])
    playlist = make(site, "Playlist", "p1")
    check(site, lambda: client.update("Playlist", playlist["id"], {
        "description": "one", "code": "p2", "locked": True,
    }), [
        "Playlist.description on Playlist p1",
        "Playlist.code on Playlist p2",
        "Playlist.locked on Playlist p2",
        "Playlist.locked_by on Playlist p2",
        "Playlist.locked_at on Playlist p2",
    ])


def test_person_names_change_together(site):
    """Log each half of a person's name with the full name it gives."""
    client = site.client
    person = link(client.create("HumanUser", {
        "login": f"event-order-{site.project['id']}", "firstname": "Ann", "lastname": "Bee",
        "email": "ann@example.invalid",
    }))
    check(site, lambda: client.update("HumanUser", person["id"], {
        "lastname": "Cee", "email": "cee@example.invalid", "firstname": "Amy",
    }), [
        "HumanUser.lastname on Person Ann Cee",
        "HumanUser.name on Person Ann Cee",
        "HumanUser.email on Person Ann Cee",
        "HumanUser.firstname on Person Amy Cee",
        "HumanUser.name on Person Amy Cee",
    ])
    check(site, lambda: client.update("HumanUser", person["id"], {
        "email": "dee@example.invalid", "name": "Dan Dee",
    }), [
        "HumanUser.email on Person Amy Cee",
        "HumanUser.name on Person Dan Dee",
        "HumanUser.firstname on Person Dan Dee",
        "HumanUser.lastname on Person Dan Dee",
    ])


def test_note_updates(site):
    """Log read states first, and link a Note to its new Tasks' parents after the Tasks."""
    client = site.client
    shot, old_shot = make(site, "Shot", "new parent"), make(site, "Shot", "old parent")
    task = make(site, "Task", "new task", "content", entity=shot)
    old_task = make(site, "Task", "old task", "content", entity=old_shot)
    note = make(site, "Note", "n1", "subject", content="text", tasks=[old_task])
    client.update("Note", note["id"], {"note_links": []})
    check(site, lambda: client.update("Note", note["id"], {
        "sg_status_list": "ip", "tasks": [task, old_task], "subject": "n2", "content": "more",
    }), [
        "Note unread",
        "Note read",
        "Note.sg_status_list on Note n1 - text",
        "Note.tasks on Note n1 - text",
        "Task.notes on new task",
        "Task.open_notes on new task",
        "Note.note_links on Note n1 - text",
        "Note.subject on Note n2 - text",
        "Note.content on Note n2 - more",
    ])
    links = client.find_one("Note", [["id", "is", note["id"]]], ["note_links"])["note_links"]
    assert [link(record) for record in links] == [shot]
    check(site, lambda: client.update("Note", note["id"], {
        "subject": "n3", "read_by_current_user": "unread", "content": "more",
    }), [
        "Note unread",
        "Note.subject on Note n3 - more",
        "Note.read_by_current_user on Note n3 - more",
    ])


def test_unchanged_reply_text_leaves_the_note_unread(site):
    """Ignore a Reply update that repeats its text, as far as read states go."""
    client = site.client
    note = make(site, "Note", "quiet", "subject")
    reply = client.create("Reply", {"entity": note, "content": "same"})
    client.update("Note", note["id"], {"read_by_current_user": "unread"})
    check(site, lambda: client.update("Reply", reply["id"], {"content": "same"}), [])
    state = client.find_one("Note", [["id", "is", note["id"]]], ["read_by_current_user"])
    assert state["read_by_current_user"] == "unread"


def test_url_fields_log_their_file_first(site):
    """Log a URL's new Attachment just before the field it is for."""
    client = site.client
    version = make(site, "Version", "f1")
    check(site, lambda: client.update("Version", version["id"], {
        "description": "one", "sg_uploaded_movie": {"url": "http://example.invalid/m", "name": "m"}, "code": "f2",
    }), [
        "Version.description on Version f1",
        "Attachment_New",
        "Attachment.sg_status_list on File m",
        "Attachment.display_name on File m",
        "Version.sg_uploaded_movie on Version f1",
        "Version.code on Version f2",
        "Attachment.attachment_links on File m",
        "Attachment.project on File m",
    ])


def test_a_new_records_file_stays_unlinked(site):
    """Log a new record's file before anything else, and give the file no links or Project."""
    client = site.client
    made = {}
    events = steps(site, lambda: made.update(client.create("Version", {
        "project": site.project, "code": "v", "sg_uploaded_movie": {"url": "http://example.invalid/n", "name": "n"},
    })))
    assert events[:4] == [
        "Attachment_New", "Attachment.sg_status_list on File n", "Attachment.display_name on File n", "Version read",
    ]
    movie = client.find_one("Version", [["id", "is", made["id"]]], ["sg_uploaded_movie"])["sg_uploaded_movie"]
    file = client.find_one("Attachment", [["id", "is", movie["id"]]], ["attachment_links", "project"])
    assert file["attachment_links"] == [] and file["project"] is None


def test_links_are_logged_in_a_fixed_order(site):
    """Follow the request for a Note's Tasks, and IDs for a Playlist's Versions."""
    client = site.client
    tasks = [make(site, "Task", name, "content") for name in ("t1", "t2", "t3")]
    versions = [make(site, "Version", name) for name in ("v1", "v2", "v3")]
    note, playlist = make(site, "Note", "n", "subject"), make(site, "Playlist", "p")
    mixed = [2, 0, 1]
    check(site, lambda: client.update("Note", note["id"], {"tasks": [tasks[i] for i in mixed]}), [
        "Note.tasks on Note n",
        "Task.notes on t3",
        "Task.notes on t1",
        "Task.notes on t2",
        "Task.open_notes on t3",
        "Task.open_notes on t1",
        "Task.open_notes on t2",
    ])
    check(site, lambda: client.update("Note", note["id"], {"tasks": []}), [
        "Note.tasks on Note n",
        "Task.notes on t3",
        "Task.notes on t1",
        "Task.notes on t2",
        "Task.open_notes on t3",
        "Task.open_notes on t1",
        "Task.open_notes on t2",
    ])
    check(site, lambda: client.update("Playlist", playlist["id"], {"versions": [versions[i] for i in mixed]}), [
        "Playlist.versions on Playlist p",
        "Version.playlists on v1",
        "Version.playlists on v2",
        "Version.playlists on v3",
    ])


def test_renamed_files_use_their_new_name(site):
    """Name a File by its display name before and after that changes."""
    client = site.client
    version = make(site, "Version", "v", sg_uploaded_movie={"url": "http://example.invalid/q", "name": "q"})
    movie = client.find_one("Version", [["id", "is", version["id"]]], ["sg_uploaded_movie"])["sg_uploaded_movie"]
    client.update("Attachment", movie["id"], {"display_name": "one"})
    check(site, lambda: client.update("Attachment", movie["id"], {
        "description": "x", "display_name": "two", "attachment_links": [version],
    }), [
        "Attachment.description on File one",
        "Attachment.display_name on File two",
        "Attachment.attachment_links on File two",
    ])
