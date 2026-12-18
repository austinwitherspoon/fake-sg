//! SQLite database handle supporting on-disk files and in-memory databases.
//!
//! Servers normally open connections directly against the on-disk SQLite file so
//! mutations persist. When started with `--in-memory` (or `in_memory=True` in
//! Python), or with no database at all, the server copies the site into a named
//! in-memory database instead and never writes to the source file.
//!
//! Both kinds work the same way: every request opens its own connection, and
//! SQLite's locking keeps them consistent. In-memory databases use SQLite's
//! `memdb` VFS under a unique name, so several connections in this process
//! share one database (and Python's DB-API connections can hold transactions
//! open without blocking the server forever: other connections wait for
//! [`BUSY_TIMEOUT`] and then fail with "database is locked", as with a file).
//! A connection kept open by the handle holds the in-memory database alive.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use rusqlite::{Connection, FileControl, MAIN_DB, OpenFlags, backup::Backup};

/// Pages copied per step when copying a SQLite database into memory.
const BACKUP_PAGES_PER_STEP: i32 = 100;

/// How long a connection waits for another connection's lock before failing.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Counter that makes every in-memory database name in this process unique.
static NEXT_MEMORY_DATABASE: AtomicU64 = AtomicU64::new(0);

/// Handle to the SQLite database backing a running `fake-sg` server.
#[derive(Clone, Debug)]
pub struct Database {
    inner: DatabaseInner,
}

/// Backing storage for a [`Database`] handle.
#[derive(Clone, Debug)]
enum DatabaseInner {
    /// On-disk SQLite file opened per connection.
    File(PathBuf),
    /// Named in-memory database opened per connection.
    Memory(Arc<MemoryDatabase>),
}

/// A named `memdb` database and the connection that keeps it alive.
#[derive(Debug)]
struct MemoryDatabase {
    /// URI that opens another connection to this database.
    uri: String,
    /// Held only so the database lives as long as any [`Database`] handle.
    _keeper: Mutex<Connection>,
}

impl MemoryDatabase {
    /// Create an empty in-memory database with a unique name and no size limit.
    ///
    /// The `memdb` VFS caps databases at 1 GiB by default; lift that so large
    /// sites with stored files still fit.
    fn create() -> rusqlite::Result<(Self, Connection)> {
        let number = NEXT_MEMORY_DATABASE.fetch_add(1, Ordering::Relaxed);
        let uri = format!("file:/fake-sg-{}-{number}?vfs=memdb", std::process::id());
        let keeper = Connection::open_with_flags(&uri, OpenFlags::default())?;
        let mut limit = i64::MAX;
        keeper.file_control(Some(MAIN_DB), FileControl::SizeLimit(&mut limit))?;
        let connection = Connection::open_with_flags(&uri, OpenFlags::default())?;
        Ok((
            Self {
                uri,
                _keeper: Mutex::new(keeper),
            },
            connection,
        ))
    }

    /// Create an in-memory database holding a copy of `source`'s `main` database.
    fn copy_of(source: &Connection) -> rusqlite::Result<Self> {
        let (memory, mut destination) = Self::create()?;
        {
            let backup = Backup::new(source, &mut destination)?;
            backup.run_to_completion(BACKUP_PAGES_PER_STEP, Duration::ZERO, None)?;
        }
        Ok(memory)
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
        Self::memory_copy_of(&source)
    }

    /// Serve an in-memory copy of an open connection's database, such as the
    /// bundled default site, so it never touches a file.
    pub fn from_memory(connection: &Connection) -> rusqlite::Result<Self> {
        Self::memory_copy_of(connection)
    }

    /// Wrap a new in-memory copy of `source`'s `main` database.
    fn memory_copy_of(source: &Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            inner: DatabaseInner::Memory(Arc::new(MemoryDatabase::copy_of(source)?)),
        })
    }

    /// Open a new read-only connection that waits [`BUSY_TIMEOUT`] for locks.
    pub fn open_read_only(&self) -> rusqlite::Result<Connection> {
        self.open(OpenFlags::SQLITE_OPEN_READ_ONLY)
    }

    /// Open a new read-write connection that waits [`BUSY_TIMEOUT`] for locks.
    pub fn open_read_write(&self) -> rusqlite::Result<Connection> {
        self.open(OpenFlags::SQLITE_OPEN_READ_WRITE)
    }

    /// Open a connection with `access` flags to the file or in-memory database.
    fn open(&self, access: OpenFlags) -> rusqlite::Result<Connection> {
        let connection = match &self.inner {
            DatabaseInner::File(path) => Connection::open_with_flags(path, access)?,
            DatabaseInner::Memory(memory) => Connection::open_with_flags(
                &memory.uri,
                access | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?,
        };
        connection.busy_timeout(BUSY_TIMEOUT)?;
        Ok(connection)
    }

    /// Copy the current database into a new SQLite file at `path` and return a
    /// handle that reads and writes the copy.
    ///
    /// The backup is a consistent snapshot of committed data. The caller
    /// checks that `path` does not exist; a failed copy removes the partial file.
    pub fn copy_to_file(&self, path: &Path) -> rusqlite::Result<Self> {
        let copy = || -> rusqlite::Result<()> {
            let source = self.open_read_only()?;
            let mut destination = Connection::open(path)?;
            Backup::new(&source, &mut destination)?.run_to_completion(
                BACKUP_PAGES_PER_STEP,
                Duration::ZERO,
                None,
            )?;
            destination.close().map_err(|(_, error)| error)
        };
        if let Err(error) = copy() {
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        let path = path
            .canonicalize()
            .map_err(|_| rusqlite::Error::InvalidPath(path.to_path_buf()))?;
        Ok(Self::file(path))
    }

    /// Clone the current database state into a fresh, independent in-memory copy.
    ///
    /// Used by speculative checks (such as validating arguments before reporting
    /// an authentication fault) so mutations never affect the live database.
    pub fn copy_in_memory(&self) -> rusqlite::Result<Self> {
        Self::memory_copy_of(&self.open_read_only()?)
    }
}

impl From<PathBuf> for Database {
    /// Wrap an on-disk SQLite file path as a [`Database`].
    fn from(path: PathBuf) -> Self {
        Self::file(path)
    }
}

#[cfg(test)]
mod tests {
    //! Verify in-memory copies stay isolated from their on-disk source and
    //! that their connections share one database with SQLite locking.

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

    /// Connections to one in-memory database see each other's commits, and a
    /// connection waits for, then fails on, another connection's write lock.
    #[test]
    fn in_memory_connections_share_one_database() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY)")
            .unwrap();

        let memory = Database::in_memory(&path).unwrap();
        let writer = memory.open_read_write().unwrap();
        writer
            .execute_batch("BEGIN; INSERT INTO items (id) VALUES (1);")
            .unwrap();
        let reader = memory.open_read_only().unwrap();
        reader.busy_timeout(Duration::from_millis(10)).unwrap();
        let locked = reader.query_row("SELECT COUNT(*) FROM items", [], |row| row.get::<_, i64>(0));
        assert!(matches!(
            locked,
            Err(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == rusqlite::ErrorCode::DatabaseBusy
        ));
        writer.execute_batch("COMMIT").unwrap();
        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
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
