"""Read one VAST Catalog snapshot for xdu-vast. Experimental; not shipped.

xdu-vast runs this once to name the snapshot and once to scan the crawl root. The scan writes
the root's own row, each partition's rows as Parquet pieces, and the top-level listing, into
--outdir; xdu-vast sorts each partition into walk order with DuckDB, since the catalog returns
rows in no useful order and the directory summaries need each subtree contiguous. Diagnostics go to stderr, and any failure exits
non-zero, which fails the xdu-vast run.

The catalog stores the NFS server's path (`/project/...`), so ROOT is resolved to its mount
and every row's path is mapped back under ROOT. ROOT must already be canonical: xdu-vast
passes its canonicalized crawl root, as xdu stores it.

Credentials come from the boto3 chain: AWS_SHARED_CREDENTIALS_FILE, AWS_PROFILE, or
AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY. The endpoint defaults to the NFS server of ROOT.
"""

import argparse
import collections
import concurrent.futures
import ipaddress
import logging
import os
import re
import resource
import socket
import sys
import threading
import time
from urllib.parse import urlsplit

import boto3
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
import vastdb
from ibis import _

SNAPSHOT_PREFIX = "bc_table_"
MOUNTINFO = "/proc/self/mountinfo"

# The worker of each VIP holds up to num_sub_splits x this many rows; the vastdb default,
# 128 Ki, measured 2 GiB more peak memory in vastsnapcomp's load profile.
ROWS_PER_SUB_SPLIT = 32 * 1024

# The rows xdu-vast reads. Times stay nanoseconds: the conversion to seconds floors, and
# that is done once, in Rust, where the index's other integer columns are built.
ROW_SCHEMA = pa.schema(
    [
        ("kind", pa.utf8()),
        ("path", pa.utf8()),
        ("size", pa.int64()),
        ("uid", pa.int64()),
        ("gid", pa.int64()),
        ("mode", pa.int64()),
        ("atime_ns", pa.int64()),
        ("mtime_ns", pa.int64()),
        ("ctime_ns", pa.int64()),
        # The catalog's file handle: xdu-vast keeps one row per handle under a path.
        ("handle_id", pa.int64()),
        ("clone_id", pa.int64()),
    ]
)
TOP_SCHEMA = pa.schema([("name", pa.utf8()), ("kind", pa.utf8())])

CATALOG_COLUMNS = [
    "element_type",
    "parent_path",
    "name",
    "size",
    "uid",
    "gid",
    "nfs_mode_bits",
    "atime",
    "mtime",
    "ctime",
    "phandle",
]

# vastdb asks a catalog for its sorted columns, logs the refusal, then carries on.
logging.getLogger("vastdb.errors").addFilter(
    lambda record: "?sorted-columns" not in str(getattr(record, "args", ""))
)


def _unescape(field):
    return re.sub(r"\\([0-7]{3})", lambda m: chr(int(m.group(1), 8)), field)


def find_mount(path):
    """Return the mount point, file system type and source of the mount that holds path."""
    found = ("", None, None)
    with open(MOUNTINFO, encoding="utf-8", errors="surrogateescape") as mounts:
        for line in mounts:
            fields = line.split()
            target = _unescape(fields[4])
            dash = fields.index("-")
            fstype, source = fields[dash + 1 : dash + 3]
            if not (path == target or path.startswith(target.rstrip("/") + "/")) or len(target) < len(found[0]):
                continue
            # A later mount on the same target hides the earlier one.
            found = (target, fstype, _unescape(source))
    return found


class PathMap:
    """Maps between a mount path and the NFS server's path that the catalog stores."""

    def __init__(self, mountpoint, export):
        self.mountpoint = mountpoint.rstrip("/")
        self.export = export.rstrip("/")

    @classmethod
    def for_path(cls, path):
        mountpoint, fstype, source = find_mount(path)
        nfs = re.fullmatch(r"(\[[^]]*\]|[^:]*):(/.*)", source or "")
        if not (fstype and fstype.startswith("nfs") and nfs):
            raise ValueError(f"{path} is not on an NFS mount (found {fstype} {source} at {mountpoint})")
        return cls(mountpoint, nfs.group(2)), nfs.group(1)

    def to_catalog(self, path):
        rel = os.path.relpath(path, self.mountpoint or "/")
        return os.path.normpath(os.path.join(self.export or "/", rel))

    def dir_prefix(self, path):
        """The parent_path value of the entries directly in directory path."""
        return self.to_catalog(path).rstrip("/") + "/"


def nfs_endpoint(host):
    """An HTTP URL for an NFS server, named by its reverse DNS record if host is an address.

    The name is usually a round-robin record for the whole VIP pool, where the address is one
    VIP; resolve_data_endpoints then fans the query out across all of them.
    """
    host = host.strip("[]")
    try:
        ipaddress.ip_address(host)
        host = socket.gethostbyaddr(host)[0]
    except (ValueError, OSError):
        pass
    return f"http://{host}"


def resolve_data_endpoints(url):
    """Expand the endpoint's round-robin DNS record into one URL per VIP."""
    parts = urlsplit(url)
    if not parts.hostname:
        raise ValueError(f"no host name in endpoint URL: {url}")
    port = f":{parts.port}" if parts.port else ""
    infos = socket.getaddrinfo(parts.hostname, None, socket.AF_INET, socket.SOCK_STREAM)
    addrs = {info[4][0] for info in infos}
    return [f"{parts.scheme}://{addr}{port}" for addr in sorted(addrs, key=ipaddress.ip_address)]


def connect(args, host):
    creds = boto3.Session().get_credentials()
    if creds is None:
        raise ValueError("No AWS credentials found. Set AWS_SHARED_CREDENTIALS_FILE, AWS_PROFILE, or the key pair.")
    creds = creds.get_frozen_credentials()
    endpoint = args.endpoint or os.environ.get("AWS_S3_ENDPOINT_URL") or nfs_endpoint(host)
    session = vastdb.connect(
        endpoint=endpoint, access=creds.access_key, secret=creds.secret_key, ssl_verify=not args.no_ssl_verify
    )
    return session, endpoint


def snapshot_name(snapshot):
    return snapshot.name.rpartition("/.snapshot/")[2]


def open_snapshot(tx, name):
    snapshots = {snapshot_name(s): s for s in tx.catalog_snapshots()}
    if not name.startswith(SNAPSHOT_PREFIX) or name not in snapshots:
        raise ValueError(f"No catalog snapshot named {name}")
    catalog = tx.catalog(snapshots[name])
    missing = [c for c in CATALOG_COLUMNS if c not in catalog.columns().names]
    if missing:
        raise ValueError(f"Snapshot {name} has no column {', '.join(missing)}")
    return catalog


def to_rows(batch, pathmap, root):
    """Convert a catalog batch to ROW_SCHEMA, mapping each path under root.

    Only FILE and DIR rows survive; the predicate already asked for nothing else, and this
    filter keeps a symlink out even if the server's filter is wider than asked.
    """
    etype = batch.column("element_type")
    keep = pc.or_(pc.equal(etype, "FILE"), pc.equal(etype, "DIR"))
    batch = batch.filter(keep)
    if batch.num_rows == 0:
        return None
    full = pc.binary_join_element_wise(batch.column("parent_path"), batch.column("name"), "")
    export_root = pathmap.to_catalog(root).rstrip("/")
    inside = pc.or_(pc.equal(full, export_root), pc.starts_with(full, export_root + "/"))
    if not pc.all(inside).as_py():
        stray = full.filter(pc.invert(inside))[0].as_py()
        raise ValueError(f"catalog row outside {export_root}: {stray}")
    # Every row starts with export_root (checked above), so replacing that many leading
    # characters with root maps it; utf8_replace_slice counts code points, as len() does.
    paths = pc.utf8_replace_slice(full, start=0, stop=len(export_root), replacement=root.rstrip("/"))
    kind = pc.if_else(pc.equal(batch.column("element_type"), "DIR"), "dir", "file")

    def ns(name):
        return batch.column(name).cast(pa.int64())

    return pa.RecordBatch.from_arrays(
        [
            kind,
            paths,
            batch.column("size").cast(pa.int64()),
            batch.column("uid").cast(pa.int64()),
            batch.column("gid").cast(pa.int64()),
            batch.column("nfs_mode_bits").cast(pa.int64()),
            ns("atime"),
            ns("mtime"),
            ns("ctime"),
            pc.struct_field(batch.column("phandle"), "handle_id").cast(pa.int64()),
            pc.struct_field(batch.column("phandle"), "clone_id").cast(pa.int64()),
        ],
        schema=ROW_SCHEMA,
    )


def entry_predicate(pathmap, path):
    """The one catalog row naming path itself."""
    parent, base = os.path.split(pathmap.to_catalog(path))
    return (_.parent_path == parent.rstrip("/") + "/") & (_.name == base)


def kinds(*types):
    # vastdb serializes an AND of per-column clauses; an OR within one column is allowed.
    predicate = _.element_type == types[0]
    for t in types[1:]:
        predicate = predicate | (_.element_type == t)
    return predicate


def cmd_snapshots(args):
    pathmap, host = PathMap.for_path(args.root)
    session, _endpoint = connect(args, host)
    with session.transaction() as tx:
        names = sorted(n for n in map(snapshot_name, tx.catalog_snapshots()) if n.startswith(SNAPSHOT_PREFIX))
    if not names:
        raise ValueError(f"No {SNAPSHOT_PREFIX}* snapshot in the catalog")
    print(names[-1])


ROOT_PARTITION = "__root__"
TOP_KINDS = {"DIR": "dir", "FILE": "file", "SYMLINK": "symlink"}


def partition_stem(key):
    """The file name stem of a partition's pieces. Hex, so any directory name is a safe file
    name; xdu-vast derives the same stem from the partition key."""
    return "p-" + key.encode().hex()


def partition_keys(rows, root):
    """Each row's flat partition: the top-level directory it is in, or is; __root__ for a
    file directly under root. A top-level directory's own row goes with its partition, as the
    walk of that partition reports its root."""
    prefix_len = len(root.rstrip("/")) + 1
    rel = pc.utf8_slice_codeunits(rows.column("path"), prefix_len)
    first = pc.list_element(pc.split_pattern(rel, "/", max_splits=1), 0)
    nested = pc.match_substring(rel, "/")
    is_dir = pc.equal(rows.column("kind"), "dir")
    return pc.if_else(pc.or_(nested, is_dir), first, ROOT_PARTITION)


def split_by_partition(rows, keys):
    """Yield (key, rows) for each partition key in a batch, each part in buffers of its own.

    A take per partition, never a slice of the sorted batch: a slice shares its parent's
    buffers, so a few rows of a small partition waiting in PartitionFiles would keep the whole
    batch alive. Slices took the scan of all of /nfs/roberts/project to its job's 64 GiB limit
    while the buffer held under 1M rows.
    """
    order = pc.sort_indices(keys)
    runs = pc.run_end_encode(keys.take(order))
    start = 0
    for end, key in zip(runs.run_ends.to_pylist(), runs.values.to_pylist()):
        yield key, rows.take(order.slice(start, end - start))
        start = end


class PartitionFiles:
    """Writes each partition's rows as Parquet files under outdir, from many threads at once.

    Rows wait in per-partition buffers. A partition whose buffer reaches row_group_rows, or the
    largest partitions once all buffers together pass budget, are handed to a writer thread,
    which adds them as one row group to the partition's open file. A file closes after
    row_groups_per_file row groups, and the least recently written one closes when max_open are
    open: an open Parquet writer keeps a file descriptor and about 8 KB of metadata for each of
    its row groups. With a piece per flush instead, a scan of all of /nfs/roberts/project wrote
    264,523 files of about 2,900 rows, and the writes held up the catalog read: in a profile of
    an 11.6M-entry scan, 24% of the main thread's time was in pq.write_table.

    pyarrow releases the GIL while it encodes and writes, so writer threads overlap with the
    read. A semaphore with one slot for each queued write bounds the rows that wait for a
    writer. The first error of any writer is raised by the next add or by close.
    """

    def __init__(self, outdir, budget, writers=4, row_group_rows=128 * 1024, row_groups_per_file=64, max_open=256):
        self.outdir = outdir
        self.budget = budget
        self.row_group_rows = row_group_rows
        self.row_groups_per_file = row_groups_per_file
        self.max_open = max_open
        self.lock = threading.Lock()  # buffers, counts, total, open, pieces
        self.buffers = {}
        self.counts = {}
        self.total = 0
        self.pieces = 0
        # key -> [writer or None, row groups in its file]; ordered by last write, oldest first.
        self.open = collections.OrderedDict()
        self.key_locks = collections.defaultdict(threading.Lock)
        self.pool = concurrent.futures.ThreadPoolExecutor(writers, thread_name_prefix="parquet-writer")
        self.slots = threading.BoundedSemaphore(2 * writers)
        self.futures = set()
        self.error = None

    def add(self, key, batch):
        self.raise_error()
        with self.lock:
            self.buffers.setdefault(key, []).append(batch)
            self.counts[key] = self.counts.get(key, 0) + batch.num_rows
            self.total += batch.num_rows
            ready = [key] if self.counts[key] >= self.row_group_rows else []
            if self.total > self.budget:
                for k in sorted(self.counts, key=self.counts.get, reverse=True):
                    if self.total - sum(self.counts[r] for r in ready) <= self.budget // 2:
                        break
                    if k not in ready:
                        ready.append(k)
            jobs = [(k, self.take(k)) for k in ready]
        for k, batches in jobs:
            self.submit(k, batches)

    def take(self, key):
        """Remove a partition's buffered rows. The caller holds self.lock."""
        batches = self.buffers.pop(key)
        self.total -= self.counts.pop(key)
        return batches

    def submit(self, key, batches):
        self.slots.acquire()
        try:
            future = self.pool.submit(self.write, key, batches)
        except BaseException:
            self.slots.release()
            raise
        with self.lock:
            self.futures.add(future)
        future.add_done_callback(self.done)

    def done(self, future):
        self.slots.release()
        with self.lock:
            self.futures.discard(future)
            if future.exception() is not None and self.error is None:
                self.error = future.exception()

    def raise_error(self):
        if self.error is not None:
            raise self.error

    def write(self, key, batches):
        table = pa.Table.from_batches(batches, schema=ROW_SCHEMA)
        with self.lock:
            key_lock = self.key_locks[key]
        with key_lock:
            with self.lock:
                state = self.open.pop(key, None)
                if state is None:
                    path = os.path.join(self.outdir, f"{partition_stem(key)}-{self.pieces:06d}.parquet")
                    self.pieces += 1
                    state = [path, None, 0]
                self.open[key] = state
            if state[1] is None:
                state[1] = pq.ParquetWriter(state[0], ROW_SCHEMA)
            # One call, one row group: the writer splits only past row_group_size rows.
            state[1].write_table(table, row_group_size=max(table.num_rows, 1))
            state[2] += 1
            if state[2] >= self.row_groups_per_file:
                state[1].close()
                with self.lock:
                    del self.open[key]
        self.close_oldest(key)

    def close_oldest(self, current):
        """Close least recently written files while more than max_open are open. A partition
        being written by another thread is passed over, not waited for."""
        while True:
            with self.lock:
                if len(self.open) <= self.max_open:
                    return
                victim = next((k for k in self.open if k != current and not self.key_locks[k].locked()), None)
                victim_lock = self.key_locks[victim] if victim is not None else None
            if victim is None:
                return
            with victim_lock:
                with self.lock:
                    state = self.open.pop(victim, None)
                if state is not None and state[1] is not None:
                    state[1].close()

    def close(self):
        with self.lock:
            jobs = [(k, self.take(k)) for k in list(self.buffers)]
        for k, batches in jobs:
            self.raise_error()
            self.submit(k, batches)
        self.pool.shutdown(wait=True)
        self.raise_error()
        for state in self.open.values():
            if state[1] is not None:
                state[1].close()
        self.open.clear()


def convert(batch, pathmap, root, top_prefix):
    """One catalog batch as (top-level names, their kinds, entry count, [(key, rows)])."""
    top = batch.filter(pc.equal(batch.column("parent_path"), top_prefix))
    names = top.column("name").to_pylist()
    kinds_ = [TOP_KINDS.get(t, "other") for t in top.column("element_type").to_pylist()]
    rows = to_rows(batch, pathmap, root)
    if rows is None:
        return names, kinds_, 0, []
    return names, kinds_, rows.num_rows, list(split_by_partition(rows, partition_keys(rows, root)))


def cmd_scan(args):
    """Write every partition of ROOT from two catalog queries, whatever the partition count.

    A catalog query costs about a full scan of the catalog however few rows it returns (about
    a minute on Roberts), so the partitions are split here rather than queried one by one.

    The main thread only takes batches from vastdb. Converting, splitting and writing them ran
    on it too, one after another, and took two thirds of its time in a profile; they are pyarrow
    calls that release the GIL, so a pool of converters and the writers of PartitionFiles do
    them while the next batches arrive. A semaphore bounds the batches waiting to convert.
    """
    root = args.root.rstrip("/") or "/"
    pathmap, host = PathMap.for_path(root)
    session, endpoint = connect(args, host)
    config = vastdb.config.QueryConfig(
        data_endpoints=resolve_data_endpoints(endpoint), limit_rows_per_sub_split=ROWS_PER_SUB_SPLIT
    )
    top_prefix = pathmap.dir_prefix(root)
    files = PartitionFiles(
        args.outdir,
        args.buffer_rows,
        writers=args.writer_threads,
        row_groups_per_file=args.row_groups_per_file,
        max_open=args.max_open,
    )
    names, top_kinds = [], []
    started = time.monotonic()
    count = 0
    converters = concurrent.futures.ThreadPoolExecutor(args.convert_threads, thread_name_prefix="convert")
    slots = threading.BoundedSemaphore(2 * args.convert_threads)
    pending = []

    def convert_and_add(batch):
        try:
            names_, kinds_, n, parts = convert(batch, pathmap, root, top_prefix)
            for key, part in parts:
                files.add(key, part)
            return names_, kinds_, n
        finally:
            slots.release()

    def collect(done):
        nonlocal count
        for future in done:
            names_, kinds_, n = future.result()
            names.extend(names_)
            top_kinds.extend(kinds_)
            count += n

    try:
        with session.transaction() as tx:
            catalog = open_snapshot(tx, args.snapshot)

            # The root's own row: its mode is on every partition's chain of directories.
            own = catalog.select(columns=CATALOG_COLUMNS, predicate=entry_predicate(pathmap, root) & kinds("DIR"))
            own_rows = [r for r in (to_rows(b, pathmap, root) for b in own) if r is not None]
            pq.write_table(
                pa.Table.from_batches(own_rows, schema=ROW_SCHEMA), os.path.join(args.outdir, "root.parquet")
            )

            below = _.parent_path.startswith(top_prefix) & kinds("FILE", "DIR", "SYMLINK")
            for batch in catalog.select(columns=CATALOG_COLUMNS, predicate=below, config=config):
                slots.acquire()
                pending.append(converters.submit(convert_and_add, batch))
                # Collect what has finished, so a failure stops the read early and the list
                # of futures stays short.
                if len(pending) > 4 * args.convert_threads:
                    finished = [f for f in pending if f.done()]
                    pending = [f for f in pending if not f.done()]
                    collect(finished)
        collect(pending)
    finally:
        converters.shutdown(wait=True)
    files.close()
    pq.write_table(
        pa.Table.from_arrays([pa.array(names, pa.utf8()), pa.array(top_kinds, pa.utf8())], schema=TOP_SCHEMA),
        os.path.join(args.outdir, "toplevel.parquet"),
    )
    elapsed = time.monotonic() - started
    # CPU time over all of the process's threads, vastdb's per-VIP workers included: near
    # elapsed means the reader is bound by one core, far below it means it waits on the catalog.
    usage = resource.getrusage(resource.RUSAGE_SELF)
    cpu = usage.ru_utime + usage.ru_stime
    print(
        f"xdu-vast-reader: {count} entries under {root} from {args.snapshot} in {elapsed:.1f}s, "
        f"{files.pieces} pieces, cpu {cpu:.1f}s ({cpu / max(elapsed, 1e-9):.0%} of one core), "
        f"peak RSS {usage.ru_maxrss / 1024 / 1024:.1f} GiB",
        file=sys.stderr,
    )


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--endpoint", help="VAST DB endpoint URL (default: AWS_S3_ENDPOINT_URL, else ROOT's NFS server)")
    parser.add_argument("--no-ssl-verify", action="store_true", help="accept any TLS certificate from the endpoint")
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("snapshots", help="print the newest bc_table_* snapshot name")
    p.add_argument("root")
    p.set_defaults(func=cmd_snapshots)

    p = sub.add_parser("scan", help="write the root's row, every partition's rows and the top level to --outdir")
    p.add_argument("--snapshot", required=True)
    p.add_argument("--outdir", required=True, help="an existing directory for the Parquet files")
    p.add_argument("--buffer-rows", type=int, default=1_000_000, help="rows held before pieces are written")
    p.add_argument("--convert-threads", type=int, default=4, help="threads converting catalog batches")
    p.add_argument("--writer-threads", type=int, default=4, help="threads writing Parquet files")
    p.add_argument("--row-groups-per-file", type=int, default=64, help="row groups before a file is closed")
    p.add_argument("--max-open", type=int, default=256, help="partition files open at once")
    p.add_argument("root", help="the canonical crawl root")
    p.set_defaults(func=cmd_scan)

    args = parser.parse_args(argv)
    try:
        args.func(args)
    except BrokenPipeError:
        # xdu-vast stopped reading: it has already failed and says why.
        sys.stderr.close()
        return 1
    except (ValueError, OSError) as e:
        print(f"xdu-vast-reader: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
