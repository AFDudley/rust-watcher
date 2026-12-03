#!/usr/bin/env bash
# Stratum 6 executable gate (docs/process.md): every gate kind emits one
# flat JSON object on stdout and exits non-zero on failure — static checks,
# the Stratum 5 mutation gate, and the Lean+Rust execution gate, all run
# from this single entrypoint (pebble rus-fa1: "Do NOT emit separate direct
# cargo or lake oracle entries; scripts/gate.sh runs all Lean and Rust
# checks internally").
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

MODE="${1:-all}"

# --- Stratum 0/3: static purity -------------------------------------------------
check_core_purity() {
  if grep -rnE "std::(fs|net|time::SystemTime|time::Instant)|getrandom|OnceLock" crates/core-model/src/ >&2; then
    return 1
  fi
  if ! grep -q "#!\[no_std\]" crates/core-model/src/lib.rs; then
    echo "crates/core-model/src/lib.rs must declare #![no_std]" >&2
    return 1
  fi
  if ! grep -q "#!\[forbid(unsafe_code)\]" crates/core-model/src/lib.rs; then
    echo "crates/core-model/src/lib.rs must declare #![forbid(unsafe_code)]" >&2
    return 1
  fi
  return 0
}

# --- Stratum 2: Invariant.lean must not import Machine.lean --------------------
check_invariant_independent() {
  if grep -qE '^\s*import\s+RustWatcher\.Spec\.Machine\s*$' lean/RustWatcher/Spec/Invariant.lean; then
    echo "lean/RustWatcher/Spec/Invariant.lean must not import RustWatcher.Spec.Machine" >&2
    return 1
  fi
  return 0
}

# --- Lean build (also produces the #print axioms output no_sorry checks) ------
LEAN_BUILD_LOG="$(mktemp)"
trap 'rm -f "$LEAN_BUILD_LOG"' EXIT
run_lean() {
  (cd lean && lake build) >"$LEAN_BUILD_LOG" 2>&1
  cat "$LEAN_BUILD_LOG" >&2
}

# --- Stratum 2/4: zero sorry, zero sorryAx --------------------------------------
check_no_sorry() {
  # Static backstop: no literal `sorry` tactic/term anywhere in the spec,
  # outside of comments (this doc-comment block is allowed to talk about
  # the word "sorry" without tripping itself).
  if ! python3 - lean/RustWatcher/Spec/*.lean <<'PYEOF'
import re
import sys

bad = False
for path in sys.argv[1:]:
    with open(path, encoding="utf-8") as fh:
        text = fh.read()
    text = re.sub(r"/-.*?-/", "", text, flags=re.S)
    text = re.sub(r"--.*", "", text)
    if re.search(r"\bsorry\b", text):
        print(f"{path}: literal 'sorry' found outside comments", file=sys.stderr)
        bad = True
sys.exit(1 if bad else 0)
PYEOF
  then
    return 1
  fi
  # Authoritative check: the #print axioms output the build just produced
  # (Theorems.lean) must not depend on sorryAx. `lake build` only recompiles
  # (and re-prints #print axioms output for) a module when it is stale —
  # on a warm build Theorems.lean's .olean is already up to date, so the
  # build log has no '#print axioms' line at all. Force elaboration of just
  # that file so the check is authoritative on both cold and warm builds.
  if ! grep -q "depends on axioms" "$LEAN_BUILD_LOG"; then
    (cd lean && lake env lean RustWatcher/Spec/Theorems.lean) >>"$LEAN_BUILD_LOG" 2>&1 || true
  fi
  if ! grep -q "depends on axioms" "$LEAN_BUILD_LOG"; then
    echo "lean build log has no '#print axioms' output to check — did Theorems.lean drop its #print axioms lines?" >&2
    return 1
  fi
  if grep -q "sorryAx" "$LEAN_BUILD_LOG"; then
    echo "a theorem depends on sorryAx (an unproved 'sorry') per the #print axioms output" >&2
    return 1
  fi
  return 0
}

# --- Emitter drift check --------------------------------------------------------
check_emitter() {
  python3 scripts/emit_rust.py --check >&2
}

# --- Rust execution gate --------------------------------------------------------
run_cargo() {
  cargo test --offline >&2
}

# --- Stratum 5: mutation gate ----------------------------------------------------
# Copies the repo to a temp dir, injects an unhandled WatcherAction variant
# into the emitted enum, and asserts `cargo check` on core-model fails with a
# non-exhaustive-match error — proving `action_label`'s exhaustive match (and
# therefore every other exhaustive match over WatcherAction) is load-bearing,
# not decorative.
run_mutation_gate() {
  local tmp
  tmp="$(mktemp -d)"

  local result=0
  _run_mutation_gate_body "$tmp" || result=$?
  rm -rf "$tmp"
  return "$result"
}

# Does the actual work for run_mutation_gate. Split out so cleanup of $tmp is
# a single explicit `rm -rf` in the caller on every path (success, each
# early `return 1`, or an unexpected error) instead of a `trap ... RETURN`:
# a RETURN trap set inside a function stays armed after that function
# returns and fires again on the *next* function return in the same call
# chain (observed here as `run_all_checks`'s `return "$overall"` failing
# with `tmp: unbound variable` under `set -u`, since by then `tmp` is a
# local of a function that already exited).
_run_mutation_gate_body() {
  local tmp="$1"

  cp -r Cargo.toml Cargo.lock crates "$tmp/"

  python3 -c '
import sys

path = sys.argv[1]
marker = "pub enum WatcherAction {\n"
with open(path, encoding="utf-8") as f:
    text = f.read()
idx = text.find(marker)
if idx == -1:
    sys.exit(1)
insert_at = idx + len(marker)
text = text[:insert_at] + "    MutatedSentinel,\n" + text[insert_at:]
with open(path, "w", encoding="utf-8") as f:
    f.write(text)
' "$tmp/crates/core-model/src/generated.rs"
  if ! grep -q MutatedSentinel "$tmp/crates/core-model/src/generated.rs"; then
    echo "mutation gate: failed to inject MutatedSentinel variant" >&2
    return 1
  fi

  local out
  local status=0
  out="$(cd "$tmp" && cargo check -p rust-watcher-core-model --offline --target-dir "$tmp/target" 2>&1)" || status=$?
  echo "$out" >&2

  if [ "$status" -eq 0 ]; then
    echo "mutation gate: cargo check succeeded after adding an unhandled WatcherAction variant (totality is not enforced)" >&2
    return 1
  fi
  if ! grep -qE "non-exhaustive patterns|E0004" <<<"$out"; then
    echo "mutation gate: cargo check failed, but not with the expected non-exhaustive-match error" >&2
    return 1
  fi
  return 0
}

# --- Stratum 6 (pebble rus-319): watcher-shell E2E gate --------------------------
# Each named test in crates/watcher/tests/watcher_e2e.rs is run individually
# by exact name so a single flat JSON flag can report its own pass/fail.
# `cargo test -- --exact <name>` exits 0 and prints "0 tests" when <name>
# does not exist or was filtered to nothing — a judge that only checked the
# exit code would fail open on a renamed/deleted test, so this additionally
# greps the output for the literal "test <name> ... ok" line cargo prints
# only when that exact test actually ran and passed.
run_watcher_test() {
  local name="$1"
  local out
  local status=0
  out="$(cargo test -p rust-watcher --offline --test watcher_e2e -- --exact "$name" 2>&1)" || status=$?
  echo "$out" >&2
  if [ "$status" -ne 0 ]; then
    return 1
  fi
  if ! grep -qE "^test ${name} \.\.\. ok\$" <<<"$out"; then
    echo "watcher gate: expected test '${name}' to run and report ok, but it did not" >&2
    return 1
  fi
  return 0
}

run_verify_watcher() {
  local extend_ok=true crash_resume_ok=true reorg_cascade_ok=true
  local proof_envelope_ok=true checkpoint_ok=true sqlite_cascade_ok=true

  run_watcher_test extend_ok || extend_ok=false
  run_watcher_test crash_resume_ok || crash_resume_ok=false
  run_watcher_test reorg_cascade_ok || reorg_cascade_ok=false
  run_watcher_test proof_envelope_ok || proof_envelope_ok=false
  run_watcher_test checkpoint_ok || checkpoint_ok=false
  run_watcher_test sqlite_cascade_ok || sqlite_cascade_ok=false

  [ "$extend_ok" = true ] && [ "$crash_resume_ok" = true ] && [ "$reorg_cascade_ok" = true ] \
    && [ "$proof_envelope_ok" = true ] && [ "$checkpoint_ok" = true ] && [ "$sqlite_cascade_ok" = true ]
  local overall=$?

  WATCHER_OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  EXTEND_OK=$extend_ok
  CRASH_RESUME_OK=$crash_resume_ok
  REORG_CASCADE_OK=$reorg_cascade_ok
  PROOF_ENVELOPE_OK=$proof_envelope_ok
  CHECKPOINT_OK=$checkpoint_ok
  SQLITE_CASCADE_OK=$sqlite_cascade_ok
  return "$overall"
}

# --- Stratum 6 (pebble rus-27d): adapter-integration E2E gate --------------------
# Each named test in crates/watcher/tests/rpc_mpt_e2e.rs is run individually
# by exact name, same approach and same false-open guard as
# `run_watcher_test` above (grep the literal "test <name> ... ok" line, not
# merely the exit code, so a renamed/deleted test cannot report a false
# pass).
run_adapter_test() {
  local name="$1"
  local out
  local status=0
  out="$(cargo test -p rust-watcher --offline --test rpc_mpt_e2e -- --exact "$name" 2>&1)" || status=$?
  echo "$out" >&2
  if [ "$status" -ne 0 ]; then
    return 1
  fi
  if ! grep -qE "^test ${name} \.\.\. ok\$" <<<"$out"; then
    echo "adapter gate: expected test '${name}' to run and report ok, but it did not" >&2
    return 1
  fi
  return 0
}

run_verify_adapters() {
  local rusqlite_ok=true mpt_proof_ok=true rpc_chunking_ok=true rpc_reorg_ok=true

  run_adapter_test rusqlite_ok || rusqlite_ok=false
  run_adapter_test mpt_proof_ok || mpt_proof_ok=false
  run_adapter_test rpc_chunking_ok || rpc_chunking_ok=false
  run_adapter_test rpc_reorg_ok || rpc_reorg_ok=false

  [ "$rusqlite_ok" = true ] && [ "$mpt_proof_ok" = true ] && [ "$rpc_chunking_ok" = true ] && [ "$rpc_reorg_ok" = true ]
  local overall=$?

  ADAPTERS_OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  RUSQLITE_OK=$rusqlite_ok
  MPT_PROOF_OK=$mpt_proof_ok
  RPC_CHUNKING_OK=$rpc_chunking_ok
  RPC_REORG_OK=$rpc_reorg_ok
  return "$overall"
}

# --- Stratum 6 (pebble rus-ca2): CLI/HTTP + Lean-vs-Rust conformance gate --------
# Same per-name-exact-match, false-open-proof pattern as
# `run_watcher_test`/`run_adapter_test` above, generalized over which
# `--test` file the name lives in: `lean_rust_conformance_ok` lives in
# `tests/lean_conformance_e2e.rs` (RW-002, drives a real `lake build/exe`),
# the other four live in `tests/server_cli_e2e.rs` (the compiled
# `rust-watcher` CLI + its HTTP server, RW-003/RW-004).
run_conformance_named_test() {
  local test_file="$1" name="$2"
  local out
  local status=0
  out="$(cargo test -p rust-watcher --offline --test "$test_file" -- --exact "$name" 2>&1)" || status=$?
  echo "$out" >&2
  if [ "$status" -ne 0 ]; then
    return 1
  fi
  if ! grep -qE "^test ${name} \.\.\. ok\$" <<<"$out"; then
    echo "cli-conformance gate: expected test '${name}' (in ${test_file}) to run and report ok, but it did not" >&2
    return 1
  fi
  return 0
}

run_verify_cli_conformance() {
  local lean_rust_conformance_ok=true http_logs_ok=true http_proof_ok=true
  local cli_checkpoint_ok=true lazy_index_ok=true

  run_conformance_named_test lean_conformance_e2e lean_rust_conformance_ok || lean_rust_conformance_ok=false
  run_conformance_named_test server_cli_e2e http_logs_ok || http_logs_ok=false
  run_conformance_named_test server_cli_e2e http_proof_ok || http_proof_ok=false
  run_conformance_named_test server_cli_e2e cli_checkpoint_ok || cli_checkpoint_ok=false
  run_conformance_named_test server_cli_e2e lazy_index_ok || lazy_index_ok=false

  [ "$lean_rust_conformance_ok" = true ] && [ "$http_logs_ok" = true ] && [ "$http_proof_ok" = true ] \
    && [ "$cli_checkpoint_ok" = true ] && [ "$lazy_index_ok" = true ]
  local overall=$?

  CLI_CONFORMANCE_OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  LEAN_RUST_CONFORMANCE_OK=$lean_rust_conformance_ok
  HTTP_LOGS_OK=$http_logs_ok
  HTTP_PROOF_OK=$http_proof_ok
  CLI_CHECKPOINT_OK=$cli_checkpoint_ok
  LAZY_INDEX_OK=$lazy_index_ok
  return "$overall"
}

# --- Stratum 6 (pebble rus-8da): live chunked RPC + receipt-trie + multi-contract
# active polling gate ---------------------------------------------------------
# Same per-name-exact-match, false-open-proof pattern as
# `run_adapter_test`/`run_watcher_test` above: each named test in
# `tests/live_rpc_e2e.rs` is run individually by exact name.
run_live_rpc_test() {
  local name="$1"
  local out
  local status=0
  out="$(cargo test -p rust-watcher --offline --test live_rpc_e2e -- --exact "$name" 2>&1)" || status=$?
  echo "$out" >&2
  if [ "$status" -ne 0 ]; then
    return 1
  fi
  if ! grep -qE "^test ${name} \.\.\. ok\$" <<<"$out"; then
    echo "live-rpc gate: expected test '${name}' to run and report ok, but it did not" >&2
    return 1
  fi
  return 0
}

run_verify_live_rpc() {
  local chunked_rpc_ok=true receipt_mpt_verified=true
  local multi_contract_reorg_cascade_ok=true active_poll_live_http_ok=true

  run_live_rpc_test chunked_rpc_ok || chunked_rpc_ok=false
  run_live_rpc_test receipt_mpt_verified || receipt_mpt_verified=false
  run_live_rpc_test multi_contract_reorg_cascade_ok || multi_contract_reorg_cascade_ok=false
  run_live_rpc_test active_poll_live_http_ok || active_poll_live_http_ok=false

  [ "$chunked_rpc_ok" = true ] && [ "$receipt_mpt_verified" = true ] \
    && [ "$multi_contract_reorg_cascade_ok" = true ] && [ "$active_poll_live_http_ok" = true ]
  local overall=$?

  LIVE_RPC_OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  CHUNKED_RPC_OK=$chunked_rpc_ok
  RECEIPT_MPT_VERIFIED=$receipt_mpt_verified
  MULTI_CONTRACT_REORG_CASCADE_OK=$multi_contract_reorg_cascade_ok
  ACTIVE_POLL_LIVE_HTTP_OK=$active_poll_live_http_ok
  return "$overall"
}


run_all_checks() {
  local purity_ok=true lean_ok=true no_sorry_ok=true emitter_ok=true
  local mutation_ok=true cargo_ok=true invariant_ok=true

  check_core_purity || purity_ok=false
  check_invariant_independent || invariant_ok=false
  run_lean || lean_ok=false
  check_no_sorry || no_sorry_ok=false
  check_emitter || emitter_ok=false
  run_mutation_gate || mutation_ok=false
  run_cargo || cargo_ok=false

  [ "$purity_ok" = true ] && [ "$invariant_ok" = true ] && [ "$lean_ok" = true ] \
    && [ "$no_sorry_ok" = true ] && [ "$emitter_ok" = true ] && [ "$mutation_ok" = true ] \
    && [ "$cargo_ok" = true ]
  local overall=$?

  OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  PURITY_OK=$purity_ok
  INVARIANT_OK=$invariant_ok
  LEAN_OK=$lean_ok
  NO_SORRY_OK=$no_sorry_ok
  EMITTER_OK=$emitter_ok
  MUTATION_OK=$mutation_ok
  CARGO_OK=$cargo_ok
  return "$overall"
}

# --- (pebble rus-ee5): portable gate verification --------------------------------
# scripts/gate.sh must run identically on Linux and BSD/macOS, which do not
# share GNU sed's in-place-edit flag syntax (`_run_mutation_gate_body` used
# to inject `MutatedSentinel` by running sed with that flag and an `a\`
# append command, invalid under BSD sed). The mutation gate now does that
# injection in portable python3 (above); this check is the regression guard
# that no such sed invocation creeps back into this file. The needle is
# built from two literals at runtime, not written as one contiguous string
# here, so this check (and this comment) do not trip themselves.
check_no_gnu_sed_in_gate() {
  local needle="sed"
  needle="${needle} -i"
  if grep -qF -- "$needle" scripts/gate.sh; then
    echo "scripts/gate.sh must not invoke GNU sed's in-place-edit flag" >&2
    return 1
  fi
  return 0
}

run_verify_portable_gate() {
  local no_gnu_sed_ok=true
  check_no_gnu_sed_in_gate || no_gnu_sed_ok=false

  local checks_status=0
  run_all_checks || checks_status=$?

  [ "$no_gnu_sed_ok" = true ] && [ "$checks_status" -eq 0 ]
  local overall=$?

  NO_GNU_SED_IN_GATE_OK=$no_gnu_sed_ok
  PORTABLE_GATE_OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  return "$overall"
}

# --- Stratum 2/3 (pebble rus-f31): README completeness + zero prod unwrap/expect --
# `--verify-readme-asp301`'s own two named checks, plus `run_all_checks` for
# "running all existing checks" (deliverable 3): `run_all_checks`'s
# `cargo test --offline` already exercises every test underlying every other
# mode's per-name checks, so this does not re-run them a second time by name.
check_readme_complete() {
  local ok=true
  local marker
  for marker in "## Architecture" "Quickstart" "## HTTP Query API" "## Verification Gate" "AFDudley/armada-client"; do
    if ! grep -qF -- "$marker" README.md; then
      echo "README.md missing required section/text: $marker" >&2
      ok=false
    fi
  done
  [ "$ok" = true ]
}

# Zero `.unwrap(`/`.expect(` calls in non-test production code across
# crates/watcher/src/ (ASP301): skips comment-only lines (a doc comment that
# names the methods in prose is not a call) and skips the body of every
# `#[cfg(test)]` module (brace-depth tracked from the attribute line), so
# inline unit tests are never counted as production code. Implemented in
# python3 (like `check_no_sorry` above), not `awk` — the Nix gate image's
# `baseToolsEnv` (nix/gate.nix) does not provision `awk`, so an `awk`-based
# check fails closed with "command not found" on every file and reports a
# false violation regardless of the actual source.
check_zero_prod_unwrap_expect() {
  if ! python3 - <<'PYEOF'
import sys
from pathlib import Path

violations = []
for path in sorted(Path("crates/watcher/src").rglob("*.rs")):
    in_test = False
    depth = 0
    started = False
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        if "#[cfg(test)]" in raw:
            in_test = True
            depth = 0
            started = False
            continue
        if in_test:
            opens = raw.count("{")
            closes = raw.count("}")
            if opens > 0:
                started = True
            depth += opens - closes
            if started and depth <= 0:
                in_test = False
            continue
        stripped = raw.strip()
        if stripped.startswith("//"):
            continue
        if ".unwrap(" in raw or ".expect(" in raw:
            violations.append(f"{path}:{lineno}: {raw}")

if violations:
    for v in violations:
        print(v, file=sys.stderr)
    sys.exit(1)
sys.exit(0)
PYEOF
  then
    return 1
  fi
  return 0
}

run_verify_readme_asp301() {
  local readme_ok=true zero_ok=true gate_ok=true

  check_readme_complete || readme_ok=false
  check_zero_prod_unwrap_expect || zero_ok=false

  run_all_checks || true
  gate_ok=$OK

  # Deliberately NOT a bare `[ a ] && [ b ] && [ c ]` statement: under
  # `set -e`, bash's "not part of an if/while/&&/|| test" carve-out does not
  # cover every shape of that chain in every bash build this gate runs
  # under, so a flag that is false before the chain can abort the function
  # before the JSON line ever prints (observed in the Nix gate container:
  # the script exited silently instead of emitting the required flat JSON).
  # An explicit `if` is unambiguously exempt from `errexit` on every shell.
  local overall
  if [ "$readme_ok" = true ] && [ "$zero_ok" = true ] && [ "$gate_ok" = true ]; then
    overall=0
  else
    overall=1
  fi

  README_ASP301_OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  README_COMPLETE_OK=$readme_ok
  ZERO_PROD_UNWRAP_EXPECT_OK=$zero_ok
  return "$overall"
}

# --- Stratum 1/2 (pebble rus-462): RawEventRow struct + zero watcher unwrap/expect/panic
# across crates/watcher/src/ AND crates/watcher/tests/ (incl. unit tests), plus
# trailing-newline cleanliness ------------------------------------------------
# `indexed_event_from_raw` (crates/watcher/src/sqlite.rs) must take a single
# `RawEventRow` struct parameter instead of 13 positional scalars
# (`clippy::too_many_arguments`). Checked structurally in python3: the function
# signature names a lone `row: RawEventRow` parameter and the struct itself is
# declared in the same file.
check_raw_event_row_refactored() {
  if ! python3 - <<'PYEOF'
import re
import sys

text = open("crates/watcher/src/sqlite.rs", encoding="utf-8").read()

if not re.search(r"\bstruct\s+RawEventRow\b", text):
    print("crates/watcher/src/sqlite.rs: no `struct RawEventRow` declaration found", file=sys.stderr)
    sys.exit(1)

sig = re.search(r"fn\s+indexed_event_from_raw\s*\(([^)]*)\)", text)
if sig is None:
    print("crates/watcher/src/sqlite.rs: no `indexed_event_from_raw` function found", file=sys.stderr)
    sys.exit(1)

params = sig.group(1).strip()
if not re.fullmatch(r"row\s*:\s*RawEventRow", params):
    print(f"crates/watcher/src/sqlite.rs: indexed_event_from_raw's parameter list is {params!r}, expected a single `row: RawEventRow`", file=sys.stderr)
    sys.exit(1)

sys.exit(0)
PYEOF
  then
    return 1
  fi
  return 0
}

# Zero `.unwrap(`/`.expect(`/`panic!(` calls ANYWHERE in crates/watcher/src/ or
# crates/watcher/tests/ (unlike `check_zero_prod_unwrap_expect` above, this
# does NOT skip `#[cfg(test)]` bodies — unit tests are in scope too, per
# pebble rus-462's deliverable). Skips comment-only lines only (a doc comment
# that names the methods in prose is not a call). python3, not awk/clippy
# (same reasoning as `check_zero_prod_unwrap_expect`: the Nix gate image's
# `baseToolsEnv` does not provision `awk`).
check_zero_watcher_unwrap_expect_panic() {
  if ! python3 - <<'PYEOF'
import sys
from pathlib import Path

violations = []
for root in ("crates/watcher/src", "crates/watcher/tests"):
    for path in sorted(Path(root).rglob("*.rs")):
        for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
            stripped = raw.strip()
            if stripped.startswith("//"):
                continue
            if ".unwrap(" in raw or ".expect(" in raw or "panic!(" in raw:
                violations.append(f"{path}:{lineno}: {raw}")

if violations:
    for v in violations:
        print(v, file=sys.stderr)
    sys.exit(1)
sys.exit(0)
PYEOF
  then
    return 1
  fi
  return 0
}

# Every `.rs` file under crates/watcher/ ends with exactly one trailing LF
# (end-of-file-fixer clean): present, and not doubled into a trailing blank
# line.
check_watcher_trailing_newlines() {
  if ! python3 - <<'PYEOF'
import sys
from pathlib import Path

violations = []
for path in sorted(Path("crates/watcher").rglob("*.rs")):
    data = path.read_bytes()
    if not data.endswith(b"\n") or data.endswith(b"\n\n"):
        violations.append(str(path))

if violations:
    for v in violations:
        print(f"{v}: does not end with exactly one trailing newline", file=sys.stderr)
    sys.exit(1)
sys.exit(0)
PYEOF
  then
    return 1
  fi
  return 0
}

run_verify_asp301_all() {
  local raw_row_ok=true zero_ok=true newlines_ok=true gate_ok=true

  check_raw_event_row_refactored || raw_row_ok=false
  check_zero_watcher_unwrap_expect_panic || zero_ok=false
  check_watcher_trailing_newlines || newlines_ok=false

  run_all_checks || true
  gate_ok=$OK

  # See `run_verify_readme_asp301`'s comment above for why this is an
  # explicit `if`, not a bare `[ a ] && [ b ]` chain, under `set -e`.
  local overall
  if [ "$raw_row_ok" = true ] && [ "$zero_ok" = true ] && [ "$newlines_ok" = true ] && [ "$gate_ok" = true ]; then
    overall=0
  else
    overall=1
  fi

  ASP301_ALL_OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  RAW_EVENT_ROW_REFACTORED_OK=$raw_row_ok
  ZERO_WATCHER_UNWRAP_EXPECT_PANIC_OK=$zero_ok
  TRAILING_NEWLINES_OK=$newlines_ok
  return "$overall"
}

# --- Stratum 6 (pebble rus-9b9): portable-socket accept() gate -----------------
# BSD/macOS `accept()` on a nonblocking `TcpListener` inherits O_NONBLOCK on
# the accepted `TcpStream` (unlike Linux, where an accepted socket is always
# blocking regardless of the listener's mode) — an accepted stream a
# handler then reads/writes with blocking-style calls hits `WouldBlock` on a
# short read there, which is exactly what made `rpc_reorg_ok` flaky on
# macOS arm64 at chain length 3 instead of 4. Static check first (python3,
# not awk, same reasoning as `check_zero_prod_unwrap_expect` above): every
# `.rs` file under `crates/watcher/` that puts a listener into nonblocking
# mode (`.set_nonblocking(true)`) must also reset an accepted stream back to
# blocking mode (`.set_nonblocking(false)`) somewhere in that same file —
# a file with the former and not the latter is the exact defect this
# pebble fixes.
check_accepted_streams_blocking() {
  if ! python3 - <<'PYEOF'
import sys
from pathlib import Path

violations = []
for path in sorted(Path("crates/watcher").rglob("*.rs")):
    text = path.read_text(encoding="utf-8")
    if "set_nonblocking(true)" in text and "set_nonblocking(false)" not in text:
        violations.append(
            f"{path}: calls set_nonblocking(true) on a listener but never "
            "set_nonblocking(false) on an accepted stream"
        )

if violations:
    for v in violations:
        print(v, file=sys.stderr)
    sys.exit(1)
sys.exit(0)
PYEOF
  then
    return 1
  fi
  return 0
}

# Runs `rpc_reorg_ok` by exact name in `tests/rpc_mpt_e2e.rs` (reusing
# `run_adapter_test`'s false-open-proof pattern) AND the full
# `tests/live_rpc_e2e.rs` suite (which exercises the same accepted-stream
# reorg path via `multi_contract_reorg_cascade_ok`/`active_poll_live_http_ok`
# over the SAME now-fixed `handle_connection`) — both must pass for this
# portable-socket fix to be considered proven end to end.
run_portable_sockets_rpc_reorg() {
  local mpt_ok=true live_ok=true
  local live_out
  local live_status=0

  run_adapter_test rpc_reorg_ok || mpt_ok=false

  live_out="$(cargo test -p rust-watcher --offline --test live_rpc_e2e 2>&1)" || live_status=$?
  echo "$live_out" >&2
  if [ "$live_status" -ne 0 ]; then
    live_ok=false
  fi

  [ "$mpt_ok" = true ] && [ "$live_ok" = true ]
}

run_verify_portable_sockets() {
  local blocking_ok=true reorg_ok=true asp301_ok=true

  check_accepted_streams_blocking || blocking_ok=false
  run_portable_sockets_rpc_reorg || reorg_ok=false

  run_verify_asp301_all || true
  asp301_ok=$ASP301_ALL_OK

  local overall
  if [ "$blocking_ok" = true ] && [ "$reorg_ok" = true ] && [ "$asp301_ok" = true ]; then
    overall=0
  else
    overall=1
  fi

  PORTABLE_SOCKETS_OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  ACCEPTED_STREAMS_BLOCKING_OK=$blocking_ok
  RPC_REORG_PORTABLE_OK=$reorg_ok
  return "$overall"
}

# --- Epic 6.3 (pebble rus-fe7): onboarding parity gate -------------------------
# Verifies that invariant-amendment-guard is wired cleanly:
#   1. scripts/gates/check_invariant_amendment.py exists (non-empty file).
#   2. .pre-commit-config.yaml wires id: invariant-amendment-guard referencing
#      scripts/gates/check_invariant_amendment.py (ignoring comments).
#   3. docs/the-gates.md exists and mentions invariant-amendment-guard.
# Implemented in python3 stdlib only (nix/gate.nix does not ship PyYAML/awk).
check_amendment_guard_wired() {
  if ! python3 - <<'PYEOF'
import re
import sys
from pathlib import Path

wrapper = Path("scripts/gates/check_invariant_amendment.py")
pre_commit = Path(".pre-commit-config.yaml")
gates_doc = Path("docs/the-gates.md")

errors = []

if not wrapper.is_file() or wrapper.stat().st_size == 0:
    errors.append("scripts/gates/check_invariant_amendment.py is missing or empty")

if not pre_commit.is_file():
    errors.append(".pre-commit-config.yaml is missing")
else:
    in_guard_hook = False
    found_hook = False
    found_entry = False
    for raw in pre_commit.read_text(encoding="utf-8").splitlines():
        line = raw.split("#", 1)[0]
        if not line.strip():
            continue
        if re.match(r"^\s*-\s+id:\s*invariant-amendment-guard\s*$", line):
            in_guard_hook = True
            found_hook = True
            continue
        if in_guard_hook:
            if re.match(r"^\s*-\s+(id|repo)\s*:", line):
                in_guard_hook = False
                continue
            m_entry = re.match(r"^\s*entry\s*:\s*(.+?)\s*$", line)
            if m_entry and "scripts/gates/check_invariant_amendment.py" in m_entry.group(1):
                found_entry = True
    if not found_hook:
        errors.append(".pre-commit-config.yaml does not wire id: invariant-amendment-guard")
    elif not found_entry:
        errors.append(".pre-commit-config.yaml invariant-amendment-guard hook does not reference scripts/gates/check_invariant_amendment.py")

if not gates_doc.is_file():
    errors.append("docs/the-gates.md is missing")
elif "invariant-amendment-guard" not in gates_doc.read_text(encoding="utf-8"):
    errors.append("docs/the-gates.md does not mention invariant-amendment-guard")

if errors:
    for err in errors:
        print(f"onboarding gate: {err}", file=sys.stderr)
    sys.exit(1)
sys.exit(0)
PYEOF
  then
    return 1
  fi
  return 0
}

run_onboarding() {
  local amendment_guard_wired=true
  check_amendment_guard_wired || amendment_guard_wired=false

  local overall
  if [ "$amendment_guard_wired" = true ]; then
    overall=0
  else
    overall=1
  fi

  ONBOARDING_OK=$([ "$overall" -eq 0 ] && echo true || echo false)
  AMENDMENT_GUARD_WIRED=$amendment_guard_wired
  return "$overall"
}

case "$MODE" in
  all)
    status=0
    run_all_checks || status=$?
    printf '{"ok":%s,"purity_ok":%s,"invariant_independent_ok":%s,"lean_ok":%s,"no_sorry_ok":%s,"emitter_ok":%s,"mutation_ok":%s,"cargo_ok":%s}\n' \
      "$OK" "$PURITY_OK" "$INVARIANT_OK" "$LEAN_OK" "$NO_SORRY_OK" "$EMITTER_OK" "$MUTATION_OK" "$CARGO_OK"
    exit "$status"
    ;;
  --verify-core-model)
    status=0
    run_all_checks || status=$?
    printf '{"ok":%s,"purity_ok":%s,"lean_ok":%s,"no_sorry_ok":%s,"emitter_ok":%s,"mutation_ok":%s,"cargo_ok":%s}\n' \
      "$OK" "$PURITY_OK" "$LEAN_OK" "$NO_SORRY_OK" "$EMITTER_OK" "$MUTATION_OK" "$CARGO_OK"
    exit "$status"
    ;;
  --verify-watcher)
    status=0
    run_verify_watcher || status=$?
    printf '{"ok":%s,"extend_ok":%s,"crash_resume_ok":%s,"reorg_cascade_ok":%s,"proof_envelope_ok":%s,"checkpoint_ok":%s,"sqlite_cascade_ok":%s}\n' \
      "$WATCHER_OK" "$EXTEND_OK" "$CRASH_RESUME_OK" "$REORG_CASCADE_OK" "$PROOF_ENVELOPE_OK" "$CHECKPOINT_OK" "$SQLITE_CASCADE_OK"
    exit "$status"
    ;;
  --verify-adapters)
    status=0
    run_verify_adapters || status=$?
    printf '{"ok":%s,"rusqlite_ok":%s,"mpt_proof_ok":%s,"rpc_chunking_ok":%s,"rpc_reorg_ok":%s}\n' \
      "$ADAPTERS_OK" "$RUSQLITE_OK" "$MPT_PROOF_OK" "$RPC_CHUNKING_OK" "$RPC_REORG_OK"
    exit "$status"
    ;;
  --verify-cli-conformance)
    status=0
    run_verify_cli_conformance || status=$?
    printf '{"ok":%s,"lean_rust_conformance_ok":%s,"http_logs_ok":%s,"http_proof_ok":%s,"cli_checkpoint_ok":%s,"lazy_index_ok":%s}\n' \
      "$CLI_CONFORMANCE_OK" "$LEAN_RUST_CONFORMANCE_OK" "$HTTP_LOGS_OK" "$HTTP_PROOF_OK" "$CLI_CHECKPOINT_OK" "$LAZY_INDEX_OK"
    exit "$status"
    ;;
  --verify-live-rpc)
    status=0
    run_verify_live_rpc || status=$?
    printf '{"ok":%s,"chunked_rpc_ok":%s,"receipt_mpt_verified":%s,"multi_contract_reorg_cascade_ok":%s,"active_poll_live_http_ok":%s}\n' \
      "$LIVE_RPC_OK" "$CHUNKED_RPC_OK" "$RECEIPT_MPT_VERIFIED" "$MULTI_CONTRACT_REORG_CASCADE_OK" "$ACTIVE_POLL_LIVE_HTTP_OK"
    exit "$status"
    ;;
  --verify-readme-asp301)
    status=0
    run_verify_readme_asp301 || status=$?
    printf '{"ok":%s,"readme_complete":%s,"zero_prod_unwrap_expect":%s}\n' \
      "$README_ASP301_OK" "$README_COMPLETE_OK" "$ZERO_PROD_UNWRAP_EXPECT_OK"
    exit "$status"
    ;;
  --verify-asp301-all)
    status=0
    run_verify_asp301_all || status=$?
    printf '{"ok":%s,"raw_event_row_refactored":%s,"zero_watcher_unwrap_expect_panic":%s,"trailing_newlines_ok":%s}\n' \
      "$ASP301_ALL_OK" "$RAW_EVENT_ROW_REFACTORED_OK" "$ZERO_WATCHER_UNWRAP_EXPECT_PANIC_OK" "$TRAILING_NEWLINES_OK"
    exit "$status"
    ;;
  --verify-portable-sockets)
    status=0
    run_verify_portable_sockets || status=$?
    printf '{"ok":%s,"accepted_streams_blocking_ok":%s,"rpc_reorg_ok":%s}\n' \
      "$PORTABLE_SOCKETS_OK" "$ACCEPTED_STREAMS_BLOCKING_OK" "$RPC_REORG_PORTABLE_OK"
    exit "$status"
    ;;
  --verify-portable-gate)
    status=0
    run_verify_portable_gate || status=$?
    printf '{"ok":%s,"mutation_ok":%s,"no_gnu_sed_in_gate":%s}\n' \
      "$PORTABLE_GATE_OK" "$MUTATION_OK" "$NO_GNU_SED_IN_GATE_OK"
    exit "$status"
    ;;
  onboarding)
    status=0
    run_onboarding || status=$?
    printf '{"ok":%s,"amendment_guard_wired":%s}\n' \
      "$ONBOARDING_OK" "$AMENDMENT_GUARD_WIRED"
    exit "$status"
    ;;
  *)
    echo "Unknown gate mode: $MODE" >&2
    exit 2
    ;;
esac
