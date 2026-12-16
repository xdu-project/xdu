//! `xdu-du` over an index built from a snapshot: every stored path lies under the snapshot, so
//! a live path the user knows must be read as its copy there, and a path under neither must
//! say so rather than print a bare 0.

mod common;

use std::fs;

use tempfile::TempDir;

use common::{build_index, run_with_stdin};

#[test]
fn test_live_path_reads_its_snapshot_copy() {
    let tmp = TempDir::new().unwrap();
    // Canonical, as the crawler records its root, so the messages below name the paths as
    // given; a path through a symlink is the next test's.
    let tree = tmp.path().canonicalize().unwrap();
    let snap = tree.join(".snapshots/@GMT-1");
    fs::create_dir_all(snap.join("lab/alice")).unwrap();
    fs::create_dir_all(snap.join("lab/bob")).unwrap();
    fs::write(snap.join("lab/alice/a.dat"), vec![b'a'; 100]).unwrap();
    fs::write(snap.join("lab/bob/b.dat"), vec![b'b'; 20]).unwrap();
    let index = TempDir::new().unwrap();
    build_index(&snap, index.path());
    let i = index.path().to_str().unwrap();

    let live = tree.join("lab/alice");
    let live = live.to_str().unwrap();
    let stored = snap.join("lab/alice");
    let stored = stored.to_str().unwrap();

    let (out, err, ok) = run_with_stdin("xdu-du", &["-i", i, live], None);
    assert!(ok, "{err}");
    assert_eq!(out, format!("100\t{live}\n"), "{err}");
    assert!(
        err.contains(&format!("{live} is read as {stored}")),
        "{err}"
    );

    // The stored path is read as given, with no note.
    let (out, err, ok) = run_with_stdin("xdu-du", &["-i", i, stored], None);
    assert!(ok, "{err}");
    assert_eq!(out, format!("100\t{stored}\n"));
    assert!(!err.contains("note:"), "{err}");

    // The live parent of the snapshot directory is the whole index.
    let top = tree.to_str().unwrap();
    let (out, _, ok) = run_with_stdin("xdu-du", &["-i", i, top], None);
    assert!(ok);
    assert_eq!(out, format!("120\t{top}\n"));

    // A path under neither root is reported, not silently summed to 0.
    let (out, err, ok) = run_with_stdin("xdu-du", &["-i", i, "/nowhere/else"], None);
    assert!(ok, "{err}");
    assert_eq!(out, "0\t/nowhere/else\n");
    assert!(
        err.contains("/nowhere/else is outside the index's root"),
        "{err}"
    );
}

/// A path through a symlink, as macOS's `/var` is to `/private/var`, matches no stored row as
/// typed, since the crawler records its root canonicalized; it is read resolved, both as a
/// live path mapped into the snapshot and as a path inside the root.
#[test]
fn test_path_through_a_symlink_is_resolved() {
    let tmp = TempDir::new().unwrap();
    let tree = tmp.path().canonicalize().unwrap().join("tree");
    let snap = tree.join(".snapshots/@GMT-1");
    fs::create_dir_all(snap.join("lab/alice")).unwrap();
    fs::write(snap.join("lab/alice/a.dat"), vec![b'a'; 100]).unwrap();
    let index = TempDir::new().unwrap();
    build_index(&snap, index.path());
    let i = index.path().to_str().unwrap();
    let link = tmp.path().canonicalize().unwrap().join("link");
    std::os::unix::fs::symlink(&tree, &link).unwrap();

    // The live path does not exist; only its ancestor through the link does.
    let live = link.join("lab/alice");
    let live = live.to_str().unwrap();
    let (out, err, ok) = run_with_stdin("xdu-du", &["-i", i, live], None);
    assert!(ok, "{err}");
    assert_eq!(out, format!("100\t{live}\n"), "{err}");
    assert!(!err.contains("outside"), "{err}");

    let inside = link.join(".snapshots/@GMT-1/lab/alice");
    let inside = inside.to_str().unwrap();
    let (out, err, ok) = run_with_stdin("xdu-du", &["-i", i, inside], None);
    assert!(ok, "{err}");
    assert_eq!(out, format!("100\t{inside}\n"), "{err}");
    assert!(err.contains("with symlinks resolved"), "{err}");
}

// ---- directory summaries ------------------------------------------------------------------

use std::path::Path;

use xdu::IndexLocator;
use xdu::du::{DuIndex, Line, Source};
use xdu::layout::{Manifest, readable_partitions};
use xdu::summary::summary_source;

fn summary_tree(source: &Path) {
    for (rel, size) in [
        ("loose.txt", 10),
        ("alice/a.txt", 100),
        ("alice/sub/b.txt", 200),
        ("alice/sub/deeper/c.txt", 300),
        ("bob/d.txt", 400),
        ("projects/notes.txt", 7),
        ("projects/big/x/1.txt", 1000),
        ("projects/big/y/2.txt", 2000),
    ] {
        common::create_test_file(&source.join(rel), size).unwrap();
    }
}

/// Every mode's lines from the summaries and from the file rows, for one scope.
fn both_routes(
    index: &Path,
    scope: Option<&str>,
    paths: &[(String, String)],
) -> Vec<(Vec<Line>, Vec<Line>)> {
    let conn = xdu::engine::open_connection().unwrap();
    let locator = IndexLocator::Local(index.to_path_buf());
    let readable = readable_partitions(index, scope).unwrap();
    let root = Manifest::load(index).unwrap().unwrap().root;
    let summaries = summary_source(index, &readable.partitions, &root)
        .expect("every partition in scope has a summary");
    let with = DuIndex {
        conn: &conn,
        index: &locator,
        partition: scope,
        summaries: Some(&summaries),
    };
    let without = DuIndex {
        summaries: None,
        ..with
    };
    vec![
        (vec![with.total().unwrap()], vec![without.total().unwrap()]),
        (with.top_level().unwrap(), without.top_level().unwrap()),
        (with.paths(paths).unwrap(), without.paths(paths).unwrap()),
    ]
}

fn sized(lines: &[Line]) -> Vec<(i64, &str)> {
    lines.iter().map(|l| (l.size, l.label.as_str())).collect()
}

/// A crawl's split arguments, the `-u` scopes to compare under it, and its top-level lines.
type Layout = (
    &'static [&'static str],
    &'static [Option<&'static str>],
    Vec<(i64, &'static str)>,
);

#[test]
fn test_summary_answers_every_mode_as_the_file_rows_do() {
    // The third layout leaves alice, bob and projects unsplit, so `__root__` is walked to full
    // depth and its summary holds rows for them that the file rows count under `__root__`.
    let layouts: [Layout; 3] = [
        (
            &[],
            &[None, Some("alice"), Some("projects"), Some("__root__")],
            vec![
                (10, "__root__"),
                (600, "alice"),
                (400, "bob"),
                (3007, "projects"),
            ],
        ),
        (
            &["--split", "projects/big"],
            &[None, Some("alice"), Some("projects"), Some("__root__")],
            vec![
                (10, "__root__"),
                (600, "alice"),
                (400, "bob"),
                (3007, "projects"),
            ],
        ),
        (
            &["--split-depth", "0", "--split", "projects/big/*"],
            &[
                None,
                Some("projects"),
                Some("__root__"),
                Some("projects/big/x"),
            ],
            vec![(1017, "__root__"), (3000, "projects")],
        ),
    ];
    for (split, scopes, top_level) in layouts {
        let tree = TempDir::new().unwrap();
        summary_tree(tree.path());
        let index = TempDir::new().unwrap();
        let mut args = vec!["--apparent-size", "-o", index.path().to_str().unwrap()];
        args.extend_from_slice(split);
        args.push(tree.path().to_str().unwrap());
        let (_, err, ok) = common::run_xdu(&args);
        assert!(ok, "{err}");
        let index = index.path().canonicalize().unwrap();
        let root = tree
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let path = |rel: &str| {
            let p = if rel.is_empty() {
                root.clone()
            } else {
                format!("{root}/{rel}")
            };
            (p.clone(), p)
        };
        let dirs = [
            "",
            "alice",
            "alice/sub",
            "alice/sub/deeper",
            "projects",
            "projects/big/x",
        ];
        let mut paths: Vec<(String, String)> = dirs.iter().map(|d| path(d)).collect();
        // A file, a directory with no files, and a path above the root: not in any summary.
        let file = path("alice/a.txt");
        let above = ("/".to_string(), "/".to_string());
        paths.extend([file.clone(), path("nothing/here"), above.clone()]);
        for &scope in scopes {
            for (summary, rows) in both_routes(&index, scope, &paths) {
                assert!(!rows.is_empty());
                assert_eq!(sized(&summary), sized(&rows), "{split:?} {scope:?}");
                for l in &summary {
                    let from_rows = l.label == file.0
                        || l.label == above.0
                        || l.label.ends_with("nothing/here")
                        || l.size == 0;
                    let want = if from_rows {
                        Source::Rows
                    } else {
                        Source::Summary
                    };
                    assert_eq!(l.source, want, "{} {split:?} {scope:?}", l.label);
                }
            }
        }
        // The whole tree and the per-top-level lines, by number.
        let lines = both_routes(&index, None, &paths);
        assert_eq!(lines[0].0[0].size, 4017);
        assert_eq!(sized(&lines[1].0), top_level, "{split:?}");
    }
}

/// A summary that cannot be read sends that statement to the file rows, with the same answer.
#[test]
fn test_summary_statement_error_falls_back_to_the_file_rows() {
    let tree = TempDir::new().unwrap();
    summary_tree(tree.path());
    let index = TempDir::new().unwrap();
    common::build_index(tree.path(), index.path());
    let index = index.path().canonicalize().unwrap();
    std::fs::write(index.join("bob/.xdu-dirs"), b"not parquet").unwrap();
    let conn = xdu::engine::open_connection().unwrap();
    let locator = IndexLocator::Local(index.clone());
    let readable = readable_partitions(&index, None).unwrap();
    let root = Manifest::load(&index).unwrap().unwrap().root;
    let summaries = summary_source(&index, &readable.partitions, &root).unwrap();
    let du = DuIndex {
        conn: &conn,
        index: &locator,
        partition: None,
        summaries: Some(&summaries),
    };
    let total = du.total().unwrap();
    assert_eq!((total.size, total.source), (4017, Source::Rows));
}

fn du_out(index: &Path, args: &[&str]) -> (String, String) {
    let mut all = vec!["-i", index.to_str().unwrap()];
    all.extend_from_slice(args);
    let (out, err, ok) = run_with_stdin("xdu-du", &all, None);
    assert!(ok, "{err}");
    (out, err)
}

/// Without a marker that vouches for every summary, or with one summary missing, the binary
/// prints what the file rows give, which is what it printed before.
#[test]
fn test_summary_fallbacks_print_the_same_lines() {
    let tree = TempDir::new().unwrap();
    summary_tree(tree.path());
    let index = TempDir::new().unwrap();
    common::build_index(tree.path(), index.path());
    let i = index.path();
    let alice = format!("{}/alice", tree.path().canonicalize().unwrap().display());
    let modes: [&[&str]; 3] = [&["-s"], &["-c"], &[alice.as_str()]];
    let want: Vec<String> = modes.iter().map(|m| du_out(i, m).0).collect();
    assert_eq!(want[0], "4017\t.\n");

    let marker = i.join(".xdu-complete");
    let keyed = fs::read_to_string(&marker).unwrap();
    fs::write(&marker, keyed.replace("dir_summary=1\n", "")).unwrap();
    for (m, w) in modes.iter().zip(&want) {
        assert_eq!(&du_out(i, m).0, w, "without the marker key: {m:?}");
    }
    fs::write(&marker, &keyed).unwrap();
    fs::remove_file(i.join("bob/.xdu-dirs")).unwrap();
    for (m, w) in modes.iter().zip(&want) {
        assert_eq!(&du_out(i, m).0, w, "with bob's summary missing: {m:?}");
    }
}

/// A --partition run from another root leaves partitions whose summaries reach different
/// roots; every mode then prints what the file rows give.
#[test]
fn test_summary_after_a_partition_run_from_another_root() {
    let tmp = TempDir::new().unwrap();
    let (ra, rb) = (tmp.path().join("rA"), tmp.path().join("rB"));
    common::create_test_file(&ra.join("a/x"), 1).unwrap();
    common::create_test_file(&ra.join("b/y"), 3).unwrap();
    common::create_test_file(&rb.join("a/z"), 4).unwrap();
    let index = tmp.path().join("jr");
    let i = index.to_str().unwrap();
    for (root, extra) in [(&ra, &[][..]), (&rb, &["-p", "a"][..])] {
        let mut args = vec!["--apparent-size", "-o", i, root.to_str().unwrap()];
        args.extend_from_slice(extra);
        let (_, err, ok) = common::run_xdu(&args);
        assert!(ok, "{err}");
    }
    let modes: [&[&str]; 2] = [&["-s"], &["-c"]];
    let got: Vec<String> = modes.iter().map(|m| du_out(&index, m).0).collect();
    assert_eq!(got[0], "7\t.\n");
    assert_eq!(got[1], "4\ta\n3\tb\n7\ttotal\n");
    let marker = fs::read_to_string(index.join(".xdu-complete")).unwrap();
    assert!(!marker.contains("dir_summary"), "{marker}");
}

/// A partition the reader cannot open is left out of the summary answer as it is of the file
/// rows, and neither names it beyond the usual note.
#[test]
fn test_summary_leaves_out_an_unreadable_partition() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root reads every directory");
        return;
    }
    let tree = TempDir::new().unwrap();
    summary_tree(tree.path());
    let index = TempDir::new().unwrap();
    common::build_index(tree.path(), index.path());
    let i = index.path().canonicalize().unwrap();
    fs::set_permissions(i.join("bob"), fs::Permissions::from_mode(0o000)).unwrap();
    let paths = vec![];
    let routes = both_routes(&i, None, &paths);
    fs::set_permissions(i.join("bob"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(routes[0].0[0].size, 3617);
    assert_eq!(routes[0].0[0].source, Source::Summary);
    assert_eq!(sized(&routes[0].0), sized(&routes[0].1));
    assert_eq!(sized(&routes[1].0), sized(&routes[1].1));
    assert!(routes[1].0.iter().all(|l| l.label != "bob"));
}
