//! Wake-on-LAN (docs/protocol.md "Keep-awake and Wake-on-LAN"): this
//! machine's network interfaces for `hello.runner.network`, and `wol.send`,
//! which wakes another machine on the same network.

use std::net::{Ipv4Addr, UdpSocket};
use tmuxedo_protocol::wake::{
    broadcast_of, format_mac, magic_packet, parse_mac, Interface, Network, MAX_INTERFACES, WOL_PORT,
};

/// Interface name prefixes of virtual, tunnel and container links: never a
/// network another machine sleeps on.
const VIRTUAL: &[&str] = &[
    "docker",
    "veth",
    "br-",
    "virbr",
    "tun",
    "tap",
    "utun",
    "tailscale",
    "wg",
    "zt",
    "cni",
    "flannel",
    "cali",
    "vmnet",
    "vboxnet",
    "lxc",
    "lxd",
    "podman",
    "awdl",
    "llw",
    "bridge",
    "gif",
    "stf",
    "anpi",
    "ap",
];

/// One interface as the OS lists it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawIf {
    pub name: String,
    pub up: bool,
    pub loopback: bool,
    pub mac: Option<[u8; 6]>,
    pub ipv4: Option<(Ipv4Addr, u8)>,
}

/// The interfaces worth reporting: up, physical-looking, with a MAC and an IPv4.
pub fn pick(raw: Vec<RawIf>) -> Network {
    let mut interfaces = vec![];
    for r in raw {
        if !r.up || r.loopback || VIRTUAL.iter().any(|v| r.name.starts_with(v)) {
            continue;
        }
        let (Some(mac), Some((ip, prefix))) = (r.mac, r.ipv4) else {
            continue;
        };
        if mac == [0; 6] || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
            continue;
        }
        interfaces.push(Interface {
            mac: format_mac(&mac),
            ipv4: ip.to_string(),
            prefix,
        });
        if interfaces.len() == MAX_INTERFACES {
            break;
        }
    }
    Network { interfaces }
}

/// This machine's interfaces now.
pub fn discover() -> Network {
    pick(list())
}

/// Whether a Windows adapter can be a network another machine sleeps on:
/// Ethernet or Wi-Fi by type, and not a virtual switch, VPN or tunnel
/// adapter by its description (Hyper-V's and WSL's `vEthernet`, VPN TAP
/// drivers, virtual machine host adapters).
pub fn windows_adapter_ok(if_type: u32, description: &str, name: &str) -> bool {
    const ETHERNET: u32 = 6;
    const WIFI: u32 = 71;
    if if_type != ETHERNET && if_type != WIFI {
        return false;
    }
    let d = format!("{} {}", description.to_lowercase(), name.to_lowercase());
    ![
        "virtual",
        "hyper-v",
        "vethernet",
        "vpn",
        "tap-",
        "tap adapter",
        "wintun",
        "wireguard",
        "tailscale",
        "zerotier",
        "loopback",
        "vmware",
        "virtualbox",
        "npcap",
        "bluetooth",
    ]
    .iter()
    .any(|w| d.contains(w))
}

/// `GetAdaptersAddresses` (IPv4): each adapter's friendly name, state, MAC
/// and first IPv4 with its on-link prefix.
#[cfg(windows)]
fn list() -> Vec<RawIf> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    let wide = |p: *const u16| -> String {
        if p.is_null() {
            return String::new();
        }
        // SAFETY: a NUL-terminated string the call returned, inside `buf`.
        let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
        // SAFETY: as above, `len` units.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    };
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut buf: Vec<u64> = vec![0; 16 * 1024 / 8];
    let mut ok = false;
    for _ in 0..3 {
        let mut size = (buf.len() * 8) as u32;
        // SAFETY: an 8-aligned buffer of `size` bytes.
        let r = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_INET),
                flags,
                std::ptr::null(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        const ERROR_BUFFER_OVERFLOW: u32 = 111;
        if r == 0 {
            ok = true;
            break;
        }
        if r != ERROR_BUFFER_OVERFLOW {
            return Vec::new();
        }
        buf = vec![0; (size as usize).div_ceil(8)];
    }
    if !ok {
        return Vec::new();
    }
    let mut out = vec![];
    let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !cur.is_null() {
        // SAFETY: a list the call wrote into `buf`.
        let a = unsafe { &*cur };
        cur = a.Next;
        let name = wide(a.FriendlyName);
        if !windows_adapter_ok(a.IfType, &wide(a.Description), &name) {
            continue;
        }
        let mac = (a.PhysicalAddressLength == 6).then(|| {
            let mut m = [0u8; 6];
            m.copy_from_slice(&a.PhysicalAddress[..6]);
            m
        });
        let mut ipv4 = None;
        let mut u = a.FirstUnicastAddress;
        while !u.is_null() && ipv4.is_none() {
            // SAFETY: as above.
            let ua = unsafe { &*u };
            u = ua.Next;
            let sa = ua.Address.lpSockaddr;
            // SAFETY: a socket address of the length given.
            if !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET {
                let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
                // SAFETY: a union of the same four bytes.
                let raw = unsafe { sin.sin_addr.S_un.S_addr };
                ipv4 = Some((Ipv4Addr::from(u32::from_be(raw)), ua.OnLinkPrefixLength));
            }
        }
        out.push(RawIf {
            name,
            up: a.OperStatus == 1,
            loopback: a.IfType == 24,
            mac,
            ipv4,
        });
    }
    out
}

/// getifaddrs, merged by interface name (first IPv4 per interface).
#[cfg(unix)]
fn list() -> Vec<RawIf> {
    let mut by: std::collections::BTreeMap<String, RawIf> = std::collections::BTreeMap::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return vec![];
    }
    let mut cur = head;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
            continue;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let flags = ifa.ifa_flags as libc::c_int;
        let e = by.entry(name.clone()).or_insert_with(|| RawIf {
            name,
            ..Default::default()
        });
        e.up = flags & libc::IFF_UP != 0;
        e.loopback = flags & libc::IFF_LOOPBACK != 0;
        let family = libc::c_int::from(unsafe { (*ifa.ifa_addr).sa_family });
        if family == libc::AF_INET {
            if e.ipv4.is_some() || ifa.ifa_netmask.is_null() {
                continue;
            }
            let a = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let m = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr));
            let prefix = u32::from_be(m.sin_addr.s_addr).count_ones() as u8;
            e.ipv4 = Some((ip, prefix));
        } else if let Some(mac) = unsafe { link_mac(ifa.ifa_addr) } {
            e.mac = Some(mac);
        }
    }
    unsafe { libc::freeifaddrs(head) };
    by.into_values().collect()
}

#[cfg(target_os = "linux")]
unsafe fn link_mac(sa: *const libc::sockaddr) -> Option<[u8; 6]> {
    if libc::c_int::from((*sa).sa_family) != libc::AF_PACKET {
        return None;
    }
    let ll = &*(sa as *const libc::sockaddr_ll);
    if ll.sll_halen != 6 {
        return None;
    }
    let mut mac = [0u8; 6];
    mac.copy_from_slice(&ll.sll_addr[..6]);
    Some(mac)
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
unsafe fn link_mac(sa: *const libc::sockaddr) -> Option<[u8; 6]> {
    if libc::c_int::from((*sa).sa_family) != libc::AF_LINK {
        return None;
    }
    let dl = sa as *const libc::sockaddr_dl;
    if (*dl).sdl_alen != 6 {
        return None;
    }
    // The address follows the name inside sdl_data (which can be longer
    // than the struct declares).
    let base = std::ptr::addr_of!((*dl).sdl_data) as *const u8;
    let p = base.add(usize::from((*dl).sdl_nlen));
    let mut mac = [0u8; 6];
    mac.copy_from_slice(std::slice::from_raw_parts(p, 6));
    Some(mac)
}

#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "macos", target_os = "ios", target_os = "freebsd"))
))]
unsafe fn link_mac(_sa: *const libc::sockaddr) -> Option<[u8; 6]> {
    None
}

/// A checked `wol.send`: the MAC to wake and the broadcast address to send to.
#[derive(Debug, PartialEq)]
pub struct Send {
    pub mac: [u8; 6],
    pub broadcast: Ipv4Addr,
}

/// Validate `wol.send` params against this machine's own interfaces: the
/// broadcast must be one of theirs (or the limited broadcast), so the method
/// only ever reaches the network this machine is on.
pub fn check(params: &serde_json::Value, own: &Network) -> Result<Send, String> {
    let mac = params["mac"]
        .as_str()
        .and_then(parse_mac)
        .ok_or("mac must be a unicast hardware address like 02:00:00:00:00:01")?;
    let broadcast: Ipv4Addr = params["broadcast"]
        .as_str()
        .ok_or("broadcast must be an IPv4 address")?
        .parse()
        .map_err(|_| "broadcast must be an IPv4 address")?;
    let ours = broadcast == Ipv4Addr::BROADCAST
        || own
            .interfaces
            .iter()
            .any(|i| i.ipv4.parse().ok().and_then(|ip| broadcast_of(ip, i.prefix)) == Some(broadcast));
    if !ours {
        return Err("broadcast is not on a network this machine is on".into());
    }
    if own.interfaces.iter().any(|i| parse_mac(&i.mac) == Some(mac)) {
        return Err("that is this machine, which is awake".into());
    }
    Ok(Send { mac, broadcast })
}

/// Send the wake packet (three times: UDP is lossy) to `broadcast`:9.
pub fn send(s: &Send) -> Result<(), String> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
    sock.set_broadcast(true).map_err(|e| e.to_string())?;
    let p = magic_packet(&s.mac);
    for _ in 0..3 {
        sock.send_to(&p, (s.broadcast, WOL_PORT)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

impl crate::daemon::Daemon {
    /// `wol.send {mac, broadcast}` (gateway only): wake another machine on
    /// this machine's network.
    pub(crate) fn wol_send(&mut self, params: &serde_json::Value, reply: crate::api::ReplyTo) {
        use crate::api::{err, respond, ReplyTo};
        if matches!(reply, ReplyTo::Local(_)) {
            let e = err(
                "not_supported",
                "Waking machines is not available on the machine's local socket.",
            );
            return respond(reply, Err(e), self);
        }
        let r = match check(params, &discover()) {
            Err(m) => Err(err("invalid_params", m)),
            Ok(s) => match send(&s) {
                Ok(()) => {
                    crate::log!("wake: sent a wake packet to {}:{WOL_PORT}", s.broadcast);
                    Ok(serde_json::json!({
                        "type": "wol_sent",
                        "broadcast": s.broadcast.to_string(),
                        "port": WOL_PORT,
                    }))
                }
                Err(m) => Err(err("send_failed", format!("could not send the wake packet: {m}"))),
            },
        };
        respond(reply, r, self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_adapters_are_ethernet_or_wifi_and_not_virtual() {
        assert!(windows_adapter_ok(6, "Intel(R) Ethernet Connection I219-V", "Ethernet"));
        assert!(windows_adapter_ok(71, "Intel(R) Wi-Fi 6 AX201 160MHz", "Wi-Fi"));
        assert!(!windows_adapter_ok(
            6,
            "Hyper-V Virtual Ethernet Adapter",
            "vEthernet (WSL)"
        ));
        assert!(!windows_adapter_ok(6, "TAP-Windows Adapter V9", "Ethernet 2"));
        assert!(!windows_adapter_ok(
            6,
            "VirtualBox Host-Only Ethernet Adapter",
            "Ethernet 3"
        ));
        assert!(
            !windows_adapter_ok(53, "Some tunnel", "Ethernet 4"),
            "not Ethernet or Wi-Fi"
        );
        assert!(!windows_adapter_ok(24, "Software Loopback Interface 1", "Loopback"));
        assert!(!windows_adapter_ok(
            6,
            "Bluetooth Device (Personal Area Network)",
            "Bluetooth Network Connection"
        ));
    }
    use serde_json::json;

    fn raw(name: &str, mac: [u8; 6], ip: [u8; 4], prefix: u8) -> RawIf {
        RawIf {
            name: name.into(),
            up: true,
            loopback: false,
            mac: Some(mac),
            ipv4: Some((Ipv4Addr::from(ip), prefix)),
        }
    }

    #[test]
    fn picks_physical_interfaces() {
        let mac = [2, 0, 0, 0, 0, 1];
        let mut down = raw("eth1", mac, [198, 51, 100, 2], 24);
        down.up = false;
        let mut lo = raw("lo", [0; 6], [127, 0, 0, 1], 8);
        lo.loopback = true;
        let n = pick(vec![
            raw("eth0", mac, [192, 0, 2, 20], 24),
            down,
            lo,
            raw("docker0", [2, 0, 0, 0, 0, 2], [172, 17, 0, 1], 16),
            raw("tailscale0", [2, 0, 0, 0, 0, 3], [100, 64, 0, 1], 32),
            raw("en0", [2, 0, 0, 0, 0, 4], [169, 254, 1, 1], 16),
            RawIf {
                name: "wlan0".into(),
                up: true,
                mac: Some(mac),
                ..Default::default()
            },
        ]);
        assert_eq!(
            n.interfaces,
            vec![Interface {
                mac: "02:00:00:00:00:01".into(),
                ipv4: "192.0.2.20".into(),
                prefix: 24
            }]
        );
        let many = (0..20)
            .map(|i| raw(&format!("eth{i}"), mac, [10, 0, i, 1], 24))
            .collect();
        assert_eq!(pick(many).interfaces.len(), MAX_INTERFACES);
    }

    #[test]
    fn checks_params_against_own_networks() {
        let own = pick(vec![raw("eth0", [2, 0, 0, 0, 0, 1], [192, 0, 2, 20], 24)]);
        let ok = check(&json!({"mac": "02:00:00:00:00:09", "broadcast": "192.0.2.255"}), &own).unwrap();
        assert_eq!(ok.broadcast, Ipv4Addr::new(192, 0, 2, 255));
        assert!(check(
            &json!({"mac": "02:00:00:00:00:09", "broadcast": "255.255.255.255"}),
            &own
        )
        .is_ok());
        for bad in [
            json!({"mac": "02:00:00:00:00:09", "broadcast": "198.51.100.255"}),
            json!({"mac": "02:00:00:00:00:09", "broadcast": "192.0.2.20"}),
            json!({"mac": "02:00:00:00:00:09"}),
            json!({"mac": "nope", "broadcast": "192.0.2.255"}),
            json!({"mac": "02:00:00:00:00:01", "broadcast": "192.0.2.255"}),
        ] {
            assert!(check(&bad, &own).is_err(), "{bad}");
        }
    }

    #[test]
    fn discover_does_not_panic() {
        let n = discover();
        assert!(n.interfaces.len() <= MAX_INTERFACES);
    }
}
