//! `xdu-vast` driven end to end without a catalog. The fixture lists a real source tree with
//! `lstat` and writes the reader's scratch files from it (`root.parquet`, `toplevel.parquet`
//! and one piece per partition), and a shell script stands in for the reader by copying them
//! into the scratch directory. So the catalog side is exactly the tree, and the index
//! `xdu-vast` builds can be held to the one `xdu --apparent-size` builds by walking it.

mod common;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use tempfile::TempDir;

use common::{binary_path, create_test_file, run_xdu, summary_totals};

const SNAPSHOT: &str = "bc_table_2026-01-01_00_00_00";

/// One of the reader's rows: (kind, path, size, uid, gid, mode, atime, mtime, ctime in ns,
/// handle, clone).
#[derive(Clone)]
struct Row {
    kind: &'static str,
    path: String,
    meta: [i64; 7],
    handle: i64,
}

fn ns(secs: i64, nsec: i64) -> i64 {
    secs * 1_000_000_000 + nsec
}

/// The row the catalog would hold for `path`, from `lstat`; the handle is the inode.
fn row_of(path: &Path) -> Row {
    let m = fs::symlink_metadata(path).unwrap();
    Row {
        kind: if m.is_dir() { "dir" } else { "file" },
        path: path.to_str().unwrap().to_string(),
        meta: [
            m.size() as i64,
            m.uid() as i64,
            m.gid() as i64,
            m.mode() as i64 & 0o7777,
            ns(m.atime(), m.atime_nsec()),
            ns(m.mtime(), m.mtime_nsec()),
            ns(m.ctime(), m.ctime_nsec()),
        ],
        handle: m.ino() as i64,
    }
}

fn write_rows(path: &Path, rows: &[Row]) {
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
    let col = |i: usize| Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.meta[i])));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.kind))),
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|r| r.path.as_str()),
            )),
            col(0),
            col(1),
            col(2),
            col(3),
            col(4),
            col(5),
            col(6),
            Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.handle))),
            Arc::new(Int64Array::from_iter_values(rows.iter().map(|_| 0))),
        ],
    )
    .unwrap();
    let mut w = ArrowWriter::try_new(fs::File::create(path).unwrap(), schema, None).unwrap();
    w.write(&batch).unwrap();
    w.close().unwrap();
}

/// Every file and directory below `dir`, symlinks left out as the reader leaves them out.
fn rows_below(dir: &Path, out: &mut Vec<Row>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let m = fs::symlink_metadata(&path).unwrap();
        if m.is_dir() {
            out.push(row_of(&path));
            rows_below(&path, out);
        } else if m.is_file() {
            out.push(row_of(&path));
        }
    }
}

/// The reader's scratch files for the tree at `root`, split by partition as the reader splits
/// them, with `extra` rows added to the partition named first in each pair.
fn write_scan(root: &Path, scan: &Path, extra: &[(&str, Row)]) {
    fs::create_dir_all(scan).unwrap();
    write_rows(&scan.join("root.parquet"), &[row_of(root)]);
    let mut names = Vec::new();
    let mut kinds = Vec::new();
    let mut parts: std::collections::BTreeMap<String, Vec<Row>> = Default::default();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let m = fs::symlink_metadata(&path).unwrap();
        let kind = if m.is_symlink() {
            "symlink"
        } else if m.is_dir() {
            "dir"
        } else {
            "file"
        };
        names.push(name.clone());
        kinds.push(kind);
        if m.is_dir() {
            let rows = parts.entry(name).or_default();
            rows.push(row_of(&path));
            rows_below(&path, rows);
        } else if m.is_file() {
            parts
                .entry("__root__".into())
                .or_default()
                .push(row_of(&path));
        }
    }
    for (key, row) in extra {
        parts.entry(key.to_string()).or_default().push(row.clone());
    }
    let schema = Arc::new(Schema::new(vec![
        Field::new("name", DataType::Utf8, true),
        Field::new("kind", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(StringArray::from(names)),
            Arc::new(StringArray::from(kinds)),
        ],
    )
    .unwrap();
    let mut w = ArrowWriter::try_new(
        fs::File::create(scan.join("toplevel.parquet")).unwrap(),
        schema,
        None,
    )
    .unwrap();
    w.write(&batch).unwrap();
    w.close().unwrap();
    for (key, rows) in parts {
        let stem = xdu::vast::partition_stem(&key);
        write_rows(&scan.join(format!("{stem}-000000.parquet")), &rows);
    }
}

/// A reader that answers `snapshots` with one name and `scan` by copying the fixture's files
/// into the scratch directory it is given.
fn write_reader(tmp: &Path, scan: &Path) -> String {
    let script = tmp.join("reader.sh");
    fs::write(
        &script,
        format!(
            "case \"$1\" in\n\
             snapshots) echo {SNAPSHOT} ;;\n\
             scan) [ \"$4\" = --outdir ] && cp {}/*.parquet \"$5\"/ ;;\n\
             *) exit 2 ;;\n\
             esac\n",
            scan.display()
        ),
    )
    .unwrap();
    format!("sh {}", script.display())
}

struct Fixture {
    tmp: TempDir,
    source: PathBuf,
    reader: String,
}

impl Fixture {
    /// A tree with two partitions, a nested directory, a name with a space, a loose file for
    /// `__root__` and a top-level symlink, and directory modes that differ.
    fn new(extra: impl Fn(&Path) -> Vec<(&'static str, Row)>) -> Fixture {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source");
        create_test_file(&source.join("a/f1"), 10).unwrap();
        create_test_file(&source.join("a/sub/f2"), 20).unwrap();
        create_test_file(&source.join("a/with space"), 7).unwrap();
        create_test_file(&source.join("b/f3"), 5).unwrap();
        create_test_file(&source.join("top"), 3).unwrap();
        symlink("a", source.join("link")).unwrap();
        fs::set_permissions(source.join("a"), fs::Permissions::from_mode(0o750)).unwrap();
        fs::set_permissions(source.join("a/sub"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(source.join("b"), fs::Permissions::from_mode(0o705)).unwrap();
        let source = source.canonicalize().unwrap();
        let scan = tmp.path().join("scan");
        write_scan(&source, &scan, &extra(&source));
        let reader = write_reader(tmp.path(), &scan);
        Fixture {
            tmp,
            source,
            reader,
        }
    }

    fn out(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn vast(&self, out: &str, extra: &[&str]) -> (String, bool) {
        let o = Command::new(binary_path("xdu-vast"))
            .arg(&self.source)
            .arg("-o")
            .arg(self.out(out))
            .arg("--reader")
            .arg(&self.reader)
            .args(extra)
            .env_remove("XDU_VAST_READER")
            .output()
            .unwrap();
        (
            String::from_utf8_lossy(&o.stderr).into(),
            o.status.success(),
        )
    }

    fn walk(&self, out: &str, extra: &[&str]) {
        let o = self.out(out);
        let args: Vec<&str> = ["--apparent-size", "-o", o.to_str().unwrap()]
            .into_iter()
            .chain(extra.iter().copied())
            .chain([self.source.to_str().unwrap()])
            .collect();
        let (_, err, ok) = run_xdu(&args);
        assert!(ok, "xdu failed: {err}");
    }
}

type FileRow = (String, [i64; 7]);

fn file_rows(index: &Path) -> Vec<FileRow> {
    let conn = xdu::engine::open_connection().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT path, size, uid, gid, mode, atime, mtime, ctime \
             FROM read_parquet(?, hive_partitioning = false) ORDER BY path",
        )
        .unwrap();
    stmt.query_map([format!("{}/**/*.parquet", index.display())], |r| {
        let mut v = [0i64; 7];
        for (i, x) in v.iter_mut().enumerate() {
            *x = r.get(i + 1)?;
        }
        Ok((r.get(0)?, v))
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

fn dir_modes(index: &Path) -> Vec<(String, i64)> {
    let conn = xdu::engine::open_connection().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT path, max(dir_mode) FROM read_parquet(?, hive_partitioning = false) \
             GROUP BY path ORDER BY path",
        )
        .unwrap();
    stmt.query_map([format!("{}/**/.xdu-dirs", index.display())], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

fn partitions(index: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(index)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().unwrap().is_dir())
        .map(|e| e.file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

fn marker(index: &Path) -> String {
    fs::read_to_string(index.join(".xdu-complete")).unwrap()
}

/// The two indexes hold the same partitions, file rows, directory summaries and directory
/// modes, and the catalog run's rows are not empty.
fn assert_same_index(a: &Path, b: &Path) {
    assert_eq!(partitions(a), partitions(b));
    let rows = file_rows(b);
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert_eq!(file_rows(a), rows);
    assert_eq!(summary_totals(a), summary_totals(b));
    assert_eq!(dir_modes(a), dir_modes(b));
}

#[test]
fn the_catalog_index_has_the_walks_rows() {
    let f = Fixture::new(|_| vec![]);
    f.walk("A", &[]);
    let (err, ok) = f.vast("B", &[]);
    assert!(ok, "xdu-vast failed: {err}");
    assert_same_index(&f.out("A"), &f.out("B"));
    assert_eq!(
        partitions(&f.out("B")),
        ["__root__", "a", "b"].map(String::from)
    );
    let m = marker(&f.out("B"));
    assert!(m.contains("format=2\n"), "{m}");
    assert!(m.contains("source=vast-catalog\n"), "{m}");
    assert!(m.contains(&format!("snapshot={SNAPSHOT}\n")), "{m}");
    assert!(m.contains("catalog_stale_rows=0\n"), "{m}");
    let manifest = fs::read_to_string(f.out("B").join("_xdu.json")).unwrap();
    assert!(manifest.contains("apparent-size"), "{manifest}");
    assert!(!manifest.contains("mirror_permissions"), "{manifest}");
}

#[test]
fn a_stale_row_is_left_out_counted_and_listed() {
    // The same handle under the same path a day older, at another size: the walk sees only
    // the current file, so the index must too.
    let f = Fixture::new(|src| {
        let mut old = row_of(&src.join("a/f1"));
        old.meta[0] = 999;
        old.meta[6] -= 86_400 * 1_000_000_000;
        vec![("a", old)]
    });
    f.walk("A", &[]);
    let dups = f.out("dups.csv");
    let (err, ok) = f.vast("B", &["--duplicates", dups.to_str().unwrap()]);
    assert!(ok, "xdu-vast failed: {err}");
    assert_same_index(&f.out("A"), &f.out("B"));
    assert!(
        marker(&f.out("B")).contains("catalog_stale_rows=1\n"),
        "{}",
        marker(&f.out("B"))
    );
    assert!(err.contains("1 stale catalog rows left out"), "{err}");
    // The list names files in every project, so no umask may widen it.
    assert_eq!(
        fs::metadata(&dups).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    let csv = fs::read_to_string(&dups).unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines.len(), 3, "{csv}");
    assert!(lines[0].starts_with("path,kind,status,size,"), "{csv}");
    let f1 = f.source.join("a/f1");
    let f1 = f1.to_str().unwrap();
    assert!(
        lines[1].starts_with(&format!("{f1},file,kept,10,")),
        "{csv}"
    );
    assert!(
        lines[2].starts_with(&format!("{f1},file,stale,999,")),
        "{csv}"
    );
}

#[test]
fn a_tie_fails_the_run_and_is_listed() {
    // Another file under the same path at the same ctime: nothing says which is current.
    let f = Fixture::new(|src| {
        let mut other = row_of(&src.join("a/f1"));
        other.handle += 1_000_000;
        vec![("a", other)]
    });
    let dups = f.out("dups.csv");
    let (err, ok) = f.vast("B", &["--duplicates", dups.to_str().unwrap()]);
    assert!(!ok, "a tie succeeded: {err}");
    assert!(
        err.contains("two different files with the same ctime"),
        "{err}"
    );
    assert!(!f.out("B").join(".xdu-complete").exists());
    let csv = fs::read_to_string(&dups).unwrap();
    assert_eq!(
        csv.lines().filter(|l| l.contains(",tie,")).count(),
        2,
        "{csv}"
    );
}

fn mode_and_gid(path: &Path) -> (u32, u32) {
    let m = fs::metadata(path).unwrap();
    (m.mode() & 0o7777, m.gid())
}

#[test]
fn mirrored_access_matches_the_walks_and_persists() {
    let f = Fixture::new(|_| vec![]);
    f.walk("A", &["--mirror-permissions=chown"]);
    let (err, ok) = f.vast("B", &["--mirror-permissions=chown"]);
    assert!(ok, "xdu-vast failed: {err}");
    assert_same_index(&f.out("A"), &f.out("B"));
    let (a, b) = (f.out("A"), f.out("B"));
    let access = |root: &Path| -> Vec<(String, (u32, u32))> {
        std::iter::once((String::new(), mode_and_gid(root)))
            .chain(
                partitions(root)
                    .into_iter()
                    .map(|p| (p.clone(), mode_and_gid(&root.join(&p)))),
            )
            .collect()
    };
    assert_eq!(access(&a), access(&b));
    // The comparison means something only if the sources' differing modes reached the index:
    // `a` grants others nothing, `b` grants them read and search.
    assert_eq!(mode_and_gid(&b.join("a")).0 & 0o007, 0);
    assert_eq!(mode_and_gid(&b.join("b")).0 & 0o005, 0o005);
    let manifest = fs::read_to_string(b.join("_xdu.json")).unwrap();
    assert!(
        manifest.contains("\"mirror_permissions\": true"),
        "{manifest}"
    );

    // A later run without the flag keeps the index mirrored rather than widening it.
    let before = access(&b);
    let (err, ok) = f.vast("B", &[]);
    assert!(ok, "xdu-vast failed: {err}");
    assert_eq!(access(&b), before);
    let manifest = fs::read_to_string(b.join("_xdu.json")).unwrap();
    assert!(
        manifest.contains("\"mirror_permissions\": true"),
        "{manifest}"
    );
}

#[test]
fn admin_groups_need_mirroring() {
    let f = Fixture::new(|_| vec![]);
    let (err, ok) = f.vast("B", &["--admin-group", "none"]);
    assert!(!ok);
    assert!(
        err.contains("--admin-group needs --mirror-permissions"),
        "{err}"
    );
    assert!(!f.out("B").join(".xdu-complete").exists());
}
