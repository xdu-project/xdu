//! CLI argument definitions for all xdu binaries.
//!
//! These are extracted into a shared module so that `gen-completions` can
//! access the `clap::Command` objects via `CommandFactory::command()`.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Arguments for `xdu` — the filesystem indexer.
#[derive(Parser, Debug)]
#[command(
    name = "xdu",
    version,
    about = "Build a distributed file metadata index in Parquet format",
    after_help = "\
Examples:
  xdu /data/scratch -o /index/scratch -j 8
  xdu /data/scratch -o /index/scratch --partition alice,bob
  xdu /data/scratch -o /index/scratch --split 'projects/*'
  xdu /data/scratch -o /index/scratch --split-depth 2
  xdu /data/scratch -o /index/scratch --apparent-size
  xdu /data/scratch -o /index/scratch --block-size 128K
  xdu /data/scratch -o s3://indexes/scratch

Partitioning:
  Each split point (a directory relative to DIR) gets its own partition, stored in
  OUTDIR/<path>/. A file goes to the deepest split point containing it; files no split
  point claims go to OUTDIR/__root__/. By default every top-level directory is a split
  point. The split settings are saved in OUTDIR/_xdu.json and reused by later runs."
)]
pub struct XduArgs {
    /// Top-level directory to index
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,

    /// Output directory for the Parquet index, or s3://BUCKET/PREFIX to build it into S3
    #[arg(short, long, value_name = "DIR")]
    pub outdir: PathBuf,

    /// Number of parallel threads
    #[arg(short, long, default_value = "4", env = "XDU_JOBS")]
    pub jobs: usize,

    /// Number of records per output chunk
    #[arg(short = 'B', long, default_value = "100000")]
    pub buffsize: usize,

    /// Report apparent sizes (file length) rather than disk usage.
    /// By default, xdu reports actual disk usage from st_blocks.
    #[arg(long)]
    pub apparent_size: bool,

    /// Round sizes up to this block size (e.g., 128K, 1M).
    /// Useful when st_blocks is inaccurate (e.g., over NFS) and you know the filesystem block size.
    /// Implies --apparent-size for the base size, then rounds up.
    #[arg(short = 'k', long, value_name = "SIZE")]
    pub block_size: Option<String>,

    /// Index only specific partitions (comma-separated, e.g. alice,projects/big, or __root__).
    #[arg(short, long, value_name = "NAMES", value_delimiter = ',')]
    pub partition: Option<Vec<String>>,

    /// With --partition, also re-index the partitions nested below the given ones.
    #[arg(short, long, requires = "partition")]
    pub recursive: bool,

    /// Make every directory down to depth N its own partition (0 = only --split paths).
    /// [default: the existing index's setting, or 1]
    #[arg(long, value_name = "N")]
    pub split_depth: Option<usize>,

    /// Further directories to make their own partitions (relative to DIR, comma-separated).
    /// `*` and `?` match within a path component, e.g. 'projects/*'.
    #[arg(long, value_name = "PATHS", value_delimiter = ',')]
    pub split: Vec<String>,

    /// Read --split paths from a file (one per line; blank lines and # comments ignored).
    #[arg(long, value_name = "FILE")]
    pub split_file: Option<PathBuf>,

    /// Continue past unreadable files or directories instead of failing the run.
    /// By default an unreadable region (permission or I/O error) makes xdu exit
    /// non-zero so a silently-incomplete index is never mistaken for a complete one;
    /// with this flag those errors are downgraded to warnings and the crawl indexes
    /// every reachable file and exits 0. Vanished-file races are always tolerated.
    #[arg(long)]
    pub allow_errors: bool,

    /// Also index snapshot directories. By default directories named .snapshots (GPFS) or
    /// .snapshot (NetApp, PowerScale, VAST), and any named with --snapshot-dir, are skipped:
    /// each snapshot is a copy of the tree around it, so indexing it counts the same files
    /// again. A --partition run must use the index's existing setting.
    #[arg(long)]
    pub include_snapshots: bool,

    /// Also skip directories named NAME as snapshots, in addition to .snapshots and
    /// .snapshot. Matched literally at any depth. Repeat for several names.
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with = "include_snapshots",
        value_parser = crate::layout::parse_snapshot_dir
    )]
    pub snapshot_dir: Vec<String>,

    /// Give each partition directory of the index the read and search access its source
    /// directory grants its owner, its group and others, so each reads only their own
    /// partitions. acl (the default) grants the owner and group by POSIX ACL entries and
    /// fails up front on a filesystem without them; chown gives the directory the source's
    /// group instead, and cannot grant the source's owner or the admin group. Write access
    /// stays with the crawler, and the source's own ACLs are not copied. Local output only.
    /// Recorded in the index, so every later run applies it too.
    #[arg(
        long,
        value_name = "HOW",
        num_args = 0..=1,
        default_missing_value = "acl",
        require_equals = true
    )]
    pub mirror_permissions: Option<MirrorMode>,

    /// With --mirror-permissions, the groups given read and search access to every index
    /// directory, so their members read the whole index: a comma-separated list of names or
    /// gids, or none. Default: the index's recorded groups, else none. Recorded in the index.
    #[arg(long, value_name = "GROUP,...", value_parser = parse_admin_groups)]
    pub admin_group: Option<AdminGroups>,
}

/// The groups `--admin-group` names, in order, without repeats; empty for `none`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdminGroups(pub Vec<String>);

impl AdminGroups {
    /// The groups as `--admin-group` takes them: a comma-separated list, or none.
    pub fn to_arg(&self) -> String {
        if self.0.is_empty() {
            "none".into()
        } else {
            self.0.join(",")
        }
    }

    /// The same groups in any order, which is what decides whether two runs grant the same.
    pub fn same_set(&self, other: &AdminGroups) -> bool {
        let mut a = self.0.clone();
        let mut b = other.0.clone();
        a.sort();
        b.sort();
        a == b
    }
}

pub fn parse_admin_groups(s: &str) -> Result<AdminGroups, String> {
    if s.trim() == "none" {
        return Ok(AdminGroups::default());
    }
    let mut groups: Vec<String> = Vec::new();
    for g in s.split(',').map(str::trim) {
        if g.is_empty() || g == "none" {
            return Err(format!(
                "'{s}' is not a list of groups: name each group once, separated by commas, \
                 or give none alone"
            ));
        }
        if !groups.iter().any(|seen| seen == g) {
            groups.push(g.to_string());
        }
    }
    Ok(AdminGroups(groups))
}

/// How `--mirror-permissions` carries a source directory's access into the index.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirrorMode {
    /// Named POSIX ACL entries; the directory keeps the crawler's owner and group
    Acl,
    /// The source's group as the directory's group; for filesystems without POSIX ACLs
    Chown,
}

impl MirrorMode {
    /// The name `_xdu.json` records and the flag takes.
    pub fn as_str(self) -> &'static str {
        match self {
            MirrorMode::Acl => "acl",
            MirrorMode::Chown => "chown",
        }
    }
}

/// Arguments for `xdu-find` — the index query tool.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-find",
    version,
    about = "Query a file metadata index for matching paths",
    after_help = "Examples:
  xdu-find -i /index/scratch -p '*.py' --min-size 1M
  xdu-find -i /index/scratch --older-than 90 -f size
  xdu-find -i /index/scratch -u alice --count
  xdu-find -i /index/scratch --regex -p '\\.tmp$' --older-than 30 --count
  xdu-find -i /index/scratch --top 10"
)]
pub struct XduFindArgs {
    /// Path to the Parquet index directory
    #[arg(short, long, value_name = "DIR", env = "XDU_INDEX")]
    pub index: PathBuf,

    /// Glob pattern to match paths (e.g., '*.py'); see --regex for regular expressions
    #[arg(short, long, value_name = "PATTERN")]
    pub pattern: Option<String>,

    /// Interpret --pattern as a regular expression instead of a glob
    #[arg(long)]
    pub regex: bool,

    /// Filter by partition (a top-level directory, or a nested path like projects/big);
    /// includes the partitions nested below it
    #[arg(short = 'u', long, value_name = "NAME")]
    pub partition: Option<String>,

    /// Minimum file size (e.g., 1K, 10M, 1G)
    #[arg(long, value_name = "SIZE")]
    pub min_size: Option<String>,

    /// Maximum file size (e.g., 1K, 10M, 1G)
    #[arg(long, value_name = "SIZE")]
    pub max_size: Option<String>,

    /// Files not accessed in N days
    #[arg(long, value_name = "DAYS")]
    pub older_than: Option<u64>,

    /// Files accessed within N days
    #[arg(long, value_name = "DAYS")]
    pub newer_than: Option<u64>,

    /// Files owned by this user (name or numeric uid)
    #[arg(long, value_name = "USER")]
    pub owner: Option<String>,

    /// Files owned by this group (name or numeric gid)
    #[arg(long, value_name = "GROUP")]
    pub group: Option<String>,

    /// Permission filter: bare octal matches exactly (644), /OCTAL matches when
    /// any listed bit is set (/002), &OCTAL when all are (&4000)
    #[arg(long, value_name = "SPEC")]
    pub mode: Option<String>,

    /// Files not modified in N days
    #[arg(long, value_name = "DAYS")]
    pub mtime_older_than: Option<u64>,

    /// Files modified within N days
    #[arg(long, value_name = "DAYS")]
    pub mtime_newer_than: Option<u64>,

    /// Files whose status (ctime) has not changed in N days
    #[arg(long, value_name = "DAYS")]
    pub ctime_older_than: Option<u64>,

    /// Files whose status (ctime) changed within N days
    #[arg(long, value_name = "DAYS")]
    pub ctime_newer_than: Option<u64>,

    /// Output format: path (default), size, atime, csv, json, or a comma-separated list of
    /// fields (path, size, uid, gid, mode, atime, mtime, ctime), e.g. path,size,mtime
    #[arg(short, long, default_value = "path")]
    pub format: String,

    /// With a field list: print CSV with a header row and raw values, instead of
    /// tab-separated human-readable values
    #[arg(long)]
    pub csv: bool,

    /// Limit number of results
    #[arg(short, long)]
    pub limit: Option<usize>,

    /// Count matching records instead of listing them
    #[arg(short, long)]
    pub count: bool,

    /// Show top N partitions by file count (for identifying large partitions)
    #[arg(long, value_name = "N")]
    pub top: Option<usize>,
}

/// Arguments for `xdu-view` — the interactive TUI explorer.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-view",
    version,
    about = "Interactive TUI for exploring a file metadata index",
    after_help = "\
Examples:
  xdu-view -i /index/scratch
  xdu-view -i /index/scratch -u alice
  xdu-view -i /index/scratch --older-than 90 --sort size
  xdu-view -i /index/snap-wed --compare /index/snap-mon --sort delta"
)]
pub struct XduViewArgs {
    /// Path to the Parquet index directory
    #[arg(short, long, value_name = "DIR", env = "XDU_INDEX")]
    pub index: PathBuf,

    /// Initial partition to view: a top-level directory or a nested path (optional, shows
    /// the partition list if omitted)
    #[arg(short = 'u', long, value_name = "NAME")]
    pub partition: Option<String>,

    /// Glob pattern to match paths (e.g., '*.py'); see --regex for regular expressions
    #[arg(short, long, value_name = "PATTERN")]
    pub pattern: Option<String>,

    /// Interpret --pattern as a regular expression instead of a glob
    #[arg(long)]
    pub regex: bool,

    /// Minimum file size (e.g., 1K, 10M, 1G)
    #[arg(long, value_name = "SIZE")]
    pub min_size: Option<String>,

    /// Maximum file size (e.g., 1K, 10M, 1G)
    #[arg(long, value_name = "SIZE")]
    pub max_size: Option<String>,

    /// Files not accessed in N days
    #[arg(long, value_name = "DAYS")]
    pub older_than: Option<u64>,

    /// Files accessed within N days
    #[arg(long, value_name = "DAYS")]
    pub newer_than: Option<u64>,

    /// Sort order: name, size-asc, size-desc, count-asc, count-desc, age-asc, age-desc,
    /// mtime-asc, mtime-desc, ctime-asc, ctime-desc, uid-asc, gid-asc, mode-asc, and with
    /// --compare delta-desc, delta-asc
    #[arg(short, long, default_value = "name")]
    pub sort: String,

    /// Compare against an earlier local index of the same tree (e.g. an older snapshot) and
    /// show size changes and added and removed files
    #[arg(long, value_name = "DIR")]
    pub compare: Option<PathBuf>,
}

/// Arguments for `xdu-rm` — the bulk deletion tool.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-rm",
    version,
    about = "Delete files matching index query criteria",
    after_help = "Examples:
  xdu-rm -i /index/scratch -u alice --older-than 180 -n
  xdu-rm -i /index/scratch -p '*.tmp' --force
  xdu-rm -i /index/scratch --min-size 1G --safe"
)]
pub struct XduRmArgs {
    /// Path to the Parquet index directory
    #[arg(short, long, value_name = "DIR", env = "XDU_INDEX")]
    pub index: PathBuf,

    /// Glob pattern to match paths (e.g., '*.py'); see --regex for regular expressions
    #[arg(short, long, value_name = "PATTERN")]
    pub pattern: Option<String>,

    /// Interpret --pattern as a regular expression instead of a glob
    #[arg(long)]
    pub regex: bool,

    /// Filter by partition (a top-level directory, or a nested path like projects/big);
    /// includes the partitions nested below it
    #[arg(short = 'u', long, value_name = "NAME")]
    pub partition: Option<String>,

    /// Minimum file size (e.g., 1K, 10M, 1G)
    #[arg(long, value_name = "SIZE")]
    pub min_size: Option<String>,

    /// Maximum file size (e.g., 1K, 10M, 1G)
    #[arg(long, value_name = "SIZE")]
    pub max_size: Option<String>,

    /// Files not accessed in N days
    #[arg(long, value_name = "DAYS")]
    pub older_than: Option<u64>,

    /// Files accessed within N days
    #[arg(long, value_name = "DAYS")]
    pub newer_than: Option<u64>,

    /// Limit number of files to delete
    #[arg(short, long)]
    pub limit: Option<usize>,

    /// Show what would be deleted without deleting
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    /// Verify file metadata before deletion (re-stat to check atime/size)
    #[arg(long)]
    pub safe: bool,

    /// Skip confirmation prompt
    #[arg(short, long)]
    pub force: bool,

    /// Show detailed output for each file
    #[arg(short, long)]
    pub verbose: bool,

    /// Number of parallel threads for deletion
    #[arg(short, long, default_value = "4", env = "XDU_JOBS")]
    pub jobs: usize,
}

/// Arguments for `xdu-du` — disk usage totals from an index.
///
/// `-h` means human-readable, as in du(1), so the help flag is `--help` alone.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-du",
    version,
    about = "Summarize disk usage from a file metadata index",
    disable_help_flag = true,
    after_help = "Examples:
  xdu-du -i /index/scratch -h
  xdu-du -i /index/scratch -h -c
  xdu-du -i /index/scratch -s -h
  xdu-du -i /index/scratch -h /gpfs/scratch/alice /gpfs/scratch/bob
  xdu-du -i /index/scratch -h -u projects/big"
)]
pub struct XduDuArgs {
    /// Path to the Parquet index directory
    #[arg(short, long, value_name = "DIR", env = "XDU_INDEX")]
    pub index: PathBuf,

    /// Summarize: show only a total for each argument (or a grand total if none)
    #[arg(short, long)]
    pub summarize: bool,

    /// Human-readable sizes (e.g. 1.5 GiB)
    #[arg(short = 'h', long)]
    pub human_readable: bool,

    /// Produce a grand total
    #[arg(short = 'c', long)]
    pub total: bool,

    /// Restrict to one partition (a top-level directory, or a nested path like
    /// projects/big), including the partitions nested below it
    #[arg(short = 'u', long, value_name = "NAME")]
    pub partition: Option<String>,

    /// Absolute path prefixes to total (default: one line per top-level directory)
    #[arg(value_name = "PATH")]
    pub paths: Vec<String>,

    /// Print help
    #[arg(long, action = clap::ArgAction::Help)]
    pub help: Option<bool>,
}

/// Arguments for `xdu-diff` — comparing two indexes of the same tree.
///
/// `-h` means human-readable, so the help flag is `--help` alone.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-diff",
    version,
    about = "Compare two file metadata indexes (e.g. of two snapshots)",
    disable_help_flag = true,
    after_help = "Files are matched by path relative to each index's crawl root, so indexes
built from different snapshot directories compare cleanly.

Indexes built with the same split settings are compared partition by partition;
otherwise whole top-level directories are compared.

Statuses: added, removed, modified (size/mtime), meta (ctime/uid/gid/mode),
          accessed (atime only), unchanged

Exit status: 0 if no differences (ignoring atime), 1 if differences, 2 on error.

Examples:
  xdu-diff -h /index/snap-mon /index/snap-wed
  xdu-diff -h --sort delta /index/snap-mon /index/snap-wed
  xdu-diff -h --files /index/snap-mon /index/snap-wed
  xdu-diff -h --files --status added --min-delta 1G --sort delta -l 20 OLD NEW
  xdu-diff --files --csv -u alice OLD NEW"
)]
pub struct XduDiffArgs {
    /// Old (earlier) index directory
    #[arg(value_name = "OLD")]
    pub old: PathBuf,

    /// New (later) index directory
    #[arg(value_name = "NEW")]
    pub new: PathBuf,

    /// List individual files instead of a per-partition summary
    #[arg(short, long)]
    pub files: bool,

    /// Statuses to list with --files (comma-separated, or "all")
    #[arg(
        long,
        value_name = "LIST",
        default_value = "added,removed,modified,meta"
    )]
    pub status: String,

    /// Restrict to one partition or subdirectory (e.g. alice, projects/big)
    #[arg(short = 'u', long, value_name = "NAME")]
    pub partition: Option<String>,

    /// Glob pattern matched against relative paths (e.g. '*.py'); see --regex
    #[arg(short, long, value_name = "PATTERN")]
    pub pattern: Option<String>,

    /// Interpret --pattern as a regular expression instead of a glob
    #[arg(long)]
    pub regex: bool,

    /// With --files: only files whose size changed by at least SIZE (e.g. 10M)
    #[arg(long, value_name = "SIZE")]
    pub min_delta: Option<String>,

    /// Sort order: name, delta (largest growth first), shrink, abs (largest change first)
    #[arg(short, long, default_value = "name")]
    pub sort: String,

    /// Limit number of output rows
    #[arg(short, long)]
    pub limit: Option<usize>,

    /// Summary: include partitions with no changes
    #[arg(short, long)]
    pub all: bool,

    /// With --files: print absolute paths (new root, or old root for removed files)
    #[arg(long)]
    pub absolute: bool,

    /// Human-readable sizes
    #[arg(short = 'h', long)]
    pub human_readable: bool,

    /// Output as CSV with a header row (raw values)
    #[arg(long)]
    pub csv: bool,

    /// Override the detected crawl root of the old index
    #[arg(long, value_name = "PATH")]
    pub old_root: Option<String>,

    /// Override the detected crawl root of the new index
    #[arg(long, value_name = "PATH")]
    pub new_root: Option<String>,

    /// Print help
    #[arg(long, action = clap::ArgAction::Help)]
    pub help: Option<bool>,
}

/// The selection every select-then-act tool shares: `xdu-find`'s filters, in its order and
/// wording, then `xdu-rm`'s action flags.
///
/// Flattened into each tool's own arguments, so the flags are declared once and clap renders
/// them exactly as if written inline. `-f` is `--force` here, as in `xdu-rm`, not `xdu-find`'s
/// `--format`.
#[derive(Args, Debug, Clone)]
pub struct SelectArgs {
    /// Path to the Parquet index directory
    #[arg(short, long, value_name = "DIR", env = "XDU_INDEX")]
    pub index: PathBuf,

    /// Glob pattern to match paths (e.g., '*.py'); see --regex for regular expressions
    #[arg(short, long, value_name = "PATTERN")]
    pub pattern: Option<String>,

    /// Interpret --pattern as a regular expression instead of a glob
    #[arg(long)]
    pub regex: bool,

    /// Filter by partition (a top-level directory, or a nested path like projects/big);
    /// includes the partitions nested below it
    #[arg(short = 'u', long, value_name = "NAME")]
    pub partition: Option<String>,

    /// Minimum file size (e.g., 1K, 10M, 1G)
    #[arg(long, value_name = "SIZE")]
    pub min_size: Option<String>,

    /// Maximum file size (e.g., 1K, 10M, 1G)
    #[arg(long, value_name = "SIZE")]
    pub max_size: Option<String>,

    /// Files not accessed in N days
    #[arg(long, value_name = "DAYS")]
    pub older_than: Option<u64>,

    /// Files accessed within N days
    #[arg(long, value_name = "DAYS")]
    pub newer_than: Option<u64>,

    /// Files owned by this user (name or numeric uid)
    #[arg(long, value_name = "USER")]
    pub owner: Option<String>,

    /// Files owned by this group (name or numeric gid)
    #[arg(long, value_name = "GROUP")]
    pub group: Option<String>,

    /// Permission filter: bare octal matches exactly (644), /OCTAL matches when
    /// any listed bit is set (/002), &OCTAL when all are (&4000)
    #[arg(long, value_name = "SPEC")]
    pub mode: Option<String>,

    /// Files not modified in N days
    #[arg(long, value_name = "DAYS")]
    pub mtime_older_than: Option<u64>,

    /// Files modified within N days
    #[arg(long, value_name = "DAYS")]
    pub mtime_newer_than: Option<u64>,

    /// Act on at most N files, the N whose paths sort first
    #[arg(short, long)]
    pub limit: Option<usize>,

    /// Show each source and its destination without writing anything
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    /// Re-check every given filter against each file's live metadata before acting on it
    #[arg(long)]
    pub safe: bool,

    /// Skip confirmation prompt
    #[arg(short, long)]
    pub force: bool,

    /// List each file and its outcome
    #[arg(short, long)]
    pub verbose: bool,

    /// Number of parallel threads
    #[arg(short, long, default_value = "4", env = "XDU_JOBS")]
    pub jobs: usize,
}

/// Arguments for `xdu-cp` — the bulk copy tool.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-cp",
    version,
    about = "Copy files matching index query criteria into a directory tree",
    after_help = "Examples:
  xdu-cp -i /index/scratch -u alice --older-than 365 --into /stage --root /scratch -n
  xdu-cp -i /index/scratch -p '*.log' --into /stage --root /scratch --force
  xdu-cp -i /index/scratch --min-size 1G --into /stage -v"
)]
pub struct XduCpArgs {
    #[command(flatten)]
    pub select: SelectArgs,

    /// Existing directory to copy into; each file lands at DIR/<its path relative to --root>
    #[arg(long, value_name = "DIR")]
    pub into: PathBuf,

    /// Prefix stripped from each indexed path to form its place under --into
    #[arg(long, value_name = "DIR", default_value = "/")]
    pub root: PathBuf,
}

/// Arguments for `xdu-mv` — the bulk move tool.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-mv",
    version,
    about = "Move files matching index query criteria into a directory tree",
    after_help = "Examples:
  xdu-mv -i /index/projects -u carol --mtime-older-than 730 --into /archive --root /projects -n
  xdu-mv -i /index/projects -p '*.h5' --into /archive --root /projects --safe --force
  xdu-mv -i /index/projects --older-than 365 --into /archive -v"
)]
pub struct XduMvArgs {
    #[command(flatten)]
    pub select: SelectArgs,

    /// Existing directory to move into; each file lands at DIR/<its path relative to --root>
    #[arg(long, value_name = "DIR")]
    pub into: PathBuf,

    /// Prefix stripped from each indexed path to form its place under --into
    #[arg(long, value_name = "DIR", default_value = "/")]
    pub root: PathBuf,
}

/// Arguments for `xdu-report` — usage summaries over an index.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-report",
    version,
    about = "Summarize a file metadata index: usage by extension, owner and age, and cold \
             directories",
    after_help = "Examples:
  xdu-report ext -i /index/project --top 30
  xdu-report owner -i /index/project --by group
  xdu-report age -i /index/project -u alice --buckets 90,365,1095
  xdu-report cold 730 -i /index/project --max-depth 3
  xdu-report open -i /index/project -n 0
  xdu-report owner -i /index/project --by user,group -f csv > usage.csv"
)]
pub struct XduReportArgs {
    #[command(subcommand)]
    pub report: ReportKind,

    #[command(flatten)]
    pub common: ReportCommonArgs,
}

/// The report to produce.
#[derive(Subcommand, Debug)]
pub enum ReportKind {
    /// Usage by file extension, largest first. A compression suffix keeps the extension
    /// before it (fastq.gz), and names with no extension count as (none)
    Ext,
    /// Usage per user, group, or user and group pair, largest first
    Owner {
        /// What to group by
        #[arg(long, value_enum, default_value = "user")]
        by: OwnerBy,
    },
    /// Usage per age bucket of the --time field
    Age {
        /// Bucket edges in days, ascending: 30,90 makes <30, 30-90 and >=90
        #[arg(
            long,
            value_name = "DAYS,...",
            default_value = "30,90,180,365,730,1095",
            value_parser = parse_bucket_edges
        )]
        buckets: BucketEdges,
    },
    /// The highest directories whose every file is older than DAYS by the --time field,
    /// largest first, each with its largest owner and that owner's group
    Cold {
        /// Age in days every file below a directory must exceed
        #[arg(value_name = "DAYS")]
        days: u64,

        /// Deepest directory level considered, counted from the crawl root
        #[arg(long, value_name = "N", default_value_t = 4)]
        max_depth: usize,

        /// Count a directory as cold when at least this fraction of its bytes is in files
        /// older than DAYS, e.g. 0.99, instead of requiring every file to be
        #[arg(long, value_name = "F", value_parser = parse_share)]
        min_share: Option<f64>,
    },
    /// Files any user can read, per top-level directory, largest first: others may read the
    /// file and search every directory from the crawl root down to it. Needs an index whose
    /// directory summaries record directory modes
    Open,
}

/// The grouping of `xdu-report owner`.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerBy {
    User,
    Group,
    #[value(name = "user,group")]
    UserGroup,
}

/// The timestamp `xdu-report age` buckets by and `xdu-report cold` judges by.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeField {
    Atime,
    Mtime,
    Ctime,
}

impl TimeField {
    /// The index column holding this time.
    pub fn column(self) -> &'static str {
        match self {
            TimeField::Atime => "atime",
            TimeField::Mtime => "mtime",
            TimeField::Ctime => "ctime",
        }
    }
}

/// How `xdu-report` prints a report.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportFormat {
    /// Aligned columns with human-readable sizes and dates
    Table,
    /// A header row, then raw values: bytes, epoch seconds, fractions
    Csv,
    /// One JSON array of objects with raw values
    Json,
}

/// Ascending bucket edges in days, parsed from `30,90,365`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketEdges(pub Vec<u64>);

fn parse_bucket_edges(s: &str) -> Result<BucketEdges, String> {
    let edges = s
        .split(',')
        .map(|p| {
            p.trim()
                .parse::<u64>()
                .map_err(|_| format!("'{}' is not a number of days", p.trim()))
        })
        .collect::<Result<Vec<u64>, String>>()?;
    if edges.is_empty() || edges.windows(2).any(|w| w[0] >= w[1]) || edges[0] == 0 {
        return Err("bucket edges must be positive and strictly ascending, e.g. 30,90,365".into());
    }
    Ok(BucketEdges(edges))
}

fn parse_share(s: &str) -> Result<f64, String> {
    match s.trim().parse::<f64>() {
        Ok(f) if f > 0.0 && f <= 1.0 => Ok(f),
        _ => Err(format!(
            "'{s}' is not a fraction above 0 and at most 1, e.g. 0.99"
        )),
    }
}

/// The options every `xdu-report` report takes, accepted before or after the report name.
#[derive(Args, Debug)]
pub struct ReportCommonArgs {
    /// Path to the Parquet index directory, or s3://BUCKET/PREFIX (cold takes a local index)
    #[arg(short, long, value_name = "DIR", env = "XDU_INDEX", global = true)]
    pub index: Option<PathBuf>,

    /// Restrict to one partition (a top-level directory, or a nested path like
    /// projects/big), including the partitions nested below it
    #[arg(short = 'u', long, value_name = "NAME", global = true)]
    pub partition: Option<String>,

    /// Count only paths matching this glob (e.g. '*.bam'); see --regex
    #[arg(short, long, value_name = "PATTERN", global = true)]
    pub pattern: Option<String>,

    /// Interpret --pattern as a regular expression instead of a glob
    #[arg(long, global = true)]
    pub regex: bool,

    /// Count only files of at least this size (e.g. 1M, 10G)
    #[arg(long, value_name = "SIZE", global = true)]
    pub min_size: Option<String>,

    /// Count only files of at most this size
    #[arg(long, value_name = "SIZE", global = true)]
    pub max_size: Option<String>,

    /// Count only files owned by this user (name or numeric uid)
    #[arg(long, value_name = "USER", global = true)]
    pub owner: Option<String>,

    /// Count only files owned by this group (name or numeric gid)
    #[arg(long, value_name = "GROUP", global = true)]
    pub group: Option<String>,

    /// The time age and cold judge by, and the newest column shows
    #[arg(long, value_enum, default_value = "mtime", global = true)]
    pub time: TimeField,

    /// Rows to print, largest first; 0 prints all (age prints every bucket)
    #[arg(
        short = 'n',
        long,
        value_name = "N",
        default_value_t = 20,
        global = true
    )]
    pub top: usize,

    /// Output format
    #[arg(short, long, value_enum, default_value = "table", global = true)]
    pub format: ReportFormat,
}

/// Arguments for `xdu-query` — filter, group and aggregate an index.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-query",
    version,
    about = "Query a file metadata index: filter on any column, group, and aggregate",
    after_help = "Filter values: OP:VALUE (eq ne gt ge lt le), a range A..B (A <= x < B, either \
                  end optional), or a comma list (any of). not: negates. Times take older:AGE, \
                  newer:AGE, before:DATE, after:DATE or DATE..DATE; AGE is a number with h, d, w \
                  or y (bare is days), DATE is YYYY-MM-DD[THH:MM[:SS]] in UTC.

Expressions in --select, --group-by, --having and --sort: the columns path size uid gid mode \
atime mtime ctime; the keys user group ext dir dir(N) partition top year(T) month(T) age(T) \
age(T,D1,D2,...) sizeclass oct(mode); the aggregates count() sum(X) min(X) max(X) mean(X) \
median(X) p(X,Q) stddev(X) distinct(X) share(X).

Examples:
  xdu-query -i /index/project --gid 777 --size gt:10G -g uid -s 'uid,sum(size)'
  xdu-query -i /index/project -g user --having 'sum(size) ge:1T'
  xdu-query -i /index/project -g ext -s 'ext,count(),sum(size),median(size),p(size,90)' -l 20
  xdu-query -i /index/project -u alice -g 'year(mtime)' --sort 'year(mtime)'
  xdu-query -i /index/project --mode /002 -s 'path,user,oct(mode),size'
  xdu-query -i /index/project --mtime older:2y -g 'dir(2)' -s 'dir(2),sum(size),max(mtime)'"
)]
pub struct XduQueryArgs {
    /// Path to the Parquet index directory, or s3://BUCKET/PREFIX (dir(N) takes a local index)
    #[arg(short, long, value_name = "DIR", env = "XDU_INDEX")]
    pub index: Option<PathBuf>,

    /// Restrict to one partition (a top-level directory, or a nested path like
    /// projects/big), including the partitions nested below it
    #[arg(short = 'u', long, value_name = "NAME")]
    pub partition: Option<String>,

    /// Only paths matching this glob (e.g. '*.bam'); see --regex
    #[arg(short, long, value_name = "PATTERN")]
    pub pattern: Option<String>,

    /// Interpret --pattern as a regular expression instead of a glob
    #[arg(long)]
    pub regex: bool,

    /// Size filter, e.g. gt:10G, 1G..10G, ..4K; repeatable
    #[arg(long, value_name = "FILTER")]
    pub size: Vec<String>,

    /// Owner filter: names or uids, e.g. alice,bob or not:root; repeatable
    #[arg(long, visible_alias = "owner", value_name = "FILTER")]
    pub uid: Vec<String>,

    /// Group filter: names or gids, e.g. 777 or not:0; repeatable
    #[arg(long, visible_alias = "group", value_name = "FILTER")]
    pub gid: Vec<String>,

    /// Permission filter: 644 exactly, /002 any bit, &4000 all bits, not:SPEC; repeatable
    #[arg(long, value_name = "FILTER")]
    pub mode: Vec<String>,

    /// Access time filter, e.g. older:1y, newer:30d, before:2024-01-01; repeatable
    #[arg(long, value_name = "FILTER")]
    pub atime: Vec<String>,

    /// Modification time filter, e.g. older:2y or 2024-01-01..2024-07-01; repeatable
    #[arg(long, value_name = "FILTER")]
    pub mtime: Vec<String>,

    /// Status change time filter; repeatable
    #[arg(long, value_name = "FILTER")]
    pub ctime: Vec<String>,

    /// Extension filter, as the ext key classifies it: fastq.gz,bam or not:log; repeatable
    #[arg(long, value_name = "FILTER")]
    pub ext: Vec<String>,

    /// Group by these keys, comma-separated, e.g. user,ext or 'dir(2)'
    #[arg(short, long = "group-by", value_name = "KEYS")]
    pub group_by: Option<String>,

    /// Output columns, comma-separated: keys, columns and aggregates
    /// [default: path; grouped: the keys, count(), sum(size)]
    #[arg(short, long, value_name = "COLUMNS")]
    pub select: Option<String>,

    /// Keep groups whose aggregate passes a filter, e.g. 'sum(size) ge:1T'; repeatable
    #[arg(long, value_name = "'EXPR FILTER'")]
    pub having: Vec<String>,

    /// Sort keys, comma-separated; a leading - sorts descending, e.g. -sum(size)
    /// [default: grouped, the first size aggregate descending; else path]
    #[arg(long, value_name = "KEYS", allow_hyphen_values = true)]
    pub sort: Option<String>,

    /// Print at most N rows (groups, when grouped)
    #[arg(short, long, value_name = "N")]
    pub limit: Option<usize>,

    /// Add a last row aggregating every group (needs --group-by)
    #[arg(long)]
    pub total: bool,

    /// median and p() by a t-digest estimate, in fixed memory, instead of exactly
    #[arg(long)]
    pub approx: bool,

    /// Output format
    #[arg(short, long, value_enum, default_value = "table")]
    pub format: QueryFormat,
}

/// How `xdu-query` prints its rows.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryFormat {
    /// Aligned columns with human-readable sizes and times
    Table,
    /// A header row, then raw values: bytes, epoch seconds, fractions
    Csv,
    /// As csv, tab-separated, with tab, newline and backslash escaped
    Tsv,
    /// One JSON array of objects with raw values
    Json,
}

/// Arguments for `xdu-inspect` — what an index is, how complete, and how fresh.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-inspect",
    version,
    about = "Describe an index: its root, completeness, crawl settings, partitions and size",
    after_help = "Everything but --scan comes from the completion marker, the manifest and the \
                  Parquet footers, so it reads no file rows. Exit status: 0 for a complete \
                  index the readers accept, 1 for one they refuse or warn is incomplete, 2 when \
                  the index cannot be inspected.

Examples:
  xdu-inspect -i /index/project
  xdu-inspect -i /index/project --partitions
  xdu-inspect -i /index/project --scan -f json"
)]
pub struct XduInspectArgs {
    /// Path to the Parquet index directory, or s3://BUCKET/PREFIX
    #[arg(short, long, value_name = "DIR", env = "XDU_INDEX")]
    pub index: Option<PathBuf>,

    /// Add one row per partition: files, chunks, index size and when it was written
    #[arg(long)]
    pub partitions: bool,

    /// Also read the rows: total bytes, owners and groups, the modification time range, and
    /// the crawl root when no manifest records it
    #[arg(long)]
    pub scan: bool,

    /// Output format
    #[arg(short, long, value_enum, default_value = "table")]
    pub format: InspectFormat,
}

/// How `xdu-inspect` prints.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectFormat {
    /// Labelled lines with human-readable sizes and times
    Table,
    /// One JSON object with raw values
    Json,
}

/// Arguments for `xdu-vast` — the indexer that reads a VAST Catalog snapshot.
#[derive(Parser, Debug)]
#[command(
    name = "xdu-vast",
    version,
    about = "Build an xdu index of a VAST directory from a VAST Catalog snapshot",
    after_help = "\
Experimental. The catalog is read by READER, a command running contrib/vast/xdu_vast_reader.py,
with the S3 key pair from AWS_SHARED_CREDENTIALS_FILE, AWS_PROFILE or AWS_ACCESS_KEY_ID and
AWS_SECRET_ACCESS_KEY. Sizes are apparent sizes: the catalog records no block count.

Examples:
  xdu-vast /nfs/roberts/project/lab -o /index/lab \\
    --reader 'uv run --project contrib/vast python contrib/vast/xdu_vast_reader.py'
  xdu-vast /nfs/roberts/project/lab -o /index/lab --snapshot bc_table_2026-12-21_20_37_43"
)]
pub struct XduVastArgs {
    /// Directory to index, on a VAST NFS mount
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,

    /// Output directory for the Parquet index
    #[arg(short, long, value_name = "DIR")]
    pub outdir: PathBuf,

    /// Number of partitions read and written at once
    #[arg(short, long, default_value = "4", env = "XDU_JOBS")]
    pub jobs: usize,

    /// Number of records per output chunk
    #[arg(short = 'B', long, default_value = "100000")]
    pub buffsize: usize,

    /// Catalog snapshot to read [default: the newest bc_table_* snapshot]
    #[arg(long, value_name = "NAME")]
    pub snapshot: Option<String>,

    /// The reader command, run through sh with its arguments appended
    #[arg(
        long,
        value_name = "READER",
        env = "XDU_VAST_READER",
        default_value = "xdu-vast-reader"
    )]
    pub reader: String,

    /// VAST DB endpoint URL [default: AWS_S3_ENDPOINT_URL, else DIR's NFS server]
    #[arg(long, value_name = "URL")]
    pub endpoint: Option<String>,

    /// Accept any TLS certificate from the endpoint
    #[arg(long)]
    pub no_ssl_verify: bool,

    /// Also index snapshot directories, as xdu --include-snapshots does.
    #[arg(long)]
    pub include_snapshots: bool,

    /// Also skip directories named NAME as snapshots, as xdu --snapshot-dir does.
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with = "include_snapshots",
        value_parser = crate::layout::parse_snapshot_dir
    )]
    pub snapshot_dir: Vec<String>,

    /// Write every catalog row of each path the catalog returned more than once to FILE, as
    /// CSV, whether or not the run succeeds.
    #[arg(long, value_name = "FILE")]
    pub duplicates: Option<PathBuf>,

    /// Give each partition directory of the index the read and search access its source
    /// directory grants, as xdu --mirror-permissions does: acl (the default) or chown.
    /// Recorded in the index, so every later run applies it too.
    #[arg(
        long,
        value_name = "HOW",
        num_args = 0..=1,
        default_missing_value = "acl",
        require_equals = true
    )]
    pub mirror_permissions: Option<MirrorMode>,

    /// With --mirror-permissions, the groups given read and search access to every index
    /// directory, as xdu --admin-group does. Default: the index's recorded groups, else none.
    #[arg(long, value_name = "GROUP,...", value_parser = parse_admin_groups)]
    pub admin_group: Option<AdminGroups>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_admin_groups() {
        let groups = |v: &[&str]| AdminGroups(v.iter().map(|g| g.to_string()).collect());
        assert_eq!(parse_admin_groups("none"), Ok(groups(&[])));
        assert_eq!(parse_admin_groups("support"), Ok(groups(&["support"])));
        assert_eq!(
            parse_admin_groups("support, admins,support"),
            Ok(groups(&["support", "admins"])),
            "trimmed, first occurrence kept"
        );
        for bad in ["", "a,,b", "a,", "none,a", "a,none"] {
            assert!(parse_admin_groups(bad).is_err(), "{bad:?}");
        }
        assert!(groups(&["a", "b"]).same_set(&groups(&["b", "a"])));
        assert!(!groups(&["a"]).same_set(&groups(&["a", "b"])));
        assert_eq!(groups(&[]).to_arg(), "none");
        assert_eq!(groups(&["a", "b"]).to_arg(), "a,b");
    }
}
