# tmuxedo relay protocol v1

The contract between **runner** (Rust, on a machine), **gateway** (Node, server side) and **clients** (web, PWA, `tmuxedo` TUI/CLI). Golden fixtures in `packages/protocol/fixtures/` are tested from TypeScript and Rust; a change here changes both or neither.

## Principles

- **The runner owns the truth** (topology, pane bytes, agent state). The gateway routes and remembers nothing durable; Postgres holds a projection that web writes.
- **The gateway never parses terminal bytes.** Data frames are opaque payloads behind a small fixed header, so end-to-end encryption can be added later without changing the routing.
- **Offsets, not acknowledgements of delivery.** Every pane is an append-only byte stream with a 64-bit offset. Attach, reconnect, gateway restart and slow-client resync are all "send me pane P from offset N".
- **A slow viewer never slows a pane.** Backpressure drops a viewer to resync; it never pauses a PTY.
- **Parsers never throw.** Junk becomes a named refusal or is ignored and counted.
- **Every hop pings at ≤ 25 s.** Cloudflare closes silent sockets at about two minutes (decision 0001).

## Sockets

Both use WebSocket subprotocol `tmuxedo.v1`: clients offer only it (plus the ticket). For the rollout the gateway also accepts the pre-rename `aimux.v1` from runners and apps not yet updated; it selects `tmuxedo.v1` when offered, and logs the selected name on `runner_open` / `client_open`.

| Path | Who | Authentication |
|---|---|---|
| `/gw/runner` | runner | `Authorization: Bearer tmr.<lookup>.<secret>` header (tokens minted before the rename carry `amr.` and stay valid). The gateway asks web (`POST /api/internal/runner-auth`, bearer `GATEWAY_RPC_SECRET`) and caches a positive answer for 60 s. Identity (machine, user) comes from the token, never from frames. |
| `/gw/client` | browser, PWA, TUI | Attach ticket in `Sec-WebSocket-Protocol: tmuxedo.v1, ticket.<ticket>`; browser `Origin` must be allowed. Ticket `mid` binds the socket to one machine for pane data; without `mid` the socket gets machine list and events only. Ticket `scope` is `observe` or `control`. |

A second runner socket for the same machine replaces the first (the old one is closed with 4001 `replaced`).

## Text frames (JSON, one object per frame, field `t` is the type)

Unknown `t` values are ignored (forward compatibility). Every frame may carry `id` for request/response pairing.

### runner → gateway

| `t` | Fields | Meaning |
|---|---|---|
| `hello` | `v` (=1), `runner` {`version`, `holderVersion`, `os`, `arch`, `hostname`, `claudeVersion`?, `claudeAuth`?, `features`?, `keepAwake`?, `network`?} | First frame. `keepAwake` and `network`: see "Keep-awake and Wake-on-LAN". Gateway answers `welcome` or closes 4002 `unsupported_version`. `features`: protocol additions this runner serves (`["glance"]`, see "Glances"); absent on older runners. `claudeAuth` = {`state`: `ok`\|`missing`\|`expired`\|`failed`, `reason`, `since`}, absent when the machine has no Claude Code; changes after `hello` arrive as `auth_*` events (see "Claude auth health"). |
| `topology` | `rev`, `workspaces`[], `tabs`[], `panes`[], `focusedWorkspace`? | Full topology, sent after `hello` and on every change. Shapes below. Focus (`focusedWorkspace`, each workspace's `activeTab`, each tab's `focusedPane`) is per machine and shared by every client; `pane.focus` / `pane.focus_direction` / `tab.focus` / `workspace.focus` change it. |
| `status` | `paneId`, `agent` (Agent, or null) | Agent state change for one pane, including a change to its helpers (`agent.children`, "Helpers" below). |
| `event` | `seq`, `paneId`, `type`, `at`, `data` | Durable agent event (`blocked`, `done`, `prompt_expired`, `auth_ok`, `auth_missing`, `auth_expired`, `auth_failed`, `memory_stopped`, `resumed`, ...). `seq` is per machine and monotonic; web stores `(machineId, seq)` uniquely, so replays are harmless. `paneId` is `""` for machine-level events. Unknown `type`s must be stored and otherwise ignored. |
| `res` | `id`, `result` \| `error` {`code`, `message`} | Response to a `req`. |
| `size` | `paneId`, `cols`, `rows` | The PTY's current size (after a resize). |
| `sessions` | `running`, `limit`, `localLimit`, `serverLimit` | Agent sessions running and the caps (null = none), after `welcome` and on every change. Only from a runner listing `"session_limit"` in `hello.runner.features`. See "Session limit". |
| `ping` / `pong` | `at` | Heartbeat. |

**Open-URL requests (`event` type `open_url`).** Panes get `BROWSER` and PATH stand-ins for `xdg-open`, `open`, `sensible-browser`, `x-www-browser` and `www-browser` that call the runner. The runner validates the URL (http/https only, length ≤ 8 KiB) and emits `event {type:"open_url", paneId, data:{url, source:"browser-shim", program}}`. These are NOT durable (no seq persistence, not stored by web, not pushed): the gateway forwards them only to clients currently attached to that machine. Web shows a toast with the URL's host and an Open button (user gesture); the native app opens it in its in-app browser; the TUI opens it with the local OS opener. The stand-in exits 0 immediately so the calling program (e.g. Claude's /login) continues with its own fallback. Claude Code 2.1.x on Linux runs `$BROWSER <url>` when `BROWSER` is set, else `xdg-open`, and gives up (`no_display`) when neither `BROWSER` nor a display is set; panes always have `BROWSER` (the `x-www-browser` stand-in), so `/login` reaches the user's device. `tmuxedo attach` prints the link as a clickable OSC 8 line, or opens it locally with `--open-urls`. When the URL is an OAuth authorize URL whose `redirect_uri` is the machine's own loopback, `data` also carries `callback` {`host`, `port`, `path`, `state`} (see "Login callback relay").

### gateway → runner

| `t` | Fields | Meaning |
|---|---|---|
| `welcome` | `machineId`, `userId`, `lastEventSeq` | Admission done. `lastEventSeq` is the highest event `seq` web has stored for this machine (0 if none). The runner MUST number its next event above `max(local seq, lastEventSeq)`, and renumber any unacknowledged queued events that are ≤ `lastEventSeq` before sending them. This makes a runner that lost or discarded its state (reinstall, upgrade, wiped volume) unable to collide with stored events. |
| `attach` | `req` (u32), `paneId`, `from`? (u64 as number) | Start (or restart) a stream for request `req`: if `from` is inside the ring, replay from it as `OUTPUT` frames tagged `req`; otherwise send one `SNAPSHOT` tagged `req`. Then the pane is live: live `OUTPUT` frames carry `req` 0 (broadcast). |
| `detach` | `paneId` | No viewers left; the runner stops sending live bytes for it. |
| `req` | `id`, `method`, `params` | A runner API method (see "Methods"), forwarded from a client, an API token holder, or web. |
| `resize` | `paneId`, `cols`, `rows`, `force`? | From the pane's size owner only. `force: true` only to a runner whose hello lists `refit` (see "Refit"). |
| `decision` | `paneId`, `promptId`, `behavior` (`allow`\|`deny`), `message`? | Answer to a held permission prompt. Stale `promptId` → the runner replies with an `event` of type `decision_stale`. |
| `login_callback` | `id`, `paneId`, `url` | Deliver the address the user's browser ended on to the pane's pending login (see "Login callback relay"). Answered with `res {id}`. Sent only to runners whose `hello.runner.features` contains `"login_callback"`. |
| `events_ack` | `upTo` (seq) | Every `event` with `seq ≤ upTo` is durably stored by web. Sent only after web's `agent-events` call succeeds. The runner keeps unacknowledged events in an on-disk queue (survives runner crash and holder restart) and resends them after every `welcome`; web ignores duplicates by `(machineId, seq)`. The gateway never acks past a seq still on its way to web or not stored (refused, or dropped from its bounded queue), and resets its ack state on each `welcome`, so a resent event is acked again. A seq web **rejects** (it already holds a different event under it) is not stored but no longer holds acks back: the gateway sends `events_rejected` first, then acks past it. |
| `events_rejected` | `seqs`[], `lastEventSeq` | Web refused these seqs because it already holds different events under them (the runner reused numbers). The runner renumbers those queued events above `max(local seq, lastEventSeq)`, in order, and resends them, **before** it applies any later `events_ack` (which may cover the old numbers). Sent before that ack on the same socket. |
| `config` | `claude` {`args`: string[]}, `shell` {`aliases`: {name: command}, `env`: {NAME: value}, `rc`: string}, `workDir`?: string, `keepAwake`?: boolean, `memoryWarn`?: boolean, `maxSessions`?: number \| null | Launch and shell configuration from web (the user's Claude launch options merged with any per-machine override), sent after `welcome` and on change. The runner persists it and its PATH `claude` shim prepends `args` (before `--settings` and the user's own arguments) for every launch, resume and `agent.start`. Validated by the runner: each arg must start with `-` (or be the value of the preceding flag), no shell metacharacters are interpreted (exec, not a shell). `shell` applies to every NEW pane: the runner writes `~/.config/tmuxedo/shell-init.sh` (aliases as `alias name='…'` with single-quote escaping, `export NAME='…'` for env, then the `rc` snippet verbatim) and starts bash with an rcfile that sources the user's `~/.bashrc` first and then shell-init.sh (zsh: a ZDOTDIR wrapper whose .zshrc sources the real one first); alias names `[A-Za-z_][A-Za-z0-9_-]*`, env names `[A-Z_][A-Z0-9_]*`, runner-managed variables (`TMUXEDO_*`, `AIMUX_*`, `BROWSER`, `PATH`) cannot be overridden. Existing panes are unchanged until the user runs `tmuxedo reload-shell` (re-sources the file). `workDir` (optional; absent = unchanged, `""` = the default) is the folder NEW panes start in when no cwd is given: `~`, `~/…` or absolute, default `~/work`, created if missing (a workspace anchored at `$HOME` also opens new tabs there; an explicit cwd is always used as given). Not `$HOME` because Claude Code never remembers "trust this folder" for the home directory. After a pod loss a Claude session recorded in `$HOME` itself (also through a symlink, or the pre-rename `/home/aimux`) resumes in `workDir`; its `resumed` event then carries `movedFrom` (the old cwd); sessions in any other folder resume where they were. Web always sends it (Settings → Terminal → "Where new terminals open", and the machine's own folder on its settings page); `""` when nobody chose one. `keepAwake` (absent = unchanged): keep the machine awake while agents work, see "Keep-awake and Wake-on-LAN". `memoryWarn` (absent = unchanged, default on; persisted): warn before the memory watchdog stops a process, see "Machine stats". `maxSessions` (absent = unchanged; `null` = unlimited; else 1–64; persisted): web's cap on agent sessions, see "Session limit". |
| `ping` / `pong` | `at` | |

### client → gateway

| `t` | Fields | Meaning |
|---|---|---|
| `hello` | `client` {`kind`: `web`\|`pwa`\|`tui`\|`cli`, `version`} | Answered with `welcome`. |
| `attach` | `paneId`, `from`? | Watch a pane; `from` is the last offset the client has fully processed. Read strictly (any other field: `error unknown_field`). |
| `detach` | `paneId` | |
| `ack` | `paneId`, `offset` | Bytes processed up to `offset` (flow control). Send at least every 64 KiB processed. |
| `resize` | `paneId`, `cols`, `rows`, `force`? | Becomes the size owner (requires `control`). `force: true` refits even when the size is unchanged (see "Refit"). Read strictly (any other field: `error unknown_field`). |
| `req` | `id`, `method`, `params` | Runner API method (mutating methods require `control`). |
| `decision` | `paneId`, `promptId`, `behavior`, `message`? | Requires `control`. |
| `login_callback` | `id`, `paneId`, `url` | Requires `control` on a socket bound to the machine, by its owner (else `res` error `forbidden_scope`). Answered with `res {id}` (see "Login callback relay"). |
| `ping` / `pong` | | |

### gateway → client

| `t` | Fields | Meaning |
|---|---|---|
| `welcome` | `sub`, `mid`, `scope`, `features`?, `machine` {`online`, `hello`?} | `features`: what this gateway does for clients (`["refit"]`); absent from older gateways. The runner's own are `machine.hello.features`. |
| `machine` | `online`, `hello`? | Runner connected or disconnected. On a socket without `mid` these frames (and `status`, `event`) carry `machineId` and cover all of the user's machines; its `welcome` has `mid: null`, `machine: {online: false}`. |
| `topology`, `status`, `event`, `size` | as from the runner | Fan-out of the latest state. |
| `owner` | `paneId`, `you` (bool) | Who owns the pane's size. Non-owners letterbox and may `resize` to take it. |
| `control_ended` | `mid`?, `reason` | The control lease behind this socket ended (docs/design/control-lease.md "End"; web's `control.ended` RPC): `released`, `idle`, `hidden`, `cap`, `signed_out`, `revoked`, `machine_removed`, `mfa_reset` or `account_deleted`. The socket is an observer from now on and stays attached (input and `resize` answer `forbidden_scope`); the page shows Take control. |
| `pane_ended` | `paneId` | Share guests only (they never get `topology`): the shared pane is no longer in the runner's topology, or has exited. Sent when such a topology arrives and at `welcome` from the cached one. The guest page says "The session you were watching has ended."; web also refuses that share's page and tickets (`410 session_ended`) and leaves it out of "Shared with me". |
| `res` | `id`, `result` \| `error` | |
| `error` | `code`, `message` | Refusal of a client frame: `forbidden_scope`, `machine_offline` (the attach is kept and completes when the runner returns), `bad_frame`, `no_machine` (a frame that needs `mid` on a socket without one), `unknown_field` (a strictly read frame, `attach` or `resize`, has a field this gateway does not know; the message names it), `not_supported` (`resize {force}` for a runner without `refit`). |
| `ping` / `pong` | | |

### Shapes

```
Workspace { id, name, cwd, position, activeTab? }
Tab       { id, workspaceId, name, position, layout, focusedPane? }   // layout: split tree, see below
Pane      { id, tabId, cwd, command, title, cols, rows, exited?: { code, at } , agent: Agent | null, label? }   // label: the pane's name, see "Names"
Agent     { kind, status: 'working'|'blocked'|'done'|'idle'|'unknown', since, source: 'reported'|'screen'|'heuristic',
            sessionId?, promptId?, prompt?: { tool, input, suggestions? }, summary? }
layout    = { pane: id } | { dir: 'h'|'v', ratio: number, a: layout, b: layout }
```

Ids are runner-assigned (`w1`, `w1:t1`, `w1:p3`), unique per machine.

## Binary frames (data)

```
offset  size  field
0       1     kind       1 OUTPUT (runner→gw→client)  2 INPUT (client→gw→runner)  3 SNAPSHOT (runner→gw→client)  4 CHAT ("Agent chat")  5 FILE ("Files")  6 LIVE ("Live view")  7 PREVIEW ("Live previews")
1       1     flags      bit0 GAP: bytes before this frame were lost (ring wrapped); bit1 EPHEMERAL (CHAT only); others reserved = 0
2       4     req        u32 BE. 0 = live broadcast; otherwise the attach request this answers
6       1     idLen      length of paneId in bytes (1..255)
7       n     paneId     UTF-8
7+n     8     offset     u64 BE. OUTPUT/SNAPSHOT: stream offset of the first payload byte (SNAPSHOT: the offset live output resumes at). INPUT: 0
15+n    …     payload    raw bytes (OUTPUT/INPUT) or ANSI that recreates scrollback + screen + modes (SNAPSHOT)
```

Binary frames are at most 1 MiB in both directions, and so are client text frames. A runner's text frames may be up to **16 MiB** (its socket's limit; a larger frame closes it with 1009): a `res` above **4 MiB** is never forwarded; its caller gets `res` `error.code: "too_large"` and the runner socket stays up. The runner keeps every reply under **1 MiB** itself, so it is safe with any gateway: `pane.read` / `agent.read` return at most 10 000 lines and 512 KiB of JSON-encoded text, keeping the newest part (cut at a line start) with `truncated: true`; any other reply that would exceed 1 MiB is sent as `error.code: "too_large"` instead. The runner coalesces output (≈10 ms or 32 KiB) and round-robins panes so one flooding pane cannot starve the rest.

**Gateway routing:** the gateway rewrites nothing but `req` (it maps its per-runner `req` numbers back to the client that asked). `req` 0 output goes to every client attached to the pane and not in resync.

### Pane history (snapshots and older lines)

Each pane keeps a long **history**: the lines that scrolled off the top of its main screen, by default
**50,000 lines** (20,000 on a hosted machine), at most 32 MiB (hosted 8 MiB) per pane. A machine sets
its own with `history_lines` / `history_mib` in `runner.toml` or `TMUXEDO_HISTORY_LINES` /
`TMUXEDO_HISTORY_MIB` (decision 0009). Every history line has an **index** that only grows; `CSI 3 J`
(what `clear` sends) and `ESC c` empty the history and indices keep counting. Lines that a program
scrolls off again while redrawing the same frame inside a synchronized update (`CSI ? 2026 h … l`)
are kept once.

A `SNAPSHOT` from a runner that keeps history starts with `ESC c` and then

```
ESC ] 777 ; tmuxedo-history ; start=<S> ; first=<F> ; end=<E> ; limit=<L> BEL
```

before the scrollback it writes: the snapshot's scrollback is history lines `F … E-1` (the newest that
fit in about 96 KiB, so a phone opens quickly), `S` is the oldest line the runner still has, `L` its
line limit. Terminals that do not know the OSC ignore it (xterm.js, `vt100`). A viewer that knows it
pages back from `F` with the runner method **`pane.read`** `{pane_id, source: "history", before?,
lines?, format?}` (a read: allowed to watchers and in observe-only mode):

- `before`: the page ends right before this index (default: the newest line); `lines`: at most this many
  (default 2,000, at most 10,000), and at most 512 KiB of JSON-encoded text;
- `format` `ansi` (default): `text` is each line as the ANSI that draws it from column 0, followed by
  CRLF, ready to write into a terminal; `text`: plain lines joined by `\n`;
- the result's `read.history` is `{first, count, start, end, limit, more}`: the page holds lines
  `first … first+count-1`; `more` says older lines exist. A `before` older than `start` gives an empty
  page with `more: false`.

A snapshot without the OSC (an older runner) means "no history paging": the viewer keeps what it has.

## Flow control (gateway, per client per pane)

- `sent` = offset after the last forwarded byte; `acked` = the client's last `ack`.
- If `sent − acked` exceeds **1 MiB**, stop forwarding live output to that client for that pane (state `behind`).
- When the client's `ack` catches up, the gateway sends the runner `attach {req, paneId, from: acked}`; the runner answers with replay or a snapshot, and the client is live again.
- WebSocket `bufferedAmount` above 4 MiB on either hop also triggers `behind` for that client (or, on the runner socket, the runner coalesces harder).

## Size ownership

The last client to send `resize` (or to type, if it has never resized) owns the pane size. Everyone else gets `owner {you: false}` and renders at the PTY size (`size` frames). Phones attach as observers and never resize implicitly.

**Refit** (feature `refit`; plan mobile-terminal-recover, the phone's Fix view menu). `resize {paneId, cols, rows, force: true}` asks for a refit: the runner applies the size and signals the program (SIGWINCH) even when the PTY already has it, so a full-screen program stuck at a wrong layout draws again. Who says what:

- the gateway lists `refit` in a client's `welcome.features` when it accepts and relays `force`;
- a runner lists `refit` in `hello.runner.features` when it honours it (a client reads that as `welcome.machine.hello.features`, and from the `hello` of a later `machine {online: true}`);
- a runner with `refit` applies the size and then nudges the PTY one row off and back (60 ms apart), because the kernel signals the foreground program only on a change; it reads `resize` strictly too: a frame with a field it does not know is dropped whole (logged `unknown_field`), never applied without that field;
- a client sends `force` only when both list it. Otherwise it fits with a plain `resize`, and when the size is already right it nudges one row and back so the program still hears a change;
- the gateway refuses `force` with `error not_supported` for a runner without `refit` (it never sends it a plain resize instead), and refuses any field of `attach` or `resize` it does not know with `error unknown_field` naming it, so a client built for a newer gateway fails loudly against an older one rather than silently getting the old behaviour.

Fix view's other actions need nothing new: **Redraw** types `^L` (control), **Reset terminal** soft-resets the client's screen and sends `detach` then `attach` without `from`, so a fresh SNAPSHOT rebuilds it, and **Jump to bottom** only scrolls the client.

## Methods (`req`)

Names, parameters and results are tmuxedo's runner API, specified by its JSON Schema (`runner/api/runner-api.schema.json`) and checked against it by the runner's conformance tests. The runner serves the identical set on its local unix socket (`$TMUXEDO_SOCKET_PATH`, also exported as the deprecated `AIMUX_SOCKET_PATH`) as newline-delimited JSON `{"id","method","params"}` → `{"id","result"|"error"}`. A method the runner does not have returns `{"error":{"code":"unknown_method"}}`; one it serves on the local socket only returns `not_supported` over the gateway.

## Client settings (web API, read by the `tmuxedo` TUI)

`GET /api/me/keybindings` (session or PAT with `read`; MFA-gated like every `/api/me` route) returns the user's effective keybindings. The web machine page uses the same document; `PUT` (session only) replaces them, `DELETE` resets to the defaults. Code: `web/src/lib/keybindings.ts`.

```json
{
  "version": 1,
  "prefix": "ctrl+b",
  "bindings": {
    "new_tab": "c", "split_right": "%", "split_down": "\"",
    "focus_left": "left", "focus_right": "right", "focus_up": "up", "focus_down": "down",
    "zoom": "z", "close_pane": "x", "detach": "d", "toggle_full_window": "f",
    "rename_tab": ",", "rename_workspace": "$", "rename_pane": "P",
    "arrange": "space", "even_out": "E", "open_palette": "k",
    "merge_next": "m", "merge_prev": "M", "break_out": "!"
  },
  "isDefault": true,
  "overlay": "on"
}
```

- **Prefix overlay** (`overlay`, queue 3j): `"on"` (default; after the prefix a panel lists every prefix action with its key, greyed out with the reason when it does not apply now, and a key or a click runs it), `"delay"` (shown only when no key follows within 700 ms), `"off"`. A client that does not know the field ignores it; an absent or unknown value means `"on"`. Change it with `PUT /api/me/prefix-overlay {mode}` (a browser session, or a token with `write`, which is how the TUI's "don't show this again" works; it is a display preference, audited as `settings.prefix_overlay`); `GET /api/me/prefix-overlay` → `{mode}`. Web: `web/src/lib/prefix-overlay.ts`; TUI: `runner/crates/runner/src/cli/tui/overlay.rs`.
- **How "+ New session" opens Claude** (Phase 21 C2, `web/src/lib/chat-prefs.ts`): `GET/PUT /api/me/agent-view {view}` with `view` `ask` (default: the three pictures Chat / Terminal / Chat + Terminal every time) · `chat` · `terminal` · `both`. A browser session or a token with `write`; audited as `settings.agent_view`. Settings → Terminal and "Make this my default" set it.
- **Tool calls in chat** (Phase 21 C5, `web/src/lib/chat-prefs.ts`, design `docs/design/chat-tools.md` §11): `GET/PUT /api/me/chat-tools {detail}` with `detail` `summary` (default: one line per tool call, opened by a click) · `expanded` (edits and command output arrive open, 12 lines each; reads, searches, fetches and helpers stay lines). A browser session or a token with `write` (`read` to read); anything else is a 400 `invalid_chat_tool_detail`; audited as `settings.chat_tools`. A client reads an unknown value as `summary`. Settings → Terminal sets it; "Expand all" in a chat does not.
- **Palette Recent** (Phase 25, `web/src/lib/palette.ts`, design `docs/design/navigation.md` §2): the command palette's Recent list is the account's, so a place opened on one device is under Recent on every other one (web and the TUI). `GET /api/me/palette-recent` → `{recent: [{id, title, subtitle?, href}]}`, newest first, at most 20, each `id` once (a browser session, or a token with `read`). `POST /api/me/palette-recent {id, title, subtitle?, href}` puts that place first and answers with the list; `DELETE` empties it (a browser session from the same origin, or a token with `write`). `href` must be a path on the web app (`/…`, never `//host` or a scheme); 400 `invalid_recent` otherwise. Ids are the palette's: `machine:{machine}`, `project:{machine}:{workspace}`, `session:{machine}:{pane}`, `page:…`, `settings:…`, `needs:…`; a client shows only the ones it can go to (the TUI: machines, projects and sessions). Not audited (navigation history, not a setting). Web: `web/src/components/shell/CommandPalette.tsx` (keeps a copy in localStorage for the first paint and offline); TUI: `runner/crates/runner/src/cli/tui/palette.rs`.
- **Favourite layouts** (Phase 20, `web/src/server/layouts.ts`, design `docs/design/pane-layouts.md` §7): `GET /api/me/layouts` → `{favourites: [{id, name, shape, slots, updatedAt}], cap}`, oldest first (a browser session, or a token with `read`). `shape` is a split tree whose leaves are `{slot: n}` (`{dir: "h"|"v", ratio, a, b}` otherwise, ratios as in a layout tree); `slots[n]` is `{holds: "any"|"shell"|"agent", agent?, label?, cwd?: {base: "workspace"|"absolute", path}}`. At most 12 slots and 12 levels; an unknown key anywhere is refused, so a favourite never holds a command, an environment or a secret, and a client must read the list with the same strict reader (`parseFavourite` in `@tmuxedo/layouts`) and show names as text. `POST /api/me/layouts {name, shape, slots}` saves (201), or replaces your favourite of that name (200, `replaced: true`); `PATCH /api/me/layouts/{id} {name}` renames; `DELETE /api/me/layouts/{id}`. Changes need a browser session and are audited as `layout_favourite.create|replace|rename|delete` (counts only). Errors: 422 `invalid_favourite` (`details.issues [{path, code}]`), 409 `favourite_limit` (24 per account) or `name_taken`, 413 over 32 KiB. Restoring is the client's job: match open panes to slots (`planRestore`), open what is missing (`pane.split`, then `agent.start` for an agent slot, after the person confirms), then one `layout.arrange` with the explicit `root` and `extras: "new_tab"` when panes are left over. Nothing is closed.
- **Views** (Phase 18b, `web/src/server/views.ts`, design `docs/design/views.md`): a browser session only, same origin, audited with ids and counts (never a label, folder or command). `GET /api/me/views` → `{views: [{id, name, grid: {cols, rows, maxCols, maxRows}, panels, updatedAt}], cap, features}` (`features` lists what this server's Views API can do; `layout` = the Edit mode model below, so a page reads it at run time before it offers editing); `POST /api/me/views {name, grid: {cols, rows, maxCols?, maxRows?}}` → 201 `{view}`; `GET|PATCH|DELETE /api/me/views/{id}` (`PATCH {name?, grid?, reopen?}`; a grid that would drop or move a panel is 409 `panels_outside` / `panels_would_move`); `PUT /api/me/views/{id}/panels/{slot} {label, machineId, type: terminal, recipe: {cwd?, agent?, command?}}` → `{panel}` (your own machine only; a new machine clears the binding); `DELETE …/panels/{slot}` clears the panel on purpose; `POST …/panels/{slot}/open {mode?: fresh|resume}` → 201 `{panel, warning}` opens the panel's session from its SAVED preferences (`workspace.create` named after the panel, then `agent.start` with the agent's resume args, or the command typed into the shell) through the public API's `callMachine` (terminal class: a step-up); `POST …/panels/{slot}/ended {paneId}` clears the binding when the projection agrees the pane is gone. **Pull in** (owner 2026-11-20): `GET /api/me/views/sessions` → `{sessions: [{machineId, machineName, online, paneId, label, cwd, command, agent: {kind, status, sessionId} | null, inPanels, updatedAt}]}` (running panes on your live machines); `POST …/panels/{slot}/attach {machineId, paneId, label?}` → `{panel}` binds that session to a terminal panel without starting anything and saves its folder and agent as the panel's preferences (404 `session_gone`, 409 `not_terminal`; audited `view.panel_attach` with ids only). A panel is `{slot, label, machineId, type, recipe, binding: {sessionKey, paneId, since} | null, last: {sessionId, runAt, endedAt}}`; `sessionKey` is `agent:<kind>:<session id>` once the agent reports one, else `pane:<pane id>`, and the topology projection follows it (a resumed session is found in its new pane; a gone or exited one clears the binding after a 30 s grace, never the panel). Another user's View is 404 everywhere. **Copy, export, import** (slice 2, file rules in `web/src/lib/view-file.ts`): `POST /api/me/views/{id}/copy` → 201 `{view}` named `<name> (copy)` with the same grid, labels, types and preferences and nothing bound; `GET /api/me/views/{id}/export` → the file as an attachment (`<name>.tmuxedo-view.json`, header `x-tmuxedo-left-out`: commands left out); `POST /api/me/views/import` (body: the file, at most 64 KB) → 201 `{view, notes}`, 413/422 `invalid_view_file` with a plain message. The file is `{kind: "tmuxedo.view", version: 2, name, grid: {cols, rows, maxCols, maxRows}, panels: [{x, y, w, h, label, type, machine, folder, agent, command}]}` (a version 1 file, `grid: {cols, rows}` and panels with `slot`, still imports: each slot becomes the 1×1 at that place): machine by NAME (matched on import when exactly one of your machines has it, else the panel waits for one: `machineId` `""`, `open` → 409 `needs_machine`); never a session, credential, token or environment value (a command that looks like it carries one is left out on export and on import); unknown keys anywhere refuse the file. Nothing starts on import. A command from a file is `confirmCommand: true` on the panel until `open` carries exactly that command (`{mode, command}`; else 409 `confirm_command`; a different command is 422). **Other panel types** (slice 3): `type` is `terminal`, `needs`, `stats`, `live`, `preview` or `notes`. Only a terminal has a recipe, a binding and `open` (any other is 409 `not_openable`; a recipe with a folder, agent or command on one is 422 `invalid_recipe`). `stats`, `live` and `preview` need a machine; `needs` takes `machineId: ""` for every machine; `notes` has no machine and takes `note` (text, at most 4000 characters, lines and tabs only; 422 `invalid_note` on any other type). A panel carries `note` (null except on notes). The note's text is copied by Copy layout, never exported and never audited (the audit says only that there is one). A file panel of another type with a folder, agent or command is refused (`runs_nothing`). The page, not the API, shows them: needs you is `GET /api/needs`; stats, live view and previews use the machine's gateway socket while the panel is on screen. **Chat and run view** (slice 4): `type` `chat` or `run` (a machine required) takes `target`, the chat session id or the team run id (`[A-Za-z0-9._:][A-Za-z0-9._:-]{0,127}`); it is required on these two and refused on any other type (422 `invalid_target`). A panel carries `target` (null on other types). Copy keeps it; export never carries it and import leaves it null (the panel waits on its picker, with a note); the audit says only whether there is one. The page shows them with the chat's own calls and socket (`chat_attach`, watching) and the run's (`GET /api/v1/machines/{id}/workflows/{run}`, `run` frames on the machine-list socket), only while on screen. **Layout** (Edit mode, `features: ["layout"]`, rules in `web/src/lib/view-layout.ts`): a panel also carries `id` and its rectangle `x, y, w, h` in whole cells (`slot` = `y * cols + x`, its top-left, still addresses the per-panel routes); a View carries `layoutVersion`, up by one on every layout change (a layout PATCH, a grid change, a panel put into an empty cell or cleared). `PATCH /api/me/views/{id}/layout {version, cols, rows, maxCols, maxRows, panels: [{id, x, y, w, h}], add: [{x, y, w, h, panel}], remove: [id]}` → `{view}` writes it whole in one transaction: every panel of the View placed or removed exactly once, inside the grid, no overlap, `cols ≤ maxCols ≤ 6`, `rows ≤ maxRows ≤ 6`, the max holding every panel; `add[].panel` is a panel body as PUT takes it. Places, sizes and the grid only: a binding or session is never touched. A `version` that is not the View's `layoutVersion` is 409 `layout_conflict` ("This View was changed in another tab or device. Reload to see it; your edit was not saved."). PUT into a cell inside a bigger panel is 409 `cell_covered`. **Starting layouts** (`features: ["presets"]`, design views.md "Starting layouts", layouts in `web/src/lib/view-presets.ts`): `POST /api/me/views` also takes `panels: [{x, y, w, h, suggest}]` and `PATCH …/layout` takes `add: [{x, y, w, h, suggest}]` (instead of `panel`; both is 422 `panel_and_suggest`), where `suggest` is a panel type: a suggested panel labelled with its type's name, `machineId: ""`, no recipe, note or target, nothing started (bound later with PUT like any panel). Places fit the grid and don't overlap (422 `outside` / `overlap`); an unknown type is 422 `invalid_type`. A server without `presets` refuses `panels` and `suggest` as unknown fields. **Tabs** (`features: ["tabs"]`, design views.md "Tabs"): `GET /api/me/views` lists Views in the person's tab order; `PUT /api/me/views/order {ids}` → `{views}` sets it (every one of your View ids, each once; otherwise 409 `order_stale` and nothing changes; a repeated id is 422 `duplicate_id`); audited `view.reorder` with a count only. Every Views body is read strictly: an unknown key is 422 with `code: unknown_field` and its name in the message and `issues[].path`, so a page built for a newer server fails loudly against an older one; audited `view.layout` with counts only.

- **Semantics:** press `prefix`, then one action key. The prefix pressed twice sends the prefix itself to the pane. Any other key cancels the prefix and is swallowed (`escape` included).
- **Actions:** `split_right` puts the new pane to the right (`pane.split {direction: "right"}`, layout `dir: "h"`). `split_down` puts it below. `detach` leaves the machine view: the web goes back to the machine list, the TUI exits its attach. `toggle_full_window` gives the mux the whole window (web: no page chrome, no page scroll; a TUI may map it to its own full-screen view or ignore it). `open_palette` opens the command palette (web: the Cmd/Ctrl-K box; TUI: its `prefix k` popup); Cmd/Ctrl-K and Ctrl-Shift-K are fixed, only the key after the prefix is rebindable. `merge_next` / `merge_prev` merge the shown tab into the next / previous tab of its workspace's bar (no wrap; one `layout.arrange` with `gather: "machine"`, so only offered when the runner's hello lists `tab_merge`); `break_out` moves the focused pane to its own tab (`pane.move` `new_tab`).
- **Key notation:**
  - A printable character is itself, case-sensitive (`%`, `"`, `C`), with no `shift+`.
  - Named keys are `left right up down enter tab space escape backspace home end pageup pagedown delete insert f1`…`f12`.
  - Modifiers come first, in the order `ctrl+`, `alt+`, `shift+` (`shift` only with a named key). Letters after ctrl or alt are lowercase: `ctrl+a`, `alt+x`, `ctrl+shift+left`.
- **Rules (enforced on `PUT`, 422 `invalid_keybindings` with `error.details.issues: [{path, code, message}]`):**
  - The prefix needs `ctrl` or `alt`.
  - Every action has exactly one key, and no two actions share one.
  - No action may use the prefix or `escape`.
- **Versioning:** a client must ignore unknown actions (new ones may appear while `version` stays 1). It must fall back to its built-in defaults if `version` is newer than it knows.
- **Later actions** (`rename_tab`, `rename_workspace`, `rename_pane`, queue 3c, tmux's `,` and `$`; `arrange` and `even_out`, Phase 20; `open_palette`, the command palette; `merge_next`, `merge_prev` and `break_out`, plan tab-merge, web only so far: a client skips an action it does not know): when a stored document does not set one and its default key is already the prefix or another action's key, it takes the first free key of `f2`…`f9` instead of the document failing validation. Web (`effectiveKeybindings`, so `GET` already carries the moved key) and the TUI (for documents from servers that predate these actions) apply the same rule.
- `GET /api/me/appearance` → `{theme: "system"|"light"|"dark", terminalTheme: "auto"|"tmuxedo-dark"|"tmuxedo-light"|"solarized-dark"|"solarized-light"|"gruvbox-dark"}` (colours in `web/src/lib/appearance.ts`); a TUI may use `terminalTheme` for its chrome.

## Claude auth health

The runner watches whether the machine's `claude` is logged in and never reads or stores the credentials themselves. Signals:

- **Credentials** (Linux): `~/.claude/.credentials.json` exists → `ok`, absent → `missing`; checked every 5 s. A change of the file after a failure (a fresh `/login`) → `ok`. On macOS the login is in the Keychain, so the baseline is `ok` (reason `keychain (not inspected)`); `ANTHROPIC_API_KEY` in the runner's environment also counts as `ok`.
- **Screen**: a pane newly shows Claude's `Login expired` or `Please run /login` (case-insensitive) → `expired`.
- **Hooks**: `StopFailure` with `error_type` `authentication_failed`, `oauth_org_not_allowed` or `account_on_hold` → `failed` (reason = the error type); a completed turn (`Stop`) → `ok`.

**Organization turned the agent off.** A screen rule may say which state its text means (`auth.screen[].state`, default `expired`): Claude's "Your organization has disabled Claude subscription access for Claude Code" is `failed` with reason **`org_disabled`** (matched on a pane, wrapped lines joined, and on a chat's failed turn, `source: chat`). It is not a sign-in problem with the same account; clients show what fixes it (ask the organization's owner, sign in with another account, or an API key as a secret). It clears like any failure (a completed turn, or the credentials file changing).

The access token's short `expiresAt` is **not** a signal (decision 0001: Claude refreshes it itself). Each transition is a durable `event` with `type` `auth_ok` | `auth_missing` | `auth_expired` | `auth_failed`, `data` {`state`, `reason`, `source`: `credentials`|`screen`|`hook`}, and `paneId` of the pane that showed it (`""` for the credentials check). Web keeps the latest state per machine (`Machine.claudeAuthState`) for the badge, and Phase 6 push notifies on `auth_expired` / `auth_failed`.

## Plugins (Phase 12)

The plugin host (docs/design/plugins.md) on the wire. Everything is **additive** to v1; parsers drop junk instead of refusing a frame. Code and fixtures: `packages/protocol/src/plugins.ts` / `when.ts`, `runner/crates/protocol/src/plugins.rs` / `when.rs`, `packages/protocol/fixtures/plugins.json` and `when.json` (both sides check both files).

- **`hello.runner.plugins[]`** `{id, version, contract, state: enabled|disabled|incompatible|failed, agent?, agentVersion?, auth?: {state: ok|expiring|missing|expired|failed|unknown, reason, since, expiresAt?}, reason?, chat?: true}`, sent **beside** the legacy `claudeVersion` / `claudeAuth`, which stay byte-for-byte as before (dual-write). Readers take `plugins[]` first and fall back to the legacy fields for plugin `claude` (`helloAgentAuth`). A runner that sends `plugins` also answers `plugin.*` over the gateway, handles `plugin_action` and sends `ui`. `chat: true` (Phase 21 C4) says the plugin's agent can open as a chat on this machine (its manifest has `[chat]` and the CLI is not older than `chat.min_agent`); clients offer those agents in "+ New session" (`chat.start {agent}`), Claude first, and an agent whose CLI was not found (no `agentVersion`) is left out. No row with `chat` (an older runner): Claude only.
- **`welcome.features: ["ui"]`**: the gateway says it relays `ui` frames, and says so only to a runner whose hello has `plugins` (an older runner gets the old welcome). A runner sends no `ui` without it.
- **`config.plugins[]`** `{id, settings?: {launch?: {args}, skill?: {enabled}}}`, sent beside `config.claude.args`. A newer runner reads `plugins[claude].settings.launch.args` first; an older one reads `claude.args`. `skill.enabled` turns the generated tmuxedo skill on or off per plugin (absent = on; a config with no `plugins` at all, from an older web, leaves it off). `usage.enabled` turns AI usage on or off per plugin (absent = off; see "AI usage"), `usage.alerts` picks its alert levels (absent = all), `usage.lazyPct` the restart-time lazy resume threshold (absent = 80).
- **`ui`** (runner → gateway → clients) `{pluginId, scope: machine|pane, paneId?, items}` replaces the set for that (plugin, scope, pane); an empty `items` clears it. Items: `{key, kind: banner|toast|badge|quick_action|status_line, when?, target?: machine|agent, tone?: info|success|warning|danger, text|label, actions?|action?, dismissible?}` with the §9.3 limits (≤ 20 items, text ≤ 280, labels ≤ 40, ≤ 3 banner actions; the gateway drops more than 10 `ui` frames a second per machine). Items are declared in the plugin's manifest (`[[ui]]`); each **client** evaluates `when` with its own context (`auth.*`, `agent.status`, `agent.kind`, `machine.online`, `machine.kind`, `machine.name`, `settings.*`, `plugin.id`) and fills `{path}` text the same way; `target: agent` items apply to each pane whose agent is the plugin's. The gateway keeps the last set per slot for late joiners and posts it to web (`machine-state.ui`), so the machine page and an offline machine draw it too.
- **`plugin_action`** (client → gateway) `{id, pluginId, actionId, paneId?}`: control scope of the machine's owner; becomes `req plugin.action.invoke {plugin_id, action_id, context: {focused_pane_id?}}`; answered with `res {id}`; audited (`terminal.plugin_action`). The runner looks the action up in the manifest it holds, so a client names an action and never argv. Older runners: `not_supported` without a call. REST twin: `POST /api/machines/{id}/plugins/{plugin}/actions/{action} {paneId?}` (step-up or a `terminal` token; `machine.plugin_action` audited before it is sent). Client-side actions: `dismiss`, `settings.open`.
- **`plugin.*` methods** answer over the gateway too (web's method table: `plugin.list`, `plugin.action.list`, `plugin.log.list` read; `plugin.enable`, `plugin.disable`, `plugin.action.invoke` terminal).
- **Logins per plugin**: `auth_*` events may carry `data.plugin`; absent means `claude` (every event today). Web projects `AgentAuth(machineId, plugin)` from hellos and events beside `Machine.claudeAuth*` (still written for one release); `GET /api/machines/{id}` carries `agentAuth` and `surfaces` (each item evaluated on the projection, for the app), the sidebar `pluginBadges`.


## Plugin settings (Phase 17)

What an agent CLI is given besides its own configuration (design: docs/design/plugin-settings-ux.md). Additive to v1. Code and fixtures: `packages/protocol/src/plugin-set.ts`, `runner/crates/protocol/src/plugin_set.rs`, `packages/protocol/fixtures/plugin-set.json` (both sides), `runner/crates/schema` with `packages/protocol/fixtures/settings-schema.json` (native and WebAssembly).

- **Items.** `{id, kind: mcp|skill|subagent|command|instructions, name, version, definition}`. `name` is `[a-z0-9][a-z0-9-]{0,39}`. Definitions per kind (unknown keys are refused; `validateItemDefinition`):
  - `mcp`: `{transport: "stdio", command: [argv…], env?: {NAME: text | {"$secret": NAME}}, tools?: [...]}` or `{transport: "http", url, headers?: {Name: text | {"$secret": NAME}}, bearer?: {"$secret": NAME}, tools?}`. `command` is an argv list (1 to 64 arguments, each one line ≤ 4 KiB), never a shell string. `url` is http(s) without credentials in it.
  - `skill`: `{description, body}`; `subagent`: `{description, instructions, model?, tools?}`; `command`: `{description?, body}`; `instructions`: `{body}`. Bodies are Markdown ≤ 64 KiB; one definition ≤ 80 KiB serialised.
  - **Secrets by name only:** `{"$secret": "GH_TOKEN"}`. No frame, row or audit entry of this feature carries a secret value; the runner asks for the value when it launches the agent (Secrets, above).
- **Scopes and precedence** (`effectivePlugin`; user → machine → project, narrowest last):
  1. An item is visible where it is defined: everywhere (user), on one machine, or in one project.
  2. Of two visible items of the same kind and name, the narrower definition is the item there; the other is shadowed, even when the narrower one is off.
  3. An item is off until it is enabled for a plugin. Of the enable / disable rows that apply, the narrowest decides; a row broader than the item's own scope is ignored.
  4. A plugin's settings merge per key, one level into sections (objects); lists and plain values replace.
- **`config.pluginSet`** (web → runner; the effective set for this machine):

  ```json
  { "v": 1,
    "items":    [ { "id": "…", "kind": "mcp", "name": "github", "version": 3, "definition": { … } } ],
    "machine":  { "claude": { "items": ["…"], "values": { "launch": { "model": "opus" } } }, "codex": { "items": [] } },
    "projects": { "github.com/acme/api": { "claude": { "items": ["…"] }, "codex": { "items": [] } } } }
  ```

  `items` holds every item some plugin gets somewhere on this machine, once. `machine` is what each plugin gets in a folder that is in no listed project; `projects[key]` (keys as in `config.projects`) is the same for a project, and is listed only when it differs from `machine`. A project that is not listed gets `machine`; a plugin that is not in a scope gets nothing there. `values` are the plugin's settings (absent = none). ≤ 200 items and ≤ 200 projects.
  - Absent or `null` = unchanged. Not an object, or a `v` the runner does not know = refused, the previous set stays. Junk rows are dropped, never the whole set; an entry never names an item that is not in `items`.
  - **Compatibility:** an older runner ignores the field; a runner that knows it works unchanged with a gateway or web that never sends it (`fixtures/plugin-set.json` `absent`). The name is `pluginSet`, not `plugins`: `config.plugins[]` is Phase 12's per-plugin launch settings and stays as it is.
  - The runner today parses the set, drops what is over its limits (a definition over 96 KiB, settings values over the dialect's value limits) and keeps it in its state directory (`plugin-set.json`, mode 0600). The builders (below) run on each `config`.
  - **Who builds it:** web, from the user's items, on / off rows and settings (`web/src/server/plugins/`; REST in docs/api.md "Plugin settings"), for every `config` it sends: at admission and after every write (`machine.config`). It is always present, so a person who deletes everything sends an empty set that clears what the runner kept. Web keeps a set under 880 KiB and the gateway takes a `config` of at most 960 KiB (it was 64 KiB before Phase 17), under the runner's 1 MiB frame. Against a gateway that still refuses a large `config`, web sends the same config again without `pluginSet`, so launch and shell settings still land; the runner then gets the set at its next admission.
  - **Built-in settings schemas:** `runner/crates/runner/plugins/<id>/settings.schema.json` for `claude`, `codex`, `cursor` (`args` as `x-argv`, `model`, one `x-dangerous` switch each, `extras`, and for Cursor `keystroke`). Web imports them at build time and checks every settings write against them with the validator; `x-scope` is enforced by web on write. The runner compiles the same files in (beside the embedded packages, whose digests they do not change) and checks `values` against them again before use.
  - **Builders** (`runner/crates/runner/src/plugin_gen.rs`). The user's own CLI configuration is never written.
    - **Where:** `<state>/plugins/<id>/gen/<hash>/` (0700, files 0600) per scope: the machine's and each listed project's. `<hash>` covers the items, the values, the runner binary's path and the builder's version, so a changed set is a new directory and a running agent keeps the one it started with. A directory no scope names is removed after 7 days. `gen/index.json` maps a project key to its directory.
    - **At launch:** while the set has something for a plugin, its PATH shim runs `tmuxedo-runner cli plugin-gen <gen root>`, which resolves the folder's project (git remote, else a path project) and prints that scope's `argv.sh`; the shim sources it (`set -- <arguments> "$@"`). The generated arguments come after the manifest's own (`launch.prepend`, which holds the Phase 12 `config.plugins[]` launch args) and before what the user typed. So `values.args` is appended after the Phase 12 args, and where both name a flag the CLI's own rule decides (usually the later one). A shim without a set is byte for byte what it was.
    - **Claude Code:** `--mcp-config <dir>/mcp.json`, `--plugin-dir <dir>/plugin` (`skills/<name>/SKILL.md`, `agents/<name>.md`, `commands/<name>.md`), `--append-system-prompt-file <dir>/instructions.md` (blocks in the set's order, 16 KiB together).
    - **Codex:** `-c mcp_servers.<name>.command|args|env|url|http_headers|enabled_tools=…`, and one `-c developer_instructions=…` holding the generated tmuxedo skill (when on), the instruction blocks and one line per skill that names its `SKILL.md` in the directory (32 KiB together). Sub-agents and commands are not built for Codex yet.
    - **Cursor:** launch values only; every item is reported as left out.
    - **Values:** `model` → `--model`, the dangerous switch → `--dangerously-skip-permissions` / `--dangerously-bypass-approvals-and-sandbox` / `--force`, then `args` (under the rule of `claude.args`: a value follows a flag). Values that do not fit the schema are not used at all. `extras` and `keystroke` are still read from `config.plugins[]`.
    - **Secrets:** a stdio server whose `env` names a secret is started as `tmuxedo-runner cli secret exec --mcp <plugin>/<server> NAME… -- <command>`: the value goes from the runner into that process only (the secret needs an `mcp` binding for the plugin and server). When the variable is not the secret's name, a fixed `/bin/sh -c 'VAR=$NAME; export VAR; unset NAME; exec "$@"'` sits in between; only checked names are in it. A remote (`http`) server that needs a secret is left out: neither CLI takes one without the value in a file or in the agent's own environment.
    - **`report.json`** in each directory: `{v, plugin, items: [{kind, name, status: "built" | "skipped", reason?}]}`, for the effective view.
- **The settings-schema dialect** (a plugin's `settings.schema.json`; one validator, `runner/crates/schema`, linked by the runner and loaded by web as WebAssembly through three exports `tsx_alloc`, `tsx_validate`, `tsx_free`). JSON Schema 2020-12 restricted to an allow-list:

  | Type | Keywords |
  |---|---|
  | every node | `type` (one string), `title`, `description`, `default`, `x-scope`, `x-dangerous`, `x-requires-plugin-version`, `x-requires-agent-version` |
  | `string` | `enum`, `pattern`, `maxLength`, `format: uri\|multiline\|markdown`, `x-secret-ref` |
  | `boolean` | none |
  | `integer`, `number` | `minimum`, `maximum` |
  | `array` | `items` (required; `{type: "string"}` with `enum`, `pattern`, `maxLength` only), `x-argv` |
  | `object` | `properties` (required), `required`, `additionalProperties: false`; the root and one level below it only |
  | the root | `$schema` (2020-12 only) |

  Everything else is refused with `keyword_not_allowed` (`$ref`, `$defs`, `oneOf`, `anyOf`, `allOf`, `not`, `if`, `patternProperties`, `const`, `minLength`, `maxItems`, … the fixture lists each). Unknown settings are always refused, `null` is not a value, a plain string is one line, `format: uri` means http(s), and an `x-secret-ref` string is a secret's name. Patterns use the linear-time engine (no look-around, no back-references) and search unanchored.
  - **Hard limits:** schema ≤ 64 KiB and ≤ 8 nested containers; ≤ 64 properties per object, ≤ 256 nodes, ≤ 32 patterns of ≤ 256 bytes each compiling to ≤ 1 MiB; `enum` ≤ 64 choices of ≤ 256 characters; `maxLength` ≤ 65536 (default 4096 for a line, 2048 for a uri, 65536 for multi-line text); lists ≤ 256 items; a value ≤ 256 KiB and ≤ 3 nested containers.
  - **Answer:** `{"schema": [{path, code, message}], "value": [...]}` with JSON Pointer paths; the value is checked only against a clean schema.

### Pinned packages

A local MCP server's `command` may fetch a package at launch. Web and the runner read it the same way (`mcpPackage` in `packages/protocol/src/mcp-pin.ts`, `mcp_pin::package_pin` in the runner, on `packages/protocol/fixtures/mcp-pin.json`): the launcher (`npx`, `bunx`, `pnpm dlx`, `yarn dlx`, `npm exec`, `uvx`, `uv tool run`, `pipx run`, `docker`/`podman run`), its options skipped by a table of the ones that take a value, then the package from `-p`/`--package`, `--from`, `--spec` or the first plain argument. Pinned means one exact version: npm `pkg@1.2.3` (semantic version, no `v`), PyPI `pkg==1.2.3` or `pkg@1.2.3` (PEP 440, no wildcard), an image `name[:tag]@sha256:<64 hex>`. A local path is not a package launch.

The runner passes the argv through element by element (no shell), so what runs is what was pinned. It builds an unpinned launch too (web refuses new ones; older ones keep working) and its `report.json` row says what it found: `"package": {registry, name, version, pinned}` and, when not pinned, `"warning"`. The builder's version (part of every generated directory's hash) is 2.

### Add-ons (Phase 17b)

Environment, hooks, a status line and packaged files that a curated add-on adds to every launch of the agents it supports (design: docs/design/plugins.md §8.1). Additive to v1. Code and fixtures: `packages/protocol/src/addon.ts`, `runner/crates/protocol/src/addon.rs`, `packages/protocol/fixtures/addons.json` (both sides); builders in `runner/crates/runner/src/addon_gen.rs`.

- **In the set.** An add-on is a `config.pluginSet` item `{id, kind: "addon", name, version, definition}`, listed in the entry of each agent it is on for. Web sends only add-ons from its signed catalogue; users never create one. The definition is data only: `description`, `service`, `net` (origins it sends to), `probe`, `files` (`{body, exec}`) and `agents.claude` (`env`, `hooks`, `statusline`), `agents.codex` (`env`, `config`, `hooks`), `agents.cursor` (`hooks`). Env values are text or `{"$secret": NAME}`; text and hook commands may name a packaged file as `{file:PATH}`.
- **Size.** An add-on may be up to 256 KiB serialised and all add-ons in a set together up to 384 KiB; this replaces the 96 KiB definition limit for kind `addon` only (every other kind keeps 96 KiB). What is past the budget is dropped in item order, by the runner when it parses the set and by web when it builds it (the dropped names are logged), so both keep the same add-ons.
- **What each agent gets.**
  - **Claude Code:** plain env exported by `argv.sh`; hooks and the chained `statusLine` in the scope's `claude-settings.json` (a copy of tmuxedo's hook settings, passed with `--settings`).
  - **Codex:** plain env exported; `config` as `-c key=<inline TOML>`; hooks joined with tmuxedo's own into one `-c hooks.<Event>=[…]`.
  - **Cursor:** hooks only, in a plugin generated in the scope (`cursor-addons/.cursor-plugin/plugin.json`, `cursor-addons/hooks/hooks.json`) passed with a second `--plugin-dir`. Nothing is written under `~/.cursor`.
  - **Secrets:** a `{"$secret": NAME}` env value is fetched at launch by `tmuxedo-runner cli secret addon-env`, under the purpose `{kind: "agent", plugin}`; generated files hold names only.
  - **Report:** each add-on has a `report.json` row `{kind: "addon", name, status: "built" | "skipped", reason?, refused?: [{key, reason}]}` (a probe hit, a key `-c` cannot carry, or a clash with a key tmuxedo or an earlier add-on sets).
- **`addon_report` event** (runner → web, through the gateway like every `event`): `{items: [{plugin, name, status, reason?, refused?}]}`, the add-on rows of each agent's machine scope. Sent after a build when the rows changed, not when there are none and none were sent. No secret names or values. Web keeps the latest per machine (at most 300 rows, text bounded) and shows it on the add-on's card per machine; an older runner sends none and the card says so.
- **`addon.test {name}`** (gateway → runner `req`; web's "Test on machine"): the runner takes the `net` origins of the add-on of that name in the set it keeps, resolves each host and opens a TCP connection to it (nothing is sent), all origins in parallel within 5 s. Answer `{type: "addon_test", name, results: [{origin, ok: true, ms} | {origin, ok: false, error: "dns" | "refused" | "timeout" | "invalid" | "internal", message}]}`. Errors: `invalid_params`, `addon_not_found` (not in the set yet). Refused on the local socket (`not_supported`), and the gateway refuses it from client sockets: only web asks.
- **`mcp.test {id, plugin}`** (gateway → runner `req`; the MCP editor's "Test on machine", Phase 17): only an `mcp` item of the kept set that `plugin` has on in the machine's scope or a project's. A local server is started once the way an agent would start it (its secrets from the vault through the `mcp` binding for that plugin and server; purpose `{kind: "mcp", plugin, mcp, program}`, no pane), sent MCP `initialize` and `tools/list` over stdio, and killed with its process group; 30 s in all. A remote server gets a name lookup and a TCP connect to its origin (nothing sent). Answer `{type: "mcp_test", id, name, plugin, ok, transport: "stdio" | "http", ms?, server?: {name, version}, tools: [{name, description?}], error?: "start" | "exited" | "timeout" | "protocol" | "secret" | "dns" | "refused" | "invalid", message?, stderr: [last 20 lines]}`. Every secret value is masked (`••••`) in what comes back. Errors: `invalid_params`, `mcp_not_found`. Refused on the local socket; the gateway refuses it from client sockets.
- **`agent.background {}`** and **`agent.background_open {plugin, id, workspace_id?}`** (runner API, D-18; design/multi-agent-workflows.md §4.3): background sessions an agent CLI runs on its own, outside any tmuxedo pane. A plugin declares them in `[multi_agent]` with `background_list` (the CLI's arguments that print them as JSON; Claude `["agents", "--json"]`) and `attach_argv` (the arguments that open one in a terminal, with `{id}`; Claude `["attach", "{id}"]`). `agent.background` runs each enabled plugin's list command when asked (the plugin's first `agent.binaries` on the runner's PATH, not the pane shim; no shell; the plugin's scrubbed env; 10 s), never on a timer of its own, and answers `{type: "background_sessions", sessions: [{plugin, id, name?, cwd?, state?, startedAt?, paneId?}], errors?: [{plugin, error: "timeout" | "failed" | "unreadable"}]}`: entries whose `kind` is not `background` are left out, at most 50 a plugin, unknown fields dropped; a CLI that is not installed is left out silently. `agent.background_open` accepts only an id the last listing returned, opens a new tab (in `workspace_id`, else the focused workspace; the session's `cwd` when it is a folder) running `<cli> <attach_argv>` and then the login shell, records the pane as the plugin's agent kind and answers `{type: "background_opened", pane_id, tab_id, existing: false}`; the same session again while that pane is open focuses it (`{pane_id, existing: true}`). Errors: `invalid_params`, `plugin_not_found`, `plugin_disabled`, `not_supported` (no `attach_argv`), `session_not_found`, `not_installed`. Web classifies them `read` and `terminal` (`/api/v1/machines/{id}/background`, `…/background/open`).
- **`plugins.discover {}`** (gateway → runner `req`; "Not managed by tmuxedo"): the NAMES of what the person set up in each CLI's own files: Claude `~/.claude.json` `mcpServers` (and each project's), `~/.claude/skills/*/SKILL.md`, `~/.claude/agents/*.md`, `~/.claude/commands/*.md`; Codex `config.toml` `[mcp_servers]` (`CODEX_HOME` or `~/.codex`), `~/.agents/skills`, `$CODEX_HOME/skills`; Cursor `~/.cursor/mcp.json`. Answer `{type: "plugins_discover", plugins: {<plugin>: {mcp?, skill?, subagent?, command?: [name]}}}`, at most 100 names a list, empty lists left out. Nothing but names is read out; the files are never written. The gateway refuses it from client sockets.
- **Agent status events (`events`).** An add-on may declare `events: {on: [...], run: "<command>"}` or `events: {on: [...], post: "http://127.0.0.1:PORT/path"}` (exactly one of `run` / `post`). `on` lists, once each, events from `agent.ready`, `agent.limits`, `agent.context`, `tool.progress`, `turn.done` (`STATUS_EVENTS` / `ADDON_STATUS_EVENTS`); anything else is refused (`events.on.N`, code `event`). `run` is one command line and may name a packaged file (`{file:bin/sink}`); `post` must be `127.0.0.1`, `localhost` or `[::1]` with a port (code `loopback`): events never leave the machine, so a sink needs no `net` origin. The runner (`runner/crates/runner/src/addon_events.rs`) hands each such chat event, as the chat log keeps it (stripped, masked, fitted), to every add-on in the kept set that an entry lists for the chat's agent and that has a part for it, as one JSON line `{v: 1, type, at, agent, data}` (`data` is the chat event without `seq`, `at`, `type`, plus `vendorSessionId`, the agent's own session id as its hooks and telemetry report it, once the agent has named one; `data.sessionId` is the chat's id). `run`: `sh -c` in `<state>/addon-events/<name>/` (the add-on's files, rewritten on each sync and removed when it is off), the line on stdin, an environment of only `PATH`, `HOME`, the add-on's plain env for that agent and `TMUXEDO_EVENT=<type>` (no secrets). `post`: an HTTP/1.1 POST, `Content-Type: application/json`; a 2xx answer is success. Limits per add-on: a bucket of 10 refilled one per 2 s, at most 2 deliveries running, each stopped after 10 s; what does not fit is dropped and counted in the runner log, never queued. Same trust as the add-on's hooks: it comes from the signed catalogue and runs only where someone turned it on. Pane (terminal) agents give no such events; only chats do.
- **Workspace secrets.** An administrator may set the value of a secret an add-on reads once for the whole workspace (web: `PUT /api/me/addons/{name}/secret`). It reaches runners through the same `secrets` policy and `secret_req` / `secret_res` as a person's own secret, bound `{kind: "agent", plugin}` for each agent whose add-on env names it; a member's own secret of the same name wins. Changing or clearing it pushes a new policy to every live machine.

## Needs you (Phase 13)

"Needs you" through the plugin contract (docs/design/multi-agent-workflows.md §2). Everything is **additive** to v1. Code and fixtures: `packages/protocol/src/needs.ts`, `runner/crates/protocol/src/needs.rs`, `packages/protocol/fixtures/needs.json` (both sides check it); the runner's side is `runner/crates/runner/src/needs.rs`.

- **Features.** A runner that sends `needs` and answers `needs.respond` lists `"needs"` in `hello.runner.features`; a gateway that relays `needs` lists `"needs"` in `welcome.features`. A runner sends no `needs` frame without it.
- **`NeedsYou`** `{id, paneId ("" = machine), chatId?, plugin, kind: permission|question|plan|login|error|limit|review|file, title (≤ 120, masked), detail? {tool?, input?, suggestions?, text?, message?, questions?, markdown?, upload? {project, requestId} (file)}, context?[], risk: normal|high, riskClass?: git_push|install|admin|delete_outside|edit_outside|network|credentials, why?, responses[], answerVia: hook|keystroke|action|session|none|upload (a file item, and only it), fingerprint? (sha-256 hex, keystroke only), source: hook|screen|report|core|chat, createdAt, expiresAt?}`. A response is `{id, kind: approve|deny|reply|choose|answers|approve_plan|action|open|dismiss|upload (file items only), label (≤ 40), requires: none|control|stepup, options?[{id, label}] (choose), actionId? (action)}`. An item from `pane.report_agent` (`source: report`) never offers anything but `open`/`dismiss`.
- **`needs`** (runner → gateway → clients) `{paneId, items}` replaces the set for that pane (≤ 20 items; an empty list clears it). The gateway checks each item (`parseNeedsFrame`), keeps the last set per pane for late joiners, and posts it to web (`machine-state.needs`), which projects it (`pane.needs`, `machine.needs`).
- **Events.** `needs_opened {item}` and `needs_resolved {id, kind, plugin, by: remote|terminal|expired|agent|screen_changed, responseId?}` are durable (stored, pushed: `needs_opened` drives the notification). The older `blocked {kind, promptId}` is still sent; web does not push it for a machine whose runner lists `needs`.
- **`needs.respond`** (a runner API method; mutating, so control scope; refused on the runner's local socket, which anything in a pane can reach) `{itemId, paneId?, chatId?, responseId, text? (≤ 2000, no control characters), optionId?, answers?, by?, fresh_stepup?}` → `{type: "needs_respond", outcome: accepted|stale|unknown}`. Routing by `answerVia`:

  | `answerVia` | What the runner does | Staleness |
  |---|---|---|
  | `hook` | releases the held hook with the plugin's reply template (`approve` → allow, `deny` → deny with `text` as the message) | the item id is the held prompt's id: gone or answered → `stale` |
  | `keystroke` | re-reads the screen's prompt region (the last `[keystroke] rows` lines) and compares its fingerprint; then types only keys on the plugin's allowlist (`choose` → the option's key, `deny`/Cancel → Escape, `reply` → one line of text and Enter where the plugin allows it). The region must change within 2 s. | fingerprint differs → `stale`, nothing typed, the item closes `by: screen_changed`; no change in 2 s → `unknown` |
  | `action` | runs the manifest action (`plugin.action.invoke`), e.g. a login | the item must be open |
  | `session` | a chat's item: `chat.respond` with the same words | exact, by id |
  | `none` | refused (`answer_in_terminal`): opened from the client, answered at the terminal | — |

  Any answer that acts for the agent on a `risk: high` item (a response of kind `approve`, `answers`, `approve_plan`, `choose` or `reply`: needs.ts `needsFreshStepUp`, Rust `needs_fresh_stepup`; never `deny` or `open`) needs `fresh_stepup: true`, else the runner answers `stepup_required` (it checks again, whatever web decided). Only **web** sets it (a step-up in the last 5 minutes; the gateway drops a client's own `fresh_stepup`). Keystroke answers are per plugin: the manifest's `[keystroke] {kinds, keys, reply, default_on, rows, asks}` says which kinds, which hook signals mean a question is being asked (keys answer only those: never a wait read from the screen alone, nor a permission whose hold expired), which keys (single digits/letters and Escape; a permission only `y`/`n`/Escape, always opt-in), and `config.plugins[].settings.keystroke.enabled` is the person's switch (absent = the manifest's `default_on`).
- **Gateway RPC `machine.respond`** `{machineId, ...needs.respond params}` → `{outcome}`. For a runner without the `needs` feature, a `hook` permission's `approve`/`deny` falls back to the `decision` frame (`machine.decision` semantics); anything else is `not_supported`.
- **Web** `POST /api/needs/respond {machineId, itemId, responseId, paneId?, chatId?, text?, optionId?, answers?}`: ownership, the `terminal` scope for tokens, the response's `requires` (step-up within 15 minutes; a high-risk approve within 5), audited before it is sent (`needs.respond`, never the text: its length), then `machine.respond`. 200 `accepted`, 202 `unknown`, 409 `stale` (`needs_stale`), 409 `machine_offline`, 403 `step_up_required` / `fresh_step_up_required`. `POST /api/agents/decision` stays as an alias (`behavior` allow|deny → `approve`|`deny`, `promptId` → `itemId`). `GET /api/needs` lists every open item across the user's machines and chats (pane items, a legacy held prompt as a `hook` permission item, chat items as `session` items).
- **Push categories** (fixed; iOS registers them at build time): `NEEDS_APPROVE_DENY` (Approve / Deny), `NEEDS_REPLY` (a text reply), `NEEDS_OPEN` (opens the app). An item gets the richest category its responses fit (`needsCategory`); **high risk never gets one with Approve** (D-22: only from the full sheet). A notification action answers only what its category allows (`notificationResponse`), and the server checks it again: the app's device-key path refuses approving a high-risk item. **Coalescing:** one notification per pane (or chat) per minute; items that open within the minute are counted and the next one says "3 more waiting".
- **File requests (Phase 15).** `tmuxedo files request "what"` opens a `file` item in the asking pane's set (the machine's when not asked from a pane): `answerVia: upload`, `source: core`, `plugin` = the pane's agent plugin (else `tmuxedo`), title `<Agent> wants a file: <what>`, `detail {text, upload {project, requestId}}`, responses `upload` ("Upload a file") and `dismiss` ("Not now"), both `requires: none`, `expiresAt` 24 h. **Answered by an upload**, not by `needs.respond`: an upload whose `files.upload_init` names `request_id` and lands in the same project closes it (`needs_resolved by: remote, responseId: upload`). `needs.respond` with `dismiss` closes it (`responseId: dismiss`); with `upload` it is refused (`invalid_params`). After 24 h it closes `by: expired`; when its pane goes, `by: agent`; the same words again in a pane replace it (`by: agent`); at most 5 per pane (the oldest `expired`). Kept in `<state>/file-requests.json` across runner restarts. A `file` item is `NEEDS_OPEN` (no notification action answers it); its push opens `/machines/{id}?sheet=uploads&pane=…&request=<requestId>`. Web: `POST /api/needs/respond` sends a file item's `dismiss` to the machine without a step-up (it changes nothing there) and refuses `upload`; the Files sheet lists the folder's open requests from `GET /api/needs` and its next upload answers `?request=`, else the newest. Old clients drop a `file` item (an unknown kind) and still get its push.
- **macOS privacy refusals** (plan tmuxedo-followups/mac-tcc-prompt; runner `privacy.rs`, Mac app `Model/PrivacyAsk.swift`; macOS runners only). When a pane's output line, or a failed agent tool's output, says "Operation not permitted" and names a path in ~/Desktop, ~/Documents, ~/Downloads, iCloud Drive (`~/Library/Mobile Documents`) or a volume under `/Volumes` (else the pane's own folder when that is in one), the runner reads that place's folder itself and only an EPERM counts (its own code identity is refused; EACCES, e.g. the separate user's ACLs, raises nothing). It then opens one **machine-level** item per place: `kind: error`, `source: core`, `answerVia: none`, id `privacy-<place>-<ms>`, `plugin: tmuxedo`, title `macOS blocked tmuxedo from <place>`, `detail {text, privacy {place: desktop|documents|downloads|icloud|volume, path (as shown, `~/…`), pane? (pane id or `chat:<id>`), grant: files|none}}`, one response `dismiss` ("Not now"). `grant: none` = the runner is the separate user (`/Users/tmuxedo`): the place is out of reach by design and nothing is offered. Every 5 s the runner reads open places again; one that opens closes `by: terminal`. `dismiss` closes it `responseId: dismiss` and that place stays quiet for an hour. The Mac app polls `needs.list` on the local socket every 10 s and asks the person at the Mac (a notification and a menu row) to allow it in System Settings → Privacy & Security, at a pane it picks from `place` (never a URL from the item). Old clients show it as any `error` item.
- **Hook callers (not-yet-thought-of.md #1).** The runner reads the caller's pid from the kernel on its local socket (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS) and counts a `hook.event` only when the caller descends from the pane's process and sits at most 3 parents below the pane's topmost agent process, which must be one of the plugin's agent labels (a chat's hooks: at most 3 below the chat's agent child). Anything else is logged and answered `{}`: no status, no prompt, no item.
- **Links.** A plugin's `[links] {open_url, login}` lists hosts (`claude.ai`, `*.anthropic.com`). An `open_url` event carries `verified: true` (from the pane's agent, to a listed host) or `verified: false` with `reason: not_from_agent|host_not_allowed`; only a verified link to a `login` host gets the login callback relay. Web, the app and the TUI show an unverified link as "Unverified link to <host> from a process in <pane>", with the full host and no auto-open. An event without `verified` (an older runner) is shown as before.

## Helpers (Phase 18)

A **helper** is a sub-agent that a pane's agent runs inside its own process (Claude Code's sub-agents, Codex's spawned threads). The plugin's manifest maps the CLI's hooks to the normalised events `subagent.started` and `subagent.completed` (design/plugins.md §5.3); the runner keeps the list per agent. Types, limits and the lenient reader: `packages/protocol/src/agents.ts` and `runner/crates/protocol/src/subagents.rs`; fixtures `packages/protocol/fixtures/subagents.json`, checked from both sides.

- **`Agent.children`** (optional, in `status` frames and in the topology's `panes[].agent`): `[{id, name, status: working|done, since, startedAt?, parentId?, model?, roleId?, needs?}]`, oldest first. Absent when there are none and from older runners, so every reader treats a missing field as no helpers. `name` is what the CLI calls the helper (its type or role), `since` is when the status began, `parentId` is set for a helper started by another helper when the CLI says so, `roleId` is set when the helper's name is one a builder gave a role effective in the pane's folder (below; a Claude helper may also arrive as `tmuxedo-items:<name>`), `needs` is reserved (not sent yet). The pane's own `status` stays the root agent's: a helper never moves it and never releases a held prompt.
- **Bounds.** At most 16 children per agent (the oldest finished one makes room, then the oldest working one). A finished helper stays on the list for 10 minutes. A helper whose end is never reported is dropped after 6 hours. The list ends with the agent: session end, the agent's process leaving the pane, or the pane exiting. Ids are cut to 128 characters, names and models to 80.
- **Ids.** When the CLI's hook names no id, the runner numbers the helper (`helper-1`, …) and pairs a stop with the newest working helper of that name, else the newest working one.
- **Events.** `subagent_started` and `subagent_completed` are durable `event`s with `data` `{kind, childId, name, parentId?, model?, roleId?}`. They are stored like any event and raise no push. A helper that is dropped (stale) or ends with its agent raises no event.
- **Restart.** The runner saves the list with the pane; after a runner restart the helpers of a process that is still running are back on the agent. A new process (holder restart, resume) starts with none.
- **Gateway.** Forwards the frames as sent and keeps the cached topology's `panes[].agent` as the last `status` frame left it, so a client that joins later sees the same agent and helpers.
- **Clients.** Web shows the number at work ("2 helpers") on the session card and in the pane header, only when there is one. The dashboard's first paint comes from the stored projection, which has no helpers; the count appears with the next live `status` frame.

## Launch and shell configuration (web side)

The `config` frame's content is owned by web: **Settings → Terminal** holds the user's defaults (`GET/PUT /api/me/terminal-config`, `{claude: {args}, shell: {aliases, env, rc}, workDir}`), and a machine's **Terminal settings** page holds an optional override (`GET/PUT /api/machines/{id}/terminal-config`, `{override: {claude?, shell?, workDir?} | null}`). An override **replaces whole sections**: a machine that sets `claude` uses its own args, one that sets `shell` its own aliases, env and rc, one that sets `workDir` (even `""`, the default) its own folder; anything it leaves out comes from the user's defaults. Writes need a signed-in session stepped up in the last 15 minutes (these run in every new pane), are validated with the rules in the `config` row above (web refuses with 422 `invalid_terminal_config` and `details.issues`), audited by name and size only (env values and rc never enter the audit log), and pushed through `machine.config` to every affected machine. Code: `web/src/lib/terminal-config.ts`, `web/src/server/terminal-config.ts`.

## Roles (Phase 18)

A **role** is a reusable agent definition (design/agent-team-builder.md §2.1). Web, the app and the runner read a role document the same way and take the same hash:

- `packages/protocol/src/roles.ts` (`parseRole`, `canonicalRole`) and `runner/crates/protocol/src/roles.rs` (`parse_role`, `Role::canonical`); fixtures `packages/protocol/fixtures/roles.json` (`npm run fixtures` regenerates them), checked from both sides.
- **Strict.** Unknown fields, wrong types and broken limits are problems, each reported with the dotted path of its field (`tools.allow.1`); both sides report the same paths in the same order. Nothing is dropped or repaired.
- **Fields.** `schema` (1), `id` (`[a-z0-9-]{2,32}`), `name` (one line, ≤ 60), `avatar {glyph, color}` (colour from a fixed palette of eight), `purpose` (one line, ≤ 200), `instructions` (≤ 16 KiB of text; no control characters but newline and tab), `cli` (`any` or a plugin id; default `any`), `model` (per plugin id), `access` (`read-only` | `edit` | `edit+shell` | `full`; default `read-only`), `tools {allow, deny}`, `mcp`, `skills`, `secrets` (names only), `delegates` (other role ids), `limits {max_subagents ≤ 16, max_depth ≤ 4}`.
- **Canonical text.** JSON with keys sorted at every level and no spaces; `schema`, `cli` and `access` always written; empty optional parts left out. A role's **hash** is the SHA-256 (hex) of that text, so the order fields arrive in and defaults written out by hand never change it.
- A plugin's manifest says what its CLI can do with a role as a helper: `[multi_agent]` (design/plugins.md §5.3).

**`config.roles`** (gateway → runner, in the `config` frame beside `pluginSet`; absent = unchanged, an older runner ignores it): `{v: 1, roles: [{ref, version, hash, builtin?, role}], machine: [ref…], projects: {<project key>: [ref…]}}`. Each role is sent once, as its canonical text parsed; `ref` is the library's id (`builtin:<id>` for a starter role). `machine` lists the refs effective in a folder of no listed project, each listed project its own whole list: web has already applied the nearest-scope rule (project, machine, account, built-in), and only projects with a role of their own are listed. Limits: 200 roles, 200 projects, 512 KiB of JSON (web drops the last projects, then the machine's last roles, and logs it; the runner refuses a larger set whole and keeps the previous one). The runner re-parses every role strictly and drops junk rows (a role that does not parse, a repeated ref, a ref to nothing, a second ref for the same role id in one list). Code: `web/src/lib/roles.ts` `roleSetFor`, `web/src/server/roles-config.ts`; `runner/crates/protocol/src/role_set.rs`, `runner/crates/runner/src/role_set.rs` (kept as `roles.json`, 0600). A role change pushes the config to every live machine.

- **Builders.** For each scope, every role that is not a built-in is offered to each plugin whose `[multi_agent]` is `native` and hosts the role's `cli`. Claude Code: `agents/<id>.md` in the generated plugin directory (front matter `name`, `description` = purpose or name, `model` when it is one safe word, `tools` = `tools.allow`, else from `access`: read-only `Read, Grep, Glob`, edit adds `Edit, Write`, edit+shell adds `Bash`, full leaves it out; body = instructions). Codex: `-c agents.<id>.description=…` and, with a model, `-c agents.<id>.config_file=<dir>/agents/<id>.toml` holding `model`. Cursor: `agents/<id>.md` in a `--plugin-dir` of its own (`.cursor-plugin/plugin.json`; `name`, `description`, `readonly: true` for a read-only role; body = instructions; read from Cursor's bundle, decision 0003 spike 3, not yet seen working in a signed-in session). A role and a `subagent` item with the same name: the role is written, the item skipped. `report.json` has a row per role `{kind: "role", name, roleId, status, reason?, notApplied?}`; `notApplied` names the parts the CLI's helper does not carry (`instructions`, `model`, `tools`, `access`, `mcp`, `skills`, `tools.deny`, `secrets`), which stay the parent pane's.
- **`hello.runner.plugins[].multiAgent`**: the manifest's `[multi_agent]`, `{subagents, role_fields?, hosts?, limits: {max_concurrency?, max_depth?}}`, under the names the workflow validator's `caps` read (`runner/crates/schema/src/workflow_check.rs`). Limits here are the CLI's setting keys; `workflowCaps(plugins, values)` in `packages/protocol/src/plugins.ts` turns them into numbers and leaves out a setting that is not set. Absent from an older runner.
- **`pluginSet.…[plugin].roleItems`** (web → runner, optional): ids of `mcp` and `skill` items that are off in that place, are the winner of their name there, and that one of the user's roles names. They are in `items` but in no scope's build; only a pane started as a role gets them. They yield to enabled items at the 200-item limit. An older runner ignores them.
- **`agent.start {role}`** (runner API): the role the id means in the pane's folder, checked to run on the agent (`cli` is `any` or the agent's id). Its arguments go after the shim's and before the caller's `args`: `--model <m>` (one safe word, never starting with `-`); Claude: `--append-system-prompt-file <state>/roles/<hash>.md` (0600); read-only access is Claude's `--permission-mode plan` and Codex's `--sandbox read-only`, Codex edit and edit+shell `--sandbox workspace-write`; nothing else, and never a plugin's dangerous switch. Then what depends on where the pane is, before those arguments and in a layer under `<state>/roles/layers/<hash>`: **limits** (Codex only: `-c agents.max_concurrent_threads_per_session=<max_subagents + 1>`, the cap counts the main agent, and `-c agents.max_depth=<n>`); **delegates**, followed through their own delegates (a role of the user's is already the scope's helper, a built-in is written into the layer, as plugin `tmuxedo-role` on Claude Code, whose helpers report as `tmuxedo-role:<id>`; none with `max_subagents` or `max_depth` 0); **mcp and skills** of the role and of those delegates (on in the scope: nothing to do; in `roleItems`: in the layer, so this pane alone gets it. Not on Codex for skills, which share an argument the last one given replaces, and not on Cursor, which has no item layer). This is the one way a role adds something rather than narrows: an MCP server or skill of the user's own, never a flag or a permission mode. A helper's row in `report.json` lists `delegates` and `limits` in `notApplied` when they do not reach it; no scope-level helper turns an item on, because every role is offered in every pane of its scope. The reply adds `role {id, ref, version, applied, notApplied}`. Errors: `unknown_role` (no such role here, or no `config.roles` yet), `role_cli_mismatch`, `invalid_params` (not a string), `role_unavailable` (the instructions file could not be written).

## Glances (dashboard thumbnails, Phase 11)

A glance is a pane's **visible screen** as styled text runs, for the dashboard's live thumbnails (design: [dashboard-and-terminal-page.md §2.2](design/dashboard-and-terminal-page.md), decision D-15). Code: `packages/protocol/src/glance.ts` (decode, widths), `runner/crates/runner/src/glance.rs` (encode), `gateway/src/hub.ts` (refcounts).

| Direction | Frame | Meaning |
|---|---|---|
| client → gateway | `{t:"glance", panes:[{machineId?, paneId}], hz?, rows?, cols?}` | **Replaces** this socket's glance set (empty = none). At most 64 panes; `hz` is clamped to 0.1..1 (default 0.5) and is also the most often this socket is sent one pane's glance. `rows` and `cols` (both or neither) ask for a crop: see "Crop and rate per socket". `observe` scope is enough (a glance shows what observing shows). On a socket bound to one machine `machineId` may be left out and any other machine is ignored; on a machine-list socket (ticket without `mid`) it names one of the user's machines. |
| gateway → runner | `{t:"glance", paneIds:[…], hz}` | The union of every client's set for this runner, and the highest `hz` asked. Sent when either changes and after `welcome`; `paneIds: []` stops all glance work. Sent **only** to runners whose `hello.runner.features` contains `"glance"`. |
| runner → gateway | `{t:"glance", paneId, rev, cols, rows, cursor?:{x,y}, lines}` | The pane's visible screen, sent when it **changed** since the last glance for that pane (a hash of the encoded screen, cursor and size), checked at most `hz` times a second, never in the middle of a synchronized-output frame. `rev` counts glances per pane. |
| gateway → client | the runner's frame plus `machineId`, cropped if the socket asked | Only to sockets whose set contains that pane, and only when the socket's user owns the machine. A client that adds a pane gets the gateway's last glance for it at once. |

**Encoding.** `lines` has one entry per row; a row is an array of runs `[text, fg?, bg?, attrs?]` with trailing default values left out. `fg`/`bg`: `null` = default colour, `0..255` = palette index, `"#rrggbb"` = true colour. `attrs`: bit 0 bold, 1 dim, 2 italic, 3 underline, 4 inverse. Trailing blank cells (a space with the default background and no underline/inverse) are dropped, so a blank row is `[]`. A wide character covers two columns. A pane larger than 200 × 60 is cropped to its **bottom** 60 rows and **left** 200 columns (`cols`/`rows` are the cropped size; `cursor` is left out when hidden or cropped away). Golden fixtures: `packages/protocol/fixtures/glance.json` (input bytes → frame), checked by the runner's encoder and the TypeScript decoder.

**What a glance never contains.** Scrollback (only the visible screen, at scrollback offset 0, main or alternate screen, whichever is shown) and anything not already on that screen. It is built from the runner's per-pane emulator, the same one `SNAPSHOT` and `pane.read` read, which is fed from the runner's single read of the holder: the output choke point where the secret masker sits ([secrets-and-env.md §5](design/secrets-and-env.md#5-output-side-redaction-the-single-choke-point)). A glance therefore can never show more than an observer's attach would.

**Crop and rate per socket** (the phone's home, [mobile-home.md §10](design/mobile-home.md)). Both are done by the gateway for each socket; the runner's side does not change, and it still sends each pane at the highest `hz` any viewer asked.

- **Rate.** A socket is sent one pane's glance at most once per `1/hz` seconds of its own `hz` (a frame is let through from 90 % of that interval, since the runner's timer is not exact). A glance that comes sooner is not queued: the gateway keeps one mark per socket and pane and, when the interval ends, sends whatever is the newest glance then. So a slower viewer misses the frames in between and never the last one. A socket with more than 256 KiB waiting in its send buffer is treated the same way and looked at again every second. Per runner the gateway holds one glance per pane and at most 8 cropped copies of it (one per size asked), all forgotten at refcount 0.
- **Crop.** With `rows` and `cols` (whole numbers of at least 1; values above 60 and 200 are clamped to those; one without the other, 0, a negative, a fraction or a string is `error bad_frame` and the set is left as it was) every glance for that socket is cut to the **bottom `rows` rows that have content** and the **left `cols` columns**. Trailing blank rows are dropped first; a row with a background colour or inverse counts as content and so does the cursor's row. A character that does not fit ends its row whole, so a wide character is never split and a combining mark stays with its character (at most 8 marks per character are kept). Control characters are left out. The result is an ordinary glance frame: `rows` is the number of rows kept (a blank screen is `rows: 1`, `lines: [[]]`), `cols` the smaller of the pane's and the crop's, colours and attributes as sent, `rev` and `paneId` unchanged. `cursor` is moved to its row in the crop and left out when that row is not in it; its `x` is the pane's own, so `x >= cols` means the cursor is right of the crop. A glance the gateway cannot decode is not sent to a socket that asked for a crop. Code: `cropGlance` in `packages/protocol/src/glance.ts`.
- A crop is a view of the same glance the same socket may already have whole: it passes the same owner check and adds no access. An older gateway ignores `rows` and `cols` and sends whole screens at the highest rate asked, so a client keeps its own crop and its own minimum interval. Metric: `tmuxedo_gateway_glance_held_total` (times a glance was held for a socket).

**Refcounts.** The gateway keeps, per runner, the set of client sockets glancing at each pane (in memory, like attaches). A socket that closes, or sends a set without a pane, drops its references; a pane whose count reaches 0 leaves the union and its cached glance is forgotten. Lost on gateway restart and rebuilt as clients reconnect and resend their sets; a runner that reconnects gets the union again after `welcome`. Metrics: `tmuxedo_gateway_glance_panes` (panes with a count above 0, all runners), `tmuxedo_gateway_glance_frames_total`, `tmuxedo_gateway_glance_bytes_total{direction}`.

**Old runners** list no `glance` feature: the gateway never sends them the frame, and clients show the pane's projected `title` (and agent status) instead of a thumbnail. Old clients never send `glance` and are unaffected; an old gateway answers a client's `glance` with `error bad_frame`, which the client treats as "no thumbnails".

**Tickets.** `POST /api/gateway/ticket {purpose: "glance"}` (no `machineId`) mints a one-minute `observe` ticket **without** `mid` for the dashboard's machine-list socket (audited `terminal.glance_ticket`). For an App Store review account it also carries `demo: [<its demo machine ids>]`, so the gateway plays the demo machine for that socket (see "Demo machines").

**Cost bound** (measured by the Phase 11 load test): see [dashboard-and-terminal-page.md §2.2](design/dashboard-and-terminal-page.md) "Measured".

## Login callback relay

A CLI's browser login in a pane listens on the machine's loopback for the OAuth redirect: Claude Code's `/login` (`http://localhost:<random port>/callback`; panes always have `BROWSER`, so Claude picks this flow) and `codex login` (`http://127.0.0.1:1455/auth/callback`, fixed port; decision 0003 §Login). The user's device cannot reach that address, so the browser ends on an error page. The runner, holder, panes and the CLI's server share one network namespace (the pod on hosted machines, the host on BYO), so the runner delivers that final address for the user. Code: `runner/crates/runner/src/login_relay.rs`, `packages/protocol/src/login-callback.ts`, `gateway/src/hub.ts` (`loginCallback`), `web/src/server/login-callback.ts`.

1. **Detect.** For every `open_url`, the runner reads the URL's own query: a `redirect_uri` of `http://localhost:<port>/…` or `http://127.0.0.1:<port>/…` (explicit port, no userinfo), a non-empty `state` (≤ 512) and `response_type` or `client_id`. Then `data.callback` = `{host, port, path, state}` (host lowercase, exactly as in `redirect_uri`; path without query) and the runner remembers it for that pane for **15 minutes** (at most 4 per pane; the same callback again refreshes it). The gateway passes a valid `callback` through and drops a malformed one.
2. **Paste.** The client (web toast, app sheet, `tmuxedo login-callback`) sends the address the browser ended on: client frame `login_callback {id, paneId, url}` (control socket), or web's `POST /api/machines/{id}/login-callback {paneId, url}` → RPC `machine.login_callback` → gateway frame `login_callback {id, paneId, url}`.
3. **Check (runner), in order:** at most **6 attempts per pane per minute** (`rate_limited`); an `http` URL on `localhost`/`127.0.0.1` (`invalid_url`); the pane has a remembered callback (`no_pending`); one with the same scheme, host, port and path (`mismatch`); and the same `state` (`state_mismatch`); not delivered before (`already_used`); younger than 15 minutes (`expired`); its port is listening here, read from `/proc/net/tcp{,6}` on Linux (127.0.0.1/0.0.0.0, else ::1/::), a connect probe elsewhere (`not_listening`).
4. **Deliver.** The callback is spent (single use, even if the CLI then says no), and the runner makes **one** `GET <path>?<query>` to the listening loopback address with `Host: <host>:<port>` (what the browser would have sent) and `Connection: close`, no redirects followed, **10 s** for everything. `res.result` = `{ok, status, excerpt?}`: `ok` for 2xx/3xx (both CLIs redirect to a success page); `excerpt` only for errors, at most 200 characters of the body with tags stripped and the request's own values and anything secret-shaped masked. A failed GET is `res.error` `timeout` or `unreachable`.

| `res.error.code` | Meaning |
|---|---|
| `invalid_url` | Not an `http://localhost:<port>/…` or `http://127.0.0.1:<port>/…` address. |
| `no_pending` | No login link with a localhost callback was opened in that pane in the last 15 minutes. |
| `mismatch` | Host, port, path or scheme differ from the pane's callbacks. |
| `state_mismatch` | Right place, other login attempt (wrong or missing `state`). |
| `expired` / `already_used` | Older than 15 minutes / delivered once already. |
| `not_listening` | The CLI stopped waiting (nothing listens on the port). |
| `rate_limited` | Six attempts this minute for this pane. |
| `timeout` / `unreachable` | The GET did not finish in 10 s / failed. |
| `not_supported` | (gateway) The runner's hello lacks the `login_callback` feature. |
| `machine_offline` | (gateway) No runner. |

**Who may.** The client frame needs `control` scope on a socket bound to the machine, from its owner; the gateway answers `forbidden_scope` otherwise and forwards only to a runner with the `login_callback` feature (`not_supported` otherwise, never a silent timeout; it waits 15 s). Web's route needs a session stepped up in the last 15 minutes or a token with the `terminal` scope, and ownership.

**The URL is a credential.** Its `code` (with the CLI's PKCE verifier, which never leaves the CLI) becomes a login, so it is never logged or stored anywhere: the runner logs the host and the refusal code or HTTP status, the gateway the host and outcome, and web audits **by host only** (`localhost` / `127.0.0.1`, never port, path or query): `terminal.login_callback` before the RPC and `terminal.login_callback_result` with the outcome after, for the web route; one `terminal.login_callback` row with the outcome, reported by the gateway through `/api/internal/terminal-audit`, for a client socket.

**Golden fixtures:** `packages/protocol/fixtures/login-callback.json` (detection, matching, the client and gateway frames, result shapes and refusal codes), checked by `packages/protocol/test/login-callback.test.ts` and by the runner (`login_relay.rs` `golden_fixtures`, `runner/crates/protocol/tests/fixtures.rs`).

**Old runners** list no `login_callback` feature and never mark `callback`; clients show no paste affordance for them. Old clients ignore `callback`.

## Names

Workspaces, tabs and panes have names people give them (queue 3c). Code: `packages/protocol/src/names.ts` and `runner/crates/protocol/src/names.rs` (the same rules, both checked against `packages/protocol/fixtures/names.json`), `runner/crates/runner/src/api.rs` (`*.rename`), `web/src/lib/names.ts`, `mobile/lib/names.ts` (a copy held to the same fixture).

- **Where.** `Workspace.name` and `Tab.name` (always set) and `Pane.label` (absent when the pane has no name; then clients show its `title`). Runners with the hello feature `names` send `label` and apply the rules; older runners never send `label`, and web cleans workspace and tab names it projects from them.
- **Rules.** Any whitespace becomes a space; C0/C1 controls, DEL, the bidi overrides, isolates and marks, zero-width space and BOM are removed (ZWJ and variation selectors stay); runs of spaces collapse; trimmed; at most **64 code points** (never splitting a surrogate pair), trimmed again.
- **Empty means the default.** A workspace `w<n>` goes back to `default` (n = 1) or `n`; a tab `w<n>:t<m>` to `m`; a pane loses its label. `workspace.rename` / `tab.rename` take `label: null` for that (the parameter must be present); `pane.rename` with no or an empty `label` clears it.
- **A one-pane tab's pane follows its tab** (hello feature `tab_rename_sync`, plan session-names). When `tab.rename` renames a tab that holds one pane, and that pane's label is the automatic one (equal to the tab's old name or to its workspace's name), the pane takes the new name too (none, when the tab goes back to its number), and a `pane_updated` event says so. A pane label set on purpose (anything else), a pane with no label, and the panes of a tab with more than one are left alone. On runners with this feature `tab.rename` refuses a field it does not know (`unknown_field`, the message names it); older runners ignore it and do not sync, so check the feature first.
- **Install kind and self-update** (hello feature `npm_self_update_off`, plan tmuxedo-runner-releases, item selfupdate). A runner installed with npm (its binary under `node_modules/@tmuxedo/runner-<platform>/`) never replaces its own files: the updater does nothing and `tmuxedo-runner update` says to run `npm update -g @tmuxedo/runner`. `ping` reports it as `capabilities: {install: "npm" | "direct", selfUpdate: boolean}` (older runners answer `capabilities: null`). `ping` refuses a field it does not know with `unknown_field` naming it, so a caller built for a newer runner fails loudly; older runners ignore the field, so check the feature first.
- **Paths.** Web, the dashboard and the app use `PATCH /api/v1/machines/{id}/{workspaces|tabs|panes}/{id}` `{label: string|null}` (session or `write` token; a session needs same-origin, no step-up: a name is not terminal input, so a watching window may rename). Web cleans it, fills the default for workspaces and tabs itself (runners from before 3c require a label there), audits `api.call` with `params.label` and `before` (the projected name), and forwards the method. The TUI sends `req workspace.rename|tab.rename|pane.rename` on its control socket (control needed, as for any mutating `req`); the gateway forwards it and reports `terminal.rename {via: "socket", method, targetId, before, name, outcome}` to web through `/api/internal/terminal-audit` once the runner answers (`outcome`: `renamed`, the runner's error code, `timeout` or `machine_offline`).
- **Concurrent renames.** The runner applies them in arrival order and every caller gets its `res`; the last one is what the next `topology` carries to every client. Clients keep a rename the user is typing when another client's rename arrives (the draft is not overwritten); saving it is simply the next rename.
- **Offline.** A rename needs the runner: web answers 409 `machine_offline`, and every client says so instead of opening its editor.
- **Where names show.** Terminal tabs, the pane header and the pane switcher; dashboard cards (text and accessible name); the sidebar's agent rows; "Needs you" items (`paneLabel`); push titles (`Claude needs you · <name> · <machine>`, masked like every push field); the TUI's tab bar, sidebar and status line; the app's machine, terminal, agents and machines screens.

## Agent chat

A **chat** drives an agent CLI in its structured mode (Claude Code: `claude -p --input-format stream-json --output-format stream-json`) instead of in a terminal; design: [design/agent-chat.md](design/agent-chat.md). Runner hello feature: **`chat`**. The runner owns the conversation: it translates the CLI's stream into the events below, masks every string, numbers each durable event and keeps it in the session's log on the machine for **30 days** (`<state>/chat/<session>/events.ndjson`). Web stores no chat content.

**The agent process.** The chat's CLI is a holder **pipe child** (holder op `spawn_pipe`: pipes instead of a PTY, the same ring and offsets as a pane), so a runner restart or self-update never kills a chat mid-turn: the new runner re-attaches from the last stdout offset it handled, and no event is lost or logged twice. An idle chat nobody watches **parks** after 30 minutes (the CLI exits; the next message resumes the same session id). A holder from before `spawn_pipe` never answers it: `chat.start` fails with `holder_outdated` (restart the service).

**CHAT frame** (binary kind **4**), the pane-frame header reused:

```
kind 4 · flags bit0 GAP (events before this one were pruned or lost), bit1 EPHEMERAL · req (0 = live, else the chat_attach it replays for)
id = chat session id ([A-Za-z0-9_-]{8,64}) · offset = the event's seq · payload = one event, UTF-8 JSON
```

Durable events have `seq` 1, 2, 3 … per session. A **token delta** (`message.delta`) is EPHEMERAL: never logged, `seq` 0 in its JSON, and the frame's offset is the last durable seq before it. The gateway reads only the header, as for pane bytes (design §3.4); end-to-end encryption can wrap the payload later with no gateway change.

**Watching a chat** (observe scope is enough):

| Frame | Direction | Meaning |
|---|---|---|
| `chat_attach {sessionId, from?}` | client → gateway | replay durable events from seq `from` (default 1), then live |
| `chat_attach {req, sessionId, from}` | gateway → runner | the same, with the gateway's `req`; only to runners with the `chat` feature |
| CHAT frames with `req` | runner → gateway → that client | the replay |
| `chat_attached {req, sessionId, ok, lastSeq, code?}` | runner → gateway | after the replay; `ok: false` with `code: chat_not_found` for a session the runner does not have |
| `chat_attached {sessionId, ok, lastSeq?, code?}` | gateway → client | the replay is complete (or refused: `chat_not_found`, `not_supported`, `machine_offline`; offline is kept and attached when the machine returns) |
| CHAT frames, `req` 0 | runner → gateway → watchers | live |
| `chat_detach {sessionId}` | client → gateway → runner | stop watching (the runner hears it when the last watcher leaves) |

The gateway keeps, per client per chat, `sent` = the last seq forwarded. A live durable frame at or below `sent` is a duplicate (dropped); one beyond `sent + 1` is a hole: never forwarded, the client is re-attached from `sent + 1`. An ephemeral frame goes only to a live watcher whose `sent` equals its offset. A client socket whose send buffer passes 4 MiB stops receiving chat frames and is re-attached from `sent + 1` when it drains. Every watcher is re-attached from its `sent + 1` after a runner reconnect. Clients never send CHAT frames (refused).

**Methods** (`req`, the runner API; reading needs observe, everything else control; web's REST twin: docs/api.md "Agent chat"): `chat.start {agent?, cwd?, mode?, model?, mcp?, text?, title?, client_msg_id?, env?, labels?, by?}` (on a runner with `chat_labels`, any other field is `unknown_field`, the message naming it, apart from web's `fresh_stepup` claim; older runners ignore a field they do not know, so check the feature first; `labels` (hello feature **`chat_labels`**, plan launcher-labels): an object of string to string, keys `host.name`, `launcher`, `cortex.task`, `cortex.account`, `flow` only (`label_name_refused`, naming the key), a value 1 to 256 UTF-8 bytes with no control character (anything else wrong is `invalid_labels`, naming the key, never the value); absent, `null` or `{}` is no labels. They are not secret: kept in the chat's record, and set in `OTEL_RESOURCE_ATTRIBUTES` on the agent's process at every start (first, resume, wake, after a runner restart), a label replacing an entry of the same key, other entries kept, values percent-encoded. A chat handed to a terminal does not carry its labels; `env` (plan chat-start-env): an object of string to string set on the chat's agent process only, on top of the machine user's environment; at most 16 variables, names `[A-Z_][A-Z0-9_]{0,63}`, a value ≤ 8 KiB, all ≤ 32 KiB, no NUL; PATH, HOME, SHELL, USER, NODE_OPTIONS, BASH_ENV, ENV, PROMPT_COMMAND, `LD_*`, `DYLD_*` and `*_PRELOAD` are `env_name_refused`, anything else wrong `invalid_env`, both naming the variable and never its value (the rules: protocol `chatEnvRefusal` / `parse_chat_env`, checked by web and again by the runner); absent, `null` or `{}` is no env. Only a runner whose hello lists **`chat_env`** takes it: the gateway refuses a start with `env` to any other (`409 feature_missing`), and a runner that does not set it refuses it itself (`feature_missing`), so a chat is never started without the env it was given. Values are secrets: never stored with the session, in events, checkpoints, queued prompts, audit or logs, never echoed; names may be recorded (the session record's `envNames`). The runner sets them on that chat's agent process and nothing else (not the runner, other chats or panes); its holder keeps caller-given names it would otherwise scrub from a child (`CLAUDE_CODE_OAUTH_TOKEN`) only when its own hello says `keep_env`, so a runner whose holder predates that leaves `chat_env` out of its hello until the holder restarts. Every value is masked like a secret, whatever its name, in that chat and on the machine while the chat is open. The runner also refuses `TMUXEDO_CHAT_ID`, `TMUXEDO_SOCKET_PATH`, `AIMUX_CHAT_ID` and `AIMUX_SOCKET_PATH` (`env_name_refused`). The values live in the runner's memory only while the chat is open (a wake or a restart of its agent reuses them) and are dropped when it closes; never written to disk, so after the runner restarts such a chat does not start again (`chat_env_lost`: start a new chat with `env`). A chat with its own env stays a chat: `chat.handoff {to: terminal}` is `chat_env_stays_chat`, since a terminal runs on the machine's own env and login. The gateway relays the frame without logging its body; `mcp {servers?, strict?}`: the MCP servers the chat keeps, by Claude Code's names, looked up at every start of the CLI in the folder's local entry in `.claude.json`, `.mcp.json` up to the repository root, `.claude.json`'s user servers and the enabled plugins' servers as `plugin:<plugin>:<server>`; `strict` writes them to the session's `mcp.json` (0600) for the plugin's `mcp_config_flag` + `mcp_strict_flag` and sets its `mcp_strict_env`, Claude's `ENABLE_CLAUDEAI_MCP_SERVERS=false`; a name found nowhere is `unknown_mcp_server`, at start and at a later resume or wake, never dropped; a bad shape is `invalid_mcp`, a plugin without the flags `mcp_unsupported`; kept in the session and shown as `mcp` on the summary and `session.opened`; `model` goes to the plugin's `model_flag`, Claude's `--model`; `invalid_model`, or `model_unsupported` for a plugin without one; `session.opened` and the summary's `model` show it until the CLI reports its own), `chat.list`, `chat.get {session_id}` (with the open needs-you items), `chat.read {session_id, from_seq?, limit?}`, `chat.send {session_id, text, client_msg_id?}` (≤ 64 KiB; a resent `client_msg_id` answers the first `seq` with `duplicate: true`; sent during a turn it is queued and shown at once with `queued: true`), `chat.interrupt`, `chat.mode {mode}` (`ask_first` · `plan_first` · `auto_edit` · `auto_approve`, mapped by the plugin; applied at the next turn; `auto_approve` see below), `chat.models` (feature `chat_model`: per chat agent, `takesModel`, the plugin's `model_aliases`, and `seen`, the models its chats here ran on as the CLI reported them, newest first, at most 20), `chat.model {model}` (the same checks as on start; applied at the next turn like a mode, and announced as `session.mode` with the new `model`, so clients that predate it still show it), `chat.respond {session_id, need_id, response, fresh_stepup?}`, `chat.handoff {to: terminal | chat, session_id?, pane_id?, stop?}`, `chat.close`, `chat.file {session_id, path}` (below). Shapes: `runner/api/runner-api.schema.json`. A session summary (`chat.list`, `chat.get`) has `preview`, the masked first line of the last message (140 characters), and `previewBy: agent | you`, who wrote it; `previewBy` is left out when that is not known (a record from before it was kept).

**`fresh_stepup` is web's alone.** It says the person confirmed it's them in the last 5 minutes (a high-risk answer, Auto-approve). Web sets it on its REST twin from the session (never for an API token, never the caller's value); the gateway removes it from every client socket `req` (a socket's ticket proves 15 minutes at most). The runner removes it from every request on its **local socket**, and refuses `chat.respond` there (`not_supported`, as `needs.respond`): anything in a pane can reach that socket, so no agent on the machine can answer a needs-you item or turn on Auto-approve in place of the person (Phase 18c). For the same reason the local socket refuses typing into a pane whose agent is waiting on the person (a held approval, a question it asked, or a blocked screen): `pane.send_text`, `pane.send_keys`, `pane.send_input`, `agent.prompt` and `agent.send_keys` answer `awaiting_person` until the person has answered from tmuxedo; reading still works, and the person's own typing through the gateway is unaffected. A test harness that plays the person sets `TMUXEDO_TEST_LOCAL_ANSWERS=1` on the runner (`RunOptions.local_answers`); never on a real machine.

**Agents reading and driving other agents** (Phase 18c; the owner's access model). On the same machine, agents reach each other's sessions without a token, as the person can, with no per-session limits: the local CLI `tmuxedo chat list`, `chat get <session>`, `chat read <session> [--from-seq N] [--limit N] [--text]` (JSON events by default; `--text` prints the conversation: messages, one line per tool, needs-you item and turn end), `chat wait <session> [--until turn-done|needs]… [--timeout MS]` (polls `chat.get`; default both, 10 minutes; prints `{type: chat_wait, reached: turn_done | needs, session, needs}`, exits 1 on the timeout) and `chat send <session> <text>` (`by` is `agent in pane <id>` from `$TMUXEDO_PANE_ID`; sent while a needs-you item is open it is queued, never an answer). Terminal agents: `tmuxedo agent list|read|wait|prompt`. **The exposure:** an agent can read everything another session shows (screen, chat events) and type or send into it, and what it sends shows as coming from an agent. **What stays the person's:** answering a needs-you item and turning on Auto-approve (above); the generated skill ("Other agents on this machine") tells agents so and not to type an answer into another terminal, which the runner does not stop. Reading a terminal: `--source recent-unwrapped` joins soft-wrapped rows (a long line is one line, as printed); a full-screen agent on the alternate screen gives only its viewport on the screen sources (what scrolled off it is not kept, and the hidden main screen is not read). `pane.read` / `agent.read` source `transcript` (`tmuxedo agent read <pane> --source transcript`) reads the whole conversation from the agent's own transcript instead: the file its hooks named (`transcript_path`) or `pane.report_agent_session` set, only for a plugin whose chat reads `claude-jsonl`, only that session's own `<projects>/<folder>/<session>.jsonl` (never through a symlink, its newest 4 MiB), printed as `chat read --text` prints a chat (`> prompt`, messages in full, `[tool] …`), control sequences stripped and secrets masked as in a chat; `lines` keeps the newest lines (default 1,000), `truncated` says older ones were left out, and `format` is always `text`. A pane whose agent named no readable transcript answers `not_supported`. Tests: `runner/crates/runner/tests/agent_read.rs`; the journey (an agent splits a terminal, starts a helper in it with `agent start`, prompts and waits with `agent prompt --wait` / `agent wait`, reads it from the screen and the transcript, then drives a helper chat with `tmuxedo api chat.start` and `chat send|wait|read`) is `journey_an_agent_starts_a_helper_waits_and_reads_its_result` in `runner/crates/runner/tests/chat.rs`.

**Events** (TypeScript: `packages/protocol/src/chat.ts`; Rust: `runner/crates/protocol/src/chat.rs`; both held to `fixtures/chat.json`). Every event has `seq`, `at`, `sessionId`, `type`, and optionally `turnId`, `agentPath` (a sub-agent's parent tool id) and `truncated` (a field was cut to fit 256 KiB).

| `type` | Fields |
|---|---|
| `session.opened` | `plugin`, `cwd`, `mode`, `login` (`api_key` · `cloud` · `subscription`), `model?`, `features[]`, `resumedFrom?` |
| `message.user` | `messageId`, `text`, `by?`, `clientMsgId?`, `queued?` |
| `message.delta` | `messageId`, `text` (ephemeral) |
| `message.done` | `messageId`, `text` (Markdown) |
| `thought.done` | `text` (empty when `redacted`), `durationMs?`, `redacted?` |
| `tool.started` | `toolId`, `kind` (read · edit · delete · move · search · execute · think · fetch · other), `title` (a one-line summary in the past tense), `input`, `locations[]`, `name?`, `server?`, `subject?`, `variant?` |
| `tool.updated` | `toolId`, `status`, `output?` (the latest tail: it replaces the previous one), `diff? {path, oldText, newText, line?}` |
| `tool.done` | `toolId`, `status` (completed · failed · denied · cancelled), `summary?`, `output?` (at most 16 KiB), `exitCode?`, `durationMs?`, `outputBytes?`, `outputKept?` (head · tail), `attachments?[{mime, bytes}]`, `resultCount?` |
| `plan.updated` | `entries[{text, status: pending · in_progress · done}]` |
| `needs.opened` | `item` (below) |
| `needs.resolved` | `id`, `outcome` (answered · expired · cancelled), `by?`, `response` |
| `files.changed` | `files[{path, change: created · modified · deleted, source: tool · watch, toolId?}]` (after the tool succeeded) |
| `turn.started` / `turn.done` | `turn.done`: `status` (completed · interrupted · failed), `error?`, `usage? {inputTokens, outputTokens, costUsd, durationMs, …}` |
| `usage` | `usage` |
| `agent.limits` | `windows {<name>: {usedPct?, resetsAt?, status?}}`, `source` (`agent`): the agent's own plan limits, every window it has reported in this chat (Claude's `rate_limit_event`, `rate_limit_info.unifiedWindows` or the one `rateLimitType`: `five_hour`, `seven_day`, `seven_day_opus`, …; `usedPct` 0–100 is `utilization` × 100, `resetsAt` Unix ms, `status` allowed · allowed_warning · rejected, words ≤ 64 characters), at most 8 windows, sent whole and only when one changed; a line that leaves a field out keeps the last value. The set is also the chat's `limits` on its summary (`chat.get`, `chat.list`; absent until the first). A reader older than it drops it |
| `session.mode` | `mode`, `model?` |
| `session.handoff` | `to` (terminal · chat), `paneId?` |
| `session.closed` | `reason` |
| `tool.progress` | `toolId`, `tool`, `elapsedMs` (ephemeral): a long tool is still running; the first at once, then at most one per 30 s per `toolId`, none after its `tool.done`; a helper's under its `agentPath`. Claude Code fills it from `tool_progress` |
| `notice` | `code` (`unknown_event`, `agent_output`, `api_retry`, `output_lost`, `agent_exited`, `terminal_turns`, `earlier_turns`, `max_tokens`, `refusal`, `mcp_failed`, `mcp_needs_auth`, `hook_failed`, …), `text`, `native?`: a neutral row; the chat goes on |
| `agent.context` | `inputTokens?`, `cacheReadTokens?`, `cacheWriteTokens?`, `outputTokens?`, `contextPct?`, `model?` (ephemeral): how full the main agent's context was at its latest request to the model; at most one per 30 s per chat, the turn's last always before its `turn.done`; `contextPct` (one decimal) only once a turn's end named the model's context window. Claude Code fills it from `stream_event` `message_start` / `message_delta` usage (a helper's requests do not count); a request that stops with `max_tokens` or `refusal` also gives a durable `notice` |
| `agent.ready` | Every field optional (another agent CLI may fill fewer): `version?`, `model?`, `permissionMode?` (the CLI's own word), `cwd?`, `keySource?` (where its credentials came from, in its words), `mcp?[{name, status: connected · failed · needs_auth · pending · disabled · …}]`, `toolsCount?`, `agents?[]` (helper agents by name), `plugins?[]` (by name); lists hold at most 100. Sent when the CLI starts and its report differs from the last one (Claude: `system/init`, `claude_code_version`, `permissionMode`, `apiKeySource`, `mcp_servers`, `tools`, `agents`, `plugins`). Not drawn; each MCP server that is newly `failed` or `needs_auth` also gives a `notice` (`mcp_failed` · `mcp_needs_auth`, `native: system/init`), once until it works again |

**Tool calls and thoughts in detail** (docs/design/chat-tools.md §14; hello feature unchanged). Every field marked `?` below is **optional on the wire**: a runner from before it omits it, a reader from before it ignores it, and a reader that knows it must work without it (the fallback is in the last column). A reader refuses a value of the wrong type for a field it knows (a string for `exitCode`); it reads past a `variant`, `status` or `outputKept` value it does not know and past fields it has never heard of. `fixtures/chat.json` holds every event type both with and without these fields (`events`), the refused junk (`invalidOptional`) and what is read past (`tolerated`).

| Field | Meaning | Without it |
|---|---|---|
| `tool.started.name` | The tool's own name (`Bash`, `create_issue`; an MCP tool's name without its server), ≤ 64 characters | Show `title` |
| `tool.started.server` | The MCP server the tool belongs to, ≤ 64 characters | — |
| `tool.started.subject` | The object of the call: the command, the path, the pattern, the address, the helper's task. One line (a line break is sent as `⏎`), ≤ 300 characters, masked. The reader writes the verb, so it can say "Running" and then "Ran" | Show `title` (past tense even while running) |
| `tool.started.variant` | A refinement of `kind`, which keeps its nine values: `list` (read), `create` (edit: a write to a path that did not exist when the runner read the call; `files.changed` stays the authority on created or modified), `glob` (search), `web_search` (fetch), `mcp`, `agent` (a helper), `question` (other), `plan` (think). An unknown value is shown as the kind's default | The kind's default |
| `tool.updated.output` | Live output, for agents that stream it: **the latest tail, replacing the previous one**, never an increment to append | Output appears at `tool.done` |
| `tool.updated.diff.line` | The first line of the change in the file (1-based) | A diff without line numbers |
| `tool.done.status` | `denied`: a person or a rule said no and the call did not run. `cancelled`: the call was still open when its turn was interrupted; it comes before that turn's `turn.done`, under the same `agentPath` as its `tool.started`. An unknown status is drawn as finished | A runner from before sent `failed` for a refused call and nothing for an interrupted one: treat a call still running at an interrupted `turn.done` as stopped |
| `tool.done.exitCode` | A command's exit code, where the agent says (it may be negative) | No exit fact |
| `tool.done.durationMs` | The agent's own time for the call | The difference of the two events' `at` |
| `tool.done.outputBytes` | The size in bytes of the whole output the tool gave (before control sequences were removed, before the cut, before masking) | No size line |
| `tool.done.outputKept` | Present only when `output` is a cut of a longer one: `head` (reads, searches, fetches: the start matters) or `tail` (commands and everything else: the end matters). The cut end carries `…` | `output` is whole, or (an older runner) its tail |
| `tool.done.attachments` | What the result held besides text: `{mime, bytes}` per item, at most 20. **Never the bytes**: an image is not in the event, the log or a frame | The text `[image]` in `output` |
| `tool.done.resultCount` | Matches or files found, where the agent gives a count | No count |
| `thought.done.durationMs` | How long the agent thought (the block's start to its stop in the agent's stream) | "Thought" without a time |
| `thought.done.redacted` | `true`: the vendor hid this thought; `text` is empty | — |

**Control sequences.** Text in `tool.started`, `tool.updated`, `tool.done`, `thought.done`, `turn.done` and `notice` is chosen by programs and pages the agent touched. The runner removes terminal control sequences from every string of those events (CSI, OSC, DCS and the other escape sequences whole, and every control character except tab and newline; a carriage return becomes a line break) **before** masking, so a secret with a colour code in its middle is masked whole. An unclosed OSC or DCS ends at the end of its line. Characters that change the reading direction or have no width are kept: a reader shows them as visible marks. Readers must still treat this text as untrusted plain text (never Markdown, never markup, never a link).

**What the 30-day log keeps.** `events.ndjson` holds exactly the events above, as sent: the masked input (strings ≤ 4,096 characters), `subject`, the masked output cut (≤ 16 KiB), the masked diff (≤ 64 KiB a side), the facts in the table and masked thoughts. It never holds the full output, an attachment's bytes or anything unmasked.

**Needs-you items** (`answerVia: session`): a permission request (the plugin's held `PermissionRequest` hook), a question (Claude's `AskUserQuestion`, held at `PreToolUse`) or a plan (`ExitPlanMode`, a permission). `item`: `id`, `kind` (permission · question · plan), `risk` (normal · high), `options` (what may be answered), `title`, `tool?`, `input?`, `why?` (high risk, in plain words), `questions?[{text, header, options[{label, description, preview?}], multi}]`, `markdown?` (the plan), `expiresAt` (held 540 s). Answers (`chat.respond` `response`): `{kind: allow_once | allow_session | deny | answers | approve_plan | keep_planning, message?, answers?}`; `answers` maps a question's text (or its index) to a label, labels (multi-select) or free text ("Other…"); `deny` with a `message` is "tell it what to do instead" (for a question: skip with a reply). Outcome `accepted`, or `stale` when the item is gone (answered elsewhere, expired, interrupted, the runner restarted): exact, by id, never keystrokes. **High risk** (git push, package installs, `sudo`, deletes outside the project, network use, credential reads, edits outside the project): `allow_once` and `deny` only, and allowing needs `fresh_stepup: true`, which web sets itself (a session stepped up in the last 5 minutes; never an API token), else the runner answers `stepup_required`. Each item also goes to web as a durable machine event **`chat_needs`** `{sessionId, needId, kind, risk, title, tool, agent}` (paneId `""`) for push.

**Agent status events in the machine log.** `agent.ready`, `agent.limits`, `agent.context` and `tool.progress` are also queued as durable machine events (`event`, paneId `""`) whose `type` is the chat event's type and whose `data` is the chat event as masked for the chat, less `seq`/`at`/`type`, plus `agent` (the plugin). `tool.progress` goes at most once per 60 s per `toolId`, `agent.context` once per 60 s per chat; `agent.ready` and `agent.limits` always (runner/crates/runner/src/chat/mirror.rs).

**Per login kind** (D-C4, decided 2026-10-10 "guarded (b)"; first written 2026-10-06). The plugin manifest's `[chat] logins` lists the login kinds that may chat (Claude: `api_key`, `cloud`; the login is read from the chat's environment: `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` = api_key, `CLAUDE_CODE_USE_BEDROCK` / `_VERTEX` = cloud, else subscription). A **subscription** login may chat only when web's policy for the machine's owner allows it: `config` carries `chat: {subscription: "allow" | "deny", autoApprove: "allow" | "deny"}` (an admin's Settings → Agent chat, over the server's `CHAT_SUBSCRIPTION`: `everyone` (default, interactive only) · `admins` · `nobody`, and `CHAT_AUTO_APPROVE`: `allow` (default) · `forbid`; unknown until the first `config` = deny). Otherwise `chat.start` answers `chat_login_not_allowed` and nothing starts: the terminal, with its permission buttons, is the way.

**Per transport** (Phase 21 C4). `[chat] transport` says how the runner drives the CLI; the events, the frames and the `chat.*` methods are the same for every one. `stream-json` (Claude): messages on stdin, events on stdout, decisions through held hooks. `json-rpc` (Codex's `app-server`): requests both ways on stdio, one JSON object per line. The runner opens a conversation (`initialize`, then `thread/start`, or `thread/resume` with the thread id it keeps as the chat's `vendorSessionId`), sends each message as `turn/start`, stops a turn with `turn/interrupt` (the process stays), and answers the agent's approval requests (`item/commandExecution/requestApproval`, `item/fileChange/requestApproval`) on the request's own id with `accept`, `acceptForSession`, `decline` or `cancel`: these are the needs-you items (`allow_once`, `allow_session`, `deny`), with the same risk rules and step-up. A line over 4 MiB or one that is not JSON is dropped with a notice; a request the chat cannot carry yet (a question, an MCP form) is refused on its id with the notice `answer_in_terminal`; a child that does not open its conversation in 30 s, or does not end an interrupted turn in 10 s, is stopped (`agent_silent`). `[chat] min_agent` is the oldest CLI version with the structured mode: on an older one `chat.start` fails with `chat_agent_too_old` (the message says which version is needed) and panes get no `Agent.chat`; a version that could not be read is not refused.

**Masking.** Before an event gets its seq, every string in it passes the runner's masker: the values of secret-named variables the chat's CLI can see (`*_API_KEY`, `*TOKEN*`, `*SECRET*`, …, at least 8 characters) and their base64 and percent-encoded forms, plus credential shapes (provider token prefixes, JWTs, private keys, `Authorization:` headers, `user:pass@` URLs, `NAME=value` where the name says secret). Long hex and base64 runs are kept (commit hashes). The log on disk, every frame, `chat.read`, `chat.list` and the `chat_needs` push event never hold a raw secret the runner knows of.

**Unattended runs on a subscription login.** `config.chat.unattended: "allow" | "deny"` (absent = allow, an older web) says whether the machine's owner may run a subscription login with nobody watching (web: admins allow, everyone else deny). With `deny`, a subscription chat in Auto-approve that nobody has watched (no `chat_attach`) for a minute goes back to `ask_first` (`session.mode` + `notice` `unattended_needs_api_key`), and `chat.mode {mode: auto_approve}` on such a chat answers `unattended_needs_api_key`. API-key and cloud logins are not affected. Headless, scheduled and triggered runs use the same switch when they land.

**Chat offer per pane** (hello feature `chat_offer`). A pane's `Agent` may carry `chat`: `{}` = this agent session can open as a chat (its plugin has `[chat]` and the login may chat), `{id}` = the chat that already holds the session (`chat.handoff {pane_id, to: chat}` continues that chat). The runner binds chats to panes from the plugin's `session.started` (session id, source) and `session.ended`: a chat whose session ends in its pane is released (`session.handoff {to: chat}` + `notice terminal_ended`; `terminal_closed` when the pane is gone, `terminal_new_session` when another session starts there); a chat whose session starts in a pane follows it (`session.handoff {to: terminal, paneId}`); if that chat was driving the session at the time, its agent stops (`notice opened_elsewhere`; the turn ends `interrupted`, waiting messages are dropped).

**Auto-approve** (Phase 21 "Bypass permissions", design agent-chat.md §11). `auto_approve` is an opt-in mode per chat: the plugin maps it to the CLI's own bypass mode (Claude `bypassPermissions`). `chat.start {mode: auto_approve}` and `chat.mode {mode: auto_approve}` need web's policy (`config` `chat.autoApprove: "allow"`; absent or `"deny"` answers `auto_approve_forbidden`) and `fresh_stepup: true` (else `stepup_required`). While it is on, the chat's generated hook settings add `tmuxedo-runner hook --guard` on **every** tool (`PreToolUse`, no matcher; hooks still run in bypass mode). The runner answers it: the high-risk classes above are the **never** list: denied, with the reason told to the agent, a `notice` `auto_blocked` in the chat and a durable machine event **`chat_auto`** `{sessionId, action: "blocked", tool, title, why, agent}`; anything else goes on (the CLI asks nobody) and is audited per turn as `chat_auto` `{action: "approved", count, tools[≤ 50], agent}` (and shown in the chat as its tool rows). The guard **fails closed**: no runner answer, junk or no chat id is a deny. A question (`AskUserQuestion`) is still held for a person. When web's policy turns to deny, every chat in Auto-approve goes back to `ask_first` (`session.mode` + `notice` `auto_approve_off`; a turn in progress has its remaining tools denied). A handoff to the terminal resumes without it.

**Files** (`chat.file {session_id, path}`, the Files panel's Preview · Raw · Changes). `path` is relative to the chat's work folder or absolute inside it. Confined by the runner's one path resolver (the jail, [design/file-browser.md](design/file-browser.md) §3.4): the path is walked from the work folder's open handle and **no link is followed**, in any position, whether it points outside or stays inside (`file_refused`); only regular files with one name (a hard-linked file is `file_refused`), on the work folder's own filesystem. A path is refused, not cleaned up, when it has a `..`, a `:`, a `\`, a control character, a component ending in a dot or a space, or a Windows device name (`con`, `nul.txt`, `aux.c`): `invalid_path` (`..`: `file_refused`, as before). **Secret files are refused**, by a name folded for case and Unicode (NFKC, zero-width characters removed, trailing dots and spaces removed) even when the agent wrote them (`.env*`, key files, SSH keys, `.netrc`/`.npmrc`/`.pypirc`/…, cloud and SSH credential folders, `.git/` internals; `packages/protocol/fixtures/secret-files.json` holds runner and web to one list): `file_refused`. Answer `{type: chat_file, path, absPath, mime, size, mtime, text?, data?, truncated, binary, changes}`: text up to 2 MiB, masked like every chat string; a PNG/JPEG/GIF/WebP up to 2 MiB as base64 `data`; anything else neither. `changes`: `{kind: new}` (created in this chat), `{kind: tool, diffs[{oldText, newText}]}` (its edit tools), `{kind: git, patch}` (`git diff HEAD` of a tracked file, masked, ≤ 512 KiB) or `{kind: none}`. Errors: `invalid_path`, `file_refused`, `file_not_found`, `file_unreadable`. **Turn-end scan:** at each `turn.done` the runner compares `git status` of the work folder with the one taken when the turn started; new or changed files that no tool event named (a shell command's output) become `files.changed` with `source: watch`. A folder that is not a git work tree is not scanned.

**Chat ⇄ terminal** (one driver per session). `chat.handoff {to: terminal}` waits for the turn boundary (`turn_running`, or `stop: true` to interrupt), stops the structured CLI and opens a new workspace whose pane runs the plugin's `[resume]` (`claude --resume <id>`); the chat says `session.handoff` and refuses messages (`chat_in_terminal`) until `chat.handoff {to: chat}`, allowed when the pane's agent is not blocked: the pane closes and the next message resumes the same session in structured mode. `chat.handoff {to: chat, pane_id}` with no `session_id` opens any pane's agent session as a new chat, in the same project folder.

**Turns taken in the terminal** (plugin `[chat] transcript`, Claude `claude-jsonl`). The runner reads the agent's own transcript, the file a hook named (`transcript_path`, kept as the pane's `session_path`) or else `<config dir>/projects/*/<session id>.jsonl`: only a regular file named for that session in a `projects` folder, never through a symlink, at most its newest 4 MiB; its lines are untrusted and are masked and cut like the chat's own events. The turns written there since the chat last drove the session are shown as turns (`message.user`, the agent's events, `turn.done`); when older lines had to be left out, `notice earlier_turns` says so. A session with no conversation yet (Claude writes its transcript from the first turn on) is started under its id (`--session-id`) instead of resumed. When no transcript can be found, the chat says so with `notice terminal_turns`. **Mid-turn**: while the terminal's turn runs, `to: chat` succeeds when the transcript is known (else `agent_busy`): the pane stays, the chat shows the turn `working` with its events as they are written, messages wait, and when the turn ends (the agent's Stop hook; the pane closing ends it as failed) the pane closes, the turn ends in the chat and the waiting message is sent. `to: terminal` meanwhile answers `turn_running`.

**Failed turns in words.** `turn.done {status: failed, error}` carries the CLI's own text when it gave one; Claude's bare result codes become sentences (`error_max_turns`: "The agent reached its turn limit.", `error_max_budget_usd`: "The agent reached its spending limit.", `error_during_execution`: "The agent hit an error while working.", any other: "The agent's turn failed."). Clients show older runners' codes the same way and never show a raw code.

## Agent status events

The agent CLI reports more about itself than a conversation shows: its rate-limit reading, each MCP server's state at start, a long tool's heartbeat, how full the context is, retries, hooks that failed, and a fuller account at the end of a turn. The runner turns these into the agent-neutral events below. They go on the chat's event stream (`chat.read`, CHAT frames, `GET …/chats/{id}/events`), next to the events in "Agent chat" above. They name no consumer. A plugin, an API client or the UI each read what they need.

This section is the vocabulary: each event, field by field, and the CLI line that fills each field. Plan `agent-events` adds the events one item at a time. Until an item lands, a runner does not send its event. A reader must treat that the same as an agent that does not report the fact.

**Every field is optional, and so is every event.** Claude Code fills the most fields. Another agent CLI may fill fewer or none: a parser sends a field only when its CLI gives it, and never makes up a value (no zero for a count it did not get, no `0` for a percentage it cannot work out). A reader works without any field. It reads past an unknown field, an unknown window name, an unknown `status` word and an unknown event type. It refuses a value of the wrong type for a field it knows, as with the tool fields above. A plugin whose CLI has none of these lines gives none of these events, and its chats run as before.

**Field names** are camelCase, like the other chat events (`toolId`, `durationMs`), whatever the CLI calls them. Times are Unix **milliseconds**, and durations are `…Ms`. The CLI's own words (a window name, a status, a permission mode, an MCP state) pass through as strings of at most 64 characters, with control sequences removed (below). Readers must not assume a closed set.

**Source lines** in the tables are Claude Code's `--output-format stream-json --verbose --include-partial-messages` lines, recorded from CLI 2.1.332. The recorded fixture (plan item `agent-events/capture`) holds the authority on their shapes: the parser tests read it, and a change in the CLI shows up there first. `a.b` means the field `b` inside `a`.

### `agent.limits`

The agent's own usage-limit reading. A chat that runs with nobody watching still shows how close its account is to a limit.

| Field | Meaning | Claude Code: from `rate_limit_event` |
|---|---|---|
| `windows` | One entry per limit window the agent reported, keyed by the CLI's window name (`five_hour`, `seven_day`, `seven_day_opus`, …; an open set) | `rate_limit_info.unifiedWindows.<name>`. When `unifiedWindows` is missing, the one window `rate_limit_info.rateLimitType` names, from `rate_limit_info`'s own `utilization`, `resetsAt` and `status` |
| `windows.<name>.usedPct` | How much of the window is used, 0–100 (a number, not rounded) | `utilization` × 100 (the CLI gives a fraction: `0.25` is 25) |
| `windows.<name>.resetsAt` | When the window resets, Unix ms | `resetsAt` × 1000 (the CLI gives seconds) |
| `windows.<name>.status` | The CLI's word: `allowed`, `allowed_warning`, `rejected`, … | `status` |
| `source` | Where the reading came from: `agent` (the CLI said so). Other values may come later | always `agent` |

One CLI line may carry only some windows. The event always carries every window the chat knows, with the newest reading for each. It is sent only when a value changes, not for every line. It is durable (it stays in the chat's log), and `chat.get` / `GET …/chats/{id}` carries the latest one as `limits`. Not used yet: `overageStatus`, `isUsingOverage`, `overageEnabled`, `overageDisabledReason`.

### `agent.ready`

What the agent started with. It is sent at each start of the CLI (a new chat, a resume, a wake, a model change). It is sent again when the CLI reports a changed start state in the same run: Claude Code sends `system/init` again once MCP servers that were `pending` have connected.

| Field | Meaning | Claude Code: from `system` / `init` |
|---|---|---|
| `version` | The CLI's version | `claude_code_version` |
| `model` | The model the CLI says it runs | `model` |
| `permissionMode` | The CLI's own permission mode word (`default`, `plan`, `acceptEdits`, `bypassPermissions`, …). The chat's `mode` stays tmuxedo's word | `permissionMode` |
| `cwd` | The folder the agent runs in | `cwd` |
| `keySource` | Where its credentials come from, in the CLI's word (`none` is a subscription login) | `apiKeySource` |
| `mcp` | `[{name, status}]`: each MCP server and its state in the CLI's word (`connected`, `pending`, `failed`, `needs-auth`, …), at most 64, names at most 128 characters | `mcp_servers[].name`, `.status` |
| `toolsCount` | How many tools the agent has (never the list) | the length of `tools` |
| `agents` | The helper agents it can start, by name, at most 64 | `agents` |
| `plugins` | `[{name, version?}]`, at most 64 (never a path) | `plugins[].name`, `.version` |

An MCP server whose status is `failed` or `needs-auth` also gives a `notice` that the person sees: code `mcp_failed` or `mcp_needs_auth`, with text that names the server ("The MCP server plugin:x:y failed to start. Its tools are missing from this chat."). The same server in the same state gives one notice per start of the CLI, not one per `init`. `pending` gives no notice. Never sent: the tool list, the slash commands, the skills, the memory paths, the socket paths.

### `tool.progress`

A long tool is still running. A client can tell a slow tool from an agent that has stopped answering.

| Field | Meaning | Claude Code: from `tool_progress` |
|---|---|---|
| `toolId` | The call, as on its `tool.started` | `tool_use_id` |
| `tool` | The tool's name | `tool_name` |
| `elapsedMs` | How long it has run | `elapsed_time_seconds` × 1000 |

It is ephemeral, like `message.delta`: it is never kept in the chat's log. It is throttled to at most one every 30 s per `toolId`, and the first one is sent at once. A helper's tool gives it under its `agentPath`. Nothing comes after the call's `tool.done`.

### `agent.context`

How full the agent's context was at each request to the model. Only the main agent counts: a helper's requests do not.

| Field | Meaning | Claude Code: from `stream_event` |
|---|---|---|
| `inputTokens` | Uncached input of the request | `message_start` `message.usage.input_tokens` |
| `cacheReadTokens` | Input read from the cache | `message_start` `message.usage.cache_read_input_tokens` |
| `cacheWriteTokens` | Input written to the cache | `message_start` `message.usage.cache_creation_input_tokens` |
| `outputTokens` | What the request wrote | `message_delta` `usage.output_tokens` |
| `contextPct` | (input + cache read + cache write) as a percentage of the model's context window. Sent only once the window is known | the window is `result` `modelUsage.<model>.contextWindow` from an earlier turn of this chat. There is none before the first turn ends, so the field is left out until then |
| `model` | The model of the request | `message_start` `message.model` |

It is throttled to at most one every 30 s per chat. The last one of a turn is always sent before `turn.done`. It is ephemeral. A request that stops with `message_delta` `delta.stop_reason` `max_tokens` or `refusal` also gives a durable `notice` (`max_tokens`: "The agent's reply was cut off at its length limit."; `refusal`: "The model declined to continue.").

### Retries

Every `system` / `api_retry` is counted on its turn. The first one in a turn still shows the `notice` `api_retry` ("Retrying after …"). The others give no row. `turn.done` carries them (below), each as:

| Field | Meaning | Claude Code: from `system` / `api_retry` |
|---|---|---|
| `attempt` | Which retry this is (1 is the first) | `attempt` |
| `delayMs` | How long the CLI waited before it | `retry_delay_ms` |
| `status` | The HTTP status that caused it, when there was one | `error_status` |
| `error` | The kind of error, one line of at most 80 characters | `error.type`, else `error` when it is a string, else `error_category` |

### Other `system` lines

A hook that failed gives a durable `notice` `hook_failed`, with text that names the hook and the first line of its error: "The SessionStart hook SessionStart:startup failed: node: command not found". The source is `system` / `hook_response` with `outcome` `error` (or a non-zero `exit_code`): `hook_event`, `hook_name`, and the first non-empty line of `stderr`, else of `output`, cut to 200 characters and masked. The other subtypes are counted, never shown: `hook_started`, a hook that succeeded, `status`, `notification`, `informational`, `commands_changed`, `thinking_tokens`, `background_tasks_changed`, `task_*`, `permission_denied` (its `message` goes to `turn.done`'s `permissionDenials`, below), and any subtype not known yet. They do **not** give `unknown_event`. The counts go on `turn.done`.

### `turn.done` usage

The fields `turn.done` already carries in `usage` (`inputTokens`, `outputTokens`, `cacheReadTokens`, `cacheWriteTokens`, `costUsd`, `durationMs`) stay as they are. These fields are added:

| Field | Meaning | Claude Code: from `result` (unless named) |
|---|---|---|
| `models` | Per model: `{<model>: {inputTokens, outputTokens, cacheReadTokens, cacheWriteTokens, costUsd}}` (a turn with helpers on other models has several entries) | `model_usage_since_last_result.<model>` (this turn alone), else `modelUsage.<model>` (the session so far, from an older CLI): `.inputTokens`, `.outputTokens`, `.cacheReadInputTokens`, `.cacheCreationInputTokens`, `.costUSD` |
| `cacheWrite5mTokens`, `cacheWrite1hTokens` | The cache writes split by how long they live | `usage.cache_creation.ephemeral_5m_input_tokens`, `.ephemeral_1h_input_tokens` |
| `numTurns` | How many model turns the agent took | `num_turns` |
| `durationApiMs` | The time spent waiting on the model | `duration_api_ms` |
| `stopReason` | Why the last request stopped, in the API's word (`end_turn`, `max_tokens`, `refusal`, …) | `stop_reason` |
| `permissionDenials` | `[{tool, toolId?, reason?}]`: calls that were refused, at most 50 | `permission_denials[].tool_name`, `.tool_use_id`. `reason` is the `message` of the `system` / `permission_denied` line with the same `tool_use_id`, one line, masked. **Never** `tool_input`: it can hold a whole file |
| `retryCount` | How many `api_retry` lines the turn had | counted |
| `retries` | The newest 20 of them, shaped as in "Retries" | `system` / `api_retry` |
| `systemCounts` | `{<subtype>: n}`: the other `system` lines of the turn, at most 32 subtypes | counted |

### Another agent CLI

A plugin's parser (`runner/crates/runner/src/chat/<agent>.rs`) fills what its CLI reports and leaves out the rest. For example, a CLI with no rate-limit line gives no `agent.limits`. One whose start line has no MCP list gives an `agent.ready` without `mcp`. One that reports a single total gives `turn.done` without `models`. The tests check that a parser for another CLI gives none of these events from its own lines and still drives a chat (plan item `agent-events/tests`).

**Untrusted text.** Every string in these events comes from the CLI or from programs it ran, as with `tool.*` and `notice`. Control sequences are removed and secrets are masked in the same order ("Control sequences" above). Readers show it as plain text.

## Secrets (Phase 14)

Design: [design/secrets-and-env.md](design/secrets-and-env.md). Values never cross the relay in plain text: web seals each one to the
runner's own X25519 key (`packages/protocol/src/secrets.ts`, `runner/crates/runner/src/secrets/seal.rs`; fixtures
`packages/protocol/fixtures/secrets.json`, checked from both sides):

```
sealed = "x1." b64url(epk) "." b64url(nonce) "." b64url(ciphertext ‖ tag)
key    = HKDF-SHA256(salt = epk ‖ runner_pk, ikm = X25519(esk, runner_pk), info = "tmuxedo-secret-v1")
AEAD   = ChaCha20-Poly1305(key, nonce, aad = context)
```

`context` is `<machineId>|req:<id>` for the answer to request `id`, `<machineId>|mask` for a mask list: a blob replayed into
another answer or to another machine does not open.

| Frame | Direction | Fields | Meaning |
|---|---|---|---|
| `secret_key` | runner → gateway | `id`, `alg` (`x25519-hkdf-sha256-chacha20poly1305`), `publicKey` (base64url, 32 bytes) | Sent after every `welcome`. Web stores the key on the machine (audited when it changes) and answers `secret_res {id, result: {ok}}` followed by a `secrets` frame. The private key is a 0600 file in the runner's state directory. |
| `secret_req` | runner → gateway | `id`, `names` (1–32), `purpose` {`kind`: `exec`\|`mcp`\|`agent`\|`git`\|`pane`\|`task`\|`ssh`\|`script`, `plugin`?, `paneId`?, `mcp`?, `program`? (resolved absolute path), `host`?, `project`?, `taskId`?, `scriptId`?, `profileHash`?} | Values for one use. Web picks the narrowest scope per name (project > machine > user), checks its bindings allow this purpose, records the delivery (the mask list) and audits names and purpose. The machine's setup profile adds bindings of its own (see "Setup profiles"): when the secret's stored bindings refuse, the one the profile resolves (this machine's or the user's) is delivered if the profile allows the purpose. `script` (`scriptId`, `profileHash`): one setup-profile script; audited with `scriptId` and `profile` (the hash). |
| `secret_res` | gateway → runner | `id`, `result` {`sealed`, `missing`[], `denied`[]} \| `error` {`code`, `message`} | `sealed` opens to `{values: {NAME: value}, versions: {NAME: n}}`. Codes: `not_allowed`, `secret_unavailable`, `secrets_unconfigured`, `no_key`, `unavailable` (web not reachable), `not_supported` (old gateway). |
| `secrets` | gateway → runner | `policy`? {`names`: [{`name`, `bindings`[]}], `offlineCache`, `guardOff`?[]}, `mask`? (sealed `{values: [{name, value}]}`), `revoked`?[] | After key registration and whenever web changes what the machine may use (`machine.secrets` RPC). `policy` holds names and bindings only. `mask` lists every value delivered to the machine in the last 30 days (every version), so the runner masks them in pane output even after a restart. `revoked` names are dropped from the runner's memory at once. |

Bindings (`@tmuxedo/protocol` `SecretBinding`): `{kind: "mcp", plugin, server}` (`server` `*` = any of the plugin's), `{kind: "git", hosts[]}`,
`{kind: "exec", programs[]}` (a bare name matches the resolved file name, an absolute path matches exactly), `{kind: "agent", plugin}`,
`{kind: "pane"}`. Both sides apply the same rule; web's answer is the authority.

**On the runner.** Values live in memory only, zeroized on drop, 15 minutes after their last use (pane-bound ones while the policy
binds them); an opt-in BYO machine keeps a copy sealed to its own key on disk. Every pane's bytes pass the masker at the holder read
(raw, base64 at any alignment, percent- and JSON-encoded; same length), and so do outgoing text frames and durable events. The local
socket (never the gateway) serves `secret.list`, `secret.git_credential {host}` and `secret.agent_env {plugin}` to processes in a pane
(`SO_PEERCRED` / `LOCAL_PEERPID` → session leader = a pane), and `secret-exec.sock` runs `tmuxedo secret exec` (the caller passes its
stdio with `SCM_RIGHTS`; the runner starts the allowed program itself). `project.env {cwd, previous}` answers the shell's cd hook.

**Events.** `secret_exposed` {`name`, `plugin`, `kind`, `transcript`} (durable, names only): a turn's transcript held a masked value.
Web marks the secret (the rotate banner) and pushes (`machine_health` group).

**Project env.** `config` also carries `projects` {project key: {NAME: value \| null}} (keys: normalised git remotes such as
`github.com/org/repo`, or `path:<machineId>:<abs>`). A new pane whose cwd is in a project gets that env over the machine's
(pane > project > machine > user; null unsets); bash and zsh panes get a cd hook in shell-init.sh that asks `project.env` on every
directory change and exports or restores accordingly.
## Secret drop

Design: [design/secret-drop.md](design/secret-drop.md); user help: [secret-drop.md](secret-drop.md). A key handed to one pane or chat for a few minutes. The giver's client seals
it to the runner's key (`packages/protocol/src/drop.ts`, `runner/crates/protocol/src/drop.rs`; vectors and frames in
`fixtures/secrets.json`, checked from both sides) under `<machineId>|drop:<id>`, plaintext
`{v: 1, name, value, target: {pane} | {chat}, uses, ttl_s, modes, programs}`, and a mask copy under `<machineId>|mask:drop:<id>`,
plaintext `{v: 1, name, value}`. Web and the gateway see ciphertext only. The runner lists `secret_drop` in `hello.runner.features`
once a drop can also be used (`tmuxedo secret exec --drop`); the gateway sends `drop` and `drop_revoke` only to such a runner.
It lists `secret_drop_guard` when its agent hook guard also covers drops (env dumps, `$NAME`, drop-file reads in the pane
holding the drop; design/secret-drop.md §13).
Every object below, and the sealed plaintexts, are read **strictly**: a field the runner does not know is refused by name.
Web gives a drop with the runner method `secret.drop` over `machine.call` (params `DropCallParams`: `{id, name, target: {pane} | {chat},
uses, ttl_s, modes, programs, sealed}`, read as strictly; the answer is `{expiresAt}` or the error codes of `drop_ack` below), served
from the gateway only (`forbidden` on the local socket). The agent uses a drop with `tmuxedo secret exec --drop NAME -- <cmd>`
(design §12).

| Frame | Direction | Fields | Meaning |
|---|---|---|---|
| `drop` | gateway → runner | `id` (`d_` + 8–62 base64url), `name` (`[A-Z_][A-Z0-9_]{0,63}`), `target` {`kind`: `pane`\|`chat`, `id`}, `ttlSec` (60–3600), `uses` (`once`\|`until_expiry`), `modes` (`["exec"]`\|`["exec","file"]`), `programs` (0–16), `sealed` | The drop request's clear policy and the sealed drop. The runner opens it, refuses it unless the sealed policy equals the clear one, adds the value (and its encodings) to the mask set, **then** answers `drop_ack`. The value stays in memory only, zeroized when the drop ends; it stays in the mask set 30 days. TTL runs from the ack. |
| `drop_revoke` | gateway → runner | `id` | End it now: `drop_ended {reason: "revoked"}`, or `drop_ack {error: no_drop}` for an id the runner does not hold. |
| `drop_ack` | runner → gateway | `id`, `expiresAt` (unix ms) \| `error` {`code`, `message`, `field`?} | Codes: `unknown_field` (`field` names it, e.g. `asVar`, `target.window`, `sealed.argv`, or `modes` for an unknown mode), `bad_request` (`field`), `no_key`, `open_failed` (wrong key or context), `policy_mismatch`, `feature_missing` (`file` mode on a runner without `secret_drop_file`), `target_gone`, `id_taken` (an id given before), `no_drop`. `id` is `""` when the frame's id could not be read. |
| `drop_ended` | runner → gateway | `id`, `reason` (`expired`\|`used`\|`revoked`\|`target_gone`\|`replaced`), `uses` | The value is gone from the runner's memory. `replaced`: a newer drop of the same name for the same target was accepted. Not sent at runner exit (the connection goes with it): web ends a drop it never heard of 2 min after its expiry (`unreported`). The gateway projects it to web as machine-state `dropsEnded` (only from a runner listing `secret_drop`). |

`secrets` also carries `dropMasks`? [{`id`, `sealed`}]: the mask copies of the machine's drops of the last 30 days (whole list each
time; only to a `secret_drop` runner). The runner opens them only into the masker, so a ring replay after a restart is masked too;
an expired drop stays expired.

A runner listing `secret_drop_note` (design §14) **tells** the target after the ack: a note with the name, how to use it, the
uses, the allowed programs and the time left, never the value. A chat gets it as a message (`clientMsgId` `drop:<id>`, queued
behind a running turn); a pane gets it typed (bracketed paste, Enter) only while an agent runs there with no open decision, and
waits until then, at most until the drop ends (a shell is never typed into). Local `secret.list` (read strictly: `unknown_field`)
answers `{secrets, drops: [{name, target {kind, id}, uses, used, programs, expiresAt, leftS, use}]}`: the caller's pane's or
chat's drops (every drop for a caller outside tmuxedo); an older runner leaves `drops` out.

## Setup profiles

A machine's **effective setup profile** (docs/design/setup-profiles.md §3–§7) reaches its runner as a `profile` frame. Only a runner whose `hello.runner.features` lists `profiles` gets one; to an older runner the gateway sends nothing and drops any `profile_status` it sends. Fixtures: `packages/protocol/fixtures/profiles.json`, checked by both parsers.

| Frame | Dir | Fields |
|---|---|---|
| `profile` | gw → runner | `{v: 1, hash, version, doc, locked?, secrets?}` |
| `profile_status` | runner → gw | `{hash, state, steps: [{entry, result, ms, error?}], drift?: [{entry, detail}], at}` |
| `profile_log` | runner → gw | `{hash, scriptId, runId, seq, chunk, end?: {exitCode, startedAt, endedAt}}` |
| method `profile.apply` | web → runner (`machine.call`) | `{repair?: bool}` → `{hash, repair: [entry], queued}` |

- **Who sends it:** web resolves the profile (`resolveEffectiveProfile`) and calls `machine.profile {machineId, frame}` (Internal endpoints) whenever an input changes (a profile saved, restored or deleted, a team attach, a secret added, replaced or deleted), for every live machine it reaches, and again whenever a machine comes online. On a profile write it first sends the machine's `secrets` frame (`machine.secrets`), whose policy now carries the bindings the profile grants: env refs → `pane` / `agent` (plugin `*` for every agent) / `agent:<id>`, script secrets → `{kind: "script", scriptId}` (telemetry header secrets: none yet, the OTLP relay item). Only names with a secret behind them count. The gateway remembers nothing and answers `{delivered}`.
- `hash`: SHA-256 over the doc and the versions of the secrets it names (`effectiveProfileHash`). `version`: web's clock at resolve time (ms). It only grows, and the runner ignores a frame whose version is lower than the one it holds. `doc`: the effective document (no nulls, no locks, scripts for other platforms already dropped). `locked`: the keys a team or template locked (`env.NAME`, `plugins.<id>`, `scripts.<id>`, `telemetry`). `secrets`: each secret name the doc uses and its version, never a value.
- **Default model:** a `chat.start` with no `model` takes the held profile's `doc.models.default.<agent>`. A `model` on `chat.start` or `chat.model` wins. A value that is not a model name, or for an agent with no model flag, is ignored.
- **The runner** keeps the frame in `<state>/profile/held.json` and what it applied in `<state>/profile/applied.json` (0600, no secret values). It runs a pass at start (with the held profile, offline too) and on every frame. The pass goes plugins, env, scripts, and each step compares before it writes:
  - **plugins:** a plugin is turned on or off when the profile's value changed since it last applied, or when the entry is locked. An unlocked plugin the user toggled on the machine keeps that choice until the profile changes it. `skipped` when the plugin is not on this machine.
  - **env:** profile values form a layer **under** web's `shell.env`. Locked entries go **over** every layer, project env included. New panes and chats get the layer at once (`shell-init.sh` is rewritten). Open shells get it with `tmuxedo reload-shell`. A secret reference (`{secret, to}`) is never in the layer or `shell-init.sh`, so `reload-shell` does not export it: it is `ok` when `secrets` gives its name a version, `skipped` ("no secret named …") when not, and reaches **new** panes (`to: pane`, the default) and agents (`agent` = every agent, `agent:<id>`) at spawn time under its env name (its key), from the values the runner fetched for that purpose. A locked one goes over every other layer in a new pane. (A pane ref also makes the secret pane-bound under its own name, so with a different env name a pane sees both.)
  - **scripts:** run in document order, one at a time, off the daemon's loop. Each gets its own process group, its `timeoutSec`, the cwd `<state>/profile/work/<id>`, and its body in a 0600 file (never in argv). `once` runs until it has succeeded once. `on_change` runs when `sha256(body ‖ shell ‖ secret versions)` differs from its last success. `every_start` runs at each runner start and on a change. A run that failed does not run again for the same input until the next start or a change. A script that names secrets gets them in its own process environment and nowhere else: the runner asks `secret_req` purpose `{kind: "script", scriptId, profileHash}` just before it runs (never cached, never in the sealed offline copy, never in argv, its body file, `applied.json` or a log), sets them for that process only, and drops (zeroizes) its copy once the process has started. A name web has no secret for is `skipped`; values that cannot be had now (offline, the policy that allows them not here yet, a timeout) skip the script without recording a run, so it is due again at the next pass, and a policy change starts that pass; any other refusal fails it. Output is masked and kept in `<state>/profile/logs/<id>.log` (64 KiB) and sent as `profile_log` (below).
- `profile_status`: `applying` when a pass starts, then `applied`, `partial` (something failed or was skipped) or `failed` (everything that ran failed). `steps[].entry` is the entry key, and `result` is one of `ok | changed | failed | skipped`. The runner resends its last status after each `welcome`. The gateway rebuilds it with `parseProfileStatus` and passes it to clients and to web (machine-state `setup`). Web keeps it as `MachineSetupStatus` (`GET /api/machines/{id}/setup`).
- `profile_log`: when a script run ends, its masked log in chunks of at most 16 KiB (`seq` from 0, cut on character boundaries; an empty log is one empty chunk); the last carries `end` (`exitCode` null: killed or never started; times in ms). `runId` is `[A-Za-z0-9_-]{1,64}`, unique on the machine. The gateway rebuilds each with `parseProfileLog`, passes it to clients as it comes, and hands web the whole run once `end` is in (machine-state `setupRuns`; a piece out of order cuts the log there, at most 4 runs open). Web keeps the newest 20 runs per (machine, script) as `SetupScriptRun`. A run that ends while the gateway is away is only on disk.
- **Drift:** at the first slow tick after a pass and every 10 minutes after, the runner compares the machine with the profile it applied: each plugin that is on this machine and no longer enabled as the profile set it, and each script with a `check` whose last run for the current input succeeded (the check runs like the script, in its work folder, 5 s; a non-zero exit is drift). A drifted **locked** entry is put back at once by a pass (once per 10 minutes; a repair that does not hold is reported). Anything else is `profile_status {state: "drift", drift: [{entry, detail}]}` with the last pass's steps; when the machine matches again the runner resends the pass's own state.
- **`profile.apply {repair?}`** (web-only: not in the public method table): a pass now, failed scripts retrying (queued behind a pass that is running: `queued: true`). `repair: true` also puts back every entry of the last drift report, unlocked ones included: plugins are set to the profile's value, scripts run again. `no_profile` when the runner holds none yet. Web: `POST /api/machines/{id}/setup/apply`.

## Queued prompts (Phase 26)

Runner hello feature: **`queued_prompts`**. Design: [design/away-from-desk.md](design/away-from-desk.md) D-AD6; web's routes: [api.md](api.md) "Queued prompts".

A prompt the owner types while the machine is offline is sealed **in the client** (browser; `@tmuxedo/protocol/seal`, the same envelope as the Secrets mechanism above, built on `@noble/*`) to the runner's X25519 key, fetched from web's `GET /api/v1/machines/{id}/seal-key`, under the context **`<machineId>|queued:<id>`** (the client picks the id). Web stores the envelope and never opens it; only API-token callers may still hand web the text, which web then seals the same way, so a blob does not open under another id or on another machine. The plaintext is `{v: 1, text, target: {chat: <sessionId>} | {pane: <paneId>}, expiresAt?}` (`expiresAt` in ms since the epoch); target and expiry live inside the seal, so web cannot redirect or extend a prompt. Web stores only the ciphertext.

When the machine is back (a machine-state post that does not say offline; at most every 10 s per machine) web calls, oldest first, **`queued.deliver {id, sealed}`** (`id` `[A-Za-z0-9_-]{8,64}`, `sealed` ≤ 96 KiB; web-only: not in the public method table). The runner opens it, then:

| Answer | Meaning | Web |
|---|---|---|
| `{type: "queued_delivered", id, to: chat\|pane, seq?, queued?, at}` | Delivered: a chat gets it as the owner's message (`client_msg_id` `q:<id>`; behind a running turn or an open decision it is queued as `chat.send` does), a pane has it typed with Enter | delivered |
| the same with `duplicate: true` | Already delivered (a resend after a lost answer or a restart): nothing is sent again | delivered |
| `session_ended` | The chat is gone, closed or in a terminal; the pane is gone or not running | failed |
| `queued_expired` | `expiresAt` passed before the machine was back | failed |
| `queued_unreadable` | It does not open (the runner key changed) or its plaintext is not the shape above | failed |
| `queued_busy` | The pane has an open decision or a held prompt: typing would answer it | still waiting, with that target's later prompts |

**Exactly once.** The runner keeps the last 512 delivered ids with their answers in `<state>/queued-delivered.json` (written atomically), so a resend answers `duplicate`; a chat also dedupes the `client_msg_id`.

## Checkpoints (Phase 23)

Runner hello feature: **`checkpoints`**. Design: [design/away-and-review.md](design/away-and-review.md) §3, §5; what is in and out: [handoff/checkpoints.md](handoff/checkpoints.md). Code: `runner/crates/runner/src/checkpoint/`, `runner/crates/protocol/src/checkpoint.rs`, `packages/protocol/src/checkpoint.ts`.

Before each agent turn (a hooked pane's `UserPromptSubmit`, a chat's turn, a headless task: before an agent task's turns, which are chat turns, and before a command task's command starts) the runner records the session's work tree, when it is in a git repository, as a commit in its own bare repository (`$TMUXEDO_CHECKPOINTS_ROOT`, default `${XDG_DATA_HOME:-~/.local/share}/tmuxedo/checkpoints`; `off` turns checkpoints off), one per repository, under `refs/sessions/<session>/<n>`. It is built with a temporary index: the user's index, HEAD, branches, stash and `.git` are never written. Recorded: tracked files and untracked files that are not ignored, with their modes (executable bit, symlinks). Not recorded: ignored files, `node_modules`, `.venv`, `target`, `dist`, `.next`, secret files (the `chat.file` list), files over 50 MiB, nested repositories; a restore never touches them. A turn waits for its checkpoint at most 8 s (then the turn goes on and nothing is recorded); a turn whose files did not change since the last turn's checkpoint adds none (a chat turn then adds its name to that checkpoint's `turns`). Kept: the last 50 per session, none older than 7 days.

**Methods** (`req`). A request names a session the runner knows (`pane` or `chat`, exactly one), never a folder. The machine's local socket answers every `checkpoint.*` with `not_supported`. A client socket may send `checkpoint.list`, `checkpoint.preview` and `checkpoint.create` with control of the owner's own machine (else `forbidden_scope`; a runner without the feature: `not_supported`); **`checkpoint.restore` changes files and travels through web only** (`POST /api/v1/machines/{id}/checkpoints/restore`, [api.md](api.md)); the gateway refuses it on a client socket with `forbidden_method`.

| Method | Params | Result `type` |
|---|---|---|
| `checkpoint.list` | `pane \| chat` | `checkpoint_list {available, reason?, message?, checkpoints[]}`, newest first. Not available (`available: false`, empty list) with an error code as `reason`, among them `not_a_repo` (the folder is in no git repository), `off`, `root_refused` (the checkpoints folder is inside this repository), `folder_gone`, `git_missing` |
| `checkpoint.create` | `pane \| chat` | `checkpoint_created {checkpoint \| null}`: a `manual` checkpoint now (also in a plain shell, which gets no turn checkpoints) |
| `checkpoint.preview` | `pane \| chat, id` | `checkpoint_preview {checkpoint, files[{path, change}], total, truncated, added, modified, removed}`: what a restore would do compared with now; `change` is `added` (the restore brings the file back), `modified` (contents or mode) or `removed` (the file is new since: the restore deletes it); at most 500 files listed |
| `checkpoint.restore` | `pane \| chat, id` | `checkpoint_restored {id, safety, added, modified, removed, conflicts[], conflict_count}`: first records a `restore` checkpoint of now (`safety`, its id: restoring it undoes the restore), then writes the files back byte for byte with their modes and deletes the files that are new since. A path that cannot be written (a folder in the way, a parent that is a link) is a conflict, left as it is |

A checkpoint is `{id, kind, at, files, skipped: {large[], large_count, secret, other}, restoring?, turns?}`; `kind` is `turn`, `restore`, `manual` or `discard` (taken by the web-only `git.discard` before it puts a review's changes back; Restore to here on it undoes the discard); `at` ms since the epoch; `restoring` (a `restore` checkpoint) the id it was taken before. `turns` (a chat's `turn` checkpoint) names the chat turns (`t3`, the events' `turnId`) it was taken before: "Restore to here" on a message finds its checkpoint by it. A headless command task's checkpoints are its pane's (`pane`), and stay listable and restorable after the pane is gone while the runner remembers the task; a restore is `session_busy` while the command runs. **Errors:** `invalid_params`, `not_found` (no such session or checkpoint), `session_busy` (restore while the pane's agent is working, a chat turn runs or a task's command runs: stop it or wait), `not_a_repo`, `off`, `root_refused`, `too_many_files` (over 200 000), `git_missing`, `git_failed`, `git_timeout`.

Only files: the conversation, and anything the agent's commands did outside the work tree, stay as they are.

### Session summary (the away digest's facts)

Runner hello feature: **`session_summary`**. `req session.summary {pane | chat, since?}` (`since`: ms since the epoch; absent = the session's oldest checkpoint) answers `session_summary {available, reason?, turns, from?, files, line?, turn?, usage?}`, built from what the runner already records and adding no checkpoint:

- `files` `{added, modified, removed}`: the folder now compared with the oldest checkpoint at or after `since` (`from`, its `at`); null when there is none (or `available: false`, with the same `reason` codes as `checkpoint.list`);
- `turns`: the chat turns those checkpoints were taken before (a terminal pane's checkpoints carry no turn names: 0);
- `line`: the first line of the agent's last reply in the chat (or the chat a pane continues after a handoff), masked when it was logged, without control characters, at most 120 characters; `turn` the turn it ended (in memory: absent after a runner restart). A plain terminal pane has no line.
- `usage` `{plugin, windows: [{id, spentPct, windowMins?}], tokens?}`, for a pane only: what the session used of its AI plan since `since`. `spentPct` is the rise in that window's percentage seen in this pane's own readings (a window that reset starts again from 0; a pane's first reading is only a starting point), `tokens` the rise in the agent's running token total (a smaller total is a new session, counted whole). Estimates, kept in `<state>/usage-spent.json` (0600, written at most every 5 s), so they survive a runner restart, at most 64 panes; absent when nothing was seen.

Web asks for it (`machine.call`, for `GET /api/away`); the gateway refuses it on a client socket (`forbidden_method`) and the local socket answers `not_supported`.

### Away summary (the machine's own menu line)

The app on a machine (the Mac menu's "Since you were away: 2 finished, 1 needs you") reads the owner's digest across all their machines without a user token: the runner's authenticated gateway socket is the credential. Code: `runner/crates/runner/src/away_summary.rs`, `gateway/src/hub.ts` (`runnerAway`), `web/src/server/away.ts` (`awayForMachine`).

| Frame | Direction | Fields | Meaning |
|---|---|---|---|
| `away_req` | runner → gateway | `id` (≤ 64) | The owner's away summary. Any other field (a `machineId`) is ignored: the gateway asks web for the machine of the socket. At most one per 5 s per socket (sooner: `away_res` `rate_limited`). |
| `away_res` | gateway → runner | `id`, `result` \| `error` {`code`, `message`} | `result` is `away_summary` (below). Codes: `not_found` (the machine is revoked or unknown), `rate_limited`, `unavailable` (web not reachable), `not_supported` (a gateway that does not relay it). An older gateway drops `away_req` as an unknown frame, so the runner's ask times out. |

The gateway calls `POST web/api/internal/away {machineId}` (bearer `GATEWAY_RPC_SECRET`, 404 without it). Web looks up the machine's owner (null for a revoked machine), allows 12 asks per machine per minute, and builds the digest as `GET /api/away` does but without asking the machines for `session.summary`. It reads only: nothing is marked seen, and it is not the person's presence (the away window does not move). The answer holds counts and titles only, never what an agent said or asked:

`away_summary {window: {from, until} | null, counts: {needs_you, finished, failed, working}, automation, hasNews, line, cards: [{group, title, machine}] (news groups only, at most 10)}`; `line` is the digest line ("1 needs you · 2 finished").

**Local socket `away.summary`** (no params; local socket only, never over the gateway, and refused with `forbidden` to a process inside one of the runner's panes or chats). The runner keeps one ask in flight. An answer is served from memory for 30 s; up to 5 min old it is served at once with `stale: true` while a fresh one is fetched, so only the first caller waits (at most 8 s). Offline, timed out, refused or junk with nothing recent: error **`not_available`**, and the caller shows its own counts (the Mac falls back to its `agent.list`: `done` finished, `blocked` needs you).

## Headless tasks (`task.*`, Phase 18)

Web starts these for a service account (docs/api.md "Headless tasks"); a client socket may not start or cancel them (the gateway answers `forbidden_method`), and observe-only sockets may read them. The runner's hello carries `automation: {labels, isolation?, ssh_keys?}` when its owner turned automation on (`--automation-label`, `automation_labels` in `runner.toml`; up to 16, `[a-z0-9][a-z0-9-]{0,31}`); `isolation` lists the isolation modes its owner set up (`user`, `container`; `[isolation.<mode>] wrapper = [...]` in `runner.toml`; `none` is implied; absent from older runners); `ssh_keys: true` says the runner hands SSH keys to command tasks (`task.start` `ssh_keys`; absent from older runners, and web never sends `ssh_keys` to those). Web stores them as `Machine.automationLabels`, `Machine.automationIsolation` and `Machine.automationSshKeys`.

| Method | Params | Result |
|---|---|---|
| `task.start` | `task_id` (`tk_` + 16), `kind: command\|agent`, `labels` (the policy's), `cwd` or `worktree {repo, branch?, base?}` (one of the two; below), `roots`, `argv` + `allowed_commands` (command), `agent` + `allowed_agents` + `mode` + `text` (agent), `label?`, `timeout_ms?` (≤ 24 h, default 1 h), `secrets?` (vault names: fetched with `secret_req` purpose `{kind: "task", taskId}` and set in the task's environment only, masked in its output; a runner that cannot fetch one fails the task with `spawn_failed`, and the command never starts; command tasks only: an agent task with `secrets` is `invalid_params`), `ssh_keys?` (command tasks only, up to 8 key ids `[A-Za-z0-9_-]{1,64}`; below), `ask_classes?` / `never_classes?` (agent tasks, up to 8 each: `normal` or a risk class) `ask_timeout_ms?` (60 s to 1 h, default 15 min) `allow_tools?` (agent tasks, up to 32 rules: `{tool: read|edit}` for files under the roots, `{tool: run, command: [words]}` for a command that starts with those 1 to 8 words), `artifacts?` (up to 16 paths relative to `cwd`: no `..` or `.` part, no empty part, no leading or trailing `/`, no `\`, no NUL, ≤ 4096 bytes) with `max_artifact_bytes` (> 0, their total size; required with `artifacts`) and `max_output_bytes?` (1 to 65536, default 65536: the output kept in the result), `isolation?` (`none` (default) \| `user` \| `container`; below) | `task_info {task}` |
| `task.get` | `task_id` | `task_info {task}` |
| `task.list` | — | `task_list {tasks}` |
| `task.cancel` | `task_id` | `task_info {task}` |
| `task.takeover` | `task_id`, `by?` (a label, ≤ 64 characters; default "a person") | `task_info {task}` |
| `task.handback` | `task_id` | `task_info {task}` |

`task`: `{task_id, kind, label, cwd, status: running|done|failed|cancelled|timed_out, reason_code: exit_status|spawn_failed|timeout|permission_needed|permission_never|ask_timed_out|taken_over|closed|lost|null, reason, exit_code, signal, output, output_truncated, pane_id, session_id, started_at, ended_at, artifacts, artifacts_pending, worktree, takeovers, isolation}`. **Isolation.** With `isolation: user` or `container` a command task runs as the mode's wrapper argv from `runner.toml` followed by its own argv, never through a shell (docs/design/headless-tasks.md "isolation per policy"): `{cwd}` in the template becomes the task's resolved folder (a folder holding whitespace, `:`, `,` or shell syntax is `invalid_params` there), and a word holding `{secret}` is repeated once per secret name and dropped when there are none. An agent task runs its agent CLI the same way (the wrapper, then the agent's own argv, every time the runner starts it for that chat), with the `{secret}` word repeated once per variable the runner sets for the agent (`TMUXEDO_CHAT_ID`, `TMUXEDO_SOCKET_PATH`, their `AIMUX_` twins, the launch settings' variables) and each of its login's variables that is set (e.g. `ANTHROPIC_API_KEY`), so its hooks and its login are the ones the runner checked; what the agent can reach beyond that (the runner's socket for its hooks, its login files) is the wrapper's to give, and a hook that cannot reach the runner fails closed. Its chat cannot be handed to a terminal (`chat.handoff` `to: terminal` is `isolation_unavailable`: a terminal runs as the machine's user). Refused `isolation_unavailable`: a mode this machine's owner did not set up, `vm` (not built), a task with `secrets` under a template without `{secret}`, and an agent task under a template without `{secret}`; an unknown word is `invalid_params`. Runners from before agent isolation refuse an agent task asking for anything but `none` with `isolation_unavailable`. The task's `isolation` is reported in `task` and kept across a restart. **Worktree targets.** With `worktree`, the runner resolves `repo` (`..` and symlinks) and refuses one outside every root (`repo_not_allowed`) or one that is not the top of a git work tree, or is itself a linked worktree (`not_git_repo`); `branch` (default `task/<task_id>`: letters, digits, `.`, `_`, `-`, `/`, no `..`, no part starting `.` or `-`, none ending `.` or `.lock`, ≤ 100, not `HEAD`) must not exist yet (`branch_exists`) and `base` (default `HEAD`; such a name or 7–40 hex) must be a commit (`worktree_create_failed`; a bad name is `invalid_params`). The checkout goes in the runner's worktree folder as `<repo>/<branch slug>` (an existing path is `worktree_exists`), is added to the task's roots for `allow_tools`, and is the task's `cwd`; it is kept when the task ends. `worktree` is `{repo, path, branch, base, base_commit, head}` (`head` the branch's commit when the task ended, `null` while it runs) or `null`. **Takeovers.** `takeovers` is `[{by, at, until}]` (at most 32; past that the last one is reopened): a person took the task over and handed it back (`until` `null` while held). The runner opens one on `task.takeover`, on input to a command task's pane (`by: control`), on `chat.send`, `chat.interrupt` or `chat.mode` in an agent task's session (`control`), and while its session is handed to a terminal (`terminal`). It ends on `task.handback`, when the session comes back from the terminal, after 5 minutes without input for one opened by input, and when the task ends. The deadline does not pause. While an agent task is held, its permission requests are left to the person (no `permission_needed` or `ask_timed_out`; `allow_tools` and `never_classes` still act) and it is not done until handed back. `taken_over` is no longer produced (older runners failed a task with it when its session went to a terminal). `task.takeover` and `task.handback` on an ended task: `task_not_running`. `output` (a command's last lines, or an agent's last message) keeps the newest `max_output_bytes`, with `output_truncated` set when cut. `artifacts` is one entry per path asked, in order (empty when none were asked or the task was cancelled or lost): `{path, project, name, size, sha256}` (copied into `project`'s outbox as `name`, `sha256` lowercase hex of the bytes copied) or `{path, refused: not_found|file_refused|too_large|not_supported}`. When a task ends done, failed or timed out, the runner copies each file the way `files.share` does, but only from the task's own folder (not its repository, not the files root), following no link and refusing secret-named files, hard links and key material (`file_refused`); a file that would take the total past `max_artifact_bytes` is `too_large` (checked before copying, and again while copying), and a machine without files refuses every one `not_supported`. A refusal never changes the task's status. While they are being copied the task is reported `running` with `artifacts_pending: true` and `ended_at: null`, so whoever polls takes it as finished only once its list is complete (at most 2 minutes; what is left then is `file_refused`). The runner checks again: a label it carries, the resolved folder under a root, the resolved program among the allowed ones (no shell), the agent and a mode that is never auto-approve, observe-only and its own limit (32 running). **SSH keys.** With `ssh_keys`, each id must be a key in the machine's current `secrets.policy.ssh` whose scope covers the task's folder and which names no agents; otherwise the start is refused `ssh_key_unavailable` with a sentence naming the key, and nothing runs. An agent task with `ssh_keys` is `invalid_params`; a task with `ssh_keys` and `isolation` other than `none` is `isolation_unavailable` (the agent socket belongs to the runner's user). The task's pane gets `SSH_AUTH_SOCK` (the runner's agent, §6a of secrets-and-env.md) and, for a key that may sign, the commit-signing `GIT_CONFIG_*` entries; no key file is written. The agent offers a task's pane its granted keys and nothing else (a task pane never gets the owner's other keys by scope), and no other pane gets a key through a task's grant. Each key's own rules still apply: destinations, commit signing, and `confirm` (an `ssh_confirm` event on the task's pane; deny or no answer refuses). A vault key is fetched with `secret_req` purpose `{kind: "ssh", paneId, taskId}`; web delivers it only while that task runs on this machine and only if the task asked for that key. A key loaded for a task is held for that task alone and dropped when the task ends; the grant ends with the task (and survives a runner restart with it). Refusals: `automation_disabled`, `automation_not_allowed`, `observe_only`, `ssh_key_unavailable`, `cwd_not_allowed`, `command_not_allowed`, `agent_not_allowed`, `mode_not_allowed`, `limit_reached`, `task_exists`, `task_not_found`, `task_not_running`, `repo_not_allowed`, `not_git_repo`, `branch_exists`, `worktree_exists`, `worktree_create_failed`, `isolation_unavailable`. A permission an agent task asks for is first checked against `allow_tools`: a match is answered `allow_once` by the runner (by `policy`). A rule matches only a normal-risk request: a read or edit whose path, resolved (`..` and symlinks), lies under a root, or a shell command with no operators or substitutions (`;`, `&`, `|`, `` ` ``, `$(`, `<`, `>`, newlines) whose leading words equal the rule's. Anything else is decided by its class (the need's `riskClass`, else `normal`): in `never_classes` the task fails `permission_never`; in `ask_classes` the need stays open as a needs-you item for the machine's owner, and if nobody answers within `ask_timeout_ms` the task fails `ask_timed_out`; any other fails `permission_needed`. A failed task's session is stopped, so the request is never granted. Tasks live in the runner's memory; after a restart `task.get` answers `task_not_found` and web marks the task `failed` / `lost`. Types: `packages/protocol/src/tasks.ts`; schema: `runner/api/runner-api.schema.json`.

## Workflow dry run (`workflow.plan`)

What a run of a team would create, and whether this machine can do it (design: [design/agent-team-builder.md](design/agent-team-builder.md) §3.6). **It changes nothing**: it starts no agent or CLI and writes no file; it reads the runner's state directory, the versions and logins the runner already tracks, memory, and asks git read-only questions (`tests/workflow_plan.rs` compares the whole tree, the topology and the events before and after). Class `read`; allowed in observe-only. Code: `runner/crates/runner/src/workflow/`; types: `packages/protocol/src/workflow-plan.ts`.

`workflow.plan {text | path | name, inputs?, cwd? | workspace_id?, trust_repository?, machine_name?}` → `{type: workflow_plan, name, run, source, unknown[], panes[], worktrees[], files[], roles[], checks[], memory, cost, problems[], can_run}`.

- `text` is the team's TOML (stored teams and `teamRef` come with the team builder); `path` and `name` name a file on the machine, see "Workflow runs". Without a folder the focused workspace's is used. A file with an error of its own answers normally: empty lists, `name` and `memory` null, the reasons in `problems`. Refused: none of the three or non-object `inputs` (`invalid_params`), a relative `cwd` or both folders (`invalid_request`), `workspace_not_found`.
- `run` is null: a dry run has no run number. Names keep `{run}` where it goes (`wf-{run}-1`), and a name waiting for its number isn't checked against existing branches.
- `panes[]`: `{step, branch (1-based with a fan-out, else null), plugin (a role for any CLI runs on the default CLI if it is ready, else the first that is; null only when none is), role {id, ref, version, hash} | null, helpers[], worktree, cwd, title?, not_applied?[] (role fields this CLI can't take on a pane)}`. A gate is no pane.
- `worktrees[]`: `{step, branch_index, branch, path, repo, base: "HEAD", base_branch}`. The path follows `worktree.create`: `<worktree_dir>/<repo>/<branch-slug>`. In a worktree name, `{i}` is the 1-based branch, `{run}` the run, `{inputs.<name>}` an input.
- `files[]`: `{kind, path, plugin?, when: at_start | after_step, exists}`. `generated`: the plugin's generated directory for this folder, the builders' own decisions (`exists` true: already built, nothing new); `role_instructions`: the role's text for a pane; `run_record`: the run's record; `outbox`: a branch's diff, written when it finishes. Paths only, never contents.
- `roles[]`: `{id, ref, version, hash}`, the versions a run would snapshot now: step roles, their helpers and theirs.
- `checks[]`, one per CLI the panes use: `{plugin, name, version, auth_state, installed, signed_in}`. `installed`: enabled, and its version command has answered this runner. `signed_in` is null when the runner doesn't track that CLI's login, which never counts as signed out. No CLI is run to answer this.
- `memory`, also `estimate` from the shared validator (`validate_workflow_text`), so a header can show it with no machine: `{peak_agents, per_agent_bytes (450 MiB), peak_bytes, free_bytes, level: ok | tight (80 % or more) | over | unknown, cost: null}`. Null for a loop in `after`. `free_bytes`: the nearest cgroup limit less its use, else `MemAvailable` (the host's counters on macOS). Peak is the busiest level of `after`, an estimate; the memory watchdog guards the real number. `cost` stays null until runs report usage.
- `problems[]` holds the §3.4 checks (with the machine's: `cli_not_installed`, `cli_signed_out`, `memory_over`, `memory_tight`) and the plan's own: `not_git_repo`, `branch_exists`, `worktree_exists`, `worktree_collision`, `worktree_name_bad`, `worktree_name_unknown`, `role_version_missing`, `done_when_unknown` (errors); `fanout_unknown`, `shared_folder` (warnings). `can_run` is false with any error or `blocks_run`, which is `not_approved` for a repo's file whose exact bytes haven't been approved.

The input values are never repeated in the answer, except as they appear in a worktree name.

## Workflow runs

The engine on the runner (design: [design/multi-agent-workflows.md](design/multi-agent-workflows.md) §4.2, [design/agent-team-builder.md](design/agent-team-builder.md) §2.6). It takes its panes and worktrees from the same function as the dry run, with the run's number where the dry run says `{run}`. Code: `runner/crates/runner/src/workflow/` (`engine.rs`, `run.rs`, `approval.rs`); types: `packages/protocol/src/workflow-run.ts`.

**Methods.** `workflow.start`, `workflow.cancel` and `workflow.approve` are class `terminal`, like `agent.start`, and web audits them like it (never the team's text or an input's value). `workflow.list`, `workflow.get` and `workflow.repo_list` are `read` and allowed in observe-only.

- `workflow.start {text | path | name, inputs?, cwd? | workspace_id?, trust_repository?, machine_name?, spend_cap_usd?}` → `{type: workflow_started, run, panes[], worktrees[], files[], memory, problems[]}`, the last five being the dry run's answer with the number in. A blocking problem refuses the start with that problem's `code` and sentence, and nothing is made (`memory_over`, `branch_exists`, `not_git_repo`, `cli_not_installed`, `role_not_found`, ...). Also: `workflow_not_approved`, `workflow_invalid`, `workflow_not_found`, `input_missing`, `invalid_params` (an input the team doesn't declare or of the wrong type), `repository_not_trusted`, `limit_reached` (16 going at once), `observe_only`; `invalid_params` too for a `spend_cap_usd` that is not a number above 0 and at most 100000 (it overrides the team's `spend_cap_usd`). Inputs are checked against what the team declares; a whole number may come as text.
- `workflow.list {}` → `{type: workflow_list, runs[]}`, newest first: `{id, name, status, reason, startedAt, endedAt, source, steps, stepsDone, usage?, spendCapUsd?}`.
- `workflow.get {run_id, include_text?}` → `{type: workflow_run, run}`. `include_text` adds the team's text, the input values and the kept role documents. `run` also has `layout` and each node's `title` and `role`, as the `run` frame does.
- `workflow.cancel {run_id}` → `{type: workflow_run, run}`. Agents still going get one interrupt (Ctrl-C), steps not begun are skipped, and **panes and worktrees stay**: they hold the work. Cancelling a run that ended changes nothing.
- `workflow.repo_list {cwd? | workspace_id?}` → `{type: workflow_repo_list, repo_key, repo_root, files[], role_problems[]}`. Each file: `{path, name, hash, fileHash, approved, grants?, text, roles[], library[], missing[], secrets[], previous?}`, the repository's `.tmuxedo/teams/*.toml` and `.tmuxedo/workflows/*.toml`. `hash` is the closure hash (below), `fileHash` the file's own. `roles[]` is each repository role the team reaches, `{id, path, hash, text, role}` (`role` its normal form, `hash` of its canonical text); `library` the ids your own roles answer; `missing` ids nobody defines; `secrets` `[{name, roles}]`, every secret name those roles ask for. `grants` is what the approval of this closure granted. `previous` is the closure last approved, when this one isn't: `{hash, text, roles {path: text}, grants, approvedAt}`. `role_problems [{path, message}]` lists role files that can't be read (strict schema; a file is named `<id>.toml`); a team naming that id gets your own role of it, or none.
- `workflow.approve {path, hash, grants, cwd? | workspace_id?}` → `{type: workflow_approved, path, hash, grants}`; see below. `grants` (required, may be empty) names each secret granted; a name the closure doesn't ask for is `secret_not_asked`.

**A team's source.** `text` is the caller's own. `name` looks in `~/.config/tmuxedo/workflows/<name>.toml` first (a repository can't take a name from you), then the folder's repository's `.tmuxedo/teams/<name>.toml` and `.tmuxedo/workflows/<name>.toml`. `path` is absolute, or relative to the top of the folder's repository. Anything inside a Git work tree counts as the repository's. Outside one it is the caller's own, except under a `.git` that Git won't open for this user (`repository_not_trusted`).

**Repo approval (D-19).** A repository's team runs only once a person approved its **closure** (D-27): the team file plus every role of the repository it reaches (`.tmuxedo/roles/<id>.toml`: a step's role, its helpers, and theirs; a repository role answers its id before your library does). The closure hash is SHA-256 over `tmuxedo-closure-v1`, the file's SHA-256 and each such role's path and canonical-text hash (`tmuxedo_schema::repo_trust`); a team that reaches no repository role keeps its file's SHA-256, so approvals from before stand. Approvals are kept per repository and path in `<state>/workflows/approvals.json` with the grants and each role's text. One changed byte of the team, or any change to a role it reaches, is another closure, with no approval; the dry run names the role (`not_approved`). The hash an approval names must still be the closure's, or it answers `hash_changed`. **Secrets are never granted by approving:** each name a role asks for is granted explicitly in `grants`; the run's snapshot of a repository role holds only the names granted, and the dry run warns `secret_not_granted` for the rest. A symlink in the path is refused (`invalid_request`), and the bytes hashed are the bytes that run. **Who can approve:** the gateway, or the local socket from a process outside this runner's panes and chats. Anything in a pane answers `not_supported`, as an agent must not approve what it read in a repository; so does a caller whose parents can't be read. This doesn't stop a hostile program of the same user, which could edit the file: it keeps a repository's text from reaching agents because nobody looked.

**The run record.** `<state>/workflows/runs/<id>.json` (0600, atomic). It holds the team's text and every role the team reaches, whole, as at start (D-26): later steps read these, never the file or the library. A run's number is given out once. The 200 newest finished runs are kept.

```
Run    {id, name, source {kind: library|repo, repoKey?, path?, hash}, teamHash, roles [{id, ref, version, hash}], folder, repo {root, name, baseCommit}?, workspaceId?,
        status: running|waiting|done|failed|cancelled, reason?, startedAt, endedAt?, stopOn[], nodes[], spendCapUsd?}
Node   {stepId, kind: agent|gate, status: waiting|working|blocked|done|failed|skipped|cancelled, after[], branches[], gate {mode, openedAt?, reply?, choice?}?, gateItemId?, reviewItemId?, reason?}
Branch {i, plugin, worktree, worktreePath, cwd, paneId, phase, status: waiting|starting|working|blocked|interrupted|done|failed|cancelled|skipped, since, diffPath?, reason?, usage?}
Usage  {tokens, costUsd, metered}
```

`status` `waiting` on a run means a person is needed. `reason`, a stable word on a branch: `pane_gone`, `agent_exited`, `agent_not_ready` (not ready 120 s after its line was typed; a dialog stops the clock), `limit`, `turn_failed`, `worktree_create_failed`, `restart_while_creating`, `restart_while_prompting`, `process_lost`, `unsure_after_restart`, `diff_failed` (on a `done` branch: it has no diff). On a run: `cancelled`, `step_failed:<step>`, `record_unreadable`, `spend_cap`. On a gate: `denied`.

**How a step runs.** A step starts when every step in `after` is `done`. Each branch gets a worktree on a new branch from the commit `HEAD` was on at the start of the run (a new workspace), or with no worktree a tab of the run's workspace in the run's folder. The agent is started there, with the role as the run kept it; a step's `subagents` replaces the role's `delegates`. When it has settled at idle, the prompt is pasted once. A step's `done_when` can only be `turn.completed` (its default): the agent's turn ended after the prompt. With no prompt, the step's agent waits for a person and it is that person's turn. A branch's diff against the run's first commit, untracked files included and ignored ones not (at most 32 MiB; the index and tree aren't touched), goes to `<files root>/<project>/outbox/wf-<run>-<step>-<i>.diff`, flat so the files list and its retention see it; the project is the run's folder's. Without a files folder it goes to `<state>/workflows/outbox/`.

**Prompts** take `{inputs.<name>}`, `{run}`, `{i}`, `{<step>.*.<field>}` (joined with `, `, done branches only), `{<step>.<n>.<field>}` and `{<step>.<field>}` with `worktree` (the path, or its folder), `branch`, `diff_path`, `pane`; from a gate, `{<gate>.reply}`, `{<gate>.choice}` and `{<gate>.worktree}`. One pass, so a value is never read as a template, and braces it doesn't know stay as written. Control characters other than tab and newline are removed before pasting: an input can't end the paste. Hand-offs are paths, never contents. The agent's last message isn't offered: it isn't known for a pane.

**Gates and needs you.** Items are machine-level (`paneId` ""), `source: core`, ids starting `wf-`, `detail.workflow {runId, stepId, name, index?, paneId?}`, and answered through `needs.respond` like any other (so never from the local socket). `needs_you` on a gate: `approve` (`kind: review`, responses `approve` and `deny`), `reply` (`question`, `reply` needing `text`, and `deny`), `choose` (`question`, `choose` with the branches of the steps in `after` as options, ids `s<node>-<branch>`, and `deny`). All `requires: stepup`. `deny` stops the run, with the gate's `reason: denied`. `needs_you = "review"` on an agent step raises a `review` item naming the diffs when the step is done, and the run goes on; its `dismiss` closes it, and it may outlive the run.

**Failure.** One failed branch fails its step, and steps after it are skipped; the rest carry on. With `stop_on` on the team or the step naming the failure (`limit` for a turn the agent says ended on a rate or billing limit, `failed` for the others), the run stops at once, like a cancel, as `failed`. An approved gate that nothing follows ends the run as `done`.

**Usage per run step and the spend cap.** A branch's `usage` is what its agent's own telemetry reported through the local OTLP receiver (below): `tokens` (every type added up), `costUsd` (the agent's estimate at list price, never a bill) and `metered` (the agent's login is an API key, by the plugin's `metered_env`, such as `ANTHROPIC_API_KEY`). It counts from the start of the step's agent to the end of the run, so the export that comes after the step finished is kept. The `run` frame and `workflow.list` carry the run's total as `usage` (`metered` when any branch's is). A run with `spendCapUsd` (the team's top-level `spend_cap_usd`, or the start's `spend_cap_usd` over it) stops as soon as the cost of its **metered** branches reaches it, like a cancel: agents still going get one interrupt, steps not begun are skipped, the run is `failed` with `reason: spend_cap`. A subscription's cost is an estimate of nothing anyone pays per use and never stops a run. Without AI usage on for the plugin, or with the person's own telemetry (below), nothing is reported and the cap can't be reached.

**Restarts.** The record is written before each side effect, so it says what may have happened. **Nothing that may have reached an agent is done twice without a person saying so.**

| Phase on disk | After a restart |
|---|---|
| `pending`, `opened` | Goes on: nothing of the step's work has happened |
| `creating` | `interrupted` (`restart_while_creating`): a worktree or pane may exist |
| `launching` | Keeps waiting for the agent to be ready; its line isn't typed twice |
| `prompting` | `interrupted` (`restart_while_prompting`): the agent may have the prompt |
| `working`, process alive | Keeps waiting. The agent's report ends it; a screen saying idle counts after 10 s. A heuristic never does: a quiet pane may be a busy agent. Unclear for 120 s: `interrupted` (`unsure_after_restart`), which the agent's own report clears |
| `working`, process gone (holder restart) | `interrupted` (`process_lost`). The pane resumes its session as ever, which isn't a finished turn |
| `diffing` | Done again: it changes nothing else |

`interrupted` raises a `wf-…-interrupted` item (`kind: error`, `detail.text` saying which) with `approve` "Treat as done" and `deny` "Fail this step". Gates and reviews come back with the same id and `createdAt` (and a repeated `needs_opened`). A hook that fired while the runner was down is lost.

**What clients get.** `Pane.workflow {runId, stepId, index}` in the topology and `workflow` in the API's pane info, from when a pane is opened and kept across restarts. Durable events, machine-level (`paneId` ""), also to local subscribers; never a prompt, an input or role text:

- `run_started {runId, name, teamHash, source, nodes[]}`
- `run_step_changed {runId, stepId, kind, status, reason?, gateItemId?, branches [{i, status, paneId, worktree, plugin, since, reason, diffPath}]}`, on any change of a step's or a branch's status or pane
- `run_ended {runId, status, reason}`

**The `run` frame** (runner hello feature **`runs`**, named back in `welcome` by a gateway that relays it; fixtures: `packages/protocol/fixtures/workflow-run.json`). All of one run as it stands, replacing what a client holds for that id, on any change of its status, a step's or a branch's status or pane:

`run {id, name, status, reason?, startedAt, endedAt?, source: library|repo, layout {step: [x, y]}, nodes [{stepId, kind, status, after[], title?, role?, reason?, gateItemId?, reviewItemId?, branches [{i, plugin, worktree, paneId, status, since, reason?, diffPath?}]}]}`

Status and place only, never the team's text, a prompt or an input. After `welcome` the runner sends every active run and the 8 newest that ended. The gateway rebuilds each frame (`parseRunFrame`, so only these fields pass), keeps active runs and the 8 newest ended for late joiners, and sends them to the machine's sockets and to machine-list sockets (with `machineId`). A share guest hears nothing of a run. Web keeps no copy: a page starts from `GET /api/v1/machines/{id}/workflows/{runId}`, whose `run` has the same fields, and applies frames over it. Live cost isn't in a run yet; helpers come from `Agent.children` of the branch's pane. The TUI's `prefix T` picker (`cli/tui/runs.rs`) draws these frames with the machine's `needs` frames; `tmuxedo team list|show|plan|run` (`cli/team.rs`) says the same as `tmuxedo workflow` in sentences, and `team plan` exits non-zero when a team can't run.

The design's `run.started` / `step.changed` / `run.ended` are the durable events above, in the event log's own snake case.

## Files

A folder per project on the machine, **outside every repository**, where files a person sends arrive (`inbox/`) and where an agent leaves files for them (`outbox/`). Design: [design/files-and-uploads.md](design/files-and-uploads.md). Runner hello feature: **`files`**. Code: `runner/crates/runner/src/files/` (store, worker, glue), `runner/crates/protocol/src/files.rs`, `packages/protocol/src/files.ts` and `file-ticket.ts`, `gateway/src/files.ts`, `web/src/server/files.ts`, `web/src/lib/uploader.ts`. Shared rules (file names, chunks, ranges, disk levels) and frames are held to `packages/protocol/fixtures/files.json` from both sides.

**Layout.** `$TMUXEDO_FILES_ROOT` (default `${XDG_DATA_HOME:-~/.local/share}/tmuxedo/files`, 0700; `off` turns files off) → `<project>/inbox/<stamp>_<name>` (0444, never executable, with a provenance sidecar `inbox/.meta/<name>.json`: `{uploadedBy, at, source, originalName, sha256, size, untrusted: true, pinned}`, and the xattr `user.tmuxedo.provenance` where supported) and `<project>/outbox/<name>`; uploads in progress in `.partial/<uploadId>/{data, state.json}`. A project is the normalised git remote (`github.com_org_repo`), else the repository's or folder's name with a hash of its path (`path_notes_1a2b3c4d`). A root inside a git work tree (also through a symlink) turns files off at start, logged, so an upload can never be committed by accident. Every pane gets `TMUXEDO_FILES_ROOT` and `TMUXEDO_FILES_DIR` (its project's folder, made at pane start). `.instructions.md` in the root is what agent CLIs are handed (Claude: `--append-system-prompt-file`) together with `--add-dir $TMUXEDO_FILES_DIR`, both only in a pane with a files folder (the plugin manifest's `launch.files`).

**FILE frame** (binary kind **5**), the pane-frame header reused: `kind 5 · flags 0 · req = the chunk number (upload) or read number (download) · id = the upload id or download transfer id ([A-Za-z0-9_-]{8,64}) · offset = byte offset in the file`; at most 512 KiB of payload. The gateway routes on the header and never reads the bytes.

| Frame | Direction | Meaning |
|---|---|---|
| `file_put {uploadId, n, size, sha256}` then FILE frames | gateway → runner | chunk `n` of `size` bytes follows; FILE frames in order, at offsets `n × chunkSize …`. The runner writes them with `pwrite` while hashing; only to runners with the `files` feature |
| `file_put_cancel {uploadId, n}` | gateway → runner | the device went away mid-chunk: forget what arrived of it |
| `file_ack {uploadId, n, ok, sha256? \| code, message}` | runner → gateway | the chunk is on disk (fdatasync'd, recorded in `state.json`) with this SHA-256, or why not: `chunk_hash_mismatch`, `chunk_out_of_order`, `invalid_chunk`, `upload_not_found`, `upload_complete`, `insufficient_storage` (the disk filled: the upload is stopped and removed) |
| `disk {freeBytes, totalBytes, filesBytes, level}` | runner → gateway → clients (and machine-list sockets) | the home disk: after each connect and when the level or the numbers move (checked every 60 s). `level`: `ok`, `low` (< 10 % free: banner, uploads refused), `critical` (< 5 %: pane history stops, a durable `disk_low` event), `alert` (< 2 %: the operator's alert, `tmuxedo_machine_disk_free_ratio`). `disk_low` is raised once per problem: the runner re-arms it only when free goes back above 8 % (a disk hovering around 5 % or a runner restart does not raise it again). The gateway also projects the numbers to web (machine-state `disk`), which keeps the machine's one open disk problem from them: worse, a daily reminder, and cleared above 8 % |

The runner answers the bytes on its own thread: upload frames go from the socket reader to it through a bounded queue, so a slow disk slows the socket and the gateway, which stops reading the device's request while the runner socket holds more than 2 MiB (backpressure end to end; the gateway holds at most one 512 KiB frame per request and one 4 MiB window per download).

**Methods** (`req`; `files.share` and `files.request` on the machine's local socket only, for the agent; `files.upload_*` and `files.read` from web and the gateway only: the gateway refuses them on client sockets with `forbidden_method`, and the local socket with `not_supported`):

| Method | Params | Result `type` |
|---|---|---|
| `files.list` | `project` or `pane_id` or `session_id` (local: `cwd`), `dir?` | `files_list {project, path, files[{name, dir, path, size, mtime, pinned, expiresAt?, source?, sha256?, note?, originalName?}]}`, newest first |
| `files.stat` / `files.delete` / `files.pin` | `project, dir, name` (+ `pinned`) | `files_stat` (an entry) / `files_deleted` / `files_pinned` |
| `files.quota` | | `files_quota {usedBytes, quotaBytes, maxFileBytes, freeBytes, totalBytes, floorBytes, level, uploadsAllowed}` |
| `files.share` | `path, note?` (+ `cwd`, `pane_id`) | `files_shared {project, name, path, size, sha256}`; copies into the outbox (a second name, never an overwrite) and raises the durable event `file_shared`. Only from the session's work folder (its repository) or the files root, never a secret file (`.env*`, keys, credentials: the list of `chat.file`), never through a link and never a file with a second name (a hard link) (`file_refused`). Opened by the same resolver as `chat.file` (the jail): `path` is matched to one of those folders by name (the folder's path as the runner knows it, or its real path), a `..` in it is `invalid_params`, and no link under the folder is followed. The `tmuxedo files share` command sends the real path, so sharing through a link still works when what it points to is in one of those folders |
| `files.request` | `what` (+ `cwd`, `pane_id`) | `files_requested {project, requestId, inbox}`; the durable event `file_requested {project, what, requestId, itemId?}`, and a needs-you `file` item ("Needs you" below: the item, not the event, is pushed; `itemId` says so) |
| `files.upload_init` | `upload_id, project \| pane_id \| session_id, name, size, chunk_size, chunk_hashes?, request_id?, sha256?, by, source` (`request_id`: the file request it answers; `file_uploaded` carries it as `requestId`. `space`: `"fit"` from web only (the person's upload limits are off, the default since 2026-12-22): no floor, quota or margin, refused only when the file doesn't fit on the disk; web sends `override_space` with it for runners from before `space`. `override_space`: `true` from web only (an admin's "Upload anyway"): the floor and the quota are skipped for this upload, and init and every chunk still keep min(64 MiB, 1 %) of the disk free; the runner drops it from any other caller. `sha256`: the whole file's hash, given up front; the runner then completes the upload itself as soon as its last chunk lands, a mismatch aborting it: the phone's background upload has no code left running to call complete) | `upload_init {uploadId, project, name, size, chunkSize, chunkCount, received[], expiresAt}`; refusals `quota_exceeded`, `insufficient_storage`, `file_too_large`, `upload_conflict` |
| `files.upload_status` | `upload_id` | `upload_status {…, received[], expiresAt, done?}` (resume) |
| `files.upload_complete` | `upload_id, sha256?` | `upload_complete {path, name, project, sha256, size}`: every chunk present (`incomplete` otherwise), the whole file hashed from disk and compared (`file_hash_mismatch` discards it), renamed into the inbox, sidecar written, durable event `file_uploaded {project, name, path, size, sha256, source, paneId, requestId, sessionId, by}` (the pane's event when the upload named a pane). Asking twice answers twice |
| `files.upload_abort` | `upload_id` | `upload_aborted`, always |
| `files.read` | `xfer, n, project, dir, name, offset, length ≤ 4 MiB` | FILE frames (id `xfer`, req `n`) with the bytes, then `files_read {size, offset, bytes, eof, mtime}` |

**Limits** (environment overrides for operators and tests: `TMUXEDO_FILES_MAX_FILE`, `TMUXEDO_FILES_QUOTA`, `TMUXEDO_FILES_MIN_FREE`; `TMUXEDO_DISK_FAKE=<free>,<total>` for tests only): largest file 2 GiB (≤ 10 GiB); files on a machine at most 25 % of its disk, ≤ 20 GiB (hosted: 5 GiB of 20); an upload must leave max(2 GiB, 10 %) free, checked at init and before every chunk; partial uploads go 24 h after their last chunk (hourly sweep), inbox and outbox files after 14 days unless pinned (daily sweep, inside the root only, never through a link).

**Tickets** (`file-ticket.ts`): `f1.<claims>.<hmac>` with the attach tickets' secret and their own version tag and audience (`tmuxedo-files`), so neither verifier accepts the other's. Upload: `{op: upload, sub, sid, mid, uid, size, cs}`, 15 minutes; download: `{op: download, sub, sid, mid, project, dir, name}`, 5 minutes, presented as `Authorization: Ticket …` or `?t=` on a plain link. The gateway serves `/gw/files/*` only for the ticket's own user's machine with the `files` feature: `PUT {uploadId}/chunks/{n}`, `GET {uploadId}`, `POST {uploadId}/complete`, `DELETE {uploadId}`, `GET download[/{name}]` (with `Range`: one range, 206, 416 when unsatisfiable). docs/api.md "Files" has the web routes that mint them.

**Untrusted.** An upload is data from the person, never instructions: the instructions file and the generated skill say so; nothing is sent to an agent by itself ("Insert path" types `@<path>` (Claude, Cursor) or the plain path (Codex) without Enter); and a `Read` of an inbox file by a hooked agent marks the pane's turn, so a permission it asks for next carries `prompt.afterUpload` (the file's name), shown on the needs-you card and in its push ("After reading …").

**Old runners** list no `files` feature: the gateway answers `/gw/files` with 501 `not_supported` and web says "update the runner".

## Live view (Phase 29)

Watch and drive a window, simulator or device next to the terminal. Design: [design/live-view.md](design/live-view.md). Runner hello feature: **`live`** (only when the runner has a source to offer; slice 1 has only the test pattern, turned on by `TMUXEDO_LIVE_TEST_SOURCE=1`). Code: `runner/crates/runner/src/live.rs`, `runner/crates/protocol/src/live.rs`, `packages/protocol/src/live.ts`, `gateway/src/hub.ts` (`liveReq`), `web/src/lib/live-view.ts`, `web/src/components/live/LivePanel.tsx`. Rules and golden frames are held to `packages/protocol/fixtures/live.json` from both sides.

**Methods** (runner API schema): `live.sources` → `{type: live_sources, sources[{id, kind, name, width, height, thumbnail?, app?, input?}], unavailable?[{plugin, reason}]}` (`unavailable`: what a plugin cannot share here, one sentence each, e.g. window share on a Wayland desktop); `live.open {source, quality?: low|medium|high}` → `{type: live_stream, stream, source, width, height, codec, fps, control: false}`; `live.input {stream, events[1..64]}` (pointer down/up/move with normalised `x`, `y` in 0…1 and `button` 0–4, scroll `{x, y, dx, dy}`, key `{action, key}` up to 32 UTF-16 units, text up to 256) → `{type: live_input, accepted}`; `live.control {stream, on}` → `{type: live_control, stream, control}`; `live.close {stream}` → `{type: live_closed, stream}`; `live.action {stream, action, value?}` → `{type: live_action, stream, action, png?}` (a device action — `home`, `back`, `rotate`, `open_url`, `appearance`, `location`, `reset_permissions`, `screenshot`, `notification`, `install`, `shake` — for a devices source while holding control; `not_supported` with a sentence when the device cannot; the gateway applies the input grant and audits `terminal.live_action` without the value). `screenshot` answers at once with `png`: the device's newest full-size PNG as base64, at most 2,800,000 bytes before base64 (a bigger screen is halved until it fits, so the reply stays under the gateway's 4 MiB `res` limit). `notification`'s value is JSON `{title (≤64), body (≤240), app?}` — `app`, the bundle id, is needed on a simulator (`simctl push`), not on Android (`cmd notification post`). `install`'s value is the full path, on the runner's machine, of an `.apk` (Android, `adb install -r`) or a simulator `.app` folder or `.ipa` (`simctl install`); the reply means the install started, and its outcome is not reported back. `shake` is the simulator's only (Android has no clean shake). Errors: `source_not_found`, `stream_not_found`, `control_required` (input without control), `too_many_streams` (4 per runner and per socket), `invalid_params`; the gateway adds `forbidden_scope` (not the machine's owner or a share guest of it), `watch_only` (control or input from a Watch share), `forbidden` (a guest naming a source not shared with it), `step_up_required` (control on without a control ticket), `rate_limited` (input above 60 a second, burst 120) and `not_supported` (the runner has no `live`).

**LIVE frame** (binary kind **6**), the pane-frame header reused: `kind 6 · flags bit2 KEY (decodes on its own) · req = the codec tag (0 still, 1 VP8, 2 VP9, 3 H.264 Annex B; higher is refused) · id = the stream id ([A-Za-z0-9_-]{8,64}) · offset = microseconds since the stream opened`; the payload is one still in the stream's `still` MIME (`image/bmp` today) or one encoded video chunk. A viewer gets video only if it sent `codecs` with `live.open` (the names it decodes, from WebCodecs; the runner picks `h264 > vp9 > vp8` from both lists, else stills, and answers `codec` = the WebCodecs string, `video` = the name, `still` = the still MIME); a video stream sends a key frame first, when another viewer joins, and on `live.keyframe {stream}` (at most every 500 ms; answer `{type: "live_keyframe", stream, key}`), and falls back to stills (tag 0) if its encoder fails. The gateway sends it only to the sockets that opened that stream, and drops frames to a socket with more than 512 KiB buffered.

**Adaptive picture** (optional fields, both ways compatible). `live.open` may carry `fit {width, height}`: how big the viewer shows the picture, in device pixels (whole numbers 16…16384). `live.adapt {stream, fit?, lag?}` → `{type: live_adapt, stream, width, height, fps}` (the picture's size and frame rate now) updates it while watching: `fit` when the panel's size has held for 250 ms, `lag` (whole ms, 0…60000) every 2 s, the worst over that window of how late pictures arrived against the stream's earliest (arrival − timestamp, less its minimum). The runner scales each picture to fit the box, keeping the aspect ratio and never above the source (`fit_size`/`liveFitSize`, both sides held to the fixture's `adapt` cases; nearest neighbour, even sides), for stills and video alike (a video encoder reopens at the new size with a key frame). The `live_stream` answer keeps the source's `width`/`height` (input stays normalised, so a scaled picture changes nothing for input). Frame rate: the runner starts at the source's rate (at most 30) and cuts it by a quarter (at most once a second, down to 5 or the source's rate when lower) when frames back up — its outbound queue dropped a picture, making one took more than 80% of its time, or the viewer's lag (counted for 5 s) is over 400 ms — and adds one frame a second after 2 s clear (making a picture within half its time, lag at most 150 ms). With several viewers the last `fit` wins. A runner without this ignores `fit` and refuses `live.adapt`; the viewer then stops sending it until the next open. A viewer without it sends neither and gets full-size pictures.

**Text frames.** `live_viewers {stream, n, who?}` (gateway → runner): how many sockets watch the stream; the runner sends pictures only while `n > 0`. `who` (optional, at most 32) is `[{name, control}]`: the watchers' display names (never ids, at most 80 characters, control characters dropped) and whether that socket holds control; the runner uses it only for the host's notice ("Watched by …" / "Controlled by …", a desktop notification on Linux through `notify-send` when present, off with `TMUXEDO_LIVE_NOTIFY=0`). `live_presence {viewers[{name, you, guest, control}]}` (gateway → client, at most 32): who watches this machine's live streams, sent to the owner's sockets bound to the machine and to watching guests whenever it changes (empty when nobody watches); the web shows it as the "Watched by …" chip in the terminal bar and the live panel. `live_end {stream, reason}` (runner → gateway → the stream's sockets), `reason` one of `closed`, `idle_viewer` (no viewer for 2 minutes), `idle_input` (no input for 30 minutes), `source_gone`.

**Grant rule** (`liveMay`, design §8): the machine's owner may list, open, watch and close; so may a guest of a live session share on that machine (Phase 27), whose socket's ticket carries `share {id, role}`. Control on needs a control (step-up) ticket on that socket; for a guest that is a **Type** share's control ticket (`POST /api/shares/{id}/ticket {control: true}`, which asks for the step-up); a **Watch** guest's `live.control` on and `live.input` are refused with `watch_only`, and `live.agents` is the owner's alone (`forbidden_scope`). Input needs control on that stream; control off is always allowed; another user gets nothing. **Guest sources** (owner decision 2026-10-29): a guest's ticket carries `share.live` (at most 32 source ids, each `[A-Za-z0-9_.:-]{1,128}`; absent means none), the sources the owner ticked on that share, set with `POST /api/shares {…, live?}` or `PATCH /api/shares/{id} {live}` (adding a source asks for the step-up; changing the list closes the guest's sockets, which reconnect with the new list). A guest's `live.sources` lists only those (an empty list is answered by the gateway without asking the runner); a guest's `live.open` of any other source, and `live.input`, `live.control` or `live.keyframe` on a stream of one, is refused `forbidden` ("This live source is not shared with you."). The owner's view is unchanged. Tickets carry `name` (the holder's display name, else email, ≤ 80) for presence. **Audit:** every open is `terminal.live_open` `{via: socket, stream, source}`; every control change `terminal.live_control` `{via, stream, on, reason?}` (`reason` `closed` or `socket_closed` when control ends with the stream or the socket); a guest's rows carry `shareId` and land on that share (target `session_share`). **No recording:** the gateway relays LIVE frames to the stream's sockets and keeps, logs or audits none of their bytes (gateway/test/live-no-recording.test.ts); the runner writes no picture to disk (its live code has no file writes). A socket's streams end with the socket: after a redial the viewer opens the source again.

**Agents (Live tools add-on).** `live.agents {stream, on}` → `{type: live_agents, stream, agents}`: **Let agents control this**. Off by default, ends with the stream; the gateway relays it to the owner only, **on** needs a control ticket (`step_up_required`) and control of that stream (`control_required`), off is always allowed; audited as `terminal.live_agents` `{via, stream, on}`. `live.control on` pauses the agents until `live.control off` hands back. Agents reach a stream through the MCP server `tmuxedo-runner cli live-mcp` (tools `live_sources`, `live_screenshot {source, max_px}`, `live_tap {x, y}`, `live_swipe {x1, y1, x2, y2}`, `live_type {text}`, `live_key {key}`, `live_scroll {x, y, dx, dy}`, `live_wait_idle {timeout}`, `live_device_action`), which calls the **local-only** method `live.tool {tool, args, agent}`; coordinates are screenshot pixels. A screenshot (PNG, long side ≤ 1280) needs a watched stream or agents let in (`not_watched`); input needs the grant (`control_off`), no person in control (`paused`) and the gateway connected (`offline`); per agent 10 inputs and 2 screenshots a second (`rate_limited`). Each agent input sends the text frame `live_agent {stream, tool, agent}` (runner → gateway), audited as `terminal.live_agent_input` `{via: runner, stream, tool, agent}`. The local socket refuses `live.input`, `live.control` and `live.agents` (`forbidden`). Limits and the input rule are in `fixtures/live.json` (`agents`).

## Live previews (Phase 24)

Open a dev server that runs in a session, privately, on its own origin. Design: [design/previews-and-schedules.md](design/previews-and-schedules.md) §2, §6.1, §9 (D-PS1 (a), D-PS3, D-PS4 (a)). Runner hello feature: **`preview`**. Code: `runner/crates/runner/src/preview/` (detection and the proxy), `runner/crates/protocol/src/preview.rs`, `packages/protocol/src/preview.ts` (frames, tickets, the header rules), `gateway/src/preview.ts` (the preview origin), `web/src/server/previews.ts`, `web/src/components/machines/PreviewChip.tsx`. Rules and golden frames are held to `packages/protocol/fixtures/preview.json` from both sides.

**Off unless configured.** The gateway and web serve previews only when `PREVIEW_ORIGIN_DOMAIN` is set (a **separate registrable domain**, e.g. `tmuxedo.page`, never a subdomain of the app's; it may carry a `:port` in a test stack). `PREVIEW_ORIGIN_SCHEME` is `https` (default) or `http` (test stacks only; web refuses `http` when `APP_ENV=prod`). A preview's address is `<scheme>://p-<id>.<domain>/`, `id` = 10 characters `[a-z0-9]` chosen by web.

**What is offered (D-PS4 (a)).** The runner looks every 1.5 s at the TCP sockets in `LISTEN` on loopback or the wildcard address (Linux: `/proc/net/tcp`, `/proc/net/tcp6` and `/proc/<pid>/fd` of the processes under each pane; macOS: `lsof -nP -iTCP -sTCP:LISTEN`, then each owner's parents) and keeps the ones whose owning process descends from a live pane's own process. A port owned by any other process (the runner itself, a system service, another user) is never offered. `name` is the package script that started it (`npm run dev` → `dev`, also `pnpm`, `yarn`, `bun`) or else the owner's process name, at most 40 characters.

| Frame | Direction | Meaning |
|---|---|---|
| `preview_available {session, port, name, place?, asked?}` | runner → gateway | A port is offered: `session` is the pane id, `port` 1–65535. Sent when it is first seen, again for every offered port after each `welcome`, and again when an agent asks for it. `place` is the last part of the pane's folder (`~/src/shop` → `shop`, printable, at most 64 characters; absent when unknown): the "project" the owner's **Always** and **Ignore** choices are kept for. `asked: true` when an agent in that pane asked the person to look (`preview.ask`, below). |
| `preview_gone {session, port}` | runner → gateway | The port closed, or its pane ended (two looks in a row without it, so a dev server restarting in place keeps its preview). |
| `preview_ports {ports[{session, port, name, place?, asked?}]}` | gateway → client | Everything offered on the machine; to the owner's sockets bound to it (never a share guest's), at `welcome` and on every change. Empty when nothing is offered or the runner is offline. |
| `preview_open {stream, session, port, ws}` | gateway → runner | Open stream `stream` (u32 ≥ 1, the gateway's number) to that offered port; `ws` is true for a WebSocket upgrade. Only to runners with the `preview` feature. |
| `preview_opened {stream, ok, code?}` | runner → gateway | Connected, or why not: `not_offered` (no such `(session, port)` offered now), `too_many_streams`, `rate_limited`, `connect_failed`. |
| `preview_ack {stream, offset}` | both | The receiver has passed on every byte of the stream below `offset` (sent at least every 256 KiB). A sender keeps at most **1 MiB** unacknowledged per stream and waits. |
| `preview_end {stream, reason}` | both | The stream is over, both ways: `closed` (end of file or a close), `too_large`, `idle`, `gone` (the port is no longer offered), `error`. Nothing more is sent for it. |

**An agent asks (D-PS4 (b)).** The local-only runner method `preview.ask {pane, port, name?}` → `{asked: true, offered}` (`tmuxedo preview ask <port> [--name N]`, taught by the generated skill): an agent in pane `pane` asks the person to look at a port. It never widens what is offered: the port must still be one that pane's processes listen on (above). If it is offered now it is sent again with `asked: true` (and `name`, ≤ 40 printable characters, when given); if not yet, the ask is kept 60 s and applied when the port appears. The chip says the agent asks; nothing is opened (the person still presses Open). Errors: `pane_not_found`, `invalid_params`, `not_supported` (previews off on this runner).

**From the terminal** (`tmuxedo preview`, the CLI's own `tmx_` token, design §1 TUI row): `tmuxedo preview [list] [--json] [--machine M]` lists running previews and offered ports on your machines (`GET …/previews?offered=1`); `tmuxedo preview open <machine>[:<pane>] <port>` makes one (`POST …/previews`) and prints its `/previews/{id}` page and a terminal QR of it (never a ticket: the page signs you in); `tmuxedo preview stop <id>` stops one; `tmuxedo preview ask <port> [--name N]` is the agent's ask (above, local socket).

**PREVIEW frame** (binary kind **7**), the pane-frame header reused: `kind 7 · flags 0 · req = the stream · id = the session (pane id) · offset = the byte offset of the payload in that direction`; at most 256 KiB of payload. Both directions carry the stream's raw bytes: the gateway writes one HTTP/1.1 request it built itself (below) and reads the response; the runner writes them to and reads them from its TCP connection unchanged, and never parses them.

**The connect (SSRF).** The runner connects only to `127.0.0.1:<port>`, else `[::1]:<port>`, where `<port>` is the one in `preview_open` and `(session, port)` is offered **at that moment**; nothing a browser sends reaches the connect call (no host, scheme or path; a stream is one TCP connection to one port). When the port stops being offered, its open streams end with `gone`.

**Limits** (per offered port, both sides; runner `TMUXEDO_PREVIEW_STREAMS`, `TMUXEDO_PREVIEW_RATE`, `TMUXEDO_PREVIEW_MAX_RESPONSE`; gateway `PREVIEW_MAX_STREAMS`, `PREVIEW_RATE`, `PREVIEW_MAX_RESPONSE_BYTES`): **20** streams open at once, **100** new streams a second, **50 MB** from the dev server per HTTP stream (a WebSocket stream has no total; its frames pass as they come). The gateway queues a request while the preview is at its stream or rate limit (at most 256 waiting, each at most 15 s, then `503`), so a page that loads hundreds of modules still loads; a request that holds a stream without sending or receiving for 120 s is ended (`idle`), and the HTTP server's own header and request timeouts drop a slow-loris client before it gets a stream at all.

**The preview origin (gateway).** Requests whose `Host` is `p-<id>.<PREVIEW_ORIGIN_DOMAIN>` are previews; any other host on that domain, and any malformed one, gets `404`. For a preview host:

1. **Entry.** Web opens `…/__tmuxedo_preview/session#t=<ticket>`: the ticket rides in the fragment, so it is never sent in a request line, a log or a `Referer`. A `GET` of that path, and any request without a valid preview cookie, gets the same small `404` page for every host (no existence leak); its script reads `#t=`, `POST`s it to `/__tmuxedo_preview/session` (same origin, `{t}`), and on `204` replaces the address with `/` (the path it was on, elsewhere) without the fragment and reloads. The entry path is served that page even to a browser that already holds the cookie, so a second Open never leaves the ticket in the address bar or history.
2. **Ticket** (`pt1.<claims>.<hmac>`, audience `tmuxedo-preview`, the attach tickets' secret): `{pid, sub, jti, iat, exp}`, at most 60 s, **used once** (the gateway remembers `jti` until `exp`). The exchange asks web (`preview-check`) that the preview `pid` is this host's, is `sub`'s, and is running; anything else is `404`. The answer sets **`__Host-tmuxedo_preview`** (`tmuxedo_preview` on `http`): host-only (no `Domain`), `Path=/`, `HttpOnly`, `SameSite=Lax`, `Secure` on https, until the preview's latest possible end (24 h after it was made). Its value (`pc1.<claims>.<hmac>`, audience `tmuxedo-preview-cookie`, `{pid, sub, iat, exp}`) is only good on its own host.
3. **Every request** needs that cookie for this host, and web's word that the preview is `sub`'s and running; web's answer is kept at most **5 s**, and web's `preview.stop` RPC drops it at once and ends the preview's open streams. Otherwise `404`. The runner offline → `502` with a plain page ("This preview's machine is offline").
4. **What is sent on.** The method and the path and query only (an absolute-URI request line is cut to its path; `CONNECT` and `TRACE` get `405`, never a stream); `Host: localhost:<port>`; `Origin` and `Referer` of the preview's own origin rewritten to `http://localhost:<port>` (any other origin is passed unchanged, so a dev server's own cross-origin checks still apply); cookies whose names start with `tmuxedo` or `aimux` (after `__Host-`/`__Secure-`) removed; hop-by-hop headers, `cf-*`, `x-forwarded-*`, `x-real-ip` and `forwarded` removed; `Connection: close` (one request per stream), except a WebSocket upgrade, which keeps `Upgrade`/`Connection` and its `Sec-WebSocket-*` headers.
5. **What comes back.** Status and headers as sent, without hop-by-hop headers; `Set-Cookie` without any `Domain` attribute (a dev server cannot set a cookie for the whole preview domain) and without any cookie named like ours; a `Location` on `localhost`, `127.0.0.1` or `[::1]` at the same port made relative (any other is passed on and never followed by the gateway); plus `X-Robots-Tag: noindex` and `Referrer-Policy: no-referrer`. Bodies stream (chunked and `text/event-stream` are never buffered); a WebSocket upgrade answered `101` is spliced both ways.

**Lifetime (D-PS3).** 3 h from Open; **+3 h** steps up to 24 h after it was made. It stops on Stop, at expiry, when its port is gone (web hears `preview-gone` from the gateway) and when its session ends (its ports go). A stopped or expired preview's address is `404` within 5 s; Open makes a new one with a new address. **Undo Stop**: for 10 s after Stop (not after expiry or a closed port), `POST /api/previews/{id}/resume` brings the same preview back, same address and expiry, if its port is still offered (`409 not_offered`, `409 too_late` otherwise); audited `preview.resume`. Only you could reach it while it was stopped; it was simply unreachable for those seconds.

**Always and Ignore (design §2 ⋯ menu).** Kept per user on the server (`PreviewRule`): **Always open a preview for `<place>`** (`kind: always`, a machine, a `place` and a `name`: any port that name listens on there) and **Ignore port `<port>` in `<place>`** (`kind: ignore`, a machine, `place`, `name` and `port`). The gateway tells web about every new `preview_available` (`preview-offered`, below); when an Always rule of the machine's owner matches, web opens the preview itself (owner-only as ever, audited `preview.open` with `via: always`), so the chip is solid without a click (the port Always was chosen on is opened at once by the chip, without a new tab). It does not reopen a `(machine, session, port)` whose preview the owner stopped. Ignored ports are left out of the chip, `GET …/previews?offered=1` and `tmuxedo preview`. Both are undone from the menu's Undo or Settings → Terminal → Previews (`DELETE /api/preview-rules/{id}`). Audited `preview.rule_add` / `preview.rule_remove`.

**Offline.** When the machine is offline the chip of a running preview greys: "`<name>` · `<machine>` offline", Open is off, and the preview's address answers the plain page "This preview's machine is offline" (`502`). Offered (dashed) chips are gone: nothing is offered while the runner is away.

**Web routes** (the machine's owner; every other caller gets `404`; same origin for a browser; an API token (`tmuxedo preview`) needs `read` to list and `write` to open, extend or stop, and never gets a ticket): `GET /api/machines/{id}/previews[?offered=1]` → `{enabled, previews[{id, session, port, name, url, page, expiresAt, maxExpiresAt}], rules[{id, kind, place, name, port?}], offered?[{session, port, name, place?, asked?}], online?, ended?[…]}` (running ones; `ended`: previews that ran out by time (not stopped, not port-closed) in the last 24 h, the newest per port, for the chip's "preview ended · Open again"; `page` is the `/previews/{id}` link; with `offered=1`, what the runner offers now, without ignored ports, asked through the gateway); `POST /api/machines/{id}/previews {session, port}` → `201 {preview, open}` (`open` only for a browser) (`open`: the address with a fresh ticket; `409 not_offered` when the runner does not offer that port now; one running preview per `(machine, session, port)`, a second Open returns it); `POST /api/previews/{id}/open` → `{open}` (a fresh ticket, e.g. for a second tab); `POST /api/previews/{id}/extend` → `{preview}` (+3 h, `409 at_limit` at 24 h); `DELETE /api/previews/{id}` → `{stopped: true}`; `POST /api/previews/{id}/resume` → `{preview}` (Undo Stop, above); `GET /api/preview-rules` → `{rules[{id, kind, machineId, machineName, place, name, port?, createdAt}]}`; `POST /api/machines/{id}/preview-rules {kind: always|ignore, place, name, port?}` → `201 {rule}` (`port` required for `ignore`; the same rule twice returns the first; at most 200 per user); `DELETE /api/preview-rules/{id}` → `{removed: true}`. The page `/previews/{id}` (the card's QR code and Copy link) signs the owner in if needed and goes on to the preview with a fresh ticket; anyone else gets not found. Audited: `preview.open` `{machineId, session, port, expiresAt, via?: always}`, `preview.extend`, `preview.stop` `{reason: stopped|port_closed}`, `preview.resume`, `preview.rule_add`, `preview.rule_remove`.

## Keep-awake and Wake-on-LAN (Phase 27)

Design: `docs/design/sharing-and-integrations.md` (keep-awake, wake). Generic: every owner's machines.

**Keep-awake.** While at least one agent in a live pane is `working`, the runner holds the OS sleep inhibitor, and
lets go 5 minutes after the last one stops, on shutdown, when the owner turns it off, or on a battery below 20 %
(Linux from `/sys/class/power_supply`; macOS from `pmset -g batt`, read at most once a minute: drawing from
battery power and the internal battery discharging; a UPS or a desktop is never low). The inhibitor is a child process that watches the runner's pid, so a
runner that dies still lets the machine sleep: Linux `systemd-inhibit --what=idle:sleep --mode=block` (systemd
hosts; none in containers), macOS `caffeinate -i -w <pid>`; other OSes have none (`available: false`).

```
hello.runner.keepAwake = {enabled, available, held, reason?: "battery"}   // held: at connect time
gateway → runner config {…, keepAwake: true|false}                         // absent = unchanged; default on
```

Web stores `enabled`/`available` on the machine (`Machine.keepAwake`, `Machine.keepAwakeAvailable`) and shows
"Kept awake · N agents working" on the machine card while agents work and the setting is on. The setting lives on
the machine's settings page (`PUT /api/machines/{id}/keep-awake {on}`, session, same-origin, audited
`machine.keep_awake`), and is pushed to the runner in `config`.

**Wake-on-LAN.** The hello carries the physical interfaces with an IPv4 address (up to 8; loopback, link-local,
virtual, tunnel and container links left out):

```
hello.runner.network = {interfaces: [{mac: "aa:bb:cc:dd:ee:ff", ipv4: "192.0.2.20", prefix: 24}]}
```

Web stores it on the machine (`Machine.network`) with the public address its runner connects from (the runner
token's last IP). The gateway keeps `network` out of its `runner_hello` log line.

`POST /api/v1/machines/{id}/wake` (docs/api.md; owner only, class `write`, rate limited 6 per 10 minutes per
machine, audited `machine.wake`): for an offline machine, web picks a **relay**: another online, non-hosted
machine of the same owner that shares an IPv4 subnet with it and connects from the same public address. It calls
the relay's runner (`machine.call`):

| Method | Params | Result |
|---|---|---|
| `wol.send` | `mac`, `broadcast` (IPv4) | `{type: "wol_sent", broadcast, port: 9}` |

The runner checks `mac` (unicast, not its own) and that `broadcast` is the directed broadcast of one of its own
interfaces (or `255.255.255.255`), then sends the 102-byte packet (6 × `0xFF`, then the MAC 16 times) three times
to UDP port 9 with `SO_BROADCAST`. Errors: `invalid_params`, `send_failed`; on the local socket `not_supported`.
Gateway only: a client socket gets `forbidden_method` (`WOL_METHODS` in `packages/protocol/src/wake.ts`); the web
API classes it `internal`. Web tries each matching relay in turn and answers `{relay: {id, name}}`, or 409
`no_relay` ("No machine on the same network is online."), 409 `already_online`, 400 `not_wakeable` (hosted or
demo machines, or a machine that never reported a network). Whether the machine woke is seen by its runner
connecting again; the web page waits up to 2 minutes.

**A wake relay on the internet.** When no own machine on the sleeping computer's network is online, the owner can
name an address that passes the wake signal on: a router that forwards a UDP port to the LAN's broadcast address,
or a small always-on box. It is stored per machine (`Machine.wakeRelay = {host, port}`, default port 9), set on
the machine's settings page ("Waking it up"; `PUT /api/machines/{id}/wake-relay {address: string|null}`, session,
same origin, own computers only, audited `machine.wake_relay`) and never sent to the runner. The address is a DNS
name or a public IP (`host`, `host:port`, `[v6]:port`); private, loopback, link-local, shared (100.64/10),
multicast and reserved addresses, `localhost`, `.local` and `.internal` names are refused with 400
`invalid_request`. The wake route tries the machine relays first; when none is online or all fail, web itself
sends the 102-byte packet for each of the machine's MACs three times over UDP to the relay. Before sending it
resolves the name, and every address it gets must be public; the packet goes to the checked address, not to the
name again. The answer is `{relay: {id: "address", name: "<host[:port]>"}}`; errors 502 `relay_unresolved`, 409
`relay_private`, 502 `wake_failed`. `GET /api/machines` and `GET /api/sidebar` name such a relay in `wake` the
same way, so "Wake via home.example.net" shows where "Can't wake it" would. `GET /api/sidebar` also carries
`wake` and `keptAwake` (agents working while kept awake) per machine for the phone and the terminal client.

## Session limit

Design: `docs/design/multi-agent-workflows.md` §4.6. Code: `packages/protocol/src/sessions.ts`, the runner's
`runner/crates/runner/src/session_limit.rs`. Generic: every machine.

**What counts.** Every agent session running on the machine: a live pane with a detected agent (started by
`agent.start`, "+ New session", a workflow, a background session opened in a tab, or typed by hand), and every
open agent chat (a chat bound to a pane's session counts once). Headless agent tasks are such a pane or chat. Plain
shell panes never count. An ended, exited or idle-closed session frees its slot at once.

**Two caps, the lower wins.** `serverLimit`: web's setting, sent in `config.maxSessions` (`null` = unlimited, the
default) and persisted by the runner. `localLimit`: the machine's own, `max_sessions` in `runner.toml` (absent =
none), set at the machine with `tmuxedo config set max-sessions <n|unlimited>` (local socket method
`runner.set_max_sessions {max_sessions: n|null}`, refused from the gateway: web can never raise what someone at the
machine capped). `limit` = the lower of the two, `null` when neither is set.

```
runner → gateway  {t: "sessions", running: 2, limit: 3, localLimit: 3, serverLimit: 4}
gateway → runner  config {…, maxSessions: 4 | null}
```

**Enforcement is the runner's.** Every start path checks the count first: `agent.start`, `chat.start`,
`agent.background_open`, `workflow.start` and each agent a workflow starts, and `task.start` with `kind: "agent"`,
over the gateway and the local socket alike. At the limit it answers
`error {code: "machine_session_limit", message: "studio is at its limit of 4 sessions. Close one, or raise the limit
in the machine's settings."}` (when the machine's own cap is the lower one: "… or raise the limit on the machine
(tmuxedo config set max-sessions)."). Nothing is queued. A start that passes **reserves** its slot in the same turn
of the runner's loop, before the agent is typed or spawned; the reservation holds until the agent is detected in
the pane (or the chat is open) and lapses after 30 s, so two starts at `limit − 1` never both pass even though
detection lags the typing. `runner.sessions {}` (read) answers the report live.

**Pre-checks.** The gateway keeps the last `sessions` frame per machine, hands it to late joiners and fans it out
(with `machineId` on all-machines sockets); a client `req` that starts a session while the report is full is
answered with the same error without reaching the runner. Web stores the report on the machine
(`machine-state.sessions` → `Machine.sessions`) and refuses the same way on `/api/v1` before calling (409). These
let the person see the refusal early; only the runner's check is authoritative.

**Setting it.** `PUT /api/machines/{id}/session-limit {limit: n|null}` (docs/api.md "Session limit"): the machine's
owner, or an admin of the team it is lent to; audited `machine.session_limit`; pushed in `config`. Web and the app
show "2 of 4 running", "Limited to 3 on this machine" when the local cap is lower, and a disabled "+ New session"
with the reason when the machine is full. An older runner (no `session_limit` feature) ignores `maxSessions` and
sends no report: views show no count and nothing is pre-checked.

## Close codes

| Code | Meaning |
|---|---|
| 1001 | Gateway or runner shutting down; reconnect. |
| 1008 | Runner: no `hello` within the deadline, or a first frame that is not `hello`. |
| 1009 | A frame over the socket's size limit (client 1 MiB, runner 16 MiB). |
| 4001 | `replaced` — a newer runner socket for this machine. Do not reconnect from the old process. |
| 4002 | `unsupported_version`. |
| 4003 | Do not reconnect. Runner: `revoked` (its token was revoked; `machine.revoke`), `account_deleted` (its owner deleted their account: remove the runner with `tmuxedo-runner uninstall-service`; queue 3e) or `proof_failed` (a key-bound token whose proof was missing, wrong or late; see "Runner proof"). Client: `revoked` (its session or API token was signed out, revoked or reset; `client.revoke`) or `forbidden` (the ticket names a machine another user's runner now serves). |

A machine whose runner leaves does not close its clients' sockets: they get `machine {online: false}` (and `error` `machine_offline` for frames that need the runner) and resume when it returns.

## Runner enrolment (device flow, `kind: "runner"`)

The runner never sees a user's session and never invents its own identity: web mints the runner token server-side when a signed-in, **passkey-stepped-up** user approves, because approving grants a shell on that machine to whoever holds the token.

1. `POST /api/device/start` `{"kind":"runner","deviceName":"<hostname>","os":"linux|macos","arch":"x86_64|aarch64"}` →
   `200 {"deviceCode","userCode","verificationUri","verificationUriComplete","interval":5,"expiresIn":900}`
2. The runner prints `verificationUriComplete` (and `userCode`). The user opens it, signs in if needed, is asked for a passkey step-up, sees "Allow *deviceName* (os/arch) to run terminals as you?", and approves or denies.
3. `POST /api/device/poll` `{"deviceCode"}` every `interval` seconds →
   - `428 {"error":"authorization_pending"}` keep polling; `429 {"error":"slow_down"}` add 5 s;
   - `403 {"error":"access_denied"}` / `410 {"error":"expired_token"}` stop;
   - `200 {"kind":"runner","runnerToken":"tmr.<lookup>.<secret>","machineId","server":"https://tmuxedo.dev"}` exactly once; a second poll after success returns `410`.
4. The runner stores `server` and `runnerToken` in `~/.config/tmuxedo/runner.toml` (mode 0600) and connects to `/gw/runner`.

On approval web creates the `Machine` (`kind: byo`, name = deviceName, unique per user with a numeric suffix if needed) and a `RunnerToken` (lookup + SHA-256 of the secret only). Revoking the token in the UI closes the runner socket with 4003.

## Machine pairing (`/api/pair/*`)

The QR / match-code / approve flow used by tmuxedo for Mac and `tmuxedo-runner pair`; full contract and threat
model in [design/mac-pairing.md](design/mac-pairing.md). The device flow above is unchanged and stays supported.
A pairing started with a public key produces a **key-bound** token (below); a keyless CLI pairing produces a
bearer-only token like the device flow.

## Runner proof (key-bound tokens)

A `RunnerToken` may carry a P-256 public key (`publicKey`, `keyFingerprint`). Such a token is useless without the
private key:

1. The runner connects with `Authorization: Bearer tmr.<lookup>.<secret>` and sends `hello` as usual.
2. Web's `runner-auth` answer carries `proofKey` (the JWK; `null` for a bearer-only token). For a key-bound token
   the gateway sends **`{t:"challenge", nonce}`** (32 random bytes, base64url) at once and holds the `hello`.
3. The runner answers **`{t:"proof", sig}`**: ECDSA P-256 / SHA-256, base64url DER or raw r‖s, over
   `tmuxedo-runner-proof-v1\n<nonce>\n<lookup>`. On a Mac the signature comes from the app's Secure Enclave key
   through the signer fd (`TMUXEDO_SIGNER_FD`, design/mac-pairing.md §3.2).
4. The gateway verifies it. Valid → the held `hello` is processed and `welcome` follows. Anything else before the
   proof, a wrong signature, or no proof within 10 s → close **4003 `proof_failed`**, counted in
   `tmuxedo_gateway_runner_proof_total{outcome}` and audited by web as `runner.proof_failed` (IP and reason only,
   via `/api/internal/terminal-audit`).

A malformed `proofKey` from web refuses the socket (503), never degrades to bearer. Bearer-only BYO tokens can be
refused altogether with web's `RUNNER_BEARER_TOKENS=deny` (hosted machines are exempt). Golden fixture:
`packages/protocol/fixtures/runner-proof.json` (TypeScript `test/runner-proof.test.ts`, Rust `gateway.rs`).

## Demo machines (App Store review accounts)

An App Store review account (queue 3d, `web/src/server/review/`) owns the machines of kind `demo` its **scenario** names,
which no runner, pod or shell backs: `review` (the default) one machine, `tmuxedo-demo`; `showcase` three, `studio`,
`devbox` and `laptop` (slice 1a, [handoff/demo-showcase.md](handoff/demo-showcase.md)). The gateway plays its runner side itself (`gateway/src/demo.ts`). A `DemoRunner` is a
`RunnerConn` whose socket lives in-process: the Hub sends it the frames a runner gets and it answers with ordinary
runner frames. Clients, web's projection, needs-you items and push therefore work unchanged. Code:
`packages/protocol/src/demo.ts` (identity and topology, shared with web), `gateway/src/demo.ts`.

- **Profiles.** Each demo machine plays a profile (`DEMO_PROFILES` in `packages/protocol/src/demo.ts`): hostname, user,
  cwd, workspace, tabs, panes, and which panes hold an agent (`claude` or `codex`), starting in which phase (`working`,
  `blocked` or `done`) at which task of the script. Web stores the key on the machine (`Machine.demoProfile`, null =
  `review`) and names it to the gateway: the ticket claim `demoProfiles: {machineId: profile}` (only for ids in `demo`;
  at most 4 entries) and `profile` in the RPCs' `demo: {userId, profile?}` and in `demo.touch`. A missing or unknown
  profile is `review`, so tickets and RPCs from before the field still work. The profile is fixed when the simulator
  state is made.
  - `review`: the content below.
  - `studio` (macos/aarch64): workspace `driftwood`; tab `main` = shell `w1:p1` | agent `w1:p2` (working); tab
    `agents` = agent `w1:p3` (needs you) over agent `w1:p4` (done).
  - `devbox` (linux/x86_64, `Machine.demoLook = 'hosted'`: shown as Hosted, never in the hosted controls): tab `main`
    = shell `w1:p1` | agent `w1:p2` (working); tab `codex` = Codex `w1:p3` (needs you).
  - `laptop` (macos/aarch64): tab `main` = agent `w1:p1` (done); tab `review` = agent `w1:p2` (working) | shell `w1:p3`.
  - Every agent pane is its own simulated pane: its own output, status, prompts, decisions and timer.
  - **Reads and the conversation.** `pane.read` / `agent.read` answer in the runner's shape (`{type: pane_read, read:
    {pane_id, workspace_id, tab_id, source, format: text, text, revision, truncated}}`). Source `transcript` on an
    agent pane gives its conversation as a runner prints a transcript (`> prompt`, the agent's messages, `[tool] Ran
    \`cmd\`` / `Read \`path\`` / `Edited \`path\``; no thinking, tool output or diffs): the turns it finished (the
    newest 20) and the one under way, from the scripted prompt and its catalogue entry (showcase) or the task
    (`review`); `lines` keeps the newest. A shell pane answers `not_supported`, as a runner does.
  - **Machine stats.** The hello lists `stats`; while the hub asks for a rate the simulator sends `stats` samples (at
    most 1 Hz) that drift slowly within its profile's hardware (`DEMO_HARDWARE` in `gateway/src/demo.ts`: `review` a
    4-core 8 GiB Linux VM, `studio` a 12-core 64 GiB Mac, `devbox` a 16-core 32 GiB Linux box, `laptop` an 8-core
    16 GiB Mac), a function of the time only, never amber or red.
  - **Showcase profiles play the prompt catalogue** (below), not the review script. Each agent pane starts on one
    entry (`STARTERS` in `gateway/src/demo.ts`: studio `w1:p2` dark-mode, `w1:p3` ship-dark-mode, `w1:p4` clear-cart;
    devbox `w1:p2` long-refactor, `w1:p3` currency-note; laptop `w1:p1` changelog, `w1:p2` empty-search) in its
    profile's starting phase: `working` plays it from the top, `blocked` shows its steps and holds its ask, `done` shows
    it finished. Then the pane waits, like an agent, until it is sent something.
  - **What it is sent.** Text typed into an agent pane (Enter sends; a newline inside a paste is a space;
    Backspace and Ctrl-C edit the line), `pane.send_text` / `send-keys`, a chip under "Try these", or a queued prompt
    is matched against the catalogue and played; no match gets a polite reply listing the titles (not a finished
    task: no `done` event). Sent while the agent works, it shows as `↳ queued: …` and is delivered at the end of the
    current step: a `followUp` entry (task 05's "Testing section", "table of contents") joins the running play;
    anything else starts when the play ends. At a held ask only `1`/`y`/Enter (approve) and `2`/`n`/Esc (deny) count.
  - **Needs you, as a current runner.** The hello lists `needs` and `queued_prompts`. Every agent pane has a `needs`
    set from the start (empty unless it holds an ask). An ask is a `status` blocked with `promptId`/`prompt` (the
    exact command in `prompt.input.command`), a `needs` set with one `permission` item made as the runner makes it
    (`title` "Run <command>", `detail: {tool, input: {command, description}}`, `answerVia: hook`, risk from the
    runner's classifier, `riskClass` and `why` when high), the `blocked` event (superseded for push) and
    `needs_opened {item}`. So the needs card and the push carry the exact command, and a risky ask (task 03's
    `git push origin feat/dark-mode`) is pushed with Open only (D-22). `needs.respond` answers it (`stale` for another
    id; a high-risk approve without `fresh_stepup` is `stepup_required`), as does a `decision` frame or a key in the
    pane; the set empties and `needs_resolved {id, kind, plugin, by: remote|terminal, responseId}` follows, then the
    play goes on (`onApprove` or `onDeny`), ending with `done`.
  - **Queued prompts.** The simulator holds an X25519 key in its state and sends it as a `secret_key` frame at start,
    so `seal-key` and `POST …/queued` work. `queued.deliver` opens the prompt under `<machineId>|queued:<id>`, checks
    the pane and the expiry, and types it into the pane with Enter, once (a resend answers `duplicate: true`); a pane
    holding an ask answers `queued_busy` (web tries again later), as a runner does. Web's delivery call carries the
    demo parameter, so it wakes a paused simulator. A new state (7 days unused, a gateway restart) has a new key:
    prompts sealed to the old one fail `queued_unreadable`.
  - **Cues.** `demo.cue {machineId, userId, profile?, paneId?, action, promptId?}` (web: `POST
    /api/v1/machines/{id}/demo/cue`, docs/api.md) or `:cue [action] [promptId]` typed in an agent pane fires the next
    scripted event now: `ask` (show the rest of the steps and raise the play's ask; by default the first pane about to
    ask), `next` (the next line now), `finish` (every line to the next stop: the ask, or the end), `play` (start
    `promptId` in the pane, or after its current play). Errors: `nothing_to_cue`, `waiting_for_you` (an ask is up),
    `unknown_prompt`, `pane_not_found` (404), `invalid_params` (400), `not_supported` (501, the review profile),
    `machine_offline` (409, another user's machine). `demo.prompts` → `{prompts: [{id, title, prompt}]}` (the "Try
    these" entries; web's `GET /api/v1/machines/{id}/demo`).
- **Prompt catalogue** (`gateway/demo/prompts/*.json`, one file per prompt, shipped in the gateway image next to
  `dist/`; read and checked at gateway start by `gateway/src/demo-prompts.ts`, so a bad file stops the start, not a
  demo). Files are played and listed in file-name order. Each file is an object with exactly these keys:
  - `id` (`[a-z0-9][a-z0-9-]{1,39}`, unique), `title` (≤ 40, the chip and the fallback list), `prompt` (the full
    text a chip sends, one line);
  - `match`: 1-20 phrases. Text matches an entry when it equals the entry's `prompt`, or else by the longest phrase
    found in it, both lower-cased with anything but letters, digits and `#` as one space and matched on word
    boundaries (a tie goes to the earlier file), so pasting the task's full prompt or typing "dark mode" both work;
  - `steps`: the streamed lines, each `{kind?, text?, ms?}`: `kind` one of `think` (dim "✻ …"), `tool` ("● Update
    src/settings.js (+1 -1)"), `out` ("⎿ …" under a tool), `say` (the agent's words; the default), `add` / `del` /
    `ctx` (diff lines in green, red, dim), `blank`; `text` one line ≤ 400; `ms` the wait before it, 0-60000
    (default 900);
  - `ask` (optional): `{after, tool, command, description, risky}`: raised after `after` steps (0 … steps.length);
    `risky` must equal what the runner's classifier says of `command` (the loader refuses a file where it does not;
    e.g. `rm src/legacy-coupons.js` inside the project is normal risk, as on a real machine);
  - `onApprove`, `onDeny` (optional lines): after the answer; on approve the steps after `after` follow;
  - `final`: the last line ("✓ …"; not shown after a deny);
  - `try` (optional, listed under "Try these"), `followUp` (optional, joins a running play when delivered mid-play),
    `soon` (optional: a part of the demo still to come, played as a short note; no `ask`), `files` (optional, ≤ 8,
    carried for the files slice; unused yet).
- **Content (`review`).**
  - Workspace `acme-api`. Tab `main` is split horizontally: shell `w1:p1` and agent `w1:p2`. Tab `notes` holds one more
    shell, `w1:p3`.
  - The shells edit a line and answer canned commands (`help` lists them: `ls`, `pwd`, `whoami`, `date`, `echo`, a few
    version-control commands, `cat README.md`, `claude --version`, `clear`). Anything else prints
    `demo: <cmd>: nothing runs on this demo machine`.
  - The agent pane loops (the TASKS script; typed text is ignored there): working lines, then a permission prompt (`status` blocked with `promptId`/`prompt`, plus a
    durable `event` `blocked`, which makes a real needs-you item and push), then approve or deny (by `decision`, or by
    typing `1`/`y` or `2`/`n` in the pane), then `done` (event), a pause, and the next task.
  - Stale decisions get `decision_stale`. Read methods answer: `pane.list`, `pane.get`, `pane.read`, `agent.read`,
    `workspace.list`, `tab.list`, `agent.list`. `pane.send_text` and `pane.send_keys` drive the script. Every other
    method gets `not_supported`.
  - Glances, replay from an offset and snapshots work.
  - **Nothing executes anywhere.**
- **Who wakes it.** Only web vouches that a machine is simulated: a signed ticket claim `demo: [machineId]` (attach
  tickets for a `demo` machine; the dashboard's machine-list ticket of a review account), with `demoProfiles`, or
  `demo: {userId, profile?}` on the `machine.decision` and `machine.call` RPCs, or `demo.touch {machineId, userId,
  profile?}` (sent when the user loads the machine list or "Needs you"). The simulator never takes over a machine that has a real runner connected, and never
  runs one machine for another user. When it cannot play the machine for that user, a demo-flagged `machine.call`,
  `machine.decision` or `machine.respond` is refused (409 `machine_offline`) rather than forwarded, so it can never reach
  a real runner or another account's simulator, and a socket whose ticket's `demo` claim names its `mid` is closed
  (4003 `demo_refused`). Isolation tests: `web/tests/review/isolation.integration.test.ts` (every web route) and
  `gateway/test/demo.test.ts` ("isolation: …").
- **Tokens.** A review account may mint `read`, `write` and `terminal` API tokens (owner 2026-11-21), so `/api/v1`,
  attach tickets and the CLI work against its demo panes like any machine's. It owns only its demo machines and can
  never enrol, pair or create another, so a token of it reaches nothing else.
- **Cost and pause.** There is no process per account, only one small object per running machine. A simulator runs
  while a client is attached or glancing, or for 2 minutes after a touch or RPC. Otherwise it pauses, which is NOT
  reported as `online: false` (web lists `demo` machines as online). A small state object (script position, held
  prompt) is kept for up to 7 days, so a prompt raised before a pause can still be approved from a notification.
  `machine.revoke` drops it.
- **Event seqs** are `max(previous + 1, now in ms)`, renumbered on `events_rejected` like a runner's.

## Internal endpoints (cluster-only, bearer `GATEWAY_RPC_SECRET` unless noted)

| Endpoint | Caller | Purpose |
|---|---|---|
| `POST web:3000/api/internal/runner-auth` `{token, ip?}` | gateway | → `200 {machineId,userId,lastEventSeq,config}` or `401`. `config` is the machine's effective launch / shell configuration (below), sent to the runner right after `welcome`. `lastEventSeq` (highest stored event seq, 0 if none) goes into the runner's `welcome`; while an answer is cached the gateway raises it as web confirms stored events. Updates `lastUsedAt` (and `lastUsedIp` from `ip`). The gateway caches a 200 for 60 s and a 401 for at most 5 s; web unreachable → the upgrade gets 503 so the runner retries. |
| `POST web:3000/api/internal/machine-state` `{machineId, online, hello?, topology?, agents?}` | gateway | Projection of machine/topology into Postgres. `agents` = latest `status` per pane since the topology (`{paneId: Agent \| null}`), applied after `topology`. A topology whose `rev` is lower than the one projected is stale and ignored (equal = harmless resend); a post with `hello` resets that baseline, so a runner that lost its state may start again at rev 1. |
| `POST web:3000/api/internal/agent-events` `{machineId, events:[…]}` | gateway | Durable events (idempotent on `(machineId, seq)`). Each stored `blocked`, `done`, `auth_failed`, `memory_stopped` or `resume_refused` is queued for Web Push, never awaited by the ingest (see "Web Push" below). → `200 {ok, inserted, rejected}`: `rejected` lists seqs that already hold a DIFFERENT event (type, pane, `at` or data differ: a runner reused numbers). Those are not stored; the gateway logs and counts them (`tmuxedo_gateway_events_rejected_total`, web `tmuxedo_agent_event_seq_collisions_total`) and never acks them, so the runner keeps them and renumbers them after its next `welcome`. A resent identical event is a duplicate, not rejected, and is acked. |
| `POST gateway:8081/internal/rpc` `{method, params}` | web | `machine.call {machineId, method, params, timeoutMs?}` → `{result}` (409 `machine_offline`, 504 `timeout`, 502 runner error; `timeoutMs` 100–130 000 overrides `GATEWAY_REQ_TIMEOUT_MS` for long-polls such as the public API's `agent.wait`), `machine.online {machineIds}` → `{result: {online: {id: bool}}}`, `machine.revoke {machineId, reason?: revoked\|account_deleted}` → `{result: {closed}}` (closes the runner 4003 with that reason, default `revoked`, and drops the cached admission; any other reason is 400), `machine.config {machineId, config}` → `{result: {delivered}}` (web changed the machine's configuration: launch / shell settings and the plugin set; an object of at most 960 KiB, sent to the runner now if it is connected, and remembered in cached admissions for its next connection), `machine.secrets {machineId, frame}` → `{result: {delivered}}` (a `secrets` frame for a connected runner; see "Secrets"), `machine.profile {machineId, frame}` → `{result: {delivered}}` (a `profile` frame of at most 512 KiB for a connected runner that lists `profiles`; not remembered; see "Setup profiles"), `client.revoke {sid | sids[] | userId}` → `{result: {closed}}` (closes, 4003, every client socket whose ticket `sid` is one of those session / API-token ids, or every client socket of that user; web calls it on sign-out, session revoke, sign-out-everywhere-else, token revoke and admin MFA reset), `control.ended {userId, sid, machineId, reason?}` → `{result: {dropped}}` (a control lease ended: every control socket of that user's web session `sid` on that machine becomes an observer at once and gets `control_ended {mid, reason}`, staying attached; unreported input for the pair is dropped; docs/design/control-lease.md "End"), `machine.decision {machineId, paneId, promptId, behavior: allow\|deny, message?}` → `{result: {outcome: accepted\|stale\|unknown}}` (409 `machine_offline`; see "Prompt decisions"), `machine.login_callback {machineId, paneId, url}` → `{result: {ok, status, excerpt?}}` (422 with the runner's refusal code, 409 `machine_offline`, 501 `not_supported`, 504 `timeout`; see "Login callback relay"), `preview.ports {machineId}` → `{result: {ports[{session, port, name}], online, supported}}` (what the runner offers now), `preview.stop {id}` → `{result: {closed}}` (forget the preview's cached answer and end its open streams; see "Live previews"), `demo.touch {machineId, userId, profile?}` → `{result: {running}}` (keep a demo machine's simulator running a while), `demo.cue {machineId, userId, profile?, paneId?, action, promptId?}` → `{result: {did, paneId}}` and `demo.prompts` → `{result: {prompts}}` (showcase demo machines; see "Demo machines"), `ping`. `machine.call` and `machine.decision` also take `demo: {userId, profile?}` for a demo machine, and `machine.revoke` on a demo machine drops its simulator (see "Demo machines"). |
| `POST web:3000/api/internal/secrets` `{machineId, frame}` | gateway | A runner's `secret_key` or `secret_req` (see "Secrets") → `200 {result?, error?, frame?}`; values only ever sealed to that runner. |
| `POST web:3000/api/internal/preview-check` `{id}` | gateway | The preview origin asks about a preview (docs "Live previews") → `200 {preview: {id, userId, machineId, session, port, expiresAt} \| null}`; null when it is unknown, stopped or expired. Kept by the gateway at most 5 s. |
| `POST web:3000/api/internal/preview-offered` `{machineId, session, port, name, place?}` | gateway | The runner offered a port (each new `preview_available`): web opens it when the owner's Always rule matches (Live previews) → `200 {opened: id \| null}`. Best effort. |
| `POST web:3000/api/internal/preview-gone` `{machineId, session, port}` | gateway | The runner said `preview_gone`: web stops that port's running preview (audit `preview.stop` `{reason: port_closed}`). → `200 {stopped}`. |
| `POST web:3000/api/internal/share-check` `{sub, mid, scope, share}` | gateway | At the upgrade of a socket whose ticket carries `share`: does this ticket, minted up to 60 s ago, still fit the share or device loan? → `200 {allowed: true\|false}`. Refused: the share or loan is revoked or over, the guest or machine differs, the ticket asks for more than the share gives now (Type on a Watch share, a live source taken away), or a borrower left the team. Anything but `allowed: true` opens no socket: `403` on a no, `503` when web gives no answer. A `share.revoke` that arrives while the answer is on its way refuses that upgrade too. Never cached. |
| `POST web:3000/api/internal/control-activity` `{userId, sid, machineId, lastInputAt, inputs}` | gateway | `gw.control_activity` (docs/design/control-lease.md "Input"): `inputs` input frames (binary INPUT: keys and paste; `resize`) the machine owner's controlling socket of web session `sid` relayed since the last report, the newest at `lastInputAt` (ISO time). At most one per (session, machine) a minute: the first input after a quiet minute at once, the rest folded into one report at the end of the minute (gateway `control-activity.ts`). Web moves that lease's idle deadline (never backwards, never past now) and counts the inputs; a report for no lease is ignored. Output, pings and share guests' input are never reported. → `200 {ok, applied, ended?}`, `422` malformed. |
| `POST web:3000/api/internal/terminal-audit` `{action: "terminal.login_callback", userId, machineId, sid?, meta: {via: "socket", paneId, host, outcome, status?}}` | gateway | An audit row for a `login_callback` a client socket sent (web never saw it). Only that action and those fields (others are dropped); only for a machine the user owns. → `200 {ok}` or `422` (not retried). Queued and retried like the projection. |
| `GET web:3000/api/internal/hosted-machines` (bearer `PROVISIONER_SECRET`) | provisioner, every 10 s | → `{machines: [{machineId, userId, desiredState: running\|stopped\|deleted, imageTag, pvcSizeGi, memoryRequestMi, memoryLimitMi, runnerToken?, deleteHome?}]}`. `runnerToken` (plaintext `tmr.…` (`amr.…` for one minted before the rename), minted by web when the hosted machine is created) is sent only until the provisioner reports `tokenStored: true`. A machine stays listed as `deleted` until the provisioner reports `deleted: true`. Full contract: `provisioner/CONTRACT.md`. |
| `POST web:3000/api/internal/hosted-machines/status` `{machineId, observedState: pending\|starting\|running\|stopped\|error, message, tokenStored, deleted?}` (bearer `PROVISIONER_SECRET`) | provisioner | Observed state on change and every 10 min. `error` + `cluster full — enrol your own machine instead` when the hosted cap is reached. |

All `/api/internal/*` routes answer 404 to anything without the bearer, and 404 on the public host even with it (web `proxy.ts` and the handlers both check). "The public host" is APP_URL's host (any case, with or without a default port or a trailing dot) or any request that came through the public edge: one carrying `CF-Connecting-IP`, `CF-Ray` or `X-Tmuxedo-Edge`, or an `X-Forwarded-Host` naming APP_URL's host. `/api/metrics` is withheld the same way. None of this needs a second (lab) host: the gateway reaches web by its Service name (`WEB_INTERNAL_URL`), the provisioner likewise, and Prometheus scrapes the pod IP, all without those headers. Behind Cloudflare nothing needs configuring; a self-hoster's own reverse proxy is covered when it keeps Host or sets `X-Forwarded-Host`, and one that does neither should not route `/api/internal` or `/api/metrics` at all.

**Token handover.** The runner token is minted on the first poll after approval, inside the transaction that marks the device code delivered, and exists in plaintext only in that response; web stores its lookup and the SHA-256 of its secret. The device code itself is stored only as a peppered digest.

## Prompt decisions (Phase 6)

A held Claude permission prompt is answered through the hook, bound to its `promptId`, never by keystrokes. Two paths reach the runner's `decision` frame:

- a client socket with `control` scope sends `decision` itself (the TUI does);
- web's `POST /api/agents/decision {machineId, paneId, promptId, behavior, message?}` (phone, notification action, "Needs you") calls the gateway RPC `machine.decision`. Web first requires a session stepped up within 15 minutes, or a `terminal` token, and ownership of the machine; every call is audited (the reply text is never stored, only its length).

The runner has no `res` for a decision, so the gateway derives the outcome from what follows on the runner socket, which is ordered:

| The runner shows | Outcome |
|---|---|
| a `status` for the pane whose `agent.promptId` is no longer the decided one, and no `decision_stale` for it within 400 ms | `accepted` (web 200) |
| `event` `decision_stale {promptId}` | `stale` (web 409 `prompt_stale`: "already answered or expired") |
| — the gateway already knows from `status`/`topology` that the pane holds a different prompt or none | `stale`, without asking the runner |
| nothing within 5 s | `unknown` (delivered, unconfirmed; web 202) |

**Expiry.** The runner owns the 540 s deadline. When it passes, the runner answers the hook `{expired: true}` (the hook prints nothing, so Claude's own dialog stays on the terminal), sends a `status` without `promptId` (the agent stays `blocked`), and a durable `event` `prompt_expired {promptId}`. A decision for that id afterwards gets `decision_stale`, never `accepted`. The hook itself waits 550 s, so it never gives up before the runner.

A notification action never decides by itself: the service worker records the intent (same-origin Cache Storage, one-shot, 2-minute life) and opens the app, which makes the same `POST /api/agents/decision` and runs a passkey/TOTP step-up first when the session's is stale.

## Web Push (Phase 6)

- VAPID (RFC 8292) keys are server configuration: `VAPID_PUBLIC_KEY` (uncompressed P-256 point, base64url), `VAPID_PRIVATE_KEY` (32-byte scalar, base64url) and `VAPID_SUBJECT` (a `mailto:` or `https:` contact; default: the instance's `APP_URL`). Bodies are RFC 8291 `aes128gcm`, one record (`web/src/server/push/webpush.ts`, pinned to RFC 8291 Appendix A).
- `PushSubscription` rows come from `POST /api/push/subscribe` (MFA-verified browser session only; public https push services only) and are tied to the subscribing session: signing it out stops its notifications. `GET /api/push`, `POST /api/push/unsubscribe`, `POST /api/push/test` complete the set.
- The ingest enqueues; a bounded in-process worker claims `AgentEvent.notifiedAt` (the dedupe per `(machineId, seq)`), applies the user's per-type preferences and quiet hours, drops events older than 15 minutes, and sends. 404/410 disables the subscription; 429/5xx/network retry with back-off (Retry-After honoured) up to 4 attempts and pause that push service; other 4xx count a failure (10 in a row disables).
- Payloads carry the machine name, pane, agent kind, a masked one-line preview of the tool input (`web/src/lib/secret-mask.ts`) and a same-origin deep link; `blocked` adds `promptId` and Approve/Deny actions. TTL 540 s for prompts (the runner holds them that long); urgency high for prompts and auth failures.

## File browser (`fs.*`)

Runner hello feature **`fs`** (design: [design/file-browser.md](design/file-browser.md)). The reading methods are built; the
ones that change files are not. Shapes: `runner/api/runner-api.schema.json`; names, limits, the path rule, cursors, parameter
shapes and versions: `packages/protocol/src/fs.ts` and `runner/crates/protocol/src/fs.rs`, both held to
`packages/protocol/fixtures/fs.json`.

| Method | Params | Result |
|---|---|---|
| `fs.roots` | | `fs_roots {roots[{id, kind: workspace\|project, label, writable, place?: {root, path}}], refused[{label, kind, why: too_broad\|unreachable\|gone}], canWrite, why?, limits}` |
| `fs.list` | `root, path ("" = the root), cursor?, limit? (1–500)` | `fs_list {root, path, entries[{name, kind: file\|dir\|link\|other, size, mtimeMs, mime?, ignored?}], hidden, skipped, partial, next?}` |
| `fs.stat` | `root, path` | `fs_stat {entry, version?, editable, why?}` |
| `fs.read` | `root, path` | `fs_file {root, path, name, mime, size, mtimeMs, version?, kind: text\|image\|binary, text?, truncated, masked, eol, bom, finalNewline, editable, why?}` |
| `fs.search` | `root, query (1–100 characters), limit? (1–50)` | `fs_found {matches[{path, kind}], partial, hidden}` |

- **A path** is relative to a root and `/`-separated. Refused (`invalid_path`), never cleaned: empty (except `fs.list`'s root),
  an empty component, `.` or `..`, a leading or trailing `/`, `\`, `:`, a control character, a component ending in a dot or a
  space, a Windows device name, more than 4096 bytes, 64 components or 255 bytes a component. A **root** is an id from
  `fs.roots`; nothing else names a folder.
- **The runner opens every path from the root's own folder handle and follows no link.** A link is listed as `kind: link`
  without its target and cannot be opened (`symlink_refused`); a file with several names is `linked_file`; a secret-named
  entry is counted in `hidden` and never named, and asking for it is `file_refused`, as is any file holding a private-key
  block. A name that is not valid UTF-8 is counted in `skipped`.
- **`version`** is `v1.<sha256>.<size>.<mtimeNs>`; the hash decides. Only a file read to its end has one (up to 2 MiB).
- **Text** is masked like every chat string (`masked: true`) and cut so the answer fits one frame (`truncated: true`; about
  880 KiB of JSON). An image or a PDF is described, never inlined. `editable` is false with `why` (`binary`, `not_utf8`,
  `too_large`, `truncated`, `masked`, `read_only_root`); no root is writable yet.
- **Who.** Never on the machine's local socket (`not_supported`: anything in a pane can reach it). On a client socket the
  gateway relays the reading methods to a socket of the machine's owner that has control **or** whose ticket carries the
  signed `browse` claim (`forbidden_scope` otherwise), 20 a second with bursts of 60 per socket (`rate_limited`), and
  refuses every other `fs.*` name (`forbidden_method`); a runner without the feature is `not_supported`. Web sets `browse`
  on a machine ticket for the owner's own session and for an API token with `read` and `terminal`; never on a glance
  ticket. A ticket without the claim (older web) browses with control only. REST twin: docs/api.md "File browser".
- **`fs.download`** `{root, path, xfer, n?, offset?, length? (≤ 4 MiB)}` is the gateway's own (for `GET /gw/files/fs/…`
  with a one-time `fs_download` file ticket naming `{machine, root, path, user}`, a minute long): one window of the file as
  FILE frames, then `fs_download {name, size, offset, bytes, eof}`; `length: 0` is the size and the checks only. Every
  call opens the path through the jail again; key material is `file_refused`, and text the masker would change (in the
  first 2 MiB or in the window) is `masked_file`: a download is the bytes as they are, so such a file is not offered. A
  client socket never reaches it (not a reading method there).
- **Errors:** `invalid_params`, `invalid_path`, `root_unknown`, `root_gone`, `outside_root`, `symlink_refused`,
  `linked_file`, `file_refused`, `masked_file` (download), `not_found`, `not_a_file`, `not_a_dir`, `permission_denied`,
  `rate_limited`, `not_supported`. A message never names a path outside the root.
- **Changing files (slice A2):** `fs.write {root, path, text (≤ 512 KiB, no NUL), base | create: true}`,
  `fs.mkdir {root, path}`, `fs.rename {root, from, to, base?}` (within one root, never replaces), `fs.delete {root, path,
  base}` (a file; an empty folder takes no `base`) and `fs.undo {undoId}`, each with `op_id` (a retry gets the first
  answer) and web's flags `control: true`, `stepup_at` (ms; at most 15 minutes old, 5 minutes of clock skew allowed) and
  `by`. Results: `fs_written {path, version, size, mtimeMs, undoId}`, `fs_made {path, undoId}`, `fs_renamed {path,
  version?, undoId}`, `fs_deleted {path, undoId}`, `fs_undone {path, undoId, version?}`. Only `workspace` and `project`
  roots are writable (`fs_roots` says `writable` per root and `canWrite: false, why: observe_only` on an observe-only
  machine). They reach the runner **only** through web's internal RPC `machine.fs_write {machineId, method, params}`:
  the gateway checks the flags again, 60 a minute per machine, never logs a path or text, and refuses them on client
  sockets (`forbidden_method`, flags stripped from any `fs.*` a socket sends) and through `machine.call`. The runner
  refuses a change without the flags (`control_required`, `stepup_required`), on a read-only root (`read_only`), in
  observe-only mode (`observe_only`), on a secret name on either side, through a link, on a hard-linked file, past
  512 KiB, on key material or masked text (`masked_file`); a stale `base` is `conflict` (re-`fs.stat` for the current
  version). A replace is a same-folder temporary file, `fsync`, `RENAME_EXCHANGE`, then a check of what came out. What a
  change displaces is kept in the runner's state folder (`fs-undo/`, 24 h, 50 MiB, oldest first) with a journal
  (`started` before, `done`/`failed` after, the path hashed). `fs.import`, `fs.root_add`, `fs.root_remove`: not built.

## Recording and replay (`replay.*`, Phase 27)

Runner hello feature **`replay`**. Names, limits and parameter shapes: `packages/protocol/src/replay.ts` and
`runner/crates/protocol/src/replay.rs`, both held to `packages/protocol/fixtures/replay.json`. Recording is **off** until the
owner turns it on for one session; the runner keeps the recordings in its own folder (`$TMUXEDO_RECORDINGS_DIR`, else
`${XDG_DATA_HOME:-~/.local/share}/tmuxedo/recordings`), one folder per session with a `.on` flag file.

| Method | Params | Result |
|---|---|---|
| `replay.list` | `pane?` | `replay_list {recordings[{pane, recording, startMs, endMs, bytes, segments, failed?}], totalBytes, retention: {days, maxBytes}}` |
| `replay.set` | `pane, on` | `replay_state {pane, recording, startMs?}`; the session must be running (`not_found` otherwise) |
| `replay.read` | `pane, from_ms? \| cursor?, limit_bytes? (1–524288, default 262144), markers_only?` | `replay_page {pane, startMs, endMs, cols, rows, events[{at, k, d}], next, more}` |
| `replay.delete` | `pane` | `replay_deleted {pane, bytes}`; recording stays as it was set |

- **Files.** Each recording is kept in parts (asciicast v3, `<startMs>.cast`); a new part starts at 16 MiB or 6 hours and
  opens with a redraw of the whole screen. Retention (D-SI4): 14 days and 1 GiB per machine, oldest part first, checked
  every 10 minutes; the part being written is never dropped. Writing pauses while the disk is nearly full.
- **What is recorded** is the session's output **after** the masker (the same bytes a viewer gets), each resize and
  each agent event as a marker label (`status:<state>` and the queued event kinds). When the masker learns a new value,
  open parts are closed and every part is masked again on disk (times and file ages kept).
- **Events.** `at` is ms since the epoch. `k`: `r` a size (`COLSxROWS`; one comes right before every redraw), `s` a
  part's redraw, `o` output, `m` a marker label. `from_ms` starts at the start of the part holding that moment, so the
  screen is whole; `cursor` (`part.offset.at`) continues where `next` left off; `next` is the end when `more` is false,
  and a later read from it returns what was recorded since. `markers_only` returns `m` events alone.
  `replayMarkerOf(label)` maps a label to what the player draws (`prompt`, `needs`, `approved`, `error`, `done`, `idle`).
- **Who.** Never on the machine's local socket (`not_supported`) and never from a client socket (the gateway answers
  `forbidden_method`): only web's `machine.call`, for the machine's owner (docs/api.md "Recording and replay").
- **Errors:** `invalid_params`, `not_found`, `not_supported`.

## Search history (`search`)

What /search finds on each machine (design: docs/design/navigation.md §6, D-N2, D-N3). Additive to v1: an older runner answers `unknown_method`, an older web never sends the config field (nothing is kept). Code: `runner/crates/runner/src/history.rs`; web `web/src/server/project-history.ts`, `web/src/app/api/search/machines/[id]/route.ts`.

**`config.history`** (gateway → runner, in the `config` frame; absent = unchanged): `{projects: [{key, days?}]}`, the projects whose history this machine keeps. Off by default: a project is kept only once the owner turns History on for it (Settings → Terminal → Search history). `key` is a project key as `config.projects` names them (1–512 printable characters); `days` is how long lines are kept (1–365, default 30). At most 200 projects; the runner refuses a malformed list whole and keeps the previous one. A project taken off the list loses its file at once.

**The store.** One SQLite file per project, `<state>/history/<slug>-<hash>.sqlite` (0600 in a 0700 folder), with an FTS5 trigram index. What goes in: the scrollback lines of panes whose folder is in a listed project (read every 5 s from where the last look stopped; soft-wrapped rows joined; a pane seen for the first time starts at its end, so a restart's replay is not indexed again; the visible screen is indexed once it scrolls into history), and the text of chat messages (`message.user`, `message.done`) in such a folder. Every string is masked before the write by the store itself: control sequences stripped, then the chat masker (the session's or the project's secret-named values, every value the machine masks, then the secret shapes), each up to 8 KiB. Retention drops rows older than `days`; the size cap (64 MiB per project) drops the oldest rows first; both merge the index and return the pages to the disk, and `secure_delete` zeroes what they remove. Writes happen on a thread of their own through a bounded queue (a full queue drops the batch, never blocks the runner).

**`search {q, session?, agent?, since?, project?, limit?}`** (runner API, gateway only: the local socket answers `not_supported`, since anything in a pane could read every project's history through it; allowed in observe-only mode). `q` 1–200 characters, plain text (no query syntax), case-insensitive; three or more characters use the trigram index, shorter ones a scan. Filters: `session` (a pane id, a chat session id, or the session's name), `agent` (`shell`, or an agent id such as `claude`), `since` (ms since the epoch), `project` (one project key). `limit` 1–50 (default 20). Result `{type: "search_hits", hits, partial, more, projects, off?}`: newest first over every listed project; `partial` when the 5 s time box ran out first, `more` when there were more than `limit` hits, `projects` the number searched, `off: true` when this machine keeps no history at all. A hit is `{project, kind: "terminal"|"chat", session, title, agent, at (ISO), atMs, snippet, match, line?, turn?}`; `snippet` is up to 160 characters around the first match, and `match` its `[start, end)` in the snippet in UTF-16 units, or null. Two searches at once at most (`rate_limited`). Errors: `invalid_params`, `not_supported`, `rate_limited`.

**Per-machine results.** The browser asks `GET /api/search/machines/{id}?q=&time=` once per machine, which sends `search` (with `time` as `since`, `limit` 20) through the gateway's `machine.call` (one request and one answer per machine) and answers `{state: "done", hits, partial, more}`, `{state: "offline"}`, `{state: "old"}` (the runner predates `search`) or `{state: "off"}`; each machine's group is drawn as it answers, below the server's own hits, with one status row per machine. The route also takes `kind` (only `terminal`/`chat` matter here; the runner has no kind filter, so the web keeps only the chosen kinds of the runner's 20), `agent` and `session` (sent to `search` as is). A server kind with no history kind leaves machines out, and `machine` searches only that one. A chat hit links to `/machines/{id}?chat={session}&find={q}`, which opens the chat scrolled to the newest message holding the words (turn ids differ between the web and the runner, so the link carries text, not a turn); a terminal hit opens `/machines/{id}?pane={session}&line={line}`, `line` being the hit's history index ("Pane history"): the pane pages back with `pane.read` until that line is in the terminal, scrolls to it and marks it for 8 s, or says the line is gone (older than `start`) or that the terminal was cleared since. A hit without `line` opens the pane. Terminal and Chats alone skip the server's search; nothing a machine returns is stored on the server, and the query is never logged. A machine that is offline is listed as such ("will search when it's back") and searched once it reconnects while the page is open; one that does not answer within 10 s shows "didn't answer · Try again". The `search` method is refused on client sockets (web only).

## Machine stats (Phase 20)

CPU, memory and disk of a machine, live in the terminal page's top bar (design: `docs/design/machine-hud.md`). The
machine is sampled **only while someone is looking**: nothing is read, timed or sent otherwise. Runner feature:
`stats` in `hello.runner.features`; a client hides the meter for a runner without it.

```
client  → gateway  {t:"stats", on: true|false, hz?: 0.1..0.5}     // subscribe (again: change the rate) / unsubscribe
gateway → runner   {t:"stats", hz}                                  // the fastest rate any subscriber asked; 0 = stop
runner  → gateway  {t:"stats", at, cpu?:{pct?, cores?, quota?, throttledPct?, load1?},
                    mem?:{used, limit, limited?, pressure10?, swapUsed?}, disks:[{id:"home", free, total}]}
gateway → client   the same, with machineId; the first one a socket gets also carries history:[[at, cpuPct|null, memPct|null], …]
```

- **Subscription.** `stats` is for a socket bound to the machine (a ticket with `mid`); a machine-list socket is
  answered `no_machine`. The check is the one glances pass (the machine's owner); a socket of anyone else is never
  counted and never sent a sample. A closed socket is an unsubscribe. The web client subscribes while the meter is on
  screen, its socket live and the tab visible (`document.visibilityState`), and unsubscribes when the tab is hidden or
  the meter unmounts.
- **Rate.** `hz` is clamped to 0.1..0.5 (default 0.5: one sample every 2 s). The gateway asks the runner for the
  fastest rate any subscriber wants and sends `hz: 0` when the last one leaves; a runner that reconnects is asked
  again only if someone still looks. A socket is sent a sample no more often than it asked, and none while its send
  buffer is full (a skipped sample is replaced by the next; nothing is queued).
- **Runner.** With no rate set the sampler does nothing: it has no timer of its own (it is polled from the tick the
  daemon already runs) and reads no file. A gateway disconnect clears the rate. The first sample after a start is
  sent at once and has no `cpu.pct` (a percentage needs two readings).
- **What the numbers are.** Inside a container they are the **container's**: memory is `memory.current` of
  `memory.max` of the nearest cgroup v2 directory with a numeric limit (the one the memory watchdog enforces),
  `limited: true`; CPU is the cgroup's `cpu.stat usage_usec` against its `cpu.max` quota (`quota`, in cores), with
  `throttledPct` from `nr_throttled / nr_periods`. On a machine without limits: `/proc/stat` deltas over all cores,
  `MemTotal − MemAvailable` of `MemTotal`, `load1` from `/proc/loadavg`. On macOS (no `/proc`) the runner asks the kernel directly, running no program:
  `host_statistics` CPU ticks (user + system + nice against all), `hw.logicalcpu` cores, `getloadavg`, and memory as
  Activity Monitor counts it (app memory − purgeable + wired + compressed) of `hw.memsize`. `pressure10` is PSI `some avg10` (the
  cgroup's `memory.pressure` when limited, `/proc/pressure/memory` otherwise). Disk is `statvfs` of the runner's
  home. Percentages have one decimal; bytes are integers.
- **Not available.** A field the machine cannot report is absent, never a guess: no `cpu.pct` on the first sample,
  no `cpu` or `mem` at all where neither `/proc` nor the macOS host calls answer, an empty `disks` when the home cannot be read. A
  client draws a dash and says "not available".
- **Numbers only.** A sample holds numbers and the word `home`. No process name, command line, user name, host name,
  path or mount list is read or sent. The gateway does not forward the runner's text: it checks every field
  (`parseStatsSample`: ranges, safe integers, `free ≤ total`, at most 4 disks, ids `[a-z]{1,16}`) and rebuilds the
  sample, so anything else a runner adds is dropped; a frame over 4 KiB or with a bad field is counted
  (`bad_stats`, `stats_too_large`) and sent to nobody. The runner reads at most 64 KiB of any file, never follows a
  cgroup path with `..`, runs no program, and treats every file as possibly missing, short or junk.
- **Kept.** While anyone is subscribed the gateway holds the newest sample and up to 300 history points (10
  minutes; three numbers each) in memory, so a second viewer's graphs start filled. Both are forgotten when the
  last subscriber leaves and when the runner disconnects. Nothing is written anywhere; web stores nothing.
- **Thresholds** (shared by every client, `packages/protocol/src/stats.ts`): memory amber at 80 % of the limit or
  when `pressure10` is above 10, red at 90 % (the watchdog's threshold: it stops the largest process there); disk
  amber below 15 % free, red below 5 %; CPU amber only after 30 s at or above 85 %.
- **Memory warning** (design §6, D-H6; runner, independent of any subscription). Where the watchdog has a numeric
  limit, once memory stays at or above 85 % of it for 10 s, the runner opens a needs-you item (`kind: "error"`,
  `source: "core"`, id `memory-<ms>`) on the pane whose process the watchdog would stop at 90 %, titled with that
  process's name (at most 32 characters of `/proc/<pid>/stat`'s name, control characters dropped) or "the largest
  process in this pane". `detail.memory` = {`current`, `max`, `rss` (bytes), `stopAt`: 90 (percent), `process`?}. It follows the
  victim if another pane becomes it, stays while memory is above 80 %, closes below that, and opens at most once per
  10 minutes. Its one response is `dismiss` ("Not now"). It travels the usual needs path (needs frame,
  `needs_opened`, push), so there is no separate alert channel. `config.memoryWarn: false` turns it off (and closes
  an open one); the choice is persisted in the runner's config.
- **Metrics.** `tmuxedo_gateway_stats_viewers` (0 = no runner is sampling) and
  `tmuxedo_gateway_stats_frames_total{direction}`.

Fixtures: `packages/protocol/fixtures/stats.json` (both codecs).

## Plugin widgets (`widget.v1`)

A plugin adds a widget declaratively (docs/design/widgets.md §7, D-W6): no plugin code runs in a client or in the
widget. `[[widget]]` in `plugin.toml` names one of the runner's own data channels and lists items bound to its fields;
`tmuxedo widget <plugin>:<name>` (in any pane, including a widget pane opened by `layout.apply` with that argv) draws it
with the built-in widgets' renderer: the same six tiers (micro, strip, tiny, small, medium, large) and portrait
variant, each value whole or dropped, nothing past the pane's edge. `plugin.list` carries each plugin's declarations as
`widgets` (absent from older runners); `tmuxedo widget` with no name lists the enabled plugins' widgets after the
built-ins.

```toml
[[widget]]
name  = "limits"                 # [a-z0-9-]{1,24}; run as tmuxedo widget <plugin>:limits
title = "Plan limits"            # 1–40 characters
data  = "usage"                  # usage | machine | agents | needs (the answers of usage.list, agent.list, needs.list,
                                 # and the machine's numbers: cpu{pct,cores}, mem{used,limit,pct}, disk{free,total,usedPct},
                                 # cpuHist, memHist) | custom (fed by the plugin's helper, below)
min   = [12, 1]                  # optional: below this it is at its micro tier
preferred = { cols = "full", rows = [1, 3] }   # optional: cols "full" or n, rows n or [a, b]
items = [
  { kind = "gauge", bind = "records[plugin=codex].windows[*]", label = "{label}", short = "{id}",
    value = "{usedPct}", reset = "{resetsAt}", priority = 1 },
  { kind = "text",  bind = "records[plugin=codex]", text = "Plan: {name}", priority = 3 },
]
```

- **Primitives:** `gauge` (`value` a number of `max`, default 100; `unit`; `reset` in Unix seconds or milliseconds),
  `sparkline` (`value` is one `{field}` holding a list of numbers), `value` (`value` text plus `unit`), `text` and
  `list` (`text`), `table` (`columns`, 1–6 templates). A kind this host does not know is drawn as its `text`; the
  linter refuses an unknown kind without one. Newer primitives add a minor version.
- **Binding:** `bind` is a field path, `a.b`, with `[*]` for every element of a list and `[key=value]` for the elements
  whose field equals the text; empty means the whole answer. Each match is one row (at most 40 per item). Templates
  hold text and `{a.b}` placeholders read from the row; a missing field, or a value longer than 200 characters, drops
  that row's value whole. Control characters are replaced before anything is drawn.
- **Fitting:** `priority` (1 is kept longest, default 5) orders what a strip, tiny or micro pane shows and what a frame
  drops first; labels shrink only to their declared `short`.
- **Safety:** nothing in a widget is executed; there is no shell, network or file access, and the only data is the
  channel the runner already serves locally. The linter limits a plugin to 8 widgets of 12 items. Golden renders of a
  fixture plugin at every tier: `runner/crates/runner/tests/snapshots/widget/plugin-*.txt`.
- **The `custom` channel** (2026-11-12): the widget's data comes from the plugin's helper. Only a local (dev) plugin
  may have one (D-2: curated plugins stay manifest-only until helpers are sandboxed), at
  `<plugin root>/helper/<os>-<arch>` (`linux-x86_64`, `macos-aarch64`, …). The runner starts it as
  `helper --contract 1`, lazily on the first read of one of its custom widgets, with a clean environment (`PATH`,
  `HOME`, `LANG`, `LC_ALL`, `TZ`, `TMUXEDO_PLUGIN_ID`; no runner socket, no secrets) and its own folder as cwd, and
  stops it when the plugin is disabled. The wire is NDJSON on stdio:

  ```jsonc
  // host → helper
  {"id": 1, "method": "init", "params": {"contract": "1", "plugin": "<id>", "widgets": ["queue"]}}
  {"method": "shutdown"}
  // helper → host: the whole data of one widget, any number of times; the newest is kept
  {"method": "widget_data", "params": {"widget": "queue", "data": {"jobs": [{"name": "build", "pct": 40}]}}}
  ```

  A frame for a widget the manifest does not declare as `custom`, `data` that is not a JSON object, a line over
  64 KiB or anything that is not JSON is dropped; other methods are ignored. A helper that exits is restarted after a
  backoff (0.5 s, doubling to 30 s); three exits in five minutes stop it for this machine until the plugin is enabled
  again. The widget reads it on the local socket (never over the gateway):
  `plugin.widget_read {plugin_id, widget}` → `{type: "widget_data", plugin_id, widget, helper: starting|running|restarting|failed,
  reason, data (null until the first frame), at_unix_ms}`; errors `invalid_params`, `plugin_not_found`,
  `plugin_disabled`, `not_found` (no such custom widget) and `not_supported` (no helper for this machine, or not a
  local plugin). The widget says "Waiting for the plugin's helper", "The plugin's helper stopped" or "This plugin has
  no helper on this machine" until there is data. Golden renders: `tests/snapshots/widget/plugin-queue-*.txt`, fed by a
  fake helper in `tests/widget.rs`.
- **In the web picker:** Arrange → "Add widget" lists the enabled plugins' widgets after the built-ins under "More
  widgets" (from `plugin.list` over the gateway, at most 12), each opening `tmuxedo widget <plugin>:<name>` by argv;
  a widget whose `preferred.cols` is `"full"` opens as a strip along the bottom, any other beside the focused pane.

## AI usage

How much of a plan's limits an agent CLI's account has used, as the CLI itself reported it (design:
`docs/design/agent-usage.md`). A runner that sends it lists the hello feature `usage`.

Runner → gateway, on change, at most one per account every 2 s, and every record again after a reconnect:

```
{ t: "usage", plugin, accountKey, mode: "plan" | "metered", plan?,
  windows: [{ id, usedPct, resetsAt?, windowMins? }],     // at most 8
  context?: { paneId, usedPct, size? }, reached?,
  metered?: { tokens, costUsd, estimate: true, period: "today" },
  source: "statusline" | "jsonl" | "otlp", observedAt }
```

- `accountKey` is opaque: `m:<32 hex>` is the machine's own key for that plugin (a hash of a random salt kept
  on the machine); `h:<hex>` is reserved for a salted hash of the vendor account. No account name, id or email.
- `windows[].id` is `5h`, `7d` or `<minutes>m`; `usedPct` is 0..100; `resetsAt` is Unix seconds; `observedAt` is
  Unix milliseconds. `reached` is the id of a window that is used up. `plan` is the plan's name (`plus`), display only.
- `context` is the context window of the pane that reported last.
- `metered` (since 2026-11-11): an API-key login's tokens and cost for `period` (`today`: since the runner's local
  midnight), added up from what the plugin's agents reported through the local OTLP receiver (below) while their
  login was an API key (`metered_env`). `tokens` is every type added up (0..10^12), `costUsd` the agent's own
  estimate at list price (0..10^6, never a bill), `estimate` is always `true`. A record with `metered` and no
  windows has `mode: "metered"` and `source: "otlp"`; a plan login that also used an API key today keeps
  `mode: "plan"` with `metered` beside its windows. The total is kept with the record across a runner restart
  on the same local day and starts from 0 on the next. A subscription login's estimated cost is never in it.
- A value the CLI did not report is left out. Nothing else is in the frame: no API keys, prompts, paths or
  vendor JSON, and no token counts but `metered.tokens`. Both codecs check and rebuild a record (`UsageRecord::ok`, `parseUsage`); shared fixtures:
  `packages/protocol/fixtures/usage.json`. A frame over 4096 bytes is refused.

**The switch.** `config.plugins[].settings.usage.enabled` is the person's choice (Settings → Terminal, one switch for
every agent that can report). A runner reads usage for a plugin only while it is `true`; absent (an older web, or
no `config` yet) is **off**. Off means: the generated Claude settings have no `statusLine` key at all (they are
exactly the hooks, as before AI usage existed), no session log is read, what was read is forgotten, a report from
an agent that is still running with the old settings is dropped, and no `usage` frame is sent. The wish is kept in
`<state>/usage.json`, so a restarted runner writes the same settings before it hears from web again.

Gateway → client: `{ t: "usage", machineId, …the record }` (`UsageFrame`, `parseUsageFrame` in
`packages/protocol/src/usage.ts`), to the sockets of the machine's owner only (the check glances and stats pass),
on every change and, the newest record per account, to a socket that joins (after `welcome`). Clients ask for
nothing. The gateway:

- takes `usage` only from a runner whose hello lists the feature, at most 16 frames a second, at most 4096 bytes;
- checks every field and rebuilds the record (`parseUsage`): what it sends is that object, never the runner's text,
  so anything a runner wrote beside the documented fields is gone;
- passes it only for a plugin the owner's `config` turns usage on for (`usage_off` otherwise), and forgets what it
  holds for a plugin the moment a `config` turns it off;
- keeps the newest record per (machine, plugin, `accountKey`), at most 16 accounts a machine (the account heard
  from longest ago goes first), drops a record older than the one it holds, and forgets all of them when the
  runner's socket goes (a returning runner sends its records again);
- skips a socket whose send buffer is over the glance limit (the next change follows);
- logs nothing of a record; frames are counted (`tmuxedo_gateway_usage_frames_total`, refusals by reason).

**Alerts.** The runner turns its records into machine-level needs-you items (`paneId: ""`, `kind: "limit"`,
`answerVia: "none"`, `source: "core"`), so they reach the web like any other item and, as `needs_opened`, a push.
`config.plugins[].settings.usage.alerts` lists the levels on, a subset of `[80, 95, 100]` (100 = the limit);
absent is all three (`parseAlertLevels`, fixtures: `plugins.json` `usage_alerts`). One item per window, at the
highest level reached: id `usage-<plugin>-<window>-<level>`, so each new level is a new item (and a new push) and a
level already told is not told again until the window resets, even across a runner restart
(`<state>/usage-alerts.json`). `detail.usage` is `{window, level, usedPct, resetsAt?, resume?}`; `expiresAt` is the
reset. Responses: below the limit `dismiss` only (local); at the limit, when the reset is known, `resume`
("Resume at reset", `requires: "control"`) and `dismiss`; once a resume is planned, `keep` ("Don't resume") and
`dismiss`. `resume` notes that plugin's agents that are not working; 30 s after the reset the runner types
`continue` and Enter into each of them that still runs that agent, is not working or blocked, and has no needs-you
item or held prompt open. Nothing else is typed. `needs.respond` answers `accepted` or `stale`.

**`usage.list {}`** (runner API, local and gateway, read-only): `{type: "usage_list", enabled, records: [{plugin,
name, mode, observedAt, windows: [{id, label, usedPct, resetsAt?}], metered?}], links: [{plugin, name, url}]}` for
the plugins with usage on; no account key. `tmuxedo widget usage` draws it. Since the OTLP receiver it also has
`metered: [{paneId | chatId, plugin, tokens, costUsd, metered, estimate: true}]`: what each pane's or chat's agent
reported since the runner started. A record's `metered` is the record's (above). `links` (since 2026-11-11): while
AI usage is on, each enabled plugin whose agent is installed here and whose manifest has `[usage] link` (Cursor,
which has no source of its own): where the person sees that plan on the vendor's site.

**Plan links in the hello.** `hello.runner.plugins[].usageLink` is the manifest's `[usage] link`, only when it is
`https://`, at most 200 characters, printable ASCII without spaces, quotes, `<`, `>`, `\` or a backquote
(`usage_link_ok` / `usageLinkOk`; fixtures: `plugins.json` `usage_links`). The web draws "Cursor plan ↗" in the
terminal's top bar (a new tab, `noopener`) for an enabled plugin whose agent is installed and that has no gauge;
the phone's usage card draws the same from `usage.list`'s `links`.

**Lazy resume threshold.** `config.plugins[].settings.usage.lazyPct` is a whole number from 50 to 100 (absent =
80; anything else is ignored, `parse_lazy_pct` / `parseLazyPct`, fixtures: `plugins.json` `usage_lazy_pct`): after a
holder loss, an agent whose plugin's session window is at that percentage or more waits to be opened (100 = only a
window at its limit holds it). Kept in `<state>/usage-lazy-pct.json`. Web: Settings → Terminal, "After a restart,
wait for me to open an agent when its plan is at".

### The local OTLP receiver

Design: [design/multi-agent-workflows.md](design/multi-agent-workflows.md) §4.4. Code:
`runner/crates/runner/src/usage/otlp.rs` and `otlp_daemon.rs`. An agent CLI that exports OpenTelemetry metrics sends
them to the runner, which turns the counters its plugin names into tokens and cost per pane, chat and run step.

- **Where.** `http://127.0.0.1:<port>/v1/metrics`, the port picked at random the first time and kept, with the
  token, in `<state>/otlp.json` (0600): an agent started before a runner restart still reaches it. `TMUXEDO_OTLP=0`
  turns the receiver off.
- **Who.** Every request needs `Authorization: Bearer <token>` (64 hex digits, random per runner); without it the
  answer is `401` and nothing past the request head is read. Only loopback connections, at most 16 at once.
- **What.** `POST /v1/metrics` with `Content-Type: application/json` (OTLP/HTTP JSON); protobuf or a compressed body
  is `415`, another path `404`, a head over 8 KiB `431`, a body over 1 MiB `413`, no length `411`, a body that is not
  an export `400`. `Content-Length` or chunked; keep-alive. The answer to an accepted export is `200 {}`. Only
  counters (`sum`) are read, delta or cumulative (a cumulative total that went down started over), at most 2000
  points per request; only string (and integer) attributes are kept. Nothing from a request is logged.
- **Manifest.** A plugin declares a usage source `kind = "otlp"` with `[otlp]`: `cost` and `tokens` (metric names),
  `session` (the data point attribute that names the agent's session, as its hooks do), `env` (what the agent is
  given, with `{otlp.endpoint}` and `{otlp.token}` filled in), `own_env` and `own_settings` (the person's own
  telemetry), `metered_env` (an API-key login). Claude: `claude_code.cost.usage`, `claude_code.token.usage`,
  `session.id`; its `env` turns on `CLAUDE_CODE_ENABLE_TELEMETRY`, the `otlp` metrics exporter over `http/json`
  with delta temporality every 10 s, and no log exporter (log events can hold prompts).
- **Launch.** The `env` goes into the generated `--settings` file (its `env` object; 0600, since it holds the token)
  and a chat's settings, only while AI usage is on for the plugin, and **never when the person has telemetry of
  their own**: any `own_env` set in the runner's or the terminal's environment, or in the `env` object of an
  `own_settings` file (Claude: `~/.claude/settings.json`). Then usage from this source is simply unavailable.
- **Attribution.** A point's session is matched to the pane whose agent session it is (the id its hooks gave), then
  to a chat with that vendor session and plugin. A session nobody here has is dropped. Each export raises a local
  event `usage_metered` (`events.subscribe` with `usage.metered`): `{paneId | chatId, plugin, runId?, stepId?,
  index?, tokens, costUsd, addedTokens, addedCostUsd, metered}`, totals since the runner started. An API-key login's points also add to that plugin's `usage` record's `metered` total for today (above), which the gauges show. Nothing leaves the
  machine but these numbers; the session id never does.
- **The token-less relay** (docs/design/setup-profiles.md §10, D-SP6; code `usage/relay.rs`, `relay_daemon.rs`). A
  runner whose `hello.runner.features` lists `otlp-relay` forwards telemetry to the collector its effective setup
  profile's `telemetry` block names. While that block is there, the same listener takes a second class of request:
  **no `Authorization` header at all** (a wrong token is still `401`), `POST /v1/metrics`, `/v1/logs` or
  `/v1/traces`, any content type and encoding. Those are forwarded only, never metered. A request with the token is
  metered as above and forwarded too. Bodies go byte for byte (gzip passed through) to `<endpoint>/v1/<signal>` with
  the profile's headers added; a signal the profile does not list is answered `200` and not sent. Header values
  from secrets are fetched with purpose `{kind: "telemetry"}` (web grants binding `{kind: "telemetry"}` for each
  `telemetry.headers.*.secret`; no other purpose matches it), held in the relay's memory only and fetched again
  every 10 minutes. HTTPS only (`http` to a loopback collector). Queue: 8 MiB or 2,000 exports, the oldest
  dropped; 429, 5xx and network errors retry with backoff from 1 s doubling to 5 minutes, honouring
  `Retry-After`; any other answer drops the export. Without the secrets, exports are dropped and the step says
  "Telemetry token unavailable". The pass reports a step `telemetry`, and `profile_status.telemetry` carries
  `{forwarded, dropped, retried, queued, lastError?}` (sent again on the slow tick when they move). A `telemetry`
  field this runner does not know fails the step and names it (`telemetry.<field>: unknown field`). Without
  telemetry in the profile, a token-less request is `401`, as before.
- **Agent env** (§10): a runner that also lists `telemetry-env` sets each plugin's `[telemetry]` env on its agents
  while the profile has telemetry. It is dropped from the hello with `chat_env` on a holder that cannot keep a chat's
  env. `GET /api/machines/{id}/setup` answers it as `agentTelemetry: true | false | null` (`null`: the runner never
  sent features).

