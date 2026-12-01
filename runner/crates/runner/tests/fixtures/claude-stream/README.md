# Recorded Claude stream-json (`session.ndjson`)

One real `claude -p` session, recorded with Claude Code **2.1.332** on 2026-11-27
(plan `agent-events`, item `capture`). Every parser test for agent status events
reads this file rather than hand-written lines. `tests/claude_stream_fixture.rs`
checks that it still covers everything listed below and that the runner's
translator reads every line without an `unknown_event`.

Flags are the runner's own (`src/chat/claude.rs`): `--input-format stream-json
--output-format stream-json --verbose --include-partial-messages`, plus
`--include-hook-events`. Model: sonnet. Three user turns: a task, `/compact`,
then `bye`.

| Line(s) | What | Notes |
|---|---|---|
| 1, 99, 104 | `system/init` | Repeated after `/compact` and again at each later turn. `mcp_servers: [{name:"broken", status:"failed"}]` is a real MCP failure (the server command does not exist). |
| 2, 36, 81, 105 | `system/status` `requesting` | Also `compacting` (97) then `status:null, compact_result:"success"` (98). |
| 3–4 | `system/api_retry` | Real 529s from the recorder's proxy: `attempt`, `max_retries`, `retry_delay_ms`, `error_status:529`, `error:"overloaded"` (a **string**, not an object). |
| 29, 72 | `rate_limit_event` | `rate_limit_info.rateLimitType:"seven_day"`, `utilization` 0.25 → 0.26, `status:"allowed_warning"`, `resetsAt` (unix s), `unifiedWindows:{seven_day:{utilization,resetsAt,status}}`, overage fields. |
| 30–32 | long Bash: `system/task_started` (`task_type:"local_bash"`), `tool_progress`, `system/task_notification` | `tool_progress` at 30 s: `tool_use_id` is `<tool id>-heartbeat-0` and **`parent_tool_use_id` is the Bash call's own id**, not a helper's. Don't read it as a sub-agent line. |
| 33–34, 75–76 | `system/hook_started` / `hook_response` | PostToolUse hook that exits 1: `exit_code:1`, `outcome:"error"`, `stderr`. The second pair is the helper's Bash. |
| 68–79 | helper agent | `task_started` (`task_type:"local_agent"`, `subagent_type`, `prompt`), its lines carry `parent_tool_use_id`, `system/task_progress` (usage so far, `last_tool_name`), `task_updated`, `task_notification`. |
| 96, 103, 113 | `result/success` | Per-turn `usage`, `modelUsage`, `total_cost_usd`, `duration_api_ms`. |
| 100 | `system/compact_boundary` | `compact_metadata: {trigger:"manual", pre_tokens, post_tokens, …}`. |

## Not in this recording

- **No `five_hour` rate_limit_event.** The API sent only `anthropic-ratelimit-unified-7d-*`
  headers for this subscription (the proxy logs them), and the CLI reports only
  windows the server sends. Its shape is the same, under
  `rateLimitType:"five_hour"` / `unifiedWindows.five_hour`. Add a recording from an
  account whose 5-hour window is reported. Don't invent the line.
- No `api_retry` that gives up, and no `rate_limit_event` with `status:"rejected"`.

## Re-recording

```sh
node record.mjs /tmp/rec3554/raw.ndjson      # needs a signed-in `claude` (CLAUDE_BIN to override)
SCRUB_PRIVATE_PATTERNS="$(cat ../../../../../../oss/scrub-private.txt)" \
  python3 -I scrub.py /tmp/rec3554/raw.ndjson session.ndjson
```

`scrub.py` rewrites paths, the home directory, the socket path and thinking
signatures. It refuses to write if anything credential- or address-like is left.
The operator's own hosts and accounts come from `SCRUB_PRIVATE_PATTERNS` (the
publication gate's patterns), never from the script, which is published; without
them it checks generic leaks only and says so.
Re-recording renumbers lines, so update the table above.

Traps: the CLI refuses a foreground `sleep` in Bash, so the long command uses
python's `time.sleep`. Haiku skipped the helper-agent step, so use sonnet.
