# scripts/gates/

Commit-boundary gate wrappers invoked by `.pre-commit-config.yaml`.

- `check_invariant_amendment.py` — thin pre-commit wrapper for the
  `invariant-amendment-guard` hook; delegates strictly to
  `exophial gate check-amendment --repo <root>` with zero duplicated amendment
  logic (see `docs/the-gates.md`).
