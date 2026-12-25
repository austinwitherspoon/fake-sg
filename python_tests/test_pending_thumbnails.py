"""Check REST downloads of a Version's image while its media waits for a thumbnail.

The source serves its placeholder PNG, labelled as a JPEG, as recorded on a real site.
"""

import json
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from vanilla_site import PASSWORD, PNG, admin_site, write_png


def test_pending_thumbnail_download(tmp_path):
    """Serve the placeholder as the thumbnail and nothing as the original."""
    with admin_site() as site:
        client = site.client
        grant = {"grant_type": "password", "username": client.config.user_login, "password": PASSWORD}
        with urlopen(Request(f"{site.server.url}/api/v1.1/auth/access_token", urlencode(grant).encode())) as answer:
            token = json.load(answer)["access_token"]
        version = client.create("Version", {"code": "v", "project": site.project})
        picture = write_png(tmp_path)

        def download(alt, method="GET"):
            """Return the status, content type, file name, and body of an image download."""
            request = Request(
                f"{site.server.url}/api/v1.1/entity/versions/{version['id']}/image?alt={alt}",
                headers={"Authorization": f"Bearer {token}", "Accept": "application/json"}, method=method,
            )
            try:
                response = urlopen(request)
            except HTTPError as error:
                response = error
            with response:
                headers = response.headers
                return response.status, headers["Content-Type"], headers["Content-Disposition"], response.read()

        client.upload_thumbnail("Version", version["id"], picture)
        assert download("thumbnail")[:2] == (200, "image/jpeg")
        client.upload("Version", version["id"], picture, "sg_uploaded_movie")
        pending = (200, "image/jpeg", 'inline; filename="thumbnail_pending.png"')
        status = download("thumbnail")
        assert status[:3] == pending and status[3].startswith(PNG[:8])
        assert download("thumbnail", "HEAD") == (*pending, b"")
        assert download("original") == (404, "application/json; charset=utf-8", None, b"File not found")
