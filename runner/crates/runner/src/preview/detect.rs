//! Which TCP ports a session's processes listen on (docs/protocol.md "Live
//! previews", design previews-and-schedules.md §6.1, D-PS4 (a)).
//!
//! Only sockets in `LISTEN` on loopback or the wildcard address count, and
//! only when the process holding them descends from a live pane's own
//! process (or is it). A port held by anything else (the runner, a system
//! service, another user's process) is never offered.
//!
//! Linux: `/proc/net/tcp{,6}` gives the listening sockets' inodes; the
//! processes under each pane (from every `/proc/<pid>/stat`'s parent) are
//! searched for those inodes in `/proc/<pid>/fd`. macOS: `lsof` lists the
//! listening sockets with their pids, and each pid's parents are walked up
//! to a pane. Windows is not supported (no ports are offered).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;

/// One port a session's process listens on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Found {
    pub session: String,
    pub port: u16,
    pub name: String,
    pub pid: u32,
}

/// Processes searched under one pane (a bound, not a limit anyone meets).
const MAX_TREE: usize = 4096;
/// Parents walked from a listening process (macOS) or for its name.
const MAX_DEPTH: usize = 64;

/// The listening sockets in a `/proc/net/tcp` or `tcp6` table that are on
/// loopback or the wildcard address: inode → port.
pub fn parse_proc_net_tcp(text: &str, v6: bool) -> Vec<(u64, u16)> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 || f[3] != "0A" {
            continue; // not LISTEN
        }
        let Some((addr, port)) = f[1].split_once(':') else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(port, 16) else {
            continue;
        };
        let Ok(inode) = f[9].parse::<u64>() else { continue };
        if port == 0 || inode == 0 {
            continue;
        }
        let local = if v6 { v6_local(addr) } else { v4_local(addr) };
        if local == Some(true) {
            out.push((inode, port));
        }
    }
    out
}

/// The address as the kernel prints it: each 32-bit word in host order.
fn words(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(8) {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(8) {
        let w = u32::from_str_radix(hex.get(i..i + 8)?, 16).ok()?;
        out.extend_from_slice(&w.to_ne_bytes());
    }
    Some(out)
}

fn v4_local(hex: &str) -> Option<bool> {
    let b = words(hex)?;
    if b.len() != 4 {
        return None;
    }
    Some(b[0] == 127 || b == [0, 0, 0, 0])
}

fn v6_local(hex: &str) -> Option<bool> {
    let b = words(hex)?;
    if b.len() != 16 {
        return None;
    }
    let ip = std::net::Ipv6Addr::from(<[u8; 16]>::try_from(b.as_slice()).ok()?);
    if ip.is_loopback() || ip.is_unspecified() {
        return Some(true);
    }
    Some(
        ip.to_ipv4_mapped()
            .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified()),
    )
}

/// `(comm, ppid)` of a `/proc/<pid>/stat` line.
fn parse_stat(stat: &str) -> Option<(String, u32)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?.to_string();
    let ppid = stat.get(close + 1..)?.split_whitespace().nth(1)?.parse().ok()?;
    Some((comm, ppid))
}

fn argv(root: &Path, pid: u32) -> Vec<String> {
    let raw = std::fs::read(root.join(pid.to_string()).join("cmdline")).unwrap_or_default();
    raw.split(|&b| b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect()
}

/// Linux: every port a pane's process tree listens on. `panes` is
/// `(session, the pane's own pid)`; `root` is `/proc` (tests: a fake one).
pub fn scan_linux(root: &Path, panes: &[(String, u32)]) -> Vec<Found> {
    if panes.is_empty() {
        return Vec::new();
    }
    let mut listen: HashMap<u64, u16> = HashMap::new();
    for (file, v6) in [("tcp", false), ("tcp6", true)] {
        if let Ok(t) = std::fs::read_to_string(root.join("net").join(file)) {
            listen.extend(parse_proc_net_tcp(&t, v6));
        }
    }
    if listen.is_empty() {
        return Vec::new();
    }
    // The process table: pid → (comm, ppid), and children by parent.
    let mut procs: HashMap<u32, (String, u32)> = HashMap::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
                continue;
            };
            if let Some((comm, ppid)) = parse_stat(&stat) {
                children.entry(ppid).or_default().push(pid);
                procs.insert(pid, (comm, ppid));
            }
        }
    }
    let mut found: BTreeMap<(String, u16), Found> = BTreeMap::new();
    for (session, top) in panes {
        if !procs.contains_key(top) {
            continue;
        }
        let mut queue = VecDeque::from([*top]);
        let mut seen = HashSet::new();
        while let Some(pid) = queue.pop_front() {
            if !seen.insert(pid) || seen.len() > MAX_TREE {
                continue;
            }
            queue.extend(children.get(&pid).into_iter().flatten().copied());
            let Ok(fds) = std::fs::read_dir(root.join(pid.to_string()).join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                let Ok(target) = std::fs::read_link(fd.path()) else {
                    continue;
                };
                let t = target.to_string_lossy();
                let Some(inode) = t
                    .strip_prefix("socket:[")
                    .and_then(|s| s.strip_suffix(']'))
                    .and_then(|s| s.parse::<u64>().ok())
                else {
                    continue;
                };
                let Some(&port) = listen.get(&inode) else { continue };
                found.entry((session.clone(), port)).or_insert_with(|| {
                    // Nearest first: the owner, then its parents up to the pane.
                    let mut argvs = Vec::new();
                    let mut p = pid;
                    for _ in 0..MAX_DEPTH {
                        argvs.push(argv(root, p));
                        if p == *top {
                            break;
                        }
                        match procs.get(&p) {
                            Some((_, pp)) if *pp > 1 => p = *pp,
                            _ => break,
                        }
                    }
                    let comm = procs.get(&pid).map(|(c, _)| c.as_str()).unwrap_or("");
                    Found {
                        session: session.clone(),
                        port,
                        name: tmuxedo_protocol::preview::display_name(&argvs, comm, port),
                        pid,
                    }
                });
            }
        }
    }
    found.into_values().collect()
}

/// `lsof -nP -iTCP -sTCP:LISTEN -FpPn` output: (pid, port) of each listening
/// socket on loopback or the wildcard address.
pub fn parse_lsof(text: &str) -> Vec<(u32, u16)> {
    let mut out = Vec::new();
    let mut pid = 0u32;
    for line in text.lines() {
        let (tag, rest) = line.split_at(line.len().min(1));
        match tag {
            "p" => pid = rest.parse().unwrap_or(0),
            "n" if pid > 0 => {
                let Some((host, port)) = rest.rsplit_once(':') else {
                    continue;
                };
                let Ok(port) = port.parse::<u16>() else { continue };
                let host = host.trim_start_matches('[').trim_end_matches(']');
                let local = host == "*"
                    || host == "localhost"
                    || host.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
                        std::net::IpAddr::V4(v) => v.is_loopback() || v.is_unspecified(),
                        std::net::IpAddr::V6(v) => {
                            v.is_loopback()
                                || v.is_unspecified()
                                || v.to_ipv4_mapped()
                                    .is_some_and(|m| m.is_loopback() || m.is_unspecified())
                        }
                    });
                if local && port > 0 {
                    out.push((pid, port));
                }
            }
            _ => {}
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Map listening `(pid, port)`s to panes by walking each pid's parents.
/// `parent` and `process` read the process table (tests: fakes).
pub fn map_to_panes(
    listening: &[(u32, u16)],
    panes: &[(String, u32)],
    parent: impl Fn(u32) -> Option<u32>,
    process: impl Fn(u32) -> Option<(String, Vec<String>)>,
) -> Vec<Found> {
    let tops: HashMap<u32, &str> = panes.iter().map(|(s, p)| (*p, s.as_str())).collect();
    let mut found: BTreeMap<(String, u16), Found> = BTreeMap::new();
    for &(pid, port) in listening {
        let mut chain = vec![pid];
        let mut p = pid;
        let mut session = tops.get(&p).copied();
        while session.is_none() && chain.len() < MAX_DEPTH {
            match parent(p) {
                Some(pp) if pp > 1 && pp != p => {
                    p = pp;
                    chain.push(p);
                    session = tops.get(&p).copied();
                }
                _ => break,
            }
        }
        let Some(session) = session else { continue };
        found.entry((session.to_string(), port)).or_insert_with(|| {
            let mut comm = String::new();
            let argvs: Vec<Vec<String>> = chain
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let (c, a) = process(*p).unwrap_or_default();
                    if i == 0 {
                        comm = c;
                    }
                    a
                })
                .collect();
            Found {
                session: session.to_string(),
                port,
                name: tmuxedo_protocol::preview::display_name(&argvs, &comm, port),
                pid,
            }
        });
    }
    found.into_values().collect()
}

/// This machine's scan (Linux `/proc`, macOS `lsof`; nothing elsewhere).
pub fn scan(proc_root: &Path, panes: &[(String, u32)]) -> Vec<Found> {
    if panes.is_empty() {
        return Vec::new();
    }
    #[cfg(target_os = "linux")]
    {
        scan_linux(proc_root, panes)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = proc_root;
        let out = std::process::Command::new("lsof")
            .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-FpPn"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        let Ok(out) = out else { return Vec::new() };
        let listening = parse_lsof(&String::from_utf8_lossy(&out.stdout));
        map_to_panes(&listening, panes, tmuxedo_detect::platform::parent, |p| {
            tmuxedo_detect::platform::process(p).map(|x| (x.name, x.argv))
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = proc_root;
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le_v4(a: [u8; 4]) -> String {
        format!("{:08X}", u32::from_ne_bytes(a))
    }

    fn table(rows: &[(String, u16, &str, u64)]) -> String {
        let mut s =
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n"
                .to_string();
        for (i, (addr, port, st, inode)) in rows.iter().enumerate() {
            s.push_str(&format!(
                "   {i}: {addr}:{port:04X} 00000000:0000 {st} 00000000:00000000 00:00000000 00000000  1000        0 {inode} 1 0000000000000000 100 0 0 10 0\n"
            ));
        }
        s
    }

    #[test]
    fn v4_listen_on_loopback_or_wildcard_only() {
        let t = table(&[
            (le_v4([127, 0, 0, 1]), 5173, "0A", 11),
            (le_v4([0, 0, 0, 0]), 3000, "0A", 12),
            (le_v4([203, 0, 113, 7]), 8080, "0A", 13), // a public address: not offered
            (le_v4([127, 0, 0, 1]), 5174, "01", 14),   // ESTABLISHED
            (le_v4([127, 0, 0, 53]), 53, "0A", 15),
        ]);
        assert_eq!(parse_proc_net_tcp(&t, false), vec![(11, 5173), (12, 3000), (15, 53)]);
    }

    #[test]
    fn v6_loopback_wildcard_and_mapped() {
        let w = |b: [u8; 16]| -> String {
            b.chunks(4)
                .map(|c| format!("{:08X}", u32::from_ne_bytes([c[0], c[1], c[2], c[3]])))
                .collect()
        };
        let lo: std::net::Ipv6Addr = "::1".parse().unwrap();
        let any: std::net::Ipv6Addr = "::".parse().unwrap();
        let mapped: std::net::Ipv6Addr = "::ffff:127.0.0.1".parse().unwrap();
        let lan: std::net::Ipv6Addr = "2001:db8::1".parse().unwrap();
        let t = table(&[
            (w(lo.octets()), 1, "0A", 1),
            (w(any.octets()), 2, "0A", 2),
            (w(mapped.octets()), 3, "0A", 3),
            (w(lan.octets()), 4, "0A", 4),
        ]);
        assert_eq!(parse_proc_net_tcp(&t, true), vec![(1, 1), (2, 2), (3, 3)]);
    }

    #[test]
    fn junk_lines_are_skipped() {
        assert!(parse_proc_net_tcp("header\nnonsense\n   0: zz:zz 0 0A\n", false).is_empty());
    }

    #[test]
    fn lsof_output() {
        let text = "p100\nf5\nn127.0.0.1:5173\nf6\nn[::1]:5173\np200\nf3\nn*:3000\np300\nf4\nn203.0.113.5:8080\np400\nf9\nn[::]:9000\n";
        assert_eq!(parse_lsof(text), vec![(100, 5173), (200, 3000), (400, 9000)]);
    }

    #[test]
    fn mapping_walks_parents_to_a_pane_only() {
        // 10 = pane shell; 11 = npm run dev; 12 = node vite (listens). 50 = a stray server.
        let parents: HashMap<u32, u32> = [(12, 11), (11, 10), (10, 1), (50, 1)].into();
        let procs: HashMap<u32, (String, Vec<String>)> = [
            (12, ("node".into(), vec!["node".into(), "vite".into()])),
            (11, ("npm".into(), vec!["npm".into(), "run".into(), "dev".into()])),
            (10, ("bash".into(), vec!["bash".into()])),
            (50, ("nginx".into(), vec!["nginx".into()])),
        ]
        .into();
        let got = map_to_panes(
            &[(12, 5173), (50, 80)],
            &[("w1:p1".into(), 10)],
            |p| parents.get(&p).copied(),
            |p| procs.get(&p).cloned(),
        );
        assert_eq!(
            got,
            vec![Found {
                session: "w1:p1".into(),
                port: 5173,
                name: "dev".into(),
                pid: 12
            }]
        );
    }

    /// A fake /proc: a pane (pid 100) with a child (101) holding socket 7 on
    /// 5173, and an outside process (200) holding socket 8 on 3000.
    #[test]
    fn linux_scan_on_a_fake_proc() {
        let dir = std::env::temp_dir().join(format!("tmuxedo-preview-proc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("net")).unwrap();
        std::fs::write(
            dir.join("net/tcp"),
            table(&[
                (le_v4([127, 0, 0, 1]), 5173, "0A", 7),
                (le_v4([0, 0, 0, 0]), 3000, "0A", 8),
            ]),
        )
        .unwrap();
        let proc_ = |pid: u32, ppid: u32, comm: &str, argv: &[&str], sockets: &[u64]| {
            let p = dir.join(pid.to_string());
            std::fs::create_dir_all(p.join("fd")).unwrap();
            std::fs::write(p.join("stat"), format!("{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 0")).unwrap();
            std::fs::write(p.join("cmdline"), argv.join("\0")).unwrap();
            for (i, s) in sockets.iter().enumerate() {
                crate::platform::fs::symlink(format!("socket:[{s}]"), p.join("fd").join((i + 3).to_string())).unwrap();
            }
        };
        proc_(100, 1, "bash", &["bash"], &[]);
        proc_(101, 100, "node", &["node", "server.mjs"], &[7]);
        proc_(200, 1, "nginx", &["nginx"], &[8]);
        let got = scan_linux(&dir, &[("w1:p1".into(), 100)]);
        assert_eq!(
            got,
            vec![Found {
                session: "w1:p1".into(),
                port: 5173,
                name: "node".into(),
                pid: 101
            }]
        );
        // The outside process's port is never offered, even with it "in" another pane id that does not exist.
        assert!(scan_linux(&dir, &[("w1:p2".into(), 999)]).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
