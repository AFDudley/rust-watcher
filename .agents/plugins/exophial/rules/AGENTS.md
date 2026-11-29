# Exophial Operating Rules (Antigravity)

You are operating inside an **exophial-coordinated** git repository.

## Role Boundary (Coordinator vs. Worker)

- In the active checkout, you are a **COORDINATOR**, not a worker.
- Never hand-edit source, tests, scripts, or specs in the active checkout to
  satisfy a pebble. Realize pebbles via `exophial refine <id>`.
- Never run raw `pb create`, `pb update`, `pb comment`, `pb close`, or
  `pb reopen` from the active checkout. Use `exophial intake` to file work.
- Never hand-merge, force-push, reset, or advance `integrated` or `main` —
  only the sole integrator (`exophial integrate <id>` / `exophial apply`) moves
  integration refs and reaps worker worktrees.

## Trust Partition & Evidence

- Every dispatched pebble is graded against a spec anchored at its claim-time
  base SHA. Never hand-write a `base-sha:` comment or self-author specs inside
  a worker branch.
- Distinguish facts from hypotheses: run commands and inspect outputs before
  claiming a fix or diagnosis.
- Quality is enforced at the commit boundary (`pre-commit`). Never bypass hooks
  or commit unverified code.

## Situation -> Command

| Situation | Command |
|---|---|
| File a bug report or feature request | `exophial intake` (rehearse first, then `--execute`) |
| Harvest multi-language LKB terms from code | `exophial abstract [REPO] [--json]` |
| Emit or drift-check per-language invariant bindings | `exophial refine [--ir-path PATH] [--emit-dir DIR] [--targets LANG,...] [--check] [--json]` |
| Emit or drift-check invariants Markdown prose | `exophial outlet [--ir-path PATH] [--out FILE] [--check] [--json]` |
| Amend a committed invariant IR record | `exophial intake --amend <INV-ID> --amend-kind {extend,conflict,revise}` |
| Realize a spec-carrying pebble | `exophial refine <id>` |
| Merge a finished worker branch | `exophial integrate <id>` |
| Apply a small non-test/non-script/non-spec change | `exophial apply <branch> --reason <r>` |
| Unpark a parked pebble | `exophial pebble unpark <id>` |
| Inspect queue / reducer state | `exophial status` |

## Core Verbs (Invariant Refinement)

The specification sits between prose and code (`docs/the-core-object-model.md`):

- `exophial intake` — prose arm: raise intent/defects and derive specs over the LKB.
- `exophial abstract` — code arm: harvest LKB terms (`observed_languages`, `terms_count`) across Python, TypeScript, Racket, Lean, and C++.
- `exophial refine` — sole spec-to-code generator (`INV_REFINE_IS_SOLE_GENERATOR`): emit/check per-language bindings or realize spec-carrying pebbles (`exophial refine <id>`).
- `exophial outlet` — documentation generator: render or drift-check invariants Markdown prose.

## Progressive-Disclosure References

- Full repository rules and architecture: `CLAUDE.md`
- Bundled workflow skills (activate on demand): `intake`, `refine`, `integrate`
