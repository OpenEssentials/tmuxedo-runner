/**
 * A workflow run as clients read it (docs/protocol.md "Workflow runs",
 * `workflow.start` / `workflow.get`, Rust: runner/crates/runner/src/workflow/run.rs
 * and runner/crates/protocol/src/runs.rs).
 */

export const RUN_STARTED = 'run_started';
export const RUN_STEP_CHANGED = 'run_step_changed';
export const RUN_ENDED = 'run_ended';
/** Hello feature: this runner sends `run` frames (a gateway that relays them names it in `welcome`). */
export const RUNS_FEATURE = 'runs';
/** A run frame's limits: a team this large can't be written (schema), so more is junk. */
export const RUN_FRAME_MAX_NODES = 256;
export const RUN_FRAME_MAX_BRANCHES = 256;

export type RunStatus = 'running' | 'waiting' | 'done' | 'failed' | 'cancelled';
export type NodeStatus = 'waiting' | 'working' | 'blocked' | 'done' | 'failed' | 'skipped' | 'cancelled';
/** `blocked`: the agent waits for someone. `interrupted`: a restart left it unclear, and a person decides. */
export type BranchStatus = 'waiting' | 'starting' | 'working' | 'blocked' | 'interrupted' | 'done' | 'failed' | 'cancelled' | 'skipped';

/** Tokens and an estimated cost from an agent's own telemetry (the runner's local OTLP receiver). */
export interface RunUsage {
  tokens: number;
  /** US dollars at list price: an estimate, never a bill. */
  costUsd: number;
  /** An API-key login (pay per use): counts against the run's spend cap. */
  metered: boolean;
}

/** The most a spend cap may be (US dollars). */
export const SPEND_CAP_MAX_USD = 100_000;

export interface RunBranch {
  i: number;
  plugin: string | null;
  worktree: string | null;
  worktreePath?: string | null;
  cwd?: string | null;
  paneId: string | null;
  status: BranchStatus;
  since: string;
  diffPath?: string;
  /** A stable word: `pane_gone`, `agent_exited`, `agent_not_ready`, `limit`, `turn_failed`, `process_lost`, `restart_while_creating`, `restart_while_prompting`, `unsure_after_restart`, … */
  reason?: string | null;
  usage?: RunUsage;
}

export interface RunNode {
  stepId: string;
  kind: 'agent' | 'gate';
  status: NodeStatus;
  after?: string[];
  branches: RunBranch[];
  /** The open item of a gate. */
  gateItemId?: string;
  /** The open review of a finished step. */
  reviewItemId?: string;
  /** `denied`: a person said no at the gate. */
  reason?: string;
  /** What the team calls this step, when it says. */
  title?: string;
  /** The role it runs as. */
  role?: string;
}

export interface WorkflowRun {
  id: string;
  name: string;
  source: { kind: 'library' | 'repo'; repoKey?: string; path?: string; hash: string };
  teamHash: string;
  /** The versions kept at start; the documents stay on the machine. */
  roles: Array<{ id: string; ref: string; version: number; hash: string }>;
  status: RunStatus;
  reason?: string;
  startedAt: string;
  endedAt?: string;
  /** Where the team's author put each step on the canvas. */
  layout?: Record<string, [number, number]>;
  nodes: RunNode[];
  /** Every branch's usage added up. */
  usage?: RunUsage;
  /** The run stops when its metered cost reaches this (US dollars). */
  spendCapUsd?: number;
}

/** `run`: all of one run as it stands; replaces what a client holds for that id. Status only, never a prompt or input. */
export interface RunFrame {
  t: 'run';
  id: string;
  name: string;
  status: RunStatus;
  reason?: string;
  startedAt: string;
  endedAt?: string;
  source: 'library' | 'repo';
  layout: Record<string, [number, number]>;
  nodes: RunNode[];
  usage?: RunUsage;
  spendCapUsd?: number;
}

const RUN_STATUSES: readonly string[] = ['running', 'waiting', 'done', 'failed', 'cancelled'];
const NODE_STATUSES: readonly string[] = ['waiting', 'working', 'blocked', 'done', 'failed', 'skipped', 'cancelled'];
const BRANCH_STATUSES: readonly string[] = ['waiting', 'starting', 'working', 'blocked', 'interrupted', 'done', 'failed', 'cancelled', 'skipped'];

const short = (x: unknown, max = 512): x is string => typeof x === 'string' && x.length <= max;
const maybe = (x: unknown, max = 512): boolean => x === undefined || x === null || short(x, max);
const copy = <K extends string>(into: Record<string, unknown>, from: Record<string, unknown>, keys: readonly K[]) => {
  for (const k of keys) if (typeof from[k] === 'string') into[k] = from[k];
};

/** A usage as sent, rebuilt; undefined when absent or not sane (it never voids the frame). */
export function parseRunUsage(v: unknown): RunUsage | undefined {
  if (!v || typeof v !== 'object') return undefined;
  const u = v as Record<string, unknown>;
  const n = u.tokens;
  const c = u.costUsd;
  if (!Number.isSafeInteger(n) || (n as number) < 0 || typeof c !== 'number' || !Number.isFinite(c) || c < 0 || c > 1e9) return undefined;
  return { tokens: n as number, costUsd: c, metered: u.metered === true };
}

const capOk = (x: unknown): x is number => typeof x === 'number' && Number.isFinite(x) && x > 0 && x <= SPEND_CAP_MAX_USD;

function parseBranch(v: unknown): RunBranch | null {
  if (!v || typeof v !== 'object') return null;
  const b = v as Record<string, unknown>;
  if (!Number.isSafeInteger(b.i) || (b.i as number) < 1) return null;
  if (!BRANCH_STATUSES.includes(b.status as string) || !short(b.since, 64)) return null;
  if (![b.plugin, b.worktree, b.paneId].every((x) => maybe(x, 255)) || !maybe(b.reason, 64) || !maybe(b.diffPath, 4096)) return null;
  const out: RunBranch = {
    i: b.i as number, plugin: (b.plugin as string | null | undefined) ?? null, worktree: (b.worktree as string | null | undefined) ?? null,
    paneId: (b.paneId as string | null | undefined) ?? null, status: b.status as BranchStatus, since: b.since as string,
  };
  copy(out as unknown as Record<string, unknown>, b, ['reason', 'diffPath']);
  const usage = parseRunUsage(b.usage);
  if (usage) out.usage = usage;
  return out;
}

function parseNode(v: unknown): RunNode | null {
  if (!v || typeof v !== 'object') return null;
  const n = v as Record<string, unknown>;
  if (!short(n.stepId, 128) || (n.kind !== 'agent' && n.kind !== 'gate') || !NODE_STATUSES.includes(n.status as string)) return null;
  if (!Array.isArray(n.branches) || n.branches.length > RUN_FRAME_MAX_BRANCHES) return null;
  if (n.after !== undefined && !(Array.isArray(n.after) && n.after.length <= RUN_FRAME_MAX_NODES && n.after.every((a) => short(a, 128)))) return null;
  if (![n.title, n.role, n.reason, n.gateItemId, n.reviewItemId].every((x) => maybe(x, 512))) return null;
  const branches: RunBranch[] = [];
  for (const b of n.branches) {
    const parsed = parseBranch(b);
    if (!parsed) return null;
    branches.push(parsed);
  }
  const out: RunNode = { stepId: n.stepId, kind: n.kind, status: n.status as NodeStatus, after: (n.after as string[] | undefined) ?? [], branches };
  copy(out as unknown as Record<string, unknown>, n, ['title', 'role', 'reason', 'gateItemId', 'reviewItemId']);
  return out;
}

/** A runner `run` frame, rebuilt so that only what is named here is passed on; null when it is junk. */
export function parseRunFrame(o: Record<string, unknown>): RunFrame | null {
  if (!short(o.id, 20) || !/^[0-9]+$/.test(o.id) || !short(o.name, 256) || !RUN_STATUSES.includes(o.status as string)) return null;
  if (!short(o.startedAt, 64) || !maybe(o.endedAt, 64) || !maybe(o.reason, 256)) return null;
  if (o.source !== 'library' && o.source !== 'repo') return null;
  if (!Array.isArray(o.nodes) || o.nodes.length > RUN_FRAME_MAX_NODES) return null;
  const nodes: RunNode[] = [];
  for (const x of o.nodes) {
    const n = parseNode(x);
    if (!n) return null;
    nodes.push(n);
  }
  const layout: Record<string, [number, number]> = {};
  if (o.layout !== undefined) {
    if (!o.layout || typeof o.layout !== 'object' || Array.isArray(o.layout)) return null;
    const entries = Object.entries(o.layout as Record<string, unknown>);
    if (entries.length > RUN_FRAME_MAX_NODES) return null;
    for (const [k, xy] of entries) {
      if (!Array.isArray(xy) || xy.length !== 2 || !xy.every((c) => typeof c === 'number' && Number.isFinite(c))) return null;
      layout[k] = [xy[0] as number, xy[1] as number];
    }
  }
  const out: RunFrame = { t: 'run', id: o.id, name: o.name, status: o.status as RunStatus, startedAt: o.startedAt, source: o.source, layout, nodes };
  copy(out as unknown as Record<string, unknown>, o, ['reason', 'endedAt']);
  const usage = parseRunUsage(o.usage);
  if (usage) out.usage = usage;
  if (capOk(o.spendCapUsd)) out.spendCapUsd = o.spendCapUsd;
  return out;
}

/** What a client holds of a run from a frame: the same shape as `workflow.get`'s run, minus what only that has. */
export function runFromFrame(f: RunFrame, prior?: WorkflowRun): WorkflowRun {
  const { t: _t, source, ...rest } = f;
  void _t;
  return {
    ...rest,
    source: prior?.source ?? { kind: source, hash: '' },
    teamHash: prior?.teamHash ?? '',
    roles: prior?.roles ?? [],
  };
}

/** `Pane.workflow`. */
export interface PaneWorkflow { runId: string; stepId: string; index: number }

/** A team file a repository offers (`workflow.repo_list`). */
export interface RepoWorkflow {
  path: string;
  name: string | null;
  hash: string;
  approved: boolean;
  text: string;
  /** The version last approved, when this one isn't: what a review compares with. */
  previous?: { hash: string; text: string; approvedAt: string };
}
