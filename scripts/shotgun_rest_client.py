"""Provide a Shotgun-compatible client for capturing REST API behavior."""

from __future__ import annotations

import json
import ssl
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from shotgun_api3.shotgun import AuthenticationFault, Fault, Shotgun


class RestUntranslatable(Fault):
    """Report a Shotgun operation that has no REST translation."""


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

    def _call_rpc(self, *args: object, **kwargs: object) -> object:
        """Reject untranslated operations instead of silently issuing JSON-RPC."""
        raise RestUntranslatable("This operation has no REST translation")
