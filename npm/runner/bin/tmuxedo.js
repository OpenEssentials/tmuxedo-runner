#!/usr/bin/env node
// Launcher for the tmuxedo runner. npm installs exactly one platform package
// (@tmuxedo/runner-<os>-<cpu>, an optional dependency limited by `os` and
// `cpu`); this finds its binary and runs it with the same arguments.
'use strict';

const { spawnSync } = require('node:child_process');
const path = require('node:path');

const SUPPORTED = ['linux-x64', 'linux-arm64', 'darwin-x64', 'darwin-arm64'];
const key = `${process.platform}-${process.arch}`;

function fail(msg) {
  process.stderr.write(`tmuxedo: ${msg}\n`);
  process.exit(1);
}

if (!SUPPORTED.includes(key)) {
  fail(
    `no runner build for ${key}. Supported platforms: ${SUPPORTED.join(', ')}.\n` +
      'See https://github.com/OpenEssentials/tmuxedo-runner for other ways to install.',
  );
}

const pkg = `@tmuxedo/runner-${key}`;
let bin;
try {
  bin = path.join(path.dirname(require.resolve(`${pkg}/package.json`)), 'bin', 'tmuxedo-runner');
} catch {
  fail(
    `${pkg} is not installed. It is an optional dependency of @tmuxedo/runner; ` +
      'reinstall without --no-optional / --omit=optional:\n  npm install -g @tmuxedo/runner',
  );
}

const r = spawnSync(bin, process.argv.slice(2), { stdio: 'inherit' });
if (r.error) fail(`could not run ${bin}: ${r.error.message}`);
if (r.signal) {
  process.kill(process.pid, r.signal);
} else {
  process.exit(r.status ?? 1);
}
