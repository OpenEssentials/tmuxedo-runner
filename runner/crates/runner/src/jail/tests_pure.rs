//! The jail's tests that need no files: the lexical rule and the deny
//! list. They run on every OS (the Windows jail shares both); the tests
//! that open files are `tests.rs` (Unix) and `tests_windows.rs`.

use super::*;

#[test]
fn secret_rules_match_the_shared_fixture() {
    let f: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../packages/protocol/fixtures/secret-files.json"
    )))
    .unwrap();
    for c in f["hidden"].as_array().unwrap() {
        let p = c.as_str().unwrap();
        assert!(secret_reason(p).is_some(), "{p:?} should be hidden");
    }
    for c in f["shown"].as_array().unwrap() {
        let p = c.as_str().unwrap();
        assert_eq!(secret_reason(p), None, "{p:?} should be shown");
    }
    for row in f["folded"].as_array().unwrap() {
        let (name, folded) = (row[0].as_str().unwrap(), row[1].as_str().unwrap());
        assert_eq!(fold(name), folded, "{name:?}");
    }
    assert!(f["hidden"].as_array().unwrap().len() > 60 && f["folded"].as_array().unwrap().len() > 10);
}

/// T23, the lexical half: streams and device names are refused as requests
/// on every system, so a path means the same everywhere. Short names
/// (`GIT~1`) cannot be told from ordinary names by spelling: on Windows the
/// stored-name check (the handle's final, long name) catches them.
#[test]
fn windows_stream_device_and_short_names_are_refused() {
    for p in [
        "notes.md:secret",
        "notes.md::$DATA",
        "docs:$I30:$INDEX_ALLOCATION/a.md",
        "C:notes.md",
        "CON",
        "con",
        "Con.txt",
        "PRN",
        "aux.c",
        "NUL",
        "nul.tar.gz",
        "docs/NUL",
        "COM1",
        "com9.log",
        "LPT1",
        "lpt5.txt",
        "COM\u{b9}",
        "CONIN$",
        "conout$",
        "con .txt",
    ] {
        assert_eq!(validate(p), Err(Refusal::Invalid), "{p:?}");
    }
    // Names that only look like them are ordinary names.
    for p in [
        "console.md",
        "com.txt",
        "com10",
        "com0",
        "COM",
        "auxiliary.c",
        "nullable.rs",
        "lpt",
        "docs/icon.png",
        "GIT~1",
    ] {
        assert!(validate(p).is_ok(), "{p:?}");
    }
}

#[test]
fn the_added_secret_names_are_refused_and_their_near_misses_are_not() {
    // (path, reason). Every row is also tried in upper case, beneath a folder,
    // with a trailing dot and with a zero-width character inside.
    let hidden: &[(&str, &str)] = &[
        ("terraform.tfstate", "infrastructure state"),
        ("terraform.tfstate.backup", "infrastructure state"),
        ("prod.tfstate.d", "infrastructure state"),
        (".tfstate", "infrastructure state"),
        ("terraform.tfvars", "infrastructure state"),
        ("prod.auto.tfvars", "infrastructure state"),
        (".terraform", "infrastructure state"),
        (".terraform/terraform.tfstate", "infrastructure state"),
        (".terraform/providers/a/b/c", "infrastructure state"),
        (".vault-token", "credentials"),
        ("kubeconfig", "credentials"),
        ("passwords.kdbx", "password database"),
        ("office.ovpn", "VPN profile"),
        (".config/gcloud", "credentials"),
        (".config/gcloud/credentials.db", "credentials"),
        (".config/gh", "credentials"),
        (".config/gh/hosts.yml", "credentials"),
        (".gcloud", "credentials"),
        (".gcloud/notes.md", "credentials"),
        (".bash_history", "command history"),
        (".zsh_history", "command history"),
        (".psql_history", "command history"),
        (".mysql_history", "command history"),
        (".node_repl_history", "command history"),
        ("service-account.json", "credentials"),
        ("service-account-prod.json", "credentials"),
        (".envrc", "environment file"),
        // A secret folder refuses itself, not only what is beneath it.
        (".ssh", "credentials"),
        (".gnupg", "credentials"),
        (".aws", "credentials"),
        (".kube", "credentials"),
        (".docker", "credentials"),
        (".azure", "credentials"),
        (".ssh/deep/er/notes.md", "credentials"),
    ];
    for (p, why) in hidden {
        for spelt in [
            p.to_string(),
            p.to_uppercase(),
            format!("a/b/{p}"),
            format!("{p}."),
            p.replacen('.', ".\u{200b}", 1),
        ] {
            assert_eq!(secret_reason(&spelt), Some(*why), "{spelt:?}");
        }
    }
    let shown = [
        "tfstate.md",
        "tfstate-notes.md",
        "terraform.tf",
        "main.tfvars.md",
        "tfvars",
        "terraform/main.tf",
        "vault-token",
        ".vault-token.md",
        "kubeconfig.md",
        "my-kubeconfig",
        "kube/config",
        "notes.kdbx.txt",
        "client.ovpn.txt",
        "config/gcloud/readme.md",
        ".config/app/settings.json",
        ".config/ghost/config.yml",
        ".config/gcloud.md",
        "gcloud/deploy.sh",
        "gh/notes.md",
        "history.txt",
        "bash_history",
        ".history",
        ".bash_history.md",
        "shell_history.md",
        "service-account.md",
        "service_account.json",
        "my-service-account.json",
        ".envrc.md",
        "envrc",
        "ssh/config",
        "aws/readme.md",
        "docker/Dockerfile",
    ];
    for p in shown {
        for spelt in [p.to_string(), p.to_uppercase(), format!("a/b/{p}")] {
            assert_eq!(secret_reason(&spelt), None, "{spelt:?}");
        }
    }
}
