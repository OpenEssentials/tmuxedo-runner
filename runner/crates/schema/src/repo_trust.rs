//! Trust for teams and roles found in a repository (D-27,
//! docs/design/agent-team-builder.md §6.2).
//!
//! A team file in `.tmuxedo/teams/` (or `.tmuxedo/workflows/`) may name roles
//! the same repository defines in `.tmuxedo/roles/<id>.toml`. Each is text
//! someone else committed: instructions, tool access, MCP servers, skills and
//! the names of secrets. So what a person approves is the **closure**: the
//! team file plus every repository role it reaches (a step's role, its
//! helpers, and theirs). Its hash changes when any of them does, and then
//! the team waits for a person again.
//!
//! Secrets are never granted by approving: the closure lists every secret
//! name its roles ask for, and the person grants each one explicitly. A
//! role runs with only the names granted ([`granted_role`]); the rest are
//! withheld, and the dry run says so.
//!
//! Pure, like the rest of this crate: the runner reads the files, this
//! decides what they mean.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tmuxedo_protocol::roles::{parse_role, Role, RoleProblem};
use toml_edit::ImDocument;

use crate::workflow::{item_json, Workflow};

/// Where a repository keeps its roles.
pub const ROLES_DIR: &str = ".tmuxedo/roles";
/// Where a repository keeps its teams (`export` writes here).
pub const TEAMS_DIR: &str = ".tmuxedo/teams";
/// Where teams were kept first; still read.
pub const WORKFLOWS_DIR: &str = ".tmuxedo/workflows";
/// A role file's size limit (16 KiB of instructions and the rest).
pub const MAX_ROLE_FILE_BYTES: usize = 64 * 1024;
/// Role files read from one repository.
pub const MAX_REPO_ROLES: usize = 64;
/// The first line of the text a closure hash is taken over.
const CLOSURE_TAG: &str = "tmuxedo-closure-v1";

/// SHA-256 (hex).
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A role file of a repository, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRole {
    /// Relative to the repository: `.tmuxedo/roles/<id>.toml`.
    pub path: String,
    /// The file as it is, for the review's diff.
    pub text: String,
    pub role: Role,
    /// SHA-256 (hex) of the role's canonical text, as the library hashes a role.
    pub hash: String,
}

/// Read a role file: TOML holding the fields of a role document (§2.1).
/// Strict, as `parse_role` is; the file's name must be its id.
pub fn read_role_file(path: &str, text: &str) -> Result<RepoRole, Vec<RoleProblem>> {
    let one = |m: String| {
        vec![RoleProblem {
            path: String::new(),
            message: m,
        }]
    };
    if text.len() > MAX_ROLE_FILE_BYTES {
        return Err(one(format!(
            "A role file is at most {} KiB.",
            MAX_ROLE_FILE_BYTES / 1024
        )));
    }
    let doc = ImDocument::parse(text).map_err(|e| {
        one(format!(
            "This is not valid TOML: {}.",
            e.message().trim_end_matches('.')
        ))
    })?;
    let role = parse_role(&item_json(doc.as_item()))?;
    let stem = path
        .rsplit('/')
        .next()
        .and_then(|n| n.strip_suffix(".toml"))
        .unwrap_or_default();
    if stem != role.id {
        return Err(vec![RoleProblem {
            path: "id".into(),
            message: format!(
                "A role file is named after its id: this one should be {}.toml.",
                role.id
            ),
        }]);
    }
    Ok(RepoRole {
        path: path.to_string(),
        text: text.to_string(),
        hash: sha256_hex(role.canonical().as_bytes()),
        role,
    })
}

/// What a person approves of a repository's team.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Closure {
    /// What an approval names. A team that reaches no repository role keeps
    /// its file's hash, so an approval given before roles were read stands.
    pub hash: String,
    /// SHA-256 (hex) of the team file's bytes.
    pub team_hash: String,
    /// The repository roles it reaches, by id.
    pub roles: Vec<String>,
    /// Ids it reaches that the person's own library answers (not part of it).
    pub library: Vec<String>,
    /// Ids it reaches that nobody defines.
    pub missing: Vec<String>,
    /// Every secret name its repository roles ask for, with the roles asking.
    pub secrets: BTreeMap<String, Vec<String>>,
}

/// The ids a team reaches: each step's role, its helpers (the step's
/// `subagents`, which replaces its role's `delegates`) and the helpers'
/// helpers, as `find` resolves each id. Sorted. The walk of
/// `snapshot::reached` in the runner, so a closure holds what a run takes.
pub fn reached<'a>(wf: &Workflow, find: impl Fn(&str) -> Option<&'a Role>) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut queue: Vec<String> = Vec::new();
    for step in &wf.steps {
        let own = step.role.as_ref().map(|r| r.id.clone());
        if let Some(id) = &own {
            seen.insert(id.clone());
        }
        match &step.subagents {
            Some(list) => queue.extend(list.iter().cloned()),
            None => queue.extend(
                own.as_deref()
                    .and_then(&find)
                    .iter()
                    .flat_map(|r| r.delegates.iter().cloned()),
            ),
        }
    }
    let mut followed = BTreeSet::new();
    while let Some(id) = queue.pop() {
        if !followed.insert(id.clone()) {
            continue;
        }
        queue.extend(find(&id).iter().flat_map(|r| r.delegates.iter().cloned()));
        seen.insert(id);
    }
    seen
}

/// The closure of a team found in a repository. An id is the repository's
/// role when the repository has one (the team's author defined it), else the
/// person's own from `library`.
pub fn closure(
    wf: &Workflow,
    team_text: &str,
    repo: &BTreeMap<String, RepoRole>,
    library: &BTreeMap<String, Role>,
) -> Closure {
    let find = |id: &str| repo.get(id).map(|r| &r.role).or_else(|| library.get(id));
    let mut out = Closure {
        hash: String::new(),
        team_hash: sha256_hex(team_text.as_bytes()),
        roles: Vec::new(),
        library: Vec::new(),
        missing: Vec::new(),
        secrets: BTreeMap::new(),
    };
    for id in reached(wf, find) {
        if let Some(r) = repo.get(&id) {
            for s in &r.role.secrets {
                out.secrets.entry(s.clone()).or_default().push(id.clone());
            }
            out.roles.push(id);
        } else if library.contains_key(&id) {
            out.library.push(id);
        } else {
            out.missing.push(id);
        }
    }
    out.hash = if out.roles.is_empty() {
        out.team_hash.clone()
    } else {
        let mut text = format!("{CLOSURE_TAG}\nteam {}\n", out.team_hash);
        for id in &out.roles {
            let r = &repo[id];
            text.push_str(&format!("role {id} {} {}\n", r.path, r.hash));
        }
        sha256_hex(text.as_bytes())
    };
    out
}

impl Closure {
    /// A team file that can't be read names no roles: its closure is itself.
    pub fn team_only(team_text: &str) -> Closure {
        let team_hash = sha256_hex(team_text.as_bytes());
        Closure {
            hash: team_hash.clone(),
            team_hash,
            roles: Vec::new(),
            library: Vec::new(),
            missing: Vec::new(),
            secrets: BTreeMap::new(),
        }
    }

    /// Grants that name a secret this closure doesn't ask for (a mistake, or
    /// an attempt to widen what the team gets).
    pub fn unknown_grants<'a>(&self, grants: &'a [String]) -> Vec<&'a str> {
        grants
            .iter()
            .filter(|g| !self.secrets.contains_key(g.as_str()))
            .map(String::as_str)
            .collect()
    }

    /// The secrets asked for and not granted, with the roles asking.
    pub fn withheld(&self, grants: &[String]) -> Vec<(String, Vec<String>)> {
        self.secrets
            .iter()
            .filter(|(s, _)| !grants.iter().any(|g| g == *s))
            .map(|(s, ids)| (s.clone(), ids.clone()))
            .collect()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "hash": self.hash,
            "teamHash": self.team_hash,
            "roles": self.roles,
            "library": self.library,
            "missing": self.missing,
            "secrets": self.secrets.iter().map(|(s, ids)| json!({ "name": s, "roles": ids })).collect::<Vec<_>>(),
        })
    }
}

/// The role as a run gets it: only the secrets granted.
pub fn granted_role(role: &Role, grants: &[String]) -> Role {
    let mut r = role.clone();
    r.secrets.retain(|s| grants.iter().any(|g| g == s));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::parse;

    const TEAM: &str = "schema = 1\nname = \"t\"\n[[step]]\nid = \"build\"\nrole = \"builder\"\nprompt = \"go\"\n[[step]]\nid = \"review\"\nrole = \"reviewer\"\nafter = [\"build\"]\nprompt = \"look\"\n";

    fn role_file(id: &str, extra: &str) -> RepoRole {
        let text = format!("schema = 1\nid = \"{id}\"\nname = \"{id}\"\n{extra}");
        read_role_file(&format!("{ROLES_DIR}/{id}.toml"), &text).unwrap()
    }

    fn lib(id: &str, delegates: &[&str]) -> (String, Role) {
        let v = json!({ "id": id, "name": id, "delegates": delegates });
        (id.to_string(), parse_role(&v).unwrap())
    }

    #[test]
    fn a_role_file_is_a_strict_role_named_after_its_id() {
        let r = role_file("reviewer", "access = \"edit\"\nsecrets = [\"GH_TOKEN\"]\nlimits = { max_depth = 1 }\ninstructions = \"\"\"\nRead it.\n\"\"\"\n");
        assert_eq!(r.role.access, "edit");
        assert_eq!(r.role.instructions, "Read it.\n");
        assert_eq!(r.role.max_depth, Some(1));
        assert_eq!(
            r.hash,
            sha256_hex(r.role.canonical().as_bytes()),
            "hashed as the library hashes a role"
        );
        let wrong = read_role_file(".tmuxedo/roles/other.toml", "id = \"reviewer\"\nname = \"R\"\n").unwrap_err();
        assert!(wrong[0].message.contains("reviewer.toml"));
        assert!(
            read_role_file(".tmuxedo/roles/r.toml", "id = \"r\"\nname = \"R\"\nshell = \"x\"\n").is_err(),
            "an unknown field"
        );
        assert!(read_role_file(".tmuxedo/roles/r.toml", "id = [").is_err(), "not TOML");
        let big = format!("id = \"r\"\nname = \"R\"\n# {}\n", "x".repeat(MAX_ROLE_FILE_BYTES));
        assert!(read_role_file(".tmuxedo/roles/r.toml", &big).is_err());
    }

    #[test]
    fn the_closure_is_the_team_and_every_repo_role_it_reaches() {
        let wf = parse(TEAM).workflow.unwrap();
        let mut repo = BTreeMap::new();
        repo.insert(
            "reviewer".to_string(),
            role_file(
                "reviewer",
                "delegates = [\"explorer\"]\nsecrets = [\"GH_TOKEN\", \"NPM_TOKEN\"]\n",
            ),
        );
        repo.insert(
            "explorer".to_string(),
            role_file("explorer", "secrets = [\"GH_TOKEN\"]\nmcp = [\"github\"]\n"),
        );
        repo.insert("unused".to_string(), role_file("unused", "secrets = [\"OTHER\"]\n"));
        let library: BTreeMap<String, Role> = [lib("builder", &["tester"])].into_iter().collect();
        let c = closure(&wf, TEAM, &repo, &library);
        assert_eq!(
            c.roles,
            ["explorer", "reviewer"],
            "a helper's helper too; not a role nobody uses"
        );
        assert_eq!(c.library, ["builder"]);
        assert_eq!(c.missing, ["tester"]);
        assert_eq!(c.secrets.keys().collect::<Vec<_>>(), ["GH_TOKEN", "NPM_TOKEN"]);
        assert_eq!(c.secrets["GH_TOKEN"], ["explorer", "reviewer"]);
        assert_ne!(c.hash, c.team_hash);
        assert_eq!(c.hash, closure(&wf, TEAM, &repo, &library).hash, "stable");

        // Any change to a role it reaches is another closure; one it doesn't reach isn't.
        let mut changed = repo.clone();
        changed.insert(
            "explorer".into(),
            role_file("explorer", "secrets = [\"GH_TOKEN\"]\nmcp = [\"github\", \"slack\"]\n"),
        );
        assert_ne!(
            closure(&wf, TEAM, &changed, &library).hash,
            c.hash,
            "an MCP server added"
        );
        let mut changed = repo.clone();
        changed.insert(
            "reviewer".into(),
            role_file(
                "reviewer",
                "delegates = [\"explorer\"]\nsecrets = [\"GH_TOKEN\", \"NPM_TOKEN\"]\ninstructions = \"x\"\n",
            ),
        );
        assert_ne!(
            closure(&wf, TEAM, &changed, &library).hash,
            c.hash,
            "instructions changed"
        );
        let mut changed = repo.clone();
        changed.insert("unused".into(), role_file("unused", "secrets = [\"ELSE\"]\n"));
        assert_eq!(
            closure(&wf, TEAM, &changed, &library).hash,
            c.hash,
            "a role it doesn't reach"
        );
        let team2 = TEAM.replace("look", "look hard");
        let wf2 = parse(&team2).workflow.unwrap();
        assert_ne!(closure(&wf2, &team2, &repo, &library).hash, c.hash, "the team file");
        // A comment in a role file is no change to the role.
        let mut changed = repo.clone();
        let mut r = repo["explorer"].clone();
        r.text.push_str("# a note\n");
        changed.insert("explorer".into(), read_role_file(&r.path, &r.text).unwrap());
        assert_eq!(closure(&wf, TEAM, &changed, &library).hash, c.hash);
    }

    #[test]
    fn a_team_without_repo_roles_keeps_its_file_hash() {
        let wf = parse(TEAM).workflow.unwrap();
        let library: BTreeMap<String, Role> = [lib("builder", &[]), lib("reviewer", &[])].into_iter().collect();
        let c = closure(&wf, TEAM, &BTreeMap::new(), &library);
        assert_eq!(c.hash, sha256_hex(TEAM.as_bytes()));
        assert!(c.secrets.is_empty());
        assert_eq!(Closure::team_only("x").hash, sha256_hex(b"x"));
    }

    #[test]
    fn secrets_are_granted_one_by_one_and_only_those_asked() {
        let wf = parse(TEAM).workflow.unwrap();
        let mut repo = BTreeMap::new();
        repo.insert(
            "reviewer".to_string(),
            role_file("reviewer", "secrets = [\"GH_TOKEN\", \"NPM_TOKEN\"]\n"),
        );
        let c = closure(&wf, TEAM, &repo, &BTreeMap::new());
        let grants = vec!["GH_TOKEN".to_string()];
        assert!(c.unknown_grants(&grants).is_empty());
        assert_eq!(c.unknown_grants(&["AWS_KEY".to_string()]), ["AWS_KEY"]);
        assert_eq!(
            c.withheld(&grants),
            [("NPM_TOKEN".to_string(), vec!["reviewer".to_string()])]
        );
        assert_eq!(c.withheld(&[]).len(), 2, "approving grants nothing by itself");
        let r = granted_role(&repo["reviewer"].role, &grants);
        assert_eq!(r.secrets, ["GH_TOKEN"]);
        assert!(granted_role(&repo["reviewer"].role, &[]).secrets.is_empty());
        assert_eq!(
            c.to_json()["secrets"][0],
            json!({ "name": "GH_TOKEN", "roles": ["reviewer"] })
        );
    }

    #[test]
    fn the_files_web_exports_read_back_as_the_same_roles() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../packages/protocol/fixtures/role-files.json"
        );
        let fx: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let files = fx["files"].as_array().unwrap();
        assert!(files.len() >= 5);
        for f in files {
            let text = f["toml"].as_str().unwrap();
            let id = text
                .lines()
                .find_map(|l| l.strip_prefix("id = \""))
                .unwrap()
                .trim_end_matches('"');
            let r = read_role_file(&format!("{ROLES_DIR}/{id}.toml"), text)
                .unwrap_or_else(|e| panic!("{}: {e:?}", f["name"]));
            assert_eq!(r.hash, f["hash"].as_str().unwrap(), "{}", f["name"]);
        }
    }
}
