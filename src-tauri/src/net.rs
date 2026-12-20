//! IPs para compartir con los amigos y apertura de puertos por UPnP.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use igd_next::{aio::tokio::search_gateway, PortMappingProtocol, SearchOptions};
use serde::Serialize;

use crate::runtime::Server;

const DESC: &str = "JKHostMC Minecraft";

/// IPs de la red local (192.168.x.x, 10.x.x.x…).
pub fn lan_ips() -> Vec<Ipv4Addr> {
    let mut ips: Vec<Ipv4Addr> = local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, ip)| match ip {
            IpAddr::V4(v4) if v4.is_private() && !v4.is_loopback() => Some(v4),
            _ => None,
        })
        .collect();
    // La IP de la interfaz por defecto primero.
    if let Ok(IpAddr::V4(main)) = local_ip_address::local_ip() {
        ips.retain(|i| *i != main);
        ips.insert(0, main);
    }
    ips.dedup();
    ips
}

/// Hamachi/Radmin/ZeroTier/Tailscale usan rangos especiales; se muestran aparte.
pub fn vpn_ips() -> Vec<(String, Ipv4Addr)> {
    local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, ip)| match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                let cgnat = o[0] == 100 && (64..128).contains(&o[1]); // Tailscale
                let hamachi = o[0] == 25 || o[0] == 26; // Radmin / Hamachi
                (cgnat || hamachi).then_some((name, v4))
            }
            _ => None,
        })
        .collect()
}

pub async fn public_ip(http: &reqwest::Client) -> Option<String> {
    let r = http
        .get("https://api.ipify.org")
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .ok()?;
    let t = r.text().await.ok()?;
    t.trim().parse::<IpAddr>().ok().map(|i| i.to_string())
}

fn is_cgnat_or_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        _ => false,
    }
}

#[derive(Serialize)]
pub struct UpnpResult {
    pub ok: bool,
    pub router_ip: Option<String>,
    pub message: String,
}

/// Pide al router que redirija el puerto TCP a este PC.
pub async fn upnp_open(port: u16) -> Result<UpnpResult> {
    let opts = SearchOptions {
        timeout: Some(Duration::from_secs(4)),
        ..Default::default()
    };
    let gw = search_gateway(opts)
        .await
        .context("No se encontró un router con UPnP. Actívalo en la configuración del router o abre el puerto a mano.")?;
    // IP local que está en la misma red que el router.
    let router = gw.addr.ip();
    let local = lan_ips()
        .into_iter()
        .find(|ip| match router {
            IpAddr::V4(r) => r.octets()[..3] == ip.octets()[..3],
            _ => false,
        })
        .or_else(|| lan_ips().into_iter().next())
        .context("No se encontró la IP local de este PC")?;
    let addr = SocketAddr::new(IpAddr::V4(local), port);
    let first = gw
        .add_port(PortMappingProtocol::TCP, port, addr, 0, DESC)
        .await;
    if first.is_err() {
        // Algunos routers no aceptan concesiones infinitas.
        gw.add_port(PortMappingProtocol::TCP, port, addr, 86_400, DESC)
            .await
            .context("El router rechazó abrir el puerto (puede que ya esté usado por otro equipo)")?;
    }
    let ext = gw.get_external_ip().await.ok();
    let message = match ext {
        Some(ip) if is_cgnat_or_private(ip) => format!(
            "Puerto {port} abierto en el router, pero tu router está detrás de otra red (CGNAT, IP {ip}). \
             Tus amigos no podrán entrar por IP pública: usa Playit.gg, Tailscale o Radmin VPN."
        ),
        _ => format!("Puerto {port} abierto en el router."),
    };
    Ok(UpnpResult {
        ok: ext.map(|i| !is_cgnat_or_private(i)).unwrap_or(true),
        router_ip: ext.map(|i| i.to_string()),
        message,
    })
}

pub async fn upnp_close(port: u16) {
    let opts = SearchOptions {
        timeout: Some(Duration::from_secs(3)),
        ..Default::default()
    };
    if let Ok(gw) = search_gateway(opts).await {
        let _ = gw.remove_port(PortMappingProtocol::TCP, port).await;
    }
}

pub async fn upnp_for_server(srv: &Arc<Server>) {
    let port = srv.meta().port;
    match upnp_open(port).await {
        Ok(r) => {
            *srv.upnp_mapped.lock().unwrap() = Some(port);
            srv.log(format!("[JKHostMC] UPnP: {}", r.message));
        }
        Err(e) => srv.log(format!("[JKHostMC] UPnP: {e:#}")),
    }
}
