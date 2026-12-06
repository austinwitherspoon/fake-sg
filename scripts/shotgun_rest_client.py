"""Provide a Shotgun-compatible client for capturing REST API behavior."""

from __future__ import annotations

import json
import ssl
from dataclasses import dataclass
from email.message import Message
from typing import Any
from urllib.error import HTTPError
from urllib.parse import urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, HTTPSHandler, Request, build_opener, urlopen

from shotgun_api3.shotgun import AuthenticationFault, Fault, Shotgun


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

    def _call_rpc(self, *args: object, **kwargs: object) -> object:
        """Reject untranslated operations instead of silently issuing JSON-RPC."""
        raise RestUntranslatable("This operation has no REST translation")
