//! Listas de versiones e instalación de cada tipo de servidor.

use std::{collections::HashMap, process::Stdio, sync::Arc};

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;

use crate::{
    java,
    runtime::{self, Server, Status},
    util, AppState,
};

const MOJANG: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const PAPER: &str = "https://fill.papermc.io/v3/projects/paper";
const FABRIC: &str = "https://meta.fabricmc.net/v2";
const FORGE_PROMOS: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";
const FORGE_MAVEN: &str = "https://maven.minecraftforge.net/net/minecraftforge/forge";
const NEO_LIST: &str =
    "https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/neoforge";
const NEO_MAVEN: &str = "https://maven.neoforged.net/releases/net/neoforged/neoforge";

pub const LOADERS: [&str; 5] = ["vanilla", "paper", "fabric", "forge", "neoforge"];

#[derive(Serialize)]
pub struct LoaderVersion {
    pub id: String,
    pub label: String,
}

#[derive(Serialize)]
pub struct LoaderVersions {
    pub versions: Vec<LoaderVersion>,
    pub default: Option<String>,
}

fn is_unstable(v: &str) -> bool {
    v.contains('-') || v.contains('w') && v.len() <= 7
}

/// Posición de cada versión en el manifiesto de Mojang (0 = la más nueva).
pub async fn mc_order(app: &AppState) -> Result<HashMap<String, usize>> {
    let m = app.cache.json(&app.http, MOJANG).await?;
    Ok(m["versions"]
        .as_array()
        .context("manifiesto vacío")?
        .iter()
        .enumerate()
        .filter_map(|(i, v)| Some((v["id"].as_str()?.to_string(), i)))
        .collect())
}

fn sort_by_mc(list: &mut Vec<String>, order: &HashMap<String, usize>) {
    list.sort();
    list.dedup();
    list.sort_by_key(|v| order.get(v).copied().unwrap_or(usize::MAX));
}

/// NeoForge numera así: 21.1.x → 1.21.1, 20.4.x → 1.20.4, 26.4.1.x → 26.4.1, 26.4.0.x → 26.4
fn neo_to_mc(v: &str) -> Option<String> {
    let core = v.split('-').next()?;
    let p: Vec<u32> = core
        .split('.')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    if p.len() < 3 {
        return None;
    }
    if p[0] >= 26 {
        if p.len() < 4 {
            return None;
        }
        Some(if p[2] == 0 {
            format!("{}.{}", p[0], p[1])
        } else {
            format!("{}.{}.{}", p[0], p[1], p[2])
        })
    } else {
        Some(if p[1] == 0 {
            format!("1.{}", p[0])
        } else {
            format!("1.{}.{}", p[0], p[1])
        })
    }
}

/// Versiones de Minecraft disponibles para un tipo de servidor.
pub async fn mc_versions(app: &AppState, loader: &str, snapshots: bool) -> Result<Vec<String>> {
    let order = mc_order(app).await?;
    let mut list: Vec<String> = match loader {
        "vanilla" => {
            let m = app.cache.json(&app.http, MOJANG).await?;
            m["versions"]
                .as_array()
                .context("manifiesto vacío")?
                .iter()
                .filter(|v| v["type"] == "release" || (snapshots && v["type"] == "snapshot"))
                .filter_map(|v| v["id"].as_str().map(String::from))
                .collect()
        }
        "paper" => {
            let p = app.cache.json(&app.http, PAPER).await?;
            p["versions"]
                .as_object()
                .context("Paper no devolvió versiones")?
                .values()
                .filter_map(|a| a.as_array())
                .flatten()
                .filter_map(|v| v.as_str())
                .filter(|v| snapshots || !is_unstable(v))
                .map(String::from)
                .collect()
        }
        "fabric" => {
            let g = app
                .cache
                .json(&app.http, &format!("{FABRIC}/versions/game"))
                .await?;
            g.as_array()
                .context("Fabric no devolvió versiones")?
                .iter()
                .filter(|v| snapshots || v["stable"] == true)
                .filter_map(|v| v["version"].as_str().map(String::from))
                .collect()
        }
        "forge" => {
            let p = app.cache.json(&app.http, FORGE_PROMOS).await?;
            p["promos"]
                .as_object()
                .context("Forge no devolvió versiones")?
                .keys()
                .filter_map(|k| k.rsplit_once('-').map(|(mc, _)| mc.to_string()))
                .filter(|mc| order.contains_key(mc))
                .collect()
        }
        "neoforge" => {
            let n = app.cache.json(&app.http, NEO_LIST).await?;
            n["versions"]
                .as_array()
                .context("NeoForge no devolvió versiones")?
                .iter()
                .filter_map(|v| neo_to_mc(v.as_str()?))
                .filter(|mc| order.contains_key(mc))
                .collect()
        }
        _ => bail!("Tipo de servidor desconocido"),
    };
    sort_by_mc(&mut list, &order);
    Ok(list)
}

/// Versiones del loader para una versión de Minecraft.
pub async fn loader_versions(app: &AppState, loader: &str, mc: &str) -> Result<LoaderVersions> {
    let mut versions = Vec::new();
    let mut default = None;
    match loader {
        "vanilla" => {}
        "paper" => {
            let b = app
                .cache
                .json(&app.http, &format!("{PAPER}/versions/{mc}/builds"))
                .await?;
            for build in b.as_array().context("Paper no tiene builds para esa versión")? {
                let id = build["id"].as_i64().unwrap_or(0).to_string();
                let channel = build["channel"].as_str().unwrap_or("").to_lowercase();
                let stable = channel == "stable";
                if default.is_none() && stable {
                    default = Some(id.clone());
                }
                versions.push(LoaderVersion {
                    label: format!(
                        "Build {id}{}",
                        if stable { " (estable)" } else { " (experimental)" }
                    ),
                    id,
                });
            }
        }
        "fabric" => {
            let l = app
                .cache
                .json(&app.http, &format!("{FABRIC}/versions/loader"))
                .await?;
            for v in l.as_array().context("Fabric sin loaders")? {
                let id = v["version"].as_str().unwrap_or("").to_string();
                let stable = v["stable"] == true;
                if default.is_none() && stable {
                    default = Some(id.clone());
                }
                versions.push(LoaderVersion {
                    label: format!("{id}{}", if stable { " (estable)" } else { "" }),
                    id,
                });
            }
        }
        "forge" => {
            let promos = app.cache.json(&app.http, FORGE_PROMOS).await?;
            let rec = promos["promos"][format!("{mc}-recommended")]
                .as_str()
                .map(String::from);
            let latest = promos["promos"][format!("{mc}-latest")]
                .as_str()
                .map(String::from);
            let xml = app
                .cache
                .text(&app.http, &format!("{FORGE_MAVEN}/maven-metadata.xml"))
                .await?;
            let prefix = format!("{mc}-");
            let mut list: Vec<String> = xml
                .split("<version>")
                .skip(1)
                .filter_map(|s| s.split("</version>").next())
                .filter_map(|v| v.strip_prefix(&prefix))
                .filter(|v| !v.contains('-'))
                .map(String::from)
                .collect();
            list.sort_by_key(|v| std::cmp::Reverse(util::natural_key(v)));
            default = rec.clone().or(latest.clone()).or(list.first().cloned());
            for id in list {
                let tag = if Some(&id) == rec.as_ref() {
                    " (recomendada)"
                } else if Some(&id) == latest.as_ref() {
                    " (última)"
                } else {
                    ""
                };
                versions.push(LoaderVersion {
                    label: format!("{id}{tag}"),
                    id,
                });
            }
        }
        "neoforge" => {
            let n = app.cache.json(&app.http, NEO_LIST).await?;
            let mut list: Vec<String> = n["versions"]
                .as_array()
                .context("NeoForge sin versiones")?
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|v| neo_to_mc(v).as_deref() == Some(mc))
                .map(String::from)
                .collect();
            list.sort_by_key(|v| std::cmp::Reverse(util::natural_key(v)));
            default = list
                .iter()
                .find(|v| !v.contains("beta"))
                .or(list.first())
                .cloned();
            for id in list {
                let beta = id.contains("beta");
                versions.push(LoaderVersion {
                    label: format!("{id}{}", if beta { " (beta)" } else { "" }),
                    id,
                });
            }
        }
        _ => bail!("Tipo de servidor desconocido"),
    }
    Ok(LoaderVersions { versions, default })
}

fn guess_java(mc: &str) -> u32 {
    let n = util::natural_key(mc);
    match n.as_slice() {
        [1, minor, rest @ ..] => {
            let patch = rest.first().copied().unwrap_or(0);
            if *minor >= 21 || (*minor == 20 && patch >= 5) {
                21
            } else if *minor >= 18 {
                17
            } else if *minor == 17 {
                16
            } else {
                8
            }
        }
        _ => 25,
    }
}

/// Java que pide Mojang para esa versión.
pub async fn java_major(app: &AppState, mc: &str) -> u32 {
    async fn from_mojang(app: &AppState, mc: &str) -> Option<u32> {
        let m = app.cache.json(&app.http, MOJANG).await.ok()?;
        let url = m["versions"]
            .as_array()?
            .iter()
            .find(|v| v["id"] == mc)?["url"]
            .as_str()?
            .to_string();
        let v = app.cache.json(&app.http, &url).await.ok()?;
        Some(v["javaVersion"]["majorVersion"].as_u64().unwrap_or(8) as u32)
    }
    from_mojang(app, mc).await.unwrap_or_else(|| guess_java(mc))
}

/// Instala (o reinstala) el servidor en segundo plano.
pub async fn install(app: AppState, srv: Arc<Server>) {
    if srv.status() != Status::Stopped {
        return;
    }
    srv.set_error(None);
    srv.set_status(Status::Installing);
    let m = srv.meta();
    srv.log(format!(
        "[JKHostMC] Instalando {} {}{}…",
        loader_name(&m.loader),
        m.mc,
        m.loader_version
            .as_ref()
            .map(|v| format!(" (loader {v})"))
            .unwrap_or_default()
    ));
    let result = match do_install(&app, &srv).await {
        // Si viene de un modpack, se descargan sus mods al terminar el loader.
        Ok(args) if srv.dir.join(crate::mrpack::PENDING).exists() => {
            crate::mrpack::apply(&app, &srv).await.map(|_| args)
        }
        r => r,
    };
    match result {
        Ok(args) => {
            {
                let mut meta = srv.meta.lock().unwrap();
                meta.launch = Some(args);
                meta.installed = true;
            }
            let _ = srv.save();
            srv.log("[JKHostMC] ✔ Instalación completa. Ya puedes iniciar el servidor.");
        }
        Err(e) => {
            let msg = format!("{e:#}");
            srv.log(format!("[JKHostMC] ✖ Error al instalar: {msg}"));
            srv.set_error(Some(format!("La instalación falló: {msg}")));
        }
    }
    srv.set_status(Status::Stopped);
}

pub fn loader_name(l: &str) -> &'static str {
    match l {
        "vanilla" => "Vanilla",
        "paper" => "Paper",
        "fabric" => "Fabric",
        "forge" => "Forge",
        "neoforge" => "NeoForge",
        _ => "?",
    }
}

fn jar_args(jar: &str) -> Vec<String> {
    vec!["-jar".into(), jar.into(), "nogui".into()]
}

async fn do_install(app: &AppState, srv: &Arc<Server>) -> Result<Vec<String>> {
    let m = srv.meta();
    let log = |s: String| srv.log(s);
    std::fs::create_dir_all(&srv.dir)?;
    match m.loader.as_str() {
        "vanilla" => {
            let man = app.cache.json(&app.http, MOJANG).await?;
            let url = man["versions"]
                .as_array()
                .and_then(|a| a.iter().find(|v| v["id"] == m.mc.as_str()))
                .and_then(|v| v["url"].as_str())
                .ok_or_else(|| anyhow!("Mojang no tiene la versión {}", m.mc))?
                .to_string();
            let v = app.cache.json(&app.http, &url).await?;
            let jar = v["downloads"]["server"]["url"]
                .as_str()
                .ok_or_else(|| anyhow!("La versión {} no tiene servidor oficial", m.mc))?;
            util::download(&app.http, jar, &srv.dir.join("server.jar"), &log).await?;
            Ok(jar_args("server.jar"))
        }
        "paper" => {
            let builds = app
                .cache
                .json(&app.http, &format!("{PAPER}/versions/{}/builds", m.mc))
                .await?;
            let list = builds.as_array().context("Paper no tiene builds")?;
            let build = match &m.loader_version {
                Some(id) => list.iter().find(|b| b["id"].to_string() == *id),
                None => list.first(),
            }
            .context("No se encontró ese build de Paper")?;
            srv.meta.lock().unwrap().loader_version = Some(build["id"].to_string());
            let url = build["downloads"]["server:default"]["url"]
                .as_str()
                .context("El build de Paper no tiene descarga")?;
            util::download(&app.http, url, &srv.dir.join("server.jar"), &log).await?;
            Ok(jar_args("server.jar"))
        }
        "fabric" => {
            let loader = match &m.loader_version {
                Some(v) => v.clone(),
                None => loader_versions(app, "fabric", &m.mc)
                    .await?
                    .default
                    .context("Sin loader de Fabric")?,
            };
            srv.meta.lock().unwrap().loader_version = Some(loader.clone());
            let inst = app
                .cache
                .json(&app.http, &format!("{FABRIC}/versions/installer"))
                .await?;
            let inst = inst
                .as_array()
                .and_then(|a| a.iter().find(|v| v["stable"] == true).or(a.first()))
                .and_then(|v| v["version"].as_str())
                .context("Sin instalador de Fabric")?
                .to_string();
            let url = format!(
                "{FABRIC}/versions/loader/{}/{loader}/{inst}/server/jar",
                m.mc
            );
            util::download(&app.http, &url, &srv.dir.join("fabric-server-launch.jar"), &log)
                .await?;
            std::fs::create_dir_all(srv.dir.join("mods"))?;
            srv.log("Fabric descargará el servidor de Minecraft la primera vez que lo inicies.");
            srv.log("Consejo: casi todos los mods de Fabric necesitan «Fabric API» en la carpeta mods.");
            Ok(jar_args("fabric-server-launch.jar"))
        }
        "forge" | "neoforge" => {
            let ver = match &m.loader_version {
                Some(v) => v.clone(),
                None => loader_versions(app, &m.loader, &m.mc)
                    .await?
                    .default
                    .context("No hay versiones del loader para esa versión de Minecraft")?,
            };
            srv.meta.lock().unwrap().loader_version = Some(ver.clone());
            let url = if m.loader == "forge" {
                format!(
                    "{FORGE_MAVEN}/{mc}-{ver}/forge-{mc}-{ver}-installer.jar",
                    mc = m.mc
                )
            } else {
                format!("{NEO_MAVEN}/{ver}/neoforge-{ver}-installer.jar")
            };
            let installer = srv.dir.join("installer.jar");
            util::download(&app.http, &url, &installer, &log).await?;
            let java = java::ensure(app, m.java, &log).await?;
            srv.log("Ejecutando el instalador (descarga librerías; puede tardar unos minutos)…");
            let mut cmd = runtime::command(&java);
            cmd.args(["-jar", "installer.jar", "--installServer"])
                .current_dir(&srv.dir)
                .stdin(Stdio::null());
            let mut child = cmd.spawn().context("No se pudo ejecutar Java")?;
            util::job::adopt(&child);
            runtime::pipe(srv.clone(), child.stdout.take().unwrap());
            runtime::pipe(srv.clone(), child.stderr.take().unwrap());
            let st = child.wait().await?;
            if !st.success() {
                bail!("el instalador terminó con código {:?}", st.code());
            }
            let _ = std::fs::remove_file(&installer);
            std::fs::create_dir_all(srv.dir.join("mods"))?;
            launch_from_dir(&srv.dir)
        }
        _ => bail!("Tipo de servidor desconocido"),
    }
}

/// Saca los argumentos de arranque del run.bat que crea el instalador de Forge/NeoForge,
/// o busca el jar de Forge en versiones antiguas.
fn launch_from_dir(dir: &std::path::Path) -> Result<Vec<String>> {
    let bat = std::fs::read_to_string(dir.join("run.bat"))
        .or_else(|_| std::fs::read_to_string(dir.join("run.sh")))
        .unwrap_or_default();
    for line in bat.lines() {
        let mut toks = line.split_whitespace();
        let Some(first) = toks.next() else { continue };
        let first = first.trim_matches('"').to_lowercase();
        if first == "java" || first.ends_with("java.exe") || first.ends_with("/java") {
            let mut args: Vec<String> = toks
                .filter(|t| *t != "%*" && *t != "\"$@\"" && *t != "$@")
                .map(String::from)
                .collect();
            if args.is_empty() {
                continue;
            }
            if !args.iter().any(|a| a == "nogui" || a == "--nogui") {
                args.push("nogui".into());
            }
            return Ok(args);
        }
    }
    for e in std::fs::read_dir(dir)?.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if (n.starts_with("forge-") || n.starts_with("neoforge-"))
            && n.ends_with(".jar")
            && !n.contains("installer")
        {
            return Ok(jar_args(&n));
        }
    }
    bail!("El instalador terminó pero no se encontró cómo arrancar el servidor")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neo_mapping() {
        assert_eq!(neo_to_mc("21.1.77").as_deref(), Some("1.21.1"));
        assert_eq!(neo_to_mc("21.0.167").as_deref(), Some("1.21"));
        assert_eq!(neo_to_mc("20.4.3-beta").as_deref(), Some("1.20.4"));
        assert_eq!(neo_to_mc("26.4.1.3-beta").as_deref(), Some("26.4.1"));
        assert_eq!(neo_to_mc("26.4.0.12-beta").as_deref(), Some("26.4"));
    }

    #[test]
    fn java_guess() {
        assert_eq!(guess_java("1.12.2"), 8);
        assert_eq!(guess_java("1.18.2"), 17);
        assert_eq!(guess_java("1.20.4"), 17);
        assert_eq!(guess_java("1.20.6"), 21);
        assert_eq!(guess_java("26.2"), 25);
    }

    #[test]
    fn run_bat() {
        let d = std::env::temp_dir().join("cubohost-test-runbat");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("run.bat"),
            "REM hi\njava @user_jvm_args.txt @libraries/net/neoforged/neoforge/21.1.77/win_args.txt %*\npause\n",
        )
        .unwrap();
        let a = launch_from_dir(&d).unwrap();
        assert_eq!(
            a,
            vec![
                "@user_jvm_args.txt",
                "@libraries/net/neoforged/neoforge/21.1.77/win_args.txt",
                "nogui"
            ]
        );
    }
}
