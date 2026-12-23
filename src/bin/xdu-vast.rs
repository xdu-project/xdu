//! xdu-vast: build an xdu index of a VAST directory from a VAST Catalog snapshot.
//!
//! The run has the shape of `xdu`'s: pre-flight, clear the marker, fill each partition through
//! `PartitionBuffer`, then write the manifest and the marker on success only. What differs is
//! where a partition's entries come from: the reader command fetches them from one catalog
//! snapshot into a Parquet file, and `xdu::vast` feeds that file to the buffer in walk order.
//! Experimental: a flat, local index with apparent sizes. Under `--mirror-permissions` each
//! partition directory takes the access of the live source directory, as `xdu`'s do: the
//! catalog names every file whatever the directory permissions, so an unmirrored index has to
//! be kept from other users by hand.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::Parser;

use xdu::cli::XduVastArgs;
use xdu::crawl::{
    CrawlStats, IndexSink, LocalSink, PartitionBuffer, apply_file_access, build_split_work_queue,
    join_drivers, mirror_access, prepare_local_outdir, remove_stale_partitions, run_marker,
};
use xdu::layout::{
    MANIFEST_FILE, MANIFEST_VERSION, Manifest, SnapshotDirs, SplitSpec, list_partitions,
};
use xdu::vast::{
    Duplicate, Partition, TOP_LEVEL_FILE, check_snapshot_name, flat_split_points, ingest_partition,
    marker_source_lines, partition_files, read_top_level, write_duplicates,
};
use xdu::{
    INDEX_FORMAT_VERSION, LogLevel, SizeMode, format_bytes, format_count, format_log_record,
    get_schema,
};

fn log(level: LogLevel, msg: &str) {
    eprintln!("{}", format_log_record(level, msg));
}

/// The run's scratch directory for the reader's files, removed however the run ends. It sits
/// under `engine::temp_base`, where DuckDB spills, since the sort that reads these files is
/// what spills.
struct Scratch(PathBuf);

impl Scratch {
    fn create() -> Result<Scratch> {
        let dir = xdu::engine::temp_base().join(format!("xdu-vast-{}", std::process::id()));
        fs::create_dir(&dir)
            .with_context(|| format!("Failed to create scratch directory {}", dir.display()))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The reader, run through `sh` so `--reader` can be a whole command (`uv run ... script.py`),
/// with its own options and then `sub` appended as arguments, never as shell text.
fn reader(args: &XduVastArgs, sub: &[&OsStr]) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(format!("{} \"$@\"", args.reader))
        .arg("xdu-vast-reader");
    if let Some(ref url) = args.endpoint {
        cmd.arg("--endpoint").arg(url);
    }
    if args.no_ssl_verify {
        cmd.arg("--no-ssl-verify");
    }
    cmd.args(sub).stdin(Stdio::null()).stderr(Stdio::inherit());
    cmd
}

fn run_reader(args: &XduVastArgs, sub: &[&OsStr]) -> Result<()> {
    let status = reader(args, sub)
        .stdout(Stdio::inherit())
        .status()
        .with_context(|| format!("Failed to run the reader '{}'", args.reader))?;
    if !status.success() {
        bail!("the reader '{}' failed ({status})", args.reader);
    }
    Ok(())
}

fn newest_snapshot(args: &XduVastArgs, top_dir: &Path) -> Result<String> {
    let out = reader(args, &[OsStr::new("snapshots"), top_dir.as_os_str()])
        .output()
        .with_context(|| format!("Failed to run the reader '{}'", args.reader))?;
    if !out.status.success() {
        bail!("the reader '{}' failed ({})", args.reader, out.status);
    }
    Ok(String::from_utf8(out.stdout)
        .context("the reader printed a snapshot name that is not UTF-8")?
        .trim()
        .to_string())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log(LogLevel::Error, &format!("error: {e:#}"));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args = XduVastArgs::parse();
    let start = Instant::now();
    if args.jobs == 0 {
        bail!("--jobs must be at least 1");
    }

    let top_dir = args
        .dir
        .canonicalize()
        .with_context(|| format!("Failed to resolve directory: {}", args.dir.display()))?;
    let root = top_dir
        .to_str()
        .context("the directory's path is not valid UTF-8, which the catalog cannot hold")?
        .to_string();

    let outdir = prepare_local_outdir(&args.outdir)?;
    if outdir.starts_with(&top_dir) {
        bail!(
            "the output directory {} is inside {}",
            outdir.display(),
            root
        );
    }

    // A nested index is refused rather than converted: a run over it would leave partitions
    // under two layouts.
    let recorded = Manifest::load(&outdir)?;
    if let Some(ref m) = recorded
        && !m.split.normalized().same_layout(&SplitSpec::default())
    {
        bail!(
            "the index in {} has nested partitions; xdu-vast writes a flat index only",
            outdir.display()
        );
    }
    // Resolved before DuckDB starts its threads, since reading the umask means setting it. An
    // index that mirrors stays mirrored without the flag: a run that dropped it would publish
    // partitions any user could read. Every run is a full run, so it may change the mode.
    let mirror = mirror_access(
        args.mirror_permissions,
        args.admin_group.as_ref(),
        false,
        recorded.as_ref(),
    )?;
    let existing_partitions = list_partitions(&outdir)?;
    let snapshots = SnapshotDirs::new(args.include_snapshots, &args.snapshot_dir);

    let scratch = Scratch::create()?;
    let snapshot = match args.snapshot {
        Some(ref s) => s.clone(),
        None => newest_snapshot(&args, &top_dir)?,
    };
    check_snapshot_name(&snapshot)?;
    log(
        LogLevel::Info,
        &format!("Indexing {root} from catalog snapshot {snapshot}"),
    );

    let conn = xdu::engine::open_connection()?;
    // One scan of the catalog for the whole root: a catalog query costs about a full scan
    // however few rows it returns, so a query per partition would multiply that by the number
    // of top-level directories. The reader splits the rows by partition into the scratch
    // directory. It only reads, so it belongs before the marker is cleared.
    run_reader(
        &args,
        &[
            OsStr::new("scan"),
            OsStr::new("--snapshot"),
            OsStr::new(&snapshot),
            OsStr::new("--outdir"),
            scratch.0.as_os_str(),
            top_dir.as_os_str(),
        ],
    )?;
    let top_file = scratch.0.join(TOP_LEVEL_FILE);
    let entries = read_top_level(&conn, &top_file, &top_dir, &snapshots)?;
    let points = flat_split_points(&entries);
    let keys: Vec<String> = points.iter().map(|p| p.key.clone()).collect();

    let mut local = LocalSink::new(outdir.clone());
    if let Some((ref access, _)) = mirror {
        local = local.mirroring(top_dir.clone(), access.clone());
    }
    let sink: Arc<dyn IndexSink> = Arc::new(local);
    sink.check_top_level(&entries, &top_dir)?;
    let queue = build_split_work_queue(entries, &top_dir, &points, None, false)?;
    sink.preflight()?;

    // Pre-flight has passed; from here the index is being rewritten.
    sink.clear_marker()?;

    let schema = get_schema();
    let queue = Mutex::new(queue);
    let totals = Mutex::new(CrawlStats::default());
    let cancel = AtomicBool::new(false);
    let stale_rows = AtomicU64::new(0);
    let duplicates: Mutex<Vec<Duplicate>> = Mutex::new(Vec::new());

    let drive = |conn: duckdb::Connection| -> Result<()> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let Some(item) = queue.lock().unwrap().pop_front() else {
                return Ok(());
            };
            let started = Instant::now();
            let depth1 = item.max_depth == Some(1);
            let files = partition_files(&scratch.0, &item.partition)?;
            let part_dir = item
                .path
                .to_str()
                .context("a partition path is not valid UTF-8")?;
            let mut buffer = PartitionBuffer::new(
                item.partition.clone(),
                Arc::clone(&sink),
                args.buffsize,
                schema.clone(),
                &root,
            );
            let mut listed = Vec::new();
            let got = ingest_partition(
                &conn,
                &files,
                &mut buffer,
                &Partition {
                    root: &root,
                    dir: part_dir,
                    depth1,
                    snapshots: &snapshots,
                },
                &mut listed,
            );
            // Kept even when the partition fails, so the list names the rows of a tie.
            duplicates.lock().unwrap().extend(listed);
            let got = got.with_context(|| format!("partition {}", item.partition))?;
            // The rows since the last full chunk are still in the builders; finalize publishes
            // only what was flushed.
            buffer.flush()?;
            let pruned = buffer.finalize()?;
            // The pieces are done with; the root row is shared by every partition.
            for piece in &files[1..] {
                let _ = fs::remove_file(piece);
            }

            totals.lock().unwrap().merge(&CrawlStats {
                files: got.files,
                bytes: got.bytes,
                pruned,
                ..CrawlStats::default()
            });
            let mut msg = format!(
                "Indexed {}: {} files ({}) in {:.1}s",
                item.partition,
                format_count(got.files),
                format_bytes(got.bytes),
                started.elapsed().as_secs_f64()
            );
            if got.snapshot_rows > 0 {
                msg.push_str(&format!(
                    ", {} in snapshot directories skipped",
                    got.snapshot_rows
                ));
            }
            if got.stale_rows > 0 {
                stale_rows.fetch_add(got.stale_rows, Ordering::Relaxed);
                msg.push_str(&format!(", {} stale catalog rows left out", got.stale_rows));
            }
            log(LogLevel::Info, &msg);
        }
    };

    // One DuckDB database for the run: each driver's connection is a clone, so the sorts share
    // one memory limit instead of each taking the whole of it.
    let clones = (0..args.jobs)
        .map(|_| conn.try_clone())
        .collect::<duckdb::Result<Vec<_>>>()?;
    let (drive, cancel) = (&drive, &cancel);
    let driven = std::thread::scope(|s| -> Result<()> {
        let handles: Vec<_> = clones
            .into_iter()
            .map(|c| {
                s.spawn(move || {
                    let r = drive(c);
                    if r.is_err() {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    r
                })
            })
            .collect();
        join_drivers(handles)
    });
    // The list is written whether the drivers succeeded or not: the rows of a tie that failed
    // the run are what needs reading then.
    if let Some(ref file) = args.duplicates {
        let mut rows = duplicates.into_inner().unwrap();
        write_duplicates(file, &mut rows)?;
        log(
            LogLevel::Info,
            &format!(
                "Wrote {} catalog rows of duplicated paths to {}",
                rows.len(),
                file.display()
            ),
        );
    }
    driven?;
    let stats = totals.into_inner().unwrap();
    for note in sink.access_notes() {
        log(LogLevel::Warn, &format!("warning: {note}"));
    }

    // A full run owns the whole index: a partition whose directory is gone would otherwise
    // be read beside the rest.
    for (key, n) in remove_stale_partitions(&outdir, &existing_partitions, &keys)? {
        log(
            LogLevel::Info,
            &format!("Removed stale partition {key} ({n} chunks)"),
        );
    }

    Manifest {
        version: MANIFEST_VERSION,
        root: root.clone(),
        split: SplitSpec::default(),
        size_mode: SizeMode::ApparentSize.label(),
        snapshot_dirs: Some(snapshots.clone()),
        mirror: mirror.as_ref().map(|(access, _)| access.mode),
        admin_groups: mirror.as_ref().map(|(_, groups)| groups.clone()),
    }
    .save(&outdir)
    .with_context(|| format!("Failed to write manifest in {}", outdir.display()))?;
    if let Some((ref access, _)) = mirror {
        apply_file_access(&outdir.join(MANIFEST_FILE), access)?;
    }

    let summary_root = sink.writes_summaries().then_some(top_dir.as_path());
    let mut marker = run_marker(&stats, INDEX_FORMAT_VERSION, summary_root);
    let stale_rows = stale_rows.load(Ordering::Relaxed);
    marker.push_str(&marker_source_lines(&snapshot, stale_rows));
    sink.write_marker(&marker)?;

    log(
        LogLevel::Info,
        &format!(
            "Completed {} files ({}) in {:.2}s{}{}; marker {} written",
            format_count(stats.files),
            format_bytes(stats.bytes),
            start.elapsed().as_secs_f64(),
            stats.summary_suffix(),
            if stale_rows > 0 {
                format!(", {stale_rows} stale catalog rows left out")
            } else {
                String::new()
            },
            sink.marker_location()
        ),
    );
    Ok(())
}
