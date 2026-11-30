//! Device loans (docs/design/device-hosts.md §6): a machine lent to a team
//! makes a fresh simulator or emulator for each person who borrows one, and
//! deletes it when they are done, so the next person starts clean.
//!
//! - `devices.lease {lease, platform, deviceType, runtime}` (iOS):
//!   `simctl create tmuxedo-lease-<lease> <deviceType> <runtime>`, `boot`,
//!   `bootstatus -b`; answers the live source id (`simulator:<udid>`).
//! - `devices.lease {lease, platform: "android", avd}`: `emulator -avd <avd>
//!   -read-only -no-window -no-snapshot-save -port <p>` (a read-only AVD
//!   writes nothing back, so wiping is stopping it); waits for
//!   `sys.boot_completed`; answers `emulator:emulator-<p>`.
//! - `devices.release {lease}`: shut it down and delete it. Unknown leases
//!   answer ok (web may ask twice).
//! - `devices.leases`: what this machine holds, with idle seconds.
//! - `devices.catalog`: device types, runtimes and AVDs it could lend.
//!
//! With `TMUXEDO_LIVE_TEST_SOURCE=1` (the e2e runner box) the Android AVD
//! [`TEST_AVD`] is offered too, and lending it lends the test-pattern source,
//! so the borrowing journey runs on a machine with no simulators.
//!
//! Gateway only (web decides who borrows). A loan with no input on its device
//! for [`IDLE`] is returned here and reported as the durable event
//! `device_lease_ended {lease, reason: "idle"}`. Simulators named
//! `tmuxedo-lease-*` that no loan holds (a runner restart, a release web
//! could not deliver) are deleted before each new loan.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::live_devices::Device;
use crate::live_window::find_in_path;

pub const METHODS: &[&str] = &["devices.lease", "devices.release", "devices.leases", "devices.catalog"];
/// The test device (only with the test-pattern source on): lends `test:pattern`.
pub const TEST_AVD: &str = "tmuxedo-test";
const TEST_SOURCE: &str = "test:pattern";

/// Every loaned simulator's name starts with this.
pub const PREFIX: &str = "tmuxedo-lease-";
/// A loan with no input this long is returned.
pub const IDLE: Duration = Duration::from_secs(15 * 60);
/// Making and booting a device gives up after this (web waits a little longer).
const BOOT_TIMEOUT: Duration = Duration::from_secs(100);
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// Emulator console ports for loans (even numbers; adb uses port + 1).
const PORTS: std::ops::RangeInclusive<u16> = 5600..=5680;

/// A lease id from web (a cuid): letters, digits, `_` and `-`.
pub fn valid_lease(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A simctl device type / runtime id or an AVD name: nothing a shell or a flag parser would read.
pub fn valid_tool_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

pub fn sim_name(lease: &str) -> String {
    format!("{PREFIX}{lease}")
}

/// What to make, from `devices.lease` params.
#[derive(Debug, Clone, PartialEq)]
pub enum Want {
    Ios { device_type: String, runtime: String },
    Android { avd: String },
}

pub fn parse_want(p: &Value) -> Result<(String, Want), String> {
    let lease = p["lease"]
        .as_str()
        .filter(|l| valid_lease(l))
        .ok_or("lease must be a lease id")?;
    let id = |k: &str| p[k].as_str().filter(|v| valid_tool_id(v)).map(str::to_string);
    let want = match p["platform"].as_str() {
        Some("ios") => Want::Ios {
            device_type: id("deviceType").ok_or("deviceType must be a simulator device type id")?,
            runtime: id("runtime").ok_or("runtime must be a simulator runtime id")?,
        },
        Some("android") => Want::Android {
            avd: id("avd").ok_or("avd must be an Android virtual device name")?,
        },
        _ => return Err("platform must be ios or android".into()),
    };
    Ok((lease.to_string(), want))
}

/// `simctl create` prints the new device's UDID.
pub fn parse_udid(out: &str) -> Option<String> {
    let u = out.trim();
    (u.len() == 36 && u.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')).then(|| u.to_string())
}

/// `simctl list devices -j` → UDIDs of loan simulators whose name no held loan has.
pub fn leftovers(list_json: &str, held: &[String]) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(list_json) else {
        return vec![];
    };
    let mut out = vec![];
    for devs in v["devices"].as_object().into_iter().flat_map(|m| m.values()) {
        for d in devs.as_array().into_iter().flatten() {
            if let (Some(name), Some(udid)) = (d["name"].as_str(), d["udid"].as_str()) {
                if name.starts_with(PREFIX) && !held.iter().any(|h| h == name) {
                    out.push(udid.to_string());
                }
            }
        }
    }
    out
}

/// `simctl list devicetypes -j`, `simctl list runtimes -j` and `emulator -list-avds` → the catalog.
pub fn catalog(device_types: &str, runtimes: &str, avds: &str) -> Value {
    let list = |s: &str, key: &str| -> Vec<Value> {
        let Ok(v) = serde_json::from_str::<Value>(s) else {
            return vec![];
        };
        v[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["isAvailable"].as_bool() != Some(false))
            .filter_map(|d| {
                let id = d["identifier"].as_str().filter(|i| valid_tool_id(i))?;
                let name = d["name"].as_str().unwrap_or(id);
                let mut o = json!({ "id": id, "name": name });
                if let Some(f) = d["productFamily"].as_str() {
                    o["family"] = json!(f);
                }
                Some(o)
            })
            .collect()
    };
    let avds: Vec<Value> = avds
        .lines()
        .map(str::trim)
        .filter(|l| valid_tool_id(l))
        .map(|l| json!({ "id": l, "name": l.replace('_', " ") }))
        .collect();
    json!({
        "type": "device_catalog",
        "ios": { "deviceTypes": list(device_types, "devicetypes"), "runtimes": list(runtimes, "runtimes") },
        "android": { "avds": avds },
    })
}

/// The newest moment anything happened on a loan: its start or the latest input on its device.
pub fn idle_for(started: Instant, last_input: Option<Instant>, now: Instant) -> Duration {
    let last = last_input.map_or(started, |i| i.max(started));
    now.saturating_duration_since(last)
}

/// The tools a loan needs, found on `PATH` (the emulator also in the Android SDK).
#[derive(Debug, Clone, Default)]
pub struct Tools {
    pub xcrun: Option<PathBuf>,
    pub adb: Option<PathBuf>,
    pub emulator: Option<PathBuf>,
}

impl Tools {
    pub fn from_env() -> Tools {
        let path = std::env::var_os("PATH");
        let sdk = std::env::var_os("ANDROID_HOME").or_else(|| std::env::var_os("ANDROID_SDK_ROOT"));
        Tools {
            xcrun: find_in_path("xcrun", path.as_deref()).filter(|_| cfg!(target_os = "macos")),
            adb: find_in_path("adb", path.as_deref()),
            emulator: find_in_path("emulator", path.as_deref()).or_else(|| {
                sdk.map(PathBuf::from)
                    .map(|d| d.join("emulator/emulator"))
                    .filter(|p| p.is_file())
            }),
        }
    }
}

/// One loan this machine holds.
#[derive(Debug, Clone)]
pub struct Held {
    pub device: Device,
    pub started: Instant,
    /// Android: the emulator's console port.
    pub port: Option<u16>,
    /// The test device: lends this source and has nothing to start or stop.
    pub test: bool,
}

impl Held {
    pub fn source(&self) -> String {
        if self.test {
            TEST_SOURCE.to_string()
        } else {
            self.device.source_id()
        }
    }
}

/// The test-pattern source is on (`TMUXEDO_LIVE_TEST_SOURCE=1`).
fn test_device_on() -> bool {
    tmuxedo_holder::env_os("LIVE_TEST_SOURCE").is_some_and(|v| v == "1")
}

/// The loans, shared with the threads that boot and delete devices.
pub type Leases = Arc<Mutex<HashMap<String, Held>>>;

/// Run `bin args` to completion within `limit`: stdout on success, else stderr (or why it was killed).
fn run(bin: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run {}: {e}", bin.display()))?;
    let (mut out, mut err) = (child.stdout.take(), child.stderr.take());
    let reader = std::thread::spawn(move || {
        let mut o = String::new();
        let mut e = String::new();
        if let Some(s) = out.as_mut() {
            let _ = std::io::Read::read_to_string(s, &mut o);
        }
        if let Some(s) = err.as_mut() {
            let _ = std::io::Read::read_to_string(s, &mut e);
        }
        (o, e)
    });
    let until = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                let (o, e) = reader.join().unwrap_or_default();
                return if s.success() {
                    Ok(o)
                } else {
                    Err(first_line(&e).unwrap_or_else(|| "it failed".into()))
                };
            }
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("it did not finish within {} s", limit.as_secs()));
            }
        }
    }
}

fn first_line(s: &str) -> Option<String> {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(200).collect())
}

/// Delete loan simulators nobody holds (best effort).
pub fn sweep(tools: &Tools, held: &[String]) {
    let Some(xcrun) = &tools.xcrun else { return };
    let Ok(list) = run(xcrun, &["simctl", "list", "devices", "-j"], TOOL_TIMEOUT) else {
        return;
    };
    for udid in leftovers(&list, held) {
        let _ = run(xcrun, &["simctl", "shutdown", &udid], TOOL_TIMEOUT);
        let _ = run(xcrun, &["simctl", "delete", &udid], TOOL_TIMEOUT);
    }
}

/// Make and boot the device for `lease` (blocking; call off the daemon's loop).
pub fn start(tools: &Tools, lease: &str, want: &Want, ports_taken: &[u16]) -> Result<Held, String> {
    if matches!(want, Want::Android { avd } if avd == TEST_AVD) && test_device_on() {
        return Ok(Held {
            device: Device::Android {
                serial: TEST_AVD.into(),
                emulator: true,
            },
            started: Instant::now(),
            port: None,
            test: true,
        });
    }
    match want {
        Want::Ios { device_type, runtime } => {
            let xcrun = tools.xcrun.as_ref().ok_or("this machine has no Xcode simulators")?;
            let name = sim_name(lease);
            let udid = run(xcrun, &["simctl", "create", &name, device_type, runtime], TOOL_TIMEOUT)
                .map_err(|e| format!("simctl create: {e}"))
                .and_then(|o| parse_udid(&o).ok_or_else(|| "simctl create gave no device".to_string()))?;
            let boot = run(xcrun, &["simctl", "boot", &udid], TOOL_TIMEOUT)
                .and_then(|_| run(xcrun, &["simctl", "bootstatus", &udid, "-b"], BOOT_TIMEOUT));
            if let Err(e) = boot {
                let _ = run(xcrun, &["simctl", "delete", &udid], TOOL_TIMEOUT);
                return Err(format!("the simulator did not boot: {e}"));
            }
            Ok(Held {
                device: Device::Simulator { udid },
                started: Instant::now(),
                port: None,
                test: false,
            })
        }
        Want::Android { avd } => {
            let emulator = tools.emulator.as_ref().ok_or("this machine has no Android emulator")?;
            let adb = tools.adb.as_ref().ok_or("this machine has no adb")?;
            let port = PORTS
                .step_by(2)
                .find(|p| !ports_taken.contains(p) && std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok())
                .ok_or("every emulator port for loans is in use")?;
            let port_s = port.to_string();
            Command::new(emulator)
                .args([
                    "-avd",
                    avd,
                    "-read-only",
                    "-no-window",
                    "-no-snapshot-save",
                    "-no-audio",
                    "-port",
                    &port_s,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("could not start the emulator: {e}"))?;
            let serial = format!("emulator-{port}");
            let until = Instant::now() + BOOT_TIMEOUT;
            loop {
                let up = run(
                    adb,
                    &["-s", &serial, "shell", "getprop", "sys.boot_completed"],
                    Duration::from_secs(5),
                );
                if up.as_deref().map(str::trim) == Ok("1") {
                    break;
                }
                if Instant::now() >= until {
                    let _ = run(adb, &["-s", &serial, "emu", "kill"], TOOL_TIMEOUT);
                    return Err(format!("{avd} did not boot within {} s", BOOT_TIMEOUT.as_secs()));
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            Ok(Held {
                device: Device::Android { serial, emulator: true },
                started: Instant::now(),
                port: Some(port),
                test: false,
            })
        }
    }
}

/// Shut a loan's device down and delete it (blocking, best effort).
pub fn stop(tools: &Tools, held: &Held) {
    if held.test {
        return;
    }
    match &held.device {
        Device::Simulator { udid } => {
            if let Some(xcrun) = &tools.xcrun {
                let _ = run(xcrun, &["simctl", "shutdown", udid], TOOL_TIMEOUT);
                let _ = run(xcrun, &["simctl", "delete", udid], TOOL_TIMEOUT);
            }
        }
        Device::Android { serial, .. } => {
            if let Some(adb) = &tools.adb {
                let _ = run(adb, &["-s", serial, "emu", "kill"], TOOL_TIMEOUT);
            }
        }
    }
}

impl crate::daemon::Daemon {
    /// `devices.*` (gateway only): web decides who borrows; this machine makes and deletes the devices.
    pub(crate) fn devices_request(&mut self, method: &str, p: &Value, reply: crate::api::ReplyTo) {
        use crate::api::{err, respond, ReplyTo};
        if matches!(reply, ReplyTo::Local(_)) {
            let e = err("not_supported", "Device loans are run from the website.");
            return respond(reply, Err(e), self);
        }
        let tools = Tools::from_env();
        let leases = self.device_leases.clone();
        let tx = self.internal_tx.clone();
        let done = move |reply, result| {
            let _ = tx.send(crate::daemon::Internal::Fs {
                reply,
                result,
                frames: vec![],
            });
        };
        match method {
            "devices.lease" => {
                let (lease, want) = match parse_want(p) {
                    Ok(x) => x,
                    Err(m) => return respond(reply, Err(err("invalid_params", m)), self),
                };
                let held = leases.lock().map(|l| l.get(&lease).cloned()).unwrap_or(None);
                if let Some(h) = held {
                    // Asked again (web retried): the same device.
                    let v = json!({ "type": "device_lease", "lease": lease, "source": h.source() });
                    return respond(reply, Ok(v), self);
                }
                tokio::task::spawn_blocking(move || {
                    let (names, ports): (Vec<String>, Vec<u16>) = {
                        let l = leases.lock().unwrap_or_else(|e| e.into_inner());
                        (
                            l.keys().map(|k| sim_name(k)).collect(),
                            l.values().filter_map(|h| h.port).collect(),
                        )
                    };
                    sweep(&tools, &names);
                    let r = start(&tools, &lease, &want, &ports).map(|h| {
                        let source = h.source();
                        crate::log!("devices: lent {source} for loan {lease}");
                        leases
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(lease.clone(), h);
                        json!({ "type": "device_lease", "lease": lease, "source": source })
                    });
                    done(reply, r.map_err(|m| err("device_failed", m)));
                });
            }
            "devices.release" => {
                let Some(lease) = p["lease"].as_str().filter(|l| valid_lease(l)).map(str::to_string) else {
                    return respond(reply, Err(err("invalid_params", "lease must be a lease id")), self);
                };
                let held = leases.lock().map(|mut l| l.remove(&lease)).unwrap_or(None);
                tokio::task::spawn_blocking(move || {
                    if let Some(h) = &held {
                        stop(&tools, h);
                        crate::log!("devices: loan {lease} returned; {} deleted", h.source());
                    }
                    done(
                        reply,
                        Ok(json!({ "type": "device_released", "lease": lease, "held": held.is_some() })),
                    );
                });
            }
            "devices.leases" => {
                let now = Instant::now();
                let list: Vec<Value> = leases
                    .lock()
                    .map(|l| {
                        l.iter()
                            .map(|(id, h)| {
                                let idle = idle_for(h.started, self.live.last_input_for(&h.source()), now);
                                json!({ "lease": id, "source": h.source(), "idleSeconds": idle.as_secs() })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                respond(reply, Ok(json!({ "type": "device_leases", "leases": list })), self)
            }
            _ => {
                tokio::task::spawn_blocking(move || {
                    let out = |bin: &Option<PathBuf>, args: &[&str]| {
                        bin.as_ref()
                            .and_then(|b| run(b, args, TOOL_TIMEOUT).ok())
                            .unwrap_or_default()
                    };
                    let mut v = catalog(
                        &out(&tools.xcrun, &["simctl", "list", "devicetypes", "-j"]),
                        &out(&tools.xcrun, &["simctl", "list", "runtimes", "-j"]),
                        &out(&tools.emulator, &["-list-avds"]),
                    );
                    if test_device_on() {
                        if let Some(a) = v["android"]["avds"].as_array_mut() {
                            a.push(json!({ "id": TEST_AVD, "name": "Test device" }));
                        }
                    }
                    done(reply, Ok(v));
                });
            }
        }
    }

    /// Every few seconds: return loans nobody has used for [`IDLE`] and tell web.
    pub(crate) async fn devices_tick(&mut self) {
        let now = Instant::now();
        let idle: Vec<(String, Held)> = {
            let Ok(mut l) = self.device_leases.lock() else { return };
            let ids: Vec<String> = l
                .iter()
                .filter(|(_, h)| idle_for(h.started, self.live.last_input_for(&h.source()), now) >= IDLE)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| l.remove(&id).map(|h| (id, h)))
                .collect()
        };
        for (lease, h) in idle {
            crate::log!(
                "devices: loan {lease} idle for {} min; returning {}",
                IDLE.as_secs() / 60,
                h.source()
            );
            let tools = Tools::from_env();
            tokio::task::spawn_blocking(move || stop(&tools, &h));
            self.send_event("", "device_lease_ended", json!({ "lease": lease, "reason": "idle" }))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_asks_for_exactly_what_the_tool_needs() {
        let p = json!({ "lease": "cm1abc", "platform": "ios", "deviceType": "com.apple.CoreSimulator.SimDeviceType.iPhone-16", "runtime": "com.apple.CoreSimulator.SimRuntime.iOS-18-4" });
        let (lease, want) = parse_want(&p).unwrap();
        assert_eq!(lease, "cm1abc");
        assert_eq!(
            want,
            Want::Ios {
                device_type: "com.apple.CoreSimulator.SimDeviceType.iPhone-16".into(),
                runtime: "com.apple.CoreSimulator.SimRuntime.iOS-18-4".into()
            }
        );
        let a = parse_want(&json!({ "lease": "x", "platform": "android", "avd": "Pixel_8_API_35" })).unwrap();
        assert_eq!(
            a.1,
            Want::Android {
                avd: "Pixel_8_API_35".into()
            }
        );
    }

    #[test]
    fn nothing_a_shell_or_flag_parser_would_read_gets_through() {
        for bad in [
            json!({ "lease": "x", "platform": "ios", "deviceType": "iPhone 16", "runtime": "r" }),
            json!({ "lease": "x", "platform": "ios", "deviceType": "-help", "runtime": "r" }),
            json!({ "lease": "x", "platform": "android", "avd": "a;rm" }),
            json!({ "lease": "../x", "platform": "android", "avd": "a" }),
            json!({ "lease": "x", "platform": "windows" }),
            json!({ "platform": "android", "avd": "a" }),
        ] {
            assert!(parse_want(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn simctl_create_output_is_a_udid_or_nothing() {
        assert_eq!(
            parse_udid("4F1D7C3A-0B2E-4C5D-9E8F-112233445566\n").as_deref(),
            Some("4F1D7C3A-0B2E-4C5D-9E8F-112233445566")
        );
        assert_eq!(parse_udid("An error was encountered"), None);
    }

    #[test]
    fn leftovers_are_loan_simulators_no_loan_holds() {
        let list = json!({ "devices": {
            "com.apple.CoreSimulator.SimRuntime.iOS-18-4": [
                { "name": "tmuxedo-lease-a", "udid": "U-A" },
                { "name": "tmuxedo-lease-b", "udid": "U-B" },
                { "name": "iPhone 16", "udid": "U-OWN" },
            ]
        }})
        .to_string();
        assert_eq!(leftovers(&list, &[sim_name("a")]), vec!["U-B".to_string()]);
        assert_eq!(leftovers("not json", &[]), Vec::<String>::new());
    }

    #[test]
    fn the_catalog_lists_available_types_runtimes_and_avds() {
        let types = json!({ "devicetypes": [
            { "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-16", "name": "iPhone 16", "productFamily": "iPhone" },
        ]})
        .to_string();
        let runtimes = json!({ "runtimes": [
            { "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-18-4", "name": "iOS 18.4", "isAvailable": true },
            { "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-17-0", "name": "iOS 17.0", "isAvailable": false },
        ]})
        .to_string();
        let c = catalog(&types, &runtimes, "Pixel_8_API_35\nINFO    | something\n");
        assert_eq!(c["ios"]["deviceTypes"][0]["family"], "iPhone");
        assert_eq!(c["ios"]["runtimes"].as_array().unwrap().len(), 1);
        assert_eq!(
            c["android"]["avds"],
            json!([{ "id": "Pixel_8_API_35", "name": "Pixel 8 API 35" }])
        );
    }

    #[test]
    fn a_loan_is_idle_from_its_start_or_its_last_input() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(600);
        assert_eq!(idle_for(t0, None, later), Duration::from_secs(600));
        assert_eq!(
            idle_for(t0, Some(t0 + Duration::from_secs(500)), later),
            Duration::from_secs(100)
        );
        // Input on the device before this loan began (another stream earlier) does not count.
        assert_eq!(
            idle_for(t0 + Duration::from_secs(100), Some(t0), later),
            Duration::from_secs(500)
        );
    }
}
