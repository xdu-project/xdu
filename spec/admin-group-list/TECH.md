---
slug: admin-group-list
title: Several admin groups, and no admin group by default
kind: feature
appetite: small
status: done
branch: feature/admin-group-list
base: main
current_phase: P2
last_updated: '2026-12-16'
phases:
- id: P1
  name: List-valued --admin-group, default none, manifest list
  status: done
  satisfies:
  - R1
  - R2
  - R3
  - R4
  - R5
  - R6
  - R8
  depends_on: []
  parallel: false
  hammerable: false
  hill: downhill
  verify: cargo test --test crawl_tests admin_group
- id: P2
  name: ADMIN_GROUP in contrib/scheduled-scans
  status: done
  satisfies:
  - R7
  depends_on:
  - P1
  parallel: false
  hammerable: false
  hill: downhill
  verify: bash -n contrib/scheduled-scans/xdu-scan.sh
review:
  last_reviewed_commit: 88e21a4
  verdict: approved
  blocked_reason: ''
  cycle: 4
---
# TECH.md — Several admin groups, and no admin group by default

Recorded after the build: P1 is commit de29153. No PLAN.md; the design is the GOAL's
clarifications.
