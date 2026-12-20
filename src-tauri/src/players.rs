//! Jugadores: lista blanca, operadores y baneos.
//!
//! Con el servidor encendido se usan sus comandos (él guarda los archivos); apagado,
//! JKHostMC edita los mismos JSON que usa Minecraft.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use crate::{
    props,
    runtime::{Ev, Server, Status},
    AppState,
};

const WHITELIST: &str = "whitelist.json";
const OPS: &str = "ops.json";
const BANNED: &str = "banned-players.json";
const BANNED_IPS: &str = "banned-ips.json";

fn read_list(dir: &Path, file: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.join(file))
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok())
        .unwrap_or_default()
}

fn write_list(dir: &Path, file: &str, list: &[Value]) -> Result<()> {
    std::fs::write(dir.join(file), serde_json::to_string_pretty(list)?)?;
    Ok(())
}

fn str_of(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_string()
}

/// Nombre de cuenta de Minecraft válido (también impide colar otros comandos).
fn valid_name(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn clean_reason(r: &str) -> String {
    r.chars().filter(|c| !c.is_control()).take(120).collect::<String>().trim().to_string()
}

fn same(a: &Value, name: &str) -> bool {
    a["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name))
}

pub fn state(srv: &Server) -> Value {
    let dir = &srv.dir;
    let p = props::read(&dir.join("server.properties"));
    let names = |file| -> Vec<Value> {
        let mut l: Vec<Value> = read_list(dir, file)
            .iter()
            .map(|e| json!({ "name": str_of(e, "name") }))
            .collect();
        l.sort_by_key(|e| e["name"].as_str().unwrap_or("").to_lowercase());
        l
    };
    let mut ops: Vec<Value> = read_list(dir, OPS)
        .iter()
        .map(|e| json!({ "name": str_of(e, "name"), "level": e["level"].as_u64().unwrap_or(4) }))
        .collect();
    ops.sort_by_key(|e| e["name"].as_str().unwrap_or("").to_lowercase());
    let banned: Vec<Value> = read_list(dir, BANNED)
        .iter()
        .map(|e| json!({ "name": str_of(e, "name"), "reason": str_of(e, "reason"), "created": str_of(e, "created") }))
        .collect();
    let banned_ips: Vec<Value> = read_list(dir, BANNED_IPS)
        .iter()
        .map(|e| json!({ "ip": str_of(e, "ip"), "reason": str_of(e, "reason") }))
        .collect();
    json!({
        "online": *srv.players.lock().unwrap(),
        "running": srv.status() == Status::Running,
        "whitelist_on": p.get("white-list").map(|v| v == "true").unwrap_or(false),
        "online_mode": p.get("online-mode").map(|v| v != "false").unwrap_or(true),
        "whitelist": names(WHITELIST),
        "ops": ops,
        "banned": banned,
        "banned_ips": banned_ips,
    })
}

/// UUID como lo calcula Minecraft para cuentas no originales (modo online desactivado).
fn offline_uuid(name: &str) -> String {
    let mut h: [u8; 16] = Md5::digest(format!("OfflinePlayer:{name}").as_bytes()).into();
    h[6] = (h[6] & 0x0f) | 0x30;
    h[8] = (h[8] & 0x3f) | 0x80;
    let x: String = h.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &x[0..8], &x[8..12], &x[12..16], &x[16..20], &x[20..32])
}

fn dashed(id: &str) -> String {
    if id.len() != 32 {
        return id.to_string();
    }
    format!("{}-{}-{}-{}-{}", &id[0..8], &id[8..12], &id[12..16], &id[16..20], &id[20..32])
}

/// Devuelve (uuid, nombre con sus mayúsculas reales).
async fn lookup(app: &AppState, srv: &Server, name: &str) -> Result<(String, String)> {
    // Si ya aparece en alguna lista, se reutiliza su UUID.
    for file in [WHITELIST, OPS, BANNED, "usercache.json"] {
        if let Some(e) = read_list(&srv.dir, file).iter().find(|e| same(e, name)) {
            let uuid = str_of(e, "uuid");
            if !uuid.is_empty() {
                return Ok((uuid, str_of(e, "name")));
            }
        }
    }
    let online = props::read(&srv.dir.join("server.properties"))
        .get("online-mode")
        .map(|v| v != "false")
        .unwrap_or(true);
    if !online {
        return Ok((offline_uuid(name), name.to_string()));
    }
    let r = app
        .http
        .get(format!("https://api.mojang.com/users/profiles/minecraft/{name}"))
        .send()
        .await
        .context("No se pudo consultar a Mojang. ¿Hay internet?")?;
    if r.status() == reqwest::StatusCode::NOT_FOUND || r.status() == reqwest::StatusCode::NO_CONTENT {
        bail!("No existe ninguna cuenta de Minecraft llamada «{name}»");
    }
    let v: Value = r.error_for_status()?.json().await?;
    Ok((dashed(v["id"].as_str().context("respuesta rara de Mojang")?), str_of(&v, "name")))
}

/// Manda un comando y devuelve la primera respuesta del servidor (si llega en 2 s).
async fn run_command(srv: &Server, cmd: &str) -> Result<String> {
    let mut rx = srv.tx.subscribe();
    srv.log(format!("> {cmd}"));
    srv.send(cmd).await?;
    let reply = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match rx.recv().await {
                Ok(Ev::Log(l)) if !l.starts_with("> ") && !l.starts_with("[JKHostMC]") => {
                    return Some(l.rsplit("]: ").next().unwrap_or(&l).to_string())
                }
                Err(RecvError::Closed) => return None,
                _ => {}
            }
        }
    })
    .await
    .ok()
    .flatten();
    // Deja que el servidor guarde el archivo antes de volver a leerlo.
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(reply.unwrap_or_default())
}

pub async fn action(
    app: &AppState,
    srv: &Arc<Server>,
    what: &str,
    target: &str,
    reason: &str,
) -> Result<String> {
    let target = target.trim();
    let reason = clean_reason(reason);
    match what {
        "whitelist_on" | "whitelist_off" => {}
        "pardon_ip" => {
            if target.parse::<std::net::IpAddr>().is_err() {
                bail!("Esa IP no es válida");
            }
        }
        _ => {
            if !valid_name(target) {
                bail!("Los nombres de Minecraft solo llevan letras, números y _ (hasta 16)");
            }
        }
    }
    let status = srv.status();
    if status == Status::Running {
        let cmd = match what {
            "whitelist_on" => "whitelist on".to_string(),
            "whitelist_off" => "whitelist off".to_string(),
            "whitelist_add" => format!("whitelist add {target}"),
            "whitelist_remove" => format!("whitelist remove {target}"),
            "op" => format!("op {target}"),
            "deop" => format!("deop {target}"),
            "kick" if reason.is_empty() => format!("kick {target}"),
            "kick" => format!("kick {target} {reason}"),
            "ban" if reason.is_empty() => format!("ban {target}"),
            "ban" => format!("ban {target} {reason}"),
            "pardon" => format!("pardon {target}"),
            "pardon_ip" => format!("pardon-ip {target}"),
            _ => bail!("Acción desconocida"),
        };
        return run_command(srv, &cmd).await;
    }
    if !matches!(status, Status::Stopped) {
        bail!("Espera a que el servidor termine de arrancar o de apagarse");
    }

    // Servidor apagado: se editan los archivos directamente.
    let dir = srv.dir.clone();
    let msg = match what {
        "kick" => bail!("Solo se puede expulsar a alguien con el servidor encendido"),
        "whitelist_on" | "whitelist_off" => {
            let on = what == "whitelist_on";
            let mut ch = BTreeMap::new();
            ch.insert("white-list".to_string(), on.to_string());
            props::update(&dir.join("server.properties"), &ch)?;
            if on { "Lista blanca activada" } else { "Lista blanca desactivada" }.to_string()
        }
        "whitelist_remove" | "deop" | "pardon" => {
            let file = match what {
                "whitelist_remove" => WHITELIST,
                "deop" => OPS,
                _ => BANNED,
            };
            let mut l = read_list(&dir, file);
            let Some(found) = l.iter().find(|e| same(e, target)).map(|e| str_of(e, "name")) else {
                bail!("«{target}» no estaba en la lista");
            };
            l.retain(|e| !same(e, target));
            write_list(&dir, file, &l)?;
            match what {
                "whitelist_remove" => format!("{found} ya no está en la lista blanca"),
                "deop" => format!("{found} ya no es operador"),
                _ => format!("{found} desbaneado"),
            }
        }
        "pardon_ip" => {
            let mut l = read_list(&dir, BANNED_IPS);
            l.retain(|e| e["ip"].as_str() != Some(target));
            write_list(&dir, BANNED_IPS, &l)?;
            format!("IP {target} desbaneada")
        }
        "whitelist_add" | "op" | "ban" => {
            let (uuid, name) = lookup(app, srv, target).await?;
            let (file, entry) = match what {
                "whitelist_add" => (WHITELIST, json!({ "uuid": uuid, "name": name })),
                "op" => (OPS, json!({ "uuid": uuid, "name": name, "level": 4, "bypassesPlayerLimit": false })),
                _ => (
                    BANNED,
                    json!({
                        "uuid": uuid,
                        "name": name,
                        "created": chrono::Local::now().format("%Y-%m-%d %H:%M:%S %z").to_string(),
                        "source": "JKHostMC",
                        "expires": "forever",
                        "reason": if reason.is_empty() { "Baneado por un operador.".to_string() } else { reason.clone() },
                    }),
                ),
            };
            let mut l = read_list(&dir, file);
            l.retain(|e| !same(e, &name) && e["uuid"].as_str() != Some(uuid.as_str()));
            l.push(entry);
            write_list(&dir, file, &l)?;
            match what {
                "whitelist_add" => format!("{name} añadido a la lista blanca"),
                "op" => format!("{name} ahora es operador"),
                _ => format!("{name} baneado"),
            }
        }
        _ => bail!("Acción desconocida"),
    };
    srv.log(format!("[JKHostMC] {msg}"));
    Ok(msg)
}

#[cfg(test)]
mod tests {
    #[test]
    fn offline_uuid_como_minecraft() {
        // Valor conocido de Minecraft para la cuenta no original «Notch».
        assert_eq!(super::offline_uuid("Notch"), "b50ad385-829d-3141-a216-7e7d7539ba7f");
    }

    #[test]
    fn nombres() {
        assert!(super::valid_name("Steve_01"));
        assert!(!super::valid_name("a b"));
        assert!(!super::valid_name("x\nstop"));
        assert!(!super::valid_name("abcdefghijklmnopq"));
    }
}
