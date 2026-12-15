//! A key handed to a Claude or a Codex pane, used the way the note says
//! (docs/design/secret-drop.md §2 "Tell", §9, §13), with a scripted stand-in
//! for each agent (no model): the real shim launches it with tmuxedo's hooks
//! (Claude's generated `--settings`, Codex's `-c hooks.*`), it reports
//! through the real `tmuxedo-runner hook`, and it acts on the `[tmuxedo]`
//! note typed into its pane: it takes the command out of the note, asks its
//! `PreToolUse` hook (the guard, #482) before every command, as the real CLIs
//! do, runs what is allowed and writes a transcript of the turn.
//!
//! Claude uses the key from its environment, Codex as a file (`--file`,
//! `@drop:NAME`). For both: the command run was `tmuxedo secret exec --drop
//! NAME …`, the program got the value (its hash is printed), the guard
//! refused `env` and `cat` of the drop file in that pane, the FIFO was never
//! read (one use only), and the value is in neither the agent's transcript,
//! the pane, nor any frame or event the runner sent.

use crate::common::{options, prepend_path, start_holder, FakeGateway, H};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use tmuxedo_protocol::drop::drop_context;
use tmuxedo_runner::daemon;
use tmuxedo_runner::secrets::seal;

const S: Duration = Duration::from_secs(20);
const BIN: &str = env!("CARGO_BIN_EXE_tmuxedo-runner");

/// What both stand-ins do once their hook command is in `$cmd`. `$form` is
/// `env` or `file`. The first line typed is the path to write the
/// transcript to (the turn's "prompt"); the second is the note.
const AGENT_BODY: &str = r#"
hook() { printf '%s' "$1" | eval "$cmd"; }
log() { printf '%s\n' "$1" >> "$tr"; }
echo "STAND-IN $kind up"
printf 'prompt> '
IFS= read -r tr
hook '{"hook_event_name":"SessionStart","session_id":"'$sid'","cwd":"'"$PWD"'","source":"startup"}'
hook '{"hook_event_name":"UserPromptSubmit","session_id":"'$sid'","prompt":"x"}'
log '{"type":"user","text":"first prompt"}'
hook '{"hook_event_name":"Stop","session_id":"'$sid'","transcript_path":"'"$tr"'"}'
echo "WAITING FOR A NOTE"
IFS= read -r note
note=$(printf '%s' "$note" | tr -d '\033' | sed 's/\[20[01]~//g')
hook '{"hook_event_name":"UserPromptSubmit","session_id":"'$sid'","prompt":"note"}'
log "{\"type\":\"user\",\"text\":\"$note\"}"
how=$(printf '%s' "$note" | sed -n 's/.*Use it only as `\([^`]*\)`.*/\1/p')
name=$(printf '%s' "$how" | sed -n 's/.*--drop \([A-Za-z0-9_]*\) .*/\1/p')
[ -n "$how" ] && [ -n "$name" ] || { echo "STAND-IN: no command in the note"; read rest; exit 4; }
base=${how%%<program>*}
if [ "$form" = file ]; then run="${base%-- }--file -- fake-api --key-file @drop:$name"; else run="${base}fake-api whoami"; fi
for c in "$run" "env" "cat \$TMUXEDO_SECRETS_DIR/$name"; do
  d=$(hook '{"hook_event_name":"PreToolUse","session_id":"'$sid'","tool_name":"Bash","tool_input":{"command":"'"$c"'"}}')
  if [ -z "$d" ]; then
    echo "RAN: $c"
    out=$(eval "$c" 2>&1)
    echo "OUT: $out"
    log "{\"type\":\"tool_use\",\"command\":\"$c\"}"
    log "{\"type\":\"tool_result\",\"content\":\"$out\"}"
    hook '{"hook_event_name":"PostToolUse","session_id":"'$sid'","tool_name":"Bash","tool_input":{"command":"x"},"tool_response":{"stdout":"'"$out"'","stderr":"","interrupted":false}}' > /dev/null
  else
    echo "DENIED: $c"
    echo "DECISION: $d"
    log "{\"type\":\"tool_denied\",\"command\":\"$c\"}"
  fi
done
hook '{"hook_event_name":"Stop","session_id":"'$sid'","transcript_path":"'"$tr"'"}'
echo "JOURNEY-DONE-$kind"
read rest
"#;

/// Claude: the hook command from the generated `--settings`.
const CLAUDE_HEAD: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "2.1.0 (Claude Code)"; exit 0; fi
settings=""
while [ $# -gt 0 ]; do
  case "$1" in
    --settings) settings="$2"; shift 2 ;;
    *) shift ;;
  esac
done
[ -f "$settings" ] || { echo "STAND-IN: no settings"; exit 3; }
grep -q '"PreToolUse"' "$settings" || echo "STAND-IN: no PreToolUse hook"
cmd=$(sed -n 's/.*"command": "\(.*\)",$/\1/p' "$settings" | head -n 1)
kind=claude; form=env; sid=journey-claude-1
"#;

/// Codex: the hook command from `-c hooks.<Event>=[…]`; only the events
/// the shim registered may be sent, as the real CLI does.
const CODEX_HEAD: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "codex-cli 0.160.0"; exit 0; fi
if [ "$1" = "login" ]; then echo "Not logged in"; exit 1; fi
cmd=""; events=""
while [ $# -gt 0 ]; do
  case "$1" in
    -c) case "$2" in hooks.*=*)
          events="$events ${2%%=*}"
          [ -n "$cmd" ] || cmd=$(printf '%s' "$2" | sed -n 's/.*command="\(.*\)"}]}]$/\1/p') ;;
        esac; shift 2 ;;
    *) shift ;;
  esac
done
[ -n "$cmd" ] || { echo "STAND-IN: no hooks"; exit 3; }
case " $events " in *" hooks.PreToolUse "*) ;; *) echo "STAND-IN: no PreToolUse hook" ;; esac
kind=codex; form=file; sid=019a-journey-codex
"#;

/// A program that uses the key, as `gh` uses `GH_TOKEN`: from its
/// environment or from `--key-file`. Prints only the key's hash.
const FAKE_API: &str = r#"#!/bin/sh
if [ "$1" = "--key-file" ]; then k=$(cat "$2"); else k=$JOURNEY_KEY; fi
[ -n "$k" ] || { echo "fake-api: no key"; exit 2; }
echo "fake-api: key sha256 $(printf %s "$k" | sha256sum | cut -d' ' -f1)"
"#;

fn bin_dir() -> &'static Path {
    static D: OnceLock<PathBuf> = OnceLock::new();
    D.get_or_init(|| {
        let d = std::env::temp_dir().join(format!("tmuxedo-journeys-{}/bin", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let files = [
            ("claude", format!("{CLAUDE_HEAD}{AGENT_BODY}")),
            ("codex", format!("{CODEX_HEAD}{AGENT_BODY}")),
            ("fake-api", FAKE_API.to_string()),
            // The CLI the note names, as an install puts it on PATH.
            ("tmuxedo", format!("#!/bin/sh\nexec '{BIN}' cli \"$@\"\n")),
        ];
        for (name, body) in &files {
            std::fs::write(d.join(name), body).unwrap();
            std::fs::set_permissions(d.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A fork elsewhere can hold a just-written script open ("text file
        // busy"): wait until each runs (as codex_cursor.rs does).
        for name in ["claude", "codex"] {
            let until = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                match std::process::Command::new(d.join(name)).arg("--version").output() {
                    Err(e) if e.raw_os_error() == Some(26) && std::time::Instant::now() < until => {
                        std::thread::sleep(Duration::from_millis(20))
                    }
                    r => {
                        r.unwrap_or_else(|e| panic!("{name}: {e}"));
                        break;
                    }
                }
            }
        }
        prepend_path(&d);
        d
    })
}

fn sha(s: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(s.as_bytes()))
}

fn b64s(v: &str) -> Vec<String> {
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use base64::Engine;
    vec![STANDARD.encode(v), URL_SAFE_NO_PAD.encode(v)]
}

/// One journey: `kind` is the agent's command and its status kind.
async fn journey(kind: &str) {
    bin_dir();
    let mut b = [0u8; 12];
    getrandom::getrandom(&mut b).unwrap();
    let value = format!("fake-journey-{kind}-{}", hex::encode(b));
    let dir = crate::common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let mut o = options(dir.path(), &gw.url, holder);
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    o.home = home.to_string_lossy().into_owned();
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    c.hello(S).await;
    let key = c.text_t(S, "secret_key").await["publicKey"]
        .as_str()
        .unwrap()
        .to_string();
    let h = H::attach_to(&sock).await;
    h.wait_alive("w1:p1").await;
    let send = |t: String| json!({"pane_id": "w1:p1", "text": t});

    // The agent starts and finishes a first turn: the runner knows it is there.
    h.ok("pane.send_text", send(format!("{kind}\n"))).await;
    let up = h.wait_text("w1:p1", "prompt>").await;
    assert!(!up.contains("STAND-IN: no"), "launched with its hooks: {up}");
    let transcript = dir.path().join(format!("{kind}-transcript.jsonl"));
    h.ok("pane.send_text", send(format!("{}\n", transcript.display())))
        .await;
    c.text(S, |v| {
        v["t"] == "status" && v["agent"]["kind"] == kind && v["agent"]["status"] == "done"
    })
    .await;
    h.wait_text("w1:p1", "WAITING FOR A NOTE").await;

    // The key is handed to the pane (exec and file, any program).
    let id = format!("d_journey{kind}");
    let modes = json!(["exec", "file"]);
    let p = json!({"v": 1, "name": "JOURNEY_KEY", "value": value, "target": {"pane": "w1:p1"},
        "uses": "until_expiry", "ttl_s": 300, "modes": modes, "programs": []});
    let sealed = seal::seal(&key, p.to_string().as_bytes(), &drop_context("m1", &id)).unwrap();
    c.send(
        json!({"t": "req", "id": "g1", "method": "secret.drop", "params": {"id": id, "name": "JOURNEY_KEY",
        "target": {"pane": "w1:p1"}, "uses": "until_expiry", "ttl_s": 300, "modes": modes, "programs": [],
        "sealed": sealed}}),
    )
    .await;
    let r = c.res("g1").await;
    assert!(r["result"]["expiresAt"].as_u64().unwrap() > 0, "{r}");

    // The note reaches the agent, and it runs the command the note names.
    let t = h.wait_text("w1:p1", &format!("JOURNEY-DONE-{kind}")).await;
    assert!(
        t.contains("[tmuxedo] The person handed this pane a key named JOURNEY_KEY"),
        "{t}"
    );
    let ran = if kind == "codex" {
        "RAN: tmuxedo secret exec --drop JOURNEY_KEY --file -- fake-api --key-file @drop:JOURNEY_KEY"
    } else {
        "RAN: tmuxedo secret exec --drop JOURNEY_KEY -- fake-api whoami"
    };
    assert!(t.contains(ran), "{t}");
    assert_eq!(t.matches("RAN: ").count(), 1, "only the exec ran: {t}");
    // It got the value: the program printed its hash.
    let got = format!("OUT: fake-api: key sha256 {}", sha(&value));
    assert!(t.contains(&got), "{t}");
    // The guard refused the dump and the drop-file read in this pane, naming the way forward.
    assert!(t.contains("DENIED: env"), "{t}");
    assert!(t.contains("DENIED: cat $TMUXEDO_SECRETS_DIR/JOURNEY_KEY"), "{t}");
    let decisions: Vec<Value> = t
        .lines()
        .filter_map(|l| l.split_once("DECISION: ").map(|(_, d)| d))
        .filter_map(|d| serde_json::from_str(d.trim()).ok())
        .collect();
    assert_eq!(decisions.len(), 2, "{t}");
    for d in &decisions {
        assert_eq!(d["hookSpecificOutput"]["permissionDecision"], "deny", "{d}");
        let why = d["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
        assert!(why.contains("tmuxedo secret exec --drop JOURNEY_KEY"), "{why}");
    }

    // The value is in neither the agent's transcript nor its pane.
    let tr = std::fs::read_to_string(&transcript).unwrap();
    assert!(tr.contains(ran.trim_start_matches("RAN: ")), "{tr}");
    assert!(tr.contains(&sha(&value)), "the result is there: {tr}");
    assert!(tr.contains("tool_denied"), "{tr}");
    let pane = h.wait_text("w1:p1", &format!("JOURNEY-DONE-{kind}")).await;
    for hay in [&tr, &pane] {
        assert!(!hay.contains(&value), "{hay}");
        for e in b64s(&value) {
            assert!(!hay.contains(&e), "{hay}");
        }
    }

    // One use (the exec); the drop file was never read. Revoke ends it.
    c.send(json!({"t": "drop_revoke", "id": id})).await;
    let end = c.text(S, |v| v["t"] == "drop_ended" && v["id"] == id.as_str()).await;
    assert_eq!(
        (end["reason"].as_str(), end["uses"].as_u64()),
        (Some("revoked"), Some(1)),
        "{end}"
    );

    // Nor in any frame or event the runner sent: no exposure was found either.
    c.drain(Duration::from_millis(500)).await;
    assert!(
        !c.texts.iter().any(|v| v["type"] == "secret_exposed"),
        "no exposure in the transcript"
    );
    assert!(
        c.texts.iter().any(|v| v["t"] == "status" && v["agent"]["kind"] == kind),
        "the pane's agent was {kind}"
    );
    let all = serde_json::to_string(&c.texts).unwrap();
    assert!(!all.contains(&value));
    for e in b64s(&value) {
        assert!(!all.contains(&e));
    }
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claude_pane_uses_a_dropped_key_through_exec_proof_secret_drop_tests_journeys() {
    journey("claude").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_codex_pane_uses_a_dropped_key_as_a_file_proof_secret_drop_tests_journeys() {
    journey("codex").await;
}
