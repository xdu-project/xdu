"""Print a Parquet file the reader wrote, one row per line. A debugging aid."""

import sys

import pyarrow.parquet as pq

table = pq.read_table(sys.argv[1])
print(table.schema)
for row in table.to_pylist():
    print(row)
print(f"{table.num_rows} rows")
