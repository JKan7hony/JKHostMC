//! Túnel con playit.gg: para que tus amigos entren sin abrir puertos (útil con CGNAT).
//!
//! JKHostMC descarga el programa oficial de playit.gg (firmado, desde sus versiones de
//! GitHub, comprobando su huella SHA-256) y lo ejecuta en segundo plano. La primera vez
//! pide vincularlo con una cuenta de playit.gg desde el navegador.

use std::{collections::VecDeque, process::Stdio, sync::Mutex as StdMutex};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::oneshot,
};

use crate::{runtime, util, AppState};

const RELEASES: &str = "https://api.github.com/repos/playit-cloud/playit-agent/releases/latest";
const ASSET: &str = "playit-windows-x86_64-signed.exe";

#[derive(Default)]
pub struct Tunnel {
    pub running: bool,
    pub preparing: bool,
    pub claim_url: Option<String>,
    pub addresses: Vec<String>,
    pub logs: VecDeque<String>,
    kill: Option<oneshot::Sender<()>>,
}

pub type TunnelState = StdMutex<Tunnel>;

fn exe(app: &AppState) -> std::path::PathBuf {
    app.data.join("playit").join("playit.exe")
}

fn push_log(app: &AppState, line: String) {
    let mut t = app.tunnel.lock().unwrap();
    // Enlace para vincular la cuenta.
    if let Some(i) = line.find("https://playit.gg/claim/") {
        let url: String = line[i..].chars().take_while(|c| !c.is_whitespace() && *c != '"').collect();
        t.claim_url = Some(url);
    }
    // Direcciones del túnel (p. ej. algo.joinmc.link o algo.ply.gg:12345).
    for word in line.split(|c: char| c.is_whitespace() || c == '"' || c == ',' || c == '=' || c == '>') {
        let w = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != ':' && c != '-');
        let host = w.split(':').next().unwrap_or("");
        let looks = host.ends_with(".joinmc.link") || host.ends_with(".ply.gg") || host.ends_with(".at.ply.gg");
        if looks && !t.addresses.iter().any(|a| a == w) {
            t.addresses.push(w.to_string());
            t.claim_url = None;
        }
    }
    if line.to_ascii_lowercase().contains("approved") || line.contains("setup is complete") {
        t.claim_url = None;
    }
    t.logs.push_back(line);
    while t.logs.len() > 300 {
        t.logs.pop_front();
    }
}

/// Descarga el programa de playit.gg si no está, comprobando su huella.
async fn ensure_exe(app: &AppState) -> Result<std::path::PathBuf> {
    let path = exe(app);
    if path.is_file() {
        return Ok(path);
    }
    push_log(app, "[JKHostMC] Descargando el programa oficial de playit.gg (unos 12 MB)…".into());
    let rel: Value = app
        .http
        .get(RELEASES)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let asset = rel["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["name"] == ASSET))
        .context("No se encontró el programa de playit.gg para Windows")?;
    let url = asset["browser_download_url"].as_str().context("sin enlace")?;
    if !url.starts_with("https://github.com/playit-cloud/playit-agent/releases/download/") {
        bail!("Enlace de descarga inesperado");
    }
    let expect = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .context("GitHub no dio la huella del archivo; no se descarga sin poder comprobarlo")?
        .to_string();
    std::fs::create_dir_all(path.parent().unwrap())?;
    let part = path.with_extension("part");
    util::download(&app.http, url, &part, &|_| {}).await?;
    let got = {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        std::io::copy(&mut std::fs::File::open(&part)?, &mut h)?;
        h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    if got != expect {
        let _ = std::fs::remove_file(&part);
        bail!("La descarga de playit.gg no coincide con su huella oficial; se ha borrado");
    }
    std::fs::rename(&part, &path)?;
    push_log(app, format!("[JKHostMC] ✔ playit.gg {} descargado y comprobado.", rel["tag_name"].as_str().unwrap_or("")));
    Ok(path)
}

pub async fn start(app: &AppState) -> Result<()> {
    {
        let mut t = app.tunnel.lock().unwrap();
        if t.running || t.preparing {
            return Ok(());
        }
        t.preparing = true;
        t.addresses.clear();
        t.claim_url = None;
    }
    let result = async {
        let path = ensure_exe(app).await?;
        let mut cmd = runtime::command(&path);
        cmd.arg("--stdout").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().context("No se pudo abrir playit.gg")?;
        util::job::adopt(&child);
        for out in [child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
                    child.stderr.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>)]
            .into_iter()
            .flatten()
        {
            let a = app.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let l = util::strip_ansi(&l);
                    if !l.trim().is_empty() {
                        push_log(&a, l);
                    }
                }
            });
        }
        let (ktx, krx) = oneshot::channel::<()>();
        {
            let mut t = app.tunnel.lock().unwrap();
            t.running = true;
            t.kill = Some(ktx);
        }
        let a = app.clone();
        tokio::spawn(async move {
            let code = tokio::select! {
                r = child.wait() => r.ok().and_then(|s| s.code()),
                _ = krx => { let _ = child.kill().await; None }
            };
            push_log(&a, format!("[JKHostMC] Túnel cerrado{}.", code.map(|c| format!(" (código {c})")).unwrap_or_default()));
            let mut t = a.tunnel.lock().unwrap();
            t.running = false;
            t.kill = None;
            t.claim_url = None;
        });
        Ok(())
    }
    .await;
    app.tunnel.lock().unwrap().preparing = false;
    if let Err(e) = &result {
        push_log(app, format!("[JKHostMC] ✖ {e:#}"));
    }
    result
}

pub fn stop(app: &AppState) {
    if let Some(k) = app.tunnel.lock().unwrap().kill.take() {
        let _ = k.send(());
    }
}

pub fn status(app: &AppState) -> Value {
    let t = app.tunnel.lock().unwrap();
    let saved = app.settings.lock().unwrap().tunnel_address.clone();
    json!({
        "installed": exe(app).is_file(),
        "running": t.running,
        "preparing": t.preparing,
        "claim_url": t.claim_url,
        "addresses": t.addresses,
        "saved_address": saved,
        "autostart": app.settings.lock().unwrap().tunnel_autostart,
        "logs": t.logs.iter().rev().take(60).rev().collect::<Vec<_>>(),
    })
}
