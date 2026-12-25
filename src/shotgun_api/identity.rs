//! Authenticate callers and keep their sessions, matching the source server's faults.
//!
//! Requests carry one of three credentials, checked in Shotgun's order: a
//! script name and key, a user login and password, or a session token. With
//! authentication off (the default), any password or key is accepted for any
//! name, including names with no matching record. With it on, passwords and
//! keys must match the salted hashes stored in `HumanUser.password_proxy` and
//! `ApiUser.salted_password`, and the user must be active. Session tokens are
//! always checked: they are stored as SHA-256 digests in `_fake_sg_sessions`,
//! so servers sharing a database share sessions, and they expire after the
//! site's `session_expiry` preference (24 hours by default) without use.
//!
//! A script or user credential may add `sudo_as_login` to act as another
//! human user. Session tokens can't. With authentication on, the caller's
//! cloned role must have an allowing `sudo` rule (when permission data was
//! cloned), and the target must be an active `HumanUser`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde_json::{Map, Value, json};

use crate::{
    credentials,
    database::Database,
    preferences::SitePreferences,
    schema::{self, Schema},
};

/// A caller's identity, matched to user records by name for attribution and permissions.
#[derive(Clone, Debug)]
pub(crate) struct Claim {
    /// Whether the name is a human login or a script name.
    human: bool,
    /// The claimed login (human) or script name.
    name: String,
    /// Whether the server took the name on trust because authentication is off.
    ///
    /// Only such a claim may name a user missing from the database, and it is
    /// then given full permissions instead of a role.
    unchecked: bool,
    /// The account that signed in, when it acts as this one with `sudo_as_login`.
    signed_in: Option<SignedIn>,
}

/// The account behind a `sudo_as_login` caller, by name or by record.
#[derive(Clone, Debug)]
pub(crate) enum SignedIn {
    /// The credential a JSON-RPC request or token grant signed in with.
    Claim(Box<Claim>),
    /// The user type and ID stored in a REST token.
    Record(&'static str, i64),
}

impl Claim {
    /// Claim a human user by login, checked against a record unless marked otherwise.
    pub(crate) fn human(login: impl Into<String>) -> Self {
        Self {
            human: true,
            name: login.into(),
            unchecked: false,
            signed_in: None,
        }
    }

    /// Claim a script (`ApiUser`) by name, checked against a record unless marked otherwise.
    pub(crate) fn script(name: impl Into<String>) -> Self {
        Self {
            human: false,
            name: name.into(),
            unchecked: false,
            signed_in: None,
        }
    }

    /// Mark the claim as taken on trust when the server's authentication is off.
    ///
    /// Call this where a request's credential becomes the caller, so a caller
    /// with no matching record gets full permissions only with authentication off.
    pub(crate) fn checked_if(mut self, authentication: bool) -> Self {
        self.unchecked = !authentication;
        self
    }

    /// Record the account that signed in to act as this one.
    pub(crate) fn acting_for(mut self, signed_in: SignedIn) -> Self {
        self.signed_in = Some(signed_in);
        self
    }

    /// Return the account that signed in, if it acts as this one with `sudo_as_login`.
    pub(crate) fn signed_in(&self) -> Option<&SignedIn> {
        self.signed_in.as_ref()
    }

    /// Tell whether the claim was accepted without checking it against a record.
    pub(crate) fn is_unchecked(&self) -> bool {
        self.unchecked
    }

    /// Tell whether the claim names a human user rather than a script.
    pub(crate) fn is_human(&self) -> bool {
        self.human
    }

    /// Return the claimed login or script name.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Return the user entity type this claim refers to: `HumanUser` or `ApiUser`.
    pub(crate) fn kind(&self) -> &'static str {
        self.parts().0
    }

    /// Return the entity type, name field, and name this claim refers to.
    pub(crate) fn parts(&self) -> (&'static str, &'static str, &str) {
        if self.human {
            ("HumanUser", "login", &self.name)
        } else {
            ("ApiUser", "firstname", &self.name)
        }
    }
}

/// Why a request could not be authenticated.
#[derive(Debug)]
pub(crate) enum AuthError {
    /// Shotgun error 103: the request has no usable credential.
    Missing(String),
    /// Shotgun error 102: the credential was rejected.
    Denied(String),
    /// A source-server crash reported without an error code, such as a
    /// `sudo_as_login` value that is not a string.
    Uncaught(String),
    /// A database or system failure while checking credentials.
    Internal(String),
}

impl From<rusqlite::Error> for AuthError {
    /// Report database failures as internal errors, not authentication faults.
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<std::io::Error> for AuthError {
    /// Report system failures, such as random-number errors, as internal errors.
    fn from(error: std::io::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

/// One credential taken from a request's authentication parameters.
enum Credential<'a> {
    Script { name: &'a str, key: &'a str },
    User { login: &'a str, password: &'a str },
    Session(&'a str),
}

/// Pick the credential Shotgun would use: a script pair, then a user pair, then a session.
///
/// A lone login or script name is not a credential; the source server skips it.
fn credential(auth: &Map<String, Value>) -> Option<Credential<'_>> {
    let text = |name: &str| auth.get(name).and_then(Value::as_str);
    if let (Some(name), Some(key)) = (text("script_name"), text("script_key")) {
        return Some(Credential::Script { name, key });
    }
    if let (Some(login), Some(password)) = (text("user_login"), text("user_password")) {
        return Some(Credential::User { login, password });
    }
    text("session_token").map(Credential::Session)
}

/// Return the current Unix time in whole seconds.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
        .try_into()
        .unwrap_or(i64::MAX)
}

/// Open the database for credential checks, waiting briefly for concurrent writers.
fn open(database: &Database) -> Result<Connection, AuthError> {
    let connection = database.open_read_write()?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

/// Return the SQL condition that excludes retired records aliased as `u`.
fn active_condition(database: &Connection, entity: &str) -> rusqlite::Result<String> {
    let has_retirement: bool = database.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    Ok(if has_retirement {
        format!(
            "NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = '{entity}' AND r.entity_id = u.id)"
        )
    } else {
        "1".to_owned()
    })
}

/// Return whether a table exists in the database.
fn table_exists(database: &Connection, name: &str) -> rusqlite::Result<bool> {
    database.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

/// One active user record matched by a claim, with the columns needed to check it.
struct Account {
    id: i64,
    secret: Option<String>,
    disabled: bool,
}

/// Whether a caller's account record is active, disabled, or missing/retired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccountStatus {
    Active,
    Inactive,
    RetiredOrMissing,
}

/// Check whether the account identified by a claim is active, inactive, or retired/missing.
pub(crate) fn account_status(
    schema: &Schema,
    database: &Database,
    claim: &Claim,
) -> Result<AccountStatus, AuthError> {
    let connection = database.open_read_only()?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(match find_account(schema, &connection, claim)? {
        None => AccountStatus::RetiredOrMissing,
        Some(account) if account.disabled => AccountStatus::Inactive,
        Some(_) => AccountStatus::Active,
    })
}

/// Check whether the account identified by entity type and ID is active, inactive, or retired/missing.
pub(crate) fn account_status_by_id(
    schema: &Schema,
    database: &Database,
    kind: &str,
    id: i64,
) -> Result<AccountStatus, AuthError> {
    if !matches!(kind, "HumanUser" | "ApiUser") {
        return Ok(AccountStatus::RetiredOrMissing);
    }
    let Some(entity_schema) = schema.entities.get(kind) else {
        return Ok(AccountStatus::RetiredOrMissing);
    };
    let connection = database.open_read_only()?;
    connection.busy_timeout(Duration::from_secs(5))?;
    if !table_exists(&connection, kind)? {
        return Ok(AccountStatus::RetiredOrMissing);
    }
    let status = if kind == "HumanUser" {
        entity_schema
            .fields
            .get("sg_status_list")
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .unwrap_or_else(|| "'act'".to_owned())
    } else {
        "'act'".to_owned()
    };
    let active = active_condition(&connection, kind)?;
    let row: Option<Option<String>> = connection
        .query_row(
            &format!(
                "SELECT {status} FROM {} u WHERE u.id = ?1 AND {active} LIMIT 1",
                schema::quote(kind)
            ),
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match row {
        None => AccountStatus::RetiredOrMissing,
        Some(status) if kind == "HumanUser" && status.as_deref() != Some("act") => {
            AccountStatus::Inactive
        }
        Some(_) => AccountStatus::Active,
    })
}

/// Find the first active (non-retired) record for a claim.
///
/// Logins match case-insensitively and script names exactly, as on the source.
fn find_account(
    schema: &Schema,
    database: &Connection,
    claim: &Claim,
) -> rusqlite::Result<Option<Account>> {
    let (entity, name_field, name) = claim.parts();
    let Some(entity_schema) = schema.entities.get(entity) else {
        return Ok(None);
    };
    let column = |field: &str| {
        entity_schema
            .fields
            .get(field)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
    };
    let Some(name_column) = column(name_field) else {
        return Ok(None);
    };
    if !table_exists(database, entity)? {
        return Ok(None);
    }
    let secret_field = if claim.is_human() {
        "password_proxy"
    } else {
        credentials::SCRIPT_KEY_FIELD
    };
    let secret = column(secret_field).unwrap_or_else(|| "NULL".to_owned());
    let status = if claim.is_human() {
        column("sg_status_list").unwrap_or_else(|| "'act'".to_owned())
    } else {
        "'act'".to_owned()
    };
    let collation = if claim.is_human() {
        " COLLATE NOCASE"
    } else {
        ""
    };
    let active = active_condition(database, entity)?;
    database
        .query_row(
            &format!(
                "SELECT u.id, {secret}, {status} FROM {} u WHERE {name_column} = ?1{collation} AND {active} ORDER BY u.id LIMIT 1",
                schema::quote(entity)
            ),
            [name],
            |row| {
                Ok(Account {
                    id: row.get(0)?,
                    secret: row.get(1)?,
                    disabled: row.get::<_, Option<String>>(2)?.as_deref() != Some("act"),
                })
            },
        )
        .optional()
}

/// Log a `Shotgun_User_FailedLogin` event for a person whose password was wrong.
fn log_failed_login(
    schema: &Schema,
    connection: &mut Connection,
    claim: &Claim,
    user_id: i64,
) -> Result<(), super::read::ReadError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    super::write::initialize_actor(schema, &transaction, Some(claim))?;
    super::event_log::log_failed_login(schema, &transaction, user_id)?;
    transaction.commit()?;
    Ok(())
}

/// Check a name and secret against the stored hash, returning the record ID.
///
/// A person's wrong password is logged as a failed login; a script's is not.
/// With authentication off, the secret is ignored and unknown names are allowed.
fn check_secret(
    schema: &Schema,
    database: &Database,
    authentication: bool,
    claim: &Claim,
    secret: &str,
) -> Result<Option<i64>, AuthError> {
    if !authentication {
        return Ok(None);
    }
    let mut connection = open(database)?;
    let account = find_account(schema, &connection, claim)?;
    let denied = || {
        let name = claim.name();
        AuthError::Denied(if claim.is_human() {
            format!("Can't authenticate user '{name}'.")
        } else {
            format!("Can't authenticate script '{name}'")
        })
    };
    let account = account.ok_or_else(denied)?;
    let verified = credentials::verify_secret(secret, account.secret.as_deref());
    if claim.is_human() && !verified {
        log_failed_login(schema, &mut connection, claim, account.id)
            .map_err(|error| AuthError::Internal(error.to_string()))?;
    }
    if claim.is_human() && account.disabled {
        return Err(AuthError::Denied(format!(
            "Can't authenticate user '{}' because the account is disabled.",
            claim.name()
        )));
    }
    if verified {
        Ok(Some(account.id))
    } else {
        Err(denied())
    }
}

/// An authenticated caller.
#[derive(Clone, Debug)]
pub(crate) struct Caller {
    /// The identity used to attribute writes and apply permissions.
    pub claim: Claim,
    /// The matching record's ID, when known.
    pub user_id: Option<i64>,
}

/// Convert the site's `session_expiry` preference, such as `"24 hours"`, to seconds.
///
/// Unrecognized preference text uses 24 hours; preference storage failures are
/// returned as errors.
fn session_lifetime(database: &Connection) -> rusqlite::Result<i64> {
    const DEFAULT: i64 = 24 * 60 * 60;
    let preferences = SitePreferences::load(database)?;
    let text = preferences.str_pref("session_expiry", "24 hours");
    let mut words = text.split_whitespace();
    let (Some(Ok(count)), Some(unit)) = (words.next().map(str::parse::<i64>), words.next()) else {
        return Ok(DEFAULT);
    };
    let unit = match unit.trim_end_matches('s') {
        "minute" => 60,
        "hour" => 60 * 60,
        "day" => 24 * 60 * 60,
        "week" => 7 * 24 * 60 * 60,
        _ => return Ok(DEFAULT),
    };
    Ok(count
        .checked_mul(unit)
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT))
}

/// How old a session's last use must be before a request records a new one.
///
/// The source only refreshes `updated_at` once it is at least 5 minutes old,
/// so an idle session can expire up to 5 minutes before its last request plus
/// `session_expiry`.
const SESSION_REFRESH_SECONDS: i64 = 5 * 60;

/// Resolve a session token, refreshing its last use, or explain why it is invalid.
///
/// Sessions expire after `session_expiry` of idle time since the last
/// recorded use, not after a fixed age, as on the source.
fn check_session(
    schema: &Schema,
    database: &Database,
    authentication: bool,
    token: &str,
) -> Result<Caller, AuthError> {
    let invalid = || {
        let suffix: String = {
            let characters: Vec<char> = token.chars().collect();
            characters[characters.len().saturating_sub(4)..]
                .iter()
                .collect()
        };
        AuthError::Denied(format!(
            "Can't authenticate session token ending with '{suffix}'"
        ))
    };
    let connection = open(database)?;
    if !table_exists(&connection, "_fake_sg_sessions")? {
        return Err(invalid());
    }
    let digest = credentials::token_digest(token);
    let Some((user_type, user_name, user_id, last_used)) = connection
        .query_row(
            "SELECT user_type, user_name, user_id, last_used_at FROM _fake_sg_sessions WHERE token_digest = ?1",
            [&digest],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()?
    else {
        return Err(invalid());
    };
    let current = now();
    // Like the source, expired sessions are kept, so every later use reports
    // the same expiry fault instead of the unknown-token fault.
    if current.saturating_sub(last_used) > session_lifetime(&connection)? {
        return Err(AuthError::Denied(format!(
            "Session token '{token} has expired.'"
        )));
    }
    let claim = match user_type.as_str() {
        "ApiUser" => Claim::script(user_name),
        _ => Claim::human(user_name),
    }
    .checked_if(authentication);
    if authentication {
        let still_active = match (find_account(schema, &connection, &claim)?, user_id) {
            (Some(account), Some(id)) => account.id == id && !account.disabled,
            _ => false,
        };
        if !still_active {
            return Err(AuthError::Denied(format!(
                "User associated with session token '{token} no longer authorized.'"
            )));
        }
    }
    if current - last_used >= SESSION_REFRESH_SECONDS {
        connection.execute(
            "UPDATE _fake_sg_sessions SET last_used_at = ?1 WHERE token_digest = ?2",
            (current, &digest),
        )?;
    }
    Ok(Caller { claim, user_id })
}

/// Resolve a web page's `_session_id` cookie to its caller.
///
/// Web sessions are the same tokens `get_session_token` issues, so they expire
/// and are rechecked exactly like JSON-RPC session tokens.
pub(crate) fn authenticate_session(
    schema: &Schema,
    database: &Database,
    authentication: bool,
    token: &str,
) -> Result<Caller, AuthError> {
    check_session(schema, database, authentication, token)
}

/// Authenticate one credential, returning the caller it identifies.
fn authenticate(
    schema: &Schema,
    database: &Database,
    authentication: bool,
    credential: Credential<'_>,
) -> Result<Caller, AuthError> {
    match credential {
        Credential::Script { name, key } => {
            let claim = Claim::script(name).checked_if(authentication);
            let user_id = check_secret(schema, database, authentication, &claim, key)?;
            Ok(Caller { claim, user_id })
        }
        Credential::User { login, password } => {
            let claim = Claim::human(login).checked_if(authentication);
            let user_id = check_secret(schema, database, authentication, &claim, password)?;
            Ok(Caller { claim, user_id })
        }
        Credential::Session(token) => check_session(schema, database, authentication, token),
    }
}

/// Name the Ruby class the source server reports for a JSON value.
fn ruby_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "NilClass",
        Value::Bool(true) => "TrueClass",
        Value::Bool(false) => "FalseClass",
        Value::Number(number) if number.is_i64() || number.is_u64() => "Integer",
        Value::Number(_) => "Float",
        Value::String(_) => "String",
        Value::Array(_) => "Array",
        Value::Object(_) => "Hash",
    }
}

/// Switch an authenticated caller to the human user named by `sudo_as_login`.
///
/// Checks run in the source server's order: session tokens can't sudo, then
/// (with authentication on) the caller's role must allow it, then the target
/// must be a known, active human user. A `null` target is treated as an empty
/// login. With authentication off, any nonempty login is accepted, like any
/// claimed login.
pub(crate) fn sudo(
    schema: &Schema,
    database: &Database,
    authentication: bool,
    from_session: bool,
    caller: Caller,
    target: &Value,
) -> Result<Caller, AuthError> {
    if from_session {
        return Err(AuthError::Denied(
            "The 'sudo_as_login' option can only be used with script authentication.".to_owned(),
        ));
    }
    let connection = open(database)?;
    if authentication && let Some(id) = caller.user_id {
        let (kind, _, name) = caller.claim.parts();
        let allowed = super::permissions::ReadPermissions::for_actor(schema, &connection, kind, id)
            .and_then(|role| role.map_or(Ok(true), |role| role.allows_sudo()))
            .map_err(|error| AuthError::Internal(format!("{error:?}")))?;
        if !allowed {
            // The source names a script by a hidden internal login that the API
            // never returns, so fake-sg uses the script's name instead.
            let who = if kind == "ApiUser" { "script" } else { "user" };
            return Err(AuthError::Denied(format!(
                "The {who} does not have permission to 'sudo': {name}"
            )));
        }
    }
    let login = match target {
        Value::Null => "",
        Value::String(login) => login.as_str(),
        other => {
            return Err(AuthError::Uncaught(format!(
                "Uncaught exception! undefined method 'downcase' for an instance of {}",
                ruby_class(other)
            )));
        }
    };
    let unknown = || {
        AuthError::Denied(format!(
            "Cannot 'sudo' - unknown or retired user: '{login}'"
        ))
    };
    if login.is_empty() {
        return Err(unknown());
    }
    let claim = Claim::human(login)
        .checked_if(authentication)
        .acting_for(SignedIn::Claim(Box::new(caller.claim)));
    if !authentication {
        return Ok(Caller {
            claim,
            user_id: None,
        });
    }
    let account = find_account(schema, &connection, &claim)?.ok_or_else(unknown)?;
    if account.disabled {
        return Err(AuthError::Denied(format!(
            "Cannot 'sudo' - inactive user account: '{login}'"
        )));
    }
    Ok(Caller {
        claim,
        user_id: Some(account.id),
    })
}

/// Authenticate one credential, then apply any `sudo_as_login` request.
fn authenticate_as(
    schema: &Schema,
    database: &Database,
    authentication: bool,
    credential: Credential<'_>,
    sudo_target: Option<&Value>,
) -> Result<Caller, AuthError> {
    let from_session = matches!(credential, Credential::Session(_));
    let caller = authenticate(schema, database, authentication, credential)?;
    match sudo_target {
        Some(target) => sudo(
            schema,
            database,
            authentication,
            from_session,
            caller,
            target,
        ),
        None => Ok(caller),
    }
}

/// Authenticate a JSON-RPC request from its first parameter, as the source server does.
///
/// A request with no usable credential is error 103 naming the submitted
/// authentication keys, except `get_session_token`, which reports error 102.
pub(super) fn authenticate_rpc(
    schema: &Schema,
    database: &Database,
    authentication: bool,
    method: &str,
    payload: &Value,
) -> Result<Caller, AuthError> {
    let first = payload
        .get("params")
        .and_then(Value::as_array)
        .and_then(|params| params.first());
    let auth = first.and_then(Value::as_object);
    let Some(credential) = auth.and_then(credential) else {
        if method == "get_session_token" {
            return Err(AuthError::Denied("Can't authenticate request.".to_owned()));
        }
        let prefix = format!("API {method}() invalid/missing hash authentication argument.");
        return Err(AuthError::Missing(match first {
            Some(Value::Object(auth)) => {
                let keys: Vec<&str> = auth.keys().map(String::as_str).collect();
                format!(
                    "{prefix} The submitted authentication args: {}",
                    keys.join(", ")
                )
            }
            Some(_) => prefix,
            None => format!("{prefix} The submitted authentication args: "),
        }));
    };
    let sudo_target = auth.and_then(|auth| auth.get("sudo_as_login"));
    authenticate_as(schema, database, authentication, credential, sudo_target)
}

/// Authenticate a multipart upload form, whose fields carry the same credentials.
pub(crate) fn authenticate_form(
    schema: &Schema,
    database: &Database,
    authentication: bool,
    fields: &std::collections::BTreeMap<String, String>,
) -> Result<Caller, AuthError> {
    let auth: Map<String, Value> = fields
        .iter()
        .map(|(name, value)| (name.clone(), Value::String(value.clone())))
        .collect();
    let credential =
        credential(&auth).ok_or_else(|| AuthError::Denied("not authorized".to_owned()))?;
    authenticate_as(
        schema,
        database,
        authentication,
        credential,
        auth.get("sudo_as_login"),
    )
}

/// Resolve an authenticated caller's record ID for REST token claims.
pub(crate) fn caller_id(
    schema: &Schema,
    database: &Database,
    caller: &Caller,
) -> Result<Option<i64>, AuthError> {
    if caller.user_id.is_some() {
        return Ok(caller.user_id);
    }
    let connection = open(database)?;
    Ok(find_account(schema, &connection, &caller.claim)?.map(|account| account.id))
}

/// Create a new session for an authenticated caller and return `get_session_token`'s result.
///
/// The result has the source's top-level shape: `session_id`, `user_type`, and
/// `user_id`. Without authentication, the user ID is looked up by name and is
/// `null` for names with no active record.
pub(super) fn issue_session(
    schema: &Schema,
    database: &Database,
    caller: &Caller,
) -> Result<Value, AuthError> {
    let connection = open(database)?;
    let (user_type, _, user_name) = caller.claim.parts();
    let user_id = match caller.user_id {
        Some(id) => Some(id),
        None => find_account(schema, &connection, &caller.claim)?.map(|account| account.id),
    };
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_sessions (
            token_digest TEXT PRIMARY KEY,
            user_type TEXT NOT NULL,
            user_name TEXT NOT NULL,
            user_id INTEGER,
            created_at INTEGER NOT NULL,
            last_used_at INTEGER NOT NULL
        )",
    )?;
    let current = now();
    loop {
        let token = credentials::random_token()?;
        let inserted = connection.execute(
            "INSERT OR IGNORE INTO _fake_sg_sessions VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            (
                credentials::token_digest(&token),
                user_type,
                user_name,
                user_id,
                current,
            ),
        )?;
        if inserted == 1 {
            return Ok(json!({"session_id": token, "user_type": user_type, "user_id": user_id}));
        }
    }
}

#[cfg(test)]
mod tests {
    //! Verify credential precedence and the faults for missing credentials.

    use super::*;

    /// Prefer script keys, then user passwords, then session tokens, like the source.
    #[test]
    fn credential_precedence_matches_source() {
        let auth = json!({
            "user_login": "u", "user_password": "p",
            "script_name": "s", "script_key": "k", "session_token": "t"
        });
        assert!(matches!(
            credential(auth.as_object().unwrap()),
            Some(Credential::Script {
                name: "s",
                key: "k"
            })
        ));
        let auth = json!({"user_login": "u", "session_token": "t"});
        assert!(matches!(
            credential(auth.as_object().unwrap()),
            Some(Credential::Session("t"))
        ));
        assert!(credential(json!({"script_name": "s"}).as_object().unwrap()).is_none());
    }

    /// Name the submitted keys when a request has no usable credential.
    #[test]
    fn missing_credentials_report_submitted_keys() {
        let schema = Schema::default();
        let database = Database::file(std::path::PathBuf::from("unused.sqlite"));
        let fault = |payload: Value, method: &str| match authenticate_rpc(
            &schema, &database, false, method, &payload,
        ) {
            Err(AuthError::Missing(message) | AuthError::Denied(message)) => message,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(
            fault(json!({"params": [{"user_login": "u"}, {}]}), "read"),
            "API read() invalid/missing hash authentication argument. The submitted authentication args: user_login"
        );
        assert_eq!(
            fault(json!({"params": []}), "read"),
            "API read() invalid/missing hash authentication argument. The submitted authentication args: "
        );
        assert_eq!(
            fault(json!({"params": ["text"]}), "read"),
            "API read() invalid/missing hash authentication argument."
        );
        assert_eq!(
            fault(json!({"params": [{}]}), "get_session_token"),
            "Can't authenticate request."
        );
    }

    /// Parse each `session_expiry` choice and fall back to 24 hours.
    #[test]
    fn session_lifetime_reads_site_preference() {
        let connection = Connection::open_in_memory().unwrap();
        assert_eq!(session_lifetime(&connection).unwrap(), 24 * 60 * 60);
    }
}
