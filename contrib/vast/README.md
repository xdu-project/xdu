# xdu-vast: the catalog reader

`xdu-vast` builds an xdu index from a VAST Catalog snapshot instead of walking the tree. The
catalog's only client is the `vastdb` Python SDK, so the catalog side lives here, as a uv project,
and the Rust binary runs it. `ARCHITECTURE.md` § "The catalog crawl" describes the design and its
measured limits; `doc/xdu-vast.1.scd` is the man page. All of it is experimental and none of it
ships in the release tarball.

| File | Purpose |
|------|---------|
| `xdu_vast_reader.py` | The reader `xdu-vast` runs: `snapshots ROOT` prints the newest `bc_table_*` name, `scan` writes ROOT's rows as Parquet scratch files. |
| `compare_indexes.py` | Compares an `xdu` index (A) with an `xdu-vast` index (B) of one tree; exits 0 when they match. |
| `probe.py` | Read-only: prints the snapshots, the schema, and catalog rows beside `lstat` for a directory. Use it on a new cluster before trusting the reader there. |
| `find_entry.py` | Read-only: prints every catalog row of one path, as a check on a row `--duplicates` lists. |
| `dump_stream.py` | Prints one of the reader's Parquet files. |
| `tests/test_reader.py` | The reader's tests, against a fake catalog that filters with vastdb's own predicate serialization. |

## Credentials

The reader takes the catalog's S3 key pair from the boto3 chain: `AWS_SHARED_CREDENTIALS_FILE`
with `AWS_PROFILE`, or `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`. Keep the credentials file
out of the repository and readable only by its owner. The endpoint defaults to the NFS server of
the crawl root; `--endpoint` or `AWS_S3_ENDPOINT_URL` overrides it.

The catalog lists every entry, whatever the person running it may read. An index built from it
names files in directories its owner cannot open. Run it with `--mirror-permissions`, as the
scheduled `xdu` scans run, so each partition is readable only by those who can read its source;
without that, keep the index mode 700.

## Running

`xdu-vast` runs the reader through `sh` with its arguments appended, from `--reader` or
`XDU_VAST_READER`. From the repository root:

```sh
module load uv                                     # where uv is a module
export AWS_SHARED_CREDENTIALS_FILE=$PWD/credentials
export AWS_PROFILE=vastcatalog
V=$PWD/contrib/vast
export XDU_VAST_READER="uv run --project $V python $V/xdu_vast_reader.py"
target/release/xdu-vast DIR -o OUTDIR
```

The first `uv run` creates `contrib/vast/.venv`. A run needs scratch space for every entry under
`DIR`, about 100 bytes each, under `XDU_TEMP_DIR`, else `TMPDIR`, else `/tmp`. The output
directory may not lie inside `DIR`.

To check a run against a walk of the same tree:

```sh
target/release/xdu --apparent-size DIR -o A
uv run --project $V --group dev python $V/compare_indexes.py A OUTDIR
```

Only a tree unchanged since the snapshot compares clean. Modes that differ only in the setuid,
setgid or sticky bits are listed as expected, since the catalog does not record them.

## Installing for scheduled runs

`uv run` resolves and syncs the environment when it starts, from the network and the user's
cache; a job at 01:00 should not. Install the reader once beside the `xdu-vast` binary it is
built with, into a directory of its own, as the user the scans run as:

```sh
D=/apps/xdu/vast-$(git rev-parse --short HEAD)
mkdir -p "$D/bin"
cp target/release/xdu-vast target/release/xdu-inspect "$D/bin/"
cp contrib/vast/xdu_vast_reader.py contrib/vast/pyproject.toml contrib/vast/uv.lock "$D/"
UV_PYTHON_INSTALL_DIR=$D/python UV_PROJECT_ENVIRONMENT=$D/venv \
    uv sync --project "$D" --locked --no-dev --python 3.12
```

The Python interpreter goes under `$D/python`, since a uv-managed one in `/tmp` or a home cache
can vanish. The version is named because uv otherwise takes the newest it can install, 3.15,
for which the locked pyarrow has no wheel, and the sync then fails building it from source. The config then names `XDU_BIN=$D/bin` and
`XDU_VAST_READER="$D/venv/bin/python $D/xdu_vast_reader.py"`; `contrib/scheduled-scans/` runs it.

## Tests

```sh
uv run --project contrib/vast --group dev pytest contrib/vast/tests
```

They need no catalog and no credentials. The Rust side's tests are `cargo test --lib vast`.
