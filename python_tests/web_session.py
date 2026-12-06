"""Open fake-sg web pages with a ``_session_id`` cookie, as the web app does.

Web endpoints such as ``/page/set_permissions`` and ``/preferences/get_prefs``
identify the caller by the session cookie that ``get_session_token`` issues
and redirect requests without one to the login page, like a real site.
``NoRedirect`` lets tests inspect those redirects instead of following them.
"""

from urllib.request import HTTPRedirectHandler, Request, urlopen

from shotgun_api3 import Shotgun


def web_open(request: Request | str, client: Shotgun, **kwargs):
    """Open a web page as the client's caller and return the response.

    ``request`` is a URL or ``Request``. The client's session token (fetched
    once and cached by ``shotgun_api3``) is sent as the ``_session_id`` cookie.
    Extra keyword arguments go to ``urlopen``.
    """
    if isinstance(request, str):
        request = Request(request)
    request.add_header("Cookie", f"_session_id={client.get_session_token()}")
    return urlopen(request, **kwargs)


class NoRedirect(HTTPRedirectHandler):
    """Report redirects as errors so tests can inspect them."""

    def redirect_request(self, *args, **kwargs):
        """Refuse to follow the redirect."""
        return None
