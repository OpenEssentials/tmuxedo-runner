#!/bin/sh
# A resource-compiler STAND-IN for type-checking the Tauri shell from Linux (windows.md §20):
#
#   RC_x86_64_pc_windows_gnu=$PWD/tools/rc-check-only.sh cargo check --target x86_64-pc-windows-gnu
#
# Tauri's build step compiles the icon and manifest resource with windres, which this host
# does not have. `cargo check` never links, so an empty object is enough to check the Rust.
# NEVER use it to build: the binary would have no icon and no manifest. Builds run on Windows.
case "$1" in
  -V) echo "GNU windres (tmuxedo check-only stand-in)"; exit 0 ;;
esac
out=
while [ $# -gt 0 ]; do
  case "$1" in
    --output) out="$2"; shift ;;
  esac
  shift
done
[ -n "$out" ] || { echo "rc-check-only: no --output" >&2; exit 1; }
: > "$out"
