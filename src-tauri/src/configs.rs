//! Editor de archivos de configuración de mods y plugins, con copia antes de guardar.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::{runtime::Server, worlds};

const EXT: &[&str] = &["toml", "json", "json5", "yml", "yaml", "properties", "cfg", "conf", "txt", "ini", "snbt"];
const MAX: u64 = 2 * 1024 * 1024;
const BACKUPS: &str = "cubohost-config-copias";
const KEEP: usize = 10;

/// Carpetas donde los mods guardan su configuración.
fn roots(srv: &Server) -> Vec<String> {
    let mut r = vec!["config".to_string(), "defaultconfigs".to_string(), format!("{}/serverconfig", worlds::active(srv))];
    if srv.meta().loader == "paper" {
        r.push("plugins".into());
    }
    r
}

fn ext_ok(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| EXT.contains(&e.to_ascii_lowercase().as_str()))
}

/// Comprueba que la ruta está dentro de una carpeta de configuración.
fn resolve(srv: &Server, rel: &str) -> Result<PathBuf> {
    let rel = rel.replace('\\', "/");
    if rel.split('/').any(|p| p.is_empty() || p == ".." || p == "." || p.contains(':')) {
        bail!("Ruta no válida");
    }
    if !roots(srv).iter().any(|r| rel.starts_with(&format!("{r}/"))) {
        bail!("Solo se pueden editar archivos de configuración");
    }
    let p = srv.dir.join(&rel);
    if !ext_ok(&p) {
        bail!("Ese tipo de archivo no se puede editar aquí");
    }
    Ok(p)
}

fn walk(base: &Path, dir: &Path, depth: u32, out: &mut Vec<Value>) {
    if depth > 6 || out.len() > 2000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() {
            walk(base, &p, depth + 1, out);
        } else if ext_ok(&p) && md.len() <= MAX {
            let rel = p.strip_prefix(base).unwrap_or(&p).to_string_lossy().replace('\\', "/");
            let modified = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64);
            out.push(json!({ "path": rel, "size": md.len(), "modified": modified }));
        }
    }
}

pub fn list(srv: &Server) -> Value {
    let mut files = vec![];
    for r in roots(srv) {
        walk(&srv.dir, &srv.dir.join(&r), 0, &mut files);
    }
    files.sort_by(|a, b| a["path"].as_str().unwrap_or("").to_lowercase().cmp(&b["path"].as_str().unwrap_or("").to_lowercase()));
    json!({ "files": files })
}

pub fn read(srv: &Server, rel: &str) -> Result<Value> {
    let p = resolve(srv, rel)?;
    let bytes = std::fs::read(&p).context("No se pudo leer el archivo")?;
    if bytes.len() as u64 > MAX {
        bail!("El archivo es demasiado grande para editarlo aquí");
    }
    let text = String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("Este archivo no es de texto"))?;
    Ok(json!({ "path": rel, "content": text, "backups": backups(srv, rel) }))
}

fn backup_key(rel: &str) -> String {
    rel.replace(['/', '\\'], "__")
}

pub fn backups(srv: &Server, rel: &str) -> Vec<Value> {
    let key = backup_key(rel);
    let mut v: Vec<(String, i64)> = std::fs::read_dir(srv.dir.join(BACKUPS))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    let ts = n.strip_prefix(&format!("{key}."))?.parse::<i64>().ok()?;
                    Some((n, ts))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v.into_iter().map(|(n, t)| json!({ "name": n, "time": t })).collect()
}

/// Error de sintaxis (si se puede comprobar), con línea.
pub fn check(rel: &str, content: &str) -> Option<String> {
    let content = content.trim_start_matches('﻿');
    let ext = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "json" => serde_json::from_str::<Value>(content).err().map(|e| format!("JSON no válido en la línea {}, columna {}: {e}", e.line(), e.column())),
        "toml" => content.parse::<toml::Table>().err().map(|e| {
            let line = e.span().map(|s| content[..s.start.min(content.len())].matches('\n').count() + 1);
            format!("TOML no válido{}: {}", line.map(|l| format!(" en la línea {l}")).unwrap_or_default(), e.message())
        }),
        _ => None,
    }
}

pub fn write(srv: &Server, rel: &str, content: &str, force: bool) -> Result<String> {
    let p = resolve(srv, rel)?;
    if content.len() as u64 > MAX {
        bail!("Demasiado grande");
    }
    if !force {
        if let Some(e) = check(rel, content) {
            bail!("{e}");
        }
    }
    if let Ok(old) = std::fs::read(&p) {
        if old == content.as_bytes() {
            return Ok("No había cambios.".into());
        }
        let dir = srv.dir.join(BACKUPS);
        std::fs::create_dir_all(&dir)?;
        let ts = chrono::Local::now().timestamp_millis();
        std::fs::write(dir.join(format!("{}.{ts}", backup_key(rel))), old)?;
        for old in backups(srv, rel).iter().skip(KEEP) {
            if let Some(n) = old["name"].as_str() {
                let _ = std::fs::remove_file(dir.join(n));
            }
        }
    }
    std::fs::write(&p, content)?;
    srv.log(format!("[JKHostMC] Configuración guardada: {rel}"));
    Ok(if srv.status() == crate::runtime::Status::Stopped {
        "Guardado.".into()
    } else {
        "Guardado. Reinicia el servidor para que el mod lo lea.".into()
    })
}

pub fn restore(srv: &Server, rel: &str, name: &str) -> Result<String> {
    resolve(srv, rel)?;
    if !name.starts_with(&format!("{}.", backup_key(rel))) || name.contains(['/', '\\']) {
        bail!("Copia no válida");
    }
    let content = std::fs::read_to_string(srv.dir.join(BACKUPS).join(name)).context("Esa copia ya no está")?;
    write(srv, rel, &content, true)
}

#[cfg(test)]
mod tests {
    use super::check;
    #[test]
    fn sintaxis() {
        assert!(check("config/a.json", "{\"a\": 1}").is_none());
        assert!(check("config/a.json", "{\"a\": }").unwrap().contains("línea 1"));
        assert!(check("config/a.toml", "x = 1\n[y]\nz = true").is_none());
        assert!(check("config/a.toml", "x = 1\ny = = 2").unwrap().contains("línea 2"));
        assert!(check("config/a.yml", "lo: que sea").is_none());
    }
}
