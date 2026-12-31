use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{collections::HashSet, fmt::Write, net::SocketAddr};

pub struct Prepared {
    pub text: String,
    pub source: Option<SocketAddr>,
}

/// Parse only portable WireGuard settings. Hooks are deliberately not executed.
pub fn prepare(input: &str, endpoint: SocketAddr, mtu: u16) -> Result<Prepared> {
    prepare_config(input, Some(endpoint), mtu)
}

pub fn prepare_direct(input: &str, mtu: u16) -> Result<Prepared> {
    prepare_config(input, None, mtu)
}

fn valid_direct_endpoint(value: &str) -> bool {
    if let Ok(endpoint) = value.parse::<SocketAddr>() {
        let ip = endpoint.ip().to_canonical();
        return endpoint.port() != 0 && !ip.is_loopback() && !ip.is_unspecified();
    }
    let Some((host, port)) = value.rsplit_once(':') else {
        return false;
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    host.len() <= 253
        && !host
            .rsplit('.')
            .next()
            .is_some_and(|label| label.eq_ignore_ascii_case("localhost"))
        && matches!(url::Host::parse(host), Ok(url::Host::Domain(_)))
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && port.parse::<u16>().is_ok_and(|p| p != 0)
}

fn prepare_config(input: &str, relay: Option<SocketAddr>, mtu: u16) -> Result<Prepared> {
    let mut section = "";
    let mut interface = String::from("[Interface]\n");
    let mut peer = String::from("\n[Peer]\n");
    let mut seen = HashSet::new();
    let mut source_port = 0u16;
    for raw in input.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            match line {
                "[Interface]" if section.is_empty() => section = "Interface",
                "[Peer]" if section == "Interface" => section = "Peer",
                _ => bail!("expected one [Interface] followed by exactly one [Peer]"),
            }
            continue;
        }
        let (key, value) = line.split_once('=').context("invalid WireGuard setting")?;
        let (key, value) = (key.trim(), value.trim());
        ensure!(
            !value.is_empty() && seen.insert((section, key)),
            "empty or repeated WireGuard field: {key}"
        );
        match (section, key) {
            ("Interface", "PrivateKey") | ("Peer", "PublicKey" | "PresharedKey") => {
                ensure!(
                    STANDARD.decode(value).is_ok_and(|k| k.len() == 32),
                    "invalid 32-byte key in {key}"
                );
            }
            ("Peer", "AllowedIPs") if relay.is_some() => {
                peer.push_str("AllowedIPs = ");
                for (i, net) in value.split(',').enumerate() {
                    let net = net
                        .trim()
                        .parse::<ipnet::IpNet>()
                        .context("invalid network in AllowedIPs")?;
                    if i != 0 {
                        peer.push_str(", ");
                    }
                    match net {
                        // Splitting /0 avoids Windows blocking the outer WebSocket.
                        ipnet::IpNet::V4(n) if n.prefix_len() == 0 => {
                            peer.push_str("0.0.0.0/1, 128.0.0.0/1")
                        }
                        ipnet::IpNet::V6(n) if n.prefix_len() == 0 => {
                            peer.push_str("::/1, 8000::/1")
                        }
                        _ => write!(peer, "{}", net.trunc())?,
                    }
                }
                peer.push('\n');
                continue;
            }
            ("Interface", "Address") | ("Peer", "AllowedIPs") => {
                for net in value.split(',') {
                    net.trim()
                        .parse::<ipnet::IpNet>()
                        .with_context(|| format!("invalid network in {key}"))?;
                }
            }
            ("Interface", "ListenPort") => {
                source_port = value.parse().context("invalid ListenPort")?;
            }
            ("Interface", "DNS") => {
                for ip in value.split(',') {
                    ip.trim()
                        .parse::<std::net::IpAddr>()
                        .context("DNS must contain IP addresses")?;
                }
            }
            ("Peer", "Endpoint") if relay.is_none() => {
                ensure!(
                    valid_direct_endpoint(value),
                    "WireGuard 直连需要服务器的 UDP 地址，请编辑 [Peer] 的 Endpoint（域名或 IP 加端口）"
                );
            }
            ("Peer", "PersistentKeepalive") if relay.is_none() => {
                ensure!(
                    value == "off" || value.parse::<u16>().is_ok(),
                    "invalid PersistentKeepalive"
                );
            }
            ("Interface", "MTU") | ("Peer", "Endpoint" | "PersistentKeepalive") => {}
            _ => bail!(
                "unsupported WireGuard field {key}; hooks, SaveConfig and custom tables are unsupported"
            ),
        }
        if key == "MTU"
            || (relay.is_some() && matches!(key, "Endpoint" | "PersistentKeepalive" | "ListenPort"))
        {
            continue;
        }
        let out = if section == "Interface" {
            &mut interface
        } else {
            &mut peer
        };
        writeln!(out, "{key} = {value}")?;
    }
    ensure!(section == "Peer", "exactly one WireGuard peer is required");
    for field in [
        ("Interface", "PrivateKey"),
        ("Interface", "Address"),
        ("Peer", "PublicKey"),
        ("Peer", "AllowedIPs"),
    ] {
        ensure!(
            seen.contains(&field),
            "missing WireGuard field {}.{}",
            field.0,
            field.1
        );
    }
    let Some(endpoint) = relay else {
        ensure!(
            seen.contains(&("Peer", "Endpoint")),
            "请在 WireGuard 配置的 [Peer] 下填写直连服务器的 Endpoint"
        );
        writeln!(interface, "MTU = {mtu}")?;
        interface.push_str(&peer);
        return Ok(Prepared {
            text: interface,
            source: None,
        });
    };
    if source_port == 0 {
        // Reserve an unused source port during selection. The OS WireGuard opens it after setup.
        loop {
            source_port = std::net::UdpSocket::bind("127.0.0.1:0")?
                .local_addr()?
                .port();
            if source_port != endpoint.port() {
                break;
            }
        }
    }
    ensure!(
        source_port != endpoint.port(),
        "WireGuard ListenPort must differ from relay listen port"
    );
    writeln!(interface, "ListenPort = {source_port}\nMTU = {mtu}")?;
    interface.push_str(&peer);
    writeln!(interface, "Endpoint = {endpoint}\nPersistentKeepalive = 25")?;
    Ok(Prepared {
        text: interface,
        source: Some(SocketAddr::from(([127, 0, 0, 1], source_port))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> String {
        format!(
            "[Interface]\nPrivateKey = {}\nAddress = 10.0.0.2/32\nListenPort = 51822\n[Peer]\nPublicKey = {}\nAllowedIPs = 0.0.0.0/0, ::/0\nEndpoint = old:1\n",
            STANDARD.encode([1; 32]),
            STANDARD.encode([2; 32])
        )
    }
    #[test]
    fn rewrites_endpoint_and_default_routes() {
        let p = prepare(&sample(), "127.0.0.1:51821".parse().unwrap(), 1280).unwrap();
        assert!(
            p.text
                .contains("AllowedIPs = 0.0.0.0/1, 128.0.0.0/1, ::/1, 8000::/1")
        );
        assert!(p.text.contains("Endpoint = 127.0.0.1:51821"));
        assert!(!p.text.contains("old:1"));
        assert_eq!(p.source.unwrap().port(), 51822);
    }
    #[test]
    fn direct_uses_original_peer_and_routes() {
        let input = sample().replace("old:1", "wg.example.org:51822\nPersistentKeepalive = 15");
        let p = prepare_direct(&input, 1380).unwrap();
        assert!(p.source.is_none());
        for line in [
            "Endpoint = wg.example.org:51822",
            "ListenPort = 51822",
            "AllowedIPs = 0.0.0.0/0, ::/0",
            "PersistentKeepalive = 15",
            "MTU = 1380",
        ] {
            assert!(p.text.lines().any(|l| l == line));
        }
        assert!(prepare_direct(&sample().replace("old:1", "[2001:db8::1]:51820"), 1280).is_ok());
        for endpoint in [
            "127.0.0.1:51820",
            "localhost:7007",
            "[::1]:1",
            "0.0.0.0:1",
            "vpn.example:0",
            "wss://vpn.example:443",
        ] {
            assert!(prepare_direct(&sample().replace("old:1", endpoint), 1280).is_err());
        }
        assert!(prepare_direct(&sample().replace("Endpoint = old:1", ""), 1280).is_err());
        assert!(prepare_direct(&(sample() + "PostUp = bad\n"), 1280).is_err());
    }
    #[test]
    fn rejects_hooks_and_extra_peers() {
        let e = "127.0.0.1:51821".parse().unwrap();
        assert!(
            prepare(
                &sample().replace("Address =", "PostUp = bad\nAddress ="),
                e,
                1280
            )
            .is_err()
        );
        assert!(prepare(&(sample() + "[Peer]\n"), e, 1280).is_err());
        assert!(prepare(&sample().replace("51822", "51821"), e, 1280).is_err());
    }
}
