"""Check fault text for requests the server refuses before or while writing.

Covers missing create fields, NUL bytes, link values, unknown JSON-RPC
methods, and search filters. Expected results were recorded on a real site.
"""

import json
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import pytest
from shotgun_api3.shotgun import Fault

from vanilla_site import PASSWORD, admin_site


@pytest.fixture(scope="module")
def site():
    """Share one empty site between this module's tests."""
    with admin_site() as site:
        yield site


def fault(action):
    """Run a request that must fail and return its fault text."""
    with pytest.raises(Fault) as error:
        action()
    return str(error.value)


def test_missing_create_fields(site):
    """Name every missing mandatory field, and require a Project on events."""
    client = site.client
    assert fault(lambda: client.create("Status", {"code": "zz"})) == (
        "API create() missing mandatory fields: icon, name"
    )
    assert fault(lambda: client.create("Status", {"name": "x"})) == "API create() missing mandatory fields: icon"
    assert fault(lambda: client.create("EventLogEntry", {"description": "d"})).startswith(
        "API create() missing 'project' attribute:\n"
    )
    event = client.create("EventLogEntry", {"event_type": "Toolkit_X", "project": site.project})
    assert event["event_type"] == "Toolkit_X"


def test_null_bytes(site):
    """Trim NUL bytes from the ends of text, and refuse them inside it."""
    client = site.client
    shot = client.create("Shot", {"code": "a\0", "project": site.project})
    assert shot["code"] == "a"
    assert fault(lambda: client.update("Shot", shot["id"], {"description": "a\0b"})) == (
        "API update() CRUD ERROR #5: Update failed for [Shot.description]: string contains null byte"
    )
    assert fault(lambda: client.create("Shot", {"code": "a\0b", "project": site.project})) == (
        "API create() CRUD ERROR #6: Create failed for [Shot]: string contains null byte"
    )
    assert fault(lambda: client.find("Shot", [["code", "is", "a\0b"]])) == (
        "API read() CRUD ERROR #10: Read failed for entity type [Shot]"
    )


def test_link_to_storage_and_relative_path(site):
    """Link a file by its LocalStorage and relative path instead of a full path."""
    client = site.client
    storage = client.create("LocalStorage", {"code": "primary", "linux_path": "/mnt/primary"})
    gone = client.create("LocalStorage", {"code": "gone", "linux_path": "/mnt/gone"})
    client.delete("LocalStorage", gone["id"])
    published = client.create("PublishedFile", {"code": "file", "project": site.project})

    def write(value):
        """Set the PublishedFile's path and return it."""
        return client.update("PublishedFile", published["id"], {"path": value})["path"]

    by_id = {"type": "LocalStorage", "id": storage["id"]}
    path = write({"local_storage": by_id, "relative_path": "a/b.txt"})
    assert (path["link_type"], path["name"], path["content_type"]) == ("local", "b.txt", "text/plain")
    assert path["local_path_linux"] == "/mnt/primary/a/b.txt"
    named = write({"local_storage": {"type": "LocalStorage", "name": "primary"}, "relative_path": "c"})
    assert named["local_path_linux"] == "/mnt/primary/c"
    illegal = (
        "API update() CRUD ERROR #6: Invalid field value, update failed "
        "[5 - Update failed for [Attachment.local_storage]: Value is not legal.]"
    )
    for wrong in ({"type": "Shot", "id": 1}, {"type": "LocalStorage"}, {"type": "LocalStorage", "id": gone["id"]}):
        assert fault(lambda: write({"local_storage": wrong, "relative_path": "a"})) == illegal
    for relative in ("/a", "a//b", "a\\b", "", None):
        assert fault(lambda: write({"local_storage": by_id, "relative_path": relative})).startswith(
            "API update() invalid/missing relative_path hash string 'relative_path':\n"
        )
    assert fault(lambda: write({"local_storage": by_id})).startswith(
        "API update() invalid/missing url hash string 'relative_path':\n"
    )


def test_link_value_faults_name_the_method(site):
    """Report misshapen links under the method that was called."""
    client = site.client

    def create(value):
        """Create an Attachment from a link value."""
        return client.create("Attachment", {"project": site.project, "this_file": value})

    assert fault(lambda: create({"url": "http://x.invalid", "extra": 1})).startswith(
        "API create() unrecognized 'extra' key:\n"
    )
    assert fault(lambda: create({"name": "n"})).startswith("API create() invalid/missing url hash string 'url':\n")
    assert "ActiveSupport::HashWithIndifferentAccess" in fault(lambda: create("http://x.invalid"))


@pytest.mark.parametrize(("name", "message"), [
    ("nope", "Uncaught exception! undefined method 'nope' for an instance of API3Handler"),
    (5, "Uncaught exception! 5 is not a symbol nor a string"),
    ("", 'Error: Missing required parameter "method_name". '
         "Please include a valid method_name in the request payload."),
])
def test_unknown_methods(site, name, message):
    """Refuse unknown methods before looking at credentials, without an error code."""
    request = Request(
        f"{site.server.url}/api3/json", json.dumps({"method_name": name, "params": [{}]}).encode(),
        {"Content-Type": "application/json"},
    )
    with urlopen(request) as response:
        assert json.load(response) == {"exception": True, "message": message}


@pytest.mark.parametrize("value", [[], None, "x"])
def test_text_search_filters_must_be_hashes(site, value):
    """Refuse a type's search filter that isn't a filter group."""
    params = {"text": "fake", "entity_types": {"Shot": value}}
    assert fault(lambda: site.client._call_rpc("query_display_name_cache", params)) == (
        "API query_display_name_cache() invalid filter for Shot"
    )


def test_summary_filter_counts(site):
    """Check how many values a summary's filters have, as a read does."""
    def summarize(path, relation, values):
        """Count Assets with one condition, sent without the client's own checks."""
        condition = {"path": path, "relation": relation, "values": values}
        return site.client._call_rpc("summarize", {
            "type": "Asset", "filters": {"logical_operator": "and", "conditions": [condition]},
            "summaries": [{"field": "id", "type": "count"}],
        })

    for path in ("tags", "project", "code", "id"):
        assert fault(lambda: summarize(path, "is", [])) == (
            "API summarize() 'is' 'relation' expects a 1-element array:\n[]"
        )
        assert fault(lambda: summarize(path, "in", [])) == (
            "API summarize() 'in' 'relation' expects at least a 1-element array:\n[]"
        )


def test_rest_text_search_checks_filters(site):
    """Refuse unknown fields in a REST search, which JSON-RPC searches let match."""
    client = site.client
    client.create("Asset", {"code": "searchable", "project": site.project})
    grant = {"grant_type": "password", "username": client.config.user_login, "password": PASSWORD}
    with urlopen(Request(f"{site.server.url}/api/v1.1/auth/access_token", urlencode(grant).encode())) as answer:
        token = json.load(answer)["access_token"]

    def search(condition):
        """Search Assets with one condition and return the status and answer."""
        request = Request(
            f"{site.server.url}/api/v1.1/entity/_text_search",
            json.dumps({"text": "searchable", "entity_types": {"Asset": [condition]}}).encode(),
            {"Authorization": f"Bearer {token}", "Content-Type": "application/vnd+shotgun.api3_array+json"},
        )
        try:
            response = urlopen(request)
        except HTTPError as error:
            response = error
        with response:
            return response.status, json.load(response)

    assert len(search(["code", "is", "searchable"])[1]["data"]) == 1
    for path in ("tag_list", "zork", "project.Project.zork"):
        status, answer = search([path, "is", "x"])
        assert (status, answer["errors"][0]["title"]) == (400, f"API _text_search() Asset.{path} doesn't exist.")
        assert len(client.text_search("searchable", {"Asset": [[path, "is", "x"]]})["matches"]) == 1
        assert client.text_search("searchable", {"Asset": [[path, "is", None]]})["matches"] == []
