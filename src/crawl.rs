//! The index-build crawl hot path, lifted out of the `xdu` binary so its
//! decision/ordering logic and its Parquet-finalization logic are unit-testable.
//!
//! Only the crawler pulls this in; the reader tools (`xdu-find`/`xdu-view`/`xdu-rm`)
//! never touch it. The pieces here are pure or near-pure: work-queue construction,
//! per-file record building, and the `PartitionBuffer` that accumulates records and
//! hands each encoded chunk to an `IndexSink`. The concurrency scaffold (shared rayon
//! pool, driver threads, `thread::scope` error propagation) stays in `src/bin/xdu.rs`.

use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::fs::{self, Metadata};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use arrow::array::{Int64Builder, StringBuilder};
use arrow::datatypes::Schema;
use arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;

use crate::SizeMode;
use crate::cli::{AdminGroups, MirrorMode};
use crate::layout::{Manifest, SplitPoint, key_depth, key_in_subtree};
use crate::summary::{DirRollup, SUMMARY_FILE, SUMMARY_PARTIAL, encode_summary};

/// The index-layout names, which readers share — re-exported so crawl-side code reads
/// in one place.
///
/// `ROOT_PARTITION` is reserved: a real top-level subdirectory of that name would collide
/// with the synthetic depth-1 partition holding loose root files, so `build_work_queue`
/// rejects one rather than letting two work items clobber the same chunk ids.
///
/// `COMPLETION_MARKER` exists because per-chunk `partial`→`rename` finalization is atomic
/// for one file but cannot express whether the *run* finished: when one driver fails, the
/// partitions that already succeeded remain on disk as real `.parquet` chunks,
/// indistinguishable from a complete index. The marker is removed once a run's pre-flight
/// has passed and it is about to write, and written only when it succeeds, so its presence
/// attests to the whole run.
///
/// `RESERVED_INDEX_NAMES` pairs both names with what claims them: it is the list
/// `build_work_queue` rejects a top-level source directory against, so every name the index
/// root claims is guarded in both directions.
pub use crate::{
    COMPLETION_MARKER, INDEX_FORMAT_VERSION, NESTED_INDEX_FORMAT_VERSION, RESERVED_INDEX_NAMES,
    ROOT_PARTITION,
};

/// Location of the completion marker for an index directory.
pub fn completion_marker_path(index: &Path) -> PathBuf {
    index.join(COMPLETION_MARKER)
}

/// Drop any existing completion marker once a run's pre-flight has passed and it is
/// about to write.
///
/// A run that is rewriting the index must never carry the previous run's attestation: if
/// this one dies before finishing, the index is left markerless. Call this *after* the
/// last check that can still reject the run and *before* the first write, so a rejected
/// run leaves an already-complete index still attested. A missing marker is not an
/// error — most runs start against a fresh or already-markerless directory.
pub fn clear_completion_marker(index: &Path) -> Result<()> {
    let path = completion_marker_path(index);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "Failed to remove stale completion marker: {}",
                path.display()
            )
        }),
    }
}

/// The marker body: the crawler version and this run's totals, one `key=value` per
/// line, plus the index format version readers gate on. The counts are recorded so a
/// tolerated-error run (`--allow-errors`) still says how much it skipped.
pub fn completion_marker_contents(stats: &CrawlStats, completed_at: u64) -> String {
    completion_marker_contents_for(stats, completed_at, INDEX_FORMAT_VERSION)
}

/// `completion_marker_contents` stamped with `format`: `NESTED_INDEX_FORMAT_VERSION` for an
/// index with a partition below the top level, `INDEX_FORMAT_VERSION` otherwise.
pub fn completion_marker_contents_for(
    stats: &CrawlStats,
    completed_at: u64,
    format: u32,
) -> String {
    format!(
        "xdu={}\ncompleted_at={}\nfiles={}\nbytes={}\nvanished={}\nerrors={}\nlossy_paths={}\nformat={}\n",
        env!("CARGO_PKG_VERSION"),
        completed_at,
        stats.files,
        stats.bytes,
        stats.vanished,
        stats.errors,
        stats.lossy_paths,
        format,
    )
}

/// The marker body for a run finishing now, stamped with `format`, with the directory-summary
/// claim for `summary_root` when the run may make it. A crawler appends its own keys after it.
pub fn run_marker(stats: &CrawlStats, format: u32, summary_root: Option<&Path>) -> String {
    let completed_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut body = completion_marker_contents_for(stats, completed_at, format);
    if let Some(root) = summary_root {
        body.push_str(&crate::summary_claim_lines(root));
    }
    body
}

/// Write the completion marker. Only ever called on a run's success path.
pub fn write_completion_marker(index: &Path, contents: &str) -> Result<()> {
    let path = completion_marker_path(index);
    fs::write(&path, contents)
        .with_context(|| format!("Failed to write completion marker: {}", path.display()))
}

/// Where a run's chunks and its completion marker go.
///
/// The crawl drives every destination through these four steps, in the order the
/// completion-marker invariant fixes: `clear_marker` once every check that can reject the
/// run has passed, `put_chunk` as each chunk is encoded, `finalize_partition` when a
/// partition's walk ends, and `write_marker` only on the success path.
///
/// `LocalSink` is the local directory, written exactly as before; `crate::s3::S3Sink` is an
/// S3 prefix. A sink is shared by every driver thread.
pub trait IndexSink: Send + Sync {
    /// Check the destination after every source-side check and before anything is written,
    /// so a destination this run cannot use rejects it with any existing marker intact.
    fn preflight(&self) -> Result<()> {
        Ok(())
    }

    /// Refuse a top-level source directory this destination cannot hold under its own name.
    /// Called for every top-level entry before the marker is cleared; a local directory
    /// holds any name, so the default accepts everything.
    fn check_top_level(&self, _entries: &[TopEntry], _top_dir: &Path) -> Result<()> {
        Ok(())
    }

    /// Remove the previous run's attestation. A missing marker is not an error.
    fn clear_marker(&self) -> Result<()>;

    /// Store chunk `id` of `partition`. The bytes are a complete Parquet file, moved in so a
    /// sink that sends them on needs no copy.
    fn put_chunk(&self, partition: &str, id: usize, bytes: Vec<u8>) -> Result<()>;

    /// Make the `count` chunks this run stored for `partition` the partition's whole
    /// contents: publish any that are not yet visible, and remove the higher-numbered chunks
    /// a larger earlier run left. Returns how many stale chunks were removed.
    fn finalize_partition(&self, partition: &str, count: usize) -> Result<usize>;

    /// Write the completion marker. Only ever called on a run's success path.
    fn write_marker(&self, contents: &str) -> Result<()>;

    /// Whether this destination keeps directory summaries. Without them the run neither
    /// builds one nor lets its marker claim them.
    fn writes_summaries(&self) -> bool {
        false
    }

    /// Whether the marker this run will replace says every partition carries a current
    /// summary written from `root`. Read before the marker is cleared: a `--partition` run
    /// rewrites only its own summaries, so it may claim the rest only if the previous run could,
    /// from the same root.
    fn marker_claims_summaries(&self, _root: &Path) -> Result<bool> {
        Ok(false)
    }

    /// Publish `partition`'s directory summary, after its chunks are final, or remove the one
    /// an earlier run left when this run found no files there (`None`).
    fn put_summary(&self, _partition: &str, _bytes: Option<Vec<u8>>) -> Result<()> {
        Ok(())
    }

    /// What the run could not grant that `--mirror-permissions` asked for, one line each.
    fn access_notes(&self) -> Vec<String> {
        Vec::new()
    }

    /// Where the completion marker lives, for the record that names it.
    fn marker_location(&self) -> String;
}

/// The access a `--mirror-permissions` run gives the index, fixed before the crawl starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Access {
    pub mode: MirrorMode,
    /// The crawler's effective uid. Root owns everything it writes as 0:0, so no user or group
    /// is charged quota for an index it builds.
    pub euid: u32,
    /// The crawler's umask, which bounds every mode a run other than root's sets.
    pub umask: u32,
    /// The groups given read and search on every index directory, `--admin-group`.
    pub admin_gids: Vec<u32>,
    /// The groups a crawler other than root may give a directory: its effective group and its
    /// supplementary groups.
    pub groups: Vec<u32>,
}

impl Access {
    /// The calling process's access. The umask can only be read by setting it, so this sets
    /// and restores it, and must run before any thread exists.
    pub fn of_process(mode: MirrorMode, admin_gids: Vec<u32>) -> Access {
        // SAFETY: umask, geteuid and getegid cannot fail; the set-and-restore is not
        // observable by another thread because none exists yet.
        let (umask, euid, egid) = unsafe {
            let umask = libc::umask(0o077);
            libc::umask(umask);
            (umask as u32, libc::geteuid(), libc::getegid())
        };
        let mut groups = vec![egid];
        let mut buf = vec![0 as libc::gid_t; 1024];
        // SAFETY: the buffer holds 1024 gids and getgroups writes at most that many.
        let n = unsafe { libc::getgroups(buf.len() as libc::c_int, buf.as_mut_ptr()) };
        groups.extend(buf.iter().take(n.max(0) as usize));
        Access {
            mode,
            euid,
            umask,
            admin_gids,
            groups,
        }
    }

    fn is_root(&self) -> bool {
        self.euid == 0
    }

    /// The permission bits a mode may keep: all of them for root, which builds an index for
    /// others to read, and otherwise those the umask leaves.
    fn keep(&self) -> u32 {
        if self.is_root() {
            0o777
        } else {
            0o777 & !self.umask
        }
    }

    fn may_give_group(&self, gid: u32) -> bool {
        self.is_root() || self.groups.contains(&gid)
    }

    /// The mode of every file the index holds: chunks, the marker and the manifest. The
    /// directories decide who reads them.
    pub fn file_mode(&self) -> u32 {
        0o644 & self.keep()
    }

    /// The owner and group root gives what it writes, overriding a setgid parent's group.
    fn root_ownership(&self) -> (Option<u32>, Option<u32>) {
        if self.is_root() {
            (Some(0), Some(0))
        } else {
            (None, None)
        }
    }
}

/// The run's `--mirror-permissions` access, and the admin groups to record, from the command
/// line and the index's manifest; `None` when the index is not mirrored.
///
/// Shared by `xdu` and `xdu-vast`. The mode and admin groups are sticky. A `--partition` run naming others than the index's is
/// refused, since it would leave partitions under two schemes; a full run sets every directory
/// again, so it may change them. With neither the command line nor the manifest naming any,
/// no admin group is granted. Every group named or recorded must resolve.
pub fn mirror_access(
    asked_mode: Option<MirrorMode>,
    asked_groups: Option<&AdminGroups>,
    partial: bool,
    recorded: Option<&Manifest>,
) -> Result<Option<(Access, AdminGroups)>> {
    let recorded_mode = recorded.and_then(|m| m.mirror);
    if let (Some(asked), Some(indexed)) = (asked_mode, recorded_mode)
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
    let Some(mode) = asked_mode.or(recorded_mode) else {
        if asked_groups.is_some() {
            anyhow::bail!("--admin-group needs --mirror-permissions");
        }
        return Ok(None);
    };
    let recorded_groups = recorded.and_then(|m| m.admin_groups.clone());
    if let (Some(asked), Some(indexed)) = (asked_groups, &recorded_groups)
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
    let groups = match (asked_groups, recorded_groups) {
        (Some(asked), Some(indexed)) if partial && asked.same_set(&indexed) => indexed,
        (Some(asked), _) => asked.clone(),
        (None, indexed) => indexed.unwrap_or_default(),
    };
    let gids = groups
        .0
        .iter()
        .map(|name| crate::resolve_group(name).map_err(|e| anyhow::anyhow!("--admin-group: {e}")))
        .collect::<Result<Vec<u32>>>()?;
    Ok(Some((Access::of_process(mode, gids), groups)))
}

/// The owner, group and mode of a source directory, as `--mirror-permissions` reads them.
#[derive(Clone, Copy, Debug)]
pub struct SourceAccess {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

impl SourceAccess {
    pub fn of(meta: &Metadata) -> SourceAccess {
        SourceAccess {
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode(),
        }
    }
}

/// A directory of a mirrored index.
#[derive(Clone, Copy, Debug)]
pub enum IndexDir {
    /// The index root, which every reader lists.
    Root,
    /// `__root__`, the crawl root's loose files, whose access no one group's can stand for.
    RootPartition,
    /// A partition directory, or a directory above a nested one, and its source directory.
    Mirrors(SourceAccess),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AclTag {
    User,
    Group,
}

/// A named entry of a POSIX access ACL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclEntry {
    pub tag: AclTag,
    pub id: u32,
    pub perm: u32,
}

/// Who a chown-mode directory could not grant the access the plan called for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shortfall {
    /// The source's owner, which only an ACL entry can name.
    pub owner: bool,
    /// The source's group, which a crawler other than root could not give the directory.
    pub group: bool,
    /// An admin group, which cannot share a partition directory with the source's group or
    /// with another admin group.
    pub admin: bool,
}

/// What `LocalSink` sets on one index directory, in this order: ownership, mode, then the ACL,
/// since a chown clears setgid and a chmod of a directory with an ACL rewrites its mask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirAccess {
    pub owner: Option<u32>,
    pub group: Option<u32>,
    pub mode: u32,
    /// The named entries of an ACL-mode directory, possibly none; `None` removes any ACL.
    pub acl: Option<Vec<AclEntry>>,
    pub shortfall: Shortfall,
}

/// The access of one index directory. Read and search only, never write: a group that could
/// write its partition could plant rows naming any path, and the index is what an
/// administrator's `xdu-rm` reads. Setuid, setgid and sticky are never set.
///
/// In the ACL mode the directory keeps the crawler's owner and group, root's 0:0 included, so
/// no source group is charged quota for it, and the source's owner and group get named
/// entries. The group-owner entry grants nothing, as the crawler's group is not a source's.
/// The umask of a crawler other than root bounds the owner, group and other bits; the named
/// entries are what mirroring adds, as a default ACL's are.
///
/// In the chown mode the directory takes the source's group when the crawler may give it, and
/// otherwise keeps the crawler's group with no group access, narrower rather than wider.
pub fn plan_dir_access(dir: IndexDir, access: &Access) -> DirAccess {
    let keep = access.keep();
    let (owner, mut group) = access.root_ownership();
    let mut shortfall = Shortfall::default();
    match access.mode {
        MirrorMode::Acl => {
            let mut entries = Vec::new();
            let mode = match dir {
                IndexDir::Root => 0o755,
                IndexDir::RootPartition => 0o700,
                IndexDir::Mirrors(source) => {
                    let owner_perm = (source.mode >> 6) & 0o5;
                    if source.uid != access.euid && owner_perm != 0 {
                        entries.push(AclEntry {
                            tag: AclTag::User,
                            id: source.uid,
                            perm: owner_perm,
                        });
                    }
                    let group_perm = (source.mode >> 3) & 0o5;
                    if group_perm != 0 {
                        entries.push(AclEntry {
                            tag: AclTag::Group,
                            id: source.gid,
                            perm: group_perm,
                        });
                    }
                    0o700 | (source.mode & 0o005)
                }
            };
            for &gid in &access.admin_gids {
                entries.push(AclEntry {
                    tag: AclTag::Group,
                    id: gid,
                    perm: 0o5,
                });
            }
            DirAccess {
                owner,
                group,
                mode: mode & keep,
                acl: Some(entries),
                shortfall,
            }
        }
        MirrorMode::Chown => {
            let mode = match dir {
                IndexDir::Root => 0o755,
                // A directory has one group, so the first admin group the crawler may give
                // reads `__root__`, and any other is a shortfall.
                IndexDir::RootPartition => {
                    match access
                        .admin_gids
                        .iter()
                        .find(|&&gid| access.may_give_group(gid))
                    {
                        Some(&gid) => {
                            group = Some(gid);
                            shortfall.admin = access.admin_gids.iter().any(|&g| g != gid);
                            0o750
                        }
                        None => {
                            shortfall.admin = !access.admin_gids.is_empty();
                            0o700
                        }
                    }
                }
                IndexDir::Mirrors(source) => {
                    let group_perm = (source.mode >> 3) & 0o5;
                    shortfall.owner = source.uid != access.euid && (source.mode >> 6) & 0o5 != 0;
                    let mode = if access.may_give_group(source.gid) {
                        group = Some(source.gid);
                        mirrored_mode(source.mode)
                    } else {
                        shortfall.group = group_perm != 0;
                        0o700 | (source.mode & 0o005)
                    };
                    let admin_reads = |gid| {
                        (group == Some(gid) && group_perm == 0o5) || source.mode & 0o005 == 0o005
                    };
                    shortfall.admin = access.admin_gids.iter().any(|&gid| !admin_reads(gid));
                    mode
                }
            };
            DirAccess {
                owner,
                group,
                mode: mode & keep,
                acl: None,
                shortfall,
            }
        }
    }
}

/// An index in a local directory: each chunk written as `NNNNNN.parquet.partial`, renamed
/// into place within the same directory when its partition finalizes, the stale tail pruned
/// up to the first gap, and the marker a file at the index root.
pub struct LocalSink {
    outdir: PathBuf,
    /// The crawl root and the run's access when `--mirror-permissions` is in force: each index
    /// directory then takes the access of the source directory at the same relative path.
    mirror: Option<(PathBuf, Access)>,
    /// The index directories already given their access in this run, so a directory shared by
    /// several nested partitions is set once.
    prepared: Mutex<HashSet<String>>,
    /// Directories that fell short of the plan, by who lost access: owner, group, admin.
    shortfalls: [AtomicUsize; 3],
}

impl LocalSink {
    pub fn new(outdir: PathBuf) -> Self {
        Self {
            outdir,
            mirror: None,
            prepared: Mutex::new(HashSet::new()),
            shortfalls: Default::default(),
        }
    }

    /// Give every index directory its source directory's access (see `plan_dir_access`)
    /// before its first chunk is written.
    pub fn mirroring(mut self, root: PathBuf, access: Access) -> Self {
        self.mirror = Some((root, access));
        self
    }

    /// Set one directory's planned access, failing with the directory no wider than it was.
    fn apply_dir_access(&self, dir: &Path, plan: &DirAccess, mode: MirrorMode) -> Result<()> {
        if plan.owner.is_some() || plan.group.is_some() {
            std::os::unix::fs::chown(dir, plan.owner, plan.group).with_context(|| {
                format!(
                    "Failed to give {} the owner {:?} and group {:?}",
                    dir.display(),
                    plan.owner,
                    plan.group
                )
            })?;
        }
        if plan.acl.is_none() {
            remove_access_acl(dir)
                .with_context(|| format!("Failed to remove the ACL of {}", dir.display()))?;
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(plan.mode))
            .with_context(|| format!("Failed to set the mode of {}", dir.display()))?;
        if let Some(ref entries) = plan.acl {
            set_access_acl(dir, &access_acl(plan.mode, entries)).with_context(|| {
                format!(
                    "Failed to set the ACL of {}; --mirror-permissions={} needs POSIX ACLs on \
                     the index filesystem, and --mirror-permissions=chown does without them",
                    dir.display(),
                    mode.as_str()
                )
            })?;
        }
        let s = plan.shortfall;
        for (count, short) in self.shortfalls.iter().zip([s.owner, s.group, s.admin]) {
            if short {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn apply_file_access(&self, path: &Path) -> Result<()> {
        match self.mirror {
            Some((_, ref access)) => apply_file_access(path, access),
            None => Ok(()),
        }
    }

    /// Create the directories of `partition` and set each one's access from the source
    /// directory at the same relative path, before anything is written into them.
    ///
    /// A new directory is created 0700, so until its access is set only the crawler can
    /// enter it. An existing one is set again, so a change to a source directory's access
    /// reaches the index at the next run. A failure fails the run with the directory no wider
    /// than it was.
    fn prepare_partition_dir(&self, root: &Path, access: &Access, partition: &str) -> Result<()> {
        let mut prepared = self.prepared.lock().unwrap();
        let mut rel = String::new();
        for component in partition.split('/') {
            if !rel.is_empty() {
                rel.push('/');
            }
            rel.push_str(component);
            if prepared.contains(&rel) {
                continue;
            }
            let dir = self.outdir.join(&rel);
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(anyhow::Error::new(e)
                        .context(format!("Failed to create partition dir: {}", dir.display())));
                }
                _ => {}
            }
            let kind = if partition == ROOT_PARTITION {
                IndexDir::RootPartition
            } else {
                let source = root.join(&rel);
                let meta = fs::symlink_metadata(&source).with_context(|| {
                    format!("Failed to read the access of {}", source.display())
                })?;
                IndexDir::Mirrors(SourceAccess::of(&meta))
            };
            self.apply_dir_access(&dir, &plan_dir_access(kind, access), access.mode)?;
            prepared.insert(rel.clone());
        }
        Ok(())
    }
}

/// Give a file of a mirrored index the run's file mode and, for root, the ownership 0:0.
pub fn apply_file_access(path: &Path, access: &Access) -> Result<()> {
    let (owner, group) = access.root_ownership();
    if owner.is_some() {
        std::os::unix::fs::chown(path, owner, group)
            .with_context(|| format!("Failed to give {} to root", path.display()))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(access.file_mode()))
        .with_context(|| format!("Failed to set the mode of {}", path.display()))
}

/// The mode of an index directory whose source directory has mode `source`, in the chown
/// mode: read and search for the crawler, and for the group and others whichever of read and
/// search the source grants them. Write access and the setuid, setgid and sticky bits are
/// never copied: a group that could write its partition could plant rows naming any path, and
/// the index is what an administrator's `xdu-rm` reads.
pub fn mirrored_mode(source: u32) -> u32 {
    0o700 | (source & 0o055)
}

/// The extended attribute holding a file's POSIX access ACL on Linux.
#[cfg(target_os = "linux")]
const ACCESS_ACL_XATTR: &[u8] = b"system.posix_acl_access\0";

/// The POSIX access ACL, in the kernel's `system.posix_acl_access` encoding, for an index
/// directory of mode `mode` that also grants each named entry its bits.
///
/// No named user is the index directory's owner, since an owner can change a mode or an ACL
/// and so could write its partition; only the crawler, which owns the directory, can change
/// the entries. Two entries naming one id, such as a source group that is also the admin
/// group, merge, since the kernel refuses a duplicate. The mask covers the named entries and
/// the group entry, so `stat` reports the mask's bits as the group's while the group itself
/// keeps only its own. With no named entry the ACL is the mode alone and carries no mask.
pub fn access_acl(mode: u32, entries: &[AclEntry]) -> Vec<u8> {
    const VERSION: u32 = 2;
    const USER_OBJ: u16 = 0x01;
    const USER: u16 = 0x02;
    const GROUP_OBJ: u16 = 0x04;
    const GROUP: u16 = 0x08;
    const MASK: u16 = 0x10;
    const OTHER: u16 = 0x20;
    const UNDEFINED_ID: u32 = u32::MAX;
    fn entry(acl: &mut Vec<u8>, tag: u16, perm: u32, id: u32) {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&(perm as u16).to_le_bytes());
        acl.extend_from_slice(&id.to_le_bytes());
    }
    let mut named: Vec<AclEntry> = Vec::new();
    let mut sorted = entries.to_vec();
    sorted.sort_by_key(|e| (e.tag, e.id));
    for e in sorted {
        match named.last_mut() {
            Some(last) if last.tag == e.tag && last.id == e.id => last.perm |= e.perm,
            _ => named.push(e),
        }
    }
    let group = (mode >> 3) & 0o7;
    let mut acl = VERSION.to_le_bytes().to_vec();
    // Entries in the order the kernel requires: by tag, then by id.
    entry(&mut acl, USER_OBJ, (mode >> 6) & 0o7, UNDEFINED_ID);
    for e in named.iter().filter(|e| e.tag == AclTag::User) {
        entry(&mut acl, USER, e.perm, e.id);
    }
    entry(&mut acl, GROUP_OBJ, group, UNDEFINED_ID);
    for e in named.iter().filter(|e| e.tag == AclTag::Group) {
        entry(&mut acl, GROUP, e.perm, e.id);
    }
    if !named.is_empty() {
        let mask = named.iter().fold(group, |m, e| m | e.perm);
        entry(&mut acl, MASK, mask, UNDEFINED_ID);
    }
    entry(&mut acl, OTHER, mode & 0o7, UNDEFINED_ID);
    acl
}

#[cfg(target_os = "linux")]
fn c_path(path: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
}

#[cfg(target_os = "linux")]
fn set_access_acl(path: &Path, acl: &[u8]) -> std::io::Result<()> {
    let path = c_path(path)?;
    // SAFETY: both strings are NUL-terminated and `acl` is valid for its length.
    let rc = unsafe {
        libc::setxattr(
            path.as_ptr(),
            ACCESS_ACL_XATTR.as_ptr().cast(),
            acl.as_ptr().cast(),
            acl.len(),
            0,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Remove a directory's access ACL. Absent, or a filesystem with no ACLs, is nothing to do.
#[cfg(target_os = "linux")]
fn remove_access_acl(path: &Path) -> std::io::Result<()> {
    let path = c_path(path)?;
    // SAFETY: both strings are NUL-terminated.
    let rc = unsafe { libc::removexattr(path.as_ptr(), ACCESS_ACL_XATTR.as_ptr().cast()) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENODATA) | Some(libc::EOPNOTSUPP) => Ok(()),
        _ => Err(err),
    }
}

/// Elsewhere there is no `system.posix_acl_access`, so the ACL mode fails at the index root,
/// before any partition is written.
#[cfg(not(target_os = "linux"))]
fn set_access_acl(_path: &Path, _acl: &[u8]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "POSIX access ACLs are set only on Linux",
    ))
}

#[cfg(not(target_os = "linux"))]
fn remove_access_acl(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

impl IndexSink for LocalSink {
    /// Under `--mirror-permissions`, set the index root's access. In the ACL mode this is the
    /// run's first ACL, so a filesystem without POSIX ACLs fails here, with any marker intact
    /// and no partition written.
    fn preflight(&self) -> Result<()> {
        if let Some((_, ref access)) = self.mirror {
            let plan = plan_dir_access(IndexDir::Root, access);
            self.apply_dir_access(&self.outdir, &plan, access.mode)?;
        }
        Ok(())
    }

    fn access_notes(&self) -> Vec<String> {
        let [owner, group, admin] = self
            .shortfalls
            .each_ref()
            .map(|c| c.load(Ordering::Relaxed));
        let mut notes = Vec::new();
        if owner > 0 {
            notes.push(format!(
                "{owner} index director{} not grant the source directory's owner access: \
                 --mirror-permissions=chown cannot name a user",
                if owner == 1 { "y does" } else { "ies do" }
            ));
        }
        if group > 0 {
            notes.push(format!(
                "{group} index director{} not grant the source directory's group access: a \
                 crawler other than root can give a directory only its own groups",
                if group == 1 { "y does" } else { "ies do" }
            ));
        }
        if admin > 0 {
            notes.push(format!(
                "{admin} index director{} not readable by every admin group: under \
                 --mirror-permissions=chown a directory has one group",
                if admin == 1 { "y is" } else { "ies are" }
            ));
        }
        notes
    }

    fn clear_marker(&self) -> Result<()> {
        clear_completion_marker(&self.outdir)
    }

    fn put_chunk(&self, partition: &str, id: usize, bytes: Vec<u8>) -> Result<()> {
        let partition_dir = self.outdir.join(partition);
        match self.mirror {
            Some((ref root, ref access)) => self.prepare_partition_dir(root, access, partition)?,
            None => fs::create_dir_all(&partition_dir).with_context(|| {
                format!(
                    "Failed to create partition dir: {}",
                    partition_dir.display()
                )
            })?,
        }

        // Write to .partial file first; finalize renames it atomically.
        let partial_path = partition_dir.join(chunk_partial_name(id));
        fs::write(&partial_path, bytes)
            .with_context(|| format!("Failed to create file: {}", partial_path.display()))?;
        // The directory decides who reads a mirrored partition, so its chunks are readable by
        // whoever can enter it.
        self.apply_file_access(&partial_path)
    }

    fn finalize_partition(&self, partition: &str, count: usize) -> Result<usize> {
        let partition_dir = self.outdir.join(partition);

        // Rename all .partial files to .parquet (atomic on POSIX).
        for chunk_id in 0..count {
            let partial_path = partition_dir.join(chunk_partial_name(chunk_id));
            let final_path = partition_dir.join(chunk_final_name(chunk_id));
            fs::rename(&partial_path, &final_path).with_context(|| {
                format!(
                    "Failed to rename {} to {}",
                    partial_path.display(),
                    final_path.display()
                )
            })?;
        }

        // Prune any stale chunks beyond what we just wrote (from a prior larger run).
        let mut pruned = 0;
        for chunk_id in count.. {
            let stale_path = partition_dir.join(chunk_final_name(chunk_id));
            if stale_path.exists() {
                fs::remove_file(&stale_path).with_context(|| {
                    format!("Failed to remove stale chunk: {}", stale_path.display())
                })?;
                pruned += 1;
            } else {
                break; // No more consecutive chunks
            }
        }

        Ok(pruned)
    }

    fn write_marker(&self, contents: &str) -> Result<()> {
        write_completion_marker(&self.outdir, contents)?;
        self.apply_file_access(&completion_marker_path(&self.outdir))
    }

    fn writes_summaries(&self) -> bool {
        true
    }

    fn marker_claims_summaries(&self, root: &Path) -> Result<bool> {
        Ok(match crate::read_completion_marker(&self.outdir) {
            crate::MarkerRead::Body(body) => crate::completion_marker_summaries_from(&body, root),
            _ => false,
        })
    }

    /// Written to `.xdu-dirs.partial` and renamed over `.xdu-dirs` in the same directory, so a
    /// reader sees the old summary or the new one, never part of either. It takes the chunks'
    /// access: a mirrored partition directory decides who reads both.
    fn put_summary(&self, partition: &str, bytes: Option<Vec<u8>>) -> Result<()> {
        let dir = self.outdir.join(partition);
        let path = dir.join(SUMMARY_FILE);
        let partial = dir.join(SUMMARY_PARTIAL);
        match bytes {
            Some(bytes) => {
                fs::write(&partial, bytes)
                    .with_context(|| format!("Failed to create file: {}", partial.display()))?;
                self.apply_file_access(&partial)?;
                fs::rename(&partial, &path).with_context(|| {
                    format!(
                        "Failed to rename {} to {}",
                        partial.display(),
                        path.display()
                    )
                })
            }
            None => {
                for stale in [&path, &partial] {
                    match fs::remove_file(stale) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(e).with_context(|| {
                                format!("Failed to remove stale summary: {}", stale.display())
                            });
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn marker_location(&self) -> String {
        completion_marker_path(&self.outdir).display().to_string()
    }
}

/// True for a finalized chunk name (`NNNNNN.parquet`): the only files a stale-partition
/// sweep may remove.
pub fn is_chunk_file(name: &str) -> bool {
    name.strip_suffix(".parquet")
        .is_some_and(|stem| stem.len() == 6 && stem.bytes().all(|b| b.is_ascii_digit()))
}

/// Remove the chunks of a local partition that is no longer a split point, then every
/// directory that leaves empty, up to but not including the index root. Returns the number of
/// chunks removed.
///
/// Only a full run calls this: it alone knows the complete set of split points. Without it a
/// partition whose directory was deleted, or folded into its parent by a new split spec,
/// would stay on disk and every reader would count its files twice. Its directory summary
/// goes with it, or a summary glob would still count the files. Anything else, and any nested
/// partition below, is left in place.
pub fn remove_stale_partition(outdir: &Path, key: &str) -> Result<usize> {
    let dir = outdir.join(key);
    let mut removed = 0;
    for entry in fs::read_dir(&dir)
        .with_context(|| format!("Failed to read partition dir: {}", dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let summary = name == SUMMARY_FILE || name == SUMMARY_PARTIAL;
        if entry.file_type()?.is_file() && (is_chunk_file(&name) || summary) {
            fs::remove_file(entry.path()).with_context(|| {
                format!("Failed to remove stale chunk: {}", entry.path().display())
            })?;
            if !summary {
                removed += 1;
            }
        }
    }
    let mut d = dir.as_path();
    while d != outdir && fs::remove_dir(d).is_ok() {
        match d.parent() {
            Some(p) => d = p,
            None => break,
        }
    }
    Ok(removed)
}

/// Remove every partition in `existing` that is neither one of `keys` nor `__root__`, and
/// return each one that held chunks with its chunk count, for the caller to report.
///
/// Only a full run calls this, for the reason `remove_stale_partition` gives.
pub fn remove_stale_partitions(
    outdir: &Path,
    existing: &[String],
    keys: &[String],
) -> Result<Vec<(String, usize)>> {
    let keep: HashSet<&str> = keys
        .iter()
        .map(String::as_str)
        .chain([ROOT_PARTITION])
        .collect();
    let mut removed = Vec::new();
    for key in existing {
        if !keep.contains(key.as_str()) {
            let n = remove_stale_partition(outdir, key)?;
            if n > 0 {
                removed.push((key.clone(), n));
            }
        }
    }
    Ok(removed)
}

/// Create a local index directory if it is missing, and return its canonical path, which the
/// manifest and every later comparison use.
pub fn prepare_local_outdir(outdir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(outdir)
        .with_context(|| format!("Failed to create output directory: {}", outdir.display()))?;
    Ok(outdir.canonicalize()?)
}

/// Join a run's driver threads and return the first error any of them returned, or a panic as
/// one. Every handle is joined, so no driver outlives the run's error.
pub fn join_drivers(handles: Vec<std::thread::ScopedJoinHandle<'_, Result<()>>>) -> Result<()> {
    let mut first_error: Option<anyhow::Error> = None;
    for handle in handles {
        let result = handle
            .join()
            // Reachable only under unwind (tests/debug); release sets panic="abort".
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Driver thread panicked")));
        if let (Err(e), None) = (result, &first_error) {
            first_error = Some(e);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// The chunk filename that is written first, before atomic finalization.
///
/// Zero-padded sequential ids give a deterministic, gap-free chunk sequence that
/// `finalize` can prune against.
pub fn chunk_partial_name(id: usize) -> String {
    format!("{:06}.parquet.partial", id)
}

/// The finalized chunk filename a reader globs (`*/*.parquet`).
pub fn chunk_final_name(id: usize) -> String {
    format!("{:06}.parquet", id)
}

/// Encode one chunk's rows as a complete Parquet file into `sink`, returning the sink.
///
/// The one place chunk bytes are produced: every chunk of every index is written with these
/// properties, whatever it is written to, so two copies of the encoder cannot drift into two
/// file formats. Rows take the schema of `batch`, which callers build from `get_schema()`.
pub fn encode_chunk<W: Write + Send>(sink: W, batch: &RecordBatch) -> Result<W> {
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .build();
    let mut writer = ArrowWriter::try_new(sink, batch.schema(), Some(props))?;
    writer.write(batch)?;
    Ok(writer.into_inner()?)
}

/// The seven integer index columns derived from a file's metadata, under the chosen
/// size mode: size, uid, gid, permission bits, atime, mtime, ctime — schema order,
/// so the call site unpacks them straight into `PartitionBuffer::add`.
///
/// The `MetadataExt` reads (`blocks()`×512 for disk usage, `atime()`, `uid()`,
/// `gid()`, `mode()`, `mtime()`, `ctime()`) are Unix-only. The caller performs the
/// `stat` syscall and passes the borrowed `Metadata` in. The stored mode is masked to
/// the permission bits; the file-type bits are constant (only regular files are
/// indexed) and would only force every reader to mask them back off.
pub fn file_measurements(
    metadata: &Metadata,
    size_mode: SizeMode,
) -> (i64, i64, i64, i64, i64, i64, i64) {
    let disk_usage = metadata.blocks() * 512;
    let file_len = metadata.len();
    let file_size = size_mode.calculate(disk_usage, file_len);

    (
        file_size as i64,
        metadata.uid() as i64,
        metadata.gid() as i64,
        (metadata.mode() & 0o7777) as i64,
        metadata.atime(),
        metadata.mtime(),
        metadata.ctime(),
    )
}

/// Convert a path to the index's UTF-8 `path` column, reporting whether bytes were lost.
///
/// The schema's `path` column is UTF-8, so a filename carrying invalid bytes is stored
/// with U+FFFD replacements: the row no longer names a real file and cannot be unlinked
/// by `xdu-rm`. The caller counts and reports those rows — storing the raw bytes would
/// require an index-format change. A valid UTF-8 path borrows, so the common case does
/// not allocate at all.
pub fn lossy_path(path: &Path) -> (Cow<'_, str>, bool) {
    match path.to_string_lossy() {
        Cow::Borrowed(valid) => (Cow::Borrowed(valid), false),
        Cow::Owned(replaced) => (Cow::Owned(replaced), true),
    }
}

/// A top-level entry under the indexed root, classified by the crawler's `read_dir`
/// pass. The directory I/O lives in the bin; `build_work_queue` is pure over these
/// so the ordering/classification decision can be tested without a filesystem.
///
/// `path` carries the real bytes from `read_dir` (so a non-UTF-8 directory name is
/// still walked correctly), while `name` is the lossy string used as the partition
/// key and for `--partition` filtering — mirroring the original inline logic.
pub struct TopEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub is_file: bool,
    pub is_symlink: bool,
}

/// A unit of work for a driver thread: one partition to crawl.
///
/// `depth` is the walk root's depth below the crawl root, which the walker needs to know
/// where split points can still occur below it (`SplitSkip`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkItem {
    pub path: PathBuf,
    pub partition: String,
    pub max_depth: Option<usize>,
    pub depth: usize,
}

/// The split-point directories every walker leaves to their own work items.
///
/// Without this a file below a nested split point would be indexed twice: once by its own
/// partition and once by the walk of its parent. Matching is on real paths, so a non-UTF-8
/// name is skipped exactly where it is walked.
#[derive(Clone, Debug, Default)]
pub struct SplitSkip {
    paths: HashSet<PathBuf>,
    /// The deepest split point; below it no directory can be skipped and none is checked.
    max_depth: usize,
}

impl SplitSkip {
    pub fn new(points: &[SplitPoint]) -> Self {
        Self {
            paths: points.iter().map(|p| p.path.clone()).collect(),
            max_depth: points.iter().map(|p| key_depth(&p.key)).max().unwrap_or(0),
        }
    }

    /// True when the children of a directory at `depth` below the crawl root can include a
    /// split point, so the walker must filter them.
    pub fn checks_children_at(&self, depth: usize) -> bool {
        depth < self.max_depth
    }

    /// True when the directory at `path` is a split point.
    pub fn skips(&self, path: &Path) -> bool {
        self.paths.contains(path)
    }
}

/// Statistics returned from a crawl operation.
///
/// `vanished` counts benign skips (a file that disappeared between walk and stat —
/// an `ENOENT` race, common on a live filesystem); `errors` counts hard failures
/// (permission/I/O, or a directory read that hid a whole subtree) that make the run
/// exit non-zero unless `--allow-errors` is set; `lossy_paths` counts rows whose
/// path was stored with U+FFFD replacements and so cannot round-trip.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrawlStats {
    pub files: u64,
    pub bytes: u64,
    pub pruned: usize,
    pub vanished: u64,
    pub errors: u64,
    pub lossy_paths: u64,
}

impl CrawlStats {
    /// Fold another unit's totals into this one (associative aggregation).
    pub fn merge(&mut self, other: &CrawlStats) {
        self.files += other.files;
        self.bytes += other.bytes;
        self.pruned += other.pruned;
        self.vanished += other.vanished;
        self.errors += other.errors;
        self.lossy_paths += other.lossy_paths;
    }

    /// The `, pruned N stale, N vanished, N errors, N non-UTF-8` tail of a run's completion
    /// line, naming only the counts that are not zero.
    pub fn summary_suffix(&self) -> String {
        let mut s = String::new();
        if self.pruned > 0 {
            s.push_str(&format!(", pruned {} stale", self.pruned));
        }
        if self.vanished > 0 {
            s.push_str(&format!(", {} vanished", self.vanished));
        }
        if self.errors > 0 {
            s.push_str(&format!(", {} errors", self.errors));
        }
        if self.lossy_paths > 0 {
            s.push_str(&format!(", {} non-UTF-8", self.lossy_paths));
        }
        s
    }
}

/// How a per-entry crawl error should be handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryError {
    /// The entry vanished between walk and stat (`ENOENT` race) — benign; skip and
    /// keep the run's exit status clean.
    Vanished,
    /// A hard error (permission denied, I/O, a directory read that hid a subtree, or a
    /// non-I/O walk error such as a symlink loop) — report it and fail the run.
    Hard,
}

/// Classify an I/O error encountered while walking or stat-ing an entry.
///
/// `kind` is `None` when a walk error carries no underlying `io::Error` (a symlink
/// loop or a busy thread-pool); those are treated as hard. Only `NotFound` (the file
/// raced away) is benign — every other kind hides data and must fail the run.
pub fn classify_io_error(kind: Option<std::io::ErrorKind>) -> EntryError {
    match kind {
        Some(std::io::ErrorKind::NotFound) => EntryError::Vanished,
        _ => EntryError::Hard,
    }
}

/// Turn the classified top-level entries into an ordered work queue, one partition per
/// top-level directory: the flat layout, `build_split_work_queue` with the default spec.
pub fn build_work_queue(
    entries: Vec<TopEntry>,
    top_dir: &Path,
    partition_filter: Option<&HashSet<String>>,
) -> Result<VecDeque<WorkItem>> {
    let points: Vec<SplitPoint> = entries
        .iter()
        .filter(|e| e.is_dir)
        .map(|e| SplitPoint {
            key: e.name.clone(),
            path: e.path.clone(),
        })
        .collect();
    build_split_work_queue(entries, top_dir, &points, partition_filter, false)
}

/// Turn the classified top-level entries and the resolved split points into an ordered work
/// queue.
///
/// Pure decision/ordering: each split point becomes a partition `WorkItem` (subject to the
/// `--partition` filter) in ascending key order for deterministic output, and a single
/// `__root__` item is pushed **first** iff the root holds something no split point claims —
/// a loose top-level file, or a top-level directory that is not itself a split point. When
/// every top-level directory is a split point the root walk is depth-1, as it always was.
/// An empty result is an error — there is nothing to index.
///
/// The filter names partitions by key, and `recursive` adds every partition nested below a
/// named one. `__root__` is always walked when it is depth-1, and otherwise only when named.
///
/// A top-level directory whose name appears in `RESERVED_INDEX_NAMES` is rejected before the
/// `--partition` filter is consulted: it would be written over an entry the index root
/// already owns.
///
/// The root trigger is `is_file()` only: the walk excludes symlinks, so a root whose
/// only loose entries are symlinks would otherwise spawn a `__root__` partition that
/// indexes nothing.
pub fn build_split_work_queue(
    entries: Vec<TopEntry>,
    top_dir: &Path,
    split_points: &[SplitPoint],
    partition_filter: Option<&HashSet<String>>,
    recursive: bool,
) -> Result<VecDeque<WorkItem>> {
    let point_paths: HashSet<&Path> = split_points.iter().map(|p| p.path.as_path()).collect();
    let mut has_root_files = false;
    let mut root_has_unsplit_dirs = false;

    for entry in &entries {
        if entry.is_dir {
            // A subdirectory whose name the index root already claims would be written
            // as that entry: over the synthetic loose-file partition (both start at
            // chunk id 0, so their chunks overwrite each other and each one's finalize
            // prunes the other's tail), or over the completion marker (a directory at
            // that path fails the attestation write and leaves every later run unable
            // to clear it, from any source tree). Reject instead of corrupting — the
            // check is unconditional because the collision is with what is already
            // on disk, not with what this run happens to select, and it iterates the
            // whole reserved list so a newly reserved name is covered by construction.
            if let Some((name, claimed_by)) = RESERVED_INDEX_NAMES
                .iter()
                .find(|(name, _)| *name == entry.name)
            {
                anyhow::bail!(
                    "top-level directory '{}' in {} uses a name reserved by the index \
                     layout for {}; rename it before indexing",
                    name,
                    top_dir.display(),
                    claimed_by
                );
            }
            if !point_paths.contains(entry.path.as_path()) {
                root_has_unsplit_dirs = true;
            }
        } else if entry.is_file {
            has_root_files = true;
        }
    }

    let selected = |key: &str| match partition_filter {
        None => true,
        Some(pf) => pf
            .iter()
            .any(|wanted| key == wanted || (recursive && key_in_subtree(key, wanted))),
    };

    let mut partition_items: Vec<WorkItem> = split_points
        .iter()
        .filter(|p| selected(&p.key))
        .map(|p| WorkItem {
            path: p.path.clone(),
            partition: p.key.clone(),
            max_depth: None,
            depth: key_depth(&p.key),
        })
        .collect();

    // Sort for deterministic output order.
    partition_items.sort_by(|a, b| a.partition.cmp(&b.partition));

    // Root first, then partitions.
    let mut work_queue: VecDeque<WorkItem> = VecDeque::with_capacity(partition_items.len() + 1);

    // A filtered run re-walks the loose top-level files, as it always has, while that walk is
    // depth-1. A root that owns whole unsplit directories can be as large as any partition,
    // so then it is walked only when named.
    let root_selected = match partition_filter {
        None => true,
        Some(pf) => pf.contains(ROOT_PARTITION) || !root_has_unsplit_dirs,
    };
    if (has_root_files || root_has_unsplit_dirs) && root_selected {
        work_queue.push_back(WorkItem {
            path: top_dir.to_path_buf(),
            partition: ROOT_PARTITION.to_string(),
            // Every top-level directory is walked as its own partition, so nothing below
            // depth 1 belongs to the root.
            max_depth: if root_has_unsplit_dirs { None } else { Some(1) },
            depth: 0,
        });
    }
    for item in partition_items {
        work_queue.push_back(item);
    }

    if work_queue.is_empty() {
        anyhow::bail!("No partitions found in {}", top_dir.display());
    }

    // Two work items sharing a partition name would clobber each other's chunks. The
    // names come from distinct directory entries, but a name carrying invalid UTF-8
    // is lossily converted, so two different directories can still collapse onto one
    // key here — a real guard, not a redundant assertion.
    let mut seen: HashSet<&str> = HashSet::with_capacity(work_queue.len());
    for item in &work_queue {
        if !seen.insert(item.partition.as_str()) {
            anyhow::bail!(
                "two top-level directories in {} map to the same partition name '{}' \
                 (a non-UTF-8 name is stored lossily); rename one before indexing",
                top_dir.display(),
                item.partition
            );
        }
    }

    Ok(work_queue)
}

/// Typical bytes per path, used only to size the chunk's initial string buffer.
const ESTIMATED_PATH_BYTES: usize = 64;

/// Rows the builders reserve up front, capped well below a default `--buffsize`.
///
/// Reserving a whole chunk would allocate megabytes per partition even for a partition
/// holding a handful of files — and an index over one directory per user is mostly small
/// partitions. The builders grow geometrically instead, so a large partition reaches full
/// size in a few reallocations whose cost is nothing beside the `stat` per row.
const INITIAL_ROW_CAPACITY: usize = 8192;

/// One pre-sized Arrow builder per index column. A struct, not a tuple: eight
/// positional builders would invite an ordering slip every time one is touched.
struct ChunkBuilders {
    path: StringBuilder,
    size: Int64Builder,
    uid: Int64Builder,
    gid: Int64Builder,
    mode: Int64Builder,
    atime: Int64Builder,
    mtime: Int64Builder,
    ctime: Int64Builder,
}

impl ChunkBuilders {
    /// Builders sized for a first batch of rows; they grow from there as needed.
    fn new(buffsize: usize) -> Self {
        let rows = buffsize.min(INITIAL_ROW_CAPACITY);
        Self {
            path: StringBuilder::with_capacity(rows, rows.saturating_mul(ESTIMATED_PATH_BYTES)),
            size: Int64Builder::with_capacity(rows),
            uid: Int64Builder::with_capacity(rows),
            gid: Int64Builder::with_capacity(rows),
            mode: Int64Builder::with_capacity(rows),
            atime: Int64Builder::with_capacity(rows),
            mtime: Int64Builder::with_capacity(rows),
            ctime: Int64Builder::with_capacity(rows),
        }
    }
}

/// Per-partition buffer that accumulates records and flushes them to its sink as Parquet.
///
/// Records are appended straight into the Arrow builders as they arrive, so a path's
/// bytes are copied once — into the column that gets written — rather than into an
/// intermediate row struct first. `flush` then only has to `finish` the builders, encode
/// the chunk once into memory and hand the bytes to the sink.
pub struct PartitionBuffer {
    partition: String,
    sink: Arc<dyn IndexSink>,
    builders: ChunkBuilders,
    /// Rows appended since the last flush (the builders do not expose a row count).
    buffered: usize,
    buffsize: usize,
    chunk_counter: usize,
    schema: Arc<Schema>,
    /// The partition's directory totals, built as its files arrive; `None` when the sink
    /// keeps no summaries, or once `finalize` has published them.
    dirs: Option<DirRollup>,
    /// Track statistics for this partition.
    pub file_count: u64,
    pub byte_count: u64,
}

impl PartitionBuffer {
    /// `root` is the crawl root as stored in every path, where the summary's rows stop.
    pub fn new(
        partition: String,
        sink: Arc<dyn IndexSink>,
        buffsize: usize,
        schema: Arc<Schema>,
        root: &str,
    ) -> Self {
        let dirs = sink.writes_summaries().then(|| DirRollup::new(root));
        Self {
            dirs,
            partition,
            sink,
            builders: ChunkBuilders::new(buffsize),
            buffered: 0,
            buffsize,
            chunk_counter: 0,
            schema,
            file_count: 0,
            byte_count: 0,
        }
    }

    /// Append one indexed file. `size` is already resolved under the run's `SizeMode`.
    ///
    /// Eight positional values are the whole row in schema order; grouping them
    /// would reintroduce the intermediate row type the builders exist to avoid.
    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        path: &str,
        size: i64,
        uid: i64,
        gid: i64,
        mode: i64,
        atime: i64,
        mtime: i64,
        ctime: i64,
    ) -> Result<()> {
        self.file_count += 1;
        self.byte_count += size as u64;
        if let Some(ref mut dirs) = self.dirs {
            dirs.add(path, size, uid, gid, mode, atime, mtime, ctime)?;
        }

        self.builders.path.append_value(path);
        self.builders.size.append_value(size);
        self.builders.uid.append_value(uid);
        self.builders.gid.append_value(gid);
        self.builders.mode.append_value(mode);
        self.builders.atime.append_value(atime);
        self.builders.mtime.append_value(mtime);
        self.builders.ctime.append_value(ctime);
        self.buffered += 1;

        if self.buffered >= self.buffsize {
            self.flush()?;
        }
        Ok(())
    }

    /// Record a directory's own mode (`st_mode & 0o7777`) for the partition's summary. `path`
    /// is the directory's stored path: the crawl root, or a directory below it.
    pub fn add_dir(&mut self, path: &str, mode: i64) -> Result<()> {
        if let Some(ref mut dirs) = self.dirs {
            dirs.note_dir(path, mode)?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        if self.buffered == 0 {
            return Ok(());
        }

        let chunk_id = self.chunk_counter;
        self.chunk_counter += 1;

        // `finish` hands over the accumulated buffers and leaves the builders empty, so
        // the next chunk starts from a fresh pre-sized set.
        let schema = self.schema.clone();
        let mut builders = std::mem::replace(&mut self.builders, ChunkBuilders::new(self.buffsize));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(builders.path.finish()),
                Arc::new(builders.size.finish()),
                Arc::new(builders.uid.finish()),
                Arc::new(builders.gid.finish()),
                Arc::new(builders.mode.finish()),
                Arc::new(builders.atime.finish()),
                Arc::new(builders.mtime.finish()),
                Arc::new(builders.ctime.finish()),
            ],
        )?;
        self.buffered = 0;

        // One encode, into memory; the sink decides how the bytes become a chunk.
        let bytes = encode_chunk(Vec::new(), &batch)?;
        self.sink.put_chunk(&self.partition, chunk_id, bytes)
    }

    /// Finalize every chunk this buffer flushed and prune the stale tail, then publish the
    /// partition's directory summary, through the sink. The summary follows the chunks, so a
    /// published summary never describes chunks that are not yet visible.
    pub fn finalize(&mut self) -> Result<usize> {
        let pruned = self
            .sink
            .finalize_partition(&self.partition, self.chunk_counter)?;
        if let Some(dirs) = self.dirs.take() {
            let bytes = match dirs.finish() {
                Some(rows) => Some(encode_summary(&rows)?),
                None => None,
            };
            self.sink.put_summary(&self.partition, bytes)?;
        }
        Ok(pruned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acl_entries(acl: &[u8]) -> Vec<(u16, u16, u32)> {
        acl[4..]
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

    fn user(id: u32, perm: u32) -> AclEntry {
        AclEntry {
            tag: AclTag::User,
            id,
            perm,
        }
    }

    fn group(id: u32, perm: u32) -> AclEntry {
        AclEntry {
            tag: AclTag::Group,
            id,
            perm,
        }
    }

    #[test]
    fn test_access_acl_encoding() {
        let acl = access_acl(0o701, &[group(900, 0o5), user(4242, 0o5), group(77, 0o1)]);
        assert_eq!(u32::from_le_bytes(acl[..4].try_into().unwrap()), 2);
        assert_eq!(
            acl_entries(&acl),
            vec![
                (0x01, 0o7, u32::MAX),
                (0x02, 0o5, 4242),
                (0x04, 0o0, u32::MAX),
                (0x08, 0o1, 77),
                (0x08, 0o5, 900),
                (0x10, 0o5, u32::MAX),
                (0x20, 0o1, u32::MAX),
            ],
            "sorted by tag and id, the mask the union of the group class"
        );
        // A source group that is also the admin group is one entry, or the kernel refuses it.
        let merged = access_acl(0o700, &[group(900, 0o1), group(900, 0o4)]);
        assert_eq!(
            acl_entries(&merged),
            vec![
                (0x01, 0o7, u32::MAX),
                (0x04, 0o0, u32::MAX),
                (0x08, 0o5, 900),
                (0x10, 0o5, u32::MAX),
                (0x20, 0o0, u32::MAX),
            ]
        );
        // No named entry: the mode alone, without a mask.
        assert_eq!(
            acl_entries(&access_acl(0o755, &[])),
            vec![
                (0x01, 0o7, u32::MAX),
                (0x04, 0o5, u32::MAX),
                (0x20, 0o5, u32::MAX)
            ]
        );
    }

    fn access(mode: MirrorMode, euid: u32, umask: u32, admin: Option<u32>) -> Access {
        Access {
            mode,
            euid,
            umask,
            admin_gids: admin.into_iter().collect(),
            groups: vec![100, 300],
        }
    }

    fn source(uid: u32, gid: u32, mode: u32) -> IndexDir {
        IndexDir::Mirrors(SourceAccess { uid, gid, mode })
    }

    /// Root in the ACL mode: everything 0:0, so no source group is charged quota; the source's
    /// owner, group and the admin group by named entries; write, setgid and sticky never.
    #[test]
    fn test_plan_acl_mode_as_root() {
        let root = access(MirrorMode::Acl, 0, 0o077, Some(900));
        let plan = plan_dir_access(source(4242, 500, 0o3775), &root);
        assert_eq!(
            plan,
            DirAccess {
                owner: Some(0),
                group: Some(0),
                mode: 0o705,
                acl: Some(vec![user(4242, 0o5), group(500, 0o5), group(900, 0o5)]),
                shortfall: Shortfall::default(),
            },
            "root's umask does not narrow an index built for others"
        );
        // A source closed to its group and others grants only its owner, and the admin group.
        let closed = plan_dir_access(source(4242, 500, 0o700), &root);
        assert_eq!(closed.mode, 0o700);
        assert_eq!(closed.acl, Some(vec![user(4242, 0o5), group(900, 0o5)]));
        // The crawler's own directory names no user.
        let own = plan_dir_access(source(0, 500, 0o750), &root);
        assert_eq!(own.acl, Some(vec![group(500, 0o5), group(900, 0o5)]));

        let top = plan_dir_access(IndexDir::Root, &root);
        assert_eq!((top.owner, top.group, top.mode), (Some(0), Some(0), 0o755));
        assert_eq!(top.acl, Some(vec![group(900, 0o5)]));
        let loose = plan_dir_access(IndexDir::RootPartition, &root);
        assert_eq!(loose.mode, 0o700);
        assert_eq!(loose.acl, Some(vec![group(900, 0o5)]));

        let no_admin = access(MirrorMode::Acl, 0, 0, None);
        assert_eq!(
            plan_dir_access(IndexDir::RootPartition, &no_admin).acl,
            Some(vec![])
        );
    }

    /// Another user in the ACL mode keeps the owner and group it creates with, and its umask
    /// bounds the mode; the named entries are what mirroring adds.
    #[test]
    fn test_plan_acl_mode_as_a_user() {
        let user_run = access(MirrorMode::Acl, 1000, 0o027, Some(900));
        let plan = plan_dir_access(source(4242, 500, 0o755), &user_run);
        assert_eq!((plan.owner, plan.group), (None, None));
        assert_eq!(plan.mode, 0o700, "others' bits removed by the umask");
        assert_eq!(
            plan.acl,
            Some(vec![user(4242, 0o5), group(500, 0o5), group(900, 0o5)])
        );
        let top = plan_dir_access(IndexDir::Root, &user_run);
        assert_eq!(top.mode, 0o750);
        let open = access(MirrorMode::Acl, 1000, 0o022, None);
        assert_eq!(plan_dir_access(source(1000, 500, 0o755), &open).mode, 0o705);
    }

    /// The chown mode: the source's group when the crawler may give it, else the crawler's
    /// group with no group access; the owner and admin shortfalls are counted, never widened.
    #[test]
    fn test_plan_chown_mode() {
        let root = access(MirrorMode::Chown, 0, 0o077, Some(900));
        let plan = plan_dir_access(source(4242, 500, 0o2750), &root);
        assert_eq!(
            plan,
            DirAccess {
                owner: Some(0),
                group: Some(500),
                mode: 0o750,
                acl: None,
                shortfall: Shortfall {
                    owner: true,
                    group: false,
                    admin: true,
                },
            }
        );
        // Readable by others: the admin group reads it without a group of its own.
        let open = plan_dir_access(source(0, 500, 0o755), &root);
        assert_eq!(open.shortfall, Shortfall::default());
        // The admin group as the source's group reads it as that group.
        let admins = plan_dir_access(source(0, 900, 0o750), &root);
        assert!(!admins.shortfall.admin);

        let loose = plan_dir_access(IndexDir::RootPartition, &root);
        assert_eq!((loose.group, loose.mode), (Some(900), 0o750));
        let top = plan_dir_access(IndexDir::Root, &root);
        assert_eq!((top.owner, top.group, top.mode), (Some(0), Some(0), 0o755));

        // A user may give only its own groups (100 and 300 here).
        let user_run = access(MirrorMode::Chown, 1000, 0o022, Some(900));
        let mine = plan_dir_access(source(1000, 300, 0o750), &user_run);
        assert_eq!(
            (mine.owner, mine.group, mine.mode),
            (None, Some(300), 0o750)
        );
        assert!(!mine.shortfall.group);
        let theirs = plan_dir_access(source(4242, 500, 0o755), &user_run);
        assert_eq!((theirs.group, theirs.mode), (None, 0o705));
        assert!(theirs.shortfall.group && theirs.shortfall.owner);
        let loose = plan_dir_access(IndexDir::RootPartition, &user_run);
        assert_eq!((loose.group, loose.mode), (None, 0o700));
        assert!(loose.shortfall.admin);
        let tight = access(MirrorMode::Chown, 1000, 0o077, None);
        assert_eq!(
            plan_dir_access(source(1000, 300, 0o755), &tight).mode,
            0o700
        );
    }

    /// Several admin groups: one named entry each in the ACL mode; in the chown mode a
    /// directory holds one group, so `__root__` takes the first the crawler may give and every
    /// other admin group is a shortfall.
    #[test]
    fn test_plan_with_several_admin_groups() {
        let mut acl = access(MirrorMode::Acl, 0, 0o077, None);
        acl.admin_gids = vec![900, 901];
        assert_eq!(
            plan_dir_access(source(4242, 500, 0o750), &acl).acl,
            Some(vec![
                user(4242, 0o5),
                group(500, 0o5),
                group(900, 0o5),
                group(901, 0o5)
            ])
        );
        assert_eq!(
            plan_dir_access(IndexDir::RootPartition, &acl).acl,
            Some(vec![group(900, 0o5), group(901, 0o5)])
        );

        let mut chown = access(MirrorMode::Chown, 0, 0o077, None);
        chown.admin_gids = vec![900, 901];
        let loose = plan_dir_access(IndexDir::RootPartition, &chown);
        assert_eq!((loose.group, loose.mode), (Some(900), 0o750));
        assert!(loose.shortfall.admin, "901 cannot share 900's directory");
        // Open to others, every admin group reads it.
        let open = plan_dir_access(source(0, 500, 0o755), &chown);
        assert!(!open.shortfall.admin);
        // One admin group as the source's group still leaves the other short.
        let one = plan_dir_access(source(0, 900, 0o750), &chown);
        assert!(one.shortfall.admin);

        // A user gives only its own groups (100 and 300): the first of those it names.
        let mut user_run = access(MirrorMode::Chown, 1000, 0o022, None);
        user_run.admin_gids = vec![900, 300];
        let loose = plan_dir_access(IndexDir::RootPartition, &user_run);
        assert_eq!((loose.group, loose.mode), (Some(300), 0o750));
        assert!(loose.shortfall.admin);
    }

    #[test]
    fn test_file_mode_follows_the_umask_except_for_root() {
        assert_eq!(access(MirrorMode::Acl, 0, 0o077, None).file_mode(), 0o644);
        assert_eq!(
            access(MirrorMode::Acl, 1000, 0o077, None).file_mode(),
            0o600
        );
        assert_eq!(
            access(MirrorMode::Chown, 1000, 0o022, None).file_mode(),
            0o644
        );
    }

    /// The kernel takes the encoding, reports the mask as the group bits, and gives it back
    /// unchanged; removing it leaves no ACL. Any user may set an ACL on a directory they own.
    /// The named entry is this process's own uid: inside a user namespace, such as an
    /// Apptainer container, an ACL naming an unmapped uid is refused with EINVAL.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_access_acl_round_trip() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("d");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        // SAFETY: geteuid cannot fail.
        let acl = access_acl(0o700, &[user(unsafe { libc::geteuid() }, 0o5)]);
        match set_access_acl(&dir, &acl) {
            Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
                eprintln!("skipped: no POSIX ACLs on {}", tmp.path().display());
                return;
            }
            r => r.unwrap(),
        }
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750, "the group bits report the mask");

        let path = c_path(&dir).unwrap();
        let mut buf = vec![0u8; 256];
        // SAFETY: both strings are NUL-terminated and `buf` is valid for its length.
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                ACCESS_ACL_XATTR.as_ptr().cast(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        assert!(n > 0, "{}", std::io::Error::last_os_error());
        assert_eq!(&buf[..n as usize], &acl[..]);

        remove_access_acl(&dir).unwrap();
        remove_access_acl(&dir).unwrap();
        // SAFETY: as above.
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                ACCESS_ACL_XATTR.as_ptr().cast(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        assert_eq!(n, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENODATA)
        );
    }

    use crate::get_schema;
    use std::fs::File;
    use std::io::Write;

    fn local_buffer(outdir: &Path, buffsize: usize) -> PartitionBuffer {
        let sink: Arc<dyn IndexSink> = Arc::new(LocalSink::new(outdir.to_path_buf()));
        PartitionBuffer::new("part".to_string(), sink, buffsize, get_schema(), "/")
    }

    /// One expected row in schema order: path plus the seven integer columns.
    type TestRow = (String, i64, i64, i64, i64, i64, i64, i64);

    fn top_dir(name: &str, is_dir: bool) -> TopEntry {
        TopEntry {
            path: Path::new("/data").join(name),
            name: name.to_string(),
            is_dir,
            is_file: !is_dir,
            is_symlink: false,
        }
    }

    // ---- chunk name helpers -------------------------------------------------

    #[test]
    fn test_chunk_name_helpers() {
        assert_eq!(chunk_partial_name(0), "000000.parquet.partial");
        assert_eq!(chunk_partial_name(42), "000042.parquet.partial");
        assert_eq!(chunk_final_name(0), "000000.parquet");
        assert_eq!(chunk_final_name(123456), "123456.parquet");
    }

    // ---- CrawlStats fold ----------------------------------------------------

    #[test]
    fn test_crawl_stats_merge_folds_totals() {
        let mut total = CrawlStats::default();
        assert_eq!(total, CrawlStats::default());

        total.merge(&CrawlStats {
            files: 3,
            bytes: 300,
            pruned: 1,
            vanished: 2,
            errors: 1,
            lossy_paths: 1,
        });
        total.merge(&CrawlStats {
            files: 2,
            bytes: 200,
            pruned: 0,
            vanished: 0,
            errors: 0,
            lossy_paths: 0,
        });
        total.merge(&CrawlStats {
            files: 5,
            bytes: 500,
            pruned: 4,
            vanished: 3,
            errors: 2,
            lossy_paths: 6,
        });

        assert_eq!(
            total,
            CrawlStats {
                files: 10,
                bytes: 1000,
                pruned: 5,
                vanished: 5,
                errors: 3,
                lossy_paths: 7,
            }
        );
    }

    #[test]
    fn test_classify_io_error() {
        use std::io::ErrorKind;
        assert_eq!(
            classify_io_error(Some(ErrorKind::NotFound)),
            EntryError::Vanished
        );
        assert_eq!(
            classify_io_error(Some(ErrorKind::PermissionDenied)),
            EntryError::Hard
        );
        assert_eq!(classify_io_error(Some(ErrorKind::Other)), EntryError::Hard);
        // A walk error with no underlying io::Error (loop / busy pool) is hard.
        assert_eq!(classify_io_error(None), EntryError::Hard);
    }

    // ---- build_work_queue ---------------------------------------------------

    #[test]
    fn test_build_work_queue_root_first_and_sorted() {
        let entries = vec![
            top_dir("bravo", true),
            top_dir("alpha", true),
            top_dir("loose.txt", false), // a loose top-level regular file
        ];
        let base = Path::new("/data");
        let queue = build_work_queue(entries, base, None).unwrap();

        let names: Vec<&str> = queue.iter().map(|w| w.partition.as_str()).collect();
        assert_eq!(names, vec![ROOT_PARTITION, "alpha", "bravo"]);

        // __root__ is depth-1; real partitions are unbounded depth.
        assert_eq!(queue[0].max_depth, Some(1));
        assert_eq!(queue[0].path, base.to_path_buf());
        assert_eq!(queue[1].max_depth, None);
        assert_eq!(queue[1].path, Path::new("/data/alpha"));
        assert_eq!(queue[2].max_depth, None);
    }

    #[test]
    fn test_build_work_queue_no_root_item_without_loose_files() {
        let entries = vec![top_dir("alpha", true), top_dir("bravo", true)];
        let queue = build_work_queue(entries, Path::new("/data"), None).unwrap();
        let names: Vec<&str> = queue.iter().map(|w| w.partition.as_str()).collect();
        assert_eq!(names, vec!["alpha", "bravo"]);
    }

    #[test]
    fn test_build_work_queue_partition_filter_excludes() {
        let entries = vec![
            top_dir("alpha", true),
            top_dir("bravo", true),
            top_dir("charlie", true),
        ];
        let filter: HashSet<String> = ["bravo".to_string()].into_iter().collect();
        let queue = build_work_queue(entries, Path::new("/data"), Some(&filter)).unwrap();
        let names: Vec<&str> = queue.iter().map(|w| w.partition.as_str()).collect();
        assert_eq!(names, vec!["bravo"]);
    }

    #[test]
    fn test_build_work_queue_symlink_does_not_trigger_root() {
        let link = TopEntry {
            path: Path::new("/data/link").to_path_buf(),
            name: "link".to_string(),
            is_dir: false,
            is_file: false,
            is_symlink: true,
        };

        // Symlinks are never indexed, so a loose one must not spawn an empty
        // __root__ partition alongside the real ones.
        let queue =
            build_work_queue(vec![top_dir("alpha", true), link], Path::new("/data"), None).unwrap();
        let names: Vec<&str> = queue.iter().map(|w| w.partition.as_str()).collect();
        assert_eq!(names, vec!["alpha"]);

        // A root holding nothing but symlinks has nothing to index at all.
        let only_link = TopEntry {
            path: Path::new("/data/link").to_path_buf(),
            name: "link".to_string(),
            is_dir: false,
            is_file: false,
            is_symlink: true,
        };
        let err = build_work_queue(vec![only_link], Path::new("/data"), None).unwrap_err();
        assert!(err.to_string().contains("No partitions found"));
    }

    #[test]
    fn test_build_work_queue_empty_errors() {
        let err = build_work_queue(Vec::new(), Path::new("/data"), None).unwrap_err();
        assert!(err.to_string().contains("No partitions found"));
    }

    #[test]
    fn test_build_work_queue_rejects_every_reserved_index_name() {
        // Driven from the list itself, so a name reserved later is covered here without
        // this test being remembered — which is the failure the list exists to prevent.
        assert!(
            RESERVED_INDEX_NAMES.len() >= 2,
            "both the loose-file partition and the completion marker are reserved"
        );

        for (reserved, claimed_by) in RESERVED_INDEX_NAMES {
            let entries = vec![
                top_dir("alpha", true),
                top_dir(reserved, true),
                top_dir("loose.txt", false),
            ];
            let err = build_work_queue(entries, Path::new("/data"), None).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains(reserved), "message should name it: {msg}");
            assert!(
                msg.contains("reserved") && msg.contains(claimed_by),
                "message should explain what it collides with: {msg}"
            );

            // It is rejected even when no loose file would create the synthetic item
            // and even when a --partition filter would have excluded it: the collision
            // is with the on-disk layout, not with this run's selection.
            let filter: HashSet<String> = ["alpha".to_string()].into_iter().collect();
            let entries = vec![top_dir("alpha", true), top_dir(reserved, true)];
            assert!(build_work_queue(entries, Path::new("/data"), Some(&filter)).is_err());
        }

        // A reserved name borne by a loose *file* is not a collision: it becomes a row in
        // the __root__ partition, not a directory entry at the index root.
        let entries = vec![top_dir("alpha", true), top_dir(COMPLETION_MARKER, false)];
        let queue = build_work_queue(entries, Path::new("/data"), None).unwrap();
        let names: Vec<&str> = queue.iter().map(|i| i.partition.as_str()).collect();
        assert_eq!(names, vec![ROOT_PARTITION, "alpha"]);
    }

    #[test]
    fn test_build_work_queue_rejects_duplicate_partition_names() {
        // Two distinct directories whose non-UTF-8 names both convert to the same
        // lossy string would write into one partition directory.
        let dup = |path: &str| TopEntry {
            path: PathBuf::from(path),
            name: "a\u{FFFD}b".to_string(),
            is_dir: true,
            is_file: false,
            is_symlink: false,
        };
        let entries = vec![dup("/data/a\u{FFFD}b-one"), dup("/data/a\u{FFFD}b-two")];
        let err = build_work_queue(entries, Path::new("/data"), None).unwrap_err();
        assert!(
            err.to_string().contains("same partition name"),
            "message should explain the collapse: {err}"
        );
    }

    // ---- per-file measurement ----------------------------------------------

    #[test]
    fn test_file_measurements_size_modes_and_identity() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("f.bin");
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&vec![b'x'; 5000]).unwrap();
        }
        let meta = fs::metadata(&path).unwrap();

        let (apparent, uid, gid, mode, atime, mtime, ctime) =
            file_measurements(&meta, SizeMode::ApparentSize);
        assert_eq!(apparent, 5000);
        assert_eq!(atime, meta.atime());
        assert_eq!(uid, meta.uid() as i64);
        assert_eq!(gid, meta.gid() as i64);
        assert_eq!(mode, (meta.mode() & 0o7777) as i64);
        assert_eq!(mtime, meta.mtime());
        assert_eq!(ctime, meta.ctime());

        let (disk, _, _, _, _, _, _) = file_measurements(&meta, SizeMode::DiskUsage);
        assert_eq!(disk, (meta.blocks() * 512) as i64);

        let (rounded, _, _, _, _, _, _) = file_measurements(&meta, SizeMode::BlockRounded(4096));
        assert_eq!(rounded, 8192); // 5000 rounds up to two 4096 blocks
    }

    #[test]
    fn test_lossy_path_flags_invalid_utf8() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        // A valid path borrows: the common case does not allocate.
        let clean = Path::new("/data/alice/notes.txt");
        let (converted, lossy) = lossy_path(clean);
        assert!(!lossy);
        assert!(matches!(converted, Cow::Borrowed(_)));
        assert_eq!(converted, "/data/alice/notes.txt");

        // Invalid bytes are replaced, flagged, and therefore owned.
        let bad = PathBuf::from(OsStr::from_bytes(b"/data/bad\xffname"));
        let (converted, lossy) = lossy_path(&bad);
        assert!(lossy, "invalid UTF-8 bytes must be flagged");
        assert!(converted.contains('\u{FFFD}'));
    }

    // ---- run sequencing shared by xdu and xdu-vast ----------------------------

    #[test]
    fn stale_partitions_are_those_no_key_names() {
        let dir = tempfile::TempDir::new().unwrap();
        let out = dir.path();
        for key in ["kept", "gone", "empty", ROOT_PARTITION] {
            fs::create_dir(out.join(key)).unwrap();
        }
        for key in ["kept", "gone", ROOT_PARTITION] {
            fs::write(out.join(key).join(chunk_final_name(0)), b"x").unwrap();
        }
        let existing: Vec<String> = ["kept", "gone", "empty", ROOT_PARTITION]
            .map(String::from)
            .to_vec();
        let removed = remove_stale_partitions(out, &existing, &["kept".to_string()]).unwrap();
        // A partition with no chunks is removed but not reported.
        assert_eq!(removed, vec![("gone".to_string(), 1)]);
        assert!(!out.join("gone").exists() && !out.join("empty").exists());
        assert!(out.join("kept").join(chunk_final_name(0)).exists());
        assert!(out.join(ROOT_PARTITION).join(chunk_final_name(0)).exists());
    }

    #[test]
    fn summary_suffix_names_only_nonzero_counts() {
        assert_eq!(CrawlStats::default().summary_suffix(), "");
        let stats = CrawlStats {
            pruned: 2,
            errors: 3,
            ..CrawlStats::default()
        };
        assert_eq!(stats.summary_suffix(), ", pruned 2 stale, 3 errors");
        let all = CrawlStats {
            files: 9,
            bytes: 9,
            pruned: 1,
            vanished: 2,
            errors: 3,
            lossy_paths: 4,
        };
        assert_eq!(
            all.summary_suffix(),
            ", pruned 1 stale, 2 vanished, 3 errors, 4 non-UTF-8"
        );
    }

    #[test]
    fn run_marker_claims_summaries_only_when_given_a_root() {
        let stats = CrawlStats::default();
        let plain = run_marker(&stats, crate::INDEX_FORMAT_VERSION, None);
        assert!(!crate::completion_marker_summaries(&plain));
        let root = Path::new("/nfs/p/lab");
        let claimed = run_marker(&stats, crate::NESTED_INDEX_FORMAT_VERSION, Some(root));
        assert!(crate::completion_marker_summaries_from(&claimed, root));
        assert_eq!(
            crate::completion_marker_format(&claimed),
            Some(crate::NESTED_INDEX_FORMAT_VERSION)
        );
    }

    #[test]
    fn join_drivers_returns_the_first_error_after_joining_all() {
        let joined = AtomicUsize::new(0);
        let result = std::thread::scope(|s| {
            let handles = (0..3)
                .map(|i| {
                    let joined = &joined;
                    s.spawn(move || {
                        joined.fetch_add(1, Ordering::SeqCst);
                        if i == 1 {
                            anyhow::bail!("driver {i} failed")
                        }
                        Ok(())
                    })
                })
                .collect();
            join_drivers(handles)
        });
        assert_eq!(result.unwrap_err().to_string(), "driver 1 failed");
        assert_eq!(joined.load(Ordering::SeqCst), 3);
    }

    // ---- completion marker --------------------------------------------------

    #[test]
    fn test_completion_marker_lifecycle() {
        let dir = tempfile::TempDir::new().unwrap();
        let index = dir.path();
        let marker = completion_marker_path(index);
        assert!(marker.ends_with(COMPLETION_MARKER));

        // Clearing an index that has no marker is a no-op, not an error.
        clear_completion_marker(index).unwrap();
        assert!(!marker.exists());

        let stats = CrawlStats {
            files: 7,
            bytes: 4096,
            pruned: 0,
            vanished: 1,
            errors: 2,
            lossy_paths: 3,
        };
        let contents = completion_marker_contents(&stats, 1_700_000_000);
        write_completion_marker(index, &contents).unwrap();
        assert!(marker.exists());

        let body = fs::read_to_string(&marker).unwrap();
        assert!(body.contains(&format!("xdu={}", env!("CARGO_PKG_VERSION"))));
        assert!(body.contains("completed_at=1700000000"));
        assert!(body.contains("files=7"));
        assert!(body.contains("bytes=4096"));
        assert!(body.contains("vanished=1"));
        assert!(body.contains("errors=2"));
        assert!(body.contains("lossy_paths=3"));
        assert!(body.contains(&format!("format={}", crate::INDEX_FORMAT_VERSION)));

        // A new run clears it again, leaving the index unattested until it finishes.
        clear_completion_marker(index).unwrap();
        assert!(!marker.exists());
    }

    // ---- PartitionBuffer::finalize -----------------------------------------

    #[test]
    fn test_finalize_renames_partials_and_prunes_stale_tail() {
        let dir = tempfile::TempDir::new().unwrap();
        let outdir = dir.path().to_path_buf();
        let mut buf = local_buffer(&outdir, 1);

        // buffsize 1 => each add flushes a chunk. Two records => 000000, 000001.
        buf.add("/part/a", 10, 1000, 1000, 0o644, 0, 50, 60)
            .unwrap();
        buf.add("/part/b", 20, 1000, 1000, 0o644, 0, 50, 60)
            .unwrap();

        let part_dir = outdir.join("part");
        // Seed a stale contiguous tail from a hypothetical prior larger run.
        for id in [2usize, 3] {
            File::create(part_dir.join(chunk_final_name(id))).unwrap();
        }

        let pruned = buf.finalize().unwrap();
        assert_eq!(pruned, 2);
        assert_eq!(buf.file_count, 2);

        assert!(part_dir.join(chunk_final_name(0)).exists());
        assert!(part_dir.join(chunk_final_name(1)).exists());
        assert!(!part_dir.join(chunk_final_name(2)).exists());
        assert!(!part_dir.join(chunk_final_name(3)).exists());
        // No .partial files survive a successful finalize.
        let leftovers = fs::read_dir(&part_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".partial"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn test_buffer_writes_every_row_across_chunk_boundaries() {
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

        let dir = tempfile::TempDir::new().unwrap();
        let outdir = dir.path().to_path_buf();
        // buffsize 2 over 5 rows exercises the auto-flush and the builder reset that
        // follows it, twice, plus a partial final chunk.
        let mut buf = local_buffer(&outdir, 2);

        let rows: Vec<TestRow> = (0..5)
            .map(|i| {
                (
                    format!("/part/f{i}"),
                    (i as i64 + 1) * 10,
                    1000 + i as i64,
                    2000 + i as i64,
                    0o644,
                    1000 + i as i64,
                    3000 + i as i64,
                    4000 + i as i64,
                )
            })
            .collect();
        for (path, size, uid, gid, mode, atime, mtime, ctime) in &rows {
            buf.add(path, *size, *uid, *gid, *mode, *atime, *mtime, *ctime)
                .unwrap();
        }
        buf.flush().unwrap();
        buf.finalize().unwrap();

        assert_eq!(buf.file_count, 5);
        assert_eq!(buf.byte_count, 10 + 20 + 30 + 40 + 50);

        // Read every chunk back and confirm the rows survived the builder resets in
        // order, values intact.
        let part_dir = outdir.join("part");
        let mut chunk_paths: Vec<PathBuf> = fs::read_dir(&part_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "parquet"))
            .collect();
        chunk_paths.sort();
        assert_eq!(chunk_paths.len(), 3); // 2 + 2 + 1

        let mut seen: Vec<TestRow> = Vec::new();
        for chunk in chunk_paths {
            let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(&chunk).unwrap())
                .unwrap()
                .build()
                .unwrap();
            for batch in reader {
                let batch = batch.unwrap();
                let paths = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<arrow::array::StringArray>()
                    .unwrap();
                let int_column = |n: usize| {
                    batch
                        .column(n)
                        .as_any()
                        .downcast_ref::<arrow::array::Int64Array>()
                        .unwrap()
                };
                let sizes = int_column(1);
                let uids = int_column(2);
                let gids = int_column(3);
                let modes = int_column(4);
                let atimes = int_column(5);
                let mtimes = int_column(6);
                let ctimes = int_column(7);
                for i in 0..batch.num_rows() {
                    seen.push((
                        paths.value(i).to_string(),
                        sizes.value(i),
                        uids.value(i),
                        gids.value(i),
                        modes.value(i),
                        atimes.value(i),
                        mtimes.value(i),
                        ctimes.value(i),
                    ));
                }
            }
        }
        assert_eq!(seen, rows);
    }

    #[test]
    fn test_finalize_prune_stops_at_first_gap() {
        let dir = tempfile::TempDir::new().unwrap();
        let outdir = dir.path().to_path_buf();
        let mut buf = local_buffer(&outdir, 100);

        // One flush => a single chunk 000000.
        buf.add("/part/a", 10, 1000, 1000, 0o644, 0, 50, 60)
            .unwrap();
        buf.flush().unwrap();

        let part_dir = outdir.join("part");
        // Stale 000001 exists, 000002 is a gap, 000003 exists beyond the gap.
        File::create(part_dir.join(chunk_final_name(1))).unwrap();
        File::create(part_dir.join(chunk_final_name(3))).unwrap();

        let pruned = buf.finalize().unwrap();
        // Prune starts at num_chunks (1): removes 000001, then 000002 is missing -> stop.
        assert_eq!(pruned, 1);
        assert!(part_dir.join(chunk_final_name(0)).exists());
        assert!(!part_dir.join(chunk_final_name(1)).exists());
        assert!(part_dir.join(chunk_final_name(3)).exists()); // untouched beyond the gap
    }
}
