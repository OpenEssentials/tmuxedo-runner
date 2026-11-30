//! Linux: everything from `/proc` (docs/design/agent-detection.md §12).

use super::{Job, JobCache, Process, FULL_SCAN_EVERY};
use std::path::PathBuf;
use std::time::Instant;

/// A `/proc` tree; tests point it at a fake one.
#[derive(Debug, Clone)]
pub struct Procfs {
    pub root: PathBuf,
}

impl Default for Procfs {
    fn default() -> Self {
        Procfs {
            root: PathBuf::from("/proc"),
        }
    }
}

/// `comm` and the fields after it in `/proc/<pid>/stat`.
pub(crate) fn parse_stat(stat: &str) -> Option<(String, Vec<&str>)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?.to_string();
    Some((comm, stat[close + 1..].split_whitespace().collect()))
}

/// Field `i` (0 = state, 2 = pgrp, 5 = tpgid) as a positive pid.
fn pid_field(fields: &[&str], i: usize) -> Option<u32> {
    let v: i64 = fields.get(i)?.parse().ok()?;
    u32::try_from(v).ok().filter(|&v| v > 0)
}

impl Procfs {
    fn stat(&self, pid: u32) -> Option<String> {
        std::fs::read_to_string(self.root.join(pid.to_string()).join("stat")).ok()
    }

    fn argv(&self, pid: u32) -> Vec<String> {
        let raw = std::fs::read(self.root.join(pid.to_string()).join("cmdline")).unwrap_or_default();
        raw.split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect()
    }

    fn link(&self, pid: u32, rel: &str) -> Option<String> {
        let target = std::fs::read_link(self.root.join(pid.to_string()).join(rel)).ok()?;
        Some(target.display().to_string())
    }

    /// The `tpgid` of the shell's terminal.
    pub fn foreground_pgid(&self, shell_pid: u32) -> Option<u32> {
        let stat = self.stat(shell_pid)?;
        let (_, fields) = parse_stat(&stat)?;
        pid_field(&fields, 5)
    }

    pub fn foreground_job(&self, shell_pid: u32) -> Option<Job> {
        let pgid = self.foreground_pgid(shell_pid)?;
        self.job(pgid, self.scan(pgid)?)
    }

    /// Every process in group `pgid`, with its `comm`: one `stat` read per
    /// process on the machine (a thousand or more on a busy one).
    fn scan(&self, pgid: u32) -> Option<Vec<(u32, String)>> {
        let mut members = vec![];
        for entry in std::fs::read_dir(&self.root).ok()?.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            // The process may be gone by now, or not a well-formed stat: skip it.
            if let Some(name) = self.member(pid, pgid) {
                members.push((pid, name));
            }
        }
        Some(members)
    }

    /// `comm` of `pid` when it is in group `pgid`.
    fn member(&self, pid: u32, pgid: u32) -> Option<String> {
        let stat = self.stat(pid)?;
        let (name, fields) = parse_stat(&stat)?;
        (pid_field(&fields, 2) == Some(pgid)).then_some(name)
    }

    /// The children of every thread of `pid` (`/proc/<pid>/task/*/children`);
    /// None when the kernel has no `children` files (CONFIG_PROC_CHILDREN off).
    fn children(&self, pid: u32) -> Option<Vec<u32>> {
        let tasks = self.root.join(pid.to_string()).join("task");
        let mut out = vec![];
        let mut any = false;
        for t in std::fs::read_dir(&tasks).into_iter().flatten().flatten() {
            if let Ok(s) = std::fs::read_to_string(t.path().join("children")) {
                any = true;
                out.extend(s.split_whitespace().filter_map(|c| c.parse::<u32>().ok()));
            }
        }
        // A process that is gone has no tasks: no children, not "unsupported".
        (any || !tasks.exists()).then_some(out)
    }

    /// Group `pgid`'s members found from the processes it had last time: the
    /// group's leader, the shell's children (a pipeline's other members) and
    /// each member's children, kept while they stay in the group. None when
    /// the kernel cannot list children.
    fn walk(&self, shell_pid: u32, pgid: u32, known: &[u32]) -> Option<Vec<(u32, String)>> {
        let mut queue: Vec<u32> = known.to_vec();
        queue.push(pgid);
        queue.extend(self.children(shell_pid)?);
        let mut seen = std::collections::HashSet::new();
        let mut members = vec![];
        while let Some(pid) = queue.pop() {
            if !seen.insert(pid) {
                continue;
            }
            if let Some(name) = self.member(pid, pgid) {
                members.push((pid, name));
                queue.extend(self.children(pid)?);
            }
        }
        Some(members)
    }

    fn job(&self, pgid: u32, members: Vec<(u32, String)>) -> Option<Job> {
        let mut processes: Vec<Process> = members
            .into_iter()
            .map(|(pid, name)| Process {
                pid,
                name,
                argv: self.argv(pid),
            })
            .collect();
        processes.sort_by_key(|p| p.pid);
        (!processes.is_empty()).then_some(Job { pgid, processes })
    }

    /// [`Procfs::foreground_job`] for a caller that asks every few hundred ms:
    /// the whole of `/proc` is scanned only when the foreground group changes
    /// and every [`FULL_SCAN_EVERY`]; in between the group's members are
    /// followed from the last answer (a handful of reads, not one per process
    /// on the machine). Same answer for every job a shell starts; a process
    /// that joins the group without descending from it shows up at the next
    /// full scan.
    pub fn foreground_job_cached(&self, shell_pid: u32, cache: &mut JobCache, now: Instant) -> Option<Job> {
        let Some(pgid) = self.foreground_pgid(shell_pid) else {
            *cache = JobCache::default();
            return None;
        };
        let fresh = cache.pgid == Some(pgid) && cache.full_at.is_some_and(|t| now.duration_since(t) < FULL_SCAN_EVERY);
        let walked = if fresh {
            self.walk(shell_pid, pgid, &cache.pids)
        } else {
            None
        };
        let members = match walked {
            Some(m) => m,
            None => {
                cache.full_at = Some(now);
                self.scan(pgid)?
            }
        };
        cache.pgid = Some(pgid);
        cache.pids = members.iter().map(|(p, _)| *p).collect();
        self.job(pgid, members)
    }

    pub fn cwd(&self, pid: u32) -> Option<String> {
        self.link(pid, "cwd")
    }

    /// A process's parent pid (`ppid`, field 1 after `comm`); None for pid 1's 0 or a gone process.
    pub fn parent(&self, pid: u32) -> Option<u32> {
        let stat = self.stat(pid)?;
        let (_, fields) = parse_stat(&stat)?;
        pid_field(&fields, 1)
    }

    /// One process: its `comm` and argv.
    pub fn process(&self, pid: u32) -> Option<Process> {
        let stat = self.stat(pid)?;
        let (name, _) = parse_stat(&stat)?;
        Some(Process {
            pid,
            name,
            argv: self.argv(pid),
        })
    }

    pub fn tty(&self, pid: u32) -> Option<String> {
        self.link(pid, "fd/0")
    }
}

pub fn foreground_job(shell_pid: u32) -> Option<Job> {
    Procfs::default().foreground_job(shell_pid)
}

pub fn foreground_job_cached(shell_pid: u32, cache: &mut JobCache, now: Instant) -> Option<Job> {
    Procfs::default().foreground_job_cached(shell_pid, cache, now)
}

pub fn cwd(pid: u32) -> Option<String> {
    Procfs::default().cwd(pid)
}

pub fn tty(pid: u32) -> Option<String> {
    Procfs::default().tty(pid)
}

pub fn parent(pid: u32) -> Option<u32> {
    Procfs::default().parent(pid)
}

pub fn process(pid: u32) -> Option<Process> {
    Procfs::default().process(pid)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))] // the tests themselves are not product code
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    /// A fake /proc: `(pid, stat, cmdline)`.
    fn fake(entries: &[(&str, &str, &[u8])]) -> (tempfile::TempDir, Procfs) {
        let dir = tempfile::tempdir().unwrap();
        for (pid, stat, cmdline) in entries {
            let p = dir.path().join(pid);
            fs::create_dir_all(&p).unwrap();
            if !stat.is_empty() {
                fs::write(p.join("stat"), stat).unwrap();
            }
            fs::write(p.join("cmdline"), cmdline).unwrap();
        }
        let fs = Procfs {
            root: dir.path().to_path_buf(),
        };
        (dir, fs)
    }

    #[test]
    fn parent_and_process_from_a_fake_proc() {
        let (_d, fs) = fake(&[
            ("10", "10 (bash) S 1 10 10 34816 20 0", b"bash\0"),
            (
                "20",
                "20 (claude) S 10 20 10 34816 20 0",
                b"/usr/bin/claude\0--resume\0x\0",
            ),
            ("1", "1 (init) S 0 1 1 0 -1 0", b"/sbin/init\0"),
            ("30", "", b""),
            ("31", "garbage without parens", b"x\0"),
        ]);
        assert_eq!(fs.parent(20), Some(10));
        assert_eq!(fs.parent(10), Some(1));
        assert_eq!(fs.parent(1), None, "ppid 0");
        assert_eq!(fs.parent(30), None, "no stat");
        assert_eq!(fs.parent(99), None, "gone");
        let p = fs.process(20).unwrap();
        assert_eq!((p.name.as_str(), p.argv.len()), ("claude", 3));
        assert!(fs.process(30).is_none());
        assert!(fs.process(31).is_none(), "a stat it cannot read");
        assert!(fs.parent(31).is_none());
        let me = std::process::id();
        assert!(parent(me).is_some());
        assert_eq!(process(me).map(|p| p.pid), Some(me));
    }

    #[test]
    fn stat_parsing_handles_parens_and_spaces_in_comm() {
        let (comm, f) = parse_stat("42 (my (odd) name) S 1 42 42 34816 77 4194560").unwrap();
        assert_eq!(comm, "my (odd) name");
        assert_eq!(f[0], "S");
        assert_eq!(pid_field(&f, 2), Some(42));
        assert_eq!(pid_field(&f, 5), Some(77));
        assert_eq!(pid_field(&f, 40), None);
        assert!(parse_stat("no parens").is_none());
        assert!(parse_stat("1 (x").is_none());
        assert!(parse_stat("1 )x(").is_none(), "close before open");
        let (_, f) = parse_stat("1 (x) S 1 1 1 0 -1").unwrap();
        assert_eq!(pid_field(&f, 5), None, "no controlling terminal");
        let (_, f) = parse_stat("1 (x) S 1 1 1 0 0").unwrap();
        assert_eq!(pid_field(&f, 5), None);
        let (_, f) = parse_stat("1 (x) S 1 1 1 0 zz").unwrap();
        assert_eq!(pid_field(&f, 5), None);
        let (_, f) = parse_stat("1 (x) S 1 1 1 0 99999999999").unwrap();
        assert_eq!(pid_field(&f, 5), None, "out of range");
    }

    #[test]
    fn foreground_job_from_a_fake_proc() {
        let (_d, fs) = fake(&[
            ("100", "100 (bash) S 1 100 100 34816 200 0", b"bash\0"),
            (
                "200",
                "200 (claude) S 100 200 100 34816 200 0",
                b"/usr/bin/claude\0--resume\0\0",
            ),
            ("201", "201 (node) S 200 200 100 34816 200 0", b""),
            ("300", "300 (other) S 1 300 300 0 -1 0", b"other\0"),
            ("400", "", b""),
            ("401", "garbage", b""),
            ("self", "", b""),
        ]);
        fs::write(fs.root.join("uptime"), "1 2").unwrap();
        let job = fs.foreground_job(100).unwrap();
        assert_eq!(job.pgid, 200);
        assert_eq!(
            job.processes,
            vec![
                Process {
                    pid: 200,
                    name: "claude".into(),
                    argv: vec!["/usr/bin/claude".into(), "--resume".into()]
                },
                Process {
                    pid: 201,
                    name: "node".into(),
                    argv: vec![]
                },
            ]
        );
        assert!(fs.foreground_job(300).is_none(), "no terminal");
        assert!(fs.foreground_job(400).is_none(), "no stat");
        assert!(fs.foreground_job(401).is_none(), "bad stat");
        assert!(fs.foreground_job(999).is_none(), "no such pid");
    }

    #[test]
    fn empty_group_is_no_job() {
        let (_d, fs) = fake(&[("100", "100 (bash) S 1 100 100 34816 555 0", b"bash\0")]);
        assert!(fs.foreground_job(100).is_none());
    }

    #[test]
    fn unlistable_root_is_no_job() {
        use std::os::unix::fs::PermissionsExt;
        let (d, fs) = fake(&[("100", "100 (bash) S 1 100 100 34816 100 0", b"bash\0")]);
        assert_eq!(fs.foreground_job(100).unwrap().processes.len(), 1);
        // Execute-only: the shell's stat is readable by path, the directory cannot be listed.
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o100)).unwrap();
        let listable = fs::read_dir(d.path()).is_ok(); // true when the tests run as root
        let job = fs.foreground_job(100);
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(fs.foreground_pgid(100), Some(100));
        if !listable {
            assert!(job.is_none());
        }
    }

    #[test]
    fn cwd_and_tty_are_links() {
        let (d, fs) = fake(&[("7", "7 (x) S 1 7 7 0 -1 0", b"x\0")]);
        std::os::unix::fs::symlink("/work/dir", d.path().join("7/cwd")).unwrap();
        fs::create_dir(d.path().join("7/fd")).unwrap();
        std::os::unix::fs::symlink("/dev/pts/3", d.path().join("7/fd/0")).unwrap();
        assert_eq!(fs.cwd(7).as_deref(), Some("/work/dir"));
        assert_eq!(fs.tty(7).as_deref(), Some("/dev/pts/3"));
        assert_eq!(fs.cwd(8), None);
        assert_eq!(fs.tty(8), None);
    }

    #[test]
    fn real_proc_defaults() {
        assert_eq!(Procfs::default().root, PathBuf::from("/proc"));
        let me = std::process::id();
        assert!(cwd(me).is_some());
        // stdin of the test harness may or may not be a terminal; the call must not panic.
        let _ = tty(me);
        assert!(foreground_job(u32::MAX).is_none());
        let mut cache = JobCache::default();
        assert!(foreground_job_cached(u32::MAX, &mut cache, Instant::now()).is_none());
        // This test's own process: its group is found, by a scan and then by the walk.
        let mut t = None;
        for _ in 0..2 {
            let job = Procfs::default().foreground_job_cached(me, &mut cache, Instant::now());
            t = t.or(cache.full_at);
            assert_eq!(cache.full_at, t, "the second answer follows the first");
            let _ = job;
        }
    }

    /// `pid`'s threads and the children each forked: `(tid, "c1 c2")`.
    fn children(root: &std::path::Path, pid: &str, tasks: &[(&str, Option<&str>)]) {
        for (tid, kids) in tasks {
            let t = root.join(pid).join("task").join(tid);
            fs::create_dir_all(&t).unwrap();
            if let Some(k) = kids {
                fs::write(t.join("children"), k).unwrap();
            }
        }
    }

    /// A shell (100) running `claude | tee` (group 200: 200 and its pipe
    /// partner 202, both the shell's children); claude's node child 201.
    fn pipeline() -> (tempfile::TempDir, Procfs) {
        let (d, fs) = fake(&[
            ("100", "100 (bash) S 1 100 100 34816 200 0", b"bash\0"),
            ("200", "200 (claude) S 100 200 100 34816 200 0", b"claude\0"),
            ("201", "201 (node) S 200 200 100 34816 200 0", b"node\0"),
            ("202", "202 (tee) S 100 200 100 34816 200 0", b"tee\0"),
            ("300", "300 (bg) S 100 300 100 34816 200 0", b"bg\0"),
        ]);
        children(d.path(), "100", &[("100", Some("200 202 300"))]);
        // claude has two threads; the second forked node.
        children(d.path(), "200", &[("200", Some("")), ("210", Some("201 x"))]);
        children(d.path(), "201", &[("201", Some(""))]);
        children(d.path(), "202", &[("202", Some(""))]);
        (d, fs)
    }

    fn pids(job: &Option<Job>) -> Vec<u32> {
        job.iter().flat_map(|j| j.processes.iter().map(|p| p.pid)).collect()
    }

    #[test]
    fn a_cached_job_scans_once_then_follows_the_group() {
        let (d, fs) = pipeline();
        let t0 = Instant::now();
        let mut c = JobCache::default();
        let first = fs.foreground_job_cached(100, &mut c, t0);
        assert_eq!(first, fs.foreground_job(100), "the first answer is the scan's");
        assert_eq!(pids(&first), [200, 201, 202]);
        assert_eq!((c.pgid, c.full_at), (Some(200), Some(t0)));

        // claude forks a tool in its group; another process joins the group
        // from outside it (not a descendant): the walk finds the first only.
        fs::write(d.path().join("200/task/200/children"), "203").unwrap();
        for (pid, stat) in [
            ("203", "203 (sh) S 200 200 100 34816 200 0"),
            ("400", "400 (x) S 1 200 100 0 -1 0"),
        ] {
            fs::create_dir_all(d.path().join(pid)).unwrap();
            fs::write(d.path().join(pid).join("stat"), stat).unwrap();
        }
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(pids(&fs.foreground_job_cached(100, &mut c, t1)), [200, 201, 202, 203]);
        assert_eq!(c.full_at, Some(t0), "no scan");
        // Exec within the group: the new name is read.
        fs::write(d.path().join("201/stat"), "201 (claude-x) S 200 200 100 34816 200 0").unwrap();
        let job = fs.foreground_job_cached(100, &mut c, t1);
        assert_eq!(job.unwrap().processes[1].name, "claude-x");
        // A member that left: gone.
        fs::remove_dir_all(d.path().join("203")).unwrap();
        assert_eq!(pids(&fs.foreground_job_cached(100, &mut c, t1)), [200, 201, 202]);
        // The periodic scan finds the outsider.
        let t2 = t0 + FULL_SCAN_EVERY;
        assert_eq!(pids(&fs.foreground_job_cached(100, &mut c, t2)), [200, 201, 202, 400]);
        assert_eq!(c.full_at, Some(t2));
    }

    #[test]
    fn a_new_foreground_group_is_scanned() {
        let (d, fs) = pipeline();
        let t0 = Instant::now();
        let mut c = JobCache::default();
        fs.foreground_job_cached(100, &mut c, t0);
        // The job ended; the shell is in front again.
        fs::write(d.path().join("100/stat"), "100 (bash) S 1 100 100 34816 100 0").unwrap();
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(pids(&fs.foreground_job_cached(100, &mut c, t1)), [100]);
        assert_eq!((c.pgid, c.full_at), (Some(100), Some(t1)));
        // The same group again: walked (the shell is its own leader).
        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(pids(&fs.foreground_job_cached(100, &mut c, t2)), [100]);
        assert_eq!(c.full_at, Some(t1));
        // A group with no process left reads as none.
        fs::write(d.path().join("100/stat"), "100 (bash) S 1 100 100 34816 555 0").unwrap();
        assert!(fs.foreground_job_cached(100, &mut c, t2).is_none());
        assert_eq!(c.pids, Vec::<u32>::new());
        // No terminal: the cache is forgotten.
        fs::write(d.path().join("100/stat"), "100 (bash) S 1 100 100 0 -1 0").unwrap();
        assert!(fs.foreground_job_cached(100, &mut c, t2).is_none());
        assert_eq!(c, JobCache::default());
    }

    #[test]
    fn without_children_files_every_answer_is_a_scan() {
        let (d, fs) = pipeline();
        // A kernel without CONFIG_PROC_CHILDREN: task dirs, no `children`.
        fs::remove_file(d.path().join("100/task/100/children")).unwrap();
        let t0 = Instant::now();
        let mut c = JobCache::default();
        fs.foreground_job_cached(100, &mut c, t0);
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(pids(&fs.foreground_job_cached(100, &mut c, t1)), [200, 201, 202]);
        assert_eq!(c.full_at, Some(t1), "scanned again");
        // A member's children unreadable mid-walk: a scan as well.
        fs::write(d.path().join("100/task/100/children"), "200 202").unwrap();
        fs::remove_file(d.path().join("202/task/202/children")).unwrap();
        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(pids(&fs.foreground_job_cached(100, &mut c, t2)), [200, 201, 202]);
        assert_eq!(c.full_at, Some(t2));
        // A shell with no task dir at all (gone): no children, walked.
        fs::write(d.path().join("202/task/202/children"), "").unwrap();
        fs::remove_dir_all(d.path().join("100/task")).unwrap();
        let t3 = t2 + Duration::from_secs(1);
        assert_eq!(pids(&fs.foreground_job_cached(100, &mut c, t3)), [200, 201, 202]);
        assert_eq!(c.full_at, Some(t2), "walked from the leader");
    }

    #[cfg(unix)]
    #[test]
    fn a_cached_job_on_an_unlistable_proc() {
        use std::os::unix::fs::PermissionsExt;
        let (d, fs) = pipeline();
        let listable_as = std::fs::read_dir(d.path()).is_ok();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o300)).unwrap();
        let listable = std::fs::read_dir(d.path()).is_ok();
        let mut c = JobCache::default();
        let job = fs.foreground_job_cached(100, &mut c, Instant::now());
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(listable_as);
        if !listable {
            assert!(job.is_none());
        }
    }
}
