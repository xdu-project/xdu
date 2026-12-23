# xdu architecture

xdu splits storage auditing into two phases. A **crawl** (`xdu`) walks a directory tree once and
writes one row per regular file into a Parquet index. Every other tool **reads that index** with an
embedded DuckDB engine and never walks the tree again, except for the bulk-action tools, which touch
exactly the files a query selected. This file describes the two phases, the index between them, and
every source module. `AGENTS.md` holds the load-bearing invariants and is ground truth where the
two disagree.

```
                     crawl (once)                                 query (many times)
 directory tree ──▶ xdu ──▶ <index>/                     ──▶ xdu-find   rows, counts, top-N
                             _xdu.json      (layout)     ──▶ xdu-du     totals per directory
                                                         ──▶ xdu-report usage by type/owner/age
                                                         ──▶ xdu-query  filter, group, aggregate
                                                         ──▶ xdu-inspect root, freshness, size
                             .xdu-complete  (attests)    ──▶ xdu-view   interactive browser
                             alice/000000.parquet        ──▶ xdu-diff   two indexes compared
                             projects/000000.parquet     ──▶ xdu-rm     unlink selected files
                             projects/big/000000.parquet ──▶ xdu-cp/mv  copy/move selected files
                             __root__/000000.parquet
```

## The index

An index is a directory (or an `s3://` prefix) of Parquet files plus two small control files.

**Schema** (`lib::get_schema`): eight non-null columns, one row per regular file. Symlinks,
directories and special files are not indexed.

| Column | Type | Source |
|--------|------|--------|
| `path` | Utf8 | absolute path; a non-UTF-8 name is stored lossily and counted |
| `size` | Int64 | `st_blocks`×512 by default, `st_size` with `--apparent-size`, rounded with `-k` |
| `uid`, `gid` | Int64 | owner and group ids |
| `mode` | Int64 | permission bits (`st_mode & 0o7777`) |
| `atime`, `mtime`, `ctime` | Int64 | Unix epoch seconds |

**Partitions.** Rows are grouped by the directory they fall under. By default each top-level
subdirectory of the crawl root is a partition (`alice/`, `projects/`), and loose files directly
under the root go to the reserved partition `__root__`. With `--split` or `--split-depth`, deeper
directories become partitions too (`projects/big/`), and partition directories nest inside the
index the same way. Each file belongs to the deepest partition that contains it, so it is stored
exactly once. A partition holds sequentially numbered chunks, `000000.parquet`, `000001.parquet`,
each at most `-B` rows (default 100,000), Snappy-compressed.

Partitions are what make the index cheap to update and to query in pieces: `xdu -p NAME`
re-crawls one partition, `-u NAME` in the readers globs one partition's subtree, and `xdu-diff`
compares two indexes one partition at a time.

**Control files** at the index root. Their names, with `__root__`, are reserved
(`lib::RESERVED_INDEX_NAMES`), and a source tree whose top level uses one is refused.

- `.xdu-complete` — the completion marker. It is removed before a crawl writes anything and
  written only when the whole run succeeded, so its presence attests to a complete index. Its
  `key=value` body records the file and byte counts, tolerated errors (`--allow-errors`) and the
  index **format version**: 2 for the flat layout, 3 when any partition is nested. Every reader
  refuses an index with no marker or a version it does not understand, and warns when the marker
  records tolerated errors.
- `_xdu.json` — the manifest: crawl root, split spec, size mode, the skipped snapshot names and
  whether and how partition directories carry their sources' access (`mirror_permissions`,
  `mirror_mode`, and the admin groups as `admin_groups`, with the first also in `admin_group` for
  an older xdu).
  A later run reuses the split spec, and a `-p` run refuses a different one, so partitions never
  overlap.

**Hive detection is off.** DuckDB would read a `key=value` directory name in the glob as a column.
Every reader passes `hive_partitioning = false`, so a partition named `size=0` stays a name.

## The crawl (`xdu`)

A run has three stages: pre-flight, walk, and attestation.

**Pre-flight** (`src/bin/xdu.rs::run`). Choose the size mode and the destination (a local
directory through `LocalSink`, or an S3 prefix through `S3Sink`). Load the manifest if one
exists, settle the split spec, and resolve it into split points against the live tree
(`layout::resolve_split_points`). Build the work queue (`crawl::build_split_work_queue`): one item
per partition, refusing reserved names and validating any `-p` filter. Nothing is written until
every check has passed.

**Walk** (`src/bin/xdu.rs::crawl`). The concurrency model is one shared thread pool plus a set of
driver threads:

- One rayon pool of `-j` threads backs every directory walker
  (`jwalk::Parallelism::RayonExistingPool`). Work stealing spreads directory reads across all
  threads, so one large partition cannot leave the others idle.
- Up to `-j` driver threads (`std::thread`, joined by `thread::scope`) each take the next partition
  from a shared queue, iterate its walker, and append rows to that partition's `PartitionBuffer`.
  The first driver error fails the run.
- The walker's `process_read_dir` callback runs on the pool thread that read each directory. It
  `lstat`s every regular file there and attaches the result to the entry (jwalk's `client_state`),
  so the metadata calls, which dominate on GPFS and Lustre, run on all `-j` threads even inside one
  partition. The same callback prunes snapshot directories (`.snapshots`, `.snapshot` and any
  `--snapshot-dir`, unless `--include-snapshots`) and the split points that belong to other
  partitions (`crawl::SplitSkip`).
- A driver turns each entry into a row (`crawl::file_measurements`, `crawl::lossy_path`). A stat
  that fails is repeated and classified (`crawl::classify_io_error`): a file that vanished is
  counted, anything else is an error that fails the run unless `--allow-errors`.

Moving the stat from the driver to the pool is the change behind the large speedup on network
filesystems; `README.md` § "How the crawl works" explains it with measurements.

**Writing chunks** (`crawl::PartitionBuffer`, `crawl::IndexSink`). A buffer encodes a Parquet chunk
each time it holds `-B` rows. `LocalSink` writes `NNNNNN.parquet.partial` and renames it into place
when the partition is finalized, then prunes higher-numbered chunks left by an earlier, larger run.
`S3Sink` PUTs each chunk at its final key and finalizes with a LIST and DELETE of stale chunks.
Each chunk is atomic; a partition as a whole is not.

**Access** (`--mirror-permissions`, `LocalSink::mirroring`). Before a partition's first chunk,
`LocalSink` creates each directory of its key mode 0700 and gives it what `crawl::plan_dir_access`
computes from the source directory at the same relative path and the run's `crawl::Access` (mode,
euid, umask, admin group, the crawler's groups): read and search only, never write, setuid, setgid
or sticky. In the `acl` mode the directory keeps the crawler's owner and group, and the source's
owner and group and the admin group get named entries of a POSIX access ACL (`crawl::access_acl`,
written as `system.posix_acl_access`), never ownership, which would let an owner chmod its way to
write access. In the `chown` mode it takes the source's group, as filesystems without ACLs allow.
Root writes every directory and file as 0:0, so the index charges no source group's quota, and
ignores its umask; another crawler's umask bounds each mode. `preflight` sets the index root
first, so a filesystem without ACLs fails before the marker is cleared. Chunks, the marker and the
manifest are 0644, so the directory alone decides who reads them. The manifest records the
setting, and every later run applies it.

**Attestation.** After a full run, partitions that are no longer split points are removed
(`crawl::remove_stale_partition`) and the manifest is saved. If any error was not tolerated the run
exits non-zero with the marker absent. Otherwise it writes `.xdu-complete` last.

## The catalog crawl (`xdu-vast`, experimental)

`xdu-vast` writes the index `xdu --apparent-size` writes, but takes each entry's metadata from a
snapshot of the VAST Catalog instead of walking the tree. It is built but not shipped: it is not in
the release tarball, `install.sh`, `check.sh` or the `Dockerfile`.

It is two processes. The catalog's only client is the `vastdb` Python SDK, so a Python **reader**
(`contrib/vast/xdu_vast_reader.py`) queries it and writes Parquet scratch files. The Rust
**writer** builds the index from those with the code `xdu` uses (`PartitionBuffer`, `LocalSink`,
`DirRollup`, the manifest and the marker), so the two tools cannot drift on the index format.

```
xdu-vast (Rust)                           xdu_vast_reader.py (Python, vastdb)
1. pre-flight: canonical root, outdir
   outside it, manifest flat; mirroring
2. ── snapshots ROOT ──────────────────▶  newest bc_table_* name
3. ── scan --snapshot S --outdir T ────▶  one catalog query for all of ROOT; into T:
                                            root.parquet      ROOT's own row
                                            toplevel.parquet  depth-1 names and kinds
                                            p-<hex key>-NNNNNN.parquet  rows by partition
4. top level → build_split_work_queue,
   check_top_level, preflight; clear marker
5. -j drivers, per partition: DuckDB reads
   root.parquet and the partition's pieces
   ORDER BY string_split(path, '/') →
   vast::ingest_partition → PartitionBuffer
6. stale partitions, manifest, marker with
   source=vast-catalog and snapshot=S
```

**One query.** A catalog query costs about a full scan of the catalog however few rows it returns
(about 60 s on Roberts), so a query per partition made a two-partition tree take 150 s where one
query takes 21 s. The reader asks once for every file, directory and symlink whose `parent_path`
starts with ROOT, fanned out over the cluster's data VIPs with `limit_rows_per_sub_split` as in
vastsnapcomp. ROOT's own row is a second, small query: the SDK rejects an OR across two columns.
Symlinks serve only the top-level listing, which the work queue needs as `xdu` sees it.

**Paths.** The catalog stores the NFS export path (`/project/...`). The reader finds ROOT's mount
in `/proc/self/mountinfo`, maps the export root back to the mount point on every row, and refuses a
row outside the export. ROOT is canonical, as `xdu` stores it, so `realpath` of a symlinked working
directory does not change which mount is read.

**Bounded memory, threaded writes.** Rows wait in per-partition buffers of at most
`--buffer-rows` rows together (1M); a partition whose buffer fills a row group, or the largest
partitions once the total passes the budget, go to a pool of `--writer-threads` (4) that add each
as one row group to the partition's open file. A file closes after `--row-groups-per-file` (64), and
the least recently written closes past `--max-open` (256). Converting catalog batches to rows runs
on `--convert-threads` (4), so the main thread only receives from vastdb. A piece per flush wrote
264,523 files of about 2,900 rows for the whole of `/nfs/roberts/project`, and in a profile of an
11.6M-entry scan the main thread spent 24% in `pq.write_table`, 16% converting and 18% splitting
by partition, against 34% waiting for the catalog. pyarrow releases the GIL while it encodes, so
the pools overlap with the read. A split into partitions takes each run's rows rather than slicing
them, since a slice holds its whole parent batch: that leak took a whole-project run to its 64 GiB
limit.

**Walk order.** `DirRollup` streams: it closes a directory's row when the walk leaves it, so a
directory whose files arrive in two runs gets two rows, and a `dir_mode` noted where no file
follows is dropped. The catalog returns rows in no useful order, so DuckDB sorts each partition by
path components, which gives each subtree contiguously, depth first. `root.parquet` joins every
partition's sort, so the chain of directories from ROOT down carries modes, as the walk's `lstat`
of that chain does.

**Placement** (`vast::place`). Every row is checked against the walk's rules rather than trusted:
a directory on the chain from ROOT to the partition is kept for its mode; a row inside the partition
is kept; `__root__` takes only ROOT's direct children; a directory component named in
`SnapshotDirs` skips the row; anything else fails the run. A mode is masked to `0o7777` and a time
floors from nanoseconds to seconds (`div_euclid`, so a time before 1970 floors as `lstat`'s does).

**Stale rows.** The catalog can hold more than one row under a path. Two cases turned up on
`/nfs/roberts/project`, each stopping a whole-project run: a file with two rows of one handle
(`phandle`) and creation time, differing only in a ctime a day apart; and a conda file replaced by a
rename, whose old inode, still linked from the package cache, kept a row under the path with an
older handle and ctime. A directory holds one entry of a name, so all but one row is stale. The
reader passes each row's handle, the partition sort puts a path's rows newest ctime first, and
`ingest_partition` keeps the first, leaves out the rest and counts them in each partition's log
line and the marker's `catalog_stale_rows`. A row vastdb delivered twice after a dropped connection
is the same case. Two handles tied on the newest ctime leave nothing to choose by, so that fails
the run. `--duplicates FILE` writes every row of every repeated path as CSV, marked `kept`,
`stale` or `tie`, with its metadata in nanoseconds and its handle, whether or not the run
succeeds, so a failed run still names what stopped it.

**Measured against `xdu`.** `contrib/vast/compare_indexes.py` compares the two indexes by
partition, file row (all eight columns), directory summary merged by path, manifest and marker. On
`repos/` and on a tree of edge cases (hard links, a symlink, a newline, a space and `é` in names,
modes 750 and 700, empty files and directories) the indexes are identical but for the marker's
two extra keys. On `/nfs/roberts/project/support`, 8 cores, run as a user: `xdu-vast` 64 s and
7.3 GB peak, `xdu` 303 s and 24.5 GB; the rows the user could read matched outside the directories
written to after the snapshot.

**Limits.** Each is measured, not assumed:

- Apparent size only. The catalog's `used` is not `st_blocks`×512.
- No setuid, setgid or sticky bit. `nfs_mode_bits` holds the permission bits, so a 4755 file reads
  755 and a 2770 directory 770, in its row and in `dir_mode`; 223,015 directories of
  `/nfs/roberts/project/support` are setgid. `compare_indexes.py` lists these apart.
- Group bits of an entry with a POSIX ACL. `lstat` reports the ACL's mask there, and the catalog
  holds neither the mask nor the `group::` entry: a file with `group::--x` and `mask::rwx` stats
  670 and reads 660. Against the nightly index of the whole project, 360,694 file modes and 37,097
  directory modes differed beyond the special bits; this and the 7 minutes between the two
  snapshots account for them, in a proportion not measured.
- The index shows the tree at the snapshot: VAST takes one every 90 minutes and it reaches the
  catalog 5 to 10 minutes later.
- Flat, local output only. Nested split points, `--partition` and `s3://` are refused.
- The catalog lists every entry, whatever the runner can read. Run as a user on that fileset, it
  indexed 566,075 files in directories `xdu` could not open, so its output needs the protection a
  root-run index gets: `--mirror-permissions`, resolved by the same `crawl::mirror_access` as
  `xdu`'s and applied by the same `LocalSink`, which takes each partition's access from an `lstat`
  of the live source directory, not from the snapshot. Run as a user, the umask narrows every
  mode it sets: a run under umask 077 wrote 0600 chunks that the granted groups could not read.

## Reading the index

Every reader opens DuckDB through `engine::open_connection`, which turns extension autoinstall and
autoload off, so no query ever reaches the network. The DuckDB engine is compiled into each binary
(`duckdb` crate, `bundled`), so there is no external dependency. The one optional extension,
`httpfs` for `s3://` indexes, ships beside the binaries and loads by absolute path.

The query path is shared:

1. `lib::open_index` classifies the argument as a local path or an `s3://` locator and opens the
   connection (for S3, `engine::open_s3_connection` with credentials from `s3::S3Settings`).
2. The marker gates run: `lib::index_version_error` refuses, `lib::index_completion_warning` warns
   (`read_completion_marker_s3` and the `marker_*` pair for S3).
   On a local index `lib::note_unreadable` then lists the partitions with
   `layout::readable_partitions`. DuckDB's glob skips a directory it cannot open without a word,
   so the rows are already the readable ones; this prints the count of directories left out, and
   refuses a `-u` naming one. `xdu-diff` and `--compare` hide a directory unreadable in either
   index from both sides (`DiffSide::hidden`), or its files would read as added or removed.
3. `lib::parquet_source` builds the `FROM` clause: `read_parquet('<index>/**/*.parquet',
   hive_partitioning = false)`, or `<index>/<partition>/**/*.parquet` for `-u`. For S3 the glob is a
   bound parameter.
4. `lib::QueryFilters` turns the filter flags (pattern, size, age, owner, group, mode, times) into
   a `WHERE` clause, and `lib::SortMode` into `ORDER BY`.

User values reach SQL only through `sql_quote` or bound parameters (`AGENTS.md`, invariant 5).

### The tools

| Tool | What it does with the index | Index |
|------|-----------------------------|-------|
| `xdu-find` | Prints matching rows in a chosen format, or `--count`, or `--top N` partitions | local, S3 |
| `xdu-du` | Sums `size` per top-level directory or per given path prefix | local, S3 |
| `xdu-view` | Terminal browser over partitions and directories, aggregated in SQL per listing; `--compare OLD` shows changes | local, S3 (`--compare` local) |
| `xdu-diff` | Compares two indexes of one tree, per partition, by path relative to each crawl root | local |
| `xdu-report` | Usage by extension, by user/group, by age bucket, and the highest directories whose every file is older than a cutoff | local, S3 (`cold` local) |
| `xdu-query` | Filters on every column, groups by keys and aggregates, from a fixed expression grammar; lists files when nothing is grouped | local, S3 (`dir(N)` local) |
| `xdu-inspect` | Describes an index without reading its rows: root, completion status, marker counts beside the footers' row counts, crawl settings, per-partition write times and size on disk; `--scan` adds a pass over the rows. Exits 1 for an index the readers refuse or warn on. |
| `xdu-rm` | Selects files, confirms, then unlinks them on a rayon pool; `--safe` re-stats first | local |
| `xdu-cp` | Selects files and copies each to `--into`/(path relative to `--root`), never replacing | local |
| `xdu-mv` | As `xdu-cp`, but moves; across filesystems copies, verifies, then unlinks the source | local |

**Comparison** (`xdu-diff`, `xdu-view --compare`). `diff::discover_index_root` finds each index's
crawl root (from the manifest, else from the paths), so files match by relative path even when the
roots differ, as for two snapshot mounts. `diff::diff_units` decides the unit of comparison: one
partition when both indexes share a layout, one whole top-level subtree when they were split
differently. `diff::diff_partition_sql` does a full outer join per unit and labels each file
`added`, `removed`, `modified` (size or mtime), `meta` (only ctime, owner, group or mode),
`accessed` (only atime) or `unchanged`. Neither tool checks that the two indexes used the same size
mode, so a pair must be crawled with the same one.

**Bulk actions** (`xdu-rm`, `xdu-cp`, `xdu-mv`). All three refuse an `s3://` index, require a
`y/N` confirmation unless `--force`, support `--dry-run`, and order by path whenever `--limit` is
given, so a dry run and the real run select the same rows. `xdu-cp` and `xdu-mv` share a
select-then-act engine: `select::select` runs one bound, path-ordered statement, and
`relocate` checks the whole mapped set before the first write, then acts in path order through the
primitives in `atomic_fs`, which publish a file only by a rename that refuses to replace.
`--safe` re-checks every filter against live metadata (`select::holds_live`) before acting.

## Modules

The crate is one library (`src/lib.rs` and its modules) and nine thin binaries. Logic that can be
tested without a terminal or a filesystem walk lives in the library.

### Library

| Module | Purpose |
|--------|---------|
| `lib.rs` | Shared core. The index schema (`get_schema`), layout constants (`ROOT_PARTITION`, `COMPLETION_MARKER`, `RESERVED_INDEX_NAMES`, format versions), index globs and `parquet_source`, `open_index`, the completion-marker reads and gates for local and S3 indexes, `SizeMode`, `SortMode`, `QueryFilters` (filters to SQL), size and mode parsing, user and group name resolution, output formatting, and the log-record format. |
| `cli.rs` | The single clap definition of every binary's arguments (`XduArgs`, `XduFindArgs`, `XduViewArgs`, `XduRmArgs`, `XduDuArgs`, `XduDiffArgs`, and `SelectArgs` shared by `XduCpArgs`/`XduMvArgs`). Completions and man pages describe exactly this. |
| `crawl.rs` | The crawler's testable parts: work-queue construction and reserved-name refusal, `SplitSkip` (which directories a walker prunes), per-file measurement and lossy path conversion, error classification, `PartitionBuffer`, the `IndexSink` trait with `LocalSink`, chunk naming and stale-chunk pruning, `remove_stale_partition`, and the completion marker's clear and write. Also the run sequencing `xdu` and `xdu-vast` share: `prepare_local_outdir`, `join_drivers`, `remove_stale_partitions`, `run_marker` and `CrawlStats::summary_suffix`. |
| `layout.rs` | Nested partitions: `SplitSpec`, the `_xdu.json` `Manifest`, `resolve_split_points` (spec plus live tree to split points), `list_partitions` (partition keys present in an index), and the SQL that maps a chunk's file name back to its partition or top-level key. Also `SNAPSHOT_DIR`. |
| `engine.rs` | The only place a DuckDB connection is opened. Turns autoinstall and autoload off, locates the shipped extension directory (`XDU_EXTENSION_DIR`, else `<exe>/../../lib/xdu/extensions`), loads extensions by path, caps DuckDB's memory at `XDU_MEMORY_LIMIT` or 80% of the least cgroup limit up the hierarchy, spills under `XDU_TEMP_DIR`, else `$TMPDIR`, else `/tmp`, and opens the S3 reader connection with a bound `CREATE SECRET` and pinned TLS verification. `clippy.toml` forbids opening a connection anywhere else. |
| `s3.rs` | S3 support: `IndexLocator` (local path or `s3://`, classified on raw bytes), `S3Settings` (the one resolver for credentials, region, endpoint and CA bundle, used by both writer and readers), and `S3Sink`, the crawler's S3 destination. |
| `view_query.rs` | Every query `xdu-view` runs: partition list, files under `__root__`, directory listings for list and tree modes, and `Compare`, the per-partition comparison relations behind `--compare`. Each statement is built by a pure function so tests can check its text. |
| `report.rs` | `xdu-report`'s statements: usage by extension (with compound and hash-like suffix rules), by owner, by age bucket, and cold directories (files folded per directory and owner, rolled up to ancestors, a cold directory listed only under a warm parent); `Table` renders any of them as text, CSV or JSON. |
| `query.rs` | `xdu-query`: the expression grammar (columns, derived keys, aggregates), the filter-value parser (comparisons, ranges, lists, `not:`, time words, UTC dates), the `Plan` that validates a query before the index is opened, the one generated statement (a `GROUPING SETS` total row and a windowed share when asked), and a streaming writer. No argument text reaches the SQL as written. |
| `inspect.rs` | `xdu-inspect`: chunk listing with footer row counts (`read_blob` and `parquet_file_metadata`, glob bound), per-partition sums, the marker's status in the readers' terms, the optional row scan, and the text and JSON renderings. |
| `diff.rs` | Index comparison shared by `xdu-diff` and `xdu-view --compare`: crawl-root discovery, the choice of comparison units, and the per-unit join SQL with its status labels. |
| `select.rs` | Selection for `xdu-cp`/`xdu-mv`: S3 refusal, marker gates, glob and partition-name checks, the one bound path-ordered statement, and `holds_live`, the `--safe` re-check. |
| `relocate.rs` | Action for `xdu-cp`/`xdu-mv`: the `--root`/`--into` mapping, whole-set refusals before any write, the confirmation prompt, the ordered executor on a local pool, per-file outcomes and the summary. Entry points `run_cp` and `run_mv`. |
| `vast.rs` | `xdu-vast`'s testable parts: the scratch-file names shared with the reader, the partition sort statement, `place` (the walk's placement rules applied to catalog rows), `ingest_partition` (sorted rows into a `PartitionBuffer`), the top-level listing, and the marker's `source` and `snapshot` lines. |
| `atomic_fs.rs` | Filesystem primitives that never replace or truncate a file: component-by-component `O_NOFOLLOW` walks, `rename_noreplace` (`renameat2`, else a checked `linkat`), `copy_atomic` (temp file, flush, no-replace publish), same-filesystem and cross-filesystem moves, directory flushing, and a fault-injection seam for tests. |

### Binaries

| Binary | Source | Notes |
|--------|--------|-------|
| `xdu` | `src/bin/xdu.rs` | Argument handling, pre-flight, the pool and driver threads, progress output, and run sequencing around `crawl`. |
| `xdu-vast` | `src/bin/xdu-vast.rs` | Experimental, not shipped. Runs the reader, then the drivers over its scratch files, and owns the scratch directory's removal. |
| `xdu-find` | `src/bin/xdu-find.rs` | Filters to SQL, output formats, `--count` and `--top`. |
| `xdu-du` | `src/bin/xdu-du.rs` | Totals per top-level directory or path prefix. |
| `xdu-view` | `src/bin/xdu-view.rs` | ratatui/crossterm TUI: list and tree modes, interactive filters, file preview, compare mode. Restores the terminal on every exit path, including panic. Queries live in `view_query.rs`. |
| `xdu-diff` | `src/bin/xdu-diff.rs` | Runs `diff.rs` over every unit and prints the per-partition summary or per-file rows; exits 0, 1 or 2 like `diff`. |
| `xdu-report` | `src/bin/xdu-report.rs` | Opens the index, builds the scope and filters, and prints one `report.rs` table. |
| `xdu-query` | `src/bin/xdu-query.rs` | Parses the plan (usage errors exit 2 before the index opens), opens the index, finds the crawl root for `dir(N)`, and streams the rows. |
| `xdu-inspect` | `src/bin/xdu-inspect.rs` | Reads the marker and manifest itself rather than through `open_index`, whose gates refuse the indexes it reports on; lists unreadable partitions; maps the status to the exit code. |
| `xdu-rm` | `src/bin/xdu-rm.rs` | Selection, confirmation, parallel unlink, `--safe` re-stat. |
| `xdu-cp`, `xdu-mv` | `src/bin/xdu-cp.rs`, `xdu-mv.rs` | Parse arguments and call `relocate::run_cp` / `run_mv`. |
| `gen-completions` | `src/bin/gen-completions.rs` | Build helper: writes bash and zsh completions from `cli.rs`. Not installed. |

`examples/extension-probe.rs` is a release-time helper, never installed. It prints the engine
version and pinned extension set, and checks that the shipped extensions load.

## Supporting files

| Path | Purpose |
|------|---------|
| `doc/*.scd` | Man page sources (scdoc), one per tool. Rendered into `share/` at build time. |
| `tests/` | Integration tests that drive the real binaries against temporary trees; see `TESTSUITE.md`. |
| `contrib/vast/` | `xdu-vast`'s catalog reader, its tests, and `compare_indexes.py`; see its `README.md`. |
| `bench/` | Crawl benchmark: synthetic tree generator, runner, scenarios and baseline. |
| `packaging/`, `install.sh`, `Dockerfile`, `build.sh` | Release tarballs, installer, container image, RPM spec, extension checks. |
| `clippy.toml`, `rust-toolchain.toml`, `.cargo/config.toml` | Lint rules (no DuckDB connection outside `engine.rs`), pinned toolchain, static libstdc++ linking. |
| `.agents/`, `spec/`, `issues/`, `ROADMAP.md` | Upstream's spec-driven development process and its records. |
| `RUNS/` (untracked) | This clone's build and test scripts, commit-tagged binaries and Slurm job scripts. |
