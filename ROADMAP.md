# XDU Roadmap

xdu is a high-performance filesystem indexer and query suite for HPC and enterprise storage, where
`du` and `find` collapse under billion-file trees. It builds a persistent Parquet index once,
partitioned by top-level subdirectory, then answers size/age/pattern questions instantly via
DuckDB — on the command line (`xdu-find`), in an interactive TUI (`xdu-view`), or through guarded
bulk deletion (`xdu-rm`). This document records the larger-scale features still intended: reaching
beyond the local disk to object storage and change-stream ingestion, beyond `path/size/atime` to
richer metadata (delivered on `main`), and beyond the terminal to the browser.

This is a **forward-looking roadmap, not an implementation plan.** Each entry states a user problem
and the intention behind solving it — a seed for `/xdu-feature` to shape into a `GOAL.md`, leaving
the *how* to `/xdu-plan`. As-built architecture and the load-bearing invariants live in
[`AGENTS.md`](AGENTS.md); this file is only about what comes next. Horizons below (near / mid / long
term) are **indicative** — the hard constraints are the stated dependencies.

## Delivered to date

The foundation is in place and in daily use: a shared-rayon-pool concurrent crawler that walks a
tree into a Parquet index partitioned by top-level subdirectory (path, size, uid, gid, mode, atime,
mtime, ctime), and the three tools that read it — `xdu-find` for scripted DuckDB queries, `xdu-rm`
for guarded bulk deletion, and `xdu-view` for interactive exploration with both a list view and a
Miller-columns tree view (file-type detection and a scrollable text preview pane). Packaging is
established too: the release tarball, `install.sh`, the scdoc man pages, and generated shell
completions (so GitHub issue #4 is effectively resolved). The tarball also carries the DuckDB
extensions xdu cannot link statically, pinned to its engine version under `lib/xdu/extensions/`, so
nothing downloads at runtime (record in `spec/duckdb-extension-distribution/`). An index can live in
S3 as well: `xdu -o s3://bucket/prefix` builds straight into a bucket, and `xdu-find` and `xdu-view`
query it in place over ranged reads, with no local copy (record in `spec/s3-index-target/`).
`xdu-cp` and `xdu-mv` copy or move exactly the set an index query selects, under `xdu-rm`'s
dry-run, confirmation and `--safe` model, through one select-act engine in `lib` (record in
`spec/bulk-copy-move-xdu-cp-mv/`). Everything below builds on that baseline.

---

## S3 as a crawl source

Organizations increasingly park huge datasets in object storage — data lakes, cold archives, tiered
backups — and get none of the size/age/pattern auditing there that xdu gives a POSIX tree. Treating
an S3 bucket as a *source* of file metadata, alongside the local filesystem, brings that same
accounting to object storage. Architecturally this is a larger move than the write path: it means
abstracting the crawler behind a trait so a local jwalk backend and an S3-listing backend are
interchangeable behind one CLI, and expressing per-source capability differences (object storage has
no atime — the Unix-only/no-atime assumption no longer holds for every backend).

*Horizon: long-term · Depends on: crawler-source abstraction; expect dedicated research + sub-phases · Refs: —*
**Seed:** [`issues/s3-crawl-source.md`](issues/s3-crawl-source.md)

## `xdu-rm`, `xdu-cp` and `xdu-mv` against an index in S3

The S3 pilot builds an index into a bucket and lets `xdu-find` and `xdu-view` query it in place, but
`xdu-rm` refuses an `s3://` locator before it reads anything, and `xdu-cp` and `xdu-mv` refuse it
the same way so that the select-act engine has one S3 posture. An operator who keeps one central
index still needs a local copy of it to run a guarded bulk delete, copy or move. The file operations
stay local; what is missing is reading the index in place under every one of the destructive gates
unchanged, which is high-blast work on the tools that delete and move files.

*Horizon: mid-term · Depends on: S3 as an index target — met, on `main` since #33 · Refs: `spec/s3-index-target/` (GOAL non-goals, R8); `spec/bulk-copy-move-xdu-cp-mv/` (GOAL non-goals)*
**Seed:** [`issues/s3-index-rm.md`](issues/s3-index-rm.md)

## S3 credentials beyond environment variables and the shared files

xdu's one credential resolver reads the `AWS_*` variables and the shared credentials and config files,
and nothing else. Instance metadata, SSO caches, web identity, `credential_process` and assumed roles
are missing, so an operator whose credentials come from one of those must export static keys first.
Any widening has to stay in the one resolver, so the writer and the readers keep resolving the same
identity, and has to settle whether DuckDB's `credential_chain` (the separate `aws` extension) earns a
place in the pinned set.

*Horizon: mid-term · Depends on: S3 as an index target — met, on `main` since #33 · Refs: `spec/s3-index-target/` (GOAL non-goals)*
**Seed:** [`issues/s3-credential-chain.md`](issues/s3-credential-chain.md)

## S3 traffic through an HTTP proxy

Neither direction of the S3 support uses a proxy: the bundled DuckDB ignores `HTTP(S)_PROXY`, and the
writer's client is built with the proxy turned off so that writer and readers cannot take different
routes. A site that reaches its object store only through a proxy cannot use an S3 index. The fix is
one proxy configuration that reaches both directions.

*Horizon: near-term · Depends on: S3 as an index target — met, on `main` since #33 · Refs: `spec/s3-index-target/` (PLAN deviation 6)*
**Seed:** [`issues/s3-proxy-support.md`](issues/s3-proxy-support.md)

## Index non-ASCII top-level directories into S3

`xdu -o s3://…` refuses a top-level directory with a non-ASCII name, because the writer's client
percent-encodes such a name in the key and the readers' glob would no longer match it. A local build
of the same tree works. Building keys raw would admit these names, but only after a reader-parity
wire test shows how `httpfs` lists and reports such keys.

*Horizon: near-term · Depends on: S3 as an index target — met, on `main` since #33 · Refs: `spec/s3-index-target/` (TECH P3, foreman ruling at P3 run B)*
**Seed:** [`issues/s3-non-ascii-partition-names.md`](issues/s3-non-ascii-partition-names.md)

## Reach S3 buckets whose names carry capitals or `_`

Every tool refuses an `s3://` bucket whose name holds an uppercase letter or `_`, since S3's current
naming rules are the allow-list that keeps a locator out of the URL authority. Some S3-compatible
stores still create such buckets, and AWS still serves legacy ones. Path-style requests, where the
bucket is a path segment and never part of the host, could reach them, with a wider allow-list that
still cannot reach the authority in either direction.

*Horizon: near-term · Depends on: S3 as an index target — met, on `main` since #33 · Refs: `spec/s3-index-target/` (TECH review cycle 2 triage, foreman ruling at run B)*
**Seed:** [`issues/s3-legacy-bucket-names.md`](issues/s3-legacy-bucket-names.md)

## One TLS check for both S3 directions

`xdu-find` and `xdu-view` accept an `https` S3 endpoint whose certificate names the host only in its
subject CN, which `xdu` refuses: the readers' TLS client is the pinned `httpfs`'s httplib, which
falls back on the CN when the SAN does not name the host. Two CA-bundle limits ride with it: a file
whose only roots are SHA-1-signed is refused, and an intermediate without its own root lets `xdu`
write an index the readers refuse. The pilot lands with all three recorded in its TLS rule, and the
fix is committed: make every direction verify alike, through an in-process relay that uses the
writer's TLS client or an upstream change, and delete the exception and both limits.

*Horizon: near-term · Depends on: S3 as an index target — met, on `main` since #33 · Refs: `spec/s3-index-target/` (GOAL R11 and its 2026-11-06 clarifications, REVIEW cycle 4 finding 1, cycle 5 findings 1–2)*
**Seed:** [`issues/s3-reader-tls-hostname.md`](issues/s3-reader-tls-hostname.md)

## Reach an AWS bucket whose name holds a dot

The bucket rule admits dots, but against AWS every tool addresses the bucket virtual-hosted over
`https`, where AWS's one-label wildcard certificate cannot cover a dotted name. All three tools
refuse it as an untrusted certificate, which sends the operator after the wrong cause. Path-style
addressing in both directions, or a refusal that names the dot, would fix it.

*Horizon: near-term · Depends on: S3 as an index target — met, on `main` since #33 · Refs: `spec/s3-index-target/` (REVIEW cycle 4 finding 3)*
**Seed:** [`issues/s3-dotted-bucket-names.md`](issues/s3-dotted-bucket-names.md)

## Bind the index path and partition names in local-index reader SQL

For an S3 index, nothing a locator, a partition name or a directory prefix carries reaches SQL as
text. For a local index all three still do (invariant §5's known exception), so a `'` in an index
path, a partition name or a directory name fails the query with a parser error, and `xdu-view`
cannot list such a directory locally although it can over S3. In `xdu-rm` the text after such a
quote would be SQL. Binding them retires the exception, at the cost of rewriting every local reader
statement, `xdu-rm`'s included.

*Horizon: near-term · Depends on: — · Refs: `spec/s3-index-target/` (GOAL non-goals, the R6 clarification)*
**Seed:** [`issues/local-reader-bound-parameters.md`](issues/local-reader-bound-parameters.md)

## Index layout, declared by the operator

Four entries in sequence, and the sequence is the point: each one makes the next measurable. The
theme is that an index today is laid out exactly one way, decided by the code rather than by the
administrator who knows what their site asks, and recorded nowhere. The end state keeps the simple
case the default and fastest, lets an operator declare something better when they have reason to,
writes that choice into the index so every tool reads it correctly, and — because a layout you can
change afterwards is a decision that can be revised — makes it reversible without re-crawling.

### Chunk clustering and row-group sizing

Every chunk xdu writes is a single Parquet row group, so statistics eliminate whole files and
nothing inside one; records arrive in walk order, which correlates with nothing the tool is usually
asked about. The question this product exists to answer — what has not been touched in two years —
therefore reads every byte of every chunk. Measured on the oldest 5% of an index: sorting the chunk
and sizing its row groups moves 0.65 MiB where today's write moves 5.58, and 1.04 MiB against 10.07
for the accompanying `sum(size)`. Neither half works alone — sorting without row groups buys 1.2x,
and row groups without sorting are slower than today. First because it changes no format, no layout
and no concurrency, and because partition granularity trades directly against row-group granularity:
sequenced later, it would be measured against a baseline leaving 8x unclaimed.

*Horizon: near-term · Depends on: — · Refs: measured during the DuckDB-native S3 read spike, 2026-09-15*
**Seed:** [`issues/chunk-clustering-and-row-groups.md`](issues/chunk-clustering-and-row-groups.md)

### A self-describing index marker

The marker says what version an index is and nothing about how it is shaped, so the layout is
knowledge held in the readers rather than a fact recorded by the writer, and an index shaped
differently fails on a glob that matched nothing — loud, but naming the symptom. The version gate
compounds it: refusing anything that is not exactly the current version is right for a reader
meeting a newer index and wrong for one meeting an older one, which makes every future layout a flag
day in both directions. Neither is a defect while there is one layout; both become defects at two.
The work is a marker vocabulary with two classes in it — keys a reader must understand or refuse,
and keys it may ignore — so that the first cosmetic addition does not hard-fail a reader in the
field.

*Horizon: near-term · Depends on: — · Refs: prerequisite for the two entries below*
**Seed:** [`issues/self-describing-index-marker.md`](issues/self-describing-index-marker.md)

### Opt-in deeper partitioning, declared at crawl time

One partition level, fixed at the top-level subdirectory, is also the unit of scoped re-indexing —
so on a `/scratch/<user>/<project>` tree it is coarser than the operator wants for both jobs.
This is an opt-in second level, not a migration: measured, today's glob scoping beats a partition
predicate for the single-partition case (1 GET against 2), because narrowing the glob narrows the
listing while a predicate only filters the file list after it. What the opt-in buys is predicates
the glob cannot express — 25 files read instead of 120 for an age band, 4 instead of 120 for a
three-partition `IN`. The crawler takes only keys derivable from the path, known before any
`stat`; keys needing file metadata would break single-writer-per-partition, and belong to the entry
below.

*Horizon: mid-term · Depends on: the self-describing marker; sequenced after clustering, whose granularity it trades against · Refs: —*
**Seed:** [`issues/opt-in-deeper-partitioning.md`](issues/opt-in-deeper-partitioning.md)

### `xdu-repack`: rewrite an index into a different layout

Layout is fixed at crawl time and the only way to change it is to crawl again — hours of
metadata-server load on exactly the filesystems where that is the scarce resource. The same gap
makes every index-format change a flag day, since no existing index can be carried forward.
Rewriting needs none of it: the index already holds every value a new layout could sort or partition
on, so a repack reads Parquet and writes Parquet and never touches the filesystem it describes. It
also absorbs the half of partitioning the crawler cannot afford, because metadata-derived keys cost
a batch job over complete data nothing. Measured: a partitioned rewrite is one statement, and the
work is the safety around it — a schema that survives, provenance that is not laundered, and a
failure that leaves no readable-but-wrong index.

*Horizon: mid-term · Depends on: the self-describing marker; S3 as an index target, for the remote side (met, on `main` since #33) · Refs: —*
**Seed:** [`issues/xdu-repack.md`](issues/xdu-repack.md)

## Directory summary: per-directory rollups written with the index

The index holds file rows only, so every directory total is a scan of the files below it: the
unfiltered views an operator opens first, the top of a large tree, read the most rows, and
`xdu-du` on one directory of the 948M-file project index reads every partition unless scoped with
`-u`. The intent is a small per-partition table, one row per directory with direct and recursive
counts, bytes and age bounds, written beside the chunks and rewritten with them, that unfiltered
questions read instead; filtered ones scan as today, and an index without summaries answers as it
does now. Stored under a name the readers' `**/*.parquet` glob cannot reach, so the chunk schema
and format version stay unchanged, and inside each partition directory, so mirrored access covers
it.

*Horizon: mid-term · Depends on: — · Refs: raised 2026-12-01*
**Seed:** [`issues/directory-summary.md`](issues/directory-summary.md)

## Directory summaries for the remaining readers

The directory summaries now answer `xdu-du` and unfiltered `xdu-view` listings without scanning
file rows. `xdu-report cold`, `xdu-diff`'s per-directory deltas, `xdu-view --compare`,
`xdu-inspect`'s byte totals and `xdu-query --group-by dir(N)` still scan every file below a
directory for questions the summaries already answer, and over S3 `xdu-view` still scans a
partition to find where it opens. The intent is to route each through the summaries on the same
fallback rules, printing what the scan prints.

*Horizon: near-term · Depends on: the directory summary (on this branch) · Refs: —*
**Seed:** [`issues/directory-summary-readers.md`](issues/directory-summary-readers.md)

## Bound the crawler's summary memory on huge partitions

The crawler holds about 160 bytes per directory of the partition it is writing until that
partition's summary is sorted and written: 453 MB measured for a 2.8M-directory partition, about
3.2 GB for the 20M directories the largest partition seen implies. The intent is a fixed ceiling,
through sorted runs spilled and merged, with the S3 writer's no-local-staging rule kept or its
exception stated, and a bench shape with millions of directories to measure it.

*Horizon: mid-term · Depends on: the directory summary · Refs: spec/directory-summary P1 and P6*
**Seed:** [`issues/directory-summary-memory.md`](issues/directory-summary-memory.md)

## A nested split point named like a chunk collides with its parent partition

A nested partition's index directory sits inside its parent's, beside the parent's chunks, so a
source directory named `000000.parquet` made a split point would occupy a chunk's path. Only
names at the index root are reserved today; the summary's own names are now refused below it, and
chunk names should be too.

*Horizon: near-term · Depends on: — · Refs: found while adding the summary's name guard*
**Seed:** [`issues/nested-split-point-name-collision.md`](issues/nested-split-point-name-collision.md)

## `xdu-du PATH` from summaries drops a file sharing a lossy path with a directory

A non-UTF-8 file name and a non-UTF-8 directory name can collide under lossy conversion into one
stored path. The file-row scan counts both; the summary route counts only the directory, so
`xdu-du PATH` prints less from summaries than from the file rows on such a path. The intent is to
add the file row at exactly that path, or fall back to the file rows when one exists.

*Horizon: near-term · Depends on: the directory summary · Refs: spec/directory-summary review cycle 3*
**Seed:** [`issues/summary-lossy-path-collision.md`](issues/summary-lossy-path-collision.md)

## A portable local Linux build from a fresh clone

Since the static `libstdc++` link left `.cargo/config.toml`, a local build embeds DuckDB with a
dynamic `libstdc++` from whatever compiler built it, so binaries built on RHEL 9, or with a newer
GCC module on RHEL 8, do not run elsewhere. The wrapper that linked it statically was never
committed. The intent is a committed portable-build path that leaves CI and the release build
untouched.

*Horizon: near-term · Depends on: — · Refs: edb23b4, the v0.7.0-beta.1 YCRC install*
**Seed:** [`issues/local-build-static-libstdcxx.md`](issues/local-build-static-libstdcxx.md)

## A glob's `*` matches no path holding a newline

`glob_to_regex` turns `*` into RE2's `.*`, which stops at a newline, so `-p '*'` misses the 115
newline paths of the project index. `(?s)` fixes it but leads the `xdu-cp`/`xdu-mv` filter tests
into an assertion in DuckDB 1.4.4's compressed materialization, which `--regex` reaches on `main`
too. The intent is to land `(?s)` once that is avoided, and to learn what a release build returns.

*Horizon: near-term · Depends on: — · Refs: spec/directory-mode review cycle 1*
**Seed:** [`issues/glob-star-misses-newline-paths.md`](issues/glob-star-misses-newline-paths.md)

## Bulk operations: `xdu-tar` slice archives for backup

Second in the theme, after `xdu-cp` and `xdu-mv`, and built on their select-act engine, on `main`
since #37. There is no way to archive a slice of a tree — "all files older than X", "everything
changed since the last backup" — with the structure preserved. `xdu-find | xargs tar` inherits every
`xargs` failure and assembles ten thousand appends where tape wants one ordered stream. `xdu-tar`
archives exactly the matched set as one reproducible stream to file or stdout: a full slice today,
an incremental slice once the diff entry below supplies the selection. Staging through `xdu-cp`'s
semantics versus streaming the archive directly is the planning decision, weighed on scratch cost
against tape behavior.

*Horizon: mid-term · Depends on: the copy/move engine — met, on `main` since #37 · Refs: #1*
**Seed:** [`issues/xdu-tar-slice-archive.md`](issues/xdu-tar-slice-archive.md)

## Bulk operations: index diffing for incremental selection

Third in the theme, the selection its archive consumer reads. "Changed since the last backup" has
no primitive today: `--newer-than` is a wall-clock atime filter, the wrong clock for a modification
question, and no A-to-B index comparison exists. Diffing two indices of the same root into
added/changed/removed/unchanged on the path key turns incremental backup from a time guess into a
measured difference — and the theme ordering is what makes it reliable, with the mtime/ctime columns
guaranteed present by the schema now delivered on `main` (record in `spec/richer-index-schema/`).

*Horizon: mid-term · Depends on: richer-schema mtime/ctime, delivered on `main`; after tar above · Refs: —*
**Seed:** [`issues/index-diff-incremental-select.md`](issues/index-diff-incremental-select.md)

## Bulk operations: `xdu-rm` on the shared select-act engine

The copy/move cycle (#37) built its engine for `xdu-cp` and `xdu-mv` and left `xdu-rm` on its own
copy, gaps included: `--safe` re-checks only atime and maximum size though its man page claims
more, the selection writes the index path and partition name into SQL text, and failed unlinks
exit 0. Moving `xdu-rm` onto the engine closes all three in the tool that deletes, and makes every
later engine fix land in every select-act tool at once.

*Horizon: near-term · Depends on: the copy/move engine — met, on `main` since #37 · Refs: `spec/bulk-copy-move-xdu-cp-mv/` (GOAL-gate ruling)*
**Seed:** [`issues/xdu-rm-on-shared-engine.md`](issues/xdu-rm-on-shared-engine.md)

## Bulk operations: the site lists `xdu-cp` and `xdu-mv` at their release

The copy/move cycle (#37) added two binaries but left `www/` alone, because the site deploys on
every push to `main` and would advertise tools no release yet ships. Until the release that carries
them, the site's tools table and its "all four" count omit them, and its roadmap still lists them as
`† v0.8` with a sentence that puts `rm` on the shared engine, which it is not until the entry above
lands. At that release the site moves both tools into its table, counts six, and says what the
engine serves.

*Horizon: near-term, at the release that ships the tools · Depends on: the copy/move engine — met, on `main` since #37 · Refs: `spec/bulk-copy-move-xdu-cp-mv/` (P4)*
**Seed:** [`issues/www-cp-mv-at-release.md`](issues/www-cp-mv-at-release.md)

## Bulk operations: `xdu-mv` removes only the file it copied

A cross-filesystem `xdu-mv` re-checks the source name against the file it copied and then removes
the name, two system calls apart. A file renamed onto that name in between is removed in its
place. Renaming the source to a private name first, checking that name's inode, and removing only
it closes the window; the man page lists the race until then.

*Horizon: near-term · Depends on: the copy/move engine — met, on `main` since #37 · Refs: `spec/bulk-copy-move-xdu-cp-mv/` (P5)*
**Seed:** [`issues/xdu-mv-quarantine-unlink.md`](issues/xdu-mv-quarantine-unlink.md)

## Permission-aware, access-scoped queries

Once ownership and permissions are indexed, the index itself becomes a way to leak information: a
non-root user could read sizes and paths they'd never be allowed to `stat` on the live filesystem.
The trap is that this looks like a query-shaping problem and is not — DuckDB has no user model and
no row-level security, so a filter the reader applies is a convenience for display and never a
boundary: anyone who can open the index files reads every row in them. Enforcement has to come from
a process the caller does not control. That resolves into two invariants, each stateable in one
line. **A local index inherits the permissions of whoever crawled it** — nothing to configure, and
what ships today. **A shared index is only ever read through the service** — nothing to configure,
and the seven entries below. The web client is what makes the second unavoidable rather than merely
preferable: a browser has no POSIX identity, so a centrally built index needs an authenticated query
service whether or not anything else does. Together with the v1.0 checkpoint, this stack is the end
state the project is aiming at before a v1.0 cut.

*Horizon: long-term · Depends on: richer index schema (owner/group/perms), delivered on `main`; decomposed into the seven entries below · Refs: #3*
**Seed:** [`issues/access-scoped-queries.md`](issues/access-scoped-queries.md)

## Crawl-time visibility classification

A shared index cannot be scoped per user until it knows who may see each row, and the `uid`/`gid`/
`mode` columns on `main` are the wrong key for it. `xdu` stats rather than opening files, so
visibility is a property of the *directory chain* and not the leaf: a `0600` file under `0755`
directories is fully visible to `du`, and a `0644` file under one `0700` ancestor is invisible.
Resolving that per row at query time means walking ancestors, which is the work the index exists to
avoid. The intent is a top-down closure computed once at crawl time — a directory's class is its
parent's intersected with its own, and files inherit their parent's — running over the directory set
rather than the file set, so it costs little next to the walk. Crawling as root is what makes it
complete rather than merely convenient. The same pass pins a `uid`→name snapshot to the generation,
so an index read months later cannot attribute one person's paths to whoever holds that uid now.

*Horizon: mid-term · Depends on: richer index schema, delivered on `main` · Refs: —*
**Seed:** [`issues/index-visibility-classification.md`](issues/index-visibility-classification.md)

## Shared-index API contract: typed operations, not SQL

`xdu-find` exposes DuckDB SQL, which is right for an index the caller owns and unshippable for a
served one: the dialect includes `read_parquet()`, `ATTACH` and `COPY ... TO`, so caller-written SQL
is arbitrary file read and write as the service account — and with `httpfs` loaded, a route to the
service's own credentials. Appending a scoping predicate does not rescue it, since a CTE or `UNION
ALL` reaches the base relation before any wrapper applies. The intent is a typed, versioned surface
covering what the readers actually need — prefix rollups, top-N, owner/age/size/pattern filters,
histograms — each compiled server-side into SQL the service authored, so the scoping predicate is
structural and every operation has a bounded cost shape. Ad-hoc SQL survives as an operator
endpoint, where the caller could already read the filesystem anyway. It is also the surface the Wasm
client needs, and it can be settled before the server exists.

*Horizon: mid-term · Depends on: — (specifiable ahead of the service) · Refs: —*
**Seed:** [`issues/shared-index-api-contract.md`](issues/shared-index-api-contract.md)

## `xdu-api`: the shared-index query service

An index built as root across a center describes every tenant on it, and nothing today can hand a
tenant only their slice. The intent is a service that is the only reader with access to the store:
it authenticates the caller, resolves them to a set of visibility classes, answers typed API
operations scoped to that set, and records what it answered. The index is read-only, so the service
is stateless — replicas behind a load balancer, no coordination. DuckDB runs hardened and locked
(external access disabled, configuration locked after the index is attached), a posture only
reachable with the index on local disk, which points at object storage as the distribution mechanism
rather than the query path. Aggregates report what the caller can see and count what was withheld: a
true total across invisible rows is a differencing oracle, and a silently filtered one contradicts
`lfs quota`. Serving queries rather than handing out data is also what keeps grants revocable.

*Horizon: long-term · Depends on: visibility classification, the API contract, authentication; S3 as an index target (met, on `main` since #33) — expect sub-phases · Refs: —*
**Seed:** [`issues/xdu-api-query-service.md`](issues/xdu-api-query-service.md)

## Authentication (`xdu-login`) and group resolution for a shared index

The service can only scope a query if it knows who is asking and which groups they are in, and
neither client can simply tell it — a browser has no POSIX identity at all, and a CLI's uid is not
something a service can trust across a network. Nor does a CLI caller have anywhere to keep proof of
identity between invocations: `xdu-find` runs in loops and from scripts, so a reader that negotiates
credentials on every call is unusable non-interactively, and one that prompts partway through a
query is worse. The intent is one authentication path for both clients — bearer tokens from the
center's identity provider, device-code flow for the CLI, Kerberos where a site already runs it —
fronted on the command line by **`xdu-login`**, which performs the exchange once, stores the token
under the user's config directory with owner-only permissions, and refreshes it on expiry, so the
readers carry no authentication code of their own and `xdu-login --status` answers the first
question anyone debugging a missing row will ask. The two halves of identity pull opposite ways and
cannot share a table: group membership must be current, because someone added to an allocation this
morning expects to see it this morning, while `uid`→name must be pinned to the generation, because
centers recycle uids after account deletion. Membership is precomputed on a bounded TTL rather than
an LDAP query per request, which also makes the exposure window a number a center can publish: crawl
interval plus group TTL.

*Horizon: long-term · Depends on: visibility classification (generation identity snapshot); per-center IdP variation, expect dedicated research · Refs: —*
**Seed:** [`issues/shared-index-authentication.md`](issues/shared-index-authentication.md)

## Client routing to a shared index

`xdu-find`, `xdu-view` and `xdu-rm` take an index path and open it. Once some trees are served
instead, every user would have to know which is which and invoke the tools differently — a
distinction that is an artifact of how the index is stored, not something a user asking about
`/scratch` should have to hold. The intent is a routing table mapping path prefixes to service
endpoints, shipped by config management under `/etc/xdu/` with an environment override for module
files and testing, so the common case is that `xdu-find /scratch/...` simply works. Routing stays a
convenience and never a control: the client is untrusted by construction, so the service
independently validates that a prefix is within its jurisdiction, and paths are canonicalized before
matching so a query cannot be steered at the wrong service.

*Horizon: long-term · Depends on: the API contract · Refs: —*
**Seed:** [`issues/shared-index-client-routing.md`](issues/shared-index-client-routing.md)

## Deployment guards for a shared index

The architecture rests on one premise — that nothing but the service can read the index store — and
as designed that premise is upheld by an operator reading documentation and not making a mistake,
which is exactly the class of failure the served design was chosen to eliminate. The intent is
software that refuses to run misconfigured: `xdu-api` preflights its store at startup and declines
to serve if it is reachable by anyone else, checking provider policy APIs where they exist and
falling back to an anonymous fetch of a known object where they don't, failing closed when the check
cannot be completed. Object names carry no meaning either, since keys named for their visibility
class publish a group-size census to anyone who obtains `List`. The deny-by-default store policy
ships with the project, so a center applies a reviewed configuration instead of composing one.

*Horizon: long-term · Depends on: `xdu-api` (enforces its store-privacy requirement at startup) · Refs: —*
**Seed:** [`issues/shared-index-deployment-guards.md`](issues/shared-index-deployment-guards.md)

## Web client (`xdu-web`)

`xdu-view` is terminal-only, which limits who can explore an index and from where. A Wasm-compiled
progressive web app would be the web equivalent — the same list and tree views, the same search and
filtering — in two modes mirroring the CLI's: a **shared index**, where the app authenticates and
issues typed API operations against `xdu-api`, which scopes every answer to what that user could see
on the live filesystem; and a **local index** the user already holds, queried in-browser with no
service and no configuration. The earlier framing here — browsing an S3-backed index straight from
the browser — was dropped in the 2026-09-11 design pass: reaching the store from a page means either
a world-readable index or credentials the user can read back out of it, and a browser has no POSIX
identity with which to scope anything. That constraint is also what makes the served architecture
unavoidable rather than merely preferable.

*Horizon: long-term · Depends on: the API contract, authentication, `xdu-api`; S3 as an index target for the store (met, on `main` since #33) · Refs: —*
**Seed:** [`issues/xdu-web-client.md`](issues/xdu-web-client.md)

## Streaming index updates & Lustre changelog

Full re-crawls don't scale to filesystems that change constantly under billions of files — by the
time a crawl finishes it's already stale, and re-running it is enormously expensive. The intent is an
incremental, Iceberg-style **merge-on-read** index: a base snapshot from a full crawl, augmented by
delta files fed from a storage change stream, with periodic compaction folding deltas back into the
base. The primary driver is the Lustre changelog (a modern replacement for Robinhood), but the change
stream should be a pluggable abstraction — with an inotify-backed backend as a general-purpose demo
and community reference. A related open question is whether native Lustre LFS/llapi bindings would
make the full crawl itself faster or gentler on metadata servers than going through the VFS.

*Horizon: long-term · Depends on: — (largest effort on the roadmap; expect several sub-phases) · Refs: —*
**Seed:** [`issues/streaming-index-updates-lustre-changelog.md`](issues/streaming-index-updates-lustre-changelog.md)

## Crawl progress: quiet lines should show elapsed with zero yields

The skewed-tree pass gives a quiet partition evidence of life, but only while its walker yields
entries — the refresh sits inside the entry loop. A partition whose reads block entirely keeps the
bare `scanning...` with no dirs count and no elapsed, so quiet-for-seconds and quiet-for-an-hour
read identically, and a stall across every partition at once freezes the global line too. The
intent is a yield-independent refresh (elapsed-since-activity on each quiet line) that leaves the
single-pool work-stealing walk untouched.

*Horizon: near-term · Depends on: the skewed-tree display fix, delivered on `main` — see `spec/crawl-progress-misleads-on-huge-trees/` · Refs: `spec/crawl-progress-misleads-on-huge-trees/REVIEW.md` (cycle 1, F1)*
**Seed:** [`issues/crawl-progress-zero-yield-stall.md`](issues/crawl-progress-zero-yield-stall.md)

## `man xdu` hyphenates the completion-marker path, so the page operators read is wrong

Fixing the CI gate made `main` green; it did not make the page correct. `man-db` renders with `groff`,
and `groff` hyphenates where `mandoc` does not — so at the default width `man xdu` publishes
`OUTDIR/.xdu-com` + **U+2010** + newline + `plete`, ten such hyphens on that page alone, and an operator
who copy-pastes the marker path gets a filename that cannot exist. It reproduces identically on roff
from both `scdoc` versions, so neither the normalization fix nor pinning a newer `scdoc` touches it,
and CI cannot see it because CI renders with `mandoc`. Notably this **falsifies the premise** recorded
when the question was set aside ("one adversarial run measured zero U+2010") — the boundary was
reasonable, the reason given for it was not. The choice to weigh is whether to teach the gate to
tolerate the hyphen, or to render with `groff` in CI and actually catch the class users are exposed to.

*Horizon: near-term · Depends on: — (independent of the gate fix; the fix does not address it) · Refs: the man-page gate entry above; `spec/manpage-literal-assertion-fails-on-ubuntu/EVIDENCE.md`*
**Seed:** [`issues/manpage-groff-hyphenates-marker-path.md`](issues/manpage-groff-hyphenates-marker-path.md)

## The man-page literal gate is correct but narrow

Four measured gaps in what the literal gate can structurally see, all pre-existing. Three were left
alone because the pass that found them was scoped to making the *existing* assertions
layout-insensitive; the fourth turned out to be an unmet requirement of that pass and was fixed there. No
literal names the binary it belongs to, so copying one rendered page over another is green. The page
list is hard-coded while the render step globs `doc/*.scd`, so a seventh man page is entirely
unasserted — measured shipping the exact historical `OUTDIR//.parquet` corruption past a green gate.
The bulk copy/move cycle took the list from four pages to six by hand: `xdu-cp.1` and `xdu-mv.1`
rendered unasserted until a later phase added their `check` lines, the step this gap relies on
someone remembering. The four env-var assertions are thin
literals — a well-chosen path per page would catch more than a variable name does (their
*duplicate-occurrence* blind spot was an unmet R7 and is already fixed). And
`col -b` rewrites multibyte characters as literal `\xNN` text outside a UTF-8 locale, which bounds what
can ever be asserted and already mis-measured the `groff` work above. Deriving the page list from
`doc/*.scd` is nearly free and converts the widest gap into a build error.

*Horizon: near-term, low priority · Depends on: — · Refs: the two entries above; `issues/ci-gates-are-advisory.md` (a gate that binds nothing is the wider version)*
**Seed:** [`issues/manpage-gate-coverage-gaps.md`](issues/manpage-gate-coverage-gaps.md)

## The README's raw DuckDB queries read a `key=value` directory name as a column

Every xdu reader reads an index with `hive_partitioning = false` since #38, so a directory named
`size=0`, or an index stored under `…/mtime=0/`, no longer shadows the row's own column. The
README's hand-written DuckDB examples still read with DuckDB's default, so the same name changes
what they select, and the site calls the index "Hive-partitioned", which invites exactly that
query. Documentation only: the examples should read such a name as a name, or say why not, and
the site should stop promising Hive semantics xdu does not apply.

*Horizon: near-term, low priority · Depends on: — · Refs: `spec/hive-partition-columns-find-rm/` (PLAN §5)*
**Seed:** [`issues/raw-query-hive-shadowing.md`](issues/raw-query-hive-shadowing.md)

## Piping `xdu-find` into `head` exits 1 with a broken-pipe error

Rust starts with `SIGPIPE` ignored, so when the reader exits early the next
`writeln!` returns EPIPE — and `?` carries it out as `Error: Broken pipe (os
error 32)` with a non-zero exit. Measured: `xdu-find -f csv | head -1` puts
find's own exit at 1, which fails any `pipefail` caller for doing exactly what
the tool invites. Every find output arm shares the locked-stdout loop;
`xdu-rm`'s `println!` paths are the suspected same class with a worse shape (a
panic, not an error), unreproduced at small scale. The fix is its own behavior
contract — silent success on EPIPE, still loud on `/dev/full` — not a rider on
the schema cycle that surfaced it.

*Horizon: near-term · Depends on: — · Refs: —*
**Seed:** [`issues/broken-pipe-closed-stdout.md`](issues/broken-pipe-closed-stdout.md)

## Internal cleanups surfaced by the crawl-hardening pass

The crawl-hardening work produced a wider architecture assessment whose low-risk cleanups were applied
at the time (a shared `lib::index_glob` behind every reader's Parquet glob, one home for the
index-layout constants, reader awareness of the completion marker). It also recorded what was too
risky or too large to fold in: routing the DuckDB injection surface through validated escaping on the
`index_glob` seam, reconciling `xdu-view`'s `format_file_count` with `lib::format_count`, and lifting
the pure TUI helpers — `strip_ansi` above all, which is load-bearing for terminal safety — out of the
2,500-line `xdu-view` into `lib` where they can be tested. Most of these are invisible to users and
decide how much of the codebase stays testable as it grows; the terminal-safety pair tracked separately
below is **not** — a wedged terminal and a filename that crashes the TUI are both user-facing. The full
record, including the performance levers the benchmark work evaluated and rejected, is
[`spec/crawl-hardening/ASSESSMENT.md`](spec/crawl-hardening/ASSESSMENT.md).

*Horizon: near-term · Depends on: — · Refs: —*
**Seed:** [`issues/crawl-hardening-internal-cleanups.md`](issues/crawl-hardening-internal-cleanups.md)

## `xdu-view` terminal safety: panic-safe restore and multibyte truncation

Two invariant §12 gaps in `xdu-view`, both pre-existing and both user-facing. The terminal restore is
plain sequential code after `run_app` with no Drop guard and no panic hook, and `panic = "abort"` means
no unwind would run one anyway — so any panic, or an early `?` from the fallible `Terminal::new` that
already runs after raw mode is entered, leaves the terminal wedged. Separately, both renderers truncate
display names by slicing `&str` at a byte offset computed in terminal columns, which panics outright on
a multibyte filename. The two compound: the second is exactly the panic the first fails to clean up
after. One change to one file, best done together with the `strip_ansi` lift above.

*Horizon: near-term · Depends on: — · Refs: —*
**Seed:** [`issues/xdu-view-terminal-safety.md`](issues/xdu-view-terminal-safety.md)

## `xdu-view` lists a sibling's files under a directory named with `_` or `%`

Both views select a directory's rows with `path LIKE '<dir>/%'` and never escape the directory, so
`_` and `%` in its name act as wildcards. Measured on the bundled engine against a local index,
listing `a_b` also reports the files of its siblings `axb` and `a%b`, with their sizes summed in, and
selecting one of those phantom entries leads nowhere. The S3 arm binds the same unescaped pattern.
Pre-existing; it may ride with the local bound-parameters work, which rewrites the same literal.

*Horizon: near-term · Depends on: — · Refs: `spec/xdu-view-prefix-bytes-vs-chars/` (GOAL non-goals; found at plan)*
**Seed:** [`issues/xdu-view-like-metacharacters.md`](issues/xdu-view-like-metacharacters.md)

## Completion marker: scoped runs should not speak for the whole index

`xdu` clears the completion marker on every run — including `xdu -p onepartition` — and rewrites it
from that run's stats alone. So a clean partition-scoped re-index resets `errors=0` and silently retires
the tolerated-error warning that an earlier `--allow-errors` run recorded, while the skipped regions in
other partitions remain missing. The readers, `xdu-rm` included, then report a clean bill of health for
an index that is still incomplete. Needs per-partition attestation, or a scoped run declining to write a
whole-index marker — marker-format or CLI-semantics work either way.

*Horizon: near-term · Depends on: — · Refs: index format versioning, delivered on main*
**Seed:** [`issues/marker-scoped-run-attestation.md`](issues/marker-scoped-run-attestation.md)

## Re-indexing never retires a partition whose source directory is gone

Delete a top-level directory from an indexed tree, re-index, and its partition — chunks and rows — stays
in the index forever: `finalize` prunes stale chunks only *within* the partitions a run actually walked,
so one it never enqueued is never reconciled. The run exits 0 and writes a completion marker, so every
reader reports a clean index that is still answering queries with rows for files that no longer exist —
`xdu-rm` matches them, and a purged project keeps counting against the tree's size forever. The marker's
own `files=` count contradicts the row count the readers return, and nothing compares the two. The stale
partition is **pre-existing behaviour**; what is new is having an attestation that fails to detect it.
Needs whole-index reconciliation (and a scoped run must never delete the partitions it was told to skip),
so it lands next to the scoped-marker work above.

*Horizon: near-term · Depends on: — · Refs: Completion marker scoped runs (same question, marker side)*
**Seed:** [`issues/orphan-partition-survives-reindex.md`](issues/orphan-partition-survives-reindex.md)

## Re-indexing an unreadable partition deletes the rows it already held

The sharpest member of the same family, and the only one that destroys data rather than leaving extra.
When a partition's source directory cannot be read, its walk yields one error and zero files — but the
partition is still finalized, and `finalize` prunes from chunk 0, taking every chunk the previous index
held. The prune loop is correct for the job it was written for (retiring the surplus of a prior larger
run) and simply cannot tell "legitimately smaller now" from "could not be read". With `--allow-errors`
the run then exits 0 and attests itself, which is the cruel case: that flag exists so an operator who
*expects* unreadable regions keeps the rest of the index, and today it can leave them with less than
they started with. The trigger is ordinary on shared storage — a permission change, a stale mount, an
NFS blip. The prune scope is **pre-existing in `main`**, where the same rows vanish with no diagnostic
at all; what this pass added was the first visibility into it. Wants per-partition error state on
`PartitionBuffer` so finalize can decline to prune what it could not read.

*Horizon: near-term · Depends on: — · Refs: the two reconciliation items above — same finalize scope*
**Seed:** [`issues/unreadable-partition-prunes-prior-chunks.md`](issues/unreadable-partition-prunes-prior-chunks.md)

## Benchmark harness: stop `baseline` mode overwriting the committed reference

`bench/run.sh baseline` defaults `--out` to `bench/results/baseline.json`, and `baseline` mode is also
the configuration set anyone reaches for to capture a comparison — so the natural command for "measure
my build against the reference" destroys the reference. It is the one file in `bench/results/` that is
not reproducible on demand: regenerating it yields a *different* baseline, silently redefining what "no
regression" means. A `usage()` warning exists; the loaded default does not.

*Horizon: near-term · Depends on: — · Refs: —*
**Seed:** [`issues/bench-baseline-overwrite-guard.md`](issues/bench-baseline-overwrite-guard.md)

## CI gates are advisory: nothing enforces a red check

The repository has good gates — format, clippy, the test matrix, the man-page literal assertion, a
container build guardrail — and nothing anywhere makes any of them binding. `main` is unprotected with
no rulesets, so a pull request merges over failing checks (PR #10 did, with three), commits reach
`main` directly without a PR at all (ten of the last fifteen), and a batched push means a newly added
gate may never be executed before it lands — which is exactly how the man-page assertion arrived
already broken and stayed that way. Releases do not depend on a green image build either, so three of
them shipped with it red.

This is the reason the other two defects survived rather than a defect in its own right, and it is why
they are being written down instead of quietly fixed: the gap is between "the gate exists" and "the
gate binds anything". The fix is small — a ruleset with required checks and no direct pushes, plus a
scheduled canary for the image build that no PR reliably triggers — but it has a hard ordering
constraint. Enforcement has to land *after* the two red gates are green, or it blocks the very changes
that would fix them.

*Horizon: near-term · Depends on: the man-page gate and container-image fixes above must land first (enforcement would otherwise block its own remediation) · Refs: `spec/readers-autoload-parquet-at-runtime/META.md` F6 covers the factory-skill half*
**Seed:** [`issues/ci-gates-are-advisory.md`](issues/ci-gates-are-advisory.md)

## The bundled DuckDB does not build against the macOS 27 SDK

The vendored DuckDB 1.4.4 amalgamation fails to compile against the libc++ in the macOS 27
command-line tools SDK: its thrift `TEnumIterator` has no `operator==`, and the error surfaces in
libc++'s `__tree` header. A macOS host builds today only with `SDKROOT` pointed at a 26.x SDK, and
the CI macOS legs pass only because their runner images still ship an older SDK. When those images
move to SDK 27, every macOS leg, the release build included, goes red without a change here.

*Horizon: near-term · Depends on: — (an engine bump re-pins the shipped extensions) · Refs: —*
**Seed:** [`issues/macos-sdk27-bundled-duckdb-build.md`](issues/macos-sdk27-bundled-duckdb-build.md)

## A debug build aborts on one local query inside the bundled DuckDB

A debug build of `xdu-find` aborts with `Assertion failed: (min_val <= input)` in the bundled
engine's `compress_integral.cpp` on one local query shape (partition scope, a size filter and a size
sort over a fixture of distinct sizes); the release build answers it correctly. Tests run debug
binaries, so a test over that shape kills the test binary, and the S3 parity tests avoid the
combination for now.

*Horizon: near-term · Depends on: — (an engine bump re-pins the shipped extensions) · Refs: `spec/s3-index-target/` (TECH P2)*
**Seed:** [`issues/duckdb-debug-build-integral-assertion.md`](issues/duckdb-debug-build-integral-assertion.md)

## Native OS packages (DEB / RPM)

Installation today is a release tarball plus `install.sh`. Native `.deb` and `.rpm` packages would
let HPC and enterprise Linux users install and upgrade xdu through their system package manager,
removing a small but real adoption friction. The existing tarball layout and `install.sh` contract
already define the exact file map these packages would ship.

*Horizon: near-term, low priority · Depends on: — (builds on the established release layout) · Refs: #5*
**Seed:** [`issues/native-os-packages-deb-rpm.md`](issues/native-os-packages-deb-rpm.md)

## Toward v1.0: narrative, branding, and community

A v1.0 cut is as much about explaining the project as shipping code. Why does an extreme-scale
storage indexer deserve attention, how was it built, and how can others contribute? This covers the
non-code work that turns a capable tool into a maintained project: a written motivation-and-
architecture piece, a project identity, a contribution guide and maintenance plan, and a README that
goes beyond basic usage.

*Horizon: long-term · Depends on: — (a release checkpoint, not a feature) · Refs: —*
**Seed:** [`issues/toward-v1-0-release.md`](issues/toward-v1-0-release.md)

## Richer search: glob delivered; fuzzy, full-text, content-type to go

Regex path matching is powerful but not friendly — most users think in globs (`*.py`), not anchored
regex (`\.py$`). The glob half of this entry is delivered on `main`: `-p/--pattern` takes a glob by
default across `xdu-find`, `xdu-view`, and `xdu-rm`, with `--regex` opting back into regular
expressions. What remains is fuzzy matching for approximate filename search and DuckDB's full-text
search extension for richer queries — each now its own seed — alongside the longer-term content-type
filtering ("all video files over 1 GB"), which depends on MIME metadata living in the index and
ties back to the schema work delivered on `main` (record in `spec/richer-index-schema/`).

*Horizon: mid-term · Depends on: content-type filtering needs the richer schema · Refs: —*
**Seeds:** [`issues/fuzzy-filename-matching.md`](issues/fuzzy-filename-matching.md),
[`issues/duckdb-fts-evaluation.md`](issues/duckdb-fts-evaluation.md)
