"""Probe the VAST Catalog for the columns xdu-vast needs. Read-only.

Prints the bc_table_* snapshots, the newest snapshot's schema, the element types under DIR, and
for up to --limit entries under DIR the catalog row beside os.lstat of the same path, so the
column names, time units and mode encoding can be read off rather than assumed.

Credentials come from the boto3 chain: AWS_SHARED_CREDENTIALS_FILE, AWS_PROFILE, or
AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY. Nothing is written.
"""

import argparse
import collections
import datetime
import os
import re
import stat
import sys

import logging

import boto3
import pyarrow as pa
import vastdb
from ibis import _

SNAPSHOT_PREFIX = "bc_table_"

# vastdb asks a catalog for its sorted columns, logs the refusal, then carries on.
logging.getLogger("vastdb.errors").addFilter(
    lambda record: "?sorted-columns" not in str(getattr(record, "args", ""))
)
MOUNTINFO = "/proc/self/mountinfo"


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
            found = (target, fstype, _unescape(source))
    return found


def mount_and_export(path):
    """Return (mountpoint, export path, NFS host) for an NFS path, or exit."""
    mountpoint, fstype, source = find_mount(path)
    nfs = re.fullmatch(r"(\[[^]]*\]|[^:]*):(/.*)", source or "")
    if not (fstype and fstype.startswith("nfs") and nfs):
        sys.exit(f"{path} is not on an NFS mount (found {fstype} {source} at {mountpoint})")
    return mountpoint, nfs.group(2), nfs.group(1)


def as_epoch(value):
    """A catalog timestamp as Unix seconds, assuming the naive value is UTC."""
    if isinstance(value, datetime.datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=datetime.timezone.utc)
        return value.timestamp()
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("dir", help="a small directory on a VAST NFS mount, absolute path")
    parser.add_argument("--endpoint", default=os.environ.get("AWS_S3_ENDPOINT_URL"))
    parser.add_argument("--no-ssl-verify", action="store_true")
    parser.add_argument("--limit", type=int, default=12, help="entries to compare with lstat")
    args = parser.parse_args()

    # The catalog holds the server's path, so a symlinked spelling (~/project) must resolve first.
    target = os.path.realpath(args.dir)
    mountpoint, export, host = mount_and_export(target)
    catalog_dir = os.path.normpath(os.path.join(export, os.path.relpath(target, mountpoint)))
    prefix = catalog_dir.rstrip("/") + "/"
    endpoint = args.endpoint or f"http://{host}"
    print(f"mount {mountpoint}  export {export}  catalog prefix {prefix}  endpoint {endpoint}")

    creds = boto3.Session().get_credentials()
    if creds is None:
        sys.exit("No AWS credentials found. Set AWS_SHARED_CREDENTIALS_FILE or AWS_PROFILE.")
    creds = creds.get_frozen_credentials()
    session = vastdb.connect(
        endpoint=endpoint, access=creds.access_key, secret=creds.secret_key, ssl_verify=not args.no_ssl_verify
    )

    with session.transaction() as tx:
        snaps = {s.name.rpartition("/.snapshot/")[2]: s for s in tx.catalog_snapshots()}
        names = sorted(n for n in snaps if n.startswith(SNAPSHOT_PREFIX))
        print(f"\n{len(snaps)} catalog snapshots, {len(names)} {SNAPSHOT_PREFIX}*: oldest {names[:1]}, newest {names[-1:]}")
        if not names:
            sys.exit("no bc_table_* snapshot")
        catalog = tx.catalog(snaps[names[-1]])

        schema = catalog.columns()
        print(f"\nSchema of {names[-1]}:")
        for field in schema:
            print(f"  {field.name}: {field.type}")

        # The directory's own row sits under its parent. vastdb serializes only an AND of
        # per-column clauses, so an OR across parent_path and name is refused client-side;
        # the row takes a second query instead.
        parent, base = os.path.split(catalog_dir)
        below = catalog.select(columns=schema.names, predicate=_.parent_path.startswith(prefix)).read_all()
        itself = catalog.select(
            columns=schema.names,
            predicate=(_.parent_path == parent.rstrip("/") + "/") & (_.name == base),
        ).read_all()
        table = pa.concat_tables([itself, below])

    # Timestamps arrive as nanoseconds, which datetime cannot hold; keep them as raw integers.
    for i, field in enumerate(table.schema):
        if pa.types.is_timestamp(field.type):
            table = table.set_column(i, field.name, table.column(i).cast(pa.int64()))

    print(f"\n{table.num_rows} catalog entries under {prefix}")
    types = collections.Counter(table.column("element_type").to_pylist())
    print("element_type counts:", dict(types))
    snapshot_rows = [p for p in table.column("parent_path").to_pylist() if "/.snapshot" in p or "/.snapshots" in p]
    print(f"entries under a .snapshot(s) directory: {len(snapshot_rows)}")

    rows = table.to_pylist()
    # One of each element type first, then files, so the sample covers every kind present.
    seen, sample = set(), []
    for row in rows:
        if row["element_type"] not in seen:
            seen.add(row["element_type"])
            sample.append(row)
    sample += [r for r in rows if r["element_type"] == "FILE" and r not in sample]
    for row in sample[: args.limit]:
        catalog_path = row["parent_path"] + row["name"]
        live = mountpoint.rstrip("/") + catalog_path[len(export.rstrip("/")) :]
        print(f"\n== {row['element_type']}  {live}")
        for key in schema.names:
            value = row[key]
            extra = ""
            if pa.types.is_timestamp(schema.field(key).type) and value is not None:
                extra = f"  -> epoch s {value // 1_000_000_000}"
            elif isinstance(value, int) and "mode" in key:
                extra = f"  -> oct {value:o}"
            print(f"  {key} = {value!r}{extra}")
        try:
            st = os.lstat(live)
        except OSError as e:
            print(f"  lstat: {e}")
            continue
        print(
            f"  lstat: type={stat.filemode(st.st_mode)} mode={st.st_mode:o} perm={st.st_mode & 0o7777:o}"
            f" uid={st.st_uid} gid={st.st_gid} size={st.st_size} blocks={st.st_blocks} nlink={st.st_nlink}"
            f" ino={st.st_ino} atime={st.st_atime_ns} mtime={st.st_mtime_ns} ctime={st.st_ctime_ns}"
        )


if __name__ == "__main__":
    main()
