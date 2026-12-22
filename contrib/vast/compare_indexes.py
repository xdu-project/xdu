"""Compare two xdu indexes of one tree row for row: an xdu walk (A) and an xdu-vast build (B).

"Identical" here means the same partitions, the same set of file rows in each (all eight
columns), the same directory summaries once each index's partial rows are merged by path as
the readers merge them, and the same manifest. Row order and chunk boundaries are ignored:
they already differ between two xdu runs. Exits 0 when the indexes match, 1 otherwise.

Modes are compared by their permission bits. The catalog does not record setuid, setgid or
sticky, so B lacks them wherever A has them; those differences are counted and shown, but do
not make the indexes differ.
"""

import argparse
import json
import os
import sys

import duckdb

COLUMNS = ["path", "size", "uid", "gid", "mode", "atime", "mtime", "ctime"]
SUMMARY_FILE = ".xdu-dirs"
MODE_COLUMNS = {"mode", "dir_mode"}
# A negative dir_mode is DIR_MODE_UNKNOWN, not a mode to mask.
PERM_MACRO = "CREATE MACRO perm(x) AS CASE WHEN x < 0 THEN x ELSE x & 511 END"


def differs(c, x, y):
    """SQL that is true when column c differs between relations x and y beyond the special bits."""
    if c in MODE_COLUMNS:
        return f"perm({x}.{c}) <> perm({y}.{c})"
    return f"{x}.{c} <> {y}.{c}"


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
    count and bytes agree are recomputed, so the prefix join stays small; one that holds
    different files already differs, and recomputing it against every file of a large index
    would cost a scan per directory.
    """
    plain = con.execute(
        "SELECT count(*) FROM a_dirs JOIN b_dirs USING (path) WHERE a_dirs.min_mode <> b_dirs.min_mode "
        "AND (a_dirs.files <> b_dirs.files OR a_dirs.bytes <> b_dirs.bytes)"
    ).fetchone()[0]
    rows = con.execute(
        "WITH suspect AS (SELECT path, a_dirs.min_mode AS a_min, b_dirs.min_mode AS b_min "
        "  FROM a_dirs JOIN b_dirs USING (path) WHERE a_dirs.min_mode <> b_dirs.min_mode "
        "  AND a_dirs.files = b_dirs.files AND a_dirs.bytes = b_dirs.bytes), "
        "expected AS (SELECT s.path, min(a.mode & 511) AS want FROM suspect s "
        "  JOIN a ON starts_with(a.path, s.path || '/') GROUP BY s.path) "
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
    args = parser.parse_args()
    con = duckdb.connect()
    con.execute(PERM_MACRO)
    same = True

    for side, index in (("a", args.a), ("b", args.b)):
        # The partition is the chunk's directory below the index root.
        con.execute(
            f"CREATE TABLE {side} AS SELECT {', '.join(COLUMNS)}, "
            "regexp_extract(filename, ?, 1) AS partition "
            "FROM read_parquet(?, hive_partitioning = false, filename = true)",
            ["^" + os.path.abspath(index).replace(".", r"\.") + "/(.*)/[^/]*$", chunks(index)],
        )
        files = summaries(index)
        if files:
            con.execute(
                f"CREATE TABLE {side}_dirs AS SELECT path, sum(files) AS files, sum(bytes) AS bytes, "
                "max(newest_atime) AS newest_atime, max(newest_mtime) AS newest_mtime, "
                "max(newest_ctime) AS newest_ctime, min(oldest_atime) AS oldest_atime, "
                "min(min_uid) AS min_uid, max(max_uid) AS max_uid, min(min_gid) AS min_gid, "
                "max(max_gid) AS max_gid, min(min_mode) AS min_mode, max(dir_mode) AS dir_mode "
                "FROM read_parquet(?, hive_partitioning = false) GROUP BY path",
                [files],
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
    total_a, total_b = (con.execute(f"SELECT count(*), count(DISTINCT path) FROM {s}").fetchone() for s in "ab")
    print(f"  a: {total_a[0]} rows ({total_a[1]} distinct paths); b: {total_b[0]} rows ({total_b[1]} distinct paths)")
    only = {}
    for x, y in (("a", "b"), ("b", "a")):
        only[x] = con.execute(
            f"SELECT path FROM {x} WHERE path NOT IN (SELECT path FROM {y}) ORDER BY path"
        ).fetchall()
        print(f"  paths only in {x}: {len(only[x])}")
        for (p,) in only[x][: args.n]:
            print(f"    {p}")
        same &= not only[x]

    differing = [
        (c, con.execute(f"SELECT count(*) FROM a JOIN b USING (path) WHERE {differs(c, 'a', 'b')}").fetchone()[0])
        for c in COLUMNS[1:]
    ]
    print("  paths in both whose column differs: " + ", ".join(f"{c}={n}" for c, n in differing))
    for c, n in differing:
        same &= n == 0
        if n:
            for row in con.execute(
                f"SELECT path, a.{c}, b.{c} FROM a JOIN b USING (path) WHERE {differs(c, 'a', 'b')} "
                "ORDER BY path LIMIT ?",
                [args.n],
            ).fetchall():
                print(f"    {c}: {row[0]}  a={row[1]:o}  b={row[2]:o}" if c == "mode" else f"    {c}: {row[0]}  a={row[1]}  b={row[2]}")
    special = con.execute(
        "SELECT path, a.mode, b.mode FROM a JOIN b USING (path) "
        "WHERE a.mode <> b.mode AND perm(a.mode) = perm(b.mode) ORDER BY path"
    ).fetchall()
    print(f"  modes differing only in setuid/setgid/sticky (expected): {len(special)}")
    for p, ma_, mb_ in special[: args.n]:
        print(f"    {p}  a={ma_:o}  b={mb_:o}")
    dup = {s: con.execute(f"SELECT count(*) - count(DISTINCT path) FROM {s}").fetchone()[0] for s in "ab"}
    if any(dup.values()):
        same = False
        print(f"  duplicate path rows: {dup}")

    print("\n== Directory summaries (merged by path)")
    cols = [r[0] for r in con.execute("DESCRIBE a_dirs").fetchall()]
    nd = {s: con.execute(f"SELECT count(*) FROM {s}_dirs").fetchone()[0] for s in "ab"}
    print(f"  directories: a={nd['a']} b={nd['b']}")
    for x, y in (("a", "b"), ("b", "a")):
        n = con.execute(f"SELECT count(*) FROM {x}_dirs WHERE path NOT IN (SELECT path FROM {y}_dirs)").fetchone()[0]
        print(f"  only in {x}: {n}")
        same &= n == 0
    if len(cols) > 1:
        parts = []
        for c in cols[1:]:
            if c == "min_mode":
                n = min_mode_differences(con, args.n)
            else:
                n = con.execute(
                    f"SELECT count(*) FROM a_dirs JOIN b_dirs USING (path) WHERE {differs(c, 'a_dirs', 'b_dirs')}"
                ).fetchone()[0]
            same &= n == 0
            parts.append(f"{c}={n}")
        print("  directories in both whose column differs: " + ", ".join(parts))
        n = con.execute(
            "SELECT count(*) FROM a_dirs JOIN b_dirs USING (path) "
            "WHERE a_dirs.dir_mode <> b_dirs.dir_mode AND perm(a_dirs.dir_mode) = perm(b_dirs.dir_mode)"
        ).fetchone()[0]
        print(f"  dir_mode differing only in setuid/setgid/sticky (expected): {n}")
    else:
        print("  (no summaries in one or both indexes)")

    print("\n== Manifest")
    ma, mb = manifest(args.a), manifest(args.b)
    for key in sorted(set(ma or {}) | set(mb or {})):
        va, vb = (ma or {}).get(key), (mb or {}).get(key)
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
