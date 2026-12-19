# TODO

Known differences from a real Shotgun server that fake-sg does not handle yet.
[COMPATIBILITY.md](COMPATIBILITY.md) describes what is supported.

## `Version.tasks` has no link routing

Reading `Version.tasks` faults with `No connection routing for Version.tasks`,
even on the bundled empty site (`src/vanilla.db`) with no records. Its catalog
row has no `inferred_schema`, so fake-sg cannot tell which Connection table
holds the links. It is the only multi-entity field on the bundled site that
cannot be read.

Cloning a fake-sg server with `all_data=True`, or with `Version` among
`entity_types`, fails for the same reason, because cloning reads every
multi-entity field. Cloning other record types works.

To fix it: find how the reference server stores these links (the reverse field
appears to be `Task.sg_versions`), record their routing in the bundled site,
and check that clones of a real site record it too.

## A new Project's `layout_project`

Shotgun links a new Project's `layout_project` to the site's "Start From
Scratch" template Project and logs that change when the Project is created.
fake-sg leaves the field empty, because the bundled empty site has no template
Project. Matching it would need that Project on the bundled site, or a rule
for picking one on cloned sites.

## A new HumanUser's logged old values

When a HumanUser is created, Shotgun logs some field changes as starting from
random placeholder values instead of empty ones. fake-sg logs them from empty
values. The placeholders differ on every create, so tests can't match them
exactly. Only the event log is affected: the created record's values match.
