# TODO

Known differences from a real Shotgun server that fake-sg does not handle yet.
[COMPATIBILITY.md](COMPATIBILITY.md) describes what is supported.

## A new Project's Pages

Shotgun copies the Pages of the "Start From Scratch" template Project into each
new Project (57 on the reference server). fake-sg creates none, because the
bundled empty site has no template Project and clones skip Pages by default.

## `Version.tasks` is unverified

fake-sg reads `Version.tasks` as the Tasks whose `entity` is the Version,
because the field's `inverse_association` is `Task.entity`. Compare it with a
real site that has Tasks turned on for Versions.

## Features newer than the reference server

Webhooks, custom entity methods, permission group methods, and stored user
subscriptions follow Autodesk's documentation and issue reports. Capture their
results and fault text from a Shotgun 8.91 or hosted site.

## Localized names

`shotgun_api3` can ask for translated schema names (`sg.config.localized`).
fake-sg ignores the request and returns the stored names.

## Account lockout

Shotgun locks an account after repeated wrong passwords. fake-sg logs the
failures but never locks an account.

## A new HumanUser's logged old values

When a HumanUser is created, Shotgun logs some field changes as starting from
random placeholder values instead of empty ones. fake-sg logs them from empty
values. The placeholders differ on every create, so tests can't match them
exactly. Only the event log is affected: the created record's values match.
