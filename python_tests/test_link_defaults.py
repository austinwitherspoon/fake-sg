"""Check links the server works out itself: reverse Tasks and a Project's layout.

Both follow the field metadata and records of a real site.
"""

import fake_sg

from vanilla_site import admin_site, events_after, latest_event, link


def test_version_tasks_reads_the_reverse_of_task_entity(tmp_path):
    """Read, filter, and clone ``Version.tasks``, which lists Tasks on the Version."""
    with admin_site() as site:
        client = site.client
        version = client.create("Version", {"code": "v1", "project": site.project})
        assert client.find_one("Version", [], ["tasks"])["tasks"] == []
        with site.server.db() as database:
            task = client.create("Task", {"content": "t", "project": site.project})
            database.execute(
                'UPDATE "Task" SET entity__type = \'Version\', entity__id = ? WHERE id = ?', (version["id"], task["id"]),
            )
        found = client.find_one("Version", [["tasks", "is", link(task)]], ["tasks"])
        assert found["tasks"] == [{**link(task), "name": "t"}]
        copy = tmp_path / "clone.sqlite"
        fake_sg.clone_schema(
            site.server.url, str(copy), login=client.config.user_login, password="x",
            entity_types=["Version", "Task", "Project"],
        )
    with fake_sg.start_server(str(copy)) as server:
        assert server.sg().find_one("Version", [], ["tasks"])["tasks"] == [{**link(task), "name": "t"}]


def test_new_projects_link_the_template_project():
    """Set and log ``layout_project`` on sites that have the "Start From Scratch" Project."""
    with admin_site() as site:
        client = site.client
        assert client.find_one("Project", [], ["layout_project"])["layout_project"] is None
        template = client.create("Project", {"name": "Start From Scratch"})
        with site.server.db() as database:
            database.execute('UPDATE "Project" SET is_template_project = 1 WHERE id = ?', (template["id"],))
        start = latest_event(client)
        project = client.create("Project", {"name": "p", "sg_description": "d"}, ["layout_project"])
        assert project["layout_project"] == {**link(template), "name": "Start From Scratch"}
        events = events_after(client, start)
        assert [event["attribute_name"] for event in events] == [None, "name", "layout_project", "sg_description"]
        assert events[2]["meta"]["old_value"] is None
        assert events[2]["meta"]["new_value"]["id"] == template["id"]
