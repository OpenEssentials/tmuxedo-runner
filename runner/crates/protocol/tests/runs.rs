//! The `run` frame against packages/protocol/fixtures/workflow-run.json (the
//! TypeScript side checks the same file in test/workflow-run.test.ts).

use serde_json::Value;
use tmuxedo_protocol::frames::RunnerFrame;

fn fx() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../packages/protocol/fixtures/workflow-run.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn run_frames_serialise_as_the_fixture_says() {
    let f = fx();
    for (name, want) in f["frames"]["valid"].as_object().unwrap() {
        let parsed: RunnerFrame = serde_json::from_value(want.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(matches!(parsed, RunnerFrame::Run(_)), "{name}");
        let back: Value = serde_json::from_str(&parsed.to_json()).unwrap();
        assert_eq!(&back, want, "{name}");
    }
}
