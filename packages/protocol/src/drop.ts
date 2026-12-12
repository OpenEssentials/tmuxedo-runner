/**
 * Secret drop: a key handed to one pane or chat for a few minutes
 * (docs/design/secret-drop.md). No imports: used by ./seal (browser and app)
 * and by web's checks.
 *
 * The giver's device seals the drop to the runner's X25519 key (./seal
 * `sealTo`) twice:
 *   - the drop itself under `<machineId>|drop:<id>`, plaintext
 *     `{v: 1, name, value, target: {pane} | {chat}, uses, ttl_s, modes, programs}` (§9.5: the policy travels
 *     sealed, and the runner enforces the sealed copy);
 *   - the mask copy under `<machineId>|mask:drop:<id>`, plaintext `{v: 1, name, value}` (§4.1), which the
 *     runner opens only into its masker.
 * The drop request carries the same policy in clear for web's checks, audit and UI, never the value.
 *
 * Its own subpath (`@tmuxedo/protocol/drop`), not re-exported from ./seal: the app maps ./seal's
 * imports one by one (mobile/jest.config.js), and does not need drops there yet.
 */
import { sha256 } from '@noble/hashes/sha2.js';
import { fromB64url, isSealKey, sealTo, toB64url } from './seal.js';

/** Runner hello feature and web `/api/v1/methods` feature: drops in exec mode (§6). */
export const SECRET_DROP_FEATURE = 'secret_drop';
/** Runner hello feature: the agent's hook guard covers drops (`env`, `$NAME`, drop-file reads; item `guard`). */
export const SECRET_DROP_GUARD_FEATURE = 'secret_drop_guard';
/** Runner hello feature and web feature: the pipe and FIFO file forms (§9.6). */
export const SECRET_DROP_FILE_FEATURE = 'secret_drop_file';

/**
 * Web `/api/v1/methods` feature (plan secret-drop, item audit; §7): `GET /api/v1/machines/{id}/drops` lists
 * the drops given to a machine (names, target, uses, expiry, how each ended; never values), `POST
 * /api/v1/machines/{id}/drops/{dropId}/revoke` ends one now, and the owner gets one email per drop and per
 * exposure (never push). Web only: it needs nothing of the runner beyond `secret_drop`.
 */
export const SECRET_DROP_AUDIT_FEATURE = 'secret_drop_audit';

/**
 * The runner method web gives a drop with (`machine.call` through the gateway, which sends it only to a
 * runner listing `secret_drop`). Params: `DropCallParams`; the answer is the ack (`{expiresAt?}`) or an
 * error (`no_key`, `open_failed`, `target_gone`, `policy_mismatch`, `unknown_field`). Not callable through
 * the public `/call` route.
 */
export const DROP_METHOD = 'secret.drop';

/** What web sends the runner: the clear policy (checked against the sealed copy, §9.5) and the sealed drop. */
export interface DropCallParams {
  id: string;
  name: string;
  target: { pane: string } | { chat: string };
  uses: DropUses;
  ttl_s: number;
  modes: DropMode[];
  programs: string[];
  sealed: string;
}

/** Drop names: an env var name, `[A-Z_][A-Z0-9_]{0,63}`. */
export const DROP_NAME_RE = /^[A-Z_][A-Z0-9_]{0,63}$/;
/** Shorter values cannot be masked (the runner masker's MIN_MASKABLE). */
export const DROP_MIN_VALUE_BYTES = 8;
export const DROP_MAX_VALUE_BYTES = 8 * 1024;
export const DROP_DEFAULT_TTL_S = 5 * 60;
export const DROP_MIN_TTL_S = 60;
export const DROP_MAX_TTL_S = 60 * 60;
export const DROP_MAX_PROGRAMS = 16;
export const DROP_MAX_PROGRAM_CHARS = 512;
/** A sealed drop (8 KiB value + policy) and its mask copy fit well under this. */
export const DROP_MAX_SEALED_BYTES = 24 * 1024;

export type DropUses = 'once' | 'until_expiry';
export type DropMode = 'exec' | 'file';
export type DropTarget = { kind: 'pane' | 'chat'; id: string };

/** The policy a drop is given with: sealed with the value, and sent beside it in clear. */
export interface DropPolicy {
  name: string;
  target: DropTarget;
  ttlSec: number;
  uses: DropUses;
  modes: DropMode[];
  programs: string[];
}

/**
 * Gateway → runner (docs/protocol.md "Secret drop"): the drop request's clear policy and the sealed drop.
 * The runner reads it strictly: a field it does not know is `drop_ack {error: {code: 'unknown_field', field}}`.
 */
export interface DropFrame { t: 'drop'; id: string; name: string; target: DropTarget; ttlSec: number; uses: DropUses; modes: DropMode[]; programs: string[]; sealed: string }
/** Gateway → runner: end a drop now ("Revoke now"); answered with `drop_ended {reason: 'revoked'}`. */
export interface DropRevokeFrame { t: 'drop_revoke'; id: string }
/** Why a drop ended (`drop_ended.reason`). */
export const DROP_END_REASONS = ['expired', 'used', 'revoked', 'target_gone', 'replaced'] as const;
/** The `drop_ack` error codes a runner sends. */
export const DROP_ACK_ERRORS = ['unknown_field', 'bad_request', 'no_key', 'open_failed', 'policy_mismatch', 'feature_missing', 'target_gone', 'id_taken', 'no_drop'] as const;

export const dropContext = (machineId: string, id: string) => `${machineId}|drop:${id}`;
export const dropMaskContext = (machineId: string, id: string) => `${machineId}|mask:drop:${id}`;
/** Drop ids: `d_` + 24 base64url characters from the client (the seal binds it). */
export const validDropId = (id: string) => /^d_[A-Za-z0-9_-]{8,62}$/.test(id);

/**
 * Shells and interpreters: naming one lets the agent run anything with the key (§9.4).
 * Matched on the program's base name, without a version suffix (`python3.12` → `python`).
 */
const RUN_ANYTHING = new Set(['sh', 'bash', 'zsh', 'fish', 'dash', 'ksh', 'csh', 'tcsh', 'pwsh', 'powershell', 'cmd', 'python', 'node', 'deno', 'bun', 'perl', 'ruby', 'php', 'lua', 'env', 'xargs', 'busybox']);

/** The programs in `programs` that let the agent run anything with the key. */
export function runAnythingPrograms(programs: readonly string[]): string[] {
  return programs.filter((p) => {
    const base = (p.split(/[\\/]/).pop() ?? '').toLowerCase().replace(/\.exe$/, '').replace(/[0-9.]+$/, '');
    return RUN_ANYTHING.has(base);
  });
}

/** A program entry: a bare name (`gh`) or an absolute path (`/usr/bin/gh`, `C:\…\gh.exe`); no spaces-only, no shell syntax. */
export function validProgram(p: string): boolean {
  if (!p || p.length > DROP_MAX_PROGRAM_CHARS || p.trim() !== p) return false;
  if (/[\0\n\r;|&$`<>*?"']/.test(p)) return false;
  if (p.startsWith('/') || /^[A-Za-z]:\\/.test(p)) return true;
  return /^[A-Za-z0-9._+-]+$/.test(p);
}

/** Split what the giver typed (commas, spaces or new lines) into program entries, de-duplicated. */
export function parsePrograms(text: string): string[] {
  const out: string[] = [];
  for (const p of text.split(/[\s,]+/)) if (p && !out.includes(p)) out.push(p);
  return out;
}

const utf8Len = (s: string) => new TextEncoder().encode(s).length;

/** Problems with a drop before it is sealed, as `{field: sentence}`; empty when it may be given. */
export function dropProblems(p: DropPolicy, value: string): Partial<Record<'name' | 'value' | 'ttl' | 'programs' | 'target', string>> {
  const out: Partial<Record<'name' | 'value' | 'ttl' | 'programs' | 'target', string>> = {};
  if (!DROP_NAME_RE.test(p.name)) out.name = 'A name is capital letters, digits and _, not starting with a digit (like OPENAI_API_KEY), at most 64.';
  const n = utf8Len(value);
  if (n < DROP_MIN_VALUE_BYTES) out.value = `A key is at least ${DROP_MIN_VALUE_BYTES} characters: anything shorter cannot be hidden from the output.`;
  else if (n > DROP_MAX_VALUE_BYTES) out.value = 'A key is at most 8 KiB.';
  if (!Number.isInteger(p.ttlSec) || p.ttlSec < DROP_MIN_TTL_S || p.ttlSec > DROP_MAX_TTL_S) out.ttl = 'It lasts 1 to 60 minutes.';
  if (p.programs.length > DROP_MAX_PROGRAMS) out.programs = `At most ${DROP_MAX_PROGRAMS} programs.`;
  else {
    const bad = p.programs.find((x) => !validProgram(x));
    if (bad !== undefined) out.programs = `“${bad.slice(0, 40)}” is not a program name or an absolute path.`;
  }
  if (!p.target.id) out.target = 'No pane or chat to give it to.';
  return out;
}

/** The sealed drop's plaintext (runner `tmuxedo_protocol::drop`, item runner). */
export function dropPlaintext(p: DropPolicy, value: string): string {
  return JSON.stringify({
    v: 1,
    name: p.name,
    value,
    target: p.target.kind === 'chat' ? { chat: p.target.id } : { pane: p.target.id },
    uses: p.uses,
    ttl_s: p.ttlSec,
    modes: p.modes,
    programs: p.programs,
  });
}

/** The mask copy's plaintext: what the runner's masker needs, nothing a process could use the policy of. */
export function dropMaskPlaintext(name: string, value: string): string {
  return JSON.stringify({ v: 1, name, value });
}

/**
 * The drop request body (`POST /api/v1/machines/{id}/drops`, item api): the policy in clear, both sealed
 * blobs, and the key they were sealed to (web refuses `key_changed` if the machine's key moved since).
 * Strict: a server that does not know a field answers 400 `unknown_field`.
 */
export interface DropRequestBody {
  id: string;
  name: string;
  target: DropTarget;
  ttlSec: number;
  uses: DropUses;
  modes: DropMode[];
  programs: string[];
  sealed: string;
  maskSealed: string;
  publicKey: string;
}

/** What a drop row looks like to its giver (the answer to the POST, and later lists). Never the value. */
export interface DropView {
  id: string;
  name: string;
  target: DropTarget;
  uses: DropUses;
  modes: DropMode[];
  programs: string[];
  ttlSec: number;
  /** ms since the epoch; null until the runner acknowledged (the TTL runs from its ack, §9.5). */
  expiresAt: number | null;
  state: 'pending' | 'live' | 'ended';
  /** ms since the epoch: when it was given. */
  createdAt: number;
  /**
   * Why it ended (`expired`, `used`, `revoked`, `target_gone`, `replaced`, `not_held`, `unreported`, or a refusal
   * code like `no_key`); null while pending or live.
   */
  reason: string | null;
  /** Programs started with it, as the runner counted them; null until the runner said (at its end). */
  usesCount: number | null;
  /** ms since the epoch; null until it ended. */
  endedAt: number | null;
}

/** What a revoke answers: the drop as it is now, and whether the runner confirmed it is gone. */
export interface DropRevokeResult {
  drop: DropView;
  /** true when the runner said it ended (or never held it); false when it did not answer in time. */
  confirmed: boolean;
}

/**
 * The `drop_revoke` gateway RPC (web → gateway → runner frame): `{machineId, id}`; answered once the runner
 * sends `drop_ended {id}` or `drop_ack {id, error: no_drop}`, or `{ended: false}` after a few seconds.
 */
export const DROP_REVOKE_RPC = 'machine.drop_revoke';

/** A drop the runner ended, as the gateway projects it to web (`machine-state` `dropsEnded`). */
export interface DropEndedReport { id: string; reason: string; uses: number | null }

/**
 * A `secret_exposed` event's name for a drop is the runner's mask id `NAME@drop:<id>` (runner
 * secrets/drop.rs `mask_id`): the drop's name and id, or null for a vault secret's name.
 */
export function dropOfMaskName(name: string): { name: string; id: string } | null {
  const m = /^([A-Z_][A-Z0-9_]{0,63})@drop:(d_[A-Za-z0-9_-]{8,62})$/.exec(name);
  return m ? { name: m[1]!, id: m[2]! } : null;
}

/** "5 min", "1 h": a TTL for the sheet. */
export function ttlLabel(sec: number): string {
  if (sec >= 3600 && sec % 3600 === 0) return `${sec / 3600} h`;
  return `${Math.round(sec / 60)} min`;
}

/** The TTL choices the sheet offers (§D-SD3: default 5 min, max 60). */
export const DROP_TTL_CHOICES: readonly number[] = [60, 5 * 60, 15 * 60, 30 * 60, 60 * 60];

/** A fresh drop id (`d_` + 24 base64url characters): the client picks it, since both seals bind it. */
export function newDropId(): string {
  return `d_${toB64url(globalThis.crypto.getRandomValues(new Uint8Array(18)))}`;
}

/**
 * Seal one secret drop for machine `machineId` whose runner key is `publicKey`
 * (docs/design/secret-drop.md §2, §4.1, §9.5): the value with its policy under
 * `<machineId>|drop:<id>`, and the mask copy under `<machineId>|mask:drop:<id>`.
 * Returns the request body; the value is in neither clear field. Throws
 * `too_large` over 8 KiB. Check `dropProblems` first.
 */
export function sealDrop(publicKey: string, machineId: string, id: string, policy: DropPolicy, value: string): DropRequestBody {
  if (new TextEncoder().encode(value).length > DROP_MAX_VALUE_BYTES) throw new Error('too_large');
  return {
    id,
    name: policy.name,
    target: policy.target,
    ttlSec: policy.ttlSec,
    uses: policy.uses,
    modes: policy.modes,
    programs: policy.programs,
    sealed: sealTo(publicKey, dropPlaintext(policy, value), dropContext(machineId, id)),
    maskSealed: sealTo(publicKey, dropMaskPlaintext(policy.name, value), dropMaskContext(machineId, id)),
    publicKey,
  };
}

/**
 * A runner key's short fingerprint, to compare by eye with the machine (secret-drop.md §5,
 * "Trusting web for the key"): SHA-256 of the 32 raw key bytes, the first 8 bytes in hex,
 * in groups of four (`3f9a 01bc 77de 4410`). Null for something that is not a key.
 */
export function sealKeyFingerprint(publicKey: string): string | null {
  if (!isSealKey(publicKey)) return null;
  const h = sha256(fromB64url(publicKey)!);
  const hex = [...h.subarray(0, 8)].map((b) => b.toString(16).padStart(2, '0')).join('');
  return hex.match(/.{4}/g)!.join(' ');
}
