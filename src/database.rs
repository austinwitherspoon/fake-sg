//! SQLite database handle supporting on-disk files and ephemeral in-memory copies.
//!
//! Servers normally open connections directly against the on-disk SQLite file so
//! mutations persist. When started with `--in-memory` (or `in_memory=True` in
//! Python), the server loads the on-disk database into an isolated in-memory
//! SQLite connection once at startup and serves every request from that copy
//! without writing to the source file.

use std::{
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, backup::Backup};

/// Pages copied per step when cloning a SQLite database into memory.
const BACKUP_PAGES_PER_STEP: i32 = 100;

/// Handle to the SQLite database backing a running `fake-sg` server.
#[derive(Clone, Debug)]
pub struct Database {
    inner: DatabaseInner,
}

/// Backing storage for a [`Database`] handle.
#[derive(Clone, Debug)]
enum DatabaseInner {
    /// On-disk SQLite file opened per request.
    File(PathBuf),
    /// Ephemeral in-memory SQLite copy shared behind a mutex.
    InMemory(Arc<Mutex<Connection>>),
}

/// Active SQLite connection borrowed or opened from a [`Database`].
///
/// Dereferences to [`rusqlite::Connection`]. For in-memory databases, dropping
/// this guard cleans up connection-local `TEMP` views and tables so the next
/// request starts from a clean connection state.
pub enum DatabaseConnection<'a> {
    /// Dedicated connection opened against an on-disk SQLite file.
    Owned(Connection),
    /// Exclusive lock on the shared in-memory SQLite connection.
    Shared(MutexGuard<'a, Connection>),
}

impl Deref for DatabaseConnection<'_> {
    type Target = Connection;

    /// Access the underlying SQLite connection.
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(connection) => connection,
            Self::Shared(guard) => guard,
        }
    }
}

impl DerefMut for DatabaseConnection<'_> {
    /// Mutably access the underlying SQLite connection.
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Owned(connection) => connection,
            Self::Shared(guard) => guard,
        }
    }
}

impl Drop for DatabaseConnection<'_> {
    /// Drop connection-local temporary views and tables before releasing an
    /// in-memory connection so per-request state never leaks across requests.
    fn drop(&mut self) {
        if let Self::Shared(guard) = self {
            cleanup_temp_objects(guard);
        }
    }
}

impl Database {
    /// Create a database handle that reads and writes an on-disk SQLite file.
    pub fn file(path: PathBuf) -> Self {
        Self {
            inner: DatabaseInner::File(path),
        }
    }

    /// Load an on-disk SQLite database into an isolated in-memory copy.
    ///
    /// Opens the source file read-only so the on-disk file is never modified.
    pub fn in_memory(path: &Path) -> rusqlite::Result<Self> {
        let source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let memory = copy_connection_to_memory(&source)?;
        Ok(Self {
            inner: DatabaseInner::InMemory(Arc::new(Mutex::new(memory))),
        })
    }

    /// Serve an already open in-memory SQLite connection, such as the bundled
    /// default site, so it never touches a file.
    pub fn from_memory(connection: Connection) -> Self {
        Self {
            inner: DatabaseInner::InMemory(Arc::new(Mutex::new(connection))),
        }
    }

    /// Open a read-only connection to the database.
    pub fn open_read_only(&self) -> rusqlite::Result<DatabaseConnection<'_>> {
        match &self.inner {
            DatabaseInner::File(path) => {
                Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map(DatabaseConnection::Owned)
            }
            DatabaseInner::InMemory(connection) => Ok(lock_shared(connection)),
        }
    }

    /// Open a read-write connection to the database.
    pub fn open_read_write(&self) -> rusqlite::Result<DatabaseConnection<'_>> {
        match &self.inner {
            DatabaseInner::File(path) => {
                Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                    .map(DatabaseConnection::Owned)
            }
            DatabaseInner::InMemory(connection) => Ok(lock_shared(connection)),
        }
    }

    /// Clone the current database state into a fresh, independent in-memory copy.
    ///
    /// Used by speculative checks (such as validating arguments before reporting
    /// an authentication fault) so mutations never affect the live database.
    pub fn copy_in_memory(&self) -> rusqlite::Result<Self> {
        let source = self.open_read_only()?;
        let memory = copy_connection_to_memory(&source)?;
        Ok(Self {
            inner: DatabaseInner::InMemory(Arc::new(Mutex::new(memory))),
        })
    }
}

impl From<PathBuf> for Database {
    /// Wrap an on-disk SQLite file path as a [`Database`].
    fn from(path: PathBuf) -> Self {
        Self::file(path)
    }
}

/// Lock the shared in-memory connection and ensure no leftover temporary objects exist.
fn lock_shared(connection: &Mutex<Connection>) -> DatabaseConnection<'_> {
    let guard = connection.lock().unwrap_or_else(|error| error.into_inner());
    cleanup_temp_objects(&guard);
    DatabaseConnection::Shared(guard)
}

/// Copy the `main` database from `source` into a brand-new in-memory SQLite connection.
fn copy_connection_to_memory(source: &Connection) -> rusqlite::Result<Connection> {
    let mut destination = Connection::open_in_memory()?;
    {
        let backup = Backup::new(source, &mut destination)?;
        backup.run_to_completion(BACKUP_PAGES_PER_STEP, Duration::ZERO, None)?;
    }
    Ok(destination)
}

/// Drop all user-created temporary views and tables on `connection`.
///
/// Views are dropped before tables so views referencing temporary tables are
/// always removed cleanly.
fn cleanup_temp_objects(connection: &Connection) {
    let Ok(mut statement) = connection.prepare(
        "SELECT type, name FROM sqlite_temp_master \
         WHERE type IN ('view', 'table') AND name NOT LIKE 'sqlite_%' \
         ORDER BY CASE type WHEN 'view' THEN 0 ELSE 1 END",
    ) else {
        return;
    };
    let objects: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default();
    drop(statement);
    for (kind, name) in objects {
        let quoted = format!("\"{}\"", name.replace('"', "\"\""));
        let sql = match kind.as_str() {
            "view" => format!("DROP VIEW IF EXISTS temp.{quoted}"),
            "table" => format!("DROP TABLE IF EXISTS temp.{quoted}"),
            _ => continue,
        };
        let _ = connection.execute_batch(&sql);
    }
}

#[cfg(test)]
mod tests {
    //! Verify in-memory copies stay isolated from their on-disk source and clean up temp state.

    use super::*;

    /// Mutations against an in-memory database copy must not modify the on-disk file.
    #[test]
    fn in_memory_copy_does_not_modify_source_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.sqlite");
        {
            let source = Connection::open(&path).unwrap();
            source
                .execute_batch(
                    "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);
                     INSERT INTO items (id, name) VALUES (1, 'original');",
                )
                .unwrap();
        }

        let memory = Database::in_memory(&path).unwrap();
        {
            let conn = memory.open_read_write().unwrap();
            conn.execute("UPDATE items SET name = 'changed' WHERE id = 1", [])
                .unwrap();
            conn.execute("INSERT INTO items (id, name) VALUES (2, 'added')", [])
                .unwrap();
        }

        {
            let conn = memory.open_read_only().unwrap();
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 2);
        }

        let source = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let rows: Vec<(i64, String)> = source
            .prepare("SELECT id, name FROM items ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows, vec![(1, "original".to_owned())]);
    }

    /// Dropping a borrowed in-memory connection clears temporary tables and views.
    #[test]
    fn in_memory_connection_cleans_up_temp_objects() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY)")
            .unwrap();

        let memory = Database::in_memory(&path).unwrap();
        {
            let conn = memory.open_read_write().unwrap();
            conn.execute_batch(
                "CREATE TEMP TABLE _fake_sg_actor (entity_type TEXT, entity_id INTEGER);
                 CREATE TEMP VIEW _fake_sg_user_flag_state AS SELECT * FROM _fake_sg_actor;",
            )
            .unwrap();
        }
        {
            // Creating the same TEMP table and view again must succeed without conflict.
            let conn = memory.open_read_write().unwrap();
            conn.execute_batch(
                "CREATE TEMP TABLE _fake_sg_actor (entity_type TEXT, entity_id INTEGER);
                 CREATE TEMP VIEW _fake_sg_user_flag_state AS SELECT * FROM _fake_sg_actor;",
            )
            .unwrap();
        }
    }

    /// Copying an in-memory database produces an independent scratch copy.
    #[test]
    fn copy_in_memory_is_independent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);
                 INSERT INTO items (id, name) VALUES (1, 'initial');",
            )
            .unwrap();

        let live = Database::in_memory(&path).unwrap();
        let scratch = live.copy_in_memory().unwrap();
        scratch
            .open_read_write()
            .unwrap()
            .execute("UPDATE items SET name = 'scratch' WHERE id = 1", [])
            .unwrap();

        let live_name: String = live
            .open_read_only()
            .unwrap()
            .query_row("SELECT name FROM items WHERE id = 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(live_name, "initial");
    }
}
