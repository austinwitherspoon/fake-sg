//! The empty site a server starts with when no database is provided.
//!
//! `vanilla.db` is compiled into the CLI and the Python extension. It holds a
//! standard Shotgun schema with no records except statuses, the default
//! permission roles and site preferences, and the `fake-sg` script (ApiUser)
//! whose key is `secret`. Servers load it into an in-memory copy, so the
//! bundled bytes are never written to and every server starts from the same
//! empty state.

use rusqlite::{Connection, MAIN_DB};

use crate::{database::Database, schema::Schema};

/// Message shown when a server falls back to the bundled empty site.
pub const MESSAGE: &str = "No database provided, using an empty default server.";

/// SQLite file bytes of the bundled empty site.
static VANILLA_DATABASE: &[u8] = include_bytes!("vanilla.db");

/// Load the bundled empty site into a writable in-memory database.
///
/// Returns its schema and a database handle for [`crate::app`]. Errors mean the
/// bundled file is unreadable, which is a build problem rather than a user one.
pub fn load() -> crate::schema::Result<(Schema, Database)> {
    let mut connection = Connection::open_in_memory()?;
    connection.deserialize_read_exact(MAIN_DB, VANILLA_DATABASE, VANILLA_DATABASE.len(), false)?;
    let schema = Schema::load_connection(&mut connection)?;
    Ok((schema, Database::from_memory(&connection)?))
}

#[cfg(test)]
mod tests {
    //! Check that the bundled empty site loads and stays empty.

    use super::*;

    /// The bundled site loads with its schema and only the `fake-sg` script.
    #[test]
    fn loads_bundled_site() {
        let (schema, database) = load().unwrap();
        assert!(schema.entities.contains_key("Shot"));
        let connection = database.open_read_only().unwrap();
        let script: String = connection
            .query_row("SELECT firstname FROM ApiUser", [], |row| row.get(0))
            .unwrap();
        assert_eq!(script, "fake-sg");
        let users: i64 = connection
            .query_row("SELECT count(*) FROM HumanUser", [], |row| row.get(0))
            .unwrap();
        assert_eq!(users, 0);
    }

    /// The bundled site stores whether anyone could edit each field, as clones do.
    #[test]
    fn stores_caller_independent_editability() {
        let (schema, _) = load().unwrap();
        let mut checked = 0;
        for (entity_name, entity) in &schema.entities {
            for (name, field) in &entity.fields {
                let Some(stored) = field
                    .official_schema()
                    .and_then(|official| official.pointer("/editable/value"))
                    .and_then(serde_json::Value::as_bool)
                else {
                    continue;
                };
                let expected = crate::schema::inherently_editable(
                    entity_name,
                    name,
                    field.data_type.as_str(),
                    field.javascript_schema(),
                    Some(stored),
                );
                assert_eq!(stored, expected, "{entity_name}.{name}");
                checked += 1;
            }
        }
        assert!(checked > 1000);
        let event_description = schema.entities["EventLogEntry"].fields["description"]
            .official_schema()
            .unwrap();
        assert_eq!(event_description["editable"]["value"], true);
    }

    /// The bundled site stores only preferences a clone would keep.
    #[test]
    fn stores_only_cloned_preferences() {
        let (_, database) = load().unwrap();
        let preferences =
            crate::preferences::SitePreferences::load(&database.open_read_only().unwrap()).unwrap();
        assert!(preferences.prefs.contains_key("use_shots"));
        for key in preferences
            .prefs
            .keys()
            .chain(&preferences.sorted_keys)
            .chain(&preferences.ld_prefs)
        {
            assert!(
                crate::preferences::is_cloned_preference(key),
                "{key} is not in the clone allowlist"
            );
        }
    }

    /// Writes go to the in-memory copy, so each load starts empty again.
    #[test]
    fn each_load_is_a_fresh_copy() {
        let (_, first) = load().unwrap();
        first
            .open_read_write()
            .unwrap()
            .execute("DELETE FROM ApiUser", [])
            .unwrap();
        let (_, second) = load().unwrap();
        let scripts: i64 = second
            .open_read_only()
            .unwrap()
            .query_row("SELECT count(*) FROM ApiUser", [], |row| row.get(0))
            .unwrap();
        assert_eq!(scripts, 1);
    }
}
