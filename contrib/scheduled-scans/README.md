# Scheduled scans

Two scripts that rebuild a cluster's xdu indexes on a schedule from Slurm's `scrontab`, one job per
fileset. They are operator tooling, not part of the release tarball.

- `xdu-scan.sh CONF FILESET` indexes one fileset. A snapshot fileset is crawled from its newest
  snapshot into `INDEX_ROOT/<fileset>-<snapshot>`, and a snapshot whose index already carries
  `.xdu-complete` is skipped, so a nightly job costs nothing on a day with no new snapshot. A live
  fileset is crawled in place into `INDEX_ROOT/<fileset>-<timestamp>`. On success the script
  repoints `INDEX_ROOT/<fileset>-latest` at the new index by a rename, so readers can keep a fixed
  `-i` path and never see a half-written index. A vast fileset is built by `xdu-vast` from the
  newest VAST Catalog snapshot into `INDEX_ROOT/<fileset>-<catalog snapshot>`, and is skipped,
  completed and pruned as a snapshot fileset is.
- `make-scrontab.sh CONF` prints the scrontab for every fileset in `CONF`. Slurm reads only the
  scrontab, so the partition, account, core count, time limit and schedule live in the config and
  reach Slurm through this script; regenerate and reinstall after changing them.

Copy `example.conf` per cluster and keep the copies out of version control: they name a site's
storage layout and a root cron job.

## Setup

```sh
./make-scrontab.sh mycluster.conf > mycluster.scrontab
cp xdu-scan.sh mycluster.conf "$SCRIPT_DIR"/
mkdir -p "$INDEX_ROOT"/logs
# One trial run as root before scheduling:
sbatch -p "$PARTITION" ${ACCOUNT:+-A "$ACCOUNT"} -N 1 -n 1 -c "$CORES" \
    -o "$INDEX_ROOT"/logs/%x-%j.out \
    "$SCRIPT_DIR"/xdu-scan.sh "$SCRIPT_DIR"/mycluster.conf home
scrontab -l                      # as root; installing a file replaces root's whole scrontab
scrontab mycluster.scrontab
```

## Choices the scripts make

The newest snapshot is chosen by name, not by directory mtime: a snapshot's root directory keeps the
live root's mtime, so many snapshots share one. That is why each snapshot fileset takes a pattern.
VAST, for one, keeps hourly and daily snapshots in one `.snapshot` directory under different
prefixes, and across prefixes the names do not sort by date.

Snapshots are listed with a shell glob rather than `find`. VAST reports each snapshot with the
inode of `.snapshot` itself, and `find` treats that as a filesystem loop and exits non-zero.

Every run passes `--mirror-permissions`, `--allow-errors` and `--apparent-size`. Without
`--allow-errors`, one unreadable file on a live tree fails the whole night's run; with it, the
marker records the error count, and `xdu-inspect` reports it. Sizes are apparent because inside a
GPFS snapshot a file's block count is not its usage: a 14 MB file reports 512 bytes, so the default
disk-usage sizes of a snapshot index are meaningless.

`ADMIN_GROUP` names the groups given read and search on every index directory, comma-separated,
and is passed as `--admin-group`; unset or empty passes `none`, so no group is granted whatever
the binary's own default. A list needs an xdu that takes one; 0.7.0-beta.1 takes a single group
and fails a run naming several before writing any index content; the empty directory that run
leaves is pruned by the next successful one.

After a successful run, the fileset keeps its newest `KEEP` complete indexes (default 5; 0 keeps
every one), ranked by when each marker was written, and loses the rest along with any index with no
marker, left by a run that failed or was cancelled. The index `-latest` names is never removed, and
a failed run removes nothing. Only directories named as this fileset writes them are candidates, so
one fileset's prune cannot reach another whose name begins with its own. scrontab never starts an
entry while its previous run is going, so no incomplete index is still being written; running a
fileset by hand while its entry runs is not supported.

## Catalog builds

A vast fileset does not stat its files, so it needs no root: any user holding the catalog's
credentials can run it, from that user's own scrontab, with a config holding vast filesets alone.
The config exports `XDU_VAST_READER` and the `AWS_*` variables (see `example.conf`), and
`contrib/vast/README.md` describes installing the reader. `make-scrontab.sh` gives each such job
`VAST_CORES` CPUs (default 16) and `VAST_MEM`, and `xdu-scan.sh` runs half the CPUs as drivers.
The list of paths the catalog returned more than once goes to
`INDEX_ROOT/logs/<fileset>-<snapshot>.duplicates.csv`, mode 0600, and is not pruned.

`xdu-scan.sh` sets umask 022. Root ignores the umask, but any other user's run narrows every
index mode by it, and under 077 the chunks were 0600: the groups the mirrored directories grant
could enter each partition and read nothing in it.

## Running as root

When the scripts or `XDU_BIN` sit on an NFS mount that maps root to an unprivileged user, root can
read them only if they are world-readable, and cannot write there: copy files into place as their
owner. The same mapping on a scanned filesystem would hide most of it from the crawl.
