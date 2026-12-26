"""Check webhooks end to end: REST management, delivery, signing, and health.

Fault messages were recorded on a real site, which had the feature turned off.
Payloads, headers, and delivery records follow Autodesk's documentation.
"""

from __future__ import annotations

import hashlib
import hmac
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import pytest

from vanilla_site import PASSWORD, admin_site

BAD_URL = "url should be a valid url, not a shotgun site or reserved/internal ip address"
NEEDS_TYPES = "entity_types either entity types or event type is required"
MISSING = "00000000-0000-4000-8000-000000000000"


class Consumer:
    """A local web server that keeps every delivery it receives."""

    def __init__(self):
        """Listen on a free local port and answer 200 until told otherwise."""
        self.status = 200
        self.received = []
        self.changed = threading.Condition()
        consumer = self

        class Handler(BaseHTTPRequestHandler):
            """Record each POST and answer with the consumer's status."""

            def do_POST(self):
                """Keep the request's headers and exact body."""
                body = self.rfile.read(int(self.headers["Content-Length"]))
                headers = {name.lower(): value for name, value in self.headers.items()}
                self.send_response(consumer.status)
                self.end_headers()
                self.wfile.write(b"r" * 150)
                with consumer.changed:
                    consumer.received.append(SimpleNamespace(headers=headers, raw=body, json=json.loads(body)))
                    consumer.changed.notify_all()

            def log_message(self, *args):
                """Keep test output free of request logs."""

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}/hook"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def wait(self, count):
        """Return the received deliveries once there are at least ``count``."""
        with self.changed:
            assert self.changed.wait_for(lambda: len(self.received) >= count, 15), (
                f"{len(self.received)} of {count} deliveries arrived"
            )
            return list(self.received)


@pytest.fixture
def consumer():
    """Run a delivery consumer for one test."""
    consumer = Consumer()
    yield consumer
    consumer.server.shutdown()
    consumer.server.server_close()


@pytest.fixture(scope="module")
def site():
    """Share a site with a REST session; each test makes its own webhooks."""
    with admin_site() as site:
        grant = {"grant_type": "password", "username": site.client.config.user_login, "password": PASSWORD}
        with urlopen(Request(f"{site.server.url}/api/v1.1/auth/access_token", urlencode(grant).encode())) as answer:
            token = json.load(answer)["access_token"]

        def rest(method, path, body=None, authorized=True):
            """Call a webhook endpoint and return its status and decoded body."""
            request = Request(
                f"{site.server.url}/api/v1.1/webhook/{path}", method=method,
                data=None if body is None else json.dumps(body).encode(),
                headers={"Content-Type": "application/json", "Accept": "application/json"},
            )
            if authorized:
                request.add_header("Authorization", f"Bearer {token}")
            try:
                with urlopen(request) as response:
                    status, text = response.status, response.read()
            except HTTPError as error:
                status, text = error.code, error.read()
            return status, json.loads(text) if text else None

        site.rest = rest
        yield site


def hook(site, consumer, entity_types, **settings):
    """Create a webhook for a consumer and return its ID."""
    status, body = site.rest("POST", "hooks", {"url": consumer.url, "entity_types": entity_types, **settings})
    assert status == 200, body
    return body["data"]["id"]


def stored(site, hook_id, count, query=""):
    """Return a webhook's delivery records once ``count`` of them are stored."""
    deadline = time.monotonic() + 15
    while True:
        status, body = site.rest("GET", f"hooks/{hook_id}/deliveries{query}")
        assert status == 200, body
        if len(body["data"]) >= count or time.monotonic() > deadline:
            assert len(body["data"]) == count
            return body["data"]
        time.sleep(0.05)


def test_manage_hooks(site, consumer):
    """Create, read, list, change, and delete a webhook without exposing its token."""
    entity_types = {"Asset": {"create": [], "update": ["code"]}}
    status, created = site.rest("POST", "hooks", {
        "url": consumer.url, "entity_types": entity_types, "name": "Assets", "token": "secret",
        "projects": [site.project["id"]],
    })
    data = created["data"]
    path = f"hooks/{data['id']}"
    assert (status, data) == (200, {
        "id": data["id"], "num_deliveries": 0, "url": consumer.url, "entity_types": entity_types,
        "status": "stable", "name": "Assets", "description": None, "validate_ssl_cert": True,
        "batch_deliveries": False,
    })
    assert created["links"] == {"self": f"/api/v1.1/webhook/{path}"}
    assert site.rest("GET", path) == (200, created)
    status, changed = site.rest("PUT", path, {"status": "disabled", "description": "Off"})
    assert (status, changed["data"]) == (200, {**data, "status": "disabled", "description": "Off"})
    assert [item["id"] for item in site.rest("GET", "hooks?status=disabled")[1]["data"]] == [data["id"]]
    listed = site.rest("GET", "hooks?page[size]=1&page[number]=2")[1]
    assert listed == {"data": [], "links": {
        "self": "/api/v1.1/webhook/hooks?page%5Bnumber%5D=2&page%5Bsize%5D=1",
        "next": "/api/v1.1/webhook/hooks?page%5Bnumber%5D=3&page%5Bsize%5D=1",
        "prev": "/api/v1.1/webhook/hooks?page%5Bnumber%5D=1&page%5Bsize%5D=1",
    }}
    assert site.rest("DELETE", path) == (204, None)
    for method in ("GET", "DELETE"):
        status, body = site.rest(method, path)
        assert (status, body["errors"][0]["title"]) == (404, "Not Found")


@pytest.mark.parametrize(("change", "source"), [
    ({"url": "nope"}, {"url": [BAD_URL]}),
    ({"entity_types": {}}, {"entity_types": [NEEDS_TYPES]}),
    ({"entity_types": []}, {"entity_types": ["entity_types must be a hash"]}),
    ({"entity_types": {"Nope": {"create": []}}}, {"entity_types": ["entity_types is not valid"]}),
    ({"entity_types": {"Shot": {"explode": []}}}, {"entity_types": ["entity_types is not valid"]}),
    ({"entity_types": {"Shot": {"create": "code"}}}, {"entity_types": ["entity_types is not valid"]}),
    ({"projects": "1"}, {"projects": ["projects must be an array"]}),
    ({"projects": ["a"]}, {"projects": ["projects array is not valid"]}),
    ({"token": 1}, {"token": ["token must be a string"]}),
    ({"name": None}, {"name": ["name must be filled"]}),
    ({"validate_ssl_cert": "maybe"}, {"validate_ssl_cert": ["validate_ssl_cert must be boolean"]}),
])
def test_invalid_hooks(site, change, source):
    """Report each invalid setting with the reference's message."""
    body = {"url": "http://localhost/", "entity_types": {"Shot": {"create": []}}, **change}
    status, answer = site.rest("POST", "hooks", body)
    error = answer["errors"][0]
    assert (status, error["code"], error["title"], error["source"]) == (
        400, 103, "Request Parameters invalid.", source,
    )


def test_other_faults(site):
    """Refuse empty bodies, wrong filters, unknown routes, and anonymous callers."""
    def source(method, path, body=None):
        """Return the parameter messages of a refused request."""
        status, answer = site.rest(method, path, body)
        assert status == 400
        return answer["errors"][0]["source"]

    assert source("POST", "hooks", {}) == {"url": ["url is missing"], "entity_types": [NEEDS_TYPES]}
    assert source("PUT", f"hooks/{MISSING}", {}) == {
        "ensure_field_present": ["ensure_field_present at least one field must be provided"],
    }
    assert source("PUT", f"hooks/{MISSING}", {"status": "x"}) == {
        "status": ["status must be one of: active, disabled"],
    }
    assert source("GET", "hooks?page[size]=x") == {"page": {"size": ["size must be an integer"]}}
    assert source("GET", f"hooks/{MISSING}/deliveries?to=x&from=y&entity_id=z") == {
        "to": ["to must be an integer"], "from": ["from must be an integer"],
        "entity_id": ["entity_id must be an integer"],
    }
    assert source("PUT", f"deliveries/{MISSING}", {"acknowledgement": 1}) == {
        "acknowledgement": ["acknowledgement must be a string"],
    }
    assert source("PUT", f"deliveries/{MISSING}", {"acknowledgement": "x" * 4097}) == {
        "acknowledgement": ["acknowledgement must be 4096 bytes long or less"],
    }
    for method, path in [
        ("GET", "hooks/12"), ("PATCH", f"hooks/{MISSING}"), ("GET", f"hooks/{MISSING}"),
        ("GET", f"deliveries/{MISSING}"), ("POST", f"deliveries/{MISSING}/redeliver"),
    ]:
        assert site.rest(method, path, {} if method == "PATCH" else None)[0] == 404, path
    assert site.rest("POST", f"hooks/{MISSING}/test_connection") == (204, None)
    status, answer = site.rest("POST", "hooks", {}, authorized=False)
    assert (status, answer["errors"][0]["code"]) == (401, 102)


def test_deliver_events_in_order(site, consumer):
    """Send signed create, update, delete, and revive events, and only subscribed ones."""
    client = site.client
    hook_id = hook(site, consumer, {
        "Shot": {"create": [], "update": ["description"], "delete": [], "revive": []},
    }, token="secret")
    shot = client.create("Shot", {"code": "s1", "description": "first", "project": site.project})
    client.update("Shot", shot["id"], {"code": "s2"})
    client.update("Shot", shot["id"], {"description": "second"})
    client.create("Asset", {"code": "a1", "project": site.project})
    client.delete("Shot", shot["id"])
    client.revive("Shot", shot["id"])
    received = consumer.wait(4)
    records = stored(site, hook_id, 4)
    data = [delivery.json["data"] for delivery in received]
    assert [item["operation"] for item in data] == ["create", "update", "delete", "revive"]

    update = data[1]
    assert (update["entity"], update["project"], update["user"]) == (
        {"type": "Shot", "id": shot["id"]}, site.project, site.user,
    )
    assert (update["event_type"], update["attribute_name"]) == ("Shotgun_Shot_Change", "description")
    assert (update["meta"]["old_value"], update["meta"]["new_value"]) == ("first", "second")
    event = client.find_one("EventLogEntry", [["id", "is", update["event_log_entry_id"]]], ["event_type"])
    assert event["event_type"] == "Shotgun_Shot_Change"

    first = received[0]
    digest = hmac.new(b"secret", first.raw, hashlib.sha1).hexdigest()
    assert first.headers["x-sg-signature"] == f"sha1={digest}"
    assert first.headers["x-sg-webhook-id"] == hook_id
    assert first.headers["x-sg-delivery-id"] == data[0]["delivery_id"]
    assert first.headers["x-sg-webhook-site-url"] == site.server.url

    newest, oldest = records[0], records[-1]
    assert newest["request_body"] == received[3].json
    assert (oldest["id"], oldest["status"], oldest["response_code"], oldest["body"]) == (
        data[0]["delivery_id"], "delivered", 200, "r" * 100,
    )
    assert site.rest("GET", f"hooks/{hook_id}")[1]["data"]["num_deliveries"] == 4
    site.rest("DELETE", f"hooks/{hook_id}")


def test_filter_projects_and_event_types(site, consumer):
    """Limit a webhook to its projects, and match custom events by type."""
    client = site.client
    other = client.create("Project", {"name": "Other"})
    shots = hook(site, consumer, {"Shot": {"create": []}}, projects=[other["id"]])
    client.create("Shot", {"code": "wrong", "project": site.project})
    shot = client.create("Shot", {"code": "right", "project": other})
    assert consumer.wait(1)[0].json["data"]["entity"]["id"] == shot["id"]
    status, body = site.rest("POST", "hooks", {"url": consumer.url, "event_type": "Toolkit_Render_Done"})
    assert (status, body["data"]["event_type"]) == (200, "Toolkit_Render_Done")
    client.create("EventLogEntry", {"event_type": "Toolkit_Render_Done", "project": site.project, "description": "x"})
    custom = consumer.wait(2)[1].json["data"]
    assert (custom["event_type"], custom["operation"]) == ("Toolkit_Render_Done", None)
    assert len(stored(site, shots, 1)) == 1
    for hook_id in (shots, body["data"]["id"]):
        site.rest("DELETE", f"hooks/{hook_id}")


def test_batches(site, consumer):
    """Gather events of a batching webhook into one delivery."""
    hook_id = hook(site, consumer, {"Shot": {"create": []}}, batch_deliveries=True)
    site.client.batch([
        {"request_type": "create", "entity_type": "Shot", "data": {"code": f"b{index}", "project": site.project}}
        for index in range(3)
    ])
    delivery = consumer.wait(1)[0]
    assert len(delivery.json["data"]["deliveries"]) == 3
    assert delivery.headers["x-sg-event-batch-size"] == "3"
    assert len(stored(site, hook_id, 1)) == 1
    site.rest("DELETE", f"hooks/{hook_id}")


def test_failures_and_redelivery(site, consumer):
    """Mark failures, make the webhook unstable, and send a delivery again."""
    consumer.status = 500
    hook_id = hook(site, consumer, {"Shot": {"create": []}})
    shot = site.client.create("Shot", {"code": "f", "project": site.project})
    failed = stored(site, hook_id, 1)[0]
    assert (failed["status"], failed["response_code"]) == ("failed", 500)
    assert site.rest("GET", f"hooks/{hook_id}")[1]["data"]["status"] == "unstable"

    consumer.status = 200
    assert site.rest("POST", f"deliveries/{failed['id']}/redeliver") == (204, None)
    again = consumer.wait(2)[1]
    assert again.json == failed["request_body"]
    assert again.headers["x-sg-delivery-id"] == failed["id"]
    assert stored(site, hook_id, 1, "?status=delivered")[0]["id"] == failed["id"]
    assert site.rest("GET", f"hooks/{hook_id}")[1]["data"]["status"] == "stable"

    status, body = site.rest("PUT", f"deliveries/{failed['id']}", {"acknowledgement": "job 12 done"})
    assert (status, body["data"]["acknowledgement"]) == (200, "job 12 done")
    assert len(stored(site, hook_id, 1, "?acknowledgement=12")) == 1
    assert stored(site, hook_id, 0, "?acknowledgement=13") == []
    assert len(stored(site, hook_id, 1, f"?entity_type=Shot&entity_id={shot['id']}")) == 1
    assert stored(site, hook_id, 0, "?entity_type=Asset") == []

    assert site.rest("POST", f"hooks/{hook_id}/test_connection") == (204, None)
    assert consumer.wait(3)[2].json["data"] == {}
    site.rest("DELETE", f"hooks/{hook_id}")


def test_editing_keeps_the_delivery_position(site, consumer):
    """Send each event once while the webhook's name keeps changing."""
    hook_id = hook(site, consumer, {"Shot": {"create": []}})
    shots = site.client.batch([
        {"request_type": "create", "entity_type": "Shot", "data": {"code": f"s{n}", "project": site.project}}
        for n in range(80)
    ])
    for n in range(40):
        assert site.rest("PUT", f"hooks/{hook_id}", {"name": f"name {n}"})[0] == 200
    received = [delivery.json["data"]["entity"]["id"] for delivery in consumer.wait(len(shots))]
    stored(site, hook_id, len(shots), "?page[size]=500")
    assert received == [shot["id"] for shot in shots]
    assert len(consumer.received) == len(shots)
    site.rest("DELETE", f"hooks/{hook_id}")


def test_disabled_hooks_skip_events(site, consumer):
    """Send nothing while disabled, and don't catch up once active again."""
    hook_id = hook(site, consumer, {"Shot": {"create": []}})
    site.rest("PUT", f"hooks/{hook_id}", {"status": "disabled"})
    site.client.create("Shot", {"code": "skipped", "project": site.project})
    site.rest("PUT", f"hooks/{hook_id}", {"status": "active"})
    shot = site.client.create("Shot", {"code": "sent", "project": site.project})
    assert consumer.wait(1)[0].json["data"]["entity"]["id"] == shot["id"]
    assert len(stored(site, hook_id, 1)) == 1
    site.rest("DELETE", f"hooks/{hook_id}")
