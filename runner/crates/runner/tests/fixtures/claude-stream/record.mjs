// Re-record session.ndjson from a real Claude session (see README.md).
//   mkdir -p /tmp/rec3554/work && node record.mjs /tmp/rec3554/raw.ndjson
//   python3 -I scrub.py /tmp/rec3554/raw.ndjson session.ndjson
// A loopback proxy in front of api.anthropic.com answers the first two
// /v1/messages calls with 529 so the CLI writes real `api_retry` lines; every
// other request is forwarded untouched (the CLI's own sign-in passes through).
import http from 'node:http';
import https from 'node:https';
import fs from 'node:fs';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const WORK = '/tmp/rec3554/work'; // scrub.py rewrites this path
const PORT = 18554;
const FAILS = 2;

let failed = 0;
const proxy = http.createServer((req, res) => {
  const chunks = [];
  req.on('data', (c) => chunks.push(c));
  req.on('end', () => {
    if (req.method === 'POST' && req.url.startsWith('/v1/messages') && !req.url.includes('count_tokens') && failed < FAILS) {
      failed++;
      res.writeHead(529, { 'content-type': 'application/json' });
      return res.end(JSON.stringify({ type: 'error', error: { type: 'overloaded_error', message: 'Overloaded' } }));
    }
    const up = https.request(
      { host: 'api.anthropic.com', path: req.url, method: req.method, headers: { ...req.headers, host: 'api.anthropic.com' } },
      (r) => {
        const rl = Object.keys(r.headers).filter((k) => k.startsWith('anthropic-ratelimit-unified-'));
        if (rl.length) console.error('rate-limit headers:', rl.join(' '));
        res.writeHead(r.statusCode, r.headers);
        r.pipe(res);
      },
    );
    up.on('error', (e) => { res.writeHead(502); res.end(String(e)); });
    up.end(Buffer.concat(chunks));
  });
});

const turns = [
  "Do these in order. 1) Run this exact Bash command in the foreground (not in the background), with timeout 120000: python3 -c 'import time; time.sleep(45); print(1)' 2) You must call the Agent tool (subagent_type general-purpose, run_in_background false) to have a helper run `echo helper-ran` with Bash and report its output. 3) Reply with one short line saying both finished.",
  '/compact',
  'Reply with the single word: bye',
];

// The runner's own flags (src/chat/claude.rs) plus hook events; user settings,
// plugins and MCP servers are left out so the init line shows only the
// fixture's failing hook and its one broken MCP server.
const args = [
  '-p', '--input-format', 'stream-json', '--output-format', 'stream-json', '--verbose',
  '--include-partial-messages', '--include-hook-events', '--model', 'sonnet',
  '--settings', path.join(here, 'record-settings.json'), '--setting-sources', 'project',
  '--strict-mcp-config', '--mcp-config', path.join(here, 'record-mcp.json'),
  '--permission-mode', 'bypassPermissions', '--no-session-persistence',
];

proxy.listen(PORT, '127.0.0.1', () => {
  fs.mkdirSync(WORK, { recursive: true });
  const out = fs.createWriteStream(process.argv[2] ?? '/tmp/rec3554/raw.ndjson');
  const c = spawn(process.env.CLAUDE_BIN ?? 'claude', args, {
    cwd: WORK,
    env: { ...process.env, ANTHROPIC_BASE_URL: `http://127.0.0.1:${PORT}` },
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  let i = 0;
  let buf = '';
  const send = () => c.stdin.write(JSON.stringify({ type: 'user', message: { role: 'user', content: [{ type: 'text', text: turns[i++] }] } }) + '\n');
  c.stdout.on('data', (d) => {
    out.write(d);
    buf += d;
    let n;
    while ((n = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, n);
      buf = buf.slice(n + 1);
      let v;
      try { v = JSON.parse(line); } catch { continue; }
      if (v.type === 'result') (i < turns.length ? send() : c.stdin.end());
    }
  });
  c.on('exit', (code) => { console.error('claude exited', code); out.end(); proxy.close(); });
  send();
});
