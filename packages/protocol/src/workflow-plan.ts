/**
 * `workflow.plan`, the dry run of a team: docs/protocol.md "Workflow dry run".
 * `runner/crates/runner/src/workflow/` is the machine's side and
 * `runner/api/runner-api.schema.json` the contract.
 */

export interface WorkflowPlanPane {
  step: string;
  /** 1-based with a fan-out, else null. */
  branch: number | null;
  /** Null: a role for any CLI, and no CLI is ready here. */
  plugin: string | null;
  role: { id: string; ref: string; version: number; hash: string } | null;
  helpers: string[];
  worktree: string | null;
  cwd: string | null;
  title?: string;
  /** Role fields this CLI can't take on a pane. */
  not_applied?: string[];
}

export interface WorkflowPlanWorktree {
  step: string;
  branch_index: number;
  /** Holds `{run}` in a dry run. */
  branch: string;
  path: string;
  repo: string;
  base: string;
  base_branch: string | null;
}

export interface WorkflowPlanFile {
  kind: 'role_instructions' | 'generated' | 'outbox' | 'run_record';
  path: string;
  plugin?: string;
  when: 'at_start' | 'after_step';
  exists: boolean;
}

export interface WorkflowPlanCheck {
  plugin: string;
  name: string;
  version: string | null;
  auth_state: string | null;
  installed: boolean;
  /** Null when the runner doesn't track this CLI's login. */
  signed_in: boolean | null;
}

/** The header's estimate. */
export interface WorkflowPlanMemory {
  peak_agents: number;
  per_agent_bytes: number;
  peak_bytes: number;
  free_bytes: number | null;
  level: 'ok' | 'tight' | 'over' | 'unknown';
  cost: null;
}

export interface WorkflowPlanProblem {
  severity: 'error' | 'blocks_run' | 'warning' | 'info';
  code: string;
  path: string;
  message: string;
  fixes: string[];
  line?: number;
  step?: string;
  branch?: number;
  steps?: string[];
  /** The helper role it is about, by role id. */
  helper?: string;
}

export interface WorkflowPlan {
  type: 'workflow_plan';
  name: string | null;
  run: string | null;
  unknown: string[];
  panes: WorkflowPlanPane[];
  worktrees: WorkflowPlanWorktree[];
  files: WorkflowPlanFile[];
  roles: Array<{ id: string; ref: string; version: number; hash: string }>;
  checks: WorkflowPlanCheck[];
  memory: WorkflowPlanMemory | null;
  cost: null;
  problems: WorkflowPlanProblem[];
  can_run: boolean;
}
