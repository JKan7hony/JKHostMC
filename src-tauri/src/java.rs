//! Descarga automática de Java (Eclipse Temurin, vía Adoptium) según la versión de Minecraft.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::{util, AppState};

/// Java que necesita una versión de Minecraft (según Mojang) → versión LTS a descargar.
pub fn lts_for(major: u32) -> u32 {
    match major {
        0..=8 => 8,
        9..=17 => 17,
        18..=21 => 21,
        22..=25 => 25,
        m => m,
    }
}

fn find_java(dir: &Path) -> Option<PathBuf> {
    let exe = if cfg!(windows) { "java.exe" } else { "java" };
    let direct = dir.join("bin").join(exe);
    if direct.exists() {
        return Some(direct);
    }
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path().join("bin").join(exe);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Devuelve la ruta a java.exe, descargándolo si hace falta.
pub async fn ensure<F: Fn(String) + Sync>(app: &AppState, major: u32, log: &F) -> Result<PathBuf> {
    let lts = lts_for(major);
    if !cfg!(windows) {
        // Fuera de Windows se usa el Java del sistema.
        return Ok(PathBuf::from("java"));
    }
    let _guard = app.java_lock.lock().await;
    let dir = app.data.join("java").join(lts.to_string());
    if let Some(j) = find_java(&dir) {
        return Ok(j);
    }
    log(format!("Este servidor necesita Java {lts}. Se descarga una sola vez (~50 MB)."));
    let arch = if cfg!(target_arch = "aarch64") { "aarch64" } else { "x64" };
    let url = format!(
        "https://api.adoptium.net/v3/binary/latest/{lts}/ga/windows/{arch}/jre/hotspot/normal/eclipse"
    );
    std::fs::create_dir_all(app.data.join("java"))?;
    let zip_path = app.data.join("java").join(format!("java-{lts}.zip"));
    util::download(&app.http, &url, &zip_path, log).await?;
    log(format!("Descomprimiendo Java {lts}…"));
    let tmp = app.data.join("java").join(format!("{lts}.tmp"));
    let _ = std::fs::remove_dir_all(&tmp);
    let (zp, tp) = (zip_path.clone(), tmp.clone());
    tokio::task::spawn_blocking(move || -> Result<()> {
        let f = std::fs::File::open(&zp)?;
        let mut z = zip::ZipArchive::new(f).context("El zip de Java está dañado")?;
        z.extract(&tp)?;
        Ok(())
    })
    .await??;
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::rename(&tmp, &dir)?;
    let _ = std::fs::remove_file(&zip_path);
    match find_java(&dir) {
        Some(j) => {
            log(format!("Java {lts} listo."));
            Ok(j)
        }
        None => bail!("No se encontró java.exe tras descomprimir Java {lts}"),
    }
}
