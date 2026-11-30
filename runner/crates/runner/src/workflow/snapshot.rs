//! What a run keeps of the roles and the team it started with (D-26,
//! docs/design/agent-team-builder.md §6): editing a role during a run changes
//! nothing in it. The engine stores this in the run record (crate::workflow::run)
//! and starts every step's agent from it.

use std::collections::BTreeSet;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tmuxedo_protocol::role_set::RoleSetEntry;
use tmuxedo_schema::workflow::Workflow;

/// A role a run can't snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gap {
    Missing { id: String },
    Pinned { id: String, wanted: u64, have: u64 },
}

/// The ids a team reaches: each step's role, its helpers, and theirs. A step's
/// `subagents` replaces its role's `delegates`, so the role's own are followed
/// only when the step has no list.
fn reached(wf: &Workflow, roles: &[&RoleSetEntry]) -> BTreeSet<String> {
    let find = |id: &str| roles.iter().find(|e| e.role.id == id);
    let mut seen = BTreeSet::new();
    let mut helpers: Vec<String> = Vec::new();
    for step in &wf.steps {
        let own = step.role.as_ref().map(|r| r.id.as_str());
        seen.extend(own.map(str::to_string));
        match &step.subagents {
            Some(list) => helpers.extend(list.iter().cloned()),
            None => helpers.extend(own.and_then(find).iter().flat_map(|e| e.role.delegates.iter().cloned())),
        }
    }
    let mut followed = BTreeSet::new();
    while let Some(id) = helpers.pop() {
        if !followed.insert(id.clone()) {
            continue;
        }
        helpers.extend(find(&id).iter().flat_map(|e| e.role.delegates.iter().cloned()));
        seen.insert(id);
    }
    seen
}

/// `{team: {name, hash}, roles: [{id, ref, version, hash, builtin, role}]}`,
/// each `role` the whole document, sorted by id. All or nothing: a run must not
/// start with a role it can't keep.
pub fn snapshot(wf: &Workflow, text: &str, roles: &[&RoleSetEntry]) -> Result<Value, Vec<Gap>> {
    let mut gaps = Vec::new();
    let mut out = Vec::new();
    for id in reached(wf, roles) {
        match roles.iter().find(|e| e.role.id == id) {
            Some(e) => {
                let doc: Value = serde_json::from_str(&e.role.canonical()).unwrap_or(Value::Null);
                out.push(json!({
                    "id": e.role.id,
                    "ref": e.r#ref,
                    "version": e.version,
                    "hash": e.hash,
                    "builtin": e.builtin,
                    "role": doc,
                }));
            }
            None => gaps.push(Gap::Missing { id }),
        }
    }
    for step in &wf.steps {
        let Some(r) = &step.role else { continue };
        let (Some(wanted), Some(e)) = (r.version, roles.iter().find(|e| e.role.id == r.id)) else {
            continue;
        };
        if wanted != e.version {
            gaps.push(Gap::Pinned {
                id: r.id.clone(),
                wanted,
                have: e.version,
            });
        }
    }
    if !gaps.is_empty() {
        return Err(gaps);
    }
    Ok(json!({
        "team": { "name": wf.name, "hash": hex::encode(Sha256::digest(text.as_bytes())) },
        "roles": out,
    }))
}

/// The `roles` of a dry run's answer: the versions a run would snapshot now,
/// without the documents. Roles it can't find are the checks' to report.
pub fn versions(wf: &Workflow, roles: &[&RoleSetEntry]) -> Vec<Value> {
    reached(wf, roles)
        .into_iter()
        .filter_map(|id| roles.iter().find(|e| e.role.id == id))
        .map(|e| json!({ "id": e.role.id, "ref": e.r#ref, "version": e.version, "hash": e.hash }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmuxedo_protocol::role_set::parse_role_set;
    use tmuxedo_protocol::roles::parse_role;
    use tmuxedo_schema::workflow::parse;

    fn set(version: u64, instructions: &str) -> tmuxedo_protocol::role_set::RoleSet {
        let role = |id: &str, delegates: Value, text: &str| {
            json!({
                "ref": format!("r-{id}"), "version": version, "hash": "a".repeat(64),
                "role": { "schema": 1, "id": id, "name": id, "purpose": "p", "instructions": text, "delegates": delegates },
            })
        };
        parse_role_set(&json!({
            "v": 1,
            "roles": [
                role("builder", json!(["tester"]), instructions),
                role("tester", json!(["explorer"]), "test"),
                role("explorer", json!([]), "look"),
                role("unused", json!([]), "no"),
            ],
            "machine": ["r-builder", "r-tester", "r-explorer", "r-unused"],
            "projects": {},
        }))
        .expect("a role set")
    }

    fn team(text: &str) -> Workflow {
        let p = parse(text);
        p.workflow.unwrap_or_else(|| panic!("{:?}", p.problems))
    }

    const TEAM: &str = "schema = 1\nname = \"t\"\n[[step]]\nid = \"build\"\nrole = \"builder\"\nprompt = \"x\"\n";

    #[test]
    fn it_keeps_every_role_the_team_reaches_and_no_other() {
        let s = set(4, "first");
        let wf = team(TEAM);
        let snap = snapshot(&wf, TEAM, &s.effective(None)).unwrap();
        let ids: Vec<&str> = snap["roles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["builder", "explorer", "tester"]);
        assert_eq!(snap["roles"][0]["version"], 4);
        assert_eq!(snap["team"]["name"], "t");
        assert_eq!(snap["team"]["hash"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn a_snapshot_taken_before_an_edit_keeps_the_old_role_whole() {
        let wf = team(TEAM);
        let old = set(4, "first");
        let snap = snapshot(&wf, TEAM, &old.effective(None)).unwrap();
        let new = set(5, "changed");
        let later = snapshot(&wf, TEAM, &new.effective(None)).unwrap();
        assert_eq!(snap["roles"][0]["version"], 4);
        assert_eq!(later["roles"][0]["version"], 5);
        let kept = parse_role(&snap["roles"][0]["role"]).expect("the document is a role");
        assert_eq!(kept.instructions, "first");
    }

    #[test]
    fn a_step_list_of_helpers_replaces_the_roles_own() {
        let text =
            "schema = 1\nname = \"t\"\n[[step]]\nid = \"bb\"\nrole = \"builder\"\nsubagents = []\nprompt = \"x\"\n";
        let s = set(1, "x");
        let snap = snapshot(&team(text), text, &s.effective(None)).unwrap();
        assert_eq!(snap["roles"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_role_it_can_not_keep_stops_the_snapshot() {
        let s = set(4, "x");
        let missing = "schema = 1\nname = \"t\"\n[[step]]\nid = \"bb\"\nrole = \"gone\"\nprompt = \"x\"\n";
        assert_eq!(
            snapshot(&team(missing), missing, &s.effective(None)).unwrap_err(),
            [Gap::Missing { id: "gone".into() }]
        );
        let pinned = "schema = 1\nname = \"t\"\n[[step]]\nid = \"bb\"\nrole = \"builder@3\"\nprompt = \"x\"\n";
        assert_eq!(
            snapshot(&team(pinned), pinned, &s.effective(None)).unwrap_err(),
            [Gap::Pinned {
                id: "builder".into(),
                wanted: 3,
                have: 4
            }]
        );
    }
}
