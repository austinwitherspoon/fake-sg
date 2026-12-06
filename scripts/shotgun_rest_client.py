"""Provide a Shotgun-compatible client for capturing REST API behavior."""

from __future__ import annotations

import json
import re
import ssl
from dataclasses import dataclass
from email.message import Message
from typing import Any
from urllib.error import HTTPError
from urllib.parse import quote, urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, HTTPSHandler, Request, build_opener, urlopen

from shotgun_api3.shotgun import AuthenticationFault, Fault, Shotgun, ShotgunError

_SEARCH_PAGE_SIZE = 500


def _entity_path(entity_type: str) -> str:
    """Turn a Shotgun type into the underscored plural used in REST paths."""
    name = re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1_\2", entity_type)
    name = re.sub(r"([a-z\d])([A-Z])", r"\1_\2", name).lower()
    word = name.rsplit("_", 1)[-1]
    irregular = {"person": "people", "man": "men", "woman": "women", "child": "children"}
    if word in irregular:
        return name[:-len(word)] + irregular[word]
    if word in {"software", "equipment", "information", "series", "species", "news"}:
        return name
    if re.search(r"[^aeiou]y$", name):
        return name[:-1] + "ies"
    if re.search(r"(s|x|z|ch|sh)$", name):
        return name + "es"
    return name + "s"


class RestUntranslatable(Fault):
    """Report a Shotgun operation that has no REST translation."""


@dataclass
class RestResponse:
    """Keep the status, headers, and bytes of a raw REST exchange."""

    status: int
    headers: Message
    body: bytes

    def json(self) -> Any:
        """Decode a JSON response body, propagating invalid JSON errors."""
        return json.loads(self.body)


class _NoRedirect(HTTPRedirectHandler):
    """Keep credentials from being forwarded by implicit HTTP redirects."""

    def redirect_request(self, req: Any, fp: Any, code: int, msg: str, headers: Any, newurl: str) -> None:
        """Return redirects to the caller rather than following them."""
        return None


def _rest_filters(filters: Any) -> Any:
    """Translate nested Shotgun filter groups into REST's logical hash format."""
    if isinstance(filters, dict):
        if "filter_operator" in filters:
            operator = filters["filter_operator"]
            if operator not in ("all", "any", "and", "or"):
                raise ShotgunError(f"Invalid filter_operator {operator}")
            return {
                "logical_operator": "or" if operator in ("any", "or") else "and",
                "conditions": [_rest_filters(item) for item in filters["filters"]],
            }
        if "logical_operator" in filters:
            return {
                "logical_operator": filters["logical_operator"],
                "conditions": [_rest_filters(item) for item in filters["conditions"]],
            }
        if "path" in filters and "relation" in filters:
            values = filters["values"]
            if len(values) == 1 and filters["relation"] not in ("in", "not_in", "between", "not_between"):
                values = values[0]
            return [filters["path"], filters["relation"], values]
    return filters


def _search_filters(filters: list | tuple | dict, filter_operator: str | None) -> Any:
    """Choose REST's array or logical-hash format for Shotgun search filters."""
    if isinstance(filters, dict):
        if filter_operator:
            raise ShotgunError("Deprecated: Use of filter_operator for find() is not valid any more. See the documentation on find()")
        return _rest_filters(filters)
    if filter_operator not in (None, "all", "any", "and", "or"):
        raise ShotgunError(f"Invalid filter_operator {filter_operator}")
    if any(isinstance(item, dict) for item in filters) or filter_operator in ("any", "or"):
        return _rest_filters({"filter_operator": filter_operator or "all", "filters": filters})
    return filters


class RestShotgun(Shotgun):
    """Authenticate a Shotgun-compatible capture client using a REST token."""

    def __init__(
        self,
        base_url: str,
        *,
        login: str | None = None,
        password: str | None = None,
        script_name: str | None = None,
        api_key: str | None = None,
        session_token: str | None = None,
        sudo_as_login: str | None = None,
        ca_certs: str | None = None,
        convert_datetimes_to_utc: bool = False,
    ) -> None:
        """Initialize without RPC and exchange one credential for a REST token.

        Authentication faults and transport errors propagate to the caller.
        """
        super().__init__(
            base_url,
            login=login,
            password=password,
            script_name=script_name,
            api_key=api_key,
            session_token=session_token,
            sudo_as_login=sudo_as_login,
            ca_certs=ca_certs,
            convert_datetimes_to_utc=convert_datetimes_to_utc,
            connect=False,
        )
        if login is not None and password is not None:
            grant = {"grant_type": "password", "username": login, "password": password}
        elif script_name is not None and api_key is not None:
            grant = {
                "grant_type": "client_credentials",
                "client_id": script_name,
                "client_secret": api_key,
            }
        elif session_token is not None:
            grant = {"grant_type": "session_token", "session_token": session_token}
        else:
            raise ValueError("A complete credential is required for a REST token grant")
        if sudo_as_login is not None:
            grant["scope"] = f"sudo_as_login:{sudo_as_login}"
        self._ssl_context = ssl.create_default_context(cafile=ca_certs)
        request = Request(
            base_url.rstrip("/") + "/api/v1.1/auth/access_token",
            data=urlencode(grant).encode("utf-8"),
            headers={"Content-Type": "application/x-www-form-urlencoded"},
            method="POST",
        )
        try:
            with urlopen(request, context=self._ssl_context) as response:
                token = json.load(response)
        except HTTPError as error:
            body = json.load(error)
            details = body["errors"][0]
            fault_type = AuthenticationFault if error.code == 401 else Fault
            fault = fault_type(details["title"])
            fault.rest_error = details
            raise fault from error
        self.access_token = token["access_token"]
        self.refresh_token = token["refresh_token"]

    def raw(
        self,
        method: str,
        path: str,
        *,
        query: list[tuple[str, str]] | None = None,
        headers: dict[str, str] | None = None,
        body: bytes | None = None,
        json_body: Any = None,
        authenticated: bool = True,
    ) -> RestResponse:
        """Send a REST request and return its status, headers and unparsed bytes.

        Paths are relative to the REST API or start with an /api/ version prefix.
        HTTP errors are returned for protocol capture; transport errors propagate.
        Redirects are not followed so bearer tokens cannot escape to another host.
        """
        parts = urlsplit(path)
        if parts.scheme or parts.netloc or parts.fragment:
            raise ValueError("REST paths must be relative to the configured site")
        if body is not None and json_body is not None:
            raise ValueError("Specify either body or json_body, not both")
        if not parts.path.startswith("/api/"):
            path = "/api/v1.1/" + path.lstrip("/")
        if query:
            path += ("&" if "?" in path else "?") + urlencode(query)
        request_headers = dict(headers or {})
        if authenticated and not any(key.lower() == "authorization" for key in request_headers):
            request_headers["Authorization"] = f"Bearer {self.access_token}"
        if json_body is not None:
            body = json.dumps(json_body).encode("utf-8")
            if not any(key.lower() == "content-type" for key in request_headers):
                request_headers["Content-Type"] = "application/json"
        request = Request(self.base_url.rstrip("/") + path, data=body, headers=request_headers, method=method)
        opener = build_opener(HTTPSHandler(context=self._ssl_context), _NoRedirect())
        try:
            response = opener.open(request)
        except HTTPError as error:
            response = error
        with response:
            return RestResponse(response.status, response.headers, response.read())

    def _rest_json(self, method: str, path: str, **kwargs: Any) -> Any:
        """Return decoded REST data or raise a Shotgun fault with its full error."""
        response = self.raw(method, path, **kwargs)
        document = response.json()
        if not 200 <= response.status < 300:
            details = document["errors"][0]
            fault_type = AuthenticationFault if response.status == 401 else Fault
            fault = fault_type(details["title"])
            fault.rest_error = details
            raise fault
        return document

    def find(
        self,
        entity_type: str,
        filters: list | tuple | dict,
        fields: list[str] | None = None,
        order: list[dict] | None = None,
        filter_operator: str | None = None,
        limit: int = 0,
        retired_only: bool = False,
        page: int = 0,
        include_archived_projects: bool = True,
        additional_filter_presets: list[dict] | None = None,
    ) -> list[dict]:
        """Search REST records, following pages and returning flat Shotgun records."""
        if not isinstance(limit, int) or limit < 0:
            raise ValueError("limit parameter must be a positive integer")
        if not isinstance(page, int) or page < 0:
            raise ValueError("page parameter must be a positive integer")
        if additional_filter_presets:
            raise RestUntranslatable("additional_filter_presets has no REST translation")
        rest_filters = _search_filters(filters, filter_operator)
        kind = "hash" if isinstance(rest_filters, dict) else "array"
        size = min(limit or _SEARCH_PAGE_SIZE, _SEARCH_PAGE_SIZE)
        payload: dict[str, Any] = {
            "filters": rest_filters,
            "fields": fields or ["id"],
            "page": {"size": size, "number": page or 1},
            "options": {
                "return_only": "retired" if retired_only else "active",
                "include_archived_projects": include_archived_projects,
            },
        }
        if order:
            payload["sort"] = ",".join(
                ("-" if item.get("direction", "asc") == "desc" else "")
                + (item["field_name"] if "field_name" in item else item["column"])
                for item in order
            )
        records: list[dict] = []
        while True:
            document = self._rest_json(
                "POST", f"/entity/{quote(_entity_path(entity_type), safe='')}/_search",
                headers={"Content-Type": f"application/vnd+shotgun.api3_{kind}+json"},
                json_body=self._transform_outbound(payload),
            )
            data = document["data"]
            for record in data:
                flat = {"type": record["type"], "id": record["id"], **record["attributes"]}
                flat.update({key: value["data"] for key, value in record["relationships"].items()})
                records.append(self._transform_inbound(flat))
            if page or len(data) < size or (limit and len(records) >= limit):
                return records[:limit] if limit else records
            payload["page"]["number"] += 1

    def find_one(
        self,
        entity_type: str,
        filters: list | tuple | dict,
        fields: list[str] | None = None,
        order: list[dict] | None = None,
        filter_operator: str | None = None,
        retired_only: bool = False,
        include_archived_projects: bool = True,
        additional_filter_presets: list[dict] | None = None,
    ) -> dict | None:
        """Return the first search result or None when no record matches."""
        results = self.find(
            entity_type, filters, fields, order, filter_operator, 1, retired_only,
            include_archived_projects=include_archived_projects,
            additional_filter_presets=additional_filter_presets,
        )
        return results[0] if results else None

    def summarize(
        self,
        entity_type: str,
        filters: list | tuple | dict,
        summary_fields: list[dict],
        filter_operator: str | None = None,
        grouping: list[dict] | None = None,
        include_archived_projects: bool = True,
    ) -> dict:
        """Summarize matching records and preserve the REST error details."""
        if grouping is not None and not isinstance(grouping, list):
            raise ValueError("summarize() 'grouping' parameter must be a list or None")
        if isinstance(filters, dict):
            rest_filters = _rest_filters(filters)
        else:
            rest_filters = _search_filters(filters, filter_operator)
        kind = "hash" if isinstance(rest_filters, dict) else "array"
        payload: dict[str, Any] = {
            "filters": rest_filters,
            "summary_fields": summary_fields,
            "options": {"include_archived_projects": include_archived_projects},
        }
        if grouping is not None:
            payload["grouping"] = grouping
        result = self._rest_json(
            "POST", f"/entity/{quote(_entity_path(entity_type), safe='')}/_summarize",
            headers={"Content-Type": f"application/vnd+shotgun.api3_{kind}+json"},
            json_body=self._transform_outbound(payload),
        )
        return self._transform_inbound(result["data"])

    def text_search(
        self,
        text: str,
        entity_types: dict[str, Any],
        project_ids: list | None = None,
        limit: int | None = None,
    ) -> dict:
        """Search display names and reconstruct Shotgun's match metadata."""
        if project_ids is not None:
            raise RestUntranslatable("project_ids has no REST text search translation")
        if not isinstance(entity_types, dict):
            raise ValueError("entity_types parameter must be a dictionary")
        translated = {}
        for entity_type, filters in entity_types.items():
            if not isinstance(filters, (list, tuple)):
                raise ValueError(f"value of entity_types['{entity_type}'] must be a list or tuple.")
            translated[entity_type] = _search_filters(filters, None)
        kind = "hash" if any(isinstance(value, dict) for value in translated.values()) else "array"
        if kind == "hash":
            translated = {
                key: value if isinstance(value, dict) else
                {"logical_operator": "and", "conditions": value}
                for key, value in translated.items()
            }
        payload: dict[str, Any] = {"text": text, "entity_types": translated}
        if limit is not None:
            payload["page"] = {"size": 1 if limit == 0 else limit}
        result = self._rest_json(
            "POST", "/entity/_text_search",
            headers={"Content-Type": f"application/vnd+shotgun.api3_{kind}+json"},
            json_body=self._transform_outbound(payload),
        )
        records = result["data"] if limit != 0 else []
        metadata: dict[tuple[str, int], dict] = {}
        for entity_type in {item["type"] for item in records}:
            ids = [item["id"] for item in records if item["type"] == entity_type]
            for record in self.find(entity_type, [["id", "in", ids]], ["project", "image"]):
                metadata[(entity_type, record["id"])] = record
        matches = []
        for item in records:
            entity_type, entity_id = item["type"], item["id"]
            record = metadata.get((entity_type, entity_id))
            if record is None:
                raise Fault(f"Text search record {entity_type} {entity_id} could not be read")
            project = record.get("project")
            match = {
                "id": entity_id, "type": entity_type, "status": None, **item["attributes"],
                "project_id": entity_id if entity_type == "Project" else project["id"] if project else None,
            }
            if "image" in record:
                match["image"] = record["image"]
            matches.append(match)
        escaped = text.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;").replace('"', "&quot;")
        return self._transform_inbound({"matches": matches, "terms": escaped.lower().split()})

    def _call_rpc(self, *args: object, **kwargs: object) -> object:
        """Reject untranslated operations instead of silently issuing JSON-RPC."""
        raise RestUntranslatable("This operation has no REST translation")
