---
name: refine
description: >-
  Realize spec-carrying pebbles in isolated worker worktrees or emit/check
  per-language invariant bindings via `exophial refine`. Use when executing
  filed pebbles, recovering an existing orphaned worker diff, or refining IR.
---

# `exophial refine` — Sole Spec-to-Code Generator & Scoped Worker Execution

Run `exophial refine <id>` to realize one or more spec-carrying pebbles in
isolated `.worktrees/worker-<id>` checkouts without starting the full-queue
daemon, or `exophial refine [--ir-path PATH] [--emit-dir DIR] [--check]` to
emit or drift-check per-language invariant bindings.

## Workflow

1. **Realize a pebble**:
   ```sh
   exophial refine <id>
   ```
   `refine <id>` validates preflight (`check_dispatch_preflight`), claims the
   pebble, records the claim-time base SHA, provisions the worktree, runs the
   worker, validates the typed handoff, and integrates on pass.
2. **Orphan diffs**:
   If a hand-authored diff already exists for `<id>` in a worktree, leave it
   there and run `exophial refine <id>` — orphan-reconcile captures it safely
   to `wip/<id>`.
3. **Never hand-spawn workers** via generic task tools for pebble deliverables:
   they lack a reducer claim anchor and produce unlandable branches.
