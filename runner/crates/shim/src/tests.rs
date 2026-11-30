use super::*;
use std::cell::RefCell;

#[derive(Default)]
struct Fake {
    vars: BTreeMap<String, String>,
    real: Option<PathBuf>,
    resolved: Option<PathBuf>,
    files: BTreeMap<String, String>,
    gen: Option<PathBuf>,
    secrets: BTreeMap<String, BTreeMap<String, String>>,
    asked: RefCell<Vec<String>>,
}

impl World for Fake {
    fn var(&self, name: &str) -> Option<String> {
        self.vars.get(name).cloned()
    }
    fn find(&self, _bin: &str) -> Option<PathBuf> {
        self.real.clone()
    }
    fn resolve(&self, p: &Path) -> PathBuf {
        self.resolved.clone().unwrap_or_else(|| p.to_path_buf())
    }
    fn plugin_gen(&self, _src: &SetSource) -> Option<PathBuf> {
        self.gen.clone()
    }
    fn read(&self, p: &Path) -> Option<String> {
        self.files.get(&*p.to_string_lossy()).cloned()
    }
    fn secrets(&self, _exe: &Path, args: &[&str]) -> BTreeMap<String, String> {
        self.asked.borrow_mut().push(args.join(" "));
        self.secrets.get(args[0]).cloned().unwrap_or_default()
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn spec() -> Spec {
    Spec {
        v: VERSION,
        bin: "claude".into(),
        prepend: vec![
            Word::Plain("--settings".into()),
            Word::HookSettings {
                hook_settings: r"C:\s\settings.json".into(),
            },
        ],
        ..Spec::default()
    }
}

fn run(spec: &Spec, args: &[&str], w: &Fake) -> (PathBuf, Vec<String>, Vec<(String, String)>) {
    match plan(spec, s(args), w) {
        Plan::Run { program, args, env } => (program, args, env),
        Plan::NotFound(b) => panic!("not found: {b}"),
    }
}

fn real() -> Fake {
    Fake {
        real: Some(PathBuf::from(r"C:\npm\claude.cmd")),
        ..Fake::default()
    }
}

#[test]
fn the_plugins_words_go_before_the_persons_own() {
    let (p, a, env) = run(&spec(), &["-p", "hi there"], &real());
    assert_eq!(p, PathBuf::from(r"C:\npm\claude.cmd"));
    assert_eq!(a, s(&["--settings", r"C:\s\settings.json", "-p", "hi there"]));
    assert!(env.is_empty());
}

#[test]
fn a_missing_program_is_not_found() {
    assert_eq!(plan(&spec(), vec![], &Fake::default()), Plan::NotFound("claude".into()));
}

#[test]
fn passthrough_and_target_run_it_untouched() {
    let mut sp = spec();
    sp.passthrough = s(&["login", "--version"]);
    sp.env.insert("NO_OPEN_BROWSER".into(), "1".into());
    let (_, a, env) = run(&sp, &["login", "x"], &real());
    assert_eq!(a, s(&["login", "x"]));
    assert_eq!(env, vec![("NO_OPEN_BROWSER".into(), "1".into())], "env still set");
    let (_, a, _) = run(&sp, &["chat"], &real());
    assert_eq!(a[0], "--settings");

    let mut sp = spec();
    sp.target_contains = "cursor-agent/versions".into();
    let mut w = real();
    w.resolved = Some(PathBuf::from(
        r"C:\Users\u\AppData\Local\cursor-agent\versions\1\agent.exe",
    ));
    assert_eq!(
        run(&sp, &["x"], &w).1[0],
        "--settings",
        "backslashes match the fragment"
    );
    w.resolved = Some(PathBuf::from(r"C:\tools\agent.exe"));
    assert_eq!(run(&sp, &["x"], &w).1, s(&["x"]), "another program called agent");
}

#[test]
fn the_plugin_set_adds_its_variables_secrets_settings_and_words() {
    let mut sp = spec();
    sp.set = Some(SetSource {
        exe: PathBuf::from(r"C:\r\tmuxedo-runner.exe"),
        root: PathBuf::from(r"C:\s\gen"),
    });
    sp.agent_env = Some(AgentEnv {
        exe: PathBuf::from(r"C:\r\tmuxedo-runner.exe"),
        plugin: "claude".into(),
    });
    let mut w = real();
    w.gen = Some(PathBuf::from(r"C:\s\gen\ab12\argv.json"));
    let argv = ArgvFile {
        v: VERSION,
        env: [
            ("ADDON_MODE".to_string(), "on".to_string()),
            ("bad name".into(), "x".into()),
        ]
        .into(),
        addon_env: Some(PathBuf::from(r"C:\s\gen\ab12\addon-env.json")),
        hook_settings: Some(r"C:\s\gen\ab12\settings.json".into()),
        argv: s(&["--plugin-dir", r"C:\s\gen\ab12\plugin"]),
    };
    w.files
        .insert(r"C:\s\gen\ab12\argv.json".into(), serde_json::to_string(&argv).unwrap());
    w.secrets
        .insert("agent-env".into(), [("GH_TOKEN".to_string(), "t1".to_string())].into());
    w.secrets
        .insert("addon-env".into(), [("A_TOKEN".to_string(), "t2".to_string())].into());
    let (_, a, env) = run(&sp, &["hi"], &w);
    assert_eq!(
        a,
        s(&[
            "--settings",
            r"C:\s\gen\ab12\settings.json",
            "--plugin-dir",
            r"C:\s\gen\ab12\plugin",
            "hi"
        ])
    );
    let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(names, ["GH_TOKEN", "ADDON_MODE", "A_TOKEN"], "bad names are not set");
    assert_eq!(
        *w.asked.borrow(),
        [
            "agent-env --json claude",
            r"addon-env --json C:\s\gen\ab12\addon-env.json"
        ]
    );

    // No scope for this folder: the default settings, no words.
    w.gen = None;
    let (_, a, _) = run(&sp, &["hi"], &w);
    assert_eq!(a, s(&["--settings", r"C:\s\settings.json", "hi"]));
}

#[test]
fn files_flags_only_in_a_pane_with_a_files_folder() {
    let mut sp = spec();
    sp.files = Some(Files {
        add_dir: Some("--add-dir".into()),
        instructions: Some("--append-system-prompt-file".into()),
        instructions_file: "INSTRUCTIONS.md".into(),
    });
    let (_, a, _) = run(&sp, &[], &real());
    assert_eq!(a[0], "--settings");
    let mut w = real();
    w.vars.insert("TMUXEDO_FILES_DIR".into(), "/f/p".into());
    w.vars.insert("TMUXEDO_FILES_ROOT".into(), "/f".into());
    let (_, a, _) = run(&sp, &[], &w);
    assert_eq!(
        &a[..4],
        s(&["--add-dir", "/f/p", "--append-system-prompt-file", "/f/INSTRUCTIONS.md"])
    );
    // A flag that is not `--[a-z-]+` is dropped.
    sp.files.as_mut().unwrap().add_dir = Some("--add-dir; x".into());
    let (_, a, _) = run(&sp, &[], &w);
    assert_eq!(a[0], "--append-system-prompt-file");
}

fn jp() -> JoinPrompt {
    JoinPrompt {
        text: "--append-system-prompt".into(),
        file: "--append-system-prompt-file".into(),
    }
}

#[test]
fn prompt_flags_are_joined_into_one_at_the_front() {
    let files: BTreeMap<&str, &str> = [("/a.md", "from a\n\n"), ("/b.md", "from b")].into();
    let read = |p: &str| files.get(p).map(|s| s.to_string());
    let out = join_prompt(
        &jp(),
        s(&[
            "--append-system-prompt-file",
            "/a.md",
            "-p",
            "--append-system-prompt=mine",
            "--append-system-prompt-file=/b.md",
            "--append-system-prompt-file",
            "/missing.md",
            "--",
            "--append-system-prompt",
            "kept",
        ]),
        &read,
    );
    assert_eq!(
        out,
        s(&[
            "--append-system-prompt",
            "from a\n\nmine\n\nfrom b",
            "-p",
            "--append-system-prompt-file",
            "/missing.md",
            "--",
            "--append-system-prompt",
            "kept",
        ])
    );
    // A flag at the end without its value stays.
    assert_eq!(
        join_prompt(&jp(), s(&["x", "--append-system-prompt"]), &read),
        s(&["x", "--append-system-prompt"])
    );
    // Nothing to join: unchanged; a bad flag pair: unchanged.
    assert_eq!(join_prompt(&jp(), s(&["a", "b"]), &read), s(&["a", "b"]));
    let bad = JoinPrompt {
        text: "--x".into(),
        file: "--x".into(),
    };
    assert_eq!(join_prompt(&bad, s(&["--x", "1"]), &read), s(&["--x", "1"]));
}

#[test]
fn an_opener_hands_the_link_to_the_runner() {
    let sp = Spec {
        v: VERSION,
        bin: "xdg-open".into(),
        opener: Some(PathBuf::from(r"C:\r\tmuxedo-runner.exe")),
        ..Spec::default()
    };
    let (p, a, _) = run(&sp, &["https://example.com"], &Fake::default());
    assert_eq!(p, PathBuf::from(r"C:\r\tmuxedo-runner.exe"));
    assert_eq!(
        a,
        s(&["open-url", "--program", "xdg-open", "--", "https://example.com"])
    );
}

#[test]
fn names_paths_and_folders() {
    assert_eq!(
        candidates("claude", None),
        s(&["claude.com", "claude.exe", "claude.bat", "claude.cmd"])
    );
    assert_eq!(
        candidates("claude.cmd", Some(".EXE;.CMD;;bad;.\\x")),
        s(&["claude.cmd", "claude.cmd.exe", "claude.cmd.cmd"])
    );
    assert_eq!(
        path_dirs(r#"C:\a;;"C:\b c";  "#, ';'),
        vec![PathBuf::from(r"C:\a"), PathBuf::from(r"C:\b c")]
    );
    assert!(same_dir(
        Path::new(r"\\?\C:\Users\U\shim\"),
        Path::new("c:/users/u/shim")
    ));
    assert!(!same_dir(Path::new(r"C:\a\shim"), Path::new(r"C:\a\shim2")));
    assert_eq!(own_name(Path::new(r"C:\s\shim\claude.EXE")).as_deref(), Some("claude"));
    assert_eq!(own_name(Path::new("/s/shim/codex")).as_deref(), Some("codex"));
    assert_eq!(spec_name("cursor-agent"), "cursor-agent.shim.json");
}

#[test]
fn the_spec_reads_back_as_written() {
    let mut sp = spec();
    sp.join_prompt = Some(jp());
    let t = serde_json::to_string(&sp).unwrap();
    assert!(t.contains(r#"{"hook_settings":"#), "{t}");
    assert_eq!(serde_json::from_str::<Spec>(&t).unwrap(), sp);
    // A field the shim does not know yet is ignored.
    let t = t.replacen('{', r#"{"later":1,"#, 1);
    assert_eq!(serde_json::from_str::<Spec>(&t).unwrap(), sp);
}
