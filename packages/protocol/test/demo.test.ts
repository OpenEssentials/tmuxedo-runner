import { describe, expect, it } from 'vitest';
import { createHmac } from 'node:crypto';
import { DEMO_CLAIM_MAX, mintTicket, verifyTicket } from '../src/ticket.js';
import { DEMO_PANES, DEMO_PROFILES, DEMO_SCENARIO_PROFILES, demoAgentPanes, demoHello, demoProfile, demoTopology, type DemoProfile } from '../src/demo.js';
import { parseRunnerFrame } from '../src/frames.js';

const S = 'x'.repeat(48);
const now = new Date('2026-10-04T12:00:00Z');

describe('ticket demo claim', () => {
  it('round-trips and is absent by default', () => {
    const r = verifyTicket(mintTicket({ sub: 'u', sid: 's', mid: 'm', scope: 'observe', demo: ['m'], now }, S), S, now);
    expect(r.ok && r.claims.demo).toEqual(['m']);
    const plain = verifyTicket(mintTicket({ sub: 'u', sid: 's', scope: 'observe', now }, S), S, now);
    expect(plain.ok && 'demo' in plain.claims).toBe(false);
  });

  it('caps the list when minting', () => {
    const r = verifyTicket(mintTicket({ sub: 'u', sid: 's', scope: 'observe', demo: ['a', 'b', 'c', 'd', 'e', 'f'], now }, S), S, now);
    expect(r.ok && r.claims.demo).toHaveLength(DEMO_CLAIM_MAX);
  });

  it('refuses a signed but malformed demo claim', () => {
    const iat = Math.floor(now.getTime() / 1000);
    for (const demo of ['m', [1], [''], Array(DEMO_CLAIM_MAX + 1).fill('m')]) {
      const body = Buffer.from(JSON.stringify({ sub: 'u', sid: 's', scope: 'observe', demo, aud: 'tmuxedo-gw', iat, exp: iat + 60 })).toString('base64url');
      const mac = createHmac('sha256', S).update(`t1.${body}`).digest('base64url');
      expect(verifyTicket(`t1.${body}.${mac}`, S, now)).toEqual({ ok: false, reason: 'malformed' });
    }
  });
});

describe('ticket demoProfiles claim', () => {
  const iat = Math.floor(now.getTime() / 1000);
  const signed = (claims: object) => {
    const body = Buffer.from(JSON.stringify({ sub: 'u', sid: 's', scope: 'observe', aud: 'tmuxedo-gw', iat, exp: iat + 60, ...claims })).toString('base64url');
    return `t1.${body}.${createHmac('sha256', S).update(`t1.${body}`).digest('base64url')}`;
  };

  it('round-trips, keeps only ids in demo, and is absent without profiles', () => {
    const r = verifyTicket(mintTicket({ sub: 'u', sid: 's', scope: 'observe', demo: ['a', 'b'], demoProfiles: { a: 'studio', b: null, z: 'laptop' }, now }, S), S, now);
    expect(r.ok && r.claims.demoProfiles).toEqual({ a: 'studio' });
    const none = verifyTicket(mintTicket({ sub: 'u', sid: 's', scope: 'observe', demo: ['a'], demoProfiles: { a: null }, now }, S), S, now);
    expect(none.ok && 'demoProfiles' in none.claims).toBe(false);
  });

  it('an old ticket without the claim still verifies (missing entry = review)', () => {
    const r = verifyTicket(signed({ demo: ['m'] }), S, now);
    expect(r.ok && r.claims.demo).toEqual(['m']);
    expect(r.ok && r.claims.demoProfiles).toBeUndefined();
    expect(demoProfile(r.ok ? r.claims.demoProfiles?.m : undefined).key).toBe('review');
  });

  it('refuses a malformed claim', () => {
    for (const bad of [{ demoProfiles: { m: 'studio' } }, { demo: ['m'], demoProfiles: { x: 'studio' } }, { demo: ['m'], demoProfiles: { m: 3 } }, { demo: ['m'], demoProfiles: ['studio'] }, { demo: ['m'], demoProfiles: { m: 'x'.repeat(33) } }]) {
      expect(verifyTicket(signed(bad), S, now)).toEqual({ ok: false, reason: 'malformed' });
    }
  });
});

describe('ticket demo claim integrity (review account isolation)', () => {
  const mint = (extra: object = {}) => mintTicket({ sub: 'review-a', sid: 's', mid: 'dmA', scope: 'control', demo: ['dmA'], demoProfiles: { dmA: 'studio' }, now, ...extra }, S);
  const reencode = (t: string, change: (c: Record<string, unknown>) => Record<string, unknown>) => {
    const [v, body, mac] = t.split('.');
    const claims = JSON.parse(Buffer.from(body!, 'base64url').toString('utf8')) as Record<string, unknown>;
    return `${v}.${Buffer.from(JSON.stringify(change(claims))).toString('base64url')}.${mac}`;
  };

  it('a ticket signed with any other secret is refused (forged)', () => {
    expect(verifyTicket(mint(), 'y'.repeat(48), now)).toEqual({ ok: false, reason: 'bad_signature' });
  });

  it('naming another machine, adding one, or changing the holder breaks the signature', () => {
    const t = mint();
    for (const change of [
      (c: Record<string, unknown>) => ({ ...c, demo: ['realMachine'], mid: 'realMachine' }),
      (c: Record<string, unknown>) => ({ ...c, demo: ['dmA', 'dmB'] }),
      (c: Record<string, unknown>) => ({ ...c, demoProfiles: { dmA: 'devbox' } }),
      (c: Record<string, unknown>) => ({ ...c, sub: 'real-user' }),
      (c: Record<string, unknown>) => { const { demo: _d, demoProfiles: _p, ...rest } = c; return rest; },
    ]) expect(verifyTicket(reencode(t, change), S, now)).toEqual({ ok: false, reason: 'bad_signature' });
  });

  it('expires like every ticket', () => {
    const t = mint();
    expect(verifyTicket(t, S, new Date(now.getTime() + 61 * 60_000)).ok).toBe(false);
    expect(verifyTicket(t, S, now).ok).toBe(true);
  });

  it('a demo claim never rides on a share ticket (mint and verify)', () => {
    expect(() => mintTicket({ sub: 'u', sid: 's', mid: 'm', scope: 'observe', demo: ['m'], share: { id: 'sh', pane: 'w1:p1', owner: 'o', until: Math.floor(now.getTime() / 1000) + 60 }, now }, S)).toThrow();
    const iat = Math.floor(now.getTime() / 1000);
    const body = Buffer.from(JSON.stringify({ sub: 'u', sid: 's', mid: 'm', scope: 'observe', demo: ['m'], share: { id: 'sh', pane: 'w1:p1', owner: 'o', until: iat + 60 }, aud: 'tmuxedo-gw', iat, exp: iat + 60 })).toString('base64url');
    const mac = createHmac('sha256', S).update(`t1.${body}`).digest('base64url');
    expect(verifyTicket(`t1.${body}.${mac}`, S, now)).toEqual({ ok: false, reason: 'malformed' });
  });

  it('profiles can only describe machines the claim names (mint drops the rest)', () => {
    const r = verifyTicket(mint({ demoProfiles: { dmA: 'studio', realMachine: 'devbox' } }), S, now);
    expect(r.ok && r.claims.demoProfiles).toEqual({ dmA: 'studio' });
    expect(r.ok && r.claims.demo).toEqual(['dmA']);
  });
});

describe('demo profiles', () => {
  it('unknown keys fall back to review', () => {
    expect(demoProfile(undefined).key).toBe('review');
    expect(demoProfile('nope').key).toBe('review');
    expect(demoProfile('toString').key).toBe('review');
    expect(demoProfile('devbox').key).toBe('devbox');
  });

  it('showcase: three machines, driftwood workspace, several agents over two tabs, every state and one codex', () => {
    const keys = DEMO_SCENARIO_PROFILES.showcase;
    expect(keys).toEqual(['studio', 'devbox', 'laptop']);
    const profiles: DemoProfile[] = keys.map((k) => DEMO_PROFILES[k]);
    expect(profiles.map((p) => [p.os, p.arch])).toEqual([['macos', 'aarch64'], ['linux', 'x86_64'], ['macos', 'aarch64']]);
    expect(profiles.map((p) => p.demoLook)).toEqual([null, 'hosted', null]);
    expect(profiles.map((p) => demoAgentPanes(p).length)).toEqual([3, 2, 2]);
    const starts = new Set(profiles.flatMap((p) => demoAgentPanes(p).map((x) => x.agent!.start)));
    expect([...starts].sort()).toEqual(['blocked', 'done', 'working']);
    expect(demoAgentPanes(DEMO_PROFILES.devbox).map((p) => p.agent!.kind)).toContain('codex');
    for (const p of profiles) {
      expect(p.workspace).toBe('driftwood');
      expect(p.tabs.length).toBeGreaterThanOrEqual(2);
      const t = demoTopology(p, 1, (id) => ({ kind: p.panes.find((x) => x.id === id)!.agent!.kind, status: 'working', since: now.toISOString(), source: 'reported' }));
      expect(parseRunnerFrame(JSON.stringify(t)).ok).toBe(true);
      // Every pane sits in exactly one tab's layout, and in the tab it says.
      const inLayout = (l: (typeof t.tabs)[number]['layout']): string[] => ('pane' in l ? [l.pane] : [...inLayout(l.a), ...inLayout(l.b)]);
      for (const tab of t.tabs) for (const id of inLayout(tab.layout)) expect(t.panes.find((x) => x.id === id)!.tabId).toBe(tab.id);
      expect(t.tabs.flatMap((x) => inLayout(x.layout)).sort()).toEqual(t.panes.map((x) => x.id).sort());
      expect(t.panes.filter((x) => x.agent).length).toBe(demoAgentPanes(p).length);
      const hello = parseRunnerFrame(JSON.stringify({ t: 'hello', v: 1, runner: demoHello(p, now.toISOString()) }));
      expect(hello.ok && hello.frame.t === 'hello' && hello.frame.runner.hostname).toBe(p.hostname);
    }
  });
});

describe('demo topology', () => {
  it('is a valid runner topology with two tabs and a split', () => {
    const t = demoTopology(demoProfile('review'), 3, { kind: 'claude', status: 'idle', since: now.toISOString(), source: 'reported' });
    const p = parseRunnerFrame(JSON.stringify(t));
    expect(p.ok).toBe(true);
    expect(t.tabs).toHaveLength(2);
    expect(t.tabs[0]!.layout).toMatchObject({ dir: 'h', a: { pane: DEMO_PANES.shell }, b: { pane: DEMO_PANES.agent } });
    expect(t.panes.map((x) => x.id)).toEqual([DEMO_PANES.shell, DEMO_PANES.agent, DEMO_PANES.notes]);
  });

  it('hello parses and lists glance', () => {
    const p = parseRunnerFrame(JSON.stringify({ t: 'hello', v: 1, runner: demoHello(demoProfile('review'), now.toISOString()) }));
    expect(p.ok && p.frame.t === 'hello' && p.frame.runner.features).toEqual(['glance']);
  });
});
