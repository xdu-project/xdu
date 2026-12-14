---
status: unshaped
kind: fix
appetite: small
---

# A fresh clone cannot reproduce a portable local Linux build

> **Pre-shaped candidate, not a contract.** This file records deferred work in enough detail that a
> future session does not have to re-derive it. It is **not** graded by `xdu-review` and must never be
> copied into `spec/{slug}/GOAL.md` verbatim — `/xdu-feature` promotes it, and that is where appetite,
> non-goals and the R-IDs get negotiated with a human.

## Problem

A site that builds xdu itself, rather than installing a release tarball, gets binaries that run
only where the build ran. `edb23b4` removed the static `libstdc++` link from
`.cargo/config.toml`, because CI's `RUSTFLAGS` replaces config rustflags and `CXXSTDLIB=""`
reached every target, so the test legs, macOS and aarch64 linked no C++ library at all. Its
message moves the static link "to their build scripts", meaning the pixi wrapper `RUNS/build.sh`
that `TESTSUITE.md` describes. `RUNS/` was never committed, so only the clone that holds it can
make the portable build. The line left in the config, `-static-libstdc++`, does nothing: rustc
links through `cc`, and `libduckdb-sys`'s `cc` crate emits its own dynamic `-lstdc++`.

Measured while building v0.7.0-beta.1 from a fresh clone at YCRC:

- On RHEL 9.6, `xdu-find`, `xdu-view`, `xdu-report` and every other binary embedding DuckDB came
  out `NEEDED libstdc++.so.6` with a GLIBC_2.34 floor, so they cannot run on RHEL 8.
- On RHEL 8.10 with the cluster's `GCCcore/12.2.0` module (loaded by an unrelated `tmux`
  module), the floor was GLIBC_2.28 but the binaries resolved `libstdc++.so.6` from the GCC 12
  module. GCC 12's runtime carries symbols past RHEL 8's and RHEL 9's stock `libstdc++`, so the
  binaries fail anywhere that module is not loaded, root's scrontab included. `xdu` itself, which
  links no DuckDB, was unaffected.
- The same module also broke the first compile: GCC 12 passes `--gdwarf-5` to RHEL 8's
  binutils 2.30 assembler, which rejects it, inside the `ring` and `zstd-sys` build scripts.
  Loading `binutils/2.39-GCCcore-12.2.0` beside it fixed that.

The release workflow is not affected: it builds in `manylinux_2_28` and links `libstdc++`
dynamically on purpose, against a measured GLIBCXX ceiling (`.github/workflows/release.yaml`,
the comment above `steps:` in the `build` job).

## Why it was deferred

Found during a release install, not a code change. It is **pre-existing** on `main` since
`edb23b4`. A repo-wide link change would conflict with CI's `RUSTFLAGS` again and with the release
build's measured choice, and the container the change was found in has no Rust toolchain to test
one.

## Outcome / vision

A documented, committed way to make a portable local Linux build from a fresh clone, which does
not touch CI or the release build: for example `build.sh --portable`, or a committed version of
the `RUNS/` wrapper.

This recipe made binaries needing only GLIBC_2.28 and the system `libgcc_s`, with no `libstdc++`
in `ldd`, on RHEL 8.10 with GCC 12.2 and binutils 2.39; they ran on RHEL 8.10 and 9.6:

```sh
CXXSTDLIB="" \
RUSTFLAGS="-C link-arg=-Wl,-Bstatic -C link-arg=-lstdc++ -C link-arg=-Wl,-Bdynamic -C link-arg=-static-libgcc" \
cargo build --release --locked
```

`CXXSTDLIB=""` stops the `cc` crate emitting the dynamic `-lstdc++`, and `RUSTFLAGS` overrides
the config's rustflags for this one build only, which is why it cannot live in the config.

## Sketch of the acceptance criteria

- **R1** — WHEN a portable build is requested from a fresh clone on Linux, the build SHALL produce
  binaries whose `ldd` lists no `libstdc++`.
- **R2** — The portable build SHALL leave the settings CI and the release workflow build with
  unchanged.
- **R3** — WHEN `.cargo/config.toml` keeps a rustflag that has no effect, it SHALL say so, or the
  flag SHALL be removed.

## Notes

- Related: `edb23b4`, `TESTSUITE.md` (`RUNS/build.sh`, `RUNS/test.sh`),
  `spec/dockerfile-builder-missing-cxx-toolchain/`, `contrib/scheduled-scans/`.
- Found by: the v0.7.0-beta.1 install on YCRC's Bouchet and McCleary clusters.
