"""Unit tests for `dagster/dispar_orchestrate/adapters/sql.py` -- the
`sql`-adapter source builder for `mysql`/`mariadb`/`mssql` connectors
(`docs/superpowers/plans/2026-09-11-ws3-ingestion-tier1.md`'s
adapters/sql.py section, WS3 plan review Z13).

No network: `resolve_checked` is always injected (the real
`ssrf_guard.resolve_checked` calls `socket.getaddrinfo`), and
`sql_database` is monkeypatched so no driver import or connection attempt
ever happens. `mysql+pymysql`/`mssql+pyodbc` drivers are not installed in
this venv (a separate dependency task's job -- verified separately:
`import pymysql`/`import pyodbc` both raise `ModuleNotFoundError` here);
these tests never import either, since `sql_database` itself is faked
before `build_source` is called.

Run with:
~/.cache/rantai-dagster-venv/bin/python -m pytest dagster/dispar_orchestrate/test_adapters_sql.py -q
"""

from __future__ import annotations

import urllib.parse

import pytest

from dispar_orchestrate.adapters.sql import _mssql_connection_string, build_source
from dispar_orchestrate.ssrf_guard import ResolvedAddress, SsrfBlocked


def test_build_source_wraps_sql_database_with_the_given_table_names(monkeypatch) -> None:
    captured = {}

    def fake_sql_database(**kwargs):
        captured.update(kwargs)
        return "the-dlt-source"

    monkeypatch.setattr("dispar_orchestrate.adapters.sql.sql_database", fake_sql_database)
    spec = {"driver": "mysql", "host": "db.internal", "port": 3306, "database": "shop", "user": "reader"}
    source_objects = [{"name": "shop.orders", "incrementalKey": "updated_at", "target": "orders"}]
    result = build_source(
        spec,
        secrets={"password": "s3cret"},
        source_objects=source_objects,
        resolve_checked=lambda host, port: ResolvedAddress(ip="10.20.30.40", port=port, family=2),
    )
    assert captured["credentials"]["drivername"] == "mysql+pymysql"
    assert captured["credentials"]["password"] == "s3cret"
    assert captured["table_names"] == ["orders"]
    assert result.source == "the-dlt-source"
    assert result.resolved.ip == "10.20.30.40"


def test_build_source_checks_the_host_before_building_any_credentials(monkeypatch) -> None:
    calls = []

    def fake_resolve_checked(host, port):
        calls.append((host, port))
        raise SsrfBlocked("refused")

    monkeypatch.setattr("dispar_orchestrate.adapters.sql.sql_database", lambda **_: pytest.fail("must not be called"))
    with pytest.raises(SsrfBlocked):
        build_source(
            {"driver": "mysql", "host": "169.254.169.254", "port": 3306, "database": "d", "user": "u"},
            secrets={"password": "x"},
            source_objects=[],
            resolve_checked=fake_resolve_checked,
        )
    assert calls == [("169.254.169.254", 3306)]


# WS3 plan review Z7: Microsoft ODBC Driver 18 connects
# via a raw ODBC connection string carrying `Server=tcp:<ip>,<port>`
# (bypassing SQLAlchemy's own host/port fields, which would otherwise
# re-resolve `host` themselves) plus `HostNameInCertificate=<host>` so
# TLS certificate verification still targets the real hostname.
def test_build_source_pins_mssql_via_a_raw_odbc_connection_string(monkeypatch) -> None:
    captured = {}
    monkeypatch.setattr(
        "dispar_orchestrate.adapters.sql.sql_database", lambda **kwargs: captured.update(kwargs) or "src"
    )
    build_source(
        {"driver": "mssql", "host": "mssql.internal", "port": 1433, "database": "d", "user": "u"},
        secrets={"password": "x"},
        source_objects=[],
        resolve_checked=lambda host, port: ResolvedAddress(ip="10.0.0.9", port=port, family=2),
    )
    # `credentials` is a `mssql+pyodbc:///?odbc_connect=<quoted>` SQLAlchemy
    # URL (the standard way SQLAlchemy's pyodbc dialect accepts a raw ODBC
    # connection string) -- unquote it back to the ODBC string before
    # asserting on its `KEY=value;` attributes.
    conn_str = urllib.parse.unquote_plus(captured["credentials"])
    assert "SERVER=tcp:10.0.0.9,1433" in conn_str
    assert "HostNameInCertificate=mssql.internal" in conn_str


def test_build_source_needs_no_extra_pinning_for_pymysql(monkeypatch) -> None:
    # mysql/mariadb (pymysql) is pure Python and resolves via
    # socket.getaddrinfo -- a future ingest_factory.py's
    # ssrf_guard.pinned_resolution wrap gets FULL pinning with no
    # compensating code here, unlike mssql above. Asserted by absence: no
    # engine_kwargs at all.
    captured = {}
    monkeypatch.setattr(
        "dispar_orchestrate.adapters.sql.sql_database", lambda **kwargs: captured.update(kwargs) or "src"
    )
    build_source(
        {"driver": "mysql", "host": "db.internal", "port": 3306, "database": "d", "user": "u"},
        secrets={"password": "x"},
        source_objects=[],
        resolve_checked=lambda host, port: ResolvedAddress(ip="10.0.0.9", port=port, family=2),
    )
    assert captured.get("engine_kwargs") is None


# WS3 plan review Z13 (blocker, security): _mssql_connection_string
# f-strings spec['database']/spec['user']/secrets['password'] unquoted
# into a `KEY=value;`-delimited ODBC string. A database value of
# "x;TrustServerCertificate=yes" would inject an attribute AHEAD of the
# fixed "Encrypt=yes;TrustServerCertificate=no;" this function writes,
# switching off certificate verification for the credential the job
# sends -- and a legitimate password containing ';' or '}' would break
# the string even with no malicious intent. Every interpolated free-form
# value is brace-quoted per the ODBC convention: `{` + value with every
# `}` doubled + `}` -- a literal `;` or `=` inside a braced value is
# just a character, never a delimiter.
def test_mssql_connection_string_keeps_an_injection_shaped_database_inside_one_braced_value() -> None:
    # `_mssql_connection_string` returns a `mssql+pyodbc:///?odbc_connect=`
    # SQLAlchemy URL (`urllib.parse.quote_plus`-encoded, the standard way
    # SQLAlchemy's pyodbc dialect accepts a raw ODBC connection string) --
    # unquote it back to inspect the ODBC attributes it actually carries.
    conn_str = urllib.parse.unquote_plus(
        _mssql_connection_string(
            {"host": "mssql.internal", "port": 1433, "database": "x;TrustServerCertificate=yes", "user": "u"},
            {"password": "p"},
            ResolvedAddress(ip="10.0.0.9", port=1433, family=2),
        )
    )
    assert "DATABASE={x;TrustServerCertificate=yes}" in conn_str
    # The FIXED attribute, written before any interpolated value, is
    # never shadowed by the injected text -- it is not even adjacent to
    # an unquoted ';' any more, since the whole injected string sits
    # inside DATABASE={...}.
    assert conn_str.index("TrustServerCertificate=no") < conn_str.index("DATABASE=")


def test_mssql_connection_string_round_trips_a_password_containing_semicolon_and_brace() -> None:
    conn_str = urllib.parse.unquote_plus(
        _mssql_connection_string(
            {"host": "mssql.internal", "port": 1433, "database": "d", "user": "u"},
            {"password": "p;w}ord"},
            ResolvedAddress(ip="10.0.0.9", port=1433, family=2),
        )
    )
    # '}' doubled per ODBC brace-quoting; ';' passes through unescaped
    # inside the braced value, since only '}' is special once quoted.
    assert "PWD={p;w}}ord}" in conn_str


def test_mssql_connection_string_refuses_a_host_containing_a_semicolon() -> None:
    with pytest.raises(ValueError, match="not a valid hostname"):
        _mssql_connection_string(
            {"host": "mssql.internal;TrustServerCertificate=yes", "port": 1433, "database": "d", "user": "u"},
            {"password": "p"},
            ResolvedAddress(ip="10.0.0.9", port=1433, family=2),
        )


def test_mssql_connection_string_refuses_a_control_character_in_database() -> None:
    with pytest.raises(ValueError, match="control character"):
        _mssql_connection_string(
            {"host": "mssql.internal", "port": 1433, "database": "d\r\nX", "user": "u"},
            {"password": "p"},
            ResolvedAddress(ip="10.0.0.9", port=1433, family=2),
        )


# QA `LH-SEC-15-07` (`SEC-99`): the Rust hostname rule accepts an IP
# literal and leaves "internal or not" to the SSRF guard, so this verbatim
# port accepts it too. ODBC's `Server=tcp:<address>,<port>` needs an IPv6
# literal in brackets because `:` is its own delimiter.
def test_mssql_connection_string_accepts_ipv6_and_brackets_it_for_odbc() -> None:
    conn_str = urllib.parse.unquote_plus(
        _mssql_connection_string(
            {"host": "2001:db8::1", "port": 1433, "database": "d", "user": "u"},
            {"password": "p"},
            ResolvedAddress(ip="2001:db8::1", port=1433, family=10),
        )
    )
    assert "SERVER=tcp:[2001:db8::1],1433" in conn_str
    assert "HostNameInCertificate=2001:db8::1" in conn_str
    # The old shape rule refused the literal itself; the guard, not this
    # function, decides whether an address is internal.
    conn_str4 = urllib.parse.unquote_plus(
        _mssql_connection_string(
            {"host": "127.0.0.1", "port": 1433, "database": "d", "user": "u"},
            {"password": "p"},
            ResolvedAddress(ip="127.0.0.1", port=1433, family=2),
        )
    )
    assert "SERVER=tcp:127.0.0.1,1433" in conn_str4


# WS3 item 20 (the routing decision `adapters/sql.py`'s module docstring left
# open): a Postgres dial routes to dlt_pipeline.py::BronzeIngestConfig.from_dial,
# never here -- this module's own `_DRIVERNAMES` deliberately has no
# "postgres"/"postgresql" entry. Refusing it with a message naming the
# other module (rather than the generic "does not know driver" a plain
# `_DRIVERNAMES.get` miss would give) is what lets a reader tell which
# path a driver='postgres' connector takes without guessing.
def test_build_source_refuses_postgres_explicitly(monkeypatch) -> None:
    monkeypatch.setattr("dispar_orchestrate.adapters.sql.sql_database", lambda **_: pytest.fail("must not be called"))
    with pytest.raises(ValueError, match="dlt_pipeline"):
        build_source(
            {"driver": "postgres", "host": "postgres", "port": 5432, "database": "lakehouse", "user": "lakehouse"},
            secrets={"password": "x"},
            source_objects=[],
            resolve_checked=lambda host, port: ResolvedAddress(ip="10.0.0.9", port=port, family=2),
        )


def test_build_source_refuses_an_unknown_driver(monkeypatch) -> None:
    monkeypatch.setattr("dispar_orchestrate.adapters.sql.sql_database", lambda **_: pytest.fail("must not be called"))
    with pytest.raises(ValueError, match="does not know driver"):
        build_source(
            {"driver": "oracle", "host": "db.internal", "port": 1521, "database": "d", "user": "u"},
            secrets={"password": "x"},
            source_objects=[],
            resolve_checked=lambda host, port: ResolvedAddress(ip="10.0.0.9", port=port, family=2),
        )


# SRC-8 task 6: the reflection that feeds the schema observation is a dial.
def test_the_mysql_reflection_runs_inside_the_pinned_resolution(monkeypatch) -> None:
    """`sql_database` reflects the tables as it is CALLED, so for pymysql that
    dial must already see only the checked address; before SRC-8 it ran by
    name, outside any pin, until the caller wrapped the load."""
    import socket

    seen = {}

    def fake_sql_database(**kwargs):
        seen["resolved"] = socket.getaddrinfo("db.internal", 3306)[0][4][0]
        return "src"

    monkeypatch.setattr("dispar_orchestrate.adapters.sql.sql_database", fake_sql_database)
    build_source(
        {"driver": "mysql", "host": "db.internal", "port": 3306, "database": "d", "user": "u"},
        secrets={"password": "x"},
        source_objects=[{"name": "d.orders", "target": "orders"}],
        resolve_checked=lambda host, port: ResolvedAddress(ip="10.0.0.9", port=port, family=2),
    )
    assert seen["resolved"] == "10.0.0.9"


@pytest.mark.parametrize("driver", ["mysql", "mariadb", "mssql"])
def test_the_table_adapter_callback_reaches_sql_database_and_is_left_out_when_absent(monkeypatch, driver) -> None:
    captured = []
    monkeypatch.setattr(
        "dispar_orchestrate.adapters.sql.sql_database", lambda **kwargs: captured.append(kwargs) or "src"
    )
    spec = {"driver": driver, "host": "db.internal", "port": 3306, "database": "d", "user": "u"}

    def callback(table):
        return None

    for cb in (callback, None):
        build_source(
            spec,
            secrets={"password": "x"},
            source_objects=[{"name": "d.orders", "target": "orders"}],
            resolve_checked=lambda host, port: ResolvedAddress(ip="10.0.0.9", port=port, family=2),
            table_adapter_callback=cb,
        )
    assert captured[0]["table_adapter_callback"] is callback
    assert "table_adapter_callback" not in captured[1]


# --- SRC-8 task 8: listing the tables of the schemas a connector loads ---------


class _FakeEngine:
    def __init__(self, args, kwargs) -> None:
        self.args, self.kwargs, self.disposed = args, kwargs, False

    def dispose(self) -> None:
        self.disposed = True


def _lister(engines: list, tables: dict, resolved_during: list | None = None):
    import socket

    def create_engine(*args, **kwargs):
        engine = _FakeEngine(args, kwargs)
        engines.append(engine)
        return engine

    def table_names(engine, schema):
        if resolved_during is not None:
            resolved_during.append(socket.getaddrinfo("db.internal", 3306)[0][4][0])
        return tables[schema]

    return create_engine, table_names


def _resolve(host, port):
    return ResolvedAddress(ip="10.0.0.9", port=port, family=2)


def test_list_tables_pins_postgres_with_hostaddr_and_disposes_the_engine() -> None:
    from dispar_orchestrate.adapters.sql import list_tables

    engines: list = []
    create_engine, table_names = _lister(engines, {"public": ["orders", "customers"], "sales": ["x"]})
    got = list_tables(
        {"driver": "postgres", "host": "db.internal", "port": 5432, "database": "shop", "user": "u"},
        {"password": "s3cret"},
        ["public", "sales"],
        resolve_checked=_resolve,
        create_engine=create_engine,
        table_names=table_names,
    )
    assert got == {"public": ["customers", "orders"], "sales": ["x"]}  # sorted
    [engine] = engines
    assert engine.kwargs["connect_args"]["hostaddr"] == "10.0.0.9"
    assert engine.kwargs["connect_args"]["connect_timeout"] == 10
    url = engine.args[0]
    assert (url.drivername, url.host, url.username, url.password) == ("postgresql", "db.internal", "u", "s3cret")
    assert engine.disposed


@pytest.mark.parametrize("driver", ["mysql", "mariadb"])
def test_list_tables_runs_mysql_inside_the_pinned_resolution(driver) -> None:
    from dispar_orchestrate.adapters.sql import list_tables

    engines: list = []
    seen: list = []
    create_engine, table_names = _lister(engines, {"shop": ["orders"]}, resolved_during=seen)
    got = list_tables(
        {"driver": driver, "host": "db.internal", "port": 3306, "database": "shop", "user": "u"},
        {"password": "x"},
        ["shop"],
        resolve_checked=_resolve,
        create_engine=create_engine,
        table_names=table_names,
    )
    assert got == {"shop": ["orders"]}
    assert seen == ["10.0.0.9"]  # the name resolved to the checked address while it listed
    assert engines[0].args[0].drivername == "mysql+pymysql"
    assert engines[0].disposed


def test_list_tables_dials_sql_server_by_the_checked_ip_in_the_odbc_string() -> None:
    from dispar_orchestrate.adapters.sql import list_tables

    engines: list = []
    create_engine, table_names = _lister(engines, {"dbo": ["Orders"]})
    list_tables(
        {"driver": "mssql", "host": "db.internal", "port": 1433, "database": "shop", "user": "u"},
        {"password": "x"},
        ["dbo"],
        resolve_checked=_resolve,
        create_engine=create_engine,
        table_names=table_names,
    )
    connection_string = urllib.parse.unquote_plus(engines[0].args[0])
    assert "SERVER=tcp:10.0.0.9,1433" in connection_string
    assert "HostNameInCertificate=db.internal" in connection_string


def test_list_tables_checks_the_host_before_any_engine_exists() -> None:
    from dispar_orchestrate.adapters.sql import list_tables

    def blocked(host, port):
        raise SsrfBlocked("refused")

    with pytest.raises(SsrfBlocked):
        list_tables(
            {"driver": "postgres", "host": "169.254.169.254", "port": 5432, "database": "d", "user": "u"},
            {"password": "x"},
            ["public"],
            resolve_checked=blocked,
            create_engine=lambda *a, **k: pytest.fail("no engine for a blocked host"),
        )


def test_list_tables_refuses_a_driver_it_cannot_list() -> None:
    from dispar_orchestrate.adapters.sql import list_tables

    with pytest.raises(ValueError):
        list_tables(
            {"driver": "oracle", "host": "h", "port": 1, "database": "d", "user": "u"},
            {"password": "x"},
            ["S"],
            resolve_checked=_resolve,
        )


def test_the_engine_is_disposed_even_when_listing_fails() -> None:
    from dispar_orchestrate.adapters.sql import list_tables

    engines: list = []
    create_engine, _ = _lister(engines, {})

    def boom(engine, schema):
        raise RuntimeError("no such schema")

    with pytest.raises(RuntimeError):
        list_tables(
            {"driver": "postgres", "host": "h", "port": 5432, "database": "d", "user": "u"},
            {"password": "x"},
            ["nope"],
            resolve_checked=_resolve,
            create_engine=create_engine,
            table_names=boom,
        )
    assert engines[0].disposed
