use std::net::{IpAddr, Ipv4Addr};

use local_ip_address::list_afinet_netifas;
use qrcode::QrCode;
use qrcode::render::unicode;

#[derive(Debug, Clone)]
pub struct InterfaceCandidate {
    pub name: String,
    pub ip: Ipv4Addr,
    pub score: i32,
}

#[derive(Debug, Clone)]
pub struct LanDiscovery {
    pub primary: Ipv4Addr,
    pub candidates: Vec<InterfaceCandidate>,
}

const VIRTUAL_KEYWORDS: &[&str] = &[
    "wsl",
    "vethernet",
    "docker",
    "hyper-v",
    "virtualbox",
    "vbox",
    "vmware",
    "tailscale",
    "zerotier",
    "wireguard",
    "nordlynx",
    "hamachi",
    "radmin",
    "openvpn",
    "tap-",
    "tun",
    "utun",
    "npcap",
    "loopback",
    "default switch",
    "bridge",
];

const PHYSICAL_KEYWORDS: &[&str] = &["wi-fi", "wifi", "wlan", "wireless", "ethernet", "eth", "en0"];

pub fn score_interface(name: &str, ip: Ipv4Addr) -> i32 {
    let lower = name.to_lowercase();
    let mut score = 0i32;

    if VIRTUAL_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
        score -= 100;
    }
    if PHYSICAL_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
        score += 40;
    }

    let octets = ip.octets();
    if octets[0] == 192 && octets[1] == 168 {
        score += 35;
    } else if octets[0] == 10 {
        score += 25;
    } else if octets[0] == 172 && (16..=31).contains(&octets[1]) {
        // Docker/WSL often allocate 172.17-31.x.x, so rank slightly below 192.168/10.
        score += 10;
    }

    score
}

pub fn discover_lan_ip(override_ip: Option<Ipv4Addr>) -> LanDiscovery {
    let mut candidates: Vec<InterfaceCandidate> = list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, ip)| match ip {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified() => {
                let score = score_interface(&name, v4);
                Some(InterfaceCandidate {
                    name,
                    ip: v4,
                    score,
                })
            }
            _ => None,
        })
        .collect();

    // Sort highest score first; tie-break by IP bytes for determinism.
    candidates.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.ip.cmp(&b.ip)));

    // Deduplicate identical IPs while keeping highest-scored entry.
    let mut seen = Vec::new();
    candidates.retain(|c| {
        if seen.contains(&c.ip) {
            false
        } else {
            seen.push(c.ip);
            true
        }
    });

    let primary = override_ip
        .or_else(|| candidates.first().map(|c| c.ip))
        .unwrap_or(Ipv4Addr::LOCALHOST);

    LanDiscovery {
        primary,
        candidates,
    }
}

pub fn render_terminal_qr(url: &str) -> String {
    match QrCode::new(url.as_bytes()) {
        Ok(code) => code
            .render::<unicode::Dense1x2>()
            .dark_color(unicode::Dense1x2::Light)
            .light_color(unicode::Dense1x2::Dark)
            .quiet_zone(true)
            .build(),
        Err(_) => format!("(QR render failed; open manually: {url})"),
    }
}

#[derive(Debug, Clone)]
pub struct BannerConfig {
    pub discovery: LanDiscovery,
    pub port: u16,
    pub max_clients: u16,
    pub target_desc: String,
    pub transport_desc: String,
    pub audio_base_desc: String,
    pub audio_enabled: bool,
    pub control_available: bool,
    pub window_mode: bool,
}

pub fn print_startup_banner(
    cfg: &BannerConfig,
    pin: &str,
    qr_token: &str,
    audio_muted: bool,
    control_enabled: bool,
) {
    let base_url = format!("http://{}:{}", cfg.discovery.primary, cfg.port);
    let qr_url = format!("{base_url}/?t={qr_token}");
    let qr = render_terminal_qr(&qr_url);
    let mode_label = if cfg.control_available && control_enabled && !cfg.window_mode {
        "Control Ready"
    } else {
        "View-Only"
    };
    let audio_desc = if cfg.audio_enabled {
        let state = if audio_muted { "Muted" } else { "Ready" };
        format!("{} ({state})", cfg.audio_base_desc)
    } else {
        cfg.audio_base_desc.clone()
    };
    let control_desc = if cfg.window_mode {
        "Disabled (--window)"
    } else if !cfg.control_available {
        "Disabled (--no-control)"
    } else if control_enabled {
        "Ready (toggle on phone, [c] to lock)"
    } else {
        "Locked by host ([c] to unlock)"
    };

    println!();
    println!("============================================================");
    println!("  lanview — LAN Screen Streaming Server ({mode_label})");
    println!("============================================================");
    println!("{qr}");
    println!("  URL:         {base_url}");
    println!("  Manual PIN:  {pin}");
    println!("  Target:      {}", cfg.target_desc);
    println!("  Transport:   {}", cfg.transport_desc);
    println!("  Audio:       {audio_desc}");
    println!("  Control:     {control_desc}");
    println!("  Max viewers: {}", cfg.max_clients);

    let alts: Vec<String> = cfg
        .discovery
        .candidates
        .iter()
        .filter(|c| c.ip != cfg.discovery.primary)
        .take(4)
        .map(|c| format!("http://{}:{} ({})", c.ip, cfg.port, c.name))
        .collect();
    if !alts.is_empty() {
        println!("  Other IPs:   {}", alts.join(", "));
    }

    println!("------------------------------------------------------------");
    println!("  Hint: If phone cannot connect, allow lanview.exe on Private");
    println!("        networks in Windows Firewall (or pass --ip <LAN_IP>).");
    let mut keys = Vec::new();
    if cfg.control_available && !cfg.window_mode {
        keys.push("[c] Lock Control");
    }
    if cfg.audio_enabled {
        keys.push("[a] Mute Audio");
    }
    keys.push("[p] Pause/Resume");
    keys.push("[k] Kick & Rotate");
    keys.push("[q] Quit");
    println!("  Keys: {}", keys.join("  "));
    println!("============================================================");
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoring_prefers_wifi_over_wsl_and_docker() {
        let wifi = score_interface("Wi-Fi", Ipv4Addr::new(192, 168, 1, 42));
        let wsl = score_interface("vEthernet (WSL)", Ipv4Addr::new(172, 24, 16, 1));
        let docker = score_interface("DockerNAT", Ipv4Addr::new(10, 0, 75, 1));
        assert!(wifi > wsl);
        assert!(wifi > docker);
    }

    #[test]
    fn qr_renders_non_empty_unicode() {
        let qr = render_terminal_qr("http://192.168.1.42:8787/?t=deadbeef");
        assert!(qr.lines().count() > 8);
    }
}
