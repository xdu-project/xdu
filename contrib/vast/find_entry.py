"""Print every catalog row naming one path, with every column. Read-only.

xdu-vast fails a partition when the catalog returns a path more than once; this shows what the
rows are, so a stale entry, a second element type or a second inode can be told apart.

    find_entry.py --snapshot bc_table_... PATH

Credentials and the endpoint come as for xdu_vast_reader.py.
"""

import argparse
import os
import sys

import pyarrow as pa
import pyarrow.compute as pc

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import xdu_vast_reader as reader  # noqa: E402


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("path", help="absolute path on the VAST NFS mount")
    parser.add_argument("--snapshot", required=True, help="a bc_table_* snapshot name")
    parser.add_argument("--endpoint")
    parser.add_argument("--no-ssl-verify", action="store_true")
    args = parser.parse_args()

    pathmap, host = reader.PathMap.for_path(args.path)
    session, endpoint = reader.connect(args, host)
    print(f"catalog path {pathmap.to_catalog(args.path)}  endpoint {endpoint}")
    with session.transaction() as tx:
        catalog = reader.open_snapshot(tx, args.snapshot)
        columns = catalog.columns().names
        rows = []
        for batch in catalog.select(columns=columns, predicate=reader.entry_predicate(pathmap, args.path)):
            # Timestamps as integers: pyarrow cannot turn every ns value into a datetime.
            arrays = [
                pc.cast(col, pa.int64()) if pa.types.is_timestamp(col.type) else col for col in batch.columns
            ]
            rows += pa.RecordBatch.from_arrays(arrays, names=batch.schema.names).to_pylist()
    print(f"{len(rows)} rows")
    for i, row in enumerate(rows, 1):
        print(f"\n== row {i}")
        for key in sorted(row):
            print(f"  {key} = {row[key]!r}")


if __name__ == "__main__":
    main()
