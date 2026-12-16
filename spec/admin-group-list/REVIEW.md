# REVIEW — Several admin groups, and no admin group by default

> Adversarial QA by `xdu-review`. The correctness pass graded the spec-excluded diff against
> [`GOAL.md`](GOAL.md) and `invariants.md` only, in a fresh subagent that did not read `spec/`.

- **Reviewed commit:** 4b902df (code at de29153)  ·  **Base:** main  ·  **Date:** 2026-12-16
- **Verdict:** changes-requested (two LOW findings, both CONFIRMED)
- **Cycle:** 1 of ≤3

## Verification run

- Author's gate at de29153, before review: `cargo fmt --check` clean; `cargo clippy --all-targets
  --all-features -- -D warnings` clean; `cargo test --locked` all suites pass (S3 wire and XFS tiers
  ignored, as in every plain `cargo test`; not observed here).
- Reviewer: `cargo test --test crawl_tests admin` → 2 passed, ACL path exercised (/tmp has ACLs);
  `cargo test --lib admin` → 3 passed.
- Reviewer drove `target/debug/xdu` on scratch trees, reading ACLs with `os.getxattr`, in both
  `acl` and `chown` modes, and ran the pre-change binary `RUNS/bin/968f420/xdu` (0.7.0-beta.1)
  against manifests the new code wrote.
- Man page: `scdoc < doc/xdu.1.scd` exits 0 and the roff carries `GROUP,...`, the list, the
  no-group default, the `__root__` first-group rule and "in any order". **mandoc was not
  available**, so the published text was not read; none of these lines is a CI-asserted literal.
- CI on this branch: **not observed** (branch not pushed).

## Requirement → evidence matrix

| R-ID | Implemented by | Verified how (by reviewer) | Status |
|------|----------------|----------------------------|--------|
| R1 | crawl.rs `plan_dir_access`, bin/xdu.rs | `--admin-group 11133,0`: root, partitions, `__root__` each carry named group entries 0 and 11133 r-x | ✅ |
| R2 | cli.rs, bin/xdu.rs | no flag: manifest `admin_groups: []`, no ACL on root or `__root__`; `none` writes the same | ✅ |
| R3 | layout.rs | new manifest has `admin_group` = first, `admin_groups` = all; old binary's `-p` run grants the first; old manifests load as one group; unit test | ✅ |
| R4 | bin/xdu.rs, cli.rs `same_set` | reordered list accepted; subset, superset and `none` refused | ✅ |
| R5 | bin/xdu.rs | unknown group fails with outdir empty; recorded unknown group fails before the marker clear | ✅ |
| R6 | crawl.rs | chown with three groups: `__root__` takes the first givable, no widening, 2 shortfalls counted; unit test | ✅ |
| R7 | — | deferred (P2 pending); not graded | ⏳ |
| R8 | doc/xdu.1.scd, README.md, inspect.rs | roff read; README table and prose; `xdu-inspect` prints "admin groups 0, 11133" | ✅ |

Unmapped changes: AGENTS.md updates (required by its keep-current rule). No scope creep.

## Findings

### [LOW/CONFIRMED] `xdu-inspect -f json` dropped its `admin_group` key
- **Where:** `src/inspect.rs:623`
- **Failure scenario:** a script reading `manifest.admin_group` from `xdu-inspect -f json` gets
  nothing; the output now has only `admin_groups`. Reproduced on a scratch index.
- **Fix:** emit both keys, as `_xdu.json` does.

### [LOW/CONFIRMED] chown shortfall warning names one admin group
- **Where:** `src/crawl.rs:714-718`
- **Failure scenario:** `--mirror-permissions=chown --admin-group hpcprog,0,11133` warns
  "2 index directories are not readable by the admin group"; the count is right, the wording
  predates the list.
- **Fix:** "an admin group" or "the admin groups".

### Informational (not findings)
- `same_set` compares spellings, not gids, so `0,support` against a recorded `0,11133` is refused.
  This errs safe and matches the single-group behavior on `main`.
- An 0.7.0-beta.1 `-p` run on a list index grants only the first group and rewrites `_xdu.json`
  without `admin_groups`, losing the rest from the record. R3 asks only that the old xdu read a valid
  group; a full run with the new binary restores the list.

## Human-gate triggers

The `crawl.rs` finding is in the high-blast-radius core, so the human gate applies, though the
finding is wording in a warning and touches no access decision. No invariant (§1, §2, §4, §5) was
violated.

## Review cycle 2 — changes-requested (2026-12-16)

Mode: a fresh blind pass over the full spec-excluded diff at 1e9abd1 (code at a947b71), not
scoped to the cycle 1 remediation.

### Verification run

- Reviewer: `cargo test --test crawl_tests admin` → 2 passed; `--test inspect_tests` → 11
  passed; `--lib` → 284 passed. Author before review: clippy `-D warnings` and fmt clean.
- Hand drives of `target/debug/xdu`, `xdu-inspect` and the 0.7.0-beta.1 binary in scratch
  directories, ACLs read from `system.posix_acl_access`, both modes.
- Man page: scdoc exits 0, roff read; **mandoc not available**.
- CI: **not observed**.

Cycle 1 findings: both remediated and re-verified (JSON carries `admin_group` and
`admin_groups`; the warning reads "not readable by every admin group").

R1–R6 and R8 met, by the reviewer's drives; R7 deferred. No invariant violation, no scope creep.

### [LOW/CONFIRMED] A reordered list on a `--partition` run moves `__root__`'s group under chown
- **Where:** `src/bin/xdu.rs` `mirror_access` (accepts by `same_set`); `src/crawl.rs`
  `plan_dir_access`, `RootPartition` arm (first givable group).
- **Failure scenario:** index built `--mirror-permissions=chown --admin-group 0,hpcprog,support`
  has `__root__` group hpcprog; `-p a --admin-group support,hpcprog,0` exits 0, rewrites
  `__root__` to group support and records the new order. Nothing widens, but a run R4 calls the
  same setting changes the result.
- **Fix:** on a `--partition` run whose groups are the recorded set, keep the recorded order.

### [LOW/CONFIRMED] `ARCHITECTURE.md` names only `admin_group` among the manifest keys
- **Where:** `ARCHITECTURE.md:62`
- **Fix:** name `admin_groups` beside it.

### Human-gate triggers

The first finding is in `src/bin/xdu.rs`, the high-blast-radius core; the human gate applies. It
touches which admin group owns `__root__`, never whether access widens.

## Review cycle 3 — approved (2026-12-16)

Mode: a fresh blind pass over the full spec-excluded diff at 5596503 (code at 992bee4).

- Reviewer: `cargo test --test inspect_tests --test crawl_tests admin` → 3 passed, the ACL test
  confirmed not skipped under `--nocapture`; `--lib admin|manifest|plan` pass. Author: clippy
  `-D warnings` and fmt clean.
- Hand drives in both modes, with the 0.7.0-beta.1 binary for compatibility; marker mtime checked
  unchanged across refused runs.
- Man page: scdoc exits 0, roff read; **mandoc not available**. CI: **not observed**.

Cycle 2 findings remediated and re-verified: a reordered `-p` run keeps the recorded order and
`admin_group`; `ARCHITECTURE.md` names `admin_groups`.

R1–R6 and R8 met; R7 deferred to P2. No findings, CONFIRMED or PLAUSIBLE. No invariant violation,
no scope creep.

Observations, not findings: names are compared as spelled, not as gids (unchanged from `main`);
`doc/xdu-inspect.1.scd`'s Permissions entry never mentioned admin groups, before or after.

## Review cycle 4 — approved (2026-12-16)

Mode: **scoped to R7**, the P2 change (c71fac7) to `contrib/scheduled-scans`, which postdates
the cycle 3 approval; not a re-review of R1–R6 and R8. Fresh blind subagent.

- Reviewer drove `xdu-scan.sh` on a scratch tree with the branch's `xdu` and with 0.7.0-beta.1:
  unset, empty, `none`, one group, two groups, a spaced list, a blank and an unknown group. New
  binary: lists and none as configured; blank and unknown fail with `-latest` unmoved. Beta: one
  group works, unset grants none (not support), a list fails before any index content is written.
- R7 met.

### [LOW/CONFIRMED, remediated in 88e21a4] An exported ADMIN_GROUP overrode an unset config
- **Where:** `contrib/scheduled-scans/xdu-scan.sh`, the `${ADMIN_GROUP:-none}` default.
- **Scenario:** a conf without `ADMIN_GROUP`, run as `ADMIN_GROUP=hpcprog xdu-scan.sh conf t`,
  recorded `["hpcprog"]`, against the README's "unset passes none".
- **Fix and verification (orchestrator, not blind):** `unset ADMIN_GROUP` before sourcing the
  conf. Driven: with an exported value and no conf line the index records `admin_groups: []`;
  with `ADMIN_GROUP=0` in the conf it records `0`.

### [INFO] A failed run leaves an empty index directory
Pre-existing behavior; the next successful run prunes it. README wording corrected in 88e21a4.

No human-gate trigger: the change is operator tooling outside the high-blast-radius core.
