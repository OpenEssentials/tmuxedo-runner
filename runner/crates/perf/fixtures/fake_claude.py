"""A stand-in for Claude Code while it works, for the perf harness (crates/perf).

Draws what an Ink TUI repaints while an agent works: every 100 ms the
spinner region (status line, prompt box, footer) is erased and redrawn in
place and the title's spinner glyph changes; every ~2 s a few lines of tool
output scroll in above it. Run with `idle` as the argument to draw the idle
prompt once and then print nothing (an agent waiting for the person).
"""

import os
import sys
import time

SPIN = "·✢✳✶✻✽"
COLS = 80


def box(lines):
    top = "╭" + "─" * (COLS - 2) + "╮"
    bot = "╰" + "─" * (COLS - 2) + "╯"
    body = ["│ " + l.ljust(COLS - 4)[: COLS - 4] + " │" for l in lines]
    return [top] + body + [bot]


def region(i, secs):
    s = SPIN[i % len(SPIN)]
    return [
        f"{s} Thinking… ({secs}s · ↑ {i * 7 % 9000} tokens · esc to interrupt)",
        "",
    ] + box(["> "]) + ["  ? for shortcuts"]


def main():
    out = os.fdopen(sys.stdout.fileno(), "wb", buffering=0)
    if len(sys.argv) > 1 and sys.argv[1] == "idle":
        out.write(("\r\n".join(box(["> "]) + ["  ? for shortcuts"])).encode())
        while True:
            time.sleep(3600)
    start = time.monotonic()
    prev = 0
    i = 0
    while True:
        secs = int(time.monotonic() - start)
        buf = ""
        if prev:
            buf += "\r" + "\x1b[1A\x1b[2K" * (prev - 1) + "\x1b[2K"
        if i % 20 == 0:
            buf += "".join(f"⏺ Bash(cargo test -p crate case_{i}_{n})\r\n  ⎿  ok {n}\r\n" for n in range(3))
        buf += f"\x1b]0;{SPIN[i % len(SPIN)]} Claude Code\x07"
        lines = region(i, secs)
        buf += "\x1b[?2026h" + "\r\n".join(lines) + "\x1b[?2026l"
        prev = len(lines)
        out.write(buf.encode())
        i += 1
        time.sleep(0.1)


main()
