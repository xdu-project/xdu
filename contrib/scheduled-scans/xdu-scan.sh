#!/bin/bash
# Index one fileset with xdu, as a cluster's config describes it. Run from root's
# scrontab, which make-scrontab.sh writes from the same config:
#
#   xdu-scan.sh CONF FILESET
#
# A snapshot fileset is indexed from its newest snapshot whose name matches the
# fileset's pattern, into $INDEX_ROOT/<fileset>-<snapshot>; a live one is indexed
# in place, into $INDEX_ROOT/<fileset>-<timestamp>. A snapshot whose index already
# carries a completion marker is not crawled again. On success <fileset>-latest
# is repointed at the new index, so readers can use a fixed path, and the
# fileset's indexes are pruned to the newest $KEEP complete ones (default 5;
# 0 keeps every one). Pruning also removes the fileset's incomplete indexes,
# left by runs that failed or were cancelled: scrontab never starts an entry
# while its previous run is going, so none of them is still being written.
# Running a fileset by hand while its scrontab entry runs is not supported.
set -euo pipefail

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
JOBS=${SLURM_CPUS_PER_TASK:-${CORES:?CORES is not set in $conf}}
MIRROR=${MIRROR:-acl}
KEEP=${KEEP:-5}
# Passed even when empty, as none, so the run grants what the config says whatever the binary's
# default: an xdu before 0.7.0 defaulted to support.
ADMIN_GROUP=${ADMIN_GROUP:-none}
[[ $KEEP =~ ^[0-9]+$ ]] || { echo "xdu-scan: KEEP must be a whole number, not '$KEEP'" >&2; exit 2; }

# Resolved once, so repointing a current link mid-run cannot swap the binary.
if [[ -x $XDU_BIN/xdu ]]; then
    XDU=$(readlink -f "$XDU_BIN/xdu")
elif [[ -x $XDU_BIN/bin/xdu ]]; then
    XDU=$(readlink -f "$XDU_BIN/bin/xdu")
else
    echo "xdu-scan: no xdu in $XDU_BIN or $XDU_BIN/bin" >&2
    exit 2
fi

kind=
for entry in "${FILESETS[@]}"; do
    read -r name k p pat <<<"$entry"
    if [[ $name == "$fileset" ]]; then
        kind=$k path=$p pattern=${pat:-*}
        break
    fi
done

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
'')
    echo "xdu-scan: no fileset '$fileset' in $conf" >&2
    exit 2
    ;;
*)
    echo "xdu-scan: fileset '$fileset' has kind '$kind'; expected snap or live" >&2
    exit 2
    ;;
esac

echo "xdu-scan: $src -> $outdir with $JOBS jobs ($XDU)"
"$XDU" "$src" -o "$outdir" -j "$JOBS" --mirror-permissions="$MIRROR" \
    --admin-group "$ADMIN_GROUP" --allow-errors --apparent-size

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
    if [[ $kind == snap ]]; then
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
