#!/bin/sh
# Packed-install test for the npm packages. Nothing is published.
# usage: scripts/npm-packed-test.sh [runner-binary]
#   or TMUXEDO_RUNNER_BIN=/path/to/tmuxedo-runner scripts/npm-packed-test.sh
#
# Packs the platform package for this machine and the @tmuxedo/runner launcher
# with scripts/npm-pack.sh, installs both tarballs into a fresh prefix and
# checks that:
#   1. `tmuxedo-runner --version` through the launcher runs the platform binary;
#   2. self-update refuses under npm (needs a real binary; skipped for the stub);
#   3. the launcher without its platform package fails with a clear message.
# Without a binary argument a stub shell script stands in, so the packaging and
# launcher are tested without a Rust build. Set TMPDIR to put the work area
# somewhere other than /tmp.
set -eu
here="$(cd "$(dirname "$0")/.." && pwd)"
bin="${1:-${TMUXEDO_RUNNER_BIN:-}}"

case "$(node -p 'process.platform + "-" + process.arch')" in
  linux-x64) key=linux-x86_64 ;;
  linux-arm64) key=linux-aarch64 ;;
  darwin-x64) key=darwin-x86_64 ;;
  darwin-arm64) key=darwin-aarch64 ;;
  *) echo "npm-packed-test: no runner build for this platform; skipped"; exit 0 ;;
esac
plat="$(node -p 'process.platform + "-" + process.arch')"

work="$(mktemp -d)"
trap 'rm -rf "${work:?}"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir "$work/dist"
if [ -n "$bin" ]; then
  stub=0
  real="$bin"
else
  stub=1
  real="$work/stub"
  printf '#!/bin/sh\necho "tmuxedo-runner 0.0.1-stub"\n' > "$real"
fi
for k in linux-x86_64 linux-aarch64 darwin-x86_64 darwin-aarch64; do
  cp "$real" "$work/dist/tmuxedo-runner-$k"
  chmod 755 "$work/dist/tmuxedo-runner-$k"
done

sh "$here/scripts/npm-pack.sh" v0.0.1 "$work/dist" "$work/out" > /dev/null
launcher="$(ls "$work"/out/tmuxedo-runner-0.0.1.tgz)"
platpkg="$(ls "$work"/out/tmuxedo-runner-"$plat"-0.0.1.tgz)"

export npm_config_audit=false npm_config_fund=false npm_config_update_notifier=false
export npm_config_cache="$work/npm-cache"

# 1. both tarballs installed together
mkdir "$work/ok"
(cd "$work/ok" && npm init -y > /dev/null && npm install --no-package-lock "$platpkg" "$launcher" > "$work/ok.log" 2>&1) \
  || { cat "$work/ok.log" >&2; fail "npm install of the packed tarballs"; }
out="$(cd "$work/ok" && npx --no-install tmuxedo-runner --version)" || fail "launcher did not run"
if [ "$stub" = 1 ]; then
  [ "$out" = "tmuxedo-runner 0.0.1-stub" ] || fail "launcher output: $out"
else
  echo "$out" | grep -q tmuxedo-runner || fail "launcher output: $out"
fi
out="$(cd "$work/ok" && npx --no-install tmuxedo --version)" || fail "tmuxedo alias did not run"
echo "ok: launcher runs the platform binary ($out)"

# 2. self-update is off under npm
if [ "$stub" = 0 ]; then
  set +e
  err="$(cd "$work/ok" && npx --no-install tmuxedo-runner update --server http://127.0.0.1:9 2>&1)"
  code=$?
  set -e
  [ "$code" -ne 0 ] || fail "update succeeded under npm"
  echo "$err" | grep -q 'npm update -g @tmuxedo/runner' || fail "update did not point at npm: $err"
  echo "ok: update refuses and points at npm"
  ver="$(cd "$work/ok" && npx --no-install tmuxedo-runner version --json)" || fail "version --json did not run"
  echo "$ver" | grep -q '"selfUpdate":"npm"' || fail "version --json does not report selfUpdate npm: $ver"
  echo "ok: version --json reports selfUpdate npm"
else
  echo "skip: update refusal needs a real binary (set TMUXEDO_RUNNER_BIN)"
fi

# 3. launcher without its platform package
mkdir "$work/missing"
(cd "$work/missing" && npm init -y > /dev/null && npm install --no-package-lock --omit=optional "$launcher" > "$work/missing.log" 2>&1) \
  || { cat "$work/missing.log" >&2; fail "npm install of the launcher alone"; }
[ ! -d "$work/missing/node_modules/@tmuxedo/runner-$plat" ] || fail "platform package was installed"
set +e
err="$(cd "$work/missing" && npx --no-install tmuxedo-runner --version 2>&1)"
code=$?
set -e
[ "$code" -ne 0 ] || fail "launcher succeeded without a platform package"
echo "$err" | grep -q "@tmuxedo/runner-$plat is not installed" || fail "unclear error: $err"
echo "ok: missing platform package gives a clear error"
echo "npm-packed-test: all checks passed"
