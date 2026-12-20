//! Registros: el log propio de JKHostMC, los avisos de errores y el visor de logs.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::util;

const OWN_LOG: &str = "cubohost.log";
const OWN_LOG_OLD: &str = "cubohost-anterior.log";
const ALERTS: &str = "cubohost-alerts.json";
const MAX_OWN_LOG: u64 = 1024 * 1024;
/// Líneas que se muestran como mucho en el visor.
const MAX_LINES: usize = 5000;
/// Tamaño máximo que se lee (descomprimido) de un archivo.
const MAX_READ: u64 = 64 * 1024 * 1024;

fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Añade una línea al log propio de JKHostMC (dentro de la carpeta logs del servidor).
pub fn append(server_dir: &Path, line: &str) {
    let dir = server_dir.join("logs");
    let path = dir.join(OWN_LOG);
    let _ = std::fs::create_dir_all(&dir);
    if std::fs::metadata(&path).map(|m| m.len() > MAX_OWN_LOG).unwrap_or(false) {
        let _ = std::fs::rename(&path, dir.join(OWN_LOG_OLD));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{}] {}", now(), line);
    }
}

// ---------- avisos ----------

#[derive(Serialize, Deserialize, Clone)]
pub struct Alert {
    pub time: String,
    pub msg: String,
    #[serde(default)]
    pub seen: bool,
}

pub fn alerts(server_dir: &Path) -> Vec<Alert> {
    std::fs::read_to_string(server_dir.join(ALERTS))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_alerts(server_dir: &Path, a: &[Alert]) {
    if let Ok(t) = serde_json::to_string_pretty(a) {
        let _ = std::fs::write(server_dir.join(ALERTS), t);
    }
}

pub fn unseen(server_dir: &Path) -> usize {
    alerts(server_dir).iter().filter(|a| !a.seen).count()
}

pub fn push_alert(server_dir: &Path, msg: &str) {
    let mut a = alerts(server_dir);
    a.insert(0, Alert { time: now(), msg: msg.to_string(), seen: false });
    a.truncate(50);
    save_alerts(server_dir, &a);
}

pub fn mark_seen(server_dir: &Path) {
    let mut a = alerts(server_dir);
    a.iter_mut().for_each(|x| x.seen = true);
    save_alerts(server_dir, &a);
}

pub fn clear_alerts(server_dir: &Path) {
    let _ = std::fs::remove_file(server_dir.join(ALERTS));
}

// ---------- visor ----------

fn kind(rel: &str) -> &'static str {
    let file = rel.rsplit('/').next().unwrap_or(rel);
    if rel.starts_with("crash-reports/") {
        "crash"
    } else if file.starts_with("cubohost") {
        "cubohost"
    } else if file.starts_with("debug") {
        "debug"
    } else {
        "minecraft"
    }
}

fn allowed(rel: &str) -> Option<(&str, &str)> {
    let (folder, file) = rel.split_once('/')?;
    if !util::safe_file_name(file) {
        return None;
    }
    let ok = match folder {
        "logs" => file.ends_with(".log") || file.ends_with(".log.gz"),
        "crash-reports" => file.ends_with(".txt"),
        _ => false,
    };
    ok.then_some((folder, file))
}

pub fn list(server_dir: &Path) -> Vec<Value> {
    let mut out: Vec<(i64, Value)> = vec![];
    for folder in ["logs", "crash-reports"] {
        let Ok(rd) = std::fs::read_dir(server_dir.join(folder)) else { continue };
        for e in rd.flatten() {
            let rel = format!("{folder}/{}", e.file_name().to_string_lossy());
            if allowed(&rel).is_none() {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            let modified = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            out.push((
                modified,
                json!({ "name": rel, "kind": kind(&rel), "size": meta.len(), "modified": modified }),
            ));
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out.into_iter().map(|(_, v)| v).collect()
}

fn path_of(server_dir: &Path, rel: &str) -> Result<PathBuf> {
    let Some((folder, file)) = allowed(rel) else { bail!("Ese archivo no es un log") };
    Ok(server_dir.join(folder).join(file))
}

pub fn read_text(path: &Path) -> Result<String> {
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    if path.extension().is_some_and(|e| e == "gz") {
        flate2::read::GzDecoder::new(f).take(MAX_READ).read_to_end(&mut buf)?;
    } else {
        // Los logs grandes se leen por el final, que es lo interesante.
        let len = f.metadata()?.len();
        let mut f = f;
        if len > MAX_READ {
            use std::io::Seek;
            f.seek(std::io::SeekFrom::Start(len - MAX_READ))?;
        }
        f.read_to_end(&mut buf)?;
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn is_problem(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    l.contains("/warn]")
        || l.contains("/error]")
        || l.contains("/fatal]")
        || l.contains("exception")
        || l.contains("warn:")
        || line.contains('✖')
        || line.contains('⚠')
        || l.contains("no se pudo")
}

/// Devuelve las líneas del archivo (las últimas, o las que coinciden con la búsqueda).
pub fn read(server_dir: &Path, rel: &str, query: &str, problems: bool) -> Result<Value> {
    let path = path_of(server_dir, rel)?;
    if !path.is_file() {
        bail!("Ese log ya no existe");
    }
    let text = read_text(&path)?;
    let q = query.trim().to_lowercase();
    let lines: Vec<String> = text
        .lines()
        .map(util::strip_ansi)
        .filter(|l| q.is_empty() || l.to_lowercase().contains(&q))
        .filter(|l| !problems || is_problem(l))
        .collect();
    let total = lines.len();
    let start = total.saturating_sub(MAX_LINES);
    Ok(json!({
        "name": rel,
        "kind": kind(rel),
        "lines": &lines[start..],
        "total": total,
        "truncated": start > 0,
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn solo_logs_permitidos() {
        assert!(super::allowed("logs/latest.log").is_some());
        assert!(super::allowed("logs/2026-12-20-1.log.gz").is_some());
        assert!(super::allowed("crash-reports/crash-2026.txt").is_some());
        assert!(super::allowed("logs/../server.properties").is_none());
        assert!(super::allowed("world/level.dat").is_none());
        assert!(super::allowed("logs/notas.txt").is_none());
    }
}
