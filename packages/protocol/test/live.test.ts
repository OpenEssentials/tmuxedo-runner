import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import {
  decodeLiveFrame, encodeLiveFrame, isLiveFrame, liveAgentMayInput, liveMay, livePresenceLine, parseLivePresence, LIVE_PRESENCE_MAX, mapPointer, parseLiveEnd, parseLiveEvent, parseLiveEvents, toPixel,
  KIND_LIVE, LIVE_END_REASONS, LIVE_FEATURE, LIVE_FLAG_KEY, LIVE_IDLE_NO_INPUT_MS, LIVE_IDLE_NO_VIEWER_MS, LIVE_MAX_EVENTS,
  LIVE_MAX_STREAMS, LIVE_MAX_TEXT, LIVE_AGENT_INPUTS_PER_SECOND, LIVE_AGENT_SHOTS_PER_SECOND, LIVE_SCREENSHOT_MAX_PX,
  LIVE_CODEC_STILL, LIVE_KEYFRAME_MIN_MS, LIVE_VIDEO_CODECS, liveVideoCodecOfTag, pickLiveCodec,
  LIVE_FPS_MIN, LIVE_FPS_MAX, LIVE_FIT_MIN, LIVE_FIT_MAX, LIVE_LAG_MAX_MS, LIVE_LAG_HIGH_MS, LIVE_LAG_LOW_MS,
  LIVE_ADAPT_DEBOUNCE_MS, LIVE_LAG_REPORT_MS, liveFitSize, parseLiveAdapt, parseLiveFit, parseLiveLag,
} from '../src/live.js';
import { decodeData, parseRunnerFrame } from '../src/frames.js';

// The same file the runner checks (runner/crates/protocol/src/live.rs tests).
const fx = JSON.parse(readFileSync(new URL('../fixtures/live.json', import.meta.url), 'utf8'));

describe('live fixtures', () => {
  it('agrees on the constants', () => {
    expect([LIVE_FEATURE, KIND_LIVE, LIVE_FLAG_KEY]).toEqual([fx.feature, fx.kind, fx.keyFlag]);
    expect([LIVE_IDLE_NO_VIEWER_MS, LIVE_IDLE_NO_INPUT_MS]).toEqual([fx.idle.noViewerMs, fx.idle.noInputMs]);
    expect([LIVE_MAX_EVENTS, LIVE_MAX_TEXT, LIVE_MAX_STREAMS]).toEqual([fx.limits.maxEvents, fx.limits.maxText, fx.limits.maxStreams]);
    expect([...LIVE_END_REASONS]).toEqual(fx.endReasons);
  });

  it('golden frames decode and re-encode exactly', () => {
    for (const c of fx.frames) {
      const buf = Buffer.from(c.hex, 'hex');
      expect(isLiveFrame(buf)).toBe(true);
      const f = decodeLiveFrame(buf);
      expect(f, c.name).not.toBeNull();
      expect(f!.stream).toBe(c.stream);
      expect(f!.key).toBe(c.key);
      expect(f!.codec).toBe(c.codec);
      expect(f!.timestampUs).toBe(BigInt(c.timestampUs));
      expect(Buffer.from(f!.payload).toString('hex')).toBe(c.payloadHex);
      expect(Buffer.from(encodeLiveFrame(f!)).toString('hex')).toBe(c.hex);
      // A terminal client never mistakes it for pane data.
      expect(decodeData(buf)).toBeNull();
    }
  });

  it('codec tags, strings and the pick agree with the fixture', () => {
    const v = fx.video;
    expect(LIVE_CODEC_STILL).toBe(v.tags.still);
    expect(LIVE_KEYFRAME_MIN_MS).toBe(v.keyframeMinMs);
    for (const c of LIVE_VIDEO_CODECS) {
      expect(c.tag).toBe(v.tags[c.name]);
      expect(c.codec).toBe(v.codecStrings[c.name]);
      expect(liveVideoCodecOfTag(c.tag)?.name).toBe(c.name);
    }
    expect(liveVideoCodecOfTag(LIVE_CODEC_STILL)).toBeNull();
    for (const c of v.pick) expect(pickLiveCodec(c.viewer, c.runner), JSON.stringify(c)).toBe(c.codec);
  });

  it('the adaptive picture rules agree with the fixture', () => {
    const a = fx.adapt;
    expect([LIVE_FPS_MIN, LIVE_FPS_MAX, LIVE_FIT_MIN, LIVE_FIT_MAX]).toEqual([a.fpsMin, a.fpsMax, a.fitMin, a.fitMax]);
    expect([LIVE_LAG_MAX_MS, LIVE_LAG_HIGH_MS, LIVE_LAG_LOW_MS]).toEqual([a.lagMaxMs, a.lagHighMs, a.lagLowMs]);
    expect([LIVE_ADAPT_DEBOUNCE_MS, LIVE_LAG_REPORT_MS]).toEqual([a.debounceMs, a.reportMs]);
    for (const c of a.fit) {
      expect(liveFitSize(c.src[0], c.src[1], c.box[0], c.box[1]), JSON.stringify(c)).toEqual({ width: c.out[0], height: c.out[1] });
    }
    for (const c of a.fits) expect(parseLiveFit(c.fit) !== null, JSON.stringify(c)).toBe(c.ok);
    for (const c of a.lags) expect(parseLiveLag(c.lag) !== null, JSON.stringify(c)).toBe(c.ok);
  });

  it('live.adapt keeps only checked fields; old viewers send neither', () => {
    expect(parseLiveAdapt({ stream: 'x' })).toEqual({});
    expect(parseLiveAdapt({ fit: null, lag: null })).toEqual({});
    expect(parseLiveAdapt({ fit: { width: 640, height: 360, extra: 1 }, lag: 20, other: 'x' })).toEqual({ fit: { width: 640, height: 360 }, lag: 20 });
    expect(parseLiveAdapt({ fit: { width: 1, height: 360 } })).toBeNull();
    expect(parseLiveAdapt({ lag: -5 })).toBeNull();
  });

  it('a frame without a codec encodes as a still; an unknown tag is refused', () => {
    const f = { stream: 'ls_0123456789abcdef', key: true, timestampUs: 0n, payload: new Uint8Array([1]) };
    expect(decodeLiveFrame(encodeLiveFrame(f))!.codec).toBe(LIVE_CODEC_STILL);
    expect(() => encodeLiveFrame({ ...f, codec: 9 })).toThrow(RangeError);
  });

  it('bad frames are refused', () => {
    for (const c of fx.badFrames) expect(decodeLiveFrame(Buffer.from(c.hex, 'hex')), c.name).toBeNull();
  });

  it('input events: valid ones pass, the rest are refused', () => {
    for (const e of fx.events.valid) expect(parseLiveEvent(e)).toEqual(e);
    for (const e of fx.events.invalid) expect(parseLiveEvent(e), JSON.stringify(e)).toBeNull();
    expect(parseLiveEvents(fx.events.valid)).toHaveLength(fx.events.valid.length);
    expect(parseLiveEvents([])).toBeNull();
    expect(parseLiveEvents([...fx.events.valid, fx.events.invalid[0]])).toBeNull();
    expect(parseLiveEvents(Array(LIVE_MAX_EVENTS + 1).fill(fx.events.valid[0]))).toBeNull();
    expect(parseLiveEvent({ type: 'text', text: 'x'.repeat(LIVE_MAX_TEXT + 1) })).toBeNull();
  });

  it('normalised points land on the same pixel as on the runner', () => {
    for (const p of fx.pixels) expect(toPixel(p.x, p.y, p.w, p.h)).toEqual({ px: p.px, py: p.py });
  });
});

describe('mapPointer (object-fit: contain)', () => {
  const stream = { width: 320, height: 180 };
  it('maps the picture exactly when the box has its shape', () => {
    const box = { left: 10, top: 20, width: 640, height: 360 };
    expect(mapPointer(10, 20, box, stream)).toEqual({ x: 0, y: 0 });
    expect(mapPointer(650, 380, box, stream)).toEqual({ x: 1, y: 1 });
    expect(mapPointer(170, 200, box, stream)).toEqual({ x: 0.25, y: 0.5 });
  });
  it('a taller box letterboxes top and bottom; the bars are not the picture', () => {
    const box = { left: 0, top: 0, width: 320, height: 380 }; // picture 320x180 at top 100
    expect(mapPointer(160, 190, box, stream)).toEqual({ x: 0.5, y: 0.5 });
    expect(mapPointer(160, 50, box, stream)).toBeNull();
    expect(mapPointer(160, 300, box, stream)).toBeNull();
  });
  it('a wider box pillarboxes left and right', () => {
    const box = { left: 0, top: 0, width: 520, height: 180 }; // picture at left 100
    expect(mapPointer(100, 0, box, stream)).toEqual({ x: 0, y: 0 });
    expect(mapPointer(50, 90, box, stream)).toBeNull();
  });
  it('an empty box or stream maps nothing', () => {
    expect(mapPointer(1, 1, { left: 0, top: 0, width: 0, height: 10 }, stream)).toBeNull();
    expect(mapPointer(1, 1, { left: 0, top: 0, width: 10, height: 10 }, { width: 0, height: 0 })).toBeNull();
  });
});

describe('live_end and the grant rule', () => {
  it('parses live_end from the runner', () => {
    const ok = parseRunnerFrame(JSON.stringify({ t: 'live_end', stream: 'ls_0123456789abcdef', reason: 'idle_viewer' }));
    expect(ok).toEqual({ ok: true, frame: { t: 'live_end', stream: 'ls_0123456789abcdef', reason: 'idle_viewer' } });
    expect(parseRunnerFrame(JSON.stringify({ t: 'live_end', stream: 'x', reason: 'closed' })).ok).toBe(false);
    expect(parseRunnerFrame(JSON.stringify({ t: 'live_end', stream: 'ls_0123456789abcdef', reason: 'bored' })).ok).toBe(false);
    expect(parseLiveEnd({ stream: 'ls_0123456789abcdef', reason: 'closed' })).toEqual({ stream: 'ls_0123456789abcdef', reason: 'closed' });
  });

  const owner = { owner: true, share: null, controlTicket: false, streamControl: false };
  it('the owner watches; control needs a step-up ticket; input needs control on the stream', () => {
    expect(liveMay('watch', owner)).toBe(true);
    expect(liveMay('control_on', owner)).toBe(false);
    expect(liveMay('control_on', { ...owner, controlTicket: true })).toBe(true);
    expect(liveMay('control_off', owner)).toBe(true);
    expect(liveMay('input', { ...owner, controlTicket: true })).toBe(false);
    expect(liveMay('input', { ...owner, controlTicket: true, streamControl: true })).toBe(true);
    expect(liveMay('input', { ...owner, streamControl: true })).toBe(false);
  });
  it('only the person holding control lets agents in; anyone of the owner turns it off', () => {
    const owner = { owner: true, share: null, controlTicket: false, streamControl: false };
    expect(liveMay('agents_on', owner)).toBe(false);
    expect(liveMay('agents_on', { ...owner, controlTicket: true })).toBe(false);
    expect(liveMay('agents_on', { ...owner, streamControl: true })).toBe(false);
    expect(liveMay('agents_on', { ...owner, controlTicket: true, streamControl: true })).toBe(true);
    expect(liveMay('agents_off', owner)).toBe(true);
  });
  it('agent limits and the input rule match the fixture', () => {
    expect([LIVE_AGENT_INPUTS_PER_SECOND, LIVE_AGENT_SHOTS_PER_SECOND, LIVE_SCREENSHOT_MAX_PX]).toEqual([
      fx.agents.inputsPerSecond, fx.agents.shotsPerSecond, fx.agents.screenshotMaxPx,
    ]);
    for (const c of fx.agents.input) expect(liveAgentMayInput(c.agents, c.paused)).toBe(c.ok);
  });
  it('parses live_agent from the runner', () => {
    const ok = parseRunnerFrame(JSON.stringify({ t: 'live_agent', stream: 'ls_0123456789abcdef', tool: 'live_tap', agent: 'w1:p1' }));
    expect(ok).toEqual({ ok: true, frame: { t: 'live_agent', stream: 'ls_0123456789abcdef', tool: 'live_tap', agent: 'w1:p1' } });
    for (const bad of [{ tool: 'rm -rf' }, { agent: '' }, { stream: 'x' }]) {
      const f = { t: 'live_agent', stream: 'ls_0123456789abcdef', tool: 'live_tap', agent: 'w1:p1', ...bad };
      expect(parseRunnerFrame(JSON.stringify(f)).ok).toBe(false);
    }
  });
  it('someone neither the owner nor a guest gets nothing', () => {
    for (const w of ['watch', 'control_on', 'control_off', 'input', 'agents_on', 'agents_off'] as const) {
      expect(liveMay(w, { owner: false, share: null, controlTicket: true, streamControl: true })).toBe(false);
    }
  });
  it('a Watch share watches but never controls, whatever ticket it shows', () => {
    const watch = { owner: false, share: 'watch' as const, controlTicket: false, streamControl: false };
    expect(liveMay('watch', watch)).toBe(true);
    expect(liveMay('control_off', watch)).toBe(true);
    for (const t of [false, true]) {
      expect(liveMay('control_on', { ...watch, controlTicket: t })).toBe(false);
      expect(liveMay('input', { ...watch, controlTicket: t, streamControl: true })).toBe(false);
      expect(liveMay('agents_on', { ...watch, controlTicket: t, streamControl: true })).toBe(false);
    }
    expect(liveMay('agents_off', watch)).toBe(false);
  });
  it('a Type share takes control after its own step-up, like the owner; agents stay the owner\'s', () => {
    const type = { owner: false, share: 'type' as const, controlTicket: false, streamControl: false };
    expect(liveMay('watch', type)).toBe(true);
    expect(liveMay('control_on', type)).toBe(false);
    expect(liveMay('control_on', { ...type, controlTicket: true })).toBe(true);
    expect(liveMay('input', { ...type, controlTicket: true })).toBe(false);
    expect(liveMay('input', { ...type, controlTicket: true, streamControl: true })).toBe(true);
    expect(liveMay('agents_on', { ...type, controlTicket: true, streamControl: true })).toBe(false);
    expect(liveMay('agents_off', type)).toBe(false);
  });
});

describe('live presence (the "Watched by …" chip)', () => {
  const v = (name: string, o: Partial<{ you: boolean; guest: boolean; control: boolean }> = {}) => ({ name, you: false, guest: false, control: false, ...o });
  it('parses a frame and refuses a malformed one', () => {
    expect(parseLivePresence({ viewers: [{ name: 'Ada', you: true, control: 1 }] })).toEqual([v('Ada', { you: true })]);
    expect(parseLivePresence({ viewers: [{ name: '' }] })).toBeNull();
    expect(parseLivePresence({ viewers: [{ name: 'x'.repeat(81) }] })).toBeNull();
    expect(parseLivePresence({ viewers: Array.from({ length: LIVE_PRESENCE_MAX + 1 }, () => ({ name: 'a' })) })).toBeNull();
    expect(parseLivePresence({})).toBeNull();
  });
  it('names the others: control first, then watchers; one person counts once', () => {
    expect(livePresenceLine([])).toBeNull();
    expect(livePresenceLine([v('Me', { you: true, control: true })])).toBeNull();
    expect(livePresenceLine([v('Me', { you: true }), v('Ada')])).toBe('Watched by Ada');
    expect(livePresenceLine([v('Ada'), v('Ada'), v('Lin')])).toBe('Watched by Ada and Lin');
    expect(livePresenceLine([v('Ada'), v('Lin'), v('Kim')])).toBe('Watched by Ada and 2 others');
    expect(livePresenceLine([v('Ada'), v('Lin', { control: true, guest: true })])).toBe('Controlled by Lin');
  });
});
