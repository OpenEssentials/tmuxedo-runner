import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import {
  decodePreviewFrame, encodePreviewFrame, isTmuxedoCookieName, parsePreviewPorts, parsePreviewRunnerFrame, previewExtended, previewIdOfHost, previewName, previewOrigin, previewPlace,
  PREVIEW_ACK_EVERY, PREVIEW_MAX_MS, PREVIEW_MAX_PAYLOAD, PREVIEW_MAX_RESPONSE_BYTES, PREVIEW_MAX_STREAMS, PREVIEW_RATE, PREVIEW_STEP_MS, PREVIEW_WINDOW,
} from '../src/preview.js';
import { mintPreviewCookie, mintPreviewTicket, verifyPreviewCookie, verifyPreviewTicket } from '../src/preview-ticket.js';
import { mintFileTicket, verifyFileTicket } from '../src/file-ticket.js';
import { parseRunnerFrame } from '../src/frames.js';

const fx = JSON.parse(readFileSync(new URL('../fixtures/preview.json', import.meta.url), 'utf8'));
const SECRET = 'preview-test-secret-0123456789abcdef0123456789';
const enc = (s: string) => new TextEncoder().encode(s);
const hex = (u: Uint8Array) => Buffer.from(u).toString('hex');

describe('PREVIEW frames (fixtures/preview.json)', () => {
  it('limits match the fixture', () => {
    expect(fx.limits).toEqual({
      maxPayload: PREVIEW_MAX_PAYLOAD, window: PREVIEW_WINDOW, ackEvery: PREVIEW_ACK_EVERY,
      maxStreams: PREVIEW_MAX_STREAMS, rate: PREVIEW_RATE, maxResponseBytes: PREVIEW_MAX_RESPONSE_BYTES,
    });
  });
  it('encodes and decodes the golden frames', () => {
    for (const f of fx.frames) {
      expect(hex(encodePreviewFrame({ stream: f.stream, session: f.session, offset: f.offset, payload: enc(f.payload) }))).toBe(f.hex);
      const d = decodePreviewFrame(Buffer.from(f.hex, 'hex'));
      expect(d && { stream: d.stream, session: d.session, offset: d.offset, payload: new TextDecoder().decode(d.payload) }).toEqual({ stream: f.stream, session: f.session, offset: f.offset, payload: f.payload });
    }
  });
  it('refuses the bad ones', () => {
    for (const b of fx.bad) expect(decodePreviewFrame(Buffer.from(b.hex, 'hex')), b.why).toBeNull();
  });
  it('refuses an oversized payload both ways', () => {
    expect(() => encodePreviewFrame({ stream: 1, session: 'w1:p1', offset: 0, payload: new Uint8Array(PREVIEW_MAX_PAYLOAD + 1) })).toThrow();
    const ok = encodePreviewFrame({ stream: 1, session: 'w1:p1', offset: 0, payload: new Uint8Array(PREVIEW_MAX_PAYLOAD) });
    const big = new Uint8Array(ok.length + 1);
    big.set(ok);
    expect(decodePreviewFrame(big)).toBeNull();
  });
});

describe('preview text frames', () => {
  it('parses the valid runner frames', () => {
    for (const f of fx.text.valid) {
      if (f.t === 'preview_open') continue; // gateway → runner
      const p = parseRunnerFrame(JSON.stringify(f));
      expect(p.ok, f.t).toBe(true);
      if (p.ok) expect(p.frame).toEqual(f);
    }
  });
  it('refuses the invalid ones', () => {
    for (const f of fx.text.invalidRunner) expect(parsePreviewRunnerFrame(f)).toBeNull();
  });
  it('an unknown end reason or open code is read as the safe one', () => {
    expect(parsePreviewRunnerFrame({ t: 'preview_end', stream: 3, reason: 'weird' })).toEqual({ t: 'preview_end', stream: 3, reason: 'error' });
    expect(parsePreviewRunnerFrame({ t: 'preview_opened', stream: 3, ok: false, code: 'x' })).toEqual({ t: 'preview_opened', stream: 3, ok: false, code: 'connect_failed' });
  });
  it('names: never empty, printable, at most 40', () => {
    expect(previewName('', 8080)).toBe('port 8080');
    expect(previewName('a\u0007b', 1)).toBe('ab');
    expect(previewName('x'.repeat(99), 1)).toHaveLength(40);
  });
  it('preview_ports keeps only well-formed entries', () => {
    expect(parsePreviewPorts({ t: 'preview_ports', ports: [{ session: 'w1:p1', port: 5173, name: 'dev' }, { session: 'w1:p1', port: 0 }, null] }))
      .toEqual([{ session: 'w1:p1', port: 5173, name: 'dev' }]);
    expect(parsePreviewPorts({ t: 'preview_ports' })).toBeNull();
  });
  it('place and asked ride along, checked', () => {
    expect(parsePreviewPorts({ t: 'preview_ports', ports: [{ session: 'w1:p1', port: 5173, name: 'dev', place: 'shop', asked: true }] }))
      .toEqual([{ session: 'w1:p1', port: 5173, name: 'dev', place: 'shop', asked: true }]);
    // A control character is dropped; a long or empty place and a non-true asked are left out.
    expect(parsePreviewRunnerFrame({ t: 'preview_available', session: 'w1:p1', port: 80, name: 'x', place: 'a\u0007b', asked: 'yes' }))
      .toEqual({ t: 'preview_available', session: 'w1:p1', port: 80, name: 'x', place: 'ab' });
    expect(previewPlace('x'.repeat(65))).toBeUndefined();
    expect(previewPlace('  ')).toBeUndefined();
    expect(previewPlace(3)).toBeUndefined();
  });
});

describe('preview hosts', () => {
  it('reads the id of p-<id>.<domain> only', () => {
    expect(previewIdOfHost('p-abc123def0.tmuxedo.page', 'tmuxedo.page')).toBe('abc123def0');
    expect(previewIdOfHost('P-ABC123DEF0.TMUXEDO.PAGE', 'tmuxedo.page')).toBe('abc123def0');
    expect(previewIdOfHost('p-abc123def0.preview.localhost:3400', 'preview.localhost:3400')).toBe('abc123def0');
    for (const h of ['tmuxedo.page', 'p-abc.tmuxedo.page', 'x.p-abc123def0.tmuxedo.page', 'p-abc123def0.tmuxedo.page.evil.com', 'p-abc123def0.evil.page', 'p-abc123def0.tmuxedo.page:443', 'p-abc123def0.xtmuxedo.page', '', undefined]) {
      expect(previewIdOfHost(h, 'tmuxedo.page'), String(h)).toBeNull();
    }
  });
  it('builds the origin', () => {
    expect(previewOrigin('abc123def0', 'tmuxedo.page')).toBe('https://p-abc123def0.tmuxedo.page');
    expect(() => previewOrigin('../x', 'tmuxedo.page')).toThrow();
  });
  it('tmuxedo cookie names', () => {
    for (const n of ['tmuxedo_session', '__Host-tmuxedo_preview', 'tmuxedo_preview', '__Secure-tmuxedo_x', 'aimux_session', 'TMUXEDO_MFA']) expect(isTmuxedoCookieName(n), n).toBe(true);
    for (const n of ['sid', 'vite', 'my_tmuxedo']) expect(isTmuxedoCookieName(n), n).toBe(false);
  });
});

describe('lifetime (D-PS3)', () => {
  const t0 = Date.UTC(2026, 10, 7);
  it('+3 h steps up to 24 h after creation', () => {
    expect(previewExtended(t0, t0 + 3 * 3600_000, t0)).toBe(t0 + 6 * 3600_000);
    expect(previewExtended(t0, t0 + 22 * 3600_000, t0)).toBe(t0 + PREVIEW_MAX_MS);
    expect(previewExtended(t0, t0 + PREVIEW_MAX_MS, t0)).toBeNull();
    // An expired preview extended later counts from now, still capped.
    expect(previewExtended(t0, t0 + 3600_000, t0 + 2 * 3600_000)).toBe(t0 + 2 * 3600_000 + PREVIEW_STEP_MS);
  });
});

describe('preview tickets and cookies', () => {
  const now = new Date(Date.UTC(2026, 10, 7, 12));
  it('round-trips and refuses tampering, other audiences and the clock', () => {
    const t = mintPreviewTicket({ pid: 'abc123def0', sub: 'u1', jti: 'j'.repeat(20), now }, SECRET);
    const ok = verifyPreviewTicket(t, SECRET, now);
    expect(ok.ok && ok.claims).toMatchObject({ pid: 'abc123def0', sub: 'u1', aud: 'tmuxedo-preview' });
    expect(verifyPreviewTicket(t, SECRET, new Date(now.getTime() + 70_000))).toEqual({ ok: false, reason: 'expired' });
    expect(verifyPreviewTicket(t.slice(0, -2) + 'AA', SECRET, now).ok).toBe(false);
    expect(verifyPreviewTicket(t, SECRET.replace('0', '1'), now)).toEqual({ ok: false, reason: 'bad_signature' });
    // A cookie is not a ticket, a ticket is not a cookie, a file ticket is neither.
    const c = mintPreviewCookie({ pid: 'abc123def0', sub: 'u1', exp: Math.floor(now.getTime() / 1000) + 3600, now }, SECRET);
    expect(verifyPreviewTicket(c, SECRET, now).ok).toBe(false);
    expect(verifyPreviewCookie(t, SECRET, now).ok).toBe(false);
    expect(verifyPreviewCookie(c, SECRET, now).ok).toBe(true);
    const f = mintFileTicket({ op: 'download', sub: 'u1', sid: 's', mid: 'm', project: 'p', dir: 'outbox', name: 'a.txt', now }, SECRET);
    expect(verifyPreviewTicket(f, SECRET, now).ok).toBe(false);
    expect(verifyFileTicket(t, SECRET, now).ok).toBe(false);
  });
  it('never lives longer than 60 s and never throws on junk', () => {
    const t = mintPreviewTicket({ pid: 'abc123def0', sub: 'u1', jti: 'j'.repeat(20), now, ttlSeconds: 3600 }, SECRET);
    const v = verifyPreviewTicket(t, SECRET, now);
    expect(v.ok && v.claims.exp - v.claims.iat).toBe(60);
    for (const junk of ['', 'pt1..', 'pt1.!!!.x', 'pt1.' + 'a'.repeat(5000) + '.x', null, undefined]) expect(verifyPreviewTicket(junk, SECRET, now).ok).toBe(false);
  });
});
