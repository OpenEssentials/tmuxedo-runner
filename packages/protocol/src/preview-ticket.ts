/**
 * Preview tickets and cookies (docs/protocol.md "Live previews").
 *
 *     ticket  pt1.<base64url(json)>.<base64url(hmac)>  audience tmuxedo-preview         ≤ 60 s, used once
 *     cookie  pc1.<base64url(json)>.<base64url(hmac)>  audience tmuxedo-preview-cookie  until the preview's latest end
 *
 * Same secret as attach tickets, with their own version tags and audiences,
 * so none of the verifiers accepts another's token. The ticket rides in the
 * URL fragment from web to the preview origin, which exchanges it for the
 * cookie; both name one preview (`pid`) and one user (`sub`).
 */
import { createHmac, timingSafeEqual } from 'node:crypto';
import { PREVIEW_ID } from './preview.js';

export const PREVIEW_TICKET_VERSION = 'pt1';
export const PREVIEW_TICKET_AUDIENCE = 'tmuxedo-preview';
export const PREVIEW_COOKIE_VERSION = 'pc1';
export const PREVIEW_COOKIE_AUDIENCE = 'tmuxedo-preview-cookie';
export const PREVIEW_TICKET_TTL_SECONDS = 60;
const SKEW_SECONDS = 5;
const MIN_SECRET_BYTES = 32;
/** A one-time ticket id. */
export const PREVIEW_JTI = /^[A-Za-z0-9_-]{16,64}$/;

export interface PreviewTicketClaims { pid: string; sub: string; jti: string; aud: typeof PREVIEW_TICKET_AUDIENCE; iat: number; exp: number }
export interface PreviewCookieClaims { pid: string; sub: string; aud: typeof PREVIEW_COOKIE_AUDIENCE; iat: number; exp: number }
export type PreviewTokenRefusal = 'malformed' | 'bad_signature' | 'wrong_audience' | 'expired' | 'not_yet_valid';

const isStr = (v: unknown, max = 128): v is string => typeof v === 'string' && v.length > 0 && v.length <= max;

function sign(version: string, body: string, secret: string): string {
  return createHmac('sha256', secret).update(`${version}.${body}`).digest('base64url');
}

function mint(version: string, claims: object, secret: string): string {
  if (Buffer.byteLength(secret, 'utf8') < MIN_SECRET_BYTES) throw new Error(`gateway ticket secret must be at least ${MIN_SECRET_BYTES} bytes`);
  const body = Buffer.from(JSON.stringify(claims), 'utf8').toString('base64url');
  return `${version}.${body}.${sign(version, body, secret)}`;
}

function open<T extends { aud: string; iat: number; exp: number }>(
  raw: string | null | undefined, version: string, audience: string, secret: string, now: Date, shape: (c: T) => boolean,
): { ok: true; claims: T } | { ok: false; reason: PreviewTokenRefusal } {
  const parts = (raw ?? '').trim().split('.');
  if (parts.length !== 3 || parts[0] !== version || !parts[1] || !parts[2] || parts[1].length > 2048) return { ok: false, reason: 'malformed' };
  const [, body, mac] = parts;
  const expected = Buffer.from(sign(version, body, secret), 'base64url');
  const presented = Buffer.from(mac, 'base64url');
  if (presented.length !== expected.length || !timingSafeEqual(presented, expected)) return { ok: false, reason: 'bad_signature' };
  let claims: T;
  try {
    claims = JSON.parse(Buffer.from(body, 'base64url').toString('utf8')) as T;
  } catch {
    return { ok: false, reason: 'malformed' };
  }
  if (!claims || typeof claims !== 'object' || typeof claims.iat !== 'number' || typeof claims.exp !== 'number' || !shape(claims)) return { ok: false, reason: 'malformed' };
  if (claims.aud !== audience) return { ok: false, reason: 'wrong_audience' };
  const t = Math.floor(now.getTime() / 1000);
  if (claims.iat > t + SKEW_SECONDS) return { ok: false, reason: 'not_yet_valid' };
  if (claims.exp + SKEW_SECONDS <= t) return { ok: false, reason: 'expired' };
  return { ok: true, claims };
}

export function mintPreviewTicket(input: { pid: string; sub: string; jti: string; now?: Date; ttlSeconds?: number }, secret: string): string {
  if (!PREVIEW_ID.test(input.pid) || !isStr(input.sub) || !PREVIEW_JTI.test(input.jti)) throw new RangeError('preview ticket claims are not valid');
  const iat = Math.floor((input.now ?? new Date()).getTime() / 1000);
  const ttl = Math.min(input.ttlSeconds ?? PREVIEW_TICKET_TTL_SECONDS, PREVIEW_TICKET_TTL_SECONDS);
  const claims: PreviewTicketClaims = { pid: input.pid, sub: input.sub, jti: input.jti, aud: PREVIEW_TICKET_AUDIENCE, iat, exp: iat + ttl };
  return mint(PREVIEW_TICKET_VERSION, claims, secret);
}

/** NEVER THROWS (runs on requests from the internet). */
export function verifyPreviewTicket(raw: string | null | undefined, secret: string, now: Date = new Date()) {
  return open<PreviewTicketClaims>(raw, PREVIEW_TICKET_VERSION, PREVIEW_TICKET_AUDIENCE, secret, now, (c) =>
    typeof c.pid === 'string' && PREVIEW_ID.test(c.pid) && isStr(c.sub) && typeof c.jti === 'string' && PREVIEW_JTI.test(c.jti) && c.exp - c.iat <= PREVIEW_TICKET_TTL_SECONDS);
}

export function mintPreviewCookie(input: { pid: string; sub: string; exp: number; now?: Date }, secret: string): string {
  if (!PREVIEW_ID.test(input.pid) || !isStr(input.sub) || !Number.isInteger(input.exp)) throw new RangeError('preview cookie claims are not valid');
  const iat = Math.floor((input.now ?? new Date()).getTime() / 1000);
  const claims: PreviewCookieClaims = { pid: input.pid, sub: input.sub, aud: PREVIEW_COOKIE_AUDIENCE, iat, exp: input.exp };
  return mint(PREVIEW_COOKIE_VERSION, claims, secret);
}

/** NEVER THROWS. */
export function verifyPreviewCookie(raw: string | null | undefined, secret: string, now: Date = new Date()) {
  return open<PreviewCookieClaims>(raw, PREVIEW_COOKIE_VERSION, PREVIEW_COOKIE_AUDIENCE, secret, now, (c) =>
    typeof c.pid === 'string' && PREVIEW_ID.test(c.pid) && isStr(c.sub));
}
