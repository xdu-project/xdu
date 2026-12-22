"""Tests of xdu_vast_reader against a fake catalog.

The fake serializes every predicate with vastdb's own encoder before filtering, so a
predicate the server cannot run (an OR across two columns) fails here, not on the cluster.
"""

import os
import sys
from contextlib import contextmanager
from dataclasses import dataclass

import flatbuffers
import ibis
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
import pytest
from vastdb._internal import Predicate

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import xdu_vast_reader as reader  # noqa: E402

SNAP = "bc_table_2026-12-21_20_37_43"
NS = 1_000_000_000

CATALOG_SCHEMA = pa.schema(
    [
        ("element_type", pa.utf8()),
        ("parent_path", pa.utf8()),
        ("name", pa.utf8()),
        ("size", pa.int64()),
        ("uid", pa.int32()),
        ("gid", pa.int32()),
        ("nfs_mode_bits", pa.int32()),
        ("atime", pa.timestamp("ns")),
        ("mtime", pa.timestamp("ns")),
        ("ctime", pa.timestamp("ns")),
        ("phandle", pa.struct([("clone_id", pa.int32()), ("handle_id", pa.int64())])),
    ]
)

MOUNT = "nfs.example:/project"
ROOT = "/nfs/roberts/project/lab"


def row(parent, name, etype="FILE", size=0, mode=0o644, t=1_797_535_745_357_891_441):
    return {
        "element_type": etype,
        "parent_path": parent,
        "name": name,
        "size": size,
        "uid": 10017,
        "gid": 1010017,
        "nfs_mode_bits": mode,
        "atime": t,
        "mtime": t + 1,
        "ctime": t + 2,
        # As the catalog's: a signed 64-bit id, negative for about half of all files.
        "phandle": {"clone_id": 0, "handle_id": -(abs(hash((parent, name))) % 2**62) - 1},
    }


TREE = [
    row("/project/", "lab", "DIR", 4096, 0o755),
    row("/project/lab/", "loose.txt", size=5),
    row("/project/lab/", "a", "DIR", 4096, 0o750),
    row("/project/lab/", "link", "SYMLINK"),
    row("/project/lab/a/", "f1", size=10),
    row("/project/lab/a/", "sub", "DIR", 4096, 0o700),
    # nfs_mode_bits holds permission bits only: a 4755 file reads 755 in a real catalog.
    row("/project/lab/a/sub/", "é f2", size=20, mode=0o711),
    row("/project/lab/a/sub/", "ln", "SYMLINK"),
    row("/project/lab/b/", "f3", size=30),
    row("/project/", "other", "DIR"),
    row("/project/other/", "x", size=99),
    # A sibling whose name extends the root's: outside the root, though it shares the prefix.
    row("/project/", "lab2", "DIR"),
    row("/project/lab2/", "y", size=7),
]


class FakeCatalog:
    def __init__(self, rows):
        self.table = pa.Table.from_pylist(rows, schema=CATALOG_SCHEMA)
        self.unbound = ibis.table(ibis.schema(CATALOG_SCHEMA), name="catalog")
        self.backend = ibis.polars.connect()

    def columns(self):
        return CATALOG_SCHEMA

    def select(self, columns, predicate, config=None):
        self.queries = getattr(self, "queries", 0) + 1
        # Raises NotImplementedError if VAST cannot push the predicate down.
        Predicate(CATALOG_SCHEMA, predicate.resolve(self.unbound)).serialize(flatbuffers.Builder(0))
        indexed = ibis.memtable(self.table.append_column("_row", pa.array(range(self.table.num_rows), pa.int64())))
        matched = self.backend.to_pyarrow(indexed.filter(predicate.resolve(indexed)).select("_row"))
        result = self.table.take(matched.column("_row").cast(pa.int64())).select(columns)
        return pa.RecordBatchReader.from_batches(result.schema, result.to_batches(max_chunksize=2))


@dataclass
class FakeSnapshot:
    name: str


class FakeCluster:
    """Stands in for the vastdb session and its transaction at once."""

    def __init__(self, rows):
        self._catalog = FakeCatalog(rows)

    @contextmanager
    def transaction(self):
        yield self

    def catalog_snapshots(self):
        return [FakeSnapshot(f"vast-big-catalog-bucket/.snapshot/{SNAP}"), FakeSnapshot("x/.snapshot/beckie_1")]

    def catalog(self, snapshot):
        return self._catalog


@pytest.fixture
def cluster(tmp_path, monkeypatch):
    mountinfo = tmp_path / "mountinfo"
    mountinfo.write_text(
        "44 1 253:2 / / rw - ext4 /dev/sda1 rw\n"
        f"90 44 0:50 / /nfs/roberts/project rw - nfs4 {MOUNT} rw\n"
    )
    monkeypatch.setattr(reader, "MOUNTINFO", str(mountinfo))
    monkeypatch.setattr(reader.socket, "getaddrinfo", lambda *a, **k: [(2, 1, 6, "", ("10.0.0.1", 0))])
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", "a")
    monkeypatch.setenv("AWS_SECRET_ACCESS_KEY", "s")
    monkeypatch.setenv("AWS_SHARED_CREDENTIALS_FILE", str(tmp_path / "none"))
    monkeypatch.setenv("AWS_CONFIG_FILE", str(tmp_path / "none"))
    monkeypatch.delenv("AWS_PROFILE", raising=False)
    monkeypatch.delenv("AWS_S3_ENDPOINT_URL", raising=False)
    fake = FakeCluster(TREE)
    monkeypatch.setattr(reader.vastdb, "connect", lambda **kwargs: fake)
    return fake


def scan(capsysbinary, tmp_path, *extra):
    out = tmp_path / "scan"
    out.mkdir()
    argv = ["scan", "--snapshot", SNAP, "--outdir", str(out), *extra, ROOT]
    assert reader.main(argv) == 0, capsysbinary.readouterr().err
    return out


def pieces(out, key):
    """A partition's rows, read from all its pieces, as {(kind, path): row}."""
    files = sorted(out.glob(reader.partition_stem(key) + "-*.parquet"))
    if not files:
        return {}
    table = pa.concat_tables(pq.read_table(f) for f in files)
    return {(r["kind"], r["path"]): r for r in table.to_pylist()}


def test_pathmap_round_trip(cluster):
    pathmap, host = reader.PathMap.for_path(ROOT)
    assert host == "nfs.example"
    assert pathmap.to_catalog(ROOT) == "/project/lab"
    assert pathmap.dir_prefix("/nfs/roberts/project") == "/project/"


def test_not_nfs_is_refused(cluster):
    with pytest.raises(ValueError, match="not on an NFS mount"):
        reader.PathMap.for_path("/tmp/x")


def test_snapshots_prints_newest_bc_table(cluster, capsysbinary):
    assert reader.main(["snapshots", ROOT]) == 0
    assert capsysbinary.readouterr().out.decode().strip() == SNAP


def test_scan_takes_two_queries(cluster, capsysbinary, tmp_path):
    scan(capsysbinary, tmp_path)
    assert cluster._catalog.queries == 2


def test_scan_lists_the_top_level(cluster, capsysbinary, tmp_path):
    table = pq.read_table(scan(capsysbinary, tmp_path) / "toplevel.parquet")
    assert sorted(zip(table.column("name").to_pylist(), table.column("kind").to_pylist())) == [
        ("a", "dir"),
        ("link", "symlink"),
        ("loose.txt", "file"),
    ]


def test_scan_writes_the_root_row(cluster, capsysbinary, tmp_path):
    table = pq.read_table(scan(capsysbinary, tmp_path) / "root.parquet")
    assert table.to_pylist()[0]["path"] == ROOT and table.num_rows == 1
    assert table.to_pylist()[0]["mode"] == 0o755


def test_scan_splits_rows_by_partition(cluster, capsysbinary, tmp_path):
    out = scan(capsysbinary, tmp_path)
    a = pieces(out, "a")
    # The partition's own directory and everything below it; no symlink, no sibling, nothing
    # outside the root.
    assert set(a) == {
        ("dir", ROOT + "/a"),
        ("file", ROOT + "/a/f1"),
        ("dir", ROOT + "/a/sub"),
        ("file", ROOT + "/a/sub/é f2"),
    }
    f2 = a[("file", ROOT + "/a/sub/é f2")]
    assert f2["size"] == 20 and f2["mode"] == 0o711 and f2["uid"] == 10017
    assert f2["atime_ns"] == 1_797_535_745_357_891_441
    assert f2["ctime_ns"] == f2["atime_ns"] + 2
    # The handle comes through as the catalog's signed id, which is how stale rows are told apart.
    want = -(abs(hash(("/project/lab/a/sub/", "é f2"))) % 2**62) - 1
    assert (f2["handle_id"], f2["clone_id"]) == (want, 0)
    # A directory the catalog lists no row for still gets its files.
    assert set(pieces(out, "b")) == {("file", ROOT + "/b/f3")}
    assert set(pieces(out, "__root__")) == {("file", ROOT + "/loose.txt")}


def test_small_budget_spreads_a_partition_over_pieces(cluster, capsysbinary, tmp_path):
    out = scan(capsysbinary, tmp_path, "--buffer-rows", "1", "--row-groups-per-file", "1")
    assert len(list(out.glob(reader.partition_stem("a") + "-*.parquet"))) > 1
    assert len(pieces(out, "a")) == 4


def test_unknown_snapshot_fails(cluster, capsysbinary, tmp_path):
    argv = ["scan", "--snapshot", "bc_table_nope", "--outdir", str(tmp_path), ROOT]
    assert reader.main(argv) == 1
    assert b"No catalog snapshot" in capsysbinary.readouterr().err


def test_split_parts_hold_none_of_the_batch():
    n = 32768
    before = pa.total_allocated_bytes()
    rows = pa.record_batch(
        {"path": pa.array([f"/nfs/p/lab/d{i % 100}/a/long/enough/name/{i}" for i in range(n)])}
    )
    keys = pa.array([f"d{i % 100}" for i in range(n)])
    batch_bytes = rows.nbytes
    parts = [part for key, part in reader.split_by_partition(rows, keys) if key in ("d1", "d2")]
    del rows, keys
    held = pa.total_allocated_bytes() - before
    assert sum(p.num_rows for p in parts) == sum(1 for i in range(n) if i % 100 in (1, 2))
    assert [p.column(0)[0].as_py() for p in parts] == [
        "/nfs/p/lab/d1/a/long/enough/name/1",
        "/nfs/p/lab/d2/a/long/enough/name/2",
    ]
    # Two partitions' rows are 2% of the batch; parts that were slices would keep all of it.
    assert held < batch_bytes // 10, (held, batch_bytes)


def part_rows(key, start, n):
    paths = [f"/nfs/p/lab/{key}/f{i}" for i in range(start, start + n)]
    cols = {"kind": pa.array(["file"] * n), "path": pa.array(paths)}
    for name in reader.ROW_SCHEMA.names[2:]:
        cols[name] = pa.array(range(start, start + n), pa.int64())
    return pa.record_batch(cols, schema=reader.ROW_SCHEMA)


def test_threaded_files_hold_every_row_once(tmp_path):
    # 40 partitions, tiny buffers, 2 open files at most, 3 row groups a file, 4 writers:
    # every rotation, eviction and race the real scan meets, at a size a test can check.
    files = reader.PartitionFiles(
        str(tmp_path), budget=50, writers=4, row_group_rows=7, row_groups_per_file=3, max_open=2
    )
    want = set()
    for round_ in range(30):
        for k in range(40):
            key = f"d{k}"
            files.add(key, part_rows(key, round_ * 5, 5))
            want |= {f"/nfs/p/lab/{key}/f{i}" for i in range(round_ * 5, round_ * 5 + 5)}
    files.close()
    got = []
    for path in tmp_path.glob("p-*.parquet"):
        meta = pq.ParquetFile(path).metadata
        assert 1 <= meta.num_row_groups <= 3, (path, meta.num_row_groups)
        table = pq.read_table(path)
        # Each file holds one partition's rows.
        assert len({p.split("/")[4] for p in table.column("path").to_pylist()}) == 1
        got += table.column("path").to_pylist()
    assert len(got) == len(want) == 40 * 30 * 5
    assert set(got) == want
    assert files.pieces == len(list(tmp_path.glob("p-*.parquet")))


def test_a_writer_error_reaches_the_caller(tmp_path):
    files = reader.PartitionFiles(str(tmp_path / "missing"), budget=1, writers=2, row_group_rows=1)
    with pytest.raises(OSError):
        for i in range(20):
            files.add("a", part_rows("a", i, 1))
        files.close()
