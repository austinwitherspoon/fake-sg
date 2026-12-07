# /// script
# requires-python = ">=3.10"
# dependencies = [
#     "python-dotenv>=1.2.4",
#     "shotgun-api3>=3.10.5",
# ]
# ///
"""Capture the fields a reference site gives an entity type when it is enabled.

Shotgun hides an entity type whose ``use_<plural>`` site preference is
``"no"``: the API omits it, and a type that was never enabled has no fields.
Enabling it through ``/preferences/update_prefs`` gives it its default fields
and reveals fields on other types that link to it (for example
``HumanUser.email_custom_threaded_entity01s`` or ``Shot.sg_scene``). Clones
cannot see any of this, so fake-sg bundles these defaults in
``src/shotgun_api/entity_defaults.json`` and applies them when a test enables
the type.

For each selected type this script enables it on the reference (unless it is
already enabled), records its official and JavaScript field metadata plus the
standard fields that appeared on other types, then restores the preference.
Custom types are stored once per category (custom, non-project, threaded)
with ``{entity_type}``, ``{display_name}``, ``{singular}``, and ``{plural}``
placeholders; built-in types are stored by name. Only standard
(non-``dynamic``) fields are kept, and descriptions, display column IDs, and
other site details are dropped. Existing built-in entries are kept unless
recaptured.

Enabling a type the reference never used creates its fields there for good,
so by default the script picks, for each custom category, a disabled type that
was enabled before when one exists. Pass ``--entity-type`` (repeatable) to
choose types, including built-ins such as ``Scene``.

Usage::

    uv run --script scripts/capture_entity_defaults.py --entity-type Scene
"""

from __future__ import annotations

import argparse
import json
import os
import re
import time
from pathlib import Path
from typing import Any
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from dotenv import load_dotenv
from shotgun_api3 import Shotgun

ROOT = Path(__file__).resolve().parent.parent
OUTPUT = ROOT / "src" / "shotgun_api" / "entity_defaults.json"
CATEGORIES = {
    "CustomEntity": "custom_entity",
    "CustomNonProjectEntity": "custom_non_project_entity",
    "CustomThreadedEntity": "custom_threaded_entity",
}
CUSTOM_TYPE = re.compile(r"^(CustomEntity|CustomNonProjectEntity|CustomThreadedEntity)\d+$")
# JavaScript entity keys that name the type; the clone already has them.
NAME_KEYS = re.compile(r"^(name|display_name|en_display_name)(_.*)?$")


class Reference:
    """A logged-in reference site with its session cookie for web pages."""

    def __init__(self, server: str, login: str, password: str) -> None:
        """Log in through the API and keep a session cookie for preference pages."""
        self.base = server.rstrip("/")
        self.sg = Shotgun(server, login=login, password=password)
        self.cookie = {"Cookie": f"_session_id={self.sg.get_session_token()}"}

    def web(self, path: str, data: dict[str, str] | None = None) -> Any:
        """GET or POST one web page and decode its JSON body when it has one."""
        request = Request(
            self.base + path,
            data=urlencode(data).encode() if data is not None else None,
            headers=self.cookie,
            method="POST" if data is not None else "GET",
        )
        with urlopen(request, timeout=600) as response:
            body = response.read().decode()
        try:
            return json.loads(body)
        except ValueError:
            return body

    def prefs(self) -> dict[str, Any]:
        """Return every site preference entry."""
        return self.web("/preferences/get_prefs")["prefs"]

    def javascript(self) -> dict[str, Any]:
        """Return the web app's JavaScript schema (entity types and fields)."""
        return self.web("/page/reload_schema")["schema"]

    def set_pref(self, name: str, value: str, entity_type: str) -> None:
        """Change one ``use_*`` preference and wait until the API agrees.

        Enabling some types starts a background job, so the API is polled
        until the type appears or disappears.
        """
        self.web("/preferences/update_prefs", {"pref_type": "site", name: value})
        for _ in range(120):
            visible = entity_type in self.sg.schema_entity_read()
            if visible == (value == "yes") and self.prefs()[name]["value"] == value:
                return
            time.sleep(1)
        raise RuntimeError(f"{name} did not become {value!r}")


def placeholders(entity: dict[str, Any], entity_type: str) -> list[tuple[str, str]]:
    """List a custom type's names, longest first, with their placeholders."""
    pairs = [
        (entity_type, "{entity_type}"),
        (entity["display_name"], "{display_name}"),
        (entity["name_pluralized_underscored"], "{plural}"),
        (entity["name_underscored"], "{singular}"),
    ]
    return sorted(pairs, key=lambda pair: -len(pair[0]))


def substitute(value: Any, pairs: list[tuple[str, str]]) -> Any:
    """Replace a custom type's names with placeholders throughout a JSON value."""
    if isinstance(value, dict):
        return {substitute(key, pairs): substitute(item, pairs) for key, item in value.items()}
    if isinstance(value, list):
        return [substitute(item, pairs) for item in value]
    if isinstance(value, str):
        for text, placeholder in pairs:
            value = value.replace(text, placeholder)
    return value


def clean_field(name: str, official: dict[str, Any] | None, javascript: dict[str, Any] | None,
                column_names: dict[int, str]) -> dict[str, Any]:
    """Drop site details from one field's metadata.

    Descriptions and display column IDs are site-specific. References to a
    display column ID (such as a formatting rule) become a
    ``{display_column_id:<field>}`` placeholder. ``image_source_entity`` lists
    every enabled type with images, so its types are filled in by fake-sg.
    """
    if official is not None:
        official = json.loads(json.dumps(official))
        official["description"]["value"] = ""
        official["custom_metadata"]["value"] = ""
        if name == "image_source_entity" and "valid_types" in official["properties"]:
            official["properties"]["valid_types"]["value"] = "{image_source_types}"
    if javascript is not None:
        javascript = {
            key: item for key, item in javascript.items() if key not in {"id", "description"}
        }

        def replace_ids(value: Any) -> Any:
            """Replace display column IDs inside nested JavaScript metadata."""
            if isinstance(value, dict):
                return {
                    key: (
                        f"{{display_column_id:{column_names[int(item)]}}}"
                        if key == "display_column_id" and str(item).isdigit()
                        and int(item) in column_names
                        else replace_ids(item)
                    )
                    for key, item in value.items()
                }
            if isinstance(value, list):
                return [replace_ids(item) for item in value]
            return value

        javascript = replace_ids(javascript)
    return {"name": name, "official": official, "javascript": javascript}


def capture(reference: Reference, entity_type: str) -> dict[str, Any]:
    """Enable one type if needed and record its default and revealed fields."""
    javascript = reference.javascript()
    entity = javascript["entity_types"][entity_type]
    pref = f"use_{entity['name_pluralized_underscored']}"
    prefs = reference.prefs()
    if pref not in prefs:
        raise RuntimeError(f"{entity_type} has no {pref} preference")
    original = prefs[pref]["value"]
    before_official = reference.sg.schema_read()
    if original != "yes":
        reference.set_pref(pref, "yes", entity_type)
    try:
        official = reference.sg.schema_read()
        after = reference.javascript()
    finally:
        if original != "yes":
            reference.set_pref(pref, original, entity_type)
    fields_official = official[entity_type]
    fields_javascript = after["entity_fields"].get(entity_type, {})
    column_names = {
        metadata["id"]: name
        for name, metadata in fields_javascript.items()
        if isinstance(metadata.get("id"), int)
    }
    order = list(fields_official) + [name for name in fields_javascript if name not in fields_official]
    fields = [
        clean_field(name, fields_official.get(name), fields_javascript.get(name), column_names)
        for name in order
        if (fields_javascript.get(name) or {}).get("field_type") != "dynamic"
    ]
    other_fields = []
    if original != "yes":
        for other, other_fields_official in official.items():
            if other == entity_type:
                continue
            for name, metadata in other_fields_official.items():
                javascript_metadata = after["entity_fields"].get(other, {}).get(name)
                if name in before_official.get(other, {}) or (
                    javascript_metadata or {}
                ).get("field_type") == "dynamic":
                    continue
                cleaned = clean_field(name, metadata, javascript_metadata, {})
                other_fields.append({"entity_type": other, **cleaned})
    else:
        print(f"Warning: {entity_type} was already enabled; fields on other types were not captured")
    entity_javascript = {
        key: item
        for key, item in after["entity_types"][entity_type].items()
        if not NAME_KEYS.match(key) and key != "fields_sorted_by_display_name"
    }
    return {
        "entity_javascript": entity_javascript,
        "fields": fields,
        "other_fields": other_fields,
        "names": entity,
    }


def default_types(reference: Reference) -> list[str]:
    """Pick one disabled custom type per category, preferring ones enabled before."""
    javascript = reference.javascript()
    prefs = reference.prefs()
    chosen = []
    for prefix in CATEGORIES:
        candidates = [
            name for name, entity in javascript["entity_types"].items()
            if re.fullmatch(rf"{prefix}\d+", name)
            and prefs.get(f"use_{entity['name_pluralized_underscored']}", {}).get("value") == "no"
        ]
        if not candidates:
            raise RuntimeError(f"No disabled {prefix} type is available")
        used = [name for name in candidates if javascript["entity_fields"].get(name)]
        chosen.append((used or candidates)[-1])
    return chosen


def main() -> None:
    """Capture the selected types and merge them into the bundled defaults file."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--env-file", type=Path, default=ROOT / ".env")
    parser.add_argument("--entity-type", action="append", default=[])
    parser.add_argument("--output", type=Path, default=OUTPUT)
    args = parser.parse_args()
    if args.env_file.exists():
        load_dotenv(args.env_file, override=False)
    reference = Reference(
        os.environ["SHOTGUN_SERVER"], os.environ["SHOTGUN_LOGIN"], os.environ["SHOTGUN_PASSWORD"],
    )
    types = list(args.entity_type)
    if not any(CUSTOM_TYPE.match(name) for name in types):
        types = default_types(reference) + types
    existing = json.loads(args.output.read_text()) if args.output.exists() else {}
    result: dict[str, Any] = {
        "categories": dict(existing.get("categories", {})),
        "builtin": dict(existing.get("builtin", {})),
    }
    for entity_type in types:
        print(f"Capturing {entity_type}")
        captured = capture(reference, entity_type)
        names = captured.pop("names")
        match = CUSTOM_TYPE.match(entity_type)
        if match:
            result["categories"][CATEGORIES[match.group(1)]] = substitute(
                captured, placeholders(names, entity_type)
            )
        else:
            result["builtin"][entity_type] = captured
    result["categories"] = dict(sorted(result["categories"].items()))
    result["builtin"] = dict(sorted(result["builtin"].items()))
    args.output.write_text(json.dumps(result, indent=1) + "\n")
    print(f"Wrote {args.output}")


if __name__ == "__main__":
    main()
