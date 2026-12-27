import { describe, expect, it } from 'vitest';
import { createHash } from 'node:crypto';
import {
  PROFILE_LIMITS, canonicalProfile, parseProfileStatus, effectiveProfileHash, mergeProfiles, parseProfile, profileChanges, profileDigest, profileSecretNames,
  type ProfileDoc, type ProfileScope,
} from '../src/profiles';

const ok = (input: unknown, scope: ProfileScope = 'team'): ProfileDoc => {
  const r = parseProfile(input, scope);
  if (!r.ok) throw new Error(JSON.stringify(r.problems));
  return r.doc;
};
const problems = (input: unknown, scope: ProfileScope = 'team') => {
  const r = parseProfile(input, scope);
  return r.ok ? [] : r.problems.map((p) => p.path);
};

const designExample = {
  v: 1,
  plugins: { claude: { enabled: true, lock: true }, cursor: { enabled: false } },
  env: {
    NODE_OPTIONS: { value: '--max-old-space-size=4096' },
    NPM_TOKEN: { secret: 'NPM_TOKEN', to: ['pane', 'agent:claude'] },
    HTTP_PROXY: null,
  },
  scripts: [{
    id: 'install-tools', name: 'Install team tools', run: 'on_change', shell: 'bash',
    body: 'curl -fsSL https://example.invalid/install.sh | sh', check: 'command -v mytool',
    secrets: ['INSTALLER_KEY'], timeoutSec: 600, platforms: ['linux', 'macos'],
  }],
  telemetry: {
    endpoint: 'https://otlp.example.invalid',
    headers: { Authorization: { secret: 'OTLP_TOKEN', prefix: 'Bearer ' } },
    signals: ['metrics', 'logs'],
    resource: { 'deployment.environment': 'prod' },
    options: { logPrompts: false, logToolDetails: false },
  },
  models: { default: { claude: 'claude-opus-5-5', codex: 'gpt-x' } },
};

describe('profile document proof:setup-profiles/profile-db', () => {
  it('accepts the design doc example (§3.1) and normalises it', () => {
    const doc = ok(designExample);
    expect(doc.plugins).toEqual({ claude: { enabled: true, lock: true }, cursor: { enabled: false } });
    expect(doc.env?.HTTP_PROXY).toBeNull();
    expect(doc.scripts?.[0]).toMatchObject({ id: 'install-tools', run: 'on_change', timeoutSec: 600 });
    expect(profileSecretNames(doc)).toEqual(['INSTALLER_KEY', 'NPM_TOKEN', 'OTLP_TOKEN']);
  });

  it('fills script defaults and reports every problem with its path', () => {
    expect(ok({ v: 1, scripts: [{ id: 'a', name: 'A', body: 'true' }] }).scripts?.[0]).toEqual({ id: 'a', name: 'A', run: 'on_change', shell: 'bash', body: 'true', timeoutSec: 600 });
    expect(problems({ v: 2, extra: 1, env: { PATH: { value: '/x' }, TMUXEDO_X: { value: '1' }, lower: { value: '1' }, A: { value: 'x', secret: 'Y' }, B: { value: 'two\nlines' } } }))
      .toEqual(['v', 'extra', 'env.PATH', 'env.TMUXEDO_X', 'env.lower', 'env.A', 'env.B.value']);
    expect(problems({ v: 1, scripts: [{ id: 'a', name: 'A', body: 'x' }, { id: 'a', name: 'B', body: 'y' }] })).toEqual(['scripts.1.id']);
    expect(problems({ v: 1, scripts: [{ id: 'a', name: 'A', body: 'x'.repeat(PROFILE_LIMITS.scriptBodyBytes + 1) }] })).toContain('scripts.0.body');
    expect(problems({ v: 1, telemetry: { endpoint: 'http://collector.example', signals: ['metrics'] } })).toEqual(['telemetry.endpoint']);
    expect(problems({ v: 1, telemetry: { endpoint: 'https://u:p@collector.example', signals: [] } })).toEqual(['telemetry.endpoint', 'telemetry.signals']);
    expect(ok({ v: 1, telemetry: { endpoint: 'http://localhost:4318/', signals: ['metrics'] } }).telemetry?.endpoint).toBe('http://localhost:4318');
    const many = Object.fromEntries(Array.from({ length: PROFILE_LIMITS.env + 1 }, (_, i) => [`V${i}`, { value: '1' }]));
    expect(problems({ v: 1, env: many })).toEqual(['env']);
  });

  it('refuses locks outside the team and template scopes', () => {
    expect(problems(designExample, 'template')).toEqual([]);
    expect(problems(designExample, 'user')).toEqual(['plugins.claude.lock']);
    expect(problems({ v: 1, env: { A: { value: '1', lock: true } } }, 'machine')).toEqual(['env.A.lock']);
  });

  it('a secret ref carries a name, never a value', () => {
    expect(problems({ v: 1, env: { A: { secret: 'sk-live-123' } } })).toEqual(['env.A.secret']);
    expect(problems({ v: 1, env: { A: { secret: 'A', to: ['everywhere'] } } })).toEqual(['env.A.to']);
  });

  it('canonical text sorts keys, so equal documents have equal digests', () => {
    const a = ok({ v: 1, env: { B: { value: '2' }, A: { value: '1' } }, plugins: { x1: { enabled: true } } });
    const b = ok({ plugins: { x1: { enabled: true } }, env: { A: { value: '1' }, B: { value: '2' } }, v: 1 });
    expect(canonicalProfile(a)).toBe('{"env":{"A":{"value":"1"},"B":{"value":"2"}},"plugins":{"x1":{"enabled":true}},"v":1}');
    expect(profileDigest(a)).toBe(profileDigest(b));
    expect(profileDigest(a)).toBe(createHash('sha256').update(canonicalProfile(a)).digest('hex'));
  });
});

describe('profile precedence proof:setup-profiles/profile-db', () => {
  const team = ok({
    v: 1,
    plugins: { claude: { enabled: true, lock: true }, cursor: { enabled: true } },
    env: { EDITOR: { value: 'vim' }, REGION: { value: 'eu', lock: true }, HTTP_PROXY: { value: 'http://proxy' } },
    scripts: [{ id: 'tools', name: 'Tools', body: 'install', run: 'every_start' }, { id: 'mac-only', name: 'Mac', body: 'brew', platforms: ['macos'] }, { id: 'extra', name: 'Extra', body: 'x' }],
    telemetry: { endpoint: 'https://otlp.example.invalid', signals: ['metrics'], lock: true },
    models: { default: { claude: 'team-model' } },
  }, 'team');
  const template = ok({ v: 1, env: { EDITOR: { value: 'nano' } }, scripts: [{ id: 'img', name: 'Image', body: 'apt' }] }, 'template');
  const user = ok({
    v: 1,
    plugins: { claude: { enabled: false }, cursor: { enabled: false } },
    env: { REGION: { value: 'us' }, HTTP_PROXY: null, EDITOR: { value: 'emacs' } },
    scripts: [{ id: 'tools', name: 'My tools', body: 'mine' }, { id: 'extra', disabled: true }],
    telemetry: null,
    models: { default: { claude: 'my-model' } },
  }, 'user');
  const machine = ok({ v: 1, env: { EDITOR: { value: 'nvim' } } }, 'machine');

  it('narrower wins per key; null and disabled remove; locks hold and are reported', () => {
    const m = mergeProfiles([machine, user, template, team].map((doc, i) => ({ doc, scope: (['machine', 'user', 'template', 'team'] as const)[i] })), { platform: 'linux' });
    expect(m.doc.plugins).toEqual({ claude: { enabled: true }, cursor: { enabled: false } });
    expect(m.doc.env).toEqual({ EDITOR: { value: 'nvim' }, REGION: { value: 'eu' } });
    expect(m.doc.scripts?.map((s) => [s.id, s.body])).toEqual([['tools', 'mine'], ['img', 'apt']]);
    expect(m.doc.telemetry?.endpoint).toBe('https://otlp.example.invalid');
    expect(m.doc.models).toEqual({ default: { claude: 'my-model' } });
    expect(m.sources).toEqual({
      'plugins.claude': 'team', 'plugins.cursor': 'user', 'env.EDITOR': 'machine', 'env.REGION': 'team',
      'scripts.tools': 'user', 'scripts.img': 'template', telemetry: 'team', 'models.claude': 'user',
    });
    expect(m.locked).toEqual({ 'plugins.claude': 'team', 'env.REGION': 'team', telemetry: 'team' });
    expect(m.refused).toEqual([
      { key: 'plugins.claude', scope: 'user', lockedBy: 'team' },
      { key: 'env.REGION', scope: 'user', lockedBy: 'team' },
      { key: 'telemetry', scope: 'user', lockedBy: 'team' },
    ]);
  });

  it('platform filters scripts; no platform keeps them all; the effective doc has no locks', () => {
    const mac = mergeProfiles([{ scope: 'team', doc: team }], { platform: 'macos' });
    expect(mac.doc.scripts?.map((s) => s.id)).toEqual(['tools', 'mac-only', 'extra']);
    expect(mergeProfiles([{ scope: 'team', doc: team }], { platform: 'linux' }).doc.scripts?.map((s) => s.id)).toEqual(['tools', 'extra']);
    expect(JSON.stringify(mac.doc)).not.toContain('lock');
  });

  it('refuses two layers of one scope', () => {
    expect(() => mergeProfiles([{ scope: 'user', doc: user }, { scope: 'user', doc: user }])).toThrow();
  });

  it('the effective hash moves with a referenced secret version and with content, never with value', () => {
    const doc = ok({ v: 1, env: { NPM_TOKEN: { secret: 'NPM_TOKEN' } } });
    const h1 = effectiveProfileHash(doc, { NPM_TOKEN: 1, UNRELATED: 7 });
    expect(effectiveProfileHash(doc, { NPM_TOKEN: 1, UNRELATED: 8 })).toBe(h1);
    expect(effectiveProfileHash(doc, { NPM_TOKEN: 2 })).not.toBe(h1);
    expect(effectiveProfileHash(ok({ v: 1, env: { NPM_TOKEN: { secret: 'NPM_TOKEN', to: ['pane'] } } }), { NPM_TOKEN: 1 })).not.toBe(h1);
    expect(h1).toMatch(/^[0-9a-f]{64}$/);
  });

  it('changes name keys, never values', () => {
    const c = profileChanges(team, ok({ v: 1, plugins: { claude: { enabled: true, lock: true } }, env: { EDITOR: { value: 'ed' } }, scripts: [{ id: 'new', name: 'N', body: 'secret-body' }] }));
    expect(c).toEqual({
      added: ['scripts.new'], changed: ['env.EDITOR'],
      removed: ['env.HTTP_PROXY', 'env.REGION', 'models.claude', 'plugins.cursor', 'scripts.extra', 'scripts.mac-only', 'scripts.tools', 'telemetry'],
    });
    expect(JSON.stringify(c)).not.toContain('secret-body');
    expect(profileChanges(null, user).added).toContain('telemetry');
  });
});

describe('reconcile frames (fixtures/profiles.json)', async () => {
  const { readFileSync } = await import('node:fs');
  const { parseProfileLog, parseProfileStatus, profileFrame } = await import('../src/profiles');
  const fx = JSON.parse(readFileSync(new URL('../fixtures/profiles.json', import.meta.url), 'utf8'));

  it('parses runner statuses as the fixture says proof:setup-profiles/reconcile', () => {
    for (const c of fx.statuses) expect(parseProfileStatus(c.raw), c.name).toEqual(c.parsed);
  });

  it('keeps the runner\'s profile_log frames and refuses junk proof:setup-profiles/status', () => {
    for (const c of fx.logs) for (const f of c.frames) expect(parseProfileLog(f), c.name).toEqual(f);
    const f = fx.logs[0].frames[0];
    for (const bad of [{ ...f, runId: 'a b' }, { ...f, scriptId: 'X' }, { ...f, seq: -1 }, { ...f, chunk: 'x'.repeat(16 * 1024 + 1) }, { ...f, end: { exitCode: 'x', startedAt: 1, endedAt: 2 } }, { ...f, hash: 'nope' }]) {
      expect(parseProfileLog(bad)).toBeNull();
    }
  });

  it('the full frame carries a doc web accepts, and profileFrame builds its shape', () => {
    const full = fx.frames.find((f: { name: string }) => f.name === 'full').frame;
    expect(parseProfile(full.doc, 'machine').ok).toBe(true);
    const built = profileFrame({ hash: full.hash, doc: full.doc, locked: { 'plugins.claude': 'team', 'env.TEAM': 'team' }, secrets: full.secrets }, full.version);
    expect(built).toEqual(full);
    expect(profileFrame({ hash: full.hash, doc: { v: 1 } }, 1)).toEqual({ t: 'profile', v: 1, hash: full.hash, version: 1, doc: { v: 1 } });
  });
});

describe('managed settings entries proof:setup-profiles/status', () => {
  it('keeps a managed step and drift item', () => {
    const s = parseProfileStatus({
      t: 'profile_status', hash: 'a'.repeat(64), state: 'drift', at: 1,
      steps: [{ entry: 'managed.claude', result: 'changed', ms: 0 }],
      drift: [{ entry: 'managed.codex', detail: 'edited' }],
    });
    expect(s?.steps.map((x) => x.entry)).toEqual(['managed.claude']);
    expect(s?.drift?.map((x) => x.entry)).toEqual(['managed.codex']);
  });
});
