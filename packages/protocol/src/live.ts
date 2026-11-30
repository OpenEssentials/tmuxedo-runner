/**
 * Live view (docs/design/live-view.md, docs/protocol.md "Live view"): watch
 * and drive a window, simulator or device next to the terminal.
 *
 * The runner API methods are `live.sources`, `live.open`, `live.input`,
 * `live.control`, `live.agents` and `live.close` (runner/api/runner-api.schema.json). The
 * pictures travel as binary LIVE frames (kind 6) that reuse the pane-frame
 * header, so the gateway routes them without reading them:
 *
 *     kind 6 · flags bit2 KEY (a picture that needs no earlier one) · req = codec tag
 *     id = the stream id ([A-Za-z0-9_-]{8,64}) · offset = timestamp in µs since the stream opened
 *     payload = one encoded picture (codec tag 0: a still in the stream's `still` type)
 *
 * Video (D-LV8, design §3.2): a viewer lists the codecs it decodes in
 * `live.open {codecs}` (WebCodecs `VideoDecoder.isConfigSupported`); the
 * runner picks the best it can encode (`pickLiveCodec`), else stills. The codec
 * tag in each frame says how to decode it: 0 still, 1 VP8, 2 VP9, 3 H.264
 * (Annex B). A viewer that lists nothing gets stills (tag 0), as before.
 * `live.keyframe {stream}` asks for a key frame (after a decode error).
 *
 * Adaptive picture: a viewer sends the size its picture shows at in device
 * pixels (`live.open {fit}`, then `live.adapt {stream, fit}` on resize) and
 * how late its pictures arrive (`live.adapt {stream, lag}`); the runner
 * scales captures to `liveFitSize` and moves the frame rate between
 * LIVE_FPS_MIN and LIVE_FPS_MAX. Both fields are optional: an older runner
 * ignores `fit` and refuses `live.adapt`, an older viewer sends neither.
 *
 * Text frames: `live_viewers {stream, n}` (gateway → runner: how many sockets
 * watch the stream) and `live_end {stream, reason}` (runner → gateway →
 * watchers: the runner stopped it).
 *
 * Everything here is pure and has no value imports. Rules and golden frames
 * are held to packages/protocol/fixtures/live.json from both sides
 * (runner/crates/protocol/src/live.rs).
 */

/** The hello feature of a runner that serves live view. */
export const LIVE_FEATURE = 'live';
/** The kind byte of a LIVE frame. */
export const KIND_LIVE = 6;
/** Flags: the picture decodes on its own (every picture of an image codec). */
export const LIVE_FLAG_KEY = 0x04;
/** Codec tags (the frame's req field). */
export const LIVE_CODEC_STILL = 0;
export const LIVE_CODEC_VP8 = 1;
export const LIVE_CODEC_VP9 = 2;
export const LIVE_CODEC_H264 = 3;
/** Video codecs a viewer may list in `live.open {codecs}`, best first: name, tag, WebCodecs codec string. */
export const LIVE_VIDEO_CODECS = [
  { name: 'h264', tag: LIVE_CODEC_H264, codec: 'avc1.42E01F' },
  { name: 'vp9', tag: LIVE_CODEC_VP9, codec: 'vp09.00.10.08' },
  { name: 'vp8', tag: LIVE_CODEC_VP8, codec: 'vp8' },
] as const;
export type LiveVideoCodec = (typeof LIVE_VIDEO_CODECS)[number]['name'];
/** The fewest milliseconds between two key frames a viewer asks for. */
export const LIVE_KEYFRAME_MIN_MS = 500;

/** The codec a stream uses: the best both sides know, else null (stills). Unknown names are ignored. */
export function pickLiveCodec(viewer: readonly string[], runner: readonly string[]): LiveVideoCodec | null {
  for (const c of LIVE_VIDEO_CODECS) if (viewer.includes(c.name) && runner.includes(c.name)) return c.name;
  return null;
}

/** The video codec of a tag, or null (a still, or unknown). */
export function liveVideoCodecOfTag(tag: number): (typeof LIVE_VIDEO_CODECS)[number] | null {
  return LIVE_VIDEO_CODECS.find((c) => c.tag === tag) ?? null;
}

/** A stream id. */
/** Adaptive picture (docs/protocol.md "Live view"): the frame-rate range the runner keeps a stream in. */
export const LIVE_FPS_MIN = 5;
export const LIVE_FPS_MAX = 30;
/** The smallest and largest `fit` side, in device pixels. */
export const LIVE_FIT_MIN = 16;
export const LIVE_FIT_MAX = 16384;
/** The largest `lag` a viewer reports (ms); over LIVE_LAG_HIGH_MS the runner slows down, under LIVE_LAG_LOW_MS it may speed up. */
export const LIVE_LAG_MAX_MS = 60000;
export const LIVE_LAG_HIGH_MS = 400;
export const LIVE_LAG_LOW_MS = 150;
/** A viewer reports a new size this long after the last resize, and its lag about this often (ms). */
export const LIVE_ADAPT_DEBOUNCE_MS = 250;
export const LIVE_LAG_REPORT_MS = 2000;

/** The size the picture shows at, in device pixels (`live.open {fit}`, `live.adapt {fit}`). */
export interface LiveFit { width: number; height: number }

/**
 * The picture size the runner sends for a `srcW`×`srcH` source shown in a `boxW`×`boxH` box: the largest size of
 * the same shape that fits, never above the source, even sides (at least 2) when it shrinks. Integer maths, the
 * runner's `fit_size` to the pixel.
 */
export function liveFitSize(srcW: number, srcH: number, boxW: number, boxH: number): { width: number; height: number } {
  if (srcW <= 0 || srcH <= 0 || (boxW >= srcW && boxH >= srcH)) return { width: srcW, height: srcH };
  const [w, h] = boxW * srcH <= boxH * srcW
    ? [boxW, Math.floor((srcH * boxW) / srcW)]
    : [Math.floor((srcW * boxH) / srcH), boxH];
  const even = (v: number) => Math.max(2, v - (v % 2));
  return { width: Math.min(even(w), srcW), height: Math.min(even(h), srcH) };
}

const fitSide = (v: unknown): v is number => Number.isInteger(v) && (v as number) >= LIVE_FIT_MIN && (v as number) <= LIVE_FIT_MAX;

/** A `fit` value, or null when it is not `{width, height}` in whole device pixels within LIVE_FIT_MIN…LIVE_FIT_MAX. */
export function parseLiveFit(v: unknown): LiveFit | null {
  if (!v || typeof v !== 'object' || Array.isArray(v)) return null;
  const { width, height } = v as Record<string, unknown>;
  return fitSide(width) && fitSide(height) ? { width, height } : null;
}

/** A `lag` value (whole ms, 0…LIVE_LAG_MAX_MS), or null. */
export function parseLiveLag(v: unknown): number | null {
  return Number.isInteger(v) && (v as number) >= 0 && (v as number) <= LIVE_LAG_MAX_MS ? (v as number) : null;
}

/**
 * The checked fields of `live.adapt {stream, fit?, lag?}` (what the gateway forwards), or null when one present is
 * malformed. Absent or null fields are left out.
 */
export function parseLiveAdapt(p: Record<string, unknown>): { fit?: LiveFit; lag?: number } | null {
  const out: { fit?: LiveFit; lag?: number } = {};
  if (p.fit !== undefined && p.fit !== null) {
    const fit = parseLiveFit(p.fit);
    if (!fit) return null;
    out.fit = fit;
  }
  if (p.lag !== undefined && p.lag !== null) {
    const lag = parseLiveLag(p.lag);
    if (lag === null) return null;
    out.lag = lag;
  }
  return out;
}

/** `live.adapt`'s answer: the picture size and frame rate the stream sends now. */
export interface LiveAdapt { type: 'live_adapt'; stream: string; width: number; height: number; fps: number }

export const LIVE_STREAM_ID = /^[A-Za-z0-9_-]{8,64}$/;
/** A source id (`test:pattern`, later `window:…`, `sim:…`). */
export const LIVE_SOURCE_ID = /^[A-Za-z0-9_.:-]{1,128}$/;
/** The runner stops a stream nobody has watched for this long. */
export const LIVE_IDLE_NO_VIEWER_MS = 2 * 60 * 1000;
/** The runner stops a stream nobody has sent input to for this long. */
export const LIVE_IDLE_NO_INPUT_MS = 30 * 60 * 1000;
/** Most input events in one `live.input`. */
export const LIVE_MAX_EVENTS = 64;
/** Most characters of one `text` event. */
export const LIVE_MAX_TEXT = 256;
/** Most streams one runner keeps open. */
export const LIVE_MAX_STREAMS = 4;
/** A LIVE frame larger than this is dropped (the frame limit of the socket). */
export const LIVE_MAX_FRAME_BYTES = 1024 * 1024;
/** Why the runner ended a stream (`live_end`). */
export const LIVE_END_REASONS = ['closed', 'idle_viewer', 'idle_input', 'source_gone'] as const;
export type LiveEndReason = (typeof LIVE_END_REASONS)[number];
/** The Live tools add-on (design §6): inputs one agent may send a second. */
export const LIVE_AGENT_INPUTS_PER_SECOND = 10;
/** Screenshots one agent may take a second. */
export const LIVE_AGENT_SHOTS_PER_SECOND = 2;
/** The longest side of an agent's screenshot, in pixels. */
export const LIVE_SCREENSHOT_MAX_PX = 1280;
export const LIVE_QUALITIES = ['low', 'medium', 'high'] as const;
export type LiveQuality = (typeof LIVE_QUALITIES)[number];

/** One source in `live.sources`. */
export interface LiveSource {
  id: string;
  kind: 'test' | 'window' | 'simulator' | 'emulator' | 'usb';
  name: string;
  width: number;
  height: number;
  /** A small picture of it, as a `data:` URL. */
  thumbnail?: string;
  /** The app a window belongs to (window share), for grouping in the picker. */
  app?: string;
  /**
   * The source takes input (its plugin holds `live.input`). `false`: view only, so viewers offer no Take control.
   * Absent (older runners): it does.
   */
  input?: boolean;
}

/** `live.sources`' answer. */
export interface LiveSources {
  type: 'live_sources';
  sources: LiveSource[];
  /** What a plugin cannot offer here, a sentence each (e.g. window share on a Wayland desktop). Absent: nothing. */
  unavailable?: { plugin: string; reason: string }[];
}

/** A source that takes no input: viewers show "View only" and never offer Take control. */
export const liveViewOnly = (s: Pick<LiveSource, 'input'> | null | undefined): boolean => s?.input === false;

/**
 * `live.open`'s answer. `codec` is what the frames start in: a WebCodecs codec string (`vp8`) when a video codec was
 * picked, else the still MIME type (`image/bmp`). `video` names the video codec (absent: stills only); `still` is the
 * MIME type of tag-0 frames (absent from older runners: then `codec`).
 */
export interface LiveStream {
  type: 'live_stream';
  stream: string;
  source: string;
  width: number;
  height: number;
  codec: string;
  video?: LiveVideoCodec;
  still?: string;
  fps: number;
  control: boolean;
}

export type LiveInputEvent =
  | { type: 'pointer'; action: 'down' | 'up' | 'move'; x: number; y: number; button?: number }
  | { type: 'scroll'; x: number; y: number; dx: number; dy: number }
  | { type: 'key'; action: 'down' | 'up'; key: string }
  | { type: 'text'; text: string };

const unit = (v: unknown): v is number => typeof v === 'number' && Number.isFinite(v) && v >= 0 && v <= 1;
const finite = (v: unknown): v is number => typeof v === 'number' && Number.isFinite(v) && Math.abs(v) <= 1e6;

/** Check one input event; null when it is not one. Unknown fields are dropped. */
export function parseLiveEvent(v: unknown): LiveInputEvent | null {
  if (!v || typeof v !== 'object' || Array.isArray(v)) return null;
  const o = v as Record<string, unknown>;
  switch (o.type) {
    case 'pointer': {
      if (o.action !== 'down' && o.action !== 'up' && o.action !== 'move') return null;
      if (!unit(o.x) || !unit(o.y)) return null;
      if (o.button !== undefined && !(Number.isInteger(o.button) && (o.button as number) >= 0 && (o.button as number) <= 4)) return null;
      return { type: 'pointer', action: o.action, x: o.x, y: o.y, ...(o.button !== undefined ? { button: o.button as number } : {}) };
    }
    case 'scroll':
      if (!unit(o.x) || !unit(o.y) || !finite(o.dx) || !finite(o.dy)) return null;
      return { type: 'scroll', x: o.x, y: o.y, dx: o.dx, dy: o.dy };
    case 'key':
      if (o.action !== 'down' && o.action !== 'up') return null;
      if (typeof o.key !== 'string' || o.key.length < 1 || o.key.length > 32) return null;
      return { type: 'key', action: o.action, key: o.key };
    case 'text':
      if (typeof o.text !== 'string' || o.text.length < 1 || o.text.length > LIVE_MAX_TEXT) return null;
      return { type: 'text', text: o.text };
    default:
      return null;
  }
}

/** Check a `live.input` event list: 1..LIVE_MAX_EVENTS valid events, or null. */
export function parseLiveEvents(v: unknown): LiveInputEvent[] | null {
  if (!Array.isArray(v) || v.length < 1 || v.length > LIVE_MAX_EVENTS) return null;
  const out: LiveInputEvent[] = [];
  for (const e of v) {
    const p = parseLiveEvent(e);
    if (!p) return null;
    out.push(p);
  }
  return out;
}

/**
 * Map a pointer position in an element to the stream's normalised 0…1
 * coordinates. The picture is drawn `object-fit: contain` in `box` (the
 * element's client rect), so letterbox bars are outside it: a point there is
 * null (no input), never clamped onto the edge of the picture.
 */
export function mapPointer(
  clientX: number, clientY: number,
  box: { left: number; top: number; width: number; height: number },
  stream: { width: number; height: number },
): { x: number; y: number } | null {
  if (box.width <= 0 || box.height <= 0 || stream.width <= 0 || stream.height <= 0) return null;
  const scale = Math.min(box.width / stream.width, box.height / stream.height);
  const w = stream.width * scale;
  const h = stream.height * scale;
  const left = box.left + (box.width - w) / 2;
  const top = box.top + (box.height - h) / 2;
  const x = (clientX - left) / w;
  const y = (clientY - top) / h;
  if (x < 0 || x > 1 || y < 0 || y > 1) return null;
  return { x, y };
}

/** The stream pixel a normalised point lands on (the runner's rule: round, then keep inside). */
export function toPixel(x: number, y: number, width: number, height: number): { px: number; py: number } {
  const clamp = (v: number, max: number) => Math.min(max, Math.max(0, v));
  return { px: clamp(Math.round(x * (width - 1)), width - 1), py: clamp(Math.round(y * (height - 1)), height - 1) };
}

export interface LiveFrame {
  stream: string;
  key: boolean;
  /** The codec tag (LIVE_CODEC_*); absent when encoding = 0, a still. */
  codec?: number;
  /** Microseconds since the stream opened. */
  timestampUs: bigint;
  payload: Uint8Array;
}

const HEADER_FIXED = 1 + 1 + 4 + 1 + 8;

export function encodeLiveFrame(f: LiveFrame): Uint8Array {
  if (!LIVE_STREAM_ID.test(f.stream)) throw new RangeError('stream must be a stream id');
  if (f.timestampUs < 0n || f.timestampUs > 0xffffffffffffffffn) throw new RangeError('timestamp must be a u64');
  const id = new TextEncoder().encode(f.stream);
  const out = new Uint8Array(HEADER_FIXED + id.length + f.payload.length);
  if (out.length > LIVE_MAX_FRAME_BYTES) throw new RangeError('frame exceeds LIVE_MAX_FRAME_BYTES');
  const v = new DataView(out.buffer);
  v.setUint8(0, KIND_LIVE);
  v.setUint8(1, f.key ? LIVE_FLAG_KEY : 0);
  const codec = f.codec ?? LIVE_CODEC_STILL;
  if (!Number.isInteger(codec) || codec < 0 || codec > LIVE_CODEC_H264) throw new RangeError('codec must be a codec tag');
  v.setUint32(2, codec);
  v.setUint8(6, id.length);
  out.set(id, 7);
  v.setBigUint64(7 + id.length, f.timestampUs);
  out.set(f.payload, HEADER_FIXED + id.length);
  return out;
}

/** Parse a LIVE frame, or null for anything else. Never throws. */
export function decodeLiveFrame(buf: Uint8Array): LiveFrame | null {
  if (buf.length < HEADER_FIXED + 8 || buf.length > LIVE_MAX_FRAME_BYTES) return null;
  const v = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  if (v.getUint8(0) !== KIND_LIVE) return null;
  const flags = v.getUint8(1);
  if (flags & ~LIVE_FLAG_KEY) return null;
  const codec = v.getUint32(2);
  if (codec > LIVE_CODEC_H264) return null;
  const idLen = v.getUint8(6);
  if (idLen < 8 || idLen > 64 || buf.length < HEADER_FIXED + idLen) return null;
  let stream = '';
  for (let i = 0; i < idLen; i++) stream += String.fromCharCode(buf[7 + i]);
  if (!LIVE_STREAM_ID.test(stream)) return null;
  return {
    stream,
    key: (flags & LIVE_FLAG_KEY) !== 0,
    codec,
    timestampUs: v.getBigUint64(7 + idLen),
    payload: buf.subarray(HEADER_FIXED + idLen),
  };
}

/** Is this binary frame a LIVE frame (cheap check)? */
export function isLiveFrame(buf: Uint8Array): boolean {
  return buf.length > 0 && buf[0] === KIND_LIVE;
}

/** The runner's `live_end` text frame, checked; null when it is not one. */
export function parseLiveEnd(v: unknown): { stream: string; reason: LiveEndReason } | null {
  if (!v || typeof v !== 'object') return null;
  const o = v as Record<string, unknown>;
  if (typeof o.stream !== 'string' || !LIVE_STREAM_ID.test(o.stream)) return null;
  if (typeof o.reason !== 'string' || !(LIVE_END_REASONS as readonly string[]).includes(o.reason)) return null;
  return { stream: o.stream, reason: o.reason as LiveEndReason };
}

/**
 * Who asks, for the grant rule. `share` is the asker's share level when it is
 * a guest (someone the machine's owner shared a session with, Phase 27):
 * `watch` or `type`; null for the owner. `controlTicket` is a control ticket
 * (a fresh step-up: the owner's, or a Type guest's own); `streamControl` is
 * control of this stream on this socket.
 */
export interface LiveWho { owner: boolean; share: 'watch' | 'type' | null; controlTicket: boolean; streamControl: boolean }

/**
 * The grant rule (design §8, the Phase 27 share levels): who may do what
 * with a stream.
 * - The machine's owner and its guests (Watch or Type) may watch.
 * - Taking control needs a control ticket; a Watch guest never gets control,
 *   whatever ticket it shows. A Type guest takes control like the owner,
 *   after its own fresh step-up.
 * - Input needs control of that stream on this socket (and the same ticket).
 * - Turning control off is always allowed to whoever may watch.
 * - **Let agents control this** (`live.agents`) is the owner's alone: on
 *   only while holding control with a control ticket; off any time.
 */
export function liveMay(
  what: 'watch' | 'control_on' | 'control_off' | 'input' | 'agents_on' | 'agents_off',
  who: LiveWho,
): boolean {
  const guest = who.share !== null;
  if (!guest && !who.owner) return false;
  const mayDrive = !guest || who.share === 'type';
  switch (what) {
    case 'watch':
    case 'control_off':
      return true;
    case 'control_on':
      return mayDrive && who.controlTicket;
    case 'input':
      return mayDrive && who.controlTicket && who.streamControl;
    case 'agents_on':
      return !guest && who.controlTicket && who.streamControl;
    case 'agents_off':
      return !guest;
  }
}

/** The runner's rule for an agent's input: the switch is on and no person has taken control since. */
export function liveAgentMayInput(agents: boolean, paused: boolean): boolean {
  return agents && !paused;
}

// ── presence: who watches, who controls (design §8, the "Watched by …" chip) ──

/** One socket watching a live stream on the machine, as the gateway tells the others. */
export interface LivePresenceViewer {
  /** The viewer's name (the ticket's `name` claim, else "Someone"). */
  name: string;
  /** This is the socket the frame was sent to. */
  you: boolean;
  /** A guest (a session of the machine is shared with them). */
  guest: boolean;
  /** Holds control of a stream. */
  control: boolean;
}

/** `live_presence` (gateway → client): everyone watching a live stream on this machine; sent on every change. */
export interface LivePresenceFrame { t: 'live_presence'; viewers: LivePresenceViewer[] }

/** Most viewers one `live_presence` lists, and the longest name in it. */
export const LIVE_PRESENCE_MAX = 32;
export const LIVE_NAME_MAX = 80;
/** The name of a viewer whose ticket carries none. */
export const LIVE_SOMEONE = 'Someone';

/** A `live_presence` frame's viewers, or null when it is malformed. */
export function parseLivePresence(v: unknown): LivePresenceViewer[] | null {
  if (!v || typeof v !== 'object') return null;
  const list = (v as { viewers?: unknown }).viewers;
  if (!Array.isArray(list) || list.length > LIVE_PRESENCE_MAX) return null;
  const out: LivePresenceViewer[] = [];
  for (const x of list) {
    if (!x || typeof x !== 'object') return null;
    const o = x as Record<string, unknown>;
    if (typeof o.name !== 'string' || !o.name || o.name.length > LIVE_NAME_MAX) return null;
    out.push({ name: o.name, you: o.you === true, guest: o.guest === true, control: o.control === true });
  }
  return out;
}

const names = (xs: string[]): string =>
  xs.length === 1 ? xs[0]! : xs.length === 2 ? `${xs[0]} and ${xs[1]}` : `${xs[0]} and ${xs.length - 1} others`;

/**
 * The chip other viewers see: "Controlled by Ada" when someone else holds
 * control, else "Watched by Ada" / "Watched by Ada and Lin" / "Watched by
 * Ada and 2 others"; null when nobody else watches. One person with two
 * sockets counts once.
 */
export function livePresenceLine(viewers: readonly LivePresenceViewer[]): string | null {
  const others = viewers.filter((v) => !v.you);
  const uniq = (xs: string[]) => [...new Set(xs)];
  const controlling = uniq(others.filter((v) => v.control).map((v) => v.name));
  if (controlling.length) return `Controlled by ${names(controlling)}`;
  const watching = uniq(others.map((v) => v.name));
  return watching.length ? `Watched by ${names(watching)}` : null;
}
