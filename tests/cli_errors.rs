//! Check that the standalone `fake-sg` binary reports failures as readable
//! messages rather than Rust's debug output.

use std::{path::Path, process::Command};

/// Run the `fake-sg` binary with `arguments` and return its stderr, asserting
/// that it failed with a single readable `Error:` line.
fn failure_message(arguments: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_fake-sg"))
        .args(arguments)
        .env_remove("SHOTGUN_SERVER")
        .env_remove("SHOTGUN_SCRIPT_NAME")
        .env_remove("SHOTGUN_API_KEY")
        .env_remove("SHOTGUN_LOGIN")
        .env_remove("SHOTGUN_PASSWORD")
        .env_remove("SHOTGUN_SUDO_AS_LOGIN")
        .output()
        .expect("run fake-sg");
    assert!(!output.status.success(), "fake-sg unexpectedly succeeded");
    let stderr = String::from_utf8(output.stderr).expect("stderr is UTF-8");
    let message = stderr.trim_end();
    assert!(
        message.starts_with("Error: "),
        "unexpected stderr: {stderr}"
    );
    assert!(!message.contains('\n'), "expected one line: {stderr}");
    for debug_marker in ["Custom {", "kind:", "SqliteFailure", "Os {", "\"error"] {
        assert!(
            !message.contains(debug_marker),
            "stderr contains debug output: {stderr}"
        );
    }
    message.to_owned()
}

/// Run `clone-schema` with valid script credentials plus `extra` arguments.
fn clone_failure_message(server: &str, output: &Path, extra: &[&str]) -> String {
    let output = output.to_str().expect("UTF-8 path");
    let mut arguments = vec![
        "clone-schema",
        "--server",
        server,
        "--output",
        output,
        "--script-name",
        "script",
        "--api-key",
        "key",
    ];
    arguments.extend_from_slice(extra);
    failure_message(&arguments)
}

/// Report a missing server database with its path and how to make one.
#[test]
fn missing_database_names_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("missing.sqlite");
    let message = failure_message(&[path.to_str().unwrap()]);
    assert_eq!(
        message,
        format!(
            "Error: schema database {} does not exist; create one with `fake-sg clone-schema`",
            path.display()
        )
    );
}

/// Report a SQLite file that is not a fake-sg clone with its path and cause.
#[test]
fn database_without_schema_names_the_file_and_cause() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("empty.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE unrelated (id INTEGER)")
        .unwrap();
    let message = failure_message(&[path.to_str().unwrap()]);
    assert_eq!(
        message,
        format!(
            "Error: could not load schema database {}: no such table: _fake_sg_entities",
            path.display()
        )
    );
}

/// Report a clone output path that is a directory.
#[test]
fn clone_output_directory_is_rejected_readably() {
    let directory = tempfile::tempdir().unwrap();
    let message = clone_failure_message("https://example.invalid", directory.path(), &[]);
    assert_eq!(
        message,
        format!(
            "Error: output path {} exists and is not a file",
            directory.path().display()
        )
    );
}

/// Report invalid clone options as plain text rather than quoted debug strings.
#[test]
fn clone_option_errors_are_plain_text() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("clone.sqlite");
    assert_eq!(
        clone_failure_message(
            "https://example.invalid",
            &output,
            &["--account-password", "no-separator"]
        ),
        "Error: account passwords must use ACCOUNT=PASSWORD"
    );
    assert_eq!(
        clone_failure_message("https://example.invalid", &output, &["--sudo-as-login", ""]),
        "Error: sudo_as_login must not be empty"
    );
}

/// Report an unparseable server URL as an invalid server URL.
#[test]
fn clone_invalid_server_url_is_described() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("clone.sqlite");
    assert_eq!(
        clone_failure_message("not a url", &output, &[]),
        "Error: could not clone the site: server URL is invalid: relative URL without a base"
    );
}

/// Include the underlying network cause when the source server is unreachable.
#[test]
fn clone_connection_failure_includes_the_cause() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("clone.sqlite");
    let message = clone_failure_message(&format!("http://{address}"), &output, &[]);
    assert!(
        message.starts_with("Error: could not clone the site: error sending request: "),
        "{message}"
    );
}
