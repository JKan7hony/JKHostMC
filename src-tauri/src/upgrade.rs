//! Cambiar un servidor a una versión más nueva de Minecraft: copia del mundo, comprobación de
//! mods en Modrinth, actualización de los compatibles y reinstalación del loader.

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::{
    backup, install,
    modrinth::{self, API},
    runtime::{Server, Status},
    AppState,
};

/// Comprueba si se puede pasar a `target` y qué pasa con cada mod.
pub async fn check(app: &AppState, srv: &Arc<Server>, target: &str) -> Result<Value> {
    let m = srv.meta();
    if target == m.mc {
        bail!("El servidor ya está en {target}");
    }
    let order = install::mc_order(app).await?;
    if let (Some(now), Some(new)) = (order.get(&m.mc), order.get(target)) {
        // El manifiesto de Mojang va de la más nueva a la más vieja.
        if new > now {
            bail!("No se puede bajar de versión: el mundo de {} no funciona en {target} y se podría estropear", m.mc);
        }
    }
    let lv = install::loader_versions(app, &m.loader, target).await.ok();
    let loader_ok = match m.loader.as_str() {
        "vanilla" | "paper" => install::mc_versions(app, &m.loader, true).await?.iter().any(|v| v == target),
        _ => lv.as_ref().and_then(|l| l.default.clone()).is_some(),
    };
    let mut update = vec![];
    let mut incompatible = vec![];
    let mut unknown = vec![];
    if let Ok((folder, _, loaders)) = modrinth::target(&m.loader) {
        let jars = {
            let s = srv.clone();
            let f = folder.to_string();
            tokio::task::spawn_blocking(move || modrinth::jars(&s, &f)).await?
        };
        if !jars.is_empty() {
            let hashes: Vec<&String> = jars.iter().map(|(_, h)| h).collect();
            let latest: Value = app.http.post(format!("{API}/version_files/update"))
                .json(&json!({ "hashes": hashes, "algorithm": "sha1", "loaders": loaders, "game_versions": [target] }))
                .send().await?.error_for_status()?.json().await?;
            let current: Value = app.http.post(format!("{API}/version_files"))
                .json(&json!({ "hashes": hashes, "algorithm": "sha1" }))
                .send().await?.error_for_status()?.json().await?;
            let mut pids = vec![];
            for (file, hash) in &jars {
                if let Some(new) = latest.get(hash) {
                    pids.push(new["project_id"].as_str().unwrap_or("").to_string());
                    update.push(json!({ "file": file, "project": new["project_id"], "version_id": new["id"], "new": new["version_number"] }));
                } else if let Some(cur) = current.get(hash) {
                    pids.push(cur["project_id"].as_str().unwrap_or("").to_string());
                    incompatible.push(json!({ "file": file, "project": cur["project_id"] }));
                } else {
                    unknown.push(json!({ "file": file }));
                }
            }
            if !pids.is_empty() {
                let url = reqwest::Url::parse_with_params(&format!("{API}/projects"), &[("ids", json!(pids).to_string())])?;
                if let Ok(projects) = app.cache.json(&app.http, url.as_str()).await {
                    for item in update.iter_mut().chain(incompatible.iter_mut()) {
                        if let Some(p) = projects.as_array().and_then(|a| a.iter().find(|p| p["id"] == item["project"])) {
                            item["title"] = p["title"].clone();
                        }
                    }
                }
            }
        }
    }
    // Paquetes de datos y de recursos (si Modrinth no responde, no se bloquea el cambio).
    let packs = crate::packs::plan_upgrade(app, srv, target).await.unwrap_or(Value::Null);
    Ok(json!({
        "packs": packs,
        "from": m.mc, "to": target, "loader": m.loader,
        "loader_ok": loader_ok, "loader_version": lv.and_then(|l| l.default),
        "update": update, "incompatible": incompatible, "unknown": unknown,
    }))
}

/// Hace el cambio en segundo plano. Los mods sin versión compatible se apartan a
/// `mods-desactivados` (no se borran).
pub async fn apply(app: AppState, srv: Arc<Server>, target: String) -> Result<()> {
    if srv.status() != Status::Stopped {
        bail!("Detén el servidor antes de cambiar de versión");
    }
    let plan = check(&app, &srv, &target).await?;
    if plan["loader_ok"] != true {
        bail!("{} todavía no tiene versión para Minecraft {target}", install::loader_name(&srv.meta().loader));
    }
    srv.set_error(None);
    srv.set_status(Status::Installing);
    let result: Result<()> = async {
        let from = srv.meta().mc;
        srv.log(format!("[JKHostMC] Cambiando de Minecraft {from} a {target}…"));
        if backup::has_world(&srv) {
            backup::create(&app, &srv, "antes-de-actualizar").await.context("No se pudo hacer la copia de seguridad; no se cambia nada")?;
        }
        let (folder, _, _) = modrinth::target(&srv.meta().loader).unwrap_or(("mods", "mod", &[]));
        // Desde aquí las dependencias nuevas se buscan para la versión nueva.
        let java = install::java_major(&app, &target).await;
        {
            let mut m = srv.meta.lock().unwrap();
            m.mc = target.clone();
            m.loader_version = None;
            m.java = java;
            m.installed = false;
        }
        srv.save()?;
        for item in plan["incompatible"].as_array().cloned().unwrap_or_default() {
            let file = item["file"].as_str().unwrap_or_default();
            if crate::util::safe_file_name(file) {
                let off = srv.dir.join("mods-desactivados");
                std::fs::create_dir_all(&off)?;
                std::fs::rename(srv.dir.join(folder).join(file), off.join(file))?;
                srv.log(format!("[JKHostMC] {} no tiene versión para {target}: apartado en mods-desactivados.", item["title"].as_str().unwrap_or(file)));
            }
        }
        for item in plan["update"].as_array().cloned().unwrap_or_default() {
            let (Some(file), Some(v)) = (item["file"].as_str(), item["version_id"].as_str()) else { continue };
            if let Err(e) = modrinth::apply_update(&app, &srv, file, v).await {
                srv.log(format!("[JKHostMC] No se pudo actualizar {file}: {e:#}"));
            }
        }
        if !plan["packs"].is_null() {
            crate::packs::apply_upgrade(&app, &srv, &plan["packs"], &target).await;
        }
        // Restos de la versión anterior que el loader nuevo volvería a usar.
        if srv.meta().loader == "fabric" {
            let _ = std::fs::remove_file(srv.dir.join("server.jar"));
            let _ = std::fs::remove_dir_all(srv.dir.join(".fabric"));
        }
        let _ = std::fs::remove_file(srv.dir.join("run.bat"));
        let _ = std::fs::remove_file(srv.dir.join("run.sh"));
        Ok(())
    }
    .await;
    srv.set_status(Status::Stopped);
    if let Err(e) = result {
        srv.set_error(Some(format!("No se pudo cambiar de versión: {e:#}")));
        return Err(e);
    }
    install::install(app, srv).await;
    Ok(())
}
