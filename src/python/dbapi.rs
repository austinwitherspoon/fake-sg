//! DB-API 2.0 connections from Python to the SQLite database a running server uses.
//!
//! `ServerInfo.db()` opens a [`PyDatabase`]: its own SQLite connection to the
//! server's [`Database`], whether that is a file or a named in-memory
//! database. Python's `sqlite3` module links a different SQLite library than
//! the server, so it cannot open the server's in-memory databases; this module
//! is how Python reaches them, with the same API as `sqlite3.Connection`.
//!
//! Transactions follow `sqlite3` (Python 3.12+): `autocommit=False` keeps a
//! transaction open at all times, as PEP 249 asks; `autocommit=True` leaves
//! SQLite in autocommit mode; and `LEGACY_TRANSACTION_CONTROL` begins a
//! transaction implicitly before INSERT, UPDATE, DELETE, and REPLACE, which is
//! `sqlite3.connect()`'s default. While a transaction holds a lock, the server's
//! own connections wait for it (up to the busy timeout) like any other SQLite
//! connection would. Exceptions follow `sqlite3`'s mapping of SQLite result
//! codes to the DB-API exception classes.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, MutexGuard},
};

use pyo3::{
    exceptions::{PyException, PyMemoryError, PyOverflowError, PyValueError},
    prelude::*,
    types::{
        PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyMapping, PyMemoryView, PySequence,
        PyString, PyTuple,
    },
};
use rusqlite::{
    Connection, Statement, ffi,
    types::{Value, ValueRef},
};

use crate::database::Database;

/// Define a DB-API exception class in the `fake_sg` module.
///
/// With the `stub-gen` feature it is also recorded for the typing stub with
/// its real base class; pyo3-stub-gen's own macro names every base as a
/// builtin, which is wrong for exceptions that subclass `Error`.
macro_rules! create_exception {
    (fake_sg, $name:ident, $base:ty, $doc:expr) => {
        pyo3::create_exception!(fake_sg, $name, $base, $doc);

        #[cfg(feature = "stub-gen")]
        impl pyo3_stub_gen::PyStubType for $name {
            /// Refer to the exception as a class defined in `fake_sg`.
            fn type_output() -> pyo3_stub_gen::TypeInfo {
                pyo3_stub_gen::TypeInfo::locally_defined(stringify!($name), "fake_sg".into())
            }
        }

        #[cfg(feature = "stub-gen")]
        pyo3_stub_gen::impl_py_runtime_type!($name);

        #[cfg(feature = "stub-gen")]
        pyo3_stub_gen::inventory::submit! {
            pyo3_stub_gen::type_info::PyClassInfo {
                pyclass_name: stringify!($name),
                struct_id: std::any::TypeId::of::<$name>,
                getters: &[],
                setters: &[],
                module: Some("fake_sg"),
                doc: $doc,
                bases: &[|| <$base as pyo3_stub_gen::PyStubType>::type_output()],
                has_eq: false,
                has_ord: false,
                has_hash: false,
                has_str: false,
                subclass: true,
            }
        }
    };
}

create_exception!(
    fake_sg,
    Warning,
    PyException,
    "DB-API warning about database operations, such as data truncation."
);
create_exception!(
    fake_sg,
    Error,
    PyException,
    "Base class of every DB-API error raised by fake_sg.Database."
);
create_exception!(
    fake_sg,
    InterfaceError,
    Error,
    "Misuse of the database interface rather than of the database itself."
);
create_exception!(
    fake_sg,
    DatabaseError,
    Error,
    "Error reported by the SQLite database."
);
create_exception!(
    fake_sg,
    DataError,
    DatabaseError,
    "A value was too large or could not be decoded."
);
create_exception!(
    fake_sg,
    OperationalError,
    DatabaseError,
    "SQL failed to run, for example a syntax error, missing table, or locked database."
);
create_exception!(
    fake_sg,
    IntegrityError,
    DatabaseError,
    "A constraint such as UNIQUE, NOT NULL, or a foreign key failed."
);
create_exception!(
    fake_sg,
    InternalError,
    DatabaseError,
    "SQLite reported an internal error."
);
create_exception!(
    fake_sg,
    ProgrammingError,
    DatabaseError,
    "Wrong use of the API, such as bad parameters or a closed database or cursor."
);
create_exception!(
    fake_sg,
    NotSupportedError,
    DatabaseError,
    "The database does not support the requested operation."
);

/// The `autocommit` value that selects `sqlite3`'s legacy transaction control.
pub(super) const LEGACY_TRANSACTION_CONTROL: i64 = -1;

/// Register the DB-API exception classes on the `fake_sg` Python module.
pub(super) fn add_exceptions(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.add("Warning", py.get_type::<Warning>())?;
    module.add("Error", py.get_type::<Error>())?;
    module.add("InterfaceError", py.get_type::<InterfaceError>())?;
    module.add("DatabaseError", py.get_type::<DatabaseError>())?;
    module.add("DataError", py.get_type::<DataError>())?;
    module.add("OperationalError", py.get_type::<OperationalError>())?;
    module.add("IntegrityError", py.get_type::<IntegrityError>())?;
    module.add("InternalError", py.get_type::<InternalError>())?;
    module.add("ProgrammingError", py.get_type::<ProgrammingError>())?;
    module.add("NotSupportedError", py.get_type::<NotSupportedError>())?;
    Ok(())
}

/// Why one Python parameter value cannot be bound, reported only if the
/// statement actually uses it, as `sqlite3` does for unused mapping keys.
#[derive(Clone)]
enum BindProblem {
    /// An `int` outside SQLite's 64-bit integer range.
    Overflow,
    /// A value of a type SQLite cannot store, with the type's name.
    Unsupported(String),
}

/// One parameter value converted from Python, or why it cannot be bound.
type Bindable = Result<Value, BindProblem>;

/// Statement parameters converted from Python before the GIL is released.
enum Parameters {
    /// Values for `?` placeholders, in order.
    Positional(Vec<Bindable>),
    /// Values for `:name` placeholders, keyed by name without the prefix.
    Named(HashMap<String, Bindable>),
}

/// Failure while running SQL without the GIL; converted to a Python exception after.
enum ExecError {
    /// SQLite or rusqlite rejected the operation.
    Sqlite(rusqlite::Error),
    /// A failure already expressed as a Python exception.
    Python(PyErr),
}

impl From<rusqlite::Error> for ExecError {
    /// Keep the SQLite error so its result code picks the exception class.
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<PyErr> for ExecError {
    /// Carry a Python exception through code that runs without the GIL.
    fn from(error: PyErr) -> Self {
        Self::Python(error)
    }
}

impl From<ExecError> for PyErr {
    /// Raise SQLite failures as the DB-API exception `sqlite3` would use.
    fn from(error: ExecError) -> Self {
        match error {
            ExecError::Sqlite(error) => sqlite_error(error),
            ExecError::Python(error) => error,
        }
    }
}

/// Map a rusqlite error to the DB-API exception class `sqlite3` uses for it.
fn sqlite_error(error: rusqlite::Error) -> PyErr {
    let message = error.to_string();
    match &error {
        rusqlite::Error::SqliteFailure(failure, _) => match failure.extended_code & 0xff {
            ffi::SQLITE_INTERNAL | ffi::SQLITE_NOTFOUND => InternalError::new_err(message),
            ffi::SQLITE_NOMEM => PyMemoryError::new_err(message),
            ffi::SQLITE_ERROR
            | ffi::SQLITE_PERM
            | ffi::SQLITE_ABORT
            | ffi::SQLITE_BUSY
            | ffi::SQLITE_LOCKED
            | ffi::SQLITE_READONLY
            | ffi::SQLITE_INTERRUPT
            | ffi::SQLITE_IOERR
            | ffi::SQLITE_FULL
            | ffi::SQLITE_CANTOPEN
            | ffi::SQLITE_PROTOCOL
            | ffi::SQLITE_EMPTY
            | ffi::SQLITE_SCHEMA => OperationalError::new_err(message),
            ffi::SQLITE_TOOBIG => DataError::new_err(message),
            ffi::SQLITE_CONSTRAINT | ffi::SQLITE_MISMATCH => IntegrityError::new_err(message),
            ffi::SQLITE_MISUSE | ffi::SQLITE_RANGE => InterfaceError::new_err(message),
            _ => DatabaseError::new_err(message),
        },
        rusqlite::Error::MultipleStatement => {
            ProgrammingError::new_err("You can only execute one statement at a time.")
        }
        rusqlite::Error::InvalidParameterCount(..)
        | rusqlite::Error::InvalidParameterName(_)
        | rusqlite::Error::ExecuteReturnedResults => ProgrammingError::new_err(message),
        _ => DatabaseError::new_err(message),
    }
}

/// Convert one Python value to a SQLite value, as `sqlite3` adapts its built-in types.
///
/// `None`, `bool`, `int`, `float`, `str`, and bytes-like values are supported.
/// Unsupported types and out-of-range integers are returned as a
/// [`BindProblem`] so they only fail if the statement uses them.
fn to_value(value: &Bound<'_, PyAny>) -> PyResult<Bindable> {
    Ok(Ok(if value.is_none() {
        Value::Null
    } else if let Ok(flag) = value.cast::<PyBool>() {
        Value::Integer(i64::from(flag.is_true()))
    } else if value.is_instance_of::<PyInt>() {
        match value.extract::<i64>() {
            Ok(integer) => Value::Integer(integer),
            Err(_) => return Ok(Err(BindProblem::Overflow)),
        }
    } else if value.is_instance_of::<PyFloat>() {
        Value::Real(value.extract()?)
    } else if let Ok(text) = value.cast::<PyString>() {
        Value::Text(text.to_str()?.to_owned())
    } else if let Ok(bytes) = value.cast::<PyBytes>() {
        Value::Blob(bytes.as_bytes().to_vec())
    } else if let Ok(bytes) = value.cast::<PyByteArray>() {
        Value::Blob(bytes.to_vec())
    } else if value.is_instance_of::<PyMemoryView>() {
        let bytes = value.py().get_type::<PyBytes>().call1((value,))?;
        Value::Blob(bytes.cast::<PyBytes>()?.as_bytes().to_vec())
    } else {
        let name = value.get_type().name()?.to_string();
        return Ok(Err(BindProblem::Unsupported(name)));
    }))
}

/// Convert a Python parameters argument: a sequence for `?` placeholders or a
/// mapping for named ones. `None` means no parameters.
fn parameters(parameters: Option<&Bound<'_, PyAny>>) -> PyResult<Parameters> {
    let Some(parameters) = parameters.filter(|parameters| !parameters.is_none()) else {
        return Ok(Parameters::Positional(Vec::new()));
    };
    if parameters.is_instance_of::<PyDict>() || parameters.cast::<PyMapping>().is_ok() {
        let mut named = HashMap::new();
        for item in parameters.call_method0("items")?.try_iter()? {
            let (key, value): (Bound<'_, PyAny>, Bound<'_, PyAny>) = item?.extract()?;
            if let Ok(key) = key.extract::<String>() {
                named.insert(key, to_value(&value)?);
            }
        }
        return Ok(Parameters::Named(named));
    }
    let is_text = parameters.is_instance_of::<PyString>() || parameters.is_instance_of::<PyBytes>();
    if is_text || parameters.cast::<PySequence>().is_err() {
        return Err(ProgrammingError::new_err(
            "parameters are of unsupported type",
        ));
    }
    let values = parameters
        .try_iter()?
        .map(|value| to_value(&value?))
        .collect::<PyResult<_>>()?;
    Ok(Parameters::Positional(values))
}

/// Return a converted parameter value, or the exception for why it cannot be bound.
fn bindable<'a>(value: &'a Bindable, label: &str) -> Result<&'a Value, ExecError> {
    value.as_ref().map_err(|problem| {
        ExecError::Python(match problem {
            BindProblem::Overflow => {
                PyOverflowError::new_err("Python int too large to convert to SQLite INTEGER")
            }
            BindProblem::Unsupported(name) => ProgrammingError::new_err(format!(
                "Error binding parameter {label}: type '{name}' is not supported"
            )),
        })
    })
}

/// Bind every placeholder of `statement`, failing as `sqlite3` does on a
/// count mismatch, an unnamed placeholder with a mapping, or a missing name.
fn bind(statement: &mut Statement<'_>, parameters: &Parameters) -> Result<(), ExecError> {
    let count = statement.parameter_count();
    match parameters {
        Parameters::Positional(values) => {
            if values.len() != count {
                return Err(ProgrammingError::new_err(format!(
                    "Incorrect number of bindings supplied. The current statement uses \
                     {count}, and there are {} supplied.",
                    values.len()
                ))
                .into());
            }
            for (index, value) in values.iter().enumerate() {
                let value = bindable(value, &(index + 1).to_string())?;
                statement.raw_bind_parameter(index + 1, value)?;
            }
        }
        Parameters::Named(values) => {
            for index in 1..=count {
                let Some(name) = statement.parameter_name(index).map(str::to_owned) else {
                    return Err(ProgrammingError::new_err(format!(
                        "Binding {index} has no name, but you supplied a dictionary \
                         (which has only names)."
                    ))
                    .into());
                };
                let value = values.get(&name[1..]).ok_or_else(|| {
                    ProgrammingError::new_err(format!(
                        "You did not supply a value for binding parameter {name}."
                    ))
                })?;
                statement.raw_bind_parameter(index, bindable(value, &name)?)?;
            }
        }
    }
    Ok(())
}

/// What kind of change a statement makes, judged by its first keyword like `sqlite3`.
struct StatementKind {
    /// INSERT, UPDATE, DELETE, or REPLACE: `rowcount` reports changed rows.
    changes_rows: bool,
    /// INSERT or REPLACE: `lastrowid` reports the inserted rowid.
    inserts: bool,
}

/// Classify `sql` by its first keyword after whitespace and comments.
fn statement_kind(sql: &str) -> StatementKind {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if let Some(comment) = rest.strip_prefix("--") {
            rest = comment.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, after)| after);
        } else {
            break;
        }
    }
    let keyword: String = rest
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase();
    StatementKind {
        changes_rows: matches!(keyword.as_str(), "insert" | "update" | "delete" | "replace"),
        inserts: matches!(keyword.as_str(), "insert" | "replace"),
    }
}

/// Everything a cursor reports after running one statement.
#[derive(Default)]
struct Outcome {
    /// Result column names, or `None` for statements that return no columns.
    columns: Option<Vec<String>>,
    /// Every result row, read before the database is released.
    rows: Vec<Vec<Value>>,
    /// Changed rows for DML statements, otherwise -1.
    rowcount: i64,
    /// New rowid after an INSERT or REPLACE, otherwise unchanged.
    lastrowid: Option<i64>,
}

/// Copy one result row, failing like `sqlite3` when TEXT is not valid UTF-8.
fn read_row(row: &rusqlite::Row<'_>, columns: &[String]) -> Result<Vec<Value>, ExecError> {
    (0..columns.len())
        .map(|index| {
            Ok(match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(integer) => Value::Integer(integer),
                ValueRef::Real(real) => Value::Real(real),
                ValueRef::Text(text) => {
                    Value::Text(String::from_utf8(text.to_vec()).map_err(|_| {
                        OperationalError::new_err(format!(
                            "Could not decode to UTF-8 column '{}'",
                            columns[index]
                        ))
                    })?)
                }
                ValueRef::Blob(blob) => Value::Blob(blob.to_vec()),
            })
        })
        .collect()
}

/// Prepare `sql` as one statement; `None` when it is empty or only comments.
fn prepare<'c>(connection: &'c Connection, sql: &str) -> Result<Option<Statement<'c>>, ExecError> {
    match connection.prepare(sql) {
        Ok(statement) => Ok(Some(statement)),
        Err(rusqlite::Error::Empty) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Run one statement and read all of its rows.
fn execute_one(
    connection: &Connection,
    sql: &str,
    parameters: &Parameters,
) -> Result<Outcome, ExecError> {
    let Some(mut statement) = prepare(connection, sql)? else {
        return Ok(Outcome {
            rowcount: -1,
            ..Outcome::default()
        });
    };
    bind(&mut statement, parameters)?;
    let columns: Vec<String> = statement.column_names().map(String::from).collect();
    let mut rows = Vec::new();
    let mut query = statement.raw_query();
    while let Some(row) = query.next()? {
        rows.push(read_row(row, &columns)?);
    }
    drop(query);
    drop(statement);
    let kind = statement_kind(sql);
    Ok(Outcome {
        columns: (!columns.is_empty()).then_some(columns),
        rows,
        rowcount: if kind.changes_rows {
            i64::try_from(connection.changes()).unwrap_or(i64::MAX)
        } else {
            -1
        },
        lastrowid: kind.inserts.then(|| connection.last_insert_rowid()),
    })
}

/// Run one DML statement once per parameter set, returning the total changed
/// rows (or -1 for statements that change none).
fn execute_many(
    connection: &Connection,
    sql: &str,
    batches: &[Parameters],
) -> Result<i64, ExecError> {
    let Some(mut statement) = prepare(connection, sql)? else {
        return Ok(-1);
    };
    if statement.column_count() > 0 {
        return Err(
            ProgrammingError::new_err("executemany() can only execute DML statements.").into(),
        );
    }
    let mut total: i64 = 0;
    for parameters in batches {
        bind(&mut statement, parameters)?;
        statement.raw_execute()?;
        total += i64::try_from(connection.changes()).unwrap_or(i64::MAX);
    }
    Ok(if statement_kind(sql).changes_rows {
        total
    } else {
        -1
    })
}

/// Convert a SQLite value to the Python type `sqlite3` returns for it.
fn to_python(py: Python<'_>, value: Value) -> PyResult<Bound<'_, PyAny>> {
    Ok(match value {
        Value::Null => py.None().into_bound(py),
        Value::Integer(integer) => integer.into_pyobject(py)?.into_any(),
        Value::Real(real) => real.into_pyobject(py)?.into_any(),
        Value::Text(text) => text.into_pyobject(py)?.into_any(),
        Value::Blob(blob) => PyBytes::new(py, &blob).into_any(),
    })
}

/// How a connection controls transactions, like `sqlite3.Connection.autocommit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Autocommit {
    /// Begin a transaction before INSERT, UPDATE, DELETE, and REPLACE when
    /// `isolation_level` is not None (`sqlite3.LEGACY_TRANSACTION_CONTROL`).
    Legacy,
    /// SQLite's autocommit mode: statements commit unless the SQL itself
    /// begins a transaction.
    On,
    /// Always keep a transaction open; commit() and rollback() start the next one.
    Off,
}

impl<'a, 'py> FromPyObject<'a, 'py> for Autocommit {
    type Error = PyErr;

    /// Accept True, False, or LEGACY_TRANSACTION_CONTROL (-1), as sqlite3 does.
    fn extract(value: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        if let Ok(flag) = value.cast::<PyBool>() {
            return Ok(if flag.is_true() { Self::On } else { Self::Off });
        }
        if value.extract::<i64>().ok() == Some(LEGACY_TRANSACTION_CONTROL) {
            return Ok(Self::Legacy);
        }
        Err(PyValueError::new_err(
            "autocommit must be True, False, or fake_sg.LEGACY_TRANSACTION_CONTROL",
        ))
    }
}

impl<'py> IntoPyObject<'py> for Autocommit {
    type Target = PyAny;
    type Output = Bound<'py, PyAny>;
    type Error = PyErr;

    /// Report True, False, or LEGACY_TRANSACTION_CONTROL (-1), as sqlite3 does.
    fn into_pyobject(self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        Ok(match self {
            Self::On => PyBool::new(py, true).to_owned().into_any(),
            Self::Off => PyBool::new(py, false).to_owned().into_any(),
            Self::Legacy => LEGACY_TRANSACTION_CONTROL.into_pyobject(py)?.into_any(),
        })
    }
}

#[cfg(feature = "stub-gen")]
impl pyo3_stub_gen::PyStubType for Autocommit {
    /// A bool, or the integer LEGACY_TRANSACTION_CONTROL.
    fn type_output() -> pyo3_stub_gen::TypeInfo {
        pyo3_stub_gen::TypeInfo::unqualified("bool | int")
    }
}

/// Check and normalize an isolation level: "", "DEFERRED", "IMMEDIATE",
/// "EXCLUSIVE" (any case), or None for no implicit transactions.
fn isolation_level(level: Option<String>) -> PyResult<Option<String>> {
    let Some(level) = level else {
        return Ok(None);
    };
    let level = level.to_ascii_uppercase();
    if matches!(level.as_str(), "" | "DEFERRED" | "IMMEDIATE" | "EXCLUSIVE") {
        Ok(Some(level))
    } else {
        Err(PyValueError::new_err(
            "isolation_level string must be '', 'DEFERRED', 'IMMEDIATE', or 'EXCLUSIVE'",
        ))
    }
}

/// A connection and its transaction settings, locked together.
struct Session {
    /// The open connection, or None after close().
    connection: Option<Connection>,
    /// How transactions are controlled.
    autocommit: Autocommit,
    /// BEGIN mode for legacy implicit transactions, or None for none.
    isolation_level: Option<String>,
}

impl Session {
    /// Return the open connection, or fail if it was closed.
    fn connection(&self) -> Result<&Connection, ExecError> {
        self.connection
            .as_ref()
            .ok_or_else(|| ProgrammingError::new_err("Cannot operate on a closed database.").into())
    }

    /// Whether a transaction is open on the connection.
    fn in_transaction(&self) -> Result<bool, ExecError> {
        Ok(!self.connection()?.is_autocommit())
    }

    /// In legacy mode, begin a transaction before a DML statement if none is open.
    fn begin_implicitly(&self, sql: &str) -> Result<(), ExecError> {
        let connection = self.connection()?;
        if let (Autocommit::Legacy, Some(level)) = (self.autocommit, &self.isolation_level)
            && statement_kind(sql).changes_rows
            && connection.is_autocommit()
        {
            connection.execute_batch(&format!("BEGIN {level}"))?;
        }
        Ok(())
    }

    /// Run one statement, beginning a legacy transaction first if needed.
    fn execute(&self, sql: &str, parameters: &Parameters) -> Result<Outcome, ExecError> {
        self.begin_implicitly(sql)?;
        execute_one(self.connection()?, sql, parameters)
    }

    /// Run one DML statement per parameter set, beginning a legacy transaction first.
    fn execute_many(&self, sql: &str, batches: &[Parameters]) -> Result<i64, ExecError> {
        self.begin_implicitly(sql)?;
        execute_many(self.connection()?, sql, batches)
    }

    /// Run a script; legacy mode commits a pending transaction first, as sqlite3 does.
    fn execute_script(&self, sql_script: &str) -> Result<(), ExecError> {
        let connection = self.connection()?;
        if self.autocommit == Autocommit::Legacy && !connection.is_autocommit() {
            connection.execute_batch("COMMIT")?;
        }
        Ok(connection.execute_batch(sql_script)?)
    }

    /// Finish the open transaction with `statement` (COMMIT or ROLLBACK).
    ///
    /// Does nothing in autocommit mode; with autocommit off, begins the next transaction.
    fn finish(&self, statement: &str) -> Result<(), ExecError> {
        let connection = self.connection()?;
        if self.autocommit == Autocommit::On {
            return Ok(());
        }
        if !connection.is_autocommit() {
            connection.execute_batch(statement)?;
        }
        if self.autocommit == Autocommit::Off {
            connection.execute_batch("BEGIN")?;
        }
        Ok(())
    }

    /// Change the transaction mode: turning autocommit on commits a pending
    /// transaction, and turning it off begins one, as sqlite3 does.
    fn set_autocommit(&mut self, autocommit: Autocommit) -> Result<(), ExecError> {
        let connection = self.connection()?;
        match autocommit {
            Autocommit::On if !connection.is_autocommit() => connection.execute_batch("COMMIT")?,
            Autocommit::Off if connection.is_autocommit() => connection.execute_batch("BEGIN")?,
            _ => {}
        }
        self.autocommit = autocommit;
        Ok(())
    }
}

/// DB-API 2.0 connection to the SQLite database a fake-sg server is using.
///
/// ServerInfo.db() opens one. It works like a sqlite3.Connection on Python
/// 3.12+, with the same autocommit and isolation_level settings and defaults:
/// autocommit=LEGACY_TRANSACTION_CONTROL (the default, as in sqlite3.connect())
/// begins a transaction before INSERT, UPDATE, DELETE, and REPLACE;
/// autocommit=False always keeps a transaction open until commit() or
/// rollback(); and autocommit=True commits each statement unless the SQL
/// begins a transaction. "with db:" commits the open transaction when
/// the block succeeds and rolls it back when it raises; it does nothing with
/// autocommit=True. Parameters use qmark (?) or named (:name) style.
///
/// The server opens its own connections, so it does not see uncommitted
/// changes, and while this connection holds a lock its requests wait up to five
/// seconds and then fail with "database is locked". A transaction that has
/// written blocks the server's writes; on an in-memory site it blocks the
/// server's reads too. With autocommit=False, a transaction that has only read
/// still blocks the server's writes until commit() or rollback().
///
/// Records written here skip everything the server does on create and update,
/// such as event log entries, reverse links through Connection tables, and
/// retirement, so prefer the Shotgun API for changes that must stay
/// consistent. The server loads its schema once at startup, so it does not see
/// tables or columns added here.
#[cfg_attr(feature = "stub-gen", pyo3_stub_gen::derive::gen_stub_pyclass)]
#[pyclass(module = "fake_sg", name = "Database", frozen)]
pub struct PyDatabase {
    /// The connection and its transaction settings.
    session: Mutex<Session>,
}

impl PyDatabase {
    /// Open a new connection to `database` with sqlite3's transaction settings.
    ///
    /// Blocks while connecting, so call it without the GIL.
    pub fn open(
        database: &Database,
        autocommit: Autocommit,
        isolation_level: Option<String>,
    ) -> PyResult<Self> {
        let isolation_level = self::isolation_level(isolation_level)?;
        let connection = database.open_read_write().map_err(sqlite_error)?;
        if autocommit == Autocommit::Off {
            connection.execute_batch("BEGIN").map_err(sqlite_error)?;
        }
        Ok(Self {
            session: Mutex::new(Session {
                connection: Some(connection),
                autocommit,
                isolation_level,
            }),
        })
    }

    /// Lock the session, recovering it if a panic poisoned the lock.
    fn lock(&self) -> MutexGuard<'_, Session> {
        self.session
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Run `work` on the session without the GIL and convert failures to Python.
    fn run<T: Send>(
        &self,
        py: Python<'_>,
        work: impl FnOnce(&mut Session) -> Result<T, ExecError> + Send,
    ) -> PyResult<T> {
        py.detach(|| work(&mut self.lock())).map_err(PyErr::from)
    }

    /// Fail if this connection was closed.
    fn check_open(&self) -> PyResult<()> {
        self.lock().connection().map(drop).map_err(PyErr::from)
    }
}

#[cfg_attr(feature = "stub-gen", pyo3_stub_gen::derive::gen_stub_pymethods)]
#[pymethods]
impl PyDatabase {
    /// Return a new cursor for running statements and reading their results.
    fn cursor(slf: &Bound<'_, Self>) -> PyResult<PyCursor> {
        slf.get().check_open()?;
        Ok(PyCursor::new(slf.clone().unbind()))
    }

    /// Create a cursor, run one statement with optional parameters, and return the cursor.
    #[pyo3(signature = (sql, parameters=None))]
    fn execute<'py>(
        slf: &Bound<'py, Self>,
        sql: &str,
        parameters: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyCursor>> {
        let cursor = Bound::new(slf.py(), Self::cursor(slf)?)?;
        cursor.borrow_mut().run_execute(slf.py(), sql, parameters)?;
        Ok(cursor)
    }

    /// Create a cursor and run one DML statement once per parameter set.
    fn executemany<'py>(
        slf: &Bound<'py, Self>,
        sql: &str,
        seq_of_parameters: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyCursor>> {
        let cursor = Bound::new(slf.py(), Self::cursor(slf)?)?;
        cursor
            .borrow_mut()
            .run_executemany(slf.py(), sql, seq_of_parameters)?;
        Ok(cursor)
    }

    /// Create a cursor and run a script of several statements without parameters.
    ///
    /// With LEGACY_TRANSACTION_CONTROL, a pending transaction is committed first.
    fn executescript<'py>(
        slf: &Bound<'py, Self>,
        sql_script: &str,
    ) -> PyResult<Bound<'py, PyCursor>> {
        let cursor = Bound::new(slf.py(), Self::cursor(slf)?)?;
        cursor
            .borrow_mut()
            .run_executescript(slf.py(), sql_script)?;
        Ok(cursor)
    }

    /// Commit the open transaction so the server and other connections see it.
    ///
    /// With autocommit=False, a new transaction begins; with autocommit=True,
    /// this does nothing.
    fn commit(&self, py: Python<'_>) -> PyResult<()> {
        self.run(py, |session| session.finish("COMMIT"))
    }

    /// Roll back the open transaction, discarding its changes.
    ///
    /// With autocommit=False, a new transaction begins; with autocommit=True,
    /// this does nothing.
    fn rollback(&self, py: Python<'_>) -> PyResult<()> {
        self.run(py, |session| session.finish("ROLLBACK"))
    }

    /// Close this connection, discarding any uncommitted changes; later calls
    /// raise ProgrammingError. The server keeps running.
    fn close(&self, py: Python<'_>) {
        let connection = py.detach(|| self.lock().connection.take());
        drop(connection);
    }

    /// Return this connection so "with db:" can wrap a transaction.
    fn __enter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    /// Commit the open transaction if the with block succeeded, or roll it
    /// back if it raised. Does nothing with autocommit=True or no open
    /// transaction. Never suppresses the block's exception.
    #[pyo3(signature = (exc_type, exc_value, traceback))]
    fn __exit__(
        &self,
        py: Python<'_>,
        exc_type: Option<&Bound<'_, PyAny>>,
        exc_value: Option<&Bound<'_, PyAny>>,
        traceback: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        let _ = (exc_value, traceback);
        let failed = exc_type.is_some_and(|exc_type| !exc_type.is_none());
        self.run(py, |session| {
            if session.autocommit == Autocommit::On || !session.in_transaction()? {
                return Ok(());
            }
            if failed {
                return session.finish("ROLLBACK");
            }
            session.finish("COMMIT").inspect_err(|_| {
                let _ = session.finish("ROLLBACK");
            })
        })?;
        Ok(false)
    }

    /// True, False, or LEGACY_TRANSACTION_CONTROL, as in sqlite3.
    ///
    /// Setting it to True commits a pending transaction; setting it to False
    /// begins one.
    #[getter]
    fn get_autocommit(&self) -> PyResult<Autocommit> {
        let session = self.lock();
        session.connection()?;
        Ok(session.autocommit)
    }

    /// Change how transactions are controlled; see the autocommit getter.
    #[setter]
    fn set_autocommit(&self, autocommit: Autocommit) -> PyResult<()> {
        Python::attach(|py| self.run(py, |session| session.set_autocommit(autocommit)))
    }

    /// BEGIN mode ("", "DEFERRED", "IMMEDIATE", or "EXCLUSIVE") for legacy
    /// implicit transactions, or None for none. Only used with
    /// autocommit=LEGACY_TRANSACTION_CONTROL.
    #[getter]
    fn get_isolation_level(&self) -> PyResult<Option<String>> {
        let session = self.lock();
        session.connection()?;
        Ok(session.isolation_level.clone())
    }

    /// Change the legacy BEGIN mode; setting None commits a pending
    /// transaction, as sqlite3 does.
    #[setter]
    fn set_isolation_level(&self, isolation_level: Option<String>) -> PyResult<()> {
        let isolation_level = self::isolation_level(isolation_level)?;
        Python::attach(|py| {
            self.run(py, |session| {
                session.connection()?;
                if isolation_level.is_none() {
                    session.finish("COMMIT")?;
                }
                session.isolation_level = isolation_level;
                Ok(())
            })
        })
    }

    /// Whether a transaction is open, so changes are not yet visible to the server.
    #[getter]
    fn in_transaction(&self) -> PyResult<bool> {
        self.lock().in_transaction().map_err(PyErr::from)
    }

    /// Total rows inserted, updated, or deleted since this connection opened.
    #[getter]
    fn total_changes(&self) -> PyResult<u64> {
        Ok(self.lock().connection()?.total_changes())
    }
}

/// A cursor's description tuple, typed precisely in the stub.
#[derive(IntoPyObject)]
struct Description<'py>(Bound<'py, PyTuple>);

#[cfg(feature = "stub-gen")]
impl pyo3_stub_gen::PyStubType for Description<'_> {
    /// One (name, None, None, None, None, None, None) tuple per result column.
    fn type_output() -> pyo3_stub_gen::TypeInfo {
        pyo3_stub_gen::TypeInfo::with_module(
            "tuple[tuple[builtins.str, None, None, None, None, None, None], ...]",
            "builtins".into(),
        )
    }
}

/// DB-API 2.0 cursor over a fake_sg.Database.
///
/// Each execute() reads every result row before it returns, like a
/// sqlite3 cursor that has been fully fetched.
#[cfg_attr(feature = "stub-gen", pyo3_stub_gen::derive::gen_stub_pyclass)]
#[pyclass(module = "fake_sg", name = "Cursor")]
pub struct PyCursor {
    /// The connection this cursor runs statements on.
    connection: Py<PyDatabase>,
    /// Result column names of the last statement, or None.
    columns: Option<Vec<String>>,
    /// Result rows not yet fetched.
    rows: VecDeque<Vec<Value>>,
    /// Rows changed by the last INSERT, UPDATE, DELETE, or REPLACE, otherwise -1.
    #[pyo3(get)]
    rowcount: i64,
    /// Rowid of the last row inserted by execute(), or None before any insert.
    #[pyo3(get)]
    lastrowid: Option<i64>,
    /// Default number of rows fetchmany() returns.
    #[pyo3(get, set)]
    arraysize: usize,
    /// Set by close(); every later call raises ProgrammingError.
    closed: bool,
}

impl PyCursor {
    /// Create an empty cursor on `connection`.
    fn new(connection: Py<PyDatabase>) -> Self {
        Self {
            connection,
            columns: None,
            rows: VecDeque::new(),
            rowcount: -1,
            lastrowid: None,
            arraysize: 1,
            closed: false,
        }
    }

    /// Fail if this cursor or its connection was closed; clear the last results otherwise.
    fn start(&mut self) -> PyResult<()> {
        self.check_open()?;
        self.connection.get().check_open()?;
        self.columns = None;
        self.rows.clear();
        self.rowcount = -1;
        Ok(())
    }

    /// Fail if this cursor was closed.
    fn check_open(&self) -> PyResult<()> {
        if self.closed {
            return Err(ProgrammingError::new_err(
                "Cannot operate on a closed cursor.",
            ));
        }
        Ok(())
    }

    /// Run one statement and store its results on this cursor.
    fn run_execute(
        &mut self,
        py: Python<'_>,
        sql: &str,
        parameters: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        self.start()?;
        let parameters = self::parameters(parameters)?;
        let outcome = self
            .connection
            .get()
            .run(py, |session| session.execute(sql, &parameters))?;
        self.columns = outcome.columns;
        self.rows = outcome.rows.into();
        self.rowcount = outcome.rowcount;
        if outcome.lastrowid.is_some() {
            self.lastrowid = outcome.lastrowid;
        }
        Ok(())
    }

    /// Run one DML statement for every parameter set and store the total row count.
    fn run_executemany(
        &mut self,
        py: Python<'_>,
        sql: &str,
        seq_of_parameters: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        self.start()?;
        let batches = seq_of_parameters
            .try_iter()?
            .map(|parameters| self::parameters(Some(&parameters?)))
            .collect::<PyResult<Vec<_>>>()?;
        self.rowcount = self
            .connection
            .get()
            .run(py, |session| session.execute_many(sql, &batches))?;
        Ok(())
    }

    /// Run a parameterless script of statements.
    fn run_executescript(&mut self, py: Python<'_>, sql_script: &str) -> PyResult<()> {
        self.start()?;
        self.connection
            .get()
            .run(py, |session| session.execute_script(sql_script))
    }

    /// Remove and convert up to `limit` result rows.
    fn take<'py>(&mut self, py: Python<'py>, limit: usize) -> PyResult<Vec<Bound<'py, PyTuple>>> {
        self.check_open()?;
        let count = limit.min(self.rows.len());
        self.rows
            .drain(..count)
            .map(|row| {
                let values = row
                    .into_iter()
                    .map(|value| to_python(py, value))
                    .collect::<PyResult<Vec<_>>>()?;
                PyTuple::new(py, values)
            })
            .collect()
    }
}

#[cfg_attr(feature = "stub-gen", pyo3_stub_gen::derive::gen_stub_pymethods)]
#[pymethods]
impl PyCursor {
    /// Run one statement with an optional sequence (for ?) or mapping (for :name)
    /// of parameters, and return this cursor.
    #[pyo3(signature = (sql, parameters=None))]
    fn execute<'py>(
        mut slf: PyRefMut<'py, Self>,
        sql: &str,
        parameters: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let py = slf.py();
        slf.run_execute(py, sql, parameters)?;
        Ok(slf)
    }

    /// Run one DML statement once per parameter set in a single transaction,
    /// and return this cursor. rowcount is the total of changed rows.
    fn executemany<'py>(
        mut slf: PyRefMut<'py, Self>,
        sql: &str,
        seq_of_parameters: &Bound<'py, PyAny>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let py = slf.py();
        slf.run_executemany(py, sql, seq_of_parameters)?;
        Ok(slf)
    }

    /// Run a script of several statements without parameters, and return this cursor.
    ///
    /// The script may use BEGIN and COMMIT, but must not leave a transaction open.
    fn executescript<'py>(
        mut slf: PyRefMut<'py, Self>,
        sql_script: &str,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let py = slf.py();
        slf.run_executescript(py, sql_script)?;
        Ok(slf)
    }

    /// Return the next result row as a tuple, or None when there are no more.
    fn fetchone<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        Ok(self.take(py, 1)?.pop())
    }

    /// Return up to size result rows (default arraysize) as a list of tuples.
    #[pyo3(signature = (size=None))]
    fn fetchmany<'py>(
        &mut self,
        py: Python<'py>,
        size: Option<usize>,
    ) -> PyResult<Vec<Bound<'py, PyTuple>>> {
        let size = size.unwrap_or(self.arraysize);
        self.take(py, size)
    }

    /// Return all remaining result rows as a list of tuples.
    fn fetchall<'py>(&mut self, py: Python<'py>) -> PyResult<Vec<Bound<'py, PyTuple>>> {
        self.take(py, usize::MAX)
    }

    /// Close this cursor and discard unread rows; later calls raise ProgrammingError.
    fn close(&mut self) {
        self.closed = true;
        self.rows.clear();
    }

    /// Do nothing; part of DB-API 2.0 for databases that use size hints.
    fn setinputsizes(&self, sizes: &Bound<'_, PyAny>) {
        let _ = sizes;
    }

    /// Do nothing; part of DB-API 2.0 for databases that use size hints.
    #[pyo3(signature = (size, column=None))]
    fn setoutputsize(&self, size: i64, column: Option<i64>) {
        let _ = (size, column);
    }

    /// One (name, None, None, None, None, None, None) tuple per result column
    /// of the last statement, or None if it returned no columns.
    #[getter]
    fn description<'py>(&self, py: Python<'py>) -> PyResult<Option<Description<'py>>> {
        const NONE: Option<i64> = None;
        let Some(columns) = &self.columns else {
            return Ok(None);
        };
        let described = columns
            .iter()
            .map(|name| (name.as_str(), NONE, NONE, NONE, NONE, NONE, NONE).into_pyobject(py))
            .collect::<PyResult<Vec<_>>>()?;
        PyTuple::new(py, described).map(|tuple| Some(Description(tuple)))
    }

    /// The fake_sg.Database this cursor runs statements on.
    #[getter]
    fn connection(&self, py: Python<'_>) -> Py<PyDatabase> {
        self.connection.clone_ref(py)
    }

    /// Return this cursor so result rows can be read in a for loop.
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// Return the next result row, ending iteration when there are no more.
    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        self.fetchone(py)
    }
}

#[cfg(test)]
mod tests {
    //! Check statement classification used for rowcount and lastrowid.

    use super::statement_kind;

    /// Leading comments and case are ignored when finding the first keyword.
    #[test]
    fn statement_kind_skips_comments_and_case() {
        let kind = statement_kind("  -- note\n/* block */ InSeRt INTO t VALUES (1)");
        assert!(kind.changes_rows && kind.inserts);
        let kind = statement_kind("update t set x = 1");
        assert!(kind.changes_rows && !kind.inserts);
        let kind = statement_kind("SELECT 1");
        assert!(!kind.changes_rows && !kind.inserts);
        let kind = statement_kind("CREATE TABLE t (x)");
        assert!(!kind.changes_rows);
    }
}
