"""The `new_files` run of a folder object (`SRC-78` tasks 3 and 4) through
`ingest_factory._run_one_object`, with a fake folder, a fake manifest and a fake
sink: no network."""

from __future__ import annotations

import pytest

from dispar_orchestrate import ingest_factory as f
from dispar_orchestrate.adapters import folder

_CONNECTOR = {
    "id": "conn-files",
    "adapter": "files",
    "dial": {"format": "csv", "bucket": "drop"},
    "secretRef": "env:A",
    "secretRefSecondary": "env:B",
}
_OBJ = {"name": "sales/", "target": "sales", "loadMode": "new_files"}


class _World:
    """The folder, the manifest, the table and the log of one test."""

    def __init__(self) -> None:
        self.files: dict[str, tuple[str, int, int]] = {}  # name -> (fingerprint, rows, modified)
        self.manifest: dict[str, str] = {}
        self.table: list[dict] = []
        self.runs: list[dict] = []
        self.log: list[str] = []
        self.cleared_tables: list[str] = []
        self.fail_record_of: str | None = None

    def put(self, name: str, fingerprint: str, rows: int, modified: int = 0) -> None:
        self.files[name] = (f"v{fingerprint}:{rows}", rows, modified)

    def open_folder(self, dial, secrets, name):
        listed = tuple(
            folder.ListedFile(file=n, fingerprint=fp, size=rows, modified=at)
            for n, (fp, rows, at) in sorted(self.files.items())
        )

        def read(entry):
            return folder.with_file_columns(
                ["id"], [{"id": str(i)} for i in range(self.files[entry.file][1])], entry
            )

        return folder.OpenFolder(files=listed, read=read, resolved=None)

    def load(self, rows, target, config, plan=None, **kwargs):
        loaded = list(rows)
        self.table.extend(loaded)
        columns = tuple(f.sink_adapter.LoadedColumn(n, "text", True) for n in (loaded[0] if loaded else {}))
        return f.sink_adapter.SinkResult(rows=len(loaded), has_failed_jobs=False, load_info_str="", columns=columns)

    def record_file(self, *, connector_id, target_table, file, fingerprint, size, rows, run_id):
        if file == self.fail_record_of:
            raise RuntimeError("the run died before it could record the file")
        self.manifest[file] = fingerprint


@pytest.fixture
def world(monkeypatch) -> _World:
    w = _World()
    monkeypatch.setattr(f.secret_resolver, "resolve_secret_ref", lambda ref: "x")
    monkeypatch.setattr(f, "record_ingest_run", lambda **kw: w.runs.append(kw))
    monkeypatch.setattr(f.files_adapter, "open_folder", w.open_folder)
    monkeypatch.setattr(f.sink_adapter, "load_via_sink", w.load)
    monkeypatch.setattr(f.sink_adapter, "held_column_types", lambda target, config: {})
    monkeypatch.setattr(f.sink_adapter, "clear_table", lambda target, config: w.cleared_tables.append(target))
    monkeypatch.setattr(f, "loaded_files", lambda connector_id, target: dict(w.manifest))
    monkeypatch.setattr(f, "record_loaded_file", w.record_file)
    monkeypatch.setattr(f, "clear_file_manifest", lambda connector_id, target: w.manifest.clear())
    monkeypatch.setattr(f, "get_dagster_logger", lambda: type("L", (), {"info": staticmethod(w.log.append)})())
    monkeypatch.setattr(f, "_observe_after_load", lambda *a: None)
    return w


def _run(obj=_OBJ, **kwargs):
    return f._run_one_object(_CONNECTOR, obj, run_id="run-1", **kwargs)


def test_the_first_run_loads_every_file_and_the_next_one_only_the_added_one(world) -> None:
    world.put("sales/a.csv", "1", 2)
    world.put("sales/b.csv", "1", 3)
    assert _run() == 5
    world.put("sales/c.csv", "1", 5)
    world.log.clear()
    assert _run() == 5
    assert [r["_source_file"] for r in world.table[5:]] == ["sales/c.csv"] * 5
    assert world.log == ["loaded file 'sales/c.csv': 5 rows"]
    assert (world.runs[-1]["status"], world.runs[-1]["rows"]) == ("succeeded", 5)


def test_a_changed_file_is_appended_again_and_its_earlier_rows_stay(world) -> None:
    world.put("sales/a.csv", "1", 2)
    _run()
    world.put("sales/a.csv", "2", 3)
    assert _run() == 3
    assert [r["_source_file_fingerprint"] for r in world.table] == ["v1:2", "v1:2", "v2:3", "v2:3", "v2:3"]


def test_a_run_that_dies_between_the_load_and_the_record_loads_the_file_again(world) -> None:
    world.put("sales/a.csv", "1", 2)
    world.fail_record_of = "sales/a.csv"
    with pytest.raises(RuntimeError):
        _run()
    assert world.runs[-1]["status"] == "failed"
    world.fail_record_of = None
    assert _run() == 2
    assert len(world.table) == 4


def test_a_run_with_no_new_file_succeeds_with_no_rows_and_says_so(world) -> None:
    world.put("sales/a.csv", "1", 2)
    _run()
    world.log.clear()
    assert _run() == 0
    assert world.log == ["no new or changed files"]
    assert (world.runs[-1]["status"], world.runs[-1]["rows"]) == ("succeeded", 0)


def test_over_the_bound_the_oldest_files_load_first_and_the_rest_wait(world, monkeypatch) -> None:
    monkeypatch.setattr(folder, "MAX_FILES_PER_RUN", 2)
    world.put("sales/a.csv", "1", 1, modified=30)
    world.put("sales/b.csv", "1", 1, modified=10)
    world.put("sales/c.csv", "1", 1, modified=20)
    assert _run() == 2
    assert sorted(world.manifest) == ["sales/b.csv", "sales/c.csv"]
    assert world.log[0] == "1 more new or changed files wait for the next run"
    assert _run() == 1


def test_a_file_with_no_rows_is_recorded_without_a_load(world) -> None:
    world.put("sales/empty.csv", "1", 0)
    assert _run() == 0
    assert world.table == [] and world.manifest == {"sales/empty.csv": "v1:0"}


@pytest.mark.parametrize("action", ["refresh_keep", "refresh_remove"])
def test_a_refresh_loads_every_file_again(world, action) -> None:
    world.put("sales/a.csv", "1", 2)
    _run()
    assert _run(action=action) == 2
    assert world.cleared_tables == (["sales"] if action == "refresh_remove" else [])


def test_clear_forgets_the_files_so_the_next_run_loads_them(world) -> None:
    world.put("sales/a.csv", "1", 2)
    _run()
    assert _run(action="clear") == 0
    assert world.manifest == {} and world.cleared_tables == ["sales"]


def test_replace_reads_every_file_and_forgets_the_record(world) -> None:
    world.put("sales/a.csv", "1", 2)
    world.put("sales/b.csv", "1", 1)
    _run()
    assert _run({**_OBJ, "loadMode": "replace"}) == 3
    assert world.manifest == {}


@pytest.mark.parametrize("why", ["empty", "too many"])
def test_replace_of_a_folder_that_cannot_be_read_whole_is_rejected(world, monkeypatch, why) -> None:
    monkeypatch.setattr(folder, "MAX_FILES_PER_RUN", 1)
    if why == "too many":
        world.put("sales/a.csv", "1", 1)
        world.put("sales/b.csv", "1", 1)
    with pytest.raises(folder.FolderRefused):
        _run({**_OBJ, "loadMode": "replace"})
    assert world.table == [] and world.runs[-1]["status"] == "rejected"


@pytest.mark.parametrize(
    "obj",
    [{**_OBJ, "loadMode": "append"}, {**_OBJ, "name": "sales.csv"}],
    ids=["append on a folder", "new_files on one file"],
)
def test_a_mode_that_does_not_fit_the_object_is_rejected(world, obj) -> None:
    with pytest.raises(f.UnsupportedLoadMode):
        _run(obj)
    assert world.table == [] and world.runs[-1]["status"] == "rejected"
