# Shotgun Query Test Matrix

The reference pickle at `python_tests/test_data/shotgun_queries.pkl` stores query inputs,
replayable synthetic seed data, and results or faults captured from a real Shotgun server.
Tests replay the queries against fake-sg with that seed data to compare behavior.

Each supported field-type/operator pair is captured for both `find` and `find_one`.
This table is generated from the script's static filter definitions; it does not depend on
the server, its schema, or capture timestamps.

| Field type | Supported filter operators |
| --- | --- |
| `addressing` | `is`, `is_not`, `contains`, `not_contains`, `in`, `type_is`, `type_is_not`, `name_contains`, `name_not_contains`, `name_starts_with`, `name_ends_with` |
| `checkbox` | `is`, `is_not` |
| `color` | None |
| `currency` | `is`, `is_not`, `greater_than`, `less_than`, `between`, `in`, `not_in`, `not_between` |
| `date` | `is`, `is_not`, `greater_than`, `less_than`, `in_last`, `not_in_last`, `in_next`, `not_in_next`, `in_calendar_day`, `in_calendar_week`, `in_calendar_month`, `in_calendar_year`, `between`, `in`, `not_in` |
| `date_time` | `is`, `is_not`, `greater_than`, `less_than`, `in_last`, `not_in_last`, `in_next`, `not_in_next`, `in_calendar_day`, `in_calendar_week`, `in_calendar_month`, `in_calendar_year`, `between`, `in`, `not_in` |
| `duration` | `is`, `is_not`, `greater_than`, `less_than`, `between`, `in`, `not_in` |
| `entity` | `is`, `is_not`, `type_is`, `type_is_not`, `name_contains`, `name_not_contains`, `in`, `not_in`, `name_is` |
| `float` | `is`, `is_not`, `greater_than`, `less_than`, `between`, `in`, `not_in` |
| `footage` | None |
| `image` | `is`, `is_not` |
| `list` | `is`, `is_not`, `in`, `not_in` |
| `multi_entity` | `is`, `is_not`, `type_is`, `type_is_not`, `name_contains`, `name_not_contains`, `in`, `not_in` |
| `number` | `is`, `is_not`, `greater_than`, `less_than`, `between`, `in`, `not_in`, `not_between` |
| `password` | None |
| `percent` | `is`, `is_not`, `greater_than`, `less_than`, `between`, `in`, `not_in` |
| `serializable` | None |
| `status_list` | `is`, `is_not`, `in`, `not_in` |
| `summary` | None |
| `system_task_type` | None |
| `tag_list` | `is`, `is_not`, `type_is`, `type_is_not`, `name_contains`, `name_not_contains`, `in`, `not_in`, `name_is` |
| `text` | `is`, `is_not`, `contains`, `not_contains`, `starts_with`, `ends_with`, `in`, `not_in` |
| `timecode` | `is`, `is_not`, `greater_than`, `less_than`, `between`, `in`, `not_in` |
| `url` | None |

Additional queries cover filter combinations, sorting, pagination, retired and archived
records, dotted and reverse fields, Connection relationships, and invalid requests.
