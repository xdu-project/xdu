xdu-du(1)

# NAME

xdu-du - summarize disk usage from a file metadata index

# SYNOPSIS

*xdu-du* *-i* _DIR_ \[*-s*] \[*-h*] \[*-c*] \[*-u* _NAME_] \[_PATH_...]

# DESCRIPTION

*xdu-du* answers the question *du*(1) answers, from a Parquet index built by
*xdu*(1) instead of the filesystem. With no _PATH_ it prints one line per
top-level directory of the indexed tree, nested partitions included in their
top-level directory, plus *\_\_root\_\_* for the files lying directly in it.
With _PATH_ arguments it prints the total of the files at or below each one.

Sizes are those the index recorded: disk usage, or apparent sizes when the
index was built with *--apparent-size*.

Totals come from the directory summaries *xdu*(1) writes beside each
partition's chunks, one row per directory, when the index's completion marker
says every partition's summary is current and every partition in scope has
one; a directory total is then a lookup rather than a scan of every file below
it. Otherwise, and for a _PATH_ no summary names, such as a file or a directory
above the crawl root, *xdu-du* reads the file rows; the two give the same
answer. An index in S3 finds its summaries with one listing and its crawl root
from them.

A partition directory the reader cannot open, such as one restricted to
another group, is left out of every answer, and a note on standard error counts
the directories left out. A *-u* naming one is an error.

# OPTIONS

*-i*, *--index* _DIR_
	Path to the Parquet index directory, or s3://_BUCKET_/_PREFIX_ for an index
	built into an S3 bucket, read as *xdu-find*(1) reads one. Required. See
	also *XDU_INDEX* in _ENVIRONMENT_.

*-s*, *--summarize*
	With no _PATH_, print one grand total instead of a line per top-level
	directory.

*-h*, *--human-readable*
	Print sizes with binary suffixes, such as 1.50 GiB.

*-c*, *--total*
	Print a grand total after the other lines.

*-u*, *--partition* _NAME_
	Restrict to one partition: a top-level subdirectory name, or the path of a
	nested partition such as projects/big. The partitions nested below it are
	included.

_PATH_
	An absolute path prefix as stored in the index, such as
	/data/scratch/alice. For an index built from a snapshot, such as
	/data/.snapshots/@GMT-1, a live path below the snapshot directory's parent
	is read as its copy in the snapshot, with a note on standard error: there
	/data/scratch/alice is read as /data/.snapshots/@GMT-1/scratch/alice. A
	path outside the crawl root, and outside the live tree a snapshot root
	stands for, earns a warning, since no file of the index can lie under it.
	The crawl root is recorded with symlinks resolved, so a path outside it as
	given is tried again with symlinks resolved in the part that exists, as
	/var is read as /private/var on macOS. All of this needs the index's
	\_xdu.json, so an S3 index's paths are read as given.

*--help*
	Print help information. *-h* means *--human-readable*, as in *du*(1).

*-V*, *--version*
	Print version information.

# ENVIRONMENT

*XDU_INDEX*
	Default index if *-i* is not specified.

*XDU_MEMORY_LIMIT*
	The memory DuckDB may hold before it spills to disk, as a size such as
	16G. Unset, it is 80% of the smaller of physical memory and the lowest
	memory limit on the process's cgroup or its ancestors, such as a Slurm
	job's.

*XDU_TEMP_DIR*
	The directory DuckDB spills into past that limit, in place of *TMPDIR*,
	else /tmp. Each process spills into its own xdu-PID.tmp below it, made at
	the first spill and removed when the query ends.

*XDU_THREADS*
	The number of DuckDB worker threads. Unset, one for each CPU the process
	may run on.

# EXAMPLES

Usage of every top-level directory, with a total:

	xdu-du -i /index/scratch -h -c

Usage of two directories:

	xdu-du -i /index/scratch -h /data/scratch/alice /data/scratch/bob

The same directory in an index of a snapshot of /data, by its live path:

	xdu-du -i /index/data-snap -h /data/scratch/alice

# SEE ALSO

*xdu*(1), *xdu-find*(1), *xdu-view*(1), *xdu-diff*(1)
