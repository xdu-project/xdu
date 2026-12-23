xdu-vast(1)

# NAME

xdu-vast - build an xdu index of a VAST directory from a VAST Catalog snapshot

# SYNOPSIS

*xdu-vast* _DIR_ *-o* _OUTDIR_ \[*-j* _N_] \[*-B* _N_] \[*--snapshot* _NAME_]
\[*--reader* _READER_] \[*--endpoint* _URL_] \[*--no-ssl-verify*]
\[*--include-snapshots* | *--snapshot-dir* _NAME_] \[*--duplicates* _FILE_]
\[*--mirror-permissions*\[=_HOW_]] \[*--admin-group* _GROUP_,...]

# DESCRIPTION

*xdu-vast* writes the index *xdu*(1) writes for _DIR_, with one partition per
top-level directory, but takes each file's metadata from a snapshot of the VAST
Catalog instead of walking the tree. The other tools read the result as they
read an index from *xdu*.

This tool is experimental. It writes a flat, local index with apparent sizes,
since the catalog records no block count; it is equivalent to
*xdu --apparent-size*. It refuses an existing index with nested partitions.

The catalog lists every entry, whatever the user running *xdu-vast* may read,
so the index can name files in directories that user cannot open. Use
*--mirror-permissions* to give each partition the access of its source
directory, as a root-run *xdu* index is shared; without it, keep the index
from other users by hand.

Modes carry the permission bits only. The catalog does not record the setuid,
setgid and sticky bits, so a file or directory with any of them is indexed
without it: a setgid project directory of mode 2770 reads as 770, in its rows,
in the *dir_mode* of its summary, and to a *--mode* query. Nor does it match
*lstat*(2) for an entry with a POSIX ACL: *lstat* reports the ACL's mask as the
group bits, and the catalog holds neither the mask nor the group entry, so a
file *lstat* shows as 670 can read as 660. Every other column matches what
*xdu --apparent-size* records for the same tree.

The index describes the tree as it was at the snapshot, not as it is when the
command runs. VAST makes a snapshot every 90 minutes on Roberts and keeps about
three days of them. The completion marker names the snapshot in its
*snapshot* key and carries *source=vast-catalog*.

The catalog can hold a stale row beside the current one under the same path,
for the same file or for one a rename replaced. A directory holds one entry of
a name, so the row with the newest ctime is indexed and the others are left
out, counted in each partition's log line and in the marker's
*catalog_stale_rows* key. Two different files tied on the newest ctime fail the
run.

The catalog is read by _READER_, a command that runs
contrib/vast/xdu_vast_reader.py from the xdu source tree. *xdu-vast* runs it
through *sh*(1) with its arguments appended, once to name the snapshot and once
to read _DIR_. A catalog query costs about a full scan of the catalog however few
rows it returns, so the reader reads all of _DIR_ in one query and splits the
rows by partition itself. The reader finds the S3 key pair as the
AWS CLI does, from *AWS_SHARED_CREDENTIALS_FILE*, *AWS_PROFILE*, or
*AWS_ACCESS_KEY_ID* and *AWS_SECRET_ACCESS_KEY*, and the endpoint from the NFS
mount of _DIR_.

The rows are written to scratch files, and each partition's are sorted by
DuckDB before they are indexed, so a run needs scratch space for every entry
under _DIR_, about 100 bytes each, under *XDU_TEMP_DIR*, else *TMPDIR*, else
/tmp. Each partition's files are removed once it is indexed.

# OPTIONS

*-o*, *--outdir* _DIR_
	The index directory. Created if missing.

*-j*, *--jobs* _N_
	Partitions read and written at once. Default 4, or *XDU_JOBS*.

*-B*, *--buffsize* _N_
	Records per output chunk. Default 100000.

*--snapshot* _NAME_
	The catalog snapshot to read, a name starting with bc_table. Default: the
	newest.

*--reader* _READER_
	The reader command. Default *XDU_VAST_READER*, else xdu-vast-reader.

*--endpoint* _URL_
	The VAST DB endpoint. Default *AWS_S3_ENDPOINT_URL*, else the NFS server
	of _DIR_.

*--no-ssl-verify*
	Accept any TLS certificate from the endpoint.

*--include-snapshots*, *--snapshot-dir* _NAME_
	As for *xdu*(1).

*--duplicates* _FILE_
	Write every catalog row of each path the catalog returned more than once
	to _FILE_ as CSV, with a header: path, kind, status, size, uid, gid, mode
	in octal, atime_ns, mtime_ns, ctime_ns, handle_id and clone_id. The status
	is kept for the row indexed, stale for a row left out, and tie for the
	rows of two files tied on the newest ctime, which fail the run. The file is
	written whether or not the run succeeds, mode 0600 whatever the umask,
	since it names files in every project, and replaces any file of that
	name.

*--mirror-permissions*\[=_HOW_], *--admin-group* _GROUP_,...
	As for *xdu*(1). Each partition directory takes the access of the live
	source directory when it is written, not the snapshot's, as it does for
	*xdu*. The setting is saved with the index, and every later run applies
	it. Run as a user other than root, the umask narrows every mode
	*xdu-vast* sets, chunks included: under umask 077 the chunks are 0600,
	and the groups the directories grant can enter a partition but read
	nothing in it. Run with umask 022.

# EXAMPLES

```
export AWS_SHARED_CREDENTIALS_FILE=$HOME/vast-credentials
R=contrib/vast
export XDU_VAST_READER="uv run --project $R python $R/xdu_vast_reader.py"
xdu-vast /nfs/roberts/project/lab -o /index/lab -j 8
```

# EXIT STATUS

0 when the index is complete and its marker is written; 1 otherwise, with the
marker left absent.

# SEE ALSO

*xdu*(1), *xdu-find*(1), *xdu-inspect*(1)
