#!/usr/bin/env python3
"""Scenario AQ: scroll back, and copy, while the pane goes on printing.

What a scrolled-back pane shows is frozen, and the copy has to be of what is shown. It was read
from the live buffer instead, so it came back newer by every line printed since the scroll began.

Needs macOS, for a clipboard a script can read. Put back afterwards.
"""

from __future__ import annotations

import re
import subprocess
import sys
import time

from driver import Harness

WHEEL_UP = 64
LEFT_DOWN = 0
LEFT_DRAG = 32


def clipboard() -> str:
    return subprocess.run(["pbpaste"], capture_output=True, text=True).stdout


def numbers(text: str) -> list[int]:
    return [int(match) for match in re.findall(r"LINE-(\d+)", text)]


def main() -> int:
    if sys.platform != "darwin":
        print("scenario AQ: SKIP (no readable clipboard)")
        return 0
    saved = clipboard()
    try:
        with Harness("aq-copy") as harness:
            peer = harness.spawn("host", ["create", "--name", "host", "--session-name", "aqcopy"])
            peer.wait_ready(timeout=30)
            peer.run_in_shell("i=0; while :; do i=$((i+1)); echo LINE-$i; sleep 0.02; done")
            peer.wait_for("LINE-120", timeout=30)
            for _ in range(8):
                peer._sgr_mouse(WHEEL_UP, 10, 10)
                time.sleep(0.1)
            time.sleep(1.0)
            before = peer.snapshot()
            rows = [i for i, line in enumerate(before.split("\n")) if "LINE-" in line]
            first, last = rows[3], rows[6]
            peer._sgr_mouse(LEFT_DOWN, 2, first + 1)
            time.sleep(0.2)
            peer._sgr_mouse(LEFT_DRAG, 20, last + 1)
            time.sleep(0.2)
            peer._sgr_mouse(LEFT_DOWN, 20, last + 1, release=True)
            time.sleep(1.0)
            shown = numbers("\n".join(before.split("\n")[first : last + 1]))
            copied = numbers(clipboard())
            still = numbers(peer.snapshot()) == numbers(before)
            print(f"  {'PASS' if still else 'FAIL'}  the wheel scrolls a pane that is printing, and it stays put")
            ok = bool(shown) and copied == shown
            print(f"  {'PASS' if ok else 'FAIL'}  the copy is what was shown  -- {shown} copied {copied}")
            print(f"scenario AQ: {'PASS' if ok and still else 'FAIL'}")
            return 0 if ok and still else 1
    finally:
        subprocess.run(["pbcopy"], input=saved, text=True, check=False)


if __name__ == "__main__":
    sys.exit(main())
