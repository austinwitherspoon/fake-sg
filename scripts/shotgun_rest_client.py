"""Provide a Shotgun-compatible client for capturing REST API behavior."""

from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import ssl
from dataclasses import dataclass
from contextvars import ContextVar
from datetime import datetime
from email.message import Message
from pathlib import Path
from typing import Any, Callable
from urllib.error import HTTPError
from urllib.parse import parse_qsl, quote, unquote, urlencode, urlsplit, urlunsplit
from urllib.request import HTTPRedirectHandler, HTTPSHandler, Request, build_opener, urlopen

from shotgun_api3.shotgun import AuthenticationFault, Fault, Shotgun, ShotgunError

_SEARCH_PAGE_SIZE = 500
REST_EXCHANGE_RECORDER: ContextVar[Callable[[dict], None] | None] = ContextVar(
    "fake_sg_rest_exchange_recorder", default=None,
)
_SECRET_KEYS = {
    "password", "client_id", "client_secret", "api_key", "session_token", "session_id",
    "access_token", "refresh_token", "auth_token",
}
_SIGNED_QUERY_KEYS = {"signature", "expiration", "expires", "accesskeyid"}
_TOKEN_KEYS = {"access_token", "refresh_token"}


def _redact_query(pairs: list[tuple[str, str]]) -> list[tuple[str, str]]:
    """Keep ordered query parameters while hiding credentials and signed URL values."""
    return [
        (key, "<private>" if key.lower() in _SECRET_KEYS else
         f"<{key.lower()}>" if key.lower() in _SIGNED_QUERY_KEYS else value)
        for key, value in pairs
    ]


def _redact_exchange(value: Any) -> Any:
    """Remove credentials from captured JSON and form fields before storing them."""
    if isinstance(value, dict):
        return {
            key: "<token>" if key.lower() in _TOKEN_KEYS else
            "<private>" if key.lower() in _SECRET_KEYS else
            f"<{key.lower()}>" if key.lower() in _SIGNED_QUERY_KEYS else _redact_exchange(item)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [_redact_exchange(item) for item in value]
    if isinstance(value, str) and "?" in value:
        parts = urlsplit(value)
        if parts.query and (parts.scheme in {"http", "https"} or value.startswith("/")):
            query = urlencode(_redact_query(parse_qsl(parts.query, keep_blank_values=True)))
            return urlunsplit(parts._replace(query=query))
    return value


def _capture_body(body: bytes | None, content_type: str) -> Any:
    """Represent a body as safe structured data, text, or a binary digest."""
    if body is None or not body:
        return None if body is None else ""
    media_type = content_type.partition(";")[0].strip().lower()
    if media_type == "application/x-www-form-urlencoded":
        return [
            [key, "<private>" if key.lower() in _SECRET_KEYS else value]
            for key, value in parse_qsl(body.decode("utf-8"), keep_blank_values=True)
        ]
    if "json" in media_type:
        try:
            return _redact_exchange(json.loads(body))
        except UnicodeDecodeError:
            return {"bytes_sha256": hashlib.sha256(body).hexdigest(), "length": len(body)}
        except ValueError:
            return body.decode("utf-8")
    if media_type.startswith("text/"):
        try:
            text = body.decode("utf-8")
        except UnicodeDecodeError:
            return {"bytes_sha256": hashlib.sha256(body).hexdigest(), "length": len(body)}
        try:
            return _redact_exchange(json.loads(text))
        except ValueError:
            return text
    return {"bytes_sha256": hashlib.sha256(body).hexdigest(), "length": len(body)}


def _body_encoding(body: bytes | None, content_type: str) -> str:
    """Distinguish JSON values from raw text and binary request bodies for replay."""
    if body is None:
        return "none"
    if not body:
        return "text"
    media_type = content_type.partition(";")[0].strip().lower()
    if media_type == "application/x-www-form-urlencoded":
        return "form"
    if "json" in media_type or media_type.startswith("text/"):
        try:
            value = body if "json" in media_type else body.decode("utf-8")
            json.loads(value)
        except UnicodeDecodeError:
            return "bytes"
        except ValueError:
            return "text"
        return "json"
    return "bytes"


def _record_exchange(request: Request, response: RestResponse) -> None:
    """Record an HTTP exchange without retaining authorization headers or secrets."""
    recorder = REST_EXCHANGE_RECORDER.get()
    if recorder is None:
        return
    url = urlsplit(request.full_url)
    request_content_type = request.get_header("Content-type", "")
    response_content_type = response.headers.get("Content-Type", "")
    response_body = _capture_body(response.body, response_content_type)
    if (
        response_content_type.partition(";")[0].strip().lower() == "text/html"
        and isinstance(response_body, str)
        and re.match(r"\s*(?:<!doctype\s+html\b|<html\b)", response_body, re.IGNORECASE)
    ):
        response_body = "<site-data>"
    recorder({
        "request": {
            "method": request.get_method(),
            "path": url.path,
            "query": _redact_query(parse_qsl(url.query, keep_blank_values=True)),
            "content-type": request_content_type or None,
            "accept": request.get_header("Accept"),
            "authorization_present": request.has_header("Authorization"),
            "body_encoding": _body_encoding(request.data, request_content_type),
            "body": _capture_body(request.data, request_content_type),
        },
        "response": {
            "status": response.status,
            "content-type": response_content_type or None,
            "body": response_body,
        },
    })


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


def _schedule_owner_id(owner: dict, expected_type: str) -> int:
    """Reject malformed owner links that REST's ID-only API cannot represent."""
    if "id" not in owner or ("type" in owner and owner["type"] != expected_type):
        raise RestUntranslatable(f"Invalid {expected_type} schedule owner has no REST translation")
    return owner["id"]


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


def _validate_filter_items(filters: Any) -> None:
    """Apply the RPC client's checks to a list of filter conditions."""
    if not isinstance(filters, (list, tuple)):
        raise ShotgunError(f"Invalid filters, expected a list or a tuple, got {filters}")
    for item in filters:
        if not isinstance(item, (list, tuple, dict)):
            raise ShotgunError(f"Invalid filters, expected a list, tuple or dict, got {item}")


def _rest_filters(filters: Any) -> Any:
    """Translate nested Shotgun filter groups into REST's logical hash format."""
    if isinstance(filters, dict):
        if "filter_operator" in filters:
            operator = filters["filter_operator"]
            if operator not in ("all", "any", "and", "or"):
                raise ShotgunError(f"Invalid filter_operator {operator}")
            _validate_filter_items(filters["filters"])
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
    if isinstance(filters, (list, tuple)):
        if len(filters) >= 2 and isinstance(filters[0], str) and isinstance(filters[1], str):
            if len(filters) > 3:
                return [filters[0], filters[1], list(filters[2:])]
            return filters
        return [_rest_filters(item) for item in filters]
    return filters


def _search_filters(filters: list | tuple | dict, filter_operator: str | None) -> Any:
    """Choose REST's array or logical-hash format for Shotgun search filters."""
    if isinstance(filters, dict):
        if filter_operator:
            raise ShotgunError("Deprecated: Use of filter_operator for find() is not valid any more. See the documentation on find()")
        return _rest_filters(filters)
    if filter_operator not in (None, "all", "any", "and", "or"):
        raise ShotgunError(f"Invalid filter_operator {filter_operator}")
    _validate_filter_items(filters)
    if any(isinstance(item, dict) for item in filters) or filter_operator in ("any", "or"):
        return _rest_filters({"filter_operator": filter_operator or "all", "filters": filters})
    return _rest_filters(filters)


def _require_batch_keys(label: str, keys: list[str], request: dict) -> None:
    """Reject malformed batch operations using the Shotgun client's error shape."""
    missing = set(keys) - request.keys()
    if missing:
        raise ShotgunError(
            f"{label} missing required key: {', '.join(missing)}. Value was: {request}."
        )


def _entity_fields_query(entity_fields: dict | None) -> list[tuple[str, str]]:
    """Encode the entity-specific field lists used by social endpoints."""
    if entity_fields is not None and not isinstance(entity_fields, dict):
        raise ValueError("entity_fields parameter must be a dictionary")
    return [(f"entity_fields[{kind}]", ",".join(fields)) for kind, fields in (entity_fields or {}).items()]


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
        self._ca_certs = ca_certs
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
                body = response.read()
                if REST_EXCHANGE_RECORDER.get() is not None:
                    _record_exchange(request, RestResponse(response.status, response.headers, body))
                token = json.loads(body)
        except HTTPError as error:
            body = error.read()
            response = RestResponse(error.code, error.headers, body)
            _record_exchange(request, response)
            self._raise_rest_error(response)
        self.access_token = token["access_token"]
        self.refresh_token = token["refresh_token"]
        self._field_schemas: dict[str, dict] = {}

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
            result = RestResponse(response.status, response.headers, response.read())
        _record_exchange(request, result)
        return result

    def _rest_checked(self, method: str, path: str, **kwargs: Any) -> RestResponse:
        """Return a successful REST response or raise its Shotgun fault."""
        response = self.raw(method, path, **kwargs)
        if not 200 <= response.status < 300:
            self._raise_rest_error(response)
        return response

    def _raise_rest_error(self, response: RestResponse) -> None:
        """Raise a Shotgun fault, preserving non-JSON HTTP failures as well."""
        try:
            document = response.json()
        except (json.JSONDecodeError, UnicodeDecodeError):
            document = None
        if (
            isinstance(document, dict)
            and isinstance(document.get("errors"), list)
            and document["errors"]
            and isinstance(document["errors"][0], dict)
            and isinstance(document["errors"][0].get("title"), str)
        ):
            details = document["errors"][0]
        else:
            details = {
                "status": response.status,
                "content_type": response.headers.get("Content-Type"),
                "body": response.body,
            }
        fault_type = AuthenticationFault if response.status == 401 else Fault
        fault = fault_type(details.get("title", f"HTTP {response.status}"))
        fault.rest_error = details
        raise fault

    def _rest_json(self, method: str, path: str, **kwargs: Any) -> Any:
        """Return decoded REST data or raise a Shotgun fault with its full error."""
        return self._rest_checked(method, path, **kwargs).json()

    def _fields_for_type(self, entity_type: str) -> dict:
        """Read and cache field metadata needed to reconstruct create results."""
        if entity_type not in self._field_schemas:
            recorder = REST_EXCHANGE_RECORDER.get()

            def redact(exchange: dict) -> None:
                """Keep setup request metadata without persisting the site's schema."""
                exchange["response"]["body"] = "<site-data>"
                if recorder is not None:
                    recorder(exchange)

            token = REST_EXCHANGE_RECORDER.set(redact) if recorder is not None else None
            try:
                response = self._rest_json("GET", f"/schema/{quote(_entity_path(entity_type), safe='')}/fields")
            finally:
                if token is not None:
                    REST_EXCHANGE_RECORDER.reset(token)
            self._field_schemas[entity_type] = response["data"]
        return self._field_schemas[entity_type]

    def _record(self, record: dict) -> dict:
        """Flatten a REST record's attributes and relationships into one entity."""
        flat = {"type": record["type"], "id": record["id"], **record["attributes"]}
        flat.update({key: value["data"] for key, value in record["relationships"].items()})
        return self._transform_inbound(flat)

    def _created_record(self, record: dict, fields: list[str], schema: dict) -> dict:
        """Restore omitted nulls and Ruby-formatted datetimes in a create result."""
        flat = self._record(record)
        for field in fields:
            if field not in schema:
                continue
            if field not in flat:
                flat[field] = None
            elif schema[field]["data_type"]["value"] == "date_time" and isinstance(flat[field], str):
                date = datetime.strptime(flat[field], "%Y-%m-%d %H:%M:%S UTC")
                flat[field] = self._transform_inbound(date.strftime("%Y-%m-%dT%H:%M:%SZ"))
        return flat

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
        if additional_filter_presets is not None:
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
                records.append(self._record(record))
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
        return self._text_search(text, entity_types, project_ids, limit)

    def _text_search(
        self, text: str, entity_types: dict[str, Any], project_ids: list | None = None,
        limit: int | None = None, *, allowed_records: set[tuple[str, int]] | None = None,
    ) -> dict:
        """Reconstruct search matches, optionally restricting metadata reads to synthetic records."""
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
        if allowed_records is not None:
            records = [item for item in records if (item["type"], item["id"]) in allowed_records]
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

    def create(
        self, entity_type: str, data: dict, return_fields: list[str] | None = None,
    ) -> dict:
        """Create a record and translate the requested values into Shotgun form."""
        values = {key: value for key, value in data.items() if key not in ("image", "filmstrip_image")}
        fields = list(dict.fromkeys([*values, *(return_fields or [])]))
        schema = self._fields_for_type(entity_type)
        result = self._rest_json(
            "POST", f"/entity/{quote(_entity_path(entity_type), safe='')}",
            query=[("options[fields]", ",".join(fields))],
            json_body=self._transform_outbound(values),
        )
        record = self._created_record(result["data"], fields, schema)
        for field in ("image", "filmstrip_image"):
            if data.get(field):
                upload = self.upload_thumbnail if field == "image" else self.upload_filmstrip_thumbnail
                upload(entity_type, record["id"], data[field])
                image = self.find_one(entity_type, [["id", "is", record["id"]]], [field])
                if image is None:
                    raise Fault(f"Created {entity_type} {record['id']} could not be read after upload")
                record[field] = image[field]
        return record

    def update(
        self, entity_type: str, entity_id: int, data: dict,
        multi_entity_update_modes: dict | None = None,
    ) -> dict:
        """Update supplied fields and return their values in Shotgun form."""
        if type(entity_id) is not int:
            raise RestUntranslatable("REST paths cannot preserve the type of a non-integer entity ID")
        if multi_entity_update_modes:
            raise RestUntranslatable("REST update does not expose multi_entity_update_modes")
        values = data.copy()
        image_path = values.pop("image") if values.get("image") is not None else None
        filmstrip_path = values.pop("filmstrip_image", None)
        if values:
            result = self._rest_json(
                "PUT", f"/entity/{quote(_entity_path(entity_type), safe='')}/{entity_id}",
                query=[("options[fields]", ",".join(values))],
                json_body=self._transform_outbound(values),
            )
            if result["data"] == {}:
                raise RestUntranslatable(
                    "REST update succeeded but omitted the record, so its RPC result cannot be reconstructed"
                )
            record = self._record(result["data"])
        else:
            record = {"type": entity_type, "id": entity_id}
        for field, path in (("image", image_path), ("filmstrip_image", filmstrip_path)):
            if path:
                upload = self.upload_thumbnail if field == "image" else self.upload_filmstrip_thumbnail
                upload(entity_type, entity_id, path)
                image = self.find_one(entity_type, [["id", "is", entity_id]], [field])
                if image is None:
                    raise Fault(f"Updated {entity_type} {entity_id} could not be read after upload")
                record[field] = image[field]
        return record

    def delete(self, entity_type: str, entity_id: int) -> bool:
        """Retire a record, returning false when it was already retired."""
        if type(entity_id) is not int:
            raise RestUntranslatable("REST paths cannot preserve the type of a non-integer entity ID")
        try:
            self._rest_checked("DELETE", f"/entity/{quote(_entity_path(entity_type), safe='')}/{entity_id}")
        except Fault as fault:
            detail = getattr(fault, "rest_error", {})
            if (
                detail.get("status") == 404 and detail.get("code") == 103
                and detail.get("detail") == f"Entity of type [{entity_type}] with id={entity_id} does not exist."
            ):
                return False
            raise
        return True

    def revive(self, entity_type: str, entity_id: int) -> bool:
        """Restore a retired record and return whether its state changed."""
        if type(entity_id) is not int:
            raise RestUntranslatable("REST paths cannot preserve the type of a non-integer entity ID")
        result = self._rest_json(
            "POST", f"/entity/{quote(_entity_path(entity_type), safe='')}/{entity_id}",
            query=[("revive", "true")],
        )
        return result["meta"]["did_revive"]

    def batch(self, requests: list[dict]) -> list:
        """Apply one transactional REST batch and translate its positional results."""
        if not isinstance(requests, list):
            raise ShotgunError(f"batch() expects a list.  Instead was sent a {type(requests)}")
        if not requests:
            return []
        operations = []
        create_schemas: dict[str, dict] = {}
        for request in requests:
            _require_batch_keys("Batched request", ["request_type", "entity_type"], request)
            kind = request["request_type"]
            entity_type = request["entity_type"]
            operation: dict[str, Any] = {"request_type": kind, "entity": entity_type}
            if kind in ("create", "update"):
                required = ["data"] if kind == "create" else ["entity_id", "data"]
                _require_batch_keys(f"Batched {kind} request", required, request)
                data = request["data"]
                if request.get("multi_entity_update_modes"):
                    raise RestUntranslatable("REST batch does not expose multi_entity_update_modes")
                fields = list(dict.fromkeys([*data, *(request.get("return_fields") or [])]))
                operation["data"] = data
                operation["options"] = {"fields": fields}
                if kind == "create":
                    create_schemas[entity_type] = self._fields_for_type(entity_type)
                else:
                    operation["record_id"] = request["entity_id"]
            elif kind == "delete":
                _require_batch_keys("Batched delete request", ["entity_id"], request)
                operation["record_id"] = request["entity_id"]
            else:
                raise ShotgunError(f"Invalid request_type '{kind}' for batch")
            operations.append(operation)
        response = self._rest_json(
            "POST", "/entity/_batch", json_body=self._transform_outbound({"requests": operations}),
        )
        results = []
        for operation, item in zip(operations, response["data"], strict=True):
            if operation["request_type"] == "delete":
                results.append(item["did_delete"])
            elif operation["request_type"] == "create":
                results.append(self._created_record(
                    item["data"], operation["options"]["fields"], create_schemas[operation["entity"]],
                ))
            else:
                results.append(self._record(item["data"]))
        return results

    def schema_entity_read(self, project_entity: dict | None = None) -> dict:
        """Return the entity schema, optionally scoped to a project."""
        query = [("project_id", str(project_entity["id"]))] if project_entity else None
        result = self._rest_json("GET", "/schema", query=query)
        return self._transform_inbound(result["data"])

    def schema_field_read(
        self, entity_type: str, field_name: str | None = None,
        project_entity: dict | None = None,
    ) -> dict:
        """Return one or all field schemas for an entity and optional project."""
        path = f"/schema/{quote(_entity_path(entity_type), safe='')}/fields"
        if field_name:
            path += f"/{quote(field_name, safe='')}"
        query = [("project_id", str(project_entity["id"]))] if project_entity else None
        result = self._transform_inbound(self._rest_json("GET", path, query=query)["data"])
        return {field_name: result} if field_name else result

    def schema_read(self, project_entity: dict | None = None) -> dict:
        """Assemble fields from REST; some valid_types differ from RPC schema_read."""
        return {
            entity_type: self.schema_field_read(entity_type, project_entity=project_entity)
            for entity_type in self.schema_entity_read(project_entity)
        }

    def schema_field_create(
        self, entity_type: str, data_type: str, display_name: str,
        properties: dict | None = None,
    ) -> str:
        """Create a schema field and return its generated internal name."""
        entries = [{"property_name": "name", "value": display_name}]
        entries.extend(
            {"property_name": name, "value": value}
            for name, value in (properties or {}).items()
        )
        result = self._rest_json(
            "POST", f"/schema/{quote(_entity_path(entity_type), safe='')}/fields",
            json_body=self._transform_outbound({"data_type": data_type, "properties": entries}),
        )
        self._field_schemas.pop(entity_type, None)
        return unquote(urlsplit(result["links"]["self"]).path.rsplit("/", 1)[-1])

    def schema_field_update(
        self, entity_type: str, field_name: str, properties: dict,
        project_entity: dict | None = None,
    ) -> bool:
        """Update field properties, optionally for a specific project."""
        payload: dict[str, Any] = {
            "properties": [
                {"property_name": name, "value": value}
                for name, value in (properties or {}).items()
            ],
        }
        if project_entity:
            payload["project_id"] = project_entity["id"]
        self._rest_json(
            "PUT", f"/schema/{quote(_entity_path(entity_type), safe='')}/fields/{quote(field_name, safe='')}",
            json_body=self._transform_outbound(payload),
        )
        self._field_schemas.pop(entity_type, None)
        return True

    def schema_field_delete(self, entity_type: str, field_name: str) -> bool:
        """Retire a field and invalidate cached create-result metadata."""
        self._rest_checked(
            "DELETE", f"/schema/{quote(_entity_path(entity_type), safe='')}/fields/{quote(field_name, safe='')}",
        )
        self._field_schemas.pop(entity_type, None)
        return True

    def upload(
        self, entity_type: str, entity_id: int, path: str,
        field_name: str | None = None, display_name: str | None = None,
        tag_list: str | None = None, created_at: datetime | None = None,
    ) -> int:
        """Upload a file through REST and identify the resulting attachment or thumbnail."""
        file_path = Path(os.path.abspath(os.path.expanduser(path or "")))
        if not file_path.is_file():
            raise ShotgunError(f"Path must be a valid file, got '{file_path}'")
        content = file_path.read_bytes()
        if not content:
            raise ShotgunError(f"Path cannot be an empty file: '{file_path}'")
        if created_at is not None and not isinstance(created_at, datetime):
            raise ShotgunError(f"created_at must be a datetime.datetime instance, got '{type(created_at)}'")
        thumbnail_field = {
            "thumb_image": "image", "image": "image",
            "filmstrip_thumb_image": "filmstrip_image", "filmstrip_image": "filmstrip_image",
        }.get(field_name)
        reference = {"type": entity_type, "id": entity_id}
        if thumbnail_field:
            events = self.find(
                "EventLogEntry", [["entity", "is", reference]], ["id"],
                order=[{"field_name": "id", "direction": "desc"}], limit=1,
            )
            previous_event = events[0]["id"] if events else 0
        else:
            existing = self.find("Attachment", [["attachment_links", "is", reference]], ["id"])
            previous_attachments = {item["id"] for item in existing}
        endpoint = f"/entity/{quote(_entity_path(entity_type), safe='')}/{entity_id}"
        rest_field = thumbnail_field or field_name
        if rest_field:
            endpoint += f"/{quote(rest_field, safe='')}"
        endpoint += "/_upload"
        start = self._rest_json("GET", endpoint, query=[("filename", file_path.name)])
        info = start["data"].copy()
        if info["storage_service"] != "sg":
            raise RestUntranslatable("REST uploads to external storage are not supported")
        signed = urlsplit(start["links"]["upload"])
        signed_path = signed.path + ("?" + signed.query if signed.query else "")
        transferred = self._rest_json(
            "PUT", signed_path, body=content, headers={"Content-Type": "application/octet-stream"},
        )
        info.update(transferred["data"])
        upload_data: dict[str, Any] = {}
        if display_name is not None:
            upload_data["display_name"] = display_name
        if created_at is not None:
            upload_data["created_at"] = created_at.isoformat()
        if tag_list:
            tags = []
            seen = set()
            for name in (item.strip() for item in tag_list.split(",")):
                if not name or name.lower() in seen:
                    continue
                seen.add(name.lower())
                tag = self.find_one("Tag", [["name", "is", name]], ["name"])
                if tag is None:
                    tag = self.create("Tag", {"name": name})
                tags.append({"type": "Tag", "id": tag["id"]})
            upload_data["tags"] = tags
        self._rest_checked(
            "POST", endpoint, json_body={"upload_info": info, "upload_data": upload_data},
        )
        if thumbnail_field:
            events = self.find(
                "EventLogEntry", [["entity", "is", reference], ["id", "greater_than", previous_event]],
                ["meta"],
            )
            ids = [
                event["meta"]["new_value"] for event in events
                if isinstance(event.get("meta"), dict)
                and event["meta"].get("attribute_name") == thumbnail_field
                and isinstance(event["meta"].get("new_value"), int)
            ]
        else:
            attachments = self.find("Attachment", [["attachment_links", "is", reference]], ["id"])
            ids = [item["id"] for item in attachments if item["id"] not in previous_attachments]
        if len(ids) != 1:
            raise ShotgunError(f"Could not uniquely identify the completed upload ({len(ids)} candidates)")
        return ids[0]

    def upload_thumbnail(self, entity_type: str, entity_id: int, path: str, **kwargs: Any) -> int:
        """Upload a thumbnail and return the resulting thumbnail ID."""
        return self.upload(entity_type, entity_id, path, field_name="thumb_image", **kwargs)

    def upload_filmstrip_thumbnail(
        self, entity_type: str, entity_id: int, path: str, **kwargs: Any,
    ) -> int:
        """Upload a filmstrip and return the resulting thumbnail ID."""
        return self.upload(entity_type, entity_id, path, field_name="filmstrip_thumb_image", **kwargs)

    def download_attachment(
        self, attachment: dict | int | bool | None = False,
        file_path: str | None = None, attachment_id: int | None = None,
    ) -> str | bytes | None:
        """Download an Attachment through its REST original-file endpoint."""
        if attachment is False:
            if type(attachment_id) is not int:
                raise TypeError("Missing parameter 'attachment'")
            attachment = attachment_id
        if attachment is None:
            return None
        if isinstance(attachment, dict):
            if attachment.get("type") == "Attachment" and isinstance(attachment.get("id"), int):
                attachment = attachment["id"]
            else:
                path = urlsplit(attachment.get("url", "")).path
                match = re.fullmatch(r"/file_serve/attachment/(\d+)", path)
                if not match:
                    raise RestUntranslatable("Only Attachment file URLs can be downloaded through REST")
                attachment = int(match.group(1))
        if type(attachment) is not int:
            raise TypeError("Expected an Attachment dict, integer ID, or None")
        response = self._rest_checked(
            "GET", f"/entity/attachments/{attachment}/this_file", query=[("alt", "original")],
        )
        if file_path:
            Path(file_path).write_bytes(response.body)
            return file_path
        return response.body

    def follow(self, user: dict, entity: dict) -> dict:
        """Follow one entity for a HumanUser through the REST social endpoint."""
        if user.get("type") != "HumanUser":
            raise Fault("A HumanUser is required to follow an entity")
        self._rest_checked(
            "POST", f"/entity/human_users/{user['id']}/follow",
            json_body={"entities": [{"entity": entity["type"], "record_id": entity["id"]}]},
        )
        return {"followed": True, "user": user, "entity": entity}

    def unfollow(self, user: dict, entity: dict) -> dict:
        """Stop following one entity for a HumanUser."""
        if user.get("type") != "HumanUser":
            raise Fault("A HumanUser is required to unfollow an entity")
        self._rest_checked(
            "PUT", f"/entity/{quote(_entity_path(entity['type']), safe='')}/{entity['id']}/unfollow",
            json_body={"user_id": user["id"]},
        )
        return {"unfollowed": True, "user": user, "entity": entity}

    def followers(self, entity: dict) -> list[dict]:
        """Return followers with accessible user metadata; REST omits their UUIDs."""
        result = self._rest_json(
            "GET", f"/entity/{quote(_entity_path(entity['type']), safe='')}/{entity['id']}/followers",
        )
        items = result["data"]
        if not items:
            return []
        users = self.find(
            "HumanUser", [["id", "in", [item["id"] for item in items]]], ["sg_status_list"],
        )
        statuses = {user["id"]: user["sg_status_list"] for user in users}
        followers = []
        for item in items:
            if item["id"] not in statuses:
                raise Fault(f"Follower HumanUser {item['id']} could not be read")
            followers.append({
                "id": item["id"], "type": item["type"], "name": item["attributes"]["name"],
                "valid": "valid", "status": statuses[item["id"]],
            })
        return followers

    def following(
        self, user: dict, project: dict | None = None, entity_type: str | None = None,
    ) -> list[dict]:
        """Return entities followed by a user, optionally filtered by type and project."""
        if user.get("type") != "HumanUser":
            raise Fault("A HumanUser is required to query following")
        query = []
        if project:
            query.append(("project_id", str(project["id"])))
        if entity_type:
            query.append(("entity", entity_type))
        result = self._rest_json("GET", f"/entity/human_users/{user['id']}/following", query=query)
        return [{"type": item["type"], "id": item["id"]} for item in result["data"]]

    def activity_stream_read(
        self, entity_type: str, entity_id: int, entity_fields: dict | None = None,
        min_id: int | None = None, max_id: int | None = None, limit: int | None = None,
    ) -> dict:
        """Read an entity's activity stream and decode its datetimes."""
        query = _entity_fields_query(entity_fields)
        for name, value in (("min_id", min_id), ("max_id", max_id), ("limit", limit)):
            if value is not None:
                query.append((name, str(value)))
        result = self._rest_json(
            "GET", f"/entity/{quote(_entity_path(entity_type), safe='')}/{entity_id}/activity_stream",
            query=query,
        )
        return self._transform_inbound(result["data"])

    def note_thread_read(self, note_id: int, entity_fields: dict | None = None) -> list[dict]:
        """Read a Note conversation with optional fields for each entity type."""
        result = self._rest_json(
            "GET", f"/entity/notes/{note_id}/thread_contents", query=_entity_fields_query(entity_fields),
        )
        return self._transform_inbound(result["data"])

    def nav_expand(self, path: str, seed_entity_field: Any = None, entity_fields: Any = None) -> Any:
        """Expand a hierarchy path using the REST navigation endpoint."""
        payload = {"path": path}
        if seed_entity_field is not None:
            payload["seed_entity_field"] = seed_entity_field
        if entity_fields is not None:
            payload["entity_fields"] = entity_fields
        return self._transform_inbound(self._rest_json("POST", "/hierarchy/_expand", json_body=payload)["data"])

    def _nav_search(self, root_path: str, criteria: dict, seed_entity_field: Any) -> Any:
        """Search a hierarchy by a string or an entity reference."""
        payload = {"root_path": root_path, "search_criteria": criteria}
        if seed_entity_field is not None:
            payload["seed_entity_field"] = seed_entity_field
        return self._transform_inbound(self._rest_json("POST", "/hierarchy/_search", json_body=payload)["data"])

    def nav_search_string(self, root_path: str, search_string: str, seed_entity_field: Any = None) -> Any:
        """Search a hierarchy by its displayed text."""
        return self._nav_search(root_path, {"search_string": search_string}, seed_entity_field)

    def nav_search_entity(self, root_path: str, entity: dict, seed_entity_field: Any = None) -> Any:
        """Search a hierarchy for an entity reference."""
        return self._nav_search(root_path, {"entity": entity}, seed_entity_field)

    def work_schedule_read(
        self, start_date: str, end_date: str,
        project: dict | None = None, user: dict | None = None,
    ) -> dict:
        """Return date-keyed working-day rules from the REST calendar endpoint."""
        if not isinstance(start_date, str) or not isinstance(end_date, str):
            raise ShotgunError("The start_date and end_date arguments must be strings in YYYY-MM-DD format")
        query = [("start_date", start_date), ("end_date", end_date)]
        if project:
            query.append(("project_id", str(_schedule_owner_id(project, "Project"))))
        if user:
            query.append(("user_id", str(_schedule_owner_id(user, "HumanUser"))))
        result = self._rest_json("GET", "/schedule/work_day_rules", query=query)["data"]
        return {day["date"]: {key: value for key, value in day.items() if key != "date"} for day in result}

    def work_schedule_update(
        self, date: str, working: bool, description: str | None = None,
        project: dict | None = None, user: dict | None = None,
        recalculate_field: str | None = None,
    ) -> dict:
        """Update one scoped working-day rule and return its REST data."""
        if not isinstance(date, str):
            raise ShotgunError("The date argument must be string in YYYY-MM-DD format")
        payload: dict[str, Any] = {"date": date, "working": working}
        if description is not None:
            payload["description"] = description
        if project:
            payload["project_id"] = _schedule_owner_id(project, "Project")
        if user:
            payload["user_id"] = _schedule_owner_id(user, "HumanUser")
        if recalculate_field is not None:
            payload["recalculate_field"] = recalculate_field
        return self._rest_json("PUT", "/schedule/work_day_rules", json_body=payload)["data"]

    def preferences_read(self, prefs: list | None = None) -> dict:
        """Read all site preferences or the named subset."""
        query = [("prefs", ",".join(prefs))] if prefs else None
        return self._rest_json("GET", "/preferences", query=query)["data"]

    def update_project_last_accessed(self, project: dict, user: dict | None = None) -> None:
        """Update the project's last-accessed time for the requested or authenticated user."""
        if not user:
            login = self.config.user_login or self.config.sudo_as_login
            if login:
                user = self.find_one("HumanUser", [["login", "is", login]])
            else:
                encoded = self.access_token.split(".")[1]
                claims = json.loads(base64.urlsafe_b64decode(encoded + "=" * (-len(encoded) % 4)))
                if claims["user"]["type"] == "HumanUser":
                    user = claims["user"]
        body = {"user_id": user["id"]} if user else {}
        self._rest_checked("PUT", f"/entity/projects/{project['id']}/_update_last_accessed", json_body=body)

    def export_page(self, page_id: int, format: str, layout_name: str | None = None) -> str:
        """Export a Page and surface text-format export faults."""
        path = f"/exports/page/{page_id}"
        if layout_name is not None:
            path += f"/{quote(layout_name, safe='')}"
        path += f".{quote(format, safe='')}"
        response = self.raw("GET", path, headers={"Accept": "text/csv"})
        if response.status == 422:
            raise Fault(response.body.decode("utf-8"))
        if not 200 <= response.status < 300:
            self._raise_rest_error(response)
        return response.body.decode("utf-8")

    def user_subscriptions_read(self) -> list:
        """Read subscription assignments from REST's user-ID mapping."""
        result = self._rest_json("GET", "/subscription_seat/user_subscriptions")
        return [{"humanUserId": int(user_id), "subscription": value} for user_id, value in result.items()]

    def user_subscriptions_create(self, users: list[dict]) -> bool:
        """Assign subscriptions and report whether every assignment succeeded."""
        payload = {str(user["humanUserId"]): user["subscription"] for user in users}
        response = self._rest_checked("POST", "/subscription_seat/user_subscriptions", json_body=payload)
        result = response.json()
        return response.status == 200 and all(value is None for value in result.values())

    def share_thumbnail(
        self, entities: list[dict], thumbnail_path: str | None = None,
        source_entity: dict | None = None, filmstrip_thumbnail: bool = False,
        **kwargs: Any,
    ) -> int:
        """Reject thumbnail sharing, which has no equivalent REST operation."""
        raise RestUntranslatable("share_thumbnail has no REST translation")

    def get_session_token(self) -> str:
        """Reject RPC session-token creation, even when a session token was supplied."""
        raise RestUntranslatable("get_session_token has no REST translation")

    def authenticate_human_user(
        self, user_login: str, user_password: str, auth_token: str | None = None,
    ) -> dict | None:
        """Reject a credential check that cannot be represented by this REST client."""
        raise RestUntranslatable("authenticate_human_user has no REST translation")

    def info(self) -> dict:
        """Reject RPC-shaped info, which is not the REST info response."""
        raise RestUntranslatable("RPC-shaped info has no REST translation")

    def _call_rpc(self, *args: object, **kwargs: object) -> object:
        """Reject untranslated operations instead of silently issuing JSON-RPC."""
        raise RestUntranslatable("This operation has no REST translation")
