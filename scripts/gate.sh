#!/usr/bin/env bash
set -euo pipefail

MODE="${1:-all}"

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

run_lean() {
  (cd lean && lake build) >&2
}

run_cargo() {
  cargo test --offline >&2
}

case "$MODE" in
  all)
    check_core_purity
    run_lean
    run_cargo
    echo '{"ok":true,"steps.core_purity.ok":true,"steps.lean_build.ok":true,"steps.cargo_test.ok":true,"passed":3,"failed":0}'
    ;;
  --verify-core-model)
    check_core_purity
    run_lean
    run_cargo
    echo '{"ok":true,"purity_ok":true,"lean_ok":true,"cargo_ok":true}'
    ;;
  *)
    echo "Unknown gate mode: $MODE" >&2
    exit 2
    ;;
esac
