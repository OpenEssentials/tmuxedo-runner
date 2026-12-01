#!/usr/bin/env python3
"""Scrub a recorded claude stream-json file for committing: python3 -I scrub.py raw.ndjson out.ndjson

Replaces the recorder's paths, home, user id, socket and thinking signatures,
then refuses to write if anything that looks like a credential or a personal
address is left. Everything else stays byte-for-byte as the CLI wrote it."""
import json, os, re, sys

src, dst = sys.argv[1], sys.argv[2]
REPL = [
    (re.compile(r"/tmp/rec3554/work"), "/work/project"),
    (re.compile(r"-tmp-rec3554-work"), "-work-project"),
    (re.compile(r"/tmp/rec3554"), "/work"),
    (re.compile(r"/tmp/claude-\d+"), "/tmp/claude-1000"),
    (re.compile(r"/home/[A-Za-z0-9_.-]+"), "/home/user"),
    (re.compile(r"/run/user/\d+/cc-socks/\d+\.sock"), "/run/user/1000/cc-socks/1.sock"),
]
# Generic leaks only. The recorder's own hosts and accounts are not written here (this file is
# published, so naming them would publish them): they come from SCRUB_PRIVATE_PATTERNS, the
# operator patterns the publication gate reads (oss/tmuxedo-runner/scripts/scrub.py), one
# "<gate> <regex>" per line; "path:" lines are for file paths and are skipped here.
GENERIC = [r"sk-ant-", r"Bearer ", r"claude@", r"/home/(?!user\b)", r"ANTHROPIC_API_KEY=", r"oauth"]
PRIVATE = [
    l.strip().partition(" ")[2].strip()
    for l in os.environ.get("SCRUB_PRIVATE_PATTERNS", "").splitlines()
    if l.strip() and not l.strip().startswith(("#", "path:")) and l.strip().partition(" ")[2].strip()
]
if not PRIVATE:
    print("note: SCRUB_PRIVATE_PATTERNS is unset; checking generic leaks only", file=sys.stderr)
BAD = re.compile("|".join(f"(?:{r})" for r in GENERIC + PRIVATE), re.I)


# API message ids are not secrets, but they are high-entropy, so gitleaks' generic-api-key rule
# flags them in the exported tree. Each distinct id gets a stable placeholder, so lines that
# shared an id still do.
MSG_IDS: dict[str, str] = {}


def msg_id(v):
    return MSG_IDS.setdefault(v, f"msg_scrubbed_{len(MSG_IDS) + 1}")


def walk(x):
    if isinstance(x, dict):
        return {
            k: (
                "<scrubbed>" if k == "signature" and isinstance(v, str)
                else msg_id(v) if k == "api_message_id" and isinstance(v, str)
                else walk(v)
            )
            for k, v in x.items()
        }
    if isinstance(x, list):
        return [walk(v) for v in x]
    if isinstance(x, str):
        for r, s in REPL:
            x = r.sub(s, x)
    return x


out = []
for n, line in enumerate(open(src, encoding="utf-8"), 1):
    if not line.strip():
        continue
    s = json.dumps(walk(json.loads(line)), ensure_ascii=False, separators=(",", ":"))
    if BAD.search(s):
        sys.exit(f"line {n}: still holds something private: {BAD.search(s).group(0)!r}")
    out.append(s)
open(dst, "w", encoding="utf-8").write("\n".join(out) + "\n")
print(f"{len(out)} lines -> {dst}")
