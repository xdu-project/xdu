//! `xdu-inspect` driven as a binary over a small tree with known counts, and over the ways an
//! index falls short: no marker, an unknown format, no manifest, a partition-scoped run, and
//! a partition the reader cannot open.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

use common::{binary_path, build_index, create_test_file, run_xdu};

/// (path, size)
const TREE: &[(&str, usize)] = &[
    ("alice/a.txt", 100),
    ("alice/sub/b.txt", 200),
    ("bob/c.txt", 300),
    ("bob/d.txt", 400),
    ("carol/e.txt", 500),
    ("loose.txt", 50),
];

fn indexed() -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    for (path, size) in TREE {
        let p = source.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        create_test_file(&p, *size).unwrap();
    }
    let index = tmp.path().join("index");
    build_index(&source, &index);
    (tmp, source.canonicalize().unwrap(), index)
}

/// stdout, stderr and the exit code.
fn inspect(index: &Path, args: &[&str]) -> (String, String, i32) {
    let out = Command::new(binary_path("xdu-inspect"))
        .args(["-i", index.to_str().unwrap()])
        .args(args)
        .output()
        .expect("spawn xdu-inspect");
    (
        String::from_utf8_lossy(&out.stdout).into(),
        String::from_utf8_lossy(&out.stderr).into(),
        out.status.code().unwrap_or(-1),
    )
}

fn json(index: &Path, args: &[&str]) -> (Value, i32) {
    let mut all = vec!["-f", "json"];
    all.extend(args);
    let (out, err, code) = inspect(index, &all);
    let v = serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad JSON ({e}): {out}{err}"));
    (v, code)
}

#[test]
fn a_complete_index_reports_its_root_counts_and_settings() {
    let (_tmp, source, index) = indexed();
    let (v, code) = json(&index, &[]);
    assert_eq!(code, 0);
    assert_eq!(v["status"], "complete");
    assert_eq!(v["usable"], true);
    assert_eq!(v["root"], source.to_str().unwrap());
    assert_eq!(v["root_source"], "manifest");
    assert_eq!(v["files"], 6);
    assert_eq!(v["marker"]["files"], 6);
    assert_eq!(v["marker"]["bytes"], 1550);
    assert_eq!(v["marker"]["format"], 2);
    assert_eq!(v["marker"]["xdu"], env!("CARGO_PKG_VERSION"));
    // alice, bob, carol and __root__.
    assert_eq!(v["partitions"], 4);
    assert_eq!(v["manifest"]["size_mode"], "apparent-size");
    assert_eq!(v["manifest"]["split"]["depth"], 1);
    assert!(v["index_bytes"].as_i64().unwrap() > 0);
    assert_eq!(v["scan"], Value::Null);
    assert_eq!(v["notes"].as_array().unwrap().len(), 0);
}

/// The manifest's admin groups reach the JSON both as the list and as the single
/// `admin_group` key the output carried before the list. The chown mode needs no ACL support,
/// so this runs on any filesystem.
#[test]
fn admin_groups_are_reported_as_a_list_and_as_the_first_group() {
    let (tmp, source, _) = indexed();
    // SAFETY: getegid cannot fail.
    let gid = unsafe { libc::getegid() }.to_string();
    let index = tmp.path().join("mirrored");
    let list = format!("{gid},0");
    let (_, err, ok) = run_xdu(&[
        "--mirror-permissions=chown",
        "--admin-group",
        &list,
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(ok, "xdu failed: {err}");
    let (v, _) = json(&index, &[]);
    assert_eq!(v["manifest"]["admin_group"], gid.as_str());
    assert_eq!(v["manifest"]["admin_groups"], serde_json::json!([gid, "0"]));
    let (table, _, _) = inspect(&index, &[]);
    assert!(table.contains(&format!("admin groups {gid}, 0")), "{table}");

    let (_tmp2, _, plain) = indexed();
    let (v, _) = json(&plain, &[]);
    assert_eq!(v["manifest"]["admin_group"], Value::Null);
    assert_eq!(v["manifest"]["admin_groups"], Value::Null);
}

#[test]
fn the_table_format_labels_each_line() {
    let (_tmp, source, index) = indexed();
    let (out, _, code) = inspect(&index, &[]);
    assert_eq!(code, 0);
    let line = |label: &str| {
        out.lines()
            .find(|l| l.starts_with(label))
            .unwrap_or_else(|| panic!("no {label} line in:\n{out}"))
            .to_string()
    };
    assert!(line("Status").ends_with("complete"));
    assert!(line("Root").ends_with(source.to_str().unwrap()));
    assert!(line("Files").contains("6 in 4 partitions"), "{out}");
    assert!(line("Indexed").contains("UTC"));
    assert!(line("Skipped").contains("0 errors"));
    assert!(
        !out.contains("Partitions\n"),
        "partition table without --partitions"
    );
}

#[test]
fn partitions_lists_each_with_its_file_count() {
    let (_tmp, _source, index) = indexed();
    let (v, _) = json(&index, &["--partitions"]);
    let rows: Vec<(String, i64)> = v["partition_list"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["partition"].as_str().unwrap().to_string(),
                p["files"].as_i64().unwrap(),
            )
        })
        .collect();
    let expect = [("__root__", 1), ("alice", 2), ("bob", 2), ("carol", 1)];
    let expect: Vec<(String, i64)> = expect.iter().map(|(p, n)| (p.to_string(), *n)).collect();
    assert_eq!(rows, expect);

    let (out, _, _) = inspect(&index, &["--partitions"]);
    assert!(out.contains("\nPartitions\npartition"), "{out}");
}

#[test]
fn scan_reads_bytes_and_owners_from_the_rows() {
    let (_tmp, _source, index) = indexed();
    let (v, code) = json(&index, &["--scan"]);
    assert_eq!(code, 0);
    assert_eq!(v["scan"]["files"], 6);
    assert_eq!(v["scan"]["bytes"], 1550);
    assert_eq!(v["scan"]["users"], 1);
    assert!(v["scan"]["mtime_max"].as_i64().unwrap() > 0);
}

#[test]
fn an_index_without_a_marker_is_incomplete_and_exits_1() {
    let (_tmp, _source, index) = indexed();
    fs::remove_file(index.join(".xdu-complete")).unwrap();
    let (v, code) = json(&index, &[]);
    assert_eq!(code, 1);
    assert_eq!(v["status"], "incomplete");
    assert_eq!(v["marker"], Value::Null);
    // The chunks still count, which is what a crawl that died part way needs to see.
    assert_eq!(v["files"], 6);
}

#[test]
fn a_format_this_xdu_does_not_read_exits_1() {
    let (_tmp, _source, index) = indexed();
    let marker = index.join(".xdu-complete");
    let body = fs::read_to_string(&marker)
        .unwrap()
        .replace("format=2", "format=99");
    fs::write(&marker, body).unwrap();
    let (v, code) = json(&index, &[]);
    assert_eq!(code, 1);
    assert_eq!(v["status"], "unsupported-format");

    fs::write(&marker, "files=6\n").unwrap();
    let (v, code) = json(&index, &[]);
    assert_eq!(code, 1);
    assert_eq!(v["status"], "unversioned");
}

#[test]
fn without_a_manifest_the_root_comes_from_a_scan() {
    let (_tmp, source, index) = indexed();
    fs::remove_file(index.join("_xdu.json")).unwrap();
    let (v, _) = json(&index, &[]);
    assert_eq!(v["root"], Value::Null);
    assert!(v["notes"][0].as_str().unwrap().contains("--scan"), "{v}");
    let (v, _) = json(&index, &["--scan"]);
    assert_eq!(v["root"], source.to_str().unwrap());
    assert_eq!(v["root_source"], "paths");
}

#[test]
fn a_partition_run_leaves_a_marker_that_disagrees_with_the_chunks() {
    let (_tmp, source, index) = indexed();
    let (_, err, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        "-p",
        "bob",
        source.to_str().unwrap(),
    ]);
    assert!(ok, "partition run failed: {err}");
    let (v, code) = json(&index, &[]);
    assert_eq!(code, 0);
    // The run counts bob and the loose files of __root__, not the whole tree.
    assert!(v["marker"]["files"].as_i64().unwrap() < 6, "{v}");
    assert_eq!(v["files"], 6);
    let notes = v["notes"].as_array().unwrap();
    assert!(
        notes
            .iter()
            .any(|n| n.as_str().unwrap().contains("--partition run")),
        "{v}"
    );
}

#[test]
fn an_unreadable_partition_is_counted_and_left_out() {
    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root reads every directory");
        return;
    }
    let (_tmp, _source, index) = indexed();
    let bob = index.join("bob");
    fs::set_permissions(&bob, fs::Permissions::from_mode(0o000)).unwrap();
    let (v, code) = json(&index, &[]);
    fs::set_permissions(&bob, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code, 0);
    assert_eq!(v["unreadable"], serde_json::json!(["bob"]));
    assert_eq!(v["files"], 4);
    assert_eq!(v["partitions"], 3);
    let notes = v["notes"].as_array().unwrap();
    assert!(
        notes[0].as_str().unwrap().contains("not readable by you"),
        "{v}"
    );
    // The marker disagrees only because of the directory left out, and says so once.
    assert_eq!(notes.len(), 1, "{v}");
}

#[test]
fn a_missing_index_exits_2() {
    let tmp = TempDir::new().unwrap();
    let (_, err, code) = inspect(&tmp.path().join("nope"), &[]);
    assert_eq!(code, 2);
    assert!(err.contains("not found"), "{err}");
}
