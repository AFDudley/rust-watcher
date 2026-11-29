---
name: integrate
description: >-
  Integrate finished worker branches, unpark stalled pebbles, or apply
  already-verified non-test/non-script/non-spec branches via `exophial integrate`,
  `exophial pebble unpark`, and `exophial apply`.
---

# `exophial integrate` — Sole-Integrator Landing

Only the sole integrator advances `integrated` / `main` and reaps worker
worktrees. Never run `git merge`, `git update-ref`, `git push <remote> integrated`,
or `git worktree remove` by hand.

## Workflow

1. **Land a finished worker branch**:
   ```sh
   exophial integrate <id>
   ```
   This validates the typed handoff, re-runs the commit-boundary gate,
   fast-forward merges onto the integration branch, pushes, and reaps the
   worktree.
2. **Recover a parked pebble**:
   Check the verdict via `exophial pebble verdict <id>`. If the blocker is
   resolved or was transient drift, run:
   ```sh
   exophial pebble unpark <id>
   ```
3. **Apply a small verified change** (touching no tests, scripts, or specs):
   ```sh
   exophial apply <branch> --reason "<why>"
   ```
