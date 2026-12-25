"""Check the names and logins that must stay unique, with the reference server's faults.

Expected results were recorded on a real site. Other named types, such as
Department, Playlist, and Shot, accept repeated names there.
"""

import pytest
from shotgun_api3.shotgun import Fault

from vanilla_site import admin_site

PERSON = {"firstname": "First", "lastname": "Last", "email": "a@example.invalid", "sg_status_list": "dis"}
SHARED = "The value for the {label} field is required to be unique. <br> "
CREATE = "API create() CRUD ERROR #61: Create failed for [{kind}]: " + SHARED
UPDATE = "API update() CRUD ERROR #51: Update failed for [{kind}.{field}]: " + SHARED
SCRIPT = "Firstname is already in use by an active or retired script"
STORAGE = "Code is already in use by an active or retired local storage"


@pytest.fixture(scope="module")
def client():
    """Share one empty site between this module's tests."""
    with admin_site() as site:
        yield site.client


def outcome(action):
    """Run a request and return its fault text, or ``"ok"``."""
    try:
        action()
    except Fault as error:
        return str(error)
    return "ok"


@pytest.mark.parametrize(
    ("kind", "field", "extra", "create_fault", "update_fault", "ignores_case", "blocks_retired"),
    [
        ("HumanUser", "login", PERSON, CREATE.format(kind="HumanUser", label="Login"),
         UPDATE.format(kind="HumanUser", field="login", label="Login"), True, False),
        ("PublishedFileType", "code", {}, CREATE.format(kind="PublishedFileType", label="Published File Type Name"),
         UPDATE.format(kind="PublishedFileType", field="code", label="Published File Type Name"), False, False),
        ("ApiUser", "firstname", {"lastname": "1", "email": "a@example.invalid"},
         f"API create() CRUD ERROR #6: Create failed for [ApiUser]: Validation failed: {SCRIPT}",
         f"API update() CRUD ERROR #5: Update failed for [ApiUser.firstname]: {SCRIPT}", True, True),
        ("LocalStorage", "code", {},
         f"API create() CRUD ERROR #6: Create failed for [LocalStorage]: Validation failed: {STORAGE}",
         f"API update() CRUD ERROR #5: Update failed for [LocalStorage.code]: {STORAGE}", True, False),
    ],
    ids=["person", "published-file-type", "script", "local-storage"],
)
def test_unique_fields(client, kind, field, extra, create_fault, update_fault, ignores_case, blocks_retired):
    """Refuse repeats on create and update, by each type's case and retirement rules."""
    def create(value):
        """Create one record with the unique value."""
        return client.create(kind, {field: value, **extra})

    first, other = create("Alpha"), create("Beta")
    assert outcome(lambda: create("Alpha")) == create_fault
    assert outcome(lambda: client.update(kind, other["id"], {field: "Alpha"})) == update_fault
    if ignores_case:
        assert outcome(lambda: create("ALPHA")) == create_fault
        assert outcome(lambda: client.update(kind, other["id"], {field: "ALPHA"})) == update_fault
    else:
        client.delete(kind, create("ALPHA")["id"])
    # A record never conflicts with itself.
    assert client.update(kind, first["id"], {field: "Alpha"})[field] == "Alpha"
    assert client.update(kind, first["id"], {field: "aLPHA"})[field] == "aLPHA"
    client.delete(kind, first["id"])
    assert outcome(lambda: create("aLPHA")) == (create_fault if blocks_retired else "ok")
    # A refused create leaves nothing behind.
    active = client.find(kind, [[field, "is_not", None]], [field])
    assert [row[field].lower() for row in active].count("alpha") == (0 if blocks_retired else 1)


def test_unique_names_ignore_other_types(client):
    """Let types without the rule repeat their names."""
    first = client.create("Department", {"name": "Twice"})
    assert client.create("Department", {"name": "Twice"})["id"] != first["id"]


def test_unique_values_cannot_be_cleared(client):
    """Refuse to empty the value that identifies a record."""
    person = client.create("HumanUser", {"login": "cleared", **PERSON})
    assert outcome(lambda: client.update("HumanUser", person["id"], {"login": None})) == (
        "API update() CRUD ERROR #5: Update failed for [HumanUser.login]: "
        "Login can't be blank\nLogin is too short (minimum is 1 characters)"
    )
    storage = client.create("LocalStorage", {"code": "cleared"})
    assert outcome(lambda: client.update("LocalStorage", storage["id"], {"code": None})) == (
        "API update() CRUD ERROR #5: Update failed for [LocalStorage.code]: "
        "Cannot set identifier field to empty. (LocalStorage)"
    )
