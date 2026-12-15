//! Secret drops on the runner (docs/design/secret-drop.md §2 "Hold" and "End",
//! §4.1; docs/protocol.md "Secret drop"; frames in `tmuxedo_protocol::drop`).
//!
//! - A `drop` frame is read strictly, opened with the runner's key under
//!   `<machine>|drop:<id>`, and its sealed policy must equal the clear one
//!   (`policy_mismatch`, §9.5). The value lives here in memory only
//!   ([`Zeroizing`]: overwritten when the drop ends, and at runner exit).
//! - The value (and its encodings) joins the mask set **before** `drop_ack`
//!   is sent, and stays in it 30 days from then (or until the runner exits;
//!   after a restart web's `secrets {dropMasks}` brings the mask copies
//!   back, opened only into the masker, never into anything usable).
//! - A drop ends at expiry, at its last use (`once`), on `drop_revoke`, when
//!   its pane or chat is gone, or when a new drop of the same name for the
//!   same target replaces it; the runner sends `drop_ended {id, reason, uses}`
//!   and later uses get a worded error ("NAME expired 2 min ago; ask the
//!   owner for a new one").
//! - Uses go through [`Drops::take`] (the `secret exec --drop` side, plan
//!   item `use`), which checks the target, liveness and the use count.
//!
//! Web gives a drop with the runner method `secret.drop` (`machine.call`,
//! [`Daemon::drop_call`]); the gateway may also send it as a `drop` frame.
//! Either way the answer is the ack. The runner lists `secret_drop` in its
//! hello because a drop can be used: `secret exec --drop` ([`Daemon::drop_exec`]).

use super::Source;
use crate::daemon::Daemon;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tmuxedo_protocol::drop::{self as proto, DropError, Policy, Target, Uses};
use tokio_tungstenite::tungstenite::Message;
use zeroize::Zeroizing;

/// How long an ended drop's name is remembered for its error message (no value).
pub const TOMB_KEEP: Duration = Duration::from_secs(60 * 60);
/// How long an accepted value stays in the mask set.
pub const MASK_KEEP: Duration = Duration::from_secs(proto::MASK_KEEP_S);

/// A live drop. The value is zeroized when this is dropped.
pub struct Held {
    pub policy: Policy,
    value: Zeroizing<Vec<u8>>,
    pub expires: Instant,
    pub uses: u32,
}

/// How a drop ended (`drop_ended`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub id: String,
    pub name: String,
    pub reason: &'static str,
    pub uses: u32,
}

struct Tomb {
    name: String,
    target: Target,
    reason: &'static str,
    at: Instant,
}

#[derive(Default)]
pub struct Drops {
    live: BTreeMap<String, Held>,
    ended: BTreeMap<String, Tomb>,
    /// Every id seen in this process (a replayed frame is `id_taken`).
    seen: std::collections::BTreeSet<String>,
    /// Mask-set id (`NAME@drop:<id>`) → when it leaves the mask set.
    masked: BTreeMap<String, Instant>,
    /// Live drops whose agent has not been told yet (item `tell`).
    untold: std::collections::BTreeSet<String>,
    /// `$TMUXEDO_SECRETS_DIR/NAME` of the drops given as files (§9.3), by id:
    /// unlinked when the drop ends (dropped with its entry).
    #[cfg(unix)]
    fifos: BTreeMap<String, super::drop_fifo::Fifo>,
}

/// The mask-set id of a drop's value.
pub fn mask_id(name: &str, id: &str) -> String {
    format!("{name}@drop:{id}")
}

fn ago(d: Duration) -> String {
    match d.as_secs() {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    }
}

impl Drops {
    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    pub fn get(&self, id: &str) -> Option<&Held> {
        self.live.get(id)
    }

    /// The live drops, without values (for `secret list` and the note).
    pub fn list(&self) -> impl Iterator<Item = (&String, &Held)> {
        self.live.iter()
    }

    /// Live drops whose agent still waits for its note.
    pub fn untold(&self) -> Vec<String> {
        self.untold.iter().cloned().collect()
    }

    /// The note for `id` was given (or will never be).
    pub fn told(&mut self, id: &str) {
        self.untold.remove(id);
    }

    /// Whether `id` was given to this process before (live or ended).
    pub fn seen(&self, id: &str) -> bool {
        self.seen.contains(id)
    }

    /// Hold an opened drop until `now + ttl`. Ends (and returns) a live drop
    /// of the same name for the same target: the newer one replaces it.
    pub fn hold(&mut self, id: &str, policy: Policy, value: Zeroizing<Vec<u8>>, now: Instant) -> Vec<Ended> {
        let replaced: Vec<String> = self
            .live
            .iter()
            .filter(|(_, h)| h.policy.name == policy.name && h.policy.target == policy.target)
            .map(|(k, _)| k.clone())
            .collect();
        let out = replaced
            .into_iter()
            .filter_map(|k| self.end(&k, "replaced", now))
            .collect();
        self.seen.insert(id.to_string());
        self.untold.insert(id.to_string());
        self.masked.insert(mask_id(&policy.name, id), now + MASK_KEEP);
        let expires = now + Duration::from_secs(policy.ttl_s);
        self.live.insert(
            id.to_string(),
            Held {
                policy,
                value,
                expires,
                uses: 0,
            },
        );
        out
    }

    /// End a live drop: its value is zeroized here (the `Held` is dropped).
    pub fn end(&mut self, id: &str, reason: &'static str, now: Instant) -> Option<Ended> {
        let h = self.live.remove(id)?;
        self.untold.remove(id);
        #[cfg(unix)]
        self.fifos.remove(id);
        self.ended.insert(
            id.to_string(),
            Tomb {
                name: h.policy.name.clone(),
                target: h.policy.target.clone(),
                reason,
                at: now,
            },
        );
        Some(Ended {
            id: id.to_string(),
            name: h.policy.name.clone(),
            reason,
            uses: h.uses,
        })
    }

    /// The live drop `name` a caller in `target` running `program` may use
    /// now, or the worded refusal ("NAME expired 2 min ago; ask the owner for
    /// a new one"). Counts nothing.
    pub fn find(
        &self,
        name: &str,
        target: &Target,
        program: &str,
        allowed: impl Fn(&[String], &str) -> bool,
        now: Instant,
    ) -> Result<String, DropError> {
        let id = self
            .live
            .iter()
            .find(|(_, h)| h.policy.name == name && &h.policy.target == target)
            .map(|(k, _)| k.clone());
        let Some(id) = id else {
            let tomb = self
                .ended
                .values()
                .filter(|t| t.name == name && &t.target == target)
                .max_by_key(|t| t.at);
            return Err(match tomb {
                Some(t) => {
                    let (code, how) = match t.reason {
                        "expired" => ("drop_expired", "expired"),
                        "used" => ("drop_used", "was used"),
                        "revoked" => ("drop_revoked", "was revoked"),
                        _ => ("drop_ended", "ended"),
                    };
                    DropError::new(
                        code,
                        format!(
                            "{name} {how} {} ago; ask the owner for a new one",
                            ago(now.saturating_duration_since(t.at))
                        ),
                    )
                }
                None if self.live.values().any(|h| h.policy.name == name) => DropError::new(
                    "not_allowed",
                    format!("{name} was given to another {}, not this one", target.kind()),
                ),
                None => DropError::new(
                    "no_drop",
                    format!("no key named {name} was given here; ask the owner for one"),
                ),
            });
        };
        let h = &self.live[&id];
        if now >= h.expires {
            // The tick ends it and reports `drop_ended`.
            return Err(DropError::new(
                "drop_expired",
                format!("{name} expired just now; ask the owner for a new one"),
            ));
        }
        if !h.policy.programs.is_empty() && !allowed(&h.policy.programs, program) {
            return Err(DropError::new(
                "not_allowed",
                format!("{name} may be used only by {}", h.policy.programs.join(", ")),
            ));
        }
        Ok(id)
    }

    /// One use of drop `name` by a caller in `target`: the value for one
    /// process start, counted; a `once` drop ends with it. `program` is the
    /// canonical path of `argv[0]`, checked against the drop's allowlist by
    /// `allowed` (the vault's matcher, `secret exec`).
    pub fn take(
        &mut self,
        name: &str,
        target: &Target,
        program: &str,
        allowed: impl Fn(&[String], &str) -> bool,
        now: Instant,
    ) -> Result<(Zeroizing<Vec<u8>>, Option<Ended>), DropError> {
        let id = self.find(name, target, program, allowed, now)?;
        let h = self.live.get_mut(&id).expect("found above");
        h.uses += 1;
        let value = h.value.clone();
        let ended = match h.policy.uses {
            Uses::Once => self.end(&id, "used", now),
            Uses::UntilExpiry => None,
        };
        Ok((value, ended))
    }

    /// The drop `id`'s value for a FIFO (§9.3), when it gets one: given as a
    /// file and without a program allowlist (a FIFO cannot tell who reads it).
    pub fn fifo_value(&self, id: &str) -> Option<Zeroizing<Vec<u8>>> {
        let h = self.live.get(id)?;
        (h.policy.file && h.policy.programs.is_empty()).then(|| h.value.clone())
    }

    /// Hold the FIFO of the live drop `id`; it goes when the drop ends.
    #[cfg(unix)]
    pub fn attach_fifo(&mut self, id: &str, f: super::drop_fifo::Fifo) {
        if self.live.contains_key(id) {
            self.fifos.insert(id.to_string(), f);
        }
    }

    /// The FIFO path of the live drop `id`, if it has one (for `secret list`, item `tell`).
    #[cfg(unix)]
    pub fn fifo_path(&self, id: &str) -> Option<&std::path::Path> {
        self.fifos.get(id).map(|f| f.path())
    }

    /// One open of a drop's FIFO: a use, if the drop is live; a `once` drop
    /// ends with it. `Err` when it is not live any more (the reader gets EOF).
    pub fn fifo_use(&mut self, id: &str, now: Instant) -> Result<Option<Ended>, &'static str> {
        let h = self.live.get_mut(id).ok_or("not_live")?;
        if now >= h.expires {
            return Err("expired");
        }
        h.uses += 1;
        Ok(match h.policy.uses {
            Uses::Once => self.end(id, "used", now),
            Uses::UntilExpiry => None,
        })
    }

    /// Every drop in `names` for one process start: all are checked before
    /// any is counted, so a refused second key does not spend a `once` first.
    #[allow(clippy::type_complexity)]
    pub fn take_all(
        &mut self,
        names: &[String],
        file: bool,
        target: &Target,
        program: &str,
        allowed: impl Fn(&[String], &str) -> bool,
        now: Instant,
    ) -> Result<(Vec<(String, Zeroizing<Vec<u8>>)>, Vec<Ended>), DropError> {
        for n in names {
            let id = self.find(n, target, program, &allowed, now)?;
            if file && !self.live[&id].policy.file {
                return Err(DropError::new(
                    "not_allowed",
                    format!("{n} was given for the environment only; run it without --file"),
                ));
            }
        }
        let mut values = Vec::with_capacity(names.len());
        let mut ended = vec![];
        for n in names {
            let (v, e) = self.take(n, target, program, &allowed, now)?;
            values.push((n.clone(), v));
            ended.extend(e);
        }
        Ok((values, ended))
    }

    /// Expire what is due; end drops whose target `exists` says is gone.
    /// Returns the ended drops and the mask ids whose 30 days are over.
    pub fn tick(&mut self, now: Instant, exists: impl Fn(&Target) -> bool) -> (Vec<Ended>, Vec<String>) {
        let due: Vec<(String, &'static str)> = self
            .live
            .iter()
            .filter_map(|(k, h)| {
                if now >= h.expires {
                    Some((k.clone(), "expired"))
                } else if !exists(&h.policy.target) {
                    Some((k.clone(), "target_gone"))
                } else {
                    None
                }
            })
            .collect();
        let ended = due.into_iter().filter_map(|(k, r)| self.end(&k, r, now)).collect();
        self.ended
            .retain(|_, t| now.saturating_duration_since(t.at) < TOMB_KEEP);
        let unmask: Vec<String> = self
            .masked
            .iter()
            .filter(|(_, until)| now >= **until)
            .map(|(k, _)| k.clone())
            .collect();
        for k in &unmask {
            self.masked.remove(k);
        }
        (ended, unmask)
    }
}

fn error_frame(id: Option<&str>, e: &DropError) -> Value {
    let mut err = json!({"code": e.code, "message": e.message});
    if let Some(f) = &e.field {
        err["field"] = json!(f);
    }
    json!({"t": "drop_ack", "id": id.unwrap_or(""), "error": err})
}

impl Daemon {
    fn drop_send(&mut self, v: Value) {
        self.queue_msg(Message::Text(v.to_string().into()));
    }

    fn drops_ended(&mut self, ended: Vec<Ended>) {
        for e in ended {
            crate::log!(
                "secrets: drop {} ({}) ended: {} after {} uses",
                e.id,
                e.name,
                e.reason,
                e.uses
            );
            self.drop_send(json!({"t": "drop_ended", "id": e.id, "reason": e.reason, "uses": e.uses}));
        }
    }

    fn drop_target_exists(&self, t: &Target) -> bool {
        match t {
            Target::Pane(p) => self.state.pane(p).is_some(),
            Target::Chat(c) => self.chats.sessions.contains_key(c),
        }
    }

    /// A `drop` frame: hold it, mask it, then acknowledge (§2 "Hold").
    pub(crate) fn on_drop_frame(&mut self, obj: Map<String, Value>) {
        let frame = match proto::parse_frame(&obj) {
            Ok(f) => f,
            Err((id, e)) => {
                crate::log!("secrets: drop refused: {} {}", e.code, e.message);
                return self.drop_send(error_frame(id.as_deref(), &e));
            }
        };
        let id = frame.id.clone();
        match self.drop_accept(frame) {
            Ok(expires_at) => self.drop_send(json!({"t": "drop_ack", "id": id, "expiresAt": expires_at})),
            Err(e) => {
                crate::log!("secrets: drop {id} refused: {} {}", e.code, e.message);
                self.drop_send(error_frame(Some(&id), &e));
            }
        }
    }

    /// Open, check and hold a drop; returns its expiry (unix ms).
    fn drop_accept(&mut self, f: proto::DropFrame) -> Result<u64, DropError> {
        if self.delivery.drops.seen(&f.id) {
            return Err(DropError::new("id_taken", "this drop was given here before"));
        }
        let Some(k) = &self.delivery.key else {
            return Err(DropError::new("no_key", "this runner has no secret key"));
        };
        let ctx = proto::drop_context(&self.delivery.machine, &f.id);
        let plain = k
            .open(&f.sealed, &ctx)
            .map_err(|_| DropError::new("open_failed", "the drop does not open with this runner's key"))?;
        let opened = proto::parse_sealed(&plain)?;
        drop(plain);
        if opened.policy != f.policy {
            return Err(DropError::new(
                "policy_mismatch",
                "the drop's sealed policy differs from the one sent beside it",
            ));
        }
        if opened.policy.file && cfg!(windows) {
            // Windows serves exec only; it does not list `secret_drop_file` (§9.3).
            return Err(DropError {
                code: "feature_missing",
                message: format!("this runner does not support {}", proto::FEATURE_SECRET_DROP_FILE),
                field: Some("modes".into()),
            });
        }
        if !self.drop_target_exists(&opened.policy.target) {
            return Err(DropError::new(
                "target_gone",
                format!(
                    "{} {} is not on this machine",
                    opened.policy.target.kind(),
                    opened.policy.target.id()
                ),
            ));
        }
        // Masked first, acknowledged after (§2 step 4).
        let mid = mask_id(&opened.policy.name, &f.id);
        let grew = self.secrets.insert(Source::Drop, &mid, opened.value.clone());
        self.mask_changed(grew);
        let ttl = opened.policy.ttl_s;
        let name = opened.policy.name.clone();
        let target = opened.policy.target.clone();
        let replaced = self
            .delivery
            .drops
            .hold(&f.id, opened.policy, opened.value, Instant::now());
        // After the hold: a replaced drop's FIFO (the same path) is gone by now.
        self.drops_ended(replaced);
        #[cfg(unix)]
        if let Err(e) = self.drop_fifo_start(&f.id) {
            // Not acknowledged, so not reported as ended either.
            self.delivery.drops.end(&f.id, "failed", Instant::now());
            return Err(DropError::new(
                "fifo_failed",
                format!("{name} could not be made a file here: {e}"),
            ));
        }
        crate::log!(
            "secrets: drop {} ({name}) held for {} {} for {ttl} s",
            f.id,
            target.kind(),
            target.id()
        );
        Ok(crate::util::now_ms() + ttl * 1000)
    }

    /// `secret.drop` (web, through the gateway's `machine.call`; params
    /// `DropCallParams`): the same as a `drop` frame, the ack as the answer.
    pub(crate) fn drop_call(&mut self, params: &Value) -> crate::api::ApiResult {
        let refuse = |e: DropError| {
            let m = match &e.field {
                Some(f) if !e.message.contains(f.as_str()) => format!("{} ({f})", e.message),
                _ => e.message.clone(),
            };
            crate::api::err(e.code, m)
        };
        let Some(obj) = params.as_object() else {
            return Err(crate::api::err("bad_request", "params must be an object"));
        };
        let f = proto::parse_call(obj).map_err(|e| {
            crate::log!("secrets: secret.drop refused: {} {}", e.code, e.message);
            refuse(e)
        })?;
        let id = f.id.clone();
        match self.drop_accept(f) {
            Ok(expires_at) => Ok(json!({"expiresAt": expires_at})),
            Err(e) => {
                crate::log!("secrets: drop {id} refused: {} {}", e.code, e.message);
                Err(refuse(e))
            }
        }
    }

    /// `secret exec --drop NAME… -- cmd`: the values for one process start by
    /// a caller in the drop's pane (or chat), its program on the drop's
    /// allowlist (docs/design/secret-drop.md §9.2).
    pub(crate) fn drop_exec(&mut self, a: super::exec::ExecAsk) {
        let target = match self.pane_of_pid(a.pid) {
            Some(p) => Target::Pane(p),
            None => match self.chat_of_pid(a.pid) {
                Some(c) => Target::Chat(c),
                None => {
                    let _ = a.reply.send(Err((
                        "forbidden".into(),
                        "secret exec --drop runs only inside the tmuxedo pane or chat the key was given to".into(),
                    )));
                    return;
                }
            },
        };
        let allowed = |progs: &[String], p: &str| super::exec::program_allowed(std::path::Path::new(p), progs);
        let r = self
            .delivery
            .drops
            .take_all(&a.drops, a.file, &target, &a.program, allowed, Instant::now());
        match r {
            Ok((values, ended)) => {
                crate::log!(
                    "secrets: drop {} used by {} in {} {}",
                    a.drops.join(", "),
                    a.program,
                    target.kind(),
                    target.id()
                );
                let _ = a.reply.send(Ok(values));
                self.drops_ended(ended);
            }
            Err(e) => {
                crate::log!(
                    "secrets: drop {} refused to {}: {}",
                    a.drops.join(", "),
                    a.program,
                    e.code
                );
                let _ = a.reply.send(Err((e.code.to_string(), e.message)));
            }
        }
    }

    /// Tell each pane or chat about the keys handed to it (§2 "Tell"): the
    /// note of [`super::drop_note::note`], never the value. A chat gets it as
    /// a message (queued behind a running turn). A pane gets it typed as a
    /// bracketed paste and Enter, only while an agent runs there and has no
    /// open decision; until then (a shell, a question on screen) it waits,
    /// at most until the drop ends. A drop's note is given once.
    pub(crate) async fn drops_tell(&mut self) {
        let now = Instant::now();
        for id in self.delivery.drops.untold() {
            let Some(h) = self.delivery.drops.get(&id) else {
                self.delivery.drops.told(&id);
                continue;
            };
            let text = super::drop_note::note(&h.policy, h.expires.saturating_duration_since(now));
            let name = h.policy.name.clone();
            match h.policy.target.clone() {
                Target::Chat(sid) => {
                    self.delivery.drops.told(&id);
                    match self.chat_send_queued(&sid, &text, &format!("drop:{id}")).await {
                        Ok(_) => crate::log!("secrets: drop {id} ({name}): chat {sid} told"),
                        Err(e) => crate::log!("secrets: drop {id} ({name}): chat {sid} not told: {}", e.code),
                    }
                }
                Target::Pane(pane) => {
                    let agent = self.state.pane(&pane).is_some_and(|r| r.pane.agent.is_some());
                    let busy = self.needs.open.get(pane.as_str()).is_some_and(|v| !v.is_empty())
                        || self.prompts.values().any(|p| p.pane_id == pane);
                    if !agent || busy {
                        continue;
                    }
                    let Ok(hid) = self.hid(&pane) else { continue };
                    let mut bytes = b"\x1b[200~".to_vec();
                    bytes.extend_from_slice(text.as_bytes());
                    bytes.extend_from_slice(b"\x1b[201~\r");
                    self.holder.input(&hid, &bytes);
                    self.delivery.drops.told(&id);
                    crate::log!("secrets: drop {id} ({name}): pane {pane} told");
                }
            }
        }
    }

    /// The FIFO of a drop given as a file without an allowlist (§9.3); none
    /// for the others.
    #[cfg(unix)]
    fn drop_fifo_start(&mut self, id: &str) -> std::io::Result<()> {
        let Some(value) = self.delivery.drops.fifo_value(id) else {
            return Ok(());
        };
        let Some(uses) = self.delivery.fifo_uses.clone() else {
            return Err(std::io::Error::other("no FIFO writer on this runner"));
        };
        let h = self.delivery.drops.get(id).expect("held above");
        let dir = super::drop_fifo::dir_for(&self.opts.state_dir, h.policy.target.id());
        let f = super::drop_fifo::Fifo::start(&dir, &h.policy.name, id, value, uses)?;
        crate::log!("secrets: drop {id} also a file at {}", f.path().display());
        self.delivery.drops.attach_fifo(id, f);
        Ok(())
    }

    /// Someone opened a drop's FIFO: count it (§9.3), or refuse when the
    /// drop is not live any more (the reader gets EOF).
    #[cfg(unix)]
    pub(crate) fn on_fifo_use(&mut self, u: super::drop_fifo::FifoUse) {
        match self.delivery.drops.fifo_use(&u.id, Instant::now()) {
            Ok(ended) => {
                let _ = u.reply.send(true);
                crate::log!("secrets: drop {} read as a file", u.id);
                self.drops_ended(ended.into_iter().collect());
            }
            Err(_) => {
                let _ = u.reply.send(false);
            }
        }
    }

    /// `secret.list`'s drops: those for the caller's pane or chat (all of
    /// them for a caller outside tmuxedo), with the time left. Never values.
    pub(crate) fn drop_rows(&self, at: Option<&Target>) -> Vec<Value> {
        let now = Instant::now();
        let now_ms = crate::util::now_ms();
        self.delivery
            .drops
            .list()
            .filter(|(_, h)| super::drop_note::visible(at, &h.policy.target) && h.expires > now)
            .map(|(_, h)| {
                let left = h.expires.saturating_duration_since(now);
                super::drop_note::row(&h.policy, h.uses, left, now_ms + left.as_millis() as u64)
            })
            .collect()
    }

    /// `drop_revoke {id}`: end it now. Unknown ids are answered too (web
    /// learns the runner no longer holds it).
    pub(crate) fn on_drop_revoke(&mut self, obj: Map<String, Value>) {
        match proto::parse_revoke(&obj) {
            Ok(id) => match self.delivery.drops.end(&id, "revoked", Instant::now()) {
                Some(e) => self.drops_ended(vec![e]),
                None => self.drop_send(error_frame(
                    Some(&id),
                    &DropError::new("no_drop", "this runner holds no live drop with that id"),
                )),
            },
            Err((id, e)) => self.drop_send(error_frame(id.as_deref(), &e)),
        }
    }

    /// `secrets {dropMasks}`: the mask copies of the last 30 days, opened only
    /// into the masker (§4.1). The whole list each time.
    pub(crate) fn on_drop_masks(&mut self, masks: Vec<tmuxedo_protocol::frames::DropMask>) {
        let Some(k) = &self.delivery.key else { return };
        let mut vals = Vec::new();
        for m in masks {
            if !proto::valid_id(&m.id) {
                continue;
            }
            let ctx = proto::drop_mask_context(&self.delivery.machine, &m.id);
            match k.open(&m.sealed, &ctx).ok().map(|p| proto::parse_mask(&p)) {
                Some(Ok((name, value))) => vals.push((mask_id(&name, &m.id), value)),
                _ => crate::log!("secrets: drop mask copy {} does not open (key changed?)", m.id),
            }
        }
        let n = vals.len();
        let grew = self.secrets.replace_source(Source::DropMask, vals);
        crate::log!("secrets: masking {n} dropped values (mask copies)");
        self.mask_changed(grew);
    }

    /// Every few seconds: expire drops, end those whose target is gone, and
    /// let values out of the mask set 30 days after they came in.
    pub(crate) fn drops_tick(&mut self) {
        let panes: std::collections::BTreeSet<String> = self
            .delivery
            .drops
            .list()
            .filter_map(|(_, h)| match &h.policy.target {
                Target::Pane(p) if self.state.pane(p).is_some() => Some(p.clone()),
                _ => None,
            })
            .collect();
        let chats: std::collections::BTreeSet<String> = self
            .delivery
            .drops
            .list()
            .filter_map(|(_, h)| match &h.policy.target {
                Target::Chat(c) if self.chats.sessions.contains_key(c) => Some(c.clone()),
                _ => None,
            })
            .collect();
        let (ended, unmask) = self.delivery.drops.tick(Instant::now(), |t| match t {
            Target::Pane(p) => panes.contains(p),
            Target::Chat(c) => chats.contains(c),
        });
        self.drops_ended(ended);
        for m in unmask {
            self.secrets.remove(Source::Drop, &m);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(uses: Uses, programs: &[&str]) -> Policy {
        Policy {
            name: "API_KEY".into(),
            target: Target::Pane("w1:p1".into()),
            ttl_s: 300,
            uses,
            file: false,
            programs: programs.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn v() -> Zeroizing<Vec<u8>> {
        Zeroizing::new(b"value-0123456789".to_vec())
    }

    fn any(_: &[String], _: &str) -> bool {
        true
    }

    #[test]
    fn once_is_spent_at_the_first_use() {
        let mut d = Drops::default();
        let t0 = Instant::now();
        let pane = Target::Pane("w1:p1".into());
        assert!(d.hold("d_aaaaaaaaaa", policy(Uses::Once, &[]), v(), t0).is_empty());
        let (val, ended) = d.take("API_KEY", &pane, "/usr/bin/gh", any, t0).unwrap();
        assert_eq!(val.as_slice(), b"value-0123456789");
        assert_eq!(ended.unwrap().reason, "used");
        assert_eq!(d.live_count(), 0);
        let e = d
            .take("API_KEY", &pane, "/usr/bin/gh", any, t0 + Duration::from_secs(120))
            .unwrap_err();
        assert_eq!(e.code, "drop_used");
        assert!(e.message.contains("2 min ago; ask the owner"), "{}", e.message);
    }

    #[test]
    fn expiry_and_target_and_allowlist() {
        let mut d = Drops::default();
        let t0 = Instant::now();
        let pane = Target::Pane("w1:p1".into());
        d.hold("d_aaaaaaaaaa", policy(Uses::UntilExpiry, &["gh"]), v(), t0);
        // Another pane, another program.
        let e = d
            .take("API_KEY", &Target::Pane("w1:p2".into()), "/usr/bin/gh", any, t0)
            .unwrap_err();
        assert_eq!(e.code, "not_allowed");
        let e = d.take("API_KEY", &pane, "/bin/sh", |_, _| false, t0).unwrap_err();
        assert_eq!(e.code, "not_allowed");
        for _ in 0..3 {
            assert!(d.take("API_KEY", &pane, "/usr/bin/gh", any, t0).unwrap().1.is_none());
        }
        assert_eq!(d.get("d_aaaaaaaaaa").unwrap().uses, 3);
        // Expiry, by the tick.
        let (ended, unmask) = d.tick(t0 + Duration::from_secs(300), |_| true);
        assert_eq!(
            ended,
            vec![Ended {
                id: "d_aaaaaaaaaa".into(),
                name: "API_KEY".into(),
                reason: "expired",
                uses: 3
            }]
        );
        assert!(unmask.is_empty(), "still masked for 30 days");
        assert_eq!(
            d.take("API_KEY", &pane, "/usr/bin/gh", any, t0 + Duration::from_secs(301))
                .unwrap_err()
                .code,
            "drop_expired"
        );
        // 30 days on, the value leaves the mask set.
        let (_, unmask) = d.tick(t0 + MASK_KEEP, |_| true);
        assert_eq!(unmask, vec![mask_id("API_KEY", "d_aaaaaaaaaa")]);
        // The id stays taken.
        assert!(d.seen("d_aaaaaaaaaa"));
    }

    #[test]
    fn take_all_checks_every_key_before_spending_a_once() {
        let mut d = Drops::default();
        let t0 = Instant::now();
        let pane = Target::Pane("w1:p1".into());
        d.hold("d_aaaaaaaaaa", policy(Uses::Once, &[]), v(), t0);
        let names = vec!["API_KEY".to_string(), "NOT_GIVEN".to_string()];
        let e = d.take_all(&names, false, &pane, "/usr/bin/gh", any, t0).unwrap_err();
        assert_eq!(e.code, "no_drop");
        assert!(e.message.contains("ask the owner"), "{}", e.message);
        assert_eq!(d.live_count(), 1, "the once key was not spent");
        let (vals, ended) = d.take_all(&names[..1], false, &pane, "/usr/bin/gh", any, t0).unwrap();
        assert_eq!(vals[0].0, "API_KEY");
        assert_eq!(ended[0].reason, "used");
    }

    #[test]
    fn a_new_drop_of_the_same_name_replaces_the_old_and_a_gone_target_ends_it() {
        let mut d = Drops::default();
        let t0 = Instant::now();
        d.hold("d_aaaaaaaaaa", policy(Uses::UntilExpiry, &[]), v(), t0);
        let r = d.hold("d_bbbbbbbbbb", policy(Uses::UntilExpiry, &[]), v(), t0);
        assert_eq!(r[0].id, "d_aaaaaaaaaa");
        assert_eq!(r[0].reason, "replaced");
        let (ended, _) = d.tick(t0, |_| false);
        assert_eq!(ended[0].reason, "target_gone");
        assert_eq!(d.live_count(), 0);
    }

    // proof:secret-drop-tests/limits
    #[test]
    fn an_expired_drop_is_refused_in_words_proof_secret_drop_tests_limits() {
        let mut d = Drops::default();
        let t0 = Instant::now();
        let pane = Target::Pane("w1:p1".into());
        let ttl = Duration::from_secs(300);
        d.hold("d_aaaaaaaaaa", policy(Uses::UntilExpiry, &[]), v(), t0);
        // Past expiry but before the tick ends it: "expired just now".
        let e = d.find("API_KEY", &pane, "/usr/bin/gh", any, t0 + ttl).unwrap_err();
        assert_eq!(e.code, "drop_expired");
        assert_eq!(e.message, "API_KEY expired just now; ask the owner for a new one");
        // The FIFO is refused too.
        assert_eq!(d.fifo_use("d_aaaaaaaaaa", t0 + ttl), Err("expired"));
        // The tick ends it; 3 min later the error says how long ago.
        let (ended, _) = d.tick(t0 + ttl, |_| true);
        assert_eq!(ended[0].reason, "expired");
        let e = d
            .find(
                "API_KEY",
                &pane,
                "/usr/bin/gh",
                any,
                t0 + ttl + Duration::from_secs(180),
            )
            .unwrap_err();
        assert_eq!(e.code, "drop_expired");
        assert_eq!(e.message, "API_KEY expired 3 min ago; ask the owner for a new one");
        assert_eq!(
            d.fifo_use("d_aaaaaaaaaa", t0 + ttl + Duration::from_secs(180)),
            Err("not_live")
        );
    }

    // proof:secret-drop-tests/limits
    #[test]
    fn a_revoked_drop_refuses_its_fifo_and_says_was_revoked_proof_secret_drop_tests_limits() {
        let mut d = Drops::default();
        let t0 = Instant::now();
        let pane = Target::Pane("w1:p1".into());
        let mut p = policy(Uses::UntilExpiry, &[]);
        p.file = true;
        d.hold("d_aaaaaaaaaa", p, v(), t0);
        assert_eq!(d.fifo_use("d_aaaaaaaaaa", t0), Ok(None));
        let ended = d.end("d_aaaaaaaaaa", "revoked", t0).unwrap();
        assert_eq!((ended.reason, ended.uses), ("revoked", 1));
        assert!(d.fifo_use("d_aaaaaaaaaa", t0).is_err());
        assert!(d.fifo_value("d_aaaaaaaaaa").is_none());
        let e = d
            .find("API_KEY", &pane, "/usr/bin/gh", any, t0 + Duration::from_secs(60))
            .unwrap_err();
        assert_eq!(e.code, "drop_revoked");
        assert_eq!(e.message, "API_KEY was revoked 1 min ago; ask the owner for a new one");
    }
}
