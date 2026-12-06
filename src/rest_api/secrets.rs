//! Persist server-generated REST signing secrets in the site's database.

use std::{error::Error, io, time::Duration};

use rusqlite::OptionalExtension;

use crate::{credentials, database::Database};

/// Read an existing key without creating the table for an unauthenticated request.
pub(super) fn existing(
    database: &Database,
    name: &str,
) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
    let connection = database.open_read_only()?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let table_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_secrets')",
        [],
        |row| row.get(0),
    )?;
    if !table_exists {
        return Ok(None);
    }
    let value: Option<Vec<u8>> = connection
        .query_row(
            "SELECT value FROM _fake_sg_secrets WHERE name = ?1",
            [name],
            |row| row.get(0),
        )
        .optional()?;
    if value.as_ref().is_some_and(|value| value.len() != 32) {
        return Err(
            io::Error::new(io::ErrorKind::InvalidData, "Invalid REST signing secret").into(),
        );
    }
    Ok(value)
}

/// Load or atomically create a 32-byte signing secret shared by database users.
pub(super) fn secret(
    database: &Database,
    name: &str,
) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let connection = database.open_read_write()?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_secrets (name TEXT PRIMARY KEY, value BLOB NOT NULL)",
    )?;
    let random = credentials::random_bytes::<32>()?;
    connection.execute(
        "INSERT OR IGNORE INTO _fake_sg_secrets (name, value) VALUES (?1, ?2)",
        (name, random.as_slice()),
    )?;
    let value: Vec<u8> = connection.query_row(
        "SELECT value FROM _fake_sg_secrets WHERE name = ?1",
        [name],
        |row| row.get(0),
    )?;
    if value.len() != 32 {
        return Err(
            io::Error::new(io::ErrorKind::InvalidData, "Invalid REST signing secret").into(),
        );
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    //! Check persistent and ephemeral database secret behavior.

    use super::*;

    /// Keep a key stable across handles and copy it into in-memory servers.
    #[test]
    fn secrets_are_shared_and_copied_to_memory() {
        let file = tempfile::NamedTempFile::new().unwrap();
        rusqlite::Connection::open(file.path()).unwrap();
        let database = Database::file(file.path().to_owned());
        let first = secret(&database, "jwt").unwrap();
        assert_eq!(
            first,
            secret(&Database::file(file.path().to_owned()), "jwt").unwrap()
        );
        assert_ne!(first, secret(&database, "upload").unwrap());
        let memory = Database::in_memory(file.path()).unwrap();
        assert_eq!(first, secret(&memory, "jwt").unwrap());
        let ephemeral = secret(&memory, "ephemeral").unwrap();
        assert_ne!(ephemeral, secret(&database, "ephemeral").unwrap());
    }

    /// Simultaneous initial requests must all receive the same persisted key.
    #[test]
    fn concurrent_creation_returns_one_key() {
        let file = tempfile::NamedTempFile::new().unwrap();
        rusqlite::Connection::open(file.path()).unwrap();
        let database = Database::file(file.path().to_owned());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let database = database.clone();
                std::thread::spawn(move || secret(&database, "jwt").unwrap())
            })
            .collect();
        let keys: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert!(keys.iter().all(|key| key == &keys[0]));
    }
}
