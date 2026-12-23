"""dagster/dispar_orchestrate/adapters/sftp.py -- hand-written over
`paramiko` (no dlt filesystem source speaks SFTP; `adapters/files.py` is
s3fs/S3-only). Host-key verification uses
`ssrf_guard_sftp.PinnedHostKeyPolicy` -- never `paramiko.AutoAddPolicy`.
Auth is `password` or `public_key` (secret_map.py's ("sftp","*") rows);
a passphrase-protected private key is out of scope for this adapter.

SSRF: `resolve_checked` validates
`dial.host` before anything connects, but that alone is only a
name-shaped pre-check -- it proves nothing about the address the
driver actually dials, because `paramiko.SSHClient.connect` resolves
`hostname` itself, independently, when the TCP socket is opened
(`SSHClient._families_and_addresses` calls `socket.getaddrinfo`
directly -- verified against the installed `paramiko==3.5.0` source).
Checking a name and then handing that same name to a driver that
re-resolves it is exactly the check-then-connect gap `ssrf_guard`'s
module doc calls out (a DNS rebind between the check and the dial
would connect the checked name to a different, unchecked address).
`build_source` therefore wraps `client.connect(...)` in
`ssrf_guard.pinned_resolution(host, resolved)`, which monkeypatches
`socket.getaddrinfo` for the duration of that call so paramiko's own
resolution is forced to return the SAME address `resolve_checked`
already validated -- see `pinned_resolution`'s own doc comment for why
this is safe under this build's one-connector-per-run concurrency
model. Unlike Kafka/MongoDB (`ssrf_guard_kafka.py`/`ssrf_guard_mongo.py`),
SFTP makes exactly one connection per run, so a single
`pinned_resolution` scope around
`connect()` covers the whole guarded surface; there is no reconnect-to-
a-different-host case here for `checking_resolver`'s wider net to
close.

Folders (`SRC-78`): an object name ending in `/` is every `.csv` file directly
in that directory (`open_folder`; the shared rules are in `adapters/folder.py`).

Types (`SRC-74`): the file's cells leave this adapter typed, each column by the
inference the Table finder's preview uses over every value of the file
(`adapters/csv_types.py`), not as the text `csv.DictReader` gives.

Host-key trust: `paramiko.SSHClient()` is constructed WITHOUT calling
`load_system_host_keys()`/`load_host_keys()`. Either call would seed
the client's host-key cache from `~/.ssh/known_hosts` (or the system
file) -- and `PinnedHostKeyPolicy.missing_host_key` only ever runs when
the client has NO cached entry for the host (see
`ssrf_guard_sftp.py`'s module doc). A stale or attacker-influenced
`known_hosts` entry would let `SSHClient.connect` authenticate the
host key itself, silently, before the pinned policy is ever consulted
-- so this module must never load either file, and does not.
"""
from __future__ import annotations

import csv
import io
import stat
from dataclasses import dataclass
from typing import Any, Iterable

import paramiko

from dispar_orchestrate import ssrf_guard
from dispar_orchestrate.adapters import csv_types, folder
from dispar_orchestrate.adapters.files import _MAX_OBJECT_BYTES
from dispar_orchestrate.adapters.sql import _validate_hostname
from dispar_orchestrate.ssrf_guard_sftp import PinnedHostKeyPolicy

_SUPPORTED_FILE_FORMATS = ("csv",)

# QA TC-1712 (SRC-41 D16): `paramiko`'s `connect` has no timeout of its own
# (its default is `None`), so a silent host was waited for until the operating
# system gave up -- about two minutes on Linux. 30 seconds is the number the
# code already uses for one request to a source (the REST adapter's own
# listing, Kafka's request timeout). `paramiko` re-raises a connect timeout as
# Python's `TimeoutError`, which `ingest_errors` classifies as `timeout` and
# retries; the same function opens a load's session, so a load is bounded the
# same way. `banner_timeout` and `auth_timeout` keep `paramiko`'s defaults.
CONNECT_TIMEOUT_SECONDS = 30


@dataclass(frozen=True)
class AdapterBuildResult:
    sources: dict[str, Iterable[dict]]
    resolved: ssrf_guard.ResolvedAddress


def _rows_from_csv(raw: bytes) -> csv_types.CsvRows:
    """The file's rows with each column typed over all its values (`SRC-74`: the
    inference of the Table finder's preview, `adapters/csv_types.py`), not as the text
    `csv.DictReader` gives. The bytes are already in memory (read inside `build_source`'s
    pinned connection); decoding and typing happen when the load asks for the rows."""
    return csv_types.CsvRows(lambda: csv.DictReader(io.StringIO(raw.decode("utf-8"))))


def _connect_kwargs(spec: dict, secrets: dict[str, str]) -> dict[str, Any]:
    """Build paramiko's `connect()` keyword arguments for `spec['auth']['type']`.

    Refuses an unrecognised auth type outright (fail closed, AGENTS.md
    principle 3) rather than falling through to the `public_key` branch
    for anything that is not literally `"password"` -- a typo'd or
    unexpected auth type must not silently be treated as a private-key
    login. Neither branch ever puts a secret into an f-string that could
    end up in a log line or an exception message; both hand the raw
    secret value to paramiko as a plain keyword argument.
    """
    auth_type = spec["auth"]["type"]
    kwargs: dict[str, Any] = {
        "hostname": spec["host"],
        "port": spec["port"],
        "username": spec.get("user", ""),
        "timeout": CONNECT_TIMEOUT_SECONDS,
    }
    if auth_type == "password":
        kwargs["password"] = secrets["password"]
    elif auth_type == "public_key":
        kwargs["pkey"] = paramiko.RSAKey.from_private_key(io.StringIO(secrets["privateKey"]))
    else:
        raise ValueError(f"sftp adapter does not support auth type {auth_type!r} (expected 'password' or 'public_key')")
    return kwargs


def resolve_host(spec: dict, *, resolve_checked=ssrf_guard.resolve_checked) -> ssrf_guard.ResolvedAddress:
    """`_validate_hostname` and `resolve_checked`, BEFORE any connection attempt
    (the canonical hostname-shape check from `adapters/sql.py`, imported rather
    than re-implemented -- see `ssrf_guard_kafka.py`/`ssrf_guard_mongo.py` for the
    same pattern). A rejected or blocked dial never constructs a
    `paramiko.SSHClient` at all (see this module's
    `test_build_source_checks_the_host_before_connecting`)."""
    _validate_hostname("host", spec["host"])
    return resolve_checked(spec["host"], spec["port"])


def open_session(spec: dict, secrets: dict[str, str], resolved: ssrf_guard.ResolvedAddress) -> tuple[Any, Any]:
    """Connect to `spec['host']` pinned to `resolved` (the address `resolve_host`
    checked) and open the SFTP session. Shared by `build_source` and the table
    discovery (`discover.py`, SRC-13). The caller closes the client.

    The actual connect call is pinned to that checked address -- see the module
    docstring's SSRF section for why a name-only check is not enough for a driver
    that resolves its own hostname."""
    connect_kwargs = _connect_kwargs(spec, secrets)

    client: Any = paramiko.SSHClient()
    client.set_missing_host_key_policy(PinnedHostKeyPolicy(spec["hostKeyFingerprint"]))
    # Pin the connect call to the ALREADY-CHECKED address -- see the
    # module docstring's SSRF section. `host` itself is left unchanged
    # (paramiko still connects "to `spec['host']`" as far as its own
    # logging/host-key bookkeeping is concerned), only the address
    # `socket.getaddrinfo` hands back for that name is forced.
    with ssrf_guard.pinned_resolution(spec["host"], resolved):
        client.connect(**connect_kwargs)
    return client, client.open_sftp()


def _check_format(spec: dict) -> None:
    """# Errors

    Raises `ValueError` for a `fileFormat` this adapter does not read."""
    file_format = spec.get("fileFormat", "csv")
    if file_format not in _SUPPORTED_FILE_FORMATS:
        raise ValueError(f"sftp adapter does not support fileFormat {file_format!r} (supported: {_SUPPORTED_FILE_FORMATS})")


def _listed_files(entries: list, directory: str) -> tuple[folder.ListedFile, ...]:
    """The regular `.csv` files of one directory listing, sorted by name. The
    fingerprint is `st_mtime` and size (`SRC-78` D2). Directories, links and
    other entries are not files of the folder."""
    folder.check_listing_size(len(entries))
    listed = []
    for entry in entries:
        if not stat.S_ISREG(entry.st_mode or 0) or not folder.is_csv_name(entry.filename):
            continue
        listed.append(
            folder.ListedFile(
                file=f"{directory.rstrip('/')}/{entry.filename}",
                fingerprint=f"{int(entry.st_mtime or 0)}:{int(entry.st_size or 0)}",
                size=int(entry.st_size or 0),
                modified=float(entry.st_mtime or 0),
            )
        )
    return tuple(sorted(listed, key=lambda f: f.file))


def open_folder(
    spec: dict,
    secrets: dict[str, str],
    name: str,
    *,
    resolve_checked=ssrf_guard.resolve_checked,
) -> folder.OpenFolder:
    """List the folder object `name` (`SRC-78`) over one session pinned to the
    checked address; `read` uses that session, so nothing is dialled again and
    `resolved` is `None`.

    # Errors

    Raises what `resolve_host`, `open_session` and the listing raise (a missing
    directory is the server's "no such file"), `ValueError` for an unsupported
    format, and `folder.FolderRefused` for a listing over its bound. `read`
    raises `folder.FolderRefused` for a file over the size cap.
    """
    resolved = resolve_host(spec, resolve_checked=resolve_checked)
    _check_format(spec)
    _client, sftp = open_session(spec, secrets, resolved)

    base_path = spec["path"].rstrip("/")
    sub_path = name.strip("/")
    directory = f"{base_path}/{sub_path}" if sub_path else (base_path or "/")

    def _read(listed: folder.ListedFile) -> list[dict]:
        if listed.size > _MAX_OBJECT_BYTES:
            raise folder.FolderRefused(
                f"a file of the folder exceeds this adapter's {_MAX_OBJECT_BYTES}-byte cap"
            )
        reader = csv.DictReader(io.StringIO(sftp.open(listed.file).read().decode("utf-8")))
        return folder.with_file_columns(reader.fieldnames, list(reader), listed)

    return folder.OpenFolder(files=_listed_files(sftp.listdir_attr(directory), directory), read=_read, resolved=None)


def build_source(
    spec: dict,
    secrets: dict[str, str],
    source_objects: list[dict],
    *,
    resolve_checked=ssrf_guard.resolve_checked,
) -> AdapterBuildResult:
    """Build one dlt-shaped source per `source_objects` entry over an
    SFTP directory. The host is checked by `resolve_host` and the connection
    opened, pinned, by `open_session`."""
    resolved = resolve_host(spec, resolve_checked=resolve_checked)

    _check_format(spec)

    _client, sftp = open_session(spec, secrets, resolved)

    sources: dict[str, Iterable[dict]] = {}
    base_path = spec["path"].rstrip("/")
    for obj in source_objects:
        raw = sftp.open(f"{base_path}/{obj['name']}").read()
        sources[obj["target"]] = _rows_from_csv(raw)
    return AdapterBuildResult(sources=sources, resolved=resolved)
