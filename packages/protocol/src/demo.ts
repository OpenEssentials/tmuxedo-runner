/**
 * Simulated demo machines (review accounts, queue 3d; Showcase, slice 1a):
 * their fixed identity and topology, shared by the gateway's simulator
 * (gateway/src/demo.ts), which plays the runner side, and web, which seeds
 * the projection when it creates the machines so the first screen is not
 * empty.
 *
 * A review account has a SCENARIO:
 *   - `review`: one machine, `tmuxedo-demo` (profile `review`), as it always was;
 *   - `showcase`: three machines, `studio`, `devbox` (looks Hosted) and
 *     `laptop`, each with a `driftwood` workspace holding several agent panes.
 *
 * Each machine has a PROFILE (DemoProfile): hostname, cwd, tabs, panes and
 * which panes hold an agent, of which kind, starting in which phase. Web
 * stores the profile key on the machine row (`Machine.demoProfile`, null =
 * `review`) and vouches for it to the gateway (ticket `demoProfiles`, RPC
 * `demo.profile`).
 *
 * Nothing here runs anything: it is data. PURE, no I/O. Everything is
 * fictional: no real hosts, people or projects.
 */
import type { Agent, Layout, Pane, RunnerInfo, Tab, Workspace } from './frames.js';

/** The name the review scenario's one machine gets (the App Store review notes name it). */
export const DEMO_MACHINE_NAME = 'tmuxedo-demo';
/** `hello.runner.version` of the simulator; web shows it like any runner version. */
export const DEMO_RUNNER_VERSION = 'demo';
export const DEMO_HOSTNAME = 'tmuxedo-demo';
export const DEMO_CWD = '/home/reviewer/acme-api';

/** Pane ids of the review profile, in the runner's `w<n>:p<n>` form. */
export const DEMO_PANES = { shell: 'w1:p1', agent: 'w1:p2', notes: 'w1:p3' } as const;
export const DEMO_COLS = 100;
export const DEMO_ROWS = 30;

export type DemoScenario = 'review' | 'showcase';
export const DEMO_SCENARIOS = ['review', 'showcase'] as const satisfies readonly DemoScenario[];
export type DemoProfileKey = 'review' | 'studio' | 'devbox' | 'laptop';
/** Agent phases a profile may start a pane in. */
export type DemoPhase = 'working' | 'blocked' | 'done';

export interface DemoAgentDef {
  /** `claude` or `codex` (what the pane header and agent lists show). */
  kind: 'claude' | 'codex';
  /** The phase the pane starts in the first time the simulator runs. */
  start: DemoPhase;
  /** Which task of the script it starts at (so panes on one machine differ). */
  offset: number;
}

export interface DemoPaneDef {
  id: string;
  tabId: string;
  /** What the pane runs (`bash`, `claude`, `codex`). */
  command: string;
  title: string;
  /** Present on an agent pane. */
  agent?: DemoAgentDef;
  /** The dim first line of a shell pane. */
  intro?: string;
}

export interface DemoTabDef {
  id: string;
  name: string;
  layout: Layout;
  focusedPane: string;
}

export interface DemoProfile {
  key: DemoProfileKey;
  /** The machine's name in lists. */
  name: string;
  os: string;
  arch: string;
  hostname: string;
  /** The shell's user name. */
  user: string;
  cwd: string;
  /** The one workspace's name. */
  workspace: string;
  /** `hosted`: shown as Hosted (web, app) although it is a demo machine; null otherwise. */
  demoLook: 'hosted' | null;
  tabs: DemoTabDef[];
  panes: DemoPaneDef[];
  /** Files `ls` lists and `cat README.md` prints. */
  files: string[];
  readme: string;
}

const split = (dir: 'h' | 'v', a: Layout, b: Layout, ratio = 0.5): Layout => ({ dir, ratio, a, b });
const leaf = (pane: string): Layout => ({ pane });
const claude = (start: DemoPhase, offset: number): DemoAgentDef => ({ kind: 'claude', start, offset });

const REVIEW: DemoProfile = {
  key: 'review',
  name: DEMO_MACHINE_NAME,
  os: 'linux',
  arch: 'x86_64',
  hostname: DEMO_HOSTNAME,
  user: 'reviewer',
  cwd: DEMO_CWD,
  workspace: 'acme-api',
  demoLook: null,
  tabs: [
    { id: 'w1:t1', name: 'main', layout: split('h', leaf(DEMO_PANES.shell), leaf(DEMO_PANES.agent)), focusedPane: DEMO_PANES.agent },
    { id: 'w1:t2', name: 'notes', layout: leaf(DEMO_PANES.notes), focusedPane: DEMO_PANES.notes },
  ],
  panes: [
    { id: DEMO_PANES.shell, tabId: 'w1:t1', command: 'bash', title: 'shell', intro: 'tmuxedo demo machine: nothing typed here runs anywhere. Type help.' },
    { id: DEMO_PANES.agent, tabId: 'w1:t1', command: 'claude', title: 'claude', agent: claude('working', 0) },
    { id: DEMO_PANES.notes, tabId: 'w1:t2', command: 'bash', title: 'notes', intro: 'A second tab with one more (scripted) shell.' },
  ],
  files: ['README.md', 'package.json', 'src', 'tests'],
  readme: '# acme-api\n\nA small example project for the tmuxedo demo.',
};

const DRIFTWOOD_README = '# driftwood\n\nA small example shop app for the tmuxedo demo: an API, a web front end and tests.';
const DRIFTWOOD_FILES = ['README.md', 'package.json', 'api', 'web', 'tests'];
const SHELL_INTRO = 'tmuxedo demo machine: nothing typed here runs anywhere. Type help.';

/**
 * studio: a desktop Mac. Tab `main`: shell | agent (working). Tab `agents`:
 * agent (needs you) over agent (done).
 */
const STUDIO: DemoProfile = {
  key: 'studio',
  name: 'studio',
  os: 'macos',
  arch: 'aarch64',
  hostname: 'studio.local',
  user: 'dev',
  cwd: '/Users/dev/driftwood',
  workspace: 'driftwood',
  demoLook: null,
  tabs: [
    { id: 'w1:t1', name: 'main', layout: split('h', leaf('w1:p1'), leaf('w1:p2')), focusedPane: 'w1:p2' },
    { id: 'w1:t2', name: 'agents', layout: split('v', leaf('w1:p3'), leaf('w1:p4')), focusedPane: 'w1:p3' },
  ],
  panes: [
    { id: 'w1:p1', tabId: 'w1:t1', command: 'bash', title: 'shell', intro: SHELL_INTRO },
    { id: 'w1:p2', tabId: 'w1:t1', command: 'claude', title: 'api', agent: claude('working', 0) },
    { id: 'w1:p3', tabId: 'w1:t2', command: 'claude', title: 'release', agent: claude('blocked', 1) },
    { id: 'w1:p4', tabId: 'w1:t2', command: 'claude', title: 'cleanup', agent: claude('done', 2) },
  ],
  files: DRIFTWOOD_FILES,
  readme: DRIFTWOOD_README,
};

/** devbox: a Linux box shown as Hosted. Tab `main`: shell | Claude (working). Tab `codex`: one Codex pane (needs you). */
const DEVBOX: DemoProfile = {
  key: 'devbox',
  name: 'devbox',
  os: 'linux',
  arch: 'x86_64',
  hostname: 'devbox',
  user: 'dev',
  cwd: '/home/dev/driftwood',
  workspace: 'driftwood',
  demoLook: 'hosted',
  tabs: [
    { id: 'w1:t1', name: 'main', layout: split('h', leaf('w1:p1'), leaf('w1:p2')), focusedPane: 'w1:p2' },
    { id: 'w1:t2', name: 'codex', layout: leaf('w1:p3'), focusedPane: 'w1:p3' },
  ],
  panes: [
    { id: 'w1:p1', tabId: 'w1:t1', command: 'bash', title: 'shell', intro: SHELL_INTRO },
    { id: 'w1:p2', tabId: 'w1:t1', command: 'claude', title: 'web', agent: claude('working', 2) },
    { id: 'w1:p3', tabId: 'w1:t2', command: 'codex', title: 'codex', agent: { kind: 'codex', start: 'blocked', offset: 0 } },
  ],
  files: DRIFTWOOD_FILES,
  readme: DRIFTWOOD_README,
};

/** laptop: a Mac laptop. Tab `main`: agent (done). Tab `review`: agent (working) | shell. */
const LAPTOP: DemoProfile = {
  key: 'laptop',
  name: 'laptop',
  os: 'macos',
  arch: 'aarch64',
  hostname: 'laptop.local',
  user: 'dev',
  cwd: '/Users/dev/driftwood',
  workspace: 'driftwood',
  demoLook: null,
  tabs: [
    { id: 'w1:t1', name: 'main', layout: leaf('w1:p1'), focusedPane: 'w1:p1' },
    { id: 'w1:t2', name: 'review', layout: split('h', leaf('w1:p2'), leaf('w1:p3')), focusedPane: 'w1:p2' },
  ],
  panes: [
    { id: 'w1:p1', tabId: 'w1:t1', command: 'claude', title: 'docs', agent: claude('done', 0) },
    { id: 'w1:p2', tabId: 'w1:t2', command: 'claude', title: 'tests', agent: claude('working', 1) },
    { id: 'w1:p3', tabId: 'w1:t2', command: 'bash', title: 'shell', intro: SHELL_INTRO },
  ],
  files: DRIFTWOOD_FILES,
  readme: DRIFTWOOD_README,
};

export const DEMO_PROFILES: Readonly<Record<DemoProfileKey, DemoProfile>> = { review: REVIEW, studio: STUDIO, devbox: DEVBOX, laptop: LAPTOP };

/** The machines each scenario creates, in list order. */
export const DEMO_SCENARIO_PROFILES: Readonly<Record<DemoScenario, readonly DemoProfileKey[]>> = {
  review: ['review'],
  showcase: ['studio', 'devbox', 'laptop'],
};

export function isDemoScenario(v: unknown): v is DemoScenario {
  return v === 'review' || v === 'showcase';
}

/** A profile by key; anything unknown, null or missing is `review` (old tickets, old rows). */
export function demoProfile(key: unknown): DemoProfile {
  return typeof key === 'string' && Object.prototype.hasOwnProperty.call(DEMO_PROFILES, key) ? DEMO_PROFILES[key as DemoProfileKey] : REVIEW;
}

/** The profile's agent panes, in pane order. */
export function demoAgentPanes(profile: DemoProfile): DemoPaneDef[] {
  return profile.panes.filter((p) => p.agent);
}

export function demoHello(profile: DemoProfile, since: string): RunnerInfo {
  return {
    version: DEMO_RUNNER_VERSION,
    holderVersion: DEMO_RUNNER_VERSION,
    os: profile.os,
    arch: profile.arch,
    hostname: profile.hostname,
    claudeVersion: '2.1.0 (demo)',
    claudeAuth: { state: 'ok', reason: 'demo machine', since },
    features: ['glance'],
  };
}

export interface DemoTopology {
  t: 'topology';
  rev: number;
  workspaces: Workspace[];
  tabs: Tab[];
  panes: Pane[];
  focusedWorkspace: string;
}

/**
 * The profile's one workspace, its tabs and panes. `agent` gives each agent
 * pane's current state: one Agent for every agent pane, or a function of the
 * pane id (null = no agent reported yet).
 */
export function demoTopology(
  profile: DemoProfile,
  rev: number,
  agent: Agent | null | ((paneId: string) => Agent | null),
  size: { cols: number; rows: number } = { cols: DEMO_COLS, rows: DEMO_ROWS },
): DemoTopology {
  const agentOf = typeof agent === 'function' ? agent : () => agent;
  const first = profile.tabs[0]!;
  return {
    t: 'topology',
    rev,
    focusedWorkspace: 'w1',
    workspaces: [{ id: 'w1', name: profile.workspace, cwd: profile.cwd, position: 0, activeTab: first.id }],
    tabs: profile.tabs.map((t, i) => ({ id: t.id, workspaceId: 'w1', name: t.name, position: i, focusedPane: t.focusedPane, layout: t.layout })),
    panes: profile.panes.map((p) => ({
      id: p.id, tabId: p.tabId, cwd: profile.cwd, command: p.command, title: p.title, cols: size.cols, rows: size.rows,
      agent: p.agent ? agentOf(p.id) : null,
    })),
  };
}
