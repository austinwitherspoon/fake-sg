"""Check which linked Notes the ``open_notes`` filters count.

``is`` and ``is_not`` None count open Notes, while the type relations count every
linked Note, as recorded on a real site.
"""

from vanilla_site import admin_site, link


def test_type_relations_count_closed_notes():
    """Treat a Shot with only a closed Note as having Notes for the type relations."""
    with admin_site() as site:
        client, project = site.client, site.project
        for code, status in (("open", "opn"), ("closed", "clsd"), ("none", None)):
            shot = link(client.create("Shot", {"code": code, "project": project}))
            client.create("Task", {"content": code, "project": project, "entity": shot})
            if status:
                client.create("Note", {
                    "subject": code, "project": project, "note_links": [shot], "sg_status_list": status,
                })
        for relation, value, expected in (
            ("is", None, ["closed", "none"]), ("is_not", None, ["open"]),
            ("type_is", None, ["none"]), ("type_is_not", None, ["closed", "open"]),
            ("type_is", "", ["none"]), ("type_is_not", "", ["closed", "open"]),
        ):
            shots = client.find("Shot", [["open_notes", relation, value]], ["code"])
            assert sorted(shot["code"] for shot in shots) == expected, (relation, value)
            tasks = client.find("Task", [["entity.Shot.open_notes", relation, value]], ["content"])
            assert sorted(task["content"] for task in tasks) == expected, (relation, value)
