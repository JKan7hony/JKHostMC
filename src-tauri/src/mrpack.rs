//! Modpacks de Modrinth (.mrpack): crear un servidor desde uno y preparar el pack para los amigos.

use std::{
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};

use crate::{modrinth, runtime::Server, util, AppState};

const API: &str = "https://api.modrinth.com/v2";
/// Archivo que deja la creación para que la instalación aplique el modpack al terminar.
pub const PENDING: &str = "cubohost-modpack.mrpack";
/// Servidores de descarga que permite el formato .mrpack.
const HOSTS: [&str; 4] = ["cdn.modrinth.com", "github.com", "raw.githubusercontent.com", "gitlab.com"];

pub async fn search(app: &AppState, query: &str, offset: u32) -> Result<Value> {
    let facets = json!([
        ["project_type:modpack"],
        ["categories:fabric", "categories:forge", "categories:neoforge"],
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
    let hits: Vec<Value> = v["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|h| {
            json!({
                "id": h["project_id"], "slug": h["slug"], "title": h["title"],
                "description": h["description"], "author": h["author"], "icon": h["icon_url"],
                "downloads": h["downloads"],
                "loaders": h["categories"].as_array().map(|c| c.iter().filter(|x| ["fabric", "forge", "neoforge"].contains(&x.as_str().unwrap_or(""))).cloned().collect::<Vec<_>>()),
            })
        })
        .collect();
    Ok(json!({ "hits": hits, "total": v["total_hits"] }))
}

/// Lo que dice el índice del modpack.
pub struct PackInfo {
    pub name: String,
    pub version: String,
    pub mc: String,
    pub loader: String,
    pub loader_version: Option<String>,
}

fn read_index(path: &Path) -> Result<Value> {
    let f = std::fs::File::open(path)?;
    let mut z = zip::ZipArchive::new(f).context("El modpack está dañado o no es un .mrpack")?;
    let mut s = String::new();
    z.by_name("modrinth.index.json")
        .context("No es un modpack de Modrinth (.mrpack)")?
        .read_to_string(&mut s)?;
    Ok(serde_json::from_str(&s)?)
}

pub fn info(path: &Path) -> Result<PackInfo> {
    let idx = read_index(path)?;
    let deps = &idx["dependencies"];
    let mc = deps["minecraft"].as_str().context("El modpack no dice su versión de Minecraft")?.to_string();
    let strip = |v: &str| v.strip_prefix(&format!("{mc}-")).unwrap_or(v).to_string();
    let (loader, lv) = if let Some(v) = deps["fabric-loader"].as_str() {
        ("fabric", Some(v.to_string()))
    } else if let Some(v) = deps["neoforge"].as_str() {
        ("neoforge", Some(strip(v)))
    } else if let Some(v) = deps["forge"].as_str() {
        ("forge", Some(strip(v)))
    } else if deps["quilt-loader"].is_string() {
        bail!("Este modpack usa Quilt, que JKHostMC todavía no admite. Busca una versión para Fabric.");
    } else {
        ("vanilla", None)
    };
    Ok(PackInfo {
        name: idx["name"].as_str().unwrap_or("Modpack").to_string(),
        version: idx["versionId"].as_str().unwrap_or("").to_string(),
        mc,
        loader: loader.into(),
        loader_version: lv,
    })
}

/// Descarga el .mrpack de la versión más reciente compatible de un proyecto.
pub async fn download(app: &AppState, project: &str, dest: &Path) -> Result<()> {
    if !project.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("Modpack no válido");
    }
    let versions = app.cache.json(&app.http, &format!("{API}/project/{project}/version")).await?;
    let list = versions.as_array().cloned().unwrap_or_default();
    let ok = |v: &&Value| {
        v["loaders"].as_array().is_some_and(|l| l.iter().any(|x| ["fabric", "forge", "neoforge"].contains(&x.as_str().unwrap_or(""))))
    };
    let ver = list
        .iter()
        .filter(ok)
        .find(|v| v["version_type"] == "release")
        .or(list.iter().find(ok))
        .ok_or_else(|| anyhow!("Este modpack no tiene versiones para Fabric, Forge o NeoForge"))?;
    let files = ver["files"].as_array().context("versión sin archivos")?;
    let f = files
        .iter()
        .find(|f| f["filename"].as_str().is_some_and(|n| n.ends_with(".mrpack")))
        .context("Esta versión no tiene archivo .mrpack")?;
    util::download(&app.http, f["url"].as_str().context("sin enlace")?, dest, &|_| {}).await
}

/// Ruta relativa segura dentro del servidor (sin salirse de la carpeta).
fn safe_rel(p: &str) -> Option<PathBuf> {
    let path = Path::new(p);
    if p.is_empty() || path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(x) => out.push(x),
            _ => return None,
        }
    }
    Some(out)
}

fn allowed_url(u: &str) -> bool {
    reqwest::Url::parse(u)
        .ok()
        .filter(|u| u.scheme() == "https")
        .and_then(|u| u.host_str().map(|h| HOSTS.contains(&h)))
        .unwrap_or(false)
}

/// Descarga los mods del modpack y copia sus archivos extra. Se llama al terminar la instalación.
pub async fn apply(app: &AppState, srv: &Arc<Server>) -> Result<()> {
    let pack = srv.dir.join(PENDING);
    let idx = read_index(&pack)?;
    let files: Vec<Value> = idx["files"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|f| f["env"]["server"].as_str() != Some("unsupported"))
        .collect();
    let total = files.len();
    srv.log(format!("[JKHostMC] Modpack: descargando {total} archivos para el servidor…"));
    let done = Arc::new(AtomicUsize::new(0));
    let results: Vec<Result<()>> = stream::iter(files.into_iter().map(|f| {
        let (app, srv, done) = (app.clone(), srv.clone(), done.clone());
        async move {
            let rel = f["path"].as_str().and_then(safe_rel).context("ruta no válida en el modpack")?;
            let url = f["downloads"]
                .as_array()
                .and_then(|d| d.iter().filter_map(|x| x.as_str()).find(|u| allowed_url(u)))
                .with_context(|| format!("{} no tiene una descarga permitida", rel.display()))?
                .to_string();
            let dest = srv.dir.join(&rel);
            if let Some(p) = dest.parent() {
                std::fs::create_dir_all(p)?;
            }
            let bytes = app.http.get(&url).send().await?.error_for_status()?.bytes().await?;
            if let Some(expect) = f["hashes"]["sha1"].as_str() {
                use sha1::Digest;
                let got: String = sha1::Sha1::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
                if got != expect {
                    bail!("{} llegó dañado", rel.display());
                }
            }
            std::fs::write(&dest, &bytes)?;
            let n = done.fetch_add(1, Ordering::SeqCst) + 1;
            if n % 10 == 0 || n == total {
                srv.log(format!("[JKHostMC] Modpack: {n}/{total}"));
            }
            Ok(())
        }
    }))
    .buffer_unordered(6)
    .collect()
    .await;
    if let Some(Err(e)) = results.into_iter().find(|r| r.is_err()) {
        return Err(e);
    }
    // Archivos extra (configuración, scripts…): primero los comunes, luego los del servidor.
    let dir = srv.dir.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let f = std::fs::File::open(dir.join(PENDING))?;
        let mut z = zip::ZipArchive::new(f)?;
        for prefix in ["overrides/", "server-overrides/"] {
            for i in 0..z.len() {
                let mut e = z.by_index(i)?;
                let Some(name) = e.enclosed_name() else { continue };
                let name = name.to_string_lossy().replace('\\', "/");
                let Some(rel) = name.strip_prefix(prefix).and_then(safe_rel) else { continue };
                if e.is_dir() {
                    continue;
                }
                let out = dir.join(rel);
                if let Some(p) = out.parent() {
                    std::fs::create_dir_all(p)?;
                }
                let mut w = std::fs::File::create(out)?;
                std::io::copy(&mut e, &mut w)?;
            }
        }
        Ok(())
    })
    .await??;
    let _ = std::fs::remove_file(&pack);
    srv.log("[JKHostMC] ✔ Modpack instalado.");
    Ok(())
}

// ---------- pack para los amigos ----------

fn downloads_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let d = home.join("Downloads");
    if d.is_dir() { d } else { home }
}

/// Crea en Descargas un .mrpack (y un .zip con los mods sueltos) para que los amigos jueguen igual.
pub async fn friends_pack(app: &AppState, srv: &Arc<Server>) -> Result<Value> {
    let m = srv.meta();
    if !["fabric", "forge", "neoforge"].contains(&m.loader.as_str()) {
        bail!("Solo los servidores con mods necesitan un pack para los amigos");
    }
    let mods_dir = srv.dir.join("mods");
    let mut jars: Vec<(String, PathBuf)> = std::fs::read_dir(&mods_dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().to_ascii_lowercase().ends_with(".jar"))
                .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
                .collect()
        })
        .unwrap_or_default();
    if jars.is_empty() {
        bail!("Este servidor no tiene mods");
    }
    jars.sort();
    // Se quitan los mods que solo funcionan en el servidor (según Modrinth).
    let hashes: Vec<(String, String)> = jars
        .iter()
        .filter_map(|(n, p)| modrinth::sha1_file(p).ok().map(|h| (n.clone(), h)))
        .collect();
    let mut server_only = std::collections::HashSet::new();
    let mut files_meta: std::collections::HashMap<String, Value> = Default::default();
    if let Ok(r) = app
        .http
        .post(format!("{API}/version_files"))
        .json(&json!({ "hashes": hashes.iter().map(|(_, h)| h).collect::<Vec<_>>(), "algorithm": "sha1" }))
        .send()
        .await
    {
        let versions: Value = r.json().await.unwrap_or(Value::Null);
        let pids: Vec<String> = hashes
            .iter()
            .filter_map(|(_, h)| versions[h]["project_id"].as_str().map(String::from))
            .collect();
        if !pids.is_empty() {
            let url = reqwest::Url::parse_with_params(&format!("{API}/projects"), &[("ids", json!(pids).to_string())])?;
            if let Ok(projects) = app.cache.json(&app.http, url.as_str()).await {
                for (name, h) in &hashes {
                    let pid = versions[h]["project_id"].as_str().unwrap_or("");
                    let p = projects.as_array().and_then(|a| a.iter().find(|p| p["id"] == pid));
                    if p.is_some_and(|p| p["client_side"] == "unsupported") {
                        server_only.insert(name.clone());
                    }
                }
            }
        }
        for (name, h) in &hashes {
            if let Some(f) = versions[h]["files"].as_array().and_then(|fs| fs.iter().find(|f| f["hashes"]["sha1"] == h.as_str())) {
                files_meta.insert(name.clone(), f.clone());
            }
        }
    }
    let client: Vec<(String, PathBuf)> = jars.into_iter().filter(|(n, _)| !server_only.contains(n)).collect();

    let safe_name: String = m.name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let out_dir = downloads_dir();
    let mrpack = out_dir.join(format!("{safe_name}-amigos.mrpack"));
    let zip_path = out_dir.join(format!("{safe_name}-mods.zip"));
    let (loader_key, loader_version) = match m.loader.as_str() {
        "fabric" => ("fabric-loader".to_string(), m.loader_version.clone().unwrap_or_default()),
        l => (l.to_string(), m.loader_version.clone().unwrap_or_default()),
    };
    let (c2, mr2, zp2, mc, name) = (client.clone(), mrpack.clone(), zip_path.clone(), m.mc.clone(), m.name.clone());
    tokio::task::spawn_blocking(move || -> Result<()> {
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        // .mrpack: los mods de Modrinth por enlace (pesa poco); el resto, dentro.
        let mut files = vec![];
        let mut z = zip::ZipWriter::new(std::fs::File::create(&mr2)?);
        for (n, p) in &c2 {
            match files_meta.get(n) {
                Some(f) => {
                    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                    let sha512 = f["hashes"]["sha512"].clone();
                    let sha1 = f["hashes"]["sha1"].clone();
                    files.push(json!({
                        "path": format!("mods/{n}"),
                        "hashes": { "sha1": sha1, "sha512": sha512 },
                        "env": { "client": "required", "server": "required" },
                        "downloads": [f["url"]],
                        "fileSize": size,
                    }));
                }
                None => {
                    z.start_file(format!("overrides/mods/{n}"), opts)?;
                    z.write_all(&std::fs::read(p)?)?;
                }
            }
        }
        let mut deps = serde_json::Map::new();
        deps.insert("minecraft".into(), mc.clone().into());
        if !loader_version.is_empty() {
            deps.insert(loader_key.into(), loader_version.into());
        }
        let index = json!({
            "formatVersion": 1, "game": "minecraft", "versionId": "1",
            "name": format!("{name} (JKHostMC)"), "files": files, "dependencies": deps,
        });
        z.start_file("modrinth.index.json", opts)?;
        z.write_all(serde_json::to_string_pretty(&index)?.as_bytes())?;
        z.finish()?;
        // .zip con los mods sueltos, para quien no use Modrinth App ni Prism.
        let mut z = zip::ZipWriter::new(std::fs::File::create(&zp2)?);
        for (n, p) in &c2 {
            z.start_file(n.as_str(), opts)?;
            z.write_all(&std::fs::read(p)?)?;
        }
        z.finish()?;
        Ok(())
    })
    .await??;
    let _ = open::that_detached(&out_dir);
    Ok(json!({
        "mrpack": mrpack, "zip": zip_path,
        "count": client.len(), "server_only": server_only.len(),
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn rutas_seguras() {
        assert!(super::safe_rel("mods/a.jar").is_some());
        assert!(super::safe_rel("config/x/y.toml").is_some());
        assert!(super::safe_rel("../evil.jar").is_none());
        assert!(super::safe_rel("mods/../../x").is_none());
        assert!(super::safe_rel("C:/Windows/x").is_none());
        assert!(super::allowed_url("https://cdn.modrinth.com/data/x.jar"));
        assert!(!super::allowed_url("https://evil.com/x.jar"));
        assert!(!super::allowed_url("http://cdn.modrinth.com/x.jar"));
    }
}
