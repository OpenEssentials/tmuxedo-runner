//! The Windows jail's tests (docs/design/windows.md §7), for a Windows
//! machine or `windows-latest`: the threats of file-browser.md §9 the
//! resolver answers, with junctions (no privilege needed), symbolic links
//! (skipped where the machine does not allow making them), hard links,
//! case and short names. Every test that opens something runs with
//! `OBJ_DONT_REPARSE` (`Engine::Auto`) and without it (`Engine::Walk`).

use super::*;
use std::process::Command;

const ENGINES: [Engine; 2] = [Engine::Auto, Engine::Walk];
const NO_LIMIT: Limits = Limits { max_size: None };
const DECOY: &str = "DECOY: outside the root\n";

struct Tree {
    _tmp: tempfile::TempDir,
    path: PathBuf,
    outside: PathBuf,
    root: Root,
}

fn junction(link: &Path, target: &Path) {
    let ok = Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(ok, "mklink /J {} {}", link.display(), target.display());
}

/// A symbolic link, when this machine lets the user make one.
fn symlink_dir(link: &Path, target: &Path) -> bool {
    std::os::windows::fs::symlink_dir(target, link).is_ok()
}

fn symlink_file(link: &Path, target: &Path) -> bool {
    std::os::windows::fs::symlink_file(target, link).is_ok()
}

/// ```text
/// <tmp>\root\top.txt  docs\a.md  docs\sub\b.txt  .env
///            jdir   => ..\outside          (a junction out)
///            docs\sub\jout => ..\..\..\outside
///            jself  => .                   (a junction that stays inside)
///            hard.txt                      (a second name of outside\secret.txt)
/// <tmp>\outside\secret.txt  top.txt  a.md
/// ```
fn tree() -> Tree {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("root");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(path.join("docs").join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(path.join("top.txt"), "top\n").unwrap();
    std::fs::write(path.join("docs").join("a.md"), "inside-a\n").unwrap();
    std::fs::write(path.join("docs").join("sub").join("b.txt"), "inside-b\n").unwrap();
    std::fs::write(path.join(".env"), "SECRET=1\n").unwrap();
    for n in ["secret.txt", "top.txt", "a.md"] {
        std::fs::write(outside.join(n), DECOY).unwrap();
    }
    junction(&path.join("jdir"), &outside);
    junction(&path.join("docs").join("sub").join("jout"), &outside);
    junction(&path.join("jself"), &path);
    std::fs::hard_link(outside.join("secret.txt"), path.join("hard.txt")).unwrap();
    let root = Root::open(&path).unwrap();
    Tree {
        _tmp: tmp,
        path,
        outside,
        root,
    }
}

fn open(t: &Tree, rel: &str, engine: Engine) -> Result<String, Refusal> {
    let o = t.root.open_file_with(rel, NO_LIMIT, engine)?;
    let mut s = String::new();
    std::io::Read::read_to_string(&mut &o.file, &mut s).unwrap();
    assert_ne!(s, DECOY, "{rel} read a file outside the root");
    Ok(s)
}

#[test]
fn clean_paths_open_and_escapes_are_refused() {
    let t = tree();
    for engine in ENGINES {
        assert_eq!(open(&t, "top.txt", engine).as_deref(), Ok("top\n"));
        assert_eq!(open(&t, "docs/sub/b.txt", engine).as_deref(), Ok("inside-b\n"));
        for p in [
            "../outside/secret.txt",
            "docs/../top.txt",
            "C:/Windows/win.ini",
            "docs\\a.md",
            "a.md:x",
        ] {
            assert_eq!(open(&t, p, engine), Err(Refusal::Invalid), "{p}");
        }
        assert_eq!(open(&t, "nope.md", engine), Err(Refusal::NotFound));
        assert_eq!(open(&t, "top.txt/x", engine), Err(Refusal::NotFound));
        assert_eq!(open(&t, "docs", engine), Err(Refusal::NotAFile));
    }
}

#[test]
fn a_junction_or_link_at_any_depth_is_refused() {
    let t = tree();
    for engine in ENGINES {
        for p in ["jdir/secret.txt", "docs/sub/jout/top.txt", "jself/top.txt"] {
            assert_eq!(open(&t, p, engine), Err(Refusal::Symlink), "{p} ({engine:?})");
        }
        assert_eq!(t.root.open_dir("jdir").map(|_| ()), Err(Refusal::Symlink));
    }
    if symlink_file(&t.path.join("lfile"), &t.outside.join("secret.txt"))
        && symlink_dir(&t.path.join("ldir"), &t.outside)
    {
        for engine in ENGINES {
            assert_eq!(open(&t, "lfile", engine), Err(Refusal::Symlink));
            assert_eq!(open(&t, "ldir/top.txt", engine), Err(Refusal::Symlink));
        }
    }
    let (entries, more) = read_entries(&t.root.open_self().unwrap().file, 100).unwrap();
    assert!(!more);
    let kind = |n: &str| entries.iter().find(|e| e.name == n).map(|e| e.kind);
    assert_eq!(kind("jdir"), Some(EntryKind::Link));
    assert_eq!(kind("docs"), Some(EntryKind::Dir));
    assert_eq!(kind("top.txt"), Some(EntryKind::File));
    assert!(entries.iter().all(|e| e.name != "." && e.name != ".."));
}

#[test]
fn a_root_that_is_a_junction_is_refused_unless_the_runner_named_it() {
    let t = tree();
    let j = t.path.parent().unwrap().join("jroot");
    junction(&j, &t.path);
    assert_eq!(Root::open(&j).map(|_| ()), Err(Refusal::Symlink));
    let trusted = Root::open_trusted(&j).unwrap();
    assert_eq!(trusted.real(), t.root.real());
    assert!(trusted.is_current());
    assert_eq!(
        Root::open(Path::new(r"\\localhost\c$")).map(|_| ()),
        Err(Refusal::Outside)
    );
}

#[test]
fn hard_links_secrets_case_and_short_names() {
    let t = tree();
    for engine in ENGINES {
        assert_eq!(open(&t, "hard.txt", engine), Err(Refusal::Linked));
        for p in [".env", ".ENV", ".Env"] {
            assert!(matches!(open(&t, p, engine), Err(Refusal::Secret(_))), "{p}");
        }
    }
    // Another spelling is reported by its stored name.
    let o = t.root.open_file("DOCS/A.MD", NO_LIMIT).unwrap();
    assert_eq!(o.rel, "docs/a.md");
    // A short (8.3) name, where the volume has them: the stored long name is what is checked.
    std::fs::create_dir(t.path.join(".git")).unwrap();
    std::fs::write(t.path.join(".git").join("config"), "[core]\n").unwrap();
    std::fs::write(t.path.join("credentials.json"), "{}\n").unwrap();
    for short in ["GIT~1/config", "CREDEN~1.JSO"] {
        match t.root.open_file(short, NO_LIMIT) {
            Ok(o) => panic!("{short} opened as {}", o.rel),
            Err(r) => assert!(matches!(r, Refusal::Secret(_) | Refusal::NotFound), "{short}: {r:?}"),
        }
    }
}

#[test]
fn writes_never_follow_and_never_replace() {
    let t = tree();
    let p = t.root.open_parent("docs/new.md").unwrap();
    assert_eq!(p.kind().unwrap(), Kind::Missing);
    let (mut f, tmp) = p.temp(0o600).unwrap();
    std::io::Write::write_all(&mut f, b"new\n").unwrap();
    drop(f);
    p.rename_noreplace(&tmp, &p).unwrap();
    assert_eq!(p.kind().unwrap(), Kind::File);
    // A second no-replace rename onto it is refused.
    let (_, tmp2) = p.temp(0o600).unwrap();
    assert_eq!(p.rename_noreplace(&tmp2, &p), Err(libc::EEXIST));
    // Replace swaps in the new content.
    let id = p.identity_of(p.cname()).unwrap();
    p.replace(&tmp2).unwrap();
    assert_ne!(p.identity_of(p.cname()).unwrap(), id);
    // A junction is a link to the writer, and deleting it removes only the junction.
    let j = t.root.open_parent("jdir").unwrap();
    assert_eq!(j.kind().unwrap(), Kind::Link);
    assert_eq!(
        t.root.open_parent("jdir/secret.txt").map(|_| ()).unwrap_err(),
        Refusal::Symlink
    );
    j.unlink(j.cname(), true).unwrap();
    assert_eq!(std::fs::read_to_string(t.outside.join("secret.txt")).unwrap(), DECOY);
    let d = t.root.open_parent("made").unwrap();
    d.mkdir().unwrap();
    assert_eq!(d.kind().unwrap(), Kind::Dir);
    d.unlink(d.cname(), true).unwrap();
    assert_eq!(d.kind().unwrap(), Kind::Missing);
}

#[test]
fn a_file_over_the_limit_is_too_large() {
    let t = tree();
    let small = Limits { max_size: Some(2) };
    assert_eq!(
        t.root.open_file("top.txt", small).map(|_| ()),
        Err(Refusal::TooLarge { size: 4, max: 2 })
    );
}
