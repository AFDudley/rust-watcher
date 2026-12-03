#!/usr/bin/env python3
"""Thin pre-commit wrapper delegating invariant amendment checks to exophial.

Delegates strictly to ``exophial gate check-amendment --repo <root>`` with
zero duplicated amendment logic. See ``docs/the-gates.md``.
"""
from __future__ import annotations

import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]


def main(argv: list[str] | None = None) -> int:
    """Run ``exophial gate check-amendment --repo <root>`` and return its status."""
    extra = list(sys.argv[1:] if argv is None else argv)
    cmd = ["exophial", "gate", "check-amendment"]
    if "--repo" not in extra:
        cmd.extend(["--repo", str(REPO_ROOT)])
    cmd.extend(extra)
    try:
        completed = subprocess.run(cmd, check=False)
    except FileNotFoundError as exc:
        print(
            f"check_invariant_amendment: 'exophial' executable not found on PATH: {exc}",
            file=sys.stderr,
        )
        return 1
    return completed.returncode


if __name__ == "__main__":
    raise SystemExit(main())
