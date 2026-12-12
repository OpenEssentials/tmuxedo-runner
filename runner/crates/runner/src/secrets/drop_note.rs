//! What the agent is told about a dropped key (docs/design/secret-drop.md §2
//! "Tell", §14): the note injected into the pane or chat, and the rows of
//! `tmuxedo secret list`. Built from the policy alone, so it can never hold
//! the value: the name, how to use it, the time left, the uses and the
//! allowed programs. Text that came from the giver (program names) is cleaned
//! of control characters, so it cannot end a bracketed paste or move the
//! cursor in a pane.

use serde_json::{json, Value};
use std::time::Duration;
use tmuxedo_protocol::drop::{Policy, Target, Uses};

/// Time left in words: "45 s", "4 min 12 s", "1 h 5 min".
pub fn left(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 && s % 60 == 0 => format!("{} min", s / 60),
        s if s < 3600 => format!("{} min {} s", s / 60, s % 60),
        s if (s % 3600) / 60 == 0 => format!("{} h", s / 3600),
        s => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

/// Giver-chosen text as one line of printable characters.
fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// How to use drop `name` (one command line).
pub fn how(name: &str) -> String {
    format!("tmuxedo secret exec --drop {name} -- <program> <args>")
}

fn uses_words(p: &Policy) -> &'static str {
    match p.uses {
        Uses::Once => "one program start",
        Uses::UntilExpiry => "any number of program starts",
    }
}

fn programs_words(p: &Policy) -> String {
    if p.programs.is_empty() {
        "any program".into()
    } else {
        p.programs.iter().map(|x| clean(x)).collect::<Vec<_>>().join(", ")
    }
}

/// The note for a live drop with `left` to go. One line (a pane submits it
/// with Enter), never the value.
pub fn note(p: &Policy, left_for: Duration) -> String {
    let name = &p.name;
    format!(
        "[tmuxedo] The person handed this {kind} a key named {name} for the next {t} ({uses}; {progs}). \
         You never see its value: do not try to print, read or store it. Use it only as `{how}`, which starts \
         that program with {name} in its environment. `tmuxedo secret list` shows the time left. When it has \
         expired or been used, ask the person for a new one. No reply is needed to this note.",
        kind = p.target.kind(),
        t = left(left_for),
        uses = uses_words(p),
        progs = programs_words(p),
        how = how(name),
    )
}

/// One `secret.list` row for a live drop (never the value).
pub fn row(p: &Policy, uses: u32, left_for: Duration, expires_at_ms: u64) -> Value {
    json!({
        "name": p.name,
        "target": {"kind": p.target.kind(), "id": p.target.id()},
        "uses": p.uses.as_str(),
        "used": uses,
        "programs": p.programs.iter().map(|x| clean(x)).collect::<Vec<_>>(),
        "expiresAt": expires_at_ms,
        "leftS": left_for.as_secs(),
        "use": how(&p.name),
    })
}

/// Whether a caller in `at` (None: outside any pane or chat) sees the drop for `t`.
pub fn visible(at: Option<&Target>, t: &Target) -> bool {
    at.is_none_or(|a| a == t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(uses: Uses, programs: &[&str]) -> Policy {
        Policy {
            name: "GITHUB_TOKEN".into(),
            target: Target::Pane("w1:p2".into()),
            ttl_s: 300,
            uses,
            file: false,
            programs: programs.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn left_reads_as_words() {
        assert_eq!(left(Duration::from_secs(45)), "45 s");
        assert_eq!(left(Duration::from_secs(300)), "5 min");
        assert_eq!(left(Duration::from_secs(252)), "4 min 12 s");
        assert_eq!(left(Duration::from_secs(3600)), "1 h");
        assert_eq!(left(Duration::from_secs(3900)), "1 h 5 min");
    }

    #[test]
    fn the_note_has_the_name_use_and_time_left_on_one_line_proof_secret_drop_tell() {
        let n = note(&policy(Uses::Once, &["gh"]), Duration::from_secs(300));
        assert!(n.contains("a key named GITHUB_TOKEN for the next 5 min"), "{n}");
        assert!(
            n.contains("`tmuxedo secret exec --drop GITHUB_TOKEN -- <program> <args>`"),
            "{n}"
        );
        assert!(n.contains("one program start; gh"), "{n}");
        assert!(n.contains("this pane"), "{n}");
        assert!(!n.contains('\n') && !n.contains('\r'), "one line: {n}");
        let any = note(&policy(Uses::UntilExpiry, &[]), Duration::from_secs(61));
        assert!(
            any.contains("for the next 1 min 1 s (any number of program starts; any program)"),
            "{any}"
        );
    }

    #[test]
    fn giver_text_cannot_break_out_of_a_paste() {
        let n = note(&policy(Uses::Once, &["gh\x1b[201~\rrm -rf ~"]), Duration::from_secs(60));
        assert!(!n.chars().any(char::is_control), "{n:?}");
        let r = row(&policy(Uses::Once, &["a\nb"]), 0, Duration::from_secs(1), 1);
        assert_eq!(r["programs"][0], "a?b");
    }

    #[test]
    fn a_row_has_the_countdown_and_no_value() {
        let r = row(&policy(Uses::Once, &[]), 0, Duration::from_secs(250), 1_000);
        assert_eq!(r["name"], "GITHUB_TOKEN");
        assert_eq!(r["target"], json!({"kind": "pane", "id": "w1:p2"}));
        assert_eq!(r["uses"], "once");
        assert_eq!(r["leftS"], 250);
        assert_eq!(r["expiresAt"], 1_000);
        assert!(r.get("value").is_none());
    }

    #[test]
    fn a_pane_sees_only_its_own_drops() {
        let a = Target::Pane("a".into());
        let b = Target::Chat("bbbbbbbbbb".into());
        assert!(visible(Some(&a), &a));
        assert!(!visible(Some(&a), &b));
        assert!(visible(None, &b));
    }
}
