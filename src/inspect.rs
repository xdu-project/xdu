//! `xdu-inspect`: what an index is, whether the readers will accept it, and how fresh it is.
//!
//! Everything but the scan comes from three places that hold no file rows: the completion
//! marker, the manifest, and the Parquet footers, whose row counts are exact. So the summary
//! of a 755M-file index costs a listing and a footer read per chunk, not a pass over the
//! data. The marker's counts describe the last run only, since a `--partition` run rewrites
//! it from its own stats; the footers describe what is on disk, so the two are shown side by
//! side and a disagreement is reported rather than resolved.
//!
//! The readers' marker gates refuse an index without a version and warn on one without a
//! marker. This tool reports on exactly those indexes, so it reads the marker itself and
//! never refuses: the verdict is its exit status.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use duckdb::{Connection, params_from_iter};
use parquet::file::reader::{FileReader, SerializedFileReader};
use rayon::prelude::*;
use serde_json::{Value, json};

use crate::layout::Manifest;
use crate::report::{Cell, Table, human};
use crate::{
    IndexLocator, MarkerRead, NESTED_INDEX_FORMAT_VERSION, SUPPORTED_INDEX_FORMATS, format_bytes,
    format_epoch, index_glob, index_glob_s3, parquet_source,
};

/// One Parquet chunk: its partition, the rows its footer counts, its size and its mtime.
#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    pub partition: String,
    pub rows: i64,
    pub bytes: i64,
    pub modified: i64,
}

/// The index root as the glob spells it, so each chunk's file name starts with it.
fn prefix(index: &IndexLocator) -> String {
    match index {
        IndexLocator::Local(path) => path.display().to_string(),
        IndexLocator::S3(locator) => locator.to_string(),
    }
}

fn glob(index: &IndexLocator) -> String {
    match index {
        IndexLocator::Local(path) => index_glob(path, None),
        IndexLocator::S3(locator) => index_glob_s3(locator, None),
    }
}

/// Footer reads in flight at once for a local index. Each read is one stat and one short read
/// at the file's end, and on network storage its cost is the round trip, not the CPU: read one
/// after another, the 7,606 chunks of a 755M-file index on VAST took 10 s warm and 21 s cold
/// for under 4 s of CPU; sixteen at a time, 0.4 s.
const FOOTER_READERS: usize = 16;

/// Every chunk of a local index's `partitions`, with its footer's row count, size and
/// modification time, sorted by path.
///
/// The partitions come from `layout::readable_partitions`, so a directory this process cannot
/// open is already left out, as DuckDB's glob leaves it out for every reader. Only files named
/// `*.parquet` count, as for the glob, so a `.partial` from a running crawl is not read.
pub fn local_chunks(index: &Path, partitions: &[String]) -> Result<Vec<Chunk>> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for key in partitions {
        let dir = index.join(key);
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("Listing {}", dir.display()))?
        {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "parquet") && path.is_file() {
                files.push((key.clone(), path));
            }
        }
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(FOOTER_READERS)
        .build()?;
    pool.install(|| {
        files
            .par_iter()
            .map(|(key, path)| {
                read_chunk(key, path).with_context(|| format!("Reading {}", path.display()))
            })
            .collect()
    })
}

fn read_chunk(partition: &str, path: &Path) -> Result<Chunk> {
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    let rows = SerializedFileReader::new(file)?
        .metadata()
        .file_metadata()
        .num_rows();
    Ok(Chunk {
        partition: partition.to_string(),
        rows,
        bytes: meta.len() as i64,
        modified: meta.mtime(),
    })
}

/// Every chunk DuckDB can list, with its footer's row count, size and modification time: the
/// route for an S3 index, where DuckDB's `httpfs` is the transport.
///
/// The glob is bound, for a local index as for an S3 one. `read_blob` reads no content
/// unless the content column is selected, and `parquet_file_metadata` reads footers only.
/// A directory this process cannot open is skipped by the glob, as it is for every reader.
pub fn chunks(conn: &Connection, index: &IndexLocator) -> Result<Vec<Chunk>> {
    let glob = glob(index);
    let listed: i64 = conn.query_row("SELECT count(*) FROM glob(?)", [&glob], |r| r.get(0))?;
    if listed == 0 {
        return Ok(Vec::new());
    }
    // `last_modified` is a TIMESTAMP WITH TIME ZONE, whose `epoch` needs the ICU extension,
    // which is not linked and never downloaded; `epoch_us` is core.
    let sql = "SELECT b.filename, m.num_rows, b.size, epoch_us(b.last_modified) // 1000000 \
               FROM read_blob(?) b JOIN parquet_file_metadata(?) m ON m.file_name = b.filename \
               ORDER BY b.filename";
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params_from_iter([&glob, &glob]))?;
    let prefix = prefix(index);
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        out.push(Chunk {
            partition: partition_of(&name, &prefix).to_string(),
            rows: row.get(1)?,
            bytes: row.get(2)?,
            modified: row.get(3)?,
        });
    }
    Ok(out)
}

/// The partition key of a chunk file: its directory relative to the index root.
fn partition_of<'a>(file: &'a str, prefix: &str) -> &'a str {
    let rel = file
        .strip_prefix(prefix)
        .map(|r| r.trim_start_matches('/'))
        .unwrap_or(file);
    rel.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The chunks of one partition, summed.
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionSummary {
    pub name: String,
    pub files: i64,
    pub chunks: i64,
    pub bytes: i64,
    /// The newest chunk's modification time: when the partition was last written.
    pub written: i64,
}

pub fn by_partition(chunks: &[Chunk]) -> Vec<PartitionSummary> {
    let mut map: BTreeMap<&str, PartitionSummary> = BTreeMap::new();
    for c in chunks {
        let p = map
            .entry(c.partition.as_str())
            .or_insert_with(|| PartitionSummary {
                name: c.partition.clone(),
                files: 0,
                chunks: 0,
                bytes: 0,
                written: c.modified,
            });
        p.files += c.rows;
        p.chunks += 1;
        p.bytes += c.bytes;
        p.written = p.written.max(c.modified);
    }
    map.into_values().collect()
}

/// What the completion marker says about the index, in the readers' terms.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// A marker with a format this xdu reads: the readers accept the index.
    Complete,
    /// No marker: a failed or running crawl, or an index older than the marker.
    Incomplete,
    /// Something at the marker path that is not a small regular file.
    MarkerUnreadable,
    /// An S3 marker over the read limit, never fetched.
    MarkerOversized(u64),
    /// A marker with no `format=` key.
    Unversioned,
    /// A marker naming a format this xdu does not read.
    UnsupportedFormat(u32),
}

impl Status {
    pub fn of(marker: &MarkerRead) -> Status {
        match marker {
            MarkerRead::Absent => Status::Incomplete,
            MarkerRead::Unreadable => Status::MarkerUnreadable,
            MarkerRead::Oversized(n) => Status::MarkerOversized(*n),
            MarkerRead::Body(body) => match crate::completion_marker_format(body) {
                Some(v) if SUPPORTED_INDEX_FORMATS.contains(&v) => Status::Complete,
                Some(v) => Status::UnsupportedFormat(v),
                None => Status::Unversioned,
            },
        }
    }

    /// True when the readers query the index; the exit status is 0 only then.
    pub fn usable(&self) -> bool {
        *self == Status::Complete
    }

    pub fn label(&self) -> &'static str {
        match self {
            Status::Complete => "complete",
            Status::Incomplete => "incomplete",
            Status::MarkerUnreadable => "marker-unreadable",
            Status::MarkerOversized(_) => "marker-oversized",
            Status::Unversioned => "unversioned",
            Status::UnsupportedFormat(_) => "unsupported-format",
        }
    }

    fn describe(&self) -> String {
        match self {
            Status::Complete => "complete".into(),
            Status::Incomplete => "incomplete: no completion marker, so the crawl failed, is \
                                   still running, or predates the marker"
                .into(),
            Status::MarkerUnreadable => {
                "unknown: the completion marker is not a small regular file".into()
            }
            Status::MarkerOversized(n) => {
                format!("unknown: the completion marker is {n} bytes, over the read limit")
            }
            Status::Unversioned => "unversioned: the marker states no index format, so the \
                                    readers refuse it; re-index"
                .into(),
            Status::UnsupportedFormat(v) => {
                format!("unsupported: index format {v}, which this xdu does not read; re-index")
            }
        }
    }
}

/// The `key=value` lines of a marker body.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MarkerFields(BTreeMap<String, String>);

impl MarkerFields {
    pub fn parse(body: &str) -> Self {
        let mut map = BTreeMap::new();
        for line in body.lines() {
            if let Some((k, v)) = line.split_once('=') {
                map.entry(k.trim().to_string())
                    .or_insert_with(|| v.trim().to_string());
            }
        }
        MarkerFields(map)
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn int(&self, key: &str) -> Option<i64> {
        self.0.get(key).and_then(|v| v.parse().ok())
    }
}

/// What `--scan` reads from the rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Scan {
    pub files: i64,
    pub bytes: i64,
    pub users: i64,
    pub groups: i64,
    pub mtime_min: Option<i64>,
    pub mtime_max: Option<i64>,
    pub ctime_max: Option<i64>,
    /// The least and greatest path, read only when no manifest records the root.
    pub paths: Option<(String, String)>,
}

/// One statement over every row. The path column is the costly one to read, so it is named
/// only when `paths` asks for it.
pub fn scan(conn: &Connection, index: &IndexLocator, paths: bool) -> Result<Scan> {
    let (from, params) = parquet_source(index, None, false);
    let extra = if paths { ", min(path), max(path)" } else { "" };
    let sql = format!(
        "SELECT count(*), coalesce(sum(size), 0)::BIGINT, count(DISTINCT uid), \
         count(DISTINCT gid), min(mtime), max(mtime), max(ctime){extra} FROM {from}"
    );
    let scan = conn.query_row(&sql, params_from_iter(&params), |r| {
        let paths = if paths {
            match (
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ) {
                (Some(lo), Some(hi)) => Some((lo, hi)),
                _ => None,
            }
        } else {
            None
        };
        Ok(Scan {
            files: r.get(0)?,
            bytes: r.get(1)?,
            users: r.get(2)?,
            groups: r.get(3)?,
            mtime_min: r.get(4)?,
            mtime_max: r.get(5)?,
            ctime_max: r.get(6)?,
            paths,
        })
    })?;
    Ok(scan)
}

/// Where the crawl root came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootSource {
    Manifest,
    Paths,
}

/// Everything `xdu-inspect` prints.
#[derive(Clone, Debug)]
pub struct Inspection {
    pub index: String,
    pub status: Status,
    pub marker: Option<MarkerFields>,
    pub manifest: Option<Manifest>,
    /// The manifest's read error, reported rather than fatal.
    pub manifest_error: Option<String>,
    pub root: Option<(String, RootSource)>,
    pub partitions: Vec<PartitionSummary>,
    pub chunks: i64,
    /// Directories this process could not list, whose partitions the counts leave out.
    pub unreadable: Vec<String>,
    pub scan: Option<Scan>,
    pub now: i64,
}

impl Inspection {
    pub fn files(&self) -> i64 {
        self.partitions.iter().map(|p| p.files).sum()
    }

    pub fn index_bytes(&self) -> i64 {
        self.partitions.iter().map(|p| p.bytes).sum()
    }

    fn written_range(&self) -> Option<(i64, i64)> {
        let oldest = self.partitions.iter().map(|p| p.written).min()?;
        let newest = self.partitions.iter().map(|p| p.written).max()?;
        Some((oldest, newest))
    }

    fn format_version(&self) -> Option<i64> {
        self.marker.as_ref().and_then(|m| m.int("format"))
    }

    /// Caveats a reader of the numbers needs, in the order they bear on them.
    pub fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if !self.unreadable.is_empty() {
            notes.push(format!(
                "{} director{} of the index {} not readable by you; the partition and file \
                 counts leave out the partitions in {}.",
                self.unreadable.len(),
                if self.unreadable.len() == 1 {
                    "y"
                } else {
                    "ies"
                },
                if self.unreadable.len() == 1 {
                    "is"
                } else {
                    "are"
                },
                if self.unreadable.len() == 1 {
                    "it"
                } else {
                    "them"
                },
            ));
        }
        if let Some(marked) = self.marker.as_ref().and_then(|m| m.int("files"))
            && marked != self.files()
            && self.unreadable.is_empty()
        {
            notes.push(format!(
                "The marker counts {} files and the chunks hold {}. The marker records the \
                 last run only, and a --partition run rewrites it with that partition's counts.",
                human(&Cell::Count(marked)),
                human(&Cell::Count(self.files())),
            ));
        }
        if let Some(ref e) = self.manifest_error {
            notes.push(format!("The manifest could not be read: {e}"));
        }
        if self.root.is_none() && !self.partitions.is_empty() {
            notes
                .push("No manifest records the crawl root; --scan finds it from the paths.".into());
        }
        notes
    }

    pub fn render_text(&self, with_partitions: bool) -> String {
        let mut lines: Vec<(&str, String)> = Vec::new();
        lines.push(("Index", self.index.clone()));
        lines.push(("Status", self.status.describe()));
        lines.push((
            "Root",
            match self.root {
                Some((ref r, RootSource::Manifest)) => r.clone(),
                Some((ref r, RootSource::Paths)) => format!("{r} (from the paths)"),
                None => "not recorded".into(),
            },
        ));
        let marker = self.marker.as_ref();
        if let Some(t) = marker.and_then(|m| m.int("completed_at")) {
            lines.push((
                "Indexed",
                format!("{} UTC ({})", format_epoch(t), self.ago(t)),
            ));
        }
        if let Some(m) = marker {
            let version = m
                .text("xdu")
                .map_or("unknown xdu".into(), |v| format!("xdu {v}"));
            let format = match self.format_version() {
                Some(v) => format!("index format {v} ({})", layout_name(v)),
                None => "no index format".into(),
            };
            lines.push(("Written by", format!("{version}, {format}")));
        }
        lines.push((
            "Files",
            format!(
                "{} in {} partition{}",
                human(&Cell::Count(self.files())),
                human(&Cell::Count(self.partitions.len() as i64)),
                if self.partitions.len() == 1 { "" } else { "s" },
            ),
        ));
        if let Some(m) = marker
            && let Some(files) = m.int("files")
        {
            let bytes = m.int("bytes").map_or(String::new(), |b| {
                format!(", {}", format_bytes(b.max(0) as u64))
            });
            lines.push((
                "Last run",
                format!("{} files{bytes}", human(&Cell::Count(files))),
            ));
            lines.push((
                "Skipped",
                format!(
                    "{} errors, {} vanished, {} non-UTF-8 paths",
                    m.int("errors").unwrap_or(0),
                    m.int("vanished").unwrap_or(0),
                    m.int("lossy_paths").unwrap_or(0),
                ),
            ));
        }
        if let Some(ref man) = self.manifest {
            lines.push(("Size mode", man.size_mode.clone()));
            let split = man.split.normalized();
            let mut text = format!("depth {}", split.depth);
            if !split.patterns.is_empty() {
                text.push_str(&format!(", and {}", split.patterns.join(", ")));
            }
            lines.push(("Split", text));
            lines.push((
                "Snapshots",
                match man.snapshot_dirs {
                    None => "not recorded".into(),
                    Some(ref d) if d.names().is_empty() => "included".into(),
                    Some(ref d) => format!("{} skipped", d.names().join(", ")),
                },
            ));
            lines.push((
                "Permissions",
                match man.mirror {
                    None => "not mirrored".into(),
                    Some(mode) => match man.admin_groups {
                        Some(ref g) if !g.0.is_empty() => format!(
                            "mirrored from the source ({}), admin group{} {}",
                            mode.as_str(),
                            if g.0.len() == 1 { "" } else { "s" },
                            g.0.join(", ")
                        ),
                        _ => format!("mirrored from the source ({})", mode.as_str()),
                    },
                },
            ));
        }
        if !self.unreadable.is_empty() {
            lines.push((
                "Unreadable",
                format!("{} directories not readable by you", self.unreadable.len()),
            ));
        }
        if let Some((oldest, newest)) = self.written_range() {
            let text = if newest - oldest < 60 {
                format!("{} UTC", format_epoch(newest))
            } else {
                format!("{} to {} UTC", format_epoch(oldest), format_epoch(newest))
            };
            lines.push(("Written", text));
        }
        if self.chunks > 0 {
            let mut text = format!(
                "{} in {} chunks",
                format_bytes(self.index_bytes() as u64),
                human(&Cell::Count(self.chunks)),
            );
            if self.files() > 0 {
                let per_million = self.index_bytes() as f64 * 1e6 / self.files() as f64;
                text.push_str(&format!(
                    ", {} per million files",
                    format_bytes(per_million.round() as u64)
                ));
            }
            lines.push(("Index size", text));
        }
        if let Some(ref s) = self.scan {
            lines.push((
                "Scanned",
                format!(
                    "{} files, {}",
                    human(&Cell::Count(s.files)),
                    format_bytes(s.bytes.max(0) as u64)
                ),
            ));
            lines.push((
                "Owners",
                format!(
                    "{} users, {} groups",
                    human(&Cell::Count(s.users)),
                    human(&Cell::Count(s.groups))
                ),
            ));
            if let (Some(lo), Some(hi)) = (s.mtime_min, s.mtime_max) {
                lines.push((
                    "Modified",
                    format!("{} to {} UTC", format_epoch(lo), format_epoch(hi)),
                ));
            }
            if let Some(c) = s.ctime_max {
                lines.push(("Last change", format!("{} UTC", format_epoch(c))));
            }
        }
        let width = lines.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
        let mut out = String::new();
        for (k, v) in &lines {
            out.push_str(&format!("{k:width$}  {v}\n"));
        }
        for note in self.notes() {
            out.push_str(&format!("Note: {note}\n"));
        }
        if with_partitions {
            out.push('\n');
            out.push_str(
                &self
                    .partition_table()
                    .render(crate::cli::ReportFormat::Table),
            );
        }
        out
    }

    fn partition_table(&self) -> Table {
        Table {
            title: "Partitions".into(),
            columns: vec!["partition", "files", "chunks", "size", "written"],
            rows: self
                .partitions
                .iter()
                .map(|p| {
                    vec![
                        Cell::Text(p.name.clone()),
                        Cell::Count(p.files),
                        Cell::Count(p.chunks),
                        Cell::Bytes(p.bytes),
                        Cell::Time(p.written),
                    ]
                })
                .collect(),
            footer: None,
        }
    }

    pub fn render_json(&self, with_partitions: bool) -> String {
        let marker = self.marker.as_ref().map(|m| {
            json!({
                "xdu": m.text("xdu"),
                "completed_at": m.int("completed_at"),
                "files": m.int("files"),
                "bytes": m.int("bytes"),
                "errors": m.int("errors"),
                "vanished": m.int("vanished"),
                "lossy_paths": m.int("lossy_paths"),
                "format": m.int("format"),
            })
        });
        let manifest = self.manifest.as_ref().map(|m| {
            let split = m.split.normalized();
            json!({
                "root": m.root,
                "size_mode": m.size_mode,
                "split": { "depth": split.depth, "patterns": split.patterns },
                "snapshot_dirs": m.snapshot_dirs.as_ref().map(|d| d.names().to_vec()),
                "mirror_permissions": m.mirror.is_some(),
                "mirror_mode": m.mirror.map(|mode| mode.as_str()),
                // `admin_group` is the key this output carried before the list, kept for the
                // scripts that read it: the first group, or none, as `_xdu.json` keeps it.
                "admin_group": m.admin_groups.as_ref().map(|g| g.0.first().map_or("none", String::as_str)),
                "admin_groups": m.admin_groups.as_ref().map(|g| g.0.clone()),
            })
        });
        let (oldest, newest) = match self.written_range() {
            Some((o, n)) => (Some(o), Some(n)),
            None => (None, None),
        };
        let scan = self.scan.as_ref().map(|s| {
            json!({
                "files": s.files,
                "bytes": s.bytes,
                "users": s.users,
                "groups": s.groups,
                "mtime_min": s.mtime_min,
                "mtime_max": s.mtime_max,
                "ctime_max": s.ctime_max,
            })
        });
        let mut v = json!({
            "index": self.index,
            "status": self.status.label(),
            "usable": self.status.usable(),
            "root": self.root.as_ref().map(|(r, _)| r),
            "root_source": self.root.as_ref().map(|(_, s)| match s {
                RootSource::Manifest => "manifest",
                RootSource::Paths => "paths",
            }),
            "marker": marker,
            "manifest": manifest,
            "files": self.files(),
            "partitions": self.partitions.len(),
            "chunks": self.chunks,
            "index_bytes": self.index_bytes(),
            "written_oldest": oldest,
            "written_newest": newest,
            "unreadable": self.unreadable,
            "scan": scan,
            "notes": self.notes(),
        });
        if with_partitions {
            v["partition_list"] = Value::Array(
                self.partitions
                    .iter()
                    .map(|p| {
                        json!({
                            "partition": p.name,
                            "files": p.files,
                            "chunks": p.chunks,
                            "bytes": p.bytes,
                            "written": p.written,
                        })
                    })
                    .collect(),
            );
        }
        format!("{}\n", serde_json::to_string_pretty(&v).unwrap_or_default())
    }

    fn ago(&self, t: i64) -> String {
        let secs = self.now - t;
        if secs < 0 {
            "in the future".into()
        } else if secs < 2 * 3600 {
            format!("{} minutes ago", secs / 60)
        } else if secs < 2 * 86_400 {
            format!("{} hours ago", secs / 3600)
        } else {
            format!("{} days ago", secs / 86_400)
        }
    }
}

fn layout_name(format: i64) -> &'static str {
    if format == NESTED_INDEX_FORMAT_VERSION as i64 {
        "nested"
    } else {
        "flat"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_is_the_chunk_directory_below_the_root() {
        assert_eq!(partition_of("/idx/alice/000000.parquet", "/idx"), "alice");
        assert_eq!(
            partition_of("/idx/projects/big/000003.parquet", "/idx"),
            "projects/big"
        );
        assert_eq!(
            partition_of("s3://b/p/__root__/000000.parquet", "s3://b/p"),
            "__root__"
        );
    }

    #[test]
    fn partitions_sum_their_chunks_and_take_the_newest_time() {
        let c = |p: &str, rows, bytes, modified| Chunk {
            partition: p.into(),
            rows,
            bytes,
            modified,
        };
        let parts = by_partition(&[c("b", 5, 50, 10), c("a", 1, 10, 30), c("b", 2, 20, 40)]);
        assert_eq!(parts.len(), 2);
        assert_eq!((parts[0].name.as_str(), parts[0].files), ("a", 1));
        assert_eq!(
            (
                parts[1].files,
                parts[1].chunks,
                parts[1].bytes,
                parts[1].written
            ),
            (7, 2, 70, 40)
        );
    }

    #[test]
    fn status_follows_the_readers_gates() {
        assert_eq!(Status::of(&MarkerRead::Absent), Status::Incomplete);
        assert_eq!(
            Status::of(&MarkerRead::Body("format=2\n".into())),
            Status::Complete
        );
        assert_eq!(
            Status::of(&MarkerRead::Body("format=3\n".into())),
            Status::Complete
        );
        assert_eq!(
            Status::of(&MarkerRead::Body("format=9\n".into())),
            Status::UnsupportedFormat(9)
        );
        assert_eq!(
            Status::of(&MarkerRead::Body("files=1\n".into())),
            Status::Unversioned
        );
        assert!(!Status::Incomplete.usable());
    }

    #[test]
    fn marker_fields_take_the_first_of_a_key() {
        let m = MarkerFields::parse("xdu=0.6.0\nfiles=12\nfiles=99\n bytes = 7\nnoise\n");
        assert_eq!(m.text("xdu"), Some("0.6.0"));
        assert_eq!(m.int("files"), Some(12));
        assert_eq!(m.int("bytes"), Some(7));
        assert_eq!(m.int("errors"), None);
    }
}
