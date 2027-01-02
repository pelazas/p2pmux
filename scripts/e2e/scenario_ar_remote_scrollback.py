#!/usr/bin/env python3
"""Scenario AR: a guest scrolls back through a pane on another machine.

All the way to its first line, notch by notch, while the host prints. Then a copy from there, where
there is a clipboard a script can read. It is put back afterwards.
"""

from __future__ import annotations

import re
import subprocess
import sys
import time

from driver import Harness

LINES = 4000
LEFT_DOWN = 0
LEFT_DRAG = 32


def clipboard() -> str:
    if sys.platform != "darwin":
        return ""
    return subprocess.run(["pbpaste"], capture_output=True, text=True).stdout


def numbers(text: str) -> list[int]:
    return [int(match) for match in re.findall(r"LINE-(\d+)", text)]


def main() -> int:
    failures = 0

    def check(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failures
        failures += not ok
        print(f"  {'PASS' if ok else 'FAIL'}  {name}" + (f"  -- {detail}" if detail else ""))

    saved = clipboard()
    try:
        with Harness("ar-remote-scroll") as harness:
            host, ticket = harness.create_room("arscroll")
            host.run_in_shell(f"for i in $(seq 1 {LINES}); do echo LINE-$i; done")
            host.wait_for(f"LINE-{LINES}", timeout=30)
            guest = harness.join_room("guest", ticket)
            guest.wait_for(f"LINE-{LINES}", timeout=40)
            time.sleep(1.0)
            live = numbers(guest.snapshot())

            guest.wheel_up(20, 10, 2)
            time.sleep(1.0)
            check("a guest scrolls back", numbers(guest.snapshot())[0] == live[0] - 6)

            host.run_in_shell("while :; do echo more; sleep 0.1; done")
            reached = live[0]
            for _ in range(LINES // 30 + 10):
                guest.wheel_up(20, 10, 10, 0.005)
                shown = numbers(guest.snapshot())
                if not shown or shown[0] > reached:
                    break
                reached = shown[0]
            time.sleep(1.0)
            before = guest.snapshot()
            check("to the first line, while the host prints", numbers(before)[:1] == [1], str(reached))

            if sys.platform == "darwin":
                rows = [i for i, line in enumerate(before.split("\n")) if "LINE-" in line][2:6]
                guest._sgr_mouse(LEFT_DOWN, 2, rows[0] + 1)
                time.sleep(0.2)
                guest._sgr_mouse(LEFT_DRAG, 20, rows[-1] + 1)
                time.sleep(0.2)
                guest._sgr_mouse(LEFT_DOWN, 20, rows[-1] + 1, release=True)
                time.sleep(1.0)
                wanted = numbers("\n".join(before.split("\n")[rows[0] : rows[-1] + 1]))
                copied = numbers(clipboard())
                check("and copies from there", bool(wanted) and copied == wanted, f"{wanted} {copied}")

            guest.wheel_down(20, 10, LINES // 2, 0.003)
            time.sleep(1.0)
            check("and comes back to the live edge", "more" in guest.snapshot())
            check("nothing panicked", "panicked" not in guest.snapshot() + host.snapshot())
    finally:
        if sys.platform == "darwin":
            subprocess.run(["pbcopy"], input=saved, text=True, check=False)
    print(f"scenario AR: {'FAIL' if failures else 'PASS'}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
