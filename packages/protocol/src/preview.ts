/**
 * Live previews (docs/protocol.md "Live previews", design
 * previews-and-schedules.md §6.1): a dev server listening in a session,
 * opened privately on its own origin.
 *
 * Browser-safe: no node imports (the web's chip reads the constants and the
 * text frames). Tickets and cookies are in preview-ticket.ts.
 *
 * PREVIEW frame (binary kind 7), the pane-frame header reused:
 *
 *     kind 7 · flags 0 · req = stream (u32 ≥ 1) · id = session (pane id)
 *     · offset = byte offset of the payload in that direction · payload
 *
 * Both directions carry a stream's raw bytes; neither the gateway's relay
 * nor the runner parses them (the gateway builds the request itself).
 */

export const KIND_PREVIEW = 7;
/** Runner hello feature: it detects ports and serves `preview_open`. */
export const PREVIEW_FEATURE = 'preview';
/** Largest payload of one PREVIEW frame. */
export const PREVIEW_MAX_PAYLOAD = 256 * 1024;
/** Bytes a sender may have unacknowledged on one stream. */
export const PREVIEW_WINDOW = 1024 * 1024;
/** A receiver acknowledges at least this often. */
export const PREVIEW_ACK_EVERY = 256 * 1024;

/** Streams open at once per offered port (design §6.1). */
export const PREVIEW_MAX_STREAMS = 20;
/** New streams a second per offered port. */
export const PREVIEW_RATE = 100;
/** Bytes from the dev server per HTTP stream (50 MB). */
export const PREVIEW_MAX_RESPONSE_BYTES = 50_000_000;
/** A stream with no bytes either way this long is ended (`idle`); not WebSockets. */
export const PREVIEW_IDLE_MS = 120_000;

/** Lifetime (D-PS3): 3 h from Open, +3 h steps, at most 24 h after it was made. */
export const PREVIEW_TTL_MS = 3 * 3600_000;
export const PREVIEW_STEP_MS = 3 * 3600_000;
export const PREVIEW_MAX_MS = 24 * 3600_000;

/** A preview id: the subdomain is `p-<id>`. */
export const PREVIEW_ID = /^[a-z0-9]{10}$/;
/** A session (pane id) as the runner names it. */
export const PREVIEW_SESSION = /^[A-Za-z0-9_:.-]{1,64}$/;
/** The path the preview origin keeps for the ticket exchange; never sent to the dev server. */
export const PREVIEW_SESSION_PATH = '/__tmuxedo_preview/session';
/** The preview cookie: `__Host-` on https (host-only, Secure, Path=/), plain on an http test stack. */
export const PREVIEW_COOKIE_SECURE = '__Host-tmuxedo_preview';
export const PREVIEW_COOKIE_PLAIN = 'tmuxedo_preview';

export const PREVIEW_END_REASONS = ['closed', 'too_large', 'idle', 'gone', 'error'] as const;
export type PreviewEndReason = (typeof PREVIEW_END_REASONS)[number];
export const PREVIEW_OPEN_CODES = ['not_offered', 'too_many_streams', 'rate_limited', 'connect_failed'] as const;
export type PreviewOpenCode = (typeof PREVIEW_OPEN_CODES)[number];

/**
 * One offered port. `place`: the last part of the pane's folder (the
 * "project" Always/Ignore are kept for); `asked`: an agent in that pane asked
 * the person to look (`preview.ask`). Both optional (older runners omit them).
 */
export type PreviewPort = { session: string; port: number; name: string; place?: string; asked?: boolean };

export const validPort = (p: unknown): p is number => typeof p === 'number' && Number.isInteger(p) && p >= 1 && p <= 65535;
export const validSession = (s: unknown): s is string => typeof s === 'string' && PREVIEW_SESSION.test(s);
const validStream = (s: unknown): s is number => typeof s === 'number' && Number.isInteger(s) && s >= 1 && s <= 0xffffffff;
const validOffset = (o: unknown): o is number => typeof o === 'number' && Number.isSafeInteger(o) && o >= 0;

/** A process or script name as shown on the chip: printable, at most 40 characters, never empty. */
export function previewName(raw: unknown, port: number): string {
  const s = typeof raw === 'string' ? raw.replace(/[\u0000-\u001f\u007f]/g, '').trim().slice(0, 40) : '';
  return s || `port ${port}`;
}

/** A place (the pane's folder name) as the protocol allows it: printable, at most 64 characters; undefined otherwise. */
export function previewPlace(raw: unknown): string | undefined {
  if (typeof raw !== 'string') return undefined;
  const s = raw.replace(/[\u0000-\u001f\u007f]/g, '').trim();
  return s && s.length <= 64 ? s : undefined;
}

/** An offered port's fields, checked (the runner's frame or the gateway's list); null when invalid. */
export function previewPort(p: Record<string, unknown>): PreviewPort | null {
  if (!validSession(p.session) || !validPort(p.port)) return null;
  const out: PreviewPort = { session: p.session, port: p.port, name: previewName(p.name, p.port) };
  const place = previewPlace(p.place);
  if (place) out.place = place;
  if (p.asked === true) out.asked = true;
  return out;
}

/** The preview id a request's Host names, or null (any other host, or a malformed one). */
export function previewIdOfHost(host: string | undefined, domain: string): string | null {
  if (!host || !domain) return null;
  const h = host.trim().toLowerCase();
  const d = domain.trim().toLowerCase();
  const suffix = `.${d}`;
  if (!h.startsWith('p-') || !h.endsWith(suffix)) return null;
  const id = h.slice(2, h.length - suffix.length);
  return PREVIEW_ID.test(id) ? id : null;
}

/** The preview's origin: `<scheme>://p-<id>.<domain>`. */
export function previewOrigin(id: string, domain: string, scheme: 'https' | 'http' = 'https'): string {
  if (!PREVIEW_ID.test(id)) throw new RangeError('not a preview id');
  return `${scheme}://p-${id}.${domain.toLowerCase()}`;
}

/** The latest a preview made at `createdAt` may run to, and one +3 h step from `expiresAt`. */
export function previewExtended(createdAt: number, expiresAt: number, now = Date.now()): number | null {
  const max = createdAt + PREVIEW_MAX_MS;
  const from = Math.max(expiresAt, now);
  if (from >= max) return null;
  return Math.min(from + PREVIEW_STEP_MS, max);
}

/**
 * A cookie name the preview origin never passes on and never lets a dev
 * server set: tmuxedo's own (`tmuxedo…`, `aimux…`, with or without the
 * `__Host-` / `__Secure-` prefix), the preview cookie among them.
 */
export function isTmuxedoCookieName(name: string): boolean {
  const n = name.trim().toLowerCase().replace(/^__(host|secure)-/, '');
  return n.startsWith('tmuxedo') || n.startsWith('aimux');
}

// ── PREVIEW frames ────────────────────────────────────────────────────

export interface PreviewFrame { stream: number; session: string; offset: number; payload: Uint8Array }

const HEADER_FIXED = 1 + 1 + 4 + 1 + 8;

export function encodePreviewFrame(f: PreviewFrame): Uint8Array {
  if (!validStream(f.stream)) throw new RangeError('stream must be a u32 >= 1');
  if (!validSession(f.session)) throw new RangeError('session must be a pane id');
  if (!validOffset(f.offset)) throw new RangeError('offset must be a safe integer >= 0');
  if (f.payload.length > PREVIEW_MAX_PAYLOAD) throw new RangeError('payload exceeds PREVIEW_MAX_PAYLOAD');
  const id = new TextEncoder().encode(f.session);
  const out = new Uint8Array(HEADER_FIXED + id.length + f.payload.length);
  const v = new DataView(out.buffer);
  v.setUint8(0, KIND_PREVIEW);
  v.setUint8(1, 0);
  v.setUint32(2, f.stream);
  v.setUint8(6, id.length);
  out.set(id, 7);
  v.setBigUint64(7 + id.length, BigInt(f.offset));
  out.set(f.payload, HEADER_FIXED + id.length);
  return out;
}

/** Parse a PREVIEW frame, or null for anything else. Never throws. */
export function decodePreviewFrame(buf: Uint8Array): PreviewFrame | null {
  if (buf.length < HEADER_FIXED + 1) return null;
  const v = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  if (v.getUint8(0) !== KIND_PREVIEW || v.getUint8(1) !== 0) return null;
  const stream = v.getUint32(2);
  const idLen = v.getUint8(6);
  if (!stream || !idLen || buf.length < HEADER_FIXED + idLen) return null;
  if (buf.length - HEADER_FIXED - idLen > PREVIEW_MAX_PAYLOAD) return null;
  let session = '';
  for (let i = 0; i < idLen; i++) session += String.fromCharCode(buf[7 + i]);
  if (!validSession(session)) return null;
  const off = v.getBigUint64(7 + idLen);
  if (off > BigInt(Number.MAX_SAFE_INTEGER)) return null;
  return { stream, session, offset: Number(off), payload: buf.subarray(HEADER_FIXED + idLen) };
}

export function isPreviewFrame(buf: Uint8Array): boolean {
  return buf.length > 0 && buf[0] === KIND_PREVIEW;
}

// ── text frames ───────────────────────────────────────────────────────

export type PreviewRunnerFrame =
  | ({ t: 'preview_available' } & PreviewPort)
  | { t: 'preview_gone'; session: string; port: number }
  | { t: 'preview_opened'; stream: number; ok: boolean; code?: PreviewOpenCode }
  | { t: 'preview_ack'; stream: number; offset: number }
  | { t: 'preview_end'; stream: number; reason: PreviewEndReason };

export type PreviewGatewayFrame =
  | { t: 'preview_open'; stream: number; session: string; port: number; ws: boolean }
  | { t: 'preview_ack'; stream: number; offset: number }
  | { t: 'preview_end'; stream: number; reason: PreviewEndReason };

/** Check one of the runner's preview text frames (already JSON); null when it is not a valid one. */
export function parsePreviewRunnerFrame(o: Record<string, unknown>): PreviewRunnerFrame | null {
  switch (o.t) {
    case 'preview_available':
    {
      const p = previewPort(o);
      return p ? { t: 'preview_available', ...p } : null;
    }
    case 'preview_gone':
      if (!validSession(o.session) || !validPort(o.port)) return null;
      return { t: 'preview_gone', session: o.session, port: o.port };
    case 'preview_opened':
      if (!validStream(o.stream) || typeof o.ok !== 'boolean') return null;
      if (o.ok) return { t: 'preview_opened', stream: o.stream, ok: true };
      return { t: 'preview_opened', stream: o.stream, ok: false, code: (PREVIEW_OPEN_CODES as readonly string[]).includes(o.code as string) ? (o.code as PreviewOpenCode) : 'connect_failed' };
    case 'preview_ack':
      if (!validStream(o.stream) || !validOffset(o.offset)) return null;
      return { t: 'preview_ack', stream: o.stream, offset: o.offset };
    case 'preview_end':
      if (!validStream(o.stream)) return null;
      return { t: 'preview_end', stream: o.stream, reason: (PREVIEW_END_REASONS as readonly string[]).includes(o.reason as string) ? (o.reason as PreviewEndReason) : 'error' };
    default:
      return null;
  }
}

/** The gateway → client `preview_ports` frame, checked (web's chip). */
export function parsePreviewPorts(o: Record<string, unknown>): PreviewPort[] | null {
  if (o.t !== 'preview_ports' || !Array.isArray(o.ports) || o.ports.length > 256) return null;
  const out: PreviewPort[] = [];
  for (const p of o.ports as Array<Record<string, unknown>>) {
    const port = p && typeof p === 'object' ? previewPort(p) : null;
    if (port) out.push(port);
  }
  return out;
}
