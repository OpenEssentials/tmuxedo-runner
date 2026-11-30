//! The runner's local socket (0600; a named pipe on Windows): newline-delimited JSON
//! `{"id","method","params"}` → `{"id","result"|"error"}`, the runner API's
//! API plus `hook.event` for the Claude hook shim. After `events.subscribe`
//! the connection carries event lines until either side closes it.

use crate::api::LocalReply;
use serde_json::{json, Value};
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub struct LocalReq {
    pub method: String,
    pub params: Value,
    /// The calling process (SO_PEERCRED / LOCAL_PEERPID), when the OS says.
    pub peer: Option<i32>,
    /// The caller's parent chain, read with the request (hooks and usage reports, crate::ancestry).
    pub chain: Option<crate::ancestry::Snapshot>,
    pub reply: oneshot::Sender<LocalReply>,
}

impl LocalReq {
    /// The caller's pid as a positive u32 (the hook ancestry check, crate::ancestry).
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer.and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0)
    }

    /// Where the ancestry check reads the caller's processes: the chain read with the
    /// request when there is one, the live system otherwise.
    pub fn procs(&self) -> &dyn crate::ancestry::Procs {
        match &self.chain {
            Some(s) => s,
            None => &crate::ancestry::System,
        }
    }
}

/// The methods whose caller the daemon checks (crate::ancestry): their chain is read at once.
fn checks_caller(method: &str) -> bool {
    matches!(method, "hook.event" | "usage.report")
}

/// `TMUXEDO_RUNNER_SOCKET_GROUP=<gid>`: the socket and its directory are shared with that
/// group (0750 / 0660). The Mac's separate-user mode uses it so the owner's app can read the
/// dashboard from a runner that runs as the `tmuxedo` user (docs/design/mac-isolation.md §2.1);
/// the group holds only that user and the owner. Unset (everywhere else): owner-only, as before.
/// On Windows the value is a SID (a group's or the owner's), added to the pipe's SDDL
/// (docs/design/windows.md §4.1).
pub fn socket_group() -> Option<crate::platform::Group> {
    tmuxedo_holder::env_var("RUNNER_SOCKET_GROUP").and_then(|g| crate::platform::parse_group(&g))
}

/// `holder` is the holder's socket: on Windows a hook caller's pane is asked
/// of it (the panes' job objects, crate::ancestry::job_verdict).
pub async fn serve(path: &Path, holder: &Path, tx: mpsc::Sender<LocalReq>) -> std::io::Result<JoinHandle<()>> {
    let mut listener = crate::platform::AsyncListener::bind(path, socket_group()).await?;
    let holder = std::sync::Arc::new(holder.to_path_buf());
    Ok(tokio::spawn(async move {
        loop {
            let Ok((rd, wr, peer)) = listener.accept().await else {
                continue;
            };
            let tx = tx.clone();
            tokio::spawn(handle(rd, wr, peer, tx, holder.clone()));
        }
    }))
}

/// Which pane the holder says `pid` is in, asked at once (Windows: the
/// pane's job is exact, §4.3). None when not asked (Unix) or no answer.
async fn pane_answer(holder: &Path, pid: u32) -> Option<Option<String>> {
    if !cfg!(windows) {
        return None;
    }
    let holder = holder.to_path_buf();
    tokio::task::spawn_blocking(move || {
        tmuxedo_holder::client::pane_of_blocking(&holder, pid, std::time::Duration::from_millis(500)).ok()
    })
    .await
    .ok()
    .flatten()
}

fn line(mut v: Value, id: Value) -> Vec<u8> {
    v["id"] = id;
    let mut out = serde_json::to_vec(&v).unwrap_or_default();
    out.push(b'\n');
    out
}

async fn handle(
    rd: crate::platform::AsyncLocalRead,
    mut wr: crate::platform::AsyncLocalWrite,
    peer: Option<i32>,
    tx: mpsc::Sender<LocalReq>,
    holder: std::sync::Arc<std::path::PathBuf>,
) {
    let mut lines = BufReader::new(rd).lines();
    while let Ok(Some(text)) = lines.next_line().await {
        if text.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            let e = json!({ "error": { "code": "invalid_request", "message": "not JSON" } });
            if wr.write_all(&line(e, Value::Null)).await.is_err() {
                return;
            }
            continue;
        };
        let id = v.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = v["method"].as_str() else {
            let e = json!({ "error": { "code": "invalid_request", "message": "method is required" } });
            if wr.write_all(&line(e, id)).await.is_err() {
                return;
            }
            continue;
        };
        let (rtx, rrx) = oneshot::channel();
        let chain = match peer.and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0) {
            Some(pid) if checks_caller(method) => Some(
                crate::ancestry::Snapshot::take(&crate::ancestry::System, pid)
                    .with_pane(pane_answer(&holder, pid).await),
            ),
            _ => None,
        };
        let req = LocalReq {
            method: method.to_string(),
            params: v.get("params").cloned().unwrap_or(json!({})),
            peer,
            chain,
            reply: rtx,
        };
        if tx.send(req).await.is_err() {
            return;
        }
        let reply = rrx.await.unwrap_or(LocalReply {
            body: json!({ "error": { "code": "internal_error", "message": "runner dropped the request" } }),
            stream: None,
        });
        if wr.write_all(&line(reply.body, id)).await.is_err() {
            return;
        }
        if let Some(mut stream) = reply.stream {
            // Subscription: forward events until the client goes away.
            loop {
                tokio::select! {
                    ev = stream.recv() => match ev {
                        Some(l) => {
                            let mut b = l.into_bytes();
                            b.push(b'\n');
                            if wr.write_all(&b).await.is_err() {
                                return;
                            }
                        }
                        None => return,
                    },
                    more = lines.next_line() => match more {
                        Ok(Some(_)) => {}
                        _ => return,
                    },
                }
            }
        }
    }
}

// Unix: socket modes and groups.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::platform::fs::MetadataExt;

    /// Owner-only by default; shared with one group (0750 dir, 0660 socket) when asked.
    /// One test, so the environment variable is never read by a parallel one.
    #[tokio::test]
    async fn the_socket_is_owner_only_unless_a_group_is_named() {
        let d = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let p = d.path().join("a/runner.sock");
        std::env::remove_var("TMUXEDO_RUNNER_SOCKET_GROUP");
        let t = serve(&p, &p.with_extension("holder"), tx.clone()).await.unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(p.parent().unwrap()).unwrap().mode() & 0o777, 0o700);
        t.abort();

        // Our own effective group: the one group a test can always chown to.
        let gid = unsafe { libc::getegid() };
        std::env::set_var("TMUXEDO_RUNNER_SOCKET_GROUP", gid.to_string());
        assert_eq!(socket_group(), Some(gid));
        let p = d.path().join("b/runner.sock");
        let t = serve(&p, &p.with_extension("holder"), tx).await.unwrap();
        std::env::remove_var("TMUXEDO_RUNNER_SOCKET_GROUP");
        let m = std::fs::metadata(&p).unwrap();
        assert_eq!((m.mode() & 0o777, m.gid()), (0o660, gid));
        let dm = std::fs::metadata(p.parent().unwrap()).unwrap();
        assert_eq!((dm.mode() & 0o777, dm.gid()), (0o750, gid));
        t.abort();
    }
}
