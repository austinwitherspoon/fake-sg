//! Salted password and script key hashing shared by the server and site cloning.
//!
//! `HumanUser` passwords live in `password` fields such as `password_proxy`, and
//! script keys live in the `ApiUser.salted_password` text field. Both are stored
//! as salted PBKDF2-SHA256 hashes. An empty or missing value means the account
//! has no credential and can never log in. Clones can't read real credentials,
//! so they start empty unless the caller supplies replacement passwords.

use std::{collections::BTreeMap, io};

use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::schema::{self, FieldType, Schema};

/// Prefix that identifies values written by [`hash_secret`].
const HASH_SCHEME: &str = "pbkdf2-sha256";

/// PBKDF2 rounds: slow enough to be a real hash, fast enough for per-request logins.
const ITERATIONS: u32 = 10_000;

/// The entity and field that hold script keys.
pub const SCRIPT_KEY_ENTITY: &str = "ApiUser";
/// The `ApiUser` text field that holds the script's application key.
pub const SCRIPT_KEY_FIELD: &str = "salted_password";

/// Return whether a field stores a script application key.
pub fn is_script_key(entity: &str, field: &str) -> bool {
    entity == SCRIPT_KEY_ENTITY && field == SCRIPT_KEY_FIELD
}

/// Return whether a field stores a hashed credential rather than readable data.
pub fn is_credential_field(entity: &str, field: &str, data_type: &FieldType) -> bool {
    matches!(data_type, FieldType::Password(_)) || is_script_key(entity, field)
}

/// Encode bytes as lowercase hexadecimal text.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Decode lowercase or uppercase hexadecimal text, rejecting malformed input.
fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

/// Derive the PBKDF2-SHA256 digest of one secret with the given salt and rounds.
fn derive(secret: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut digest = [0_u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(secret.as_bytes(), salt, iterations, &mut digest);
    digest
}

/// Return random bytes from the operating system for salts and session tokens.
pub fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(bytes)
}

/// Return a random 32-character hexadecimal token, the shape Shotgun uses for sessions.
pub fn random_token() -> io::Result<String> {
    Ok(hex(&random_bytes::<16>()?))
}

/// Return the SHA-256 digest of a session token so stored tokens can't be replayed.
pub fn token_digest(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

/// A secret stored with its own random salt.
pub struct HashedSecret {
    /// The text written to the database column.
    pub stored: String,
    /// The 64-character hexadecimal digest, which Shotgun returns after key updates.
    pub digest: String,
}

/// Salt and hash a password or script key for storage.
pub fn hash_secret(secret: &str) -> io::Result<HashedSecret> {
    let salt = random_bytes::<16>()?;
    let digest = hex(&derive(secret, &salt, ITERATIONS));
    Ok(HashedSecret {
        stored: format!("{HASH_SCHEME}${ITERATIONS}${}${digest}", hex(&salt)),
        digest,
    })
}

/// Check a supplied secret against a stored hash in constant time.
///
/// Empty, missing, or unrecognized stored values never match, so cloned
/// accounts without a replacement password can't log in.
pub fn verify_secret(secret: &str, stored: Option<&str>) -> bool {
    let Some(stored) = stored.filter(|stored| !stored.is_empty()) else {
        return false;
    };
    let mut parts = stored.split('$');
    let (Some(HASH_SCHEME), Some(iterations), Some(salt), Some(expected), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    let (Ok(iterations), Some(salt), Some(expected)) =
        (iterations.parse::<u32>(), unhex(salt), unhex(expected))
    else {
        return false;
    };
    if iterations == 0 || expected.len() != 32 {
        return false;
    }
    let actual = derive(secret, &salt, iterations);
    actual
        .iter()
        .zip(&expected)
        .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

/// Replacement passwords to store for cloned accounts, which otherwise have none.
///
/// Names match `HumanUser.login` case-insensitively, like Shotgun logins, and
/// `ApiUser.firstname` (the script name) exactly. A named account takes
/// precedence over the password for all accounts.
#[derive(Clone, Debug, Default)]
pub struct AccountPasswords {
    all: Option<String>,
    accounts: BTreeMap<String, String>,
}

impl AccountPasswords {
    /// Build replacements from `(account, password)` pairs, where `*` means every account.
    ///
    /// Empty names, empty passwords, and repeated names are rejected so a typo
    /// does not silently leave an account without a usable password.
    pub fn new(entries: impl IntoIterator<Item = (String, String)>) -> Result<Self, &'static str> {
        let mut passwords = Self::default();
        for (account, password) in entries {
            if account.is_empty() {
                return Err("account password names must not be empty");
            }
            if password.is_empty() {
                return Err("account passwords must not be empty");
            }
            let repeated = if account == "*" {
                passwords.all.replace(password).is_some()
            } else {
                passwords.accounts.insert(account, password).is_some()
            };
            if repeated {
                return Err("each account password may only be given once");
            }
        }
        Ok(passwords)
    }

    /// Parse `ACCOUNT=PASSWORD` command-line values, splitting at the first `=`.
    pub fn parse(values: Vec<String>) -> Result<Self, &'static str> {
        let entries = values
            .into_iter()
            .map(|value| {
                value
                    .split_once('=')
                    .map(|(account, password)| (account.to_owned(), password.to_owned()))
                    .ok_or("account passwords must use ACCOUNT=PASSWORD")
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(entries)
    }

    /// Return whether no replacement passwords were requested.
    pub fn is_empty(&self) -> bool {
        self.all.is_none() && self.accounts.is_empty()
    }

    /// Return the replacement for one account name, if any.
    fn lookup(&self, name: &str, case_insensitive: bool) -> Option<(&str, Option<&str>)> {
        let named = self.accounts.iter().find(|(account, _)| {
            if case_insensitive {
                account.to_lowercase() == name.to_lowercase()
            } else {
                *account == name
            }
        });
        match named {
            Some((account, password)) => Some((password, Some(account))),
            None => self.all.as_deref().map(|password| (password, None)),
        }
    }

    /// Hash and store the replacement passwords in a freshly cloned database.
    ///
    /// Returns warnings for named accounts that matched no copied user or script.
    pub fn apply(&self, schema: &Schema, database: &Connection) -> schema::Result<Vec<String>> {
        if self.is_empty() {
            return Ok(Vec::new());
        }
        let mut matched = std::collections::BTreeSet::new();
        for (entity, name_field, case_insensitive) in [
            ("HumanUser", "login", true),
            ("ApiUser", "firstname", false),
        ] {
            let Some(entity_schema) = schema.entities.get(entity) else {
                continue;
            };
            let name_column = entity_schema
                .fields
                .get(name_field)
                .and_then(|field| field.storage.scalar_column());
            let password_columns: Vec<&str> = entity_schema
                .fields
                .iter()
                .filter(|(field, schema_field)| {
                    (*field != "password_proxy_confirm")
                        && is_credential_field(entity, field, &schema_field.data_type)
                })
                .filter_map(|(_, field)| field.storage.scalar_column())
                .collect();
            let (Some(name_column), false) = (name_column, password_columns.is_empty()) else {
                continue;
            };
            let table_exists: bool = database.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [entity],
                |row| row.get(0),
            )?;
            if !table_exists {
                continue;
            }
            let rows = database
                .prepare(&format!(
                    "SELECT id, {} FROM {}",
                    schema::quote(name_column),
                    schema::quote(entity)
                ))?
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (id, name) in rows {
                let Some((password, account)) = name
                    .as_deref()
                    .and_then(|name| self.lookup(name, case_insensitive))
                else {
                    continue;
                };
                if let Some(account) = account {
                    matched.insert(account.to_owned());
                }
                for column in &password_columns {
                    database.execute(
                        &format!(
                            "UPDATE {} SET {} = ?1 WHERE id = ?2",
                            schema::quote(entity),
                            schema::quote(column)
                        ),
                        (hash_secret(password)?.stored, id),
                    )?;
                }
            }
        }
        let mut warnings: Vec<String> = self
            .accounts
            .keys()
            .filter(|account| !matched.contains(*account))
            .map(|account| {
                format!("account password for {account:?} matched no copied HumanUser or ApiUser")
            })
            .collect();
        warnings.sort();
        Ok(warnings)
    }
}

#[cfg(test)]
mod tests {
    //! Verify credential hashing, verification, and account-password parsing.

    use super::*;

    /// Hash a secret with a fresh salt and verify only the original secret.
    #[test]
    fn hashes_are_salted_and_verifiable() {
        let first = hash_secret("secret").unwrap();
        let second = hash_secret("secret").unwrap();
        assert_ne!(first.stored, second.stored);
        assert_eq!(first.digest.len(), 64);
        assert!(verify_secret("secret", Some(&first.stored)));
        assert!(!verify_secret("Secret", Some(&first.stored)));
        assert!(!first.stored.contains("secret"));
    }

    /// Never accept a login for accounts without a stored hash.
    #[test]
    fn empty_or_unknown_stored_values_never_match() {
        assert!(!verify_secret("", None));
        assert!(!verify_secret("", Some("")));
        assert!(!verify_secret("*******", Some("*******")));
        assert!(!verify_secret("plain", Some("plain")));
        assert!(!verify_secret("x", Some("pbkdf2-sha256$0$00$00")));
    }

    /// Parse `ACCOUNT=PASSWORD` pairs and reject ambiguous or empty values.
    #[test]
    fn parses_account_passwords() {
        let passwords = AccountPasswords::parse(vec!["*=all".into(), "alice=a=b".into()]).unwrap();
        assert_eq!(
            passwords.lookup("ALICE", true),
            Some(("a=b", Some("alice")))
        );
        assert_eq!(passwords.lookup("ALICE", false), Some(("all", None)));
        assert_eq!(passwords.lookup("bob", true), Some(("all", None)));
        assert!(AccountPasswords::parse(vec!["alice".into()]).is_err());
        assert!(AccountPasswords::parse(vec!["alice=".into()]).is_err());
        assert!(AccountPasswords::parse(vec!["=pw".into()]).is_err());
        assert!(AccountPasswords::parse(vec!["a=1".into(), "a=2".into()]).is_err());
    }
}
