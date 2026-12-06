"""Export a small, standard-field schema subset from a cloned site for test fixtures.

Cloned databases can contain sensitive site data, so they are never committed.
This script copies only schema metadata for the named entity types, skips
custom (dynamic) fields, and removes free-form descriptions and site metadata.
Connection entities used by the exported multi-entity fields are included so
the fixture can store links. The result is a JSON file that tests turn back
into an empty SQLite schema database.

Usage::

    python scripts/export_test_schema.py db.sqlite python_tests/test_data/standard_schema.json \
        Project Shot Asset Task Note Reply Group HumanUser Tag Version Playlist Attachment \
        Booking TimeLog SavedFilter PublishedFileType TaskDependency Sequence WorkDayRule Status Icon RvLicense \
        ApiUser Page PageSetting PageHit EventLogEntry
"""

from __future__ import annotations

import argparse
import json
import sqlite3
from pathlib import Path
from typing import Any

DROPPED_KEYS = {"description", "custom_metadata", "editor_properties", "id"}


def clean(metadata: str | None) -> Any:
    """Parse one metadata column and drop free-form or site-specific keys."""
    if metadata is None:
        return None
    value = json.loads(metadata)
    if isinstance(value, dict):
        return {key: item for key, item in value.items() if key not in DROPPED_KEYS}
    return value


def is_custom(javascript: Any) -> bool:
    """Treat site-defined (dynamic) fields as custom fields to leave out."""
    return isinstance(javascript, dict) and javascript.get("field_type") == "dynamic"


def connection_types(rows: list[dict[str, Any]]) -> set[str]:
    """Find Connection entities that store the exported multi-entity fields."""
    names = set()
    for row in rows:
        inferred = row["inferred_schema"] or {}
        javascript = row["javascript_schema"] or {}
        for metadata in (inferred, javascript):
            if isinstance(metadata, dict) and metadata.get("through_join_entity_type"):
                names.add(metadata["through_join_entity_type"])
        if isinstance(inferred, dict) and isinstance(inferred.get("reverse_of"), dict):
            names.add(inferred["reverse_of"]["entity_type_name"])
    return names


def export(source: Path, entity_types: list[str]) -> dict[str, Any]:
    """Read the requested entity types and their Connection entities from a clone."""
    database = sqlite3.connect(f"file:{source}?mode=ro", uri=True)
    database.row_factory = sqlite3.Row
    exported: dict[str, Any] = {}
    pending = list(entity_types)
    while pending:
        name = pending.pop(0)
        if name in exported:
            continue
        entity = database.execute("SELECT * FROM _fake_sg_entities WHERE name = ?", (name,)).fetchone()
        if entity is None:
            raise ValueError(f"Entity type {name!r} is not in the source schema")
        rows = []
        for row in database.execute(
            "SELECT * FROM _fake_sg_display_columns WHERE entity_type = ? ORDER BY name", (name,),
        ):
            javascript = clean(row["javascript_schema"])
            if is_custom(javascript):
                continue
            rows.append({
                "name": row["name"], "data_type": row["data_type"],
                "value_column": row["value_column"], "entity_type_column": row["entity_type_column"],
                "entity_id_column": row["entity_id_column"],
                "official_schema": clean(row["official_schema"]), "javascript_schema": javascript,
                "inferred_schema": clean(row["inferred_schema"]),
            })
        exported[name] = {
            "official_schema": clean(entity["official_schema"]),
            "javascript_schema": clean(entity["javascript_schema"]),
            "inferred_schema": clean(entity["inferred_schema"]),
            "fields": rows,
        }
        for connection in sorted(connection_types(rows)):
            if connection not in exported and database.execute(
                "SELECT 1 FROM _fake_sg_entities WHERE name = ?", (connection,),
            ).fetchone():
                pending.append(connection)
    return exported


def main() -> None:
    """Write the filtered schema subset for the requested entity types."""
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("source", type=Path, help="Cloned schema database to read")
    parser.add_argument("output", type=Path, help="JSON file to write")
    parser.add_argument("entity_types", nargs="+", help="Entity types to export")
    args = parser.parse_args()
    schema = export(args.source, args.entity_types)
    # One compact entity per line keeps the fixture small and its diffs readable.
    lines = [
        f"{json.dumps(name)}: {json.dumps(schema[name], sort_keys=True, separators=(',', ':'))}"
        for name in sorted(schema)
    ]
    args.output.write_text("{\n" + ",\n".join(lines) + "\n}\n", encoding="utf-8")
    print(f"Exported {len(schema)} entity types to {args.output}")


if __name__ == "__main__":
    main()
