"""Check the ServerInfo that start_server returns: its address fields, the
DB-API 2.0 connections ``db()`` opens to the server's own database, and ``sg()``.

The ``db()`` tests run against both an in-memory site (where Python can only
reach the database through fake_sg) and an on-disk file. They check that
transactions follow ``sqlite3``'s ``autocommit`` and ``isolation_level``
settings, and that committed changes made through SQL and through the Shotgun
API are visible to each other.
"""

import os
import shutil
import socket
import sys
from pathlib import Path

import pytest
from shotgun_api3 import Shotgun
from shotgun_api3.shotgun import AuthenticationFault

import fake_sg
from fake_sg import start_server

VANILLA = Path(__file__).resolve().parent.parent / "src" / "vanilla.db"


@pytest.fixture(params=["memory", "file"])
def server(request, tmp_path) -> fake_sg.ServerInfo:
    """Start a bundled empty site, either in memory or from a copied file."""
    if request.param == "memory":
        return start_server()
    database = tmp_path / "site.sqlite"
    shutil.copyfile(VANILLA, database)
    return start_server(str(database))


def project_names(db: fake_sg.Database) -> list[str]:
    """Return every Project name visible to ``db``, in id order."""
    return [name for (name,) in db.execute("SELECT name FROM Project ORDER BY id")]


def test_server_info_reports_address_and_file(tmp_path) -> None:
    """Report the url, port, and file, with file None for in-memory sites."""
    memory = start_server()
    assert isinstance(memory.port, int)
    assert memory.url == f"http://127.0.0.1:{memory.port}"
    assert memory.file is None
    assert repr(memory) == f"ServerInfo(url='{memory.url}', port={memory.port}, file=None)"

    database = tmp_path / "site.sqlite"
    shutil.copyfile(VANILLA, database)
    on_disk = start_server(str(database))
    assert on_disk.file == os.path.abspath(database)
    assert on_disk.port != memory.port
    assert start_server(str(database), in_memory=True).file is None


def test_db_and_api_see_each_others_committed_changes(server) -> None:
    """Rows written through the Shotgun API are readable with SQL, and back after commit."""
    sg = server.sg()
    project = sg.create("Project", {"name": "From API"})
    db = server.db()
    rows = db.execute("SELECT name FROM Project WHERE id = ?", (project["id"],)).fetchall()
    assert rows == [("From API",)]

    cursor = db.execute(
        "UPDATE Project SET name = :name WHERE id = :id", {"name": "From SQL", "id": project["id"]}
    )
    assert cursor.rowcount == 1
    db.commit()
    assert sg.find_one("Project", [["id", "is", project["id"]]], ["name"])["name"] == "From SQL"


def test_autocommit_false_keeps_a_transaction_open(server) -> None:
    """By default a transaction is always open; commit() and rollback() start the next."""
    db = server.db(autocommit=False)
    assert db.autocommit is False and db.in_transaction
    db.execute("INSERT INTO Project (name) VALUES ('discarded')")
    db.rollback()
    assert db.in_transaction
    assert project_names(db) == []

    db.execute("INSERT INTO Project (name) VALUES ('kept')")
    if server.file:  # In memory, another reader would wait for db's write lock.
        assert project_names(server.db(autocommit=True)) == []
    db.commit()
    assert db.in_transaction
    assert project_names(server.db()) == ["kept"]
    with pytest.raises(fake_sg.OperationalError, match="within a transaction"):
        db.execute("BEGIN")


def test_with_block_commits_or_rolls_back(server) -> None:
    """"with db:" commits when the block succeeds and rolls back when it raises."""
    db = server.db(autocommit=False)
    with db as entered:
        assert entered is db
        db.execute("INSERT INTO Project (name) VALUES ('committed')")
    assert project_names(server.db()) == ["committed"]

    with pytest.raises(RuntimeError), db:
        db.execute("INSERT INTO Project (name) VALUES ('rolled back')")
        raise RuntimeError("abort")
    assert project_names(db) == ["committed"]
    assert db.in_transaction
    db.close()  # Its open read transaction would block the commit below.

    legacy = server.db(autocommit=fake_sg.LEGACY_TRANSACTION_CONTROL)
    with legacy:
        legacy.execute("INSERT INTO Project (name) VALUES ('legacy')")
    assert not legacy.in_transaction
    assert project_names(server.db()) == ["committed", "legacy"]
    assert server.sg().find("Project", [], ["name"], order=[{"field_name": "id", "direction": "asc"}])[
        -1
    ]["name"] == "legacy"


def test_uncommitted_file_changes_are_invisible_to_the_server(tmp_path) -> None:
    """On a file, the server keeps reading committed data while db holds a write."""
    database = tmp_path / "site.sqlite"
    shutil.copyfile(VANILLA, database)
    server = start_server(str(database))
    db = server.db()
    db.execute("INSERT INTO Project (name) VALUES ('pending')")
    sg = server.sg()
    assert sg.find("Project", []) == []
    db.commit()
    assert [project["name"] for project in sg.find("Project", [], ["name"])] == ["pending"]


def test_autocommit_true_commits_each_statement(server) -> None:
    """autocommit=True commits each statement but still honors explicit BEGIN."""
    db = server.db(autocommit=True)
    assert db.autocommit is True and not db.in_transaction
    db.execute("INSERT INTO Project (name) VALUES ('immediate')")
    db.rollback()
    assert [project["name"] for project in server.sg().find("Project", [], ["name"])] == ["immediate"]

    db.execute("BEGIN")
    assert db.in_transaction
    db.execute("INSERT INTO Project (name) VALUES ('explicit')")
    db.commit()  # Does nothing with autocommit=True.
    assert db.in_transaction
    db.execute("ROLLBACK")
    with db:
        db.execute("INSERT INTO Project (name) VALUES ('not atomic')")
    assert project_names(db) == ["immediate", "not atomic"]


def test_legacy_transaction_control_is_the_sqlite3_default(server) -> None:
    """By default, as in sqlite3, transactions begin before DML only and
    executescript commits first."""
    db = server.db()
    assert db.autocommit == fake_sg.LEGACY_TRANSACTION_CONTROL == -1
    assert db.isolation_level == ""
    project_names(db)
    assert not db.in_transaction
    db.execute("INSERT INTO Project (name) VALUES ('first')")
    assert db.in_transaction
    db.executescript("CREATE TABLE scratch (value)")
    assert not db.in_transaction
    assert project_names(server.db()) == ["first"]

    db.isolation_level = "immediate"
    assert db.isolation_level == "IMMEDIATE"
    db.execute("INSERT INTO Project (name) VALUES ('second')")
    db.isolation_level = None  # Commits, as in sqlite3.
    assert not db.in_transaction
    db.execute("INSERT INTO Project (name) VALUES ('third')")
    assert not db.in_transaction
    assert project_names(server.db()) == ["first", "second", "third"]

    db.autocommit = False
    assert db.in_transaction
    db.execute("INSERT INTO Project (name) VALUES ('fourth')")
    db.autocommit = True  # Commits the pending transaction.
    assert not db.in_transaction
    assert project_names(server.db()) == ["first", "second", "third", "fourth"]


def test_default_reads_do_not_block_server_writes(server) -> None:
    """With the default settings, reading through db leaves the server free to write."""
    db = server.db()
    assert project_names(db) == []
    server.sg().create("Project", {"name": "After read"})
    assert project_names(db) == ["After read"]


def test_db_rejects_invalid_settings(server) -> None:
    """autocommit and isolation_level accept only sqlite3's values."""
    with pytest.raises(ValueError, match="autocommit must be"):
        server.db(autocommit=2)
    with pytest.raises(ValueError, match="isolation_level"):
        server.db(isolation_level="SERIALIZABLE")
    db = server.db()
    with pytest.raises(ValueError, match="autocommit must be"):
        db.autocommit = "yes"


def test_db_cursor_follows_dbapi(server) -> None:
    """Cursors report description, rowcount, and lastrowid, and fetch like sqlite3."""
    db = server.db()
    assert (fake_sg.apilevel, fake_sg.threadsafety, fake_sg.paramstyle) == ("2.0", 2, "qmark")
    db.execute("CREATE TABLE scratch (id INTEGER PRIMARY KEY, value)")
    cursor = db.cursor()
    assert cursor.connection is db
    assert cursor.description is None and cursor.rowcount == -1 and cursor.lastrowid is None

    values = [None, 7, 1.5, "text", b"bytes", bytearray(b"array"), memoryview(b"view"), True]
    for value in values:
        cursor.execute("INSERT INTO scratch (value) VALUES (?)", (value,))
        assert cursor.rowcount == 1
    assert cursor.lastrowid == len(values)
    assert db.total_changes == len(values)

    cursor.execute("SELECT id, value AS stored FROM scratch ORDER BY id")
    assert cursor.description == (
        ("id", None, None, None, None, None, None),
        ("stored", None, None, None, None, None, None),
    )
    assert cursor.rowcount == -1
    assert cursor.fetchone() == (1, None)
    cursor.arraysize = 2
    assert cursor.fetchmany() == [(2, 7), (3, 1.5)]
    assert cursor.fetchmany(1) == [(4, "text")]
    assert list(cursor) == [(5, b"bytes"), (6, b"array"), (7, b"view"), (8, 1)]
    assert cursor.fetchone() is None and cursor.fetchall() == []

    cursor.executemany("UPDATE scratch SET value = ? WHERE id = ?", [("a", 1), ("b", 2), ("c", 99)])
    assert cursor.rowcount == 2
    assert db.execute("SELECT value FROM scratch WHERE id < 3").fetchall() == [("a",), ("b",)]
    assert db.execute("SELECT :x + :y", {"x": 2, "y": 3, "unused": object()}).fetchone() == (5,)
    assert db.execute("-- only a comment").description is None
    db.commit()
    assert server.db().execute("SELECT count(*) FROM scratch").fetchall() == [(8,)]


def test_db_raises_dbapi_exceptions(server) -> None:
    """Failures raise the DB-API exception classes sqlite3 would use."""
    db = server.db(autocommit=True)
    assert issubclass(fake_sg.IntegrityError, fake_sg.DatabaseError)
    assert issubclass(fake_sg.DatabaseError, fake_sg.Error)
    assert issubclass(fake_sg.InterfaceError, fake_sg.Error)
    assert issubclass(fake_sg.Error, Exception)
    db.executescript("CREATE TABLE unique_values (value UNIQUE)")
    db.execute("INSERT INTO unique_values VALUES (1)")
    with pytest.raises(fake_sg.IntegrityError, match="UNIQUE constraint failed"):
        db.execute("INSERT INTO unique_values VALUES (1)")
    with pytest.raises(fake_sg.OperationalError, match="no such table"):
        db.execute("SELECT * FROM missing_table")
    with pytest.raises(fake_sg.ProgrammingError, match="Incorrect number of bindings"):
        db.execute("SELECT ?, ?", (1,))
    with pytest.raises(fake_sg.ProgrammingError, match="one statement at a time"):
        db.execute("SELECT 1; SELECT 2")
    with pytest.raises(fake_sg.ProgrammingError, match="type 'object' is not supported"):
        db.execute("SELECT ?", (object(),))
    with pytest.raises(fake_sg.ProgrammingError, match="binding parameter :missing"):
        db.execute("SELECT :missing", {})
    with pytest.raises(fake_sg.ProgrammingError, match="unsupported type"):
        db.execute("SELECT ?", "x")
    with pytest.raises(fake_sg.ProgrammingError, match="only execute DML"):
        db.executemany("SELECT ?", [(1,)])
    with pytest.raises(OverflowError):
        db.execute("SELECT ?", (2**64,))

    cursor = db.cursor()
    cursor.close()
    with pytest.raises(fake_sg.ProgrammingError, match="closed cursor"):
        cursor.execute("SELECT 1")


def test_close_discards_uncommitted_changes(server) -> None:
    """Closing db rolls back its transaction and stops only that connection."""
    db = server.db()
    db.execute("INSERT INTO Project (name) VALUES ('uncommitted')")
    db.close()
    for call in (lambda: db.execute("SELECT 1"), db.commit, lambda: db.in_transaction):
        with pytest.raises(fake_sg.ProgrammingError, match="closed database"):
            call()
    db.close()
    assert project_names(server.db()) == []
    assert server.sg().find("Project", []) == []


def test_copy_starts_an_independent_server(server, tmp_path) -> None:
    """copy() snapshots the database, schema included, into memory or a new file."""
    sg = server.sg()
    sg.create("Project", {"name": "Original"})
    field = sg.schema_field_create("Project", "text", "Copy Check")

    in_memory = server.copy()
    assert in_memory.file is None and in_memory.port != server.port
    on_disk = server.copy(tmp_path / "copy.sqlite")
    assert on_disk.file == os.path.abspath(tmp_path / "copy.sqlite")
    assert (tmp_path / "copy.sqlite").is_file()

    for copy in (in_memory, on_disk):
        copied = copy.sg()
        assert [project["name"] for project in copied.find("Project", [], ["name"])] == ["Original"]
        assert field in copied.schema_field_read("Project")
        copied.create("Project", {"name": f"Only in {copy.port}"})
    sg.create("Project", {"name": "Only in original"})
    assert project_names(server.db()) == ["Original", "Only in original"]
    assert project_names(in_memory.db()) == ["Original", f"Only in {in_memory.port}"]
    assert project_names(on_disk.db()) == ["Original", f"Only in {on_disk.port}"]

    with pytest.raises(FileExistsError):
        server.copy(tmp_path / "copy.sqlite")


def test_copy_keeps_server_options() -> None:
    """A copy checks credentials when the original does."""
    copy = start_server(authentication=True).copy()
    with pytest.raises(AuthenticationFault):
        copy.sg().find("Project", [])
    assert copy.sg(script_name="fake-sg", api_key="secret").find("Project", []) == []


def test_copy_needs_its_own_file_storage_directory(tmp_path) -> None:
    """Files in a storage directory are copied into a new directory for the copy."""
    sqlite_files = start_server()
    with pytest.raises(ValueError, match="copied with the database"):
        sqlite_files.copy(file_storage=tmp_path / "unused")

    database = tmp_path / "site.sqlite"
    shutil.copyfile(VANILLA, database)
    original_storage = tmp_path / "original"
    server = start_server(str(database), file_storage=str(original_storage))
    (original_storage / "attachments").mkdir(parents=True, exist_ok=True)
    (original_storage / "attachments" / "1").write_bytes(b"attached")
    with pytest.raises(ValueError, match="pass file_storage"):
        server.copy()
    occupied = tmp_path / "occupied"
    occupied.mkdir()
    (occupied / "file").write_bytes(b"")
    with pytest.raises(OSError, match="new or empty"):
        server.copy(file_storage=occupied)

    server.copy(file_storage=tmp_path / "copied")
    assert (tmp_path / "copied" / "attachments" / "1").read_bytes() == b"attached"


def assert_stopped(server: fake_sg.ServerInfo) -> None:
    """Fail unless the server's port is free to bind again.

    Binding is checked instead of connecting because Windows takes seconds to
    report a refused connection. Outside Windows the probe sets SO_REUSEADDR
    like the server's own listener does, because the server closing a
    keep-alive connection leaves it in TIME_WAIT on that port, which blocks
    a plain bind on Linux but not a new server. Windows' SO_REUSEADDR would
    allow binding over a live listener, so it is left off there.
    """
    with socket.socket() as probe:
        if sys.platform != "win32":
            probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        probe.bind(("0.0.0.0", server.port))


def test_shutdown_stops_only_that_server() -> None:
    """shutdown() frees the port, is safe to repeat, and leaves db() usable."""
    server = start_server()
    other = start_server()
    sg = server.sg()
    sg.create("Project", {"name": "Kept"})
    db = server.db()
    server.shutdown()
    assert_stopped(server)
    server.shutdown()
    assert project_names(db) == ["Kept"]
    assert other.sg().find("Project", []) == []
    restarted = start_server(port=server.port)
    assert restarted.port == server.port
    restarted.shutdown()


def test_start_server_works_as_a_context_manager() -> None:
    """A with block stops the server at its end, even when the block raises."""
    with start_server() as server:
        assert server.sg().find("Project", []) == []
    assert_stopped(server)

    with pytest.raises(RuntimeError, match="boom"), start_server() as failing:
        raise RuntimeError("boom")
    assert_stopped(failing)


def test_sg_logs_in_as_fake_sg_without_credentials() -> None:
    """sg() logs in as "fake-sg" with a placeholder password unless given credentials."""
    open_server = start_server()
    client = open_server.sg()
    assert isinstance(client, Shotgun)
    assert client.base_url == open_server.url
    assert client.config.user_login == "fake-sg" and client.config.user_password == "fake-sg"
    assert client.find("Project", []) == []

    secure = start_server(authentication=True)
    with pytest.raises(AuthenticationFault):
        secure.sg().find("Project", [])
    scripted = secure.sg(script_name="fake-sg", api_key="secret", convert_datetimes_to_utc=False)
    assert scripted.config.convert_datetimes_to_utc is False
    assert scripted.find("Project", []) == []


def test_sg_needs_shotgun_api3(monkeypatch) -> None:
    """sg() raises ImportError naming shotgun_api3 when it cannot be imported."""
    monkeypatch.setitem(sys.modules, "shotgun_api3", None)
    with pytest.raises(ImportError, match="pip install shotgun-api3") as raised:
        start_server().sg()
    assert isinstance(raised.value.__cause__, ImportError)
