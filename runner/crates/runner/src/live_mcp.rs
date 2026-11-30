//! `tmuxedo-runner cli live-mcp`: the Live tools add-on's MCP server
//! (docs/design/live-view.md §6). The add-on builder (crate::plugin_gen)
//! points an agent at it; it speaks MCP over stdio (one JSON-RPC message a
//! line) and forwards each tool call to the runner as the local-only method
//! `live.tool` (crate::live_tools holds every rule). It keeps no state but
//! `live_wait_idle`'s polling.

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// The MCP protocol version answered when the client names none.
const MCP_VERSION: &str = "2025-06-18";
/// `live_wait_idle`: how often to look, how long still counts as idle, and
/// the longest wait.
const IDLE_POLL: Duration = Duration::from_millis(250);
const IDLE_STILL: Duration = Duration::from_millis(500);
const IDLE_MAX_S: f64 = 30.0;

fn tool(name: &str, description: &str, props: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": props, "required": required },
    })
}

fn px(d: &str) -> Value {
    json!({ "type": "number", "minimum": 0, "description": d })
}

fn source() -> Value {
    json!({ "type": "string", "description": "A source id from live_sources. Defaults to the last one you took a screenshot of." })
}

/// The tools, as `tools/list` returns them (crate::live_tools::TOOLS order).
pub fn tools() -> Vec<Value> {
    vec![
        tool(
            "live_sources",
            "List the screens and windows of this machine the live view can show, whether a person has one open, and whether they let agents control it.",
            json!({}),
            &[],
        ),
        tool(
            "live_screenshot",
            "Take a PNG screenshot of a source a person has open (or let agents control). The long side is at most max_px (at most 1280). Coordinates of the input tools are pixels of your last screenshot.",
            json!({ "source": source(), "max_px": { "type": "integer", "minimum": 16, "maximum": 1280 } }),
            &["source"],
        ),
        tool(
            "live_tap",
            "Tap (click) at a pixel of your last screenshot. Only while the person has switched on Let agents control this.",
            json!({ "source": source(), "x": px("x in screenshot pixels"), "y": px("y in screenshot pixels") }),
            &["x", "y"],
        ),
        tool(
            "live_swipe",
            "Swipe (drag) from one pixel of your last screenshot to another.",
            json!({ "source": source(), "x1": px("start x"), "y1": px("start y"), "x2": px("end x"), "y2": px("end y") }),
            &["x1", "y1", "x2", "y2"],
        ),
        tool(
            "live_type",
            "Type text (at most 256 characters) into what has focus.",
            json!({ "source": source(), "text": { "type": "string", "minLength": 1, "maxLength": 256 } }),
            &["text"],
        ),
        tool(
            "live_key",
            "Press and release one key, named as in the web (Enter, Escape, ArrowDown, a, …).",
            json!({ "source": source(), "key": { "type": "string", "minLength": 1, "maxLength": 32 } }),
            &["key"],
        ),
        tool(
            "live_scroll",
            "Scroll at a pixel of your last screenshot by dx, dy pixels.",
            json!({ "source": source(), "x": px("x"), "y": px("y"), "dx": { "type": "number" }, "dy": { "type": "number" } }),
            &["x", "y", "dx", "dy"],
        ),
        tool(
            "live_wait_idle",
            "Wait until the picture stops changing (or timeout seconds pass, at most 30).",
            json!({ "source": source(), "timeout": { "type": "number", "minimum": 0, "maximum": 30 } }),
            &[],
        ),
        tool(
            "live_device_action",
            "A device's own action where the source offers them: home, back, rotate, open_url (value: an https link), appearance (value: light or dark), location (value: latitude,longitude), reset_permissions, notification (value: JSON {\"title\", \"body\", \"app\": bundle id, needed on a simulator}), shake (simulator only).",
            json!({ "source": source(), "action": { "type": "string" }, "value": { "type": "string" } }),
            &["action"],
        ),
    ]
}

/// Answer one MCP message; `call` runs a runner method on the local socket
/// and returns its JSON reply. `None` for a notification.
pub fn handle(msg: &Value, call: &mut dyn FnMut(&str, Value) -> Result<Value, String>) -> Option<Value> {
    let id = msg.get("id").cloned()?;
    let method = msg["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or(MCP_VERSION),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "tmuxedo-live", "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = msg["params"]["arguments"].clone();
            call_tool(name, if args.is_object() { args } else { json!({}) }, call)
        }
        _ => {
            return Some(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("unknown method: {method:.60}") },
            }))
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn agent() -> String {
    tmuxedo_holder::env_var("PANE_ID").unwrap_or_default()
}

fn runner(
    call: &mut dyn FnMut(&str, Value) -> Result<Value, String>,
    tool: &str,
    args: Value,
) -> Result<Value, String> {
    let v = call("live.tool", json!({ "tool": tool, "args": args, "agent": agent() }))?;
    match v.get("result") {
        Some(r) => Ok(r.clone()),
        None => Err(v["error"]["message"]
            .as_str()
            .unwrap_or("the runner refused")
            .to_owned()),
    }
}

fn content_text(t: &str, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": t }], "isError": is_error })
}

/// A tool call's MCP result (errors are tool errors the agent reads).
pub fn call_tool(name: &str, args: Value, call: &mut dyn FnMut(&str, Value) -> Result<Value, String>) -> Value {
    if name == "live_wait_idle" {
        return wait_idle(args, call, &mut |d| std::thread::sleep(d));
    }
    match runner(call, name, args) {
        Err(e) => content_text(&e, true),
        Ok(r) => match r["png"].as_str() {
            Some(png) => json!({
                "content": [
                    { "type": "image", "data": png, "mimeType": "image/png" },
                    { "type": "text", "text": format!("{} screenshot, {}x{} pixels", r["source"].as_str().unwrap_or(""), r["width"], r["height"]) },
                ],
                "isError": false,
            }),
            None => match r.get("text").and_then(Value::as_str) {
                Some(t) => content_text(t, false),
                None => {
                    let mut r = r;
                    if let Some(o) = r.as_object_mut() {
                        o.remove("type");
                    }
                    content_text(&r.to_string(), false)
                }
            },
        },
    }
}

/// Poll the picture's fingerprint until it holds still for [`IDLE_STILL`].
fn wait_idle(
    args: Value,
    call: &mut dyn FnMut(&str, Value) -> Result<Value, String>,
    sleep: &mut dyn FnMut(Duration),
) -> Value {
    let timeout = args["timeout"]
        .as_f64()
        .filter(|t| t.is_finite() && *t >= 0.0)
        .unwrap_or(5.0)
        .min(IDLE_MAX_S);
    let mut q = json!({});
    if let Some(s) = args.get("source").filter(|s| s.is_string()) {
        q["source"] = s.clone();
    }
    let start = Instant::now();
    let mut waited = Duration::ZERO;
    let mut last: Option<String> = None;
    let mut still = Duration::ZERO;
    loop {
        let fp = match runner(call, "live_fingerprint", q.clone()) {
            Ok(r) => r["fingerprint"].as_str().unwrap_or("").to_owned(),
            Err(e) => return content_text(&e, true),
        };
        if last.as_deref() == Some(fp.as_str()) {
            still += IDLE_POLL;
            if still >= IDLE_STILL {
                return content_text("idle", false);
            }
        } else {
            still = Duration::ZERO;
        }
        last = Some(fp);
        // Count the time waited by the polls (a test's sleep does not pass time).
        waited += IDLE_POLL;
        if waited.as_secs_f64() > timeout || start.elapsed().as_secs_f64() > timeout + 1.0 {
            return content_text("still changing (timed out)", false);
        }
        sleep(IDLE_POLL);
    }
}

/// `tmuxedo-runner cli live-mcp`: serve MCP on stdin/stdout until stdin closes.
pub fn run() -> i32 {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    let mut call = |m: &str, p: Value| crate::cli::call_local(m, p);
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&msg, &mut call),
            Err(_) => {
                Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "parse error" } }))
            }
        };
        if let Some(r) = reply {
            if writeln!(out, "{r}").and_then(|_| out.flush()).is_err() {
                break;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_every_tool_and_answers_initialize() {
        let mut call = |_: &str, _: Value| -> Result<Value, String> { unreachable!() };
        let r = handle(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
            &mut call,
        )
        .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2024-11-05");
        assert!(handle(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            &mut call
        )
        .is_none());
        let r = handle(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}), &mut call).unwrap();
        let names: Vec<_> = r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, crate::live_tools::TOOLS);
        let r = handle(&json!({"jsonrpc":"2.0","id":3,"method":"nope"}), &mut call).unwrap();
        assert_eq!(r["error"]["code"], -32601);
    }

    #[test]
    fn forwards_calls_and_shapes_the_answers() {
        let mut seen = vec![];
        let mut call = |m: &str, p: Value| -> Result<Value, String> {
            seen.push((m.to_owned(), p["tool"].as_str().unwrap().to_owned()));
            Ok(match p["tool"].as_str().unwrap() {
                "live_screenshot" => {
                    json!({"result": {"type":"live_tool","source":"test:pattern","width":160,"height":90,"png":"iVBO"}})
                }
                "live_tap" => json!({"error": {"code":"control_off","message":"switched off"}}),
                _ => json!({"result": {"type":"live_tool","text":"no device actions for this source"}}),
            })
        };
        let r = call_tool("live_screenshot", json!({"source":"test:pattern"}), &mut call);
        assert_eq!(r["content"][0]["mimeType"], "image/png");
        assert_eq!(r["content"][0]["data"], "iVBO");
        let r = call_tool("live_tap", json!({"x":1,"y":1}), &mut call);
        assert_eq!(
            (r["isError"].clone(), r["content"][0]["text"].clone()),
            (json!(true), json!("switched off"))
        );
        let r = call_tool("live_device_action", json!({"action":"home"}), &mut call);
        assert_eq!(r["content"][0]["text"], "no device actions for this source");
        assert!(seen.iter().all(|(m, _)| m == "live.tool"));
    }

    #[test]
    fn wait_idle_returns_when_the_picture_holds_still() {
        let mut n = 0;
        let mut call = |_: &str, _: Value| -> Result<Value, String> {
            n += 1;
            let fp = if n < 4 { n.to_string() } else { "same".into() };
            Ok(json!({"result": {"fingerprint": fp}}))
        };
        let r = wait_idle(json!({"timeout": 10}), &mut call, &mut |_| {});
        assert_eq!(r["content"][0]["text"], "idle");
        let mut k = 0;
        let mut moving = |_: &str, _: Value| -> Result<Value, String> {
            k += 1;
            Ok(json!({"result": {"fingerprint": k.to_string()}}))
        };
        let r = wait_idle(json!({"timeout": 1}), &mut moving, &mut |_| {});
        assert_eq!(r["content"][0]["text"], "still changing (timed out)");
    }
}
