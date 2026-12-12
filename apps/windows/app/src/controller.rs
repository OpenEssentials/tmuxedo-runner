//! The app's glue (windows.md §11, §20): the tray, the window's commands, the
//! runner's supervisor, the dashboard's poller and the toasts, over the core.
//!
//!   not paired → "Pair this PC" → pairing (QR / browser link / passkey) → paired:
//!   the runner's signature is checked, then it starts with the token in its
//!   environment and the signer pipe (which also carries confirm-on-this-PC)
//!   → exit 78 (revoked, proof failed): "This PC was unpaired", key and token
//!   deleted, never retried → other exits: restart with backoff.
//!
//!   While it runs, the dashboard reads the runner's local API pipe every two
//!   seconds: session cards (needs-you first), the tray's colour, and a toast
//!   when a session starts needing you.
//!
//!   Full access: the holder is the logon task `\tmuxedo\holder` (registered
//!   and started here, from its own copy per holder build), the runner a child
//!   of the app in a kill-on-close job. Separate user (§8.1): the helper
//!   service starts the holder and the runner as the hidden account; the app
//!   serves the signer on a pipe that account's runner opens by name, and the
//!   kill switch also asks the helper to end every process of the account.

use crate::toast;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tmuxedo_windows_core::confirm::{ConfirmBroker, Question};
use tmuxedo_windows_core::dashboard::{badge_icon, Card, Snapshot, TrayLevel};
use tmuxedo_windows_core::helper::{Helper, IsoPhase, HELPER_EXE};
use tmuxedo_windows_core::holdertask;
use tmuxedo_windows_core::http::UreqHttp;
use tmuxedo_windows_core::integrity::{verify_before_launch, Signature, SignatureCheck};
use tmuxedo_windows_core::key::MachineKey;
use tmuxedo_windows_core::launch::runner_spec;
use tmuxedo_windows_core::localapi::LocalApi;
use tmuxedo_windows_core::notices::{self, NeedsYouTracker, Notice, Watched};
use tmuxedo_windows_core::pairing::{MachineFacts, PairedMachine, PairingApi, PairingFlow, Phase, Screen, Started};
use tmuxedo_windows_core::settings::{AppSettings, Applied, Isolation};
use tmuxedo_windows_core::shells::{self, Offer, ShellChoice};
use tmuxedo_windows_core::signing::token_lookup;
use tmuxedo_windows_core::sshkeys::SshKeys;
use tmuxedo_windows_core::store::{Credential, TokenStore};
use tmuxedo_windows_core::supervisor::{
    after_exit, holder_pid, parse_welcome, status_from_line, AfterExit, Backoff, Status,
};
use tmuxedo_windows_core::win::credman::CredentialManager;
use tmuxedo_windows_core::win::localpipe::{HelperPipe, RunnerPipe};
use tmuxedo_windows_core::win::ncrypt::{key_store, key_store_named};
use tmuxedo_windows_core::win::pipe::{account_signer, serve, signer_pipe, AccountSigner};
use tmuxedo_windows_core::win::spawn::{launch, Runner};
use tmuxedo_windows_core::win::trust::WinTrust;
use tmuxedo_windows_core::win::webauthn::WindowsHello;
use tmuxedo_windows_core::win::{process, tasks};
use tmuxedo_windows_core::wire::Outcome;

const DEFAULT_SERVER: &str = "https://tmuxedo.dev";
/// CREATE_NO_WINDOW: helper commands never flash a console.
const NO_WINDOW: u32 = 0x0800_0000;
/// Runner log lines kept for About → Log.
const LOG_LINES: usize = 300;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScreenView {
    #[serde(flatten)]
    screen: Screen,
    qr_svg: String,
}

/// What About shows.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct About {
    app_version: String,
    runner_version: Option<String>,
    holder_build: Option<String>,
    /// "Signed by …" or "Development build (not signed)".
    signature: String,
    os: Option<String>,
    model: Option<String>,
}

/// Everything the window draws.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct View {
    pairing: Phase,
    screen: Option<ScreenView>,
    /// notPaired | off | connecting | connected | refused | blocked (integrity)
    status: &'static str,
    machine: Option<PairedMachine>,
    signed_proofs: u64,
    message: Option<String>,
    cards: Vec<Card>,
    needs_you: usize,
    /// Why the cards could not be read (the runner is starting, say).
    cards_error: Option<String>,
    tray: TrayLevel,
    settings: AppSettings,
    confirm: Vec<Question>,
    about: About,
    passkey_busy: bool,
    /// The separate user, as the helper reports it.
    iso: IsoPhase,
    /// What the Isolation tab is doing now ("Setting up the separate user…").
    iso_busy: Option<String>,
    iso_error: Option<String>,
    /// Why Allow did not go through (Windows Hello), shown in the question.
    confirm_note: Option<String>,
    /// Windows Hello is open for an Allow.
    confirm_busy: bool,
}

fn status_word(s: Status) -> &'static str {
    match s {
        Status::NotPaired => "notPaired",
        Status::Off => "off",
        Status::Connecting => "connecting",
        Status::Connected => "connected",
        Status::Refused => "refused",
    }
}

fn tray_level(word: &str, needs_you: usize) -> TrayLevel {
    let s = match word {
        "connected" => Status::Connected,
        "connecting" => Status::Connecting,
        "off" => Status::Off,
        "refused" | "blocked" => Status::Refused,
        _ => Status::NotPaired,
    };
    TrayLevel::of(s, needs_you)
}

struct Shared {
    server: String,
    app: OnceLock<AppHandle>,
    view: Mutex<View>,
    pairing: Mutex<Option<Arc<AtomicBool>>>,
    /// The attempt in progress, for the passkey path (never sent to the window).
    started: Mutex<Option<Started>>,
    runner: Mutex<Option<Arc<Runner>>>,
    stopping: AtomicBool,
    supervising: AtomicBool,
    signed: AtomicU64,
    settings: Mutex<AppSettings>,
    confirm: OnceLock<Arc<ConfirmBroker>>,
    needs: Mutex<NeedsYouTracker>,
    /// Who watches this PC's screen now (live view's "watched" notice).
    watched: Mutex<Watched>,
    /// Toast tag → the URL its click opens.
    links: Mutex<HashMap<String, String>>,
    offered: Mutex<Vec<ShellChoice>>,
    log: Mutex<VecDeque<String>>,
    /// The tray's base icon (RGBA, square) and the level drawn last.
    tray_base: OnceLock<(Vec<u8>, u32)>,
    tray_drawn: Mutex<Option<TrayLevel>>,
    toasts_failed: AtomicBool,
    /// The ssh-agent's keys (TPM-held), served over the signer in both modes.
    ssh: Arc<SshKeys>,
    /// Separate user: the account's SID and the signer its runner opens.
    account_sid: Mutex<Option<String>>,
    account_signer: Mutex<Option<AccountSigner>>,
    /// Separate user: start the account's runner again (its flags changed).
    restart: AtomicBool,
}

fn settings_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("tmuxedo").join("windows-app.json")
}

fn load_settings() -> AppSettings {
    std::fs::read(settings_path())
        .map(|b| AppSettings::from_json(&b))
        .unwrap_or_default()
}

fn save_settings(s: &AppSettings) -> Result<(), String> {
    let p = settings_path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    std::fs::write(&p, s.to_json()).map_err(|e| format!("Settings could not be saved: {e}"))
}

impl Shared {
    fn new(server: String) -> Self {
        let settings = load_settings();
        Self {
            server,
            app: OnceLock::new(),
            view: Mutex::new(View {
                pairing: Phase::Idle,
                screen: None,
                status: "notPaired",
                machine: None,
                signed_proofs: 0,
                message: None,
                cards: vec![],
                needs_you: 0,
                cards_error: None,
                tray: TrayLevel::NotPaired,
                settings: settings.clone(),
                confirm: vec![],
                about: About {
                    app_version: tmuxedo_windows_core::VERSION.into(),
                    ..Default::default()
                },
                passkey_busy: false,
                iso: IsoPhase::Checking,
                iso_busy: None,
                iso_error: None,
                confirm_note: None,
                confirm_busy: false,
            }),
            pairing: Mutex::new(None),
            started: Mutex::new(None),
            runner: Mutex::new(None),
            stopping: AtomicBool::new(false),
            supervising: AtomicBool::new(false),
            signed: AtomicU64::new(0),
            settings: Mutex::new(settings),
            confirm: OnceLock::new(),
            needs: Mutex::new(NeedsYouTracker::default()),
            watched: Mutex::new(Watched::default()),
            links: Mutex::new(HashMap::new()),
            offered: Mutex::new(vec![]),
            log: Mutex::new(VecDeque::new()),
            tray_base: OnceLock::new(),
            tray_drawn: Mutex::new(None),
            toasts_failed: AtomicBool::new(false),
            ssh: Arc::new(SshKeys::new(key_store_named)),
            account_sid: Mutex::new(None),
            account_signer: Mutex::new(None),
            restart: AtomicBool::new(false),
        }
    }

    fn isolation(&self) -> Isolation {
        self.settings.lock().unwrap().isolation
    }

    fn update(&self, app: &AppHandle, f: impl FnOnce(&mut View)) {
        let v = {
            let mut v = self.view.lock().unwrap();
            f(&mut v);
            v.signed_proofs = self.signed.load(Ordering::Relaxed);
            v.settings = self.settings.lock().unwrap().clone();
            v.tray = tray_level(v.status, v.needs_you);
            v.clone()
        };
        self.draw_tray(app, v.tray, v.needs_you);
        let _ = app.emit("state", v);
    }

    fn draw_tray(&self, app: &AppHandle, level: TrayLevel, needs_you: usize) {
        {
            let mut d = self.tray_drawn.lock().unwrap();
            if *d == Some(level) {
                return;
            }
            *d = Some(level);
        }
        let Some(tray) = app.tray_by_id("main") else { return };
        let watched = self.watched.lock().unwrap().now().map(str::to_string);
        let _ = tray.set_tooltip(Some(notices::watched_tooltip(&level.tooltip(needs_you), watched.as_deref())));
        if let Some((base, size)) = self.tray_base.get() {
            let rgba = badge_icon(base, *size, level.rgb());
            let _ = tray.set_icon(Some(Image::new_owned(rgba, *size, *size)));
        }
    }

    fn stop_runner(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(r) = self.runner.lock().unwrap().as_ref() {
            let _ = r.terminate();
        }
    }

    /// End the running runner so the supervisor starts it again with new flags.
    fn restart_runner(&self) {
        self.restart.store(true, Ordering::SeqCst);
        if let Some(r) = self.runner.lock().unwrap().as_ref() {
            let _ = r.terminate();
        }
    }

    /// Stop the supervisor and wait (up to 10 s) until it has ended.
    fn stop_and_wait(&self) {
        self.stop_runner();
        for _ in 0..100 {
            if !self.supervising.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn log(&self, line: &str) {
        let mut l = self.log.lock().unwrap();
        l.push_back(line.chars().take(400).collect());
        while l.len() > LOG_LINES {
            l.pop_front();
        }
    }

    fn toast(self: &Arc<Self>, n: Notice) {
        if !self.settings.lock().unwrap().notifications {
            return;
        }
        self.show_toast(n);
    }

    /// A runner log line about live view: the "watched" toast (shown even
    /// with notifications off: it is the sign that someone sees this PC's
    /// screen) and the tray's tooltip.
    fn live_line(self: &Arc<Self>, app: &AppHandle, line: &str) {
        let (pc, machine_id) = {
            let v = self.view.lock().unwrap();
            let m = v.machine.as_ref();
            (
                m.map(|m| m.name.clone()).unwrap_or_else(|| facts().device_name),
                m.map(|m| m.machine_id.clone()),
            )
        };
        let (before, note) = {
            let mut w = self.watched.lock().unwrap();
            let before = w.now().map(str::to_string);
            (before, w.update(line, &pc, machine_id.as_deref()))
        };
        if before.as_deref() != self.watched.lock().unwrap().now() {
            self.retooltip(app);
        }
        if let Some(n) = note {
            self.show_toast(n);
        }
    }

    /// The runner stopped: nobody watches through it.
    fn live_reset(&self, app: &AppHandle) {
        self.watched.lock().unwrap().reset();
        self.retooltip(app);
    }

    fn retooltip(&self, app: &AppHandle) {
        *self.tray_drawn.lock().unwrap() = None;
        let (tray, needs_you) = {
            let v = self.view.lock().unwrap();
            (v.tray, v.needs_you)
        };
        self.draw_tray(app, tray, needs_you);
    }

    fn show_toast(self: &Arc<Self>, n: Notice) {
        let server = self.view.lock().unwrap().machine.as_ref().map(|m| m.server.clone());
        if let Some(url) = notices::toast_url(server.as_deref().unwrap_or(&self.server), &n.path) {
            self.links.lock().unwrap().insert(n.tag.clone(), url);
        }
        let weak = Arc::downgrade(self);
        if let Err(e) = toast::show(&n, move |tag| on_toast_click(&weak, &tag)) {
            if !self.toasts_failed.swap(true, Ordering::Relaxed) {
                self.log(&format!(
                    "toasts are unavailable ({e}); they need the installer's Start-menu shortcut ({})",
                    toast::AUMID
                ));
            }
        }
    }
}

fn on_toast_click(weak: &Weak<Shared>, tag: &str) {
    let Some(sh) = weak.upgrade() else { return };
    if tag == "confirm" {
        if let Some(app) = sh.app.get() {
            show(app);
        }
        return;
    }
    let url = sh.links.lock().unwrap().get(tag).cloned();
    if let Some(url) = url {
        let _ = open_in_browser(&url);
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The runner shipped beside the app (`app-<version>\tmuxedo-runner.exe`, §12.2).
fn runner_path() -> PathBuf {
    beside_app("tmuxedo-runner.exe")
}

fn beside_app(name: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| name.into())
}

fn helper() -> Helper<HelperPipe> {
    Helper::new(HelperPipe::new())
}

fn local_app_data() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

fn system_root() -> String {
    std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())
}

fn hwnd(app: &AppHandle) -> *mut std::ffi::c_void {
    app.get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0)
        .unwrap_or(std::ptr::null_mut())
}

/// The runner pipe the dashboard reads: this user's, or the separate user's.
fn runner_pipe(sh: &Shared) -> std::io::Result<RunnerPipe> {
    if sh.isolation() == Isolation::SeparateUser {
        let sid = sh.account_sid.lock().unwrap().clone();
        return match sid {
            Some(sid) => RunnerPipe::for_user(&sid),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "the separate user is not set up",
            )),
        };
    }
    RunnerPipe::for_current_user()
}

/// Full access: the holder's logon task, running from this build's own copy
/// (holdertask). Done once per supervisor start; failures are logged and the
/// runner still starts (it waits for a holder). An older build's holder keeps
/// running: the runner restarts it once the machine is idle (Step::WaitIdle).
fn ensure_holder(sh: &Shared) {
    let Some(lad) = local_app_data() else { return };
    let v: Option<Value> = runner_output(&["version", "--json"]).and_then(|s| serde_json::from_str(&s).ok());
    let Some(build) = v.as_ref().and_then(|v| v["holderBuild"].as_str()).map(str::to_string) else {
        sh.log("holder task: the runner did not say its holder build");
        return;
    };
    let Some(want) = holdertask::holder_exe(&lad, &build) else {
        sh.log("holder task: an unexpected holder build name");
        return;
    };
    let sid = match tmuxedo_windows_core::win::current_user_sid() {
        Ok(s) => s,
        Err(e) => return sh.log(&format!("holder task: {e}")),
    };
    let running = runner_output(&["holder-info"])
        .as_deref()
        .and_then(holder_pid)
        .and_then(|pid| process::image_path(pid).ok().map(|p| (pid, p)));
    let running_text = running
        .as_ref()
        .map(|(pid, p)| (*pid, p.to_string_lossy().into_owned()));
    let steps = holdertask::plan(
        &want,
        want.is_file(),
        tasks::registered().as_deref(),
        running_text.as_ref().map(|(pid, p)| (*pid, p.as_str())),
    );
    if steps.is_empty() {
        return;
    }
    let old = running.map(|(_, p)| p);
    let r = tasks::apply(&steps, &want, &runner_path(), &sid, |pid| match &old {
        Some(img) => process::terminate_if(pid, img),
        None => Ok(()),
    });
    match r {
        Ok(()) => {
            sh.log(&format!("holder task: {steps:?} for holder build {build}"));
            if steps.iter().any(|s| matches!(s, holdertask::Step::WaitIdle(_))) {
                sh.log("holder update waits for an idle machine: the runner restarts the holder once no agent or chat turn is running");
            }
            tasks::remove_stale(&lad, &build);
        }
        Err(e) => sh.log(&format!("holder task: {e}")),
    }
}

/// End the owner's holder (and with it every terminal it holds): the task
/// first, so its supervisor does not start it again, then the holder, only
/// if its program is tmuxedo's runner (beside the app, or a holder copy).
fn end_owner_holder() -> Result<(), String> {
    tasks::end_and_delete();
    let Some(pid) = runner_output(&["holder-info"]).as_deref().and_then(holder_pid) else {
        return Ok(());
    };
    let img = process::image_path(pid).map_err(|e| e.to_string())?;
    let in_holder_dir = local_app_data().is_some_and(|l| img.starts_with(holdertask::holder_dir(&l)));
    let named = img
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case(holdertask::RUNNER_EXE));
    if !(named && (in_holder_dir || img == runner_path())) {
        return Err("the terminal holder is not tmuxedo's".into());
    }
    process::terminate_if(pid, &img).map_err(|e| e.to_string())
}

fn facts() -> MachineFacts {
    use tmuxedo_windows_core::win::facts;
    MachineFacts {
        device_name: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into()),
        model: facts::model(),
        arch: MachineFacts::build_arch().into(),
        os_version: facts::os_version(),
        app_version: Some(tmuxedo_windows_core::VERSION.into()),
    }
}

/// Run the bundled runner with `args` (no window) and return its stdout.
fn runner_output(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(runner_path())
        .args(args)
        .creation_flags(NO_WINDOW)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// About: versions, the signature, this PC.
fn about() -> About {
    let me = std::env::current_exe().unwrap_or_default();
    let signature = match WinTrust.check(&me) {
        Signature::Valid(id) => format!("Signed by {}", id.subject),
        Signature::Unsigned => "Development build (not signed)".into(),
        Signature::Invalid(why) => format!("Signature problem: {why}"),
    };
    let v: Option<Value> = runner_output(&["version", "--json"]).and_then(|s| serde_json::from_str(&s).ok());
    let f = facts();
    About {
        app_version: tmuxedo_windows_core::VERSION.into(),
        runner_version: v.as_ref().and_then(|v| v["version"].as_str().map(Into::into)),
        holder_build: v.as_ref().and_then(|v| v["holderBuild"].as_str().map(Into::into)),
        signature,
        os: f.os_version,
        model: f.model,
    }
}

/// Start the supervisor unless one runs. It ends when the runner is stopped or refused.
fn start_supervisor(app: &AppHandle, sh: &Arc<Shared>) {
    if sh.supervising.swap(true, Ordering::SeqCst) {
        return;
    }
    sh.stopping.store(false, Ordering::SeqCst);
    let (app, sh) = (app.clone(), sh.clone());
    std::thread::spawn(move || {
        supervise(&app, &sh);
        sh.supervising.store(false, Ordering::SeqCst);
    });
}

fn supervise(app: &AppHandle, sh: &Arc<Shared>) {
    if sh.isolation() == Isolation::SeparateUser {
        return supervise_separate(app, sh);
    }
    if CredentialManager::default().load().ok().flatten().is_some() {
        ensure_holder(sh);
    }
    let mut backoff = Backoff::default();
    loop {
        if sh.stopping.load(Ordering::SeqCst) {
            sh.update(app, |v| v.status = "off");
            return;
        }
        let cred = CredentialManager::default().load().ok().flatten();
        let key = key_store().load().ok().flatten();
        let (Some(cred), Some(key)) = (cred, key) else {
            sh.update(app, |v| {
                v.status = "notPaired";
                v.machine = None;
            });
            return;
        };
        // App integrity (§13): before EVERY launch, the runner's signature and signer.
        let me = std::env::current_exe().unwrap_or_default();
        if let Err(why) = verify_before_launch(&WinTrust, &me, &runner_path()) {
            sh.log(&why);
            sh.update(app, |v| {
                v.status = "blocked";
                v.machine = Some(cred.machine.clone());
                v.message = Some(format!("tmuxedo did not start its runner: {why}."));
            });
            return;
        }
        let machine = cred.machine.clone();
        sh.update(app, |v| {
            v.status = "connecting";
            v.machine = Some(machine);
        });
        let started = Instant::now();
        let code = match run_once(app, sh, &cred, Arc::from(key)) {
            Ok(code) => code,
            Err(e) => {
                sh.update(app, |v| {
                    v.message = Some(format!("tmuxedo could not start its runner: {e}"))
                });
                1
            }
        };
        match after_exit(
            code,
            sh.stopping.load(Ordering::SeqCst),
            started.elapsed(),
            &mut backoff,
        ) {
            AfterExit::Off => {
                sh.update(app, |v| v.status = "off");
                return;
            }
            AfterExit::Refused => {
                // The server revoked this PC (or refused its key): the credential is useless now.
                key_store().delete();
                let _ = CredentialManager::default().delete();
                forget_account(sh);
                sh.toast(notices::unpaired_notice(&cred.machine.name));
                sh.update(app, |v| {
                    v.status = status_word(Status::Refused);
                    v.machine = None;
                    v.cards.clear();
                    v.needs_you = 0;
                    v.message = Some("This PC was unpaired. Pair it again to use it from tmuxedo.".into());
                });
                return;
            }
            AfterExit::Restart(d) => {
                sh.update(app, |v| v.status = "connecting");
                std::thread::sleep(d);
            }
        }
    }
}

/// Separate user (§8.1): the helper starts the holder and the runner as the
/// account; the app serves their signer and watches the runner through the
/// helper. The helper's own supervisor restarts a runner that exits; a runner
/// that is gone anyway is started again with backoff.
fn supervise_separate(app: &AppHandle, sh: &Arc<Shared>) {
    let mut backoff = Backoff::default();
    let h = helper();
    loop {
        if sh.stopping.load(Ordering::SeqCst) {
            let _ = h.stop_runner();
            *sh.account_signer.lock().unwrap() = None;
            sh.update(app, |v| v.status = "off");
            return;
        }
        let cred = CredentialManager::default().load().ok().flatten();
        let key = key_store().load().ok().flatten();
        let (Some(cred), Some(key)) = (cred, key) else {
            sh.update(app, |v| {
                v.status = "notPaired";
                v.machine = None;
            });
            return;
        };
        let me = std::env::current_exe().unwrap_or_default();
        if let Err(why) = verify_before_launch(&WinTrust, &me, &runner_path()) {
            sh.log(&why);
            sh.update(app, |v| {
                v.status = "blocked";
                v.machine = Some(cred.machine.clone());
                v.message = Some(format!("tmuxedo did not start its runner: {why}."));
            });
            return;
        }
        let state = h.state();
        sh.update(app, |v| v.iso = IsoPhase::of(&state));
        let Some(sid) = state.ok().filter(|s| s.set_up).and_then(|s| s.sid) else {
            sh.update(app, |v| {
                v.status = "off";
                v.machine = Some(cred.machine.clone());
                v.message = Some(
                    "Terminals run as a separate user, which is not set up. Set it up in Settings → Isolation.".into(),
                );
            });
            return;
        };
        *sh.account_sid.lock().unwrap() = Some(sid.clone());
        let machine = cred.machine.clone();
        sh.update(app, |v| {
            v.status = "connecting";
            v.machine = Some(machine);
        });
        let lookup = token_lookup(&cred.runner_token).unwrap_or_default().to_string();
        let confirm = sh
            .settings
            .lock()
            .unwrap()
            .confirm_on_pc
            .then(|| sh.confirm.get().cloned())
            .flatten();
        let (a, s2) = (app.clone(), sh.clone());
        let signer = match account_signer(&sid, Arc::from(key), lookup, confirm, Some(sh.ssh.clone()), move |o| {
            if o == Outcome::Signed {
                s2.signed.fetch_add(1, Ordering::Relaxed);
                s2.update(&a, |_| {});
            }
        }) {
            Ok(s) => s,
            Err(e) => {
                sh.update(app, |v| {
                    v.message = Some(format!("tmuxedo could not start its signer: {e}"))
                });
                std::thread::sleep(backoff.next_delay());
                continue;
            }
        };
        sh.restart.store(false, Ordering::SeqCst);
        let guardrails = sh.settings.lock().unwrap().helper_guardrails();
        match h.start_runner(&cred.machine.server, &cred.runner_token, &signer.name, &guardrails) {
            Ok(pid) => {
                signer.set_runner_pid(pid);
                sh.log(&format!("separate user: runner started (pid {})", pid.unwrap_or(0)));
            }
            Err(e) => {
                sh.update(app, |v| {
                    v.message = Some(format!("The separate user's runner did not start: {e}"))
                });
                drop(signer);
                std::thread::sleep(backoff.next_delay());
                continue;
            }
        }
        *sh.account_signer.lock().unwrap() = Some(signer);
        let started = Instant::now();
        // Watch: the helper's runner state every two seconds.
        loop {
            for _ in 0..20 {
                if sh.stopping.load(Ordering::SeqCst) || sh.restart.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if sh.stopping.load(Ordering::SeqCst) || sh.restart.load(Ordering::SeqCst) {
                break;
            }
            match h.state() {
                Ok(st) if st.runner_pid.is_some() => {}
                Ok(_) => {
                    sh.log("separate user: the runner is not running");
                    break;
                }
                Err(e) => {
                    sh.log(&format!("separate user: {e}"));
                    break;
                }
            }
        }
        *sh.account_signer.lock().unwrap() = None;
        if sh.stopping.load(Ordering::SeqCst) || sh.restart.load(Ordering::SeqCst) {
            continue;
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Backoff::default();
        }
        sh.update(app, |v| v.status = "connecting");
        std::thread::sleep(backoff.next_delay());
    }
}

fn forget_account(sh: &Shared) {
    let mut s = sh.settings.lock().unwrap();
    s.forget_pairing();
    let _ = save_settings(&s);
}

/// One run of the runner: the signer pipe, the launch, the output lines; returns the exit code.
fn run_once(app: &AppHandle, sh: &Arc<Shared>, cred: &Credential, key: Arc<dyn MachineKey>) -> std::io::Result<u32> {
    let lookup = token_lookup(&cred.runner_token).unwrap_or_default().to_string();
    let mut opts = sh.settings.lock().unwrap().runner_options();
    // Full access: the holder is the `\tmuxedo\holder` task (ensure_holder),
    // and an older build of it is restarted by the runner once idle.
    opts.holder_task = true;
    let confirm = opts.confirm_timeout.and(sh.confirm.get().cloned());
    let pipe = signer_pipe()?;
    let env: Vec<(String, String)> = std::env::vars().collect();
    let spec = runner_spec(
        runner_path(),
        &cred.machine.server,
        &cred.runner_token,
        Some(pipe.child_value()),
        &opts,
        &env,
    );
    let mut runner = launch(&spec, Some(&pipe.child))?;
    // Only the runner holds the child end now.
    drop(pipe.child);
    let (a, s) = (app.clone(), sh.clone());
    serve(pipe.server, key, lookup, confirm, Some(sh.ssh.clone()), move |o| {
        if o == Outcome::Signed {
            s.signed.fetch_add(1, Ordering::Relaxed);
            s.update(&a, |_| {});
        }
    })?;
    if let Some(out) = runner.output.take() {
        let (a, s) = (app.clone(), sh.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                s.log(&line);
                if let Some((_, user)) = parse_welcome(&line) {
                    // (Separate user: the helper holds the runner's output, so nothing is learned there.)
                    // The account is pinned at the first connection; restart to pass --allow-user.
                    let learned = {
                        let mut st = s.settings.lock().unwrap();
                        st.learn_account(&user) && save_settings(&st).is_ok()
                    };
                    if learned {
                        s.restart_runner();
                    }
                }
                if let Some(st) = status_from_line(&line) {
                    s.update(&a, |v| v.status = status_word(st));
                }
                s.live_line(&a, &line);
            }
        });
    }
    let runner = Arc::new(runner);
    *sh.runner.lock().unwrap() = Some(runner.clone());
    let code = loop {
        if let Some(c) = runner.wait(500) {
            break c;
        }
    };
    *sh.runner.lock().unwrap() = None;
    sh.live_reset(app);
    Ok(code)
}

/// The dashboard's poller: the runner's local API every two seconds while paired.
fn start_poller(app: &AppHandle, sh: &Arc<Shared>) {
    let (app, sh) = (app.clone(), sh.clone());
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let (status, machine) = {
                let v = sh.view.lock().unwrap();
                (v.status, v.machine.clone())
            };
            let Ok(api) = runner_pipe(&sh).map(LocalApi::new) else {
                continue;
            };
            if !matches!(status, "connected" | "connecting") {
                continue;
            }
            // Separate user: the runner's output is the helper's, so its answering is the status.
            let separate = sh.isolation() == Isolation::SeparateUser;
            match api.snapshot(machine.as_ref().map(|m| m.machine_id.as_str())) {
                Ok(snap) => {
                    if separate {
                        sh.update(&app, |v| v.status = "connected");
                    }
                    apply_snapshot(&app, &sh, snap, machine.as_ref())
                }
                Err(e) => {
                    sh.needs.lock().unwrap().reset();
                    sh.update(&app, |v| {
                        v.cards_error = Some(e.to_string());
                        if separate {
                            v.status = "connecting";
                        }
                    });
                }
            }
        }
    });
}

fn apply_snapshot(app: &AppHandle, sh: &Arc<Shared>, snap: Snapshot, machine: Option<&PairedMachine>) {
    let pc = machine.map(|m| m.name.clone()).unwrap_or_else(|| facts().device_name);
    let fresh = sh
        .needs
        .lock()
        .unwrap()
        .update(&snap, &pc, machine.map(|m| m.machine_id.as_str()));
    for n in fresh {
        sh.toast(n);
    }
    sh.update(app, |v| {
        v.needs_you = snap.needs_you();
        v.cards = snap.cards;
        v.cards_error = None;
    });
}

#[tauri::command]
fn state(sh: State<'_, Arc<Shared>>) -> View {
    let mut v = sh.view.lock().unwrap().clone();
    v.signed_proofs = sh.signed.load(Ordering::Relaxed);
    v.settings = sh.settings.lock().unwrap().clone();
    v
}

/// "Pair this PC": a NEW key (TPM, else software), then the QR / link screen.
#[tauri::command]
fn pair_begin(app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    if CredentialManager::default().load()?.is_some() {
        return Err("This PC is already paired. Unpair it first.".into());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut p = sh.pairing.lock().unwrap();
        if p.is_some() {
            return Ok(());
        }
        *p = Some(cancel.clone());
    }
    let sh = sh.inner().clone();
    std::thread::spawn(move || {
        pair(&app, &sh, &cancel);
        *sh.pairing.lock().unwrap() = None;
        *sh.started.lock().unwrap() = None;
    });
    Ok(())
}

fn pair(app: &AppHandle, sh: &Arc<Shared>, cancel: &AtomicBool) {
    let fail = |m: String| sh.update(app, |v| v.pairing = Phase::Failed { message: m });
    let api = match UreqHttp::new(&sh.server) {
        Ok(h) => PairingApi::new(h),
        Err(e) => return fail(e),
    };
    let keys = key_store();
    let key = match keys.create() {
        Ok(k) => k,
        Err(e) => return fail(format!("This PC could not make its key: {e}")),
    };
    let pc = facts().device_name;
    let last = Mutex::new(Phase::Idle);
    let (end, token) = {
        let mut flow = PairingFlow::new(
            &api,
            facts(),
            now_ms,
            |d| {
                let until = Instant::now() + d;
                while Instant::now() < until && !cancel.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(100));
                }
            },
            |p, s| {
                let screen = s.map(|s| ScreenView {
                    screen: s.clone(),
                    qr_svg: crate::qr::svg(&s.qr_payload).unwrap_or_default(),
                });
                let before = std::mem::replace(&mut *last.lock().unwrap(), p.clone());
                if let Some(n) = notices::pairing_notice(&before, p, &pc) {
                    sh.toast(n);
                }
                sh.update(app, |v| {
                    v.pairing = p.clone();
                    if screen.is_some() || !matches!(p, Phase::Waiting { .. }) {
                        v.screen = screen;
                    }
                });
            },
        )
        .on_started(|s| *sh.started.lock().unwrap() = Some(s.clone()));
        flow.run(&*key, cancel)
    };
    match (end, token) {
        (Phase::Paired { machine }, Some(runner_token)) => {
            if let Err(e) = CredentialManager::default().save(&Credential { runner_token, machine }) {
                keys.delete();
                return fail(format!("This PC could not store its credential: {e}"));
            }
            sh.update(app, |v| v.message = None);
            start_supervisor(app, sh);
        }
        // Cancelled, denied, expired: the unused key goes.
        _ => keys.delete(),
    }
}

#[tauri::command]
fn pair_cancel(sh: State<'_, Arc<Shared>>) {
    if let Some(c) = sh.pairing.lock().unwrap().as_ref() {
        c.store(true, Ordering::SeqCst);
    }
}

/// "Use a passkey": Windows Hello approves this PC's own attempt
/// (`/api/pair/self`); the running poll then delivers the token.
#[tauri::command(async)]
fn pair_passkey(app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    let started = sh.started.lock().unwrap().clone().ok_or("Start pairing first.")?;
    let hwnd = hwnd(&app);
    sh.update(&app, |v| v.passkey_busy = true);
    let r = UreqHttp::new(&sh.server).map(PairingApi::new).and_then(|api| {
        api.approve_with_passkey(&started, &sh.server, &WindowsHello { hwnd }, &facts().device_name)
            .map_err(|e| e.message)
    });
    sh.update(&app, |v| v.passkey_busy = false);
    match r {
        Ok(_) => Ok(()),
        Err(m) if m == "Cancelled." => Ok(()),
        Err(m) => Err(m),
    }
}

/// Unpair: stop the runner, revoke on the server (signed with the key), then delete the key and the token.
/// Off the main thread: it waits on the network.
#[tauri::command(async)]
fn unpair(app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    sh.stop_runner();
    let cred = CredentialManager::default().load()?;
    let keys = key_store();
    let mut note = None;
    if let (Some(cred), Ok(Some(key))) = (cred, keys.load()) {
        let revoked = UreqHttp::new(&cred.machine.server)
            .map(PairingApi::new)
            .and_then(|api| api.unpair(&cred.runner_token, &*key, now_ms()).map_err(|e| e.message));
        if let Err(e) = revoked {
            note = Some(format!(
                "Unpaired here, but tmuxedo could not be told ({e}). Remove this PC in Settings → Machines too."
            ));
        }
    }
    keys.delete();
    CredentialManager::default().delete()?;
    forget_account(&sh);
    sh.update(&app, |v| {
        v.status = "notPaired";
        v.machine = None;
        v.pairing = Phase::Idle;
        v.screen = None;
        v.cards.clear();
        v.needs_you = 0;
        v.message = note;
    });
    Ok(())
}

/// THE KILL SWITCH (works with tmuxedo's servers down): stop the runner, end
/// the holder (and with it every pane's job: every terminal on this PC ends),
/// delete the credential and the key here. Revoking on tmuxedo.dev is separate.
#[tauri::command(async)]
fn kill_switch(app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    sh.stop_runner();
    let mut notes = Vec::new();
    if let Err(e) = end_owner_holder() {
        notes.push(format!("the terminal holder could not be stopped ({e})"));
    }
    // Separate user: every process of the account ends (the helper's stopAll).
    match helper().stop_all() {
        Ok(n) if n > 0 => sh.log(&format!("kill switch: the separate user's {n} processes ended")),
        Ok(_) => {}
        Err(e) if e.missing() => {}
        Err(e) => {
            if sh.isolation() == Isolation::SeparateUser {
                notes.push(format!("the separate user's terminals could not be stopped ({e})"));
            }
        }
    }
    *sh.account_signer.lock().unwrap() = None;
    key_store().delete();
    if let Err(e) = CredentialManager::default().delete() {
        notes.push(format!("the credential could not be deleted ({e})"));
    }
    forget_account(&sh);
    sh.log(
        "kill switch: runner, holder and the separate user's processes stopped, credential and key deleted on this PC",
    );
    let msg = if notes.is_empty() {
        "Kill switch: everything stopped and this PC's credential deleted. Revoke it on tmuxedo.dev as well.".into()
    } else {
        format!(
            "Kill switch: stopped, but {}. Revoke this PC on tmuxedo.dev as well.",
            notes.join("; ")
        )
    };
    sh.update(&app, |v| {
        v.status = "notPaired";
        v.machine = None;
        v.cards.clear();
        v.needs_you = 0;
        v.message = Some(msg);
    });
    Ok(())
}

// ── Settings → Isolation (§8.1; the Mac's IsolationManager) ──

/// Ask the helper how the separate user is; remember its SID.
fn refresh_iso(app: &AppHandle, sh: &Shared) {
    let st = helper().state();
    if let Ok(s) = &st {
        *sh.account_sid.lock().unwrap() = s.sid.clone();
    }
    sh.update(app, |v| v.iso = IsoPhase::of(&st));
}

/// Run one Isolation step with its busy line, then show the outcome.
fn iso_step<T>(app: &AppHandle, sh: &Shared, what: &str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    sh.update(app, |v| {
        v.iso_busy = Some(what.into());
        v.iso_error = None;
    });
    let r = f();
    if let Err(e) = &r {
        sh.log(&format!("separate user: {e}"));
    }
    sh.update(app, |v| {
        v.iso_busy = None;
        v.iso_error = r.as_ref().err().cloned();
    });
    refresh_iso(app, sh);
    r
}

fn save_isolation(sh: &Shared, f: impl FnOnce(&mut AppSettings)) -> Result<(), String> {
    let mut s = sh.settings.lock().unwrap();
    let mut next = s.clone();
    f(&mut next);
    save_settings(&next)?;
    *s = next;
    Ok(())
}

#[tauri::command(async)]
fn iso_refresh(app: AppHandle, sh: State<'_, Arc<Shared>>) {
    refresh_iso(&app, &sh);
}

/// Create (or repair) the separate user; nothing moves yet.
#[tauri::command(async)]
fn iso_setup(app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    iso_step(&app, &sh, "Setting up the separate user…", || {
        helper().setup().map(|_| ()).map_err(|e| e.message)
    })
}

/// Move terminals to the separate user: the owner's holder and its terminals
/// end, and from now on the helper starts the holder and the runner as the account.
#[tauri::command(async)]
fn iso_move(app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    let sh = sh.inner().clone();
    iso_step(&app, &sh, "Moving terminals to the separate user…", || {
        let h = helper();
        let st = h.state().map_err(|e| e.message)?;
        if !st.set_up || st.sid.is_none() {
            h.setup().map_err(|e| e.message)?;
        }
        sh.stop_and_wait();
        if let Err(e) = end_owner_holder() {
            sh.log(&format!("separate user: your own terminal holder: {e}"));
        }
        save_isolation(&sh, |s| s.isolation = Isolation::SeparateUser)?;
        sh.log("separate user: terminals run as the separate user from now on");
        Ok(())
    })?;
    sh.update(&app, |v| {
        v.message = Some(format!(
            "Terminals now run as the separate user “{}”. Your earlier terminals ended.",
            tmuxedo_windows_core::helper::ACCOUNT
        ))
    });
    start_supervisor(&app, &sh);
    Ok(())
}

/// Back to full access: the separate user's processes end; it stays set up.
#[tauri::command(async)]
fn iso_full(app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    let sh = sh.inner().clone();
    iso_step(&app, &sh, "Switching to full access…", || {
        sh.stop_and_wait();
        match helper().stop_all() {
            Ok(_) => {}
            Err(e) if e.missing() => {}
            Err(e) => return Err(e.message),
        }
        save_isolation(&sh, |s| s.isolation = Isolation::FullAccess)?;
        sh.log("full access: terminals run as you from now on");
        Ok(())
    })?;
    start_supervisor(&app, &sh);
    Ok(())
}

/// Remove the separate user: its terminals, profile (and its agents' logins)
/// and every folder grant go; terminals run as the owner again.
#[tauri::command(async)]
fn iso_remove(app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    let sh = sh.inner().clone();
    iso_step(&app, &sh, "Removing the separate user…", || {
        sh.stop_and_wait();
        let grants = sh.settings.lock().unwrap().grants.clone();
        for g in &grants {
            if let Err(e) = tasks::grant(&beside_app(HELPER_EXE), false, g) {
                sh.log(&format!("separate user: {g} could not be revoked: {e}"));
            }
        }
        match helper().uninstall() {
            Ok(()) => {}
            Err(e) if e.missing() => {}
            Err(e) => return Err(e.message),
        }
        *sh.account_sid.lock().unwrap() = None;
        save_isolation(&sh, |s| {
            s.isolation = Isolation::FullAccess;
            s.grants.clear();
        })?;
        sh.log("separate user removed: its terminals, profile and grants are gone");
        Ok(())
    })?;
    start_supervisor(&app, &sh);
    Ok(())
}

/// Grant a folder (the system picker) to the separate user, as the owner.
#[tauri::command(async)]
fn iso_grant(app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    let Some(path) = crate::native::pick_folder(hwnd(&app)) else {
        return Ok(());
    };
    iso_step(&app, &sh, &format!("Granting {path}…"), || {
        tasks::grant(&beside_app(HELPER_EXE), true, &path)?;
        save_isolation(&sh, |s| {
            let _ = s.add_grant(&path);
        })
    })
}

/// Revoke a granted folder (only one on the list).
#[tauri::command(async)]
fn iso_revoke(path: String, app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    if !sh.settings.lock().unwrap().grants.iter().any(|g| g == &path) {
        return Err("That folder is not granted.".into());
    }
    iso_step(&app, &sh, &format!("Revoking {path}…"), || {
        tasks::grant(&beside_app(HELPER_EXE), false, &path)?;
        save_isolation(&sh, |s| {
            s.remove_grant(&path);
        })
    })
}

/// A switch from Settings (Guardrails) or the bell.
#[tauri::command]
fn set_settings(app: AppHandle, change: Value, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    let applied = {
        let mut s = sh.settings.lock().unwrap();
        let mut next = s.clone();
        let a = next.apply(&change)?;
        if a != Applied::Unchanged {
            save_settings(&next)?;
            *s = next;
        }
        a
    };
    if applied == Applied::RestartRunner {
        sh.restart_runner();
    }
    sh.update(&app, |_| {});
    Ok(())
}

/// The person's answer to "Allow remote control?". Allow asks Windows Hello
/// first (§8.3); without a verified Hello the question stays open (Deny and
/// the timeout still work) and the window says why.
#[tauri::command(async)]
fn confirm_answer(ticket: String, allow: bool, app: AppHandle, sh: State<'_, Arc<Shared>>) {
    let Some(b) = sh.confirm.get() else { return };
    if !allow {
        b.answer(&ticket, false);
        sh.update(&app, |v| v.confirm_note = None);
        return;
    }
    let pc = sh
        .view
        .lock()
        .unwrap()
        .machine
        .as_ref()
        .map(|m| m.name.clone())
        .unwrap_or_default();
    sh.update(&app, |v| {
        v.confirm_busy = true;
        v.confirm_note = None;
    });
    let verified = crate::native::hello(hwnd(&app), &pc);
    if let Err(why) = &verified {
        sh.log(&format!("confirm: Allow not given: {why}"));
    } else {
        b.answer(&ticket, true);
    }
    sh.update(&app, |v| {
        v.confirm_busy = false;
        v.confirm_note = verified.err();
    });
}

/// Open a card in the browser: only a pane the dashboard is showing.
#[tauri::command]
fn open_pane(pane_id: String, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    let (href, server) = {
        let v = sh.view.lock().unwrap();
        let href = v.cards.iter().find(|c| c.pane_id == pane_id).map(|c| c.href.clone());
        (href, v.machine.as_ref().map(|m| m.server.clone()))
    };
    let href = href.ok_or("That session is gone.")?;
    let url = notices::toast_url(server.as_deref().unwrap_or(&sh.server), &href).ok_or("No link for it.")?;
    open_in_browser(&url)
}

/// The "+" sheet's rows: this PC's shells and WSL distributions.
#[tauri::command(async)]
fn shell_offers(sh: State<'_, Arc<Shared>>) -> Vec<Offer> {
    let found = detect_shells(sh.isolation() == Isolation::FullAccess);
    let offers = found.iter().map(ShellChoice::offer).collect();
    *sh.offered.lock().unwrap() = found;
    offers
}

fn on_path(exe: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
}

/// `wsl`: WSL distributions belong to the owner; the separate user has none.
fn detect_shells(wsl: bool) -> Vec<ShellChoice> {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let pwsh = on_path("pwsh.exe").is_some() || pf.as_ref().is_some_and(|p| p.join(r"PowerShell\7\pwsh.exe").is_file());
    let git_bash = pf
        .as_ref()
        .map(|p| p.join(r"Git\bin\bash.exe"))
        .filter(|p| p.is_file())
        .or_else(|| {
            // …\Git\cmd\git.exe → …\Git\bin\bash.exe
            on_path("git.exe")
                .and_then(|g| g.parent()?.parent().map(|r| r.join(r"bin\bash.exe")))
                .filter(|p| p.is_file())
        });
    let sys = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| r"C:\Windows".into());
    let wsl = if wsl {
        std::process::Command::new(sys.join(r"System32\wsl.exe"))
            .args(["-l", "-q"])
            .creation_flags(NO_WINDOW)
            .output()
            .map(|o| shells::parse_wsl_list(&o.stdout))
            .unwrap_or_default()
    } else {
        vec![]
    };
    shells::offered(pwsh, git_bash.as_deref().and_then(Path::to_str), &wsl)
}

/// The **+** card: a new session with the chosen shell, then its terminal in the browser.
#[tauri::command(async)]
fn new_session(id: String, app: AppHandle, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    let choice = shells::pick(&sh.offered.lock().unwrap(), &id).ok_or("Pick a shell from the list.")?;
    let api = runner_pipe(&sh).map(LocalApi::new).map_err(|e| e.to_string())?;
    let (machine_id, server) = {
        let v = sh.view.lock().unwrap();
        let m = v.machine.as_ref();
        (m.map(|m| m.machine_id.clone()), m.map(|m| m.server.clone()))
    };
    let card = api.new_session(&choice, &system_root()).map_err(|e| e.to_string())?;
    let href = tmuxedo_windows_core::dashboard::pane_href(machine_id.as_deref(), &card.pane_id);
    if let Some(url) = notices::toast_url(server.as_deref().unwrap_or(&sh.server), &href) {
        let _ = open_in_browser(&url);
    }
    sh.update(&app, |_| {});
    Ok(())
}

/// About → Log: the runner's recent lines.
#[tauri::command]
fn runner_log(sh: State<'_, Arc<Shared>>) -> Vec<String> {
    sh.log.lock().unwrap().iter().cloned().collect()
}

/// "Open in my browser": only the pairing link this app was given, or the
/// app's own pages on the server.
#[tauri::command]
fn open_link(url: String, sh: State<'_, Arc<Shared>>) -> Result<(), String> {
    let (allowed, server) = {
        let v = sh.view.lock().unwrap();
        let pairing = v.screen.as_ref().is_some_and(|s| s.screen.browser_url == url);
        (pairing, v.machine.as_ref().map(|m| m.server.clone()))
    };
    if allowed {
        return open_in_browser(&url);
    }
    // A path the window names ("/settings/machines"), on this app's server only.
    let full = notices::toast_url(server.as_deref().unwrap_or(&sh.server), &url).ok_or("not a tmuxedo link")?;
    open_in_browser(&full)
}

fn open_in_browser(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let w: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    let open: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated strings; ShellExecuteW returns a value > 32 on success.
    let r = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            open.as_ptr(),
            w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (r as isize) <= 32 {
        return Err("the browser could not be opened".into());
    }
    Ok(())
}

fn show(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// The confirm broker: its questions go to the window (brought to the front) and a toast.
fn make_broker(sh: &Arc<Shared>) -> Arc<ConfirmBroker> {
    let weak = Arc::downgrade(sh);
    let asked = Mutex::new(0usize);
    Arc::new(ConfirmBroker::new(
        || now_ms().max(0) as u64,
        || {
            let b = tmuxedo_windows_core::win::pipe::random16().unwrap_or_default();
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        },
        move || {
            let Some(sh) = weak.upgrade() else { return };
            let Some(app) = sh.app.get().cloned() else { return };
            let pending = sh.confirm.get().map(|b| b.pending()).unwrap_or_default();
            let more = {
                let mut a = asked.lock().unwrap();
                let more = pending.len() > *a;
                *a = pending.len();
                more
            };
            if more {
                show(&app);
                let pc = sh
                    .view
                    .lock()
                    .unwrap()
                    .machine
                    .as_ref()
                    .map(|m| m.name.clone())
                    .unwrap_or_default();
                sh.toast(notices::confirm_notice(&pc));
            }
            sh.update(&app, |v| {
                if pending.is_empty() {
                    v.confirm_note = None;
                }
                v.confirm = pending;
            });
        },
    ))
}

pub fn run() {
    toast::init();
    let server = std::env::var("TMUXEDO_SERVER").unwrap_or_else(|_| DEFAULT_SERVER.into());
    let shared = Arc::new(Shared::new(server));
    let _ = shared.confirm.set(make_broker(&shared));
    let setup_shared = shared.clone();
    tauri::Builder::default()
        .manage(shared)
        .invoke_handler(tauri::generate_handler![
            state,
            pair_begin,
            pair_cancel,
            pair_passkey,
            unpair,
            kill_switch,
            set_settings,
            confirm_answer,
            open_pane,
            shell_offers,
            new_session,
            runner_log,
            open_link,
            iso_refresh,
            iso_setup,
            iso_move,
            iso_full,
            iso_remove,
            iso_grant,
            iso_revoke
        ])
        .setup(move |app| {
            let sh = setup_shared.clone();
            let _ = sh.app.set(app.handle().clone());
            let open = MenuItem::with_id(app, "open", "Open tmuxedo", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit tmuxedo", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &quit])?;
            let icon = app.default_window_icon().cloned().ok_or("the app has no icon")?;
            if icon.width() == icon.height() {
                let _ = sh.tray_base.set((icon.rgba().to_vec(), icon.width()));
            }
            let quit_sh = sh.clone();
            TrayIconBuilder::with_id("main")
                .icon(icon)
                .tooltip("tmuxedo")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, e| match e.id().as_ref() {
                    "open" => show(app),
                    "quit" => {
                        quit_sh.stop_runner();
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, e| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = e
                    {
                        show(tray.app_handle());
                    }
                })
                .build(app)?;
            let handle = app.handle().clone();
            let about_sh = sh.clone();
            std::thread::spawn(move || {
                refresh_iso(&handle, &about_sh);
                let a = about();
                about_sh.update(&handle, |v| v.about = a);
            });
            start_supervisor(app.handle(), &sh);
            start_poller(app.handle(), &sh);
            Ok(())
        })
        .on_window_event(|w, e| {
            // Closing the window keeps the app in the tray; Quit is in the tray's menu.
            if let WindowEvent::CloseRequested { api, .. } = e {
                api.prevent_close();
                let _ = w.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("tmuxedo could not start");
}
