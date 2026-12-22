//! Network discovery, access modes and the incoming-peer allowlist.
//!
//! HomeTunes listens only on the laptop's private LAN address and (when
//! available) its Tailscale address. It never binds to a public interface.
//! Incoming requests are additionally checked so that only loopback, RFC 1918
//! private LAN, IPv6 private/link-local and Tailscale CGNAT (100.64.0.0/10)
//! peers are served.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Which address the window advertises (and puts in the pairing QR code).
/// The server itself listens on both addresses whenever both exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessMode {
    HomeWifi,
    Anywhere,
}

impl AccessMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::HomeWifi => "Home Wi-Fi",
            Self::Anywhere => "Anywhere (Tailscale)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::HomeWifi => "Home Wi-Fi",
            Self::Anywhere => "Tailscale",
        }
    }
}

impl fmt::Display for AccessMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Addresses discovered on this laptop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkInfo {
    /// RFC 1918 Wi-Fi / Ethernet address.
    pub lan_ip: Option<Ipv4Addr>,
    /// Tailscale address in 100.64.0.0/10.
    pub tailscale_ip: Option<Ipv4Addr>,
}

impl NetworkInfo {
    pub fn ip_for(&self, mode: AccessMode) -> Option<Ipv4Addr> {
        match mode {
            AccessMode::HomeWifi => self.lan_ip,
            AccessMode::Anywhere => self.tailscale_ip,
        }
    }

    /// Every address the server should bind. Both interfaces are always bound
    /// so switching the advertised mode in the window works without a restart.
    pub fn listen_addrs(&self) -> Vec<Ipv4Addr> {
        let mut out = Vec::new();
        if let Some(ip) = self.lan_ip {
            out.push(ip);
        }
        if let Some(ip) = self.tailscale_ip {
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
        out
    }

    /// Default to Anywhere (Tailscale) whenever Tailscale is available.
    pub fn default_mode(&self) -> AccessMode {
        if self.tailscale_ip.is_some() {
            AccessMode::Anywhere
        } else {
            AccessMode::HomeWifi
        }
    }

    pub fn has_any(&self) -> bool {
        self.lan_ip.is_some() || self.tailscale_ip.is_some()
    }
}

/// Tailscale uses addresses from the carrier-grade NAT range 100.64.0.0/10.
pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (64..=127).contains(&octets[1])
}

/// Overlay the built-in (userspace) Tailscale node's address on top of the
/// addresses discovered on the operating system. The built-in address wins
/// for advertising when it is connected; otherwise the system Tailscale
/// adapter (if any) is used, so both modes work side by side.
pub fn with_builtin_tailscale(system: &NetworkInfo, builtin_ip: Option<Ipv4Addr>) -> NetworkInfo {
    NetworkInfo {
        lan_ip: system.lan_ip,
        tailscale_ip: builtin_ip.filter(|ip| is_tailscale_ipv4(*ip)).or(system.tailscale_ip),
    }
}

/// RFC 1918 private LAN ranges: 10/8, 172.16/12 and 192.168/16.
pub fn is_private_lan_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 10
        || (octets[0] == 172 && (16..=31).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 168)
}

fn is_ipv6_private_or_link_local(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    // Unique local addresses fc00::/7 and link-local fe80::/10.
    (segments[0] & 0xfe00) == 0xfc00 || (segments[0] & 0xffc0) == 0xfe80
}

/// The server-side peer allowlist: loopback, private LAN, Tailscale and IPv6
/// private/link-local addresses are accepted; everything else is refused.
pub fn is_allowed_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || is_private_lan_ipv4(v4) || is_tailscale_ipv4(v4)
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_loopback() || is_private_lan_ipv4(v4) || is_tailscale_ipv4(v4);
            }
            is_ipv6_private_or_link_local(v6)
        }
    }
}

fn looks_virtual(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const VIRTUAL_MARKERS: &[&str] = &[
        "vethernet",
        "hyper-v",
        "wsl",
        "docker",
        "vmware",
        "virtualbox",
        "vbox",
        "loopback",
        "tailscale",
        "zerotier",
        "hamachi",
        "radmin",
        "wintun",
        "wireguard",
        "openvpn",
        "tap-windows",
        "cloudflare",
        "warp",
        "anyconnect",
        "globalprotect",
        "mullvad",
        "nordlynx",
        "proton",
        "fortinet",
        "juniper",
        "pulse secure",
        "bluetooth",
        "npcap",
        "isatap",
        "teredo",
    ];
    VIRTUAL_MARKERS.iter().any(|marker| lower.contains(marker))
}

fn lan_name_score(name: &str) -> i32 {
    let lower = name.to_ascii_lowercase();
    if looks_virtual(name) {
        return -10;
    }
    if lower.contains("wi-fi") || lower.contains("wifi") || lower.contains("wlan") || lower.contains("wireless") {
        3
    } else if lower.contains("ethernet") || lower.contains("eth") || lower == "en0" {
        2
    } else {
        1
    }
}

/// Pure address-selection helper, separated from the OS calls so it can be
/// unit tested with synthetic interface lists.
pub fn select_addresses(interfaces: &[(String, IpAddr)], hint: Option<Ipv4Addr>) -> NetworkInfo {
    let mut tailscale_candidates: Vec<(String, Ipv4Addr)> = Vec::new();
    let mut lan_candidates: Vec<(String, Ipv4Addr)> = Vec::new();

    for (name, address) in interfaces {
        let IpAddr::V4(v4) = address else {
            continue;
        };
        if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() {
            continue;
        }
        if is_tailscale_ipv4(*v4) {
            tailscale_candidates.push((name.clone(), *v4));
        } else if is_private_lan_ipv4(*v4) {
            lan_candidates.push((name.clone(), *v4));
        }
    }

    // Prefer the adapter explicitly named Tailscale, then the routing hint.
    let tailscale_ip = tailscale_candidates
        .iter()
        .max_by_key(|(name, ip)| {
            let named = name.to_ascii_lowercase().contains("tailscale");
            let hint_match = hint == Some(*ip);
            (named as u8) * 2 + hint_match as u8
        })
        .map(|(_, ip)| *ip);

    // The routing-table hint (local_ip) is the best LAN candidate when it is a
    // private address. Otherwise prefer real Wi-Fi/Ethernet adapters over
    // virtual switches.
    let real_lan: Vec<&(String, Ipv4Addr)> = lan_candidates
        .iter()
        .filter(|(name, _)| !looks_virtual(name))
        .collect();
    let lan_pool: Vec<&(String, Ipv4Addr)> = if real_lan.is_empty() {
        lan_candidates.iter().collect()
    } else {
        real_lan
    };
    let lan_ip = lan_pool
        .into_iter()
        .max_by_key(|(name, ip)| {
            let hint_match = hint == Some(*ip);
            lan_name_score(name) + if hint_match { 20 } else { 0 }
        })
        .map(|(_, ip)| *ip);

    // Fallback for systems where the interface list is unavailable: classify
    // the routing hint by itself.
    if tailscale_ip.is_none() && lan_ip.is_none() {
        if let Some(ip) = hint {
            return NetworkInfo {
                lan_ip: is_private_lan_ipv4(ip).then_some(ip),
                tailscale_ip: is_tailscale_ipv4(ip).then_some(ip),
            };
        }
    }

    NetworkInfo {
        lan_ip,
        tailscale_ip,
    }
}

/// Discover the laptop's current LAN and Tailscale IPv4 addresses.
pub fn detect_network() -> NetworkInfo {
    let hint = local_ip_address::local_ip().ok().and_then(|ip| match ip {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    });
    let interfaces = local_ip_address::list_afinet_netifas().unwrap_or_default();
    select_addresses(&interfaces, hint)
}

/// Handle accepted by both server listeners and tests.
pub fn socket_addr(ip: Ipv4Addr, port: u16) -> SocketAddr {
    SocketAddr::from((ip, port))
}

/// Human-readable bind failure, with explicit wording for the common cases.
pub fn bind_error_message(addr: Ipv4Addr, port: u16, error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::AddrInUse => format!(
            "Port {port} is already in use on {addr}. Close the other app using it or choose a different port."
        ),
        io::ErrorKind::PermissionDenied => format!(
            "Windows denied access to {addr}:{port}. Choose a port above 1024 or check your firewall settings."
        ),
        io::ErrorKind::AddrNotAvailable => format!(
            "The address {addr} is not available right now. Check that Wi-Fi and Tailscale are still connected, then press Start again."
        ),
        _ => format!("Could not listen on {addr}:{port}: {error}"),
    }
}

/// Server URL shown in the window.
pub fn server_url(host: Ipv4Addr, port: u16) -> String {
    format!("http://{host}:{port}")
}

/// Pairing URI encoded in the QR code.
pub fn pairing_uri(host: Ipv4Addr, port: u16, code: &str) -> String {
    format!("hometunes://pair?host={host}&port={port}&code={code}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ip: &str) -> (String, IpAddr) {
        (name.to_string(), ip.parse().unwrap())
    }

    #[test]
    fn peer_allowlist_accepts_only_private_tailscale_and_loopback() {
        for allowed in [
            "127.0.0.1",
            "127.10.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.50",
            "100.64.0.1",
            "100.100.100.100",
            "100.127.255.254",
            "::1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "::ffff:192.168.1.20",
            "::ffff:100.101.102.103",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(is_allowed_peer(ip), "expected {allowed} to be allowed");
        }

        for denied in [
            "8.8.8.8",
            "1.1.1.1",
            "172.15.0.1",
            "172.32.0.1",
            "192.169.1.1",
            "11.0.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "169.254.1.1",
            "203.0.113.10",
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            let ip: IpAddr = denied.parse().unwrap();
            assert!(!is_allowed_peer(ip), "expected {denied} to be denied");
        }
    }

    #[test]
    fn selects_lan_and_tailscale_adapters() {
        let interfaces = vec![
            iface("Loopback Pseudo-Interface 1", "127.0.0.1"),
            iface("vEthernet (WSL)", "172.24.16.1"),
            iface("Tailscale", "100.101.102.103"),
            iface("Wi-Fi", "192.168.1.42"),
        ];
        let info = select_addresses(&interfaces, Some(Ipv4Addr::new(192, 168, 1, 42)));
        assert_eq!(info.lan_ip, Some(Ipv4Addr::new(192, 168, 1, 42)));
        assert_eq!(info.tailscale_ip, Some(Ipv4Addr::new(100, 101, 102, 103)));
        assert_eq!(info.default_mode(), AccessMode::Anywhere);
        assert_eq!(info.listen_addrs().len(), 2);
    }

    #[test]
    fn prefers_real_adapter_over_virtual_switch_without_hint() {
        let interfaces = vec![
            iface("vEthernet (Default Switch)", "172.20.0.1"),
            iface("Ethernet", "10.0.0.8"),
            iface("Tailscale", "100.80.1.2"),
        ];
        let info = select_addresses(&interfaces, None);
        assert_eq!(info.lan_ip, Some(Ipv4Addr::new(10, 0, 0, 8)));
        assert_eq!(info.tailscale_ip, Some(Ipv4Addr::new(100, 80, 1, 2)));
    }

    #[test]
    fn no_tailscale_falls_back_to_home_wifi() {
        let interfaces = vec![iface("Wi-Fi", "192.168.0.10")];
        let info = select_addresses(&interfaces, Some(Ipv4Addr::new(192, 168, 0, 10)));
        assert_eq!(info.tailscale_ip, None);
        assert_eq!(info.default_mode(), AccessMode::HomeWifi);
        assert_eq!(info.listen_addrs(), vec![Ipv4Addr::new(192, 168, 0, 10)]);
    }

    #[test]
    fn skips_vpn_adapters_when_a_real_lan_adapter_exists() {
        let interfaces = vec![
            iface("Wi-Fi", "10.82.3.21"),
            iface("CloudflareWARP", "172.16.0.2"),
            iface("Local Area Connection* 2", "169.254.125.62"),
        ];
        // Even if the routing hint points at the VPN adapter, the real Wi-Fi
        // adapter wins because the VPN adapter is recognised as virtual.
        let info = select_addresses(&interfaces, Some(Ipv4Addr::new(172, 16, 0, 2)));
        assert_eq!(info.lan_ip, Some(Ipv4Addr::new(10, 82, 3, 21)));
        assert_eq!(info.tailscale_ip, None);
        assert_eq!(info.default_mode(), AccessMode::HomeWifi);
    }

    #[test]
    fn ignores_public_addresses() {
        let interfaces = vec![
            iface("Ethernet", "203.0.113.20"),
            iface("Wi-Fi", "192.168.1.5"),
        ];
        let info = select_addresses(&interfaces, Some(Ipv4Addr::new(203, 0, 113, 20)));
        assert_eq!(info.lan_ip, Some(Ipv4Addr::new(192, 168, 1, 5)));
        assert_eq!(info.tailscale_ip, None);
    }

    #[test]
    fn pairing_uri_matches_contract() {
        assert_eq!(
            pairing_uri(Ipv4Addr::new(100, 64, 1, 2), 8080, "012345"),
            "hometunes://pair?host=100.64.1.2&port=8080&code=012345"
        );
    }

    #[test]
    fn builtin_tailscale_address_overrides_and_falls_back_to_system_adapter() {
        let system = NetworkInfo {
            lan_ip: Some(Ipv4Addr::new(192, 168, 1, 42)),
            tailscale_ip: Some(Ipv4Addr::new(100, 80, 1, 2)),
        };
        let builtin = Ipv4Addr::new(100, 101, 102, 103);

        let with_builtin = with_builtin_tailscale(&system, Some(builtin));
        assert_eq!(with_builtin.lan_ip, system.lan_ip);
        assert_eq!(with_builtin.tailscale_ip, Some(builtin));
        assert_eq!(with_builtin.default_mode(), AccessMode::Anywhere);

        let without_builtin = with_builtin_tailscale(&system, None);
        assert_eq!(without_builtin, system);

        // A bogus address from outside 100.64.0.0/10 is never advertised.
        let bogus = with_builtin_tailscale(&system, Some(Ipv4Addr::new(192, 168, 1, 99)));
        assert_eq!(bogus.tailscale_ip, system.tailscale_ip);

        // Built-in Tailscale alone still makes Anywhere available (no LAN needed).
        let no_system = NetworkInfo::default();
        let only_builtin = with_builtin_tailscale(&no_system, Some(builtin));
        assert_eq!(only_builtin.tailscale_ip, Some(builtin));
        assert_eq!(only_builtin.default_mode(), AccessMode::Anywhere);
        assert!(only_builtin.has_any());
    }
}
