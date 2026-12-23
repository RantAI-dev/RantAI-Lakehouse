"""Tests for a folder source object (`SRC-78`): `adapters/folder.py`,
`files.open_folder` and `sftp.open_folder`. The object store and the SFTP
server are fakes: no network."""

from __future__ import annotations

import io
import stat
from datetime import datetime, timezone
from types import SimpleNamespace

import pytest

from dispar_orchestrate.adapters import files, folder, history, sftp
from dispar_orchestrate.ssrf_guard import ResolvedAddress

_CSV = b"id,name\n1,a\n2,b\n"
_FILES_SPEC = {"format": "csv", "bucket": "drop", "endpoint": None}
_SFTP_SPEC = {
    "host": "sftp.invalid",
    "port": 22,
    "path": "/export",
    "auth": {"type": "password"},
    "hostKeyFingerprint": "SHA256:abc",
}


def _entry(name: str, etag: str = '"e1"', size: int = 16, kind: str = "file", at: int = 100) -> dict:
    return {
        "name": name,
        "type": kind,
        "size": size,
        "ETag": etag,
        "LastModified": datetime.fromtimestamp(at, tz=timezone.utc),
    }


def _open_files(entries, name="sales/", get_object=lambda **kwargs: _CSV):
    return files.open_folder(
        _FILES_SPEC,
        {"accessKey": "a", "secretKey": "s"},
        name,
        list_objects=lambda **kwargs: entries,
        get_object=get_object,
    )


def test_a_files_folder_keeps_only_csv_files_directly_under_it_sorted_by_name() -> None:
    opened = _open_files(
        [
            _entry("drop/sales/b.CSV", etag='"bb"', size=4),
            _entry("drop/sales/a.csv", etag='"aa"', size=3, at=200),
            _entry("drop/sales/readme.txt"),
            _entry("drop/sales/old", kind="directory", size=0),
            _entry("drop/sales/"),
        ]
    )
    assert [f.file for f in opened.files] == ["sales/a.csv", "sales/b.CSV"]
    assert [f.fingerprint for f in opened.files] == ["aa:3", "bb:4"]
    assert opened.files[0].modified == 200


def test_the_bucket_root_is_a_folder_named_with_a_single_slash() -> None:
    asked = {}

    def _list(**kwargs):
        asked.update(kwargs)
        return [_entry("drop/a.csv"), _entry("drop/deep/b.csv")]

    opened = files.open_folder(_FILES_SPEC, {}, "/", list_objects=_list)
    assert asked["prefix"] == ""
    assert [f.file for f in opened.files] == ["a.csv"]


def test_every_row_of_a_folder_names_its_file_and_fingerprint() -> None:
    opened = _open_files([_entry("drop/sales/a.csv", etag='"aa"', size=16)])
    assert opened.read(opened.files[0]) == [
        {"id": "1", "name": "a", "_source_file": "sales/a.csv", "_source_file_fingerprint": "aa:16"},
        {"id": "2", "name": "b", "_source_file": "sales/a.csv", "_source_file_fingerprint": "aa:16"},
    ]


@pytest.mark.parametrize("column", ["_source_file", "_Source_File_Fingerprint"])
def test_a_file_with_its_own_reserved_column_is_refused(column) -> None:
    opened = _open_files([_entry("drop/sales/a.csv")], get_object=lambda **kwargs: f"id,{column}\n1,x\n".encode())
    with pytest.raises(folder.FolderRefused):
        opened.read(opened.files[0])


def test_a_folder_over_the_listing_bound_is_refused_not_read_in_part(monkeypatch) -> None:
    monkeypatch.setattr(folder, "MAX_LISTED_ENTRIES", 2)
    with pytest.raises(folder.FolderRefused):
        _open_files([_entry(f"drop/sales/{i}.csv") for i in range(3)])


class _FakeFs:
    def __init__(self, error: FileNotFoundError) -> None:
        self.error = error

    def __call__(self, **kwargs):
        return self

    def ls(self, path, detail, refresh):
        assert detail and refresh
        raise self.error


def test_a_prefix_with_nothing_under_it_is_an_empty_folder() -> None:
    listed = files._default_list_objects(
        endpoint=None,
        bucket="drop",
        prefix="sales",
        access_key="a",
        secret_key="s",
        filesystem_factory=_FakeFs(FileNotFoundError("drop/sales")),
    )
    assert listed == []


def test_a_missing_bucket_is_still_a_failure() -> None:
    error = FileNotFoundError("The specified bucket does not exist")
    error.__cause__ = RuntimeError("NoSuchBucket")
    with pytest.raises(FileNotFoundError):
        files._default_list_objects(
            endpoint=None,
            bucket="nope",
            prefix="sales",
            access_key="a",
            secret_key="s",
            filesystem_factory=_FakeFs(error),
        )


def _attr(name: str, mode: int = stat.S_IFREG, size: int = 16, mtime: int = 100):
    return SimpleNamespace(filename=name, st_mode=mode, st_size=size, st_mtime=mtime)


def _fake_sftp(monkeypatch, entries):
    asked = {"listed": [], "opened": []}

    class _Sftp:
        def listdir_attr(self, path):
            asked["listed"].append(path)
            return entries

        def open(self, path):
            asked["opened"].append(path)
            return io.BytesIO(_CSV)

    class _Client:
        def set_missing_host_key_policy(self, policy):
            pass

        def connect(self, **kwargs):
            pass

        def open_sftp(self):
            return _Sftp()

    monkeypatch.setattr("dispar_orchestrate.adapters.sftp.paramiko.SSHClient", _Client)
    return asked


def _open_sftp(name="sales/"):
    return sftp.open_folder(
        _SFTP_SPEC,
        {"password": "x"},
        name,
        resolve_checked=lambda h, p: ResolvedAddress(ip="10.0.0.9", port=p, family=2),
    )


def test_an_sftp_folder_lists_regular_csv_files_and_fingerprints_mtime_and_size(monkeypatch) -> None:
    asked = _fake_sftp(
        monkeypatch,
        [
            _attr("b.csv", size=7, mtime=50),
            _attr("a.csv", size=9, mtime=60),
            _attr("sub.csv", mode=stat.S_IFDIR),
            _attr("link.csv", mode=stat.S_IFLNK),
            _attr("notes.txt"),
        ],
    )
    opened = _open_sftp()
    assert asked["listed"] == ["/export/sales"]
    assert [(f.file, f.fingerprint) for f in opened.files] == [
        ("/export/sales/a.csv", "60:9"),
        ("/export/sales/b.csv", "50:7"),
    ]
    assert opened.resolved is None
    assert opened.read(opened.files[0])[0]["_source_file"] == "/export/sales/a.csv"
    assert asked["opened"] == ["/export/sales/a.csv"]


def test_an_sftp_file_over_the_size_cap_is_refused_before_it_is_opened(monkeypatch) -> None:
    asked = _fake_sftp(monkeypatch, [_attr("big.csv", size=256 * 1024 * 1024 + 1)])
    opened = _open_sftp()
    with pytest.raises(folder.FolderRefused):
        opened.read(opened.files[0])
    assert asked["opened"] == []


def test_a_rewritten_file_does_not_make_new_history_versions_of_unchanged_rows() -> None:
    before = {"id": "1", "name": "a", "_source_file": "sales/a.csv", "_source_file_fingerprint": "1:8"}
    after = {**before, "_source_file_fingerprint": "2:8"}
    assert history.row_hash(before, ["id"]) == history.row_hash(after, ["id"])
