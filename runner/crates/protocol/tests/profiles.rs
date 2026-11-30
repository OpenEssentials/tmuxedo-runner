//! Setup profiles against packages/protocol/fixtures/profiles.json (the
//! TypeScript side checks the same file in test/profiles.test.ts).

use serde_json::{json, Value};
use tmuxedo_protocol::frames::{parse_gateway, GatewayFrame, Parsed};
use tmuxedo_protocol::profiles::{parse_profile, status_frame, State, Step, StepResult};

fn fx() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../packages/protocol/fixtures/profiles.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn frames_parse_as_the_fixture_says() {
    for case in fx()["frames"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let fields = match parse_gateway(&case["frame"].to_string()) {
            Parsed::Frame(GatewayFrame::Profile { fields }) => Value::Object(fields),
            _ => panic!("{name}: not a profile frame"),
        };
        let got = parse_profile(&fields).map(|p| {
            json!({
                "plugins": p.plugins,
                "env": p.env,
                "scripts": p.scripts.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
                "locked": p.locked,
                "secrets": p.secrets,
            })
        });
        assert_eq!(got.unwrap_or(Value::Null), case["runner"], "{name}");
    }
}

#[test]
fn the_runner_sends_the_fixture_status() {
    let case = &fx()["statuses"][0];
    let raw = &case["raw"];
    let steps: Vec<Step> = raw["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            let r = match s["result"].as_str().unwrap() {
                "ok" => StepResult::Ok,
                "changed" => StepResult::Changed,
                "failed" => StepResult::Failed,
                _ => StepResult::Skipped,
            };
            let mut st = Step::new(s["entry"].as_str().unwrap(), r);
            st.ms = s["ms"].as_u64().unwrap();
            match s["error"].as_str() {
                Some(e) => st.because(e),
                None => st,
            }
        })
        .collect();
    assert_eq!(State::of(&steps), State::Partial);
    let f = status_frame(
        raw["hash"].as_str().unwrap(),
        State::of(&steps),
        &steps,
        raw["at"].as_u64().unwrap(),
    );
    assert_eq!(&f, raw);
}

#[test]
fn the_runner_sends_the_fixture_drift_status_and_logs_proof_setup_profiles_status() {
    use tmuxedo_protocol::profiles::{log_frames, status_frame_drift, Drift};
    let fx = fx();
    let case = fx["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "drift")
        .unwrap();
    let raw = &case["raw"];
    let steps = vec![Step::new("plugins.claude", StepResult::Ok), {
        let mut s = Step::new("scripts.hello", StepResult::Changed);
        s.ms = 1200;
        s
    }];
    let drift: Vec<Drift> = raw["drift"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| Drift::new(d["entry"].as_str().unwrap(), d["detail"].as_str().unwrap()))
        .collect();
    let f = status_frame_drift(
        raw["hash"].as_str().unwrap(),
        State::Drift,
        &steps,
        &drift,
        1764000000000,
    );
    assert_eq!(&f, raw);
    assert!(
        status_frame_drift(raw["hash"].as_str().unwrap(), State::Applied, &steps, &[], 1)
            .get("drift")
            .is_none()
    );

    for c in fx["logs"].as_array().unwrap() {
        let got = log_frames(
            c["hash"].as_str().unwrap(),
            c["scriptId"].as_str().unwrap(),
            c["runId"].as_str().unwrap(),
            c["log"].as_str().unwrap(),
            c["exitCode"].as_i64().map(|x| x as i32),
            c["startedAt"].as_u64().unwrap(),
            c["endedAt"].as_u64().unwrap(),
        );
        assert_eq!(Value::Array(got), c["frames"], "{}", c["name"]);
    }
}

#[test]
fn log_frames_cut_on_char_boundaries_at_16_kib() {
    use tmuxedo_protocol::profiles::{log_frames, LOG_CHUNK};
    let text = "é".repeat(LOG_CHUNK); // 2 bytes each: 32 KiB
    let frames = log_frames(&"a".repeat(64), "s", "r", &text, Some(1), 1, 2);
    assert_eq!(frames.len(), 2);
    let joined: String = frames.iter().map(|f| f["chunk"].as_str().unwrap()).collect();
    assert_eq!(joined, text);
    assert!(frames.iter().all(|f| f["chunk"].as_str().unwrap().len() <= LOG_CHUNK));
    assert!(frames[0].get("end").is_none());
    assert_eq!(frames[1]["seq"], 1);
    assert_eq!(frames[1]["end"]["exitCode"], 1);
}
