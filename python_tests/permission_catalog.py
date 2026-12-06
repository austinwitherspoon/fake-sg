"""Read and write fake-sg's stored permission catalogs directly in SQLite.

Tests use these helpers to give synthetic callers roles without cloning a real
site. They mirror the storage in ``src/permissions.rs``: roles, rule types, and
rules have their own tables, and the rest of each ``/permissions/data``
response is kept in ``_fake_sg_permission_data``. Keep the two in step.
"""

import json
import sqlite3

TABLES = """
    CREATE TABLE IF NOT EXISTS _fake_sg_permission_data (
        entity_type TEXT PRIMARY KEY, payload TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS _fake_sg_permission_rule_types (
        rule_type TEXT PRIMARY KEY, rule_type_name TEXT,
        parameter_names TEXT NOT NULL, payload TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS _fake_sg_permission_roles (
        set_id INTEGER PRIMARY KEY, entity_type TEXT NOT NULL,
        is_default INTEGER NOT NULL, code TEXT NOT NULL, display_name TEXT,
        description TEXT, parent_set_id INTEGER, payload TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS _fake_sg_permission_rules (
        id INTEGER NOT NULL, set_id INTEGER NOT NULL, rule_type TEXT NOT NULL,
        allow INTEGER, parameter_1 TEXT, parameter_2 TEXT, parameter_3 TEXT,
        parameter_4 TEXT, retrieve_value TEXT, payload TEXT NOT NULL,
        PRIMARY KEY (set_id, id)
    );
"""
ROLE_KEYS = {"set_id", "code", "display_name", "description", "parent_set_id", "rule_groups"}
RULE_KEYS = ["parameter_1", "parameter_2", "parameter_3", "parameter_4", "retrieve_value"]


def write_permission_catalog(database: sqlite3.Connection, kind: str, payload: dict) -> None:
    """Replace one role type's stored roles and rules with a complete catalog.

    ``payload`` has the ``/permissions/data/{kind}`` shape. Roles need unique
    ``set_id`` values and rules unique ``id`` values across both role types.
    """
    database.executescript(TABLES)
    database.execute(
        "DELETE FROM _fake_sg_permission_rules WHERE set_id IN "
        "(SELECT set_id FROM _fake_sg_permission_roles WHERE entity_type = ?)", (kind,),
    )
    database.execute("DELETE FROM _fake_sg_permission_roles WHERE entity_type = ?", (kind,))
    roles = [(False, role) for role in payload["permission_rule_sets"].values()]
    roles += [(True, role) for role in payload["reset_to_default"]]
    for is_default, role in roles:
        database.execute(
            "INSERT INTO _fake_sg_permission_roles VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (role["set_id"], kind, is_default, role.get("code") or role["display_name"].lower(),
             role.get("display_name"), role.get("description"), role.get("parent_set_id"),
             json.dumps({key: value for key, value in role.items() if key not in ROLE_KEYS})),
        )
        for group in role["rule_groups"]:
            database.execute(
                "INSERT OR IGNORE INTO _fake_sg_permission_rule_types VALUES (?, ?, ?, '{}')",
                (group["rule_type"], group.get("rule_type_name"), json.dumps(group.get("parameter_names"))),
            )
            for rule in group["rules"]:
                extra = {
                    key: value for key, value in rule.items()
                    if key not in {"id", "allow", *RULE_KEYS}
                }
                database.execute(
                    "INSERT INTO _fake_sg_permission_rules VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    (rule["id"], role["set_id"], group["rule_type"], rule.get("allow"),
                     *(rule.get(key) for key in RULE_KEYS), json.dumps(extra)),
                )
    rest = {
        key: value for key, value in payload.items()
        if key not in {"permission_rule_sets", "reset_to_default"}
    }
    database.execute(
        "INSERT OR REPLACE INTO _fake_sg_permission_data VALUES (?, ?)", (kind, json.dumps(rest)),
    )


def read_permission_catalog(database: sqlite3.Connection, kind: str) -> dict:
    """Load one role type's stored catalog in the shape ``write_permission_catalog`` takes.

    Rule groups keep every stored rule; groups for rule types a role has no
    rules for are left out, as the source server leaves them out.
    """
    payload = {"permission_rule_sets": {}, "reset_to_default": []}
    roles = database.execute(
        "SELECT set_id, is_default, code, display_name, description, parent_set_id, payload "
        "FROM _fake_sg_permission_roles WHERE entity_type = ? ORDER BY code", (kind,),
    ).fetchall()
    for set_id, is_default, code, name, description, parent, extra in roles:
        groups = {}
        for row in database.execute(
            "SELECT rule_type, id, allow, parameter_1, parameter_2, parameter_3, parameter_4, "
            "retrieve_value, payload FROM _fake_sg_permission_rules WHERE set_id = ? "
            "ORDER BY rule_type, id",
            (set_id,),
        ):
            rule = {"id": row[1], "allow": None if row[2] is None else bool(row[2])}
            rule.update(zip(RULE_KEYS, row[3:8]))
            rule.update(json.loads(row[8]))
            groups.setdefault(row[0], []).append(rule)
        role = {
            "set_id": set_id, "code": code, "display_name": name, "description": description,
            "parent_set_id": parent,
            "rule_groups": [{"rule_type": kind, "rules": rules} for kind, rules in groups.items()],
            **json.loads(extra),
        }
        if is_default:
            payload["reset_to_default"].append(role)
        else:
            payload["permission_rule_sets"][code] = role
    row = database.execute(
        "SELECT payload FROM _fake_sg_permission_data WHERE entity_type = ?", (kind,),
    ).fetchone()
    payload.update(json.loads(row[0]) if row else {})
    return payload


def set_read_rules(path, kind, group_type, rules):
    """Replace synthetic rules in SQLite so subsequent reads see the role change.

    Edits the rule group ``group_type`` of the ``synthetic`` role that the
    ``permission_clients`` fixture gives callers of type ``kind``, adding the
    group when it is missing.
    """
    with sqlite3.connect(path) as database:
        payload = read_permission_catalog(database, kind)
        groups = payload["permission_rule_sets"]["synthetic"]["rule_groups"]
        group = next((group for group in groups if group["rule_type"] == group_type), None)
        if group is None:
            group = {"rule_type": group_type}
            groups.append(group)
        group["rules"] = rules
        write_permission_catalog(database, kind, payload)
