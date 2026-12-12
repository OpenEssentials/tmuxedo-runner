import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import {
  DROP_DEFAULT_TTL_S, dropContext, dropMaskContext, dropProblems, newDropId, parsePrograms, runAnythingPrograms,
  sealDrop, sealKeyFingerprint, ttlLabel, validDropId, validProgram, type DropPolicy,
} from '../src/drop.js';
import { openWith } from '../src/seal.js';
import { parseRunnerFrame } from '../src/frames.js';

const f = JSON.parse(readFileSync(new URL('../fixtures/secrets.json', import.meta.url), 'utf8'));
const policy: DropPolicy = { name: 'OPENAI_API_KEY', target: { kind: 'pane', id: 'w1:p2' }, ttlSec: DROP_DEFAULT_TTL_S, uses: 'once', modes: ['exec'], programs: ['gh'] };
const VALUE = 'sk-test-0123456789abcdef';
const text = (b: Uint8Array | null) => (b ? new TextDecoder().decode(b) : null);

describe('secret drop seal (docs/design/secret-drop.md)', () => {
  it('seals the value with its policy to <machineId>|drop:<id> and a mask copy, never in clear proof:secret-drop/ui', () => {
    const id = newDropId();
    expect(validDropId(id)).toBe(true);
    const body = sealDrop(f.runnerPublic, 'm1', id, policy, VALUE);
    // Nothing in clear carries the value.
    const clear = JSON.stringify({ ...body, sealed: undefined, maskSealed: undefined });
    expect(clear).not.toContain(VALUE);
    expect(body).toMatchObject({ id, name: 'OPENAI_API_KEY', target: policy.target, ttlSec: 300, uses: 'once', modes: ['exec'], programs: ['gh'], publicKey: f.runnerPublic });
    // The drop opens under its own context only, with the policy inside (§9.5).
    const inner = JSON.parse(text(openWith(f.runnerPrivate, body.sealed, dropContext('m1', id)))!);
    expect(inner).toEqual({ v: 1, name: 'OPENAI_API_KEY', value: VALUE, target: { pane: 'w1:p2' }, uses: 'once', ttl_s: 300, modes: ['exec'], programs: ['gh'] });
    expect(openWith(f.runnerPrivate, body.sealed, dropContext('m2', id))).toBeNull();
    expect(openWith(f.runnerPrivate, body.sealed, dropContext('m1', newDropId()))).toBeNull();
    expect(openWith(f.runnerPrivate, body.sealed, dropMaskContext('m1', id))).toBeNull();
    // The mask copy holds name and value only, under the mask context (§4.1).
    expect(JSON.parse(text(openWith(f.runnerPrivate, body.maskSealed, dropMaskContext('m1', id)))!)).toEqual({ v: 1, name: 'OPENAI_API_KEY', value: VALUE });
    expect(openWith(f.runnerPrivate, body.maskSealed, dropContext('m1', id))).toBeNull();
  });

  it('a chat target seals as {chat}', () => {
    const body = sealDrop(f.runnerPublic, 'm1', 'd_abcdefgh', { ...policy, target: { kind: 'chat', id: 'chat-1' } }, VALUE);
    expect(JSON.parse(text(openWith(f.runnerPrivate, body.sealed, dropContext('m1', 'd_abcdefgh')))!).target).toEqual({ chat: 'chat-1' });
  });

  it('the fixture has the client-sealed drop and mask copy for the runner to check', () => {
    const names = f.vectors.map((v: { name: string }) => v.name);
    expect(names).toEqual(expect.arrayContaining(['drop-client', 'drop-mask-client']));
  });

  it('refuses over 8 KiB and a bad key', () => {
    expect(() => sealDrop(f.runnerPublic, 'm1', 'd_abcdefgh', policy, 'x'.repeat(8 * 1024 + 1))).toThrow('too_large');
    expect(() => sealDrop('nope', 'm1', 'd_abcdefgh', policy, VALUE)).toThrow();
  });

  it('checks name, value, TTL and programs before sealing', () => {
    expect(dropProblems(policy, VALUE)).toEqual({});
    expect(dropProblems({ ...policy, name: 'openai' }, VALUE).name).toBeTruthy();
    expect(dropProblems({ ...policy, name: '9KEY' }, VALUE).name).toBeTruthy();
    expect(dropProblems({ ...policy, name: 'K'.repeat(65) }, VALUE).name).toBeTruthy();
    expect(dropProblems(policy, 'short').value).toMatch(/at least 8/);
    expect(dropProblems(policy, 'x'.repeat(8193)).value).toMatch(/8 KiB/);
    expect(dropProblems({ ...policy, ttlSec: 61 * 60 }, VALUE).ttl).toBeTruthy();
    expect(dropProblems({ ...policy, ttlSec: 30 }, VALUE).ttl).toBeTruthy();
    expect(dropProblems({ ...policy, ttlSec: 3600 }, VALUE).ttl).toBeUndefined();
    expect(dropProblems({ ...policy, programs: Array.from({ length: 17 }, (_, i) => `p${i}`) }, VALUE).programs).toMatch(/16/);
    expect(dropProblems({ ...policy, programs: ['gh; rm -rf /'] }, VALUE).programs).toBeTruthy();
  });

  it('programs: names or absolute paths; shells and interpreters are flagged', () => {
    expect(parsePrograms(' gh, curl\n/usr/bin/gh gh ')).toEqual(['gh', 'curl', '/usr/bin/gh']);
    expect(validProgram('gh')).toBe(true);
    expect(validProgram('/opt/homebrew/bin/gh')).toBe(true);
    expect(validProgram('C:\\Tools\\gh.exe')).toBe(true);
    expect(validProgram('./gh')).toBe(false);
    expect(validProgram('$(whoami)')).toBe(false);
    expect(runAnythingPrograms(['gh', 'bash', '/usr/bin/python3.12', 'node', 'C:\\Windows\\cmd.exe', 'curl'])).toEqual(['bash', '/usr/bin/python3.12', 'node', 'C:\\Windows\\cmd.exe']);
  });

  it('fingerprints a runner key in four groups, and nothing else', () => {
    const fp = sealKeyFingerprint(f.runnerPublic)!;
    expect(fp).toMatch(/^[0-9a-f]{4}( [0-9a-f]{4}){3}$/);
    expect(sealKeyFingerprint(f.runnerPublic)).toBe(fp);
    expect(sealKeyFingerprint('nope')).toBeNull();
  });

  it('labels TTLs', () => {
    expect(ttlLabel(300)).toBe('5 min');
    expect(ttlLabel(3600)).toBe('1 h');
  });
});

describe('drop frames (fixtures/secrets.json, checked by the runner too)', () => {
  it('the drop frame carries the sealed policy beside the same clear one, and no value', () => {
    const drop = f.frames.gatewayToRunner.find((x: { t: string }) => x.t === 'drop');
    const inner = JSON.parse(text(openWith(f.runnerPrivate, drop.sealed, dropContext('m-fixture', drop.id)))!);
    expect({ name: inner.name, target: { kind: 'pane', id: inner.target.pane }, ttlSec: inner.ttl_s, uses: inner.uses, modes: inner.modes, programs: inner.programs })
      .toEqual({ name: drop.name, target: drop.target, ttlSec: drop.ttlSec, uses: drop.uses, modes: drop.modes, programs: drop.programs });
    expect(JSON.stringify(f.frames)).not.toContain(inner.value);
  });

  it('the gateway reads drop_ack and drop_ended from a runner proof:secret-drop/runner', () => {
    for (const fr of f.frames.runnerToGateway.filter((x: { t: string }) => x.t.startsWith('drop_'))) {
      const r = parseRunnerFrame(JSON.stringify(fr));
      expect(r).toEqual({ ok: true, frame: fr });
    }
    expect(parseRunnerFrame(JSON.stringify({ t: 'drop_ack', id: 'd_fixture123' }))).toMatchObject({ ok: false, reason: 'bad_drop_ack' });
    expect(parseRunnerFrame(JSON.stringify({ t: 'drop_ended', id: 'd_fixture123', reason: 'used', uses: -1 }))).toMatchObject({ ok: false });
  });
});
