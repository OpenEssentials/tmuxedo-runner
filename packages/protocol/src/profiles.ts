/**
 * Machine setup profiles (docs/design/setup-profiles.md §3.1, §4, §6).
 *
 * A profile is a versioned document of entries — plugin states, env vars and
 * secret references, setup scripts, the telemetry target, default models —
 * attached to one scope. Four scopes, broadest first:
 *
 *   team < template < user < machine
 *
 * ONE validator (`parseProfile`), ONE normal form (`canonicalProfile`: JSON,
 * keys sorted, no whitespace) and ONE merge (`mergeProfiles`) live here, so
 * web, the gateway tests and (via fixtures) the runner agree on what a
 * profile means and which bytes are hashed.
 *
 * Merge (§4): narrower wins, per key. Plugins by id, env by name, scripts by
 * id (a narrower scope replaces a script, or removes it with
 * `{id, disabled: true}`), telemetry as one block (`null` turns it off),
 * models per plugin. An env value of `null` removes an inherited key.
 *
 * Locks (D-SP2): an entry marked `lock: true` at the team or template scope
 * is final: no narrower scope can change or remove it. The refused attempts
 * are returned so the UI can say "Set by <team>". Locks are refused at the
 * user and machine scopes, and models are never lockable (D-SP9).
 *
 * Secret VALUES never appear in a profile, only names. The effective hash
 * covers the document plus the version of every secret it names, so
 * rotating a referenced secret changes the hash (§6) without the value ever
 * entering it.
 */
import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex } from '@noble/hashes/utils.js';

export const PROFILE_SCHEMA = 1;

/** Broadest first: a later scope overrides an earlier one. */
export const PROFILE_SCOPES = ['team', 'template', 'user', 'machine'] as const;
export type ProfileScope = (typeof PROFILE_SCOPES)[number];
/** Scopes whose entries may carry `lock: true`. */
export const LOCKING_SCOPES: readonly ProfileScope[] = ['team', 'template'];

export const PROFILE_LIMITS = {
  env: 128,
  scripts: 32,
  scriptBodyBytes: 64 * 1024,
  docBytes: 256 * 1024,
  envValueBytes: 4 * 1024,
  checkBytes: 4 * 1024,
  scriptSecrets: 16,
  scriptNameMax: 80,
  timeoutSecMax: 3600,
  telemetryHeaders: 16,
  telemetryResource: 32,
  modelMax: 80,
  plugins: 32,
} as const;

export const SCRIPT_RUNS = ['once', 'on_change', 'every_start'] as const;
export type ScriptRun = (typeof SCRIPT_RUNS)[number];
export const SCRIPT_SHELLS = ['bash', 'sh', 'zsh'] as const;
export type ScriptShell = (typeof SCRIPT_SHELLS)[number];
export const PLATFORMS = ['linux', 'macos', 'windows'] as const;
export type Platform = (typeof PLATFORMS)[number];
export const TELEMETRY_SIGNALS = ['metrics', 'logs', 'traces'] as const;
export type TelemetrySignal = (typeof TELEMETRY_SIGNALS)[number];
export const DEFAULT_SCRIPT_TIMEOUT_SEC = 600;

/** Same rules as Phase 14 env (web lib/terminal-config.ts, runner launch_config.rs). */
export const ENV_NAME = /^[A-Z_][A-Z0-9_]{0,63}$/;
export const isReservedEnv = (n: string): boolean => /^(TMUXEDO_|AIMUX_)/.test(n) || n === 'BROWSER' || n === 'PATH';
export const PLUGIN_ID = /^[a-z0-9-]{2,32}$/;
export const SCRIPT_ID = /^[a-z0-9][a-z0-9-]{0,47}$/;
/** Where an env secret ref may be delivered: every pane, every agent, or one plugin's agent. */
export const ENV_TARGET = /^(pane|agent|agent:[a-z0-9-]{2,32})$/;
const HEADER_NAME = /^[A-Za-z0-9][A-Za-z0-9-]{0,63}$/;
const RESOURCE_KEY = /^[A-Za-z_][A-Za-z0-9_.-]{0,127}$/;
const ONE_LINE = /^[^\x00\r\n]*$/;

export type PluginEntry = { enabled: boolean; lock?: true };
export type EnvValue = { value: string; lock?: true };
export type EnvSecret = { secret: string; to?: string[]; lock?: true };
/** `null`: unset an inherited key. */
export type EnvEntry = EnvValue | EnvSecret | null;
export type ScriptEntry = {
  id: string;
  name: string;
  run: ScriptRun;
  shell: ScriptShell;
  body: string;
  check?: string;
  secrets?: string[];
  timeoutSec: number;
  platforms?: Platform[];
  lock?: true;
};
export type ScriptRemoval = { id: string; disabled: true };
export type HeaderEntry = { value: string } | { secret: string; prefix?: string };
export type Telemetry = {
  endpoint: string;
  headers?: Record<string, HeaderEntry>;
  signals: TelemetrySignal[];
  resource?: Record<string, string>;
  options?: { logPrompts?: boolean; logToolDetails?: boolean };
  lock?: true;
};
export type ProfileDoc = {
  v: 1;
  plugins?: Record<string, PluginEntry>;
  env?: Record<string, EnvEntry>;
  scripts?: (ScriptEntry | ScriptRemoval)[];
  /** `null`: turn off an inherited telemetry block. */
  telemetry?: Telemetry | null;
  models?: { default?: Record<string, string> };
};

export type ProfileProblem = { path: string; message: string };
export type ProfileParse = { ok: true; doc: ProfileDoc } | { ok: false; problems: ProfileProblem[] };

const utf8 = new TextEncoder();
const bytes = (s: string) => utf8.encode(s).length;
const obj = (v: unknown): Record<string, unknown> | null => (v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : null);

/**
 * Validate a profile document into its normal form. `scope` says where it is
 * being saved: locks are refused at the user and machine scopes. Every
 * problem is reported (not just the first), each with a JSON path.
 */
export function parseProfile(input: unknown, scope: ProfileScope): ProfileParse {
  const p: ProfileProblem[] = [];
  const o = obj(input);
  if (!o) return { ok: false, problems: [{ path: '', message: 'A profile must be an object.' }] };
  try {
    if (bytes(JSON.stringify(o)) > PROFILE_LIMITS.docBytes) p.push({ path: '', message: `A profile is at most ${PROFILE_LIMITS.docBytes / 1024} KiB.` });
  } catch {
    return { ok: false, problems: [{ path: '', message: 'A profile must be plain JSON.' }] };
  }
  if (o.v !== PROFILE_SCHEMA) p.push({ path: 'v', message: `Unknown profile version (expected ${PROFILE_SCHEMA}).` });
  const known = new Set(['v', 'plugins', 'env', 'scripts', 'telemetry', 'models']);
  for (const k of Object.keys(o)) if (!known.has(k)) p.push({ path: k, message: `Unknown section "${k}".` });
  const canLock = LOCKING_SCOPES.includes(scope);
  const lockOf = (v: unknown, path: string): { lock?: true } => {
    if (v === undefined || v === false) return {};
    if (v !== true) { p.push({ path, message: 'lock must be true or false.' }); return {}; }
    if (!canLock) { p.push({ path, message: 'Only team and template profiles can lock an entry.' }); return {}; }
    return { lock: true };
  };
  const secretName = (v: unknown, path: string): string | null => {
    if (typeof v !== 'string' || !ENV_NAME.test(v)) { p.push({ path, message: 'A secret name is A–Z, 0–9 and _ (at most 64), not starting with a digit.' }); return null; }
    return v;
  };

  const doc: ProfileDoc = { v: 1 };

  if (o.plugins !== undefined) {
    const po = obj(o.plugins);
    if (!po) p.push({ path: 'plugins', message: 'plugins must be an object of plugin id → state.' });
    else {
      const ids = Object.keys(po);
      if (ids.length > PROFILE_LIMITS.plugins) p.push({ path: 'plugins', message: `At most ${PROFILE_LIMITS.plugins} plugins.` });
      const out: Record<string, PluginEntry> = {};
      for (const id of ids) {
        const path = `plugins.${id}`;
        if (!PLUGIN_ID.test(id)) { p.push({ path, message: 'A plugin id is a–z, 0–9 and - (2–32).' }); continue; }
        const e = obj(po[id]);
        if (!e || typeof e.enabled !== 'boolean') { p.push({ path, message: 'A plugin entry is {enabled: true|false}.' }); continue; }
        for (const k of Object.keys(e)) if (k !== 'enabled' && k !== 'lock') p.push({ path: `${path}.${k}`, message: `Unknown field "${k}".` });
        out[id] = { enabled: e.enabled, ...lockOf(e.lock, `${path}.lock`) };
      }
      doc.plugins = out;
    }
  }

  if (o.env !== undefined) {
    const eo = obj(o.env);
    if (!eo) p.push({ path: 'env', message: 'env must be an object of name → entry.' });
    else {
      const names = Object.keys(eo);
      if (names.length > PROFILE_LIMITS.env) p.push({ path: 'env', message: `At most ${PROFILE_LIMITS.env} variables.` });
      const out: Record<string, EnvEntry> = {};
      for (const name of names) {
        const path = `env.${name}`;
        if (!ENV_NAME.test(name)) { p.push({ path, message: 'A variable name is A–Z, 0–9 and _ (at most 64), not starting with a digit.' }); continue; }
        if (isReservedEnv(name)) { p.push({ path, message: `${name} is set by tmuxedo and cannot be changed.` }); continue; }
        const raw = eo[name];
        if (raw === null) { out[name] = null; continue; }
        const e = obj(raw);
        if (!e) { p.push({ path, message: 'An env entry is {value}, {secret} or null.' }); continue; }
        const lock = lockOf(e.lock, `${path}.lock`);
        if ('value' in e && !('secret' in e)) {
          for (const k of Object.keys(e)) if (k !== 'value' && k !== 'lock') p.push({ path: `${path}.${k}`, message: `Unknown field "${k}".` });
          if (typeof e.value !== 'string' || !ONE_LINE.test(e.value) || bytes(e.value) > PROFILE_LIMITS.envValueBytes) { p.push({ path: `${path}.value`, message: 'A value is one line of at most 4 KiB.' }); continue; }
          out[name] = { value: e.value, ...lock };
        } else if ('secret' in e && !('value' in e)) {
          for (const k of Object.keys(e)) if (k !== 'secret' && k !== 'to' && k !== 'lock') p.push({ path: `${path}.${k}`, message: `Unknown field "${k}".` });
          const s = secretName(e.secret, `${path}.secret`);
          let to: string[] | undefined;
          if (e.to !== undefined) {
            if (!Array.isArray(e.to) || e.to.length === 0 || e.to.length > 8 || !e.to.every((t) => typeof t === 'string' && ENV_TARGET.test(t))) {
              p.push({ path: `${path}.to`, message: 'to is a list of pane, agent or agent:<plugin>.' });
            } else to = [...new Set(e.to as string[])].sort();
          }
          if (s) out[name] = { secret: s, ...(to ? { to } : {}), ...lock };
        } else p.push({ path, message: 'An env entry has either value or secret.' });
      }
      doc.env = out;
    }
  }

  if (o.scripts !== undefined) {
    if (!Array.isArray(o.scripts)) p.push({ path: 'scripts', message: 'scripts must be a list.' });
    else {
      if (o.scripts.length > PROFILE_LIMITS.scripts) p.push({ path: 'scripts', message: `At most ${PROFILE_LIMITS.scripts} scripts.` });
      const seen = new Set<string>();
      const out: (ScriptEntry | ScriptRemoval)[] = [];
      o.scripts.slice(0, PROFILE_LIMITS.scripts).forEach((raw, i) => {
        const path = `scripts.${i}`;
        const s = obj(raw);
        if (!s) { p.push({ path, message: 'A script is an object.' }); return; }
        if (typeof s.id !== 'string' || !SCRIPT_ID.test(s.id)) { p.push({ path: `${path}.id`, message: 'A script id is a–z, 0–9 and - (at most 48).' }); return; }
        if (seen.has(s.id)) { p.push({ path: `${path}.id`, message: `Script id "${s.id}" is used twice.` }); return; }
        seen.add(s.id);
        if (s.disabled === true) {
          for (const k of Object.keys(s)) if (k !== 'id' && k !== 'disabled') p.push({ path: `${path}.${k}`, message: 'A removal is only {id, disabled: true}.' });
          out.push({ id: s.id, disabled: true });
          return;
        }
        const allowed = new Set(['id', 'name', 'run', 'shell', 'body', 'check', 'secrets', 'timeoutSec', 'platforms', 'lock', 'disabled']);
        for (const k of Object.keys(s)) if (!allowed.has(k)) p.push({ path: `${path}.${k}`, message: `Unknown field "${k}".` });
        if (s.disabled !== undefined && s.disabled !== false) p.push({ path: `${path}.disabled`, message: 'disabled must be true or false.' });
        const name = typeof s.name === 'string' ? s.name.trim() : '';
        if (!name || name.length > PROFILE_LIMITS.scriptNameMax || !ONE_LINE.test(name)) p.push({ path: `${path}.name`, message: `A script needs a one-line name of at most ${PROFILE_LIMITS.scriptNameMax} characters.` });
        const run = s.run === undefined ? 'on_change' : s.run;
        if (!SCRIPT_RUNS.includes(run as ScriptRun)) p.push({ path: `${path}.run`, message: 'run is once, on_change or every_start.' });
        const shell = s.shell === undefined ? 'bash' : s.shell;
        if (!SCRIPT_SHELLS.includes(shell as ScriptShell)) p.push({ path: `${path}.shell`, message: 'shell is bash, sh or zsh.' });
        if (typeof s.body !== 'string' || !s.body.trim() || s.body.includes('\0')) p.push({ path: `${path}.body`, message: 'A script needs a body.' });
        else if (bytes(s.body) > PROFILE_LIMITS.scriptBodyBytes) p.push({ path: `${path}.body`, message: 'A script body is at most 64 KiB.' });
        let check: string | undefined;
        if (s.check !== undefined && s.check !== '') {
          if (typeof s.check !== 'string' || s.check.includes('\0') || bytes(s.check) > PROFILE_LIMITS.checkBytes) p.push({ path: `${path}.check`, message: 'check is a command of at most 4 KiB.' });
          else check = s.check;
        }
        let secrets: string[] | undefined;
        if (s.secrets !== undefined) {
          if (!Array.isArray(s.secrets) || s.secrets.length > PROFILE_LIMITS.scriptSecrets) p.push({ path: `${path}.secrets`, message: `secrets is a list of at most ${PROFILE_LIMITS.scriptSecrets} names.` });
          else {
            const names = s.secrets.map((n, j) => secretName(n, `${path}.secrets.${j}`)).filter((n): n is string => !!n);
            if (names.length) secrets = [...new Set(names)].sort();
          }
        }
        const timeoutSec = s.timeoutSec === undefined ? DEFAULT_SCRIPT_TIMEOUT_SEC : s.timeoutSec;
        if (typeof timeoutSec !== 'number' || !Number.isInteger(timeoutSec) || timeoutSec < 1 || timeoutSec > PROFILE_LIMITS.timeoutSecMax) p.push({ path: `${path}.timeoutSec`, message: `timeoutSec is 1–${PROFILE_LIMITS.timeoutSecMax}.` });
        let platforms: Platform[] | undefined;
        if (s.platforms !== undefined) {
          if (!Array.isArray(s.platforms) || s.platforms.length === 0 || !s.platforms.every((x) => PLATFORMS.includes(x as Platform))) p.push({ path: `${path}.platforms`, message: 'platforms is a list of linux, macos, windows.' });
          else platforms = PLATFORMS.filter((x) => (s.platforms as string[]).includes(x));
        }
        out.push({
          id: s.id, name, run: run as ScriptRun, shell: shell as ScriptShell, body: String(s.body ?? ''),
          ...(check ? { check } : {}), ...(secrets ? { secrets } : {}), timeoutSec: timeoutSec as number,
          ...(platforms ? { platforms } : {}), ...lockOf(s.lock, `${path}.lock`),
        });
      });
      doc.scripts = out;
    }
  }

  if (o.telemetry !== undefined) {
    if (o.telemetry === null) doc.telemetry = null;
    else {
      const t = obj(o.telemetry);
      if (!t) p.push({ path: 'telemetry', message: 'telemetry is an object or null.' });
      else {
        const allowed = new Set(['endpoint', 'headers', 'signals', 'resource', 'options', 'lock']);
        for (const k of Object.keys(t)) if (!allowed.has(k)) p.push({ path: `telemetry.${k}`, message: `Unknown field "${k}".` });
        let endpoint = '';
        try {
          const u = new URL(String(t.endpoint ?? ''));
          const local = u.hostname === 'localhost' || u.hostname === '127.0.0.1' || u.hostname === '[::1]';
          if (u.protocol !== 'https:' && !(u.protocol === 'http:' && local)) throw new Error('scheme');
          if (u.username || u.password) throw new Error('userinfo');
          endpoint = u.toString().replace(/\/$/, '');
        } catch {
          p.push({ path: 'telemetry.endpoint', message: 'endpoint is an https URL (http only for localhost), without a user or password.' });
        }
        let headers: Record<string, HeaderEntry> | undefined;
        if (t.headers !== undefined) {
          const ho = obj(t.headers);
          if (!ho || Object.keys(ho).length > PROFILE_LIMITS.telemetryHeaders) p.push({ path: 'telemetry.headers', message: `headers is an object of at most ${PROFILE_LIMITS.telemetryHeaders} names.` });
          else {
            headers = {};
            for (const [hn, hv] of Object.entries(ho)) {
              const path = `telemetry.headers.${hn}`;
              const h = obj(hv);
              if (!HEADER_NAME.test(hn)) { p.push({ path, message: 'Not a header name.' }); continue; }
              if (h && typeof h.value === 'string' && h.secret === undefined && Object.keys(h).length === 1 && ONE_LINE.test(h.value) && bytes(h.value) <= PROFILE_LIMITS.envValueBytes) headers[hn] = { value: h.value };
              else if (h && h.value === undefined && Object.keys(h).every((k) => k === 'secret' || k === 'prefix')) {
                const s = secretName(h.secret, `${path}.secret`);
                if (h.prefix !== undefined && (typeof h.prefix !== 'string' || !ONE_LINE.test(h.prefix) || h.prefix.length > 32)) { p.push({ path: `${path}.prefix`, message: 'prefix is one line of at most 32 characters.' }); continue; }
                if (s) headers[hn] = { secret: s, ...(h.prefix ? { prefix: h.prefix as string } : {}) };
              } else p.push({ path, message: 'A header is {value} or {secret, prefix?}.' });
            }
          }
        }
        let signals: TelemetrySignal[] = [];
        if (!Array.isArray(t.signals) || t.signals.length === 0 || !t.signals.every((x) => TELEMETRY_SIGNALS.includes(x as TelemetrySignal))) p.push({ path: 'telemetry.signals', message: 'signals is a list of metrics, logs, traces.' });
        else signals = TELEMETRY_SIGNALS.filter((x) => (t.signals as string[]).includes(x));
        let resource: Record<string, string> | undefined;
        if (t.resource !== undefined) {
          const ro = obj(t.resource);
          if (!ro || Object.keys(ro).length > PROFILE_LIMITS.telemetryResource || !Object.entries(ro).every(([k, v]) => RESOURCE_KEY.test(k) && typeof v === 'string' && ONE_LINE.test(v) && v.length <= 256)) {
            p.push({ path: 'telemetry.resource', message: `resource is at most ${PROFILE_LIMITS.telemetryResource} attribute → one-line string pairs.` });
          } else resource = ro as Record<string, string>;
        }
        let options: Telemetry['options'];
        if (t.options !== undefined) {
          const oo = obj(t.options);
          if (!oo || !Object.entries(oo).every(([k, v]) => (k === 'logPrompts' || k === 'logToolDetails') && typeof v === 'boolean')) p.push({ path: 'telemetry.options', message: 'options has logPrompts and logToolDetails (true/false).' });
          else options = oo as Telemetry['options'];
        }
        doc.telemetry = { endpoint, ...(headers ? { headers } : {}), signals, ...(resource ? { resource } : {}), ...(options ? { options } : {}), ...lockOf(t.lock, 'telemetry.lock') };
      }
    }
  }

  if (o.models !== undefined) {
    const mo = obj(o.models);
    if (!mo || Object.keys(mo).some((k) => k !== 'default')) p.push({ path: 'models', message: 'models is {default: {plugin → model}}.' });
    else if (mo.default !== undefined) {
      const d = obj(mo.default);
      if (!d) p.push({ path: 'models.default', message: 'models.default is an object of plugin id → model id.' });
      else {
        const out: Record<string, string> = {};
        for (const [id, m] of Object.entries(d)) {
          if (!PLUGIN_ID.test(id)) { p.push({ path: `models.default.${id}`, message: 'A plugin id is a–z, 0–9 and - (2–32).' }); continue; }
          if (typeof m !== 'string' || !m.trim() || m.length > PROFILE_LIMITS.modelMax || !ONE_LINE.test(m)) { p.push({ path: `models.default.${id}`, message: `A model id is one line of at most ${PROFILE_LIMITS.modelMax} characters.` }); continue; }
          out[id] = m.trim();
        }
        doc.models = { default: out };
      }
    } else doc.models = {};
  }

  return p.length ? { ok: false, problems: p } : { ok: true, doc };
}

/** JSON with object keys sorted at every depth and no whitespace (arrays keep their order). */
export function canonicalJson(v: unknown): string {
  if (v === null || typeof v !== 'object') return JSON.stringify(v ?? null);
  if (Array.isArray(v)) return `[${v.map(canonicalJson).join(',')}]`;
  const o = v as Record<string, unknown>;
  return `{${Object.keys(o).filter((k) => o[k] !== undefined).sort().map((k) => `${JSON.stringify(k)}:${canonicalJson(o[k])}`).join(',')}}`;
}

/** The canonical text of a profile document: what a store keeps and what is hashed. */
export function canonicalProfile(doc: ProfileDoc): string {
  return canonicalJson(doc);
}

/** SHA-256 (hex) of a profile's canonical text: the content digest of one stored version. */
export function profileDigest(doc: ProfileDoc): string {
  return bytesToHex(sha256(utf8.encode(canonicalProfile(doc))));
}

/** Every secret name a document references (env refs, script secrets, telemetry headers), sorted. */
export function profileSecretNames(doc: ProfileDoc): string[] {
  const out = new Set<string>();
  for (const e of Object.values(doc.env ?? {})) if (e && 'secret' in e) out.add(e.secret);
  for (const s of doc.scripts ?? []) if ('body' in s) for (const n of s.secrets ?? []) out.add(n);
  for (const h of Object.values(doc.telemetry?.headers ?? {})) if ('secret' in h) out.add(h.secret);
  return [...out].sort();
}

/**
 * The effective hash (§6): SHA-256 over the canonical JSON of the effective
 * document plus the current version of every secret it names (a name with no
 * secret is version 0). Rotating a referenced secret changes it; a value never
 * enters it.
 */
export function effectiveProfileHash(doc: ProfileDoc, secretVersions: Record<string, number>): string {
  const secrets: Record<string, number> = {};
  for (const n of profileSecretNames(doc)) secrets[n] = secretVersions[n] ?? 0;
  return bytesToHex(sha256(utf8.encode(canonicalJson({ doc, secrets }))));
}

export type ProfileLayer = { scope: ProfileScope; doc: ProfileDoc };
/** An entry's key in `sources` and `refused`: `plugins.<id>`, `env.<NAME>`, `scripts.<id>`, `telemetry`, `models.<plugin>`. */
export type ProfileKey = string;
export type ProfileMerge = {
  /** The effective document: no nulls, no removals, no locks; scripts for other platforms dropped. */
  doc: ProfileDoc;
  /** Which scope each entry in `doc` came from. */
  sources: Record<ProfileKey, ProfileScope>;
  /** Locked entries: the scope that locked each one. */
  locked: Record<ProfileKey, ProfileScope>;
  /** Narrower attempts to change a locked entry, ignored: key → the scope that tried. */
  refused: { key: ProfileKey; scope: ProfileScope; lockedBy: ProfileScope }[];
};

/**
 * Merge the profiles that reach one machine (§4). Layers may come in any
 * order; at most one per scope. `platform` drops scripts that do not run there.
 * Scripts keep the order they were first introduced in (broadest scope first);
 * a replaced script keeps its place, a new one is appended.
 */
export function mergeProfiles(layers: ProfileLayer[], opts: { platform?: Platform } = {}): ProfileMerge {
  const rank = (s: ProfileScope) => PROFILE_SCOPES.indexOf(s);
  const ordered = [...layers].sort((a, b) => rank(a.scope) - rank(b.scope));
  for (let i = 1; i < ordered.length; i++) if (ordered[i].scope === ordered[i - 1].scope) throw new Error(`two ${ordered[i].scope} profiles`);

  const sources: Record<string, ProfileScope> = {};
  const locked: Record<string, ProfileScope> = {};
  const refused: ProfileMerge['refused'] = [];
  const plugins = new Map<string, PluginEntry>();
  const env = new Map<string, EnvValue | EnvSecret>();
  const scripts = new Map<string, ScriptEntry>();
  const scriptOrder: string[] = [];
  let telemetry: Telemetry | null = null;
  const models = new Map<string, string>();

  /** May `scope` set `key`? Records the refusal when not. */
  const may = (key: string, scope: ProfileScope): boolean => {
    const by = locked[key];
    if (by && by !== scope) { refused.push({ key, scope, lockedBy: by }); return false; }
    return true;
  };
  const take = (key: string, scope: ProfileScope, lock: true | undefined) => {
    sources[key] = scope;
    if (lock && LOCKING_SCOPES.includes(scope)) locked[key] = scope;
  };

  for (const { scope, doc } of ordered) {
    for (const [id, e] of Object.entries(doc.plugins ?? {})) {
      const key = `plugins.${id}`;
      if (!may(key, scope)) continue;
      plugins.set(id, { enabled: e.enabled });
      take(key, scope, e.lock);
    }
    for (const [name, e] of Object.entries(doc.env ?? {})) {
      const key = `env.${name}`;
      if (!may(key, scope)) continue;
      if (e === null) { env.delete(name); delete sources[key]; continue; }
      const { lock, ...rest } = e;
      env.set(name, rest);
      take(key, scope, lock);
    }
    for (const s of doc.scripts ?? []) {
      const key = `scripts.${s.id}`;
      if (!may(key, scope)) continue;
      if (!('body' in s)) { scripts.delete(s.id); delete sources[key]; continue; }
      const { lock, ...rest } = s;
      if (!scriptOrder.includes(s.id)) scriptOrder.push(s.id);
      scripts.set(s.id, rest);
      take(key, scope, lock);
    }
    if (doc.telemetry !== undefined && may('telemetry', scope)) {
      if (doc.telemetry === null) { telemetry = null; delete sources.telemetry; }
      else { const { lock, ...rest } = doc.telemetry; telemetry = rest; take('telemetry', scope, lock); }
    }
    for (const [id, m] of Object.entries(doc.models?.default ?? {})) {
      models.set(id, m);
      sources[`models.${id}`] = scope;
    }
  }

  const out: ProfileDoc = { v: 1 };
  if (plugins.size) out.plugins = Object.fromEntries([...plugins].sort(([a], [b]) => (a < b ? -1 : 1)));
  if (env.size) out.env = Object.fromEntries([...env].sort(([a], [b]) => (a < b ? -1 : 1)));
  const runs = scriptOrder.map((id) => scripts.get(id)).filter((s): s is ScriptEntry => !!s && (!opts.platform || !s.platforms || s.platforms.includes(opts.platform)));
  for (const id of scriptOrder) if (!runs.some((s) => s.id === id)) delete sources[`scripts.${id}`];
  if (runs.length) out.scripts = runs;
  if (telemetry) out.telemetry = telemetry;
  if (models.size) out.models = { default: Object.fromEntries([...models].sort(([a], [b]) => (a < b ? -1 : 1))) };
  return { doc: out, sources, locked, refused };
}

/**
 * What changed between two versions of a profile, by key (names only, never
 * values or script bodies): what the audit log records for a save.
 */
export function profileChanges(before: ProfileDoc | null, after: ProfileDoc): { added: ProfileKey[]; changed: ProfileKey[]; removed: ProfileKey[] } {
  const flat = (d: ProfileDoc | null): Map<string, string> => {
    const m = new Map<string, string>();
    if (!d) return m;
    for (const [k, v] of Object.entries(d.plugins ?? {})) m.set(`plugins.${k}`, canonicalJson(v));
    for (const [k, v] of Object.entries(d.env ?? {})) m.set(`env.${k}`, canonicalJson(v));
    for (const s of d.scripts ?? []) m.set(`scripts.${s.id}`, canonicalJson(s));
    if (d.telemetry !== undefined) m.set('telemetry', canonicalJson(d.telemetry));
    for (const [k, v] of Object.entries(d.models?.default ?? {})) m.set(`models.${k}`, v);
    return m;
  };
  const a = flat(before);
  const b = flat(after);
  const added: string[] = [];
  const changed: string[] = [];
  const removed: string[] = [];
  for (const [k, v] of b) if (!a.has(k)) added.push(k); else if (a.get(k) !== v) changed.push(k);
  for (const k of a.keys()) if (!b.has(k)) removed.push(k);
  return { added: added.sort(), changed: changed.sort(), removed: removed.sort() };
}

// ── the reconcile frames (§7.1) ─────────────────────────────────────────────

/** `hello.runner.features`: this runner applies `profile` frames and reports `profile_status`. */
export const PROFILES_FEATURE = 'profiles';
export const PROFILE_STATES = ['applying', 'applied', 'partial', 'failed', 'drift'] as const;
export type ProfileState = (typeof PROFILE_STATES)[number];
export const PROFILE_STEP_RESULTS = ['ok', 'changed', 'failed', 'skipped'] as const;
export type ProfileStepResult = (typeof PROFILE_STEP_RESULTS)[number];
/** Steps in one status: one per entry, so the document's own limits bound it. */
export const MAX_PROFILE_STEPS = PROFILE_LIMITS.env + PROFILE_LIMITS.scripts + PROFILE_LIMITS.plugins + 8;
const HASH = /^[0-9a-f]{64}$/;

/**
 * gw → runner: the machine's effective profile. `version` only grows (web's
 * clock at resolve time): the runner ignores a lower one than it holds, so an
 * old frame cannot be replayed. `locked`: the keys a team or template locked
 * (`env.NAME`, `plugins.<id>`, `scripts.<id>`, `telemetry`); a locked env
 * entry wins over the Phase 14 env layers. `secrets`: each secret name the
 * doc uses → its version (an `on_change` script re-runs when one it names
 * rotates). Never a secret value.
 */
export type ProfileFrame = {
  t: 'profile';
  v: 1;
  hash: string;
  version: number;
  doc: ProfileDoc;
  locked?: ProfileKey[];
  secrets?: Record<string, number>;
};

export type ProfileStep = { entry: ProfileKey; result: ProfileStepResult; ms: number; error?: string };
export type ProfileDrift = { entry: ProfileKey; detail: string };
/** `hello.runner.features`: the runner sets the plugins' telemetry env on its agents (§10). */
export const FEATURE_TELEMETRY_ENV = 'telemetry-env';

/**
 * Do a machine's agents get the profile's telemetry? From its runner's hello
 * features; null when it never sent any, so nothing is known.
 */
export function agentTelemetry(features: readonly string[]): boolean | null {
  return features.length ? features.includes(FEATURE_TELEMETRY_ENV) : null;
}

/** The runner's OTLP relay counters (§10), present while the profile has telemetry. */
export type ProfileTelemetryStats = { forwarded: number; dropped: number; retried: number; queued: number; lastError?: string };
/** runner → gw: how applying a hash went (`at`: ms since the epoch). */
export type ProfileStatusFrame = {
  t: 'profile_status';
  hash: string;
  state: ProfileState;
  steps: ProfileStep[];
  drift?: ProfileDrift[];
  telemetry?: ProfileTelemetryStats;
  at: number;
};

/** The frame web sends for an effective profile. */
export function profileFrame(e: { hash: string; doc: ProfileDoc; locked?: Record<ProfileKey, ProfileScope>; secrets?: Record<string, number> }, version: number): ProfileFrame {
  const locked = Object.keys(e.locked ?? {}).sort();
  const secrets = e.secrets ?? {};
  return {
    t: 'profile', v: 1, hash: e.hash, version, doc: e.doc,
    ...(locked.length ? { locked } : {}),
    ...(Object.keys(secrets).length ? { secrets } : {}),
  };
}

const cut = (s: unknown, n: number): string | undefined => (typeof s === 'string' ? s.slice(0, n) : undefined);
const KEY = /^(plugins|env|scripts|models|managed)\.[A-Za-z0-9_-]{1,64}$|^telemetry$/;

/**
 * A runner's `profile_status`, rebuilt from what is named (the gateway and
 * web store only this). null: not a status this side understands.
 * A step or drift item that is junk is dropped; errors and details are cut to 500 characters.
 */
export function parseProfileStatus(f: Record<string, unknown>): ProfileStatusFrame | null {
  if (f.t !== 'profile_status' || typeof f.hash !== 'string' || !HASH.test(f.hash)) return null;
  if (!(PROFILE_STATES as readonly unknown[]).includes(f.state)) return null;
  if (typeof f.at !== 'number' || !Number.isFinite(f.at) || f.at < 0) return null;
  if (!Array.isArray(f.steps)) return null;
  const steps: ProfileStep[] = [];
  for (const s of f.steps.slice(0, MAX_PROFILE_STEPS)) {
    if (!s || typeof s !== 'object') continue;
    const o = s as Record<string, unknown>;
    if (typeof o.entry !== 'string' || !KEY.test(o.entry) || !(PROFILE_STEP_RESULTS as readonly unknown[]).includes(o.result)) continue;
    const ms = typeof o.ms === 'number' && Number.isFinite(o.ms) && o.ms >= 0 ? Math.round(o.ms) : 0;
    const error = cut(o.error, 500);
    steps.push({ entry: o.entry, result: o.result as ProfileStepResult, ms, ...(error ? { error } : {}) });
  }
  const out: ProfileStatusFrame = { t: 'profile_status', hash: f.hash, state: f.state as ProfileState, steps, at: Math.round(f.at) };
  if (Array.isArray(f.drift)) {
    const drift: ProfileDrift[] = [];
    for (const d of f.drift.slice(0, MAX_PROFILE_STEPS)) {
      const o = (d && typeof d === 'object' ? d : {}) as Record<string, unknown>;
      if (typeof o.entry === 'string' && KEY.test(o.entry) && typeof o.detail === 'string') drift.push({ entry: o.entry, detail: o.detail.slice(0, 500) });
    }
    if (drift.length) out.drift = drift;
  }
  if (f.telemetry && typeof f.telemetry === 'object') {
    const t = f.telemetry as Record<string, unknown>;
    const n = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) && v >= 0 ? Math.round(v) : 0);
    const lastError = cut(t.lastError, 300);
    out.telemetry = { forwarded: n(t.forwarded), dropped: n(t.dropped), retried: n(t.retried), queued: n(t.queued), ...(lastError ? { lastError } : {}) };
  }
  return out;
}

// ── per-machine status (§7.2 drift, §5 runs; plan item status) ─────────────

/** Web-only runner method (through `machine.call`): apply the held profile again; `repair` also puts drifted entries back. */
export const PROFILE_APPLY_METHOD = 'profile.apply';
/** Log text in one `profile_log` frame at most (bytes). */
export const PROFILE_LOG_CHUNK = 16 * 1024;
/** A run's whole log, as the runner keeps it (`<state>/profile/logs/<id>.log`) and web stores it. */
export const PROFILE_LOG_MAX = 64 * 1024 + 64;
/** Runs web keeps per (machine, script). */
export const PROFILE_RUNS_KEPT = 20;
const RUN_ID = /^[A-Za-z0-9_-]{1,64}$/;

/**
 * runner → gw: one piece of a script run's log, already masked by the
 * runner. Chunks of a run share `runId` and count up from `seq` 0; the last
 * carries `end` (`exitCode` null: killed or never started; times in ms).
 */
export type ProfileLogFrame = {
  t: 'profile_log';
  hash: string;
  scriptId: string;
  runId: string;
  seq: number;
  chunk: string;
  end?: { exitCode: number | null; startedAt: number; endedAt: number };
};

const ms = (v: unknown): v is number => typeof v === 'number' && Number.isFinite(v) && v >= 0;

/** A runner's `profile_log`, rebuilt from what is named. null: not one this side understands. */
export function parseProfileLog(f: Record<string, unknown>): ProfileLogFrame | null {
  if (f.t !== 'profile_log' || typeof f.hash !== 'string' || !HASH.test(f.hash)) return null;
  if (typeof f.scriptId !== 'string' || !SCRIPT_ID.test(f.scriptId) || typeof f.runId !== 'string' || !RUN_ID.test(f.runId)) return null;
  if (!Number.isInteger(f.seq) || (f.seq as number) < 0 || (f.seq as number) > 64) return null;
  if (typeof f.chunk !== 'string' || bytes(f.chunk) > PROFILE_LOG_CHUNK) return null;
  const out: ProfileLogFrame = { t: 'profile_log', hash: f.hash, scriptId: f.scriptId, runId: f.runId, seq: f.seq as number, chunk: f.chunk };
  if (f.end !== undefined) {
    const e = (f.end && typeof f.end === 'object' ? f.end : {}) as Record<string, unknown>;
    const code = e.exitCode === null ? null : Number.isInteger(e.exitCode) ? (e.exitCode as number) : undefined;
    if (code === undefined || !ms(e.startedAt) || !ms(e.endedAt)) return null;
    out.end = { exitCode: code, startedAt: Math.round(e.startedAt), endedAt: Math.round(e.endedAt) };
  }
  return out;
}
