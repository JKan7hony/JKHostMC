//! Paquetes de datos (datapacks) del mundo y paquete de recursos del servidor.

use std::{collections::BTreeMap, io::Read, sync::Arc};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::{modrinth::API, props, runtime::Server, util, worlds, AppState};

fn datapacks_dir(srv: &Server) -> std::path::PathBuf {
    srv.dir.join(worlds::active(srv)).join("datapacks")
}

/// Busca en Modrinth paquetes de datos o de recursos para la versión del servidor.
pub async fn search(app: &AppState, srv: &Arc<Server>, kind: &str, query: &str, offset: u32) -> Result<Value> {
    let mc = srv.meta().mc;
    let ptype = match kind {
        "datapack" => "datapack",
        "resourcepack" => "resourcepack",
        _ => bail!("Tipo desconocido"),
    };
    let facets = json!([[format!("project_type:{ptype}")], [format!("versions:{mc}")]]);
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
    let installed = list_datapacks(srv);
    let current = props::read(&srv.dir.join("server.properties")).get("resource-pack").cloned().unwrap_or_default();
    let hits: Vec<Value> = v["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|h| {
            let slug = h["slug"].as_str().unwrap_or("").to_string();
            let is_in = if kind == "datapack" {
                installed.iter().any(|d| d["project"].as_str() == h["project_id"].as_str())
            } else {
                !current.is_empty() && h["project_id"].as_str().is_some_and(|p| current.contains(&format!("/data/{p}/")))
            };
            json!({
                "id": h["project_id"], "slug": slug, "title": h["title"], "description": h["description"],
                "author": h["author"], "icon": h["icon_url"], "downloads": h["downloads"], "installed": is_in,
                "worldgen": h["categories"].as_array().is_some_and(|c| c.iter().any(|x| x == "worldgen")),
            })
        })
        .collect();
    Ok(json!({ "hits": hits, "total": v["total_hits"] }))
}

/// Versión más adecuada de un proyecto para el Minecraft del servidor: (versión, archivo).
async fn pick_file(app: &AppState, srv: &Server, project: &str, loader: &str) -> Result<(Value, Value, String)> {
    let mc = srv.meta().mc;
    let proj = app.cache.json(&app.http, &format!("{API}/project/{project}")).await?;
    let title = proj["title"].as_str().unwrap_or(project).to_string();
    let url = reqwest::Url::parse_with_params(
        &format!("{API}/project/{project}/version"),
        &[("loaders", json!([loader]).to_string()), ("game_versions", json!([mc]).to_string())],
    )?;
    let list = app.cache.json(&app.http, url.as_str()).await?.as_array().cloned().unwrap_or_default();
    let ver = list
        .iter()
        .find(|v| v["version_type"] == "release")
        .or(list.first())
        .cloned()
        .with_context(|| format!("«{title}» no tiene versión para Minecraft {mc}"))?;
    let files = ver["files"].as_array().cloned().unwrap_or_default();
    let file = files
        .iter()
        .find(|f| f["primary"] == true && f["filename"].as_str().is_some_and(|n| n.ends_with(".zip")))
        .or(files.iter().find(|f| f["filename"].as_str().is_some_and(|n| n.ends_with(".zip"))))
        .cloned()
        .with_context(|| format!("«{title}» no tiene un archivo .zip"))?;
    Ok((ver, file, title))
}

// ---------- paquetes de datos ----------

const RECORD: &str = "cubohost-datapacks.json";

fn record(srv: &Server) -> BTreeMap<String, Value> {
    std::fs::read_to_string(srv.dir.join(RECORD)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Nombre del pack según su pack.mcmeta (si se puede leer).
fn pack_description(path: &std::path::Path) -> Option<String> {
    let text = if path.is_dir() {
        std::fs::read_to_string(path.join("pack.mcmeta")).ok()?
    } else {
        let mut z = zip::ZipArchive::new(std::fs::File::open(path).ok()?).ok()?;
        let mut e = z.by_name("pack.mcmeta").ok()?;
        let mut s = String::new();
        e.read_to_string(&mut s).ok()?;
        s
    };
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let d = &v["pack"]["description"];
    let s = match d {
        Value::String(s) => s.clone(),
        Value::Object(_) => d["text"].as_str().unwrap_or("").to_string(),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x["text"].as_str().unwrap_or("").to_string())).collect(),
        _ => String::new(),
    };
    // Quita los códigos de color (§a, §l…).
    let mut out = String::new();
    let mut skip = false;
    for c in s.chars() {
        if skip {
            skip = false;
        } else if c == '§' {
            skip = true;
        } else {
            out.push(c);
        }
    }
    Some(out.trim().to_string()).filter(|s| !s.is_empty())
}

/// Clave del registro: mundo/archivo (cada mundo tiene sus paquetes).
fn key(srv: &Server, name: &str) -> String {
    format!("{}/{name}", worlds::active(srv))
}

pub fn list_datapacks(srv: &Server) -> Vec<Value> {
    let rec = record(srv);
    let mut v: Vec<Value> = std::fs::read_dir(datapacks_dir(srv))
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    let p = e.path();
                    (p.is_dir() && p.join("pack.mcmeta").exists()) || p.extension().is_some_and(|x| x == "zip")
                })
                .map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let r = rec.get(&key(srv, &name)).or_else(|| rec.get(&name));
                    json!({
                        "name": name,
                        "title": r.and_then(|r| r["title"].as_str()).map(String::from).unwrap_or_else(|| name.trim_end_matches(".zip").to_string()),
                        "project": r.and_then(|r| r["project"].as_str()),
                        "description": pack_description(&e.path()),
                        "folder": e.path().is_dir(),
                        "size": if e.path().is_dir() { worlds::dir_size(&e.path()) } else { e.metadata().map(|m| m.len()).unwrap_or(0) },
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a["title"].as_str().unwrap_or("").to_lowercase().cmp(&b["title"].as_str().unwrap_or("").to_lowercase()));
    v
}

pub async fn install_datapack(app: &AppState, srv: &Arc<Server>, project: &str) -> Result<String> {
    let (ver, file, title) = pick_file(app, srv, project, "datapack").await?;
    let name = file["filename"].as_str().context("archivo sin nombre")?.to_string();
    if !util::safe_file_name(&name) {
        bail!("Nombre de archivo no válido: {name}");
    }
    let dir = datapacks_dir(srv);
    std::fs::create_dir_all(&dir)?;
    srv.log(format!("[JKHostMC] Modrinth: instalando el paquete de datos {title}…"));
    util::download(&app.http, file["url"].as_str().context("sin enlace")?, &dir.join(&name), &|s| srv.log(s)).await?;
    let mut rec = record(srv);
    // Si había otra versión del mismo paquete, se quita (dos a la vez chocan).
    let prefix = key(srv, "");
    let old: Vec<String> = rec
        .iter()
        .filter(|(k, r)| k.starts_with(&prefix) && **k != key(srv, &name) && r["project"] == ver["project_id"])
        .map(|(k, _)| k.clone())
        .collect();
    for k in old {
        let n = &k[prefix.len()..];
        let _ = std::fs::remove_file(dir.join(n));
        rec.remove(&k);
        srv.log(format!("[JKHostMC] Quitada la versión anterior: {n}"));
    }
    rec.insert(key(srv, &name), json!({ "project": ver["project_id"], "title": title, "version": ver["version_number"] }));
    std::fs::write(srv.dir.join(RECORD), serde_json::to_string_pretty(&rec)?)?;
    Ok(title)
}

/// Sube un .zip de paquete de datos (comprueba que tenga pack.mcmeta).
pub fn add_datapack_zip(srv: &Server, name: &str, bytes: &[u8]) -> Result<()> {
    if !util::safe_file_name(name) || !name.to_lowercase().ends_with(".zip") {
        bail!("Tiene que ser un archivo .zip");
    }
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).context("El archivo no es un .zip válido")?;
    let names: Vec<String> = (0..z.len()).filter_map(|i| z.by_index_raw(i).ok().map(|e| e.name().replace('\\', "/"))).collect();
    if names.iter().any(|n| n.ends_with(".class") || n == "fabric.mod.json" || n == "META-INF/mods.toml") {
        bail!("Eso es un mod, no un paquete de datos: súbelo en la pestaña Mods.");
    }
    // El pack puede estar en la raíz o dentro de una carpeta (lo normal al comprimir la carpeta).
    let prefix = if names.iter().any(|n| n == "pack.mcmeta") {
        String::new()
    } else {
        match names.iter().filter_map(|n| n.strip_suffix("pack.mcmeta").filter(|p| p.matches('/').count() == 1)).next() {
            Some(p) => p.to_string(),
            None => bail!("Ese .zip no es un paquete de datos: no tiene el archivo pack.mcmeta."),
        }
    };
    let has = |dir: &str| names.iter().any(|n| n.starts_with(&format!("{prefix}{dir}/")));
    if !has("data") {
        if has("assets") {
            bail!("Eso es un paquete de recursos (texturas o sonidos), no de datos. Ponlo en «Paquete de recursos del servidor».");
        }
        bail!("Ese paquete no tiene la carpeta data: no añadiría nada al mundo.");
    }
    let dir = datapacks_dir(srv);
    std::fs::create_dir_all(&dir)?;
    if prefix.is_empty() {
        std::fs::write(dir.join(name), bytes)?;
        srv.log(format!("[JKHostMC] Paquete de datos añadido: {name}"));
        return Ok(());
    }
    // Se guarda como carpeta, sin la carpeta de más.
    let folder = prefix.trim_end_matches('/').to_string();
    if !util::safe_file_name(&folder) {
        bail!("El nombre de la carpeta del paquete no es válido");
    }
    let dest = dir.join(&folder);
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
    }
    for i in 0..z.len() {
        let mut e = z.by_index(i)?;
        let Some(rel) = e.enclosed_name() else { continue };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let Some(inner) = rel.strip_prefix(&prefix) else { continue };
        if inner.is_empty() || e.is_dir() {
            continue;
        }
        let out = dest.join(inner);
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = std::fs::File::create(&out)?;
        std::io::copy(&mut e, &mut f)?;
    }
    srv.log(format!("[JKHostMC] Paquete de datos añadido: {folder} (sacado de {name})"));
    Ok(())
}

pub fn remove_datapack(srv: &Server, name: &str) -> Result<()> {
    if !util::safe_file_name(name) {
        bail!("Nombre no válido");
    }
    let p = datapacks_dir(srv).join(name);
    if p.is_dir() {
        std::fs::remove_dir_all(&p)?;
    } else {
        std::fs::remove_file(&p).context("Ese paquete ya no está")?;
    }
    let mut rec = record(srv);
    if rec.remove(&key(srv, name)).or_else(|| rec.remove(name)).is_some() {
        std::fs::write(srv.dir.join(RECORD), serde_json::to_string_pretty(&rec)?)?;
    }
    srv.log(format!("[JKHostMC] Paquete de datos quitado: {name}"));
    Ok(())
}

// ---------- paquete de recursos ----------

const RP_FILE: &str = "cubohost-resourcepack.json";

pub fn resource_pack(srv: &Server) -> Value {
    let p = props::read(&srv.dir.join("server.properties"));
    let get = |k: &str| p.get(k).cloned().unwrap_or_default();
    // El texto del aviso se guarda como JSON de texto de Minecraft.
    let prompt = get("resource-pack-prompt");
    let prompt = serde_json::from_str::<Value>(&prompt)
        .ok()
        .and_then(|v| v["text"].as_str().map(String::from).or_else(|| v.as_str().map(String::from)))
        .unwrap_or(prompt);
    let url = get("resource-pack");
    let saved: Value = std::fs::read_to_string(srv.dir.join(RP_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    json!({
        "title": if !url.is_empty() && saved["url"].as_str() == Some(url.as_str()) { saved["title"].clone() } else { Value::Null },
        "url": url,
        "sha1": get("resource-pack-sha1"),
        "required": get("require-resource-pack") == "true",
        "prompt": prompt,
    })
}

fn set_props(srv: &Server, url: &str, sha1: &str, required: bool, prompt: &str, title: Option<&str>) -> Result<()> {
    let mut ch = BTreeMap::new();
    ch.insert("resource-pack".to_string(), url.to_string());
    ch.insert("resource-pack-sha1".to_string(), sha1.to_string());
    ch.insert("require-resource-pack".to_string(), required.to_string());
    let prompt = prompt.trim();
    ch.insert(
        "resource-pack-prompt".to_string(),
        if prompt.is_empty() { String::new() } else { json!({ "text": prompt }).to_string() },
    );
    props::update(&srv.dir.join("server.properties"), &ch)?;
    let _ = std::fs::remove_file(srv.dir.join("cubohost-resourcepack.txt"));
    let tf = srv.dir.join(RP_FILE);
    match title.filter(|_| !url.is_empty()) {
        Some(t) => std::fs::write(tf, json!({ "url": url, "title": t }).to_string())?,
        None => {
            let _ = std::fs::remove_file(tf);
        }
    }
    Ok(())
}

/// Usa un paquete de recursos de Modrinth: el enlace y la huella vienen de Modrinth.
pub async fn use_modrinth(app: &AppState, srv: &Arc<Server>, project: &str, required: bool, prompt: &str) -> Result<String> {
    let (_, file, title) = pick_file(app, srv, project, "minecraft").await?;
    let url = file["url"].as_str().context("sin enlace")?;
    let sha1 = file["hashes"]["sha1"].as_str().context("Modrinth no da la huella del archivo")?;
    set_props(srv, url, sha1, required, prompt, Some(&title))?;
    srv.log(format!("[JKHostMC] Paquete de recursos del servidor: {title}"));
    Ok(title)
}

/// Usa un enlace directo: se descarga una vez para calcular su huella SHA-1 y comprobarlo.
pub async fn use_link(app: &AppState, srv: &Arc<Server>, url: &str, required: bool, prompt: &str) -> Result<String> {
    let mut url = url.trim().to_string();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        bail!("Pega un enlace que empiece por https://");
    }
    // Dropbox y Google Drive: enlace de descarga directa.
    if url.contains("dropbox.com") {
        url = url.replace("dl=0", "dl=1");
        if !url.contains("dl=1") {
            url.push_str(if url.contains('?') { "&dl=1" } else { "?dl=1" });
        }
    }
    if url.contains("drive.google.com/file/d/") {
        if let Some(id) = url.split("/file/d/").nth(1).and_then(|r| r.split('/').next()) {
            url = format!("https://drive.google.com/uc?export=download&id={id}");
        }
    }
    let tmp = app.data.join("tmp");
    std::fs::create_dir_all(&tmp)?;
    let dest = tmp.join(format!("pack-{}.zip", srv.meta().id));
    srv.log("[JKHostMC] Comprobando el paquete de recursos…".to_string());
    let res = util::download(&app.http, &url, &dest, &|_| {}).await;
    let check = res.and_then(|_| {
        let len = std::fs::metadata(&dest)?.len();
        if len > 250 * 1024 * 1024 {
            bail!("Pesa más de 250 MB: Minecraft no lo aceptaría");
        }
        let mut z = zip::ZipArchive::new(std::fs::File::open(&dest)?)
            .map_err(|_| anyhow::anyhow!("El enlace no descarga un .zip (¿es una página web en vez del archivo?). Usa un enlace de descarga directa."))?;
        if z.by_name("pack.mcmeta").is_err() {
            bail!("Ese .zip no es un paquete de recursos: no tiene pack.mcmeta en la raíz");
        }
        let title = pack_description(&dest);
        Ok((crate::modrinth::sha1_file(&dest)?, title))
    });
    let _ = std::fs::remove_file(&dest);
    let (sha1, title) = check?;
    let title = title.unwrap_or_else(|| "Paquete propio".into());
    set_props(srv, &url, &sha1, required, prompt, Some(&title))?;
    srv.log(format!("[JKHostMC] Paquete de recursos del servidor: {url}"));
    Ok(title)
}

pub fn update_options(srv: &Server, required: bool, prompt: &str) -> Result<()> {
    let cur = resource_pack(srv);
    let url = cur["url"].as_str().unwrap_or("");
    if url.is_empty() {
        bail!("No hay ningún paquete de recursos puesto");
    }
    let title = cur["title"].as_str().map(String::from);
    set_props(srv, url, cur["sha1"].as_str().unwrap_or(""), required, prompt, title.as_deref())
}

pub fn clear_resource_pack(srv: &Server) -> Result<()> {
    set_props(srv, "", "", false, "", None)?;
    srv.log("[JKHostMC] Paquete de recursos del servidor quitado.".to_string());
    Ok(())
}

// ---------- desactivar sin borrar ----------

fn disabled_dir(srv: &Server) -> std::path::PathBuf {
    srv.dir.join(worlds::active(srv)).join("datapacks-desactivados")
}

/// Paquetes apartados del mundo activo.
pub fn list_disabled(srv: &Server) -> Vec<Value> {
    let rec = record(srv);
    let mut v: Vec<Value> = std::fs::read_dir(disabled_dir(srv))
        .map(|rd| {
            rd.flatten()
                .map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let r = rec.get(&key(srv, &name));
                    json!({
                        "name": name,
                        "title": r.and_then(|r| r["title"].as_str()).map(String::from).unwrap_or_else(|| name.trim_end_matches(".zip").to_string()),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a["title"].as_str().unwrap_or("").to_lowercase().cmp(&b["title"].as_str().unwrap_or("").to_lowercase()));
    v
}

/// Mueve un paquete entre `datapacks` y `datapacks-desactivados` del mundo activo.
pub fn set_datapack_enabled(srv: &Server, name: &str, enable: bool) -> Result<()> {
    if !util::safe_file_name(name) {
        bail!("Nombre no válido");
    }
    let (on, off) = (datapacks_dir(srv).join(name), disabled_dir(srv).join(name));
    let (from, to) = if enable { (off, on) } else { (on, off) };
    if !from.exists() {
        bail!("Ese paquete ya no está");
    }
    if to.exists() {
        bail!("Ya hay un paquete con ese nombre en la otra carpeta");
    }
    std::fs::create_dir_all(to.parent().context("ruta")?)?;
    std::fs::rename(&from, &to).map_err(|_| {
        anyhow::anyhow!("Minecraft está usando ese paquete: detén el servidor y vuelve a intentarlo")
    })?;
    srv.log(format!("[JKHostMC] Paquete de datos {}: {name}", if enable { "activado" } else { "desactivado" }));
    Ok(())
}

// ---------- al cambiar de versión de Minecraft ----------

fn cdn_project(url: &str) -> Option<String> {
    let rest = url.split("cdn.modrinth.com/data/").nth(1)?;
    Some(rest.split('/').next()?.to_string()).filter(|p| p.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// Qué pasa con los paquetes de datos y el de recursos si el servidor pasa a `target`.
pub async fn plan_upgrade(app: &AppState, srv: &Arc<Server>, target: &str) -> Result<Value> {
    let dir = datapacks_dir(srv);
    let files: Vec<(String, String)> = {
        let d = dir.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::read_dir(&d)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.path().extension().is_some_and(|x| x == "zip"))
                        .filter_map(|e| Some((e.file_name().to_string_lossy().to_string(), crate::modrinth::sha1_file(&e.path()).ok()?)))
                        .collect()
                })
                .unwrap_or_default()
        })
        .await?
    };
    let folders: Vec<String> = std::fs::read_dir(&dir)
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().to_string()).collect())
        .unwrap_or_default();
    let (mut update, mut incompatible, mut unknown) = (vec![], vec![], vec![]);
    let titles: BTreeMap<String, String> = list_datapacks(srv)
        .iter()
        .map(|p| (p["name"].as_str().unwrap_or("").to_string(), p["title"].as_str().unwrap_or("").to_string()))
        .collect();
    if !files.is_empty() {
        let hashes: Vec<&String> = files.iter().map(|(_, h)| h).collect();
        let latest: Value = app.http.post(format!("{API}/version_files/update"))
            .json(&json!({ "hashes": hashes, "algorithm": "sha1", "loaders": ["datapack"], "game_versions": [target] }))
            .send().await?.error_for_status()?.json().await?;
        let current: Value = app.http.post(format!("{API}/version_files"))
            .json(&json!({ "hashes": hashes, "algorithm": "sha1" }))
            .send().await?.error_for_status()?.json().await?;
        for (file, hash) in &files {
            let title = titles.get(file).cloned().unwrap_or_else(|| file.clone());
            if let Some(new) = latest.get(hash) {
                if new["files"].as_array().is_some_and(|f| f.iter().any(|x| x["hashes"]["sha1"].as_str() == Some(hash.as_str()))) {
                    continue; // la misma versión ya vale para la nueva
                }
                update.push(json!({ "file": file, "title": title, "version_id": new["id"], "new": new["version_number"] }));
            } else if current.get(hash).is_some() {
                incompatible.push(json!({ "file": file, "title": title }));
            } else {
                unknown.push(json!({ "file": file, "title": title }));
            }
        }
    }
    for f in folders {
        unknown.push(json!({ "file": f, "title": titles.get(&f).cloned().unwrap_or(f.clone()) }));
    }
    let rp = resource_pack(srv);
    let url = rp["url"].as_str().unwrap_or("").to_string();
    let resource = if url.is_empty() {
        Value::Null
    } else if let Some(pid) = cdn_project(&url) {
        let title = match rp["title"].as_str() {
            Some(t) => t.to_string(),
            None => app.cache.json(&app.http, &format!("{API}/project/{pid}")).await.ok()
                .and_then(|p| p["title"].as_str().map(String::from))
                .unwrap_or_else(|| "el paquete de recursos".into()),
        };
        match pick_file_for(app, &pid, "minecraft", target).await {
            Ok((_, file, _)) if file["url"].as_str() == Some(url.as_str()) => json!({ "state": "ok", "title": title }),
            Ok((ver, file, _)) => json!({ "state": "update", "title": title, "new": ver["version_number"], "url": file["url"], "sha1": file["hashes"]["sha1"] }),
            Err(_) => json!({ "state": "incompatible", "title": title }),
        }
    } else {
        json!({ "state": "unknown", "title": rp["title"].as_str().unwrap_or("Paquete propio") })
    };
    Ok(json!({ "update": update, "incompatible": incompatible, "unknown": unknown, "resource": resource }))
}

/// Aplica el plan: actualiza los paquetes compatibles, aparta los que no tienen versión y
/// cambia el paquete de recursos a su versión nueva si la hay.
pub async fn apply_upgrade(app: &AppState, srv: &Arc<Server>, plan: &Value, target: &str) {
    let dir = datapacks_dir(srv);
    for item in plan["update"].as_array().cloned().unwrap_or_default() {
        let (Some(file), Some(vid)) = (item["file"].as_str(), item["version_id"].as_str()) else { continue };
        let res: Result<()> = async {
            let ver = app.cache.json(&app.http, &format!("{API}/version/{vid}")).await?;
            let files = ver["files"].as_array().cloned().unwrap_or_default();
            let f = files.iter().find(|f| f["primary"] == true).or(files.first()).context("sin archivos")?;
            let name = f["filename"].as_str().context("sin nombre")?.to_string();
            if !util::safe_file_name(&name) {
                bail!("nombre no válido");
            }
            util::download(&app.http, f["url"].as_str().context("sin enlace")?, &dir.join(format!("{name}.part")), &|_| {}).await?;
            let _ = std::fs::remove_file(dir.join(file));
            std::fs::rename(dir.join(format!("{name}.part")), dir.join(&name))?;
            let mut rec = record(srv);
            let old = rec.remove(&key(srv, file));
            rec.insert(key(srv, &name), json!({ "project": ver["project_id"], "title": old.as_ref().map(|o| o["title"].clone()).unwrap_or(item["title"].clone()), "version": ver["version_number"] }));
            std::fs::write(srv.dir.join(RECORD), serde_json::to_string_pretty(&rec)?)?;
            Ok(())
        }
        .await;
        match res {
            Ok(()) => srv.log(format!("[JKHostMC] Paquete de datos actualizado para {target}: {}", item["title"].as_str().unwrap_or(file))),
            Err(e) => srv.log(format!("[JKHostMC] No se pudo actualizar el paquete {file}: {e:#}")),
        }
    }
    for item in plan["incompatible"].as_array().cloned().unwrap_or_default() {
        let Some(file) = item["file"].as_str() else { continue };
        match set_datapack_enabled(srv, file, false) {
            Ok(()) => srv.log(format!("[JKHostMC] {} no tiene versión para {target}: desactivado (puedes reactivarlo en Paquetes).", item["title"].as_str().unwrap_or(file))),
            Err(e) => srv.log(format!("[JKHostMC] No se pudo desactivar {file}: {e:#}")),
        }
    }
    let r = &plan["resource"];
    if r["state"] == "update" {
        let cur = resource_pack(srv);
        let (url, sha1) = (r["url"].as_str().unwrap_or(""), r["sha1"].as_str().unwrap_or(""));
        if !url.is_empty() && !sha1.is_empty() {
            let _ = set_props(srv, url, sha1, cur["required"] == true, cur["prompt"].as_str().unwrap_or(""), r["title"].as_str());
            srv.log(format!("[JKHostMC] Paquete de recursos cambiado a su versión para {target}."));
        }
    }
}

/// Como pick_file, para una versión de Minecraft concreta.
async fn pick_file_for(app: &AppState, project: &str, loader: &str, mc: &str) -> Result<(Value, Value, String)> {
    let url = reqwest::Url::parse_with_params(
        &format!("{API}/project/{project}/version"),
        &[("loaders", json!([loader]).to_string()), ("game_versions", json!([mc]).to_string())],
    )?;
    let list = app.cache.json(&app.http, url.as_str()).await?.as_array().cloned().unwrap_or_default();
    let ver = list.iter().find(|v| v["version_type"] == "release").or(list.first()).cloned().context("sin versión")?;
    let files = ver["files"].as_array().cloned().unwrap_or_default();
    let file = files
        .iter()
        .find(|f| f["primary"] == true && f["filename"].as_str().is_some_and(|n| n.ends_with(".zip")))
        .or(files.iter().find(|f| f["filename"].as_str().is_some_and(|n| n.ends_with(".zip"))))
        .cloned()
        .context("sin .zip")?;
    Ok((ver, file, project.to_string()))
}
