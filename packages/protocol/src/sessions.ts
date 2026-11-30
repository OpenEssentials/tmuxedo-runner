/**
 * Per-machine session limit (docs/protocol.md "Session limit",
 * docs/design/multi-agent-workflows.md §4.6).
 *
 * A machine may cap how many AGENT sessions run on it at once: agents in
 * panes, agent chats, and the headless agent tasks and background sessions
 * the runner opens (each is a pane or a chat). Plain shell panes never count.
 *
 * Two caps, the lower wins:
 *  - `serverLimit`: set on the web/mobile machine settings, sent to the
 *    runner in `config.maxSessions` (null = unlimited);
 *  - `localLimit`: set at the machine (`tmuxedo config set max-sessions`,
 *    runner.toml `max_sessions`), which web cannot raise.
 *
 * The runner is the authority: it refuses every start path with
 * `machine_session_limit`. The gateway and web check its last `sessions`
 * report first so the person sees the refusal before anything is sent.
 */

/** The error code every refusal carries (runner, gateway, web, CLI). */
export const MACHINE_SESSION_LIMIT = 'machine_session_limit';
/** The hello feature of a runner that counts sessions and sends `sessions` frames. */
export const SESSION_LIMIT_FEATURE = 'session_limit';
/** Bounds of a set limit (null = unlimited). */
export const SESSION_LIMIT_MIN = 1;
export const SESSION_LIMIT_MAX = 64;

/**
 * Runner methods that start an agent session. A `task.start` counts only
 * when `kind` is `agent` (a command task is not an agent).
 */
export const SESSION_START_METHODS: readonly string[] = ['agent.start', 'chat.start', 'agent.background_open', 'task.start', 'workflow.start'];

/** Does this call start an agent session (and so meet the limit)? */
export function startsSession(method: string, params?: unknown): boolean {
  if (!SESSION_START_METHODS.includes(method)) return false;
  if (method === 'task.start') return !!params && typeof params === 'object' && (params as { kind?: unknown }).kind === 'agent';
  return true;
}

/** The runner's `sessions` frame (runner → gateway → clients, and web's machine-state). */
export interface SessionsReport {
  /** Agent sessions running now (reservations of starts in flight included). */
  running: number;
  /** The effective cap: the lower of the two; null = unlimited. */
  limit: number | null;
  /** The cap set at the machine; null = none. */
  localLimit: number | null;
  /** The cap web sent (`config.maxSessions`); null = unlimited. */
  serverLimit: number | null;
}

/** A limit value (1–64) or null; anything else → undefined (invalid). */
export function parseSessionLimit(v: unknown): number | null | undefined {
  if (v === null || v === 'unlimited') return null;
  if (typeof v === 'number' && Number.isInteger(v) && v >= SESSION_LIMIT_MIN && v <= SESSION_LIMIT_MAX) return v;
  return undefined;
}

const count = (v: unknown): number | undefined => (typeof v === 'number' && Number.isInteger(v) && v >= 0 && v <= 100_000 ? v : undefined);

/** A checked `sessions` frame (or record), or null for junk. Never throws. */
export function parseSessionsReport(v: unknown): SessionsReport | null {
  if (!v || typeof v !== 'object') return null;
  const o = v as Record<string, unknown>;
  const running = count(o.running);
  const limit = parseSessionLimit(o.limit ?? null);
  const localLimit = parseSessionLimit(o.localLimit ?? null);
  const serverLimit = parseSessionLimit(o.serverLimit ?? null);
  if (running === undefined || limit === undefined || localLimit === undefined || serverLimit === undefined) return null;
  return { running, limit, localLimit, serverLimit };
}

/** The lower of two caps (null = unlimited). */
export function effectiveLimit(a: number | null, b: number | null): number | null {
  if (a === null) return b;
  if (b === null) return a;
  return Math.min(a, b);
}

/** Is the machine full by this report? */
export function sessionsFull(r: SessionsReport | null | undefined): boolean {
  return !!r && r.limit !== null && r.running >= r.limit;
}

/**
 * The refusal's words. `local`: the machine's own cap is the binding one,
 * so the way out is at the machine, not on the website.
 */
export function sessionLimitMessage(name: string, limit: number, local = false): string {
  const n = `${limit} session${limit === 1 ? '' : 's'}`;
  const raise = local ? 'raise the limit on the machine (tmuxedo config set max-sessions)' : "raise the limit in the machine's settings";
  return `${name || 'This machine'} is at its limit of ${n}. Close one, or ${raise}.`;
}

/** The refusal for a full report (null when not full). */
export function sessionLimitRefusal(name: string, r: SessionsReport | null | undefined): { code: typeof MACHINE_SESSION_LIMIT; message: string } | null {
  if (!r || !sessionsFull(r)) return null;
  const local = r.localLimit !== null && (r.serverLimit === null || r.localLimit < r.serverLimit);
  return { code: MACHINE_SESSION_LIMIT, message: sessionLimitMessage(name, r.limit!, local) };
}

/** "2 of 4 running" / "2 running" (unlimited). */
export function sessionsText(r: SessionsReport): string {
  return r.limit === null ? `${r.running} running` : `${r.running} of ${r.limit} running`;
}

/** "Limited to 3 on this machine" when the machine's own cap is below web's (or web says unlimited). */
export function localCapText(r: SessionsReport): string | null {
  if (r.localLimit === null) return null;
  if (r.serverLimit !== null && r.localLimit >= r.serverLimit) return null;
  return `Limited to ${r.localLimit} on this machine`;
}
