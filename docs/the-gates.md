# The Gates

`rust-watcher` enforces repository invariants at two boundaries: the local
commit/push hooks wired in `.pre-commit-config.yaml` and the executable
verification suite in `scripts/gate.sh`.

## Commit-Boundary Hooks (`.pre-commit-config.yaml`)

| Hook ID | Stage | Entrypoint | Purpose |
|---|---|---|---|
| `invariant-amendment-guard` | `pre-commit` | `python3 scripts/gates/check_invariant_amendment.py` | Protects `.exophial/invariants.ir.json` at commit time by delegating strictly to `exophial gate check-amendment --repo <root>` with zero duplicated amendment logic. |
| `claude-md-coverage` | default | `exophial-check-claude-md` | Requires any newly introduced source directory to ship its `CLAUDE.md` in the same change. |
| `reroute-main-commit` | `pre-commit` | `exophial-reroute-main-commit` | Refuses direct commits on `main`/`master` and reroutes staged work onto a worker branch. |
| `red-before-green-pre-push` | `pre-push` | `exophial-red-before-green` | Replays newly added tests one commit earlier to verify red-before-green discipline. |
| `tdd-trailer` | `commit-msg` | `scripts/git-hooks/tdd-trailer.sh` | Requires every commit message to carry a `Tested-Behavior:` or `TDD-Exempt:` trailer. |
| `check-subtree-edits` | `commit-msg` | `exophial-check-subtree-edits` | Ensures tracked subtree edits carry a `git-subtree-dir:` trailer. |
| `session-trailer` | `commit-msg` | `exophial-session-trailer` | Stamps commits with the active `Session-Id:` trailer when present. |
| `aspergillus` | default | `cargo clippy --all-targets -- -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic` | Enforces ASP301 across all Rust targets. |

### `invariant-amendment-guard`

`invariant-amendment-guard` runs on every `pre-commit` (`pass_filenames: false`,
`always_run: true`). Its wrapper at
`scripts/gates/check_invariant_amendment.py` does not reimplement amendment
validation; it invokes `exophial gate check-amendment --repo <root>` so
amendments to `.exophial/invariants.ir.json` pass through the single
exophial-owned amendment check (`exophial intake --amend ...`).

## Executable Verification Gate (`scripts/gate.sh`)

Every `scripts/gate.sh` mode emits a single flat JSON object on stdout and exits
non-zero on failure:

- `all` (default): static core purity, `Invariant.lean` independence, Lean
  build + zero `sorry`/`sorryAx`, `scripts/emit_rust.py --check`, Stratum-5
  mutation gate, and `cargo test --offline`.
- `onboarding`: verifies repository onboarding parity (`scripts/gates/check_invariant_amendment.py`
  present, `.pre-commit-config.yaml` wires `id: invariant-amendment-guard`
  referencing `scripts/gates/check_invariant_amendment.py`, and
  `docs/the-gates.md` documents `invariant-amendment-guard`) and emits
  `{"ok":<bool>,"amendment_guard_wired":<bool>}`.
- `--verify-core-model`, `--verify-watcher`, `--verify-adapters`,
  `--verify-cli-conformance`, `--verify-live-rpc`, `--verify-readme-asp301`,
  `--verify-asp301-all`, `--verify-portable-sockets`, `--verify-portable-gate`:
  stratum- and milestone-specific verification suites.
