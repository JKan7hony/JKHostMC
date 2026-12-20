//! Buscador de mods y plugins en Modrinth, con instalación de dependencias.

use std::{collections::BTreeMap, sync::Arc};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    runtime::{Server, Status},
    util, AppState,
};

pub const API: &str = "https://api.modrinth.com/v2";

/// Lo instalado desde Modrinth, por proyecto (en `cubohost-mods.json`).
#[derive(Serialize, Deserialize, Clone)]
pub struct Installed {
    pub file: String,
    pub title: String,
    pub version: String,
}

pub type Record = BTreeMap<String, Installed>;

fn record_path(srv: &Server) -> std::path::PathBuf {
    srv.dir.join("cubohost-mods.json")
}

pub fn read_record(srv: &Server) -> Record {
    std::fs::read_to_string(record_path(srv))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn write_record(srv: &Server, r: &Record) -> Result<()> {
    std::fs::write(record_path(srv), serde_json::to_string_pretty(r)?)?;
    Ok(())
}

/// Olvida un archivo borrado a mano desde el panel.
pub fn forget_file(srv: &Server, file: &str) {
    let mut r = read_record(srv);
    let before = r.len();
    r.retain(|_, v| v.file != file);
    if r.len() != before {
        let _ = write_record(srv, &r);
    }
}

/// Carpeta, tipo de proyecto y loaders de Modrinth según el servidor.
pub fn target(loader: &str) -> Result<(&'static str, &'static str, &'static [&'static str])> {
    Ok(match loader {
        "fabric" => ("mods", "mod", &["fabric"]),
        "forge" => ("mods", "mod", &["forge"]),
        "neoforge" => ("mods", "mod", &["neoforge"]),
        "paper" => ("plugins", "plugin", &["paper", "spigot", "bukkit"]),
        _ => bail!("Los servidores Vanilla no admiten mods"),
    })
}

fn installed_here(srv: &Server, folder: &str, r: &Record, pid: &str) -> bool {
    r.get(pid)
        .map(|i| srv.dir.join(folder).join(&i.file).exists())
        .unwrap_or(false)
}

pub async fn search(app: &AppState, srv: &Arc<Server>, query: &str, offset: u32) -> Result<Value> {
    let m = srv.meta();
    let (folder, ptype, loaders) = target(&m.loader)?;
    let cats: Vec<String> = loaders.iter().map(|l| format!("categories:{l}")).collect();
    let facets = json!([
        [format!("project_type:{ptype}")],
        cats,
        [format!("versions:{}", m.mc)],
        ["server_side:required", "server_side:optional"],
    ]);
    let index = if query.trim().is_empty() { "downloads" } else { "relevance" };
    let url = reqwest::Url::parse_with_params(
        &format!("{API}/search"),
        &[
            ("query", query.trim().to_string()),
            ("facets", facets.to_string()),
            ("index", index.to_string()),
            ("limit", "20".to_string()),
            ("offset", offset.to_string()),
        ],
    )?;
    let v = app.cache.json(&app.http, url.as_str()).await?;
    let record = read_record(srv);
    let hits: Vec<Value> = v["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|h| {
            let pid = h["project_id"].as_str().unwrap_or("").to_string();
            json!({
                "id": pid,
                "slug": h["slug"],
                "title": h["title"],
                "description": h["description"],
                "author": h["author"],
                "icon": h["icon_url"],
                "downloads": h["downloads"],
                "client_side": h["client_side"],
                "installed": installed_here(srv, folder, &record, &pid),
            })
        })
        .collect();
    Ok(json!({ "hits": hits, "total": v["total_hits"] }))
}

/// Instala un proyecto y sus dependencias obligatorias. Devuelve los nombres instalados.
pub async fn install(app: &AppState, srv: &Arc<Server>, project: &str) -> Result<Vec<String>> {
    let m = srv.meta();
    let (folder, _, loaders) = target(&m.loader)?;
    std::fs::create_dir_all(srv.dir.join(folder))?;
    let mut record = read_record(srv);
    let mut done = Vec::new();
    let mut pending = vec![(project.to_string(), 0u8)];
    while let Some((pid, depth)) = pending.pop() {
        if installed_here(srv, folder, &record, &pid) || depth > 4 {
            continue;
        }
        let proj = app.cache.json(&app.http, &format!("{API}/project/{pid}")).await?;
        let title = proj["title"].as_str().unwrap_or(&pid).to_string();
        // Lo que se pidió por slug queda guardado con su id real.
        let real_id = proj["id"].as_str().unwrap_or(&pid).to_string();
        if real_id != pid && installed_here(srv, folder, &record, &real_id) {
            continue;
        }
        let url = reqwest::Url::parse_with_params(
            &format!("{API}/project/{real_id}/version"),
            &[
                ("loaders", json!(loaders).to_string()),
                ("game_versions", json!([m.mc]).to_string()),
            ],
        )?;
        let versions = app.cache.json(&app.http, url.as_str()).await?;
        let list = versions.as_array().cloned().unwrap_or_default();
        let ver = list
            .iter()
            .find(|v| v["version_type"] == "release")
            .or(list.first())
            .ok_or_else(|| {
                anyhow!(
                    "«{title}» no tiene versión para {} {}",
                    crate::install::loader_name(&m.loader),
                    m.mc
                )
            })?
            .clone();
        let files = ver["files"].as_array().context("versión sin archivos")?;
        let file = files
            .iter()
            .find(|f| f["primary"] == true)
            .or(files.first())
            .context("versión sin archivos")?;
        let name = file["filename"].as_str().context("archivo sin nombre")?.to_string();
        if !util::safe_file_name(&name) {
            bail!("Nombre de archivo no válido: {name}");
        }
        let dl = file["url"].as_str().context("archivo sin enlace")?;
        let dest = srv.dir.join(folder).join(&name);
        if dest.exists() {
            // Ya estaba (por ejemplo, subido a mano): solo se anota.
            srv.log(format!("[JKHostMC] Modrinth: {title} ya estaba en la carpeta."));
        } else {
            srv.log(format!("[JKHostMC] Modrinth: instalando {title}…"));
            util::download(&app.http, dl, &dest, &|s| srv.log(s)).await?;
        }
        record.insert(
            real_id.clone(),
            Installed {
                file: name,
                title: title.clone(),
                version: ver["version_number"].as_str().unwrap_or("").to_string(),
            },
        );
        write_record(srv, &record)?;
        done.push(title);

        for dep in ver["dependencies"].as_array().cloned().unwrap_or_default() {
            if dep["dependency_type"] != "required" {
                continue;
            }
            let dep_pid = match dep["project_id"].as_str() {
                Some(p) => p.to_string(),
                None => match dep["version_id"].as_str() {
                    Some(vid) => {
                        let v = app.cache.json(&app.http, &format!("{API}/version/{vid}")).await?;
                        v["project_id"].as_str().unwrap_or_default().to_string()
                    }
                    None => continue,
                },
            };
            if !dep_pid.is_empty() {
                pending.push((dep_pid, depth + 1));
            }
        }
    }
    Ok(done)
}

// ---------- actualizaciones ----------

pub fn sha1_file(path: &std::path::Path) -> Result<String> {
    use sha1::Digest;
    let mut h = sha1::Sha1::new();
    let mut f = std::fs::File::open(path)?;
    std::io::copy(&mut f, &mut h)?;
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Archivos .jar de la carpeta de mods/plugins con su SHA-1.
pub fn jars(srv: &Server, folder: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(srv.dir.join(folder)) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.to_ascii_lowercase().ends_with(".jar") {
                if let Ok(h) = sha1_file(&e.path()) {
                    out.push((name, h));
                }
            }
        }
    }
    out
}

fn primary_file(ver: &Value) -> Option<&Value> {
    let files = ver["files"].as_array()?;
    files.iter().find(|f| f["primary"] == true).or(files.first())
}

/// Busca versiones nuevas de todos los .jar (también los subidos a mano, si están en Modrinth).
pub async fn check_updates(app: &AppState, srv: &Arc<Server>) -> Result<Value> {
    let m = srv.meta();
    let (folder, _, loaders) = target(&m.loader)?;
    let jars = {
        let s = srv.clone();
        let f = folder.to_string();
        tokio::task::spawn_blocking(move || jars(&s, &f)).await?
    };
    if jars.is_empty() {
        return Ok(json!({ "updates": [], "checked": 0, "unknown": 0 }));
    }
    let hashes: Vec<&String> = jars.iter().map(|(_, h)| h).collect();
    let latest: Value = app
        .http
        .post(format!("{API}/version_files/update"))
        .json(&json!({ "hashes": hashes, "algorithm": "sha1", "loaders": loaders, "game_versions": [m.mc] }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let current: Value = app
        .http
        .post(format!("{API}/version_files"))
        .json(&json!({ "hashes": hashes, "algorithm": "sha1" }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut updates = vec![];
    let mut known = 0;
    let mut pids = vec![];
    for (file, hash) in &jars {
        let Some(new) = latest.get(hash) else { continue };
        known += 1;
        let Some(pf) = primary_file(new) else { continue };
        if pf["hashes"]["sha1"].as_str() == Some(hash.as_str()) {
            continue;
        }
        let pid = new["project_id"].as_str().unwrap_or("").to_string();
        pids.push(pid.clone());
        updates.push(json!({
            "file": file,
            "project": pid,
            "current": current[hash]["version_number"],
            "new": new["version_number"],
            "version_id": new["id"],
        }));
    }
    // Nombres bonitos de los proyectos.
    if !pids.is_empty() {
        let url = reqwest::Url::parse_with_params(&format!("{API}/projects"), &[("ids", json!(pids).to_string())])?;
        if let Ok(projects) = app.cache.json(&app.http, url.as_str()).await {
            for u in updates.iter_mut() {
                if let Some(p) = projects.as_array().and_then(|a| a.iter().find(|p| p["id"] == u["project"])) {
                    u["title"] = p["title"].clone();
                    u["icon"] = p["icon_url"].clone();
                }
            }
        }
    }
    Ok(json!({ "updates": updates, "checked": jars.len(), "unknown": jars.len() - known }))
}

/// Sustituye un .jar por la versión indicada y añade lo que la nueva versión necesite.
pub async fn apply_update(app: &AppState, srv: &Arc<Server>, file: &str, version_id: &str) -> Result<String> {
    // "Installing" es el cambio de versión, que actualiza los mods con el servidor apagado.
    if !matches!(srv.status(), Status::Stopped | Status::Installing) {
        bail!("Detén el servidor antes de actualizar: Windows no deja cambiar los mods mientras están en uso");
    }
    if !util::safe_file_name(file) || !version_id.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!("Datos no válidos");
    }
    let m = srv.meta();
    let (folder, _, _) = target(&m.loader)?;
    let old = srv.dir.join(folder).join(file);
    if !old.is_file() {
        bail!("Ese archivo ya no está en la carpeta");
    }
    let ver = app.cache.json(&app.http, &format!("{API}/version/{version_id}")).await?;
    let pf = primary_file(&ver).context("versión sin archivos")?;
    let name = pf["filename"].as_str().context("archivo sin nombre")?.to_string();
    if !util::safe_file_name(&name) {
        bail!("Nombre de archivo no válido: {name}");
    }
    let tmp = srv.dir.join(folder).join(format!("{name}.part"));
    util::download(&app.http, pf["url"].as_str().context("sin enlace")?, &tmp, &|s| srv.log(s)).await?;
    if let Some(expect) = pf["hashes"]["sha1"].as_str() {
        if sha1_file(&tmp)? != expect {
            let _ = std::fs::remove_file(&tmp);
            bail!("La descarga de {name} llegó dañada; prueba otra vez");
        }
    }
    std::fs::remove_file(&old)?;
    std::fs::rename(&tmp, srv.dir.join(folder).join(&name))?;
    let pid = ver["project_id"].as_str().unwrap_or("").to_string();
    let mut record = read_record(srv);
    let title = record.get(&pid).map(|i| i.title.clone()).unwrap_or_else(|| name.clone());
    record.insert(
        pid,
        Installed { file: name.clone(), title: title.clone(), version: ver["version_number"].as_str().unwrap_or("").into() },
    );
    write_record(srv, &record)?;
    srv.log(format!("[JKHostMC] Actualizado {title}: {file} → {name}"));
    // Dependencias nuevas que pida esta versión.
    for dep in ver["dependencies"].as_array().cloned().unwrap_or_default() {
        if dep["dependency_type"] == "required" {
            if let Some(p) = dep["project_id"].as_str() {
                if let Err(e) = install(app, srv, p).await {
                    srv.log(format!("[JKHostMC] No se pudo añadir una dependencia: {e:#}"));
                }
            }
        }
    }
    Ok(title)
}
