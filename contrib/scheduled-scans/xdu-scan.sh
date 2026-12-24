#!/bin/bash
# Index one fileset with xdu, as a cluster's config describes it. Run from root's
# scrontab, which make-scrontab.sh writes from the same config:
#
#   xdu-scan.sh CONF FILESET
#
# A snapshot fileset is indexed from its newest snapshot whose name matches the
# fileset's pattern, into $INDEX_ROOT/<fileset>-<snapshot>; a live one is indexed
# in place, into $INDEX_ROOT/<fileset>-<timestamp>. A vast one is built by
# xdu-vast from the newest VAST Catalog snapshot, into
# $INDEX_ROOT/<fileset>-<catalog snapshot>. A snapshot whose index already
# carries a completion marker is not built again. On success <fileset>-latest
# is repointed at the new index, so readers can use a fixed path, and the
# fileset's indexes are pruned to the newest $KEEP complete ones (default 5;
# 0 keeps every one). Pruning also removes the fileset's incomplete indexes,
# left by runs that failed or were cancelled: scrontab never starts an entry
# while its previous run is going, so none of them is still being written.
# Running a fileset by hand while its scrontab entry runs is not supported.
set -euo pipefail
# A run as a user other than root narrows every index mode by its umask, and under 077
# the chunks are 0600: the groups the mirrored directories grant could read none of them.
# Root ignores the umask, so this changes nothing for a root run.
umask 022

usage='usage: xdu-scan.sh CONF FILESET'
conf=${1:?$usage}
fileset=${2:?$usage}
# The config alone decides the admin groups: a value exported by the caller does not
# reach xdu when the config sets none.
unset ADMIN_GROUP
# shellcheck source=/dev/null
source "$conf"

: "${XDU_BIN:?XDU_BIN is not set in $conf}"
: "${INDEX_ROOT:?INDEX_ROOT is not set in $conf}"
MIRROR=${MIRROR:-acl}
KEEP=${KEEP:-5}
# Passed even when empty, as none, so the run grants what the config says whatever the binary's
# default: an xdu before 0.7.0 defaulted to support.
ADMIN_GROUP=${ADMIN_GROUP:-none}
[[ $KEEP =~ ^[0-9]+$ ]] || { echo "xdu-scan: KEEP must be a whole number, not '$KEEP'" >&2; exit 2; }

kind=
for entry in "${FILESETS[@]}"; do
    read -r name k p pat <<<"$entry"
    if [[ $name == "$fileset" ]]; then
        kind=$k path=$p pattern=${pat:-*}
        break
    fi
done

# A scrontab job is not given SLURM_CPUS_PER_TASK even under --cpus-per-task, so the config's
# count, the one make-scrontab.sh requested, is the fallback; a vast fileset has its own.
if [[ $kind == vast ]]; then
    JOBS=${SLURM_CPUS_PER_TASK:-${VAST_CORES:-16}}
else
    JOBS=${SLURM_CPUS_PER_TASK:-${CORES:?CORES is not set in $conf}}
fi

# Resolved once, so repointing a current link mid-run cannot swap the binary.
tool=xdu
[[ $kind == vast ]] && tool=xdu-vast
if [[ -x $XDU_BIN/$tool ]]; then
    XDU=$(readlink -f "$XDU_BIN/$tool")
elif [[ -x $XDU_BIN/bin/$tool ]]; then
    XDU=$(readlink -f "$XDU_BIN/bin/$tool")
elif [[ -n $kind ]]; then
    echo "xdu-scan: no $tool in $XDU_BIN or $XDU_BIN/bin" >&2
    exit 2
fi

case $kind in
snap)
    # A glob, not find: VAST gives each snapshot the inode of .snapshot itself,
    # and find reports that as a filesystem loop and exits non-zero. The pattern
    # is left unquoted so it globs. Newest by name, since the names within one
    # pattern carry a fixed-width timestamp; directory mtimes do not order them,
    # as a snapshot's root keeps the live root's mtime.
    shopt -s nullglob
    snaps=("$path"/$pattern/)
    shopt -u nullglob
    snap=$(printf '%s\n' "${snaps[@]%/}" | sed 's#.*/##' | sort -V | tail -n 1)
    if [[ -z $snap ]]; then
        echo "xdu-scan: no snapshot matching '$pattern' under $path" >&2
        exit 1
    fi
    src=$path/$snap
    outdir=$INDEX_ROOT/$fileset-$snap
    if [[ -e $outdir/.xdu-complete ]]; then
        echo "xdu-scan: $outdir is already complete; nothing to do"
        exit 0
    fi
    ;;
live)
    src=$path
    outdir=$INDEX_ROOT/$fileset-$(date +%Y%m%dT%H%M%S)
    ;;
vast)
    # The reader and the catalog's credentials come from the config, as
    # XDU_VAST_READER and the AWS_* variables it exports. The snapshot is named
    # here rather than by xdu-vast, so the index directory can carry its name.
    : "${XDU_VAST_READER:?XDU_VAST_READER is not set in $conf}"
    snap=$(sh -c "$XDU_VAST_READER snapshots \"\$1\"" sh "$path")
    if [[ -z $snap ]]; then
        echo "xdu-scan: the catalog names no snapshot of $path" >&2
        exit 1
    fi
    # The prune below matches this fileset's directories by it.
    pattern='bc_table_*'
    src=$path
    outdir=$INDEX_ROOT/$fileset-$snap
    if [[ -e $outdir/.xdu-complete ]]; then
        echo "xdu-scan: $outdir is already complete; nothing to do"
        exit 0
    fi
    ;;
'')
    echo "xdu-scan: no fileset '$fileset' in $conf" >&2
    exit 2
    ;;
*)
    echo "xdu-scan: fileset '$fileset' has kind '$kind'; expected snap, live or vast" >&2
    exit 2
    ;;
esac

echo "xdu-scan: $src -> $outdir with $JOBS jobs ($XDU)"
if [[ $kind == vast ]]; then
    # Half the CPUs as drivers: the reader's scan takes the rest, and on the whole of
    # a 780M-entry fileset 16 drivers took the writing phase to 61 GiB of 64. The
    # list of paths the catalog returned twice goes beside the logs, mode 0600, since
    # it names files in every project.
    mkdir -p "$INDEX_ROOT/logs"
    "$XDU" "$src" -o "$outdir" -j "$(( JOBS > 1 ? JOBS / 2 : 1 ))" --snapshot "$snap" \
        --mirror-permissions="$MIRROR" --admin-group "$ADMIN_GROUP" \
        --duplicates "$INDEX_ROOT/logs/$fileset-$snap.duplicates.csv"
else
    "$XDU" "$src" -o "$outdir" -j "$JOBS" --mirror-permissions="$MIRROR" \
        --admin-group "$ADMIN_GROUP" --allow-errors --apparent-size
fi

# ln -sfn onto an existing link is not atomic; a rename over it is.
ln -sfn "$(basename "$outdir")" "$INDEX_ROOT/.$fileset-latest.tmp"
mv -T "$INDEX_ROOT/.$fileset-latest.tmp" "$INDEX_ROOT/$fileset-latest"
echo "xdu-scan: done; $INDEX_ROOT/$fileset-latest -> $(basename "$outdir")"

# Prune. A candidate is a real directory named <fileset>-<suffix>, where the suffix
# is one this fileset writes: a snapshot name matching its pattern, or a
# timestamp. That keeps one fileset's prune off another whose name starts with
# this one's, and off anything else in INDEX_ROOT. Complete indexes are ranked
# by when their marker was written; the one -latest names is never removed.
(( KEEP > 0 )) || exit 0
latest=$(readlink "$INDEX_ROOT/$fileset-latest")
complete=() incomplete=()
for dir in "$INDEX_ROOT/$fileset"-*; do
    [[ -d $dir && ! -L $dir ]] || continue
    suffix=${dir#"$INDEX_ROOT/$fileset"-}
    if [[ $kind == snap || $kind == vast ]]; then
        # shellcheck disable=SC2053
        [[ $suffix == $pattern ]] || continue
    else
        [[ $suffix =~ ^[0-9]{8}T[0-9]{6}$ ]] || continue
    fi
    if [[ -e $dir/.xdu-complete ]]; then
        complete+=("$(stat -c %Y "$dir/.xdu-complete") $dir")
    else
        incomplete+=("$dir")
    fi
done
old=()
if (( ${#complete[@]} > KEEP )); then
    mapfile -t old < <(printf '%s\n' "${complete[@]}" | sort -rn | tail -n +$((KEEP + 1)) | cut -d' ' -f2-)
fi
for dir in "${old[@]}" "${incomplete[@]}"; do
    [[ $(basename "$dir") == "$latest" ]] && continue
    echo "xdu-scan: removing $dir"
    rm -rf -- "$dir"
done
