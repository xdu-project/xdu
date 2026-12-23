"""Compare two xdu indexes of one tree row for row: an xdu walk (A) and an xdu-vast build (B).

"Identical" here means the same partitions, the same set of file rows in each (all eight
columns), the same directory summaries once each index's partial rows are merged by path as
the readers merge them, and the same manifest. Row order and chunk boundaries are ignored:
they already differ between two xdu runs. Exits 0 when the indexes match, 1 otherwise.

A's paths are rebased onto B's crawl root when the two manifests name different roots, so an
index of a filesystem snapshot (`.snapshot/NAME/...`) compares with one of the live tree. For
indexes of hundreds of millions of rows, --db puts DuckDB's tables in a file and its spills
beside it, so the comparison is bounded by disk rather than memory.

Modes are compared by their permission bits. The catalog does not record setuid, setgid or
sticky, so B lacks them wherever A has them; those differences are counted and shown, but do
not make the indexes differ. Nor does it record the ACL mask that lstat reports as the group
bits of an entry with a POSIX ACL, so such an entry can differ in its group bits; those
differences do make the indexes differ, since nothing here can tell them from a chmod.
"""

import argparse
import json
import os
import re
import sys

import duckdb

COLUMNS = ["path", "size", "uid", "gid", "mode", "atime", "mtime", "ctime"]
SUMMARY_FILE = ".xdu-dirs"
MODE_COLUMNS = {"mode", "dir_mode"}
# A negative dir_mode is DIR_MODE_UNKNOWN, not a mode to mask.
PERM_MACRO = "CREATE MACRO perm(x) AS CASE WHEN x < 0 THEN x ELSE x & 511 END"


def joined(con, name, x, y, cols):
    """Join x and y on path once, into table name, holding each side's columns as a_c and b_c.

    Every count and example after this reads name, so an index of 700M rows is joined once
    rather than once per column: each join of two such tables spills and takes minutes.
    """
    sides = ", ".join(f"{x}.{c} AS a_{c}, {y}.{c} AS b_{c}" for c in cols)
    con.execute(
        f"CREATE TABLE {name} AS SELECT coalesce({x}.path, {y}.path) AS path, "
        f"{x}.path IS NOT NULL AS in_a, {y}.path IS NOT NULL AS in_b, {sides} "
        f"FROM {x} FULL JOIN {y} ON {x}.path = {y}.path"
    )


def differs(c):
    """SQL over a table from joined() that is true when column c differs beyond the special bits."""
    if c in MODE_COLUMNS:
        return f"perm(a_{c}) <> perm(b_{c})"
    return f"a_{c} <> b_{c}"


def walk(index, wanted):
    """Every file below index whose name passes wanted, hidden directories included.

    glob's ** skips a directory whose name starts with a dot, so a partition named
    .pnpm-store dropped out of both sides at once and read as a match.
    """
    return sorted(
        os.path.join(d, f) for d, _, names in os.walk(os.path.abspath(index)) for f in names if wanted(f)
    )


def chunks(index):
    index = os.path.abspath(index)
    files = walk(index, lambda name: name.endswith(".parquet"))
    if not files:
        sys.exit(f"{index}: no chunks")
    return files


def summaries(index):
    return walk(index, lambda name: name == SUMMARY_FILE)


def manifest(index):
    path = os.path.join(index, "_xdu.json")
    return json.load(open(path)) if os.path.exists(path) else None


def marker(index):
    path = os.path.join(index, ".xdu-complete")
    return open(path).read() if os.path.exists(path) else None


def min_mode_differences(con, limit):
    """Count directories whose min_mode in B is not what the catalog's modes give.

    min_mode is a numeric minimum, so masking A's value is not B's: a 4600 file beside a 0755
    one gives 0755 in A and 0600 in B. Where the masked values disagree, B is checked against the
    minimum of A's own file modes below the directory, masked. Only directories whose file
    count and bytes agree are recomputed; one that holds different files already differs.

    Each of A's files is expanded into its ancestor directories and joined to the suspects by
    equality, which hashes. A starts_with join cannot: against the whole of /nfs/roberts/project,
    with ACL masks making ~100K directories suspect, it compared every suspect with every one of
    700M files and ran for over 45 minutes without finishing.
    """
    plain = con.execute(
        "SELECT count(*) FROM jd WHERE in_a AND in_b AND a_min_mode <> b_min_mode "
        "AND (a_files <> b_files OR a_bytes <> b_bytes)"
    ).fetchone()[0]
    rows = con.execute(
        "WITH suspect AS (SELECT path, a_min_mode AS a_min, b_min_mode AS b_min "
        "  FROM jd WHERE in_a AND in_b AND a_min_mode <> b_min_mode "
        "  AND a_files = b_files AND a_bytes = b_bytes), "
        "ancestors AS (SELECT unnest(list_transform(range(2, len(parts)), "
        "    lambda i: array_to_string(parts[1:i], '/'))) AS dir, mode "
        "  FROM (SELECT string_split(path, '/') AS parts, mode FROM a)), "
        "expected AS (SELECT dir AS path, min(mode & 511) AS want FROM ancestors "
        "  WHERE dir IN (SELECT path FROM suspect) GROUP BY dir) "
        "SELECT s.path, s.a_min, s.b_min, e.want FROM suspect s LEFT JOIN expected e USING (path) "
        "WHERE e.want IS DISTINCT FROM s.b_min ORDER BY s.path"
    ).fetchall()
    for p, a_min, b_min, want in rows[:limit]:
        print(f"    min_mode: {p}  a={a_min:o}  b={b_min:o}  expected={'none' if want is None else format(want, 'o')}")
    return plain + len(rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("a", help="index built by xdu")
    parser.add_argument("b", help="index built by xdu-vast")
    parser.add_argument("-n", type=int, default=10, help="example rows to show per difference")
    parser.add_argument("--db", help="a database file to hold the tables, for indexes too large for memory")
    parser.add_argument("--memory-limit", help="DuckDB's memory_limit, e.g. 40GB")
    parser.add_argument(
        "--skip-min-mode", action="store_true", help="skip recomputing min_mode from A's files below each directory"
    )
    args = parser.parse_args()
    # A batch log is a file, where print would buffer; each section shows as it is reached.
    sys.stdout.reconfigure(line_buffering=True)
    con = duckdb.connect(args.db or ":memory:")
    if args.db:
        con.execute("SET temp_directory = ?", [args.db + ".tmp"])
    if args.memory_limit:
        con.execute("SET memory_limit = ?", [args.memory_limit])
    con.execute("SET preserve_insertion_order = false")
    con.execute(PERM_MACRO)
    same = True

    ma, mb = manifest(args.a), manifest(args.b)
    root_a, root_b = (ma or {}).get("root"), (mb or {}).get("root")
    rebase = root_a and root_b and root_a != root_b
    if rebase:
        print(f"== Rebasing a's paths from {root_a} onto {root_b}")
        a_path = f"(? || substr(path, {len(root_a) + 1})) AS path"
    else:
        a_path = "path"

    for side, index in (("a", args.a), ("b", args.b)):
        # The partition is the chunk's directory below the index root.
        moved = side == "a" and rebase
        path = a_path if moved else "path"
        con.execute(
            f"CREATE TABLE {side} AS SELECT {path}, {', '.join(COLUMNS[1:])}, "
            "regexp_extract(filename, ?, 1) AS partition "
            "FROM read_parquet(?, hive_partitioning = false, filename = true)",
            ([root_b] if moved else [])
            + ["^" + re.escape(os.path.abspath(index)) + "/(.*)/[^/]*$", chunks(index)],
        )
        files = summaries(index)
        if files:
            con.execute(
                f"CREATE TABLE {side}_dirs AS SELECT {path}, sum(files) AS files, sum(bytes) AS bytes, "
                "max(newest_atime) AS newest_atime, max(newest_mtime) AS newest_mtime, "
                "max(newest_ctime) AS newest_ctime, min(oldest_atime) AS oldest_atime, "
                "min(min_uid) AS min_uid, max(max_uid) AS max_uid, min(min_gid) AS min_gid, "
                "max(max_gid) AS max_gid, min(min_mode) AS min_mode, max(dir_mode) AS dir_mode "
                "FROM read_parquet(?, hive_partitioning = false) GROUP BY 1",
                ([root_b] if moved else []) + [files],
            )
        else:
            con.execute(f"CREATE TABLE {side}_dirs (path VARCHAR)")

    print("== Partitions (files per partition)")
    rows = con.execute(
        "SELECT coalesce(x.partition, y.partition) AS p, x.n, y.n FROM "
        "(SELECT partition, count(*) AS n FROM a GROUP BY 1) x FULL JOIN "
        "(SELECT partition, count(*) AS n FROM b GROUP BY 1) y USING (partition) ORDER BY p"
    ).fetchall()
    for p, na, nb in rows:
        flag = "" if na == nb else "   <-- differs"
        same &= na == nb
        print(f"  {p}: {na} {nb}{flag}")

    print("\n== File rows")
    totals = {x: con.execute(f"SELECT count(*), count(DISTINCT path) FROM {x}").fetchone() for x in "ab"}
    print(
        f"  a: {totals['a'][0]} rows ({totals['a'][1]} distinct paths); "
        f"b: {totals['b'][0]} rows ({totals['b'][1]} distinct paths)"
    )
    joined(con, "j", "a", "b", COLUMNS[1:])
    for x, cond in (("a", "NOT in_b"), ("b", "NOT in_a")):
        n = con.execute(f"SELECT count(*) FROM j WHERE {cond}").fetchone()[0]
        print(f"  paths only in {x}: {n}")
        for (p,) in con.execute(f"SELECT path FROM j WHERE {cond} ORDER BY path LIMIT ?", [args.n]).fetchall():
            print(f"    {p}")
        same &= n == 0

    counts = con.execute(
        "SELECT "
        + ", ".join(f"count(*) FILTER (WHERE {differs(c)})" for c in COLUMNS[1:])
        + ", count(*) FILTER (WHERE a_mode <> b_mode AND perm(a_mode) = perm(b_mode)) "
        "FROM j WHERE in_a AND in_b"
    ).fetchone()
    differing = list(zip(COLUMNS[1:], counts[:-1]))
    print("  paths in both whose column differs: " + ", ".join(f"{c}={n}" for c, n in differing))
    for c, n in differing:
        same &= n == 0
        if n:
            for p, va, vb in con.execute(
                f"SELECT path, a_{c}, b_{c} FROM j WHERE in_a AND in_b AND {differs(c)} "
                "ORDER BY path LIMIT ?",
                [args.n],
            ).fetchall():
                print(f"    {c}: {p}  a={va:o}  b={vb:o}" if c == "mode" else f"    {c}: {p}  a={va}  b={vb}")
    print(f"  modes differing only in setuid/setgid/sticky (expected): {counts[-1]}")
    for p, ma_, mb_ in con.execute(
        "SELECT path, a_mode, b_mode FROM j WHERE in_a AND in_b "
        "AND a_mode <> b_mode AND perm(a_mode) = perm(b_mode) ORDER BY path LIMIT ?",
        [args.n],
    ).fetchall():
        print(f"    {p}  a={ma_:o}  b={mb_:o}")
    dup = {x: totals[x][0] - totals[x][1] for x in "ab"}
    if any(dup.values()):
        same = False
        print(f"  duplicate path rows: {dup}")

    print("\n== Directory summaries (merged by path)")
    cols = [r[0] for r in con.execute("DESCRIBE a_dirs").fetchall()]
    nd = {x: con.execute(f"SELECT count(*) FROM {x}_dirs").fetchone()[0] for x in "ab"}
    print(f"  directories: a={nd['a']} b={nd['b']}")
    if len(cols) > 1 and [r[0] for r in con.execute("DESCRIBE b_dirs").fetchall()] == cols:
        joined(con, "jd", "a_dirs", "b_dirs", cols[1:])
        for x, cond in (("a", "NOT in_b"), ("b", "NOT in_a")):
            n = con.execute(f"SELECT count(*) FROM jd WHERE {cond}").fetchone()[0]
            print(f"  only in {x}: {n}")
            same &= n == 0
        plain = [c for c in cols[1:] if c != "min_mode"]
        counts = dict(
            zip(
                plain,
                con.execute(
                    "SELECT "
                    + ", ".join(f"count(*) FILTER (WHERE {differs(c)})" for c in plain)
                    + " FROM jd WHERE in_a AND in_b"
                ).fetchone(),
            )
        )
        for c in plain:
            same &= counts[c] == 0
        print("  directories in both whose column differs: " + ", ".join(f"{c}={counts[c]}" for c in plain))
        for c in plain:
            if counts[c]:
                for p, va, vb in con.execute(
                    f"SELECT path, a_{c}, b_{c} FROM jd WHERE in_a AND in_b AND {differs(c)} "
                    "ORDER BY path LIMIT ?",
                    [args.n],
                ).fetchall():
                    octal = c in MODE_COLUMNS and va >= 0 and vb >= 0
                    print(f"    {c}: {p}  a={va:o}  b={vb:o}" if octal else f"    {c}: {p}  a={va}  b={vb}")
        n = con.execute(
            "SELECT count(*) FROM jd WHERE in_a AND in_b "
            "AND a_dir_mode <> b_dir_mode AND perm(a_dir_mode) = perm(b_dir_mode)"
        ).fetchone()[0]
        print(f"  dir_mode differing only in setuid/setgid/sticky (expected): {n}")
        if args.skip_min_mode:
            print("  min_mode: not checked (--skip-min-mode)")
        else:
            n = min_mode_differences(con, args.n)
            same &= n == 0
            print(f"  min_mode differing beyond setuid/setgid/sticky: {n}")
    else:
        for x, y in (("a", "b"), ("b", "a")):
            n = con.execute(f"SELECT count(*) FROM {x}_dirs WHERE path NOT IN (SELECT path FROM {y}_dirs)").fetchone()[0]
            print(f"  only in {x}: {n}")
            same &= n == 0
        print("  (no summaries in one or both indexes)")

    print("\n== Manifest")
    for key in sorted(set(ma or {}) | set(mb or {})):
        va, vb = (ma or {}).get(key), (mb or {}).get(key)
        if key == "root" and rebase:
            print(f"  {key}: {va!r} {vb!r}   (rebased)")
            continue
        flag = "" if va == vb else "   <-- differs"
        same &= va == vb
        print(f"  {key}: {va!r} {vb!r}{flag}")

    print("\n== Markers")
    for side, index in (("a", args.a), ("b", args.b)):
        print(f"  {side}: " + " ".join((marker(index) or "(none)").split()))

    print("\nIDENTICAL" if same else "\nDIFFERENT")
    return 0 if same else 1


if __name__ == "__main__":
    sys.exit(main())
