/**
 * The `run` frame against fixtures/workflow-run.json (the Rust side checks the
 * same file in runner/crates/protocol/tests/runs.rs).
 */
import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { parseRunnerFrame } from '../src/frames.js';
import { parseRunFrame, parseRunUsage, runFromFrame, RUN_FRAME_MAX_NODES, type RunFrame, type WorkflowRun } from '../src/workflow-run.js';

const fx = JSON.parse(readFileSync(new URL('../fixtures/workflow-run.json', import.meta.url), 'utf8')).frames;

describe('the run frame', () => {
  it('passes each valid frame through unchanged', () => {
    for (const [name, f] of Object.entries(fx.valid as Record<string, Record<string, unknown>>)) {
      expect(parseRunFrame(f), name).toEqual(f);
      expect(parseRunnerFrame(JSON.stringify(f)).ok, name).toBe(true);
    }
  });

  it('refuses junk', () => {
    for (const j of fx.junk as Array<{ why: string; frame: Record<string, unknown> }>) {
      expect(parseRunFrame(j.frame), j.why).toBeNull();
    }
  });

  it('passes on only what it names: never a prompt, an input or the team', () => {
    expect(parseRunFrame(fx.extra_fields_dropped.in)).toEqual(fx.extra_fields_dropped.out);
  });

  it('refuses more steps than a team can have', () => {
    const f = { ...fx.valid.ended, nodes: new Array(RUN_FRAME_MAX_NODES + 1).fill(fx.valid.ended.nodes[0]) };
    expect(parseRunFrame(f)).toBeNull();
  });

  it('a frame replaces what a client holds, keeping what only workflow.get has', () => {
    const f = fx.valid.at_a_gate as RunFrame;
    const prior = { source: { kind: 'library', hash: 'h' }, teamHash: 'th', roles: [{ id: 'r', ref: 'r', version: 1, hash: 'x' }] } as unknown as WorkflowRun;
    const run = runFromFrame(f, prior);
    expect(run.teamHash).toBe('th');
    expect(run.source.hash).toBe('h');
    expect(run.nodes).toEqual(f.nodes);
    expect('t' in run).toBe(false);
    expect(runFromFrame(f).source).toEqual({ kind: 'library', hash: '' });
  });
});

describe('usage and the spend cap on a run frame', () => {
  const base = fx.valid.at_a_gate as Record<string, unknown>;
  it('a usage or cap that is not sane is dropped, never the frame', () => {
    const f = parseRunFrame({ ...base, usage: { tokens: -1, costUsd: 1 }, spendCapUsd: 0 });
    expect(f).not.toBeNull();
    expect(f!.usage).toBeUndefined();
    expect(f!.spendCapUsd).toBeUndefined();
    expect(parseRunFrame({ ...base, spendCapUsd: 1e9 })!.spendCapUsd).toBeUndefined();
    expect(parseRunFrame({ ...base, usage: { tokens: 1, costUsd: Number.NaN } })!.usage).toBeUndefined();
  });
  it('metered is only ever true when it says so', () => {
    expect(parseRunUsage({ tokens: 3, costUsd: 0.5, metered: 'yes' })).toEqual({ tokens: 3, costUsd: 0.5, metered: false });
    expect(parseRunUsage({ tokens: 3, costUsd: 0.5, metered: true, extra: 1 })).toEqual({ tokens: 3, costUsd: 0.5, metered: true });
  });
});
