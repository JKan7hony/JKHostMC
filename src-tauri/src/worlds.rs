//! Mundos de cada servidor: ver los que hay, cambiar de mundo, crear uno nuevo con semilla,
//! importar un .zip o un mundo de un jugador, y duplicar el servidor entero.

use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::{props, runtime::{Server, Status}};

/// Nombre del mundo activo (level-name de server.properties).
pub fn active(srv: &Server) -> String {
    props::read(&srv.dir.join("server.properties"))
        .get("level-name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "world".into())
}

/// Nombre de carpeta válido para un mundo.
pub fn valid_name(n: &str) -> bool {
    let n = n.trim();
    !n.is_empty()
        && n.len() <= 48
        && n.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == ' ')
        && !matches!(n.to_ascii_lowercase().as_str(), "logs" | "mods" | "plugins" | "config" | "libraries" | "crash-reports" | "versions" | "cache")
}

pub fn dir_size(p: &Path) -> u64 {
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => total += dir_size(&e.path()),
                Ok(_) => total += e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

fn modified(p: &Path) -> Option<i64> {
    let t = std::fs::metadata(p.join("level.dat")).and_then(|m| m.modified()).ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64)
}

/// Mundos guardados en la carpeta del servidor.
pub fn list(srv: &Server) -> Value {
    let act = active(srv);
    let mut names: Vec<String> = std::fs::read_dir(&srv.dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().join("level.dat").is_file())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    // world_nether y world_the_end (Paper) son parte de "world", no mundos aparte.
    let all = names.clone();
    names.retain(|n| {
        !all.iter().any(|b| b != n && (*n == format!("{b}_nether") || *n == format!("{b}_the_end")))
    });
    let mut out: Vec<Value> = names
        .iter()
        .map(|n| {
            let mut size = dir_size(&srv.dir.join(n));
            for extra in ["_nether", "_the_end"] {
                size += dir_size(&srv.dir.join(format!("{n}{extra}")));
            }
            json!({ "name": n, "active": *n == act, "size_mb": (size as f64 / 1_048_576.0 * 10.0).round() / 10.0, "modified": modified(&srv.dir.join(n)), "exists": true })
        })
        .collect();
    if !names.contains(&act) {
        out.push(json!({ "name": act, "active": true, "size_mb": 0.0, "modified": null, "exists": false }));
    }
    out.sort_by(|a, b| b["active"].as_bool().cmp(&a["active"].as_bool()).then(a["name"].as_str().cmp(&b["name"].as_str())));
    let seed = props::read(&srv.dir.join("server.properties")).get("level-seed").cloned().unwrap_or_default();
    json!({ "worlds": out, "active": act, "seed": seed, "saves": single_player_saves() })
}

fn need_stopped(srv: &Server) -> Result<()> {
    if srv.status() != Status::Stopped {
        bail!("Detén el servidor antes de cambiar de mundo");
    }
    Ok(())
}

fn set_props(srv: &Server, kv: &[(&str, &str)]) -> Result<()> {
    let ch: BTreeMap<String, String> = kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    props::update(&srv.dir.join("server.properties"), &ch)
}

pub fn switch(srv: &Server, name: &str) -> Result<()> {
    need_stopped(srv)?;
    if !valid_name(name) || !srv.dir.join(name).join("level.dat").is_file() {
        bail!("Ese mundo no existe");
    }
    set_props(srv, &[("level-name", name)])?;
    srv.log(format!("[JKHostMC] Mundo activo: {name}"));
    Ok(())
}

/// Tipo de mundo en el formato de cada versión.
fn level_type(mc: &str, kind: &str) -> &'static str {
    let parts: Vec<u32> = mc.split(['.', '-', ' ']).filter_map(|p| p.parse().ok()).collect();
    let modern = match parts.as_slice() {
        [1, minor, ..] => *minor >= 19,
        [major, ..] => *major > 1,
        _ => true,
    };
    match (kind, modern) {
        ("flat", true) => "minecraft:flat",
        ("flat", false) => "flat",
        ("amplified", true) => "minecraft:amplified",
        ("amplified", false) => "amplified",
        ("large_biomes", true) => "minecraft:large_biomes",
        ("large_biomes", false) => "largeBiomes",
        (_, true) => "minecraft:normal",
        (_, false) => "default",
    }
}

/// Prepara un mundo nuevo: se genera la próxima vez que se encienda el servidor.
pub fn create(srv: &Server, name: &str, seed: &str, kind: &str) -> Result<()> {
    need_stopped(srv)?;
    let name = name.trim();
    if !valid_name(name) {
        bail!("Usa solo letras, números, espacios, guiones o guiones bajos en el nombre del mundo");
    }
    if srv.dir.join(name).exists() {
        bail!("Ya hay un mundo con ese nombre");
    }
    let seed = seed.trim();
    if seed.len() > 64 || seed.contains(['\n', '\r']) {
        bail!("Semilla no válida");
    }
    let lt = level_type(&srv.meta().mc, kind);
    set_props(srv, &[("level-name", name), ("level-seed", seed), ("level-type", lt)])?;
    srv.log(format!(
        "[JKHostMC] Mundo nuevo «{name}»{} preparado: se generará al iniciar el servidor.",
        if seed.is_empty() { String::new() } else { format!(" con semilla {seed}") }
    ));
    Ok(())
}

pub fn delete(srv: &Server, name: &str) -> Result<()> {
    need_stopped(srv)?;
    if !valid_name(name) || !srv.dir.join(name).join("level.dat").is_file() {
        bail!("Ese mundo no existe");
    }
    if active(srv) == name {
        bail!("No puedes borrar el mundo activo: cambia antes a otro");
    }
    for d in [name.to_string(), format!("{name}_nether"), format!("{name}_the_end")] {
        let p = srv.dir.join(&d);
        if p.is_dir() {
            std::fs::remove_dir_all(&p)?;
        }
    }
    srv.log(format!("[JKHostMC] Mundo «{name}» borrado."));
    Ok(())
}

fn free_name(srv: &Server, base: &str) -> String {
    let mut base: String = base.chars().filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ' ')).collect();
    base = base.trim().chars().take(40).collect();
    if !valid_name(&base) {
        base = "mundo".into();
    }
    let mut n = base.clone();
    let mut i = 2;
    while srv.dir.join(&n).exists() {
        n = format!("{base} {i}");
        i += 1;
    }
    n
}

/// Importa un .zip con un mundo (level.dat en la raíz o dentro de una carpeta).
pub fn import_zip(srv: &Server, zip_path: &Path, name: &str, activate: bool) -> Result<String> {
    need_stopped(srv)?;
    let f = std::fs::File::open(zip_path)?;
    let mut z = zip::ZipArchive::new(f).context("El archivo no es un .zip válido")?;
    // Carpeta del zip que contiene level.dat (la menos profunda).
    let mut prefix: Option<String> = None;
    for i in 0..z.len() {
        let e = z.by_index(i)?;
        let n = e.name().replace('\\', "/");
        if n == "level.dat" || n.ends_with("/level.dat") {
            let p = n.trim_end_matches("level.dat").to_string();
            if prefix.as_ref().map_or(true, |old| p.len() < old.len()) {
                prefix = Some(p);
            }
        }
    }
    let prefix = prefix.context("No hay ningún mundo de Minecraft en ese .zip (falta level.dat)")?;
    let fallback = prefix.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
    let target_name = free_name(srv, if name.trim().is_empty() { &fallback } else { name });
    let dest = srv.dir.join(&target_name);
    std::fs::create_dir_all(&dest)?;
    let result = (|| -> Result<()> {
        for i in 0..z.len() {
            let mut e = z.by_index(i)?;
            let n = e.name().replace('\\', "/");
            let Some(rel) = n.strip_prefix(&prefix) else { continue };
            if rel.is_empty() || rel.ends_with("session.lock") {
                continue;
            }
            let Some(safe) = e.enclosed_name() else { continue };
            let _ = safe;
            if rel.split('/').any(|p| p == ".." || p.contains(':')) {
                continue;
            }
            let out = dest.join(rel);
            if e.is_dir() {
                std::fs::create_dir_all(&out)?;
            } else {
                if let Some(p) = out.parent() {
                    std::fs::create_dir_all(p)?;
                }
                let mut buf = vec![];
                e.read_to_end(&mut buf)?;
                std::fs::write(&out, buf)?;
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&dest);
        return Err(e);
    }
    if activate {
        set_props(srv, &[("level-name", &target_name)])?;
    }
    srv.log(format!("[JKHostMC] Mundo importado como «{target_name}»."));
    Ok(target_name)
}

/// Mundos de un jugador del Minecraft de este PC (.minecraft/saves).
fn saves_dir() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join(".minecraft").join("saves"))
}

pub fn single_player_saves() -> Vec<Value> {
    let Some(dir) = saves_dir() else { return vec![] };
    let mut v: Vec<(i64, Value)> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().join("level.dat").is_file())
                .map(|e| {
                    let m = modified(&e.path()).unwrap_or(0);
                    (m, json!({ "folder": e.file_name().to_string_lossy(), "modified": m }))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().map(|(_, j)| j).take(30).collect()
}

pub fn copy_dir(from: &Path, to: &Path, skip: &dyn Fn(&Path) -> bool) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let p = e.path();
        if skip(&p) {
            continue;
        }
        let t = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&p, &t, skip)?;
        } else {
            std::fs::copy(&p, &t)?;
        }
    }
    Ok(())
}

pub fn import_save(srv: &Server, folder: &str, activate: bool) -> Result<String> {
    need_stopped(srv)?;
    if folder.contains(['/', '\\']) || folder.contains("..") || folder.is_empty() {
        bail!("Mundo no válido");
    }
    let src = saves_dir().context("No se encontró Minecraft en este PC")?.join(folder);
    if !src.join("level.dat").is_file() {
        bail!("Ese mundo ya no está");
    }
    let target_name = free_name(srv, folder);
    let dest = srv.dir.join(&target_name);
    if let Err(e) = copy_dir(&src, &dest, &|p| p.file_name().is_some_and(|n| n == "session.lock")) {
        let _ = std::fs::remove_dir_all(&dest);
        return Err(e);
    }
    if activate {
        set_props(srv, &[("level-name", &target_name)])?;
    }
    srv.log(format!("[JKHostMC] Mundo de un jugador «{folder}» importado como «{target_name}»."));
    Ok(target_name)
}

/// Copia la carpeta de un servidor para duplicarlo (sin logs ni avisos).
pub fn duplicate_files(from: &Arc<Server>, to: &Path) -> Result<()> {
    let base = from.dir.clone();
    copy_dir(&base, to, &|p| {
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let top = p.parent() == Some(base.as_path());
        (top && matches!(name.as_str(), "logs" | "crash-reports" | "cubohost-alerts.json" | "cubohost.json"))
            || name == "session.lock"
            || name.ends_with(".part")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nombres_y_tipos() {
        assert!(valid_name("Mi mundo_2"));
        assert!(!valid_name("../x"));
        assert!(!valid_name("mods"));
        assert_eq!(level_type("1.21.11", "flat"), "minecraft:flat");
        assert_eq!(level_type("1.16.5", "large_biomes"), "largeBiomes");
        assert_eq!(level_type("26.1", "normal"), "minecraft:normal");
    }
}
