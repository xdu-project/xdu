#![allow(clippy::too_many_arguments)]

use std::collections::HashSet;
use std::fs;
use std::io::{IsTerminal, stderr};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use arrow::datatypes::Schema;
use clap::Parser;
use console::style;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use jwalk::{Parallelism, WalkDirGeneric};
use rayon::ThreadPoolBuilder;

use xdu::cli::{AdminGroups, MirrorMode, XduArgs};
use xdu::crawl::{
    Access, CrawlStats, EntryError, IndexSink, LocalSink, PartitionBuffer, SplitSkip, TopEntry,
    apply_file_access, build_split_work_queue, classify_io_error, completion_marker_contents_for,
    file_measurements, lossy_path, remove_stale_partition,
};
use xdu::layout::{
    MANIFEST_FILE, MANIFEST_VERSION, Manifest, SnapshotDirs, SplitPoint, SplitSpec, is_nested,
    list_partitions, normalize_partition_arg, resolve_split_points, split_keys,
};
use xdu::s3::{IndexLocator, ProcessEnv, S3Settings, S3Sink};
use xdu::{
    INDEX_FORMAT_VERSION, LogLevel, NESTED_INDEX_FORMAT_VERSION, ROOT_PARTITION, SizeMode,
    format_bytes, format_count, format_log_record, format_partition_progress, format_speed,
    get_schema, parse_size, resolve_group, summary_claim_lines,
};

/// Crawl a directory tree using concurrent per-partition walks with a shared thread pool.
///
/// Concurrency contract (must be preserved):
/// - A single shared rayon thread pool (N threads) backs *all* jwalk walkers, so
///   work-stealing balances directory reads across active partitions and one huge
///   partition can't starve the rest. Files are stat'd on that pool too, inside the
///   walker's `process_read_dir`, so a single huge partition still spreads its metadata
///   reads across all N threads.
/// - C driver threads (`std::thread`s, joined by `thread::scope`) each pull partitions
///   from the `Mutex<VecDeque>` work queue and consume their walker serially.
/// - `thread::scope` propagates the first driver `Err` (or panic under unwind) as the
///   run's error. Thread budget: N pool + C drivers + 1 main.
///
/// The pure classification/ordering (`build_work_queue`), per-file measurement
/// (`file_measurements`, `lossy_path`), and Parquet finalization (`PartitionBuffer`)
/// live in `xdu::crawl` so they are unit-testable; this function is the orchestrator.
/// Nothing builds an intermediate row struct — the measured columns are appended
/// straight into the Arrow builders.
///
/// The run-level completion marker is cleared once pre-flight passes and written by
/// `main` only on the success path, so an index this run abandons carries no
/// attestation, while a run rejected before it crawls leaves the previous marker intact.
/// Every write goes through `sink`, a local directory or an S3 prefix.
/// Short label for the size mode in the run-start log record.
///
/// Mirrors the flag that selected it (`--apparent-size`, `--block-size SIZE`), defaulting
/// to disk usage. Bin-local: only this binary's log renders it, and the record shape —
/// including this token — is locked by the log-shape integration test.
fn size_mode_label(mode: SizeMode) -> String {
    match mode {
        SizeMode::DiskUsage => "disk-usage".to_string(),
        SizeMode::ApparentSize => "apparent-size".to_string(),
        SizeMode::BlockRounded(block_size) => format!("block-rounded({block_size})"),
    }
}

fn crawl(
    top_dir: &Path,
    sink: &Arc<dyn IndexSink>,
    jobs: usize,
    buffsize: usize,
    size_mode: SizeMode,
    schema: &Arc<Schema>,
    split_points: &[SplitPoint],
    partition_filter: Option<&HashSet<String>>,
    recursive: bool,
    allow_errors: bool,
    snapshots: &SnapshotDirs,
    mirror: Option<MirrorMode>,
    is_tty: bool,
) -> Result<CrawlStats> {
    // Build shared rayon thread pool for jwalk walkers
    let pool = Arc::new(
        ThreadPoolBuilder::new()
            .num_threads(jobs)
            .build()
            .context("Failed to build thread pool")?,
    );

    // Enumerate top-level entries. The directory I/O stays here; the pure classification
    // and ordering decision (partition vs loose file, --partition filter, __root__-first,
    // sort, empty-check) lives in `build_work_queue` so it can be unit-tested.
    let mut entries: Vec<TopEntry> = Vec::new();
    for entry in fs::read_dir(top_dir)
        .with_context(|| format!("Failed to read directory: {}", top_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() && snapshots.skips(&entry.file_name()) {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        entries.push(TopEntry {
            path,
            name,
            is_dir: ft.is_dir(),
            is_file: ft.is_file(),
            is_symlink: ft.is_symlink(),
        });
    }

    // A destination that cannot hold a directory's name as a partition refuses it here,
    // still before the marker is touched.
    sink.check_top_level(&entries, top_dir)?;
    let work_queue =
        build_split_work_queue(entries, top_dir, split_points, partition_filter, recursive)?;
    let num_items = work_queue.len();
    let split_skip = Arc::new(SplitSkip::new(split_points));
    let snapshot_dirs = Arc::new(snapshots.clone());

    // Pre-flight has passed, so from here the index is being rewritten and the previous
    // run's attestation no longer describes it. Dropping the marker after the last check
    // that can still reject the run, and before any driver writes, means a crash below
    // leaves an index that is visibly unattested rather than one that still claims to be
    // complete — while a run rejected without touching the index leaves an
    // already-complete index still attested.
    sink.clear_marker()?;

    // Progress display
    let mp = MultiProgress::new();
    if !is_tty {
        mp.set_draw_target(ProgressDrawTarget::hidden());
    }

    let filter_desc = if partition_filter.is_some() {
        let names: Vec<&str> = queue_names(&work_queue);
        format!(" (partitions: {})", names.join(", "))
    } else {
        String::new()
    };

    if is_tty {
        eprintln!(
            "{:>12} {}{}",
            style("Indexing").green().bold(),
            top_dir.display(),
            filter_desc
        );
    } else {
        let mut opts = format!("jobs={jobs}, size={}", size_mode_label(size_mode));
        if allow_errors {
            opts.push_str(", allow-errors");
        }
        if snapshots.names().is_empty() {
            opts.push_str(", include-snapshots");
        } else {
            opts.push_str(&format!(", skip={}", snapshots.names().join(",")));
        }
        if let Some(mode) = mirror {
            opts.push_str(&format!(", mirror-permissions={}", mode.as_str()));
        }
        let msg = format!("Indexing {}{} ({opts})", top_dir.display(), filter_desc);
        eprintln!("{}", format_log_record(LogLevel::Info, &msg));
    }

    // Global summary bar (positioned last, below per-partition bars)
    let global_style = ProgressStyle::default_spinner()
        .template("{spinner:.green} {msg}")
        .unwrap();
    let global_bar = mp.add(ProgressBar::new_spinner());
    global_bar.set_style(global_style);
    global_bar.enable_steady_tick(Duration::from_millis(200));

    // Shared state for cross-thread aggregation
    let queue = Arc::new(Mutex::new(work_queue));
    let global_files = Arc::new(AtomicU64::new(0));
    let global_bytes = Arc::new(AtomicU64::new(0));
    let global_pruned = Arc::new(AtomicUsize::new(0));
    // Benign vanished-file races vs. hard (permission/IO) errors. A hard error fails
    // the run unless --allow-errors; both are surfaced in the summary (all on stderr).
    let global_vanished = Arc::new(AtomicU64::new(0));
    let global_errors = Arc::new(AtomicU64::new(0));
    // Paths stored with U+FFFD replacements: counted and reported, never fatal.
    let global_lossy = Arc::new(AtomicU64::new(0));

    // Raised by the first driver that fails. The others stop pulling partitions
    // rather than growing an index this run will never mark complete.
    let cancel = Arc::new(AtomicBool::new(false));

    // Global speed tracking (shared across drivers, protected by single Mutex)
    let global_speed_state = Arc::new(Mutex::new((
        Instant::now(), // last sample time
        0_u64,          // last sample file count
        0.0_f64,        // current speed
        0.0_f64,        // peak speed
    )));

    let num_drivers = jobs.min(num_items).max(1);
    // The crawl root as every stored path begins, where each directory summary stops.
    let root = top_dir.to_string_lossy().to_string();
    let root = root.as_str();

    std::thread::scope(|s| -> Result<()> {
        let handles: Vec<_> = (0..num_drivers)
            .map(|_| {
                let pool = pool.clone();
                let queue = queue.clone();
                let global_files = global_files.clone();
                let global_bytes = global_bytes.clone();
                let global_pruned = global_pruned.clone();
                let global_vanished = global_vanished.clone();
                let global_errors = global_errors.clone();
                let global_lossy = global_lossy.clone();
                let cancel = cancel.clone();
                let global_speed_state = global_speed_state.clone();
                let schema = schema.clone();
                let mp_ref = &mp;
                let global_bar_ref = &global_bar;
                let sink = Arc::clone(sink);
                let split_skip = Arc::clone(&split_skip);
                let snapshot_dirs = Arc::clone(&snapshot_dirs);

                s.spawn(move || -> Result<()> {
                    let bar_style = ProgressStyle::default_spinner()
                        .template("{spinner:.cyan} {msg}")
                        .unwrap();
                    let bar = mp_ref.insert_before(global_bar_ref, ProgressBar::new_spinner());
                    bar.set_style(bar_style);
                    bar.enable_steady_tick(Duration::from_millis(100));

                    // Emit a diagnostic to stderr, coordinating with the progress bars in
                    // TTY mode (stdout stays clean and pipeable). Off-TTY the record
                    // carries a timestamp and severity tag; on a TTY the styled line
                    // stands as is.
                    let report = |level: LogLevel, msg: &str| {
                        if is_tty {
                            let _ = mp_ref.println(msg);
                        } else {
                            eprintln!("{}", format_log_record(level, msg));
                        }
                    };

                    // The queue drain is its own closure so a first error can raise the
                    // shared cancel flag before this driver returns.
                    let drain_queue = || -> Result<()> {
                        loop {
                            // Another driver has already failed: this run cannot produce a
                            // complete index, so stop taking on new partitions.
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }

                            let item = {
                                let mut q = queue.lock().unwrap();
                                q.pop_front()
                            };
                            let item = match item {
                                Some(i) => i,
                                None => break,
                            };

                            bar.set_message(format!("{}: scanning...", item.partition));

                            // Leave split-point subdirectories to their own work items, so
                            // each file is indexed by the deepest partition containing it
                            // and by no other.
                            let skip = Arc::clone(&split_skip);
                            let snapshots = Arc::clone(&snapshot_dirs);
                            let base_depth = item.depth;
                            // Each entry carries its lstat result from the pool thread
                            // that read its directory. Done in the driver loop instead,
                            // one partition's stats ran on one thread: a 192M-file GPFS
                            // partition crawled at ~2,200 files/s while the readers
                            // queued >100 GB of entries ahead of it.
                            let walker =
                                WalkDirGeneric::<((), Option<fs::Metadata>)>::new(&item.path)
                                    .parallelism(Parallelism::RayonExistingPool {
                                        pool: pool.clone(),
                                        busy_timeout: None,
                                    })
                                    .max_depth(item.max_depth.unwrap_or(usize::MAX))
                                    .skip_hidden(false)
                                    .follow_links(false)
                                    .process_read_dir(move |depth, dir, _, children| {
                                        // A failed stat leaves `None`; the driver repeats it to
                                        // classify and report the error. A directory is
                                        // stated for its own mode, which the summary records;
                                        // a failed one is recorded as unknown, not retried.
                                        for child in children.iter_mut().flatten() {
                                            if child.file_type.is_file() || child.file_type.is_dir()
                                            {
                                                child.client_state = child.metadata().ok();
                                            }
                                        }
                                        // `depth` is None for the walk root's own entry, which is
                                        // always kept.
                                        let Some(depth) = depth else { return };
                                        // Below the root only: a walk root inside a
                                        // snapshot was asked for by name.
                                        if !snapshots.names().is_empty() {
                                            children.retain(|child| {
                                                !matches!(child, Ok(e) if e.file_type.is_dir()
                                                    && snapshots.skips(&e.file_name))
                                            });
                                        }
                                        if !skip.checks_children_at(base_depth + depth) {
                                            return;
                                        }
                                        children.retain(|child| match child {
                                            Ok(e) => {
                                                !(e.file_type.is_dir()
                                                    && skip.skips(&dir.join(&e.file_name)))
                                            }
                                            Err(_) => true,
                                        });
                                    });

                            let mut buffer = PartitionBuffer::new(
                                item.partition.clone(),
                                Arc::clone(&sink),
                                buffsize,
                                schema.clone(),
                                root,
                            );

                            // The walk reports its own root and everything below it; the
                            // directories from the crawl root down to the walk root's parent
                            // are stated here, so every summary row on a file's path can
                            // carry a mode. A failed stat leaves the mode unknown.
                            if let Ok(rel) = item.path.strip_prefix(top_dir) {
                                let mut dir = top_dir.to_path_buf();
                                let mut chain = vec![dir.clone()];
                                let parts: Vec<_> = rel.components().collect();
                                for part in parts.iter().take(parts.len().saturating_sub(1)) {
                                    dir.push(part);
                                    chain.push(dir.clone());
                                }
                                if parts.is_empty() {
                                    chain.clear();
                                }
                                for dir in chain {
                                    if let Ok(meta) = fs::symlink_metadata(&dir) {
                                        let (path_str, _) = lossy_path(&dir);
                                        buffer.add_dir(&path_str, (meta.mode() & 0o7777) as i64)?;
                                    }
                                }
                            }

                            let mut last_bar_update = Instant::now();
                            let bar_interval = Duration::from_millis(100);

                            // Quiet-partition liveness: directories visited since this
                            // partition started, plus the start itself for elapsed time.
                            let part_start = Instant::now();
                            let mut dirs_visited: u64 = 0;

                            // Per-partition speed tracking (1s rolling window)
                            let mut speed_sample_count: u64 = 0;
                            let mut speed_sample_time = Instant::now();
                            let mut current_speed: f64 = 0.0;
                            let mut peak_speed: f64 = 0.0;

                            // Per-partition skip/error tallies (folded into the globals below).
                            let mut part_vanished: u64 = 0;
                            let mut part_errors: u64 = 0;
                            let mut part_lossy: u64 = 0;

                            for entry in walker {
                                let mut entry = match entry {
                                    Ok(e) => e,
                                    // A jwalk error stands in for a whole unreadable subtree: a
                                    // failed directory read yields one Err in place of all its
                                    // children. Never drop it silently.
                                    Err(err) => {
                                        let kind = err.io_error().map(|e| e.kind());
                                        match classify_io_error(kind) {
                                            EntryError::Vanished => part_vanished += 1,
                                            EntryError::Hard => {
                                                part_errors += 1;
                                                let path =
                                                    err.path().unwrap_or(item.path.as_path());
                                                let detail = err
                                                    .io_error()
                                                    .map(|e| e.to_string())
                                                    .unwrap_or_else(|| err.to_string());
                                                report(
                                                    LogLevel::Error,
                                                    &format!(
                                                        "error: {}: {}",
                                                        path.display(),
                                                        detail
                                                    ),
                                                );
                                            }
                                        }
                                        continue;
                                    }
                                };

                                // A directory jwalk could not descend into (e.g. permission
                                // denied) is yielded as an Ok entry with the read failure attached
                                // here — NOT as an iterator Err. This is the load-bearing check
                                // that turns a silently-dropped subtree into a counted, reported,
                                // run-failing error.
                                if let Some(err) = entry.read_children_error.as_ref() {
                                    let kind = err.io_error().map(|e| e.kind());
                                    match classify_io_error(kind) {
                                        EntryError::Vanished => part_vanished += 1,
                                        EntryError::Hard => {
                                            part_errors += 1;
                                            let detail = err
                                                .io_error()
                                                .map(|e| e.to_string())
                                                .unwrap_or_else(|| err.to_string());
                                            let path = err
                                                .path()
                                                .map(|p| p.display().to_string())
                                                .unwrap_or_else(|| {
                                                    entry.path().display().to_string()
                                                });
                                            report(
                                                LogLevel::Error,
                                                &format!("error: {}: {}", path, detail),
                                            );
                                        }
                                    }
                                }

                                if entry.file_type.is_file() {
                                    // `DirEntry::metadata` is `symlink_metadata` here (the
                                    // walker sets follow_links(false)), which closes the
                                    // window where a file could be swapped for a symlink
                                    // between the directory read and this stat. For a regular
                                    // file lstat and stat agree, so sizes and atimes are
                                    // unchanged.
                                    let stat = match entry.client_state.take() {
                                        Some(m) => Ok(m),
                                        None => entry.metadata(),
                                    };
                                    let metadata = match stat {
                                        Ok(m) => m,
                                        // The file raced away (ENOENT) or became unreadable
                                        // between the walk and this stat: benign vs. hard.
                                        Err(err) => {
                                            let kind = err.io_error().map(|e| e.kind());
                                            match classify_io_error(kind) {
                                                EntryError::Vanished => part_vanished += 1,
                                                EntryError::Hard => {
                                                    part_errors += 1;
                                                    let detail = err
                                                        .io_error()
                                                        .map(|e| e.to_string())
                                                        .unwrap_or_else(|| err.to_string());
                                                    report(
                                                        LogLevel::Error,
                                                        &format!(
                                                            "error: {}: {}",
                                                            entry.path().display(),
                                                            detail
                                                        ),
                                                    );
                                                }
                                            }
                                            continue;
                                        }
                                    };

                                    let (file_size, uid, gid, mode, atime, mtime, ctime) =
                                        file_measurements(&metadata, size_mode);
                                    let path = entry.path();
                                    let (path_str, lossy) = lossy_path(&path);

                                    // The stored path carries U+FFFD in place of the real
                                    // bytes, so it names no file on disk. Say so once per
                                    // partition and count the rest — a flood of these would
                                    // bury the errors that matter.
                                    if lossy {
                                        part_lossy += 1;
                                        if part_lossy == 1 {
                                            report(
                                                LogLevel::Warn,
                                                &format!(
                                                    "warning: {}: non-UTF-8 path stored with \
                                         replacement characters; it will not round-trip \
                                         to xdu-rm (further occurrences in this \
                                         partition are counted only)",
                                                    path.display()
                                                ),
                                            );
                                        }
                                    }

                                    buffer.add(
                                        &path_str, file_size, uid, gid, mode, atime, mtime, ctime,
                                    )?;

                                    // Update global atomics
                                    global_files.fetch_add(1, Ordering::Relaxed);
                                    global_bytes.fetch_add(file_size as u64, Ordering::Relaxed);
                                } else if entry.file_type.is_dir() {
                                    // Directories carry no row, but each one proves the walk
                                    // is alive: count it for the quiet-branch message below.
                                    dirs_visited += 1;
                                    if let Some(meta) = entry.client_state.take() {
                                        let path = entry.path();
                                        let (path_str, _) = lossy_path(&path);
                                        buffer.add_dir(&path_str, (meta.mode() & 0o7777) as i64)?;
                                    }
                                }

                                // Update progress bars periodically
                                let now = Instant::now();
                                if now.duration_since(last_bar_update) >= bar_interval {
                                    // Per-partition speed: 1-second rolling window
                                    let speed_elapsed =
                                        now.duration_since(speed_sample_time).as_secs_f64();
                                    if speed_elapsed >= 1.0 {
                                        let delta = buffer.file_count - speed_sample_count;
                                        current_speed = delta as f64 / speed_elapsed;
                                        if current_speed > peak_speed {
                                            peak_speed = current_speed;
                                        }
                                        speed_sample_count = buffer.file_count;
                                        speed_sample_time = now;
                                    }

                                    // Global speed: 1-second rolling window
                                    let total_files = global_files.load(Ordering::Relaxed);
                                    let global_speed_str = {
                                        let mut gs = global_speed_state.lock().unwrap();
                                        let g_elapsed = now.duration_since(gs.0).as_secs_f64();
                                        if g_elapsed >= 1.0 {
                                            let g_delta = total_files.saturating_sub(gs.1);
                                            gs.2 = g_delta as f64 / g_elapsed;
                                            if gs.2 > gs.3 {
                                                gs.3 = gs.2;
                                            }
                                            gs.0 = now;
                                            gs.1 = total_files;
                                        }
                                        if gs.2 > 0.0 {
                                            format!(
                                                " | {} (peak: {})",
                                                format_speed(gs.2),
                                                format_speed(gs.3)
                                            )
                                        } else {
                                            String::new()
                                        }
                                    };

                                    let speed_str = if current_speed > 0.0 {
                                        format!(
                                            " | {} (peak: {})",
                                            format_speed(current_speed),
                                            format_speed(peak_speed)
                                        )
                                    } else {
                                        String::new()
                                    };

                                    // Files completed select the lively branch; zero of
                                    // both counters selects waiting, dirs without files
                                    // select quiet-scanning — all inside the builder.
                                    bar.set_message(format_partition_progress(
                                        &item.partition,
                                        buffer.file_count,
                                        buffer.byte_count,
                                        dirs_visited,
                                        part_start.elapsed().as_secs(),
                                        &speed_str,
                                    ));
                                    global_bar_ref.set_message(format!(
                                        "{} files, {}{}",
                                        format_count(total_files),
                                        format_bytes(global_bytes.load(Ordering::Relaxed)),
                                        global_speed_str,
                                    ));
                                    last_bar_update = now;
                                }
                            }

                            buffer.flush()?;
                            let pruned = buffer.finalize()?;
                            global_pruned.fetch_add(pruned, Ordering::Relaxed);
                            global_vanished.fetch_add(part_vanished, Ordering::Relaxed);
                            global_errors.fetch_add(part_errors, Ordering::Relaxed);
                            global_lossy.fetch_add(part_lossy, Ordering::Relaxed);

                            let mut status_info = if pruned > 0 {
                                format!(", pruned {} stale", pruned)
                            } else {
                                String::new()
                            };
                            if part_vanished > 0 {
                                status_info.push_str(&format!(", {} vanished", part_vanished));
                            }
                            if part_errors > 0 {
                                status_info.push_str(&format!(", {} errors", part_errors));
                            }
                            if part_lossy > 0 {
                                status_info.push_str(&format!(", {} non-UTF-8", part_lossy));
                            }

                            if is_tty {
                                mp_ref.println(format!(
                                    "{:>12} {} ({} files, {}{})",
                                    style("Finished").green().bold(),
                                    item.partition,
                                    format_count(buffer.file_count),
                                    format_bytes(buffer.byte_count),
                                    status_info,
                                ))?;
                            } else {
                                let msg = format!(
                                    "Finished {} ({} files, {}{})",
                                    item.partition,
                                    format_count(buffer.file_count),
                                    format_bytes(buffer.byte_count),
                                    status_info,
                                );
                                eprintln!("{}", format_log_record(LogLevel::Info, &msg));
                            }
                        }
                        Ok(())
                    };

                    let result = drain_queue();
                    if result.is_err() {
                        cancel.store(true, Ordering::Relaxed);
                    }

                    bar.finish_and_clear();
                    result
                })
            })
            .collect();

        // Wait for all drivers and propagate errors
        let mut first_error: Option<anyhow::Error> = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
                // Reachable only under unwind (tests/debug); release sets panic="abort".
                Err(_) => {
                    if first_error.is_none() {
                        first_error = Some(anyhow::anyhow!("Driver thread panicked"));
                    }
                }
            }
        }

        if let Some(e) = first_error {
            return Err(e);
        }
        Ok(())
    })?;

    global_bar.finish_and_clear();

    Ok(CrawlStats {
        files: global_files.load(Ordering::Relaxed),
        bytes: global_bytes.load(Ordering::Relaxed),
        pruned: global_pruned.load(Ordering::Relaxed),
        vanished: global_vanished.load(Ordering::Relaxed),
        errors: global_errors.load(Ordering::Relaxed),
        lossy_paths: global_lossy.load(Ordering::Relaxed),
    })
}

/// The partition names of a work queue, in queue order.
fn queue_names(queue: &std::collections::VecDeque<xdu::crawl::WorkItem>) -> Vec<&str> {
    queue.iter().map(|i| i.partition.as_str()).collect()
}

/// The split spec this run uses: the command line's, else the existing index's, else the
/// flat layout.
fn split_spec(args: &XduArgs, existing: Option<&Manifest>) -> Result<SplitSpec> {
    let mut patterns = args.split.clone();
    if let Some(ref file) = args.split_file {
        let text = fs::read_to_string(file)
            .with_context(|| format!("Failed to read split file: {}", file.display()))?;
        patterns.extend(
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(String::from),
        );
    }
    Ok(if args.split_depth.is_some() || !patterns.is_empty() {
        SplitSpec {
            depth: args.split_depth.unwrap_or(1),
            patterns,
        }
        .normalized()
    } else {
        existing
            .map(|m| m.split.clone())
            .unwrap_or_default()
            .normalized()
    })
}

/// The run's `--mirror-permissions` access, and the admin groups to record, from the command
/// line and the index's manifest; `None` when the index is not mirrored.
///
/// The mode and admin groups are sticky. A `--partition` run naming others than the index's is
/// refused, since it would leave partitions under two schemes; a full run sets every directory
/// again, so it may change them. With neither the command line nor the manifest naming any,
/// no admin group is granted. Every group named or recorded must resolve.
fn mirror_access(
    args: &XduArgs,
    recorded: Option<&Manifest>,
) -> Result<Option<(Access, AdminGroups)>> {
    let partial = args.partition.is_some();
    let recorded_mode = recorded.and_then(|m| m.mirror);
    if let (Some(asked), Some(indexed)) = (args.mirror_permissions, recorded_mode)
        && asked != indexed
        && partial
    {
        anyhow::bail!(
            "The existing index mirrors permissions with --mirror-permissions={}; this run asks \
             for {}. Repeat the index's setting, or run without --partition to change it",
            indexed.as_str(),
            asked.as_str()
        );
    }
    let Some(mode) = args.mirror_permissions.or(recorded_mode) else {
        if args.admin_group.is_some() {
            anyhow::bail!("--admin-group needs --mirror-permissions");
        }
        return Ok(None);
    };
    let recorded_groups = recorded.and_then(|m| m.admin_groups.clone());
    if let (Some(asked), Some(indexed)) = (&args.admin_group, &recorded_groups)
        && !asked.same_set(indexed)
        && partial
    {
        anyhow::bail!(
            "The existing index grants admin groups {}; this run asks for {}. Repeat the \
             index's --admin-group, or run without --partition to change it",
            indexed.to_arg(),
            asked.to_arg()
        );
    }
    // A --partition run naming the recorded groups in another order keeps the recorded order:
    // under chown `__root__` takes the first group the crawler may give, so the order decides
    // its group, and the same setting must not move it.
    let groups = match (&args.admin_group, recorded_groups) {
        (Some(asked), Some(indexed)) if partial && asked.same_set(&indexed) => indexed,
        (Some(asked), _) => asked.clone(),
        (None, indexed) => indexed.unwrap_or_default(),
    };
    let gids = groups
        .0
        .iter()
        .map(|name| resolve_group(name).map_err(|e| anyhow::anyhow!("--admin-group: {e}")))
        .collect::<Result<Vec<u32>>>()?;
    Ok(Some((Access::of_process(mode, gids), groups)))
}

fn main() -> Result<()> {
    let is_tty = stderr().is_terminal();
    match run(is_tty) {
        Ok(()) => Ok(()),
        Err(err) => {
            if is_tty {
                Err(err)
            } else {
                // The shaped record below is the run's only verdict. Returning `Err`
                // would make the runtime print its own untimestamped `Error:`/`Caused
                // by:` block after it, breaking the one-record-per-line shape the
                // non-TTY log promises. Exiting directly keeps the failure loud at
                // the same status code the `Err` return would have produced, and the
                // marker ordering is untouched — a failed run stays unattested.
                eprintln!(
                    "{}",
                    format_log_record(LogLevel::Error, &format!("{err:#}"))
                );
                std::process::exit(1);
            }
        }
    }
}

fn run(is_tty: bool) -> Result<()> {
    let args = XduArgs::parse();
    let start_time = Instant::now();

    // Determine size calculation mode
    let size_mode = if let Some(ref bs) = args.block_size {
        let block_size = parse_size(bs).map_err(|e| anyhow::anyhow!(e))? as u64;
        SizeMode::BlockRounded(block_size)
    } else if args.apparent_size {
        SizeMode::ApparentSize
    } else {
        SizeMode::DiskUsage
    };

    let top_dir = args
        .dir
        .canonicalize()
        .with_context(|| format!("Failed to resolve directory: {}", args.dir.display()))?;

    // `-o` is an S3 locator only when it starts with `s3://`; anything else is the local
    // directory it always was, non-UTF-8 bytes included. Nothing is sent to S3 yet.
    // `local_outdir` is the index directory when there is one: the manifest and the
    // stale-partition sweep exist only there.
    // `mirror` is `--mirror-permissions`, or the index's own record of it: once an index's
    // partitions carry their sources' access, a later run that did not would add partitions
    // any user could read. It is resolved here, before any thread exists, since reading the
    // umask means setting it.
    let warn = |msg: &str| {
        if is_tty {
            eprintln!("{msg}");
        } else {
            eprintln!("{}", format_log_record(LogLevel::Warn, msg));
        }
    };
    let (sink, local_outdir, mirror) = match IndexLocator::parse(args.outdir.as_os_str())? {
        IndexLocator::Local(outdir) => {
            fs::create_dir_all(&outdir).with_context(|| {
                format!("Failed to create output directory: {}", outdir.display())
            })?;
            let outdir = outdir.canonicalize()?;
            let recorded = Manifest::load(&outdir)?;
            let mirror = mirror_access(&args, recorded.as_ref())?;
            let mut sink = LocalSink::new(outdir.clone());
            if let Some((ref access, _)) = mirror {
                sink = sink.mirroring(top_dir.clone(), access.clone());
            }
            let sink: Arc<dyn IndexSink> = Arc::new(sink);
            (sink, Some(outdir), mirror)
        }
        IndexLocator::S3(locator) => {
            if args.mirror_permissions.is_some() || args.admin_group.is_some() {
                anyhow::bail!(
                    "--mirror-permissions needs a local output directory; an s3:// index \
                     has no directories to carry permissions"
                );
            }
            let settings = S3Settings::resolve(&ProcessEnv)?;
            let sink: Arc<dyn IndexSink> = Arc::new(S3Sink::connect(&locator, &settings)?);
            (sink, None, None)
        }
    };
    let mirror_mode = mirror.as_ref().map(|(access, _)| access.mode);

    let schema = get_schema();

    // The split spec: the command line's, else the one the existing index was built with. A
    // `--partition` run must use the index's own layout, or its partitions would overlap the
    // ones already on disk and readers would count files twice.
    let existing = match local_outdir {
        Some(ref outdir) => Manifest::load(outdir)?,
        None => None,
    };
    let spec = split_spec(&args, existing.as_ref())?;
    if local_outdir.is_none() && !spec.is_default() {
        anyhow::bail!(
            "--split and --split-depth are supported only for a local output directory; an \
             s3:// index uses one partition per top-level directory"
        );
    }
    let existing_partitions = match local_outdir {
        Some(ref outdir) => list_partitions(outdir)?,
        None => Vec::new(),
    };
    let existing_spec = existing
        .as_ref()
        .map(|m| m.split.clone())
        .unwrap_or_default();
    if args.partition.is_some()
        && !existing_partitions.is_empty()
        && !spec.same_layout(&existing_spec)
    {
        anyhow::bail!(
            "The split settings differ from those of the existing index in {}; run without \
             --partition to rebuild it with the new layout",
            args.outdir.display()
        );
    }
    // Snapshots decide which directories are partitions and which files a partition holds,
    // so a partial run under another skip list would leave the index mixing the two. An index
    // from before any snapshot setting was recorded is not checked.
    let snapshots = SnapshotDirs::new(args.include_snapshots, &args.snapshot_dir);
    if let Some(ref m) = existing
        && args.partition.is_some()
        && let Some(ref indexed) = m.snapshot_dirs
        && *indexed != snapshots
    {
        anyhow::bail!(
            "The existing index in {} was built skipping snapshot directories: {}; this run \
             skips: {}. Repeat the index's --include-snapshots/--snapshot-dir setting, or run \
             without --partition to rebuild the whole index",
            args.outdir.display(),
            indexed.describe(),
            snapshots.describe()
        );
    }
    let size_label = size_mode_label(size_mode);
    if let Some(ref m) = existing
        && args.partition.is_some()
        && !m.size_mode.is_empty()
        && m.size_mode != size_label
    {
        let msg = format!(
            "warning: the existing index uses size mode '{}', this run uses '{}'",
            m.size_mode, size_label
        );
        if is_tty {
            eprintln!("{msg}");
        } else {
            eprintln!("{}", format_log_record(LogLevel::Warn, &msg));
        }
    }

    let (split_points, warnings) = resolve_split_points(&top_dir, &spec, &snapshots)?;
    for w in &warnings {
        let msg = format!("warning: {w}");
        if is_tty {
            eprintln!("{msg}");
        } else {
            eprintln!("{}", format_log_record(LogLevel::Warn, &msg));
        }
    }
    let keys = split_keys(&split_points);

    // Build and validate the partition filter: every name must be a partition this layout
    // has, so a typo fails before anything is written.
    let partition_filter: Option<HashSet<String>> = args
        .partition
        .as_ref()
        .map(|p| p.iter().map(|n| normalize_partition_arg(n)).collect());
    if let Some(ref pf) = partition_filter {
        for name in pf {
            if name == ROOT_PARTITION || keys.contains(name) {
                continue;
            }
            if let Some(dir) = snapshots.first_in_path(name) {
                anyhow::bail!(
                    "Partition '{}' is inside a {} directory, which is skipped as a snapshot; \
                     pass --include-snapshots to index snapshots",
                    name,
                    dir
                );
            }
            if top_dir.join(name).is_dir() {
                anyhow::bail!(
                    "Partition '{}' is not a split point in {}; its files belong to an \
                     enclosing partition",
                    name,
                    top_dir.display()
                );
            }
            anyhow::bail!("Partition '{}' not found in {}", name, top_dir.display());
        }
    }

    // The destination's own check, after every source-side one: an S3 prefix is listed once,
    // which reaches the bucket with the credentials, while any existing marker is still in
    // place. A local directory was created above and needs nothing more.
    sink.preflight()?;
    // The marker claims directory summaries only when every partition has one written with
    // its current chunks from this root: after a full run, or after a --partition run over an
    // index whose previous marker could already say so for the same root. Read now, before
    // the crawl clears that marker.
    let summaries = sink.writes_summaries()
        && (partition_filter.is_none() || sink.marker_claims_summaries(&top_dir)?);

    let stats = crawl(
        &top_dir,
        &sink,
        args.jobs,
        args.buffsize,
        size_mode,
        &schema,
        &split_points,
        partition_filter.as_ref(),
        args.recursive,
        args.allow_errors,
        &snapshots,
        mirror_mode,
        is_tty,
    )?;
    for note in sink.access_notes() {
        warn(&format!("warning: {note}"));
    }

    if let Some(ref outdir) = local_outdir {
        // A full run owns the whole index: a partition that is no longer a split point
        // would otherwise be read beside the one that now holds its files.
        if partition_filter.is_none() {
            let keep: HashSet<&str> = keys
                .iter()
                .map(String::as_str)
                .chain([ROOT_PARTITION])
                .collect();
            for key in &existing_partitions {
                if !keep.contains(key.as_str()) {
                    let n = remove_stale_partition(outdir, key)?;
                    if n > 0 && is_tty {
                        eprintln!(
                            "{:>12} stale partition {} ({} chunks)",
                            style("Removed").yellow().bold(),
                            key,
                            n
                        );
                    } else if n > 0 {
                        let msg = format!("Removed stale partition {} ({} chunks)", key, n);
                        eprintln!("{}", format_log_record(LogLevel::Info, &msg));
                    }
                }
            }
        }

        Manifest {
            version: MANIFEST_VERSION,
            root: top_dir.to_string_lossy().to_string(),
            split: spec.clone(),
            size_mode: size_label.clone(),
            snapshot_dirs: Some(snapshots.clone()),
            mirror: mirror_mode,
            admin_groups: mirror.as_ref().map(|(_, groups)| groups.clone()),
        }
        .save(outdir)
        .with_context(|| format!("Failed to write manifest in {}", outdir.display()))?;
        if let Some((ref access, _)) = mirror {
            apply_file_access(&outdir.join(MANIFEST_FILE), access)?;
        }
    }

    let elapsed = start_time.elapsed();
    let mut summary_info = if stats.pruned > 0 {
        format!(", pruned {} stale", stats.pruned)
    } else {
        String::new()
    };
    if stats.vanished > 0 {
        summary_info.push_str(&format!(", {} vanished", stats.vanished));
    }
    if stats.errors > 0 {
        summary_info.push_str(&format!(", {} errors", stats.errors));
    }
    if stats.lossy_paths > 0 {
        summary_info.push_str(&format!(", {} non-UTF-8", stats.lossy_paths));
    }

    if is_tty {
        eprintln!(
            "{:>12} {} files ({}) in {:.2}s{}",
            style("Completed").green().bold(),
            format_count(stats.files),
            format_bytes(stats.bytes),
            elapsed.as_secs_f64(),
            summary_info
        );
    } else {
        let msg = format!(
            "Completed {} files ({}) in {:.2}s{}",
            format_count(stats.files),
            format_bytes(stats.bytes),
            elapsed.as_secs_f64(),
            summary_info
        );
        eprintln!("{}", format_log_record(LogLevel::Info, &msg));
    }

    // Fail loud: an unreadable region was skipped, so the index is incomplete. The
    // reachable files were still written and the offending paths already reported;
    // --allow-errors opts into indexing what is reachable and exiting 0 instead.
    if stats.errors > 0 && !args.allow_errors {
        anyhow::bail!(
            "encountered {} unreadable path(s); the index is incomplete — \
             re-run with --allow-errors to index reachable files and exit 0",
            stats.errors
        );
    }

    // Attest to the run only now: every partition was walked and finalized, and any
    // errors along the way were explicitly tolerated. Every failure path above returns
    // before this point, leaving the index unmarked. The recorded counts keep an
    // --allow-errors run honest about what it skipped.
    //
    // Known limitation: the marker describes the whole index but its counts come from this
    // run alone. A partition-scoped run (--partition) still clears the marker and rewrites
    // it from its own stats, so a later clean run over one partition records errors=0 and
    // retires the warning while other partitions' skipped regions remain unindexed.
    let completed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let format = if is_nested(&keys) {
        NESTED_INDEX_FORMAT_VERSION
    } else {
        INDEX_FORMAT_VERSION
    };
    let mut marker = completion_marker_contents_for(&stats, completed_at, format);
    if summaries {
        marker.push_str(&summary_claim_lines(&top_dir));
    }
    sink.write_marker(&marker)?;

    // The run is attested; say so on the record. The `Completed` summary above already
    // carried the counts, but only this line names the marker — without it a script
    // cannot tell attestation apart from a run that printed a summary and then failed
    // to write.
    if !is_tty {
        let msg = format!(
            "Marker {} written ({} files, {}{})",
            sink.marker_location(),
            format_count(stats.files),
            format_bytes(stats.bytes),
            summary_info
        );
        eprintln!("{}", format_log_record(LogLevel::Info, &msg));
    }

    Ok(())
}
