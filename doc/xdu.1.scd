xdu(1)

# NAME

xdu - build a distributed file metadata index in Parquet format

# SYNOPSIS

*xdu* _DIR_ *-o* _OUTDIR_ \[*-j* _N_] \[*-B* _N_] \[*--apparent-size*] \[*-k* _SIZE_] \[*-p* _NAMES_ \[*-r*]] \[*--split-depth* _N_] \[*--split* _PATHS_] \[*--split-file* _FILE_] \[*--allow-errors*] \[*--include-snapshots* | *--snapshot-dir* _NAME_] \[*--mirror-permissions*\[=_HOW_]] \[*--admin-group* _GROUP_,...]

# DESCRIPTION

*xdu* crawls a filesystem directory tree and builds a Parquet index containing
file paths, sizes, and access times. The index is partitioned by top-level
subdirectory, enabling per-user queries without full-index scans.

Designed for HPC and enterprise storage environments where traditional tools
like *du*(1) and *find*(1) are too slow for regular auditing of filesystems
with hundreds of millions of files.

The index can be queried with *xdu-find*(1), explored interactively with
*xdu-view*(1), or analyzed directly with tools like DuckDB, Polars, or
Apache Spark.

# OPTIONS

_DIR_
	Top-level directory to index.

*-o*, *--outdir* _DIR_
	Output directory for the Parquet index, or an s3://BUCKET/PREFIX
	locator to build the index into an S3 bucket (see _S3 OUTPUT_). Required.

*-j*, *--jobs* _N_
	Number of parallel threads. Default: 4. See also *XDU_JOBS* in
	_ENVIRONMENT_.

*-B*, *--buffsize* _N_
	Number of records per output Parquet chunk. Default: 100000.

*--apparent-size*
	Report apparent file sizes (file length from stat) rather than actual
	disk usage (st_blocks \* 512). By default, *xdu* reports disk usage.

*-k*, *--block-size* _SIZE_
	Round sizes up to this block size (e.g., 128K, 1M). Useful when
	st_blocks is inaccurate (e.g., over NFS) and you know the filesystem
	block size. Implies *--apparent-size* for the base size, then rounds up.

*-p*, *--partition* _NAMES_
	Index only specific partitions, comma-separated: top-level subdirectory
	names, nested partition paths such as projects/big, or *\_\_root\_\_*.
	Useful for incremental re-indexing. The loose top-level files are
	re-indexed with any selection unless the root partition also holds
	unsplit directories (see _NESTED PARTITIONS_); then name it to include it.

*-r*, *--recursive*
	With *-p*, also re-index the partitions nested below the named ones.

*--split-depth* _N_
	Make every directory down to depth _N_ below _DIR_ its own partition. 0
	keeps only the *--split* paths. Default: the existing index's setting,
	or 1.

*--split* _PATHS_
	Further directories to make their own partitions, relative to _DIR_ and
	comma-separated. \* and ? match within one path component. See
	_NESTED PARTITIONS_.

*--split-file* _FILE_
	Read *--split* paths from _FILE_, one per line; blank lines and lines
	starting with # are ignored.

*--allow-errors*
	Continue past unreadable files or directories (permission or I/O
	errors) instead of failing the run. See _EXIT STATUS_.

*--include-snapshots*
	Also index snapshot directories. By default directories named .snapshots
	(GPFS) or .snapshot (NetApp, PowerScale, VAST), and any named with
	*--snapshot-dir*, are skipped wherever they occur: each snapshot is a
	read-only copy of the tree around it, so indexing it counts the same
	files again under other paths. A crawl root inside a snapshot is still
	indexed. A *-p* run must use the setting the index was built with;
	changing it takes a full run.

*--snapshot-dir* _NAME_
	Also skip directories named _NAME_ as snapshots, in addition to the
	defaults .snapshots and .snapshot. _NAME_ is one directory name, matched literally
	at any depth. Repeat the option for several names. Cannot be combined with
	*--include-snapshots*. The list is saved with the index, and a *-p* run
	must give the same names.

*--mirror-permissions*\[=_HOW_]
	Give each directory of the index the read and search access the source
	directory at the same path grants its owner, its group and others, so each
	can read only its own partitions. _HOW_ is *acl*, the default, which grants
	them by POSIX ACL entries, or *chown*, which gives the directory the
	source's group instead, for a filesystem without POSIX ACLs. See _SHARING AN
	INDEX_. Local _OUTDIR_ only. The setting is saved with the index, and every
	later run applies it.

*--admin-group* _GROUP_,...
	With *--mirror-permissions*, the groups given read and search access to
	every directory of the index, so their members can read all of it: a
	comma-separated list of names or numeric ids, or *none*. Without it a run
	keeps the groups saved with the index, and a new index grants no group.
	Every group named here, or saved with the index, must exist. The setting
	is saved with the index.

*-h*, *--help*
	Print help information.

*-V*, *--version*
	Print version information.

# NESTED PARTITIONS

Each split point, a directory relative to _DIR_, gets its own partition, stored
at _OUTDIR_/<path>/. A file belongs to the deepest split point containing it,
and a file no split point claims goes to *\_\_root\_\_*. By default every
top-level directory is a split point, which is the flat layout. When one
top-level directory is much larger than the others, splitting it lets
*xdu-view*(1), *xdu-diff*(1) and a *-p* re-index work on smaller units:

	xdu /data -o /index/data --split 'projects/big,projects/big/\*'

A wildcard never crosses a slash, so projects/big/\* names the children of
projects/big and nothing deeper; \*\* is rejected. A literal split path must be
a real directory: *xdu* never follows symlinks, and a path through one is
rejected with an error naming the link. Quote patterns so the shell does not
expand them. A split point below the top level named .xdu-dirs, or that name
with .partial appended, is refused, since its index directory would sit where
its parent partition's directory summary is written; split at the parent
instead.

The crawl root, split settings, size mode and skipped snapshot names are saved in
_OUTDIR_/\_xdu.json. Later runs reuse the split settings, *-p* runs included.
Changing them takes a full run, which removes the partitions that are no longer
split points. Split paths are supported only for a local _OUTDIR_.

A nested index records index format version 3 in its completion marker, so a
reader that globs only one directory level refuses it instead of missing the
nested partitions; a flat index records version 2.

# SHARING AN INDEX

An index built as root over many groups' directories can be read by each group
for its own directories alone. With *--mirror-permissions*, each directory of
_OUTDIR_ grants the owner, group and others of the source directory at the same
path whichever of read and search the source grants each of them. Write access
stays with the user running *xdu*: a group that could write its partition could
add rows naming any path, and the index is what *xdu-rm*(1) reads. The setuid,
setgid and sticky bits are not copied, and neither are the source's own ACLs,
so access a source directory grants only through an ACL is not granted in the
index.

With *acl*, the default, each directory keeps the owner and group of the user
running *xdu*, and the source's owner and group get POSIX ACL entries, which
only the directory's owner can change; *ls* then shows the ACL mask as the
group bits. Each admin group gets an entry on every directory, so its members
read the whole index. A filesystem without POSIX ACLs fails the run before any
partition is written.

With *chown*, each directory takes the group of its source directory instead.
A directory has one group, so the source's owner is not granted anything, and
an admin group reads a partition only where it is the source's group or the
source is open to others; *\_\_root\_\_* takes the first admin group *xdu*
may give. *xdu* counts the directories that fall short and warns.

Run as root, *xdu* owns every directory and file it writes as root and group
root, whatever group the parent of _OUTDIR_ passes on, so no user or group is
charged quota for the index; under *chown* the partition directories' groups
are the exception. Its umask does not apply: the modes are the ones above.
Run as another user, *xdu* keeps its own owner and group, and its umask
narrows every mode it sets, so under umask 077 the chunks are 0600 and a group
the directories grant reads nothing in them; under *chown* it can give a directory only a group
it belongs to, and a directory whose source group it cannot give keeps its own
group with no group access.

_OUTDIR_ is mode 0755, so every user can list the partitions, and
*\_\_root\_\_*, which holds the files lying directly in _DIR_, is open to the
owner and the admin groups alone. Each chunk, the completion marker and
\_xdu.json are mode 0644: the readers refuse an index whose marker they cannot
read, and a chunk's directory decides who reads it.

A new directory is created mode 0700 and given its access before any chunk is
written into it, and an existing one is set again on every run, so a change to
a source directory reaches the index at the next run. A *-p* run naming another
_HOW_ or other admin groups than the index's is refused, in any order the same
groups are the same setting; a full run may change them.

A reader leaves out the partitions it cannot open and says so on standard
error. A partition lists every file below its directory, including files in a
subdirectory its group cannot list in the source tree.

# S3 OUTPUT

With *-o* s3://_BUCKET_/_PREFIX_, *xdu* builds the index into the bucket under
that prefix, with the layout and completion marker a local run writes. Each
chunk is sent as one upload at its final key as soon as it is encoded, and
nothing of the index is assembled or staged on local disk. When a partition
finishes, every higher-numbered chunk listed under it is deleted, so a re-run
leaves no stale chunk; unlike the local prune, this one does not stop at a gap
in the numbering.

Before anything is written, *xdu* lists the prefix once. An unreachable
endpoint, rejected credentials or a missing bucket fail the run there, with any
existing index and its marker as they were; an absent or empty prefix starts a
new index. The marker is then deleted, which is the run's first write, so
credentials that may read but not write fail with the marker still in place.
It is written again only after every partition has finished, exactly as for a
local index.

A partition's name becomes part of its keys and of the readers' glob, so
*xdu* refuses, before the marker is touched, a top-level directory whose name
is not valid UTF-8, is a lone dot or two, or holds a character a glob would
expand (\*, ?, [, ], {, }) or the S3 client would percent-encode: anything
outside ASCII, a control character, or one AWS advises against in object keys,
such as ~, %, # or |. Rename the directory to index it.

The bucket must have a name S3 allows: 3 to 63 lowercase letters, digits, dots
and hyphens, beginning and ending with a letter or digit, with no two dots
together. A locator naming any other bucket is refused before a request is
sent, and so is one carrying credentials before the bucket; give those through
the variables below. No such refusal repeats the locator.

Credentials, region and endpoint come from the AWS variables and shared files
listed below, the same sources *xdu-find*(1) reads, so the same invocation
reaches AWS S3 or, with an endpoint set, an S3-compatible store. The proxy
variables (HTTP_PROXY, HTTPS_PROXY, NO_PROXY) are not used: requests go
straight to the endpoint. Building an index needs no DuckDB extension; querying
it does (see *xdu-find*(1)).

Every connection to an https endpoint, which is every AWS one, authenticates
the server's certificate against one CA file: the file *AWS_CA_BUNDLE* names,
else the first of /etc/ssl/certs/ca-certificates.crt,
/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem,
/etc/pki/tls/certs/ca-bundle.crt, /etc/ssl/ca-bundle.pem and /etc/ssl/cert.pem
that exists, the same file *xdu-find*(1) trusts. SSL_CERT_FILE, SSL_CERT_DIR
and the macOS keychain are not read, so an endpoint whose CA was added only to
the keychain needs that CA's file named; nothing turns verification off. A
certificate that does not chain to a CA in that file fails the run at the first
listing, with an error naming the certificate and any existing index as it was;
a missing or unreadable file, or one holding no CA certificate, fails it before
any request. A plain http:// endpoint does not use TLS, and none of this
applies to it.

A private CA's certificate for the endpoint must name the endpoint's host in
its subject alternative name (SAN), and the CA file must include the root
certificate its chain ends at: a file holding no self-signed root, such as an
intermediate CA alone, fails the run before any request. That root must be
self-signed with SHA-256 or stronger, since a file whose only roots are
SHA-1-signed fails the same way, and an intermediate must ship with its own
root: beside an unrelated root, xdu writes an index the readers refuse. Known
limitation: xdu checks the SAN alone, but *xdu-find*(1) and *xdu-view*(1) also
accept a certificate whose subject common name (CN) names the host when its SAN
does not, or when it has none. A follow-up will make the readers check the SAN
alone.

# ENVIRONMENT

*XDU_JOBS*
	Default number of parallel threads if *-j* is not specified.

*AWS_ACCESS_KEY_ID*, *AWS_SECRET_ACCESS_KEY*
	The key pair for an S3 output. Set together, they win over the shared
	files; one without the other is an error.

*AWS_SESSION_TOKEN*
	A session token sent with that key pair, when set.

*AWS_PROFILE*
	The profile read from the shared files; *default* when unset.

*AWS_SHARED_CREDENTIALS_FILE*
	The shared credentials file, in place of ~/.aws/credentials. The profile's
	key pair is taken from it first, then from the config file.

*AWS_CONFIG_FILE*
	The shared config file, in place of ~/.aws/config. It supplies the
	profile's *region*, and its endpoint: *endpoint_url* under *s3* in the
	profile's *services* section, else the profile's own *endpoint_url*.

*AWS_REGION*, *AWS_DEFAULT_REGION*
	The region, in that order, ahead of the profile's; us-east-1 when none is
	set. With no endpoint set below, the region also names the host,
	s3.REGION.amazonaws.com, so it must be a region name: lowercase letters,
	digits and hyphens.

*AWS_ENDPOINT_URL_S3*, *AWS_ENDPOINT_URL*
	An endpoint to use in place of AWS S3, as http:// or https:// with a host
	and an optional port, in that order ahead of the profile's. Requests to an
	endpoint set this way use path-style addressing.

*AWS_CA_BUNDLE*
	A PEM file of the CA certificates an https endpoint's certificate must
	chain to, in place of the platform's bundle. An empty value means unset.
	Not read for an http:// endpoint.

# EXAMPLES

Index an entire filesystem:

	xdu /data/scratch -o /index/scratch -j 8

Re-index specific partitions:

	xdu /data/scratch -o /index/scratch --partition alice,bob

Split one large directory into a partition per child, then re-index one of
them with everything below it:

	xdu /data/scratch -o /index/scratch --split 'projects/\*'

	xdu /data/scratch -o /index/scratch -p projects/big -r

Index with apparent sizes:

	xdu /data/scratch -o /index/scratch --apparent-size

Index with block size rounding for NFS:

	xdu /data/scratch -o /index/scratch --block-size 128K

Build the index into a bucket, with the key pair of a profile in the shared
files:

	AWS_PROFILE=research xdu /data/scratch -o s3://indexes/scratch

# OUTPUT FORMAT

The index is structured as _OUTDIR_/<partition>/<chunk>.parquet, where
partitions correspond to top-level subdirectories of _DIR_, or to deeper split
points (see _NESTED PARTITIONS_). Files lying directly in _DIR_ are indexed
under the reserved partition name *\_\_root\_\_*.
Three names in _OUTDIR_ are reserved: that partition, the completion marker
described below, and the \_xdu.json manifest. A real top-level subdirectory of
any of them would be written as that entry — clobbering the loose-file
partition's chunks, or occupying the marker path so no run can attest or clear
it again — so *xdu* rejects it with an error rather than corrupting the index;
rename the directory to index it.

Each Parquet file contains eight columns:

- *path* (UTF-8): Absolute file path
- *size* (INT64): File size in bytes
- *uid* (INT64): Owning user id
- *gid* (INT64): Owning group id
- *mode* (INT64): Permission bits (st_mode masked to 07777)
- *atime* (INT64): Last access time as Unix epoch seconds
- *mtime* (INT64): Last modification time as Unix epoch seconds
- *ctime* (INT64): Last inode-change time as Unix epoch seconds

In a local index, files are written atomically using a .partial suffix, then
renamed on completion. Stale chunks from previous runs are automatically
pruned. An S3 index is written differently; see _S3 OUTPUT_.

On success *xdu* writes a run-level completion marker, _OUTDIR_/.xdu-complete,
holding the version and this run's totals. The marker is removed once a run has
passed its pre-flight checks and is about to write, and written only once every
partition has been walked and finalized, so an index left behind by a failed or
interrupted run carries no marker, while a run rejected before it writes leaves
an existing marker intact. Readers glob _OUTDIR_/\*\*/\*.parquet, so the marker
is never mistaken for a chunk, and its name is reserved as above, so a
partition is never written over the marker.

Each partition also holds a directory summary, _OUTDIR_/<partition>/.xdu-dirs,
or the key of that name in an S3 index: one row for each directory holding the
partition's files, and for each directory above one up to _DIR_, with the
number of files and bytes at or below it, the newest and oldest of their
times, and the directory's own permission bits (dir_mode, -1 where none was
recorded). *xdu* stats each directory it walks for that mode, one stat beside
those of its files. A directory spanning several partitions, such as _DIR_ itself, has a row
in each, and a reader adds them up. The summary is Parquet but its name does
not end in .parquet, so no reader takes it for a chunk. It is written after the
partition's chunks, the same way, and removed with them; in S3 a *-p* run reads
the marker it replaces before removing it. The completion marker
records dir_summary=1 only when every partition's summary is current: after a
full run, or after a *-p* run over an index whose marker already said so for
the same _DIR_, which it records as summary_root. A run
by an *xdu* that keeps no summaries writes a marker without it, and the next
full run restores it. While it crawls a partition, *xdu* holds about 170 bytes
in memory for each directory of it, those holding no files included, until its
summary is written: about 3.4 GB for a partition of 20 million directories.

Paths are stored as UTF-8. A filename containing invalid UTF-8 is stored with
replacement characters, so that row no longer names a real file: it cannot be
removed with *xdu-rm*(1), copied with *xdu-cp*(1) or moved with *xdu-mv*(1),
and those tools count it as missing. *xdu* reports the first such path in each
partition and counts the remainder in its summary; storing the raw bytes would
require an index format change and is not done here.

# EXIT STATUS

*xdu* exits *0* on success. If the crawl cannot read a file or directory
(a permission or I/O error — for example an unreadable subtree that would
otherwise be silently omitted), it reports the offending path and error to
standard error, goes on to index everything else it can reach, and exits
*non-zero* at the end of the run, so a partial index is never presented as
complete. Files that vanish between being listed and being stat'd (an ENOENT
race on a live filesystem) are counted and skipped without failing the run.

A Parquet chunk that cannot be written or renamed stops the run instead. The
partition being written is abandoned — chunks not yet renamed keep
their .partial suffix, which readers ignore — and the other threads finish
the partition they are on but take on no new ones, so partitions still queued
go unindexed.

Either way, a failing run leaves no completion marker (see _OUTPUT FORMAT_).

Pass *--allow-errors* to downgrade the read errors to warnings: the crawl then
indexes every reachable file and exits *0*. Write failures are not downgraded.
The per-path diagnostics and the skipped/error counts in the summary are
printed either way, and all such diagnostics go to standard error so piped
output on standard output stays clean. Such a run still writes the completion
marker, recording the tolerated-error count in it, so *xdu-find*(1),
*xdu-view*(1), *xdu-rm*(1), *xdu-cp*(1) and *xdu-mv*(1) warn on standard error
that results may be incomplete. Tolerance can also cost data on a re-index: a partition whose
directory could not be read yields no files, and finalizing it prunes the
chunks that partition previously held, so rows indexed by an earlier run are
removed rather than kept.

# SEE ALSO

*xdu-find*(1), *xdu-view*(1), *xdu-rm*(1), *xdu-cp*(1), *xdu-mv*(1), *xdu-du*(1),
*xdu-diff*(1), *xdu-report*(1), *xdu-query*(1), *xdu-inspect*(1)
