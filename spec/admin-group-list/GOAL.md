# GOAL — Several admin groups, and no admin group by default

> Recorded after the fact from the design the human agreed on 2026-12-15, so `xdu-review` has a
> contract to grade; the change skipped `/xdu-feature` and `/xdu-plan`. The scheduled-scan side
> (R7) waits for the human's `ACCOUNT` commit to reach this clone.

- **slug:** admin-group-list
- **kind:** feature
- **appetite:** small

## Problem

`--mirror-permissions` grants one admin group read and search on every index directory, and that
group defaults to `support`. The McCleary scans need both `support` and `admins` to read every
index, which one group cannot express, and a built-in default naming one site's group does not
belong in a general tool.

## Outcome / vision

An operator names any number of admin groups, the default grants none, and the scheduled-scan
config states the groups once per cluster.

## Acceptance criteria (the contract)

- **R1** — WHEN `--admin-group` is given a comma-separated list, `xdu` SHALL give each listed
  group read and search access to every index directory in the `acl` mode, as one group is given
  today.
- **R2** — WHEN neither `--admin-group` nor the index's manifest names any admin group, `xdu`
  SHALL grant no admin group. `none` SHALL remain an explicit spelling of no group.
- **R3** — The manifest SHALL record every admin group, and SHALL keep `admin_group` holding the
  first group (or `none`) so an xdu that predates the list reads a valid single group. A manifest
  written before the list SHALL load as that one group.
- **R4** — IF a `--partition` run names a different set of admin groups than the index records,
  THEN `xdu` SHALL refuse it; the same groups in another order SHALL be accepted.
- **R5** — IF a named or recorded admin group does not resolve, THEN `xdu` SHALL fail before
  writing.
- **R6** — In the `chown` mode, `xdu` SHALL never widen a directory's access to fit several admin
  groups; groups a directory cannot carry SHALL be counted as shortfalls, as today.
- **R7** — *(deferred to a later commit on this branch)* `contrib/scheduled-scans` SHALL read
  `ADMIN_GROUP=x,y,z` from the cluster config and pass it as `--admin-group`; unset means none.
- **R8** — `doc/xdu.1.scd`, `README.md` and `xdu-inspect` SHALL describe the list and the new
  default.

## Non-goals (no-gos)

- Different admin groups per partition.
- Write access for any admin group.
- Migrating existing indexes: a full run with the new flag regrants.

## Clarifications

- **Q:** Manifest shape? — **A:** keep `admin_group` as the first name and add `admin_groups`
  (option a), so an older xdu still reads a valid group (resolved 2026-12-15).
- **Q:** Default? — **A:** no admin groups (resolved 2026-12-15).
- **Q:** Does `--admin-group` override the conf? — **A:** the conf feeds `--admin-group`; the
  scans take no other override (resolved 2026-12-15).
