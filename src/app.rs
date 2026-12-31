use crate::{config, logging, system, transport, wgconfig};
use anyhow::{Context, Result, bail};
use std::{future::Future, net::IpAddr, path::Path, sync::atomic::Ordering::Relaxed};

pub async fn run(path: &Path, mode: &str, stop: impl Future<Output = Result<()>>) -> Result<()> {
    let cfg = config::Config::load(path)?;
    if mode == "direct" {
        let wg = cfg
            .wireguard
            .as_ref()
            .context("直连需要 [wireguard] 配置")?;
        let prepared = wgconfig::prepare_direct(
            &std::fs::read_to_string(&wg.config).context("cannot read WireGuard config")?,
            wg.mtu,
        )?;
        logging::state(logging::Status::Connecting);
        let mut managed = system::Managed::prepare(wg, &prepared)?;
        drop(prepared);
        managed.start(None)?;
        crate::log!("WireGuard 直连接口已启动，等待对端 UDP 握手。");
        logging::state(logging::Status::Connected);
        let result = stop.await;
        managed.stop()?;
        return result;
    }
    let prepared = if mode != "relay" {
        if let Some(wg) = &cfg.wireguard {
            Some(wgconfig::prepare(
                &std::fs::read_to_string(&wg.config).context("cannot read WireGuard config")?,
                cfg.listen,
                wg.mtu,
            )?)
        } else {
            None
        }
    } else {
        None
    };
    let tls = transport::tls_connector(&cfg)?;
    if mode == "check" {
        println!("configuration valid; no connection or system changes made");
        return Ok(());
    }
    if mode == "run" && prepared.is_none() {
        bail!("run requires a [wireguard] section");
    }
    tokio::pin!(stop);
    logging::state(logging::Status::Connecting);
    let stats = transport::Stats::default();
    let udp = tokio::net::UdpSocket::bind(cfg.listen)
        .await
        .context("cannot bind relay UDP port")?;
    let startup = async {
        let address = transport::resolve(&cfg).await?;
        let ws = transport::connect(&cfg, address, tls.clone()).await?;
        Ok::<_, anyhow::Error>((address, ws))
    };
    let (address, ws) = tokio::select! {
        biased;
        r = &mut stop => { r?; return Ok(()); }
        r = startup => r?,
    };
    let source = prepared.as_ref().and_then(|p| p.source);
    let mut managed = if let Some(p) = &prepared {
        let mut m = system::Managed::prepare(cfg.wireguard.as_ref().unwrap(), p)?;
        let IpAddr::V4(ip) = address.ip() else {
            unreachable!()
        };
        m.start(Some(ip))?;
        Some(m)
    } else {
        None
    };
    drop(prepared);
    crate::log!(
        "tunnel ready: {} -> {address}; UDP remote {}; transport {}",
        cfg.listen,
        cfg.remote,
        cfg.url()?.scheme()
    );
    logging::state(logging::Status::Connected);
    let result = tokio::select! {
        biased;
        r = &mut stop => { r?; Ok(()) }
        r = transport::run(&cfg, address, tls, ws, udp, source, &stats) => r,
    };
    if let Some(m) = &mut managed {
        m.stop()?;
    }
    crate::log!(
        "stopped: tx={} bytes rx={} bytes dropped={} packets reconnects={}",
        stats.tx.load(Relaxed),
        stats.rx.load(Relaxed),
        stats.dropped.load(Relaxed),
        stats.reconnects.load(Relaxed)
    );
    result
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    #[tokio::test]
    #[ignore = "requires admin and XXTAB_TEST_WIREGUARD_EXE; starts an isolated direct tunnel"]
    async fn direct_starts_with_unavailable_relay_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let reserved = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let path = dir.path().join("direct.toml");
        let exe = std::env::var("XXTAB_TEST_WIREGUARD_EXE").unwrap();
        std::fs::write(&path, format!(
            "server='wss://127.0.0.1:1'\nca_file='absent.pem'\nlisten='{}'\n[wireguard]\nconfig='wg.conf'\nname='xxtabdirecttest'\nexecutable='{exe}'",
            reserved.local_addr().unwrap(),
        )).unwrap();
        std::fs::write(dir.path().join("wg.conf"), format!(
            "[Interface]\nPrivateKey={}\nAddress=10.254.250.1/32\n[Peer]\nPublicKey={}\nAllowedIPs=10.254.250.2/32\nEndpoint=192.0.2.1:51820\n",
            STANDARD.encode([1; 32]), STANDARD.encode([2; 32]),
        )).unwrap();
        for _ in 0..2 {
            run(&path, "direct", async { Ok(()) }).await.unwrap();
        }
    }
}
