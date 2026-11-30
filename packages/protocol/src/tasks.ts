/**
 * Headless tasks (docs/design/headless-tasks.md): the runner's `task.*`
 * methods. `runner/crates/runner/src/task.rs` is the machine's side and
 * `runner/api/runner-api.schema.json` the contract.
 *
 * A machine runs tasks only when its own owner turned automation on with at
 * least one label (`hello.runner.automation.labels`). The server's policy for
 * a service account travels inside each `task.start` (labels, roots, allowed
 * commands and agents) and the runner checks it again on the machine.
 */

/** Every task method. */
export const TASK_METHODS: readonly string[] = ['task.start', 'task.get', 'task.list', 'task.cancel', 'task.takeover', 'task.handback'];
/** Methods that change a task: through web only, never a client socket. */
export const TASK_WEB_ONLY_METHODS: readonly string[] = ['task.start', 'task.cancel'];

export const TASK_ID_RE = /^[A-Za-z0-9_-]{1,64}$/;
export const TASK_MIN_TIMEOUT_MS = 1000;
export const TASK_MAX_TIMEOUT_MS = 24 * 60 * 60 * 1000;
/** A machine's automation label: 1–32 of a-z, 0-9 and `-`, starting with a letter or digit. */
export const AUTOMATION_LABEL_RE = /^[a-z0-9][a-z0-9-]{0,31}$/;
export const MAX_AUTOMATION_LABELS = 16;

/** Chat modes a task's agent may run in; never one that approves tools by itself. */
export const TASK_AGENT_MODES = ['ask_first', 'plan_first', 'auto_edit'] as const;
export type TaskAgentMode = (typeof TASK_AGENT_MODES)[number];

/**
 * Where a task (its command, or its agent) runs (docs/design/headless-tasks.md "isolation per policy"):
 * as the runner's user, as a separate OS user, or in a container, each only on a
 * machine whose owner set it up. `vm` is designed, not built.
 */
export const TASK_ISOLATION_MODES = ['none', 'user', 'container'] as const;
export type TaskIsolation = (typeof TASK_ISOLATION_MODES)[number];

export type TaskKind = 'command' | 'agent';
export type TaskStatus = 'running' | 'done' | 'failed' | 'cancelled' | 'timed_out';
export type TaskReasonCode = 'exit_status' | 'spawn_failed' | 'timeout' | 'permission_needed' | 'permission_never' | 'ask_timed_out' | 'taken_over' | 'closed' | 'lost';
export const TASK_FINAL_STATUSES: readonly TaskStatus[] = ['done', 'failed', 'cancelled', 'timed_out'];

/** `task.start` params (snake_case on the wire). */
export interface TaskStartParams {
  task_id: string;
  kind: TaskKind;
  /** The labels the policy allows; the machine must carry one of them. */
  labels: string[];
  /** Where it runs: one of `cwd` or `worktree`. */
  cwd?: string;
  /** A fresh worktree of `repo` (under `roots`) on a new branch (default `task/<task_id>`). */
  worktree?: TaskWorktreeRequest;
  roots: string[];
  argv?: string[];
  allowed_commands?: string[];
  agent?: string;
  allowed_agents?: string[];
  mode?: TaskAgentMode;
  text?: string;
  label?: string;
  timeout_ms?: number;
  /** Vault secret names the runner fetches for this task (purpose `task`) and sets in its environment only. */
  secrets?: string[];
  /**
   * Command tasks: SSH key ids (up to 8) the runner's ssh-agent offers to this
   * task's pane only, while it runs. Only to runners whose hello says
   * `automation.ssh_keys` (see automationSshKeys).
   */
  ssh_keys?: string[];
  /**
   * Agent tasks: permission classes (`normal` or a needs RISK_CLASSES entry)
   * left to the machine's owner as a needs-you item; the task fails
   * `ask_timed_out` if nobody answers within `ask_timeout_ms`. Any other
   * prompt is denied and fails the task `permission_needed`.
   */
  ask_classes?: string[];
  ask_timeout_ms?: number;
  /** Agent tasks: classes denied outright (`permission_never`), even if asked. */
  never_classes?: string[];
  /**
   * Agent tasks: what the agent may do without asking; the runner answers a
   * matching normal-risk request itself (§5 "the permission profile").
   */
  allow_tools?: TaskToolRule[];
  /** Files (relative to `cwd`) the runner copies to the project's outbox, hashed, when the task ends. */
  artifacts?: string[];
  /** The artifacts' total size limit; required with `artifacts`. */
  max_artifact_bytes?: number;
  /** The output tail kept in the result, at most the runner's own 64 KiB. */
  max_output_bytes?: number;
  /** The isolation mode, command or agent task (absent = `none`); refused `isolation_unavailable` where not set up (and by runners older than agent isolation, for an agent task). */
  isolation?: TaskIsolation;
}

/** One collected artifact (SHA-256 in lowercase hex), or why it was not collected. */
export type TaskArtifact =
  | { path: string; project: string; name: string; size: number; sha256: string }
  | { path: string; refused: 'not_found' | 'file_refused' | 'too_large' | 'not_supported' };

/** `read`/`edit`: files under the roots; `run`: a command starting with `command`'s words. */
export interface TaskToolRule {
  tool: 'read' | 'edit' | 'run';
  command?: string[];
}

/** `task.start`'s worktree: the repository (its top folder), the new branch, the commit to start from (default HEAD). */
export interface TaskWorktreeRequest {
  repo: string;
  branch?: string;
  base?: string;
}

/** The worktree a task ran in; kept after the task for review. `head` is null while it runs. */
export interface TaskWorktree {
  repo: string;
  path: string;
  branch: string;
  base: string;
  base_commit: string;
  head: string | null;
}

/** A person took the task over (`by` is a label, not an identity); `until` null while they hold it. */
export interface TaskTakeover {
  by: string;
  at: string;
  until: string | null;
}

/** Longest `by` on `task.takeover`. */
export const TASK_TAKEOVER_BY_MAX = 64;

/** A task as the runner reports it (`task_info.task`). */
export interface TaskInfo {
  task_id: string;
  kind: TaskKind;
  label: string;
  cwd: string;
  status: TaskStatus;
  reason_code: TaskReasonCode | null;
  reason: string | null;
  exit_code: number | null;
  signal: string | null;
  output: string | null;
  output_truncated: boolean;
  /** Absent from runners without artifacts. */
  artifacts?: TaskArtifact[];
  pane_id: string | null;
  session_id: string | null;
  started_at: string;
  ended_at: string | null;
  /** Absent from runners without worktree targets. */
  worktree?: TaskWorktree | null;
  /** Absent from runners without takeovers. */
  takeovers?: TaskTakeover[];
  /** Absent from runners without isolation (= `none`). */
  isolation?: TaskIsolation;
}

/** The machine's automation labels from its hello; [] when it never turned automation on. */
export function automationLabels(hello: unknown): string[] {
  const a = hello && typeof hello === 'object' ? (hello as { automation?: unknown }).automation : undefined;
  if (!a || typeof a !== 'object') return [];
  const labels = (a as { labels?: unknown }).labels;
  if (!Array.isArray(labels)) return [];
  const out: string[] = [];
  for (const l of labels) {
    if (typeof l === 'string' && AUTOMATION_LABEL_RE.test(l) && !out.includes(l)) out.push(l);
    if (out.length >= MAX_AUTOMATION_LABELS) break;
  }
  return out;
}

/** The isolation modes the machine's owner set up, from its hello (`none` implied, not listed); [] for older runners. */
export function automationIsolation(hello: unknown): TaskIsolation[] {
  const a = hello && typeof hello === 'object' ? (hello as { automation?: unknown }).automation : undefined;
  if (!a || typeof a !== 'object') return [];
  const modes = (a as { isolation?: unknown }).isolation;
  if (!Array.isArray(modes)) return [];
  const out: TaskIsolation[] = [];
  for (const m of modes) {
    if ((m === 'user' || m === 'container') && !out.includes(m)) out.push(m);
  }
  return out;
}

/** Whether the machine's runner hands SSH keys to tasks (hello `automation.ssh_keys`); false for older runners. */
export function automationSshKeys(hello: unknown): boolean {
  const a = hello && typeof hello === 'object' ? (hello as { automation?: unknown }).automation : undefined;
  return !!a && typeof a === 'object' && (a as { ssh_keys?: unknown }).ssh_keys === true;
}
