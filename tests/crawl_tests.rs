//! Integration tests for the `xdu` index-build crawl.
//!
//! These drive the **real** `xdu` binary against throwaway `tempfile` trees and assert
//! concrete post-conditions via `xdu-find` (row counts, per-partition counts, paths
//! present-or-absent, exit status) — never by reimplementing the crawler. Sizes use
//! `--apparent-size` so they are exact and filesystem-independent.

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use tempfile::TempDir;

use common::{
    build_index, count_chunks, count_partials, create_test_file, find_count, find_paths, run_xdu,
};

/// The run-level completion marker `xdu` writes at the index root on success.
const COMPLETION_MARKER: &str = ".xdu-complete";

/// Parse the leading size column of an `xdu-find -f size` line ("<size>\t<path>").
fn parse_first_size(out: &str) -> i64 {
    let line = out.lines().next().expect("no size output");
    line.split('\t')
        .next()
        .unwrap()
        .parse()
        .expect("size column not an integer")
}

// =============================================================================
// Basic counts, per-partition
// =============================================================================

#[test]
fn test_basic_and_per_partition_counts() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("alice/f1.txt"), 100).unwrap();
    create_test_file(&source.join("alice/f2.txt"), 200).unwrap();
    create_test_file(&source.join("bob/f3.txt"), 300).unwrap();

    build_index(&source, &index);

    assert_eq!(find_count(&index, &[]), 3);
    assert_eq!(find_count(&index, &["-u", "alice"]), 2);
    assert_eq!(find_count(&index, &["-u", "bob"]), 1);
}

// =============================================================================
// __root__: loose top-level files are their own partition; nested files are not
// =============================================================================

#[test]
fn test_root_partition_holds_only_loose_files() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("root.txt"), 10).unwrap(); // loose -> __root__
    create_test_file(&source.join("sub/nested.txt"), 20).unwrap(); // -> partition "sub"

    build_index(&source, &index);

    assert_eq!(find_count(&index, &[]), 2);
    assert_eq!(find_count(&index, &["-u", "__root__"]), 1);
    assert_eq!(find_count(&index, &["-u", "sub"]), 1);

    // The nested file must not leak into __root__.
    let root_paths = {
        let (out, _e, ok) = common::run_find(&[
            "-i",
            index.to_str().unwrap(),
            "-u",
            "__root__",
            "-f",
            "path",
        ]);
        assert!(ok);
        out
    };
    assert!(root_paths.contains("root.txt"));
    assert!(!root_paths.contains("nested.txt"));
}

// =============================================================================
// Deeply nested files are all captured under their top-level partition
// =============================================================================

#[test]
fn test_deeply_nested_files_counted() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("p/top.txt"), 10).unwrap();
    create_test_file(&source.join("p/a/b/c/deep.txt"), 20).unwrap();

    build_index(&source, &index);

    assert_eq!(find_count(&index, &[]), 2);
    assert_eq!(find_count(&index, &["-u", "p"]), 2);
}

// =============================================================================
// --partition filter selects a subset; an absent partition is a validation error
// =============================================================================

#[test]
fn test_partition_filter_and_absent_partition_error() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("alice/f.txt"), 100).unwrap();
    create_test_file(&source.join("bob/f.txt"), 100).unwrap();

    // Index only alice.
    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        "-p",
        "alice",
        source.to_str().unwrap(),
    ]);
    assert!(ok, "xdu -p alice failed: {e}");
    assert_eq!(find_count(&index, &[]), 1);
    assert_eq!(find_count(&index, &["-u", "alice"]), 1);

    // An absent partition name is rejected before crawling.
    let index2 = tmp.path().join("index2");
    let (_o2, e2, ok2) = run_xdu(&[
        "--apparent-size",
        "-o",
        index2.to_str().unwrap(),
        "-p",
        "ghost",
        source.to_str().unwrap(),
    ]);
    assert!(!ok2, "xdu should fail for an absent partition");
    assert!(
        e2.contains("Partition 'ghost' not found"),
        "stderr should name the missing partition, got: {e2}"
    );
}

// =============================================================================
// Size modes: apparent-size is exact; block-rounded rounds up
// =============================================================================

#[test]
fn test_size_modes() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");

    create_test_file(&source.join("p/file.bin"), 100).unwrap();

    // Apparent size is exact.
    let idx_apparent = tmp.path().join("apparent");
    build_index(&source, &idx_apparent);
    let (out, _e, ok) = common::run_find(&["-i", idx_apparent.to_str().unwrap(), "-f", "size"]);
    assert!(ok);
    assert_eq!(parse_first_size(&out), 100);

    // Block-rounded: 100 bytes rounds up to a full 4096-byte block.
    let idx_rounded = tmp.path().join("rounded");
    let (_o, e, ok) = run_xdu(&[
        "-k",
        "4096",
        "-o",
        idx_rounded.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(ok, "xdu -k 4096 failed: {e}");
    let (out, _e, ok) = common::run_find(&["-i", idx_rounded.to_str().unwrap(), "-f", "size"]);
    assert!(ok);
    assert_eq!(parse_first_size(&out), 4096);
}

// =============================================================================
// An empty tree fails loud with a clear diagnostic
// =============================================================================

#[test]
fn test_empty_tree_fails_with_no_partitions() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    fs::create_dir_all(&source).unwrap();

    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(!ok, "empty tree should not succeed");
    assert!(
        e.contains("No partitions found"),
        "stderr should explain the empty tree, got: {e}"
    );
}

// =============================================================================
// Re-indexing a shrunken tree drops stale rows (finalize prunes stale chunks)
// =============================================================================

#[test]
fn test_reindex_prunes_stale_rows() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        create_test_file(&source.join("p").join(name), 100).unwrap();
    }

    // Small buffsize => several chunks (ceil(5/2) = 3).
    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-B",
        "2",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(ok, "initial index failed: {e}");
    assert_eq!(find_count(&index, &[]), 5);
    assert!(count_chunks(&index, "p") >= 2);

    // Shrink the tree, then re-index the same directory.
    for name in ["c.txt", "d.txt", "e.txt"] {
        fs::remove_file(source.join("p").join(name)).unwrap();
    }
    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-B",
        "2",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(ok, "re-index failed: {e}");

    assert_eq!(find_count(&index, &[]), 2, "stale rows were not pruned");
    assert_eq!(count_chunks(&index, "p"), 1, "stale chunks were not pruned");
    assert_eq!(count_partials(&index), 0);
}

// =============================================================================
// A successful crawl leaves no *.partial files behind
// =============================================================================

#[test]
fn test_no_partial_files_after_success() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("alice/f1.txt"), 100).unwrap();
    create_test_file(&source.join("bob/f2.txt"), 100).unwrap();
    create_test_file(&source.join("loose.txt"), 100).unwrap();

    build_index(&source, &index);

    assert_eq!(find_count(&index, &[]), 3);
    assert_eq!(count_partials(&index), 0, "found leftover .partial files");
}

// =============================================================================
// A real __root__ subdirectory collides with the reserved partition and is rejected
// =============================================================================

#[test]
fn test_reserved_root_partition_name_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");

    // A real top-level subdirectory of the reserved name, alongside a loose file
    // that would create the synthetic __root__ partition: both would write chunk
    // 000000 into the same directory.
    create_test_file(&source.join("__root__/inner.txt"), 100).unwrap();
    create_test_file(&source.join("loose.txt"), 100).unwrap();
    create_test_file(&source.join("p/f.txt"), 100).unwrap();

    // Serialized (-j 1) the two work items would still collide via finalize's prune.
    for jobs in ["4", "1"] {
        let index = tmp.path().join(format!("index-j{jobs}"));
        let (_o, e, ok) = run_xdu(&[
            "--apparent-size",
            "-j",
            jobs,
            "-o",
            index.to_str().unwrap(),
            source.to_str().unwrap(),
        ]);

        assert!(!ok, "a __root__ collision must fail the run (-j {jobs})");
        assert!(
            e.contains("__root__"),
            "stderr must name the colliding partition (-j {jobs}), got: {e}"
        );
        // Rejected before any crawling: nothing was written to the index.
        assert!(
            !index.join(COMPLETION_MARKER).exists(),
            "a rejected run must not be marked complete"
        );
        assert_eq!(count_chunks(&index, "p"), 0);
        assert_eq!(count_partials(&index), 0);
    }
}

// =============================================================================
// A top-level .xdu-complete directory would land on the marker path and is rejected
// =============================================================================

#[test]
fn test_reserved_marker_name_is_rejected_and_leaves_the_outdir_usable() {
    let tmp = TempDir::new().unwrap();
    let bad = tmp.path().join("bad");
    let good = tmp.path().join("good");
    let index = tmp.path().join("index");

    // A top-level source directory named exactly like the completion marker. Crawled as
    // a partition it becomes a *directory* at the marker path, so this run cannot attest
    // itself and no later run — from any source tree — can clear the marker again.
    create_test_file(&bad.join(".xdu-complete/inner.txt"), 100).unwrap();
    create_test_file(&bad.join("p/f.txt"), 100).unwrap();

    create_test_file(&good.join("p/f1.txt"), 100).unwrap();
    create_test_file(&good.join("q/f2.txt"), 100).unwrap();

    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        bad.to_str().unwrap(),
    ]);
    assert!(!ok, "a completion-marker name collision must fail the run");
    assert!(
        e.contains(COMPLETION_MARKER) && e.contains("reserved"),
        "stderr must name the reserved entry and say what claims it, got: {e}"
    );

    // Rejected in pre-flight: nothing was indexed and the marker path is still free.
    assert_eq!(count_chunks(&index, "p"), 0);
    assert_eq!(count_partials(&index), 0);
    assert!(
        !index.join(COMPLETION_MARKER).exists(),
        "a rejected run must leave the marker path unoccupied"
    );

    // The outdir stays usable — an unrelated run completes and attests itself, which is
    // exactly what an unguarded collision made permanently impossible.
    build_index(&good, &index);
    assert!(
        index.join(COMPLETION_MARKER).is_file(),
        "the marker must be a plain file a later run can clear"
    );
    assert_eq!(find_count(&index, &[]), 2);
}

// =============================================================================
// The completion marker attests to a whole run: written on success, gone on failure
// =============================================================================

#[test]
fn test_completion_marker_written_on_success_and_cleared_on_failure() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("p/f1.txt"), 100).unwrap();
    create_test_file(&source.join("q/f2.txt"), 100).unwrap();

    build_index(&source, &index);

    let marker = index.join(COMPLETION_MARKER);
    assert!(
        marker.exists(),
        "a successful crawl must write the completion marker"
    );
    let body = fs::read_to_string(&marker).unwrap();
    assert!(
        body.contains("files=2"),
        "marker should record the run totals, got: {body}"
    );
    assert_eq!(find_count(&index, &[]), 2);
    assert_eq!(count_partials(&index), 0);

    // The marker is a top-level dotfile, never a partition: the readers still see
    // exactly the two indexed files.
    assert_eq!(find_count(&index, &["-u", "p"]), 1);

    // Sabotage one partition's output — a regular file where its directory belongs
    // makes that driver fail when it flushes.
    fs::remove_dir_all(index.join("p")).unwrap();
    fs::write(index.join("p"), b"not a directory").unwrap();

    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);

    assert!(!ok, "a driver failure must fail the run, stderr: {e}");
    assert!(
        !marker.exists(),
        "a failed run must not leave the previous run's completion marker behind"
    );
}

// =============================================================================
// A run rejected before it writes leaves a complete index's marker intact
// =============================================================================

#[test]
fn test_rejected_run_leaves_existing_marker_intact() {
    let tmp = TempDir::new().unwrap();
    let good = tmp.path().join("good");
    let index = tmp.path().join("index");

    create_test_file(&good.join("p/f1.txt"), 100).unwrap();
    create_test_file(&good.join("p/f2.txt"), 100).unwrap();

    build_index(&good, &index);

    let marker = index.join(COMPLETION_MARKER);
    let attestation = fs::read_to_string(&marker).expect("the initial run must be marked complete");

    // Each leg re-runs against the same index with a source that xdu rejects during
    // pre-flight, before it touches the index. The attestation describes an index that
    // was not rewritten, so it must survive byte-for-byte.
    let assert_intact = |leg: &str| {
        assert_eq!(
            fs::read_to_string(&marker).ok().as_deref(),
            Some(attestation.as_str()),
            "a run rejected in pre-flight must leave the marker untouched ({leg})"
        );
        assert_eq!(
            find_count(&index, &[]),
            2,
            "the pre-existing index must still be queryable ({leg})"
        );
    };

    // Leg 1: an empty source tree — nothing to index.
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        empty.to_str().unwrap(),
    ]);
    assert!(!ok, "an empty tree must fail the run");
    assert!(e.contains("No partitions found"), "got: {e}");
    assert_intact("empty tree");

    // Leg 2: a real top-level directory using the reserved partition name.
    let reserved = tmp.path().join("reserved");
    create_test_file(&reserved.join("__root__/inner.txt"), 100).unwrap();
    create_test_file(&reserved.join("p/f.txt"), 100).unwrap();
    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        reserved.to_str().unwrap(),
    ]);
    assert!(!ok, "a __root__ collision must fail the run");
    assert!(e.contains("reserved"), "got: {e}");
    assert_intact("reserved __root__ name");

    // Leg 3: an unreadable source root — the top-level enumeration itself fails.
    // Root bypasses permission bits, so this leg cannot be reproduced as root.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping the unreadable-source leg: running as root bypasses permissions");
    } else {
        let locked = tmp.path().join("locked");
        create_test_file(&locked.join("p/f.txt"), 100).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let (_o, e, ok) = run_xdu(&[
            "--apparent-size",
            "-o",
            index.to_str().unwrap(),
            locked.to_str().unwrap(),
        ]);

        // Restore perms before asserting so the TempDir can always be cleaned up.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(!ok, "an unreadable source root must fail the run");
        // Canonicalizing the root only lstats it, so the failure lands on the top-level
        // enumeration — the rejection site this leg exists to cover.
        assert!(
            e.contains("Failed to read directory"),
            "stderr must explain the unreadable source, got: {e}"
        );
        assert_intact("unreadable source root");
    }

    // The fail-safe still holds below the clear: a run that gets past pre-flight and
    // then fails mid-crawl must strip the attestation it can no longer support.
    fs::remove_dir_all(index.join("p")).unwrap();
    fs::write(index.join("p"), b"not a directory").unwrap();
    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        good.to_str().unwrap(),
    ]);
    assert!(!ok, "a driver failure must fail the run, stderr: {e}");
    assert!(
        !marker.exists(),
        "a run that started writing and then failed must leave the index unattested"
    );
}

// =============================================================================
// A markerless index refuses: readers demand a version, they do not read blind
// =============================================================================

#[test]
fn test_reader_refuses_markerless_index() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("p/f1.txt"), 100).unwrap();
    create_test_file(&source.join("p/f2.txt"), 100).unwrap();

    build_index(&source, &index);

    // A complete index is quiet.
    let (out, err, ok) = common::run_find(&["-i", index.to_str().unwrap(), "--count"]);
    assert!(ok);
    assert_eq!(out.trim(), "2");
    assert!(
        !err.contains("completion marker"),
        "a complete index must not warn: {err}"
    );

    // Indexes built before versioning have no marker; without a version there is no
    // layout to trust, so the reader refuses and directs a re-index instead of
    // warning and carrying on.
    fs::remove_file(index.join(COMPLETION_MARKER)).unwrap();

    let (out, err, ok) = common::run_find(&["-i", index.to_str().unwrap(), "--count"]);
    assert!(!ok, "a markerless index must refuse: {err}");
    assert!(
        out.trim().is_empty(),
        "a refusal must print no rows: {out:?}"
    );
    assert!(
        err.contains("format version") && err.contains("re-index"),
        "a refusal must name the cause and the remedy, got: {err}"
    );
    // Diagnostics stay off stdout so a piped count is still just a number.
    assert!(!out.contains("version"));
}

// =============================================================================
// A loose top-level symlink is not a root file: no empty __root__ partition
// =============================================================================

#[test]
fn test_loose_symlink_does_not_create_root_partition() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("p/real.txt"), 100).unwrap();
    // The walk never indexes symlinks, so a loose one has nothing to contribute.
    symlink(source.join("p/real.txt"), source.join("link.txt")).unwrap();

    build_index(&source, &index);

    assert_eq!(find_count(&index, &[]), 1);
    assert!(
        !index.join("__root__").exists(),
        "a loose symlink must not spawn an empty __root__ partition"
    );
}

// =============================================================================
// A non-UTF-8 path is indexed lossily, but counted and reported (never fatal)
// =============================================================================

#[test]
fn test_non_utf8_path_is_counted_and_reported() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("p/ok.txt"), 100).unwrap();

    // Filesystems that enforce UTF-8 filenames (APFS/HFS+) reject this name outright;
    // where raw bytes are allowed (ext4, XFS, Lustre) the warning path is exercised.
    let bad = source.join("p").join(OsStr::from_bytes(b"bad\xffname.txt"));
    if create_test_file(&bad, 50).is_err() {
        eprintln!("skipping: this filesystem rejects non-UTF-8 filenames");
        return;
    }

    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);

    assert!(ok, "a non-UTF-8 path must not fail the run, stderr: {e}");
    // Both files are indexed; the lossy one just cannot round-trip.
    assert_eq!(find_count(&index, &[]), 2);
    assert!(
        e.contains("non-UTF-8"),
        "stderr must report the lossy path, got: {e}"
    );
    assert!(
        index.join(COMPLETION_MARKER).exists(),
        "lossy paths are counted, not fatal — the run still completes"
    );
}

// =============================================================================
// Symlinks are excluded; only the regular file is indexed
// =============================================================================

#[test]
fn test_symlinks_excluded() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("p/real.txt"), 100).unwrap();
    symlink(source.join("p/real.txt"), source.join("p/link.txt")).unwrap();

    build_index(&source, &index);

    // Only the regular file is counted; the symlink is skipped.
    assert_eq!(find_count(&index, &[]), 1);
    let paths = find_paths(&index);
    assert!(paths.iter().any(|p| p.ends_with("real.txt")));
    assert!(!paths.iter().any(|p| p.ends_with("link.txt")));
}

// =============================================================================
// Determinism: two independent crawls of the same tree agree exactly
// =============================================================================

#[test]
fn test_crawl_is_deterministic() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");

    create_test_file(&source.join("alice/f1.txt"), 100).unwrap();
    create_test_file(&source.join("alice/f2.txt"), 200).unwrap();
    create_test_file(&source.join("bob/data.bin"), 500).unwrap();
    create_test_file(&source.join("charlie/notes.md"), 150).unwrap();
    create_test_file(&source.join("loose.txt"), 50).unwrap();

    let index1 = tmp.path().join("index1");
    let index2 = tmp.path().join("index2");
    build_index(&source, &index1);
    build_index(&source, &index2);

    assert_eq!(find_count(&index1, &[]), 5);
    assert_eq!(find_count(&index2, &[]), 5);
    assert_eq!(find_paths(&index1), find_paths(&index2));
}

// =============================================================================
// Buffsize chunking: a small -B splits a partition into multiple chunks
// =============================================================================

#[test]
fn test_buffsize_chunking() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        create_test_file(&source.join("p").join(name), 100).unwrap();
    }

    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-B",
        "2",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(ok, "chunked index failed: {e}");

    // All five files are present despite chunking...
    assert_eq!(find_count(&index, &[]), 5);
    // ...and they landed across more than one chunk file.
    assert!(
        count_chunks(&index, "p") >= 2,
        "expected multiple chunks with -B 2, got {}",
        count_chunks(&index, "p")
    );
    assert_eq!(count_partials(&index), 0);
}

// =============================================================================
// An unreadable subtree fails the run loud by default (the headline correctness fix)
// =============================================================================

#[test]
fn test_unreadable_subtree_fails_loud_by_default() {
    // Root bypasses permission bits, so this scenario cannot be reproduced as root.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: running as root bypasses permission checks");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("data/readable.txt"), 100).unwrap();
    create_test_file(&source.join("data/secret/hidden.txt"), 100).unwrap();

    let secret = source.join("data/secret");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();

    let (_out, err, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);

    // Restore perms before asserting so the TempDir can always be cleaned up.
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!ok, "crawl must exit non-zero on an unreadable subtree");
    assert!(
        err.contains("secret"),
        "stderr must name the unreadable directory, got: {err}"
    );
    // The reachable file was still indexed; the hidden subtree was omitted. The failed
    // run wrote no marker, so the unattested index refuses until it is rebuilt cleanly.
    let (_out, err, ok) =
        common::run_find(&["-i", index.to_str().unwrap(), "-u", "data", "--count"]);
    assert!(!ok, "the unattested index must refuse: {err}");
    assert!(
        err.contains("format version"),
        "the refusal must name the cause, got: {err}"
    );
}

// =============================================================================
// --allow-errors downgrades the hard error to a warning and exits 0
// =============================================================================

#[test]
fn test_unreadable_subtree_allow_errors_continues() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: running as root bypasses permission checks");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("data/readable.txt"), 100).unwrap();
    create_test_file(&source.join("data/secret/hidden.txt"), 100).unwrap();

    let secret = source.join("data/secret");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();

    let (_out, err, ok) = run_xdu(&[
        "--apparent-size",
        "--allow-errors",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);

    fs::set_permissions(&secret, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(
        ok,
        "with --allow-errors the crawl must exit 0, stderr: {err}"
    );
    // The error is still reported (a non-zero count) and reachable files still indexed.
    assert!(
        err.contains("secret"),
        "stderr should still report the skipped path: {err}"
    );
    assert!(
        err.contains("errors"),
        "summary should still report the error count: {err}"
    );
    assert_eq!(find_count(&index, &["-u", "data"]), 1);

    // The run was marked complete, but the marker records what it skipped — so a reader must
    // pass that on, on stderr only, leaving a piped count as just a number.
    let (out, read_err, ok) = common::run_find(&["-i", index.to_str().unwrap(), "--count"]);
    assert!(ok, "an allow-errors index must stay queryable: {read_err}");
    assert_eq!(out.trim(), "1", "stdout carries the count and nothing else");
    assert!(
        read_err.contains("--allow-errors"),
        "the reader should name the flag that licensed the gap: {read_err}"
    );
    assert!(!out.contains("warning"), "stdout must stay pipeable: {out}");
}

// =============================================================================
// A marker recording tolerated errors makes every reader warn, without changing results
// =============================================================================

#[test]
fn test_reader_warns_on_marker_recording_tolerated_errors() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("p/keep.txt"), 100).unwrap();
    create_test_file(&source.join("p/target.log"), 100).unwrap();

    build_index(&source, &index);

    // A clean run records errors=0, which is nothing to report.
    let (out, err, ok) = common::run_find(&["-i", index.to_str().unwrap(), "--count"]);
    assert!(ok);
    assert_eq!(out.trim(), "2");
    assert!(
        !err.contains("tolerated"),
        "a clean index must be quiet: {err}"
    );

    // Rewrite the marker body as an --allow-errors run would have left it. Editing the marker
    // rather than provoking a real permission error keeps this case runnable as root.
    let marker = index.join(COMPLETION_MARKER);
    let body = fs::read_to_string(&marker)
        .unwrap()
        .replace("errors=0", "errors=2");
    assert!(
        body.contains("errors=2"),
        "marker body shape changed: {body}"
    );
    fs::write(&marker, &body).unwrap();

    let (out, err, ok) = common::run_find(&["-i", index.to_str().unwrap(), "--count"]);
    assert!(ok, "the warning must not break the query: {err}");
    assert_eq!(out.trim(), "2", "results are unchanged by the warning");
    assert!(
        err.contains("2 tolerated error(s)"),
        "stderr should report the recorded count: {err}"
    );
    assert!(!out.contains("warning"), "stdout must stay pipeable: {out}");

    // xdu-rm is the tool this matters most to: it warns, and a dry run still lists its
    // target on stdout and deletes nothing.
    let (out, err, ok) = common::run_rm(&[
        "-i",
        index.to_str().unwrap(),
        "-p",
        "*.log",
        "--dry-run",
        "--force",
    ]);
    assert!(ok, "xdu-rm --dry-run should succeed: {err}");
    assert!(
        err.contains("2 tolerated error(s)"),
        "xdu-rm must warn before anything is unlinked: {err}"
    );
    assert!(
        out.contains("target.log"),
        "the dry run should still list its target: {out}"
    );
    assert!(
        source.join("p/target.log").exists(),
        "a dry run must delete nothing"
    );
    assert!(source.join("p/keep.txt").exists());
}

// =============================================================================
// A read error is survived, not fatal on the spot: every partition is still
// walked and finalized, and only the run as a whole fails
// =============================================================================

#[test]
fn test_unreadable_path_does_not_stop_sibling_partitions() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: running as root bypasses permission checks");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("alpha/readable.txt"), 100).unwrap();
    create_test_file(&source.join("alpha/locked/hidden.txt"), 100).unwrap();
    create_test_file(&source.join("beta/b.txt"), 100).unwrap();

    let locked = source.join("alpha/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let (_o, err, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);

    // Restore perms before asserting so the TempDir can always be cleaned up.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!ok, "an unreadable path must fail the run");
    assert!(
        err.contains("locked"),
        "stderr must name the unreadable directory, got: {err}"
    );

    // The erroring partition was walked to the end and finalized anyway...
    assert!(
        count_chunks(&index, "alpha") >= 1,
        "the erroring partition must still be finalized"
    );
    // ...and its sibling was indexed rather than abandoned.
    assert!(
        count_chunks(&index, "beta") >= 1,
        "the sibling partition must still be indexed"
    );
    assert_eq!(count_partials(&index), 0);
    // Row counts are unassertable here: the failed run is unattested by design, and an
    // unattested index refuses until a clean run attests it.
    let (_out, err, ok) = common::run_find(&["-i", index.to_str().unwrap(), "--count"]);
    assert!(!ok, "the unattested index must refuse: {err}");
    assert!(
        err.contains("format version"),
        "the refusal must name the cause, got: {err}"
    );
    assert!(
        !index.join(COMPLETION_MARKER).exists(),
        "a run that failed on a read error must not be marked complete"
    );
}

// =============================================================================
// A write failure stops the run: partitions still queued go unindexed
// =============================================================================

/// The drain order this asserts on is a consequence of two crawl properties:
/// `build_work_queue` sorts partitions ascending, and
/// `num_drivers = jobs.min(num_items).max(1)` — so `-j 1` means a single driver takes
/// p1, p2, p3, p4 in that order, and the failure on p2 is reached with p3/p4 still queued.
#[test]
fn test_write_failure_abandons_queued_partitions() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    for partition in ["p1", "p2", "p3", "p4"] {
        create_test_file(&source.join(partition).join("f.txt"), 100).unwrap();
    }

    // A regular file where p2's partition directory belongs: that driver fails when it
    // flushes the partition's first chunk.
    fs::create_dir_all(&index).unwrap();
    fs::write(index.join("p2"), b"not a directory").unwrap();

    let (_o, e, ok) = run_xdu(&[
        "--apparent-size",
        "-j",
        "1",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);

    assert!(!ok, "a write failure must fail the run, stderr: {e}");

    // The partition drained before the failure is complete on disk...
    assert_eq!(count_chunks(&index, "p1"), 1);
    // ...and the two still queued behind it were never started. Row counts are
    // unassertable: the failed run is unattested, so the index refuses until rebuilt.
    let (_out, err, ok) = common::run_find(&["-i", index.to_str().unwrap(), "--count"]);
    assert!(!ok, "the unattested index must refuse: {err}");
    assert!(
        err.contains("format version"),
        "the refusal must name the cause, got: {err}"
    );
    // ...and the two still queued behind it were never started.
    assert!(
        !index.join("p3").exists(),
        "a queued partition must go unindexed after a write failure"
    );
    assert!(!index.join("p4").exists());
    assert!(
        !index.join(COMPLETION_MARKER).exists(),
        "a run that failed on a write must not be marked complete"
    );
}

// =============================================================================
// Non-TTY stderr is a timestamped, severity-tagged log; stdout stays clean
// =============================================================================

/// True when the line opens with `<UTC-stamp> <LEVEL> `: a `YYYY-MM-DDTHH:MM:SSZ`
/// stamp plus one of the three severity tags. Structural only — the contract is the
/// shape, and the exact clock value is unassertable.
fn is_log_record(line: &str) -> bool {
    let mut parts = line.splitn(3, ' ');
    let (Some(stamp), Some(level), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let b = stamp.as_bytes();
    stamp.len() == 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'Z'
        && stamp
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'-' | b'T' | b':' | b'Z'))
        && matches!(level, "INFO" | "WARN" | "ERROR")
}

#[test]
fn test_non_tty_stderr_is_timestamped_log_records() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");

    create_test_file(&source.join("alice/f1.txt"), 100).unwrap();
    create_test_file(&source.join("bob/f2.txt"), 200).unwrap();

    // Captured pipes are not a TTY, so this drives the log path.
    let (out, err, ok) = run_xdu(&[
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(ok, "xdu build failed: {err}");
    assert!(
        out.is_empty(),
        "stdout must stay clean and pipeable, got: {out:?}"
    );

    let lines: Vec<&str> = err.lines().collect();
    assert!(!lines.is_empty(), "the run must log something: {err:?}");
    for line in &lines {
        assert!(is_log_record(line), "every line is one record: {line:?}");
    }

    // The log alone reconstructs the run: start with arguments, per-partition
    // completions with counts, the marker verdict, and the final summary.
    assert!(
        err.contains("Indexing "),
        "missing run-start record: {err:?}"
    );
    assert!(err.contains("jobs="), "run-start must state jobs: {err:?}");
    assert!(
        err.contains("size=apparent-size"),
        "run-start must state the size mode: {err:?}"
    );
    assert!(
        err.contains("Finished alice"),
        "missing per-partition record: {err:?}"
    );
    assert!(
        err.contains("Finished bob"),
        "missing per-partition record: {err:?}"
    );
    assert!(
        err.contains("Completed "),
        "missing summary record: {err:?}"
    );
    assert!(
        err.contains("Marker ") && err.contains(COMPLETION_MARKER) && err.contains("written"),
        "missing marker verdict record: {err:?}"
    );
    assert!(
        index.join(COMPLETION_MARKER).exists(),
        "the attested run must leave its marker"
    );
}

#[test]
fn test_failing_run_logs_error_record_without_marker() {
    let tmp = TempDir::new().unwrap();
    let index = tmp.path().join("index");
    let missing = tmp.path().join("missing");

    let (_out, err, ok) = run_xdu(&["-o", index.to_str().unwrap(), missing.to_str().unwrap()]);
    assert!(!ok, "indexing a missing directory must fail");

    // The failure leaves exactly the timestamped record: with the runtime's own
    // `Error:`/`Caused by:` trailer suppressed, every stderr line keeps the shape,
    // the way the success-path test already demands.
    let lines: Vec<&str> = err.lines().collect();
    assert!(
        !lines.is_empty(),
        "the failure must leave a record: {err:?}"
    );
    for line in &lines {
        assert!(is_log_record(line), "every line is one record: {line:?}");
    }
    assert!(
        err.contains("ERROR"),
        "the failure must leave a timestamped record: {err:?}"
    );
    assert!(
        err.contains("missing"),
        "the record must name what failed: {err:?}"
    );
    assert!(
        !index.join(COMPLETION_MARKER).exists(),
        "a failed run must not be marked complete"
    );
}

// =============================================================================
// Snapshot directories: skipped by default, walked with --include-snapshots
// =============================================================================

/// A tree with GPFS (.snapshots) and NetApp-style (.snapshot) copies at the root, in a
/// partition, and deeper; a ZFS-style .zfs that only --snapshot-dir skips; a look-alike name
/// that must not be skipped; and one loose file. Nine files, four outside any default
/// snapshot directory.
fn snapshot_tree(source: &std::path::Path) {
    for (rel, size) in [
        ("loose.txt", 10),
        ("alice/f.txt", 100),
        ("alice/.snapshotsx/h.txt", 200),
        ("alice/.zfs/snapshot/s1/f.txt", 100),
        ("alice/.snapshots/@GMT-1/f.txt", 100),
        ("alice/sub/.snapshots/@GMT-1/g.txt", 300),
        (".snapshots/@GMT-1/alice/f.txt", 100),
        ("alice/sub/.snapshot/hourly.0/g.txt", 300),
        (".snapshot/hourly.0/alice/f.txt", 100),
    ] {
        create_test_file(&source.join(rel), size).unwrap();
    }
}

fn xdu_into(source: &std::path::Path, index: &std::path::Path, extra: &[&str]) -> (String, bool) {
    let mut args = vec![
        "--apparent-size",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    let (_out, err, ok) = run_xdu(&args);
    (err, ok)
}

#[test]
fn test_snapshots_skipped_by_default() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    snapshot_tree(&source);

    for depth in ["1", "2"] {
        let index = tmp.path().join(format!("index-{depth}"));
        let (err, ok) = xdu_into(&source, &index, &["--split-depth", depth]);
        assert!(ok, "xdu failed: {err}");
        let paths = find_paths(&index);
        assert_eq!(paths.len(), 4, "{paths:?}");
        assert!(
            !paths
                .iter()
                .any(|p| p.contains("/.snapshots/") || p.contains("/.snapshot/")),
            "{paths:?}"
        );
        assert!(paths.iter().any(|p| p.ends_with(".snapshotsx/h.txt")));
        // No partition was made for a snapshot directory, at the top or below it.
        for dir in [
            ".snapshots",
            ".snapshot",
            "alice/.snapshots",
            "alice/sub/.snapshot",
        ] {
            assert!(!index.join(dir).exists(), "{dir}");
        }
    }

    // A crawl root inside a snapshot, as when indexing one snapshot to diff it against
    // another, is walked: only snapshot directories below the root are skipped.
    for root in [".snapshots/@GMT-1", ".snapshot/hourly.0"] {
        let index = tmp.path().join(format!("index-{}", root.replace('/', "_")));
        let (err, ok) = xdu_into(&source.join(root), &index, &[]);
        assert!(ok, "xdu failed: {err}");
        assert_eq!(find_count(&index, &[]), 1, "{root}");
    }
}

#[test]
fn test_snapshot_dir_adds_a_name() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    snapshot_tree(&source);

    let index = tmp.path().join("index");
    let (err, ok) = xdu_into(
        &source,
        &index,
        &["--split-depth", "2", "--snapshot-dir", ".zfs"],
    );
    assert!(ok, "xdu failed: {err}");
    let paths = find_paths(&index);
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert!(!paths.iter().any(|p| p.contains("/.zfs/")), "{paths:?}");
    assert!(!index.join("alice/.zfs").exists());
    // The run states the list it skipped.
    assert!(err.contains("skip=.snapshot,.snapshots,.zfs"), "{err}");

    // The flag names one directory, literally, and means nothing beside --include-snapshots.
    for extra in [
        &["--snapshot-dir", "a/b"][..],
        &["--snapshot-dir", ".snap*"][..],
        &["--snapshot-dir", ".zfs", "--include-snapshots"][..],
    ] {
        let (err, ok) = xdu_into(&source, &tmp.path().join("refused"), extra);
        assert!(!ok, "{extra:?} was accepted: {err}");
    }
}

#[test]
fn test_include_snapshots_indexes_them() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    snapshot_tree(&source);

    let (err, ok) = xdu_into(&source, &index, &["--include-snapshots"]);
    assert!(ok, "xdu failed: {err}");
    assert_eq!(find_count(&index, &[]), 9);
    assert_eq!(find_count(&index, &["-u", ".snapshots"]), 1);
    assert_eq!(find_count(&index, &["-u", ".snapshot"]), 1);
}

#[test]
fn test_partition_run_keeps_the_index_snapshot_setting() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    snapshot_tree(&source);

    let (err, ok) = xdu_into(&source, &index, &[]);
    assert!(ok, "xdu failed: {err}");

    for extra in [
        &["-p", "alice", "--include-snapshots"][..],
        &["-p", "alice", "--snapshot-dir", ".zfs"][..],
    ] {
        let (err, ok) = xdu_into(&source, &index, extra);
        assert!(!ok, "{extra:?} was accepted");
        assert!(
            err.contains("built skipping snapshot directories: .snapshot, .snapshots"),
            "{err}"
        );
    }

    for name in [".snapshots", ".snapshot", "alice/sub/.snapshot"] {
        let (err, ok) = xdu_into(&source, &index, &["-p", name]);
        assert!(!ok, "{name} was accepted");
        assert!(err.contains("--include-snapshots"), "{err}");
    }

    let (err, ok) = xdu_into(&source, &index, &["-p", "alice"]);
    assert!(ok, "xdu failed: {err}");
    assert_eq!(find_count(&index, &[]), 4);

    // A full run may change the setting.
    let (err, ok) = xdu_into(&source, &index, &["--include-snapshots"]);
    assert!(ok, "xdu failed: {err}");
    assert_eq!(find_count(&index, &[]), 9);
}

/// An index built before the list existed skipped .snapshots alone, so a partition run under
/// today's defaults, which also skip .snapshot, would mix the two rules in one index.
#[test]
fn test_partition_run_refuses_an_index_from_the_older_snapshot_rule() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    snapshot_tree(&source);

    let (err, ok) = xdu_into(&source, &index, &[]);
    assert!(ok, "xdu failed: {err}");
    let manifest = index.join("_xdu.json");
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest).unwrap()).unwrap();
    let fields = v.as_object_mut().unwrap();
    assert!(fields.remove("snapshot_dirs").is_some());
    fields.insert("include_snapshots".into(), serde_json::Value::Bool(false));
    std::fs::write(&manifest, v.to_string()).unwrap();

    let (err, ok) = xdu_into(&source, &index, &["-p", "alice"]);
    assert!(!ok);
    assert!(err.contains("snapshot directories: .snapshots;"), "{err}");

    // A full run rewrites the manifest with the list.
    let (err, ok) = xdu_into(&source, &index, &[]);
    assert!(ok, "xdu failed: {err}");
    let text = std::fs::read_to_string(&manifest).unwrap();
    assert!(text.contains(r#""snapshot_dirs""#), "{text}");
    assert!(!text.contains("include_snapshots"), "{text}");
}

/// Mode bits of a path, setuid, setgid and sticky included.
fn mode_of(path: &std::path::Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn set_mode(path: &std::path::Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Give `dir` one of this process's supplementary groups when the filesystem allows it, so the
/// group the index copies differs from the one it would get anyway. Returns the gid it holds.
fn give_another_group(dir: &std::path::Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    let own = fs::metadata(dir).unwrap().gid();
    let mut groups = vec![0 as libc::gid_t; 64];
    // SAFETY: the buffer holds 64 gids and getgroups writes at most that many.
    let n = unsafe { libc::getgroups(64, groups.as_mut_ptr()) };
    for &g in groups.iter().take(n.max(0) as usize) {
        if g != own && std::os::unix::fs::chown(dir, None, Some(g)).is_ok() {
            return g;
        }
    }
    own
}

/// A source tree of three partitions whose access differs, plus a nested split point and a
/// loose file. Returns the gid `a` holds.
fn access_tree(source: &std::path::Path) -> u32 {
    for d in ["a", "b", "c", "p/q"] {
        fs::create_dir_all(source.join(d)).unwrap();
    }
    for f in ["a/1", "b/2", "c/3", "p/4", "p/q/5", "loose"] {
        create_test_file(&source.join(f), 10).unwrap();
    }
    let a_gid = give_another_group(&source.join("a"));
    set_mode(&source.join("a"), 0o750);
    set_mode(&source.join("b"), 0o705);
    set_mode(&source.join("c"), 0o2770);
    set_mode(&source.join("p/q"), 0o750);
    a_gid
}

/// Run xdu under `umask`, so a test does not depend on the one it inherited.
fn run_xdu_umask(umask: u32, args: &[&str]) -> (String, bool) {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(common::binary_path("xdu"));
    cmd.args(args);
    // SAFETY: umask is async-signal-safe and cannot fail.
    unsafe {
        cmd.pre_exec(move || {
            libc::umask(umask as libc::mode_t);
            Ok(())
        });
    }
    let out = cmd.output().expect("failed to spawn xdu");
    (
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.success(),
    )
}

/// The entries of a path's POSIX access ACL as (tag, perm, id), or none without one.
#[cfg(target_os = "linux")]
fn acl_of(path: &std::path::Path) -> Vec<(u16, u16, u32)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut buf = vec![0u8; 512];
    // SAFETY: both strings are NUL-terminated and `buf` is valid for its length.
    let n = unsafe {
        libc::getxattr(
            c.as_ptr(),
            c"system.posix_acl_access".as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        return Vec::new();
    }
    buf[4..n as usize]
        .chunks(8)
        .map(|e| {
            (
                u16::from_le_bytes([e[0], e[1]]),
                u16::from_le_bytes([e[2], e[3]]),
                u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            )
        })
        .collect()
}

/// The ACL mode: each partition directory keeps the crawler's group, so no source group is
/// charged for it, and grants the source's group and the admin group by named entries. The
/// admin group reaches the index root and `__root__` too. Everything the index holds follows
/// the umask of a crawler other than root.
#[cfg(target_os = "linux")]
#[test]
fn test_mirror_permissions_acl_grants_by_named_entries() {
    use std::os::unix::fs::MetadataExt;
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    let a_gid = access_tree(&source);
    // SAFETY: getegid cannot fail.
    let crawler_gid = unsafe { libc::getegid() };
    let admin = crawler_gid.to_string();

    let (err, ok) = run_xdu_umask(
        0o022,
        &[
            "--apparent-size",
            "--mirror-permissions",
            "--admin-group",
            &admin,
            "--split",
            "p/q",
            "-o",
            index.to_str().unwrap(),
            source.to_str().unwrap(),
        ],
    );
    if !ok && err.contains("needs POSIX ACLs") {
        eprintln!("skipped: no POSIX ACLs on {}", tmp.path().display());
        return;
    }
    assert!(ok, "xdu failed: {err}");
    assert!(err.contains("mirror-permissions=acl"), "{err}");
    assert_eq!(find_count(&index, &[]), 6);

    // The named group entries, merged where the source's group is the admin group.
    let group_entries = |dir: &str| -> Vec<(u16, u32)> {
        acl_of(&index.join(dir))
            .into_iter()
            .filter(|e| e.0 == 0x08)
            .map(|e| (e.1, e.2))
            .collect()
    };
    let mut want_a = vec![(0o5, a_gid), (0o5, crawler_gid)];
    want_a.sort_by_key(|e| e.1);
    want_a.dedup();
    assert_eq!(group_entries("a"), want_a);
    assert_eq!(
        fs::metadata(index.join("a")).unwrap().gid(),
        crawler_gid,
        "the directory keeps the crawler's group"
    );
    assert_eq!(
        mode_of(&index.join("a")),
        0o750,
        "the group bits show the mask"
    );
    assert_eq!(mode_of(&index.join("b")), 0o755);
    assert_eq!(
        mode_of(&index.join("c")),
        0o750,
        "group write and setgid are not copied"
    );
    for dir in ["__root__", ""] {
        assert_eq!(group_entries(dir), vec![(0o5, crawler_gid)], "{dir:?}");
    }
    assert_eq!(mode_of(&index), 0o755);
    for file in ["a/000000.parquet", ".xdu-complete", "_xdu.json"] {
        assert_eq!(mode_of(&index.join(file)), 0o644, "{file}");
    }
    let manifest = fs::read_to_string(index.join("_xdu.json")).unwrap();
    assert!(
        manifest.contains(r#""mirror_permissions": true"#),
        "{manifest}"
    );
    assert!(manifest.contains(r#""mirror_mode": "acl""#), "{manifest}");
    assert!(
        manifest.contains(&format!(r#""admin_group": "{admin}""#)),
        "{manifest}"
    );

    // A later run under a tighter umask, without the flags, keeps the recorded setting and
    // narrows every mode it sets; the named entries stay.
    let (err, ok) = run_xdu_umask(
        0o077,
        &[
            "--apparent-size",
            "-o",
            index.to_str().unwrap(),
            source.to_str().unwrap(),
        ],
    );
    assert!(ok, "xdu failed: {err}");
    assert_eq!(mode_of(&index.join("b")), 0o750, "others' bits removed");
    assert_eq!(group_entries("a"), want_a);
    for file in ["a/000000.parquet", ".xdu-complete", "_xdu.json"] {
        assert_eq!(mode_of(&index.join(file)), 0o600, "{file}");
    }
}

/// The chown mode: each partition directory takes its source directory's group and that
/// group's and others' read and search access. A later run without the flag still applies it.
#[test]
fn test_mirror_permissions_chown_copies_each_source_directory_group_access() {
    use std::os::unix::fs::MetadataExt;
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    let a_gid = access_tree(&source);

    let (err, ok) = run_xdu_umask(
        0o022,
        &[
            "--apparent-size",
            "--mirror-permissions=chown",
            "--admin-group",
            "none",
            "--split",
            "p/q",
            "-o",
            index.to_str().unwrap(),
            source.to_str().unwrap(),
        ],
    );
    assert!(ok, "xdu failed: {err}");
    assert!(err.contains("mirror-permissions=chown"), "{err}");
    assert_eq!(find_count(&index, &[]), 6);

    assert_eq!(fs::metadata(index.join("a")).unwrap().gid(), a_gid);
    assert_eq!(mode_of(&index.join("a")), 0o750);
    assert_eq!(mode_of(&index.join("b")), 0o705);
    assert_eq!(
        mode_of(&index.join("c")),
        0o750,
        "group write and setgid are not copied"
    );
    assert_eq!(mode_of(&index.join("p")), 0o755);
    assert_eq!(mode_of(&index.join("p/q")), 0o750);
    assert_eq!(mode_of(&index.join("__root__")), 0o700);
    assert_eq!(mode_of(&index.join("a/000000.parquet")), 0o644);
    let manifest = fs::read_to_string(index.join("_xdu.json")).unwrap();
    assert!(manifest.contains(r#""mirror_mode": "chown""#), "{manifest}");

    // The index's record carries the setting: a later run without the flag still copies, and
    // a source directory's new mode reaches the index.
    set_mode(&source.join("a"), 0o700);
    let (_, err, ok) = run_xdu(&[
        "--apparent-size",
        "-p",
        "a",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(ok, "xdu -p a failed: {err}");
    assert_eq!(mode_of(&index.join("a")), 0o700);
    assert!(err.contains("mirror-permissions=chown"), "{err}");

    // A --partition run asking for the other mode or another admin group would leave the index
    // under two schemes.
    for flags in [
        &["--mirror-permissions=acl"][..],
        &["--admin-group", "0"][..],
    ] {
        let mut args = vec![
            "-p",
            "a",
            "-o",
            index.to_str().unwrap(),
            source.to_str().unwrap(),
        ];
        args.extend_from_slice(flags);
        let (_, err, ok) = run_xdu(&args);
        assert!(!ok, "{flags:?}");
        assert!(
            err.contains("run without --partition to change it"),
            "{err}"
        );
    }
}

/// Several admin groups each get a named entry on every index directory, and the manifest
/// records them all, with the first in the single-name field an older xdu reads. Without
/// `--admin-group` no group is granted. A `--partition` run naming the same groups in another
/// order is the same setting; one naming fewer is refused.
#[cfg(target_os = "linux")]
#[test]
fn test_admin_group_takes_a_list_and_defaults_to_none() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    fs::create_dir_all(source.join("a")).unwrap();
    create_test_file(&source.join("a/1"), 10).unwrap();
    // A loose file, so the index has a __root__ partition.
    create_test_file(&source.join("loose"), 10).unwrap();
    // SAFETY: getegid cannot fail.
    let crawler_gid = unsafe { libc::getegid() };
    // Two gids the test needs no membership of: a named ACL entry may name any group.
    let (g1, g2) = (crawler_gid.to_string(), "0".to_string());
    let named_groups = |index: &std::path::Path, dir: &str| -> Vec<u32> {
        let mut ids: Vec<u32> = acl_of(&index.join(dir))
            .into_iter()
            .filter(|e| e.0 == 0x08)
            .map(|e| e.2)
            .collect();
        ids.sort();
        ids
    };

    let none = tmp.path().join("none");
    let (_, err, ok) = run_xdu(&[
        "--mirror-permissions",
        "-o",
        none.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    if !ok && err.contains("needs POSIX ACLs") {
        eprintln!("skipped: no POSIX ACLs on {}", tmp.path().display());
        return;
    }
    assert!(ok, "xdu failed: {err}");
    assert_eq!(
        named_groups(&none, ""),
        Vec::<u32>::new(),
        "no admin group by default"
    );
    assert_eq!(named_groups(&none, "__root__"), Vec::<u32>::new());
    let manifest = fs::read_to_string(none.join("_xdu.json")).unwrap();
    assert!(manifest.contains(r#""admin_groups": []"#), "{manifest}");

    let index = tmp.path().join("index");
    let list = format!("{g1},{g2}");
    let (_, err, ok) = run_xdu(&[
        "--mirror-permissions",
        "--admin-group",
        &list,
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    assert!(ok, "xdu failed: {err}");
    let mut want = vec![crawler_gid, 0];
    want.sort();
    want.dedup();
    for dir in ["", "__root__"] {
        assert_eq!(named_groups(&index, dir), want, "{dir:?}");
    }
    assert!(named_groups(&index, "a").contains(&0));
    let manifest = fs::read_to_string(index.join("_xdu.json")).unwrap();
    assert!(
        manifest.contains(&format!(r#""admin_group": "{g1}""#)),
        "{manifest}"
    );
    assert!(manifest.contains(r#""admin_groups": ["#), "{manifest}");

    let reordered = format!("{g2},{g1}");
    let base = [
        "-p",
        "a",
        "-o",
        index.to_str().unwrap(),
        source.to_str().unwrap(),
    ];
    let (_, err, ok) = run_xdu(&[&["--admin-group", &reordered][..], &base].concat());
    assert!(ok, "the same groups in another order: {err}");
    let manifest = fs::read_to_string(index.join("_xdu.json")).unwrap();
    assert!(
        manifest.contains(&format!(r#""admin_group": "{g1}""#)),
        "the recorded order is kept, so under chown __root__ keeps its group: {manifest}"
    );
    let (_, err, ok) = run_xdu(&[&["--admin-group", &g1][..], &base].concat());
    assert!(!ok);
    assert!(
        err.contains("run without --partition to change it"),
        "{err}"
    );
}

/// `--admin-group` needs mirroring, and a group named on the command line must exist.
#[test]
fn test_admin_group_is_checked() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    fs::create_dir_all(source.join("a")).unwrap();
    create_test_file(&source.join("a/1"), 10).unwrap();
    let out = tmp.path().join("index");
    let base = ["-o", out.to_str().unwrap(), source.to_str().unwrap()];

    let (_, err, ok) = run_xdu(&[&["--admin-group", "none"][..], &base].concat());
    assert!(!ok);
    assert!(
        err.contains("--admin-group needs --mirror-permissions"),
        "{err}"
    );

    let (_, err, ok) = run_xdu(
        &[
            &[
                "--mirror-permissions=chown",
                "--admin-group",
                "no-such-group-xdu",
            ][..],
            &base,
        ]
        .concat(),
    );
    assert!(!ok);
    assert!(err.contains("--admin-group: unknown group"), "{err}");
    assert!(!out.join(".xdu-complete").exists());
}

#[test]
fn test_without_mirror_permissions_directories_keep_the_crawler_default() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    fs::create_dir_all(source.join("a")).unwrap();
    create_test_file(&source.join("a/1"), 10).unwrap();
    set_mode(&source.join("a"), 0o700);
    build_index(&source, &index);
    assert_ne!(mode_of(&index.join("a")), 0o700);
    let manifest = fs::read_to_string(index.join("_xdu.json")).unwrap();
    assert!(!manifest.contains("mirror_permissions"), "{manifest}");
}

#[test]
fn test_mirror_permissions_refuses_an_s3_index() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("a")).unwrap();
    let (_, err, ok) = run_xdu(&[
        "--mirror-permissions",
        "-o",
        "s3://bucket/prefix",
        tmp.path().to_str().unwrap(),
    ]);
    assert!(!ok);
    assert!(
        err.contains("--mirror-permissions needs a local output directory"),
        "{err}"
    );
}

/// Every `.parquet` chunk under `index`, at any depth.
fn chunks_under(index: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![index.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "parquet") {
                out.push(path);
            }
        }
    }
    out
}

/// Nested partitions under `--mirror-permissions=chown`: a parent that holds no chunks of its own
/// still takes its source's access, a parent stricter than its child stays stricter (so it
/// guards the way in, as in the source), each nested partition takes its own source's access
/// rather than its parent's, and an index first built without the flag is corrected.
#[test]
fn test_mirror_permissions_with_nested_partitions() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    let s = |p: &str| source.join(p);
    let ix = |p: &str| index.join(p);

    // g1 and g2 hold no files of their own, only their children's.
    for d in ["g1/u1", "g1/u2", "g2/open", "g3/deep/inner"] {
        fs::create_dir_all(s(d)).unwrap();
    }
    for f in [
        "g1/u1/a",
        "g1/u2/b",
        "g2/open/c",
        "g3/d",
        "g3/deep/inner/e",
        "loose",
    ] {
        create_test_file(&s(f), 10).unwrap();
    }
    let split = |extra: &[&str]| {
        let mut args = vec![
            "--apparent-size",
            "--split-depth",
            "2",
            "--split",
            "g3/deep/inner",
            "-o",
            index.to_str().unwrap(),
            source.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let (_, err, ok) = run_xdu(&args);
        assert!(ok, "xdu {extra:?} failed: {err}");
        err
    };

    // Built first without the flag, so the directories exist at the crawler's default; the
    // mirrored run must set them all again rather than only the ones it creates.
    split(&[]);
    set_mode(&s("g1"), 0o750);
    set_mode(&s("g1/u1"), 0o700);
    set_mode(&s("g1/u2"), 0o755);
    set_mode(&s("g2"), 0o700);
    set_mode(&s("g2/open"), 0o755);
    set_mode(&s("g3"), 0o2775);
    set_mode(&s("g3/deep"), 0o711);
    set_mode(&s("g3/deep/inner"), 0o750);
    split(&["--mirror-permissions=chown", "--admin-group", "none"]);
    assert_eq!(find_count(&index, &[]), 6);

    let expect = [
        ("g1", 0o750),
        ("g1/u1", 0o700),
        ("g1/u2", 0o755),
        ("g2", 0o700),
        ("g2/open", 0o755),
        ("g3", 0o755),
        ("g3/deep", 0o711),
        ("g3/deep/inner", 0o750),
        ("__root__", 0o700),
    ];
    for (dir, mode) in expect {
        assert_eq!(mode_of(&ix(dir)), mode, "{dir}");
    }
    assert!(
        !ix("g1").join("000000.parquet").exists() && !ix("g3/deep").join("000000.parquet").exists(),
        "g1 and g3/deep are parents only, holding no chunks"
    );
    let chunks = chunks_under(&index);
    assert_eq!(
        chunks.len(),
        6,
        "one chunk per partition holding files: {chunks:?}"
    );
    for chunk in chunks {
        assert_eq!(mode_of(&chunk), 0o644, "{}", chunk.display());
    }

    // A -p run of a nested partition, without the flag, sets that partition and the parents
    // on its path, and leaves every other directory as it was until a run writes below it.
    set_mode(&s("g2/open"), 0o750);
    set_mode(&s("g2"), 0o750);
    set_mode(&s("g1"), 0o710);
    split(&["-p", "g2/open"]);
    assert_eq!(mode_of(&ix("g2/open")), 0o750);
    assert_eq!(mode_of(&ix("g2")), 0o750);
    assert_eq!(mode_of(&ix("g1")), 0o750, "no -p run wrote below g1");

    // A full run without the flag reaches the rest.
    let err = split(&[]);
    assert!(err.contains("mirror-permissions"), "{err}");
    assert_eq!(mode_of(&ix("g1")), 0o710);
    assert_eq!(mode_of(&ix("g1/u1")), 0o700);
}

// ---- directory summaries ------------------------------------------------------------------

fn summary_tree(source: &std::path::Path) {
    for (rel, size) in [
        ("loose.txt", 10),
        ("alice/a.txt", 100),
        ("alice/sub/b.txt", 200),
        ("alice/sub/deeper/c.txt", 300),
        ("bob/d.txt", 400),
        ("bob/only/dirs/e.txt", 500),
    ] {
        create_test_file(&source.join(rel), size).unwrap();
    }
}

fn marker_of(index: &std::path::Path) -> String {
    fs::read_to_string(index.join(COMPLETION_MARKER)).unwrap()
}

#[test]
fn test_summary_written_per_partition_and_matches_the_chunks() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    summary_tree(&source);
    let (err, ok) = xdu_into(&source, &index, &[]);
    assert!(ok, "{err}");
    for part in ["alice", "bob", "__root__"] {
        assert!(index.join(part).join(".xdu-dirs").is_file(), "{part}");
    }
    assert_eq!(count_partials(&index), 0);
    common::assert_summaries_match_chunks(&index, &source);
    let root = source.canonicalize().unwrap().to_string_lossy().to_string();
    let totals = common::summary_totals(&index);
    // The crawl root sums every partition's row; a directory holding only a directory has one.
    assert_eq!(totals[&root][1], 6);
    assert_eq!(totals[&root][2], 1510);
    assert_eq!(totals[&format!("{root}/bob/only")][1], 1);
    assert!(marker_of(&index).contains("\ndir_summary=1\n"));
    // A summary is never read as a chunk.
    assert_eq!(find_count(&index, &[]), 6);
}

#[test]
fn test_summary_follows_a_rerun_and_goes_with_its_partition() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    summary_tree(&source);
    assert!(xdu_into(&source, &index, &[]).1);

    // Fewer files: the summary is rewritten with the chunks.
    fs::remove_file(source.join("alice/sub/deeper/c.txt")).unwrap();
    // A partition whose directory is gone: its summary goes with its chunks.
    fs::remove_dir_all(source.join("bob")).unwrap();
    let (err, ok) = xdu_into(&source, &index, &[]);
    assert!(ok, "{err}");
    assert!(!index.join("bob").exists(), "bob's index directory remains");
    common::assert_summaries_match_chunks(&index, &source);

    // A partition left with no files keeps no summary.
    fs::remove_file(source.join("alice/a.txt")).unwrap();
    fs::remove_file(source.join("alice/sub/b.txt")).unwrap();
    let (err, ok) = xdu_into(&source, &index, &[]);
    assert!(ok, "{err}");
    assert!(!index.join("alice/.xdu-dirs").exists());
    assert_eq!(count_chunks(&index, "alice"), 0);
    common::assert_summaries_match_chunks(&index, &source);
}

/// The marker claims summaries after a full run, and after a --partition run only when the
/// marker it replaces did: an older xdu's run writes none, and its partitions' summaries may
/// be stale.
#[test]
fn test_summary_marker_key_needs_every_partition_current() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    summary_tree(&source);
    assert!(xdu_into(&source, &index, &[]).1);
    assert!(marker_of(&index).contains("dir_summary=1"));

    let (err, ok) = xdu_into(&source, &index, &["-p", "alice"]);
    assert!(ok, "{err}");
    assert!(marker_of(&index).contains("dir_summary=1"));
    let root = source.canonicalize().unwrap();
    assert!(
        marker_of(&index).contains(&format!("\nsummary_root={}\n", root.display())),
        "{}",
        marker_of(&index)
    );

    // A --partition run from another root rewrites alice's summary, whose rows reach that
    // root, while bob's still reach the first: the claim is withdrawn.
    let other = tmp.path().join("other");
    create_test_file(&other.join("alice/z.txt"), 4).unwrap();
    let (err, ok) = xdu_into(&other, &index, &["-p", "alice"]);
    assert!(ok, "{err}");
    assert!(!marker_of(&index).contains("dir_summary"));
    let (err, ok) = xdu_into(&source, &index, &[]);
    assert!(ok, "{err}");
    assert!(marker_of(&index).contains("dir_summary=1"));

    // An older xdu's marker, without the key.
    let older: String = marker_of(&index)
        .lines()
        .filter(|l| !l.starts_with("dir_summary="))
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(index.join(COMPLETION_MARKER), older).unwrap();
    let (err, ok) = xdu_into(&source, &index, &["-p", "alice"]);
    assert!(ok, "{err}");
    assert!(!marker_of(&index).contains("dir_summary"));

    let (err, ok) = xdu_into(&source, &index, &[]);
    assert!(ok, "{err}");
    assert!(marker_of(&index).contains("dir_summary=1"));
}

/// Under --mirror-permissions a summary takes its chunks' owner, group and mode, so the
/// partition directory decides who reads either.
#[test]
fn test_summary_takes_the_chunks_access_when_mirrored() {
    use std::os::unix::fs::MetadataExt;
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    let index = tmp.path().join("index");
    access_tree(&source);
    let (err, ok) = run_xdu_umask(
        0o027,
        &[
            "--apparent-size",
            "--mirror-permissions=chown",
            "--admin-group",
            "none",
            "-o",
            index.to_str().unwrap(),
            source.to_str().unwrap(),
        ],
    );
    assert!(ok, "{err}");
    for part in ["a", "b", "c", "p", "__root__"] {
        let chunk = fs::metadata(index.join(part).join("000000.parquet")).unwrap();
        let summary = fs::metadata(index.join(part).join(".xdu-dirs")).unwrap();
        assert_eq!(summary.mode() & 0o7777, chunk.mode() & 0o7777, "{part}");
        assert_eq!(
            (summary.uid(), summary.gid()),
            (chunk.uid(), chunk.gid()),
            "{part}"
        );
    }
}
