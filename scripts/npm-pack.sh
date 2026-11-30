#!/bin/sh
# Pack the npm packages for one release from its built binaries.
# usage: scripts/npm-pack.sh <tag> <dist-dir> <out-dir>
#   e.g. scripts/npm-pack.sh v0.1.0 dist npm-out
#
# <dist-dir> holds the release binaries (tmuxedo-runner-linux-x86_64, ...),
# the same files the GitHub Release publishes; nothing is rebuilt. Writes one
# tarball per package to <out-dir> and <out-dir>/publish-order.txt: the four
# platform packages first, then the @tmuxedo/runner launcher, the order they
# must be published (and approved) in so the launcher never points at a
# missing package. Every package gets the tag's version without its `v`.
set -eu
tag="${1:?release tag, e.g. v0.1.0}"
dist="${2:?dir with the release binaries}"
out="${3:?output dir}"
version="${tag#v}"
if ! printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'; then
  echo "npm-pack: tag $tag is not v<semver>" >&2
  exit 2
fi

here="$(cd "$(dirname "$0")/.." && pwd)"
dist="$(cd "$dist" && pwd)"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "${work:?}"' EXIT
: > "$out/publish-order.txt"

# npm platform (os-cpu) -> release binary key
for pair in linux-x64:linux-x86_64 linux-arm64:linux-aarch64 \
            darwin-x64:darwin-x86_64 darwin-arm64:darwin-aarch64; do
  plat="${pair%%:*}"
  key="${pair#*:}"
  os="${plat%-*}"
  cpu="${plat#*-}"
  bin="$dist/tmuxedo-runner-$key"
  [ -f "$bin" ] || { echo "npm-pack: missing $bin" >&2; exit 1; }
  d="$work/runner-$plat"
  mkdir -p "$d/bin"
  sed -e "s/OS-CPU/$plat/g" -e "s/\"OS\"/\"$os\"/" -e "s/\"CPU\"/\"$cpu\"/" \
    -e "s/for OS CPU/for $os $cpu/" "$here/npm/platform/package.json" > "$d/package.json"
  sed -e "s/OS-CPU/$plat/g" -e "s/for OS CPU/for $os $cpu/" \
    "$here/npm/platform/README.md" > "$d/README.md"
  cp "$here/LICENSE" "$d/LICENSE"
  cp "$bin" "$d/bin/tmuxedo-runner"
  chmod 755 "$d/bin/tmuxedo-runner"
done

d="$work/runner"
mkdir -p "$d/bin"
cp "$here/npm/runner/package.json" "$here/npm/runner/README.md" "$here/LICENSE" "$d/"
cp "$here/npm/runner/bin/tmuxedo.js" "$d/bin/tmuxedo.js"
chmod 755 "$d/bin/tmuxedo.js"

# Versions: every package, and the launcher's optionalDependencies, exactly.
for pj in "$work"/*/package.json; do
  node -e '
    const fs = require("fs"); const [f, v] = process.argv.slice(1);
    const p = JSON.parse(fs.readFileSync(f, "utf8"));
    p.version = v;
    for (const k of Object.keys(p.optionalDependencies || {})) p.optionalDependencies[k] = v;
    fs.writeFileSync(f, JSON.stringify(p, null, 2) + "\n");
  ' "$pj" "$version"
done

for name in runner-linux-x64 runner-linux-arm64 runner-darwin-x64 runner-darwin-arm64 runner; do
  file="$(cd "$work/$name" && npm pack --silent --pack-destination "$out")"
  echo "@tmuxedo/$name $version $file" >> "$out/publish-order.txt"
done
cat "$out/publish-order.txt"
