//! Keep uploaded Attachment files and thumbnail images in SQLite or a directory.
//!
//! By default file bytes live in the database next to the records, and each
//! upload is limited to [`SQLITE_FILE_LIMIT`]. With a storage directory, bytes
//! are read from and written to that directory only, any stored SQLite bytes
//! are ignored, and uploads have no size limit. SQLite always keeps the
//! metadata either way: `_fake_sg_uploads` records each Attachment's content
//! type, and `_fake_sg_thumbnails` allocates thumbnail IDs and records which
//! entity a thumbnail or filmstrip belongs to.
//!
//! A directory holds `attachments/<Attachment id>` and `thumbnails/<thumbnail id>`.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use rusqlite::{Connection, OptionalExtension};

use crate::schema;

/// The largest file or request body stored without a storage directory (64 MiB).
pub const SQLITE_FILE_LIMIT: usize = 64 * 1024 * 1024;

/// Where uploaded file and thumbnail bytes are kept.
#[derive(Clone, Debug, Default)]
pub enum FileStorage {
    /// Store bytes in SQLite, limited to [`SQLITE_FILE_LIMIT`] per file.
    #[default]
    Sqlite,
    /// Store bytes in this directory, with no size limit, ignoring SQLite bytes.
    Directory(Arc<Path>),
}

/// Bytes waiting to be stored: either in memory or in a temporary file.
pub enum Contents {
    /// Bytes read into memory.
    Bytes(Vec<u8>),
    /// A temporary file in the storage directory, so it can be moved into place.
    File(tempfile::TempPath),
}

impl Contents {
    /// Return the number of bytes, reading a temporary file's size from disk.
    pub fn len(&self) -> io::Result<u64> {
        match self {
            Self::Bytes(bytes) => Ok(bytes.len() as u64),
            Self::File(path) => Ok(fs::metadata(path)?.len()),
        }
    }

    /// Return whether these contents contain no bytes.
    pub fn is_empty(&self) -> io::Result<bool> {
        self.len().map(|length| length == 0)
    }
}

/// Stored bytes found for a request: in memory (SQLite) or a file to stream.
pub enum StoredFile {
    /// Bytes read from SQLite.
    Bytes(Vec<u8>),
    /// A file in the storage directory.
    Path(PathBuf),
}

/// Metadata and bytes for an uploaded REST file awaiting completion.
pub struct PendingUpload {
    pub upload_id: String,
    pub user_type: String,
    pub user_id: i64,
    pub path: String,
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
    pub created_at: i64,
}

/// Copy every file and folder under `source` into the existing `destination`.
fn copy_directory(source: &Path, destination: &Path) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            fs::create_dir_all(&target)?;
            copy_directory(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

impl FileStorage {
    /// Use `path` as the storage directory, creating it if needed.
    ///
    /// The path is made absolute so later working-directory changes can't
    /// move it. Fails if the directory can't be created or isn't a directory.
    pub fn directory(path: &Path) -> io::Result<Self> {
        fs::create_dir_all(path)?;
        let path = path.canonicalize()?;
        if !path.is_dir() {
            return Err(io::Error::other(format!(
                "file storage path is not a directory: {}",
                path.display()
            )));
        }
        Ok(Self::Directory(path.into()))
    }

    /// Return storage for a copy of the server's database.
    ///
    /// SQLite storage needs nothing copied, since the bytes travel with the
    /// database. A storage directory is copied into `destination`, which must be
    /// missing or empty, because files are named by record ID and a copy that
    /// shared the directory would overwrite the original's files.
    pub fn copy_to(&self, destination: &Path) -> io::Result<Self> {
        let Self::Directory(source) = self else {
            return Ok(Self::Sqlite);
        };
        if destination.exists() && fs::read_dir(destination)?.next().is_some() {
            return Err(io::Error::other(format!(
                "file storage directory for the copy must be new or empty: {}",
                destination.display()
            )));
        }
        fs::create_dir_all(destination)?;
        copy_directory(source, destination)?;
        Self::directory(destination)
    }

    /// Return the per-file and per-request size limit, if there is one.
    pub fn size_limit(&self) -> Option<usize> {
        match self {
            Self::Sqlite => Some(SQLITE_FILE_LIMIT),
            Self::Directory(_) => None,
        }
    }

    /// Return the storage directory, if bytes are kept in one.
    pub fn root(&self) -> Option<&Path> {
        match self {
            Self::Sqlite => None,
            Self::Directory(path) => Some(path),
        }
    }

    /// Return the file that holds an Attachment's bytes in directory storage.
    fn attachment_path(root: &Path, id: i64) -> PathBuf {
        root.join("attachments").join(id.to_string())
    }

    /// Return the file that holds a thumbnail's bytes in directory storage.
    fn thumbnail_path(root: &Path, id: i64) -> PathBuf {
        root.join("thumbnails").join(id.to_string())
    }

    /// Create a temporary file in the storage directory for streaming a large upload.
    ///
    /// Returns `None` for SQLite storage, where uploads are read into memory.
    pub fn temporary_file(&self) -> io::Result<Option<tempfile::NamedTempFile>> {
        let Some(root) = self.root() else {
            return Ok(None);
        };
        let directory = root.join("incoming");
        fs::create_dir_all(&directory)?;
        tempfile::Builder::new()
            .prefix(".upload-")
            .tempfile_in(directory)
            .map(Some)
    }

    /// Store an Attachment's bytes and content type, replacing any earlier ones.
    ///
    /// Directory storage writes the file before the caller commits, so a
    /// rolled-back upload can leave an unused file that a later upload with the
    /// same ID replaces.
    pub fn store_attachment(
        &self,
        connection: &Connection,
        id: i64,
        content_type: &str,
        contents: Contents,
    ) -> schema::Result<()> {
        ensure_tables(connection)?;
        let stored = match (self, contents) {
            (Self::Sqlite, Contents::Bytes(bytes)) => bytes,
            (Self::Sqlite, Contents::File(path)) => fs::read(&path)?,
            (Self::Directory(root), contents) => {
                let path = Self::attachment_path(root, id);
                write_file(&path, contents)?;
                Vec::new()
            }
        };
        connection.execute(
            "INSERT OR REPLACE INTO _fake_sg_uploads (attachment_id, content_type, contents) \
             VALUES (?1, ?2, ?3)",
            (id, content_type, stored),
        )?;
        Ok(())
    }

    /// Find an Attachment's stored content type and bytes.
    ///
    /// Returns `None` when no upload was stored for the Attachment, or when
    /// its bytes aren't where this storage keeps them.
    pub fn attachment(
        &self,
        connection: &Connection,
        id: i64,
    ) -> schema::Result<Option<(String, StoredFile)>> {
        if !table_exists(connection, "_fake_sg_uploads")? {
            return Ok(None);
        }
        let row: Option<(String, Vec<u8>)> = connection
            .query_row(
                "SELECT content_type, contents FROM _fake_sg_uploads WHERE attachment_id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((content_type, bytes)) = row else {
            return Ok(None);
        };
        Ok(self
            .located(bytes, |root| Self::attachment_path(root, id))
            .map(|file| (content_type, file)))
    }

    /// Record a thumbnail or filmstrip and store its bytes, returning its ID.
    ///
    /// `id` reuses a known thumbnail ID, such as a cloned one; otherwise SQLite
    /// allocates one. `contents` of `None` records a thumbnail that couldn't be
    /// rendered: it keeps its ID but has nothing to serve.
    pub fn store_thumbnail(
        &self,
        connection: &Connection,
        id: Option<i64>,
        owner: (&str, i64),
        filmstrip: bool,
        content_type: &str,
        contents: Option<Contents>,
    ) -> schema::Result<i64> {
        ensure_tables(connection)?;
        let (stored, directory_contents) = match (self, contents) {
            (Self::Sqlite, Some(Contents::Bytes(bytes))) => (bytes, None),
            (Self::Sqlite, Some(Contents::File(path))) => (fs::read(path)?, None),
            (Self::Directory(_), contents) => (Vec::new(), contents),
            (_, None) => (Vec::new(), None),
        };
        connection.execute(
            "INSERT INTO _fake_sg_thumbnails (id, entity_type, entity_id, filmstrip, content_type, contents) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (id, owner.0, owner.1, filmstrip, content_type, stored),
        )?;
        let id = connection.last_insert_rowid();
        if let (Self::Directory(root), Some(contents)) = (self, directory_contents) {
            write_file(&Self::thumbnail_path(root, id), contents)?;
        }
        Ok(id)
    }

    /// Find a stored thumbnail's bytes by its ID.
    ///
    /// Returns `None` when the ID is unknown, when the thumbnail couldn't be
    /// rendered, or when its bytes aren't where this storage keeps them.
    pub fn thumbnail(
        &self,
        connection: &Connection,
        id: i64,
    ) -> schema::Result<Option<StoredFile>> {
        if !table_exists(connection, "_fake_sg_thumbnails")? {
            return Ok(None);
        }
        let bytes: Option<Vec<u8>> = connection
            .query_row(
                "SELECT contents FROM _fake_sg_thumbnails WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(bytes.and_then(|bytes| self.located(bytes, |root| Self::thumbnail_path(root, id))))
    }

    /// Read a stored thumbnail's bytes into memory, such as to copy a filmstrip.
    pub fn thumbnail_bytes(
        &self,
        connection: &Connection,
        id: i64,
    ) -> schema::Result<Option<Vec<u8>>> {
        Ok(match self.thumbnail(connection, id)? {
            Some(StoredFile::Bytes(bytes)) => Some(bytes),
            Some(StoredFile::Path(path)) => Some(fs::read(path)?),
            None => None,
        })
    }

    /// Return the file that holds a pending REST upload's bytes in directory storage.
    fn pending_path(root: &Path, upload_id: &str) -> PathBuf {
        root.join("pending").join(upload_id)
    }

    /// Remove pending uploads older than `cutoff` from SQLite and directory storage.
    pub fn prune_expired_pending(
        &self,
        connection: &Connection,
        cutoff: i64,
    ) -> schema::Result<()> {
        if !table_exists(connection, "_fake_sg_pending_uploads")? {
            return Ok(());
        }
        if let Self::Directory(root) = self {
            let mut stmt = connection
                .prepare("SELECT upload_id FROM _fake_sg_pending_uploads WHERE created_at <= ?1")?;
            let ids: Vec<String> = stmt
                .query_map([cutoff], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            for id in ids {
                let _ = fs::remove_file(Self::pending_path(root, &id));
            }
        }
        connection.execute(
            "DELETE FROM _fake_sg_pending_uploads WHERE created_at <= ?1",
            [cutoff],
        )?;
        Ok(())
    }

    /// Store a pending REST upload in `_fake_sg_pending_uploads` (and directory storage if configured).
    pub fn store_pending(
        &self,
        connection: &Connection,
        pending: &PendingUpload,
    ) -> schema::Result<()> {
        ensure_pending_table(connection)?;
        let stored: &[u8] = match self {
            Self::Sqlite => &pending.bytes,
            Self::Directory(root) => {
                let path = Self::pending_path(root, &pending.upload_id);
                write_file(&path, Contents::Bytes(pending.bytes.clone()))?;
                &[]
            }
        };
        connection.execute(
            "INSERT OR REPLACE INTO _fake_sg_pending_uploads \
             (upload_id, user_type, user_id, path, filename, content_type, contents, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            (
                &pending.upload_id,
                &pending.user_type,
                pending.user_id,
                &pending.path,
                &pending.filename,
                &pending.content_type,
                stored,
                pending.created_at,
            ),
        )?;
        Ok(())
    }

    /// Look up and remove a pending REST upload by `upload_id`.
    pub fn take_pending(
        &self,
        connection: &Connection,
        upload_id: &str,
    ) -> schema::Result<Option<PendingUpload>> {
        if !table_exists(connection, "_fake_sg_pending_uploads")? {
            return Ok(None);
        }
        let row: Option<PendingUpload> = connection
            .query_row(
                "SELECT user_type, user_id, path, filename, content_type, contents, created_at \
                 FROM _fake_sg_pending_uploads WHERE upload_id = ?1",
                [upload_id],
                |row| {
                    Ok(PendingUpload {
                        upload_id: upload_id.to_owned(),
                        user_type: row.get(0)?,
                        user_id: row.get(1)?,
                        path: row.get(2)?,
                        filename: row.get(3)?,
                        content_type: row.get(4)?,
                        bytes: row.get(5)?,
                        created_at: row.get(6)?,
                    })
                },
            )
            .optional()?;
        let Some(mut pending) = row else {
            return Ok(None);
        };
        connection.execute(
            "DELETE FROM _fake_sg_pending_uploads WHERE upload_id = ?1",
            [upload_id],
        )?;
        if let Self::Directory(root) = self {
            let file_path = Self::pending_path(root, upload_id);
            pending.bytes = match fs::read(&file_path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let _ = fs::remove_file(&file_path);
        }
        Ok(Some(pending))
    }

    /// Pick the bytes this storage serves: nonempty SQLite bytes, or an existing file.
    fn located(&self, bytes: Vec<u8>, path: impl FnOnce(&Path) -> PathBuf) -> Option<StoredFile> {
        match self {
            Self::Sqlite => (!bytes.is_empty()).then_some(StoredFile::Bytes(bytes)),
            Self::Directory(root) => {
                let path = path(root);
                path.is_file().then_some(StoredFile::Path(path))
            }
        }
    }
}

/// Create the upload and thumbnail metadata tables if this database lacks them.
pub fn ensure_tables(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_uploads (
            attachment_id INTEGER PRIMARY KEY, content_type TEXT NOT NULL, contents BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS _fake_sg_thumbnails (
            id INTEGER PRIMARY KEY AUTOINCREMENT, entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
            filmstrip INTEGER NOT NULL, content_type TEXT NOT NULL, contents BLOB NOT NULL
        );",
    )
}

/// Create the pending REST upload table if this database lacks it.
pub fn ensure_pending_table(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_pending_uploads (
            upload_id TEXT PRIMARY KEY,
            user_type TEXT NOT NULL,
            user_id INTEGER NOT NULL,
            path TEXT NOT NULL,
            filename TEXT NOT NULL,
            content_type TEXT NOT NULL,
            contents BLOB NOT NULL,
            created_at INTEGER NOT NULL
        );",
    )
}

/// Tell whether a table exists, so read-only requests don't need to create it.
pub fn table_exists(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

/// Put bytes at `path`, moving a temporary file into place when possible.
fn write_file(path: &Path, contents: Contents) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match contents {
        Contents::Bytes(bytes) => fs::write(path, bytes),
        Contents::File(temporary) => match temporary.persist(path) {
            Ok(()) => Ok(()),
            // Another filesystem: copy, then let the temporary file be removed.
            Err(error) => fs::copy(&error.path, path).map(|_| ()),
        },
    }
}

#[cfg(test)]
mod tests {
    //! Check that each storage mode reads back what it wrote and ignores the other's bytes.

    use super::*;

    /// Store and find an Attachment and a thumbnail in SQLite.
    #[test]
    fn sqlite_storage_round_trips_bytes() {
        let connection = Connection::open_in_memory().unwrap();
        let storage = FileStorage::Sqlite;
        storage
            .store_attachment(
                &connection,
                7,
                "text/plain",
                Contents::Bytes(b"hi".to_vec()),
            )
            .unwrap();
        let (content_type, file) = storage.attachment(&connection, 7).unwrap().unwrap();
        assert_eq!(content_type, "text/plain");
        assert!(matches!(file, StoredFile::Bytes(bytes) if bytes == b"hi"));
        let id = storage
            .store_thumbnail(
                &connection,
                None,
                ("Asset", 1),
                false,
                "image/jpeg",
                Some(Contents::Bytes(b"jpg".to_vec())),
            )
            .unwrap();
        assert_eq!(
            storage.thumbnail_bytes(&connection, id).unwrap().unwrap(),
            b"jpg"
        );
        let blank = storage
            .store_thumbnail(&connection, Some(40), ("Asset", 1), false, "", None)
            .unwrap();
        assert_eq!(blank, 40);
        assert!(storage.thumbnail(&connection, blank).unwrap().is_none());
        assert!(storage.attachment(&connection, 8).unwrap().is_none());
    }

    /// Write files to the directory and ignore bytes that only SQLite has.
    #[test]
    fn directory_storage_reads_only_its_files() {
        let directory = tempfile::tempdir().unwrap();
        let connection = Connection::open_in_memory().unwrap();
        FileStorage::Sqlite
            .store_attachment(
                &connection,
                1,
                "text/plain",
                Contents::Bytes(b"db".to_vec()),
            )
            .unwrap();
        let storage = FileStorage::directory(&directory.path().join("files")).unwrap();
        assert!(storage.attachment(&connection, 1).unwrap().is_none());
        let mut temporary = storage.temporary_file().unwrap().unwrap();
        io::Write::write_all(&mut temporary, b"streamed").unwrap();
        storage
            .store_attachment(
                &connection,
                2,
                "text/plain",
                Contents::File(temporary.into_temp_path()),
            )
            .unwrap();
        let (_, file) = storage.attachment(&connection, 2).unwrap().unwrap();
        let StoredFile::Path(path) = file else {
            panic!("expected a stored file")
        };
        assert_eq!(fs::read(path).unwrap(), b"streamed");
        let stored: Vec<u8> = connection
            .query_row(
                "SELECT contents FROM _fake_sg_uploads WHERE attachment_id = 2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.is_empty());
        let id = storage
            .store_thumbnail(
                &connection,
                None,
                ("Asset", 1),
                true,
                "image/png",
                Some(Contents::Bytes(b"png".to_vec())),
            )
            .unwrap();
        assert_eq!(
            storage.thumbnail_bytes(&connection, id).unwrap().unwrap(),
            b"png"
        );
        assert!(
            FileStorage::Sqlite
                .thumbnail(&connection, id)
                .unwrap()
                .is_none()
        );
    }
}
