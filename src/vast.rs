//! `xdu-vast`: an index built from a VAST Catalog snapshot instead of a walk.
//!
//! VAST keeps every entry's metadata in its catalog, reachable only through the Python
//! `vastdb` SDK. The reader in `contrib/vast/xdu_vast_reader.py` queries one snapshot and
//! writes each partition's files and directories to a Parquet file; this module turns that
//! file into the calls a walk makes, `PartitionBuffer::add` and `add_dir`. The chunks,
//! summaries, manifest and marker therefore come from the code `xdu` uses, and only the
//! source of the metadata differs.
//!
//! The catalog returns rows in no useful order, and `summary::DirRollup` needs each subtree
//! contiguous: a directory reopened after it closed gets a second row, and a mode noted on a
//! row that ends with no files is dropped with it. So every partition is sorted by path
//! components before it is fed, by DuckDB, which spills to disk past its memory limit.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use duckdb::Connection;

use crate::crawl::{PartitionBuffer, TopEntry};
use crate::layout::{SnapshotDirs, SplitPoint};

/// The catalog snapshots `xdu-vast` reads. VAST makes one every 90 minutes on Roberts and keeps
/// about three days of them; the other kind, `beckie_internal_snap-*`, is undocumented.
pub const SNAPSHOT_PREFIX: &str = "bc_table_";

/// The marker key naming where the index's metadata came from.
pub const MARKER_SOURCE: &str = "source";

/// The marker key naming the catalog snapshot an `xdu-vast` index was built from.
pub const MARKER_SNAPSHOT: &str = "snapshot";

/// The marker key counting the stale catalog rows the run left out (see `ingest_partition`).
pub const MARKER_STALE_ROWS: &str = "catalog_stale_rows";

/// A partition's rows in walk order, from the files `partition_files` names, bound one
/// parameter each. Comparing the component lists keeps each subtree contiguous and puts a
/// directory before its contents; byte order on whole paths would not, since `a-b` falls
/// between `a` and `a/x`. Rows of one path come newest ctime first, so the row
/// `ingest_partition` keeps of a stale pair is the current one.
pub fn partition_rows_sql(files: usize) -> String {
    format!(
        "SELECT kind, path, size, uid, gid, mode, atime_ns, mtime_ns, ctime_ns, handle_id, \
         clone_id FROM read_parquet([{}], hive_partitioning = false) \
         ORDER BY string_split(path, '/'), ctime_ns DESC",
        vec!["?"; files].join(", ")
    )
}

/// The reader's file holding the crawl root's own row, which heads every partition's chain.
pub const ROOT_ROW_FILE: &str = "root.parquet";

/// The reader's file listing the entries directly under the crawl root.
pub const TOP_LEVEL_FILE: &str = "toplevel.parquet";

/// The file name stem of a partition's pieces, as the reader writes them: hex, so any
/// directory name is a safe file name.
pub fn partition_stem(key: &str) -> String {
    let hex: String = key.bytes().map(|b| format!("{b:02x}")).collect();
    format!("p-{hex}")
}

/// The reader's files for one partition: the root row, then each piece, in name order. A
/// partition with no pieces still has the root row, as a walk of an empty directory still
/// reports the directories above it.
pub fn partition_files(scan_dir: &Path, key: &str) -> Result<Vec<PathBuf>> {
    let prefix = format!("{}-", partition_stem(key));
    let mut pieces = Vec::new();
    for entry in std::fs::read_dir(scan_dir)
        .with_context(|| format!("Failed to list {}", scan_dir.display()))?
    {
        let name = entry?.file_name();
        if let Some(n) = name.to_str()
            && n.starts_with(&prefix)
            && n.ends_with(".parquet")
        {
            pieces.push(scan_dir.join(n));
        }
    }
    pieces.sort();
    let mut files = vec![scan_dir.join(ROOT_ROW_FILE)];
    files.extend(pieces);
    Ok(files)
}

/// The entries directly under the crawl root, from the reader's `toplevel` file.
pub const TOP_LEVEL_SQL: &str =
    "SELECT name, kind FROM read_parquet(?, hive_partitioning = false) ORDER BY name";

const NS_PER_SEC: i64 = 1_000_000_000;

/// Unix seconds from catalog nanoseconds, floored as `st_atime` is: the kernel's `tv_sec`
/// carries a non-negative `tv_nsec`, so a time before 1970 rounds down, not toward zero.
pub fn ns_to_secs(ns: i64) -> i64 {
    ns.div_euclid(NS_PER_SEC)
}

/// The marker lines an `xdu-vast` run adds. Readers take the keys they know and pass over the
/// rest, so an older reader reads the index as it reads one from `xdu`.
pub fn marker_source_lines(snapshot: &str, stale_rows: u64) -> String {
    format!(
        "{MARKER_SOURCE}=vast-catalog\n{MARKER_SNAPSHOT}={snapshot}\n\
         {MARKER_STALE_ROWS}={stale_rows}\n"
    )
}

/// Refuse a snapshot name that is not a catalog snapshot `xdu-vast` reads, or that could not
/// be one marker value.
pub fn check_snapshot_name(name: &str) -> Result<()> {
    if !name.starts_with(SNAPSHOT_PREFIX) || name.contains(['\n', '\r', '/']) {
        bail!("'{name}' is not a {SNAPSHOT_PREFIX}* catalog snapshot");
    }
    Ok(())
}

/// What one partition's rows added.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ingested {
    pub files: u64,
    pub bytes: u64,
    pub dirs: u64,
    /// Rows inside a snapshot directory, which a walk would not have entered.
    pub snapshot_rows: u64,
    /// Older rows of a file the catalog also holds a newer row for, left out.
    pub stale_rows: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

impl Kind {
    fn parse(kind: &str) -> Result<Kind> {
        match kind {
            "file" => Ok(Kind::File),
            "dir" => Ok(Kind::Dir),
            other => bail!("the reader wrote an entry of kind '{other}'; expected file or dir"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Kind::File => "file",
            Kind::Dir => "dir",
        }
    }
}

/// Where a partition sits, for `place`: the crawl root, the partition's directory, whether it
/// takes only the root's direct children (`__root__`), and the directories skipped as snapshots.
#[derive(Clone, Copy)]
pub struct Partition<'a> {
    pub root: &'a str,
    pub dir: &'a str,
    pub depth1: bool,
    pub snapshots: &'a SnapshotDirs,
}

/// One catalog row of a path the catalog returned more than once, for `--duplicates`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Duplicate {
    pub path: String,
    pub kind: &'static str,
    /// `kept` for the row indexed, `stale` for a row left out, `tie` for a row whose ctime
    /// equals the kept row's under another handle, which fails the run.
    pub status: &'static str,
    /// size, uid, gid, mode, atime, mtime and ctime as the reader wrote them, times in ns.
    pub meta: [Option<i64>; 7],
    pub handle: Option<(i64, i64)>,
}

/// A row's columns after its path, read once for both the duplicate check and the index.
struct Seen {
    kind: Kind,
    meta: [Option<i64>; 7],
    handle: Option<(i64, i64)>,
}

impl Seen {
    fn ctime(&self) -> Option<i64> {
        self.meta[6]
    }

    fn listed(&self, path: &str, status: &'static str) -> Duplicate {
        Duplicate {
            path: path.to_string(),
            kind: self.kind.as_str(),
            status,
            meta: self.meta,
            handle: self.handle,
        }
    }
}

/// The header of the `--duplicates` file.
pub const DUPLICATES_HEADER: &str =
    "path,kind,status,size,uid,gid,mode,atime_ns,mtime_ns,ctime_ns,handle_id,clone_id";

/// A CSV field: quoted when it holds a comma, a quote or a line break, with quotes doubled,
/// so a path with any of them reads back whole.
fn csv_field(value: &str) -> std::borrow::Cow<'_, str> {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\"")).into()
    } else {
        value.into()
    }
}

/// The `--duplicates` file: a header and one line for each row, sorted by path with each
/// path's rows in the order they were read (kept first), mode in octal, an empty field for a
/// NULL. Written through a temporary name and renamed, so a reader never sees half of it.
///
/// The file is mode 0600 whatever the umask: it names files in every project the catalog
/// covers, and a scheduled run under umask 022 published it world-readable beside the index.
/// The mode is set on the open file, since a temporary left by an earlier run keeps its own.
pub fn write_duplicates(path: &Path, rows: &mut [Duplicate]) -> Result<()> {
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    let mut out = String::with_capacity(64 * (rows.len() + 1));
    out.push_str(DUPLICATES_HEADER);
    out.push('\n');
    let opt = |v: Option<i64>| v.map(|n| n.to_string()).unwrap_or_default();
    for d in rows.iter() {
        let [size, uid, gid, mode, atime, mtime, ctime] = d.meta;
        let (handle, clone) = match d.handle {
            Some((h, c)) => (h.to_string(), c.to_string()),
            None => (String::new(), String::new()),
        };
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{},{}\n",
            csv_field(&d.path),
            d.kind,
            d.status,
            opt(size),
            opt(uid),
            opt(gid),
            mode.map(|m| format!("{m:o}")).unwrap_or_default(),
            opt(atime),
            opt(mtime),
            opt(ctime),
            handle,
            clone,
        ));
    }
    let partial = path.with_extension("partial");
    let written = (|| {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&partial)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(out.as_bytes())
    })();
    written.with_context(|| format!("Failed to write {}", partial.display()))?;
    std::fs::rename(&partial, path).with_context(|| {
        format!(
            "Failed to rename {} to {}",
            partial.display(),
            path.display()
        )
    })?;
    Ok(())
}

/// Whether a row belongs to the partition being fed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Keep,
    /// Below a snapshot directory, which the walk skips.
    Snapshot,
}

/// Whether `path` is `dir` or lies below it, by component.
fn at_or_below(path: &str, dir: &str) -> bool {
    match path.strip_prefix(dir) {
        Some(rest) => rest.is_empty() || dir.ends_with('/') || rest.starts_with('/'),
        None => false,
    }
}

/// Place one reader row in the partition whose directory is `part_dir`.
///
/// A walk of `part_dir` reports the directory itself and everything below it, and the driver
/// states the directories from the crawl root down to it; the reader sends the same rows.
/// Anything else means the reader and this run disagree about the layout, which is an error
/// rather than a row to drop: a dropped row is a file missing from the index at exit 0.
/// `depth1` is the `__root__` walk, which holds only the root's direct entries.
pub fn place(
    path: &str,
    kind: Kind,
    root: &str,
    part_dir: &str,
    depth1: bool,
    snapshots: &SnapshotDirs,
) -> Result<Placement> {
    if !path.starts_with('/') || path.split('/').any(|c| c == "." || c == "..") {
        bail!("the reader wrote a path that is not canonical: {path}");
    }
    if !at_or_below(path, part_dir) {
        // Only the chain of directories from the crawl root down to the partition.
        if kind == Kind::Dir && at_or_below(path, root) && at_or_below(part_dir, path) {
            return Ok(Placement::Keep);
        }
        bail!("the reader wrote {path}, which is not in the partition at {part_dir}");
    }
    let rest = path[part_dir.len()..].trim_start_matches('/');
    if rest.is_empty() {
        return Ok(Placement::Keep);
    }
    let parts: Vec<&str> = rest.split('/').collect();
    if depth1 && parts.len() > 1 {
        bail!("the reader wrote {path}, below the direct entries of {part_dir}");
    }
    // The walk never enters a snapshot directory below its root, so neither the directory nor
    // anything in it is indexed; a regular file with a snapshot's name is.
    let dirs = match kind {
        Kind::Dir => &parts[..],
        Kind::File => &parts[..parts.len() - 1],
    };
    if dirs.iter().any(|c| snapshots.skips(OsStr::new(c))) {
        return Ok(Placement::Snapshot);
    }
    Ok(Placement::Keep)
}

/// Feed one partition's rows, from the reader's `files`, into `buffer` in walk order.
pub fn ingest_partition(
    conn: &Connection,
    files: &[PathBuf],
    buffer: &mut PartitionBuffer,
    part: &Partition,
    duplicates: &mut Vec<Duplicate>,
) -> Result<Ingested> {
    let Partition {
        root,
        dir: part_dir,
        depth1,
        snapshots,
    } = *part;
    let paths = files
        .iter()
        .map(|f| {
            f.to_str()
                .with_context(|| format!("{} is not valid UTF-8", f.display()))
        })
        .collect::<Result<Vec<&str>>>()?;
    let mut got = Ingested::default();
    if paths.is_empty() {
        return Ok(got);
    }
    let mut stmt = conn.prepare(&partition_rows_sql(paths.len()))?;
    let mut rows = stmt.query(duckdb::params_from_iter(&paths))?;
    // The sort puts the rows of one path together, newest ctime first, so each row is checked
    // against the one before. A directory cannot hold two entries of one name, so a second row
    // for a path is the catalog's stale copy, and the first row, the newest, is the current
    // file. Both kinds were found on /nfs/roberts/project: one file with two rows of one
    // handle, a ctime a day apart; and a conda file replaced by a rename, whose old inode
    // (still linked from the package cache) kept a row under the path with an older ctime. A
    // row vastdb delivered twice after a dropped connection is the first kind with equal
    // ctimes. Later rows are left out and counted. Two handles that tie on the newest ctime
    // leave nothing to choose by, so that fails the run.
    // Every row of a duplicated path goes to `duplicates`, the kept one included.
    let mut previous: Option<(String, Seen)> = None;
    let mut previous_listed = false;
    while let Some(row) = rows.next()? {
        let path: String = row.get(1)?;
        let seen = Seen {
            kind: Kind::parse(&row.get::<_, String>(0)?)?,
            meta: [
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ],
            handle: row
                .get::<_, Option<i64>>(9)?
                .zip(row.get::<_, Option<i64>>(10)?),
        };
        if let Some((ref kept_path, ref kept)) = previous
            && *kept_path == path
        {
            let older = matches!((seen.ctime(), kept.ctime()), (Some(c), Some(k)) if c < k);
            let same_file = seen.handle.is_some() && seen.handle == kept.handle;
            let status = if older || same_file { "stale" } else { "tie" };
            if !previous_listed {
                let kept_status = if status == "tie" { "tie" } else { "kept" };
                duplicates.push(kept.listed(&path, kept_status));
                previous_listed = true;
            }
            duplicates.push(seen.listed(&path, status));
            if status == "stale" {
                got.stale_rows += 1;
                continue;
            }
            bail!("the catalog returned {path} for two different files with the same ctime");
        }
        let kind = seen.kind;
        // A NULL in any column fails the run: an entry whose metadata the catalog lacks is
        // one the index cannot describe.
        let values = seen.meta;
        previous = Some((path.clone(), seen));
        previous_listed = false;
        if place(&path, kind, root, part_dir, depth1, snapshots)? == Placement::Snapshot {
            got.snapshot_rows += 1;
            continue;
        }
        let [size, uid, gid, mode, atime, mtime, ctime] = match values {
            [
                Some(a),
                Some(b),
                Some(c),
                Some(d),
                Some(e),
                Some(f),
                Some(g),
            ] => [a, b, c, d, e, f, g],
            _ => bail!("incomplete catalog metadata for {path}"),
        };
        // The catalog's nfs_mode_bits holds the permission bits only: a 4755 file
        // reads as 755, measured against lstat. The mask keeps the column to what
        // xdu stores should a later catalog carry the rest.
        let mode = mode & 0o7777;
        match kind {
            Kind::Dir => {
                buffer.add_dir(&path, mode)?;
                got.dirs += 1;
            }
            Kind::File => {
                buffer.add(
                    &path,
                    size,
                    uid,
                    gid,
                    mode,
                    ns_to_secs(atime),
                    ns_to_secs(mtime),
                    ns_to_secs(ctime),
                )?;
                got.files += 1;
                got.bytes += size as u64;
            }
        }
    }
    Ok(got)
}

/// The entries directly under `top_dir`, from the reader's `toplevel` file, as the crawl's own
/// listing would give them: snapshot directories left out.
pub fn read_top_level(
    conn: &Connection,
    top_file: &Path,
    top_dir: &Path,
    snapshots: &SnapshotDirs,
) -> Result<Vec<TopEntry>> {
    let file = top_file
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", top_file.display()))?;
    let mut stmt = conn.prepare(TOP_LEVEL_SQL)?;
    let mut rows = stmt.query([file])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let kind: String = row.get(1)?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            bail!("the reader listed a top-level entry named '{name}'");
        }
        let is_dir = kind == "dir";
        if is_dir && snapshots.skips(OsStr::new(&name)) {
            continue;
        }
        entries.push(TopEntry {
            path: top_dir.join(&name),
            is_dir,
            is_file: kind == "file",
            is_symlink: kind == "symlink",
            name,
        });
    }
    Ok(entries)
}

/// The split points of a flat index: every top-level directory, sorted, as
/// `layout::resolve_split_points` gives them for the default spec.
pub fn flat_split_points(entries: &[TopEntry]) -> Vec<SplitPoint> {
    let mut points: Vec<SplitPoint> = entries
        .iter()
        .filter(|e| e.is_dir)
        .map(|e| SplitPoint {
            key: e.name.clone(),
            path: e.path.clone(),
        })
        .collect();
    points.sort_by(|a, b| a.key.cmp(&b.key));
    points
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crawl::{IndexSink, LocalSink};
    use crate::get_schema;
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;
    use std::sync::Arc;

    const ROOT: &str = "/nfs/p/lab";

    fn snaps() -> SnapshotDirs {
        SnapshotDirs::new(false, &[])
    }

    #[test]
    fn stems_are_hex_of_the_partition_key() {
        assert_eq!(partition_stem("a"), "p-61");
        assert_eq!(partition_stem("a-b"), "p-612d62");
        assert_eq!(partition_stem("é"), "p-c3a9");
        assert_eq!(partition_rows_sql(2).matches('?').count(), 2);
    }

    #[test]
    fn nanoseconds_floor_to_seconds() {
        assert_eq!(ns_to_secs(1_797_535_745_357_891_441), 1_797_535_745);
        assert_eq!(ns_to_secs(0), 0);
        assert_eq!(ns_to_secs(-1), -1);
        assert_eq!(ns_to_secs(-NS_PER_SEC), -1);
    }

    #[test]
    fn snapshot_names_are_checked() {
        assert!(check_snapshot_name("bc_table_2026-12-21_20_37_43").is_ok());
        assert!(check_snapshot_name("beckie_internal_snap-1").is_err());
        assert!(check_snapshot_name("bc_table_x\nfiles=0").is_err());
    }

    #[test]
    fn placement_follows_the_walk() {
        let s = snaps();
        let a = "/nfs/p/lab/a";
        let keep = |p, k| place(p, k, ROOT, a, false, &s).unwrap();
        assert_eq!(keep("/nfs/p/lab", Kind::Dir), Placement::Keep);
        assert_eq!(keep("/nfs/p/lab/a", Kind::Dir), Placement::Keep);
        assert_eq!(keep("/nfs/p/lab/a/x/f", Kind::File), Placement::Keep);
        assert_eq!(
            keep("/nfs/p/lab/a/.snapshot", Kind::Dir),
            Placement::Snapshot
        );
        assert_eq!(
            keep("/nfs/p/lab/a/.snapshot/f", Kind::File),
            Placement::Snapshot
        );
        assert_eq!(
            keep("/nfs/p/lab/a/x/.snapshot", Kind::File),
            Placement::Keep
        );
        // A sibling partition, a name sharing the prefix, a file on the chain, and above root.
        for (p, k) in [
            ("/nfs/p/lab/b/f", Kind::File),
            ("/nfs/p/lab/ab/f", Kind::File),
            ("/nfs/p/lab/f", Kind::File),
            ("/nfs/p", Kind::Dir),
            ("/nfs/p/lab/a/../b", Kind::Dir),
        ] {
            assert!(place(p, k, ROOT, a, false, &s).is_err(), "{p}");
        }
        assert!(place("/nfs/p/lab/f", Kind::File, ROOT, ROOT, true, &s).is_ok());
        assert!(place("/nfs/p/lab/a/f", Kind::File, ROOT, ROOT, true, &s).is_err());
    }

    /// Write reader rows, in the given order, as the reader's Parquet file.
    /// A file of the reader's rows. Each path is its own file: its handle is the path's
    /// position in a list of every path the tests use, and all rows share one ctime.
    fn rows_file(dir: &Path, name: &str, rows: &[(&str, &str, i64)]) -> PathBuf {
        let full: Vec<_> = rows
            .iter()
            .map(|&(k, p, n)| (k, p, n, handle_of(p), T))
            .collect();
        rows_file_full(dir, name, &full)
    }

    const T: i64 = 1_797_535_745_357_891_441;

    fn handle_of(path: &str) -> i64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        path.hash(&mut h);
        h.finish() as i64
    }

    /// `rows_file` with each row's handle and ctime given: (kind, path, size, handle, ctime).
    fn rows_file_full(dir: &Path, name: &str, rows: &[(&str, &str, i64, i64, i64)]) -> PathBuf {
        let int = |n: &str| Field::new(n, DataType::Int64, true);
        let schema = Arc::new(Schema::new(vec![
            Field::new("kind", DataType::Utf8, true),
            Field::new("path", DataType::Utf8, true),
            int("size"),
            int("uid"),
            int("gid"),
            int("mode"),
            int("atime_ns"),
            int("mtime_ns"),
            int("ctime_ns"),
            int("handle_id"),
            int("clone_id"),
        ]));
        let n = rows.len();
        let ints = |v: i64| Arc::new(Int64Array::from(vec![v; n]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.0))),
                Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.1))),
                Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.2))),
                ints(10017),
                ints(1010017),
                Arc::new(Int64Array::from_iter_values(
                    rows.iter()
                        .map(|r| if r.0 == "dir" { 0o750 } else { 0o4644 }),
                )),
                ints(T),
                ints(T),
                Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.4))),
                Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.3))),
                ints(0),
            ],
        )
        .unwrap();
        let path = dir.join(name);
        let mut w =
            ArrowWriter::try_new(std::fs::File::create(&path).unwrap(), schema, None).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        path
    }

    /// Ingest the pieces of partition `a` under `scan`, into an index under `tmp`.
    fn ingest_a(tmp: &Path, scan: &Path) -> (Result<Ingested>, PartitionBuffer, Vec<Duplicate>) {
        let out = tmp.join("index");
        std::fs::create_dir_all(&out).unwrap();
        let files = partition_files(scan, "a").unwrap();
        let sink: Arc<dyn IndexSink> = Arc::new(LocalSink::new(out));
        let mut buffer = PartitionBuffer::new("a".into(), sink, 1000, get_schema(), ROOT);
        let conn = crate::engine::open_connection().unwrap();
        let mut dups = Vec::new();
        let got = ingest_partition(
            &conn,
            &files,
            &mut buffer,
            &Partition {
                root: ROOT,
                dir: "/nfs/p/lab/a",
                depth1: false,
                snapshots: &snaps(),
            },
            &mut dups,
        );
        (got, buffer, dups)
    }

    /// The catalog's stale row: one handle under one path, two ctimes. The newest is kept,
    /// wherever the rows sit in the pieces, and the other is counted, not indexed.
    #[test]
    fn a_stale_row_of_one_file_is_left_out_and_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let scan = tmp.path().join("scan");
        std::fs::create_dir(&scan).unwrap();
        rows_file(&scan, ROOT_ROW_FILE, &[("dir", "/nfs/p/lab", 0)]);
        let a = partition_stem("a");
        let f1 = handle_of("/nfs/p/lab/a/f1");
        rows_file_full(
            &scan,
            &format!("{a}-000000.parquet"),
            &[
                ("dir", "/nfs/p/lab/a", 0, handle_of("/nfs/p/lab/a"), T),
                ("file", "/nfs/p/lab/a/f1", 10, f1, T + 86_400_000_000_000),
            ],
        );
        rows_file_full(
            &scan,
            &format!("{a}-000001.parquet"),
            &[
                (
                    "file",
                    "/nfs/p/lab/a/f2",
                    20,
                    handle_of("/nfs/p/lab/a/f2"),
                    T,
                ),
                ("file", "/nfs/p/lab/a/f1", 10, f1, T),
                // A row delivered twice is the same file too.
                (
                    "file",
                    "/nfs/p/lab/a/f2",
                    20,
                    handle_of("/nfs/p/lab/a/f2"),
                    T,
                ),
            ],
        );
        let (got, mut buffer, dups) = ingest_a(tmp.path(), &scan);
        assert_eq!(
            got.unwrap(),
            Ingested {
                files: 2,
                bytes: 30,
                dirs: 2,
                snapshot_rows: 0,
                stale_rows: 2
            }
        );
        let listed: Vec<_> = dups
            .iter()
            .map(|d| (d.path.as_str(), d.status, d.meta[6]))
            .collect();
        assert_eq!(
            listed,
            [
                ("/nfs/p/lab/a/f1", "kept", Some(T + 86_400_000_000_000)),
                ("/nfs/p/lab/a/f1", "stale", Some(T)),
                ("/nfs/p/lab/a/f2", "kept", Some(T)),
                ("/nfs/p/lab/a/f2", "stale", Some(T)),
            ]
        );
        buffer.flush().unwrap();
        buffer.finalize().unwrap();
        let conn = crate::engine::open_connection().unwrap();
        let chunk = tmp
            .path()
            .join("index/a")
            .join(crate::crawl::chunk_final_name(0));
        let ctime: i64 = conn
            .query_row(
                "SELECT ctime FROM read_parquet(?) WHERE path = '/nfs/p/lab/a/f1'",
                [chunk.to_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ctime, ns_to_secs(T + 86_400_000_000_000));
    }

    /// A file replaced by a rename: the old inode's row keeps the path with an older ctime.
    /// The newer file is indexed, whichever row the catalog lists first.
    #[test]
    fn a_replaced_file_keeps_the_newest_row() {
        let tmp = tempfile::tempdir().unwrap();
        let scan = tmp.path().join("scan");
        std::fs::create_dir(&scan).unwrap();
        rows_file(&scan, ROOT_ROW_FILE, &[("dir", "/nfs/p/lab", 0)]);
        let a = partition_stem("a");
        let day = 86_400_000_000_000;
        rows_file_full(
            &scan,
            &format!("{a}-000000.parquet"),
            &[
                ("dir", "/nfs/p/lab/a", 0, 1, T),
                ("file", "/nfs/p/lab/a/f1", 17_072, 2, T),
                ("file", "/nfs/p/lab/a/f1", 17_952, 3, T + day),
            ],
        );
        let (got, mut buffer, dups) = ingest_a(tmp.path(), &scan);
        let got = got.unwrap();
        assert_eq!((got.files, got.bytes, got.stale_rows), (1, 17_952, 1));
        let listed: Vec<_> = dups
            .iter()
            .map(|d| (d.status, d.handle, d.meta[0]))
            .collect();
        assert_eq!(
            listed,
            [
                ("kept", Some((3, 0)), Some(17_952)),
                ("stale", Some((2, 0)), Some(17_072))
            ]
        );
        buffer.flush().unwrap();
        buffer.finalize().unwrap();
    }

    #[test]
    fn two_files_tied_on_ctime_fail_the_partition() {
        let tmp = tempfile::tempdir().unwrap();
        let scan = tmp.path().join("scan");
        std::fs::create_dir(&scan).unwrap();
        rows_file(&scan, ROOT_ROW_FILE, &[("dir", "/nfs/p/lab", 0)]);
        let a = partition_stem("a");
        rows_file_full(
            &scan,
            &format!("{a}-000000.parquet"),
            &[
                ("dir", "/nfs/p/lab/a", 0, 1, T),
                ("file", "/nfs/p/lab/a/f1", 10, 2, T),
                ("file", "/nfs/p/lab/a/f1", 10, 3, T),
            ],
        );
        let (got, _, dups) = ingest_a(tmp.path(), &scan);
        assert_eq!(
            got.unwrap_err().to_string(),
            "the catalog returned /nfs/p/lab/a/f1 for two different files with the same ctime"
        );
        // The run fails, and the list still names both rows.
        let listed: Vec<_> = dups.iter().map(|d| (d.status, d.handle)).collect();
        assert_eq!(listed, [("tie", Some((2, 0))), ("tie", Some((3, 0)))]);
    }

    #[test]
    fn the_duplicates_file_reads_back_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("dups.csv");
        let odd = "/nfs/p/lab/a/x, \"y\"\nz";
        let mut rows = vec![
            Duplicate {
                path: "/nfs/p/lab/b".into(),
                kind: "dir",
                status: "kept",
                meta: [
                    Some(0),
                    Some(1),
                    Some(2),
                    Some(0o2770),
                    Some(3),
                    Some(4),
                    Some(5),
                ],
                handle: None,
            },
            Duplicate {
                path: odd.into(),
                kind: "file",
                status: "stale",
                meta: [
                    Some(9),
                    None,
                    Some(2),
                    Some(0o644),
                    Some(3),
                    Some(4),
                    Some(5),
                ],
                handle: Some((-7, 0)),
            },
        ];
        write_duplicates(&file, &mut rows).unwrap();
        let conn = crate::engine::open_connection().unwrap();
        type Row = (String, String, Option<i64>, String, Option<i64>);
        let got: Vec<Row> = conn
            .prepare("SELECT path, status, uid, mode, handle_id FROM read_csv(?, header = true, all_varchar = false) ORDER BY path")
            .unwrap()
            .query_map([file.to_str().unwrap()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)?.to_string(), r.get(4)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            got,
            [
                (
                    odd.to_string(),
                    "stale".to_string(),
                    None,
                    "644".to_string(),
                    Some(-7)
                ),
                (
                    "/nfs/p/lab/b".to_string(),
                    "kept".to_string(),
                    Some(1),
                    "2770".to_string(),
                    None
                ),
            ]
        );
        assert!(!tmp.path().join("dups.partial").exists());
    }

    /// Rows in the catalog's arbitrary order still give one summary row per directory, each
    /// with its mode: the sort is what keeps a mode from landing on a row that is dropped.
    #[test]
    fn unordered_rows_give_one_summary_row_per_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("index");
        std::fs::create_dir(&out).unwrap();
        let file = rows_file(
            tmp.path(),
            "mixed.parquet",
            &[
                ("file", "/nfs/p/lab/a/x/f2", 20),
                ("dir", "/nfs/p/lab/a-b", 0),
                ("file", "/nfs/p/lab/a/f1", 10),
                ("dir", "/nfs/p/lab/a/x", 0),
                ("file", "/nfs/p/lab/a-b/g", 5),
                ("dir", "/nfs/p/lab", 0),
                ("dir", "/nfs/p/lab/a", 0),
                ("file", "/nfs/p/lab/a/x/f3", 30),
                ("dir", "/nfs/p/lab/a/.snapshot", 0),
                ("file", "/nfs/p/lab/a/.snapshot/old", 99),
            ],
        );
        // One partition at `a`; `a-b` is a sibling partition, so it must be refused.
        let sink: Arc<dyn IndexSink> = Arc::new(LocalSink::new(out.clone()));
        let mut buffer = PartitionBuffer::new("a".into(), sink.clone(), 1000, get_schema(), ROOT);
        let conn = crate::engine::open_connection().unwrap();
        let err = ingest_partition(
            &conn,
            &[file],
            &mut buffer,
            &Partition {
                root: ROOT,
                dir: "/nfs/p/lab/a",
                depth1: false,
                snapshots: &snaps(),
            },
            &mut Vec::new(),
        );
        assert!(err.is_err());

        // The reader's layout: the root row, two pieces of `a` out of order, and a piece of
        // `a-b`, whose stem starts with `a`'s and must not be read with it.
        let scan = tmp.path().join("scan");
        std::fs::create_dir(&scan).unwrap();
        rows_file(&scan, ROOT_ROW_FILE, &[("dir", "/nfs/p/lab", 0)]);
        let a = partition_stem("a");
        rows_file(
            &scan,
            &format!("{a}-000003.parquet"),
            &[
                ("file", "/nfs/p/lab/a/x/f2", 20),
                ("file", "/nfs/p/lab/a/f1", 10),
                ("dir", "/nfs/p/lab/a/x", 0),
            ],
        );
        rows_file(
            &scan,
            &format!("{a}-000001.parquet"),
            &[
                ("dir", "/nfs/p/lab/a", 0),
                ("file", "/nfs/p/lab/a/x/f3", 30),
                ("dir", "/nfs/p/lab/a/.snapshot", 0),
                ("file", "/nfs/p/lab/a/.snapshot/old", 99),
            ],
        );
        rows_file(
            &scan,
            &format!("{}-000002.parquet", partition_stem("a-b")),
            &[("file", "/nfs/p/lab/a-b/g", 5)],
        );
        let files = partition_files(&scan, "a").unwrap();
        assert_eq!(files.len(), 3);
        let mut buffer = PartitionBuffer::new("a".into(), sink.clone(), 1000, get_schema(), ROOT);
        let got = ingest_partition(
            &conn,
            &files,
            &mut buffer,
            &Partition {
                root: ROOT,
                dir: "/nfs/p/lab/a",
                depth1: false,
                snapshots: &snaps(),
            },
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            got,
            Ingested {
                files: 3,
                bytes: 60,
                dirs: 3,
                snapshot_rows: 2,
                stale_rows: 0
            }
        );
        buffer.flush().unwrap();
        buffer.finalize().unwrap();

        let summary = out.join("a").join(crate::summary::SUMMARY_FILE);
        let mut stmt = conn
            .prepare(
                "SELECT path, files, bytes, dir_mode, min_mode, newest_mtime \
                 FROM read_parquet(?) ORDER BY path",
            )
            .unwrap();
        let rows: Vec<(String, i64, i64, i64, i64, i64)> = stmt
            .query_map([summary.to_str().unwrap()], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let t = 1_797_535_745;
        assert_eq!(
            rows,
            vec![
                ("/nfs/p/lab".into(), 3, 60, 0o750, 0o4644, t),
                ("/nfs/p/lab/a".into(), 3, 60, 0o750, 0o4644, t),
                ("/nfs/p/lab/a/x".into(), 2, 50, 0o750, 0o4644, t),
            ]
        );
    }
}
