//! Phase 18c "test first": what `pane.read` / `agent.read` (the same reader,
//! `read_result`) gives another agent for (1) a full-screen agent idle on the
//! alternate screen and (2) long lines soft-wrapped by the pane width.
//!
//! These pin today's behaviour; docs/protocol.md "Reading a pane" says what
//! it means for an agent reading another.

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]

mod common;

use common::H;
use serde_json::{json, Value};

async fn read(h: &H, source: &str) -> String {
    let r: Value = h
        .ok(
            "pane.read",
            json!({"pane_id": "w1:p1", "source": source, "lines": 2000}),
        )
        .await;
    r["read"]["text"].as_str().unwrap().to_string()
}

/// A full-screen program (as Claude Code's fullscreen mode is) on the alternate screen
/// keeps only its viewport there: what scrolled off the alternate screen is gone from
/// the terminal; main-screen lines already in history stay readable in `recent`,
/// the rows still on the hidden main screen do not.
/// So the screen is never the full transcript of such an agent; the agent's own
/// transcript (a structured chat's `chat.read`) is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alternate_screen_read_holds_the_viewport_not_the_transcript() {
    let h = H::start().await;
    // Lines before the full-screen program, then 60 lines on a 24-row alternate screen,
    // and the program stays there (idle) while it is read.
    let script = h.dir.path().join("fullscreen.sh");
    std::fs::write(
        &script,
        "i=1; while [ $i -le 40 ]; do echo BEFORE-$i; i=$((i+1)); done\n\
         printf '\\033[?1049h\\033[H'\n\
         i=1; while [ $i -le 60 ]; do echo TUI-$i; i=$((i+1)); done\n\
         printf 'IDLE-PROMPT'\n\
         sleep 30\n",
    )
    .unwrap();
    h.ok(
        "pane.send_text",
        json!({"pane_id": "w1:p1", "text": format!("sh {}\n", script.display())}),
    )
    .await;
    h.wait_text("w1:p1", "IDLE-PROMPT").await;

    let visible = read(&h, "visible").await;
    assert!(
        visible.contains("TUI-60") && visible.contains("IDLE-PROMPT"),
        "{visible}"
    );
    assert!(!visible.contains("BEFORE-1"), "the main screen is hidden: {visible}");

    for source in ["recent", "recent_unwrapped"] {
        let t = read(&h, source).await;
        // The viewport is there.
        assert!(t.contains("TUI-60") && t.contains("IDLE-PROMPT"), "{source}: {t}");
        // What scrolled off the alternate screen is not kept anywhere.
        assert!(
            !t.lines().any(|l| l.trim() == "TUI-1"),
            "{source}: alternate-screen lines that scrolled off are not kept: {t}"
        );
        // Main-screen lines that had scrolled into history are still read; the
        // ones left on the (now hidden) main screen are not, until the program exits.
        assert!(
            t.lines().any(|l| l.trim() == "BEFORE-1"),
            "{source}: main-screen history stays readable: {t}"
        );
        assert!(
            !t.lines().any(|l| l.trim() == "BEFORE-40"),
            "{source}: the hidden main screen is not read: {t}"
        );
    }
}

/// A line longer than the pane is three rows in `recent` and one line in
/// `recent_unwrapped`: the clean unwrapped read already exists (`--source recent-unwrapped`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recent_unwrapped_joins_soft_wrapped_rows() {
    let h = H::start().await;
    // 200 characters on an 80-column pane, built by the shell so the typed command is short.
    h.ok(
        "pane.send_text",
        json!({"pane_id": "w1:p1", "text": "s=WRAP; i=0; while [ $i -lt 49 ]; do s=${s}abcd; i=$((i+1)); done; echo $s; echo DONE-$((40+2))\n"}),
    )
    .await;
    h.wait_text("w1:p1", "DONE-42").await;
    let want = format!("WRAP{}", "abcd".repeat(49));
    assert_eq!(want.len(), 200);

    let wrapped = read(&h, "recent").await;
    assert!(
        !wrapped.lines().any(|l| l.trim_end() == want),
        "recent keeps screen rows: {wrapped}"
    );
    assert!(
        wrapped.lines().any(|l| l.trim_end() == &want[..80]),
        "the first row is cut at the pane width: {wrapped}"
    );

    let unwrapped = read(&h, "recent_unwrapped").await;
    assert!(
        unwrapped.lines().any(|l| l.trim_end() == want),
        "recent_unwrapped gives the whole line: {unwrapped}"
    );
}

/// The fix for the alternate screen: source `transcript` reads the agent's own
/// transcript file (the one its hooks or `pane.report_agent_session` named), so the
/// whole conversation of an idle full-screen agent is readable, prompts and answers
/// alike, masked and without control sequences; `lines` keeps the newest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcript_source_reads_the_whole_conversation_of_a_full_screen_agent() {
    let h = H::start().await;
    let dir = h.dir.path().join("claude").join("projects").join("-w");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s-alt.jsonl");
    let mut lines = vec![];
    for i in 1..=60 {
        lines.push(json!({"type": "user", "message": {"role": "user", "content": format!("ask-{i}")}}).to_string());
        lines.push(
            json!({"type": "assistant", "message": {"id": format!("m{i}"), "content": [{"type": "text", "text": format!("ANSWER-{i}")}]}})
                .to_string(),
        );
    }
    // A secret shape and a control sequence in what the agent said.
    lines.push(
        json!({"type": "assistant", "message": {"id": "m-last", "content": [{"type": "text",
            "text": "key ghp_abcdefghijklmnopqrstuvwxyz0123456789 \u{1b}]0;title\u{7}done"}]}})
        .to_string(),
    );
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();

    // The agent is full-screen and idle: its screen shows only the end.
    let script = h.dir.path().join("fullscreen.sh");
    std::fs::write(
        &script,
        "printf '\\033[?1049h\\033[H'\n\
         i=1; while [ $i -le 60 ]; do echo ANSWER-$i; i=$((i+1)); done\n\
         printf 'IDLE-PROMPT'\n\
         sleep 30\n",
    )
    .unwrap();
    h.ok(
        "pane.send_text",
        json!({"pane_id": "w1:p1", "text": format!("sh {}\n", script.display())}),
    )
    .await;
    h.wait_text("w1:p1", "IDLE-PROMPT").await;

    // No transcript reported yet: a clear refusal, not a silently empty read.
    let e = h
        .fails("pane.read", json!({"pane_id": "w1:p1", "source": "transcript"}))
        .await;
    assert_eq!(e["code"], "not_supported", "{e}");

    h.ok(
        "pane.report_agent_session",
        json!({"pane_id": "w1:p1", "source": "test", "agent": "claude",
               "agent_session_id": "s-alt", "agent_session_path": path.to_str().unwrap()}),
    )
    .await;

    let t = read(&h, "transcript").await;
    for want in ["> ask-1", "ANSWER-1", "> ask-60", "ANSWER-60"] {
        assert!(t.lines().any(|l| l == want), "{want}: {t}");
    }
    assert!(!t.contains("ghp_abcdef"), "masked: {t}");
    assert!(!t.contains('\u{1b}') && t.contains("done"), "controls stripped: {t}");

    // agent.read gives the same, and `lines` keeps the newest.
    let r: Value = h
        .ok(
            "agent.read",
            json!({"target": "w1:p1", "source": "transcript", "lines": 3}),
        )
        .await;
    let tail = r["read"]["text"].as_str().unwrap();
    assert_eq!(r["read"]["source"], "transcript");
    assert_eq!(r["read"]["truncated"], true);
    assert_eq!(tail.lines().count(), 3, "{tail}");
    assert!(tail.starts_with("> ask-60\nANSWER-60\n"), "{tail}");

    // A path that is not that session's transcript is never read.
    let other = dir.join("s-other.jsonl");
    std::fs::copy(&path, &other).unwrap();
    h.ok(
        "pane.report_agent_session",
        json!({"pane_id": "w1:p1", "source": "test", "agent": "claude",
               "agent_session_id": "s-alt", "agent_session_path": other.to_str().unwrap()}),
    )
    .await;
    let e = h
        .fails("pane.read", json!({"pane_id": "w1:p1", "source": "transcript"}))
        .await;
    assert_eq!(e["code"], "not_supported", "{e}");
}
