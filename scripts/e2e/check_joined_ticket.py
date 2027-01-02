#!/usr/bin/env python3
"""Issue #108: does a node keep its `joined_ticket` when it saves its record?

The node holds its own copy of the record, and puts the whole of it back every
time something in it changes. The ticket a guest joined with is in that copy
from the start, so it has to still be there after a save.

So: join a session, rename it on the host, which makes the guest's node save,
and look at the ticket in the guest's record before and after.

Run: python3 scripts/e2e/check_joined_ticket.py
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from driver import BINARY, Harness, orphans_after, p2pmux_pids, session_store_dirs_for  # noqa: E402

# Longer than the node's peer-scan interval, which saves the record too.
WATCH_SECONDS = 25


def session_files(home: Path) -> list[Path]:
    """Every session record in this sandbox HOME, on either platform's path."""
    found: list[Path] = []
    for root in session_store_dirs_for(home):
        if root.is_dir():
            found.extend(sorted(root.glob("*.json")))
    return found


def main() -> int:
    baseline = p2pmux_pids()
    failures = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failures
        if not ok:
            failures += 1
        print(f"  {'PASS' if ok else 'FAIL'}  {name}" + (f"  -- {detail}" if detail else ""))

    with Harness("joined-ticket") as harness:
        _, ticket = harness.create_room("jthost")
        guest_home = harness.home / "guest-jtguest"
        harness.join_room("jtguest", ticket)
        records = session_files(guest_home)
        check("the guest wrote a record", len(records) == 1,
              f"found {[str(r) for r in records]}")
        if len(records) != 1:
            return 1

        def record() -> dict:
            return json.loads(records[0].read_text())

        check("with the ticket it joined with", record().get("joined_ticket") == ticket)

        renamed = subprocess.run(
            [str(BINARY), "rename", "jthost", "jtrenamed"],
            env={**os.environ, "HOME": str(harness.home), "P2PMUX_TELEMETRY": "0"},
            capture_output=True, text=True, timeout=20,
        )
        check("the host renames the session", renamed.returncode == 0, renamed.stderr.strip())
        deadline = time.time() + 20
        while time.time() < deadline and not record()["name"].startswith("jtrenamed"):
            time.sleep(0.2)
        check("and the guest saves the new name", record()["name"].startswith("jtrenamed"),
              record()["name"])

        kept = True
        for _ in range(WATCH_SECONDS):
            kept = kept and record().get("joined_ticket") == ticket
            time.sleep(1.0)
        check("the ticket is still there", kept)

    leaked = orphans_after(baseline)
    if leaked:
        print(f"leaked p2pmux pids {sorted(leaked)}")
        failures += 1
    print(f"joined ticket: {'PASS' if failures == 0 else f'FAIL ({failures})'}")
    return 0 if failures == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
