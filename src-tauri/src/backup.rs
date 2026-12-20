//! Copias de seguridad del mundo: zip con fecha en `<datos>/backups/<servidor>/`.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;

use crate::{
    props,
    runtime::{Ev, Server, Status},
    util, AppState,
};

/// Las copias de estos tipos se borran solas al pasar del límite; las manuales y las
/// previas a restaurar se quedan hasta que el usuario las borre.
const ROTATING: [&str; 2] = ["auto", "al-detener"];

/// Archivos pequeños que también forman parte de la partida. Se guardan como referencia;
/// al restaurar solo vuelve el mundo.
const EXTRA_FILES: [&str; 5] = [
    "server.properties",
    "whitelist.json",
    "ops.json",
    "banned-players.json",
    "banned-ips.json",
];

pub fn dir(app: &AppState, srv: &Server) -> PathBuf {
    app.data.join("backups").join(&srv.meta().id)
}

/// Carpetas del mundo (world, world_nether, world_the_end…) y archivos de la partida.
fn world_entries(srv: &Server) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let level = props::read(&srv.dir.join("server.properties"))
        .get("level-name")
        .cloned()
        .filter(|l| !l.trim().is_empty())
        .unwrap_or_else(|| "world".into());
    let mut dirs = vec![];
    if let Ok(rd) = std::fs::read_dir(&srv.dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if e.path().is_dir() && (name == level || name.starts_with(&format!("{level}_"))) {
                dirs.push(e.path());
            }
        }
    }
    let files = EXTRA_FILES
        .iter()
        .map(|f| srv.dir.join(f))
        .filter(|p| p.is_file())
        .collect();
    (dirs, files)
}

struct Busy<'a>(&'a Server);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.backing.store(false, Ordering::SeqCst);
        let _ = self.0.tx.send(Ev::Status);
    }
}

/// Manda un comando y espera a que la consola muestre `expect` (o pasa el tiempo).
async fn command_and_wait(srv: &Server, cmd: &str, expect: &str, max: Duration) {
    let mut rx = srv.tx.subscribe();
    if srv.send(cmd).await.is_err() {
        return;
    }
    let _ = tokio::time::timeout(max, async {
        loop {
            match rx.recv().await {
                Ok(Ev::Log(l)) if l.contains(expect) => break,
                Err(RecvError::Closed) => break,
                _ => {}
            }
        }
    })
    .await;
}

/// Hace una copia. `reason`: auto, al-detener, manual o antes-de-restaurar.
pub async fn create(app: &AppState, srv: &Arc<Server>, reason: &str) -> Result<String> {
    if srv.backing.swap(true, Ordering::SeqCst) {
        bail!("Ya se está haciendo una copia de este servidor");
    }
    let _busy = Busy(srv);
    let _ = srv.tx.send(Ev::Status);

    let (dirs, files) = world_entries(srv);
    if dirs.is_empty() {
        bail!("Todavía no hay mundo que copiar: inicia el servidor al menos una vez");
    }
    let running = srv.status() == Status::Running;
    if running {
        // El servidor deja de escribir en disco mientras se copia, así la copia no sale a medias.
        srv.log("[JKHostMC] Guardando el mundo para la copia…");
        command_and_wait(srv, "save-off", "", Duration::from_secs(2)).await;
        command_and_wait(srv, "save-all flush", "Saved the game", Duration::from_secs(60)).await;
    }
    srv.log("[JKHostMC] Haciendo copia de seguridad del mundo…");
    let out_dir = dir(app, srv);
    std::fs::create_dir_all(&out_dir)?;
    let name = format!(
        "{}_{}.zip",
        chrono::Local::now().format("%Y-%m-%d_%H-%M-%S"),
        reason
    );
    let dest = out_dir.join(&name);
    let part = out_dir.join(format!("{name}.part"));
    let base = srv.dir.clone();
    let (p2, d2, f2) = (part.clone(), dirs.clone(), files.clone());
    let result = tokio::task::spawn_blocking(move || zip_paths(&base, &d2, &f2, &p2)).await;
    if running {
        let _ = srv.send("save-on").await;
    }
    let skipped = match result {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            bail!("La copia se interrumpió: {e}");
        }
    };
    std::fs::rename(&part, &dest)?;
    let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    srv.log(format!(
        "[JKHostMC] ✔ Copia guardada: {name} ({:.1} MB){}",
        size as f64 / 1_048_576.0,
        if skipped > 0 {
            format!(", {skipped} archivo(s) en uso no se copiaron")
        } else {
            String::new()
        }
    ));
    *srv.last_backup.lock().unwrap() = Some(std::time::Instant::now());
    prune(app, srv);
    Ok(name)
}

/// Comprime carpetas y archivos con rutas relativas a `base`. Devuelve cuántos se saltaron.
fn zip_paths(base: &Path, dirs: &[PathBuf], files: &[PathBuf], dest: &Path) -> Result<usize> {
    let f = std::fs::File::create(dest)?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(f));
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    let mut skipped = 0;
    let mut stack: Vec<PathBuf> = dirs.to_vec();
    let mut all_files: Vec<PathBuf> = files.to_vec();
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)?.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if e.file_name() != "session.lock" {
                all_files.push(p);
            }
        }
    }
    let mut buf = Vec::new();
    for p in all_files {
        let rel = p
            .strip_prefix(base)
            .unwrap_or(&p)
            .to_string_lossy()
            .replace('\\', "/");
        buf.clear();
        match std::fs::File::open(&p).and_then(|mut f| std::io::Read::read_to_end(&mut f, &mut buf)) {
            Ok(_) => {
                zip.start_file(rel, opts)?;
                zip.write_all(&buf)?;
            }
            Err(_) => skipped += 1,
        }
    }
    zip.finish()?.flush()?;
    Ok(skipped)
}

#[derive(Serialize)]
pub struct Item {
    pub name: String,
    pub size: u64,
    pub reason: String,
}

pub fn list(app: &AppState, srv: &Server) -> Vec<Item> {
    let mut items: Vec<Item> = std::fs::read_dir(dir(app, srv))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".zip") {
                        return None;
                    }
                    let reason = name
                        .trim_end_matches(".zip")
                        .splitn(3, '_')
                        .nth(2)
                        .unwrap_or("manual")
                        .to_string();
                    Some(Item {
                        size: e.metadata().map(|m| m.len()).unwrap_or(0),
                        name,
                        reason,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    items.sort_by(|a, b| b.name.cmp(&a.name));
    items
}

fn prune(app: &AppState, srv: &Server) {
    let keep = srv.meta().backup.keep.max(1) as usize;
    let rotating: Vec<Item> = list(app, srv)
        .into_iter()
        .filter(|i| ROTATING.contains(&i.reason.as_str()))
        .collect();
    for old in rotating.iter().skip(keep) {
        let _ = std::fs::remove_file(dir(app, srv).join(&old.name));
        srv.log(format!("[JKHostMC] Copia antigua borrada: {}", old.name));
    }
}

pub fn delete(app: &AppState, srv: &Server, name: &str) -> Result<()> {
    if !util::safe_file_name(name) || !name.ends_with(".zip") {
        bail!("Nombre de copia no válido");
    }
    std::fs::remove_file(dir(app, srv).join(name)).context("No se pudo borrar la copia")?;
    Ok(())
}

/// Sustituye el mundo actual por el de la copia. Antes guarda el actual por si acaso.
pub async fn restore(app: &AppState, srv: &Arc<Server>, name: &str) -> Result<()> {
    if srv.status() != Status::Stopped {
        bail!("Detén el servidor antes de restaurar una copia");
    }
    if !util::safe_file_name(name) || !name.ends_with(".zip") {
        bail!("Nombre de copia no válido");
    }
    let src = dir(app, srv).join(name);
    if !src.is_file() {
        bail!("Esa copia ya no existe");
    }
    match create(app, srv, "antes-de-restaurar").await {
        Ok(_) => {}
        Err(e) if world_entries(srv).0.is_empty() => {
            let _ = e; // no había mundo que guardar
        }
        Err(e) => return Err(e.context("No se pudo guardar el mundo actual antes de restaurar")),
    }
    srv.log(format!("[JKHostMC] Restaurando {name}…"));
    for d in world_entries(srv).0 {
        std::fs::remove_dir_all(&d)
            .with_context(|| format!("No se pudo borrar {}", d.display()))?;
    }
    let target = srv.dir.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let f = std::fs::File::open(&src)?;
        let mut z = zip::ZipArchive::new(f).context("La copia está dañada")?;
        // Solo las carpetas del mundo: los ajustes actuales del servidor no se tocan.
        for i in 0..z.len() {
            let mut entry = z.by_index(i)?;
            let Some(rel) = entry.enclosed_name() else { continue };
            if rel.components().count() < 2 || entry.is_dir() {
                continue;
            }
            let out = target.join(rel);
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::File::create(&out)?;
            std::io::copy(&mut entry, &mut file)?;
        }
        Ok(())
    })
    .await??;
    srv.log("[JKHostMC] ✔ Mundo restaurado. Ya puedes iniciar el servidor.");
    Ok(())
}

/// Revisa cada minuto si toca hacer una copia automática.
pub async fn scheduler(app: AppState) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let servers: Vec<Arc<Server>> = app.servers.lock().unwrap().values().cloned().collect();
        for s in servers {
            let cfg = s.meta().backup;
            if !cfg.enabled || s.status() != Status::Running {
                continue;
            }
            let due = s
                .last_backup
                .lock()
                .unwrap()
                .map(|t| t.elapsed() >= Duration::from_secs(cfg.hours.max(1) as u64 * 3600))
                .unwrap_or(false);
            if due {
                let (a, s2) = (app.clone(), s.clone());
                tokio::spawn(async move {
                    if let Err(e) = create(&a, &s2, "auto").await {
                        s2.log(format!("[JKHostMC] No se pudo hacer la copia automática: {e:#}"));
                        s2.alert(format!("No se pudo hacer la copia automática: {e:#}"));
                        *s2.last_backup.lock().unwrap() = Some(std::time::Instant::now());
                    }
                });
            }
        }
    }
}

/// ¿Hay ya un mundo generado que copiar?
pub fn has_world(srv: &Server) -> bool {
    !world_entries(srv).0.is_empty()
}
