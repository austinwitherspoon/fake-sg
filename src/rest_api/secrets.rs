//! Persist server-generated REST signing secrets in the site's database.

use std::{error::Error, io, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use rusqlite::OptionalExtension;
use sha2::Sha256;

use crate::{credentials, database::Database};

/// Secret name for HS256 REST JWT access and refresh tokens.
pub(super) const JWT_KEY: &str = "jwt";

/// Secret name for HMAC-SHA256 REST upload URL signatures.
#[allow(
    dead_code,
    reason = "Upload endpoints will use upload signing in Phase 6"
)]
pub(super) const UPLOAD_KEY: &str = "upload";

/// Canonical fields bound into a signed REST upload URL.
#[allow(
    dead_code,
    reason = "Upload endpoints will use upload signing in Phase 6"
)]
pub(super) struct UploadSignatureParams<'a> {
    pub path: &'a str,
    pub expiration: i64,
    pub filename: &'a str,
    pub user_id: i64,
    pub user_type: &'a str,
}

/// Build an HMAC-SHA256 authenticator over the length-prefixed upload parameters.
#[allow(
    dead_code,
    reason = "Upload endpoints will use upload signing in Phase 6"
)]
fn upload_mac(
    key: &[u8],
    params: &UploadSignatureParams<'_>,
) -> Result<Hmac<Sha256>, Box<dyn Error + Send + Sync>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key)?;
    for part in [
        params.path.as_bytes(),
        &params.expiration.to_be_bytes(),
        params.filename.as_bytes(),
        &params.user_id.to_be_bytes(),
        params.user_type.as_bytes(),
    ] {
        mac.update(&(part.len() as u64).to_be_bytes());
        mac.update(part);
    }
    Ok(mac)
}

/// Sign REST upload URL parameters with the database's persisted upload key.
#[allow(
    dead_code,
    reason = "Upload endpoints will use upload signing in Phase 6"
)]
pub(super) fn sign_upload(
    database: &Database,
    params: &UploadSignatureParams<'_>,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    let key = secret(database, UPLOAD_KEY)?;
    let mac = upload_mac(&key, params)?;
    Ok(STANDARD.encode(mac.finalize().into_bytes()))
}

/// Verify a REST upload URL signature and expiration without creating secrets.
#[allow(
    dead_code,
    reason = "Upload endpoints will use upload signing in Phase 6"
)]
pub(super) fn verify_upload(
    database: &Database,
    params: &UploadSignatureParams<'_>,
    signature: &str,
    now: i64,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    if params.expiration <= now {
        return Ok(false);
    }
    let Some(key) = existing(database, UPLOAD_KEY)? else {
        return Ok(false);
    };
    let Ok(decoded) = STANDARD.decode(signature) else {
        return Ok(false);
    };
    let mac = upload_mac(&key, params)?;
    Ok(mac.verify_slice(&decoded).is_ok())
}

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

    /// Round-trip upload signatures across shared and in-memory databases and reject tampering.
    #[test]
    fn upload_signature_round_trip_tampering_expiry_and_in_memory() {
        let file = tempfile::NamedTempFile::new().unwrap();
        rusqlite::Connection::open(file.path()).unwrap();
        let database = Database::file(file.path().to_owned());
        let params = UploadSignatureParams {
            path: "/api/v1.1/entity/assets/1/sg_creative_brief/_upload",
            expiration: 2_000,
            filename: "synthetic.txt",
            user_id: 42,
            user_type: "HumanUser",
        };
        assert!(!verify_upload(&database, &params, "invalid", 1_000).unwrap());
        assert!(existing(&database, UPLOAD_KEY).unwrap().is_none());
        let signature = sign_upload(&database, &params).unwrap();
        assert!(verify_upload(&database, &params, &signature, 1_999).unwrap());
        assert!(!verify_upload(&database, &params, &signature, 2_000).unwrap());
        assert!(!verify_upload(&database, &params, &signature, 2_001).unwrap());
        assert!(
            !verify_upload(
                &database,
                &UploadSignatureParams {
                    path: "/api/v1.1/entity/assets/2/sg_creative_brief/_upload",
                    ..params
                },
                &signature,
                1_000,
            )
            .unwrap()
        );
        assert!(
            !verify_upload(
                &database,
                &UploadSignatureParams {
                    expiration: 2_001,
                    ..params
                },
                &signature,
                1_000,
            )
            .unwrap()
        );
        assert!(
            !verify_upload(
                &database,
                &UploadSignatureParams {
                    filename: "other.txt",
                    ..params
                },
                &signature,
                1_000,
            )
            .unwrap()
        );
        assert!(
            !verify_upload(
                &database,
                &UploadSignatureParams {
                    user_id: 43,
                    ..params
                },
                &signature,
                1_000,
            )
            .unwrap()
        );
        assert!(
            !verify_upload(
                &database,
                &UploadSignatureParams {
                    user_type: "ApiUser",
                    ..params
                },
                &signature,
                1_000,
            )
            .unwrap()
        );
        assert!(!verify_upload(&database, &params, &format!("{signature}x"), 1_000).unwrap());
        let shared = Database::file(file.path().to_owned());
        assert!(verify_upload(&shared, &params, &signature, 1_000).unwrap());
        let memory = Database::in_memory(file.path()).unwrap();
        assert!(verify_upload(&memory, &params, &signature, 1_000).unwrap());
    }
}
