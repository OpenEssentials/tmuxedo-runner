//! Add-on event sinks (plan agent-events, item addon-events): an add-on that
//! declares `events: {on: [...], run | post}` gets tmuxedo's agent status
//! events on the machine, so a usage service learns a headless chat's limits
//! without tmuxedo knowing the service.
//!
//! - Which add-ons: the ones in this machine's kept plugin set (web sends
//!   only add-ons someone turned on) that an entry lists for the chat's agent
//!   and that have a part for it.
//! - What: the chat event as already stripped, masked and fitted (the same
//!   value the chat log keeps), wrapped as `{v: 1, type, at, agent, data}`.
//! - How: `run` is a command line (often `{file:bin/...}`) run with `sh -c`
//!   in the add-on's files folder, the event as one JSON line on stdin, a
//!   cleared environment (PATH, HOME, the add-on's plain env for that agent,
//!   `TMUXEDO_EVENT`); secrets are not passed. `post` is a loopback URL the
//!   event is POSTed to as `application/json`; it never leaves the machine.
//! - Limits: per add-on a bucket of [`BURST`] events refilled one per
//!   [`REFILL`], at most [`IN_FLIGHT`] deliveries at once, each stopped after
//!   [`TIMEOUT`]. What does not fit is dropped and counted, never queued.
//!   Trust is the add-on hooks' trust: the same curated definition, the same
//!   user's account; `net` still lists where the add-on itself sends.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tmuxedo_protocol::addon::{parse_addon, EnvValue, EventSink, KIND};
use tmuxedo_protocol::plugin_set::PluginSet;

/// Under the state folder: one folder per add-on with events, its files inside.
pub const DIR: &str = "addon-events";
pub const BURST: f64 = 10.0;
pub const REFILL: Duration = Duration::from_secs(2);
pub const IN_FLIGHT: usize = 2;
pub const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
enum Target {
    /// The command line, `{file:}` already resolved.
    Run(String),
    Post {
        addr: String,
        host: String,
        path: String,
    },
}

#[derive(Debug)]
struct Sink {
    name: String,
    on: Vec<String>,
    /// Agent → the add-on's plain environment for it.
    agents: BTreeMap<String, BTreeMap<String, String>>,
    target: Target,
    dir: PathBuf,
    tokens: f64,
    last: Instant,
    busy: Arc<AtomicUsize>,
    failed: Arc<AtomicU64>,
    dropped: u64,
}

impl Sink {
    /// The bucket: [`BURST`] at most, one more per [`REFILL`]; takes one.
    fn admit(&mut self, now: Instant) -> bool {
        let gained = now.saturating_duration_since(self.last).as_secs_f64() / REFILL.as_secs_f64();
        self.tokens = (self.tokens + gained).min(BURST);
        self.last = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

/// What [`Sinks::offer`] did with one event, per add-on (for tests and logs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offer {
    Sent(String),
    Dropped(String),
}

#[derive(Debug, Default)]
pub struct Sinks {
    list: Vec<Sink>,
}

fn post_target(url: &str) -> Option<Target> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = hostport.rsplit_once(':')?;
    let ip = match host {
        "127.0.0.1" | "localhost" => "127.0.0.1",
        "[::1]" => "[::1]",
        _ => return None,
    };
    Some(Target::Post {
        addr: format!("{ip}:{port}"),
        host: hostport.to_string(),
        path: path.to_string(),
    })
}

impl Sinks {
    /// The add-ons with events in `set`; their files written under
    /// `<state_dir>/addon-events/<name>/`. Rate state is kept per name.
    pub fn update(&mut self, set: Option<&PluginSet>, state_dir: &Path) {
        let root = state_dir.join(DIR);
        let mut next: Vec<Sink> = vec![];
        for item in set.map(|s| s.items.as_slice()).unwrap_or_default() {
            if item.kind != KIND || next.iter().any(|s| s.name == item.name) {
                continue;
            }
            let Ok(a) = parse_addon(&item.definition) else { continue };
            let Some(ev) = a.events.as_ref() else { continue };
            // The name is a folder here: one plain segment.
            if item.name.contains('/') || !tmuxedo_protocol::addon::valid_file_path(&item.name) {
                continue;
            }
            let set = set.expect("items came from it");
            let listed = |plugin: &str| {
                std::iter::once(&set.machine)
                    .chain(set.projects.values())
                    .filter_map(|scope| scope.get(plugin))
                    .any(|e| e.items.iter().any(|id| id == &item.id))
            };
            let dir = root.join(&item.name);
            let mut agents = BTreeMap::new();
            for (plugin, part) in &a.agents {
                if !listed(plugin) {
                    continue;
                }
                let env = part
                    .env
                    .iter()
                    .filter_map(|(k, v)| match v {
                        EnvValue::Text(t) => Some((k.clone(), crate::addon_gen::resolve_files(t, &dir, false))),
                        EnvValue::Secret(_) => None,
                    })
                    .collect();
                agents.insert(plugin.clone(), env);
            }
            if agents.is_empty() {
                continue;
            }
            let target = match &ev.sink {
                EventSink::Run(c) => Target::Run(crate::addon_gen::resolve_files(c, &dir, true)),
                EventSink::Post(u) => match post_target(u) {
                    Some(t) => t,
                    None => continue,
                },
            };
            if let Err(e) = write_files(&dir, &a.files) {
                crate::log!("add-on {}: writing its event files: {e}", item.name);
                continue;
            }
            let old = self.list.iter().position(|s| s.name == item.name);
            let old = old.map(|i| self.list.swap_remove(i));
            next.push(Sink {
                name: item.name.clone(),
                on: ev.on.clone(),
                agents,
                target,
                dir,
                tokens: old.as_ref().map_or(BURST, |o| o.tokens),
                last: old.as_ref().map_or_else(Instant::now, |o| o.last),
                busy: old.as_ref().map_or_else(Default::default, |o| o.busy.clone()),
                failed: old.as_ref().map_or_else(Default::default, |o| o.failed.clone()),
                dropped: old.as_ref().map_or(0, |o| o.dropped),
            });
        }
        // An add-on turned off leaves nothing behind.
        if let Ok(rd) = std::fs::read_dir(&root) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !next.iter().any(|s| s.name == name) {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        self.list = next;
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Hand one chat event (`kind`, from a chat of `agent`; `ev` as the chat
    /// log keeps it) to every add-on that asked for it. `vendor` is the agent's
    /// own session id, empty while the agent has not named one.
    pub fn offer(&mut self, kind: &str, agent: &str, vendor: &str, ev: &Value) -> Vec<Offer> {
        self.offer_at(kind, agent, vendor, ev, Instant::now())
    }

    fn offer_at(&mut self, kind: &str, agent: &str, vendor: &str, ev: &Value, now: Instant) -> Vec<Offer> {
        let mut out = vec![];
        let mut body: Option<Vec<u8>> = None;
        for s in &mut self.list {
            let Some(env) = s.agents.get(agent).cloned() else {
                continue;
            };
            if !s.on.iter().any(|o| o == kind) {
                continue;
            }
            if s.busy.load(Ordering::SeqCst) >= IN_FLIGHT || !s.admit(now) {
                s.dropped += 1;
                if s.dropped == 1 || s.dropped.is_power_of_two() {
                    crate::log!("add-on {}: {} events dropped by its rate limit", s.name, s.dropped);
                }
                out.push(Offer::Dropped(s.name.clone()));
                continue;
            }
            let body = body.get_or_insert_with(|| payload(kind, agent, vendor, ev)).clone();
            s.busy.fetch_add(1, Ordering::SeqCst);
            let (busy, failed) = (s.busy.clone(), s.failed.clone());
            let (name, target, dir, env, kind) =
                (s.name.clone(), s.target.clone(), s.dir.clone(), env, kind.to_string());
            std::thread::spawn(move || {
                if let Err(e) = deliver(&target, &dir, &env, &kind, &body) {
                    let n = failed.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 || n.is_power_of_two() {
                        crate::log!("add-on {name}: delivering {kind} failed ({n} so far): {e}");
                    }
                }
                busy.fetch_sub(1, Ordering::SeqCst);
            });
            out.push(Offer::Sent(s.name.clone()));
        }
        out
    }
}

/// `{v: 1, type, at, agent, data}`: data is the chat event without its
/// chat envelope (`seq`, `at`, `type`), plus `vendorSessionId`: the id the
/// agent's own hooks and telemetry use, so a sink can join a reading to them
/// (`sessionId` is this chat's id, which they never see).
pub fn payload(kind: &str, agent: &str, vendor: &str, ev: &Value) -> Vec<u8> {
    let mut data = ev.clone();
    if let Some(o) = data.as_object_mut() {
        for k in ["seq", "at", "type"] {
            o.remove(k);
        }
        if !vendor.is_empty() {
            o.insert("vendorSessionId".into(), vendor.into());
        }
    }
    let mut line = json!({ "v": 1, "type": kind, "at": ev["at"], "agent": agent, "data": data }).to_string();
    line.push('\n');
    line.into_bytes()
}

fn write_files(dir: &Path, files: &BTreeMap<String, tmuxedo_protocol::addon::AddonFile>) -> std::io::Result<()> {
    let _ = std::fs::remove_dir_all(dir);
    mkdir(dir)?;
    for (rel, f) in files {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            mkdir(parent)?;
        }
        let mut o = std::fs::OpenOptions::new();
        o.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(if f.exec { 0o700 } else { 0o600 });
        }
        o.open(&p)?.write_all(f.body.as_bytes())?;
    }
    Ok(())
}

fn mkdir(p: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(p)
}

fn deliver(target: &Target, dir: &Path, env: &BTreeMap<String, String>, kind: &str, body: &[u8]) -> Result<(), String> {
    match target {
        Target::Run(cmd) => run(cmd, dir, env, kind, body),
        Target::Post { addr, host, path } => post(addr, host, path, body),
    }
}

fn run(cmd: &str, dir: &Path, env: &BTreeMap<String, String>, kind: &str, body: &[u8]) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut c = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd);
        c
    };
    c.env_clear();
    for k in ["PATH", "HOME", "USERPROFILE", "SYSTEMROOT", "TMPDIR", "TEMP"] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.envs(env).env("TMUXEDO_EVENT", kind);
    c.current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        // A command that does not read its stdin is fine.
        let _ = stdin.write_all(body);
    }
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => return Ok(()),
            Ok(Some(st)) => return Err(format!("exited with {st}")),
            Ok(None) if start.elapsed() >= TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("stopped after {} s", TIMEOUT.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn post(addr: &str, host: &str, path: &str, body: &[u8]) -> Result<(), String> {
    use std::net::{TcpStream, ToSocketAddrs};
    let sa = addr
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("no address")?;
    if !sa.ip().is_loopback() {
        return Err("not a loopback address".into());
    }
    let mut s = TcpStream::connect_timeout(&sa, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(TIMEOUT)).ok();
    s.set_read_timeout(Some(TIMEOUT)).ok();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nUser-Agent: tmuxedo-runner\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
    s.write_all(body).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).map_err(|e| e.to_string())?;
    let line = String::from_utf8_lossy(&buf[..n]);
    let code = line.split(' ').nth(1).unwrap_or("");
    if code.starts_with('2') {
        Ok(())
    } else {
        Err(format!("answered {}", line.lines().next().unwrap_or("nothing")))
    }
}

#[cfg(test)]
#[path = "addon_events_tests.rs"]
mod tests;
