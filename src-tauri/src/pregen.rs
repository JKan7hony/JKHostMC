//! Pregenerar el mapa con Chunky: genera el terreno de antemano para que no haya lag al explorar.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex as StdMutex},
    time::Duration,
};

use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    modrinth,
    runtime::{Ev, Server, Status},
    AppState,
};

const CHUNKY: &str = "chunky";

#[derive(Serialize, Clone, Default)]
pub struct Progress {
    pub running: bool,
    pub done: bool,
    pub radius: u32,
    pub percent: f64,
    pub chunks: u64,
    pub eta: Option<String>,
    pub rate: Option<f64>,
    pub message: Option<String>,
}

static STATE: LazyLock<StdMutex<HashMap<String, Progress>>> = LazyLock::new(Default::default);

fn folder(loader: &str) -> Option<&'static str> {
    match loader {
        "paper" => Some("plugins"),
        "fabric" | "forge" | "neoforge" => Some("mods"),
        _ => None,
    }
}

pub fn installed(srv: &Server) -> bool {
    let Some(f) = folder(&srv.meta().loader) else { return false };
    std::fs::read_dir(srv.dir.join(f))
        .map(|rd| rd.flatten().any(|e| {
            let n = e.file_name().to_string_lossy().to_lowercase();
            n.starts_with("chunky") && n.ends_with(".jar") && !n.contains("border")
        }))
        .unwrap_or(false)
}

pub fn status(srv: &Server) -> Value {
    let id = srv.meta().id;
    let p = STATE.lock().unwrap().get(&id).cloned().unwrap_or_default();
    json!({
        "supported": folder(&srv.meta().loader).is_some(),
        "installed": installed(srv),
        "running_server": srv.status() == Status::Running,
        "progress": p,
    })
}

pub async fn install(app: &AppState, srv: &Arc<Server>) -> Result<()> {
    if folder(&srv.meta().loader).is_none() {
        bail!("Vanilla no admite mods: Chunky necesita Paper, Fabric, Forge o NeoForge");
    }
    modrinth::install(app, srv, CHUNKY).await?;
    Ok(())
}

/// "[Chunky] Task running for minecraft:overworld. Processed: 1234 chunks (12.34%), ETA: 0:05:12, Rate: 45.6 cps, Current: 1, 2"
fn parse(line: &str, p: &mut Progress) -> bool {
    let Some(i) = line.find("[Chunky] Task ") else { return false };
    let msg = &line[i + 14..];
    if let Some(rest) = msg.split("Processed: ").nth(1) {
        p.chunks = rest.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(p.chunks);
        if let Some(pc) = rest.split('(').nth(1).and_then(|x| x.split('%').next()) {
            p.percent = pc.trim().parse().unwrap_or(p.percent);
        }
    }
    if let Some(eta) = msg.split("ETA: ").nth(1) {
        p.eta = eta.split(',').next().map(|s| s.trim().to_string());
    }
    if let Some(rate) = msg.split("Rate: ").nth(1) {
        p.rate = rate.split_whitespace().next().and_then(|n| n.parse().ok());
    }
    if msg.starts_with("finished") {
        p.running = false;
        p.done = true;
        p.percent = 100.0;
        p.eta = None;
    } else if msg.starts_with("cancelled") || msg.starts_with("stopped") || msg.starts_with("paused") {
        p.running = false;
    }
    true
}

fn set(id: &str, f: impl FnOnce(&mut Progress)) {
    let mut s = STATE.lock().unwrap();
    f(s.entry(id.to_string()).or_default());
}

pub async fn start(srv: &Arc<Server>, radius: u32) -> Result<()> {
    if srv.status() != Status::Running {
        bail!("Enciende el servidor para pregenerar el mapa");
    }
    if !installed(srv) {
        bail!("Primero instala Chunky y reinicia el servidor");
    }
    let radius = radius.clamp(100, 20000);
    let id = srv.meta().id;
    set(&id, |p| *p = Progress { running: true, radius, ..Default::default() });
    let mut rx = srv.tx.subscribe();
    let out = srv.command_capture("chunky spawn", Duration::from_millis(800)).await?;
    if out.iter().any(|l| l.contains("Unknown or incomplete command") || l.contains("Unknown command")) {
        set(&id, |p| { p.running = false; p.message = Some("Chunky no está cargado: reinicia el servidor.".into()) });
        bail!("Chunky no está cargado todavía: reinicia el servidor");
    }
    srv.command_capture(&format!("chunky radius {radius}"), Duration::from_millis(500)).await?;
    let out = srv.command_capture("chunky start", Duration::from_millis(1200)).await?;
    if out.iter().any(|l| l.contains("confirm")) {
        srv.command_capture("chunky confirm", Duration::from_millis(500)).await?;
    }
    srv.log(format!("[JKHostMC] Pregenerando el mapa en un radio de {radius} bloques alrededor del inicio…"));
    // Sigue el progreso en la consola hasta que acabe o se apague el servidor.
    let s = srv.clone();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(Ev::Log(l)) => {
                    let mut st = STATE.lock().unwrap();
                    let p = st.entry(id.clone()).or_default();
                    if parse(&l, p) && !p.running {
                        if p.done {
                            drop(st);
                            s.log("[JKHostMC] ✔ Mapa pregenerado.");
                        }
                        break;
                    }
                }
                Ok(Ev::Status) if s.status() != Status::Running => {
                    set(&id, |p| { if p.running { p.running = false; p.message = Some("Se detuvo con el servidor. Vuelve a pulsar Empezar para continuar.".into()) } });
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                _ => {}
            }
        }
    });
    Ok(())
}

pub async fn cancel(srv: &Arc<Server>) -> Result<()> {
    if srv.status() == Status::Running {
        srv.command_capture("chunky cancel", Duration::from_millis(600)).await?;
        srv.command_capture("chunky confirm", Duration::from_millis(600)).await?;
    }
    set(&srv.meta().id, |p| { p.running = false; p.message = Some("Cancelado. Lo ya generado se queda.".into()) });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lee_progreso() {
        let mut p = Progress { running: true, ..Default::default() };
        assert!(parse("[12:00:00] [Server thread/INFO]: [Chunky] Task running for minecraft:overworld. Processed: 1234 chunks (12.34%), ETA: 0:05:12, Rate: 45.6 cps, Current: 1, 2", &mut p));
        assert_eq!(p.chunks, 1234);
        assert_eq!(p.percent, 12.34);
        assert_eq!(p.eta.as_deref(), Some("0:05:12"));
        assert_eq!(p.rate, Some(45.6));
        parse("[Chunky] Task finished for minecraft:overworld. Processed: 9999 chunks (100.00%), Total time: 0:12:34", &mut p);
        assert!(p.done && !p.running);
    }
}
