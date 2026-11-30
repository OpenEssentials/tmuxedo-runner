import { describe, expect, it } from 'vitest';
import {
  effectiveLimit, localCapText, MACHINE_SESSION_LIMIT, parseSessionLimit, parseSessionsReport, sessionLimitMessage, sessionLimitRefusal, sessionsFull, sessionsText, startsSession,
} from '../src/sessions.js';

describe('session limit', () => {
  it('parses limits and reports', () => {
    expect(parseSessionLimit(null)).toBeNull();
    expect(parseSessionLimit('unlimited')).toBeNull();
    expect(parseSessionLimit(1)).toBe(1);
    expect(parseSessionLimit(64)).toBe(64);
    for (const bad of [0, 65, 2.5, '3', -1, {}]) expect(parseSessionLimit(bad)).toBeUndefined();
    expect(parseSessionsReport({ running: 2, limit: 4, localLimit: null, serverLimit: 4 })).toEqual({ running: 2, limit: 4, localLimit: null, serverLimit: 4 });
    expect(parseSessionsReport({ running: 0 })).toEqual({ running: 0, limit: null, localLimit: null, serverLimit: null });
    expect(parseSessionsReport({ running: -1 })).toBeNull();
    expect(parseSessionsReport({ running: 1, limit: 99 })).toBeNull();
    expect(parseSessionsReport('x')).toBeNull();
  });

  it('takes the lower of the two caps', () => {
    expect(effectiveLimit(null, null)).toBeNull();
    expect(effectiveLimit(4, null)).toBe(4);
    expect(effectiveLimit(null, 3)).toBe(3);
    expect(effectiveLimit(4, 3)).toBe(3);
  });

  it('knows which calls start a session', () => {
    expect(startsSession('agent.start')).toBe(true);
    expect(startsSession('chat.start')).toBe(true);
    expect(startsSession('agent.background_open')).toBe(true);
    expect(startsSession('task.start', { kind: 'agent' })).toBe(true);
    expect(startsSession('task.start', { kind: 'command' })).toBe(false);
    expect(startsSession('pane.split')).toBe(false);
    expect(startsSession('chat.send')).toBe(false);
  });

  it('words the refusal', () => {
    expect(sessionLimitMessage('studio', 4)).toBe("studio is at its limit of 4 sessions. Close one, or raise the limit in the machine's settings.");
    expect(sessionLimitMessage('studio', 1, true)).toBe('studio is at its limit of 1 session. Close one, or raise the limit on the machine (tmuxedo config set max-sessions).');
    expect(sessionLimitRefusal('studio', { running: 3, limit: 4, localLimit: null, serverLimit: 4 })).toBeNull();
    expect(sessionLimitRefusal('studio', { running: 4, limit: 4, localLimit: null, serverLimit: 4 })).toEqual({ code: MACHINE_SESSION_LIMIT, message: "studio is at its limit of 4 sessions. Close one, or raise the limit in the machine's settings." });
    expect(sessionLimitRefusal('studio', { running: 3, limit: 3, localLimit: 3, serverLimit: 4 })?.message).toContain('on the machine');
    expect(sessionsFull({ running: 9, limit: null, localLimit: null, serverLimit: null })).toBe(false);
  });

  it('words the counts', () => {
    expect(sessionsText({ running: 2, limit: 4, localLimit: null, serverLimit: 4 })).toBe('2 of 4 running');
    expect(sessionsText({ running: 2, limit: null, localLimit: null, serverLimit: null })).toBe('2 running');
    expect(localCapText({ running: 2, limit: 3, localLimit: 3, serverLimit: 4 })).toBe('Limited to 3 on this machine');
    expect(localCapText({ running: 2, limit: 3, localLimit: 3, serverLimit: null })).toBe('Limited to 3 on this machine');
    expect(localCapText({ running: 2, limit: 4, localLimit: 5, serverLimit: 4 })).toBeNull();
    expect(localCapText({ running: 2, limit: 4, localLimit: null, serverLimit: 4 })).toBeNull();
  });
});
