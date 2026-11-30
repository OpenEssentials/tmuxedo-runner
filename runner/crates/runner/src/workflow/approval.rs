//! Repo workflows (D-19, docs/design/multi-agent-workflows.md §4.2): a team file
//! found in a repository is instructions someone else committed, so it runs only
//! once a person approved it. What is approved is its closure (D-27,
//! `tmuxedo_schema::repo_trust`): the file plus every role of the repository it
//! reaches, with the secrets the person granted those roles. Approvals are kept
//! per repository and path in `<state>/workflows/approvals.json`; a changed
//! file or role has another closure hash and so no approval.
//!
//! Approving is for people (`workflow.approve` over the gateway, or the CLI from
//! a terminal outside any pane); see daemon::on_local. This isn't a wall against
//! a hostile program running as the same user, which could edit this file: it
//! keeps a repo's text from reaching agents because nobody looked, and an agent
//! from approving what it was told to.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tmuxedo_schema::repo_trust::{
    self, RepoRole, MAX_REPO_ROLES, MAX_ROLE_FILE_BYTES, ROLES_DIR, TEAMS_DIR, WORKFLOWS_DIR,
};
use tmuxedo_schema::workflow::MAX_WORKFLOW_BYTES;

const FILE: &str = "workflows/approvals.json";
/// Hashes remembered per path (switching branches shouldn't ask every time).
const KEEP_PER_PATH: usize = 8;
const KEEP_TOTAL: usize = 512;
/// Where a repository keeps its teams: the first is where export writes.
pub const REPO_DIRS: [&str; 2] = [TEAMS_DIR, WORKFLOWS_DIR];

pub fn hash(text: &[u8]) -> String {
    hex::encode(Sha256::digest(text))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    pub repo_key: String,
    pub path: String,
    pub hash: String,
    pub approved_at: String,
    /// What was approved, for the diff the next review shows.
    pub text: String,
    /// The secret names the person granted the closure's roles; every other
    /// name a role asks for is withheld.
    #[serde(default)]
    pub grants: Vec<String>,
    /// Each repository role in the closure, by path: its text, for the diff.
    #[serde(default)]
    pub roles: BTreeMap<String, String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Approvals {
    #[serde(default)]
    entries: Vec<Approval>,
}

impl Approvals {
    pub fn load(state_dir: &Path) -> Approvals {
        std::fs::read(state_dir.join(FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, state_dir: &Path) -> Result<(), String> {
        let b = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        crate::config::write_private(&state_dir.join(FILE), &b)
    }

    pub fn approved(&self, repo_key: &str, path: &str, hash: &str) -> bool {
        self.find(repo_key, path, hash).is_some()
    }

    /// The approval of this closure, with its grants.
    pub fn find(&self, repo_key: &str, path: &str, hash: &str) -> Option<&Approval> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.repo_key == repo_key && e.path == path && e.hash == hash)
    }

    /// The version last approved here, for a review to diff against.
    pub fn last(&self, repo_key: &str, path: &str) -> Option<&Approval> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.repo_key == repo_key && e.path == path)
    }

    pub fn add(&mut self, a: Approval) {
        self.entries
            .retain(|e| !(e.repo_key == a.repo_key && e.path == a.path && e.hash == a.hash));
        self.entries.push(a);
        let (key, path) = {
            let l = &self.entries[self.entries.len() - 1];
            (l.repo_key.clone(), l.path.clone())
        };
        let same = self
            .entries
            .iter()
            .filter(|e| e.repo_key == key && e.path == path)
            .count();
        let mut drop = same.saturating_sub(KEEP_PER_PATH);
        self.entries.retain(|e| {
            if drop > 0 && e.repo_key == key && e.path == path {
                drop -= 1;
                false
            } else {
                true
            }
        });
        let over = self.entries.len().saturating_sub(KEEP_TOTAL);
        self.entries.drain(..over);
    }
}

/// A path relative to a repository, plain: no `..`, not absolute.
pub fn plain_relative(path: &str) -> bool {
    let p = Path::new(path);
    !path.is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Read a file of a repository for a run: the bytes a hash is taken of are the
/// bytes that run. A symlink anywhere below the root is refused, as it could
/// point out of the repository, or swap what was approved without a change of
/// this file.
pub fn read_repo_file(root: &Path, rel: &str) -> Result<Vec<u8>, String> {
    read_repo_bytes(root, rel, MAX_WORKFLOW_BYTES)
}

fn read_repo_bytes(root: &Path, rel: &str, max: usize) -> Result<Vec<u8>, String> {
    if !plain_relative(rel) {
        return Err(format!("{rel} is not a plain path inside the repository"));
    }
    let mut at: PathBuf = root.to_path_buf();
    let parts: Vec<_> = Path::new(rel).components().collect();
    for (n, part) in parts.iter().enumerate() {
        at.push(part);
        let m = at
            .symlink_metadata()
            .map_err(|_| format!("{rel} isn't in this repository"))?;
        if m.file_type().is_symlink() {
            return Err(format!("{rel} goes through a symlink, which a team file can't"));
        }
        if n + 1 == parts.len() {
            if !m.is_file() {
                return Err(format!("{rel} isn't a file"));
            }
            if m.len() > max as u64 {
                return Err(format!("{rel} is larger than a team file can be"));
            }
        }
    }
    std::fs::read(&at).map_err(|e| format!("{rel}: {e}"))
}

/// The `.toml` files of one folder of a repository, sorted, each relative to the root.
fn list_dir(root: &Path, dir: &str, max: usize) -> Vec<String> {
    // Only a real folder: a symlinked one could list anything.
    let plain = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_dir());
    if !plain(&root.join(".tmuxedo")) || !plain(&root.join(dir)) {
        return Vec::new();
    }
    let mut out: Vec<String> = std::fs::read_dir(root.join(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|n| n.ends_with(".toml"))
        .map(|n| format!("{dir}/{n}"))
        .collect();
    out.sort();
    out.truncate(max);
    out
}

/// The team files a repository offers, sorted, each relative to the root.
pub fn list_repo_files(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = REPO_DIRS.iter().flat_map(|d| list_dir(root, d, 64)).collect();
    out.truncate(64);
    out
}

/// A role file that can't be used, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleFileProblem {
    pub path: String,
    pub message: String,
}

/// The roles a repository defines, by id. A file that can't be read as a role
/// is left out and said why: a team that names its id then gets the person's
/// own role of that id, or none.
pub fn list_repo_roles(root: &Path) -> (BTreeMap<String, RepoRole>, Vec<RoleFileProblem>) {
    let mut roles = BTreeMap::new();
    let mut problems = Vec::new();
    for rel in list_dir(root, ROLES_DIR, MAX_REPO_ROLES) {
        let text = read_repo_bytes(root, &rel, MAX_ROLE_FILE_BYTES)
            .and_then(|b| String::from_utf8(b).map_err(|_| format!("{rel} isn't UTF-8 text")));
        match text.map(|t| repo_trust::read_role_file(&rel, &t)) {
            Ok(Ok(r)) => {
                roles.insert(r.role.id.clone(), r);
            }
            Ok(Err(ps)) => {
                let first = ps.first().map(|p| {
                    if p.path.is_empty() {
                        p.message.clone()
                    } else {
                        format!("{}: {}", p.path, p.message)
                    }
                });
                problems.push(RoleFileProblem {
                    path: rel,
                    message: first.unwrap_or_else(|| "It isn't a role.".into()),
                });
            }
            Err(m) => problems.push(RoleFileProblem { path: rel, message: m }),
        }
    }
    (roles, problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(path: &str, hash: &str) -> Approval {
        Approval {
            repo_key: "k".into(),
            path: path.into(),
            hash: hash.into(),
            approved_at: "t".into(),
            text: format!("text {hash}"),
            grants: vec![],
            roles: BTreeMap::new(),
        }
    }

    #[test]
    fn an_approval_is_for_one_repository_one_path_and_one_hash() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Approvals::load(d.path());
        assert!(!s.approved("k", "p", "h1"));
        s.add(a("p", "h1"));
        s.save(d.path()).unwrap();
        let s = Approvals::load(d.path());
        assert!(s.approved("k", "p", "h1"));
        assert!(!s.approved("k", "p", "h2"), "another hash");
        assert!(!s.approved("k", "q", "h1"), "another path");
        assert!(!s.approved("other", "p", "h1"), "another repository");
    }

    #[test]
    fn it_remembers_a_few_versions_and_which_was_last() {
        let mut s = Approvals::default();
        for n in 0..12 {
            s.add(a("p", &format!("h{n}")));
        }
        assert!(!s.approved("k", "p", "h0"));
        assert!(s.approved("k", "p", "h4") && s.approved("k", "p", "h11"));
        assert_eq!(s.last("k", "p").unwrap().hash, "h11");
        s.add(a("p", "h5"));
        assert_eq!(s.last("k", "p").unwrap().hash, "h5", "approved again: the latest");
    }

    #[test]
    fn a_symlink_or_a_way_out_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        std::fs::create_dir_all(root.join(".tmuxedo/workflows")).unwrap();
        std::fs::write(root.join(".tmuxedo/workflows/a.toml"), "x").unwrap();
        std::fs::write(d.path().join("outside.toml"), "y").unwrap();
        assert_eq!(read_repo_file(&root, ".tmuxedo/workflows/a.toml").unwrap(), b"x");
        assert!(read_repo_file(&root, "../outside.toml").is_err());
        assert!(read_repo_file(&root, "/etc/passwd").is_err());
        assert!(read_repo_file(&root, ".tmuxedo/workflows").is_err(), "a folder");
        crate::platform::fs::symlink(d.path().join("outside.toml"), root.join(".tmuxedo/workflows/l.toml")).unwrap();
        assert!(read_repo_file(&root, ".tmuxedo/workflows/l.toml").is_err());
        assert_eq!(
            list_repo_files(&root),
            [".tmuxedo/workflows/a.toml"],
            "a link isn't listed"
        );
        // The folder itself a link.
        let root2 = d.path().join("repo2");
        std::fs::create_dir_all(&root2).unwrap();
        crate::platform::fs::symlink(root.join(".tmuxedo"), root2.join(".tmuxedo")).unwrap();
        assert!(read_repo_file(&root2, ".tmuxedo/workflows/a.toml").is_err());
        assert!(list_repo_files(&root2).is_empty());
    }

    #[test]
    fn teams_are_read_from_both_folders_and_roles_from_theirs() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        for dir in [".tmuxedo/workflows", ".tmuxedo/teams", ".tmuxedo/roles"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join(".tmuxedo/workflows/old.toml"), "x").unwrap();
        std::fs::write(root.join(".tmuxedo/teams/new.toml"), "x").unwrap();
        assert_eq!(
            list_repo_files(root),
            [".tmuxedo/teams/new.toml", ".tmuxedo/workflows/old.toml"]
        );
        std::fs::write(
            root.join(".tmuxedo/roles/reviewer.toml"),
            "id = \"reviewer\"\nname = \"Reviewer\"\nsecrets = [\"GH_TOKEN\"]\n",
        )
        .unwrap();
        std::fs::write(root.join(".tmuxedo/roles/wrong.toml"), "id = \"other\"\nname = \"O\"\n").unwrap();
        std::fs::write(
            root.join(".tmuxedo/roles/bad.toml"),
            "id = \"bad\"\nname = \"B\"\nshell = true\n",
        )
        .unwrap();
        crate::platform::fs::symlink(
            root.join(".tmuxedo/roles/reviewer.toml"),
            root.join(".tmuxedo/roles/link.toml"),
        )
        .unwrap();
        let (roles, problems) = list_repo_roles(root);
        assert_eq!(roles.keys().collect::<Vec<_>>(), ["reviewer"]);
        assert_eq!(roles["reviewer"].role.secrets, ["GH_TOKEN"]);
        let paths: Vec<&str> = problems.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(
            paths,
            [".tmuxedo/roles/bad.toml", ".tmuxedo/roles/wrong.toml"],
            "{problems:?}"
        );
        assert!(problems[1].message.contains("other.toml"));
    }

    #[test]
    fn an_old_approval_without_grants_still_loads() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("workflows")).unwrap();
        std::fs::write(
            d.path().join(FILE),
            r#"{"entries":[{"repoKey":"k","path":"p","hash":"h","approvedAt":"t","text":"x"}]}"#,
        )
        .unwrap();
        let s = Approvals::load(d.path());
        let a = s.find("k", "p", "h").unwrap();
        assert!(a.grants.is_empty() && a.roles.is_empty());
    }
}
